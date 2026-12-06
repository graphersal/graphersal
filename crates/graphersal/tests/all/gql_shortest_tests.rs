//! GQL path searches (issue #41, feature `gql`): the ISO prefixes `ANY SHORTEST`, `ALL
//! SHORTEST`, `SHORTEST k`, `SHORTEST k GROUP(S)`, `ANY [k]` and the Neo4j-style functions
//! `shortestPath()` / `allShortestPaths()`, lowered onto the shortest-path search core as one
//! `gql:shortest` step. Every selection is compared with a brute-force enumeration of the trails
//! (edge sequences without a repeated edge) on a graph with 2-cycles, self-loops and parallel
//! edges, per pair of endpoints, for both plans: a far node pinned before the search (the
//! bidirectional search or the k-shortest-trail search towards one target) and a far node
//! filtered after it (every vertex a target). Then bounds, directions, labels, path functions,
//! start equal to target (ISO and Neo4j rules), several rows, the profile, the agreement with
//! the Gremlin `shortest_path()` step, the limits, permissions and the refusals.
#![cfg(feature = "gql")]

use std::collections::BTreeMap;
use std::sync::Arc;

use graphersal::auth::{AccessRequest, Action, Authorizer, Denied, Resource};
use graphersal::exec::CancelToken;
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

fn rows(graph: &TraversalGraph, query: &str) -> Vec<ElementProperty> {
    graph
        .traversal()
        .gql(query)
        .to_list()
        .unwrap_or_else(|e| panic!("{query}: {e}"))
}

fn column(row: &ElementProperty, key: &str) -> Option<ElementProperty> {
    match row {
        ElementProperty::Map(map) => map.get_str(key).cloned(),
        ElementProperty::Object(map) => map.get(key).cloned(),
        other => panic!("not a row map: {other:?}"),
    }
}

fn integer(row: &ElementProperty, key: &str) -> i64 {
    match column(row, key) {
        Some(ElementProperty::Number(n)) => n.as_i64().expect("an integer"),
        other => panic!("column {key} is {other:?}"),
    }
}

fn integers(row: &ElementProperty, key: &str) -> Vec<i64> {
    match column(row, key) {
        Some(ElementProperty::Array(items)) => items
            .iter()
            .map(|item| match item {
                ElementProperty::Number(n) => n.as_i64().expect("an integer"),
                other => panic!("{other:?}"),
            })
            .collect(),
        other => panic!("column {key} is {other:?}"),
    }
}

fn strings(row: &ElementProperty, key: &str) -> Vec<String> {
    match column(row, key) {
        Some(ElementProperty::Array(items)) => items
            .iter()
            .map(|item| match item {
                ElementProperty::String(s) => s.to_string(),
                other => panic!("{other:?}"),
            })
            .collect(),
        other => panic!("column {key} is {other:?}"),
    }
}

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
    all.sort_unstable();
    all
}

#[derive(Clone, Copy, Debug)]
enum Dir {
    Out,
    In,
    Both,
}

/// Every trail from `s` to `t` over `edges` with one of `labels` in direction `dir`, of
/// `min..=max` edges, as its edges' `k` in walk order.
fn brute(
    edges: &[Edge],
    labels: &[&str],
    dir: Dir,
    s: i64,
    t: i64,
    min: usize,
    max: usize,
) -> Vec<Vec<i64>> {
    // A brute-force reference walk: the state is passed explicitly on purpose.
    #[allow(clippy::too_many_arguments)]
    fn walk(
        edges: &[Edge],
        labels: &[&str],
        dir: Dir,
        at: i64,
        t: i64,
        min: usize,
        max: usize,
        trail: &mut Vec<i64>,
        out: &mut Vec<Vec<i64>>,
    ) {
        if at == t && trail.len() >= min {
            out.push(trail.clone());
        }
        if trail.len() == max {
            return;
        }
        for &(k, from, to, label) in edges {
            if !labels.contains(&label) || trail.contains(&k) {
                continue;
            }
            let next = match dir {
                Dir::Out if from == at => to,
                Dir::In if to == at => from,
                Dir::Both if from == at => to,
                Dir::Both if to == at => from,
                _ => continue,
            };
            trail.push(k);
            walk(edges, labels, dir, next, t, min, max, trail, out);
            trail.pop();
        }
    }
    let mut out = Vec::new();
    walk(
        edges,
        labels,
        dir,
        s,
        t,
        min,
        max,
        &mut Vec::new(),
        &mut out,
    );
    out
}

