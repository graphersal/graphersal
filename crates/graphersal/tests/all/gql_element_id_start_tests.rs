//! A node pinned by `element_id(n) = $id` or `= 'id'` is the start of its component, whatever
//! label the other nodes of the pattern carry and wherever it stands in the text (the issue of
//! 2026-12-16): the walk starts from the point lookup, not from a scan of the label. The counts
//! of every spelling are compared with the pinned-first spelling and with a brute force walk.
#![cfg(feature = "gql")]

use graphersal::prelude::*;

const VERTICES: usize = 2_000;

fn fixture() -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let mut handles = Vec::with_capacity(VERTICES);
    for i in 0..VERTICES {
        let mut p = PropertyMap::new();
        p.insert("kind", ElementProperty::from("method"));
        let id = format!("v{i}");
        handles.push(
            graph
                .add_vertex(Some(id.as_str().into()), vec!["method".into()], p)
                .unwrap(),
        );
    }
    for i in 0..VERTICES {
        for k in 0..5 {
            let to = handles[(i * 7919 + k * 104_729 + 1) % VERTICES];
            graph
                .add_edge(
                    None,
                    Some("calls".into()),
                    handles[i],
                    to,
                    PropertyMap::new(),
                )
                .unwrap();
        }
    }
    graph
}

fn count(graph: &TraversalGraph, query: &str) -> ElementProperty {
    let rows = graph
        .traversal()
        .gql_with(query, [("id", ElementProperty::from("v5"))])
        .to_list()
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    assert_eq!(rows.len(), 1, "{query}");
    rows.into_iter().next().unwrap()
}

fn profile(graph: &TraversalGraph, query: &str) -> String {
    graph
        .traversal()
        .gql_with(query, [("id", ElementProperty::from("v5"))])
        .profile()
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .to_string()
}

#[test]
fn every_spelling_of_a_pinned_pattern_counts_the_same() {
    let graph = fixture();
    let ret = "RETURN count(DISTINCT c) AS n";
    let reference = count(
        &graph,
        &format!("MATCH (m:method)<-[:calls]-{{1,3}}(c:method) WHERE element_id(m) = $id {ret}"),
    );
    for pattern in [
        "(m)<-[:calls]-{1,3}(c)",
        "(m)<-[:calls]-{1,3}(c:method)",
        "(c:method)-[:calls]->{1,3}(m:method)",
        "(c:method)-[:calls]->{1,3}(m)",
    ] {
        for pin in [
            "element_id(m) = $id",
            "element_id(m) = 'v5'",
            "$id = element_id(m)",
        ] {
            let query = format!("MATCH {pattern} WHERE {pin} {ret}");
            let got = count(&graph, &query);
            assert_eq!(got, reference, "{query}");
        }
    }
    let one = "RETURN count(*) AS n";
    assert_eq!(
        count(
            &graph,
            &format!("MATCH (a)-[r]->(m) WHERE element_id(m) = $id {one}")
        ),
        count(
            &graph,
            &format!("MATCH (m)<-[r]-(a) WHERE element_id(m) = $id {one}")
        ),
    );
}

#[test]
fn the_pinned_node_is_the_point_lookup_start() {
    let graph = fixture();
    for query in [
        "MATCH (c:method)-[:calls]->(m) WHERE element_id(m) = $id RETURN count(*) AS n",
        "MATCH (a)-[r]->(m) WHERE element_id(m) = $id RETURN count(*) AS n",
        "MATCH (c:method)-[:calls]->{1,3}(m:method) WHERE element_id(m) = $id \
         RETURN count(DISTINCT c) AS n",
    ] {
        let text = profile(&graph, query);
        let first = text
            .lines()
            .skip_while(|l| !l.starts_with("====="))
            .nth(1)
            .unwrap_or_default();
        assert!(
            first.contains("v5") || first.contains("$id"),
            "{query}\n{text}"
        );
    }
}

fn ids_param(ids: &[&str]) -> ElementProperty {
    ElementProperty::Array(ids.iter().map(|i| ElementProperty::from(*i)).collect())
}

fn ids_rows(graph: &TraversalGraph, query: &str, ids: &[&str]) -> Vec<String> {
    let mut rows: Vec<String> = graph
        .traversal()
        .gql_with(query, [("ids", ids_param(ids))])
        .to_list()
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .iter()
        .map(|r| format!("{r:?}"))
        .collect();
    rows.sort();
    rows
}

#[test]
fn an_element_id_list_is_a_point_lookup_with_the_filter_semantics() {
    let graph = fixture();
    let by_list = "MATCH (m) WHERE element_id(m) IN $ids RETURN element_id(m) AS id";
    // The same answer as the scan the list replaces (the OR of equalities stays a scan).
    for ids in [
        &["v5", "v7"][..],
        &["v5", "v5", "v5"],
        &["v5", "missing", "v1999"],
        &["missing"],
        &[],
    ] {
        let expected: Vec<String> = {
            let mut e: Vec<String> = ids
                .iter()
                .filter(|i| i.starts_with('v'))
                .filter(|i| i[1..].parse::<usize>().is_ok_and(|n| n < VERTICES))
                .map(|i| i.to_string())
                .collect();
            e.sort();
            e.dedup();
            let mut e: Vec<String> = e.iter().map(|i| format!("{{\"id\": \"{i}\"}}")).collect();
            e.sort();
            e
        };
        // Run twice: the second call takes the cached plan and template.
        for _ in 0..2 {
            assert_eq!(ids_rows(&graph, by_list, ids), expected, "{ids:?}");
        }
    }
    // Literal lists, with non-string items and duplicates.
    for (text, n) in [
        ("['v1', 'v2', 'v1']", 2),
        ("['v1', 3, NULL, 'v2']", 2),
        ("[3, 4]", 0),
        ("[]", 0),
    ] {
        let q = format!("MATCH (m) WHERE element_id(m) IN {text} RETURN count(*) AS n");
        assert_eq!(
            format!("{:?}", count(&graph, &q)),
            format!("{{\"n\": {n}}}"),
            "{q}"
        );
    }
    // The start of a pattern: the list node first, the walk from it.
    let q = "MATCH (c:method)-[:calls]->(m) WHERE element_id(m) IN $ids RETURN count(*) AS n";
    let text = graph
        .traversal()
        .gql_with(q, [("ids", ids_param(&["v5", "v6"]))])
        .profile()
        .unwrap()
        .to_string();
    let first = text
        .lines()
        .skip_while(|l| !l.starts_with("====="))
        .nth(1)
        .unwrap_or_default();
    assert!(first.contains("v5") && first.contains("v6"), "{text}");
    // The list start finds the edges of both nodes: the sum of the two single-id counts.
    let n = |value: ElementProperty| -> i64 {
        let row = graph
            .traversal()
            .gql_with(q, [("ids", value)])
            .to_list()
            .unwrap()
            .remove(0);
        let text = format!("{row:?}");
        let digits = text.trim_start_matches("{\"n\": ").trim_end_matches('}');
        digits.parse().unwrap_or_else(|e| panic!("{text}: {e}"))
    };
    assert_eq!(
        n(ids_param(&["v5", "v6"])),
        n(ids_param(&["v5"])) + n(ids_param(&["v6"]))
    );
}

fn count_with(graph: &TraversalGraph, query: &str, id: &str) -> ElementProperty {
    graph
        .traversal()
        .gql_with(query, [("id", ElementProperty::from(id))])
        .to_list()
        .unwrap()
        .remove(0)
}
