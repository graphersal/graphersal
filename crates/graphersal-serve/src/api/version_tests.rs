//! Tests of the versioned paths (`api/version.rs`) and the three OpenAPI files: every routed
//! endpoint is described in exactly one file, under its versioned path and its deprecated alias;
//! the aliases match their successors; the UI file marks every operation internal. At the
//! boundary (a real session thread on `modern`, no HTTP): the versioned paths answer, the aliases
//! answer the same with `Deprecation` and `Link`, a misplaced path is a `404` naming the right
//! one, `GET /api/info` names the files and the prefixes, the files are served at every path.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use graphersal_session::SessionPresets;
use serde_json::Value;

use super::version::{ApiClass, DEPRECATED_SINCE, DEPRECATION_HEADER, class_of, openapi_file_of};
use crate::context::{Context, Runner, spawn_session};
use crate::handle;
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request, Response};

const HOST: &str = "127.0.0.1:8080";

/// The three files by class, read from the crate's directory.
fn files() -> BTreeMap<&'static str, (ApiClass, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = BTreeMap::new();
    for (name, class) in [
        ("openapi.json", ApiClass::Data),
        ("openapi-admin.json", ApiClass::Admin),
        ("openapi-ui.json", ApiClass::Ui),
    ] {
        let text = std::fs::read_to_string(dir.join(name)).expect("the file exists");
        let spec: Value = serde_json::from_str(&text).expect("valid JSON");
        files.insert(name, (class, spec));
    }
    files
}

/// Every `(method, endpoint)` arm of the router's source (`api/mod.rs`, `api/store.rs`) plus the
/// layout endpoints (routed as one arm), like the CLI's openapi test reads them.
fn routed() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut routes = Vec::new();
    for source in ["src/api/mod.rs", "src/api/store.rs"] {
        let text = std::fs::read_to_string(dir.join(source)).expect("the source exists");
        for line in text.lines() {
            let line = line.trim();
            for method in ["Get", "Post", "Delete"] {
                let start = format!("(Method::{method}, \"");
                if let Some(rest) = line.strip_prefix(start.as_str())
                    && let Some(endpoint) = rest.split('"').next()
                {
                    routes.push((method.to_lowercase(), endpoint.to_string()));
                }
            }
        }
    }
    for endpoint in ["layout", "layout/step", "layout/cancel"] {
        routes.push(("post".into(), endpoint.into()));
    }
    routes
}

/// The class an `/api/...` path of a file belongs to (`{id}` segments cut), or the file class of
/// an OpenAPI path; `None` for `/mcp` and the probes (the data file's).
fn class_of_path(path: &str) -> Option<ApiClass> {
    if let Some(file) = openapi_file_of(path) {
        return Some(file);
    }
    let rest = path.strip_prefix("/api/")?;
    let endpoint = rest
        .strip_prefix("v1/")
        .or_else(|| rest.strip_prefix("ui/"))
        .unwrap_or(rest);
    let endpoint = endpoint.split("/{").next().unwrap_or(endpoint);
    class_of(endpoint)
}

#[test]
fn every_routed_endpoint_is_in_exactly_one_file() {
    let files = files();
    // No path is described in two files.
    let mut owner: BTreeMap<String, &str> = BTreeMap::new();
    for (name, (_, spec)) in &files {
        for path in spec["paths"].as_object().expect("paths").keys() {
            if let Some(other) = owner.insert(path.clone(), name) {
                panic!("{path} is described in {other} and {name}");
            }
        }
    }
    // Every path sits in the file of its class (`/mcp` and the probes in the data file).
    for (path, name) in &owner {
        let class = class_of_path(path).unwrap_or(ApiClass::Data);
        assert_eq!(files[name].0, class, "{path} is in {name}");
    }
    // Every routed endpoint: its versioned path and its alias, both in the file of its class.
    let routes = routed();
    assert!(routes.len() > 80, "{routes:?}");
    for (method, endpoint) in routes {
        let class = class_of(&endpoint)
            .unwrap_or_else(|| panic!("{method} {endpoint} is not classified (api/version.rs)"));
        let (name, (_, spec)) = files
            .iter()
            .find(|(_, (c, _))| *c == class)
            .expect("a file per class");
        for path in [
            format!("{}{endpoint}", class.prefix()),
            format!("/api/{endpoint}"),
        ] {
            assert!(
                spec["paths"][&path].get(&method).is_some(),
                "{method} {path} is missing in {name}"
            );
        }
    }
}

