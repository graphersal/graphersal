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
fn a_full_cache_evicts_the_least_recently_used_text() {
    let graph = TraversalGraph::tinkerpop_modern();
    clear();
    for i in 0..CACHE_CAPACITY {
        rows(&graph, &format!("RETURN {i} AS x"), &[]);
    }
    assert_eq!(len(), CACHE_CAPACITY);
    // The first text is used again: it is the hot one now, the second is the oldest.
    let before = hits();
    rows(&graph, "RETURN 0 AS x", &[]);
    assert_eq!(hits() - before, 1);
    rows(&graph, "RETURN 'one more' AS x", &[]);
    assert_eq!(len(), CACHE_CAPACITY, "one text left, the others stay");
    let before = hits();
    rows(&graph, "RETURN 0 AS x", &[]);
    assert_eq!(hits() - before, 1, "the hot text survived");
    let before = hits();
    assert_eq!(rows(&graph, "RETURN 1 AS x", &[]), "[{\"x\": 1}]");
    assert_eq!(
        hits() - before,
        0,
        "the oldest text was evicted and is prepared again"
    );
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

fn plans() -> u64 {
    stats::get()[2]
}

fn person_name_index(graph: &mut TraversalGraph) {
    graph
        .traversal_mut()
        .create_index(
            "person_name",
            crate::graph::PropertyIndexDefinition::new(
                crate::ElementKind::Vertex,
                "person",
                "name",
            ),
        )
        .unwrap();
}

/// The plan the planner makes now for the cached binding of `query` on `graph`.
fn fresh_plan(graph: &TraversalGraph, query: &str) -> crate::gql::plan::LogicalPlan {
    let prepared = get(query).expect("cached");
    let facts = crate::gql::planner::StorageFacts::from_storage(graph).unwrap();
    crate::gql::planner::plan(&prepared.bound, &facts, None)
}

fn cached_plan(graph: &TraversalGraph, query: &str) -> crate::gql::plan::LogicalPlan {
    let prepared = get(query).expect("cached");
    let facts = crate::gql::planner::StorageFacts::from_storage(graph).unwrap();
    prepared.plan(&facts).plan.clone()
}

#[test]
fn a_plan_decided_by_levels_is_kept_across_writes() {
    clear();
    let mut graph = TraversalGraph::tinkerpop_modern();
    person_name_index(&mut graph);
    let query = "MATCH (p:person {name: $n})-[:knows]->(f) RETURN f.name AS f";
    let marko = || rows(&graph, query, &[("n", "marko".into())]);
    let first = marko();
    let planned = plans();
    let facts = get(query).unwrap().planned_facts();
    assert!(
        facts
            .iter()
            .all(|f| f.starts_with("VertexIndex") || f.starts_with("AnyLabel")),
        "only index questions decided: {facts:?}"
    );
    for i in 0..5 {
        graph
            .traversal_mut()
            .add_v("person")
            .property("name", format!("p{i}"))
            .iterate()
            .unwrap();
    }
    assert_eq!(rows(&graph, query, &[("n", "marko".into())]), first);
    assert_eq!(plans(), planned, "no new plan after writes");
    graph.traversal_mut().drop_index("person_name").unwrap();
    assert_eq!(rows(&graph, query, &[("n", "marko".into())]), first);
    assert_eq!(plans(), planned + 1, "planned again without the index");
    assert_eq!(cached_plan(&graph, query), fresh_plan(&graph, query));
}

#[test]
fn a_plan_decided_by_label_counts_is_planned_again_when_they_change() {
    clear();
    let mut graph = TraversalGraph::new();
    let add = |graph: &mut TraversalGraph, label: &str, count: usize| {
        for _ in 0..count {
            graph.traversal_mut().add_v(label).iterate().unwrap();
        }
    };
    add(&mut graph, "A", 2);
    add(&mut graph, "B", 5);
    let query = "MATCH (a:A), (b:B) RETURN count(*) AS c";
    rows(&graph, query, &[]);
    let facts = get(query).unwrap().planned_facts();
    assert!(
        facts.iter().any(|f| f.starts_with("VertexLabelCount")),
        "{facts:?}"
    );
    let a_first = cached_plan(&graph, query);
    let planned = plans();
    rows(&graph, query, &[]);
    assert_eq!(plans(), planned, "unchanged counts: kept");
    add(&mut graph, "A", 10);
    assert_eq!(rows(&graph, query, &[]), "[{\"c\": 60}]");
    assert_eq!(plans(), planned + 1);
    let b_first = cached_plan(&graph, query);
    assert_ne!(a_first, b_first);
    assert_eq!(b_first, fresh_plan(&graph, query));
}

#[test]
fn graphs_with_different_facts_on_one_thread_get_their_own_plans() {
    clear();
    let plain = TraversalGraph::tinkerpop_modern();
    let mut indexed = TraversalGraph::tinkerpop_modern();
    person_name_index(&mut indexed);
    let query = "MATCH (p:person {name: $n}) RETURN p.age AS age";
    for _ in 0..3 {
        assert_eq!(
            rows(&plain, query, &[("n", "vadas".into())]),
            "[{\"age\": 27}]"
        );
        assert_eq!(cached_plan(&plain, query), fresh_plan(&plain, query));
        assert_eq!(
            rows(&indexed, query, &[("n", "vadas".into())]),
            "[{\"age\": 27}]"
        );
        assert_eq!(cached_plan(&indexed, query), fresh_plan(&indexed, query));
    }
    assert_eq!(len(), 1);
}

#[test]
fn graphs_planned_alternately_keep_both_plans() {
    clear();
    let plain = TraversalGraph::tinkerpop_modern();
    let mut indexed = TraversalGraph::tinkerpop_modern();
    person_name_index(&mut indexed);
    let query = "MATCH (p:person {name: $n}) RETURN p.age AS age";
    let both = || {
        rows(&plain, query, &[("n", "vadas".into())]);
        rows(&indexed, query, &[("n", "vadas".into())]);
    };
    both();
    let planned = plans();
    for _ in 0..3 {
        both();
    }
    assert_eq!(plans(), planned, "each graph keeps its plan");
    assert_eq!(cached_plan(&plain, query), fresh_plan(&plain, query));
    assert_eq!(cached_plan(&indexed, query), fresh_plan(&indexed, query));
}

/// A saved GQL query is planned once per thread: a read-only one is not lowered again to
/// classify it, and a writing one, classified on an empty scratch graph before it runs on the
/// real graph, keeps the plan of each.
#[cfg(feature = "script")]
#[test]
fn a_saved_gql_query_is_planned_once_per_thread() {
    clear();
    let graph = std::sync::Arc::new(GraphSource::tinkerpop_modern());
    let eval = |script: &str| crate::script::eval_value(graph.clone(), script).unwrap();
    let _ = eval(r#"g.create_index(#{label: "person", key: "name"})"#);
    let _ = eval(
        r#"g.define_query(#{name: "age_of", language: "gql", params: #{n: "string"},
           body: "MATCH (p:person {name: $n}) RETURN p.age AS age"})"#,
    );
    let _ = eval(
        r#"g.define_query(#{name: "set_age", language: "gql", params: #{n: "string", a: "integer"},
           body: "MATCH (p:person {name: $n}) SET p.age = $a"})"#,
    );
    let calls = || {
        let age = eval(r#"g.query("age_of", #{n: "vadas"}).to_list()"#);
        assert_eq!(format!("{age:?}"), "[#{\"age\": 27}]");
        let _ = eval(r#"g.query("set_age", #{n: "josh", a: 33}).to_list()"#);
    };
    calls();
    let planned = plans();
    for _ in 0..3 {
        calls();
    }
    assert_eq!(plans(), planned, "no plan after the first calls");
}
