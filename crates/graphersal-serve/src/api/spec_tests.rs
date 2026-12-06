//! The two public OpenAPI files describe the API as it answers (API v1 fix, stage L):
//!
//! - the live answers of every client-core operation on a `modern` context validate against
//!   their response schemas (a small validator of the JSON Schema subset the files use; a test
//!   pins that subset), and every error answer is a `Problem` with a code the operation lists;
//! - `info.x-graphersal-error-codes` is graphersal-session's code table
//!   (`GRAPHERSAL_UPDATE_OPENAPI_CODES=1 cargo test -p graphersal-serve --all-features spec_tests`
//!   rewrites the two blocks; never hand-edited);
//! - the markers graphersal-server's `client.json` generator reads: `x-graphersal-writes` on
//!   every operation (equal to the router's own classification, `api/access.rs`),
//!   `x-graphersal-client-core` on exactly the 15 database operations of the client core;
//! - every error response is `application/problem+json` with the `Problem` schema, and a
//!   component both public files define has the same content in both (the generator fails on a
//!   name with two contents).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::sync::Arc;

use graphersal_session::SessionPresets;
use graphersal_session::problem::ProblemCode;
use serde_json::{Value, json};

use super::access::{RouteAccess, route_access};
use crate::context::{Context, Runner, spawn_session};
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request, Response};
use crate::{handle, runs::Runs};

const HOST: &str = "127.0.0.1:8080";

/// The client-core database operations (graphersal-server's `CORE_DATABASE_OPERATIONS`).
const CLIENT_CORE: [(&str, &str); 15] = [
    ("get", "/api/v1/info"),
    ("get", "/api/v1/graph"),
    ("post", "/api/v1/gql"),
    ("post", "/api/v1/gremlin"),
    ("post", "/api/v1/query"),
    ("post", "/api/v1/cancel"),
    ("get", "/api/v1/queries"),
    ("get", "/api/v1/queries/get"),
    ("post", "/api/v1/queries/define"),
    ("post", "/api/v1/queries/drop"),
    ("get", "/api/v1/schema/stored"),
    ("get", "/api/v1/schema/infer"),
    ("post", "/api/v1/schema/set"),
    ("post", "/api/v1/schema/patch"),
    ("post", "/api/v1/schema/validate"),
];

const PUBLIC_FILES: [&str; 2] = ["openapi.json", "openapi-admin.json"];
const ALL_FILES: [&str; 3] = ["openapi.json", "openapi-admin.json", "openapi-ui.json"];
const METHODS: [&str; 5] = ["get", "post", "put", "delete", "patch"];

fn path_of(file: &str) -> String {
    format!("{}/{file}", env!("CARGO_MANIFEST_DIR"))
}

fn spec(file: &str) -> Value {
    let text = std::fs::read_to_string(path_of(file)).expect("the spec file");
    serde_json::from_str(&text).expect("the spec is JSON")
}

/// Every operation of `spec`: `(method, path, operation)`.
fn operations(spec: &Value) -> Vec<(String, String, Value)> {
    let mut list = Vec::new();
    for (path, item) in spec["paths"].as_object().expect("paths") {
        for (method, op) in item.as_object().expect("path item") {
            if METHODS.contains(&method.as_str()) {
                list.push((method.clone(), path.clone(), op.clone()));
            }
        }
    }
    list
}

// --- The validator: the JSON Schema subset the public files use. ------------------------------

/// The keywords the validator checks.
const CHECKED: [&str; 16] = [
    "$ref",
    "allOf",
    "oneOf",
    "anyOf",
    "not",
    "type",
    "const",
    "enum",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
];

/// Annotations (no assertion).
const ANNOTATIONS: [&str; 6] = [
    "description",
    "default",
    "format",
    "title",
    "example",
    "examples",
];

/// `#/components/<kind>/<name>` of `spec`.
fn resolve<'a>(spec: &'a Value, target: &str) -> &'a Value {
    let pointer = target.strip_prefix('#').expect("a local $ref");
    spec.pointer(pointer)
        .unwrap_or_else(|| panic!("{target} does not exist"))
}

fn type_matches(name: &str, value: &Value) -> bool {
    match name {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        other => panic!("unknown type {other}"),
    }
}

