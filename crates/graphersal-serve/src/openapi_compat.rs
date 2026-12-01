//! The compatibility check of the two PUBLIC OpenAPI files (`openapi.json`, data access;
//! `openapi-admin.json`, database management) against the snapshot of the last released
//! versions in `openapi-released/` (user decision 2026-12-01). It never fails on a break: it
//! WARNS (stderr) and writes `target/openapi-compat-report.md` with three sections:
//!
//! - breaking changes of non-deprecated elements: a removed path or method, a removed 2xx
//!   response or media type, a removed response field, a removed request body field, a removed
//!   enum value, a new required request parameter or field (or an optional one became
//!   required), a request body that became required, a changed type (a response type that
//!   widens, a request type that narrows), an operation that moved from a public file to the UI
//!   file;
//! - removals of elements the snapshot already marked deprecated (normal retirement, info);
//! - newly deprecated elements (info), with a warning when `x-deprecated-since` or
//!   `x-replacement` is missing.
//!
//! Additive changes (new paths, methods, optional parameters and fields, response fields, enum
//! values) and every change of the UI file are not reported. Moving an operation between the
//! two public files is no change. The release step: review the report, put every remaining break
//! into the release notes with a minor bump, then refresh the snapshot with
//! `GRAPHERSAL_UPDATE_OPENAPI_SNAPSHOT=1 cargo test -p graphersal-serve --all-features
//! openapi_compat` (`book/src/for_developers/release_plan.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// What the comparison found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// Breaking changes of non-deprecated elements.
    pub(crate) breaking: Vec<String>,
    /// Removals of elements already deprecated in the snapshot.
    pub(crate) retired: Vec<String>,
    /// Elements deprecated now that the snapshot did not mark deprecated.
    pub(crate) deprecated: Vec<String>,
    /// Missing deprecation metadata (`x-deprecated-since`, `x-replacement`).
    pub(crate) warnings: Vec<String>,
}

const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

/// One operation with the document its `$ref`s resolve in.
#[derive(Clone, Copy)]
struct Op<'a> {
    doc: &'a Value,
    op: &'a Value,
    item: &'a Value,
}

/// Every operation of `docs`, by `(path, method)`.
fn operations<'a>(docs: &[&'a Value]) -> BTreeMap<(String, String), Op<'a>> {
    let mut ops = BTreeMap::new();
    for doc in docs {
        let Some(paths) = doc.get("paths").and_then(Value::as_object) else {
            continue;
        };
        for (path, item) in paths {
            let item = resolve(doc, item);
            for method in METHODS {
                if let Some(op) = item.get(method) {
                    ops.insert((path.clone(), method.to_string()), Op { doc, op, item });
                }
            }
        }
    }
    ops
}

/// `value` with its local `$ref`s followed (at most 32).
fn resolve<'a>(doc: &'a Value, mut value: &'a Value) -> &'a Value {
    for _ in 0..32 {
        let Some(target) = value
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix('#'))
        else {
            break;
        };
        match doc.pointer(target) {
            Some(next) => value = next,
            None => break,
        }
    }
    value
}

fn is_deprecated(value: &Value) -> bool {
    value.get("deprecated").and_then(Value::as_bool) == Some(true)
}

/// The types a schema names (`type` as a string or a list); empty when it names none.
fn types(schema: &Value) -> BTreeSet<String> {
    match schema.get("type") {
        Some(Value::String(t)) => BTreeSet::from([t.clone()]),
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => BTreeSet::new(),
    }
}

/// The values a schema allows by `enum` or `const`, or `None` when it lists none.
fn enumeration(schema: &Value) -> Option<Vec<Value>> {
    if let Some(Value::Array(values)) = schema.get("enum") {
        return Some(values.clone());
    }
    schema.get("const").map(|value| vec![value.clone()])
}

fn required(schema: &Value) -> BTreeSet<String> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a schema is read by the server (a request) or by the client (a response).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Request,
    Response,
}

struct Walk<'r, 'a> {
    old_doc: &'a Value,
    new_doc: &'a Value,
    report: &'r mut Report,
}

