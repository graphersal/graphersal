//! The lowered templates kept with a cached plan (perf wave 3 E3): a call whose values pass a
//! template's tests is instantiated, not lowered, and answers like a cold call; a value the
//! lowering read itself keeps its own template. Warm against cold across graph changes and
//! value kinds is tested from outside in `tests/all/gql_template_tests.rs`.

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

/// `[lowerings, template hits]` of this thread so far.
fn lowering() -> [u64; 2] {
    stats::lowering()
}

/// The conditions of the template most recently used for `query` (its plan on `graph`).
fn conditions(graph: &TraversalGraph, query: &str) -> Vec<String> {
    let prepared = get(query).expect("prepared");
    let facts = crate::gql::planner::StorageFacts::from_storage(&graph).expect("facts");
    prepared
        .plan(&facts)
        .template_conditions()
        .unwrap_or_default()
}

#[test]
fn a_new_value_of_a_pushed_slot_is_instantiated_not_lowered() {
    clear();
    let graph = TraversalGraph::tinkerpop_modern();
    let query = "MATCH (p:person {name: $n}) RETURN p.age AS age";
    assert_eq!(
        rows(&graph, query, &[("n", "marko".into())]),
        "[{\"age\": 29}]"
    );
    let [lowered, hits] = lowering();
    assert_eq!(
        rows(&graph, query, &[("n", "josh".into())]),
        "[{\"age\": 32}]"
    );
    assert_eq!(
        rows(&graph, query, &[("n", "vadas".into())]),
        "[{\"age\": 27}]"
    );
    // A number fits the pushed comparison too: the same template.
    assert_eq!(rows(&graph, query, &[("n", 29.into())]), "[]");
    assert_eq!(
        lowering(),
        [lowered, hits + 3],
        "no lowering after the first call"
    );
    assert_eq!(
        conditions(&graph, query),
        ["n: Pushable { op: Eq, fits: true }"]
    );
}

#[test]
fn a_value_that_does_not_fit_the_pushed_form_keeps_its_own_template() {
    clear();
    let graph = TraversalGraph::tinkerpop_modern();
    let query = "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name";
    let cold_null = rows(&graph, query, &[("min", ElementProperty::Null)]);
    assert_eq!(cold_null, "[]");
    let [lowered, _] = lowering();
    assert_eq!(
        rows(&graph, query, &[("min", 30.into())]),
        "[{\"name\": \"josh\"}, {\"name\": \"peter\"}]"
    );
    assert_eq!(
        lowering()[0],
        lowered + 1,
        "NULL does not fit: another template"
    );
    let [lowered, hits] = lowering();
    assert_eq!(
        rows(&graph, query, &[("min", ElementProperty::Null)]),
        cold_null
    );
    assert_eq!(
        rows(&graph, query, &[("min", 31.into())]),
        "[{\"name\": \"josh\"}, {\"name\": \"peter\"}]"
    );
    assert_eq!(lowering(), [lowered, hits + 2], "both templates kept");
}

#[test]
fn a_value_the_lowering_reads_holds_only_for_itself() {
    clear();
    let graph = TraversalGraph::tinkerpop_modern();
    // `LIMIT $n` and a constant condition are read when lowering.
    let query = "MATCH (p:person) WHERE $all RETURN p.name AS name ORDER BY name LIMIT $n";
    let first = rows(&graph, query, &[("all", true.into()), ("n", 2.into())]);
    assert_eq!(first, "[{\"name\": \"josh\"}, {\"name\": \"marko\"}]");
    let mut found = conditions(&graph, query);
    found.sort();
    assert_eq!(found, ["all: Exact(true)", "n: Exact(2)"], "{found:?}");
    let [lowered, hits] = lowering();
    assert_eq!(
        rows(&graph, query, &[("all", true.into()), ("n", 2.into())]),
        first
    );
    assert_eq!(lowering(), [lowered, hits + 1]);
    assert_eq!(
        rows(&graph, query, &[("all", true.into()), ("n", 1.into())]),
        "[{\"name\": \"josh\"}]"
    );
    assert_eq!(
        rows(&graph, query, &[("all", false.into()), ("n", 2.into())]),
        "[]"
    );
    assert_eq!(lowering()[0], lowered + 2, "each new value lowers once");
    // `2.0` is not `2` for the lowering (a float LIMIT is an error).
    let float = rows(&graph, query, &[("all", true.into()), ("n", 2.0.into())]);
    assert!(float.contains("float"), "{float}");
}

