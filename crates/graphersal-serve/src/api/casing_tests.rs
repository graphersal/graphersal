//! The casing lint of the public HTTP API: every public GET and POST answer of a `modern`
//! context has snake_case keys (outside user data, the schema document's own keywords and the
//! MCP protocol names), RFC 3339 `Z` instants in `*_at` keys and integer durations in `*_ms`,
//! `*_us` and `*_ns` keys. UI-only endpoints (`/api/ui/...`) are exempt (backlog item
//! "UI-only HTTP answers to snake_case").

use std::io::Cursor;
use std::sync::Arc;

use graphersal_session::SessionPresets;
use serde_json::{Value, json};

use crate::context::{Context, Runner, spawn_session};
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request};
use crate::{handle, runs::Runs};

const HOST: &str = "127.0.0.1:8080";

fn context(admin: bool, read_only_toggle: bool) -> Arc<Context> {
    let (jobs, ()) = spawn_session(
        SessionPresets::new(),
        |session| {
            session
                .load_sample("modern")
                .map(|_| ())
                .map_err(|err| err.to_string())
        },
        None,
    )
    .expect("the session thread starts");
    let check = HostCheck::new(Exposure::Loopback, 8080, &format!("http://{HOST}/"));
    let mut builder =
        Context::builder(Runner::Session(jobs), check).runs(Arc::new(Runs::default()));
    if admin {
        builder = builder.admin_runs(None);
    }
    if read_only_toggle {
        builder = builder.runtime_read_only(None);
    }
    #[cfg(feature = "mcp")]
    {
        builder = builder.mcp(Some(graphersal_mcp::Mcp::new(false, None, false)));
    }
    builder.build()
}

/// Keys of a schema document (a document format of its own: JSON Schema keywords and the
/// Graphersal envelope), never renamed.
const SCHEMA_KEYWORDS: &[&str] = &[
    "additionalProperties",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "uniqueItems",
    "patternProperties",
    "propertyNames",
    "defaultFunction",
    "prefixItems",
    "unevaluatedProperties",
    "readOnly",
    "writeOnly",
];

/// A key with an upper-case letter right after a lower-case one (camelCase).
fn is_camel(key: &str) -> bool {
    key.chars()
        .zip(key.chars().skip(1))
        .any(|(a, b)| a.is_ascii_lowercase() && b.is_ascii_uppercase())
}

fn is_rfc3339_z(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && text.ends_with('Z')
        && b[..4].iter().all(u8::is_ascii_digit)
}

/// The problems of `value` under `path`: camelCase keys, instants and durations that break the
/// rule. Inside a schema document the keyword names are exempt.
fn lint(path: &str, value: &Value, found: &mut Vec<String>, in_schema: bool) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let here = format!("{path}.{key}");
                if is_camel(key) && !(in_schema && SCHEMA_KEYWORDS.contains(&key.as_str())) {
                    found.push(format!("camelCase key {here}"));
                }
                if key.ends_with("_at") && !child.is_null() {
                    match child.as_str() {
                        Some(text) if is_rfc3339_z(text) => {}
                        _ => found.push(format!("not an RFC 3339 instant: {here} = {child}")),
                    }
                }
                if ["_ms", "_us", "_ns"].iter().any(|unit| key.ends_with(unit))
                    && !(child.is_null() || child.is_u64() || child.is_i64() || child.is_object())
                    && !child.is_array()
                {
                    found.push(format!("not an integer duration: {here} = {child}"));
                }
                if key.ends_with("_micros") || key.ends_with("_s") {
                    found.push(format!("time unit key {here}"));
                }
                // User data keeps its names (the modern sample has none that differ).
                let schema = in_schema || matches!(key.as_str(), "schema" | "document");
                lint(&here, child, found, schema);
            }
        }
        Value::Array(items) => {
            for (n, item) in items.iter().enumerate() {
                lint(&format!("{path}[{n}]"), item, found, in_schema);
            }
        }
        _ => {}
    }
}

fn call(context: &Arc<Context>, method: Method, url: &str, body: &str) -> Option<Value> {
    let bytes = body.as_bytes();
    let request = Request::new(method, url, Cursor::new(bytes.to_vec()))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(bytes.len()));
    let response = handle(context, request);
    serde_json::from_slice(response.body()).ok()
}