#[derive(Clone, Copy, Debug)]
enum Sel {
    Paths(usize),
    Groups(usize),
}

/// Checks the trails a search selected for one pair against every trail of the pair.
fn check(selected: &[Vec<i64>], all: &[Vec<i64>], sel: Sel, what: &str) {
    let mut lengths: Vec<usize> = all.iter().map(Vec::len).collect();
    lengths.sort_unstable();
    for trail in selected {
        assert!(
            all.contains(trail),
            "{what}: {trail:?} is no trail of {all:?}"
        );
    }
    let mut unique = selected.to_vec();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        selected.len(),
        "{what}: duplicates in {selected:?}"
    );
    match sel {
        Sel::Paths(k) => {
            let mut got: Vec<usize> = selected.iter().map(Vec::len).collect();
            got.sort_unstable();
            let want: Vec<usize> = lengths.iter().copied().take(k).collect();
            assert_eq!(got, want, "{what}: lengths of {selected:?} among {all:?}");
        }
        Sel::Groups(g) => {
            let mut distinct = lengths.clone();
            distinct.dedup();
            let keep: Vec<usize> = distinct.into_iter().take(g).collect();
            let mut want: Vec<Vec<i64>> = all
                .iter()
                .filter(|t| keep.contains(&t.len()))
                .cloned()
                .collect();
            want.sort();
            assert_eq!(unique, want, "{what}");
        }
    }
}

const SELECTORS: &[(&str, Sel)] = &[
    ("ANY SHORTEST", Sel::Paths(1)),
    ("ALL SHORTEST", Sel::Groups(1)),
    ("SHORTEST 2", Sel::Paths(2)),
    ("SHORTEST 3 PATHS", Sel::Paths(3)),
    ("SHORTEST 2 GROUPS", Sel::Groups(2)),
    ("ANY 2", Sel::Paths(2)),
    ("SHORTEST GROUP", Sel::Groups(1)),
    ("ALL SHORTEST TRAIL PATHS", Sel::Groups(1)),
];

/// `(quantifier text, min, max)`; `None` = unbounded (the edge count bounds every trail).
const QUANTIFIERS: &[(&str, usize, Option<usize>)] = &[
    ("+", 1, None),
    ("*", 0, None),
    ("{2,}", 2, None),
    ("{1,3}", 1, Some(3)),
    ("{2,4}", 2, Some(4)),
    ("{0,2}", 0, Some(2)),
    ("{3}", 3, Some(3)),
];

/// `(edge text with {q} for the quantifier, labels, direction)`.
const FORMS: &[(&str, &[&str], Dir)] = &[
    ("-[:T]->{q}", &["T"], Dir::Out),
    ("<-[:T]-{q}", &["T"], Dir::In),
    ("-[:T]-{q}", &["T"], Dir::Both),
    ("-[:T|U]->{q}", &["T", "U"], Dir::Out),
    ("-->{q}", &["T", "U"], Dir::Out),
];

/// The selected trails per `(s, t)` of `query`, which returns `s`, `t` and `ks`.
fn selected(graph: &TraversalGraph, query: &str) -> BTreeMap<(i64, i64), Vec<Vec<i64>>> {
    let mut by_pair: BTreeMap<(i64, i64), Vec<Vec<i64>>> = BTreeMap::new();
    for row in rows(graph, query) {
        by_pair
            .entry((integer(&row, "s"), integer(&row, "t")))
            .or_default()
            .push(integers(&row, "ks"));
    }
    by_pair
}

const RET: &str = "RETURN s.i AS s, t.i AS t, [x IN relationships(p) | x.k] AS ks";

#[test]
fn every_selection_with_an_unbound_far_node_matches_the_brute_force_trails() {
    let graph = fixture();
    let all_edges = edges(&graph);
    for &(form, labels, dir) in FORMS {
        for &(q, min, max) in QUANTIFIERS {
            for &(prefix, sel) in SELECTORS {
                let edge = form.replace("{q}", q);
                let query = format!("MATCH p = {prefix} (s:P){edge}(t:P) {RET}");
                let got = selected(&graph, &query);
                for s in 0..=4 {
                    for t in 0..=4 {
                        let limit = max.unwrap_or(all_edges.len());
                        let all = brute(&all_edges, labels, dir, s, t, min, limit);
                        let mine = got.get(&(s, t)).cloned().unwrap_or_default();
                        check(&mine, &all, sel, &format!("{query} ({s}, {t})"));
                    }
                }
            }
        }
    }
}