impl Walk<'_, '_> {
    fn schema(&mut self, old: &Value, new: &Value, direction: Direction, at: &str, depth: usize) {
        if depth > 24 {
            return;
        }
        let old = resolve(self.old_doc, old);
        let new = resolve(self.new_doc, new);
        let (old_types, new_types) = (types(old), types(new));
        if !old_types.is_empty() && !new_types.is_empty() {
            // A response may narrow its type, a request may widen what it accepts.
            let broken = match direction {
                Direction::Response => !new_types.is_subset(&old_types),
                Direction::Request => !old_types.is_subset(&new_types),
            };
            if broken {
                self.report.breaking.push(format!(
                    "{at}: type changed from {old_types:?} to {new_types:?}"
                ));
            }
        }
        if let (Some(old_values), Some(new_values)) = (enumeration(old), enumeration(new)) {
            for value in old_values.iter().filter(|v| !new_values.contains(v)) {
                self.report
                    .breaking
                    .push(format!("{at}: enum value {value} removed"));
            }
        }
        let empty = serde_json::Map::new();
        let old_props = old
            .get("properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let new_props = new
            .get("properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        for (name, old_prop) in old_props {
            let field = format!("{at}.{name}");
            let old_prop_resolved = resolve(self.old_doc, old_prop);
            match new_props.get(name) {
                None if is_deprecated(old_prop_resolved) => self
                    .report
                    .retired
                    .push(format!("{field}: deprecated field removed")),
                None => self.report.breaking.push(match direction {
                    Direction::Response => format!("{field}: response field removed"),
                    Direction::Request => format!("{field}: request field removed"),
                }),
                Some(new_prop) => {
                    let new_prop_resolved = resolve(self.new_doc, new_prop);
                    if is_deprecated(new_prop_resolved) && !is_deprecated(old_prop_resolved) {
                        self.newly_deprecated(&field, new_prop_resolved);
                    }
                    self.schema(old_prop, new_prop, direction, &field, depth + 1);
                }
            }
        }
        if direction == Direction::Request {
            let old_required = required(old);
            for name in required(new).difference(&old_required) {
                self.report.breaking.push(if old_props.contains_key(name) {
                    format!("{at}.{name}: optional request field became required")
                } else {
                    format!("{at}.{name}: new required request field")
                });
            }
        }
        if let (Some(old_items), Some(new_items)) = (old.get("items"), new.get("items")) {
            self.schema(
                old_items,
                new_items,
                direction,
                &format!("{at}[]"),
                depth + 1,
            );
        }
    }

    fn newly_deprecated(&mut self, what: &str, element: &Value) {
        let since = element.get("x-deprecated-since").and_then(Value::as_str);
        let replacement = element.get("x-replacement").and_then(Value::as_str);
        self.report.deprecated.push(format!(
            "{what}: deprecated since {}, replacement {}",
            since.unwrap_or("?"),
            replacement.unwrap_or("?")
        ));
        if since.is_none() {
            self.report
                .warnings
                .push(format!("{what}: deprecated without x-deprecated-since"));
        }
        if replacement.is_none() {
            self.report
                .warnings
                .push(format!("{what}: deprecated without x-replacement"));
        }
    }
}

/// The parameters of an operation (its own over its path item's), by `(in, name)`.
fn parameters<'a>(op: &Op<'a>) -> BTreeMap<(String, String), &'a Value> {
    let mut params = BTreeMap::new();
    for list in [op.item.get("parameters"), op.op.get("parameters")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
    {
        for param in list {
            let param = resolve(op.doc, param);
            let key = (
                param["in"].as_str().unwrap_or_default().to_string(),
                param["name"].as_str().unwrap_or_default().to_string(),
            );
            params.insert(key, param);
        }
    }
    params
}

