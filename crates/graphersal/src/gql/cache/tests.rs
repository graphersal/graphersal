//! The per-thread cache of prepared GQL queries: what is kept, what is not, and that a warm
//! call answers exactly like a cold one. The behaviour across graph changes (indexes, schema,
//! catalog, options, storages, threads) is tested from outside in `tests/all/gql_cache_tests.rs`.

use super::*;
use crate::prelude::*;

fn rows(graph: &TraversalGraph, query: &str, params: &[(&str, ElementProperty)]) -> String {
    match graph
        .traversal()
        .gql_with(query, params.iter().map(|(k, v)| (*k, v.clone())))
        .to_list()
    {
        Ok(rows) => format!("{rows:?}"),
        Err(err) => format!("error: {err}"),
    }
}

fn hits() -> u64 {
    stats::get()[0]
}

#[test]
fn a_repeated_text_is_a_hit_and_answers_the_same() {
    clear();
    let graph = TraversalGraph::tinkerpop_modern();
    let query = "MATCH (p:person {name: $n}) RETURN p.age AS age";
    let cold = rows(&graph, query, &[("n", "marko".into())]);
    assert_eq!(len(), 1);
    let before = hits();
    let warm = rows(&graph, query, &[("n", "marko".into())]);
    assert!(hits() > before);
    assert_eq!(cold, warm);
    assert_eq!(warm, "[{\"age\": 29}]");
    // Another value through the same entry.
    assert_eq!(
        rows(&graph, query, &[("n", "josh".into())]),
        "[{\"age\": 32}]"
    );
    assert_eq!(len(), 1);
}

#[test]
fn a_missing_parameter_after_a_warm_call_fails_like_a_cold_one() {
    let graph = TraversalGraph::tinkerpop_modern();
    let query = "MATCH (p:person) WHERE p.age > $min RETURN p.name AS n";
    clear();
    let cold_error = rows(&graph, query, &[("mni", 1.into())]);
    assert!(cold_error.starts_with("error:"), "{cold_error}");
    assert_eq!(len(), 0, "an error is not cached");
    rows(&graph, query, &[("min", 30.into())]);
    assert_eq!(len(), 1);
    let warm_error = rows(&graph, query, &[("mni", 1.into())]);
    assert_eq!(cold_error, warm_error);
    assert!(warm_error.contains("$min"), "{warm_error}");
}

#[test]
fn errors_calls_and_long_texts_are_not_cached() {
    let graph = TraversalGraph::tinkerpop_modern();
    clear();
    let bad = "MATCH (p) RETRUN p";
    let first = rows(&graph, bad, &[]);
    assert_eq!(first, rows(&graph, bad, &[]));
    assert_eq!(len(), 0);
    let unbound = "MATCH (p) RETURN q";
    let first = rows(&graph, unbound, &[]);
    assert!(first.starts_with("error:"), "{first}");
    assert_eq!(first, rows(&graph, unbound, &[]));
    assert_eq!(len(), 0);
    // A call of a saved query is resolved against the catalog on every call.
    let call = "CALL people.adults(30) YIELD name RETURN name";
    rows(&graph, call, &[]);
    assert_eq!(len(), 0);
    // A text over the cap.
    let long = format!(
        "MATCH (p:person) WHERE {} RETURN p.name AS n",
        vec!["p.age > 1"; MAX_CACHED_TEXT / 8].join(" OR ")
    );
    assert!(long.len() > MAX_CACHED_TEXT);
    let first = rows(&graph, &long, &[]);
    assert_eq!(first, rows(&graph, &long, &[]));
    assert_eq!(len(), 0);
}

#[test]
fn the_cache_starts_over_when_full() {
    let graph = TraversalGraph::tinkerpop_modern();
    clear();
    for i in 0..CACHE_CAPACITY {
        rows(&graph, &format!("RETURN {i} AS x"), &[]);
    }
    assert_eq!(len(), CACHE_CAPACITY);
    rows(&graph, "RETURN 'one more' AS x", &[]);
    assert_eq!(len(), 1);
    assert_eq!(rows(&graph, "RETURN 7 AS x", &[]), "[{\"x\": 7}]");
}

#[test]
fn each_thread_has_its_own_cache() {
    let graph = TraversalGraph::tinkerpop_modern();
    clear();
    let query = "MATCH (p:person) RETURN count(*) AS c";
    let here = rows(&graph, query, &[]);
    assert_eq!(len(), 1);
    let there = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let graph = TraversalGraph::tinkerpop_modern();
                let empty_before = len() == 0;
                (empty_before, rows(&graph, query, &[]), len())
            })
            .join()
            .unwrap()
    });
    assert_eq!(there, (true, here, 1));
}