#[test]
fn every_selection_with_a_pinned_far_node_matches_the_brute_force_trails() {
    let graph = fixture();
    let all_edges = edges(&graph);
    for &(form, labels, dir) in &FORMS[..3] {
        for &(q, min, max) in &QUANTIFIERS[..5] {
            for &(prefix, sel) in &SELECTORS[..5] {
                let edge = form.replace("{q}", q);
                for s in 0..=4 {
                    for t in 0..=4 {
                        let query = format!(
                            "MATCH (s {{i: {s}}}), (t {{i: {t}}}), p = {prefix} (s){edge}(t) {RET}"
                        );
                        let got = selected(&graph, &query);
                        let limit = max.unwrap_or(all_edges.len());
                        let all = brute(&all_edges, labels, dir, s, t, min, limit);
                        let mine = got.get(&(s, t)).cloned().unwrap_or_default();
                        check(&mine, &all, sel, &query);
                    }
                }
            }
        }
    }
}

#[test]
fn the_two_endpoint_search_runs_from_both_ends() {
    let graph = fixture();
    let query =
        "MATCH (s {i: 0}), (t {i: 4}), p = ANY SHORTEST (s)-[:T]->+(t) RETURN length(p) AS n";
    let text = profile(&graph, query);
    assert!(text.contains("[search: bidirectional bfs"), "{text}");
    assert_eq!(integer(&rows(&graph, query)[0], "n"), 4);
    // Neo4j-style, the far node bound by an earlier MATCH.
    let query = "MATCH (s {i: 0}) MATCH (t {i: 4}) MATCH p = shortestPath((s)-[:T*..30]->(t)) \
                 RETURN length(p) AS n";
    assert!(profile(&graph, query).contains("[search: bidirectional bfs"));
    // A far node without an equality is filtered after a one-sided search.
    let query = "MATCH p = ALL SHORTEST (s:P {i: 0})-[:T]->+(t:P) RETURN count(*) AS c";
    let text = profile(&graph, query);
    assert!(
        text.contains("gql:shortest(\"ALL SHORTEST\", out(\"T\"), {1,})"),
        "{text}"
    );
    assert!(text.contains("[search: bfs"), "{text}");
    // Counted searches and lower bounds of 2 or more enumerate trails.
    for query in [
        "MATCH (s {i: 0}), (t {i: 4}), p = SHORTEST 3 (s)-[:T]->+(t) RETURN p",
        "MATCH (s {i: 0}), (t {i: 4}), p = ANY SHORTEST (s)-[:T]->{5,}(t) RETURN p",
    ] {
        let text = profile(&graph, query);
        assert!(
            text.contains("[search: k-shortest trails"),
            "{query}: {text}"
        );
    }
}

#[test]
fn path_functions_read_the_selected_path() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let query = "MATCH (a {name: 'marko'}), (b {name: 'ripple'}), \
                 p = ANY SHORTEST (a)-[e:knows|created]->+(b) \
                 RETURN length(p) AS n, path_length(p) AS m, [x IN nodes(p) | x.name] AS ns, \
                 [r IN relationships(p) | type(r)] AS ts, \
                 [r IN e | type(r)] AS gs, p";
    let found = lock.traversal().gql(query).to_list().unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    let row = &found[0];
    assert_eq!(integer(row, "n"), 2);
    assert_eq!(integer(row, "m"), 2);
    assert_eq!(strings(row, "ns"), ["marko", "josh", "ripple"]);
    assert_eq!(strings(row, "ts"), ["knows", "created"]);
    assert_eq!(strings(row, "gs"), ["knows", "created"]);
    match column(row, "p")
        .as_ref()
        .and_then(ElementProperty::as_array)
    {
        Some(items) => assert_eq!(items.len(), 5, "{items:?}"),
        other => panic!("{other:?}"),
    }
    // Walked from the far end (the planner starts at the pinned far node), the path still
    // reads in text order.
    let query = "MATCH (b {name: 'ripple'}) MATCH (a:person) WHERE a.name = 'marko' \
                 MATCH p = ANY SHORTEST (a)-[:knows|created]->+(b) \
                 RETURN [x IN nodes(p) | x.name] AS ns";
    let found = lock.traversal().gql(query).to_list().unwrap();
    assert_eq!(strings(&found[0], "ns"), ["marko", "josh", "ripple"]);
    // A left-pointing edge and the undirected form.
    let query = "MATCH p = ANY SHORTEST (b {name: 'ripple'})<-[:created|knows]-+(a {name: 'marko'}) \
                 RETURN [x IN nodes(p) | x.name] AS ns";
    let found = lock.traversal().gql(query).to_list().unwrap();
    assert_eq!(strings(&found[0], "ns"), ["ripple", "josh", "marko"]);
    let query = "MATCH p = ALL SHORTEST (a {name: 'vadas'})-[]-+(b {name: 'peter'}) \
                 RETURN [x IN nodes(p) | x.name] AS ns";
    let found = lock.traversal().gql(query).to_list().unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(strings(&found[0], "ns"), ["vadas", "marko", "lop", "peter"]);
}