fn compare_operation(old: Op<'_>, new: Op<'_>, at: &str, report: &mut Report) {
    let mut walk = Walk {
        old_doc: old.doc,
        new_doc: new.doc,
        report,
    };
    // Parameters: a new required one, an optional one made required, a changed schema.
    let old_params = parameters(&old);
    for (key, param) in parameters(&new) {
        let what = format!("{at} parameter {} ({})", key.1, key.0);
        let required = param.get("required").and_then(Value::as_bool) == Some(true);
        match old_params.get(&key) {
            None if required => walk
                .report
                .breaking
                .push(format!("{what}: new required parameter")),
            None => {}
            Some(old_param) => {
                if required && old_param.get("required").and_then(Value::as_bool) != Some(true) {
                    walk.report
                        .breaking
                        .push(format!("{what}: optional parameter became required"));
                }
                if is_deprecated(param) && !is_deprecated(old_param) {
                    walk.newly_deprecated(&what, param);
                }
                if let (Some(o), Some(n)) = (old_param.get("schema"), param.get("schema")) {
                    walk.schema(o, n, Direction::Request, &what, 0);
                }
            }
        }
    }
    // The request body.
    let old_body = old.op.get("requestBody").map(|b| resolve(old.doc, b));
    let new_body = new.op.get("requestBody").map(|b| resolve(new.doc, b));
    if let Some(new_body) = new_body {
        let new_required = new_body.get("required").and_then(Value::as_bool) == Some(true);
        let old_required = old_body
            .and_then(|b| b.get("required"))
            .and_then(Value::as_bool)
            == Some(true);
        if new_required && !old_required {
            walk.report
                .breaking
                .push(format!("{at} request body: became required"));
        }
        if let Some(old_body) = old_body {
            for (media, old_media) in old_body
                .get("content")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                if let (Some(o), Some(n)) = (
                    old_media.get("schema"),
                    new_body["content"].get(media).and_then(|m| m.get("schema")),
                ) {
                    walk.schema(o, n, Direction::Request, &format!("{at} request"), 0);
                }
            }
        }
    }
    // The 2xx responses.
    for (status, old_response) in old
        .op
        .get("responses")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(status, _)| status.starts_with('2'))
    {
        let Some(new_response) = new.op["responses"].get(status) else {
            walk.report
                .breaking
                .push(format!("{at} response {status}: removed"));
            continue;
        };
        let old_response = resolve(old.doc, old_response);
        let new_response = resolve(new.doc, new_response);
        for (media, old_media) in old_response
            .get("content")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let Some(new_media) = new_response["content"].get(media) else {
                walk.report
                    .breaking
                    .push(format!("{at} response {status} {media}: removed"));
                continue;
            };
            if let (Some(o), Some(n)) = (old_media.get("schema"), new_media.get("schema")) {
                walk.schema(
                    o,
                    n,
                    Direction::Response,
                    &format!("{at} response {status}"),
                    0,
                );
            }
        }
    }
}

/// Compares the public files `new` with the snapshot `old`; `ui` is the current UI file (an
/// operation found there instead is reported as moved out of the public API).
pub(crate) fn compare(old: &[&Value], new: &[&Value], ui: Option<&Value>) -> Report {
    let mut report = Report::default();
    let old_ops = operations(old);
    let new_ops = operations(new);
    let ui_ops = operations(&ui.into_iter().collect::<Vec<_>>());
    for (key, old_op) in &old_ops {
        let at = format!("{} {}", key.1.to_uppercase(), key.0);
        let old_deprecated = is_deprecated(old_op.op);
        match new_ops.get(key) {
            None if old_deprecated => report
                .retired
                .push(format!("{at}: deprecated operation removed")),
            None if ui_ops.contains_key(key) => report.breaking.push(format!(
                "{at}: moved from the public API to the UI-internal file"
            )),
            None => report.breaking.push(format!("{at}: operation removed")),
            Some(new_op) => {
                // A deprecated element may go away entirely; changes of it are not reported.
                if old_deprecated {
                    continue;
                }
                if is_deprecated(new_op.op) {
                    let mut walk = Walk {
                        old_doc: old_op.doc,
                        new_doc: new_op.doc,
                        report: &mut report,
                    };
                    walk.newly_deprecated(&at, new_op.op);
                }
                compare_operation(*old_op, *new_op, &at, &mut report);
            }
        }
    }
    for list in [
        &mut report.breaking,
        &mut report.retired,
        &mut report.deprecated,
        &mut report.warnings,
    ] {
        list.sort();
    }
    report
}

