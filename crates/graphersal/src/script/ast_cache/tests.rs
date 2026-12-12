//! The per-thread cache of compiled scripts: a repeated text skips the parse, every setting the
//! parser reads keys the entry, and what is not kept is compiled every time. The behaviour from
//! outside (results equal across limit changes, catalog changes, atomic and dry runs) is tested
//! in `tests/all/script_ast_cache_tests.rs`.

use super::*;
use crate::prelude::*;
use crate::script::{ScriptLimits, eval_value_with_limits};
use std::collections::HashMap;
use std::sync::Arc;

fn run(
    graph: &Arc<Graph>,
    script: &str,
    params: &[(&str, ElementProperty)],
    limits: &ScriptLimits,
) -> String {
    let params: HashMap<String, ElementProperty> = params
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    match eval_value_with_limits(
        graph.clone(),
        script,
        params,
        limits,
        Arc::new(crate::graph::AllowAll),
    )
    .and_then(|value| crate::script::materialize_traversals(value, 0))
    {
        Ok(value) => value.to_string(),
        Err(err) => format!("error: {err}"),
    }
}

fn counts() -> [u64; 3] {
    stats::get()
}

fn delta(before: [u64; 3]) -> [u64; 3] {
    let now = counts();
    [now[0] - before[0], now[1] - before[1], now[2] - before[2]]
}

#[test]
fn a_repeated_parameterized_script_is_parsed_once() {
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let limits = ScriptLimits::default();
    let script = r#"g.v().has("name", who).values("age").to_list()"#;
    let before = counts();
    let first = run(&graph, script, &[("who", "marko".into())], &limits);
    assert_eq!(delta(before), [0, 1, 1], "the first call compiles");
    assert_eq!(first, "[29]");
    let before = counts();
    let second = run(&graph, script, &[("who", "josh".into())], &limits);
    assert_eq!(delta(before), [1, 0, 0], "the second call skips the parse");
    assert_eq!(second, "[32]");
    assert_eq!(len(), 1);
}

