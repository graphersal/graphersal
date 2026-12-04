//! A host calling a saved query of any language by name, without any script text:
//! `ScriptGraphTraversalSource::query_from_host` (perf wave 3 E4, the Python binding's
//! `Graph.run_saved_query`). Every call answers what `g.query(name, #{..})` written in a script
//! answers (the script's `g` from `graph_scope_with_options` on an engine with the same
//! authorizer): results, errors, writes and the authorizer's decisions; an argument is data,
//! whatever text it holds.
#![cfg(feature = "script")]

use std::sync::Arc;

use graphersal::auth::{AccessPolicy, AllowAll, Authorizer};
use graphersal::prelude::*;
use graphersal::script::rhai::{Dynamic, Engine, EvalAltResult};
use graphersal::script::{
    ScriptGraphTraversalSource, ScriptLimits, engine_with_options, graph_scope_with_options,
    materialize_traversals,
};

struct Host {
    graph: Arc<Graph>,
    authorizer: Arc<dyn Authorizer>,
    engine: Engine,
}

impl Host {
    fn new(graph: Arc<Graph>, authorizer: Arc<dyn Authorizer>) -> Self {
        let engine = engine_with_options(&ScriptLimits::default(), authorizer.clone(), &[]);
        Self {
            graph,
            authorizer,
            engine,
        }
    }

    fn direct(&self, name: &str, args: Vec<(&str, ElementProperty)>) -> Result<String, String> {
        let args = args
            .into_iter()
            .map(|(name, value)| (CompactString::new(name), value))
            .collect();
        let g = ScriptGraphTraversalSource::host_source(
            self.graph.clone(),
            &[],
            self.authorizer.clone(),
            false,
        );
        answer(
            g.query_from_host(&self.engine, name, args)
                .and_then(|value| materialize_traversals(value, 0)),
        )
    }

    fn script(&self, script: &str) -> Result<String, String> {
        let mut scope = graph_scope_with_options(self.graph.clone(), &[], self.authorizer.clone());
        answer(
            self.engine
                .eval_with_scope::<Dynamic>(&mut scope, script)
                .and_then(|value| materialize_traversals(value, 0)),
        )
    }
}

fn answer(value: Result<Dynamic, Box<EvalAltResult>>) -> Result<String, String> {
    value.map(|value| format!("{value:?}")).map_err(|err| {
        let err = graphersal::script::map_eval_error(err, &ScriptLimits::default());
        match *err {
            EvalAltResult::ErrorRuntime(text, _) if text.is_string() => text.to_string(),
            other => format!("Error: {other}"),
        }
    })
}

fn modern_with_queries() -> Arc<Graph> {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let script = r#"
        g.define_query(#{name: "age_of", params: #{who: "string"},
            body: "fn age_of(who) { g.v().has(\"name\", who).values(\"age\") }"});
        g.define_query(#{name: "echo", params: #{x: #{schema: #{}, default: 0}},
            body: "fn echo(x) { x }"});
        g.define_query(#{name: "older", params: #{min: #{schema: #{type: "integer"}, default: 30}},
            body: "fn older(min) { g.v().has(\"age\", P.gt(min)).values(\"name\").order() }"});
        g.define_query(#{name: "add_person", params: #{name: "string"},
            body: "fn add_person(name) { g.add_v(\"person\").property(\"name\", name).values(\"name\") }"});
        g.define_query(#{name: "boom", params: #{},
            body: "fn boom() { g.v().values(\"name\").as_number(GType.LONG).to_list() }"});
    "#;
    let mut scope = graph_scope_with_options(graph.clone(), &[], Arc::new(AllowAll));
    let _ = engine_with_options(&ScriptLimits::default(), Arc::new(AllowAll), &[])
        .eval_with_scope::<Dynamic>(&mut scope, script)
        .expect("the queries are saved");
    graph
}

fn object(entries: &[(&str, ElementProperty)]) -> ElementProperty {
    ElementProperty::Object(Box::new(
        entries.iter().map(|(k, v)| (*k, v.clone())).collect(),
    ))
}

/// One case: the saved query, its host parameters and the same parameters as a script map.
type HostCase<'a> = (&'a str, Vec<(&'a str, ElementProperty)>, &'a str);

