//! The `RETURN` column names of a GQL query on its execution (`ScriptExecution::columns`, API
//! v1 fix D1): known from the lowering, so an empty result keeps them; none for Gremlin.
#![cfg(all(feature = "gql", feature = "script"))]

use std::sync::Arc;

use graphersal::auth::AllowAll;
use graphersal::prelude::*;
use graphersal::script::rhai::Dynamic;
use graphersal::script::{
    ScriptExecution, ScriptGraphTraversalSource, engine_with_options, eval_value,
};

struct Host {
    graph: Arc<graphersal::prelude::Graph>,
    engine: graphersal::script::rhai::Engine,
    g: ScriptGraphTraversalSource,
}

fn host() -> Host {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let engine = engine_with_options(&Default::default(), Arc::new(AllowAll), &[]);
    let g = ScriptGraphTraversalSource::host_source(graph.clone(), &[], Arc::new(AllowAll), false);
    Host { graph, engine, g }
}

fn gql(query: &str) -> ScriptExecution {
    let mut h = host();
    h.g.gql_from_host(&h.engine, query, vec![])
        .expect("a GQL call")
        .execute()
}

fn names(exec: &ScriptExecution) -> Option<Vec<String>> {
    exec.columns()
        .map(|columns| columns.iter().map(|c| c.to_string()).collect())
}

fn strings(of: &[&str]) -> Option<Vec<String>> {
    Some(of.iter().map(|s| s.to_string()).collect())
}

#[test]
fn an_empty_result_keeps_its_column_names() {
    let mut exec = gql("MATCH (p:person) WHERE p.age > 1000 RETURN p.name AS who, p.age AS age");
    assert!(exec.is_ok());
    assert_eq!(names(&exec), strings(&["who", "age"]));
}

#[test]
fn aliases_and_return_order_are_kept() {
    let mut exec = gql("MATCH (p:person) RETURN p.age AS b, p.name AS a, p.name");
    assert_eq!(names(&exec), strings(&["b", "a", "p.name"]));
}

#[test]
fn an_aggregate_column_has_the_engines_own_name() {
    let mut exec = gql("MATCH (p:person) RETURN p.name AS who, count(*)");
    assert_eq!(names(&exec), strings(&["who", "count(*)"]));
}

#[test]
fn a_write_without_return_has_no_columns() {
    let mut exec = gql("MATCH (p:person {name: 'marko'}) SET p.seen = true");
    assert!(exec.is_ok());
    assert_eq!(exec.columns(), Some(&[][..]));
}

#[test]
fn a_union_has_the_columns_of_its_first_operand() {
    let exec =
        gql("MATCH (p:person) RETURN p.name AS n UNION ALL MATCH (s:software) RETURN s.name AS n");
    assert_eq!(names(&exec), strings(&["n"]));
}

#[test]
fn a_gql_saved_query_has_its_columns() {
    let h = host();
    eval_value(
        h.graph.clone(),
        r#"g.define_query(#{name: "ages", language: "gql", params: #{min: "integer"},
            body: "MATCH (p:person) WHERE p.age > $min RETURN p.name AS who, p.age AS years"})"#,
    )
    .unwrap();
    let value: Dynamic =
        h.g.query_from_host(&h.engine, "ages", vec![("min".into(), 1000.into())])
            .unwrap();
    let mut traversal = value.cast::<ScriptGraphTraversalSource>();
    let mut exec = traversal.execute();
    assert!(exec.is_ok());
    assert_eq!(names(&exec), strings(&["who", "years"]));
}

#[test]
fn gremlin_and_rhai_executions_have_no_columns() {
    let h = host();
    let value =
        h.g.clone()
            .eval_from_host(
                &h.engine,
                r#"g.v().has_label("person").values("name")"#,
                vec![],
            )
            .unwrap();
    let mut traversal = value.cast::<ScriptGraphTraversalSource>();
    assert_eq!(traversal.execute().columns(), None);
}

#[test]
fn a_gql_traversal_continued_with_steps_has_no_columns() {
    let h = host();
    let value =
        h.g.clone()
            .eval_from_host(
                &h.engine,
                r#"g.gql("MATCH (p:person) RETURN p.name AS n").select("n")"#,
                vec![],
            )
            .unwrap();
    let mut traversal = value.cast::<ScriptGraphTraversalSource>();
    assert_eq!(traversal.execute().columns(), None);
}

#[test]
fn a_gql_script_call_has_its_columns() {
    let h = host();
    let value =
        h.g.clone()
            .eval_from_host(
                &h.engine,
                r#"g.gql("MATCH (p:person) RETURN p.name AS n")"#,
                vec![],
            )
            .unwrap();
    let mut traversal = value.cast::<ScriptGraphTraversalSource>();
    assert_eq!(names(&traversal.execute()), strings(&["n"]));
}