/// The public GETs (the spec's, without the downloads and the specs themselves) and the public
/// POSTs with a body that makes sense for a `modern` graph.
fn endpoints() -> Vec<(Method, String, String)> {
    let mut list = Vec::new();
    for file in ["openapi.json", "openapi-admin.json"] {
        let text = std::fs::read_to_string(format!("{}/{file}", env!("CARGO_MANIFEST_DIR")))
            .expect("the spec file");
        let spec: Value = serde_json::from_str(&text).expect("the spec");
        for (path, ops) in spec["paths"].as_object().expect("paths") {
            let public = path.starts_with("/api/v1/") || path == "/api/info";
            let skipped = path.contains("openapi")
                || path.ends_with("/export")
                || path.ends_with("/snapshot")
                || path.ends_with("/save");
            if public && !skipped && ops.get("get").is_some() {
                list.push((Method::Get, path.clone(), String::new()));
            }
        }
    }
    let posts: &[(&str, Value)] = &[
        (
            "/api/v1/query",
            json!({"query": "g.v().limit(2).to_list()"}),
        ),
        (
            "/api/v1/gql",
            json!({"query": "MATCH (p:person) RETURN p.name AS name, p"}),
        ),
        (
            "/api/v1/gremlin",
            json!({"query": "g.v().limit(2).path().to_list()"}),
        ),
        (
            "/api/v1/gremlin",
            json!({"query": "g.v().count().profile()"}),
        ),
        ("/api/v1/cancel", json!({"run_id": 1})),
        ("/api/v1/memory/report", json!({})),
        ("/api/v1/layer/diff", json!({})),
        ("/api/v1/schema/validate", json!({"schema": {}})),
        ("/api/v1/schema/diff", json!({})),
        (
            "/api/v1/compression/estimate",
            json!({"label": "person", "property": "name"}),
        ),
        ("/api/v1/advise", json!({})),
        ("/api/v1/jobs/run", json!({"name": "nothing"})),
        ("/api/v1/admin/runs/cancel", json!({"id": 99})),
        ("/api/v1/store/checkpoint", json!({})),
        ("/api/v1/store/verify", json!({})),
        (
            "/api/v1/queries/define",
            json!({"name": "q", "text": "g.v().count().next()"}),
        ),
        (
            "/api/v1/indexes/create",
            json!({"label": "person", "property": "name"}),
        ),
    ];
    for (path, body) in posts {
        list.push((Method::Post, (*path).to_string(), body.to_string()));
    }
    list
}

#[test]
fn every_public_answer_of_a_modern_context_is_snake_case() {
    let context = context(true, true);
    // One write first, so the change feed, the run list and the workload have rows.
    call(
        &context,
        Method::Post,
        "/api/v1/gremlin",
        r#"{"query":"g.add_v(\"x\").iterate()"}"#,
    );
    let mut found = Vec::new();
    let mut walked = 0;
    let mut urls = Vec::new();
    for (method, url, body) in endpoints() {
        if let Some(answer) = call(&context, method.clone(), &url, &body) {
            walked += 1;
            urls.push(url.clone());
            lint(&format!("{method} {url}"), &answer, &mut found, false);
        }
    }
    assert!(walked > 30, "only {walked} answers were walked");
    for needed in [
        "/api/info",
        "/api/v1/changes",
        "/api/v1/graph",
        "/api/v1/statistics",
        "/api/v1/admin/runs",
        "/api/v1/mcp/stats",
        "/api/v1/query",
        "/api/v1/gql",
        "/api/v1/store",
        "/api/v1/indexes",
        "/api/v1/compression",
        "/api/v1/jobs",
    ] {
        assert!(
            urls.iter().any(|url| url == needed),
            "{needed} not walked: {urls:?}"
        );
    }
    assert!(found.is_empty(), "casing lint:\n{}", found.join("\n"));
}

#[test]
fn the_lint_catches_what_it_is_for() {
    let mut found = Vec::new();
    lint(
        "x",
        &json!({"fooBar": 1, "started_at": "2026-12-06", "took_ms": 1.5,
                "ok_at": "2026-12-06T10:00:00Z",
                "schema": {"additionalProperties": false, "twoWords": 1}}),
        &mut found,
        false,
    );
    assert_eq!(found.len(), 4, "{found:?}");
}