impl Report {
    /// The Markdown report; `compared` describes what was compared with what.
    pub(crate) fn to_markdown(&self, compared: &str) -> String {
        let mut out = String::from("# OpenAPI compatibility report (public HTTP API)\n\n");
        let _ = writeln!(out, "{compared}\n");
        out.push_str(
            "Generated by `cargo test -p graphersal-serve --all-features openapi_compat`; it never \
             fails. Before a release: every remaining break goes into the release notes with a \
             minor bump, then refresh the snapshot with `GRAPHERSAL_UPDATE_OPENAPI_SNAPSHOT=1`.\n",
        );
        for (title, items) in [
            (
                "Breaking changes of non-deprecated elements",
                &self.breaking,
            ),
            (
                "Removals of deprecated elements (normal retirement)",
                &self.retired,
            ),
            ("Newly deprecated elements", &self.deprecated),
            ("Warnings", &self.warnings),
        ] {
            let _ = writeln!(out, "\n## {title} ({})\n", items.len());
            if items.is_empty() {
                out.push_str("None.\n");
            }
            for item in items {
                let _ = writeln!(out, "- {item}");
            }
        }
        out
    }
}

/// The public files and their snapshot names.
const PUBLIC_FILES: [&str; 2] = ["openapi.json", "openapi-admin.json"];

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// `$CARGO_TARGET_DIR/openapi-compat-report.md` (relative values against the workspace root),
/// else `<workspace>/target/openapi-compat-report.md`.
fn report_path() -> PathBuf {
    let workspace = crate_dir().join("../..");
    let workspace = workspace.canonicalize().unwrap_or(workspace);
    let target = match std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => workspace.join(dir),
        None => workspace.join("target"),
    };
    target.join("openapi-compat-report.md")
}

