//! A host calling `g.gql(..)` and `g.query(..)` directly, without any script text (features
//! `script` + `gql`): `ScriptGraphTraversalSource::host_source`, `gql_from_host`,
//! `gql_query_from_host` and the JSON writers of `ScriptExecution`. Every call answers what the
//! same call written in a script answers (the script's `g` from `graph_scope_with_options` on an
//! engine with the same authorizer and presets): rows, errors, the evaluation's `now()`, the
//! authorizer's decisions, presets and ceilings, the script limits on the parameters.
#![cfg(all(feature = "script", feature = "gql"))]

use std::sync::Arc;

use graphersal::auth::{AccessPolicy, AllowAll, Authorizer};
use graphersal::prelude::*;
use graphersal::script::rhai::{Dynamic, Engine, EvalAltResult};
use graphersal::script::{
    ScriptExecution, ScriptGraphTraversalSource, ScriptLimits, engine_with_ceilings,
    engine_with_options, graph_scope_with_ceilings, graph_scope_with_options, pin_now,
};

/// A host's setup: the graph, the authorizer, the preset options and whether they are ceilings.
struct Host {
    graph: Arc<Graph>,
    authorizer: Arc<dyn Authorizer>,
    options: Vec<(&'static str, ElementProperty)>,
    ceilings: bool,
    engine: Engine,
}

impl Host {
    fn new(authorizer: Arc<dyn Authorizer>) -> Self {
        Self::with(authorizer, Vec::new(), false, &ScriptLimits::default())
    }

