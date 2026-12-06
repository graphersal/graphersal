//! Error codes (`graphersal::error::ErrorCode`): every engine error has a numeric class that
//! keeps its way out of a script as the tag of the Rhai error payload
//! (`graphersal::script::error_code_of`), so a host answers it without reading its text, and a
//! script's `catch` still sees the same plain string.
#![cfg(all(feature = "script", feature = "gql"))]

use std::sync::Arc;

use graphersal::auth::AccessPolicy;
use graphersal::error::ErrorCode;
use graphersal::prelude::*;
use graphersal::script::rhai::Dynamic;
use graphersal::script::{self, ScriptLimits};

fn modern() -> Arc<Graph> {
    Arc::new(GraphSource::tinkerpop_modern())
}

/// The code of the error `script` fails with (all allowed).
fn code_of(script: &str) -> ErrorCode {
    let err = script::eval_value(modern(), script).expect_err(script);
    let err = script::map_eval_error(err, &ScriptLimits::default());
    script::error_code_of(&err)
}

fn eval(script: &str) -> Dynamic {
    script::eval_value(modern(), script).unwrap_or_else(|err| panic!("{script}: {err}"))
}

#[test]
fn a_curated_query_per_class_fails_with_its_code() {
    for (script, code) in [
        ("g.v(", ErrorCode::SYNTAX_ERROR),
        ("g.v().no_such_step()", ErrorCode::UNKNOWN_FUNCTION),
        ("g.v().fail(\"boom\").to_list()", ErrorCode::FAIL_STEP),
        (
            "g.v().select(\"nowhere\").to_list()",
            ErrorCode::INVALID_TRAVERSAL,
        ),
        (
            "g.gql(\"MATCH (n RETRUN n\").to_list()",
            ErrorCode::SYNTAX_ERROR,
        ),
        (
            "g.gql(\"MATCH (n) RETURN m\").to_list()",
            ErrorCode::GQL_SEMANTIC_ERROR,
        ),
        (
            "g.query(\"no_such_query\").to_list()",
            ErrorCode::UNKNOWN_SAVED_QUERY,
        ),
        ("throw \"mine\"", ErrorCode::SCRIPT_ERROR),
        ("let x = 1 / 0; x", ErrorCode::ARITHMETIC_ERROR),
    ] {
        assert_eq!(code_of(script), code, "{script}");
    }
}

/// The refusals of a saved query's arguments keep their own classes (a `ScriptError` raised in
/// a script carries its code as the payload's tag).
#[test]
fn the_argument_refusals_of_a_saved_query_have_their_codes() {
    let define = r#"g.define_query(#{name: "q", params: #{n: "integer"}, body: "fn q(n) { n }"});"#;
    for (call, code) in [
        ("g.query(\"q\")", ErrorCode::MISSING_PARAMETER),
        (
            "g.query(\"q\", #{n: 1, m: 2})",
            ErrorCode::UNKNOWN_PARAMETER,
        ),
        ("g.query(\"q\", #{n: \"x\"})", ErrorCode::INVALID_ARGUMENT),
    ] {
        assert_eq!(code_of(&format!("{define} {call}")), code, "{call}");
    }
}

#[test]
fn a_denied_write_is_permission_denied() {
    let err = script::eval_value_with_limits(
        modern(),
        "g.add_v(\"x\").iterate()",
        Default::default(),
        &ScriptLimits::default(),
        Arc::new(AccessPolicy::read_only()),
    )
    .expect_err("read-only");
    assert_eq!(script::error_code_of(&err), ErrorCode::PERMISSION_DENIED);
}

#[test]
fn a_script_limit_is_a_script_limit() {
    let limits = ScriptLimits::default().with_max_operations(1_000);
    let err = script::eval_value_with_limits(
        modern(),
        "let n = 0; loop { n += 1; }",
        Default::default(),
        &limits,
        Arc::new(graphersal::auth::AllowAll),
    )
    .expect_err("runs out of operations");
    let err = script::map_eval_error(err, &limits);
    assert_eq!(script::error_code_of(&err), ErrorCode::SCRIPT_LIMIT);
}

/// A `catch` sees the same string as before (the code is only the tag), and a rethrown error
/// keeps its code.
#[test]
fn the_code_survives_a_catch_and_a_rethrow() {
    let caught = eval("let r = (); try { g.v().fail(\"boom\").to_list(); } catch (e) { r = e; } r");
    assert!(caught.is_string(), "{caught:?}");
    assert!(caught.to_string().contains("boom"), "{caught}");
    assert_eq!(caught.tag(), i32::from(ErrorCode::FAIL_STEP.get()));
    let tag =
        eval("let r = 0; try { g.v().fail(\"boom\").to_list(); } catch (e) { r = tag(e); } r");
    assert_eq!(
        tag.as_int().ok(),
        Some(i64::from(ErrorCode::FAIL_STEP.get()))
    );
    let kind =
        eval("let r = (); try { g.v().fail(\"boom\").to_list(); } catch (e) { r = type_of(e); } r");
    assert_eq!(kind.to_string(), "string");
    assert_eq!(
        code_of("try { g.v().fail(\"boom\").to_list() } catch (e) { throw e }"),
        ErrorCode::FAIL_STEP
    );
}

/// `execute()` never throws: its `error` map carries the code beside the message.
#[test]
fn an_execution_error_carries_its_code() {
    let code = eval("g.v().fail(\"boom\").execute().error.code");
    assert_eq!(
        code.as_int().ok(),
        Some(i64::from(ErrorCode::FAIL_STEP.get()))
    );
    let ok = eval("g.v().count().execute().error");
    assert!(ok.is_unit(), "{ok:?}");
}

/// A traversal error in Rust has the code of its root cause.
#[test]
fn a_rust_error_has_the_code_of_its_root_cause() {
    let graph = TraversalGraph::tinkerpop_modern();
    let err = graph
        .traversal()
        .v(None)
        .fail(Some("boom"))
        .to_list()
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::FAIL_STEP);
}
