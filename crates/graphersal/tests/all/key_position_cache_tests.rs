//! The key-position cache in scans, filters, endpoint property reads and aggregates (perf wave 3
//! E6): a step that reads one property key of many elements remembers where it found the key
//! last and tries that position first, checked against the element's own key list. These tests
//! hold every touched form to the answer of an uncached read: each query runs on a
//! `TraversalGraph` (shared key lists, the cache in use) and on `Plain`, a storage that serves
//! the same elements from free-standing property maps (no key list, so every read is a plain
//! lookup). The graph mixes key layouts per element and per label (keys missing, keys at
//! different positions, a wide layout with a hashed key index, two long keys that share their
//! fingerprint, multi-label vertices, an empty edge map), codes values with `dedup` rules, and
//! is written to between and during reads.
#![cfg(feature = "gql")]

use std::collections::HashMap;

use graphersal::catalog::{Codec, CompressionDefinition};
use graphersal::prelude::*;
use graphersal::storage::{
    CompactString, EdgeHandle, ElementKind, GraphError, GraphStatistics, GraphStorage, PropertyMap,
    VertexHandle,
};

/// Two keys longer than a fingerprint covers exactly (16 bytes), with the same length, the same
/// first eight and the same last eight bytes: the cache must compare their bytes.
const LONG_A: &str = "lllllll_A_ttttttt";
const LONG_B: &str = "lllllll_B_ttttttt";

fn props(entries: Vec<(String, ElementProperty)>) -> PropertyMap {
    let mut map = PropertyMap::new();
    for (key, value) in entries {
        map.insert(key, value);
    }
    map
}

/// The value of `k` for element `i`: an integer, a float, a string or (layout 6) null.
fn k_value(i: usize) -> ElementProperty {
    match i % 4 {
        0 | 3 => ElementProperty::from((i % 11) as i64),
        1 => ElementProperty::from((i % 11) as f64 + 0.5),
        _ => ElementProperty::from(format!("s{}", i % 3)),
    }
}

/// A number for `n`: an integer or a float.
fn n_value(i: usize) -> ElementProperty {
    if i.is_multiple_of(3) {
        ElementProperty::from((i % 13) as f64 / 2.0)
    } else {
        ElementProperty::from((i % 13) as i64)
    }
}

/// The properties of vertex `i`, in one of seven key layouts.
fn vertex_props(i: usize) -> PropertyMap {
    let name = || ("name".to_string(), ElementProperty::from(format!("v{i}")));
    let k = || ("k".to_string(), k_value(i));
    let n = || ("n".to_string(), n_value(i));
    let long_a = || (LONG_A.to_string(), ElementProperty::from((i % 3) as i64));
    let long_b = || (LONG_B.to_string(), ElementProperty::from((i % 2) as i64));
    props(match i % 7 {
        0 => vec![k(), n(), name()],
        1 => vec![name(), k(), n()],
        2 => vec![n(), name()],
        3 => {
            // Wide: more than 16 keys, so the key list keeps a hash index; `n` at 3, `k` at 17.
            let mut entries: Vec<(String, ElementProperty)> = (0..20)
                .map(|z| (format!("z{z}"), ElementProperty::from(z as i64)))
                .collect();
            entries[3] = n();
            entries[17] = k();
            entries
        }
        4 => vec![long_b(), long_a(), k()],
        5 => vec![long_a(), n(), k()],
        _ => vec![("k".to_string(), ElementProperty::Null), name()],
    })
}

fn vertex_labels(i: usize) -> Vec<CompactString> {
    match i % 5 {
        0 => vec!["P".into(), "Q".into()],
        1 => vec!["Q".into(), "P".into()],
        2 => vec!["Q".into()],
        _ => vec!["P".into()],
    }
}

/// The properties of edge `j`, in one of four layouts (one empty).
fn edge_props(j: usize) -> PropertyMap {
    let w = || {
        let value = if j % 10 == 9 {
            ElementProperty::from("heavy")
        } else {
            ElementProperty::from((j % 10) as i64)
        };
        ("w".to_string(), value)
    };
    let x = || ("x".to_string(), ElementProperty::from((j % 4) as i64));
    let long_a = || (LONG_A.to_string(), ElementProperty::from((j % 3) as i64));
    props(match j % 4 {
        0 => vec![w()],
        1 => vec![x(), w()],
        2 => vec![],
        _ => vec![w(), x(), long_a()],
    })
}