#[test]
fn unreachable_targets_and_bounds_give_no_row() {
    let graph = fixture();
    for query in [
        // Nothing leaves 4 over T.
        "MATCH (s {i: 4}), (t {i: 0}), p = ANY SHORTEST (s)-[:T]->+(t) RETURN p",
        // The shortest trail 0->4 has 4 edges.
        "MATCH (s {i: 0}), (t {i: 4}), p = ALL SHORTEST (s)-[:T]->{1,3}(t) RETURN p",
        "MATCH (s {i: 0}), (t {i: 4}), p = shortestPath((s)-[:T*..3]->(t)) RETURN p",
        // No such target.
        "MATCH (s {i: 0}), (t {i: 77}), p = ANY SHORTEST (s)-[:T]->+(t) RETURN p",
        // Cypher's empty interval.
        "MATCH (s {i: 0}), (t {i: 1}), p = shortestPath((s)-[:T*2..1]->(t)) RETURN p",
    ] {
        assert!(rows(&graph, query).is_empty(), "{query}");
    }
    // `{0}` matches only the zero-length path.
    let found = rows(
        &graph,
        "MATCH p = ANY SHORTEST (s {i: 2})-[:T]->{0}(t) RETURN t.i AS t, length(p) AS n",
    );
    assert_eq!(found.len(), 1);
    assert_eq!((integer(&found[0], "t"), integer(&found[0], "n")), (2, 0));
}

#[test]
fn start_equal_to_target_follows_iso_for_prefixes_and_neo4j_for_functions() {
    let graph = fixture();
    let n = |query: &str| -> Vec<i64> {
        let mut lengths: Vec<i64> = rows(&graph, query)
            .iter()
            .map(|r| integer(r, "n"))
            .collect();
        lengths.sort_unstable();
        lengths
    };
    // ISO: a lower bound of 0 allows the zero-length path, 1 asks for the shortest cycle (here
    // the self-loop on 1), whose trail may revisit vertices.
    let iso = "MATCH (s {i: 1}), p = ANY SHORTEST (s)-[:T]->{q}(s) RETURN length(p) AS n";
    assert_eq!(n(&iso.replace("{q}", "*")), [0]);
    assert_eq!(n(&iso.replace("{q}", "+")), [1]);
    assert_eq!(n(&iso.replace("{q}", "{2,}")), [2]);
    // 0 has no self-loop: its shortest T cycles are the 2-cycles over the parallel edges.
    let iso0 = "MATCH (s {i: 0}), p = ALL SHORTEST (s)-[:T]->+(s) RETURN length(p) AS n";
    assert_eq!(n(iso0), [2, 2]);
    // Unbound far node: the start's own partition is its shortest cycle too.
    let found = rows(
        &graph,
        "MATCH p = ANY SHORTEST (s {i: 0})-[:T]->+(t) RETURN t.i AS t, length(p) AS n",
    );
    let zero: Vec<i64> = found
        .iter()
        .filter(|r| integer(r, "t") == 0)
        .map(|r| integer(r, "n"))
        .collect();
    assert_eq!(zero, [2]);
    // Neo4j-style: no row for a lower bound of 1 (Neo4j raises an error by default), the
    // zero-length path for `*0..`.
    let neo = "MATCH (s {i: 1}) MATCH p = {f}((s)-[:T{q}]->(s)) RETURN length(p) AS n";
    for f in ["shortestPath", "allShortestPaths"] {
        let q = neo.replace("{f}", f);
        assert!(n(&q.replace("{q}", "*")).is_empty(), "{f}");
        assert_eq!(n(&q.replace("{q}", "*0..")), [0], "{f}");
    }
    // With an unbound far node the function still finds the other targets, not the start.
    let found = rows(
        &graph,
        "MATCH (s {i: 0}) MATCH p = shortestPath((s)-[:T*]->(t)) RETURN t.i AS t",
    );
    let mut targets: Vec<i64> = found.iter().map(|r| integer(r, "t")).collect();
    targets.sort_unstable();
    assert_eq!(targets, [1, 2, 3, 4]);
}

