//! Tests of the revisions of the stored schema and of saved queries (`ETag`, `If-Match`,
//! `If-None-Match`) and of the JSON media types, at the boundary without an HTTP library.

use std::io::Cursor;
use std::sync::Arc;

use graphersal_session::SessionPresets;
use serde_json::{Value, json};

use crate::context::{Context, ContextBuilder, Runner, spawn_session};
use crate::handle;
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request, Response};

const HOST: &str = "127.0.0.1:8080";

fn builder() -> ContextBuilder {
    let (jobs, _) = spawn_session(
        SessionPresets::new(),
        |session| session.load_sample("modern").map_err(|err| err.to_string()),
        None,
    )
    .expect("the session thread starts");
    Context::builder(
        Runner::Session(jobs),
        HostCheck::new(Exposure::Loopback, 8080, &format!("http://{HOST}/")),
    )
}

fn send(
    context: &Arc<Context>,
    method: Method,
    url: &str,
    content_type: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    let mut request = Request::new(method, url, Cursor::new(body.as_bytes().to_vec()))
        .with_header("Host", HOST)
        .with_header("Content-Type", content_type)
        .with_body_length(Some(body.len()));
    for (name, value) in headers {
        request = request.with_header(name, value);
    }
    handle(context, request)
}

fn post(context: &Arc<Context>, url: &str, headers: &[(&str, &str)], body: &Value) -> Response {
    send(
        context,
        Method::Post,
        url,
        "application/json",
        headers,
        &body.to_string(),
    )
}