const VERTICES: usize = 700;
const EDGES: usize = 2_100;

/// The mixed graph, with `dedup` rules on `k` and `name` of `P` vertices and on `w` of `R`
/// edges when `coded`.
fn graph(coded: bool) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<VertexHandle> = (0..VERTICES)
        .map(|i| {
            graph
                .insert_vertex(None, vertex_labels(i), vertex_props(i))
                .expect("vertex")
        })
        .collect();
    for j in 0..EDGES {
        let label = if j % 9 == 0 { "S" } else { "R" };
        graph
            .insert_edge(
                None,
                Some(label.into()),
                handles[j % VERTICES],
                handles[(j * 7 + 3) % VERTICES],
                edge_props(j),
            )
            .expect("edge");
    }
    if coded {
        let rule = |element, label: &str, key: &str| {
            CompressionDefinition::new(element, label, key)
                .expect("rule")
                .with_codec(Codec::Dedup)
        };
        let mut g = graph.traversal_mut();
        g.define_compression("p_k", rule(ElementKind::Vertex, "P", "k"))
            .expect("define");
        g.define_compression("p_name", rule(ElementKind::Vertex, "P", "name"))
            .expect("define");
        g.define_compression("r_w", rule(ElementKind::Edge, "R", "w"))
            .expect("define");
    }
    graph
}

/// A free-standing copy of a property map (its own keys, no shared key list).
fn plain_copy(map: &PropertyMap) -> PropertyMap {
    let mut copy = PropertyMap::new();
    for (key, value) in map.iter() {
        copy.insert(key.clone(), value.clone());
    }
    copy
}

/// A read-only storage over a `TraversalGraph` that serves every property map as a
/// free-standing copy: each property read is a plain lookup, the uncached answer.
struct Plain {
    graph: TraversalGraph,
    vertex_props: HashMap<VertexHandle, PropertyMap>,
    edge_props: HashMap<EdgeHandle, PropertyMap>,
}

impl Plain {
    fn new(graph: TraversalGraph) -> Self {
        let mut vertex_props = HashMap::new();
        for node in GraphStorage::vertices(&graph).expect("vertices") {
            if let Some(map) = GraphStorage::vertex_properties(&graph, node).expect("props") {
                vertex_props.insert(node, plain_copy(map));
            }
        }
        let mut edge_props = HashMap::new();
        for edge in GraphStorage::edges(&graph).expect("edges") {
            if let Some(map) = GraphStorage::edge_properties(&graph, edge).expect("props") {
                edge_props.insert(edge, plain_copy(map));
            }
        }
        Self {
            graph,
            vertex_props,
            edge_props,
        }
    }
}

const READ_ONLY: &str = "the Plain test storage is read-only";

impl GraphStorage for Plain {
    type VertexId = VertexHandle;
    type EdgeId = EdgeHandle;