#[test]
fn neo4j_functions_select_one_or_all_shortest_paths() {
    let graph = fixture();
    let all_edges = edges(&graph);
    for s in 0..=4 {
        for t in (0..=4).filter(|&t| t != s) {
            let all = brute(&all_edges, &["T"], Dir::Out, s, t, 1, 30);
            for (f, sel) in [
                ("shortestPath", Sel::Paths(1)),
                ("allShortestPaths", Sel::Groups(1)),
            ] {
                let query = format!(
                    "MATCH (s {{i: {s}}}), (t {{i: {t}}}) MATCH p = {f}((s)-[:T*..30]->(t)) {RET}"
                );
                let got = selected(&graph, &query);
                let mine = got.get(&(s, t)).cloned().unwrap_or_default();
                check(&mine, &all, sel, &query);
            }
        }
    }
}

#[test]
fn each_row_searches_its_own_pair() {
    let graph = fixture();
    // Five starts times five targets, all pinned by IN: one search per row.
    let query = "MATCH (s:P), (t:P) WHERE s.i IN [0, 1, 2, 3, 4] AND t.i IN [0, 1, 2, 3, 4] \
                 MATCH p = ANY SHORTEST (s)-[:T]->+(t) RETURN s.i AS s, t.i AS t, length(p) AS n";
    let found = rows(&graph, query);
    let all_edges = edges(&graph);
    let mut expected = 0;
    for s in 0..=4 {
        for t in 0..=4 {
            let all = brute(&all_edges, &["T"], Dir::Out, s, t, 1, 30);
            if let Some(shortest) = all.iter().map(Vec::len).min() {
                expected += 1;
                let row = found
                    .iter()
                    .find(|r| integer(r, "s") == s && integer(r, "t") == t)
                    .unwrap_or_else(|| panic!("no row for ({s}, {t})"));
                assert_eq!(integer(row, "n") as usize, shortest, "({s}, {t})");
            }
        }
    }
    assert_eq!(found.len(), expected);
    // A far node from a WITH column, and an OPTIONAL MATCH keeping rows without a path.
    let query = "MATCH (t {i: 4}) WITH t, 1 AS one MATCH (s:P) \
                 OPTIONAL MATCH p = ANY SHORTEST (s)-[:T]->+(t) RETURN s.i AS s, length(p) AS n";
    let found = rows(&graph, query);
    assert_eq!(found.len(), 5);
    for row in &found {
        let n = column(row, "n");
        if integer(row, "s") == 4 {
            assert!(matches!(n, Some(ElementProperty::Null) | None), "{row:?}");
        } else {
            assert!(matches!(n, Some(ElementProperty::Number(_))), "{row:?}");
        }
    }
}

#[test]
fn edge_conditions_choose_the_edges_searched() {
    let graph = fixture();
    let all_edges: Vec<Edge> = edges(&graph).into_iter().filter(|e| e.0 != 1).collect();
    // Without edge k = 1 the shortest 0 -> 2 trail over T is still 0 -3-> 1 -4-> 2.
    let query = format!(
        "MATCH (s {{i: 0}}), (t {{i: 2}}), p = ALL SHORTEST (s)-[e:T WHERE e.k <> 1]->+(t) {RET}"
    );
    let got = selected(&graph, &query);
    let all = brute(&all_edges, &["T"], Dir::Out, 0, 2, 1, 30);
    check(
        got.get(&(0, 2)).map_or(&[][..], Vec::as_slice),
        &all,
        Sel::Groups(1),
        &query,
    );
    assert_eq!(got[&(0, 2)], [vec![3, 4]]);
    // An inline property map on the edge.
    let query = format!("MATCH p = ANY SHORTEST (s:P {{i: 0}})-[:T {{k: 1}}]->+(t:P) {RET}");
    let got = selected(&graph, &query);
    assert_eq!(got.keys().copied().collect::<Vec<_>>(), [(0, 1)]);
    let text = profile(&graph, &query);
    assert!(
        text.contains("gql:shortest(\"ANY SHORTEST\", __.out_e(\"T\")"),
        "{text}"
    );
}

