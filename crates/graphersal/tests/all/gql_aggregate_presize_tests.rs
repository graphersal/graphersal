//! `gql:aggregate` with many groups (perf wave 3 E7, E5 follow-up): the group map is pre-sized
//! when the run expects many rows whose keys hardly repeat (the paged start's estimate from
//! the scan's size, or the whole input of a run that is not paged), a group with one key and
//! one aggregate allocates nothing of its own, and the results buffer of the output is reused.
//! None of it may change a row or the order of the rows (the order the groups first arrived).
//!
//! Each query runs on a `TraversalGraph` (paged: pages of 16 384 scanned persons), on the
//! forwarding storage (no paging: the source runs at once and the aggregation gets it in
//! pieces), with the degree rewrite off (one row per edge instead of one per person, so other
//! estimates) and under `bulk.one`; every form gives the same rows in the same order. Small
//! and empty inputs and inputs whose keys repeat (no pre-sizing) are covered too.
#![cfg(feature = "gql")]

use graphersal::prelude::*;
use graphersal::storage::{GraphError, GraphStorage, Transactional};

use crate::forwarding::Forwarding;

/// `n` persons with `id` i, `city` "c<i % 7>" and `age` i % 50, in id order; person i KNOWS the
/// next `i % 4` persons (wrapping), so its out-degree is `i % 4`.
fn persons(n: i64) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    graph
        .transaction(|g| -> Result<(), GraphError> {
            let mut ids = Vec::new();
            for i in 0..n {
                let properties = PropertyMap::from([
                    ("id", ElementProperty::from(i)),
                    ("city", ElementProperty::from(format!("c{}", i % 7))),
                    ("age", ElementProperty::from(i % 50)),
                ]);
                ids.push(g.insert_vertex(None, vec!["Person".into()], properties)?);
            }
            for i in 0..n {
                for k in 1..=(i % 4) {
                    let to = ids[((i + k) % n) as usize];
                    g.insert_edge(
                        None,
                        Some("KNOWS".into()),
                        ids[i as usize],
                        to,
                        PropertyMap::default(),
                    )?;
                }
            }
            Ok(())
        })
        .unwrap();
    graph
}

/// The rows of `query` on `storage` with the source options `options` (`with(key, value)`
/// pairs), in order, as text; or the error text.
fn rows<S: GraphStorage>(storage: &S, query: &str, options: &[(&str, Value)]) -> Vec<String> {
    let mut source = GraphTraversalSource::new(storage);
    for (key, value) in options {
        source = match value {
            Value::Flag(flag) => source.with(*key, *flag),
            Value::Rules(rules) => source.with(*key, rules.clone()),
        };
    }
    match source.gql(query).to_list() {
        Ok(rows) => rows.iter().map(|r| format!("{r:?}")).collect(),
        Err(err) => vec![format!("error: {err}")],
    }
}

#[derive(Clone)]
enum Value {
    Flag(bool),
    Rules(Vec<&'static str>),
}

const QUERIES: &[&str] = &[
    // One group per person with an edge (the degree rewrite feeds it one row per person).
    "MATCH (p:Person)-[:KNOWS]->() RETURN p.id AS id, count(*) AS d",
    "MATCH (p:Person)-[:KNOWS]->() RETURN p.id AS id, count(*) AS d ORDER BY d DESC, id LIMIT 10",
    "MATCH (p:Person)-[:KNOWS]->() WITH p, count(*) AS d RETURN p.id AS id, d",
    // One group per person, several keys and aggregates.
    "MATCH (p:Person)-[:KNOWS]->(q) RETURN p.id AS id, p.city AS c, count(*) AS n, \
     sum(q.age) AS s, min(q.id) AS lo, collect(q.id) AS qs",
    "MATCH (p:Person) RETURN p.id AS id, p AS node, count(*) AS n",
    // Bulk from a 2-hop walk.
    "MATCH (p:Person)-[:KNOWS]->()-[:KNOWS]->(f) RETURN p.id AS id, count(*) AS paths",
    // Keys that repeat: few groups, never pre-sized.
    "MATCH (p:Person) RETURN p.city AS c, count(*) AS n, avg(p.age) AS a",
    "MATCH (p:Person)-[:KNOWS]->(q) RETURN p.age AS a, q.city AS c, count(*) AS n",
    // Unique for the first rows, repeating later (the estimate overshoots, rows unchanged).
    "MATCH (p:Person) RETURN p.id % 3000 AS k, count(*) AS n",
    // No key.
    "MATCH (p:Person)-[:KNOWS]->() RETURN count(*) AS n, count(DISTINCT p) AS d",
    // A barrier before the aggregation: the whole input at once (`process`).
    "MATCH (p:Person) WITH p ORDER BY p.id DESC RETURN p.id AS id, p.city AS c, count(*) AS n",
];

fn forms() -> Vec<Vec<(&'static str, Value)>> {
    vec![
        vec![],
        vec![("optimizer.disabled", Value::Rules(vec!["degree_count"]))],
        vec![("bulk.one", Value::Flag(true))],
    ]
}

fn same_everywhere(n: i64) {
    let graph = persons(n);
    let forwarding = Forwarding::new(persons(n));
    for query in QUERIES {
        let expected = rows(&graph, query, &[]);
        for form in forms() {
            let names: Vec<&str> = form.iter().map(|(k, _)| *k).collect();
            assert_eq!(rows(&graph, query, &form), expected, "{query} {names:?}");
        }
        assert_eq!(
            rows(&forwarding, query, &[]),
            expected,
            "{query} (forwarding)"
        );
    }
}

#[test]
fn many_groups_keep_their_rows_and_order() {
    same_everywhere(40_000);
}

#[test]
fn small_and_empty_inputs_keep_their_rows_and_order() {
    for n in [0, 1, 2, 5, 1023, 1024, 1025, 3000] {
        same_everywhere(n);
    }
}

#[test]
fn the_degrees_are_exact_in_scan_order() {
    let n = 40_000;
    let graph = persons(n);
    let got = rows(
        &graph,
        "MATCH (p:Person)-[:KNOWS]->() RETURN p.id AS id, count(*) AS d",
        &[],
    );
    let expected: Vec<i64> = (0..n).filter(|i| i % 4 != 0).collect();
    assert_eq!(got.len(), expected.len());
    for (row, i) in got.iter().zip(&expected) {
        assert_eq!(
            row,
            &format!(r#"{{"id": {i}, "d": {}}}"#, i % 4),
            "person {i}"
        );
    }
}

#[test]
fn a_small_memory_limit_still_answers_or_fails_as_before() {
    // Pre-sizing never reserves past what the run may still use: under a limit the
    // groups fit in, the rows are the same; under one they do not, the same limit error.
    let graph = persons(20_000);
    let query = "MATCH (p:Person)-[:KNOWS]->() RETURN p.id AS id, count(*) AS d";
    let expected = rows(&graph, query, &[]);
    for limit in [4_000_000_i64, 16_000_000] {
        let got = GraphTraversalSource::new(&graph)
            .with("traversal.max_materialized_bytes", limit)
            .gql(query)
            .to_list();
        match got {
            Ok(rows) => {
                let text: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
                assert_eq!(text, expected, "limit {limit}");
            }
            Err(err) => {
                let text = err.to_string();
                assert!(
                    text.contains("max_materialized_bytes"),
                    "limit {limit}: {text}"
                );
            }
        }
    }
}