fn read(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// Writes to the process's stderr directly, past the test harness's capture.
fn stderr_uncaptured(text: &str) {
    use std::io::Write as _;
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

/// The check itself: compares the public files with `openapi-released/`, writes the report,
/// warns on stderr, never fails on a break. `GRAPHERSAL_UPDATE_OPENAPI_SNAPSHOT=1` copies the
/// current public files into `openapi-released/` instead (the release step).
#[test]
fn openapi_compat_report() {
    let dir = crate_dir();
    let released = dir.join("openapi-released");
    if std::env::var("GRAPHERSAL_UPDATE_OPENAPI_SNAPSHOT").is_ok_and(|v| !v.is_empty() && v != "0")
    {
        std::fs::create_dir_all(&released).expect("the snapshot directory");
        for name in PUBLIC_FILES {
            std::fs::copy(dir.join(name), released.join(name)).expect("the snapshot is written");
        }
        stderr_uncaptured("openapi-released/ refreshed from the public OpenAPI files\n");
        return;
    }
    let old: Vec<Value> = PUBLIC_FILES
        .iter()
        .map(|name| read(&released.join(name)))
        .collect();
    let new: Vec<Value> = PUBLIC_FILES
        .iter()
        .map(|name| read(&dir.join(name)))
        .collect();
    let ui = read(&dir.join("openapi-ui.json"));
    let report = compare(
        &old.iter().collect::<Vec<_>>(),
        &new.iter().collect::<Vec<_>>(),
        Some(&ui),
    );
    let mut versions: Vec<&str> = old
        .iter()
        .filter_map(|spec| spec["info"]["version"].as_str())
        .collect();
    versions.dedup();
    let compared = format!(
        "Compared: `crates/graphersal-serve/openapi.json` and `openapi-admin.json` (version {}) \
         against the snapshot `crates/graphersal-serve/openapi-released/` (version {}).",
        env!("CARGO_PKG_VERSION"),
        versions.join(", ")
    );
    let markdown = report.to_markdown(&compared);
    let path = report_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let written = std::fs::write(&path, &markdown).is_ok();
    let mut summary = format!(
        "openapi compat: {} breaking, {} retired, {} newly deprecated, {} warnings ({})\n",
        report.breaking.len(),
        report.retired.len(),
        report.deprecated.len(),
        report.warnings.len(),
        if written {
            path.display().to_string()
        } else {
            "report not written".to_string()
        }
    );
    for item in report.breaking.iter().chain(&report.warnings) {
        let _ = writeln!(summary, "  WARNING: {item}");
    }
    stderr_uncaptured(&summary);
}

mod tests {
    use serde_json::json;

    use super::*;

    /// A spec with one `GET /api/v1/thing` answering `{name, kind}` and taking `?limit`.
    fn base() -> Value {
        json!({
            "openapi": "3.1.0",
            "paths": {
                "/api/v1/thing": {
                    "get": {
                        "operationId": "getThing",
                        "parameters": [
                            {"in": "query", "name": "limit", "schema": {"type": "integer"}}
                        ],
                        "responses": {"200": {"description": "ok", "content": {
                            "application/json": {"schema": {"$ref": "#/components/schemas/Thing"}}
                        }}}
                    },
                    "post": {
                        "operationId": "postThing",
                        "requestBody": {"required": true, "content": {"application/json": {
                            "schema": {"type": "object", "properties": {
                                "name": {"type": "string"},
                                "mode": {"type": "string", "enum": ["a", "b"]}
                            }, "required": ["name"]}
                        }}},
                        "responses": {"200": {"description": "ok"}}
                    }
                }
            },
            "components": {"schemas": {"Thing": {"type": "object", "properties": {
                "name": {"type": "string"},
                "kind": {"type": "string", "enum": ["x", "y"]},
                "old": {"type": "string", "deprecated": true}
            }}}}
        })
    }

    fn check(new: &Value) -> Report {
        compare(&[&base()], &[new], None)
    }

    #[test]
    fn identical_specs_report_nothing() {
        assert_eq!(check(&base()), Report::default());
    }

    #[test]
    fn additive_changes_are_no_break() {
        let mut new = base();
        new["paths"]["/api/v1/other"] = json!({"get": {"responses": {}}});
        new["paths"]["/api/v1/thing"]["delete"] = json!({"responses": {}});
        new["paths"]["/api/v1/thing"]["get"]["parameters"]
            .as_array_mut()
            .unwrap()
            .push(json!({"in": "query", "name": "offset", "schema": {"type": "integer"}}));
        new["components"]["schemas"]["Thing"]["properties"]["extra"] = json!({"type": "integer"});
        new["components"]["schemas"]["Thing"]["properties"]["kind"]["enum"] =
            json!(["x", "y", "z"]);
        let request = &mut new["paths"]["/api/v1/thing"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"];
        request["properties"]["note"] = json!({"type": "string"});
        // A request field accepting more types is no break either.
        request["properties"]["name"]["type"] = json!(["string", "null"]);
        assert_eq!(check(&new), Report::default());
    }

    #[test]
    fn each_break_kind_is_reported() {
        // A removed path.
        let mut new = base();
        new["paths"]
            .as_object_mut()
            .unwrap()
            .remove("/api/v1/thing");
        let report = check(&new);
        assert_eq!(
            report.breaking,
            vec![
                "GET /api/v1/thing: operation removed",
                "POST /api/v1/thing: operation removed"
            ]
        );
        // A removed method.
        let mut new = base();
        new["paths"]["/api/v1/thing"]
            .as_object_mut()
            .unwrap()
            .remove("post");
        assert_eq!(
            check(&new).breaking,
            vec!["POST /api/v1/thing: operation removed"]
        );
        // A removed response field and a removed enum value.
        let mut new = base();
        let thing = &mut new["components"]["schemas"]["Thing"]["properties"];
        thing.as_object_mut().unwrap().remove("name");
        thing["kind"]["enum"] = json!(["x"]);
        assert_eq!(
            check(&new).breaking,
            vec![
                "GET /api/v1/thing response 200.kind: enum value \"y\" removed",
                "GET /api/v1/thing response 200.name: response field removed"
            ]
        );
        // An optional parameter became required; a new required request field; an optional
        // request field became required.
        let mut new = base();
        new["paths"]["/api/v1/thing"]["get"]["parameters"][0]["required"] = json!(true);
        new["paths"]["/api/v1/thing"]["post"]["requestBody"]["content"]["application/json"]["schema"]
            ["required"] = json!(["name", "mode", "id"]);
        assert_eq!(
            check(&new).breaking,
            vec![
                "GET /api/v1/thing parameter limit (query): optional parameter became required",
                "POST /api/v1/thing request.id: new required request field",
                "POST /api/v1/thing request.mode: optional request field became required"
            ]
        );
        // A changed type (a response field, a parameter).
        let mut new = base();
        new["components"]["schemas"]["Thing"]["properties"]["name"]["type"] = json!("integer");
        new["paths"]["/api/v1/thing"]["get"]["parameters"][0]["schema"]["type"] = json!("string");
        assert_eq!(
            check(&new).breaking,
            vec![
                "GET /api/v1/thing parameter limit (query): type changed from {\"integer\"} to {\"string\"}",
                "GET /api/v1/thing response 200.name: type changed from {\"string\"} to {\"integer\"}"
            ]
        );
        // Moved from a public file to the UI file.
        let mut new = base();
        let moved = new["paths"]
            .as_object_mut()
            .unwrap()
            .remove("/api/v1/thing")
            .unwrap();
        let ui = json!({"paths": {"/api/v1/thing": moved}, "components": base()["components"]});
        let report = compare(&[&base()], &[&new], Some(&ui));
        assert_eq!(
            report.breaking,
            vec![
                "GET /api/v1/thing: moved from the public API to the UI-internal file",
                "POST /api/v1/thing: moved from the public API to the UI-internal file"
            ]
        );
    }

    #[test]
    fn removing_a_deprecated_element_is_retirement_not_a_break() {
        let mut old = base();
        old["paths"]["/api/v1/thing"]["post"]["deprecated"] = json!(true);
        let mut new = base();
        new["paths"]["/api/v1/thing"]
            .as_object_mut()
            .unwrap()
            .remove("post");
        new["components"]["schemas"]["Thing"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("old");
        let report = compare(&[&old], &[&new], None);
        assert!(report.breaking.is_empty(), "{report:?}");
        assert_eq!(
            report.retired,
            vec![
                "GET /api/v1/thing response 200.old: deprecated field removed",
                "POST /api/v1/thing: deprecated operation removed"
            ]
        );
    }

    #[test]
    fn a_new_deprecation_is_listed_and_warns_without_its_metadata() {
        let mut new = base();
        new["paths"]["/api/v1/thing"]["get"]["deprecated"] = json!(true);
        new["paths"]["/api/v1/thing"]["get"]["x-deprecated-since"] = json!("0.11.0");
        new["paths"]["/api/v1/thing"]["get"]["x-replacement"] = json!("/api/v2/thing");
        new["components"]["schemas"]["Thing"]["properties"]["kind"]["deprecated"] = json!(true);
        let report = check(&new);
        assert!(report.breaking.is_empty(), "{report:?}");
        assert_eq!(
            report.deprecated,
            vec![
                "GET /api/v1/thing response 200.kind: deprecated since ?, replacement ?",
                "GET /api/v1/thing: deprecated since 0.11.0, replacement /api/v2/thing"
            ]
        );
        assert_eq!(
            report.warnings,
            vec![
                "GET /api/v1/thing response 200.kind: deprecated without x-deprecated-since",
                "GET /api/v1/thing response 200.kind: deprecated without x-replacement"
            ]
        );
        let markdown = report.to_markdown("test");
        assert!(
            markdown.contains("## Newly deprecated elements (2)"),
            "{markdown}"
        );
        assert!(markdown.contains("## Breaking changes of non-deprecated elements (0)"));
    }
}