fn get(context: &Arc<Context>, url: &str) -> Response {
    send(context, Method::Get, url, "application/json", &[], "")
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn json_of(response: &Response) -> Value {
    serde_json::from_slice(response.body()).expect("a JSON body")
}

/// The revision of an `ETag` header value.
fn unquote(etag: &str) -> String {
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
    etag.trim_matches('"').to_string()
}

fn schema_etag(context: &Arc<Context>) -> String {
    let response = get(context, "/api/v1/schema/stored");
    assert_eq!(response.status(), 200);
    unquote(header(&response, "ETag").expect("an ETag"))
}

const SCHEMA_A: &str = r#"{"mode":"open","vertices":{"person":{"schema":{"type":"object","properties":{"name":{"type":"string"}}}}}}"#;
const SCHEMA_B: &str = r#"{"mode":"open","vertices":{"city":{"schema":{"type":"object","properties":{"name":{"type":"string"}}}}}}"#;

fn set(context: &Arc<Context>, schema: &str, headers: &[(&str, &str)]) -> Response {
    send(
        context,
        Method::Post,
        "/api/v1/schema/set",
        "application/json",
        headers,
        schema,
    )
}

fn query_spec(name: &str, body: &str) -> Value {
    json!({"name": name, "body": body})
}

#[test]
fn the_stored_schema_has_a_stable_etag_that_follows_its_content() {
    let context = builder().build();
    let empty = schema_etag(&context);
    assert_eq!(empty.len(), 32);
    let response = set(&context, SCHEMA_A, &[]);
    assert_eq!(response.status(), 200, "{:?}", response.body());
    let revision_a = json_of(&response)["revision"]
        .as_str()
        .expect("a revision in the answer")
        .to_string();
    assert_eq!(
        unquote(header(&response, "ETag").expect("an ETag")),
        revision_a
    );
    assert_eq!(schema_etag(&context), revision_a);
    assert_ne!(revision_a, empty);
    // The raw document carries no revision key.
    let stored = json_of(&get(&context, "/api/v1/schema/stored"));
    assert!(stored.get("revision").is_none());
    // The same document gives the same revision in another process (a restart).
    let other = builder().build();
    set(&other, SCHEMA_A, &[]);
    assert_eq!(schema_etag(&other), revision_a);
    set(&other, SCHEMA_B, &[]);
    assert_ne!(schema_etag(&other), revision_a);
}

#[test]
fn schema_set_and_patch_honour_if_match() {
    let context = builder().build();
    set(&context, SCHEMA_A, &[]);
    let rev_a = schema_etag(&context);
    // A match writes.
    let quoted = format!("\"{rev_a}\"");
    let response = set(&context, SCHEMA_B, &[("If-Match", &quoted)]);
    assert_eq!(response.status(), 200);
    let rev_b = schema_etag(&context);
    assert_ne!(rev_a, rev_b);
    // The old revision is refused: 412, code 5009, the current revision in the details.
    let response = set(&context, SCHEMA_A, &[("If-Match", &quoted)]);
    assert_eq!(response.status(), 412);
    let problem = json_of(&response);
    assert_eq!(problem["code"], 5009);
    assert_eq!(problem["details"]["revision"], rev_b);
    assert_eq!(schema_etag(&context), rev_b, "nothing was written");
    // A patch under the same rule; a weak tag is accepted.
    let patch = json!({"vertices": {"city": null}});
    let response = send(
        &context,
        Method::Post,
        "/api/v1/schema/patch",
        "application/merge-patch+json",
        &[("If-Match", &quoted)],
        &patch.to_string(),
    );
    assert_eq!(response.status(), 412);
    assert_eq!(json_of(&response)["details"]["revision"], rev_b);
    let weak = format!("W/\"{rev_b}\"");
    let response = send(
        &context,
        Method::Post,
        "/api/v1/schema/patch",
        "application/merge-patch+json",
        &[("If-Match", &weak)],
        &patch.to_string(),
    );
    assert_eq!(
        response.status(),
        200,
        "{:?}",
        String::from_utf8_lossy(response.body())
    );
    let new = unquote(header(&response, "ETag").expect("an ETag"));
    assert_eq!(schema_etag(&context), new);
    assert_ne!(new, rev_b);
}

#[test]
fn without_a_header_the_last_write_wins() {
    let context = builder().build();
    set(&context, SCHEMA_A, &[]);
    let before = schema_etag(&context);
    assert_eq!(set(&context, SCHEMA_B, &[]).status(), 200);
    assert_ne!(schema_etag(&context), before);
    let spec = query_spec("one", "fn one() { 1 }");
    let defined = json_of(&post(&context, "/api/v1/queries/define", &[], &spec));
    assert!(defined.get("ok").is_none(), "{defined}");
    assert_eq!(defined["query"]["name"], "one", "{defined}");
    let spec = json!({"name": "one", "body": "fn one() { 2 }", "replaces": "one"});
    let replaced = json_of(&post(&context, "/api/v1/queries/define", &[], &spec));
    assert_eq!(replaced["query"]["name"], "one", "{replaced}");
    let response = post(
        &context,
        "/api/v1/queries/drop",
        &[],
        &json!({"name": "one"}),
    );
    assert_eq!(json_of(&response)["dropped"], true);
}

#[test]
fn saved_queries_carry_a_revision_and_honour_if_match_and_if_none_match() {
    let context = builder().build();
    let define = |spec: &Value, headers: &[(&str, &str)]| {
        post(&context, "/api/v1/queries/define", headers, spec)
    };
    let created = define(
        &query_spec("one", "fn one() { 1 }"),
        &[("If-None-Match", "*")],
    );
    assert_eq!(created.status(), 200);
    let answer = json_of(&created);
    let rev1 = answer["revision"].as_str().expect("a revision").to_string();
    assert_eq!(unquote(header(&created, "ETag").expect("an ETag")), rev1);
    let fetched = get(&context, "/api/v1/queries/get?name=one");
    assert_eq!(unquote(header(&fetched, "ETag").expect("an ETag")), rev1);
    assert_eq!(json_of(&fetched)["revision"], rev1);
    // A second create-only is refused: 412, code 5010.
    let again = define(
        &query_spec("one", "fn one() { 9 }"),
        &[("If-None-Match", "*")],
    );
    assert_eq!(again.status(), 412);
    assert_eq!(json_of(&again)["code"], 5010);
    // Replace under a matching revision.
    let edit = json!({"name": "one", "body": "fn one() { 2 }", "replaces": "one"});
    let quoted = format!("\"{rev1}\"");
    let replaced = define(&edit, &[("If-Match", &quoted)]);
    assert_eq!(replaced.status(), 200);
    let rev2 = json_of(&replaced)["revision"]
        .as_str()
        .expect("a revision")
        .to_string();
    assert_ne!(rev1, rev2);
    // The stale revision: 412, code 5009, details.revision.
    let stale = define(&edit, &[("If-Match", &quoted)]);
    assert_eq!(stale.status(), 412);
    let problem = json_of(&stale);
    assert_eq!(problem["code"], 5009);
    assert_eq!(problem["details"]["revision"], rev2);
    // Drop: stale refused and nothing dropped, then the current revision drops.
    let drop = |headers: &[(&str, &str)]| {
        post(
            &context,
            "/api/v1/queries/drop",
            headers,
            &json!({"name": "one"}),
        )
    };
    assert_eq!(drop(&[("If-Match", &quoted)]).status(), 412);
    assert_eq!(get(&context, "/api/v1/queries/get?name=one").status(), 200);
    let current = format!("\"{rev2}\"");
    let dropped = drop(&[("If-Match", &current)]);
    assert_eq!(dropped.status(), 200);
    assert_eq!(json_of(&dropped)["dropped"], true);
    // A missing query never matches.
    assert_eq!(drop(&[("If-Match", &current)]).status(), 412);
    // The same definition gets the same revision in another process.
    let other = builder().build();
    let spec = query_spec("one", "fn one() { 1 }");
    let answer = json_of(&post(&other, "/api/v1/queries/define", &[], &spec));
    assert_eq!(answer["revision"], rev1);
}

#[test]
fn json_bodies_accept_structured_syntax_media_types() {
    let context = builder().build();
    for content_type in [
        "application/merge-patch+json",
        "application/vnd.graphersal+json; charset=utf-8",
        "Application/JSON",
    ] {
        let response = send(
            &context,
            Method::Post,
            "/api/v1/schema/patch",
            content_type,
            &[],
            r#"{"mode":"none"}"#,
        );
        assert_eq!(response.status(), 200, "{content_type}");
    }
    for content_type in [
        "text/plain",
        "application/xml",
        "application/+json",
        "application/jsonx+xml",
    ] {
        let response = send(
            &context,
            Method::Post,
            "/api/v1/schema/patch",
            content_type,
            &[],
            "{}",
        );
        assert_eq!(response.status(), 415, "{content_type}");
    }
}