#[test]
fn every_alias_matches_its_successor() {
    let ignored = [
        "operationId",
        "summary",
        "description",
        "deprecated",
        "x-deprecated-since",
        "x-replacement",
    ];
    let strip = |op: &Value| -> Value {
        let mut op = op.clone();
        if let Some(map) = op.as_object_mut() {
            for key in ignored {
                map.remove(key);
            }
        }
        op
    };
    let mut aliases = 0;
    for (name, (class, spec)) in files() {
        let paths = spec["paths"].as_object().expect("paths");
        let mut operation_ids = BTreeSet::new();
        for (path, item) in paths {
            for (method, op) in item.as_object().expect("a path item") {
                let id = op["operationId"].as_str().expect("an operationId");
                assert!(operation_ids.insert(id.to_string()), "{name}: {id} twice");
                assert_eq!(
                    op.get("x-internal")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    class == ApiClass::Ui,
                    "{name} {method} {path}: x-internal"
                );
                let legacy = path.starts_with("/api/")
                    && !path.starts_with("/api/v1/")
                    && !path.starts_with("/api/ui/");
                // `/api/info` is the version-neutral discovery endpoint: no alias, but the same
                // operation as `/api/v1/info`.
                let successor = match op.get("x-replacement").and_then(Value::as_str) {
                    Some(successor) => {
                        assert!(legacy, "{name} {method} {path}: only an alias is replaced");
                        assert_eq!(op["deprecated"], true, "{name} {method} {path}");
                        assert_eq!(op["x-deprecated-since"], DEPRECATED_SINCE, "{path}");
                        aliases += 1;
                        successor.to_string()
                    }
                    None if path == "/api/info" => "/api/v1/info".to_string(),
                    None => {
                        assert!(!legacy, "{name} {method} {path} is no alias");
                        assert!(op.get("deprecated").is_none(), "{name} {method} {path}");
                        continue;
                    }
                };
                let target = &paths
                    .get(&successor)
                    .unwrap_or_else(|| panic!("{name}: {successor} is not described"))[method];
                assert_eq!(strip(op), strip(target), "{name} {method} {path}");
                let own = op["description"].as_str().unwrap_or_default();
                let theirs = target["description"].as_str().unwrap_or_default();
                assert!(own.ends_with(theirs), "{name} {method} {path}: description");
            }
        }
        assert_eq!(
            spec["info"]
                .get("x-internal")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            class == ApiClass::Ui,
            "{name}"
        );
        // Only the UI file is EXPERIMENTAL; the public files carry no such marker.
        let experimental = class == ApiClass::Ui;
        assert_eq!(
            spec["info"].get("x-experimental").and_then(Value::as_bool),
            experimental.then_some(true),
            "{name}"
        );
        assert_eq!(
            spec["info"]["title"]
                .as_str()
                .unwrap_or_default()
                .contains("EXPERIMENTAL"),
            experimental,
            "{name}"
        );
    }
    assert!(aliases > 90, "{aliases}");
}

/// A session thread with the `modern` sample.
fn context_at(mount: Option<&str>) -> Arc<Context> {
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
    Context::builder(
        Runner::Session(jobs),
        HostCheck::new(Exposure::Loopback, 8080, &format!("http://{HOST}/")),
    )
    .mount_path(mount.map(str::to_string))
    .build()
}