    fn vertex_count(&self) -> Result<usize, GraphError> {
        GraphStorage::vertex_count(&self.graph)
    }
    fn edge_count(&self) -> Result<usize, GraphError> {
        GraphStorage::edge_count(&self.graph)
    }
    fn vertices(&self) -> Result<impl Iterator<Item = VertexHandle> + '_, GraphError> {
        GraphStorage::vertices(&self.graph)
    }
    fn edges(&self) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        GraphStorage::edges(&self.graph)
    }
    fn vertices_by_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<Box<dyn Iterator<Item = VertexHandle> + 'a>, GraphError> {
        GraphStorage::vertices_by_label(&self.graph, label)
    }
    fn edges_by_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<Box<dyn Iterator<Item = EdgeHandle> + 'a>, GraphError> {
        GraphStorage::edges_by_label(&self.graph, label)
    }
    fn statistics(&self) -> Result<Option<&GraphStatistics>, GraphError> {
        GraphStorage::statistics(&self.graph)
    }
    fn get_vertex_by_id(&self, id: &str) -> Result<Option<VertexHandle>, GraphError> {
        GraphStorage::get_vertex_by_id(&self.graph, id)
    }
    fn get_edge_by_id(&self, id: &str) -> Result<Option<EdgeHandle>, GraphError> {
        GraphStorage::get_edge_by_id(&self.graph, id)
    }
    fn out_edges(
        &self,
        node: VertexHandle,
    ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        GraphStorage::out_edges(&self.graph, node)
    }
    fn in_edges(
        &self,
        node: VertexHandle,
    ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        GraphStorage::in_edges(&self.graph, node)
    }
    fn vertex_id(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
        GraphStorage::vertex_id(&self.graph, node)
    }
    fn edge_id(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
        GraphStorage::edge_id(&self.graph, edge)
    }
    fn vertex_label(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
        GraphStorage::vertex_label(&self.graph, node)
    }
    fn edge_label(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
        GraphStorage::edge_label(&self.graph, edge)
    }
    fn vertex_labels(&self, node: VertexHandle) -> Result<&[CompactString], GraphError> {
        GraphStorage::vertex_labels(&self.graph, node)
    }
    fn vertex_properties(&self, node: VertexHandle) -> Result<Option<&PropertyMap>, GraphError> {
        Ok(self.vertex_props.get(&node))
    }
    fn edge_properties(&self, edge: EdgeHandle) -> Result<Option<&PropertyMap>, GraphError> {
        Ok(self.edge_props.get(&edge))
    }
    fn edge_endpoints(
        &self,
        edge: EdgeHandle,
    ) -> Result<Option<(VertexHandle, VertexHandle)>, GraphError> {
        GraphStorage::edge_endpoints(&self.graph, edge)
    }
    fn insert_vertex(
        &mut self,
        _id: Option<CompactString>,
        _labels: Vec<CompactString>,
        _properties: PropertyMap,
    ) -> Result<VertexHandle, GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn add_vertex_label(
        &mut self,
        _node: VertexHandle,
        _label: CompactString,
    ) -> Result<bool, GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn remove_vertex_label(
        &mut self,
        _node: VertexHandle,
        _label: &str,
    ) -> Result<bool, GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn insert_edge(
        &mut self,
        _id: Option<CompactString>,
        _label: Option<CompactString>,
        _from: VertexHandle,
        _to: VertexHandle,
        _properties: PropertyMap,
    ) -> Result<EdgeHandle, GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn set_vertex_property(
        &mut self,
        _node: VertexHandle,
        _prop: CompactString,
        _value: ElementProperty,
    ) -> Result<(), GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn set_edge_property(
        &mut self,
        _edge: EdgeHandle,
        _prop: CompactString,
        _value: ElementProperty,
    ) -> Result<(), GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn drop_vertex(&mut self, _node: VertexHandle) -> Result<(), GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn drop_vertex_property(&mut self, _prop: &str, _node: VertexHandle) -> Result<(), GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn drop_edge(&mut self, _edge: EdgeHandle) -> Result<(), GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
    fn drop_edge_property(&mut self, _prop: &str, _edge: EdgeHandle) -> Result<(), GraphError> {
        Err(GraphError::unsupported(READ_ONLY))
    }
}

type Answer = Result<Vec<ElementProperty>, String>;

fn answer(result: TraverserResult<Vec<ElementProperty>>) -> Answer {
    result.map_err(|error| error.to_string())
}

/// The answer both storages gave (no `must_use`: most checks only need the agreement).
#[derive(Debug, PartialEq)]
struct Agreed(Answer);

/// Runs the same read on the cached graph and on its plain copy and asserts equal answers
/// (errors included); returns the answer.
macro_rules! same {
    ($cached:expr, $plain:expr, |$g:ident| $query:expr) => {{
        let cached: Answer = {
            let $g = GraphTraversalSource::new(&$cached);
            answer($query)
        };
        let plain: Answer = {
            let $g = GraphTraversalSource::new(&$plain);
            answer($query)
        };
        assert_eq!(cached, plain, "{}", stringify!($query));
        Agreed(cached)
    }};
}

