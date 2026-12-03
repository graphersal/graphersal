//! The per-thread cache of compiled scripts behind the `eval_*` entries (perf wave 3 E4), seen
//! from outside: a script run again on the same thread answers exactly what it answers the
//! first time, across everything that changes between the calls (parameter values, the limits,
//! the saved query it calls, the schema, indexes, the graph, the authorizer, atomic and dry
//! runs). The counters that prove the second call skips the parse are in the unit tests
//! (`src/script/ast_cache/tests.rs`).
#![cfg(feature = "script")]

use std::collections::HashMap;
use std::sync::Arc;

use graphersal::auth::{AccessPolicy, AllowAll, Authorizer};
use graphersal::prelude::*;
use graphersal::script::{
    ScriptLimits, eval_value_atomic, eval_value_dry_run, eval_value_with_limits,
    materialize_traversals,
};

fn params(entries: &[(&str, ElementProperty)]) -> HashMap<String, ElementProperty> {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn run_with(
    graph: &Arc<Graph>,
    script: &str,
    entries: &[(&str, ElementProperty)],
    limits: &ScriptLimits,
    authorizer: Arc<dyn Authorizer>,
) -> String {
    match eval_value_with_limits(graph.clone(), script, params(entries), limits, authorizer)
        .and_then(|value| materialize_traversals(value, 0))
    {
        Ok(value) => value.to_string(),
        Err(err) => format!("error: {err}"),
    }
}

fn run(graph: &Arc<Graph>, script: &str, entries: &[(&str, ElementProperty)]) -> String {
    run_with(
        graph,
        script,
        entries,
        &ScriptLimits::default(),
        Arc::new(AllowAll),
    )
}

#[test]
fn a_repeated_script_answers_for_its_current_parameters() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let script = r#"g.v().has_label(kind).has("age", P.gt(min)).values("name").order().to_list()"#;
    assert_eq!(
        run(
            &graph,
            script,
            &[("kind", "person".into()), ("min", 30.into())]
        ),
        r#"["josh", "peter"]"#
    );
    assert_eq!(
        run(
            &graph,
            script,
            &[("kind", "person".into()), ("min", 28.into())]
        ),
        r#"["josh", "marko", "peter"]"#
    );
    // A parameter missing now is an unknown variable, as on a cold call.
    let missing = run(&graph, script, &[("kind", "person".into())]);
    assert!(missing.contains("min"), "{missing}");
    // A value that looks like code stays a value.
    assert_eq!(
        run(
            &graph,
            script,
            &[("kind", "\"); g.v().drop(); (\"".into()), ("min", 0.into())]
        ),
        "[]"
    );
    assert_eq!(graph.read().vertex_count(), 6);
}