#[test]
fn a_script_without_parameters_answers_the_same_warm_and_cold() {
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let limits = ScriptLimits::default();
    let script = r#"let xs = g.v().has_label("person").values("name").to_list(); xs.sort(); xs"#;
    let cold = run(&graph, script, &[], &limits);
    let before = counts();
    let warm = run(&graph, script, &[], &limits);
    assert_eq!(delta(before), [1, 0, 0]);
    assert_eq!(cold, warm);
    assert_eq!(warm, r#"["josh", "marko", "peter", "vadas"]"#);
}

#[test]
fn a_parse_error_is_not_kept_and_fails_the_same_every_time() {
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let limits = ScriptLimits::default();
    let first = run(&graph, "g.v(.count()", &[], &limits);
    assert!(first.starts_with("error:"), "{first}");
    assert_eq!(len(), 0);
    let before = counts();
    let second = run(&graph, "g.v(.count()", &[], &limits);
    assert_eq!(delta(before), [0, 1, 1]);
    assert_eq!(first, second);
}

#[test]
fn the_parse_time_limits_key_the_entry() {
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let wide = ScriptLimits::default();
    let script = r#"let s = "a long literal of thirty bytes"; s.len()"#;
    assert_eq!(run(&graph, script, &[], &wide), "30");
    // A string limit below the literal: the parser refuses it, the cached AST must not answer.
    let narrow = ScriptLimits::default().with_max_string_size(10);
    let before = counts();
    let refused = run(&graph, script, &[], &narrow);
    assert_eq!(delta(before), [0, 1, 1], "other settings miss");
    assert!(refused.starts_with("error:"), "{refused}");
    // Back to the wide limits: compiled again (the entry was not replaced by a failure, but the
    // settings must match to hit).
    let before = counts();
    assert_eq!(run(&graph, script, &[], &wide), "30");
    assert_eq!(delta(before), [1, 0, 0]);
    // A list literal past the array limit, then within it.
    let list = "[1, 2, 3, 4, 5].len()";
    assert_eq!(run(&graph, list, &[], &wide), "5");
    let short = ScriptLimits::default().with_max_array_size(3);
    let refused = run(&graph, list, &[], &short);
    assert!(refused.starts_with("error:"), "{refused}");
    assert_eq!(run(&graph, list, &[], &wide), "5");
}

#[test]
fn long_texts_and_scopes_with_constants_are_compiled_every_time() {
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let limits = ScriptLimits::default().with_max_string_size(MAX_CACHED_TEXT * 2);
    let padding = "x".repeat(MAX_CACHED_TEXT);
    let long = format!("let pad = \"{padding}\"; g.v().count().next()");
    assert!(long.len() > MAX_CACHED_TEXT);
    assert_eq!(run(&graph, &long, &[], &limits), "6");
    let before = counts();
    assert_eq!(run(&graph, &long, &[], &limits), "6");
    assert_eq!(
        delta(before),
        [0, 0, 1],
        "a long text is compiled, never looked up"
    );
    assert_eq!(len(), 0);

    // A scope constant may be folded into the AST: such a scope bypasses the cache.
    let engine = crate::script::engine();
    let mut scope = rhai::Scope::new();
    scope.push_constant("k", 2_i64);
    let before = counts();
    let value = eval_with_scope(&engine, &mut scope, "k * 21").map(|v| v.as_int());
    assert_eq!(value.ok(), Some(Ok(42)));
    let value = eval_with_scope(&engine, &mut scope, "k * 21").map(|v| v.as_int());
    assert_eq!(value.ok(), Some(Ok(42)));
    assert_eq!(delta(before), [0, 0, 2]);
}

#[test]
fn a_full_cache_evicts_the_least_recently_used_text() {
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let limits = ScriptLimits::default();
    for i in 0..CACHE_CAPACITY {
        run(&graph, &format!("{i} + 1"), &[], &limits);
    }
    assert_eq!(len(), CACHE_CAPACITY);
    // A text already held does not evict anything, and is the hot one afterwards.
    run(&graph, "0 + 1", &[], &limits);
    assert_eq!(len(), CACHE_CAPACITY);
    run(&graph, "one more", &[], &limits);
    assert_eq!(len(), CACHE_CAPACITY, "a failing text is not kept");
    run(&graph, "1000 + 1", &[], &limits);
    assert_eq!(len(), CACHE_CAPACITY, "one text left, the others stay");
    let before = counts();
    run(&graph, "0 + 1", &[], &limits);
    assert_eq!(delta(before), [1, 0, 0], "the hot text survived");
    let before = counts();
    run(&graph, "1 + 1", &[], &limits);
    assert_eq!(delta(before), [0, 1, 1], "the oldest text was evicted");
}

#[test]
fn a_parameter_named_like_a_global_variable_is_compiled_every_time() {
    // `Json` is a variable of a global module (a visualizer format) that the optimizer folds as
    // a constant, unless a scope variable shadows it: such a scope is never cached.
    assert!(
        crate::script::register::global_module_variables()
            .iter()
            .any(|name| name == "Json")
    );
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let limits = ScriptLimits::default();
    let script = "type_of(Json)";
    let token = run(&graph, script, &[], &limits);
    let before = counts();
    let shadowed = run(&graph, script, &[("Json", 5.into())], &limits);
    assert_eq!(
        delta(before),
        [0, 0, 1],
        "a shadowing scope bypasses the cache"
    );
    assert_eq!(shadowed, "i64");
    assert_ne!(token, shadowed);
    let before = counts();
    let again = run(&graph, script, &[], &limits);
    assert_eq!(delta(before), [1, 0, 0]);
    assert_eq!(token, again);
    let shadowed = run(&graph, script, &[("Json", "x".into())], &limits);
    assert_eq!(shadowed, "string");
}

#[cfg(feature = "gql")]
#[test]
fn the_text_bound_equals_the_gql_cache_bound() {
    assert_eq!(MAX_CACHED_TEXT, crate::gql::cache::MAX_CACHED_TEXT);
    assert_eq!(CACHE_CAPACITY, crate::gql::cache::CACHE_CAPACITY);
}

#[test]
fn positional_and_atomic_entries_use_the_cache() {
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let script = r#"g.v().has_label($1).count().next()"#;
    let one = crate::script::eval_value_with_positional_params(
        graph.clone(),
        script,
        vec!["person".into()],
    )
    .map(|v| v.as_int());
    let before = counts();
    let two = crate::script::eval_value_with_positional_params(
        graph.clone(),
        script,
        vec!["software".into()],
    )
    .map(|v| v.as_int());
    assert_eq!(delta(before), [1, 0, 0]);
    assert_eq!((one.ok(), two.ok()), (Some(Ok(4)), Some(Ok(2))));

    let write = r#"g.add_v("person").property("name", who).values("name").next()"#;
    let atomic = |who: &str| {
        crate::script::eval_value_atomic(
            graph.clone(),
            write,
            HashMap::from([("who".to_string(), ElementProperty::from(who))]),
            &ScriptLimits::default(),
            Arc::new(crate::graph::AllowAll),
        )
        .map(|v| v.to_string())
    };
    assert_eq!(atomic("ann").ok().as_deref(), Some("ann"));
    let before = counts();
    assert_eq!(atomic("bob").ok().as_deref(), Some("bob"));
    assert_eq!(delta(before), [1, 0, 0]);
    assert_eq!(graph.read().vertex_count(), 8);
}

#[test]
fn a_host_evaluation_with_parameters_is_parsed_once() {
    clear();
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let engine = crate::script::engine_with_options(
        &ScriptLimits::default(),
        Arc::new(crate::graph::AllowAll),
        &[],
    );
    let script = r#"g.v().has("name", who).values("age").to_list()"#;
    let eval = |who: &str| {
        crate::script::ScriptGraphTraversalSource::host_source(
            graph.clone(),
            &[],
            Arc::new(crate::graph::AllowAll),
            false,
        )
        .eval_from_host(&engine, script, vec![("who".into(), who.into())])
        .map(|value| value.to_string())
    };
    let before = counts();
    assert_eq!(eval("marko").ok().as_deref(), Some("[29]"));
    assert_eq!(delta(before), [0, 1, 1], "the first call compiles");
    let before = counts();
    assert_eq!(eval("josh").ok().as_deref(), Some("[32]"));
    assert_eq!(delta(before), [1, 0, 0], "the second call skips the parse");
    // The same text through the eval entries finds the same entry.
    let before = counts();
    let third = run(
        &graph,
        script,
        &[("who", "peter".into())],
        &ScriptLimits::default(),
    );
    assert_eq!(third, "[35]");
    assert_eq!(delta(before), [1, 0, 0]);
    assert_eq!(len(), 1);
}