/// The count a one-row answer holds.
fn count(answer: &Answer) -> i64 {
    match answer.as_deref() {
        Ok([value]) => value.as_i64().expect("a count"),
        other => panic!("not one count: {other:?}"),
    }
}

/// Every read form the cache serves, on `cached` and its plain copy `plain`.
fn assert_reads_agree(cached: &TraversalGraph, plain: &Plain) {
    // Folded `has(key, value)` on the source: the streaming count, the listed elements, the
    // index-free scans with and without a label, on vertices and edges.
    for value in [
        ElementProperty::from(3i64),
        ElementProperty::from(4.5f64),
        ElementProperty::from("s1"),
        ElementProperty::Null,
    ] {
        same!(cached, plain, |g| g
            .v(None)
            .has("k", value.clone())
            .count()
            .to_list());
        same!(cached, plain, |g| g
            .v(None)
            .has_label("P")
            .has("k", value.clone())
            .values("name")
            .to_list());
    }
    let heavy = same!(cached, plain, |g| g
        .e(None)
        .has("w", "heavy")
        .count()
        .to_list());
    assert!(count(&heavy.0) > 0);
    same!(cached, plain, |g| g
        .e(None)
        .has_label("R")
        .has("w", 3i64)
        .has("x", 3i64)
        .count()
        .to_list());
    // The long keys that share a fingerprint.
    let long_a = same!(cached, plain, |g| g
        .v(None)
        .has(LONG_A, 1i64)
        .count()
        .to_list());
    let long_b = same!(cached, plain, |g| g
        .v(None)
        .has(LONG_B, 1i64)
        .count()
        .to_list());
    assert!(count(&long_a.0) > 0 && count(&long_b.0) > 0);
    same!(cached, plain, |g| g
        .e(None)
        .has(LONG_A, 2i64)
        .count()
        .to_list());

    // `has(key, P)`: every comparison (answered from the value read once), and predicates
    // answered through the property handle, each also against the handle path of `is(P)`.
    macro_rules! predicate {
        ($p:expr) => {{
            let has = same!(cached, plain, |g| g
                .v(None)
                .has_label("P")
                .has_p("k", $p)
                .values("name")
                .to_list());
            let is = same!(cached, plain, |g| g
                .v(None)
                .has_label("P")
                .where_t(__::values("k").is($p))
                .values("name")
                .to_list());
            assert_eq!(has, is, "has_p vs is: {}", stringify!($p));
            let edges = same!(cached, plain, |g| g
                .e(None)
                .has_p("w", $p)
                .count()
                .to_list());
            let edges_is = same!(cached, plain, |g| g
                .e(None)
                .where_t(__::values("w").is($p))
                .count()
                .to_list());
            assert_eq!(edges, edges_is, "edge has_p vs is: {}", stringify!($p));
        }};
    }
    predicate!(P::Eq(3i64));
    predicate!(P::Neq(3i64));
    predicate!(P::Gt(4i64));
    predicate!(P::Gte(4.5f64));
    predicate!(P::Lt(2i64));
    predicate!(P::Lte(2.5f64));
    predicate!(P::Inside(1i64, 8i64));
    predicate!(P::Outside(2i64, 6i64));
    predicate!(P::Between(2i64, 7i64));
    predicate!(P::Eq("s1"));
    predicate!(P::Gt("s0"));
    predicate!(P::WithIn(vec![1i64, 2, 3]));
    predicate!(P::WithOut(vec![1i64, 2, 3]));
    predicate!(P::StartingWith("s"));
    predicate!(P::Not(Box::new(P::Gt(4i64))));
    same!(cached, plain, |g| g
        .v(None)
        .has_p(LONG_B, P::Gt(0i64))
        .count()
        .to_list());

    // `values(keys)` and the aggregates over it (one key, several keys, an error on a string).
    same!(cached, plain, |g| g.v(None).values("k").to_list());
    same!(cached, plain, |g| g
        .v(None)
        .values(vec!["n", "k"])
        .count()
        .to_list());
    same!(cached, plain, |g| g
        .v(None)
        .has_label("P")
        .values("n")
        .sum()
        .to_list());
    same!(cached, plain, |g| g
        .v(None)
        .has_label("P")
        .values("n")
        .mean()
        .to_list());
    same!(cached, plain, |g| g.v(None).values("n").min().to_list());
    same!(cached, plain, |g| g.v(None).values("n").max().to_list());
    same!(cached, plain, |g| g.v(None).values("n").median().to_list());
    same!(cached, plain, |g| g
        .v(None)
        .values(vec!["n", LONG_A, LONG_B])
        .sum()
        .to_list());
    let string_mean = same!(cached, plain, |g| g.v(None).values("k").mean().to_list());
    assert!(string_mean.0.is_err(), "{string_mean:?}");
    same!(cached, plain, |g| g
        .e(None)
        .has_label("R")
        .values("x")
        .sum()
        .to_list());
    same!(cached, plain, |g| g.e(None).values("w").max().to_list());

    // GQL: endpoint property reads over an edge scan, filters, aggregates, map projections,
    // ordering by a property.
    for query in [
        "MATCH (a:P)-[:R]->(b:P) WHERE a.n > b.n RETURN count(*) AS c",
        "MATCH (a)-[e]->(b) WHERE e.w > a.n AND b.k <> 3 RETURN count(*) AS c",
        "MATCH (a:Q)-[e:R]->(b) WHERE a.`lllllll_A_ttttttt` = e.`lllllll_A_ttttttt` \
         RETURN count(*) AS c",
        "MATCH (p:P) WHERE p.k > 3 RETURN count(p) AS c",
        "MATCH (p) WHERE p.`lllllll_B_ttttttt` = 1 RETURN count(*) AS c",
        "MATCH (p:P) RETURN avg(p.n) AS a, sum(p.n) AS s, min(p.n) AS lo, max(p.n) AS hi, \
         count(p.k) AS c",
        "MATCH (p) RETURN p.k AS k, count(*) AS c ORDER BY c DESC, k LIMIT 50",
        "MATCH (p) RETURN p {.k, .n, .z17, .`lllllll_A_ttttttt`} AS m",
        "MATCH (p:P) RETURN p.name AS name ORDER BY p.n DESC, name LIMIT 20",
        "MATCH ()-[e:R]->() WHERE e.w > 4 RETURN count(e) AS c",
        "MATCH ()-[e]->() RETURN sum(e.x) AS s, count(e.w) AS c",
    ] {
        let rows = same!(cached, plain, |g| g.gql(query).to_list());
        assert!(
            rows.0.as_ref().is_ok_and(|rows| !rows.is_empty()),
            "{query}: {rows:?}"
        );
    }
}

