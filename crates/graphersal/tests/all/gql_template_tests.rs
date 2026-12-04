//! The lowered query kept with a cached GQL plan (perf wave 3 E3): a call that finds a kept
//! template only fills in its parameter values. Seen from outside: a warm call (this thread,
//! after calls with other values of every kind) answers exactly like a cold call (a fresh
//! thread, an empty cache), rows or error text and the plan in `.profile()`, for parameters
//! of every type in every place a query reads them; and the query statistics count a warm call
//! under the key a cold call renders from its plan.
//!
//! The counters (lowered or instantiated) are tested inside the crate
//! (`src/gql/cache/template_tests.rs`); the cache across graph changes in `gql_cache_tests.rs`.
#![cfg(feature = "gql")]

use std::sync::Arc;

use graphersal::catalog::{
    Definition, GQL_QUERY_DIALECT, PropertyIndexDefinition, QueryDefinition,
};
use graphersal::prelude::*;
use graphersal::storage::{ElementKind, Graph, GraphStorage};
use graphersal::workload::{Channel, SeriesKind, WorkloadLevel, WorkloadStats};

type Params = Vec<(&'static str, ElementProperty)>;

/// The rows of `query`, sorted, or the error text.
fn rows<S: GraphStorage>(graph: &Graph<S>, query: &str, params: &Params) -> String {
    let lock = graph.read();
    let result = GraphTraversalSource::new(&*lock)
        .gql_with(query, params.iter().cloned())
        .to_list();
    match result {
        Ok(rows) => {
            let mut text: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
            text.sort();
            text.join("; ")
        }
        Err(err) => format!("error: {err}"),
    }
}

/// The steps of the plan of `query` (names and arguments, no counts or times), or the error
/// text.
fn steps<S: GraphStorage>(graph: &Graph<S>, query: &str, params: &Params) -> String {
    let lock = graph.read();
    let profile = GraphTraversalSource::new(&*lock)
        .gql_with(query, params.iter().cloned())
        .profile();
    match profile {
        Ok(profile) => profile
            .to_string()
            .lines()
            .skip_while(|line| !line.starts_with("====="))
            .skip(1)
            .take_while(|line| !line.starts_with("====="))
            .filter(|line| !line.trim_start().starts_with('[') && !line.contains("TOTAL:"))
            .map(|line| {
                let step = line.trim_start();
                step[..step.find("  ").unwrap_or(step.len())].to_string()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Err(err) => format!("error: {err}"),
    }
}

/// Rows and plan of `query` on this thread.
fn here<S: GraphStorage>(graph: &Graph<S>, query: &str, params: &Params) -> (String, String) {
    (rows(graph, query, params), steps(graph, query, params))
}

/// Rows and plan of `query` on a fresh thread (an empty cache).
fn cold<S: GraphStorage + Sync>(
    graph: &Graph<S>,
    query: &str,
    params: &Params,
) -> (String, String) {
    std::thread::scope(|scope| {
        scope
            .spawn(|| here(graph, query, params))
            .join()
            .expect("the cold run")
    })
}

/// A parameter value of every kind a caller can pass, in an order that switches kinds.
fn values() -> Vec<ElementProperty> {
    vec![
        29.into(),
        27.into(),
        "marko".into(),
        (-1).into(),
        0.into(),
        "".into(),
        29.0.into(),
        0.5.into(),
        f64::NAN.into(),
        f64::INFINITY.into(),
        1e-9.into(),
        "ma.*".into(),
        "(".into(),
        true.into(),
        false.into(),
        ElementProperty::Null,
        vec![29, 32].into(),
        vec!["marko", "josh"].into(),
        ElementProperty::Array(vec![29.into(), ElementProperty::Null]),
        ElementProperty::Array(Vec::new()),
        ElementProperty::Array(vec![vec![1].into()]),
        ElementProperty::from_entries([("a".into(), 1.into())]),
        ElementProperty::Uuid(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef),
        "1".into(),
        "4".into(),
        32.into(),
    ]
}

/// The queries: a parameter in every place a query reads one.
const QUERIES: &[&str] = &[
    // pushed comparisons, on nodes and edges
    "MATCH (p:person {age: $x}) RETURN p.name AS name",
    "MATCH (p:person) WHERE p.age > $x RETURN p.name AS name",
    "MATCH (p) WHERE p.name STARTS WITH $x RETURN p.name AS name",
    "MATCH (p) WHERE p.name =~ $x RETURN p.name AS name",
    "MATCH (p:person) WHERE p.age IN $x RETURN p.name AS name",
    "MATCH (a:person)-[k:knows]->(b) WHERE k.weight >= $x RETURN b.name AS name",
    "MATCH ()-[k:knows]->() WHERE k.weight > $x RETURN count(k) AS c",
    // a point lookup by id, a correlated lookup
    "MATCH (p) WHERE element_id(p) = $x RETURN p.name AS name",
    "MATCH (p:person {name: 'marko'}), (q:person {age: p.age + $x}) RETURN q.name AS name",
    // read by the lowering itself
    "MATCH (p:person) RETURN p.name AS name ORDER BY name LIMIT $x",
    "MATCH (p:person) RETURN p.name AS name ORDER BY name SKIP $x",
    "MATCH (p:person) WHERE $x RETURN count(p) AS c",
    "RETURN [$x, 1] AS l, {k: $x} AS m",
    // slots in expressions
    "RETURN $x AS v",
    "UNWIND $x AS i RETURN i",
    "MATCH (p:person) RETURN p.name AS name, CASE WHEN p.age > $x THEN 'old' ELSE 'young' END AS band",
    "MATCH (p:person) RETURN p.name AS name, [a IN [p.age, $x] WHERE a IS NOT NULL | a] AS ages",
    "MATCH (p:person) RETURN sum(p.age * $x) AS s",
    "MATCH (p:person) RETURN p.name AS name ORDER BY p.age * $x, name",
    "MATCH (p:person) OPTIONAL MATCH (p)-[:knows]->(f {age: $x}) RETURN p.name AS name, f.name AS friend",
    "MATCH (p:person) WHERE p.name = $x OR p.age = $x RETURN p.name AS name",
    "MATCH (p:person) RETURN coalesce($x, p.name) AS v",
    "MATCH (p:person) WHERE EXISTS { MATCH (p)-[:created]->(s) WHERE s.lang = $x } RETURN p.name AS name",
    "MATCH (p:person) RETURN p.name AS name, COUNT { MATCH (p)-[:knows]->(f) WHERE f.age > $x } AS c",
    "MATCH (p:person) WITH p, $x AS x WHERE p.age > x RETURN p.name AS name",
    "MATCH (p:person) RETURN p.name AS name UNION RETURN $x AS name",
];

/// Every query with every value, warm against cold, on `graph`.
fn every_value_warm_like_cold(graph: &Graph) {
    for query in QUERIES {
        for value in values() {
            let params: Params = vec![("x", value.clone())];
            let warm = here(graph, query, &params);
            assert_eq!(warm, cold(graph, query, &params), "{query} with {value:?}");
        }
    }
}

#[test]
fn parameters_of_every_kind_answer_warm_like_cold() {
    every_value_warm_like_cold(&GraphSource::tinkerpop_modern());
}

#[test]
fn parameters_of_every_kind_answer_warm_like_cold_with_indexes() {
    let graph = GraphSource::tinkerpop_modern();
    for (name, key) in [("person_age", "age"), ("person_name", "name")] {
        graph
            .write()
            .traversal_mut()
            .create_index(
                name,
                PropertyIndexDefinition::new(ElementKind::Vertex, "person", key),
            )
            .unwrap();
    }
    every_value_warm_like_cold(&graph);
}

#[test]
fn two_parameters_switch_independently() {
    let graph = GraphSource::tinkerpop_modern();
    let query = "MATCH (p:person) WHERE p.age > $min AND p.name STARTS WITH $prefix \
                 RETURN p.name AS name ORDER BY name LIMIT $n";
    for min in [ElementProperty::from(20), ElementProperty::Null, "a".into()] {
        for prefix in [ElementProperty::from("j"), 1.into(), "".into()] {
            for n in [ElementProperty::from(1), 3.into(), (-1).into()] {
                let params: Params = vec![
                    ("min", min.clone()),
                    ("prefix", prefix.clone()),
                    ("n", n.clone()),
                ];
                let warm = here(&graph, query, &params);
                assert_eq!(warm, cold(&graph, query, &params), "{params:?}");
            }
        }
    }
}

/// The rows a writing `query` returns on a fresh modern graph and what it wrote (the `t`
/// nodes and the `person` properties).
fn written(query: &str, params: &Params) -> (String, String) {
    let graph = GraphSource::tinkerpop_modern();
    let returned = {
        let result = graph
            .write()
            .traversal_mut()
            .gql_with(query, params.iter().cloned())
            .to_list();
        match result {
            Ok(rows) => format!("{rows:?}"),
            Err(err) => format!("error: {err}"),
        }
    };
    let state = rows(
        &graph,
        "MATCH (n) RETURN labels(n) AS l, properties(n) AS p",
        &Vec::new(),
    );
    (returned, state)
}

#[test]
fn writes_with_parameters_answer_warm_like_cold() {
    let queries = [
        "INSERT (:t {v: $x})",
        "INSERT (:t {v: $x}) RETURN 1 AS one",
        "MERGE (n:person {name: $x}) ON CREATE SET n.made = true RETURN n.name AS name",
        "MATCH (p:person {name: 'marko'}) SET p.tag = $x RETURN p.tag AS tag",
        "UNWIND $x AS v INSERT (:t {v: v})",
        "MATCH (p:person) WHERE p.age > $x DETACH DELETE p",
    ];
    for query in queries {
        let (returned, _) = written(query, &vec![("x", ElementProperty::from(30))]);
        assert!(!returned.starts_with("error"), "{query}: {returned}");
        for value in values() {
            let params: Params = vec![("x", value.clone())];
            let warm = written(query, &params);
            let cold = std::thread::scope(|scope| {
                scope
                    .spawn(|| written(query, &params))
                    .join()
                    .expect("the cold run")
            });
            assert_eq!(warm, cold, "{query} with {value:?}");
        }
    }
}

#[test]
fn schema_index_catalog_and_option_changes_between_warm_calls_apply() {
    let graph = GraphSource::tinkerpop_modern();
    let query = "MATCH (p:person {name: $n}) RETURN p.age AS age";
    let marko: Params = vec![("n", "marko".into())];
    let josh: Params = vec![("n", "josh".into())];
    let warm = |params: &Params| {
        let warm = here(&graph, query, params);
        assert_eq!(warm, cold(&graph, query, params), "{params:?}");
        warm
    };
    let (_, plain) = warm(&marko);
    // An index created between calls: a new plan.
    graph
        .write()
        .traversal_mut()
        .create_index(
            "person_name",
            PropertyIndexDefinition::new(ElementKind::Vertex, "person", "name"),
        )
        .unwrap();
    let (rows_indexed, indexed) = warm(&josh);
    assert!(indexed.contains("[index:"), "{indexed}");
    assert_eq!(rows_indexed, rows(&graph, query, &josh));
    // A schema set between warm writes: the warm write is refused like a cold one.
    let insert = "INSERT (:person {name: $n, score: $a}) RETURN 1 AS one";
    let write = |graph: &Graph, a: ElementProperty| {
        graph
            .write()
            .traversal_mut()
            .gql_with(insert, [("n", ElementProperty::from("zoe")), ("a", a)])
            .to_list()
            .map_err(|e| e.to_string())
    };
    write(&graph, 1.5.into()).unwrap();
    graph
        .write()
        .set_schema(
            GraphSchema::from_json(
                r#"{"mode": "open",
                  "vertices": {"person": {"schema": {"type": "object", "properties": {
                      "score": {"type": "number"}}}}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
    let warm_refused = write(&graph, "not a number".into()).unwrap_err();
    let cold_refused = std::thread::scope(|scope| {
        scope
            .spawn(|| write(&graph, "not a number".into()).unwrap_err())
            .join()
            .expect("the cold run")
    });
    assert_eq!(warm_refused, cold_refused);
    write(&graph, 40.into()).unwrap();
    // The index dropped again: the plain plan.
    graph
        .write()
        .traversal_mut()
        .drop_index("person_name")
        .unwrap();
    let (_, dropped) = warm(&marko);
    assert_eq!(dropped, plain);
    // A catalog change (a saved query defined) between calls.
    graph
        .write()
        .set_definition(Definition::query(
            "adults",
            QueryDefinition::new("MATCH (p:person) WHERE p.age >= 30 RETURN p.name AS name")
                .with_dialect(GQL_QUERY_DIALECT),
        ))
        .unwrap();
    warm(&josh);
    // An option between calls applies to the warm call.
    let lock = graph.read();
    let disabled = GraphTraversalSource::new(&*lock)
        .with("optimizer.disabled", vec!["source_filter_pushdown"])
        .gql_with(query, josh.iter().cloned())
        .profile()
        .unwrap()
        .to_string();
    assert!(!disabled.contains("source_filter_pushdown"), "{disabled}");
}

// ----- the query statistics -----

/// A modern graph with query statistics.
fn counted() -> (Graph, Arc<WorkloadStats>) {
    let graph = GraphSource::tinkerpop_modern();
    let stats = Arc::new(WorkloadStats::new(WorkloadLevel::Memory));
    assert!(graph.attach_workload_stats(Arc::clone(&stats)));
    (graph, stats)
}

/// The query series of `stats`: `(fingerprint, count)`, sorted.
fn series(stats: &WorkloadStats) -> Vec<(String, u64)> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    let mut found: Vec<(String, u64)> = stats
        .report(now)
        .series
        .into_iter()
        .filter(|s| s.key.channel == Channel::Host)
        .filter_map(|s| match &s.key.kind {
            SeriesKind::Query(text) => Some((text.to_string(), s.last_hour.count)),
            _ => None,
        })
        .collect();
    found.sort();
    found
}

/// One call: the query, its parameters and an optimizer rule it disables.
type Call<'a> = (&'a str, Params, Option<&'a str>);

/// Runs `calls` on `graph` on this thread (each must succeed).
fn run_all(graph: &Graph, calls: &[Call<'_>]) {
    for (query, params, disabled) in calls {
        let lock = graph.read();
        let mut source = GraphTraversalSource::new(&*lock);
        if let Some(rule) = disabled {
            source = source.with("optimizer.disabled", vec![*rule]);
        }
        source
            .gql_with(query, params.iter().cloned())
            .to_list()
            .unwrap_or_else(|err| panic!("{query} with {params:?}: {err}"));
    }
}

/// One counted series: `(name, count)` pairs.
type Series = Vec<(String, u64)>;

/// The series `calls` count on this thread (warm: the calls repeat texts) and on a graph of
/// their own where every call runs on a fresh thread (cold: every key rendered).
fn warm_and_cold_series(setup: impl Fn(&Graph), calls: &[Call<'_>]) -> (Series, Series) {
    let (warm_graph, warm_stats) = counted();
    setup(&warm_graph);
    run_all(&warm_graph, calls);
    let (cold_graph, cold_stats) = counted();
    setup(&cold_graph);
    for call in calls {
        std::thread::scope(|scope| {
            scope
                .spawn(|| run_all(&cold_graph, std::slice::from_ref(call)))
                .join()
                .expect("the cold run")
        });
    }
    (series(&warm_stats), series(&cold_stats))
}

fn age_index(graph: &Graph) {
    graph
        .write()
        .traversal_mut()
        .create_index(
            "person_age",
            PropertyIndexDefinition::new(ElementKind::Vertex, "person", "age"),
        )
        .unwrap();
}

#[test]
fn warm_calls_count_under_the_key_a_cold_call_renders() {
    let lookup = "MATCH (p:person {age: $a}) RETURN p.name AS name";
    let calls: Vec<Call<'_>> = (0..20)
        .map(|i| (lookup, vec![("a", ElementProperty::from(20 + i))], None))
        .collect();
    let (warm, cold) = warm_and_cold_series(age_index, &calls);
    assert_eq!(warm, cold);
    assert_eq!(warm.len(), 1, "{warm:?}");
    assert_eq!(warm[0].1, 20);
    assert!(warm[0].0.contains("index"), "{warm:?}");
}

#[test]
fn value_kinds_that_change_the_plan_count_apart() {
    // An index answers a string exactly (the re-check leaves the plan), a number not; a
    // boolean is kept in the key; a list renders as one literal; a float keeps no key.
    let by_age = "MATCH (p:person {age: $a}) RETURN p.name AS name";
    let in_ages = "MATCH (p:person) WHERE p.age IN $a RETURN p.name AS name";
    let values: Vec<ElementProperty> = vec![
        29.into(),
        "29".into(),
        true.into(),
        32.into(),
        "x".into(),
        false.into(),
        1.5.into(),
        2.5.into(),
        ElementProperty::Null,
    ];
    let mut calls: Vec<Call<'_>> = Vec::new();
    for value in &values {
        calls.push((by_age, vec![("a", value.clone())], None));
    }
    for list in [
        ElementProperty::from(vec![29, 32]),
        vec![27, 35].into(),
        vec![27].into(),
        vec!["a", "b"].into(),
        ElementProperty::Array(Vec::new()),
    ] {
        calls.push((in_ages, vec![("a", list)], None));
    }
    let (warm, cold) = warm_and_cold_series(age_index, &calls);
    assert_eq!(warm, cold);
    assert!(warm.len() > 3, "{warm:?}");
}

#[test]
fn indexes_options_and_later_steps_change_the_key_like_a_cold_call() {
    let lookup = "MATCH (p:person {age: $a}) RETURN p.name AS name";
    let (warm_graph, warm_stats) = counted();
    let (cold_graph, cold_stats) = counted();
    let both = |f: &dyn Fn(&Graph)| {
        f(&warm_graph);
        f(&cold_graph);
    };
    let call = |a: i64, disabled: Option<&'static str>| {
        let calls = [(lookup, vec![("a", ElementProperty::from(a))], disabled)];
        run_all(&warm_graph, &calls);
        std::thread::scope(|scope| {
            scope
                .spawn(|| run_all(&cold_graph, &calls))
                .join()
                .expect("the cold run")
        });
    };
    call(29, None);
    call(27, None);
    both(&age_index);
    call(32, None);
    call(35, None);
    call(29, Some("property_index"));
    call(27, Some("property_index"));
    // A write changes the index statistics.
    both(&|graph: &Graph| {
        graph
            .write()
            .traversal_mut()
            .add_v("person")
            .property("age", 29)
            .to_list()
            .unwrap();
    });
    call(29, None);
    both(&|graph: &Graph| {
        graph
            .write()
            .traversal_mut()
            .drop_index("person_age")
            .unwrap();
    });
    call(29, None);
    // Steps after the GQL call are part of the plan.
    for graph in [&warm_graph, &cold_graph] {
        let lock = graph.read();
        GraphTraversalSource::new(&*lock)
            .gql_with(lookup, [("a", ElementProperty::from(29))])
            .select("name")
            .to_list()
            .unwrap();
    }
    let warm = series(&warm_stats);
    assert_eq!(warm, series(&cold_stats));
    assert!(
        warm.iter().any(|(key, _)| key.contains("select")),
        "{warm:?}"
    );
}

#[test]
fn clones_of_a_cached_traversal_count_their_plans() {
    let lookup = "MATCH (p:person {age: $a}) RETURN p.name AS name";
    let run = |graph: &Graph| {
        let lock = graph.read();
        let traversal =
            GraphTraversalSource::new(&*lock).gql_with(lookup, [("a", ElementProperty::from(29))]);
        traversal.clone().to_list().unwrap();
        traversal.clone().profile().unwrap();
        traversal.to_list().unwrap();
    };
    let (graph, stats) = counted();
    age_index(&graph);
    run(&graph);
    run(&graph);
    let (cold_graph, cold_stats) = counted();
    age_index(&cold_graph);
    for _ in 0..2 {
        std::thread::scope(|scope| {
            scope
                .spawn(|| run(&cold_graph))
                .join()
                .expect("the cold run")
        });
    }
    assert_eq!(series(&stats), series(&cold_stats));
}