#[test]
fn a_slot_in_an_expression_is_filled_per_call() {
    clear();
    let graph = TraversalGraph::tinkerpop_modern();
    let query = "MATCH (p:person {name: 'marko'}) RETURN p.age + $d AS a, [$d, 1] AS l";
    // The list folds into a constant: `$d` is read, but `p.age + $d` keeps its slot.
    assert_eq!(
        rows(&graph, query, &[("d", 1.into())]),
        "[{\"a\": 30, \"l\": [1, 1]}]"
    );
    assert_eq!(
        rows(&graph, query, &[("d", 2.into())]),
        "[{\"a\": 31, \"l\": [2, 1]}]"
    );
    let only_add = "MATCH (p:person {name: 'marko'}) RETURN p.age + $d AS a";
    rows(&graph, only_add, &[("d", 1.into())]);
    let [lowered, hits] = lowering();
    assert_eq!(rows(&graph, only_add, &[("d", 5.into())]), "[{\"a\": 34}]");
    assert_eq!(
        rows(&graph, only_add, &[("d", "x".into())]),
        rows(
            &TraversalGraph::tinkerpop_modern(),
            only_add,
            &[("d", "x".into())]
        )
    );
    assert_eq!(lowering(), [lowered, hits + 3]);
    assert!(conditions(&graph, only_add).is_empty());
}

#[test]
fn an_element_id_lookup_keeps_its_slot() {
    clear();
    let graph = TraversalGraph::tinkerpop_modern();
    let query = "MATCH (p) WHERE element_id(p) = $id RETURN p.name AS name";
    let ids: Vec<String> = graph
        .traversal()
        .v(None)
        .id()
        .to_list()
        .unwrap()
        .into_iter()
        .map(|id| match id {
            ElementProperty::String(id) => id.to_string(),
            other => format!("{other:?}"),
        })
        .collect();
    let first = rows(&graph, query, &[("id", ids[0].as_str().into())]);
    let [lowered, _] = lowering();
    let second = rows(&graph, query, &[("id", ids[1].as_str().into())]);
    assert_ne!(first, second);
    assert_eq!(lowering()[0], lowered, "the id is a slot");
    // A number is not a string id: the scan stays (its own template), and finds nothing.
    assert_eq!(rows(&graph, query, &[("id", 1.into())]), "[]");
    assert_eq!(lowering()[0], lowered + 1);
}

#[test]
fn a_new_plan_lowers_again() {
    clear();
    let mut graph = TraversalGraph::tinkerpop_modern();
    let query = "MATCH (p:person {age: $a}) RETURN p.name AS name";
    rows(&graph, query, &[("a", 29.into())]);
    rows(&graph, query, &[("a", 27.into())]);
    let [lowered, _] = lowering();
    // An index the planner asked about: a new plan, a new template.
    graph
        .traversal_mut()
        .create_index(
            "person_age",
            crate::catalog::PropertyIndexDefinition::new(
                crate::ElementKind::Vertex,
                "person",
                "age",
            ),
        )
        .unwrap();
    assert_eq!(
        rows(&graph, query, &[("a", 32.into())]),
        "[{\"name\": \"josh\"}]"
    );
    assert_eq!(lowering()[0], lowered + 1);
    assert_eq!(
        rows(&graph, query, &[("a", 35.into())]),
        "[{\"name\": \"peter\"}]"
    );
    assert_eq!(lowering()[0], lowered + 1);
}

#[test]
fn a_warm_run_with_statistics_reuses_its_key() {
    clear();
    let graph = crate::graph::Graph::new(TraversalGraph::tinkerpop_modern());
    let stats = std::sync::Arc::new(crate::graph::workload::WorkloadStats::new(
        crate::graph::workload::WorkloadLevel::Memory,
    ));
    assert!(graph.attach_workload_stats(std::sync::Arc::clone(&stats)));
    let run = |query: &str, value: ElementProperty| {
        let lock = graph.read();
        lock.traversal()
            .gql_with(query, [("v", value)])
            .to_list()
            .unwrap();
    };
    let by_name = "MATCH (p:person {name: $v}) RETURN p.age AS age";
    let known = crate::traversal::workload_key::known();
    run(by_name, "marko".into());
    run(by_name, "josh".into());
    run(by_name, "vadas".into());
    assert_eq!(crate::traversal::workload_key::known(), known + 2);
    // A value of another kind (a float keeps no key) is rendered.
    run(by_name, 1.5.into());
    assert_eq!(crate::traversal::workload_key::known(), known + 2);
    // A Gremlin step after the call: its own plan, rendered.
    {
        let lock = graph.read();
        lock.traversal()
            .gql_with(by_name, [("v", "peter")])
            .select("age")
            .to_list()
            .unwrap();
    }
    assert_eq!(crate::traversal::workload_key::known(), known + 2);
}

#[test]
fn a_large_value_read_by_the_lowering_is_not_kept() {
    clear();
    let graph = TraversalGraph::tinkerpop_modern();
    let query = "MATCH (p:person) WHERE $flag RETURN count(p) AS c";
    let large = ElementProperty::String(
        "x".repeat(2 * crate::gql::template::MAX_EXACT_WEIGHT)
            .into(),
    );
    // A string condition is an error, but the lowering reads the value first.
    let first = rows(&graph, query, &[("flag", large.clone())]);
    assert!(
        first.starts_with("error:") || first.contains('c'),
        "{first}"
    );
    let [lowered, _] = lowering();
    rows(&graph, query, &[("flag", true.into())]);
    rows(&graph, query, &[("flag", true.into())]);
    assert_eq!(
        lowering()[0],
        lowered + 2,
        "the plan refuses templates from now on"
    );
}

