//! GQL fixed-length paths walked as one `gql:chain` step (issue #38, feature `gql`): a run of
//! single hops whose anonymous (or unread) inner nodes and edges are needed only for the trail
//! checks of the `MATCH` is lowered to one step that keeps the edges on a stack, so
//! `count(*)` runs like the Gremlin `out()` chain. The trail checks stay exact: every count and
//! every row is compared with a brute-force enumeration of the edge sequences with pairwise
//! distinct edges, on a graph with 2-cycles, self-loops, parallel edges and removed elements,
//! where trail semantics and Gremlin's walks differ. Plans are checked through the profile.
#![cfg(feature = "gql")]

use std::sync::Arc;

use graphersal::auth::{AccessRequest, Action, Authorizer, Denied, Resource};
use graphersal::prelude::*;
use graphersal::storage::ElementKind;

/// Nodes `{i: 0..4}`; `T` edges with a 2-cycle (0<->1), parallel edges (0->1 twice),
/// self-loops (1, 2, 3) and a triangle (1->2->3->1); `U` edges with a 2-cycle (0<->2) and a
/// self-loop (1). Every edge has a unique `k`. A removed vertex and a removed edge leave
/// nothing behind.
fn fixture() -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    for query in [
        "INSERT (n0:P {i: 0}), (n1:P {i: 1}), (n2:P {i: 2}), (n3:P {i: 3}), (n4:P {i: 4}), \
         (x:P {i: 9}), \
         (n0)-[:T {k: 1}]->(n1), (n1)-[:T {k: 2}]->(n0), (n0)-[:T {k: 3}]->(n1), \
         (n1)-[:T {k: 4}]->(n2), (n2)-[:T {k: 5}]->(n3), (n3)-[:T {k: 6}]->(n1), \
         (n1)-[:T {k: 7}]->(n1), (n2)-[:T {k: 8}]->(n2), (n3)-[:T {k: 9}]->(n3), \
         (n3)-[:T {k: 10}]->(n4), (n2)-[:U {k: 11}]->(n0), (n0)-[:U {k: 12}]->(n2), \
         (n1)-[:U {k: 13}]->(n1), (n4)-[:U {k: 14}]->(n3), (x)-[:T {k: 15}]->(n0), \
         (n0)-[:T {k: 16}]->(n4)",
        "MATCH (x {i: 9}) DETACH DELETE x",
        "MATCH ()-[r {k: 16}]->() DELETE r",
    ] {
        graph
            .traversal_mut()
            .gql(query)
            .iterate()
            .unwrap_or_else(|e| panic!("{query}: {e}"));
    }
    graph
}

/// A graph without cycles: trail semantics and Gremlin's walks agree on it.
fn dag() -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    graph
        .traversal_mut()
        .gql(
            "INSERT (n0:P {i: 0}), (n1:P {i: 1}), (n2:P {i: 2}), (n3:P {i: 3}), (n4:P {i: 4}), \
             (n0)-[:T {k: 1}]->(n1), (n0)-[:T {k: 2}]->(n2), (n0)-[:T {k: 3}]->(n2), \
             (n1)-[:T {k: 4}]->(n2), (n1)-[:T {k: 5}]->(n3), (n2)-[:T {k: 6}]->(n3), \
             (n2)-[:T {k: 7}]->(n4), (n3)-[:T {k: 8}]->(n4), (n1)-[:T {k: 9}]->(n4)",
        )
        .iterate()
        .unwrap_or_else(|e| panic!("dag: {e}"));
    graph
}

fn rows(graph: &TraversalGraph, query: &str) -> Vec<ElementProperty> {
    graph
        .traversal()
        .gql(query)
        .to_list()
        .unwrap_or_else(|e| panic!("{query}: {e}"))
}

/// The integer column `key` of `row`.
fn integer(row: &ElementProperty, key: &str) -> i64 {
    let value = match row {
        ElementProperty::Map(map) => map.get_str(key).cloned(),
        ElementProperty::Object(map) => map.get(key).cloned(),
        other => panic!("not a row map: {other:?}"),
    };
    match value {
        Some(ElementProperty::Number(n)) => n.as_i64().expect("an integer"),
        other => panic!("column {key} is {other:?}"),
    }
}

/// The integer column `key` of every row of `query`, sorted.
fn column(graph: &TraversalGraph, query: &str, key: &str) -> Vec<i64> {
    let mut values: Vec<i64> = rows(graph, query).iter().map(|r| integer(r, key)).collect();
    values.sort_unstable();
    values
}

