//! The per-thread cache of prepared GQL queries (issue #43), seen from outside: a query run
//! again on the same thread (warm) answers exactly like the same query on a fresh thread
//! (cold, an empty cache), across changes of the graph between the calls: indexes created and
//! dropped, statistics, parameter values and types, supplied parameter names, the schema, the
//! catalog, options, limits and clocks, the storage type, writes and permissions, concurrent
//! writers. "Exactly" is the rows (or the error text) and the plan in `.profile()`.
//!
//! What is cached and when is tested inside the crate (`src/gql/cache/tests.rs`, hit counters).
#![cfg(feature = "gql")]

use std::sync::Arc;

use graphersal::catalog::{
    Definition, GQL_QUERY_DIALECT, PropertyIndexDefinition, QueryDefinition,
};
use graphersal::prelude::*;
use graphersal::storage::{ElementKind, Graph, GraphStorage};

type Params = Vec<(&'static str, ElementProperty)>;

/// The rows of `query` on `graph`, or the error text.
fn rows<S: GraphStorage>(graph: &Graph<S>, query: &str, params: &Params) -> String {
    let lock = graph.read();
    let result = GraphTraversalSource::new(&*lock)
        .gql_with(query, params.iter().cloned())
        .to_list();
    match result {
        Ok(mut rows) => {
            let mut text: Vec<String> = rows.drain(..).map(|r| format!("{r:?}")).collect();
            text.sort();
            text.join("; ")
        }
        Err(err) => format!("error: {err}"),
    }
}

/// The steps of the plan of `query` on `graph` (names and arguments, no counts or times), or
/// the error text.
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

/// Runs `query` here (twice, so the second one is warm) and on a fresh thread, and asserts
/// they agree; returns the rows and plan.
fn warm_is_cold<S: GraphStorage + Sync>(
    graph: &Graph<S>,
    query: &str,
    params: &Params,
) -> (String, String) {
    let _ = here(graph, query, params);
    let warm = here(graph, query, params);
    assert_eq!(warm, cold(graph, query, params), "{query} with {params:?}");
    warm
}

fn modern() -> Graph {
    GraphSource::tinkerpop_modern()
}

fn person_name() -> PropertyIndexDefinition {
    PropertyIndexDefinition::new(ElementKind::Vertex, "person", "name")
}

const BY_NAME: &str = "MATCH (p:person {name: $n}) RETURN p.age AS age";

fn n(name: &str) -> Params {
    vec![("n", ElementProperty::from(name))]
}

// ----- indexes -----

#[test]
fn an_index_created_or_dropped_between_calls_is_used_or_not() {
    let graph = modern();
    let (rows_before, plan_before) = warm_is_cold(&graph, BY_NAME, &n("marko"));
    assert!(!plan_before.contains("[index:"), "{plan_before}");
    graph
        .write()
        .traversal_mut()
        .create_index("person_name", person_name())
        .unwrap();
    let (rows_indexed, plan_indexed) = warm_is_cold(&graph, BY_NAME, &n("marko"));
    assert!(plan_indexed.contains("[index:"), "{plan_indexed}");
    assert_eq!(rows_indexed, rows_before);
    graph
        .write()
        .traversal_mut()
        .drop_index("person_name")
        .unwrap();
    let (rows_after, plan_after) = warm_is_cold(&graph, BY_NAME, &n("marko"));
    assert_eq!((rows_after, plan_after), (rows_before, plan_before));
}

#[test]
fn a_correlated_lookup_follows_the_label_less_index() {
    // The second component starts with `gql:lookup` only when an index serves `b.name`.
    let query = "MATCH (a:software {name: $n}), (b {name: a.name}) RETURN b.name AS b";
    let graph = modern();
    let params = n("lop");
    let (rows_plain, plan_plain) = warm_is_cold(&graph, query, &params);
    graph
        .write()
        .traversal_mut()
        .create_index(
            "name_any",
            PropertyIndexDefinition::label_less(ElementKind::Vertex, "name"),
        )
        .unwrap();
    let (rows_indexed, plan_indexed) = warm_is_cold(&graph, query, &params);
    assert_ne!(plan_indexed, plan_plain);
    assert!(plan_indexed.contains("gql:lookup"), "{plan_indexed}");
    assert_eq!(rows_indexed, rows_plain);
    graph
        .write()
        .traversal_mut()
        .drop_index("name_any")
        .unwrap();
    assert_eq!(
        warm_is_cold(&graph, query, &params),
        (rows_plain, plan_plain)
    );
}

#[test]
fn two_graphs_with_different_indexes_alternate_on_one_thread() {
    let plain = modern();
    let indexed = modern();
    indexed
        .write()
        .traversal_mut()
        .create_index("person_name", person_name())
        .unwrap();
    for round in 0..3 {
        let (_, a) = warm_is_cold(&plain, BY_NAME, &n("josh"));
        let (_, b) = warm_is_cold(&indexed, BY_NAME, &n("josh"));
        assert!(!a.contains("[index:"), "round {round}: {a}");
        assert!(b.contains("[index:"), "round {round}: {b}");
    }
}

// ----- statistics -----

#[test]
fn label_counts_that_change_the_start_are_followed() {
    // Two components: the smaller label is scanned first.
    let query = "MATCH (a:A), (b:B) RETURN count(*) AS c";
    let graph = Graph::new(TraversalGraph::new());
    let add = |label: &str, count: usize| {
        for _ in 0..count {
            graph
                .write()
                .traversal_mut()
                .add_v(label)
                .iterate()
                .unwrap();
        }
    };
    add("A", 2);
    add("B", 5);
    let (_, a_first) = warm_is_cold(&graph, query, &vec![]);
    add("A", 10);
    let (rows, b_first) = warm_is_cold(&graph, query, &vec![]);
    assert_ne!(a_first, b_first);
    assert!(rows.contains("60"), "{rows}");
}

// ----- parameter values -----

#[test]
fn parameter_types_change_between_warm_calls() {
    let graph = modern();
    let query = "MATCH (p:person) WHERE p.age = $v RETURN p.name AS n";
    let values = [
        ElementProperty::from(29),
        ElementProperty::from(29.0),
        ElementProperty::from("29"),
        ElementProperty::Null,
        ElementProperty::Array(vec![ElementProperty::from(29)]),
        ElementProperty::from(f64::NAN),
        ElementProperty::Uuid(7),
        ElementProperty::from(32),
    ];
    for value in values {
        warm_is_cold(&graph, query, &vec![("v", value)]);
    }
    let inline = "MATCH (p:person {age: $v}) RETURN p.name AS n";
    for value in [
        ElementProperty::from(27),
        ElementProperty::from("x"),
        ElementProperty::Null,
    ] {
        warm_is_cold(&graph, inline, &vec![("v", value)]);
    }
    let within = "MATCH (p:person) WHERE p.age IN $l RETURN p.name AS n";
    warm_is_cold(
        &graph,
        within,
        &vec![(
            "l",
            ElementProperty::Array(vec![ElementProperty::from(29), ElementProperty::from(35)]),
        )],
    );
    warm_is_cold(&graph, within, &vec![("l", ElementProperty::from(29))]);
}

#[test]
fn limit_and_offset_values_change_between_warm_calls() {
    let graph = modern();
    let limit = "MATCH (p:person) RETURN p.name AS n LIMIT $k";
    for k in [
        ElementProperty::from(3),
        ElementProperty::from(0),
        ElementProperty::from(-1),
        ElementProperty::from("x"),
        ElementProperty::from(5),
    ] {
        let (rows, plan) = warm_is_cold(&graph, limit, &vec![("k", k.clone())]);
        match k.clone() {
            ElementProperty::Number(n) if n.as_i64().is_some_and(|n| n >= 0) => {
                let n = n.as_i64().unwrap_or(0);
                assert!(plan.contains(&format!("stops after {n}")), "{k:?}: {plan}");
            }
            _ => assert!(rows.starts_with("error:"), "{k:?}: {rows}"),
        }
    }
    let offset = "MATCH (p:person) RETURN p.name AS n ORDER BY n OFFSET $k";
    for k in [
        ElementProperty::from(1),
        ElementProperty::from(-2),
        ElementProperty::from(3),
    ] {
        warm_is_cold(&graph, offset, &vec![("k", k)]);
    }
}

#[test]
fn supplied_names_change_between_warm_calls() {
    let graph = modern();
    warm_is_cold(&graph, BY_NAME, &n("marko"));
    // A missing parameter: the same error, with its suggestion.
    let (missing, _) = warm_is_cold(
        &graph,
        BY_NAME,
        &vec![("m", ElementProperty::from("marko"))],
    );
    assert!(missing.contains("$n"), "{missing}");
    // Extra parameters are ignored.
    warm_is_cold(
        &graph,
        BY_NAME,
        &vec![
            ("n", ElementProperty::from("vadas")),
            ("x", ElementProperty::from(1)),
        ],
    );
}

// ----- schema, catalog, options, clocks -----

#[test]
fn a_schema_set_between_calls_applies_to_a_warm_write() {
    let mut graph = TraversalGraph::new();
    let insert = "INSERT (:person {name: $n, w: $w})";
    let write = |graph: &mut TraversalGraph, w: ElementProperty| {
        graph
            .traversal_mut()
            .gql_with(insert, [("n", ElementProperty::from("ann")), ("w", w)])
            .iterate()
            .map_err(|e| e.to_string())
    };
    write(&mut graph, ElementProperty::from(1.5)).unwrap();
    graph
        .set_schema(
            GraphSchema::from_json(
                r#"{"mode": "closed",
                  "vertices": {"person": {"schema": {"type": "object", "properties": {
                      "name": {"type": "string"}, "w": {"type": "number"}}}}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
    // Refused now (a string for a number), coerced for an integer.
    assert!(write(&mut graph, ElementProperty::from("heavy")).is_err());
    write(&mut graph, ElementProperty::from(2)).unwrap();
    let ws: Vec<Option<ElementProperty>> = graph
        .vertices()
        .unwrap()
        .map(|v| {
            graph
                .vertex_properties(v)
                .unwrap()
                .and_then(|p| p.get("w"))
                .cloned()
        })
        .collect();
    assert!(ws.contains(&Some(ElementProperty::from(2.0))), "{ws:?}");
    assert_eq!(ws.len(), 2, "{ws:?}");
}

#[test]
fn a_redefined_saved_query_is_called_with_its_new_body() {
    let mut graph = TraversalGraph::tinkerpop_modern();
    let define = |graph: &mut TraversalGraph, body: &str| {
        graph
            .set_definition(Definition::query(
                "names",
                QueryDefinition::new(body).with_dialect(GQL_QUERY_DIALECT),
            ))
            .unwrap();
    };
    let call = "CALL names() YIELD n RETURN n";
    let run = |graph: &TraversalGraph| {
        let mut rows: Vec<String> = graph
            .traversal()
            .gql(call)
            .to_list()
            .unwrap()
            .iter()
            .map(|r| format!("{r:?}"))
            .collect();
        rows.sort();
        rows.join("; ")
    };
    define(&mut graph, "MATCH (s:software) RETURN s.name AS n");
    let software = run(&graph);
    assert_eq!(software, run(&graph));
    define(
        &mut graph,
        "MATCH (p:person {name: 'marko'}) RETURN p.name AS n",
    );
    let marko = run(&graph);
    assert_ne!(marko, software);
    assert!(marko.contains("marko"), "{marko}");
}

#[test]
fn options_and_limits_set_between_warm_calls_apply() {
    let graph = modern();
    let query = "MATCH (p:person)-[:knows]->(f) RETURN f.name AS n";
    let run = |graph: &Graph, option: Option<(&str, ElementProperty)>| {
        let lock = graph.read();
        let mut g = GraphTraversalSource::new(&*lock);
        if let Some((key, value)) = option_clone(&option) {
            g = g.with(key, value);
        }
        let rows = g
            .gql(query)
            .to_list()
            .map(|r| r.len())
            .map_err(|e| e.to_string());
        let mut g = GraphTraversalSource::new(&*lock);
        if let Some((key, value)) = option_clone(&option) {
            g = g.with(key, value);
        }
        let rules = g
            .gql(query)
            .profile()
            .map(|p| p.optimizer_rules_applied().join(","))
            .map_err(|e| e.to_string());
        (rows, rules)
    };
    fn option_clone<'a>(
        option: &Option<(&'a str, ElementProperty)>,
    ) -> Option<(&'a str, ElementProperty)> {
        option.as_ref().map(|(k, v)| (*k, v.clone()))
    }
    let options = [
        None,
        Some((
            "optimizer.disabled",
            ElementProperty::Array(vec![ElementProperty::from("source_filter_pushdown")]),
        )),
        Some(("traversal.max_traversers", ElementProperty::from(1))),
        None,
    ];
    let mut seen = Vec::new();
    for option in options {
        let _ = run(&graph, option_clone(&option));
        let warm = run(&graph, option_clone(&option));
        let cold = std::thread::scope(|scope| {
            scope
                .spawn(|| run(&graph, option_clone(&option)))
                .join()
                .unwrap()
        });
        assert_eq!(warm, cold, "{option:?}");
        seen.push(warm);
    }
    assert_eq!(seen[0].0, Ok(2));
    assert!(seen[2].0.is_err(), "{:?}", seen[2]);
    assert_ne!(seen[0].1, seen[1].1, "source_filter_pushdown disabled");
    assert_eq!(seen[0], seen[3]);
}

#[test]
fn a_pinned_clock_set_between_warm_calls_is_read() {
    let graph = TraversalGraph::new();
    let query = "RETURN datetime() AS now";
    let at = |text: &str| -> graphersal::temporal::DateTime { text.parse().unwrap() };
    for instant in ["2024-03-31T00:30:00Z", "2026-11-29T12:00:00Z"] {
        let rows = graph
            .traversal()
            .with_now(at(instant))
            .gql(query)
            .to_list()
            .unwrap();
        assert!(
            format!("{rows:?}").contains(&instant[..16]),
            "{instant}: {rows:?}"
        );
    }
}

// ----- storages, writes, permissions -----

#[test]
fn the_same_text_runs_on_every_storage_alternately() {
    let direct = TraversalGraph::tinkerpop_modern();
    let shared = modern();
    let forwarding = Graph::new(crate::forwarding::Forwarding::new(
        TraversalGraph::tinkerpop_modern(),
    ));
    let layered = Graph::new(
        graphersal::storage::LayeredGraph::over(Arc::new(TraversalGraph::tinkerpop_modern()))
            .unwrap(),
    );
    let expected = rows(&shared, BY_NAME, &n("peter"));
    for _ in 0..2 {
        let row = direct
            .traversal()
            .gql_with(BY_NAME, n("peter"))
            .to_list()
            .unwrap();
        assert_eq!(format!("{:?}", row[0]), expected);
        assert_eq!(warm_is_cold(&shared, BY_NAME, &n("peter")).0, expected);
        assert_eq!(warm_is_cold(&forwarding, BY_NAME, &n("peter")).0, expected);
        assert_eq!(warm_is_cold(&layered, BY_NAME, &n("peter")).0, expected);
    }
}

#[cfg(feature = "persist")]
#[test]
fn a_store_answers_warm_like_cold() {
    use graphersal::persist::{MemDir, Store, StoreOptions};
    let dir = MemDir::new();
    let store = Store::create(&dir, StoreOptions::new()).unwrap();
    store
        .graph()
        .write()
        .traversal_mut()
        .gql("INSERT (:person {name: 'ann', age: 7}), (:person {name: 'bob', age: 9})")
        .iterate()
        .unwrap();
    let (rows, _) = warm_is_cold(store.graph(), BY_NAME, &n("bob"));
    assert!(rows.contains('9'), "{rows}");
    store
        .graph()
        .write()
        .traversal_mut()
        .create_index("person_name", person_name())
        .unwrap();
    let (rows_indexed, plan) = warm_is_cold(store.graph(), BY_NAME, &n("bob"));
    assert_eq!(rows_indexed, rows);
    assert!(plan.contains("[index:"), "{plan}");
}

#[test]
fn a_warm_write_writes_per_call_and_a_read_source_refuses_it() {
    let mut graph = TraversalGraph::new();
    let insert = "INSERT (:item {n: $n})";
    for i in 0..3 {
        graph
            .traversal_mut()
            .gql_with(insert, [("n", ElementProperty::from(i))])
            .iterate()
            .unwrap();
    }
    let read_only = |graph: &TraversalGraph| {
        graph
            .traversal()
            .gql_with(insert, [("n", ElementProperty::from(9))])
            .iterate()
            .map_err(|e| e.to_string())
    };
    let first = read_only(&graph);
    assert!(first.is_err());
    assert_eq!(first, read_only(&graph));
    let ns = graph
        .traversal()
        .gql("MATCH (i:item) RETURN i.n AS n ORDER BY n")
        .to_list()
        .unwrap();
    assert_eq!(ns.len(), 3, "{ns:?}");
}

// ----- concurrency -----

#[test]
fn readers_agree_while_a_writer_changes_indexes_and_data() {
    let graph = Arc::new(modern());
    let expected = rows(&graph, BY_NAME, &n("marko"));
    std::thread::scope(|scope| {
        let writer = {
            let graph = Arc::clone(&graph);
            scope.spawn(move || {
                for i in 0..40 {
                    {
                        let mut lock = graph.write();
                        let mut g = lock.traversal_mut();
                        if i % 2 == 0 {
                            g.create_index("person_name", person_name()).unwrap();
                        } else {
                            g.drop_index("person_name").unwrap();
                        }
                    }
                    graph
                        .write()
                        .traversal_mut()
                        .add_v("person")
                        .property("name", format!("p{i}"))
                        .iterate()
                        .unwrap();
                }
            })
        };
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let graph = Arc::clone(&graph);
                let expected = expected.clone();
                scope.spawn(move || {
                    for _ in 0..200 {
                        assert_eq!(rows(&graph, BY_NAME, &n("marko")), expected);
                        let other = rows(&graph, "MATCH (p:person) RETURN count(*) AS c", &vec![]);
                        assert!(!other.starts_with("error"), "{other}");
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for reader in readers {
            reader.join().unwrap();
        }
    });
}

// ----- the analyses with placeholder values -----

#[cfg(feature = "script")]
#[test]
fn a_saved_query_is_analysed_the_same_after_a_warm_run_of_its_text() {
    use crate::script_host::eval_value;
    let body = "MATCH (p:person {name: $n}) SET p.seen = true RETURN p.name AS name";
    let analyse = |warm_first: bool| {
        let graph = Arc::new(modern());
        if warm_first {
            for _ in 0..2 {
                let mut lock = graph.write();
                GraphTraversalSource::new(&mut *lock)
                    .gql_with(body, n("marko"))
                    .iterate()
                    .unwrap();
            }
        }
        let script = format!(
            r#"g.define_query(#{{name: "seen", language: "gql", params: #{{n: "string"}},
                   body: "{body}"}});
               [g.queries().filter(|q| q.name == "seen").map(|q| [q.dialect, q.writes]),
                g.query("seen", #{{n: "josh"}}).to_list()]"#
        );
        eval_value(graph, &script)
            .map(|v| v.to_string())
            .map_err(|e| e.to_string())
    };
    let warm = analyse(true);
    let cold = std::thread::scope(|scope| scope.spawn(|| analyse(false)).join().unwrap());
    assert_eq!(warm, cold);
    assert!(warm.as_ref().is_ok_and(|w| w.contains("josh")), "{warm:?}");
}