/// Every read form gives the uncached answer on a graph of mixed key layouts.
#[test]
fn every_read_form_equals_the_uncached_read() {
    let cached = graph(false);
    let plain = Plain::new(graph(false));
    assert_reads_agree(&cached, &plain);
}

/// The same with `dedup`-coded values (rows that hold codes instead of values).
#[test]
fn coded_values_read_the_same() {
    let cached = graph(true);
    // Vertex 3 is a `P` vertex with `k` (the wide layout), edge 1 an `R` edge with `w`.
    let vertex = GraphStorage::vertices(&cached)
        .expect("vertices")
        .nth(3)
        .expect("vertex 3");
    let id = GraphStorage::vertex_id(&cached, vertex)
        .expect("id")
        .expect("live");
    assert!(
        cached.is_dedup_coded(ElementKind::Vertex, id, "k"),
        "k of {id} is coded"
    );
    let plain = Plain::new(graph(true));
    assert_reads_agree(&cached, &plain);
}

/// A step that keeps reading after the traversal itself changed the key layouts (a key added to
/// every element it passed), and reads after keys were removed (the keys behind them move to new
/// positions), give the uncached answer: the cache is checked against each element's own key
/// list, whatever list it came from.
#[test]
fn reads_after_writes_in_the_same_traversal_are_exact() {
    for coded in [false, true] {
        let mut cached = graph(coded);
        let mut expected = graph(coded);
        // In one traversal: every `P` vertex gets a new key, then `k` is filtered and counted.
        let during = answer(
            cached
                .traversal_mut()
                .v(None)
                .has_label("P")
                .property("added", 1i64)
                .has_p("k", P::Gt(4i64))
                .count()
                .to_list(),
        );
        // The same write first, the read afterwards in its own traversal.
        expected
            .traversal_mut()
            .v(None)
            .has_label("P")
            .property("added", 1i64)
            .iterate()
            .expect("write");
        let plain = Plain::new(expected);
        let after = same!(cached, plain, |g| g
            .v(None)
            .has_label("P")
            .has_p("k", P::Gt(4i64))
            .count()
            .to_list());
        assert_eq!(during, after.0, "coded: {coded}");
        // Removing keys moves the others to new positions.
        let mut expected = graph(coded);
        expected
            .traversal_mut()
            .v(None)
            .has_label("P")
            .property("added", 1i64)
            .iterate()
            .expect("write");
        for graph in [&mut cached, &mut expected] {
            graph
                .traversal_mut()
                .v(None)
                .properties(vec!["n", LONG_B, "z0"])
                .drop()
                .iterate()
                .expect("drop");
        }
        let plain = Plain::new(expected);
        assert_reads_agree_after_drop(&cached, &plain);
    }
}