#[test]
fn a_repeated_script_follows_the_catalog_the_schema_and_indexes() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let call = r#"g.query("pick", #{n: n}).to_list()"#;
    run(
        &graph,
        r#"g.define_query(#{name: "pick", params: #{n: "integer"},
            body: "fn pick(n) { g.v().has_label(\"person\").values(\"name\").order().limit(n) }"})"#,
        &[],
    );
    assert_eq!(run(&graph, call, &[("n", 1.into())]), r#"["josh"]"#);
    // The saved query changes between two calls of the same text.
    run(
        &graph,
        r#"g.define_query(#{name: "pick", params: #{n: "integer"},
            body: "fn pick(n) { g.v().has_label(\"software\").values(\"name\").order().limit(n) }"})"#,
        &[],
    );
    assert_eq!(run(&graph, call, &[("n", 1.into())]), r#"["lop"]"#);
    run(&graph, r#"g.drop_query("pick")"#, &[]);
    let gone = run(&graph, call, &[("n", 1.into())]);
    assert!(gone.starts_with("error:"), "{gone}");

    // A schema and an index between two calls of the same writing text.
    let write = r#"type_of(g.add_v("person").property("name", name).property("age", age).values("age").next())"#;
    assert_eq!(
        run(
            &graph,
            write,
            &[("name", "ann".into()), ("age", "41".into())]
        ),
        "string"
    );
    run(
        &graph,
        r#"g.v().has("name", "ann").drop().iterate();
           g.set_schema(#{mode: "open",
               vertices: #{person: #{schema: #{type: "object", properties: #{age: #{type: "integer"}}}}}})"#,
        &[],
    );
    let refused = run(
        &graph,
        write,
        &[("name", "bob".into()), ("age", "42".into())],
    );
    assert!(
        refused.contains("Type mismatch"),
        "the schema set between the calls refuses the second call's text: {refused}"
    );
    assert_eq!(
        run(&graph, write, &[("name", "bob".into()), ("age", 42.into())]),
        "i64"
    );
    run(&graph, r#"g.create_index("person", "name")"#, &[]);
    let lookup = r#"g.v().has("person", "name", name).values("age").to_list()"#;
    assert_eq!(run(&graph, lookup, &[("name", "bob".into())]), "[42]");
    assert_eq!(run(&graph, lookup, &[("name", "ann".into())]), "[]");
    assert_eq!(run(&graph, lookup, &[("name", "marko".into())]), "[29]");
}

#[test]
fn a_repeated_script_follows_the_limits_and_the_authorizer() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let script = r#"let s = "twelve bytes"; [s.len(), g.v().count().next()]"#;
    assert_eq!(run(&graph, script, &[]), "[12, 6]");
    let narrow = ScriptLimits::default().with_max_string_size(5);
    let refused = run_with(&graph, script, &[], &narrow, Arc::new(AllowAll));
    assert!(refused.starts_with("error:"), "{refused}");
    assert_eq!(run(&graph, script, &[]), "[12, 6]");
    // Run-time limits are read when the script runs, not when it was compiled.
    let looping = "let n = 0; while n < count { n += 1; } n";
    assert_eq!(run(&graph, looping, &[("count", 100.into())]), "100");
    let few = ScriptLimits::default().with_max_operations(50);
    let stopped = run_with(
        &graph,
        looping,
        &[("count", 100.into())],
        &few,
        Arc::new(AllowAll),
    );
    assert!(stopped.contains("max_operations"), "{stopped}");
    // The authorizer of each call decides.
    let write = r#"g.add_v("x").property("name", name).count().next()"#;
    assert_eq!(run(&graph, write, &[("name", "a".into())]), "1");
    let denied = run_with(
        &graph,
        write,
        &[("name", "b".into())],
        &ScriptLimits::default(),
        Arc::new(AccessPolicy::read_only()),
    );
    assert!(denied.contains("Permission denied"), "{denied}");
    assert_eq!(graph.read().vertex_count(), 7);
}

#[test]
fn atomic_and_dry_runs_of_a_repeated_script_stay_what_they_are() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let script = r#"g.add_v("person").property("name", name).next(); g.v().count().next()"#;
    for name in ["a", "b"] {
        let (count, changes) = eval_value_dry_run(
            graph.clone(),
            script,
            params(&[("name", name.into())]),
            &ScriptLimits::default(),
            Arc::new(AllowAll),
        )
        .expect("the dry run");
        assert_eq!(count.as_int().ok(), Some(7));
        assert_eq!(changes.len(), 1);
    }
    assert_eq!(graph.read().vertex_count(), 6);
    for (name, total) in [("a", 7), ("b", 8)] {
        let count = eval_value_atomic(
            graph.clone(),
            script,
            params(&[("name", name.into())]),
            &ScriptLimits::default(),
            Arc::new(AllowAll),
        )
        .expect("the atomic run");
        assert_eq!(count.as_int().ok(), Some(total));
    }
    // Another graph, the same text.
    let other = Arc::new(GraphSource::empty());
    let count = eval_value_atomic(
        other.clone(),
        script,
        params(&[("name", "c".into())]),
        &ScriptLimits::default(),
        Arc::new(AllowAll),
    )
    .expect("the atomic run");
    assert_eq!(count.as_int().ok(), Some(1));
}

#[test]
fn the_cache_is_per_thread_and_answers_the_same_on_every_thread() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let script = r#"g.v().has("name", who).values("age").to_list()"#;
    let here = run(&graph, script, &[("who", "vadas".into())]);
    let there = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let a = run(&graph, script, &[("who", "vadas".into())]);
                let b = run(&graph, script, &[("who", "vadas".into())]);
                (a, b)
            })
            .join()
            .expect("the thread")
    });
    assert_eq!(here, "[27]");
    assert_eq!(there, (here.clone(), here));
}