#[test]
fn the_gql_search_agrees_with_the_gremlin_step() {
    let graph = random_graph(300, 3, 7);
    for (a, b) in [
        ("0", "17"),
        ("5", "250"),
        ("42", "43"),
        ("299", "1"),
        ("7", "7"),
    ] {
        let mut gremlin: Vec<String> = graph
            .traversal()
            .v(a)
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id(b))
            .with_shortest_path(ShortestPath::Edges, Direction::Out)
            .to_list()
            .unwrap()
            .iter()
            .map(|path| match path.as_array() {
                Some(items) => items
                    .iter()
                    .map(|item| match item {
                        ElementProperty::Vertex(v) => v.id().to_string(),
                        other => panic!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("-"),
                other => panic!("{other:?}"),
            })
            .collect();
        gremlin.sort();
        let query = format!(
            "MATCH (a), (b) WHERE element_id(a) = '{a}' AND element_id(b) = '{b}' \
             MATCH p = ALL SHORTEST (a)-[:link]->*(b) RETURN [x IN nodes(p) | element_id(x)] AS ids"
        );
        let mut gql: Vec<String> = rows(&graph, &query)
            .iter()
            .map(|row| strings(row, "ids").join("-"))
            .collect();
        gql.sort();
        assert_eq!(gql, gremlin, "{a} -> {b}");
        // ANY SHORTEST picks one of them.
        let query = query.replace("ALL SHORTEST", "ANY SHORTEST");
        let any: Vec<String> = rows(&graph, &query)
            .iter()
            .map(|row| strings(row, "ids").join("-"))
            .collect();
        assert_eq!(any.len(), usize::from(!gremlin.is_empty()), "{a} -> {b}");
        if let Some(one) = any.first() {
            assert!(gremlin.contains(one), "{one} not in {gremlin:?}");
        }
    }
}

/// A pseudo-random graph of `n` vertices `"0".."n-1"` (label `node`), each with `degree`
/// outgoing `link` edges (a fixed LCG).
fn random_graph(n: usize, degree: usize, seed: u64) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<_> = (0..n)
        .map(|i| {
            graph
                .insert_vertex(
                    Some(i.to_string().into()),
                    vec!["node".into()],
                    PropertyMap::default(),
                )
                .unwrap()
        })
        .collect();
    let mut state = seed;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize
    };
    for i in 0..n {
        for _ in 0..degree {
            let j = next() % n;
            if j != i {
                graph
                    .insert_edge(
                        None,
                        Some("link".into()),
                        handles[i],
                        handles[j],
                        PropertyMap::default(),
                    )
                    .unwrap();
            }
        }
    }
    graph
}

#[test]
fn a_trail_enumeration_over_the_memory_budget_fails_with_the_budget_error() {
    let graph = random_graph(2_000, 4, 3);
    // Every trail from vertex 0 (no pinned target): far more than the budget holds.
    let err = graph
        .traversal()
        .with("traversal.max_materialized_bytes", 200_000_i64)
        .gql(
            "MATCH (a) WHERE element_id(a) = '0' \
             MATCH p = SHORTEST 1000000 (a)-[:link]->+(b) RETURN count(*) AS c",
        )
        .to_list()
        .unwrap_err();
    assert!(
        matches!(
            err.root_cause(),
            TraverserError::ResourceLimitExceeded { limit, .. }
                if limit == "traversal.max_materialized_bytes"
                    || limit == "traversal.max_traversers"
        ),
        "{err:?}"
    );
}

#[test]
fn cancelling_stops_a_running_search() {
    let graph = random_graph(20_000, 4, 3);
    graph.traversal().v("0").count().to_list().unwrap();
    let token = CancelToken::new();
    let remote = token.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        remote.cancel();
    });
    let result = token.scope(|| {
        graph
            .traversal()
            .gql(
                "MATCH (a) WHERE element_id(a) = '0' \
                 MATCH p = SHORTEST 100000000 (a)-[:link]->+(b) RETURN count(*) AS c",
            )
            .to_list()
    });
    canceller.join().unwrap();
    let err = result.unwrap_err();
    assert!(
        matches!(
            err.root_cause(),
            TraverserError::Cancelled { .. } | TraverserError::ResourceLimitExceeded { .. }
        ),
        "{err:?}"
    );
}