/// The reads of [`assert_reads_agree`] that do not need the dropped keys.
fn assert_reads_agree_after_drop(cached: &TraversalGraph, plain: &Plain) {
    same!(cached, plain, |g| g
        .v(None)
        .has("k", 3i64)
        .count()
        .to_list());
    same!(cached, plain, |g| g
        .v(None)
        .has_p("k", P::Lt(5i64))
        .count()
        .to_list());
    same!(cached, plain, |g| g
        .v(None)
        .has(LONG_A, 2i64)
        .count()
        .to_list());
    same!(cached, plain, |g| g.v(None).values("added").sum().to_list());
    same!(cached, plain, |g| g.v(None).values("n").count().to_list());
    same!(cached, plain, |g| g
        .gql("MATCH (a:P)-[:R]->(b) WHERE a.k > b.k RETURN count(*) AS c")
        .to_list());
    same!(cached, plain, |g| g
        .gql("MATCH (p) RETURN p {.k, .added, .z17} AS m")
        .to_list());
}

/// A GQL text run again through the script entry comes from its cached plan, whose compiled
/// property reads keep the positions of the earlier run; after writes that moved every key, it
/// still gives the uncached answer.
#[cfg(feature = "script")]
#[test]
fn a_cached_gql_plan_reads_exactly_after_a_write() {
    use crate::script_host::eval_value;
    let query = "MATCH (a:P)-[:R]->(b:P) WHERE a.n > b.n RETURN count(*) AS c";
    let script = format!("g.gql(\"{query}\").to_list()[0][\"c\"]");
    let run = |graph: &std::sync::Arc<Graph>| -> i64 {
        eval_value(graph.clone(), &script)
            .expect("script")
            .as_int()
            .expect("an integer")
    };
    let uncached = |graph: TraversalGraph| -> i64 {
        let plain = Plain::new(graph);
        let rows = answer(GraphTraversalSource::new(&plain).gql(query).to_list());
        match rows.as_deref() {
            Ok([ElementProperty::Object(row)]) => {
                row.get("c").and_then(ElementProperty::as_i64).expect("c")
            }
            other => panic!("not one row: {other:?}"),
        }
    };
    let shared = std::sync::Arc::new(Graph::new(graph(false)));
    assert_eq!(run(&shared), uncached(graph(false)));
    assert_eq!(run(&shared), uncached(graph(false)), "the cached plan");
    // Drop the keys in front of `n` and add one: every position of `n` moves.
    let write = "g.v().properties(\"k\", \"name\", \"z0\", \"z1\").drop().iterate(); \
                 g.v().property(\"tail\", 1).iterate()";
    let _ = eval_value(shared.clone(), write).expect("write");
    let mut expected = graph(false);
    expected
        .traversal_mut()
        .v(None)
        .properties(vec!["k", "name", "z0", "z1"])
        .drop()
        .iterate()
        .expect("drop");
    expected
        .traversal_mut()
        .v(None)
        .property("tail", 1i64)
        .iterate()
        .expect("write");
    assert_eq!(run(&shared), uncached(expected));
}