fn call(context: &Arc<Context>, method: Method, url: &str, body: &str) -> Response {
    let mut request = Request::new(method.clone(), url, Cursor::new(body.as_bytes().to_vec()))
        .with_header("Host", HOST)
        .with_header("X-Graphersal-Client", "tab-1");
    if method != Method::Get {
        request = request
            .with_header("Content-Type", "application/json")
            .with_body_length(Some(body.len()));
    }
    handle(context, request)
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn body_json(response: &Response) -> Value {
    serde_json::from_slice(response.body()).expect("a JSON answer")
}

#[test]
fn versioned_paths_answer_and_aliases_say_they_are_deprecated() {
    let context = context_at(None);
    let gql = r#"{"query": "MATCH (p:person) RETURN count(*) AS n"}"#;
    let new = call(&context, Method::Post, "/api/v1/gql", gql);
    assert_eq!(new.status(), 200);
    assert_eq!(body_json(&new)["results"][0]["n"], 4);
    assert_eq!(header(&new, "Deprecation"), None);
    assert_eq!(header(&new, "Link"), None);

    let old = call(&context, Method::Post, "/api/gql", gql);
    assert_eq!(old.status(), 200);
    assert_eq!(
        body_json(&old),
        body_json(&new),
        "the alias answers the same"
    );
    assert_eq!(header(&old, "Deprecation"), Some(DEPRECATION_HEADER));
    assert_eq!(
        header(&old, "Link"),
        Some(
            "</api/v1/gql>; rel=\"successor-version\", </openapi.json>; rel=\"deprecation\"; \
             type=\"application/json\""
        )
    );

    // A UI endpoint under /api/ui/, its alias pointing there.
    let view = call(&context, Method::Get, "/api/ui/graph-view?maxNodes=3", "");
    assert_eq!(view.status(), 200);
    let old_view = call(&context, Method::Get, "/api/graph-view?maxNodes=3", "");
    assert_eq!(old_view.status(), 200);
    assert_eq!(
        header(&old_view, "Link"),
        Some(
            "</api/ui/graph-view>; rel=\"successor-version\", </openapi-ui.json>; \
             rel=\"deprecation\"; type=\"application/json\""
        )
    );
    // An error of an alias carries the headers too (a wrong method).
    let wrong = call(&context, Method::Get, "/api/gql", "");
    assert_eq!(wrong.status(), 405);
    assert_eq!(header(&wrong, "Deprecation"), Some(DEPRECATION_HEADER));

    // Misplaced: a UI endpoint under /api/v1/, a public one under /api/ui/.
    for (url, home) in [
        ("/api/v1/graph-view", "/api/ui/graph-view"),
        ("/api/ui/gql", "/api/v1/gql"),
        ("/api/ui/store/summary", "/api/v1/store/summary"),
    ] {
        let answer = call(&context, Method::Get, url, "");
        assert_eq!(answer.status(), 404, "{url}");
        assert_eq!(
            body_json(&answer)["detail"],
            format!("unknown endpoint {url}: it is served at {home}")
        );
    }
    // The store and admin endpoints under /api/v1/ reach their routers.
    let store = call(&context, Method::Get, "/api/v1/store", "");
    assert_ne!(
        store.status(),
        404,
        "{}",
        String::from_utf8_lossy(store.body())
    );

    // The discovery endpoint: unversioned without deprecation, and under /api/v1/.
    let info = call(&context, Method::Get, "/api/info", "");
    assert_eq!(header(&info, "Deprecation"), None);
    let info = body_json(&info);
    assert_eq!(info["protocol"], "graphersal/1");
    assert_eq!(info["apiPaths"]["v1"], "/api/v1");
    assert_eq!(info["apiPaths"]["ui"], "/api/ui");
    assert_eq!(info["openapiFiles"]["data"], "/openapi.json");
    assert_eq!(info["openapiFiles"]["admin"], "/openapi-admin.json");
    assert_eq!(info["openapiFiles"]["ui"], "/openapi-ui.json");
    let v1_info = body_json(&call(&context, Method::Get, "/api/v1/info", ""));
    assert_eq!(v1_info["apiPaths"], info["apiPaths"]);
}

#[test]
fn the_openapi_files_are_served_at_every_path() {
    let context = context_at(None);
    for (path, title, deprecated) in [
        ("/openapi.json", "data access", false),
        ("/api/v1/openapi.json", "data access", false),
        ("/api/openapi.json", "data access", true),
        ("/openapi-admin.json", "database management", false),
        ("/api/v1/openapi-admin.json", "database management", false),
        ("/openapi-ui.json", "NOT A PUBLIC API", false),
        ("/api/ui/openapi.json", "NOT A PUBLIC API", false),
    ] {
        let answer = call(&context, Method::Get, path, "");
        assert_eq!(answer.status(), 200, "{path}");
        let spec = body_json(&answer);
        assert!(
            spec["info"]["title"]
                .as_str()
                .unwrap_or_default()
                .contains(title),
            "{path}: {}",
            spec["info"]["title"]
        );
        assert_eq!(spec["info"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            header(&answer, "Deprecation").is_some(),
            deprecated,
            "{path}"
        );
    }
}

#[test]
fn a_mounted_context_links_the_successor_under_its_mount() {
    let context = context_at(Some("/db/acme"));
    // The host strips the mount before routing.
    let old = call(&context, Method::Get, "/api/statistics", "");
    assert_eq!(old.status(), 200);
    assert_eq!(
        header(&old, "Link"),
        Some(
            "</db/acme/api/v1/statistics>; rel=\"successor-version\", \
             </db/acme/openapi.json>; rel=\"deprecation\"; type=\"application/json\""
        )
    );
    let info = body_json(&call(&context, Method::Get, "/api/v1/info", ""));
    assert_eq!(info["apiPaths"]["v1"], "/db/acme/api/v1");
    assert_eq!(info["openapiFiles"]["admin"], "/db/acme/openapi-admin.json");
}

/// The playground's list of UI endpoints (`playground/js/engine/http-engine.js` `UI_ENDPOINTS`,
/// where it builds its URLs) equals the UI class of the router: every UI endpoint of the UI file
/// but the AI Chat's (`ai/*`, matched by prefix there). Skipped outside a checkout.
#[test]
fn the_playground_names_the_same_ui_endpoints() {
    let engine =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../playground/js/engine/http-engine.js");
    let Ok(text) = std::fs::read_to_string(engine) else {
        return;
    };
    let start = text.find("UI_ENDPOINTS = ").expect("UI_ENDPOINTS");
    let end = start + text[start..].find("]))").expect("the end of UI_ENDPOINTS");
    let listed: BTreeSet<String> = text[start..end]
        .split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect();
    let (_, spec) = &files()["openapi-ui.json"];
    let ui: BTreeSet<String> = spec["paths"]
        .as_object()
        .expect("paths")
        .keys()
        .filter_map(|path| path.strip_prefix("/api/ui/"))
        .filter(|endpoint| !endpoint.starts_with("ai/") && *endpoint != "openapi.json")
        .map(str::to_string)
        .collect();
    assert_eq!(listed, ui);
    for endpoint in &listed {
        assert_eq!(class_of(endpoint), Some(ApiClass::Ui), "{endpoint}");
    }
}