#[test]
fn a_search_asks_to_read_edges_like_out() {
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
    let query = "MATCH (s {i: 0}), (t {i: 4}), p = ANY SHORTEST (s)-[:T]->+(t) RETURN p";
    let g = GraphTraversalSource::new(&graph).with_authorizer(Arc::new(NoEdges));
    let err = format_diagnostic(&g.gql(query).to_list().unwrap_err());
    assert!(
        err.contains("Permission denied for 'gql:shortest' (Read Data(edge)): edges are private"),
        "{err}"
    );
    // The edge traversal of an edge with conditions is asked too.
    let query = "MATCH p = ANY SHORTEST (s {i: 0})-[e:T WHERE e.k > 1]->+(t) RETURN p";
    let g = GraphTraversalSource::new(&graph).with_authorizer(Arc::new(NoEdges));
    let err = format_diagnostic(&g.gql(query).to_list().unwrap_err());
    assert!(err.contains("Permission denied"), "{err}");
}

/// The GQL error of `query` (kind and GQLSTATUS kept in the diagnostic text).
fn failure(query: &str) -> String {
    let graph = fixture();
    let err = graph.traversal().gql(query).to_list().unwrap_err();
    format_diagnostic(&err)
}

#[test]
fn refused_forms_name_the_supported_ones() {
    for (query, expected) in [
        (
            "MATCH p = ANY SHORTEST (a)-[:T]->()-[:T]->(b) RETURN p",
            "MATCH p = ANY SHORTEST (a)-[:knows]->+(b) RETURN p",
        ),
        (
            "MATCH p = shortestPath((a)-[:T]->()-[:T]->(b)) RETURN p",
            "shortestPath((a)-[:knows*..30]->(b))",
        ),
        (
            "MATCH p = shortestPath((a)-[:T*2..5]->(b)) RETURN p",
            "ANY SHORTEST (a)-[:knows]->{2,5}(b)",
        ),
        (
            "MATCH (a)-[:T]->(c), p = ANY SHORTEST (a)-[:T]->+(b) RETURN p",
            "MATCH (a)-[:knows]->(c) MATCH p = ANY SHORTEST (c)-[:knows]->+(b)",
        ),
        (
            "MATCH p = ANY SHORTEST (a)-[:T]->+(b) WHERE length(p) > 1 RETURN p",
            "FILTER length(p) > 2",
        ),
        (
            "MATCH p = ALL (a)-[:T]->+(b) RETURN p",
            "ALL SHORTEST selects the shortest ones",
        ),
        (
            "MATCH p = ANY SHORTEST WALK (a)-[:T]->+(b) RETURN p",
            "write TRAIL or leave the mode out",
        ),
        (
            "MATCH (n) WHERE EXISTS { ANY SHORTEST (n)-[:T]->+() } RETURN n",
            "MATCH p = ANY SHORTEST",
        ),
        (
            "MATCH (a) RETURN shortestPath((a)-[*]->()) AS p",
            "MATCH p = shortestPath((a)-[:knows*..30]->(b)) RETURN p, length(p)",
        ),
        (
            "MATCH p = SHORTEST (a)-[:T]->+(b) RETURN p",
            "MATCH p = SHORTEST 3 (a)-[:knows]->+(b) RETURN p",
        ),
        (
            "MATCH p = SHORTEST 0 (a)-[:T]->+(b) RETURN p",
            "a count of 1 or more",
        ),
        (
            "SHORTEST 2 (a)-->(b)",
            "MATCH p = SHORTEST 2 (a)-[:knows]->+(b) RETURN p",
        ),
    ] {
        let text = failure(query);
        assert!(text.contains(expected), "{query}:\n{text}");
    }
}

#[cfg(feature = "script")]
#[test]
fn the_rhai_gql_call_runs_a_search() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let value = graphersal::script::eval_value(
        graph,
        r#"g.gql("MATCH p = ANY SHORTEST (a {name: 'marko'})-[:knows|created]->+(b {name: 'ripple'}) RETURN length(p) AS n").next()"#,
    )
    .unwrap();
    assert!(format!("{value:?}").contains('2'), "{value:?}");
}

