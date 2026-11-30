//! A GQL root scan with an `element_id(n) = e` equality to a string constant or a string
//! `$parameter` is a point lookup (`has_id()` folded into `v("id")` by `has_id_pushdown`); its
//! rows equal those of the plain scan with the condition (GQL `=`), for an existing, a missing
//! and a removed id; any other value keeps the scan.
#![cfg(feature = "gql")]

use graphersal::prelude::*;

fn graph() -> TraversalGraph {
    let mut graph = TraversalGraph::tinkerpop_modern();
    // A removed vertex: its id finds nothing.
    graph
        .traversal_mut()
        .gql("MATCH (n {name: 'peter'}) DETACH DELETE n")
        .iterate()
        .unwrap();
    graph
}

fn names(graph: &TraversalGraph, query: &str, params: &[(&str, ElementProperty)]) -> Vec<String> {
    let mut found: Vec<String> = graph
        .traversal()
        .gql_with(query, params.iter().cloned())
        .to_list()
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .iter()
        .map(|row| format!("{row:?}"))
        .collect();
    found.sort();
    found
}

fn profile(graph: &TraversalGraph, query: &str, params: &[(&str, ElementProperty)]) -> String {
    graph
        .traversal()
        .gql_with(query, params.iter().cloned())
        .profile()
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .to_string()
}

#[test]
fn an_id_equality_on_a_root_scan_is_a_point_lookup_with_the_same_rows() {
    let graph = graph();
    // "6" was peter (removed), "99" never existed, "3" is a software vertex.
    for id in ["1", "3", "6", "99", ""] {
        let value = [("x", ElementProperty::from(id))];
        // The plain scan: the same condition written so it is no lookup form.
        let scan = names(
            &graph,
            "MATCH (n) WHERE NOT element_id(n) <> $x RETURN n.name AS name",
            &value,
        );
        for query in [
            "MATCH (n) WHERE element_id(n) = $x RETURN n.name AS name",
            "MATCH (n WHERE element_id(n) = $x) RETURN n.name AS name",
            "MATCH (n) WHERE $x = element_id(n) RETURN n.name AS name",
        ] {
            assert_eq!(names(&graph, query, &value), scan, "{query} with {id:?}");
            let text = profile(&graph, query, &value);
            assert!(text.contains(&format!("v(\"{id}\")")), "{query}:\n{text}");
        }
        let constant = format!("MATCH (n) WHERE element_id(n) = '{id}' RETURN n.name AS name");
        assert_eq!(names(&graph, &constant, &[]), scan, "{constant}");
        assert!(profile(&graph, &constant, &[]).contains(&format!("v(\"{id}\")")));
    }
    // With a label and more conditions: the lookup, then the filters.
    let query = "MATCH (n:person) WHERE element_id(n) = '1' AND n.age > 20 RETURN n.name AS name";
    assert_eq!(names(&graph, query, &[]).len(), 1);
    let text = profile(&graph, query, &[]);
    assert!(
        text.contains("v(ids: [\"1\"], labels: [\"person\"])"),
        "{text}"
    );
    let query = "MATCH (n:software) WHERE element_id(n) = '1' RETURN n.name AS name";
    assert!(names(&graph, query, &[]).is_empty());
}

#[test]
fn a_non_string_id_keeps_the_scan_and_its_semantics() {
    let graph = graph();
    // GQL `=` of a string and an integer is FALSE: no row, and no lookup.
    for value in [
        ElementProperty::from(1_i64),
        ElementProperty::from(1.0_f64),
        ElementProperty::Null,
    ] {
        let params = [("x", value.clone())];
        let query = "MATCH (n) WHERE element_id(n) = $x RETURN n.name AS name";
        assert!(names(&graph, query, &params).is_empty(), "{value:?}");
        let text = profile(&graph, query, &params);
        assert!(
            text.contains("gql:filter(\"element_id(n) = $x\")"),
            "{text}"
        );
        assert!(!text.contains("v(\"1\")"), "{text}");
    }
    let query = "MATCH (n) WHERE element_id(n) = 1 RETURN n.name AS name";
    assert!(names(&graph, query, &[]).is_empty());
}

#[test]
fn edge_ids_and_later_components_are_unchanged() {
    let graph = graph();
    // An edge id equality: the root scan is a vertex scan, no lookup; the rows are the scan's.
    let query = "MATCH (a)-[e]->(b) WHERE element_id(e) = '2' RETURN a.name AS a, b.name AS b";
    let scan = "MATCH (a)-[e]->(b) WHERE NOT element_id(e) <> '2' RETURN a.name AS a, b.name AS b";
    assert_eq!(names(&graph, query, &[]), names(&graph, scan, &[]));
    assert_eq!(names(&graph, query, &[]).len(), 1);
    // A second component keeps its gql:lookup.
    let query = "MATCH (a), (b) WHERE element_id(a) = '1' AND element_id(b) = '2' \
                 RETURN a.name AS a, b.name AS b";
    assert_eq!(names(&graph, query, &[]).len(), 1);
    let text = profile(&graph, query, &[]);
    assert!(text.contains("v(\"1\")"), "{text}");
    assert!(text.contains("gql:lookup("), "{text}");
}