/// The host calls of `graphersal-session`'s HTTP API (`POST /api/v1/gql`, `POST /api/v1/query`)
/// on a Store with query statistics: after the first call of each text, every call is an
/// instantiated template and runs with its kept query-statistics key, as the script loop does.
#[cfg(all(feature = "script", feature = "persist"))]
#[test]
fn the_host_calls_on_a_store_reuse_the_template_and_the_key() {
    use crate::script::ScriptGraphTraversalSource;
    use std::sync::Arc;
    clear();
    let store = crate::persist::Store::create(
        crate::persist::MemDir::new(),
        crate::persist::StoreOptions::new(),
    )
    .unwrap();
    let graph = Arc::clone(store.graph());
    assert!(
        graph.workload_stats().is_some(),
        "a Store keeps query statistics"
    );
    let _defined = crate::script::eval_value(
        Arc::clone(&graph),
        r#"g.create_index(#{label: "Person", key: "id"});
        g.gql("UNWIND range(0, 49) AS i CREATE (:Person {id: i, name: 'n' + toString(i)})").iterate();
        g.define_query(#{name: "lookup", language: "gql", params: #{id: "integer"},
            body: "MATCH (p:Person {id: $id}) RETURN p.name AS name"});"#,
    )
    .unwrap();
    let allow: Arc<dyn crate::graph::Authorizer> = Arc::new(crate::auth::AllowAll);
    let engine = crate::script::engine_with_options(
        &crate::script::ScriptLimits::default(),
        allow.clone(),
        &[],
    );
    let source =
        || ScriptGraphTraversalSource::host_source(Arc::clone(&graph), &[], allow.clone(), false);
    let run = |value: rhai::Dynamic| -> String {
        let mut traversal = value
            .try_cast::<ScriptGraphTraversalSource>()
            .expect("a traversal");
        let mut exec = traversal.execute_dynamic(rhai::Dynamic::from_map(rhai::Map::new()));
        assert!(exec.is_ok(), "{:?}", exec.error_json());
        let mut rows = String::new();
        exec.write_results_json(&mut rows).unwrap();
        rows
    };
    let params = |id: i64| vec![(CompactString::from("id"), ElementProperty::from(id))];
    let text = "MATCH (p:Person {id: $id}) RETURN p.name AS name";
    let calls: [(&str, &dyn Fn(i64) -> rhai::Dynamic); 3] = [
        ("gql_from_host", &|id| {
            rhai::Dynamic::from(source().gql_from_host(&engine, text, params(id)).unwrap())
        }),
        ("gql_query_from_host", &|id| {
            source()
                .gql_query_from_host(&engine, "lookup", params(id))
                .unwrap()
                .expect("a GQL saved query")
        }),
        ("query_from_host", &|id| {
            source()
                .query_from_host(&engine, "lookup", params(id))
                .unwrap()
        }),
    ];
    for (name, call) in calls {
        // The first call may lower (a text, a plan or a call path seen for the first time).
        assert_eq!(run(call(7)), "[{\"name\":\"n7\"}]", "{name}");
        let [lowered, hits] = lowering();
        let known = crate::traversal::workload_key::known();
        for id in [3, 11, 42] {
            assert_eq!(run(call(id)), format!("[{{\"name\":\"n{id}\"}}]"), "{name}");
        }
        let [lowered_after, hits_after] = lowering();
        assert_eq!(
            lowered_after, lowered,
            "{name}: no lowering after the first call"
        );
        assert!(
            hits_after >= hits + 3,
            "{name}: every call an instantiated template"
        );
        assert_eq!(
            crate::traversal::workload_key::known(),
            known + 3,
            "{name}: every run with its kept query-statistics key"
        );
    }
    // Debug builds check each kept key against the rendered one; the counts are per call:
    // the twelve runs above under their plan's key, the eight saved-query calls as such.
    let report = graph
        .workload_stats()
        .unwrap()
        .report(crate::graph::undo::now_micros());
    let count = |wanted: &str| -> u64 {
        report
            .series
            .iter()
            .filter(|series| {
                matches!(&series.key.kind,
                    crate::graph::workload::SeriesKind::Query(key) if key.as_str() == wanted)
            })
            .map(|series| series.last_hour.count)
            .sum()
    };
    assert_eq!(
        count("v(labels: [?]) [index: vertex Person.id].has(?, P.eq(?)).gql:project(?)"),
        12,
        "{:?}",
        report.series
    );
    assert_eq!(count("saved:lookup"), 8, "{:?}", report.series);
}