    fn with(
        authorizer: Arc<dyn Authorizer>,
        options: Vec<(&'static str, ElementProperty)>,
        ceilings: bool,
        limits: &ScriptLimits,
    ) -> Self {
        let graph = Arc::new(GraphSource::tinkerpop_modern());
        let engine = if ceilings {
            engine_with_ceilings(limits, authorizer.clone(), &options)
        } else {
            engine_with_options(limits, authorizer.clone(), &options)
        };
        Self {
            graph,
            authorizer,
            options,
            ceilings,
            engine,
        }
    }

    fn source(&self) -> ScriptGraphTraversalSource {
        ScriptGraphTraversalSource::host_source(
            self.graph.clone(),
            &self.options,
            self.authorizer.clone(),
            self.ceilings,
        )
    }

    /// The script's answer to `script` (a call whose value is a traversal or an execution).
    fn script(&self, script: &str) -> Result<String, String> {
        let mut scope = if self.ceilings {
            graph_scope_with_ceilings(self.graph.clone(), &self.options, self.authorizer.clone())
        } else {
            graph_scope_with_options(self.graph.clone(), &self.options, self.authorizer.clone())
        };
        let value = self
            .engine
            .eval_with_scope::<Dynamic>(&mut scope, script)
            .map_err(|err| diagnostic(*err))?;
        Ok(executed(value))
    }
}

/// The text of a script error as a host shows it.
fn diagnostic(err: EvalAltResult) -> String {
    let err = graphersal::script::map_eval_error(Box::new(err), &ScriptLimits::default());
    match *err {
        EvalAltResult::ErrorRuntime(text, _) if text.is_string() => text.to_string(),
        other => format!("Error: {other}"),
    }
}

/// A call's value run as a host runs a traversal without a terminal: its execution's JSON.
fn executed(value: Dynamic) -> String {
    let mut exec = match value.try_cast_result::<ScriptGraphTraversalSource>() {
        Ok(mut traversal) => traversal.execute(),
        Err(value) => value.cast::<ScriptExecution>(),
    };
    exec.to_json().expect("the execution's JSON")
}

fn host_result(value: Result<Dynamic, Box<EvalAltResult>>) -> Result<String, String> {
    value.map(executed).map_err(|err| diagnostic(*err))
}

fn allow_all() -> Arc<dyn Authorizer> {
    Arc::new(AllowAll)
}

#[test]
fn gql_from_host_answers_what_the_script_call_answers() {
    let host = Host::new(allow_all());
    for (query, params, script_params) in [
        ("MATCH (p:person) RETURN p ORDER BY p.name", vec![], "#{}"),
        (
            "MATCH p = (a:person)-[:knows]->(b) RETURN p, b.name AS n ORDER BY n",
            vec![],
            "#{}",
        ),
        (
            "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name",
            vec![("min", ElementProperty::from(28_i64))],
            "#{min: 28}",
        ),
        (
            "RETURN $b AS b, $a AS a, $m AS m",
            vec![
                ("a", ElementProperty::from(2.5)),
                ("b", ElementProperty::from("x")),
                (
                    "m",
                    ElementProperty::Object(Box::new(
                        [
                            ("y", ElementProperty::from(true)),
                            ("z", ElementProperty::Null),
                        ]
                        .into_iter()
                        .collect(),
                    )),
                ),
            ],
            "#{a: 2.5, b: \"x\", m: #{y: true, z: ()}}",
        ),
        ("RETURN 0.0 / 0.0 AS nan", vec![], "#{}"),
        ("MATCH (p RETURN p", vec![], "#{}"),
        ("RETURN $missing AS x", vec![], "#{}"),
    ] {
        let params: Vec<(CompactString, ElementProperty)> = params
            .into_iter()
            .map(|(name, value)| (CompactString::new(name), value))
            .collect();
        let direct = host_result(
            host.source()
                .gql_from_host(&host.engine, query, params)
                .map(Dynamic::from),
        );
        let script = host.script(&format!("g.gql({query:?}, {script_params})"));
        assert_eq!(direct, script, "{query}");
    }
}

#[test]
fn the_json_writers_are_the_parts_of_to_json() {
    let host = Host::new(allow_all());
    for (query, profile) in [
        ("MATCH (p:person) RETURN p, p.name AS n ORDER BY n", false),
        ("MATCH (p:person) RETURN p.name AS n", true),
        ("RETURN 1.0 / 0.0 AS inf, [0.0 / 0.0] AS l", false),
        ("MATCH (p:person) RETURN p.name / 0 AS x", true),
    ] {
        let mut traversal = host
            .source()
            .gql_from_host(&host.engine, query, Vec::new())
            .expect("the traversal");
        let mut options = graphersal::script::rhai::Map::new();
        options.insert("profile".into(), Dynamic::from_bool(profile));
        let mut exec = traversal.execute_dynamic(Dynamic::from_map(options));
        let whole: serde_json::Value =
            serde_json::from_str(&exec.to_json().expect("JSON")).expect("JSON text");
        let mut results = String::new();
        exec.write_results_json(&mut results).expect("the rows");
        let results: serde_json::Value = serde_json::from_str(&results).expect("rows JSON");
        let parsed = |text: Option<String>| -> serde_json::Value {
            text.map_or(serde_json::Value::Null, |text| {
                serde_json::from_str(&text).expect("JSON text")
            })
        };
        if exec.is_ok() {
            assert_eq!(results, whole["results"], "{query}");
        } else {
            assert_eq!(results, serde_json::json!([]), "{query}");
        }
        assert_eq!(parsed(exec.error_json()), whole["error"], "{query}");
        assert_eq!(parsed(exec.profile_json()), whole["profile"], "{query}");
    }
}

#[test]
fn the_host_meets_the_authorizer_presets_and_ceilings_of_its_source() {
    let reading = Host::new(Arc::new(AccessPolicy::read_only()));
    let denied = host_result(
        reading
            .source()
            .gql_from_host(&reading.engine, "INSERT (:city {name: 'Rome'})", Vec::new())
            .map(Dynamic::from),
    );
    assert_eq!(
        denied,
        reading.script(r#"g.gql("INSERT (:city {name: 'Rome'})")"#)
    );
    assert!(
        denied
            .as_ref()
            .is_ok_and(|json| json.contains("Permission denied")),
        "{denied:?}"
    );
    assert_eq!(reading.graph.read().vertex_count(), 6);

    let few = Host::with(
        allow_all(),
        vec![("traversal.max_traversers", ElementProperty::from(2_i64))],
        false,
        &ScriptLimits::default(),
    );
    let refused = host_result(
        few.source()
            .gql_from_host(&few.engine, "MATCH (p) RETURN p", Vec::new())
            .map(Dynamic::from),
    );
    assert_eq!(refused, few.script(r#"g.gql("MATCH (p) RETURN p")"#));
    assert!(
        refused
            .as_ref()
            .is_ok_and(|json| json.contains("max_traversers")),
        "{refused:?}"
    );

    let capped = Host::with(
        allow_all(),
        vec![("evaluationTimeout", ElementProperty::from(30_000_i64))],
        true,
        &ScriptLimits::default(),
    );
    let read = host_result(
        capped
            .source()
            .gql_from_host(
                &capped.engine,
                "MATCH (p:person) RETURN count(p) AS n",
                Vec::new(),
            )
            .map(Dynamic::from),
    );
    assert_eq!(
        read,
        capped.script(r#"g.gql("MATCH (p:person) RETURN count(p) AS n")"#)
    );
}

#[test]
fn the_engines_pinned_time_reaches_the_host_call() {
    let mut host = Host::new(allow_all());
    let at: graphersal::temporal::DateTime = "2026-10-15T12:00:00Z".parse().expect("a time");
    pin_now(&mut host.engine, Some(at));
    let direct = host_result(
        host.source()
            .gql_from_host(&host.engine, "RETURN datetime() AS now", Vec::new())
            .map(Dynamic::from),
    );
    assert_eq!(direct, host.script(r#"g.gql("RETURN datetime() AS now")"#));
    assert!(
        direct
            .as_ref()
            .is_ok_and(|json| json.contains("2026-10-15T12:00:00")),
        "{direct:?}"
    );
}

#[test]
fn parameters_past_the_engines_limits_are_refused_by_the_host_call() {
    let limits = ScriptLimits::default()
        .with_max_array_size(3)
        .with_max_map_size(2)
        .with_max_string_size(40)
        .with_max_value_depth(2);
    let host = Host::with(allow_all(), Vec::new(), false, &limits);
    let call = |params: Vec<(CompactString, ElementProperty)>| {
        host.source()
            .gql_from_host(&host.engine, "RETURN $x AS x", params)
            .map(|_| ())
            .map_err(|err| diagnostic(*err))
    };
    let x = |value: ElementProperty| vec![(CompactString::new("x"), value)];
    let list = |n: i64| ElementProperty::Array((0..n).map(ElementProperty::from).collect());
    assert!(call(x(list(3))).is_ok());
    let refused = call(x(list(4))).unwrap_err();
    assert!(refused.contains("script.max_array_size"), "{refused}");
    let map = |n: usize| {
        ElementProperty::Object(Box::new(
            (0..n)
                .map(|i| (format!("k{i}"), ElementProperty::Null))
                .collect(),
        ))
    };
    assert!(call(x(map(2))).is_ok());
    let refused = call(x(map(3))).unwrap_err();
    assert!(refused.contains("script.max_map_size"), "{refused}");
    let refused = call(x(ElementProperty::from("y".repeat(41)))).unwrap_err();
    assert!(refused.contains("script.max_string_size"), "{refused}");
    let refused = call(x(ElementProperty::Array(vec![
        list(1),
        ElementProperty::Array(vec![list(1)]),
    ])))
    .unwrap_err();
    assert!(refused.contains("script.max_value_depth"), "{refused}");
    let refused = host
        .source()
        .gql_from_host(
            &host.engine,
            &format!("RETURN '{}' AS x", "z".repeat(40)),
            Vec::new(),
        )
        .map(|_| ())
        .unwrap_err();
    assert!(diagnostic(*refused).contains("script.max_string_size"));
}

/// A graph with a read query and a writing query written in GQL, and one in Rhai.
fn with_saved_queries(host: &Host) {
    let script = r#"
        g.define_query(#{name: "older", language: "gql",
            params: #{min: #{schema: #{type: "integer"}, default: 30}},
            body: "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name"});
        g.define_query(#{name: "add_person", language: "gql", params: #{name: "string"},
            body: "INSERT (p:person {name: $name}) RETURN p.name AS name"});
        g.define_query(#{name: "names",
            body: "fn names() { g.v().has_label(\"person\").values(\"name\") }"});
    "#;
    let mut scope = graph_scope_with_options(host.graph.clone(), &[], allow_all());
    let _ = graphersal::script::engine_with_options(&ScriptLimits::default(), allow_all(), &[])
        .eval_with_scope::<Dynamic>(&mut scope, script)
        .expect("the queries are saved");
}

#[test]
fn gql_query_from_host_answers_what_the_script_call_answers() {
    let host = Host::new(allow_all());
    with_saved_queries(&host);
    for (name, args, script_args) in [
        ("older", vec![], "#{}"),
        (
            "older",
            vec![("min", ElementProperty::from(28_i64))],
            "#{min: 28}",
        ),
        (
            "older",
            vec![("min", ElementProperty::from("28"))],
            "#{min: \"28\"}",
        ),
        (
            "older",
            vec![
                ("zz", ElementProperty::from(1_i64)),
                ("aa", ElementProperty::from(1_i64)),
            ],
            "#{zz: 1, aa: 1}",
        ),
        (
            "add_person",
            vec![("name", ElementProperty::from("ann"))],
            "#{name: \"ann\"}",
        ),
        ("add_person", vec![], "#{}"),
        ("nope", vec![], "#{}"),
    ] {
        let args: Vec<(CompactString, ElementProperty)> = args
            .into_iter()
            .map(|(name, value)| (CompactString::new(name), value))
            .collect();
        let before = host.graph.read().vertex_count();
        let direct = host
            .source()
            .gql_query_from_host(&host.engine, name, args)
            .map(|value| value.expect("a query written in GQL"));
        let direct = host_result(direct);
        let after_direct = host.graph.read().vertex_count();
        let script = host.script(&format!("g.query({name:?}, {script_args})"));
        let after_script = host.graph.read().vertex_count();
        assert_eq!(direct, script, "{name} {script_args}");
        // Both wrote the same: as much the first time as the second.
        assert_eq!(after_direct - before, after_script - after_direct, "{name}");
    }
    // A query in Rhai is the script's to call; nothing ran.
    let rhai = host
        .source()
        .gql_query_from_host(&host.engine, "names", Vec::new())
        .expect("no error");
    assert!(rhai.is_none());
}

#[test]
fn gql_query_from_host_meets_the_authorizer_like_the_script_call() {
    let open = Host::new(allow_all());
    with_saved_queries(&open);
    let reading = Host {
        graph: open.graph.clone(),
        authorizer: Arc::new(AccessPolicy::read_only()),
        options: Vec::new(),
        ceilings: false,
        engine: engine_with_options(
            &ScriptLimits::default(),
            Arc::new(AccessPolicy::read_only()),
            &[],
        ),
    };
    for (name, args, script_args) in [
        (
            "add_person",
            vec![("name", ElementProperty::from("bob"))],
            "#{name: \"bob\"}",
        ),
        ("older", vec![], "#{}"),
    ] {
        let args: Vec<(CompactString, ElementProperty)> = args
            .into_iter()
            .map(|(name, value)| (CompactString::new(name), value))
            .collect();
        let direct = host_result(
            reading
                .source()
                .gql_query_from_host(&reading.engine, name, args)
                .map(|value| value.expect("a query written in GQL")),
        );
        assert_eq!(
            direct,
            reading.script(&format!("g.query({name:?}, {script_args})")),
            "{name}"
        );
    }
    assert_eq!(open.graph.read().vertex_count(), 6);
}