/// The problems of `value` against `schema` (both in `spec`), each prefixed with `at`.
fn check(spec: &Value, schema: &Value, value: &Value, at: &str, errors: &mut Vec<String>) {
    let Some(schema) = schema.as_object() else {
        if schema == &Value::Bool(false) {
            errors.push(format!("{at}: nothing is allowed here"));
        }
        return;
    };
    if let Some(target) = schema.get("$ref").and_then(Value::as_str) {
        check(spec, resolve(spec, target), value, at, errors);
    }
    for part in schema
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        check(spec, part, value, at, errors);
    }
    if let Some(parts) = schema.get("oneOf").and_then(Value::as_array) {
        let matching = parts
            .iter()
            .filter(|part| {
                let mut found = Vec::new();
                check(spec, part, value, at, &mut found);
                found.is_empty()
            })
            .count();
        if matching != 1 {
            errors.push(format!(
                "{at}: matches {matching} branches of oneOf: {value}"
            ));
        }
    }
    if let Some(parts) = schema.get("anyOf").and_then(Value::as_array) {
        let any = parts.iter().any(|part| {
            let mut found = Vec::new();
            check(spec, part, value, at, &mut found);
            found.is_empty()
        });
        if !any {
            errors.push(format!("{at}: matches no branch of anyOf: {value}"));
        }
    }
    if let Some(not) = schema.get("not") {
        let mut found = Vec::new();
        check(spec, not, value, at, &mut found);
        if found.is_empty() {
            errors.push(format!("{at}: matches `not`: {value}"));
        }
    }
    match schema.get("type") {
        Some(Value::String(name)) if !type_matches(name, value) => {
            errors.push(format!("{at}: not a {name}: {value}"));
            return;
        }
        Some(Value::Array(names))
            if !names
                .iter()
                .any(|name| type_matches(name.as_str().unwrap_or_default(), value)) =>
        {
            errors.push(format!("{at}: not one of {names:?}: {value}"));
            return;
        }
        _ => {}
    }
    if let Some(expected) = schema.get("const")
        && expected != value
    {
        errors.push(format!("{at}: not {expected}: {value}"));
    }
    if let Some(choices) = schema.get("enum").and_then(Value::as_array)
        && !choices.contains(value)
    {
        errors.push(format!("{at}: not one of {choices:?}: {value}"));
    }
    if let Some(number) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
            && number < min
        {
            errors.push(format!("{at}: {number} below {min}"));
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
            && number > max
        {
            errors.push(format!("{at}: {number} above {max}"));
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if schema
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|min| length < min)
        {
            errors.push(format!("{at}: shorter than minLength"));
        }
        if schema
            .get("maxLength")
            .and_then(Value::as_u64)
            .is_some_and(|max| length > max)
        {
            errors.push(format!("{at}: longer than maxLength"));
        }
    }
    if let Some(object) = value.as_object() {
        for key in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let key = key.as_str().unwrap_or_default();
            if !object.contains_key(key) {
                errors.push(format!("{at}: lacks the required key {key}"));
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        for (key, child) in object {
            let here = format!("{at}.{key}");
            match properties.and_then(|p| p.get(key)) {
                Some(property) => check(spec, property, child, &here, errors),
                None => match schema.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        errors.push(format!("{at}: the key {key} is not described"))
                    }
                    Some(extra @ Value::Object(_)) => check(spec, extra, child, &here, errors),
                    _ => {}
                },
            }
        }
    }
    if let (Some(items), Some(list)) = (schema.get("items"), value.as_array()) {
        for (n, item) in list.iter().enumerate() {
            check(spec, items, item, &format!("{at}[{n}]"), errors);
        }
    }
}

/// The keyword audit: every keyword of `schema` (and of the schemas it reaches) is one the
/// validator checks or an annotation.
fn audit(
    spec: &Value,
    schema: &Value,
    at: &str,
    seen: &mut BTreeSet<String>,
    bad: &mut Vec<String>,
) {
    let Some(object) = schema.as_object() else {
        return;
    };
    for (key, child) in object {
        if !(CHECKED.contains(&key.as_str()) || ANNOTATIONS.contains(&key.as_str())) {
            bad.push(format!(
                "{at}: keyword {key} is not checked by the validator"
            ));
        }
        match key.as_str() {
            "$ref" => {
                let target = child.as_str().unwrap_or_default().to_string();
                if seen.insert(target.clone()) {
                    audit(spec, resolve(spec, &target), &target, seen, bad);
                }
            }
            "properties" => {
                for (name, property) in child.as_object().into_iter().flatten() {
                    audit(spec, property, &format!("{at}.{name}"), seen, bad);
                }
            }
            "allOf" | "oneOf" | "anyOf" => {
                for part in child.as_array().into_iter().flatten() {
                    audit(spec, part, at, seen, bad);
                }
            }
            "not" | "items" | "additionalProperties" => audit(spec, child, at, seen, bad),
            _ => {}
        }
    }
}