/// The count of the one row of `query`.
fn count(graph: &TraversalGraph, query: &str) -> i64 {
    let rows = rows(graph, query);
    assert_eq!(rows.len(), 1, "{query}: {rows:?}");
    integer(&rows[0], "c")
}

/// The profile of `query` as text.
fn profile(graph: &TraversalGraph, query: &str) -> String {
    graph
        .traversal()
        .gql(query)
        .profile()
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .to_string()
}

/// One edge: `(k, from i, to i, label)`.
type Edge = (i64, i64, i64, &'static str);

/// Every live edge of the graph, read per label.
fn edges(graph: &TraversalGraph) -> Vec<Edge> {
    let mut all = Vec::new();
    for label in ["T", "U"] {
        let query = format!("MATCH (s)-[e:{label}]->(t) RETURN e.k AS k, s.i AS s, t.i AS t");
        for row in rows(graph, &query) {
            all.push((
                integer(&row, "k"),
                integer(&row, "s"),
                integer(&row, "t"),
                label,
            ));
        }
    }
    all
}

/// One hop of a shape: outgoing or not, and its label (`None`: any).
type Hop = (bool, Option<&'static str>);

/// The GQL pattern text of `hops` from `(a {i: start})`, the inner nodes anonymous (or named
/// `m1..` when `named`), the last node `f` (or `a` again when `closed`).
fn pattern(hops: &[Hop], start: i64, named: bool, closed: bool) -> String {
    let mut text = format!("(a {{i: {start}}})");
    for (at, (outgoing, label)) in hops.iter().enumerate() {
        let edge_name = if named {
            format!("e{at}")
        } else {
            String::new()
        };
        let edge = match label {
            Some(label) => format!("[{edge_name}:{label}]"),
            None if named => format!("[{edge_name}]"),
            None => String::new(),
        };
        let (left, right) = match (outgoing, edge.is_empty()) {
            (true, false) => ("-", "->"),
            (false, false) => ("<-", "-"),
            (true, true) => ("-", "->"),
            (false, true) => ("<-", "-"),
        };
        text.push_str(left);
        text.push_str(&edge);
        text.push_str(right);
        let last = at + 1 == hops.len();
        if last {
            text.push_str(if closed { "(a)" } else { "(f)" });
        } else if named {
            text.push_str(&format!("(m{at})"));
        } else {
            text.push_str("()");
        }
    }
    text
}

/// The vertex every match of `hops` from `start` ends on, enumerated by brute force: edge
/// sequences with pairwise distinct edges (GQL trail semantics; two edges of disjoint label
/// sets differ anyway), each hop leaving the vertex reached before in its direction.
fn trails(edges: &[Edge], hops: &[Hop], start: i64, closed: bool, distinct: bool) -> Vec<i64> {
    // A brute-force reference walk: the state is passed explicitly on purpose.
    #[allow(clippy::too_many_arguments)]
    fn walk(
        edges: &[Edge],
        hops: &[Hop],
        node: i64,
        start: i64,
        closed: bool,
        distinct: bool,
        used: &mut Vec<i64>,
        out: &mut Vec<i64>,
    ) {
        let Some(&(outgoing, label)) = hops.get(used.len()) else {
            if !closed || node == start {
                out.push(node);
            }
            return;
        };
        for &(k, from, to, edge_label) in edges {
            let (near, far) = if outgoing { (from, to) } else { (to, from) };
            if near != node || label.is_some_and(|l| l != edge_label) {
                continue;
            }
            if distinct && used.contains(&k) {
                continue;
            }
            used.push(k);
            walk(edges, hops, far, start, closed, distinct, used, out);
            used.pop();
        }
    }
    let mut out = Vec::new();
    walk(
        edges,
        hops,
        start,
        start,
        closed,
        distinct,
        &mut Vec::new(),
        &mut out,
    );
    out.sort_unstable();
    out
}

const T: Option<&str> = Some("T");
const U: Option<&str> = Some("U");

/// The shapes compared, open and closed.
const SHAPES: &[&[Hop]] = &[
    &[(true, T), (true, T)],
    &[(true, T), (true, T), (true, T)],
    &[(true, T), (true, T), (true, T), (true, T)],
    &[(true, T), (true, T), (true, T), (true, T), (true, T)],
    &[(true, T), (false, T)],
    &[(false, T), (true, T), (false, T)],
    &[(true, T), (true, U), (true, T)],
    &[(true, T), (false, U), (true, T), (false, T)],
    &[(true, U), (true, U)],
    &[(true, None), (true, None), (true, None)],
    &[(true, None), (false, None), (true, None)],
    &[(true, T), (true, None), (false, U)],
    // Two hops: the co-author shape `(a)-[:T]->()<-[:T]-(b)` above, its mirror, U's 2-cycle
    // and self-loop, any label (closed: every 2-cycle and every pair of self-loops).
    &[(false, T), (true, T)],
    &[(true, U), (false, U)],
    &[(true, None), (true, None)],
    &[(true, None), (false, None)],
    &[(false, None), (false, None)],
    &[(true, T), (true, U)],
];

#[test]
fn counts_and_rows_equal_the_brute_force_trails() {
    let graph = fixture();
    let all = edges(&graph);
    let mut differs_from_walks = 0;
    for hops in SHAPES {
        for closed in [false, true] {
            for start in 0..5 {
                let expected = trails(&all, hops, start, closed, true);
                let walks = trails(&all, hops, start, closed, false);
                if walks != expected {
                    differs_from_walks += 1;
                }
                for named in [false, true] {
                    let p = pattern(hops, start, named, closed);
                    let query = format!("MATCH {p} RETURN count(*) AS c");
                    assert_eq!(count(&graph, &query), expected.len() as i64, "{query}");
                    let end = if closed { "a" } else { "f" };
                    let query = format!("MATCH {p} RETURN {end}.i AS i");
                    assert_eq!(column(&graph, &query, "i"), expected, "{query}");
                    let mut distinct = expected.clone();
                    distinct.dedup();
                    let query = format!("MATCH {p} RETURN DISTINCT {end}.i AS i");
                    assert_eq!(column(&graph, &query, "i"), distinct, "{query}");
                    let query = format!("MATCH {p} RETURN count(DISTINCT {end}) AS c");
                    assert_eq!(count(&graph, &query), distinct.len() as i64, "{query}");
                }
            }
        }
    }
    // The fixture really exercises edge uniqueness.
    assert!(differs_from_walks > 10, "{differs_from_walks}");
}

#[test]
fn the_repro_shapes_are_fused_and_keep_no_trail_label() {
    let graph = fixture();
    for hops in [3, 4] {
        let p = pattern(&vec![(true, T); hops], 1, false, false);
        let query = format!("MATCH {p} RETURN count(*) AS c");
        let text = profile(&graph, &query);
        let chain = format!("gql:chain({})", vec![r#"out("T")"#; hops].join(", "));
        assert!(text.contains(&chain), "{query}\n{text}");
        assert!(!text.contains("where(P.neq"), "{query}\n{text}");
        assert!(!text.contains("out_e("), "{query}\n{text}");
        assert!(!text.contains("[path:"), "{query}\n{text}");
        assert!(text.contains("count()"), "{query}\n{text}");
    }
    // Named but unused variables are fused alike.
    let query = "MATCH (a {i: 1})-[x:T]->(m)-[y:T]->(n)-[z:T]->(f) RETURN count(*) AS c";
    let text = profile(&graph, query);
    assert!(
        text.contains(r#"gql:chain(out("T"), out("T"), out("T"))"#),
        "{text}"
    );
    // A triangle closes back on its first node inside the step.
    let query = "MATCH (a {i: 1})-[:T]->(b)-[:T]->(c)-[:T]->(a) RETURN count(*) AS c";
    let text = profile(&graph, query);
    assert!(
        text.contains(r#"gql:chain(out("T"), out("T"), out("T"), cycle)"#),
        "{text}"
    );
    assert!(!text.contains("where(P.neq"), "{text}");
    assert!(!text.contains("where(P.eq"), "{text}");
    // Two hops are fused too, also the co-author shape and a 2-cycle.
    for (query, chain) in [
        (
            "MATCH (a {i: 1})-[:T]->()-[:T]->(f) RETURN count(*) AS c",
            r#"gql:chain(out("T"), out("T"))"#,
        ),
        (
            "MATCH (a {i: 1})-[:T]->()<-[:T]-(b) RETURN b.i AS i",
            r#"gql:chain(out("T"), in("T"))"#,
        ),
        (
            "MATCH (a {i: 1})-[:T]->(b)-[:T]->(a) RETURN count(*) AS c",
            r#"gql:chain(out("T"), out("T"), cycle)"#,
        ),
    ] {
        let text = profile(&graph, query);
        assert!(text.contains(chain), "{query}\n{text}");
        assert!(!text.contains("where("), "{query}\n{text}");
    }
}

#[test]
fn a_read_or_filtered_inner_element_keeps_the_lowered_form() {
    let graph = fixture();
    let all = edges(&graph);
    let hops: &[Hop] = &[(true, T), (true, T), (true, T)];
    for (query, fused) in [
        // The inner node is returned, filtered or bound by a path: no fusion.
        (
            "MATCH (a {i: 0})-[:T]->(m)-[:T]->()-[:T]->(f) RETURN m.i AS i",
            false,
        ),
        (
            "MATCH (a {i: 0})-[:T]->(m)-[:T]->()-[:T]->(f) WHERE m.i >= 0 RETURN f.i AS i",
            false,
        ),
        (
            "MATCH p = (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f) RETURN p",
            false,
        ),
        // A path variable nothing reads labels nothing: fused.
        (
            "MATCH p = (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f) RETURN f.i AS i",
            true,
        ),
        // An edge is returned: no fusion.
        (
            "MATCH (a {i: 0})-[x:T]->()-[:T]->()-[:T]->(f) RETURN x.k AS k, f.i AS i",
            false,
        ),
        // A trail check from a later pattern of the same MATCH reads the edges: no fusion.
        (
            "MATCH (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f), (a)-[:T]->(g) RETURN f.i AS i",
            false,
        ),
        // Only the end node is read: fused.
        (
            "MATCH (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f) RETURN f.i AS i",
            true,
        ),
    ] {
        let text = profile(&graph, query);
        assert_eq!(text.contains("gql:chain("), fused, "{query}\n{text}");
    }
    // Their results still follow trail semantics.
    let expected = trails(&all, hops, 0, false, true);
    let mids: Vec<i64> = {
        // The node after the first hop of every trail.
        let mut mids = Vec::new();
        for &(k1, s1, m, l1) in &all {
            if s1 != 0 || l1 != "T" {
                continue;
            }
            let rest = trails(
                &all.iter()
                    .filter(|e| e.0 != k1)
                    .copied()
                    .collect::<Vec<_>>(),
                &hops[1..],
                m,
                false,
                true,
            );
            mids.extend(std::iter::repeat_n(m, rest.len()));
        }
        mids.sort_unstable();
        mids
    };
    let query = "MATCH (a {i: 0})-[:T]->(m)-[:T]->()-[:T]->(f) RETURN m.i AS i";
    assert_eq!(column(&graph, query, "i"), mids, "{query}");
    let query = "MATCH (a {i: 0})-[:T]->(m)-[:T]->()-[:T]->(f) WHERE m.i >= 0 RETURN f.i AS i";
    assert_eq!(column(&graph, query, "i"), expected, "{query}");
    let query = "MATCH p = (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f) RETURN f.i AS i";
    assert_eq!(column(&graph, query, "i"), expected, "{query}");
    let query = "MATCH p = (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f) RETURN p";
    assert_eq!(rows(&graph, query).len(), expected.len(), "{query}");
    // The second pattern's edge differs from all three edges of the first.
    let mut both = Vec::new();
    for &(k, from, _, label) in &all {
        if from != 0 || label != "T" {
            continue;
        }
        let rest: Vec<Edge> = all.iter().filter(|e| e.0 != k).copied().collect();
        both.extend(trails(&rest, hops, 0, false, true));
    }
    both.sort_unstable();
    let query = "MATCH (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f), (a)-[:T]->(g) RETURN f.i AS i";
    assert_eq!(column(&graph, query, "i"), both, "{query}");
}

#[test]
fn edge_uniqueness_corner_cases() {
    let graph = fixture();
    // A self-loop is walked once per trail: (1)-[k7]->(1) then (1)-[k7]->(1) again is not a
    // trail, so from 1 over T twice and back: k7 then k2/k4 ..., never k7 twice.
    let query = "MATCH (a {i: 1})-[:T]->(b)-[:T]->(a) RETURN count(*) AS c";
    // Trails 1->1->1 need two distinct self-loops at 1 (there is one); 1->0->1 over k2 then
    // k1 or k3 (2 trails); 1->2->1 has no edge back; 1->3? no direct edge.
    assert_eq!(count(&graph, query), 2, "{query}");
    // Gremlin's walk counts the self-loop twice (k7, k7): one more.
    let walks = graph
        .traversal()
        .v(None)
        .has("i", 1)
        .as_("a")
        .out("T")
        .out("T")
        .where_p(P::Eq("a"))
        .count()
        .next()
        .unwrap();
    assert_eq!(walks, Some(ElementProperty::from(3_i64)));
    // The 2-cycle 0 <-> 1 with parallel edges: out then in over T comes back only over the
    // other parallel edge.
    let query = "MATCH (a {i: 0})-[:T]->()<-[:T]-(a) RETURN count(*) AS c";
    assert_eq!(count(&graph, query), 2, "{query}");
    // A triangle through 2 over the self-loop: 2-[k8]->2-[k5]->3-[k6]->1 is not closed; the
    // triangle 1->2->3->1 is the only cycle of length 3 from 1, plus the self-loop
    // combinations (1-k7->1-k7->1 excluded by trail).
    let all = edges(&graph);
    let hops: &[Hop] = &[(true, T), (true, T), (true, T)];
    for start in 0..5 {
        let expected = trails(&all, hops, start, true, true).len() as i64;
        let query =
            format!("MATCH (a {{i: {start}}})-[:T]->(b)-[:T]->(c)-[:T]->(a) RETURN count(*) AS c");
        assert_eq!(count(&graph, &query), expected, "{query}");
    }
}

#[test]
fn gql_equals_the_gremlin_chain_where_no_edge_can_repeat() {
    let graph = dag();
    for hops in 1..=4_usize {
        for start in 0..5_i64 {
            let p = pattern(&vec![(true, T); hops], start, false, false);
            let query = format!("MATCH {p} RETURN count(*) AS c");
            let mut t = graph.traversal().v(None).has_label("P").has("i", start);
            for _ in 0..hops {
                t = t.out("T");
            }
            let gremlin = t.count().next().unwrap();
            assert_eq!(
                gremlin,
                Some(ElementProperty::from(count(&graph, &query))),
                "{query}"
            );
            // RETURN f: the same end vertices as the Gremlin chain.
            let query = format!("MATCH {p} RETURN f.i AS i");
            let mut t = graph.traversal().v(None).has_label("P").has("i", start);
            for _ in 0..hops {
                t = t.out("T");
            }
            let mut ends: Vec<i64> = t
                .values("i")
                .to_list()
                .unwrap()
                .iter()
                .map(|v| match v {
                    ElementProperty::Number(n) => n.as_i64().unwrap(),
                    other => panic!("{other:?}"),
                })
                .collect();
            ends.sort_unstable();
            assert_eq!(column(&graph, &query, "i"), ends, "{query}");
        }
    }
}

#[test]
fn path_after_a_fused_query_records_what_the_hops_recorded() {
    let graph = fixture();
    let all = edges(&graph);
    // `path()` after the query: start, then per hop its edge (labelled for its trail check)
    // and vertex, then the row.
    let query = "MATCH (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f) RETURN f.i AS i";
    assert!(profile(&graph, query).contains("gql:chain("));
    let paths = graph.traversal().gql(query).path().to_list().unwrap();
    let expected = trails(&all, &[(true, T), (true, T), (true, T)], 0, false, true);
    assert_eq!(paths.len(), expected.len());
    for path in &paths {
        let ElementProperty::Array(objects) = path else {
            panic!("not a path: {path:?}");
        };
        assert_eq!(objects.len(), 8, "{path:?}");
        for (at, object) in objects[..7].iter().enumerate() {
            if at % 2 == 0 {
                assert!(matches!(object, ElementProperty::Vertex(_)), "{path:?}");
            } else {
                assert!(matches!(object, ElementProperty::Edge(_)), "{path:?}");
            }
        }
        assert_ne!(objects[1], objects[3], "{path:?}");
        assert_ne!(objects[1], objects[5], "{path:?}");
        assert_ne!(objects[3], objects[5], "{path:?}");
    }
}

#[test]
fn a_fused_chain_asks_to_read_edges_like_out() {
    struct NoEdges;
    impl Authorizer for NoEdges {
        fn authorize(&self, request: &AccessRequest<'_>) -> Result<(), Denied> {
            match (request.action, request.resource) {
                (Action::Read, Resource::Data { element, .. })
                    if element != Some(ElementKind::Vertex) =>
                {
                    Err(Denied::new("edges are private"))
                }
                _ => Ok(()),
            }
        }
    }
    let graph = fixture();
    let query = "MATCH (a {i: 0})-[:T]->()-[:T]->()-[:T]->(f) RETURN count(*) AS c";
    assert!(profile(&graph, query).contains("gql:chain("));
    let g = GraphTraversalSource::new(&graph).with_authorizer(Arc::new(NoEdges));
    let err = format_diagnostic(&g.gql(query).to_list().unwrap_err());
    assert!(
        err.contains("Permission denied for 'gql:chain' (Read Data(edge)): edges are private"),
        "{err}"
    );
}