#[test]
fn query_from_host_answers_what_the_script_call_answers() {
    let host = Host::new(modern_with_queries(), Arc::new(AllowAll));
    let cases: Vec<HostCase<'_>> = vec![
        ("age_of", vec![("who", "josh".into())], r#"#{who: "josh"}"#),
        ("older", vec![], "#{}"),
        ("older", vec![("min", 28_i64.into())], "#{min: 28}"),
        ("older", vec![("min", "28".into())], r#"#{min: "28"}"#),
        ("older", vec![("min", "old".into())], r#"#{min: "old"}"#),
        ("age_of", vec![], "#{}"),
        ("age_of", vec![("who", 1_i64.into())], "#{who: 1}"),
        (
            "age_of",
            vec![
                ("who", "x".into()),
                ("zz", 1_i64.into()),
                ("aa", 1_i64.into()),
            ],
            r#"#{who: "x", zz: 1, aa: 1}"#,
        ),
        ("nope", vec![], "#{}"),
        ("boom", vec![], "#{}"),
        ("echo", vec![("x", 2.5.into())], "#{x: 2.5}"),
        ("echo", vec![("x", true.into())], "#{x: true}"),
        ("echo", vec![("x", ElementProperty::Null)], "#{x: ()}"),
        (
            "echo",
            vec![(
                "x",
                ElementProperty::Array(vec![
                    1_i64.into(),
                    object(&[("k", "v".into()), ("n", ElementProperty::Array(vec![]))]),
                ]),
            )],
            r#"#{x: [1, #{k: "v", n: []}]}"#,
        ),
    ];
    for (name, args, script_args) in cases {
        let direct = host.direct(name, args);
        let script = host.script(&format!("g.query({name:?}, {script_args})"));
        assert_eq!(direct, script, "{name} {script_args}");
    }
}

#[test]
fn a_writing_query_writes_once_per_call_like_the_script_call() {
    let host = Host::new(modern_with_queries(), Arc::new(AllowAll));
    let direct = host.direct("add_person", vec![("name", "ann".into())]);
    assert_eq!(direct, Ok(r#"["ann"]"#.to_string()));
    assert_eq!(host.graph.read().vertex_count(), 7);
    let script = host.script(r#"g.query("add_person", #{name: "ann"})"#);
    assert_eq!(direct, script);
    assert_eq!(host.graph.read().vertex_count(), 8);
}

#[test]
fn query_from_host_meets_the_authorizer_like_the_script_call() {
    let graph = modern_with_queries();
    let reading = Host::new(graph.clone(), Arc::new(AccessPolicy::read_only()));
    let direct = reading.direct("add_person", vec![("name", "bob".into())]);
    assert!(
        direct
            .as_ref()
            .is_err_and(|err| err.contains("Permission denied")),
        "{direct:?}"
    );
    assert_eq!(
        direct,
        reading.script(r#"g.query("add_person", #{name: "bob"})"#)
    );
    assert_eq!(
        reading.direct("age_of", vec![("who", "josh".into())]),
        Ok("[32]".to_string())
    );
    // A policy without `Execute` on saved queries refuses the call itself.
    let closed = Host::new(graph.clone(), Arc::new(AccessPolicy::deny_all()));
    let denied = closed.direct("age_of", vec![("who", "josh".into())]);
    assert!(denied.is_err(), "{denied:?}");
    assert_eq!(
        denied,
        closed.script(r#"g.query("age_of", #{who: "josh"})"#)
    );
    assert_eq!(graph.read().vertex_count(), 6);
}

#[test]
fn an_argument_is_data_whatever_text_it_holds() {
    let host = Host::new(modern_with_queries(), Arc::new(AllowAll));
    for text in [
        r#"x') RETURN 1 //"#,
        r#""; g.v().drop(); ""#,
        r#"marko" ) ; g.V().drop().iterate() ; ("#,
        "${g.v().drop().to_list()}",
        "`backtick` \\ \n newline",
    ] {
        assert_eq!(
            host.direct("echo", vec![("x", text.into())]),
            Ok(format!("{:?}", Dynamic::from(text.to_string()))),
            "{text}"
        );
        assert_eq!(
            host.direct("age_of", vec![("who", text.into())]),
            Ok("[]".to_string())
        );
    }
    assert_eq!(host.graph.read().vertex_count(), 6);
}

#[cfg(feature = "gql")]
#[test]
fn a_query_written_in_gql_is_called_like_gql_query_from_host() {
    let host = Host::new(modern_with_queries(), Arc::new(AllowAll));
    host.script(
        r#"g.define_query(#{name: "gql_older", language: "gql",
            params: #{min: #{schema: #{type: "integer"}, default: 30}},
            body: "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name"})"#,
    )
    .expect("saved");
    let direct = host.direct("gql_older", vec![("min", 28_i64.into())]);
    assert_eq!(direct, host.script(r#"g.query("gql_older", #{min: 28})"#));
    assert!(direct.as_ref().is_ok_and(|rows| rows.contains("josh")));
    let injected = host.direct("gql_older", vec![("min", "x') RETURN 1 //".into())]);
    assert_eq!(
        injected,
        host.script(r#"g.query("gql_older", #{min: "x') RETURN 1 //"})"#)
    );
    assert!(injected.is_err(), "a text is not an integer: {injected:?}");
}