// --- The live answers. ----------------------------------------------------------------------

fn context() -> Arc<Context> {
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
    Context::builder(Runner::Session(jobs), check)
        .runs(Arc::new(Runs::default()))
        .build()
}

/// One request of the live walk.
struct Call {
    method: Method,
    url: String,
    body: String,
    headers: Vec<(&'static str, String)>,
    read_only: bool,
}

impl Call {
    fn get(url: &str) -> Self {
        Call {
            method: Method::Get,
            url: url.to_string(),
            body: String::new(),
            headers: Vec::new(),
            read_only: false,
        }
    }

    fn post(url: &str, body: Value) -> Self {
        Self::post_text(url, &body.to_string())
    }

    fn post_text(url: &str, body: &str) -> Self {
        Call {
            method: Method::Post,
            url: url.to_string(),
            body: body.to_string(),
            headers: vec![("Content-Type", "application/json".to_string())],
            read_only: false,
        }
    }

    fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.retain(|(n, _)| *n != name);
        self.headers.push((name, value.to_string()));
        self
    }

    fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    fn send(&self, context: &Arc<Context>) -> Response {
        let bytes = self.body.as_bytes().to_vec();
        let length = bytes.len();
        let mut request = Request::new(self.method.clone(), &self.url, Cursor::new(bytes))
            .with_header("Host", HOST)
            .with_header("X-Graphersal-Client", "spec-test")
            .with_body_length(Some(length));
        for (name, value) in &self.headers {
            request = request.with_header(name, value);
        }
        if self.read_only {
            request.mark_read_only();
        }
        handle(context, request)
    }
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// The public files by name, and the operation of `method` on `path` with the file it is in.
struct Specs {
    files: BTreeMap<&'static str, Value>,
}

impl Specs {
    fn load() -> Self {
        Specs {
            files: PUBLIC_FILES.iter().map(|f| (*f, spec(f))).collect(),
        }
    }

    fn operation(&self, method: &str, path: &str) -> (&Value, &Value) {
        for spec in self.files.values() {
            if let Some(op) = spec["paths"].get(path).and_then(|item| item.get(method)) {
                return (spec, op);
            }
        }
        panic!("no operation {method} {path} in the public files")
    }
}

fn method_name(method: &Method) -> &'static str {
    match method {
        Method::Get => "get",
        Method::Post => "post",
        Method::Delete => "delete",
        _ => "other",
    }
}

/// Sends `call` and checks its answer against the operation's description: a `2xx` against the
/// response schema of its status, an error against `Problem`, its status documented and its code
/// listed in the operation's `x-graphersal-error-codes`. Answers the body.
fn walk(
    context: &Arc<Context>,
    specs: &Specs,
    call: &Call,
    expected_status: u16,
    errors: &mut Vec<String>,
) -> Value {
    let response = call.send(context);
    let method = method_name(&call.method);
    let path = call.url.split('?').next().unwrap_or_default();
    let label = format!("{} {}", method.to_uppercase(), call.url);
    let body: Value = serde_json::from_slice(response.body()).unwrap_or(Value::Null);
    let status = response.status();
    if status != expected_status {
        errors.push(format!(
            "{label}: status {status}, expected {expected_status}: {body}"
        ));
        return body;
    }
    let (spec, op) = specs.operation(method, path);
    let Some(described) = op["responses"].get(status.to_string()) else {
        errors.push(format!("{label}: the status {status} is not described"));
        return body;
    };
    let described = match described.get("$ref").and_then(Value::as_str) {
        Some(target) => resolve(spec, target),
        None => described,
    };
    let content_type = header(&response, "Content-Type").unwrap_or_default();
    let media = if status >= 400 {
        "application/problem+json"
    } else {
        "application/json"
    };
    if !content_type.starts_with(media) {
        errors.push(format!(
            "{label}: Content-Type {content_type}, expected {media}"
        ));
    }
    let Some(schema) = described["content"][media].get("schema") else {
        errors.push(format!("{label}: no {media} schema for {status}"));
        return body;
    };
    check(spec, schema, &body, &label, errors);
    if status >= 400 {
        let code = body["code"].as_u64().unwrap_or_default();
        let listed = op["x-graphersal-error-codes"]
            .as_array()
            .is_some_and(|codes| codes.iter().any(|c| c.as_u64() == Some(code)));
        if !listed {
            errors.push(format!(
                "{label}: the code {code} is not listed by the operation"
            ));
        }
        if status == 503 && header(&response, "Retry-After").is_none() {
            errors.push(format!("{label}: a 503 without Retry-After"));
        }
    } else if described["headers"].get("ETag").is_some()
        && !body.is_null()
        && header(&response, "ETag").is_none()
    {
        errors.push(format!("{label}: the ETag header is missing"));
    }
    body
}