#[test]
fn a_fixed_length_edge_is_searched_as_one_hop() {
    // `ANY SHORTEST (s)-[:T]->(t)` is `{1,1}`: per pair one of its parallel edges, `ALL
    // SHORTEST` every one of them, `SHORTEST k` at most k.
    let graph = fixture();
    let all_edges = edges(&graph);
    let forms: &[(&str, &[&str], Dir)] = &[
        ("-[:T]->", &["T"], Dir::Out),
        ("<-[:T]-", &["T"], Dir::In),
        ("-[:T]-", &["T"], Dir::Both),
        ("-[:T|U]->", &["T", "U"], Dir::Out),
        ("-->", &["T", "U"], Dir::Out),
    ];
    for &(edge, labels, dir) in forms {
        for &(prefix, sel) in SELECTORS {
            let query = format!("MATCH p = {prefix} (s:P){edge}(t:P) {RET}");
            let got = selected(&graph, &query);
            for s in 0..=4 {
                for t in 0..=4 {
                    let all = brute(&all_edges, labels, dir, s, t, 1, 1);
                    let mine = got.get(&(s, t)).cloned().unwrap_or_default();
                    check(&mine, &all, sel, &format!("{query} ({s}, {t})"));
                    let pinned = format!(
                        "MATCH (s {{i: {s}}}), (t {{i: {t}}}), p = {prefix} (s){edge}(t) {RET}"
                    );
                    let mine = selected(&graph, &pinned)
                        .get(&(s, t))
                        .cloned()
                        .unwrap_or_default();
                    check(&mine, &all, sel, &pinned);
                }
            }
        }
        for (f, sel) in [
            ("shortestPath", Sel::Paths(1)),
            ("allShortestPaths", Sel::Groups(1)),
        ] {
            let query = format!("MATCH (s:P), (t:P) MATCH p = {f}((s){edge}(t)) {RET}");
            let got = selected(&graph, &query);
            for s in 0..=4 {
                for t in (0..=4).filter(|&t| t != s) {
                    let all = brute(&all_edges, labels, dir, s, t, 1, 1);
                    let mine = got.get(&(s, t)).cloned().unwrap_or_default();
                    check(&mine, &all, sel, &format!("{query} ({s}, {t})"));
                }
            }
        }
    }
    // The edge variable stays one edge (not a list), the path has one edge.
    let found = rows(
        &graph,
        "MATCH (s {i: 0}), (t {i: 1}), p = ALL SHORTEST (s)-[e:T]->(t) \
         RETURN e.k AS k, type(e) AS ty, length(p) AS n",
    );
    let mut ks: Vec<i64> = found.iter().map(|r| integer(r, "k")).collect();
    ks.sort_unstable();
    assert_eq!(ks, [1, 3]);
    for row in &found {
        assert_eq!(integer(row, "n"), 1);
        assert!(matches!(column(row, "ty"), Some(ElementProperty::String(t)) if t == "T"));
    }
    // Start equal to target: a self-loop is the one-hop cycle (ISO); no row for the function.
    let found = rows(
        &graph,
        "MATCH (s {i: 1}), p = ANY SHORTEST (s)-[:T]->(s) RETURN p",
    );
    assert_eq!(found.len(), 1);
    let found = rows(
        &graph,
        "MATCH (s {i: 1}) MATCH p = shortestPath((s)-[:T]->(s)) RETURN p",
    );
    assert!(found.is_empty());
}

#[test]
fn the_loop_limit_advice_names_a_path_search() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    for (query, search) in [
        (
            "MATCH (a:person)-[:knows|created]-+(b) RETURN b",
            "MATCH p = ANY SHORTEST (a)-[:knows|created]-{1,}(b) RETURN p",
        ),
        // A condition abbreviated in the advice, and a longer path pattern: the generic example.
        (
            "MATCH (a)-[e WHERE e.weight > 0.1]->{1,}(b) RETURN b",
            "MATCH p = ANY SHORTEST (a:person)-[:knows]->+(b) RETURN p",
        ),
        (
            "MATCH (a) ((x)-[:knows]->(y)-[:created]->(z))+ (b) RETURN b",
            "MATCH p = ANY SHORTEST (a:person)-[:knows]->+(b) RETURN p",
        ),
        // A one-edge path pattern is advised as its edge.
        (
            "MATCH (a) ((x)-[:knows]->(y))+ (b) RETURN b",
            "MATCH p = ANY SHORTEST (a)-[:knows]->{1,}(b) RETURN p",
        ),
    ] {
        let err = lock
            .traversal()
            .with("repeat.max_loops", 1)
            .gql(query)
            .to_list()
            .unwrap_err();
        let help = err.help().unwrap_or_default();
        assert!(help.contains(search), "{query}: {help}");
        assert!(lock.traversal().gql(search).to_list().is_ok(), "{search}");
    }
}