#[test]
fn the_live_answers_of_the_client_core_operations_match_their_schemas() {
    let context = context();
    let specs = Specs::load();
    let mut errors = Vec::new();
    let mut walked: BTreeSet<(String, String)> = BTreeSet::new();
    let mut run = |call: Call, status: u16, errors: &mut Vec<String>| {
        walked.insert((
            method_name(&call.method).to_string(),
            call.url.split('?').next().unwrap_or_default().to_string(),
        ));
        walk(&context, &specs, &call, status, errors)
    };

    // Reads and discovery.
    run(Call::get("/api/v1/info"), 200, &mut errors);
    run(Call::get("/api/info"), 200, &mut errors);
    run(Call::get("/api/v1/graph"), 200, &mut errors);
    run(Call::get("/api/v1/schema/stored"), 200, &mut errors);
    let inferred = run(Call::get("/api/v1/schema/infer"), 200, &mut errors);
    run(Call::get("/api/v1/queries"), 200, &mut errors);
    run(
        Call::get("/api/v1/queries/get?name=nothing"),
        200,
        &mut errors,
    );

    // Queries: every kind of value of the typed encoding, a write, a profile.
    let gql = run(
        Call::post(
            "/api/v1/gql",
            json!({"query": "MATCH (p:person) RETURN p.name AS name, p", "run_id": 3}),
        ),
        200,
        &mut errors,
    );
    assert_eq!(gql["columns"], json!(["name", "p"]), "{gql}");
    for query in [
        "g.v().out_e().limit(1).path().to_list()",
        r#"g.v("1").as("a").out().as("b").path()"#,
        r#"g.v().group_count().by(__.identity()).next()"#,
        r#"[#{a: 1, "@type": 2}, vector([1.0, 2.0]), 0.0 / 0.0, 9007199254740993]"#,
        r#"[duration("PT1H"), datetime("2024-03-02T10:00:00Z"), date("2024-03-02")]"#,
        r#"g.e().limit(1).subgraph("s").cap("s").next()"#,
    ] {
        run(
            Call::post("/api/v1/gremlin", json!({"query": query})),
            200,
            &mut errors,
        );
    }
    let typed = run(
        Call::post(
            "/api/v1/gremlin",
            json!({"query": "[id, big]", "params": {
                "id": {"@type": "g:UUID", "@value": "123e4567-e89b-12d3-a456-426614174000"},
                "big": {"@type": "g:Int64", "@value": "9007199254740993"}}}),
        ),
        200,
        &mut errors,
    );
    assert_eq!(typed["results"][1]["@type"], "g:Int64", "{typed}");
    let profiled = run(
        Call::post(
            "/api/v1/gremlin",
            json!({"query": "g.v().has_label(\"person\").values(\"name\")",
                   "options": {"profile": true, "profile_types": ["memory"]}}),
        ),
        200,
        &mut errors,
    );
    assert!(profiled["profile"]["metrics"].is_array(), "{profiled}");
    let write = run(
        Call::post(
            "/api/v1/gremlin",
            json!({"query": "g.add_v(\"city\").property(\"name\", \"x\").iterate()"}),
        ),
        200,
        &mut errors,
    );
    assert_eq!(write["counters"]["vertices_created"], 1, "{write}");
    run(
        Call::post("/api/v1/cancel", json!({"run_id": 1})),
        200,
        &mut errors,
    );
    run(Call::post("/api/v1/cancel", json!({})), 200, &mut errors);

    // Saved queries.
    let defined = run(
        Call::post(
            "/api/v1/queries/define",
            json!({"name": "older", "params": [{"name": "min", "schema": {"type": "integer"},
                   "default": 30}],
                   "body": "fn older(min) { g.v().has(\"age\", gt(min)).values(\"name\") }"}),
        ),
        200,
        &mut errors,
    );
    run(Call::get("/api/v1/queries"), 200, &mut errors);
    run(
        Call::get("/api/v1/queries/get?name=older"),
        200,
        &mut errors,
    );
    run(
        Call::post(
            "/api/v1/query",
            json!({"name": "older", "params": {"min": 29}}),
        ),
        200,
        &mut errors,
    );
    run(
        Call::post(
            "/api/v1/queries/define",
            json!({"name": "people", "language": "gql",
                   "body": "MATCH (p:person) RETURN p.name AS name"}),
        ),
        200,
        &mut errors,
    );
    let gql_saved = run(
        Call::post("/api/v1/query", json!({"name": "people"})),
        200,
        &mut errors,
    );
    assert_eq!(gql_saved["columns"], json!(["name"]), "{gql_saved}");

    // Schema.
    let schema_text = inferred.to_string();
    run(
        Call::post_text("/api/v1/schema/validate", &schema_text),
        200,
        &mut errors,
    );
    let set = run(
        Call::post_text("/api/v1/schema/set?mode=open", &schema_text),
        200,
        &mut errors,
    );
    let revision = set["revision"].as_str().unwrap_or_default().to_string();
    run(Call::get("/api/v1/schema/stored"), 200, &mut errors);
    run(
        Call::post_text(
            "/api/v1/schema/patch",
            r#"{"vertices": {"town": {"schema": {"type": "object"}}}}"#,
        )
        .header("Content-Type", "application/merge-patch+json")
        .header("If-Match", &format!("\"{revision}\"")),
        200,
        &mut errors,
    );
    let query_revision = defined["revision"].as_str().unwrap_or_default().to_string();
    run(
        Call::post("/api/v1/queries/drop", json!({"name": "older"}))
            .header("If-Match", &format!("\"{query_revision}\"")),
        200,
        &mut errors,
    );
    run(
        Call::post("/api/v1/queries/drop", json!({"name": "older"})),
        200,
        &mut errors,
    );

    // Failures: a problem document with the status of its code, listed by the operation.
    let failures: Vec<(Call, u16)> = vec![
        (Call::post_text("/api/v1/gql", "{"), 400),
        (
            Call::post_text("/api/v1/gql", r#"{"query": "MATCH"}"#)
                .header("Content-Type", "text/plain"),
            415,
        ),
        (
            Call::post("/api/v1/gql", json!({"query": "MATCH (", "runId": 1})),
            400,
        ),
        (Call::post("/api/v1/gql", json!({"query": "MATCH ("})), 400),
        (Call::post("/api/v1/gql", json!({"params": {}})), 400),
        (
            Call::post("/api/v1/gql", json!({"query": "RETURN $missing AS x"})),
            400,
        ),
        (
            Call::post("/api/v1/gremlin", json!({"query": "g.v().nope()"})),
            400,
        ),
        (Call::post("/api/v1/gremlin", json!({"query": "g.v("})), 400),
        (
            Call::post_text(
                "/api/v1/gremlin",
                r#"{"query": "x", "params": {"x": 99999999999999999999}}"#,
            ),
            400,
        ),
        (
            Call::post(
                "/api/v1/gremlin",
                json!({"query": "g.v().to_list()", "options": {"limit": 1}}),
            ),
            422,
        ),
        (
            Call::post(
                "/api/v1/gremlin",
                json!({"query": "g.v().math(\"_ / 0\").to_list()"}),
            ),
            422,
        ),
        (
            Call::post(
                "/api/v1/gremlin",
                json!({"query": "g.v()", "options": {"timeout_ms": 0}}),
            ),
            400,
        ),
        (
            Call::post(
                "/api/v1/gremlin",
                json!({"query": "g.add_v(\"x\").iterate()"}),
            )
            .read_only(),
            403,
        ),
        (Call::post("/api/v1/query", json!({"name": "nope"})), 404),
        (
            Call::post(
                "/api/v1/query",
                json!({"name": "people", "params": {"x": 1}}),
            ),
            400,
        ),
        (Call::post("/api/v1/cancel", json!({"runId": 1})), 400),
        (
            Call::post("/api/v1/cancel", json!({"run_id": "seven"})),
            400,
        ),
        (
            Call::post("/api/v1/queries/define", json!({"name": "", "body": "x"})),
            400,
        ),
        (
            Call::post(
                "/api/v1/queries/define",
                json!({"name": "people", "language": "gql", "body": "MATCH (p) RETURN p"}),
            )
            .header("If-None-Match", "*"),
            412,
        ),
        (
            Call::post("/api/v1/queries/drop", json!({"name": "people"}))
                .header("If-Match", "\"stale\""),
            412,
        ),
        (Call::post("/api/v1/queries/drop", json!({})), 400),
        (
            Call::post_text("/api/v1/schema/set", &schema_text).header("If-Match", "\"stale\""),
            412,
        ),
        (
            Call::post_text("/api/v1/schema/set", r#"{"vertices": 1}"#),
            400,
        ),
        (
            Call::post_text("/api/v1/schema/set", &schema_text).read_only(),
            403,
        ),
        (
            Call::post_text("/api/v1/schema/patch", r#"{"vertices": {"a": {"x": 1}}}"#),
            400,
        ),
        (Call::post_text("/api/v1/schema/validate", "not json"), 400),
        (
            Call::post_text("/api/v1/schema/validate", "{}").header("Content-Type", "text/xml"),
            415,
        ),
    ];
    for (call, status) in failures {
        run(call, status, &mut errors);
    }
    // An anonymous cancel names no runs.
    let anonymous = Request::new(Method::Post, "/api/v1/cancel", Cursor::new(b"{}".to_vec()))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(2));
    let answer = handle(&context, anonymous);
    let body: Value = serde_json::from_slice(answer.body()).unwrap_or(Value::Null);
    let (spec, op) = specs.operation("post", "/api/v1/cancel");
    check(
        spec,
        &json!({"$ref": "#/components/schemas/Problem"}),
        &body,
        "anonymous cancel",
        &mut errors,
    );
    assert!(
        op["x-graphersal-error-codes"]
            .as_array()
            .is_some_and(|codes| codes.contains(&body["code"])),
        "{body}"
    );

    for (method, path) in CLIENT_CORE {
        assert!(
            walked.contains(&(method.to_string(), path.to_string())),
            "{method} {path} was not walked"
        );
    }
    assert!(
        errors.is_empty(),
        "answers against the spec:\n{}",
        errors.join("\n")
    );
}

#[test]
fn the_validator_checks_every_keyword_the_client_core_schemas_use() {
    let specs = Specs::load();
    let mut bad = Vec::new();
    for (method, path) in CLIENT_CORE {
        let (spec, op) = specs.operation(method, path);
        let mut seen = BTreeSet::new();
        for (status, response) in op["responses"].as_object().expect("responses") {
            let response = match response.get("$ref").and_then(Value::as_str) {
                Some(target) => resolve(spec, target),
                None => response,
            };
            for media in response["content"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|m| m.1)
            {
                audit(
                    spec,
                    &media["schema"],
                    &format!("{method} {path} {status}"),
                    &mut seen,
                    &mut bad,
                );
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    // The validator itself.
    let spec = json!({"components": {"schemas": {"N": {"type": ["integer", "null"]}}}});
    let schema = json!({"type": "object", "required": ["a"], "additionalProperties": false,
        "properties": {"a": {"$ref": "#/components/schemas/N"},
                       "b": {"oneOf": [{"type": "string"}, {"type": "object", "not": {"required": ["x"]}}]},
                       "c": {"type": "array", "items": {"enum": [1, 2]}}}});
    let mut found = Vec::new();
    check(
        &spec,
        &schema,
        &json!({"a": 1, "b": "s", "c": [1, 2]}),
        "ok",
        &mut found,
    );
    assert!(found.is_empty(), "{found:?}");
    for wrong in [
        json!({"b": "s"}),
        json!({"a": "1"}),
        json!({"a": 1, "d": 0}),
        json!({"a": 1, "b": {"x": 1}}),
        json!({"a": 1, "c": [3]}),
    ] {
        let mut found = Vec::new();
        check(&spec, &schema, &wrong, "wrong", &mut found);
        assert_eq!(found.len(), 1, "{wrong}: {found:?}");
    }
}

// --- The code table, the markers and the shared components. ---------------------------------

/// The `x-graphersal-error-codes` block of `info` as the files hold it (the indentation of a key
/// of `info`, keys in the order code, name, title, status, retryable).
fn code_table_text() -> String {
    let mut out = String::from("\"x-graphersal-error-codes\": [\n");
    let entries: Vec<String> = ProblemCode::all()
        .iter()
        .map(|code| {
            format!(
                "      {{\n        \"code\": {},\n        \"name\": {},\n        \"title\": {},\n        \"status\": {},\n        \"retryable\": {}\n      }}",
                code.code(),
                Value::String(code.name().to_string()),
                Value::String(code.title().to_string()),
                code.status(),
                code.retryable()
            )
        })
        .collect();
    out.push_str(&entries.join(",\n"));
    out.push_str("\n    ]");
    out
}

#[test]
fn the_error_code_table_of_the_public_files_is_the_session_table() {
    let expected: Vec<Value> = ProblemCode::all()
        .iter()
        .map(|code| {
            json!({"code": code.code(), "name": code.name(), "title": code.title(),
                   "status": code.status(), "retryable": code.retryable()})
        })
        .collect();
    let update = std::env::var_os("GRAPHERSAL_UPDATE_OPENAPI_CODES").is_some();
    for file in PUBLIC_FILES {
        if update {
            let text = std::fs::read_to_string(path_of(file)).expect("the spec file");
            let start = text
                .find("\"x-graphersal-error-codes\": [\n      {\n        \"code\": 1,")
                .expect("the info block (the first entry is code 1)");
            let end = start
                + text[start..].find("\n    ]").expect("the end of the block")
                + "\n    ]".len();
            let rewritten = format!("{}{}{}", &text[..start], code_table_text(), &text[end..]);
            std::fs::write(path_of(file), rewritten).expect("the spec file is written");
        }
        let spec = spec(file);
        assert_eq!(
            spec["info"]["x-graphersal-error-codes"],
            Value::Array(expected.clone()),
            "{file}: regenerate with GRAPHERSAL_UPDATE_OPENAPI_CODES=1 cargo test -p graphersal-serve --all-features spec_tests"
        );
    }
    // The block text is exactly what the update writes (so an update changes nothing else).
    let text = std::fs::read_to_string(path_of("openapi.json")).expect("the spec file");
    assert!(text.contains(&code_table_text()));
}

#[test]
fn every_operation_says_whether_it_writes_and_the_client_core_is_marked() {
    let mut core = BTreeSet::new();
    for file in ALL_FILES {
        let spec = spec(file);
        for (method, path, op) in operations(&spec) {
            let writes = op["x-graphersal-writes"].as_bool();
            assert!(
                writes.is_some(),
                "{file}: {method} {path} lacks x-graphersal-writes"
            );
            // A parameter is named once (by `$ref` or inline).
            let mut parameters = BTreeSet::new();
            for parameter in op["parameters"].as_array().into_iter().flatten() {
                let parameter = match parameter.get("$ref").and_then(Value::as_str) {
                    Some(target) => resolve(&spec, target),
                    None => parameter,
                };
                let key = format!("{} {}", parameter["in"], parameter["name"]);
                assert!(
                    parameters.insert(key.clone()),
                    "{file}: {method} {path}: the parameter {key} twice"
                );
            }
            let endpoint = ["/api/v1/", "/api/ui/", "/api/"]
                .iter()
                .find_map(|prefix| path.strip_prefix(prefix));
            let http = match method.as_str() {
                "get" => Method::Get,
                "post" => Method::Post,
                "delete" => Method::Delete,
                other => panic!("{other}"),
            };
            if let Some(access) = endpoint.and_then(|e| route_access(&http, e)) {
                assert_eq!(
                    writes,
                    Some(access != RouteAccess::Read),
                    "{file}: {method} {path}: x-graphersal-writes against api/access.rs ({access:?})"
                );
                assert_eq!(
                    op.get("x-graphersal-query").and_then(Value::as_bool),
                    (access == RouteAccess::Query).then_some(true),
                    "{file}: {method} {path}: x-graphersal-query"
                );
            }
            if op.get("x-graphersal-client-core").is_some() {
                assert_eq!(
                    op["x-graphersal-client-core"], true,
                    "{file}: {method} {path}"
                );
                assert_ne!(file, "openapi-ui.json", "{method} {path}");
                core.insert((method.clone(), path.clone()));
                let codes = op["x-graphersal-error-codes"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{method} {path} lists no error codes"));
                for code in codes {
                    let code = code.as_u64().expect("a code number") as u16;
                    let entry = ProblemCode::of(code).unwrap_or_else(|| {
                        panic!("{method} {path}: code {code} is not in the table")
                    });
                    assert!(
                        op["responses"].get(entry.status().to_string()).is_some(),
                        "{method} {path}: code {code} answers {}, which is not described",
                        entry.status()
                    );
                }
                let ok = &op["responses"]["200"]["content"]["application/json"]["schema"];
                assert!(
                    ok.as_object().is_some_and(|schema| !schema.is_empty()),
                    "{method} {path}: the 200 answer has no schema"
                );
            } else {
                assert!(
                    op.get("x-graphersal-error-codes").is_none(),
                    "{file}: {method} {path}: error codes outside the client core"
                );
            }
        }
    }
    let expected: BTreeSet<(String, String)> = CLIENT_CORE
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    assert_eq!(core, expected);
}

#[test]
fn every_error_response_is_a_problem_document() {
    for file in ALL_FILES {
        let spec = spec(file);
        let problem = json!({"schema": {"$ref": "#/components/schemas/Problem"}});
        for (method, path, op) in operations(&spec) {
            for (status, response) in op["responses"].as_object().expect("responses") {
                // The readiness probe answers `{status}`, never a problem.
                if status.as_str() < "400" || path == "/readyz" {
                    continue;
                }
                let response = match response.get("$ref").and_then(Value::as_str) {
                    Some(target) => resolve(&spec, target),
                    None => response,
                };
                assert_eq!(
                    response["content"],
                    json!({"application/problem+json": problem}),
                    "{file}: {method} {path} {status}"
                );
                if status == "503" {
                    assert!(
                        response["headers"].get("Retry-After").is_some(),
                        "{file}: {method} {path}: 503 without Retry-After"
                    );
                }
            }
        }
        // `Problem` has the members of graphersal-session's `Problem` (plus the host's `login`,
        // graphersal-server's schema is the same: its generator requires equal content).
        let schema = &spec["components"]["schemas"]["Problem"];
        let members: BTreeSet<&str> = schema["properties"]
            .as_object()
            .expect("Problem properties")
            .keys()
            .map(String::as_str)
            .collect();
        let expected: BTreeSet<&str> = [
            "type",
            "title",
            "status",
            "detail",
            "instance",
            "code",
            "retryable",
            "help",
            "details",
            "login",
        ]
        .into_iter()
        .collect();
        assert_eq!(members, expected, "{file}");
        assert_eq!(
            schema["required"],
            json!(["type", "title", "status", "detail", "code", "retryable"]),
            "{file}"
        );
        assert!(
            schema.get("additionalProperties").is_none(),
            "{file}: extensions are allowed"
        );
    }
}

#[test]
fn a_component_of_both_public_files_has_one_content() {
    let data = spec("openapi.json");
    let admin = spec("openapi-admin.json");
    let ui = spec("openapi-ui.json");
    let mut shared = 0;
    for (kind, items) in data["components"].as_object().expect("components") {
        for (name, content) in items.as_object().expect("component kind") {
            if let Some(other) = admin["components"][kind].get(name) {
                shared += 1;
                assert_eq!(
                    content, other,
                    "components.{kind}.{name} differs between the files"
                );
            }
            if let Some(other) = ui["components"][kind].get(name) {
                assert_eq!(
                    content, other,
                    "components.{kind}.{name} differs in the UI file"
                );
            }
        }
    }
    assert!(shared >= 10, "{shared}");
    // Every $ref of a file points into that file.
    for file in ALL_FILES {
        let spec = spec(file);
        let mut refs = Vec::new();
        collect_refs(&spec, &mut refs);
        for target in refs {
            assert!(
                target
                    .strip_prefix('#')
                    .and_then(|pointer| spec.pointer(pointer))
                    .is_some(),
                "{file}: {target} does not exist"
            );
        }
    }
}

fn collect_refs(value: &Value, refs: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "$ref"
                    && let Some(target) = child.as_str()
                {
                    refs.push(target.to_string());
                }
                collect_refs(child, refs);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_refs(item, refs)),
        _ => {}
    }
}
