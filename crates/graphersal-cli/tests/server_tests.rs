//! Integration tests of `graphersal --server` (the DEV server): the binary is started on a free
//! port (`--port 0`, the address is the first stdout line) and driven with a minimal HTTP/1.1
//! client over `TcpStream`, the way the playground's `http-engine.js` calls it.
#![cfg(feature = "dev-server")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::Value;

/// A running server; killed when dropped.
struct DevServer {
    child: Child,
    port: u16,
}

impl Drop for DevServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A scratch directory with a minimal UI (`index.html`, `js/app.js`) and a secret file next to
/// it that must stay unreachable.
fn ui_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("graphersal_srv_{}_{name}", std::process::id()));
    let ui = base.join("ui");
    std::fs::create_dir_all(ui.join("js")).unwrap();
    std::fs::write(ui.join("index.html"), "<!doctype html><title>ui</title>").unwrap();
    std::fs::write(ui.join("js/app.js"), "export const x = 1;").unwrap();
    std::fs::write(base.join("secret.txt"), "top secret").unwrap();
    ui
}

fn start(args: &[&str]) -> DevServer {
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(args)
        .args(["--server", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("graphersal starts");
    let stdout = child.stdout.take().expect("stdout");
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let port = line
        .trim()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no address on stdout: {line:?}"));
    DevServer { child, port }
}

struct Answer {
    status: u16,
    headers: String,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

/// One request with `Connection: close`; `extra` are additional header lines.
/// Connects to the server; retried for a while when the client runs out of local ports (a long
/// fuzz run leaves thousands of connections in TIME_WAIT).
fn connect(port: u16) -> std::io::Result<TcpStream> {
    let mut attempt = 0;
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Err(err)
                if attempt < 200
                    && matches!(
                        err.kind(),
                        std::io::ErrorKind::AddrNotAvailable
                            | std::io::ErrorKind::ConnectionRefused
                    ) =>
            {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

fn request(port: u16, method: &str, path: &str, body: Option<&str>, extra: &[&str]) -> Answer {
    let mut stream = connect(port).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !extra.iter().any(|h| h.starts_with("Host:")) {
        head.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for h in extra {
        head.push_str(h);
        head.push_str("\r\n");
    }
    let body = body.unwrap_or("");
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let headers = String::from_utf8_lossy(&raw[..split]).to_string();
    let body = raw.get(split + 4..).unwrap_or_default();
    let status = headers
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    // tiny_http sends a body above 32 KiB with chunked transfer encoding.
    let body = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_vec()
    };
    Answer {
        status,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

/// The body bytes of a chunked HTTP/1.1 response.
fn dechunk(mut rest: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&rest[..eol])
            .ok()
            .and_then(|s| usize::from_str_radix(s.trim(), 16).ok())
            .unwrap_or(0);
        let data = &rest[eol + 2..];
        if size == 0 || data.len() < size {
            break;
        }
        body.extend_from_slice(&data[..size]);
        rest = data[size..].strip_prefix(b"\r\n").unwrap_or(&data[size..]);
    }
    body
}

const JSON: &str = "Content-Type: application/json";

fn get(port: u16, path: &str) -> Answer {
    request(port, "GET", path, None, &[])
}

fn post(port: u16, path: &str, body: &str) -> Answer {
    request(port, "POST", path, Some(body), &[JSON])
}

fn execute(port: u16, script: &str) -> Value {
    let body = serde_json::json!({ "script": script, "options": { "profile": true } });
    let answer = post(port, "/api/ui/execute", &body.to_string());
    assert_eq!(answer.status, 200, "{}", answer.body);
    answer.json()
}

/// The Graph panel's filter and degree columns over HTTP: `POST /api/ui/graph-view`, the
/// neighbourhood's `filter`/`degrees`, `POST /api/ui/graph-filter-query`, a bad filter's 422.
#[test]
fn graph_view_filter_and_degrees() {
    let ui = ui_dir("graph-filter");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    let filter = serde_json::json!({"vertices": {"person": [{"key": "age", "op": "gt", "value": 30}], "software": []}});
    let body = serde_json::json!({"maxNodes": 3, "degrees": true, "filter": filter});
    let answer = post(port, "/api/ui/graph-view", &body.to_string());
    assert_eq!(answer.status, 200, "{}", answer.body);
    let view = answer.json();
    assert_eq!(view["matchedNodes"], 4, "{view}");
    assert_eq!(view["vertexIds"].as_array().unwrap().len(), 3);
    assert_eq!(view["truncated"], true);
    assert_eq!(view["vertexInDegree"].as_array().unwrap().len(), 3);
    // Without filter and degrees the plain GET answers as before (no new fields).
    let plain = get(port, "/api/ui/graph-view?maxNodes=100&maxEdges=100").json();
    assert!(plain.get("matchedNodes").is_none() && plain.get("vertexInDegree").is_none());

    let n = post(
        port,
        "/api/ui/neighbourhood",
        r#"{"ids": ["1"], "degrees": true, "filter": {"vertices": {"software": []}}}"#,
    )
    .json();
    assert_eq!(n["vertexIds"], serde_json::json!(["3"]), "{n}");
    assert_eq!(n["vertexInDegree"], serde_json::json!([3]));

    let q = post(port, "/api/ui/graph-filter-query", &filter.to_string());
    assert_eq!(q.status, 200, "{}", q.body);
    let text = q.json()["query"].as_str().unwrap().to_string();
    assert!(text.contains(r#"has("age", P.gt(30))"#), "{text}");
    let r = execute(port, &text.replace(".to_list()", ".id().to_list()"));
    assert_eq!(
        r["execution"]["results"][0]["vertices"],
        serde_json::json!(["3", "4", "5", "6"]),
        "{r}"
    );

    let bad =
        serde_json::json!({"filter": {"vertices": {"person": [{"key": "age", "op": "near"}]}}});
    let answer = post(port, "/api/ui/graph-view", &bad.to_string());
    assert_eq!(answer.status, 422, "{}", answer.body);
    assert!(
        answer.body.contains("person") && answer.body.contains("near"),
        "{}",
        answer.body
    );
    assert_eq!(
        post(port, "/api/ui/graph-filter-query", "{\"x\": 1}").status,
        422
    );
}

/// The filter's "others visible" form over HTTP: hidden labels by name, every other label visible
/// (`matchedNodes` covers labels no list names), the neighbourhood's `unfiltered` counts and ids,
/// its query text.
#[test]
fn graph_filter_with_hidden_labels_and_neighbourhood_counts() {
    let ui = ui_dir("graph-filter-others");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    let filter = serde_json::json!({"otherVertices": "visible", "hiddenVertices": ["software"],
        "vertices": {"person": [{"key": "age", "op": "gt", "value": 30}]}});
    let body = serde_json::json!({"maxNodes": 100, "filter": filter});
    let answer = post(port, "/api/ui/graph-view", &body.to_string());
    assert_eq!(answer.status, 200, "{}", answer.body);
    let view = answer.json();
    assert_eq!(view["matchedNodes"], 2, "{view}");
    assert_eq!(view["totalNodes"], 6);

    let request = serde_json::json!({"ids": ["1"], "hops": 1,
        "filter": {"otherVertices": "visible", "hiddenVertices": ["software"]}});
    let n = post(port, "/api/ui/neighbourhood", &request.to_string()).json();
    assert_eq!(n["matchedNodes"], 3, "{n}");
    assert_eq!(n["unfiltered"]["nodes"], 4);
    assert_eq!(n["unfiltered"]["edges"], 4);
    assert_eq!(n["unfiltered"]["vertexIds"].as_array().unwrap().len(), 4);
    assert_eq!(n["hiddenEdges"], 0);

    let q = post(port, "/api/ui/graph-filter-query", &filter.to_string());
    assert_eq!(q.status, 200, "{}", q.body);
    let text = q.json()["query"].as_str().unwrap().to_string();
    assert!(text.contains(r#"not(__.has_label("software"))"#), "{text}");
    let r = execute(port, &text.replace(".to_list()", ".id().to_list()"));
    assert_eq!(
        r["execution"]["results"][0]["vertices"],
        serde_json::json!(["4", "6"]),
        "{r}"
    );
    let bad = serde_json::json!({"filter": {"otherVertices": "maybe"}});
    assert_eq!(
        post(port, "/api/ui/graph-view", &bad.to_string()).status,
        422
    );
}

#[test]
fn graph_view_is_columnar_and_element_fetches_the_properties() {
    let ui = ui_dir("graph-view");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;

    let view = get(port, "/api/ui/graph-view?maxNodes=100&maxEdges=100").json();
    assert_eq!(view["vertexIds"].as_array().unwrap().len(), 6, "{view}");
    assert_eq!(view["edgeSource"].as_array().unwrap().len(), 6);
    assert_eq!(view["totalNodes"], 6);
    assert_eq!(view["truncated"], false);
    assert!(
        view.get("nodes").is_none(),
        "no properties in the view: {view}"
    );

    let marko = get(port, "/api/ui/element?kind=vertex&id=1").json();
    assert_eq!(marko["kind"], "vertex");
    assert_eq!(
        marko["properties"],
        serde_json::json!({"name": "marko", "age": 29})
    );
    let edge = get(port, "/api/ui/element?kind=edge&id=0").json();
    assert_eq!(edge["label"], "knows");
    assert_eq!(edge["properties"]["weight"], 0.5);
    // A dropped (or unknown) element is null; a bad kind or a missing id is refused.
    assert_eq!(
        get(port, "/api/ui/element?kind=vertex&id=42").json(),
        Value::Null
    );
    let bad = get(port, "/api/ui/element?kind=graph&id=1");
    assert_eq!(bad.status, 422, "{}", bad.body);
    assert!(bad.body.contains("unknown element kind"), "{}", bad.body);
    assert_eq!(get(port, "/api/ui/element?kind=vertex").status, 400);
    // A result's subgraph has the same columns.
    let r = execute(port, "g.v(1).out_e()");
    assert_eq!(r["subgraph"]["edgeIds"].as_array().unwrap().len(), 3, "{r}");
}

/// The Graph panel's property editor over HTTP: the typed edit view, a dry run (no commit), a
/// save (one commit, in the change feed) and a refused value (nothing written).
#[test]
fn element_editing_over_http() {
    let ui = ui_dir("element-edit");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;

    let view = get(port, "/api/ui/element/edit?kind=edge&id=0").json();
    assert_eq!(view["properties"][0][1]["type"], "float64", "{view}");
    assert_eq!(view["readOnly"], Value::Null);
    assert_eq!(get(port, "/api/ui/element/edit?kind=vertex").status, 400);
    let version = get(port, "/api/v1/changes").json()["version"].clone();

    let set = serde_json::json!([["age", {"type": "int64", "value": "30"}]]);
    let checked = post(
        port,
        "/api/ui/element/update",
        &serde_json::json!({"kind": "vertex", "id": "1", "set": set, "validateOnly": true})
            .to_string(),
    )
    .json();
    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(get(port, "/api/v1/changes").json()["version"], version);

    let saved = post(
        port,
        "/api/ui/element/update",
        &serde_json::json!({"kind": "vertex", "id": "1", "set": set, "remove": ["name"]})
            .to_string(),
    )
    .json();
    assert_eq!(saved["changed"], true, "{saved}");
    assert_ne!(get(port, "/api/v1/changes").json()["version"], version);
    let marko = get(port, "/api/ui/element?kind=vertex&id=1").json();
    assert_eq!(marko["properties"], serde_json::json!({"age": 30}));

    let bad = post(
        port,
        "/api/ui/element/update",
        r#"{"kind": "vertex", "id": "1", "set": [["age", {"type": "int64", "value": "x"}]]}"#,
    )
    .json();
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["errors"][0]["field"], "age", "{bad}");
}

/// The Graph panel's edit mode over HTTP: label choices (from the schema's connections once a
/// closed schema is set), a dry run (no commit), creating a vertex and an edge, deleting a vertex
/// with its edges; every write is one commit in the change feed with the page's client id.
#[test]
fn creating_and_deleting_elements_over_http() {
    let ui = ui_dir("element-create");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    let as_page = |path: &str, body: Value| {
        let r = request(
            port,
            "POST",
            path,
            Some(&body.to_string()),
            &[JSON, "X-Graphersal-Client: tab-7"],
        );
        assert_eq!(r.status, 200, "{}", r.body);
        r.json()
    };

    let choices = as_page(
        "/api/ui/element/labels",
        serde_json::json!({"kind": "vertex"}),
    );
    assert_eq!(choices["labels"][0]["label"], "person", "{choices}");
    assert_eq!(
        post(
            port,
            "/api/ui/element/labels",
            r#"{"kind": "edge", "from": "1"}"#
        )
        .status,
        422
    );
    assert_eq!(get(port, "/api/ui/element/create").status, 405);
    let version = changes(port)["version"].clone();

    let vertex = serde_json::json!({
        "kind": "vertex", "labels": ["person"],
        "properties": [["name", {"type": "string", "value": "ann"}]],
    });
    let mut dry = vertex.clone();
    dry["validateOnly"] = Value::Bool(true);
    let checked = as_page("/api/ui/element/create", dry);
    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(changes(port)["version"], version);

    let created = as_page("/api/ui/element/create", vertex);
    assert_eq!(created["created"], true, "{created}");
    let id = created["drawn"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["drawn"]["caption"], "ann");
    let feed = changes(port);
    assert_ne!(feed["version"], version, "{feed}");
    let last = feed["recent"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["by"], "tab-7", "{feed}");

    let edge = as_page(
        "/api/ui/element/create",
        serde_json::json!({"kind": "edge", "label": "knows", "from": "1", "to": id}),
    );
    assert_eq!(edge["drawn"]["target"], Value::String(id.clone()), "{edge}");

    let preview = as_page(
        "/api/ui/element/delete",
        serde_json::json!({"kind": "vertex", "id": id, "validateOnly": true}),
    );
    assert_eq!(preview["edges"], 1, "{preview}");
    let deleted = as_page(
        "/api/ui/element/delete",
        serde_json::json!({"kind": "vertex", "id": id}),
    );
    assert_eq!(deleted["deleted"], true, "{deleted}");
    assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 6);

    // A closed schema: only the labels its connections allow, refusals at their fields.
    let schema = r#"{"mode": "closed",
        "vertices": {"person": {"schema": {"type": "object", "additionalProperties": true}},
                     "software": {"schema": {"type": "object", "additionalProperties": true}}},
        "edges": {"created": {"connections": [{"from": "person", "to": "software"}],
                              "schema": {"type": "object", "additionalProperties": true}},
                  "knows": {"connections": [{"from": "person", "to": "person"}],
                            "schema": {"type": "object", "additionalProperties": true}}}}"#;
    let set = post(port, "/api/v1/schema/set", schema);
    assert_eq!(set.status, 200, "{}", set.body);
    let allowed = as_page(
        "/api/ui/element/labels",
        serde_json::json!({"kind": "edge", "from": "1", "to": "3"}),
    );
    assert_eq!(allowed["free"], false, "{allowed}");
    assert_eq!(allowed["labels"].as_array().unwrap().len(), 1, "{allowed}");
    assert_eq!(allowed["labels"][0]["label"], "created");
    let refused = as_page(
        "/api/ui/element/create",
        serde_json::json!({"kind": "edge", "label": "knows", "from": "1", "to": "3"}),
    );
    assert_eq!(refused["errors"][0]["field"], "label", "{refused}");
}

/// The Graph panel's selections over HTTP: the neighbourhood (expanded with `keep`), a label
/// sample, the label meta-graph, the result subgraph limit; bad requests are refused.
#[test]
fn neighbourhood_sample_and_meta_graph_over_http() {
    let ui = ui_dir("selection");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;

    let n = post(
        port,
        "/api/ui/neighbourhood",
        r#"{"ids": ["2"], "hops": 1}"#,
    )
    .json();
    assert_eq!(n["vertexIds"].as_array().unwrap().len(), 2, "{n}");
    assert_eq!(n["hiddenEdges"], 2);
    let grown = post(
        port,
        "/api/ui/neighbourhood",
        r#"{"ids": ["1"], "keep": ["1", "2"], "maxNodes": 3}"#,
    )
    .json();
    assert_eq!(grown["vertexIds"].as_array().unwrap().len(), 3, "{grown}");
    assert_eq!(grown["truncated"], true);
    // Depth and direction from the same centre; a cut result says how much is left out.
    let inn = post(
        port,
        "/api/ui/neighbourhood",
        r#"{"ids": ["3"], "hops": 1, "direction": "in"}"#,
    )
    .json();
    assert_eq!(inn["vertexIds"].as_array().unwrap().len(), 4, "{inn}");
    let deep = post(
        port,
        "/api/ui/neighbourhood",
        r#"{"ids": ["2"], "hops": 3, "direction": "both", "maxNodes": 3}"#,
    )
    .json();
    assert_eq!(deep["leftOut"]["vertices"], 3, "{deep}");
    let bad = post(
        port,
        "/api/ui/neighbourhood",
        r#"{"ids": ["2"], "direction": "up"}"#,
    );
    assert_eq!(bad.status, 422, "{}", bad.body);
    let unknown = post(port, "/api/ui/neighbourhood", r#"{"ids": ["nope"]}"#);
    assert_eq!(unknown.status, 422, "{}", unknown.body);
    assert!(unknown.body.contains("no vertex"), "{}", unknown.body);
    assert_eq!(post(port, "/api/ui/neighbourhood", "[1]").status, 422);

    let sample = post(
        port,
        "/api/ui/sample",
        r#"{"edge": {"label": "knows"}, "maxEdges": 1}"#,
    )
    .json();
    assert_eq!(sample["sample"]["kind"], "edges", "{sample}");
    assert_eq!(sample["sample"]["total"], 2);
    assert_eq!(sample["edgeIds"].as_array().unwrap().len(), 1);

    let meta = get(port, "/api/ui/meta-graph").json();
    assert_eq!(meta["labels"].as_array().unwrap().len(), 2, "{meta}");
    assert_eq!(meta["edgeCount"], 6);

    let body = serde_json::json!({ "script": "g.v()", "options": { "subgraph_max_elements": 3 } });
    let r = post(port, "/api/ui/execute", &body.to_string()).json();
    assert_eq!(
        r["subgraph"]["vertexIds"].as_array().unwrap().len(),
        3,
        "{r}"
    );
    assert_eq!(r["subgraph"]["stoppedBy"], "elements");
}

/// The engine's force layout over HTTP: slices, positions with the final status, the cache,
/// cancel, and refused inputs.
#[test]
fn the_force_layout_runs_in_slices_over_http() {
    use serde_json::json;
    let ui = ui_dir("layout");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    let view = get(port, "/api/ui/graph-view?maxNodes=100&maxEdges=100").json();
    let body = json!({
        "vertexCount": 6,
        "edgeSource": view["edgeSource"],
        "edgeTarget": view["edgeTarget"],
        "budgetMs": 0,
    });
    let mut status = post(port, "/api/ui/layout", &body.to_string()).json();
    assert_eq!(status["state"], "running", "{status}");
    assert_eq!(status["iterations"], 1);
    assert!(
        status.get("positions").is_none(),
        "a running job has none yet"
    );
    let job = status["job"].as_u64().unwrap();
    while status["state"] == "running" {
        let step = post(
            port,
            "/api/ui/layout/step",
            &json!({"job": job, "budgetMs": 50}).to_string(),
        );
        assert_eq!(step.status, 200, "{}", step.body);
        status = step.json();
    }
    assert_eq!(status["state"], "done");
    let positions = status["positions"].as_array().unwrap().clone();
    assert_eq!(positions.len(), 12);
    assert!(positions.iter().all(|v| v.as_f64().unwrap().is_finite()));
    // The job is forgotten once its positions were answered; the same drawing comes from the
    // cache with the same positions.
    let gone = post(
        port,
        "/api/ui/layout/step",
        &json!({"job": job}).to_string(),
    );
    assert_eq!(gone.status, 422, "{}", gone.body);
    let cached = post(port, "/api/ui/layout", &body.to_string()).json();
    assert_eq!(cached["state"], "done");
    assert_eq!(cached["cached"], true);
    assert_eq!(cached["positions"].as_array().unwrap(), &positions);
    // Cancel keeps the positions reached so far.
    let other = post(
        port,
        "/api/ui/layout",
        &json!({"vertexCount": 3, "edgeSource": [0], "edgeTarget": [1], "seed": 4, "budgetMs": 0})
            .to_string(),
    )
    .json();
    let cancelled = post(
        port,
        "/api/ui/layout/cancel",
        &json!({"job": other["job"]}).to_string(),
    )
    .json();
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["positions"].as_array().unwrap().len(), 6);
    // Refused: an edge to a vertex that is not there, a malformed body, a missing job, GET.
    let bad = post(
        port,
        "/api/ui/layout",
        &json!({"vertexCount": 2, "edgeSource": [0], "edgeTarget": [7]}).to_string(),
    );
    assert_eq!(bad.status, 422, "{}", bad.body);
    assert!(bad.body.contains("not a vertex index"), "{}", bad.body);
    assert_eq!(
        post(port, "/api/ui/layout", r#"{"vertexCount": -1}"#).status,
        400
    );
    assert_eq!(post(port, "/api/ui/layout/step", "{}").status, 400);
    assert_eq!(get(port, "/api/ui/layout").status, 405);
}

#[test]
fn info_execute_graph_and_static_files() {
    let ui = ui_dir("basic");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;

    let info = get(port, "/api/info").json();
    assert_eq!(info["api"], "graphersal-database/1");
    assert_eq!(info["server"]["name"], "graphersal-dev");
    assert_eq!(info["dev"], true);
    assert_eq!(info["saveable"], false);

    let r = execute(port, r#"g.v().has_label("person").values("name")"#);
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["terminal"], "execute");
    assert_eq!(r["execution"]["results"].as_array().unwrap().len(), 4);
    assert!(r["execution"]["profile"].is_object());

    // A mutation is kept; the graph info follows it.
    let r = execute(port, r#"g.addV("x").next()"#);
    assert_eq!(r["mutated"], true, "{r}");
    assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 7);

    let index = get(port, "/");
    assert_eq!(index.status, 200);
    assert!(
        index
            .headers
            .to_ascii_lowercase()
            .contains("content-type: text/html")
    );
    assert!(index.body.contains("<title>ui</title>"));
    let js = get(port, "/js/app.js");
    assert_eq!(js.status, 200);
    assert!(js.headers.to_ascii_lowercase().contains("text/javascript"));
    assert_eq!(get(port, "/missing.js").status, 404);

    for path in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/js/../../secret.txt",
    ] {
        let answer = get(port, path);
        assert!(
            matches!(answer.status, 403 | 404),
            "{path}: {}",
            answer.status
        );
        assert!(!answer.body.contains("top secret"), "{path}");
    }
}

/// `POST /api/v1/gql` over real HTTP: a parameterized read, a write that commits, and the refusal
/// of a write on a server started with `--read-only`.
#[test]
fn a_gql_query_with_parameters_runs_over_http() {
    let server = start(&["--graph", "modern"]);
    let port = server.port;
    let read = serde_json::json!({
        "query": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name",
        "params": { "min": 30 },
    });
    let answer = post(port, "/api/v1/gql", &read.to_string());
    assert_eq!(answer.status, 200, "{}", answer.body);
    let answer = answer.json();
    assert!(answer.get("ok").is_none(), "{answer}");
    assert_eq!(
        answer["results"],
        serde_json::json!([{"name": "josh"}, {"name": "peter"}])
    );
    assert_eq!(answer["columns"], serde_json::json!(["name"]), "{answer}");
    let write =
        serde_json::json!({ "query": "INSERT (:city {name: $name})", "params": {"name": "Rome"} });
    let answer = post(port, "/api/v1/gql", &write.to_string()).json();
    assert_eq!(answer["mutated"], true, "{answer}");
    assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 7);
    assert_eq!(post(port, "/api/v1/gql", r#"{"params": {}}"#).status, 400);

    let read_only = start(&["--graph", "modern", "--read-only"]);
    let answer = post(read_only.port, "/api/v1/gql", &write.to_string());
    // The refusal is a problem document with the status of its code.
    assert_eq!(answer.status, 409, "{}", answer.body);
    let answer = answer.json();
    assert_eq!(answer["code"], 7003, "{answer}");
    assert!(answer.get("mutated").is_none(), "{answer}");
    assert_eq!(
        get(read_only.port, "/api/v1/graph").json()["vertex_count"],
        6
    );
}

#[test]
fn the_ui_profile_flag_reaches_the_info() {
    // Without the flag the field is absent: the page shows the built-in `full` profile.
    let server = start(&["--graph", "empty"]);
    assert!(
        get(server.port, "/api/info")
            .json()
            .get("ui_profile")
            .is_none()
    );
    drop(server);
    let server = start(&["--graph", "empty", "--ui-profile", "demo"]);
    assert_eq!(get(server.port, "/api/info").json()["ui_profile"], "demo");
    drop(server);
    // A profile file: its object as it is (the page validates it).
    let ui = ui_dir("profile");
    let file = ui.parent().unwrap().join("profile.json");
    std::fs::write(
        &file,
        r#"{"name": "mine", "title": "Mine", "startTab": "hello", "can": {"theme": true},
            "tabs": [{"id": "hello", "title": "Hello", "module": "hello.js"}], "files": "mine/"}"#,
    )
    .unwrap();
    let server = start(&[
        "--graph",
        "empty",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--ui-profile",
        file.to_str().unwrap(),
    ]);
    let info = get(server.port, "/api/info").json();
    assert_eq!(info["ui_profile"]["name"], "mine");
    assert_eq!(info["ui_profile"]["tabs"][0]["module"], "hello.js");
}

#[test]
fn malformed_and_foreign_requests_are_4xx_json() {
    let ui = ui_dir("malformed");
    let server = start(&["--graph", "empty", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    let cases = [
        (post(port, "/api/ui/execute", "{not json"), 400),
        (post(port, "/api/ui/execute", r#"{"options": {}}"#), 400),
        (
            post(
                port,
                "/api/ui/execute",
                r#"{"script": "1", "options": {"bogus": 1}}"#,
            ),
            400,
        ),
        (
            request(
                port,
                "POST",
                "/api/ui/execute",
                Some(r#"{"script":"1"}"#),
                &[],
            ),
            415,
        ),
        (get(port, "/api/ui/execute"), 405),
        (get(port, "/api/v1/nope"), 404),
        (post(port, "/api/v1/save", ""), 409),
        (
            post(port, "/api/v1/schema/set", r#"{"mode": "bogus"}"#),
            400,
        ),
        (
            request(port, "GET", "/api/info", None, &["Host: evil.example:80"]),
            403,
        ),
        (
            request(
                port,
                "GET",
                "/api/info",
                None,
                &["Origin: http://evil.example"],
            ),
            403,
        ),
    ];
    for (i, (answer, status)) in cases.iter().enumerate() {
        assert_eq!(answer.status, *status, "case {i}: {}", answer.body);
        assert!(
            answer.json()["detail"].is_string() && answer.json()["code"].is_u64(),
            "case {i}: {}",
            answer.body
        );
    }
    // The server still answers.
    assert_eq!(execute(port, "1 + 1")["ok"], true);
}

/// The Schema panel draws what its editor shows: the views of a given schema (a draft), with
/// the graph's label counts, whatever the graph stores.
#[test]
fn schema_view_of_a_given_schema_over_http() {
    let ui = ui_dir("schema-view");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    let draft = r#"{"mode": "none", "vertices": {"city": {"schema": {"type": "object",
        "properties": {"name": {"type": "string"}}}}, "person": {"schema": {"type": "object"}}},
        "edges": {"lives in": {"connections": [{"from": "person", "to": "city"}]}}}"#;
    let view = post(port, "/api/ui/schema/view", draft);
    assert_eq!(view.status, 200, "{}", view.body);
    let view = view.json();
    assert_eq!(view["source"], "given");
    assert_eq!(view["mode"], "none");
    let mermaid = view["mermaid"].as_str().unwrap();
    assert!(mermaid.contains("city {"), "{mermaid}");
    assert!(
        mermaid.contains(r#"person ||--o{ city : "lives in""#),
        "{mermaid}"
    );
    let nodes = view["graph"]["nodes"].as_array().unwrap();
    let person = nodes.iter().find(|n| n["label"] == "person").unwrap();
    assert_eq!(person["count"], 4, "{person}");
    // nothing stored
    assert_eq!(get(port, "/api/v1/schema/stored").body, "null");
    let bad = post(port, "/api/ui/schema/view", r#"{"vertices": 1}"#);
    // An invalid schema document: 400, code 1020.
    assert_eq!(bad.status, 400, "{}", bad.body);
}

#[test]
fn schema_methods_over_http() {
    let ui = ui_dir("schema");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    assert_eq!(get(port, "/api/v1/schema/stored").body, "null");
    let inferred = get(port, "/api/v1/schema/infer").json();
    assert!(inferred["vertices"]["person"].is_object(), "{inferred}");
    let info = post(port, "/api/v1/schema/set", &inferred.to_string());
    assert_eq!(info.status, 200, "{}", info.body);
    let patched = post(port, "/api/v1/schema/patch", r#"{"mode": "open"}"#);
    assert_eq!(patched.status, 200, "{}", patched.body);
    assert_eq!(patched.json()["mode"], "open");
    assert_eq!(get(port, "/api/v1/graph").json()["schema_mode"], "open");
    let view = get(port, "/api/ui/schema").json();
    assert_eq!(view["source"], "stored");
    let validation = post(
        port,
        "/api/v1/schema/validate-patch",
        r#"{"mode": "closed"}"#,
    )
    .json();
    assert!(validation["violations"].is_object(), "{validation}");
    // Freeze: the inferred schema with a mode (the query parameter replaces the schema's own).
    let frozen = post(
        port,
        "/api/v1/schema/set?mode=closed",
        &inferred.to_string(),
    );
    assert_eq!(frozen.status, 200, "{}", frozen.body);
    assert_eq!(frozen.json()["schema_mode"], "closed");
    let bad = post(
        port,
        "/api/v1/schema/set?mode=Closed",
        &inferred.to_string(),
    );
    assert_eq!(bad.status, 400, "{}", bad.body);
    assert!(bad.body.contains("unknown mode"), "{}", bad.body);
}

/// The completion's token values come from the engine, as in the WebAssembly build.
#[test]
fn token_values_come_from_the_engine() {
    let ui = ui_dir("token-values");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let tokens = get(server.port, "/api/ui/token-values").json();
    assert_eq!(
        tokens["Order"],
        serde_json::json!(["asc", "desc", "shuffle"])
    );
    assert!(
        tokens["GType"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "LONG"),
        "{tokens}"
    );
    assert!(tokens.get("Execution").is_none(), "{tokens}");
}

#[test]
fn statistics_report_counts_memory_presets_and_defaults() {
    let ui = ui_dir("statistics");
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--max-traversers",
        "1000",
    ]);
    let port = server.port;
    let stats = get(port, "/api/v1/statistics").json();
    assert_eq!(stats["statistics"]["vertex_count"], 6, "{stats}");
    assert_eq!(stats["statistics"]["edge_count"], 6, "{stats}");
    assert_eq!(
        stats["statistics"]["vertex_labels"][0]["label"], "person",
        "{stats}"
    );
    assert!(stats["memory"]["total_bytes"].is_number(), "{stats}");
    let limits = &stats["limits"];
    assert_eq!(
        limits["presets"]["options"]["traversal.max_traversers"], 1000,
        "{stats}"
    );
    // The defaults list only what no preset sets.
    assert!(
        limits["defaults"].get("traversal.max_traversers").is_none(),
        "{stats}"
    );
    assert_eq!(limits["defaults"]["repeat.max_loops"], 10000, "{stats}");
    // The same presets as /api/info.
    assert_eq!(get(port, "/api/info").json()["presets"], limits["presets"]);
    // A write is counted on the next call.
    execute(port, r#"g.addV("person").next()"#);
    let stats = get(port, "/api/v1/statistics").json();
    assert_eq!(stats["statistics"]["vertex_count"], 7, "{stats}");
}

#[test]
fn cancel_stops_a_running_query_and_rolls_it_back() {
    let ui = ui_dir("cancel");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    // Nothing runs: nothing to cancel.
    assert!(!page_stop(port, "stopper", None));
    for script in [
        r#"g.inject(1).addV("ghost").repeat(__.identity()).times(1000000000).count()"#,
        "let n = 0; loop { n += 1; }",
    ] {
        let script = script.to_string();
        let running = std::thread::spawn(move || page_run(port, "stopper", &script, None));
        let mut cancelled = false;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
            if page_stop(port, "stopper", None) {
                cancelled = true;
                break;
            }
        }
        assert!(cancelled);
        let r = running.join().unwrap();
        assert_eq!(r["ok"], false, "{r}");
        let message = r["execution"]["error"]["diagnostic"].as_str().unwrap();
        assert!(message.contains("cancelled"), "{message}");
        assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 6);
    }
    // The next query runs normally.
    assert_eq!(execute(port, "g.v().count().next()")["ok"], true);
}

/// A query of the page `page` (`X-Graphersal-Client`) with its own id `run_id`.
fn page_run(port: u16, page: &str, script: &str, run_id: Option<u64>) -> Value {
    let body = match run_id {
        Some(id) => serde_json::json!({ "script": script, "run_id": id }),
        None => serde_json::json!({ "script": script }),
    };
    let client = format!("X-Graphersal-Client: {page}");
    let answer = request(
        port,
        "POST",
        "/api/ui/execute",
        Some(&body.to_string()),
        &[JSON, &client],
    );
    assert_eq!(answer.status, 200, "{}", answer.body);
    answer.json()
}

/// `POST /api/v1/cancel` of the page `page`, for its run `run_id` or all its runs: `cancelled`.
fn page_stop(port: u16, page: &str, run_id: Option<u64>) -> bool {
    let body = match run_id {
        Some(id) => serde_json::json!({ "run_id": id }).to_string(),
        None => String::new(),
    };
    let client = format!("X-Graphersal-Client: {page}");
    let answer = request(
        port,
        "POST",
        "/api/v1/cancel",
        Some(&body),
        &[JSON, &client],
    );
    assert_eq!(answer.status, 200, "{}", answer.body);
    answer.json()["cancelled"].as_bool().unwrap()
}

/// Stops until a stop finds the run (its request may not have reached the server yet).
fn stop_until_found(port: u16, page: &str, run_id: Option<u64>) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !page_stop(port, page, run_id) {
        assert!(
            std::time::Instant::now() < deadline,
            "the run never registered"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Issue #30: on the read-write server a Stop reaches only the page's own runs (by `run_id`, or
/// all of them), also while they wait for the session thread behind another page's query, and
/// never that other query.
#[test]
fn a_stop_reaches_only_the_pages_own_runs_also_while_they_wait() {
    let ui = ui_dir("stop-own-runs");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    let endless = "let n = 0; loop { n += 1; }";
    // Page a holds the session thread.
    let a = std::thread::spawn(move || page_run(port, "a", endless, None));
    std::thread::sleep(Duration::from_millis(300));
    // Page b queues two runs behind it.
    let q1 = std::thread::spawn(move || page_run(port, "b", "1 + 1", Some(1)));
    let q2 = std::thread::spawn(move || page_run(port, "b", "2 + 2", Some(2)));
    stop_until_found(port, "b", Some(1));
    // Unknown ids and other pages find nothing.
    assert!(!page_stop(port, "b", Some(99)));
    assert!(!page_stop(port, "c", Some(1)));
    assert!(!page_stop(port, "c", None));
    // Page a's query was not touched by page b's Stop.
    std::thread::sleep(Duration::from_millis(300));
    assert!(!a.is_finished(), "page a's query still runs");
    assert!(page_stop(port, "a", None));
    let a = a.join().unwrap();
    assert_eq!(a["ok"], false, "{a}");
    // q1 was cancelled while it waited: it ran nothing; q2 ran.
    let q1 = q1.join().unwrap();
    assert_eq!(q1["ok"], false, "{q1}");
    assert!(q1.to_string().contains("cancelled"), "{q1}");
    let q2 = q2.join().unwrap();
    assert_eq!(q2["ok"], true, "{q2}");
    // Nothing runs any more.
    assert!(!page_stop(port, "a", None));
    assert!(!page_stop(port, "b", None));
    // A malformed run_id is refused.
    let client = "X-Graphersal-Client: b";
    let refused = request(
        port,
        "POST",
        "/api/v1/cancel",
        Some(r#"{"run_id": "7"}"#),
        &[JSON, client],
    );
    assert_eq!(refused.status, 400, "{}", refused.body);
    let long = serde_json::json!({ "script": "1", "run_id": "x" }).to_string();
    let refused = request(
        port,
        "POST",
        "/api/ui/execute",
        Some(&long),
        &[JSON, client],
    );
    assert_eq!(refused.status, 400, "{}", refused.body);
}

/// Issue #32: `--admin-runs [--admin-runs-token]` lists every client's runs and kills one by id;
/// off without the flag (404); the token is checked; the flags need `--server` / `--admin-runs`.
#[test]
fn the_run_administration_lists_and_kills_other_clients_runs() {
    let ui = ui_dir("admin-runs");
    let ui_arg = ui.to_str().unwrap();
    // Off by default.
    let off = start(&["--graph", "modern", "--ui-dir", ui_arg]);
    assert!(
        get(off.port, "/api/info")
            .json()
            .get("admin_runs")
            .is_none()
    );
    let refused = get(off.port, "/api/v1/admin/runs");
    assert_eq!(refused.status, 404, "{}", refused.body);
    assert!(refused.body.contains("--admin-runs"), "{}", refused.body);
    drop(off);

    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        ui_arg,
        "--admin-runs",
        "--admin-runs-token",
        "s3cret",
    ]);
    let port = server.port;
    assert_eq!(
        get(port, "/api/info").json()["admin_runs"],
        serde_json::json!({ "token_required": true })
    );
    assert_eq!(get(port, "/api/v1/admin/runs").status, 403);
    let token = "X-Graphersal-Admin-Token: s3cret";
    let endless = "let n = 0; loop { n += 1; }";
    let a = std::thread::spawn(move || page_run(port, "a", endless, Some(1)));
    // The admin page sees page a's run once it runs.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let run = loop {
        let listed = request(port, "GET", "/api/v1/admin/runs", None, &[token]);
        assert_eq!(listed.status, 200, "{}", listed.body);
        let runs = listed.json()["runs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(run) = runs.iter().find(|run| run["state"] == "running") {
            break run.clone();
        }
        assert!(std::time::Instant::now() < deadline, "the run never showed");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(run["client"], "page:a");
    assert_eq!(run["run_id"], "1");
    assert_eq!(run["kind"], "query");
    assert_eq!(run["text"], endless);
    let kill = serde_json::json!({ "id": run["id"] }).to_string();
    let no_token = request(
        port,
        "POST",
        "/api/v1/admin/runs/cancel",
        Some(&kill),
        &[JSON],
    );
    assert_eq!(no_token.status, 403, "{}", no_token.body);
    let killed = request(
        port,
        "POST",
        "/api/v1/admin/runs/cancel",
        Some(&kill),
        &[JSON, token, "X-Graphersal-Client: admin"],
    );
    assert_eq!(killed.status, 200, "{}", killed.body);
    assert_eq!(killed.json()["cancelled"], true);
    let a = a.join().unwrap();
    assert_eq!(a["ok"], false, "{a}");
    assert!(a.to_string().contains("cancelled"), "{a}");
    drop(server);

    for (args, needs) in [
        (
            vec!["--admin-runs", "-e", "1"],
            "--admin-runs needs --server",
        ),
        (
            vec!["--admin-runs-token", "x", "-e", "1"],
            "--admin-runs-token needs --admin-runs",
        ),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(&args)
            .output()
            .expect("graphersal runs");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(needs), "{stderr}");
    }
}

/// An MCP client's `notifications/cancelled` cancels its own request of that id, never a
/// request of the same id of another MCP session.
#[test]
fn mcp_notifications_cancelled_cancel_the_clients_own_request() {
    let ui = ui_dir("mcp-cancelled");
    let server = start(&[
        "--graph",
        "modern",
        "--mcp",
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let port = server.port;
    let one = McpClient::connect(port, &[]);
    let two = McpClient::connect(port, &[]);
    let headers = one.headers();
    let call = std::thread::spawn(move || {
        mcp_post(
            port,
            &headers,
            r#"{"jsonrpc":"2.0","id":41,"method":"tools/call","params":{"name":"query","arguments":{"script":"let n = 0; loop { n += 1; }"}}}"#,
        )
    });
    let cancel = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":41,"reason":"test"}}"#;
    // Another session's notice of the same id does nothing.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(two.send(cancel).status, 202);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !call.is_finished(),
        "the other session's notice did not cancel it"
    );
    // A string id "41" is not the number 41.
    assert_eq!(
        one.send(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"41"}}"#
        )
        .status,
        202
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(!call.is_finished(), "a string id is another request");
    // The client's own notice cancels it.
    while !call.is_finished() {
        assert_eq!(one.send(cancel).status, 202);
        std::thread::sleep(Duration::from_millis(50));
    }
    let answer = call.join().unwrap().json();
    assert_eq!(answer["id"], 41, "{answer}");
    assert_eq!(answer["result"]["isError"], true, "{answer}");
    let text = answer["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("cancelled"), "{text}");
}

#[test]
fn save_writes_the_graph_back_to_its_file() {
    let ui = ui_dir("save");
    let file = ui.parent().unwrap().join("graph.json");
    let status = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "modern", "-e"])
        .arg(format!("g.export_graphson({:?})", file.to_str().unwrap()))
        .status()
        .unwrap();
    assert!(status.success());
    let server = start(&[
        "--graph",
        file.to_str().unwrap(),
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let port = server.port;
    let info = get(port, "/api/info").json();
    assert_eq!(info["saveable"], true);
    assert_eq!(execute(port, r#"g.addV("saved").next()"#)["ok"], true);
    let saved = post(port, "/api/v1/save", "");
    assert_eq!(saved.status, 200, "{}", saved.body);
    assert_eq!(saved.json()["format"], "graphson");
    // The file now holds 7 vertices, and no temporary file is left behind.
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "--graph",
            file.to_str().unwrap(),
            "-e",
            "g.v().count().next()",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "7");
    let leftovers: Vec<_> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
    // The export endpoint returns the same structure as the wasm `saveGraph`.
    let export = get(port, "/api/v1/export?format=graphml").json();
    assert_eq!(export["format"], "graphml");
    assert!(export["text"].as_str().unwrap().contains("<graphml"));
}

#[test]
fn a_packed_snapshot_is_served_and_saved_back_as_a_snapshot() {
    let ui = ui_dir("gsnap");
    let file = ui.parent().unwrap().join("graph.gsnap");
    let status = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "modern", "-e"])
        .arg(format!("g.export_snapshot({:?})", file.to_str().unwrap()))
        .status()
        .unwrap();
    assert!(status.success());
    let server = start(&[
        "--graph",
        file.to_str().unwrap(),
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let port = server.port;
    assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 6);
    assert_eq!(get(port, "/api/info").json()["saveable"], true);
    assert_eq!(execute(port, r#"g.addV("saved").next()"#)["ok"], true);
    let saved = post(port, "/api/v1/save", "");
    assert_eq!(saved.status, 200, "{}", saved.body);
    assert_eq!(saved.json()["format"], "gsnap");
    // The file is still a snapshot, now with 7 vertices.
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "--graph",
            file.to_str().unwrap(),
            "-e",
            "g.v().count().next()",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "7");
}

#[test]
fn the_start_banner_prints_the_load_time_and_the_statistics() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "modern", "--server", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("graphersal starts");
    let stderr = child.stderr.take().expect("stderr");
    let mut banner = Vec::new();
    let mut lines = BufReader::new(stderr).lines();
    for line in lines.by_ref() {
        let line = line.unwrap();
        let last = line.starts_with("  listening:");
        banner.push(line);
        if last {
            break;
        }
    }
    // Keep reading: the server writes more banner lines, and a closed pipe would fail them.
    std::thread::spawn(move || lines.for_each(drop));
    let mut stdout = child.stdout.take().expect("stdout");
    let mut first = String::new();
    BufReader::new(&mut stdout).read_line(&mut first).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    // stdout keeps only the address line.
    assert!(
        first.starts_with("Graphersal dev server: http://127.0.0.1:"),
        "{first}"
    );
    assert_eq!(rest, "");
    let banner = banner.join("\n");
    let loaded = banner
        .lines()
        .find(|line| line.starts_with("  loaded:"))
        .unwrap_or_else(|| panic!("no load line: {banner}"));
    assert!(
        loaded.ends_with(" ms") || loaded.ends_with(" s"),
        "{loaded}"
    );
    assert!(
        banner.contains("\n  size:      6 vertices, 6 edges\n"),
        "{banner}"
    );
    assert!(
        banner.contains("\n  vertices:  2 labels: person 4, software 2\n"),
        "{banner}"
    );
    assert!(
        banner.contains("\n  edges:     2 labels: created 4, knows 2\n"),
        "{banner}"
    );
    assert!(banner.contains("\n  memory:    graph "), "{banner}");
}

#[test]
fn a_missing_ui_dir_is_a_usage_error_with_a_hint() {
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "--server",
            "--port",
            "0",
            "--ui-dir",
            "/nonexistent/graphersal-ui",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--ui-dir"), "{stderr}");
}

#[test]
fn an_invalid_host_is_a_usage_error() {
    for host in ["nonsense..", "", "1.2.3.4:80", "http://localhost"] {
        let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args([
                "--graph", "empty", "--server", "--port", "0", "--host", host,
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{host:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Invalid --host value"),
            "{host:?}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{host:?}");
    }
}

/// Starts the server with `args` (which name the host and the port) and returns it with the
/// stdout address line and the stderr lines up to the banner's `listening:` row.
fn start_on_host(args: &[&str]) -> (DevServer, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "empty", "--server"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("graphersal starts");
    let stderr = child.stderr.take().expect("stderr");
    let mut text = String::new();
    let mut lines = BufReader::new(stderr).lines();
    for line in lines.by_ref() {
        let line = line.unwrap();
        text.push_str(&line);
        text.push('\n');
        if line.trim_start().starts_with("listening:") {
            break;
        }
    }
    // Keep reading: a closed pipe would fail the server's later stderr lines.
    std::thread::spawn(move || lines.for_each(drop));
    let stdout = child.stdout.take().expect("stdout");
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let port = line
        .trim()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no address on stdout: {line:?}"));
    (DevServer { child, port }, line, text)
}

#[test]
fn an_explicit_loopback_host_serves_without_a_network_notice() {
    let (server, line, stderr) = start_on_host(&["--host", "127.0.0.1", "--port", "0"]);
    let port = server.port;
    assert_eq!(
        line.trim(),
        format!("Graphersal dev server: http://127.0.0.1:{port}/")
    );
    assert!(!stderr.contains("reachable from the network"), "{stderr}");
    assert!(stderr.contains("Loopback only."), "{stderr}");
    assert_eq!(get(port, "/api/info").status, 200);
    // The loopback keeps the strict Host check: another name or port is refused.
    for host in [
        format!("Host: 192.168.1.5:{port}"),
        "Host: 127.0.0.1:1".to_string(),
        format!("Host: graphersal:{port}"),
    ] {
        let answer = request(port, "GET", "/api/info", None, &[host.as_str()]);
        assert_eq!(answer.status, 403, "{host}: {}", answer.body);
    }
}

#[test]
fn a_wildcard_host_warns_and_accepts_network_names() {
    let (server, line, stderr) = start_on_host(&["--host", "0.0.0.0", "--port", "0"]);
    let port = server.port;
    // The stdout line is a URL a browser on this machine opens.
    assert_eq!(
        line.trim(),
        format!("Graphersal dev server: http://127.0.0.1:{port}/")
    );
    let notice = stderr
        .lines()
        .find(|l| l.starts_with("warning: the dev server listens on"))
        .unwrap_or_else(|| panic!("no network notice: {stderr}"));
    assert!(notice.contains(&format!("0.0.0.0:{port}")), "{notice}");
    assert!(notice.contains("reachable from the network"), "{notice}");
    assert!(notice.contains("NO authentication"), "{notice}");
    assert!(
        stderr.contains(" REACHABLE FROM THE NETWORK, see the warning below."),
        "{stderr}"
    );
    assert!(stderr.contains("(all interfaces: 0.0.0.0:"), "{stderr}");
    // Addresses, localhost and single-label names on any port (a port mapping) are served.
    for host in [
        format!("Host: 127.0.0.1:{port}"),
        "Host: localhost:9000".to_string(),
        "Host: 192.168.1.5:8080".to_string(),
        "Host: graphersal:8080".to_string(),
    ] {
        let answer = request(port, "GET", "/api/info", None, &[host.as_str()]);
        assert_eq!(answer.status, 200, "{host}: {}", answer.body);
    }
    // A fully qualified name (DNS rebinding) and a foreign Origin are refused.
    let answer = request(port, "GET", "/api/info", None, &["Host: evil.example:8080"]);
    assert_eq!(answer.status, 403, "{}", answer.body);
    let answer = request(
        port,
        "GET",
        "/api/info",
        None,
        &["Host: 192.168.1.5:8080", "Origin: http://192.168.1.9:8080"],
    );
    assert_eq!(answer.status, 403, "{}", answer.body);
    // The page's own origin passes: a write from the UI opened by IP address.
    let answer = request(
        port,
        "POST",
        "/api/ui/execute",
        Some(r#"{"script": "1 + 1"}"#),
        &[
            "Host: 192.168.1.5:8080",
            "Origin: http://192.168.1.5:8080",
            "Content-Type: application/json",
        ],
    );
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(answer.json()["ok"], true, "{}", answer.body);
}

/// `--allowed-host`: a fully qualified public name (behind a reverse proxy) is refused without
/// it and served with it, with an `https://` origin of that name.
#[test]
fn an_allowed_host_admits_a_public_name_and_its_https_origin() {
    let (plain, _, _) = start_on_host(&["--host", "0.0.0.0", "--port", "0"]);
    let answer = request(
        plain.port,
        "GET",
        "/api/info",
        None,
        &["Host: kb.example.com"],
    );
    assert_eq!(answer.status, 403, "{}", answer.body);
    assert!(answer.body.contains("--allowed-host"), "{}", answer.body);
    drop(plain);

    let (server, _, stderr) = start_on_host(&[
        "--host",
        "0.0.0.0",
        "--port",
        "0",
        "--allowed-host",
        "KB.example.com",
    ]);
    assert!(stderr.contains("kb.example.com"), "{stderr}");
    let port = server.port;
    for host in ["Host: kb.example.com", "Host: kb.example.com:443"] {
        let answer = request(port, "GET", "/api/info", None, &[host]);
        assert_eq!(answer.status, 200, "{host}: {}", answer.body);
    }
    // Another fully qualified name stays refused.
    let answer = request(port, "GET", "/api/info", None, &["Host: evil.example.com"]);
    assert_eq!(answer.status, 403, "{}", answer.body);
    // The page served through a TLS proxy: an https origin of the allowed name.
    for (host, origin) in [
        ("Host: kb.example.com", "Origin: https://kb.example.com"),
        ("Host: localhost:8080", "Origin: https://kb.example.com"),
        ("Host: kb.example.com", "Origin: http://kb.example.com"),
    ] {
        let answer = request(
            port,
            "POST",
            "/api/ui/execute",
            Some(r#"{"script": "1 + 1"}"#),
            &[host, origin, "Content-Type: application/json"],
        );
        assert_eq!(answer.status, 200, "{host} {origin}: {}", answer.body);
        assert_eq!(answer.json()["ok"], true, "{}", answer.body);
    }
    let answer = request(
        port,
        "GET",
        "/api/info",
        None,
        &["Host: kb.example.com", "Origin: https://evil.example.com"],
    );
    assert_eq!(answer.status, 403, "{}", answer.body);
}

/// `GRAPHERSAL_ALLOWED_HOSTS` (comma-separated) adds to `--allowed-host`; a malformed entry is a
/// usage error.
#[test]
fn allowed_hosts_come_from_the_environment_too() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "--graph", "empty", "--server", "--host", "0.0.0.0", "--port", "0",
        ])
        .args(["--allowed-host", "a.example.com"])
        .env("GRAPHERSAL_ALLOWED_HOSTS", "b.example.com, c.example.org")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("graphersal starts");
    let stdout = child.stdout.take().expect("stdout");
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let port: u16 = line
        .trim()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no address on stdout: {line:?}"));
    let server = DevServer { child, port };
    for host in ["a.example.com", "b.example.com", "c.example.org:8443"] {
        let header = format!("Host: {host}");
        let answer = request(server.port, "GET", "/api/info", None, &[header.as_str()]);
        assert_eq!(answer.status, 200, "{host}: {}", answer.body);
    }
    let answer = request(
        server.port,
        "GET",
        "/api/info",
        None,
        &["Host: d.example.com"],
    );
    assert_eq!(answer.status, 403, "{}", answer.body);
    drop(server);

    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "empty", "--server", "--port", "0"])
        .env("GRAPHERSAL_ALLOWED_HOSTS", "https://kb.example.com")
        .output()
        .expect("graphersal runs");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("GRAPHERSAL_ALLOWED_HOSTS"), "{stderr}");
}

/// `--allowed-host` without `--server` is a usage error; in an args file it is a list.
#[test]
fn allowed_host_needs_the_server_and_is_an_args_file_list() {
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--allowed-host", "kb.example.com", "-e", "1"])
        .output()
        .expect("graphersal runs");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--allowed-host needs --server"), "{stderr}");

    let dir = std::env::temp_dir().join(format!("graphersal_allowed_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("args.json");
    std::fs::write(
        &file,
        r#"{"graph": "empty", "host": "0.0.0.0", "allowed-host": ["x.example.com", "y.example.com"]}"#,
    )
    .unwrap();
    let file_arg = format!("@{}", file.display());
    let (server, _, stderr) = start_on_host(&[file_arg.as_str(), "--port", "0"]);
    assert!(stderr.contains("x.example.com, y.example.com"), "{stderr}");
    let answer = request(
        server.port,
        "GET",
        "/api/info",
        None,
        &["Host: y.example.com"],
    );
    assert_eq!(answer.status, 200, "{}", answer.body);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Starts the server in the directory `cwd` and returns it with the value of its `UI:` banner
/// row.
fn start_in(cwd: &std::path::Path, args: &[&str]) -> (DevServer, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .current_dir(cwd)
        .args(args)
        .args(["--server", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("graphersal starts");
    let stderr = child.stderr.take().expect("stderr");
    let mut banner = String::new();
    let mut lines = BufReader::new(stderr).lines();
    for line in lines.by_ref() {
        let line = line.unwrap();
        if let Some(value) = line.strip_prefix("  UI:") {
            banner = value.trim().to_string();
            break;
        }
    }
    // Keep reading: the server writes more banner lines, and a closed pipe would fail them.
    std::thread::spawn(move || lines.for_each(drop));
    let stdout = child.stdout.take().expect("stdout");
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let port = line
        .trim()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no address on stdout: {line:?}"));
    (DevServer { child, port }, banner)
}

/// A file of the repository's playground (the source of the embedded UI).
fn playground_file(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../playground")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn without_a_ui_directory_the_embedded_ui_is_served() {
    // A working directory without ./playground: the default silently falls back.
    let cwd = std::env::temp_dir().join(format!("graphersal_srv_{}_embedded", std::process::id()));
    std::fs::create_dir_all(&cwd).unwrap();
    let (server, banner) = start_in(&cwd, &["--graph", "modern"]);
    let port = server.port;
    assert_eq!(banner, "embedded");

    let index = get(port, "/");
    assert_eq!(index.status, 200);
    let headers = index.headers.to_ascii_lowercase();
    assert!(headers.contains("content-type: text/html"), "{headers}");
    assert!(headers.contains("cache-control: no-store"), "{headers}");
    assert_eq!(index.body, playground_file("index.html"));
    let module = get(port, "/js/main.js");
    assert_eq!(module.status, 200);
    assert!(
        module
            .headers
            .to_ascii_lowercase()
            .contains("text/javascript")
    );
    assert_eq!(module.body, playground_file("js/main.js"));
    let css = get(port, "/css/app.css");
    assert!(css.headers.to_ascii_lowercase().contains("text/css"));
    assert_eq!(
        get(port, "/reset/").body,
        playground_file("reset/index.html")
    );
    assert_eq!(
        get(port, "/reset").body,
        playground_file("reset/index.html")
    );
    assert!(
        get(port, "/assets/favicon.svg")
            .headers
            .contains("image/svg+xml")
    );
    // Not part of the embedded UI.
    for path in ["/README.md", "/build.sh", "/serve.py", "/tests/x.test.mjs"] {
        assert_eq!(get(port, path).status, 404, "{path}");
    }
    for path in [
        "/../index.html",
        "/%2e%2e/playground/index.html",
        "/js/../../playground/index.html",
        "/js/%2e%2e/index.html",
        "/./index.html",
    ] {
        assert_eq!(get(port, path).status, 404, "{path}");
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn a_file_of_the_ui_directory_wins_over_the_embedded_copy() {
    let ui = ui_dir("overlay");
    let (server, banner) = start_in(
        &std::env::temp_dir(),
        &["--graph", "modern", "--ui-dir", ui.to_str().unwrap()],
    );
    let port = server.port;
    assert!(banner.ends_with("(embedded fallback)"), "{banner}");
    assert!(banner.contains("overlay"), "{banner}");
    // The directory's changed index.html wins ...
    assert!(get(port, "/").body.contains("<title>ui</title>"));
    assert_eq!(get(port, "/js/app.js").body, "export const x = 1;");
    // ... a file missing there comes from the embedded copy.
    assert_eq!(get(port, "/js/main.js").body, playground_file("js/main.js"));
    assert_eq!(
        get(port, "/css/app.css").body,
        playground_file("css/app.css")
    );
    assert_eq!(get(port, "/missing.js").status, 404);
    for path in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/js/../../secret.txt",
    ] {
        let answer = get(port, path);
        assert_eq!(answer.status, 404, "{path}");
        assert!(!answer.body.contains("top secret"), "{path}");
    }
}

/// The diagnostic of a failed `/api/ui/execute` answer.
fn diagnostic(answer: &Value) -> String {
    assert_eq!(answer["ok"], false, "{answer}");
    answer["execution"]["error"]["diagnostic"]
        .as_str()
        .unwrap_or_else(|| panic!("no diagnostic: {answer}"))
        .to_string()
}

#[test]
fn the_limit_options_are_session_presets() {
    let ui = ui_dir("limits");
    let server = start(&[
        "--graph",
        "empty",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--timeout",
        "200",
        "--memory-limit",
        "64000000",
        "--memory-headroom",
        "1000000",
        "--max-operations",
        "100000000",
        "--max-traversers",
        "3",
    ]);
    let port = server.port;
    // /api/info reports what applies.
    let presets = get(port, "/api/info").json()["presets"].clone();
    assert_eq!(presets["options"]["evaluationTimeout"], 200, "{presets}");
    // --memory-limit / --memory-headroom set the process memory ceiling, not a preset.
    assert!(presets["options"]["memory.limit"].is_null(), "{presets}");
    assert!(presets["options"]["memory.headroom"].is_null(), "{presets}");
    assert_eq!(
        presets["options"]["traversal.max_traversers"], 3,
        "{presets}"
    );
    assert_eq!(
        presets["script_limits"]["max_operations"], 100000000,
        "{presets}"
    );
    assert_eq!(presets["script_timeout_ms"], 200, "{presets}");

    // A small query fits every limit.
    assert_eq!(execute(port, "g.v().count().next()")["ok"], true);
    // --timeout: the evaluationTimeout of every traversal ...
    let message = diagnostic(&execute(
        port,
        "g.inject(1).repeat(__.identity()).times(1000000000).count()",
    ));
    assert!(message.contains("evaluationTimeout"), "{message}");
    // ... which a query overrides ...
    let own = execute(
        port,
        r#"g.with("evaluationTimeout", 0).inject(1).repeat(__.identity()).times(10).count().next()"#,
    );
    assert_eq!(own["ok"], true, "{own}");
    // ... and the budget of a run as a whole: a loop between traversals stops too.
    let message = diagnostic(&execute(port, "let n = 0; loop { n += 1; }"));
    assert!(
        message.contains("Script exceeded evaluationTimeout of 200 ms"),
        "{message}"
    );
    // --max-traversers
    let message = diagnostic(&execute(port, "g.inject(1, 2, 3, 4, 5).to_list()"));
    assert!(message.contains("traversal.max_traversers"), "{message}");
    // --memory-limit: a run that grows past it fails and rolls back. The run lifts the
    // 200 ms evaluationTimeout for itself (as above), so on a loaded machine the timeout
    // cannot stop it before the memory ceiling does: only the limit under test decides.
    let message = diagnostic(&execute(
        port,
        r#"g.with("evaluationTimeout", 0).addV("x").inject(1).repeat(__.path()).times(40).count().next()"#,
    ));
    assert!(
        message.contains("Resource limit 'memory.limit' exceeded (limit 64000000"),
        "{message}"
    );
    assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 0);
    // The server serves on.
    assert_eq!(execute(port, "g.v().count().next()")["ok"], true);
}

#[test]
fn the_script_limits_bound_a_run() {
    let ui = ui_dir("script_limits");
    let server = start(&[
        "--graph",
        "empty",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--max-operations",
        "10000",
    ]);
    let port = server.port;
    let message = diagnostic(&execute(port, "let n = 0; loop { n += 1; }"));
    assert!(message.contains("Resource limit"), "{message}");
    assert_eq!(execute(port, "1 + 1")["ok"], true);
}

#[test]
fn without_limit_options_the_server_runs_like_the_playground() {
    let ui = ui_dir("no_limits");
    let server = start(&["--graph", "empty", "--ui-dir", ui.to_str().unwrap()]);
    let presets = get(server.port, "/api/info").json()["presets"].clone();
    assert_eq!(
        presets,
        serde_json::json!({"options": {}, "script_limits": {}, "script_timeout_ms": null})
    );
}

#[test]
fn display_options_are_rejected_with_server() {
    for flag in [
        &["--max-rows", "5"][..],
        &["--no-limit"][..],
        &["--format", "json"][..],
        &["--spelling", "camel"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(["--server", "--port", "0"])
            .args(flag)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{flag:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("{} does not apply to --server", flag[0])),
            "{stderr}"
        );
    }
}

/// The dev server on a Store directory: commits survive a restart (the first server is killed,
/// not closed), the store endpoints list, checkpoint, mark and download snapshots.
#[test]
fn a_server_on_a_store_directory_keeps_its_writes_across_restarts() {
    let ui = ui_dir("store");
    let data = ui.parent().unwrap().join("data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg, "--create-store"]);
    let port = server.port;
    let info = get(port, "/api/info").json();
    assert!(info["store"].as_str().unwrap().ends_with("data"), "{info}");
    let r = execute(
        port,
        r#"g.add_v("person").property("name", "ann").to_list()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let snapshot = post(port, "/api/v1/store/checkpoint", r#"{"name": "first"}"#).json();
    assert_eq!(snapshot["snapshot"]["commit_seq"], 1, "{snapshot}");
    assert_eq!(snapshot["snapshot"]["name"], "first");
    let mark = post(port, "/api/v1/store/mark", r#"{"name": "after-ann"}"#).json();
    assert_eq!(mark["mark"]["commit_seq"], 1, "{mark}");
    let dup = post(port, "/api/v1/store/mark", r#"{"name": "after-ann"}"#);
    assert_eq!(dup.status, 409, "{}", dup.body);
    execute(
        port,
        r#"g.add_v("person").property("name", "bob").to_list()"#,
    );
    let store = get(port, "/api/v1/store").json();
    assert_eq!(store["store"]["commit_seq"], 2, "{store}");
    assert_eq!(store["store"]["snapshots"].as_array().unwrap().len(), 2);
    assert_eq!(store["store"]["marks"][0]["name"], "after-ann");
    let download = get(port, "/api/v1/store/snapshot?commit=1");
    assert_eq!(download.status, 200);
    assert!(
        download.headers.contains("graph-1.gsnap"),
        "{}",
        download.headers
    );
    assert!(download.body.starts_with("GRSLPACK"));
    let current = get(port, "/api/v1/export?format=gsnap");
    assert_eq!(current.status, 200);
    assert!(current.body.starts_with("GRSLPACK"));
    assert_eq!(get(port, "/api/v1/store/snapshot?commit=99").status, 404);
    drop(server); // killed: no clean close

    let server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg]);
    let r = execute(server.port, r#"g.v().values("name").order().to_list()"#);
    assert_eq!(
        r["execution"]["results"],
        serde_json::json!(["ann", "bob"]),
        "{r}"
    );
    drop(server);

    // Without a store: no store endpoints.
    let server = start(&["--graph", "modern", "--ui-dir", &ui_arg]);
    assert_eq!(
        get(server.port, "/api/v1/store").json()["store"],
        Value::Null
    );
    assert_eq!(
        post(server.port, "/api/v1/store/checkpoint", "{}").status,
        409
    );
}

/// Ctrl+C (SIGINT) stops the server and closes its store cleanly; a damaged store is served
/// read-only in maintenance mode with its damage report.
#[cfg(unix)]
#[test]
fn ctrl_c_closes_the_store_cleanly_and_a_damaged_store_is_served_read_only() {
    let ui = ui_dir("store-signal");
    let data = ui.parent().unwrap().join("data-signal");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let mut server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg, "--create-store"]);
    let r = execute(
        server.port,
        r#"g.add_v("person").property("name", "ann").to_list()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let info = get(server.port, "/api/info").json();
    assert_eq!(info["maintenance"], Value::Null, "{info}");
    let status = Command::new("kill")
        .args(["-INT", &server.child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let exit = loop {
        if let Some(exit) = server.child.try_wait().unwrap() {
            break exit;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the server did not stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(exit.success(), "{exit:?}");
    let info = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["store", "info", &data_arg])
        .output()
        .unwrap();
    let info = String::from_utf8_lossy(&info.stdout);
    assert!(info.contains("closed cleanly"), "{info}");

    // A damaged WAL record: maintenance mode, read-only, the report in the API.
    let wal = std::fs::read_dir(data.join("wal"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .max()
        .unwrap();
    let mut bytes = std::fs::read(&wal).unwrap();
    let last = bytes.len() - 3;
    bytes[last] ^= 0x40;
    std::fs::write(&wal, bytes).unwrap();
    let server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg]);
    let info = get(server.port, "/api/info").json();
    assert_eq!(info["maintenance"]["recoverable"], false, "{info}");
    let store = get(server.port, "/api/v1/store").json();
    let damage = store["store"]["maintenance"]["damage"].as_array().unwrap();
    assert_eq!(damage[0]["kind"], "wal_record", "{store}");
    assert_eq!(damage[0]["lost"], true, "{store}");
    let r = execute(server.port, r#"g.v().count().next()"#);
    assert_eq!(r["execution"]["results"], serde_json::json!([0]), "{r}");
    let r = execute(
        server.port,
        r#"g.add_v("person").property("name", "bob").to_list()"#,
    );
    assert_eq!(r["ok"], false, "{r}");
    assert!(r.to_string().contains("maintenance mode"), "{r}");
    let checkpoint = post(server.port, "/api/v1/store/checkpoint", "{}");
    // Maintenance mode is store damage: 500, code 4003.
    assert_eq!(checkpoint.status, 500, "{}", checkpoint.body);
    assert_eq!(checkpoint.json()["code"], 4003, "{}", checkpoint.body);
    drop(server);
    let _ = std::fs::remove_dir_all(&data);
}

/// A backup directory is served READ-ONLY: `/api/info` and `/api/v1/store` carry the marker for
/// the banner, queries read it, writes, checkpoints and marks are refused, a read-only view of
/// an older commit it holds works.
#[test]
fn a_backup_directory_is_served_read_only() {
    let ui = ui_dir("backup");
    let base = ui.parent().unwrap().to_path_buf();
    let data = base.join("data-backup-src");
    let backup = base.join("data-backup");
    for path in [&data, &backup] {
        let _ = std::fs::remove_dir_all(path);
    }
    let graphersal = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let (d, b) = (data.to_str().unwrap(), backup.to_str().unwrap());
    graphersal(&["store", "create", d, "--from", "modern"]);
    graphersal(&[
        "--graph",
        d,
        "-e",
        r#"g.add_v("person").property("name", "ann").to_list()"#,
    ]);
    graphersal(&["store", "backup", d, b]);
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", b, "--ui-dir", &ui_arg]);
    let info = get(server.port, "/api/info").json();
    assert_eq!(info["backup"]["commit_seq"], 1, "{info}");
    assert!(
        info["backup"]["restore"]
            .as_str()
            .unwrap()
            .contains("store restore"),
        "{info}"
    );
    let store = get(server.port, "/api/v1/store").json();
    assert_eq!(store["store"]["backup"]["commit_seq"], 1, "{store}");
    let r = execute(server.port, r#"g.v().count().next()"#);
    assert_eq!(r["execution"]["results"], serde_json::json!([7]), "{r}");
    let r = execute(server.port, r#"g.add_v("x").to_list()"#);
    assert_eq!(r["ok"], false, "{r}");
    assert!(r.to_string().contains("is a backup"), "{r}");
    for path in ["/api/v1/store/checkpoint", "/api/v1/store/mark"] {
        let answer = post(server.port, path, r#"{"name": "x"}"#);
        // A backup is read-only: 409, code 7003.
        assert_eq!(answer.status, 409, "{path}: {}", answer.body);
        assert_eq!(answer.json()["code"], 7003, "{path}: {}", answer.body);
    }
    let view = ok_json(post(
        server.port,
        "/api/v1/store/view",
        r#"{"target": {"commit": 0}}"#,
    ));
    assert_eq!(view["view"]["commit_seq"], 0, "{view}");
    assert_eq!(names(server.port).as_array().unwrap().len(), 6);
    drop(server);
    for path in [&data, &backup] {
        let _ = std::fs::remove_dir_all(path);
    }
}

fn names(port: u16) -> Value {
    let r = execute(port, r#"g.v().values("name").order().to_list()"#);
    assert_eq!(r["ok"], true, "{r}");
    r["execution"]["results"].clone()
}

fn ok_json(answer: Answer) -> Value {
    assert_eq!(answer.status, 200, "{}", answer.body);
    answer.json()
}

/// The Store menu's time travel over HTTP: a read-only view at a mark, a commit and a time
/// (writes refused, back to live), a fork next to the store, a rollback (that waits for the
/// running query instead of cancelling it) with the attic: changes, restore, the restore
/// refused after a new commit,
/// fork and remove of an entry.
#[test]
fn store_views_forks_rollbacks_and_the_attic_over_http() {
    let ui = ui_dir("store-travel");
    let base = ui.parent().unwrap().to_path_buf();
    let data = base.join("data");
    for entry in std::fs::read_dir(&base).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("data") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg, "--create-store"]);
    let port = server.port;
    let add = |name: &str| {
        let r = execute(
            port,
            &format!(r#"g.add_v("person").property("name", "{name}").to_list()"#),
        );
        assert_eq!(r["ok"], true, "{r}");
    };
    add("ann"); // commit 1
    ok_json(post(port, "/api/v1/store/mark", r#"{"name": "m1"}"#));
    add("bob"); // commit 2
    ok_json(post(port, "/api/v1/store/checkpoint", r#"{"name": "two"}"#));
    add("cy"); // commit 3
    let store = ok_json(get(port, "/api/v1/store"))["store"].clone();
    assert_eq!(store["commit_seq"], 3, "{store}");
    assert_eq!(store["view"], Value::Null, "{store}");
    let mark_time = store["marks"][0]["time"].as_str().unwrap().to_string();
    assert!(mark_time.ends_with('Z'), "{mark_time}");

    // A read-only view at the mark: queries read it, writes are refused, Checkpoint too.
    let view = ok_json(post(
        port,
        "/api/v1/store/view",
        r#"{"target": {"mark": "m1"}}"#,
    ));
    assert_eq!(view["view"]["commit_seq"], 1, "{view}");
    assert!(
        view["graph"]["name"]
            .as_str()
            .unwrap()
            .contains("Read-only view of commit 1"),
        "{view}"
    );
    assert_eq!(names(port), serde_json::json!(["ann"]));
    assert_eq!(get(port, "/api/info").json()["view"]["commit_seq"], 1);
    let r = execute(port, r#"g.add_v("person").property("name", "x").to_list()"#);
    assert_eq!(r["ok"], false, "{r}");
    assert!(
        r.to_string()
            .contains("the served state is a read-only view at commit 1 (mark"),
        "{r}"
    );
    assert!(r.to_string().contains("Back to the live graph"), "{r}");
    assert!(!r.to_string().contains("write-ahead"), "{r}");
    assert_eq!(names(port), serde_json::json!(["ann"]));
    let refused = post(port, "/api/v1/store/checkpoint", "{}");
    assert_eq!(refused.status, 409, "{}", refused.body);
    // By commit, by time (microseconds and RFC 3339).
    let view = ok_json(post(
        port,
        "/api/v1/store/view",
        r#"{"target": {"commit": 2}}"#,
    ));
    assert_eq!(view["view"]["commit_seq"], 2, "{view}");
    assert_eq!(names(port), serde_json::json!(["ann", "bob"]));
    let body = format!(r#"{{"target": {{"time": "{mark_time}"}}}}"#);
    let view = ok_json(post(port, "/api/v1/store/view", &body));
    assert_eq!(view["view"]["commit_seq"], 1, "{view}");
    let view = ok_json(post(
        port,
        "/api/v1/store/view",
        r#"{"target": {"time": "2000-01-01T00:00Z"}}"#,
    ));
    assert_eq!(view["view"]["commit_seq"], 0, "{view}");
    assert_eq!(names(port), serde_json::json!([]));
    assert_eq!(
        post(
            port,
            "/api/v1/store/view",
            r#"{"target": {"mark": "nope"}}"#
        )
        .status,
        409
    );
    assert_eq!(post(port, "/api/v1/store/view", r#"{}"#).status, 400);
    assert_eq!(
        post(
            port,
            "/api/v1/store/view",
            r#"{"target": {"time": "noon"}}"#
        )
        .status,
        400
    );
    let live = ok_json(post(port, "/api/v1/store/live", "{}"));
    assert_eq!(live["view"], Value::Null);
    assert_eq!(names(port), serde_json::json!(["ann", "bob", "cy"]));
    assert_eq!(get(port, "/api/info").json()["view"], Value::Null);

    // A fork next to the store (the default directory), then a taken directory.
    let fork = ok_json(post(
        port,
        "/api/v1/store/fork",
        r#"{"target": {"commit": 2}}"#,
    ));
    let fork_dir = fork["fork"]["dir"].as_str().unwrap().to_string();
    assert!(fork_dir.ends_with("data-fork-commit-2"), "{fork}");
    assert!(
        fork["fork"]["open"].as_str().unwrap().contains("--server"),
        "{fork}"
    );
    let count = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", &fork_dir, "-e", "g.v().count().next()"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "2");
    let taken = post(
        port,
        "/api/v1/store/fork",
        r#"{"target": {"commit": 2}, "dir": "data-fork-commit-2"}"#,
    );
    assert_eq!(taken.status, 409, "{}", taken.body);
    let again = ok_json(post(
        port,
        "/api/v1/store/fork",
        r#"{"target": {"mark": "m1"}}"#,
    ));
    assert!(
        again["fork"]["dir"]
            .as_str()
            .unwrap()
            .ends_with("data-fork-mark-m1"),
        "{again}"
    );

    // Opening a view, and a rollback from inside it (which lands on the live graph), wait
    // for a running query instead of cancelling it: stopping a query is its client's Stop.
    let waits_for_the_query = |path: &'static str, body: &'static str| {
        let running = std::thread::spawn(move || {
            page_run(port, "stopper", "let n = 0; loop { n += 1; }", None)
        });
        std::thread::sleep(Duration::from_millis(500));
        let action = std::thread::spawn(move || post(port, path, body));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!action.is_finished(), "{path} waits for the query");
        assert!(!running.is_finished(), "{path} did not cancel the query");
        assert!(page_stop(port, "stopper", None));
        let r = running.join().unwrap();
        assert_eq!(r["ok"], false, "cancelled by its Stop: {r}");
        ok_json(action.join().unwrap())
    };
    waits_for_the_query("/api/v1/store/view", r#"{"target": {"commit": 2}}"#);
    let rolled = waits_for_the_query("/api/v1/store/rollback", r#"{"target": {"mark": "m1"}}"#);
    assert_eq!(rolled["rollback"]["target"], 1, "{rolled}");
    assert_eq!(rolled["rollback"]["previous_commit_seq"], 3, "{rolled}");
    assert!(
        rolled["rollback"]["undo"]
            .as_str()
            .unwrap()
            .contains("restore"),
        "{rolled}"
    );
    assert_eq!(rolled["store"]["view"], Value::Null, "{rolled}");
    assert_eq!(rolled["graph"]["vertex_count"], 1, "{rolled}");
    assert_eq!(names(port), serde_json::json!(["ann"]));
    let id = rolled["rollback"]["attic"].as_str().unwrap().to_string();
    let entry = &rolled["store"]["attic"][0];
    assert_eq!(entry["id"], id.as_str(), "{rolled}");
    assert_eq!(entry["restorable"], true, "{rolled}");
    assert_eq!(entry["first_commit_seq"], 2, "{rolled}");
    assert!(entry["bytes"].as_u64().unwrap() > 0, "{rolled}");
    let changes = ok_json(get(port, &format!("/api/v1/store/attic/changes?id={id}")));
    assert_eq!(changes["commit_count"], 2, "{changes}");
    assert_eq!(changes["totals"]["add_vertex"], 2, "{changes}");
    assert!(
        changes["commits"][0]["samples"][0]
            .as_str()
            .unwrap()
            .starts_with("add vertex"),
        "{changes}"
    );
    // Page by page: the second commit alone, the totals still over all.
    let page = ok_json(get(
        port,
        &format!("/api/v1/store/attic/changes?id={id}&offset=1&limit=1"),
    ));
    assert_eq!(page["commits"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["commits"][0]["commit_seq"], 3, "{page}");
    assert_eq!(page["totals"]["add_vertex"], 2, "{page}");
    assert_eq!(page["has_more"], false, "{page}");
    assert_eq!(changes["limit"], 100, "{changes}");
    assert_eq!(
        get(
            port,
            &format!("/api/v1/store/attic/changes?id={id}&offset=x")
        )
        .status,
        400
    );
    assert_eq!(get(port, "/api/v1/store/attic/changes").status, 400);
    // An unknown attic entry is a state conflict: 409, code 7000.
    assert_eq!(get(port, "/api/v1/store/attic/changes?id=nope").status, 409);
    let verified = ok_json(post(port, "/api/v1/store/verify", "{}"));
    assert_eq!(verified["verify"]["ok"], true, "{verified}");

    // Restore: back at commit 3 with everything.
    let restored = ok_json(post(
        port,
        "/api/v1/store/attic/restore",
        &format!(r#"{{"id": "{id}"}}"#),
    ));
    assert_eq!(restored["restored"]["commit_seq"], 3, "{restored}");
    assert_eq!(restored["graph"]["vertex_count"], 3, "{restored}");
    assert_eq!(names(port), serde_json::json!(["ann", "bob", "cy"]));
    assert_eq!(
        restored["store"]["attic"].as_array().unwrap().len(),
        0,
        "{restored}"
    );

    // After a new commit the entry can only be forked or removed.
    let rolled = ok_json(post(
        port,
        "/api/v1/store/rollback",
        r#"{"target": {"commit": 1}}"#,
    ));
    let id = rolled["rollback"]["attic"].as_str().unwrap().to_string();
    add("eve");
    let store = ok_json(get(port, "/api/v1/store"))["store"].clone();
    assert_eq!(store["attic"][0]["restorable"], false, "{store}");
    assert!(
        store["attic"][0]["restore_blocked"]
            .as_str()
            .unwrap()
            .contains("new commits"),
        "{store}"
    );
    let refused = post(
        port,
        "/api/v1/store/attic/restore",
        &format!(r#"{{"id": "{id}"}}"#),
    );
    // The store moved on since the rollback: a state conflict, 409 (code 7000).
    assert_eq!(refused.status, 409, "{}", refused.body);
    let forked = ok_json(post(
        port,
        "/api/v1/store/attic/fork",
        &format!(r#"{{"id": "{id}"}}"#),
    ));
    let attic_fork = forked["fork"]["dir"].as_str().unwrap().to_string();
    let count = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", &attic_fork, "-e", "g.v().count().next()"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "3");
    ok_json(post(
        port,
        "/api/v1/store/attic/remove",
        &format!(r#"{{"id": "{id}"}}"#),
    ));
    let store = ok_json(get(port, "/api/v1/store"))["store"].clone();
    assert_eq!(store["attic"].as_array().unwrap().len(), 0, "{store}");

    // Delete mode: no attic entry; a target at or after the position is refused.
    let rolled = ok_json(post(
        port,
        "/api/v1/store/rollback",
        r#"{"target": {"commit": 0}, "delete": true}"#,
    ));
    assert_eq!(rolled["rollback"]["attic"], Value::Null, "{rolled}");
    assert_eq!(names(port), serde_json::json!([]));
    let nothing = post(
        port,
        "/api/v1/store/rollback",
        r#"{"target": {"commit": 5}}"#,
    );
    // Nothing after the target: a state conflict, 409 (code 7000).
    assert_eq!(nothing.status, 409, "{}", nothing.body);
    assert_eq!(get(port, "/api/v1/store/rollback").status, 405);
    drop(server);

    // Without a store: 409.
    let server = start(&["--graph", "modern", "--ui-dir", &ui_arg]);
    assert_eq!(
        post(
            server.port,
            "/api/v1/store/view",
            r#"{"target": {"commit": 0}}"#
        )
        .status,
        409
    );
    drop(server);
    for entry in std::fs::read_dir(&base).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("data") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Compact never makes a mark unreachable without `drop_marks`: 409 with the list, nothing
/// changed; confirmed, it runs and names them.
#[test]
fn compact_answers_409_with_the_marks_it_would_make_unreachable() {
    let ui = ui_dir("store-compact-marks");
    let base = ui.parent().unwrap().to_path_buf();
    let data = base.join("data");
    for entry in std::fs::read_dir(&base).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("data") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg, "--create-store"]);
    let port = server.port;
    for round in 0..4 {
        let r = execute(
            port,
            &format!(r#"g.add_v("person").property("name", "p{round}").to_list()"#),
        );
        assert_eq!(r["ok"], true, "{r}");
        if round < 2 {
            let body = format!(r#"{{"name": "m{round}"}}"#);
            ok_json(post(port, "/api/v1/store/mark", &body));
        }
        ok_json(post(port, "/api/v1/store/checkpoint", "{}"));
    }
    let store = ok_json(get(port, "/api/v1/store"))["store"].clone();
    assert_eq!(
        store["compaction"]["prune_marks_unreachable"],
        serde_json::json!(["m0", "m1"]),
        "{store}"
    );
    for body in ["{}", "", r#"{"drop_marks": false}"#] {
        let refused = post(port, "/api/v1/store/compact", body);
        assert_eq!(refused.status, 409, "{}", refused.body);
        let answer = refused.json();
        assert_eq!(
            answer["details"]["marks_unreachable"],
            serde_json::json!(["m0", "m1"]),
            "{answer}"
        );
        let error = answer["detail"].as_str().unwrap();
        assert!(error.contains("\"m0\", \"m1\""), "{error}");
        assert!(error.contains("drop_marks"), "{error}");
    }
    let after = ok_json(get(port, "/api/v1/store"))["store"].clone();
    assert_eq!(after["marks"].as_array().unwrap().len(), 2, "{after}");
    assert_eq!(after["snapshots"], store["snapshots"], "nothing removed");
    let done = ok_json(post(
        port,
        "/api/v1/store/compact",
        r#"{"drop_marks": true}"#,
    ));
    assert_eq!(
        done["compact"]["marks_unreachable"],
        serde_json::json!(["m0", "m1"]),
        "{done}"
    );
    let after = ok_json(get(port, "/api/v1/store"))["store"].clone();
    assert!(after["marks"].as_array().unwrap().is_empty(), "{after}");
    // No mark affected any more: no confirmation needed.
    ok_json(post(port, "/api/v1/store/compact", "{}"));
    drop(server);
    for entry in std::fs::read_dir(&base).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("data") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[test]
fn a_single_file_store_is_served_with_the_compaction_advice_and_compact() {
    let ui = ui_dir("store-file");
    let base = ui.parent().unwrap().to_path_buf();
    for entry in std::fs::read_dir(&base).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("data") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let data = base.join("data.gstore");
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg, "--create-store"]);
    let port = server.port;
    assert!(data.is_file(), "one file");
    for round in 0..3 {
        let r = execute(
            port,
            &format!(
                r#"g.v().drop().to_list(); g.add_v("person").property("name", "p{round}").to_list()"#
            ),
        );
        assert_eq!(r["ok"], true, "{r}");
        ok_json(post(port, "/api/v1/store/checkpoint", "{}"));
    }
    let store = ok_json(get(port, "/api/v1/store"))["store"].clone();
    assert_eq!(store["kind"], "file", "{store}");
    assert!(
        store["space"]["total_bytes"].as_u64().unwrap() > 0,
        "{store}"
    );
    let advice = &store["compaction"];
    assert_eq!(advice["compactable"], true, "{advice}");
    assert_eq!(advice["recommended"], false, "small: {advice}");
    assert_eq!(advice["decided_by"], "total_bytes", "{advice}");
    assert_eq!(advice["prune_first"], true, "{advice}");
    let polled = ok_json(get(port, "/api/v1/store/compaction"));
    assert_eq!(polled["compaction"]["total_bytes"], advice["total_bytes"]);
    // Compact (the menu enables it only when recommended; the endpoint always runs it).
    let size = std::fs::metadata(&data).unwrap().len();
    let compacted = ok_json(post(port, "/api/v1/store/compact", "{}"));
    assert_eq!(compacted["compact"]["compacted"], true, "{compacted}");
    assert!(
        !compacted["compact"]["snapshots_removed"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{compacted}"
    );
    assert!(std::fs::metadata(&data).unwrap().len() < size);
    assert_eq!(compacted["compaction"]["prune_first"], false, "{compacted}");
    assert_eq!(names(port), serde_json::json!(["p2"]));
    let r = execute(
        port,
        r#"g.add_v("person").property("name", "after").to_list()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    // A fork of a single-file store is a single file next to it.
    ok_json(post(port, "/api/v1/store/mark", r#"{"name": "here"}"#));
    let fork = ok_json(post(
        port,
        "/api/v1/store/fork",
        r#"{"target": {"mark": "here"}}"#,
    ));
    let fork_path = fork["fork"]["dir"].as_str().unwrap().to_string();
    assert!(
        fork_path.contains("data-fork-") && fork_path.ends_with(".gstore"),
        "{fork}"
    );
    assert!(std::path::Path::new(&fork_path).is_file());
    assert_eq!(get(port, "/api/v1/store/compact").status, 405);
    drop(server);
    for entry in std::fs::read_dir(&base).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("data") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

// ------------------------------------------------------------------ MCP (`--server --mcp`)

const MCP_ACCEPT: &str = "Accept: application/json, text/event-stream";

/// One MCP client: `initialize`d, its session id sent on every later request.
struct McpClient {
    port: u16,
    session: String,
    extra: Vec<String>,
    next_id: u64,
}

impl McpClient {
    /// `initialize` (protocol 2025-06-18) and `notifications/initialized`; `extra` are header
    /// lines sent on every request (a token).
    fn connect(port: u16, extra: &[&str]) -> Self {
        let extra: Vec<String> = extra.iter().map(|h| h.to_string()).collect();
        let answer = mcp_post(
            port,
            &extra,
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test-agent","version":"9"}}}"#,
        );
        assert_eq!(answer.status, 200, "{}", answer.body);
        let init = answer.json();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18", "{init}");
        assert_eq!(init["result"]["serverInfo"]["name"], "graphersal-dev");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        assert!(init["result"]["capabilities"]["resources"].is_object());
        let session = answer
            .headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_string())
            })
            .expect("Mcp-Session-Id");
        let client = Self {
            port,
            session,
            extra,
            next_id: 1,
        };
        let note = client.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        assert_eq!(note.status, 202, "{}", note.body);
        assert!(note.body.is_empty());
        client
    }

    fn headers(&self) -> Vec<String> {
        let mut headers = self.extra.clone();
        headers.push(format!("Mcp-Session-Id: {}", self.session));
        headers.push("MCP-Protocol-Version: 2025-06-18".to_string());
        headers
    }

    fn send(&self, body: &str) -> Answer {
        mcp_post(self.port, &self.headers(), body)
    }

    /// A request; the JSON-RPC answer (status 200).
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params,
        });
        let answer = self.send(&body.to_string());
        assert_eq!(answer.status, 200, "{method}: {}", answer.body);
        let value = answer.json();
        assert_eq!(value["id"], self.next_id, "{value}");
        value
    }

    /// `tools/call`: `(is_error, text)`.
    fn call(&mut self, tool: &str, arguments: Value) -> (bool, String) {
        let answer = self.rpc(
            "tools/call",
            serde_json::json!({"name": tool, "arguments": arguments}),
        );
        let result = &answer["result"];
        assert!(result.is_object(), "{tool}: {answer}");
        (
            result["isError"].as_bool().unwrap(),
            result["content"][0]["text"].as_str().unwrap().to_string(),
        )
    }

    fn tool_names(&mut self) -> Vec<String> {
        self.rpc("tools/list", serde_json::json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }
}

fn mcp_post(port: u16, extra: &[String], body: &str) -> Answer {
    let mut headers: Vec<&str> = vec![JSON, MCP_ACCEPT];
    headers.extend(extra.iter().map(String::as_str));
    request(port, "POST", "/mcp", Some(body), &headers)
}

fn changes(port: u16) -> Value {
    get(port, "/api/v1/changes").json()
}

#[test]
fn mcp_lifecycle_tools_resources_and_the_change_feed() {
    let ui = ui_dir("mcp");
    std::fs::write(
        ui.join("js/examples.json"),
        r#"[{"group": "Modern graph", "graph": "modern", "title": "Count", "script": "g.v().count()"}]"#,
    )
    .unwrap();
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--mcp",
    ]);
    let port = server.port;
    let info = get(port, "/api/info").json();
    assert_eq!(info["mcp"]["read_only"], false, "{info}");
    assert_eq!(info["mcp"]["client"], Value::Null, "{info}");
    assert_eq!(changes(port)["version"], 0);

    let mut mcp = McpClient::connect(port, &[]);
    assert_eq!(
        get(port, "/api/info").json()["mcp"]["client"]["name"],
        "test-agent"
    );
    assert_eq!(
        mcp.rpc("ping", serde_json::json!({}))["result"],
        serde_json::json!({})
    );

    let names = mcp.tool_names();
    for name in [
        "query",
        "get_schema",
        "infer_schema",
        "validate_schema",
        "validate_schema_patch",
        "diff_schema",
        "set_schema",
        "patch_schema",
        "statistics",
        "graph_info",
    ] {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }
    // The graph only: no persistence tools.
    assert!(!names.iter().any(|n| n == "rollback"), "{names:?}");
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let set_schema = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "set_schema")
        .unwrap()
        .clone();
    assert_eq!(set_schema["annotations"]["destructiveHint"], true);
    assert!(set_schema["inputSchema"]["required"][0] == "schema");

    // query: reads, a profile, a write recorded in the change feed as "mcp", an error.
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.v().has_label("person").values("name")"#, "profile": true}),
    );
    assert!(!error, "{text}");
    assert!(text.starts_with("ok: 4 results"), "{text}");
    assert!(text.contains("\"marko\""), "{text}");
    assert!(text.contains("Traversal metrics"), "{text}");
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.v().values("name")"#, "max_rows": 2}),
    );
    assert!(!error && text.contains("note:"), "{text}");
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.add_v("person").property("name", "ada")"#}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("committed as commit 1"), "{text}");
    let feed = changes(port);
    assert_eq!(feed["version"], 1, "{feed}");
    assert_eq!(feed["commit_seq"], 1, "{feed}");
    assert_eq!(feed["recent"][0]["by"], "mcp", "{feed}");
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.add_v("x").next(); g.v().bogus()"#}),
    );
    assert!(error, "{text}");
    assert!(
        text.contains("rolled back") && text.contains("bogus"),
        "{text}"
    );
    assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 7);
    let (error, text) = mcp.call("query", serde_json::json!({}));
    assert!(error && text.contains("script"), "{text}");

    // A browser tab's change is recorded with its client id.
    let r = request(
        port,
        "POST",
        "/api/ui/execute",
        Some(r#"{"script": "g.add_v(\"tab\").next()"}"#),
        &[JSON, "X-Graphersal-Client: tab-1"],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let feed = changes(port);
    assert_eq!(feed["version"], 2, "{feed}");
    assert_eq!(feed["recent"][1]["by"], "tab-1", "{feed}");

    // The schema tools.
    let (error, text) = mcp.call("get_schema", serde_json::json!({"format": "json"}));
    assert!(!error && text.starts_with("null"), "{text}");
    let (error, inferred) = mcp.call("infer_schema", serde_json::json!({"format": "json"}));
    assert!(!error, "{inferred}");
    let inferred: Value = serde_json::from_str(&inferred).unwrap();
    let (error, text) = mcp.call(
        "validate_schema",
        serde_json::json!({"schema": inferred, "mode": "closed"}),
    );
    assert!(!error && text.contains("violations"), "{text}");
    let (error, text) = mcp.call("diff_schema", serde_json::json!({"schema": inferred}));
    assert!(!error && text.contains("compatible"), "{text}");
    let (error, text) = mcp.call(
        "set_schema",
        serde_json::json!({"schema": inferred.to_string(), "mode": "open"}),
    );
    assert!(
        !error && text.contains("\"schema_mode\":\"open\""),
        "{text}"
    );
    let patch = serde_json::json!({"vertices": {"person": {"schema": {"properties": {"email": {"type": "string"}}}}}});
    let (error, text) = mcp.call("validate_schema_patch", serde_json::json!({"patch": patch}));
    assert!(!error && text.contains("violations"), "{text}");
    let (error, text) = mcp.call("patch_schema", serde_json::json!({"patch": patch}));
    assert!(!error && text.contains("email"), "{text}");
    let (error, text) = mcp.call(
        "patch_schema",
        serde_json::json!({"patch": {"vertices": {"person": {"schema": 7}}}}),
    );
    assert!(error && text.contains("Help:"), "{text}");
    let (error, text) = mcp.call("set_schema", serde_json::json!({}));
    assert!(error && text.contains("schema"), "{text}");

    let (error, text) = mcp.call("statistics", serde_json::json!({}));
    assert!(!error && text.contains("limits"), "{text}");
    let (error, text) = mcp.call("graph_info", serde_json::json!({}));
    assert!(!error && text.contains("\"mcp_read_only\":false"), "{text}");

    // Unknown tools and methods are JSON-RPC errors.
    let unknown = mcp.rpc(
        "tools/call",
        serde_json::json!({"name": "rollback", "arguments": {}}),
    );
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    assert_eq!(
        unknown["error"]["message"], "unknown tool \"rollback\"",
        "{unknown}"
    );
    assert_eq!(mcp.rpc("nope/nope", Value::Null)["error"]["code"], -32601);

    // Resources.
    let list = mcp.rpc("resources/list", serde_json::json!({}));
    let uris: Vec<&str> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris,
        [
            "graphersal://schema",
            "graphersal://schema-summary",
            "graphersal://statistics",
            "graphersal://dsl-reference",
            "graphersal://examples",
            "graphersal://saved-queries",
            "graphersal://gql-reference"
        ]
    );
    let read = |mcp: &mut McpClient, uri: &str| -> String {
        let answer = mcp.rpc("resources/read", serde_json::json!({"uri": uri}));
        answer["result"]["contents"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{uri}: {answer}"))
            .to_string()
    };
    assert!(read(&mut mcp, "graphersal://schema").contains("email"));
    assert!(read(&mut mcp, "graphersal://statistics").contains("statistics"));
    let reference = read(&mut mcp, "graphersal://dsl-reference");
    assert!(reference.contains("has_label") && reference.contains("hasLabel"));
    // Every line carries the function's doc text and example from the engine's doc table.
    assert!(
        reference.contains("[hasLabel]: Keeps elements whose label")
            && reference.contains("Example: `g.v().has_label(\"software\")"),
        "{reference}"
    );
    assert!(
        reference
            .lines()
            .filter(|l| l.starts_with("- "))
            .all(|l| l.contains(" Example: `") || l.contains(": as ")),
        "{reference}"
    );
    assert!(reference.len() < 64 * 1024, "{}", reference.len());
    assert!(read(&mut mcp, "graphersal://examples").contains("g.v().count()"));
    let missing = mcp.rpc(
        "resources/read",
        serde_json::json!({"uri": "graphersal://x"}),
    );
    assert_eq!(missing["error"]["code"], -32002, "{missing}");

    // Transport rules.
    let stale = mcp_post(
        port,
        &["Mcp-Session-Id: 0000".to_string()],
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
    );
    assert_eq!(stale.status, 404, "{}", stale.body);
    let modern = mcp_post(
        port,
        &["MCP-Protocol-Version: 2099-01-01".to_string()],
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    );
    assert_eq!(modern.status, 400, "{}", modern.body);
    assert_eq!(modern.json()["error"]["code"], -32600);
    let batch = mcp_post(port, &[], r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#);
    assert_eq!(batch.status, 400, "{}", batch.body);
    assert_eq!(
        mcp_post(port, &[], "{not json").json()["error"]["code"],
        -32700
    );
    let no_session = mcp_post(port, &[], r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
    assert_eq!(no_session.status, 200, "{}", no_session.body);
    assert_eq!(
        request(port, "GET", "/mcp", None, &[MCP_ACCEPT]).status,
        405
    );
    let foreign = request(
        port,
        "POST",
        "/mcp",
        Some(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
        &[JSON, MCP_ACCEPT, "Origin: http://evil.example"],
    );
    assert_eq!(foreign.status, 403, "{}", foreign.body);
    let delete = request(
        port,
        "DELETE",
        "/mcp",
        None,
        &mcp.headers().iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert_eq!(delete.status, 200, "{}", delete.body);
    assert_eq!(
        mcp.send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .status,
        404
    );
}

/// A non-finite float reaches the page, the inspector and an MCP client as GraphSON's typed
/// double `{"@type": "g:Double", "@value": "NaN"}`, never as a JSON error.
#[test]
fn non_finite_floats_over_http_and_mcp() {
    let ui = ui_dir("non-finite");
    let server = start(&[
        "--graph",
        "empty",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--mcp",
    ]);
    let port = server.port;
    let nan = serde_json::json!({"@type": "g:Double", "@value": "NaN"});
    let inf = serde_json::json!({"@type": "g:Double", "@value": "Infinity"});

    let r = execute(
        port,
        r#"g.add_v("x").property(T.id, "a").property("w", 0.0 / 0.0).values("w").to_list()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["execution"]["results"], serde_json::json!([nan]), "{r}");
    assert_eq!(
        r["display"]["table"]["rows"],
        serde_json::json!([[nan]]),
        "{r}"
    );
    let element = get(port, "/api/ui/element?kind=vertex&id=a").json();
    assert_eq!(element["properties"]["w"], nan, "{element}");

    let mut mcp = McpClient::connect(port, &[]);
    let (is_error, text) = mcp.call(
        "query",
        serde_json::json!({"script": "g.inject(1.0 / 0.0, 0.0 / 0.0).to_list()"}),
    );
    assert!(!is_error, "{text}");
    let json = text
        .split_once('\n')
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    let shown: Value = serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(shown, serde_json::json!([inf, nan]), "{text}");
}

#[test]
fn mcp_read_only_token_and_off() {
    let ui = ui_dir("mcp-ro");
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-read-only",
        "--mcp-token",
        "s3cret",
    ]);
    let port = server.port;
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let refused = mcp_post(port, &[], ping);
    assert_eq!(refused.status, 401, "{}", refused.body);
    assert!(
        refused.headers.contains("WWW-Authenticate"),
        "{}",
        refused.headers
    );
    let wrong = mcp_post(port, &["Authorization: Bearer nope".to_string()], ping);
    assert_eq!(wrong.status, 401);
    let mut mcp = McpClient::connect(port, &["Authorization: Bearer s3cret"]);
    assert_eq!(get(port, "/api/info").json()["mcp"]["read_only"], true);

    let names = mcp.tool_names();
    assert!(names.iter().any(|n| n == "query"), "{names:?}");
    assert!(names.iter().any(|n| n == "validate_schema"), "{names:?}");
    assert!(names.iter().any(|n| n == "list_compressions"), "{names:?}");
    for writing in [
        "set_schema",
        "patch_schema",
        "define_compression",
        "drop_compression",
        "recompress",
    ] {
        assert!(!names.iter().any(|n| n == writing), "{names:?}");
        let refused = mcp.rpc(
            "tools/call",
            serde_json::json!({"name": writing, "arguments": {"schema": {}, "patch": {}}}),
        );
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("read-only"),
            "{refused}"
        );
    }
    let (error, text) = mcp.call("query", serde_json::json!({"script": "g.v().count()"}));
    assert!(!error && text.contains('6'), "{text}");
    for script in [
        r#"g.add_v("person").property("name", "eve")"#,
        r#"g.v().drop()"#,
        r#"g.v().property("x", 1)"#,
        r#"g.set_schema(g.infer_schema())"#,
        r#"g.define_compression(#{name: "n", label: "person", path: "name"})"#,
        r#"g.define_query(#{name: "n", body: "fn n() { 1 }"})"#,
    ] {
        let (error, text) = mcp.call("query", serde_json::json!({"script": script}));
        assert!(error, "{script}: {text}");
        assert!(text.to_lowercase().contains("denied"), "{script}: {text}");
    }
    assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 6);
    assert_eq!(changes(port)["version"], 0);
    // The browser is not read-only.
    assert_eq!(execute(port, r#"g.add_v("ok").next()"#)["mutated"], true);
    drop(server);

    // Without --mcp the endpoint does not exist.
    let server = start(&["--graph", "modern", "--ui-dir", &ui_arg]);
    let off = mcp_post(server.port, &[], ping);
    assert_eq!(off.status, 404, "{}", off.body);
    assert_eq!(get(server.port, "/api/info").json()["mcp"], Value::Null);
}

/// A saved query's spec as the playground's editor sends it.
const OLDER_THAN: &str = r#"{"name": "older_than", "folder": "people", "description": "People older than an age", "params": [{"name": "age", "schema": {"type": "integer", "minimum": 0, "description": "years"}, "default": 30}], "body": "fn older_than(age) { g.v().has_label(\"person\").has(\"age\", P.gt(age)).values(\"name\") }"}"#;

#[test]
fn saved_queries_over_http() {
    let ui = ui_dir("queries");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    assert_eq!(get(port, "/api/v1/queries").json(), serde_json::json!([]));
    let defined = post(port, "/api/v1/queries/define", OLDER_THAN).json();
    assert!(defined["query"].is_object(), "{defined}");
    assert_eq!(defined["query"]["params"][0]["default"], 30);
    // A catalog change is a commit: the change feed records it.
    assert_eq!(changes(port)["commit_seq"], 1);
    let refused = post(
        port,
        "/api/v1/queries/define",
        r#"{"name": "x y", "body": "fn x() {}"}"#,
    );
    assert_eq!(refused.status, 400);
    assert_eq!(refused.json()["details"]["errors"][0]["field"], "name");

    assert_eq!(
        get(port, "/api/v1/queries?folder=people").json()[0]["name"],
        "older_than"
    );
    assert_eq!(
        get(port, "/api/v1/queries?folder=other").json(),
        serde_json::json!([])
    );
    assert_eq!(
        get(port, "/api/v1/queries/get?name=older_than").json()["status"],
        "ok"
    );
    assert_eq!(
        get(port, "/api/v1/queries/get?name=none").json(),
        Value::Null
    );
    let text = post(
        port,
        "/api/ui/queries/call-text",
        r#"{"name": "older_than", "args": {"age": 29}}"#,
    )
    .json();
    assert_eq!(text["text"], "g.query(\"older_than\", #{age: 29})");
    let run = execute(port, text["text"].as_str().unwrap());
    assert_eq!(
        run["execution"]["results"],
        serde_json::json!(["josh", "peter"])
    );
    let moved = post(
        port,
        "/api/v1/queries/move",
        r#"{"name": "older_than", "folder": "a/b"}"#,
    )
    .json();
    assert_eq!(moved["folder"], "a/b");
    assert_eq!(
        get(port, "/api/v1/queries?folder=a%2Fb").json()[0]["name"],
        "older_than"
    );
    let file = get(port, "/api/v1/catalog/export").body;
    assert!(file.contains("\"definitions\""), "{file}");
    assert_eq!(
        post(port, "/api/v1/queries/drop", r#"{"name": "older_than"}"#).json()["dropped"],
        true
    );
    assert_eq!(get(port, "/api/v1/graph").json()["saved_queries"], 0);
    let loaded = post(port, "/api/v1/catalog/load?replace=true", &file).json();
    assert_eq!(loaded["loaded"], 1, "{loaded}");
    assert_eq!(loaded["graph"]["saved_queries"], 1);
    let bad = post(port, "/api/v1/catalog/load", r#"{"definitions": 1}"#);
    assert_eq!(bad.status, 422, "{}", bad.body);
    assert_eq!(post(port, "/api/v1/queries/drop", "{}").status, 400);
}

#[test]
fn compression_rules_over_http() {
    let ui = ui_dir("compression");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    assert_eq!(
        get(port, "/api/v1/compression").json(),
        serde_json::json!([])
    );
    let defined = post(
        port,
        "/api/v1/compression/define",
        r#"{"name": "names", "label": "person", "path": "name", "min_bytes": 1}"#,
    )
    .json();
    assert!(defined["rule"].is_object(), "{defined}");
    assert_eq!(defined["rule"]["path"], "$.name");
    // A rule change is a commit: the change feed records it.
    assert_eq!(changes(port)["commit_seq"], 1);
    let refused = post(
        port,
        "/api/v1/compression/define",
        r#"{"name": "x", "label": "person", "path": "a[0]"}"#,
    );
    assert_eq!(refused.status, 400);
    assert_eq!(refused.json()["details"]["errors"][0]["field"], "path");
    let listed = get(port, "/api/v1/compression").json();
    assert_eq!(listed[0]["name"], "names");
    assert!(listed[0]["stats"]["compressed_values"].is_u64());
    let recompressed = post(
        port,
        "/api/v1/compression/recompress",
        r#"{"name": "names"}"#,
    );
    assert_eq!(recompressed.status, 200, "{}", recompressed.body);
    // Reads stay plain.
    let run = execute(
        port,
        r#"g.v().has_label("person").values("name").to_list()"#,
    );
    assert_eq!(
        run["execution"]["results"],
        serde_json::json!(["marko", "vadas", "josh", "peter"])
    );
    assert_eq!(get(port, "/api/v1/graph").json()["compression_rules"], 1);
    let missing = post(
        port,
        "/api/v1/compression/recompress",
        r#"{"name": "nope"}"#,
    );
    assert_eq!(missing.status, 422, "{}", missing.body);
    // The catalog file carries the rule; loading it brings it back.
    let file = get(port, "/api/v1/catalog/export").body;
    assert!(file.contains("\"compression\""), "{file}");
    assert_eq!(
        post(port, "/api/v1/compression/drop", r#"{"name": "names"}"#).json()["dropped"],
        true
    );
    assert_eq!(get(port, "/api/v1/graph").json()["compression_rules"], 0);
    let loaded = post(port, "/api/v1/catalog/load?replace=true", &file).json();
    assert_eq!(loaded["graph"]["compression_rules"], 1, "{loaded}");
    assert_eq!(get(port, "/api/v1/compression/define").status, 405);
}

#[test]
fn property_indexes_over_http() {
    let ui = ui_dir("indexes");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    assert_eq!(get(port, "/api/v1/indexes").json(), serde_json::json!([]));
    let created = post(
        port,
        "/api/v1/indexes/create",
        r#"{"label": "person", "key": "age"}"#,
    )
    .json();
    assert!(created["index"].is_object(), "{created}");
    assert_eq!(created["index"]["name"], "person_age");
    assert_eq!(created["index"]["stats"]["entries"], 4);
    // Creating an index is a commit: the change feed records it.
    assert_eq!(changes(port)["commit_seq"], 1);
    let refused = post(
        port,
        "/api/v1/indexes/create",
        r#"{"label": "person", "key": "age", "name": "ages"}"#,
    );
    assert_eq!(refused.status, 400);
    assert_eq!(refused.json()["details"]["errors"][0]["field"], "key");
    let listed = get(port, "/api/v1/indexes").json();
    assert_eq!(listed[0]["served"], true, "{listed}");
    assert_eq!(get(port, "/api/v1/graph").json()["property_indexes"], 1);
    let memory = &get(port, "/api/v1/statistics").json()["memory"];
    assert!(
        memory["property_index_bytes"].as_u64().unwrap() > 0,
        "{memory}"
    );
    let run = execute(
        port,
        r#"g.v().has_label("person").has("age", P.gt(30)).values("name").order().to_list()"#,
    );
    assert_eq!(
        run["execution"]["results"],
        serde_json::json!(["josh", "peter"])
    );
    // The catalog file carries the index; loading it brings it back.
    let file = get(port, "/api/v1/catalog/export").body;
    assert!(file.contains("\"property_index\""), "{file}");
    assert_eq!(
        post(port, "/api/v1/indexes/drop", r#"{"name": "person_age"}"#).json()["dropped"],
        true
    );
    assert_eq!(changes(port)["commit_seq"], 2);
    assert_eq!(get(port, "/api/v1/graph").json()["property_indexes"], 0);
    let loaded = post(port, "/api/v1/catalog/load?replace=true", &file).json();
    assert_eq!(loaded["graph"]["property_indexes"], 1, "{loaded}");
    assert_eq!(get(port, "/api/v1/indexes/create").status, 405);
}

#[test]
fn mcp_property_index_tools_and_read_only() {
    let ui = ui_dir("mcp-indexes");
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", "modern", "--ui-dir", &ui_arg, "--mcp"]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let names = mcp.tool_names();
    for name in ["list_indexes", "create_index", "drop_index"] {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }
    let (error, text) = mcp.call("list_indexes", serde_json::json!({}));
    assert!(!error && text.contains("no property indexes"), "{text}");
    let (error, text) = mcp.call(
        "create_index",
        serde_json::json!({"label": "person", "key": "age"}),
    );
    assert!(!error && text.contains("person_age"), "{text}");
    assert_eq!(changes(port)["commit_seq"], 1);
    let (error, text) = mcp.call("create_index", serde_json::json!({"label": "person"}));
    assert!(error && text.contains("\"key\""), "{text}");
    let (error, text) = mcp.call("list_indexes", serde_json::json!({}));
    assert!(!error && text.contains("\"entries\":4"), "{text}");
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.v().has_label("person").has("age", 29).values("name").profile()"#}),
    );
    assert!(
        !error && text.contains("[index: vertex") && text.contains("property_index"),
        "{text}"
    );
    let (error, text) = mcp.call("drop_index", serde_json::json!({"name": "person_age"}));
    assert!(!error && text.contains("dropped"), "{text}");
    let (error, text) = mcp.call("drop_index", serde_json::json!({"name": "person_age"}));
    assert!(!error && text.contains("no index"), "{text}");
    drop(server);

    // Read-only: list only; the writing tools are not offered and the query tool's authorizer
    // denies the DSL's index writes.
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-read-only",
    ]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let names = mcp.tool_names();
    assert!(names.iter().any(|n| n == "list_indexes"), "{names:?}");
    for writing in ["create_index", "drop_index"] {
        assert!(!names.iter().any(|n| n == writing), "{names:?}");
        let refused = mcp.rpc(
            "tools/call",
            serde_json::json!({"name": writing, "arguments": {"label": "person", "key": "age", "name": "x"}}),
        );
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
    }
    for script in [
        r#"g.create_index(#{label: "person", key: "age"})"#,
        r#"g.drop_index("person_age")"#,
    ] {
        let (error, text) = mcp.call("query", serde_json::json!({"script": script}));
        assert!(error, "{script}: {text}");
        assert!(text.to_lowercase().contains("denied"), "{script}: {text}");
    }
    let (error, text) = mcp.call("query", serde_json::json!({"script": "g.indexes()"}));
    assert!(!error, "{text}");
    assert_eq!(changes(port)["version"], 0);
}

#[test]
fn property_index_types_over_http_and_mcp() {
    let ui = ui_dir("index-types");
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", "modern", "--ui-dir", &ui_arg, "--mcp"]);
    let port = server.port;
    // HTTP: the type is listed, an unknown one is an error of the field `type`.
    let created = post(
        port,
        "/api/v1/indexes/create",
        r#"{"label": "person", "key": "age", "type": "memory-ordered"}"#,
    )
    .json();
    assert!(created["index"].is_object(), "{created}");
    assert_eq!(created["index"]["type"], "memory-ordered", "{created}");
    let listed = get(port, "/api/v1/indexes").json();
    assert_eq!(listed[0]["type"], "memory-ordered", "{listed}");
    assert_eq!(listed[0]["reason"], Value::Null, "{listed}");
    let refused = post(
        port,
        "/api/v1/indexes/create",
        r#"{"label": "person", "key": "name", "type": "hash"}"#,
    )
    .json();
    assert_eq!(refused["code"], 1040, "{refused}");
    assert_eq!(
        refused["details"]["errors"][0]["field"], "type",
        "{refused}"
    );
    // A key the schema declares as a vector: an error of the field `key`.
    let set = execute(
        port,
        r#"g.set_schema(#{mode: "open", vertices: #{doc: #{schema: #{type: "object",
             properties: #{emb: #{type: "array", format: "vector", element: "f32"}}}}}})"#,
    );
    assert_eq!(set["ok"], true, "{set}");
    let refused = post(
        port,
        "/api/v1/indexes/create",
        r#"{"label": "doc", "key": "emb"}"#,
    )
    .json();
    assert_eq!(refused["details"]["errors"][0]["field"], "key", "{refused}");
    assert!(
        refused["details"]["errors"][0]["help"]
            .as_str()
            .unwrap()
            .contains("nearest()"),
        "{refused}"
    );

    // MCP: initialize -> tools/list (the type enum) -> tools/call.
    let mut mcp = McpClient::connect(port, &[]);
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let create = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "create_index")
        .unwrap()
        .clone();
    assert_eq!(
        create["inputSchema"]["properties"]["type"]["enum"],
        serde_json::json!(["memory-ordered"]),
        "{create}"
    );
    let (error, text) = mcp.call(
        "create_index",
        serde_json::json!({"label": "software", "key": "lang", "type": "memory-ordered"}),
    );
    assert!(
        !error && text.contains("\"type\":\"memory-ordered\""),
        "{text}"
    );
    let (error, text) = mcp.call(
        "create_index",
        serde_json::json!({"label": "software", "key": "name", "type": "hash"}),
    );
    assert!(error && text.contains("\"type\""), "{text}");
    let (error, text) = mcp.call(
        "create_index",
        serde_json::json!({"label": "doc", "key": "emb"}),
    );
    assert!(error && text.contains("vector<f32>"), "{text}");
    let (error, text) = mcp.call("list_indexes", serde_json::json!({}));
    assert!(
        !error && text.matches("\"type\":\"memory-ordered\"").count() == 2,
        "{text}"
    );
}

#[test]
fn mcp_saved_query_tools_and_resource() {
    let ui = ui_dir("mcp-queries");
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", "modern", "--ui-dir", &ui_arg, "--mcp"]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let names = mcp.tool_names();
    for name in ["list_saved_queries", "run_saved_query"] {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }
    // The instructions and the query tool point to the saved queries.
    let init = mcp_post(
        port,
        &[],
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}"#,
    )
    .json();
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("list_saved_queries")
    );
    let (error, text) = mcp.call("list_saved_queries", serde_json::json!({}));
    assert!(!error && text.contains("no saved queries"), "{text}");

    assert!(post(port, "/api/v1/queries/define", OLDER_THAN).json()["query"].is_object());
    let (error, text) = mcp.call("list_saved_queries", serde_json::json!({"search": "OLDER"}));
    assert!(!error, "{text}");
    assert!(
        text.contains("\"older_than\"") && text.contains("years"),
        "{text}"
    );
    let (_, text) = mcp.call(
        "list_saved_queries",
        serde_json::json!({"folder": "nothing"}),
    );
    assert!(text.contains("No saved query matches"), "{text}");
    let (error, text) = mcp.call(
        "run_saved_query",
        serde_json::json!({"name": "older_than", "params": {"age": 29}}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("josh") && text.contains("peter"), "{text}");
    assert!(
        text.starts_with("call: g.query(\"older_than\", #{age: 29})"),
        "{text}"
    );
    // Defaults fill omitted parameters; a wrong argument is an error with its Help line.
    let (error, text) = mcp.call("run_saved_query", serde_json::json!({"name": "older_than"}));
    assert!(!error && text.contains("josh"), "{text}");
    let (error, text) = mcp.call(
        "run_saved_query",
        serde_json::json!({"name": "older_than", "params": {"age": "x"}}),
    );
    assert!(error && text.contains("Help:"), "{text}");
    let (error, text) = mcp.call("run_saved_query", serde_json::json!({"name": "nope"}));
    assert!(error && text.contains("nope"), "{text}");
    let resource = mcp.rpc(
        "resources/read",
        serde_json::json!({"uri": "graphersal://saved-queries"}),
    );
    assert!(
        resource["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("older_than"),
        "{resource}"
    );
    let listed = mcp.rpc("resources/list", serde_json::json!({}));
    assert!(listed.to_string().contains("graphersal://saved-queries"));
    // Without --mcp-query-tools a saved query is no tool of its own.
    assert!(!mcp.tool_names().iter().any(|n| n == "older_than"));
    drop(server);

    // Read-only: both tools stay, a saved query runs.
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-read-only",
        "--mcp-query-tools",
    ]);
    let port = server.port;
    assert!(post(port, "/api/v1/queries/define", OLDER_THAN).json()["query"].is_object());
    // A query named like a built-in tool is reached through run_saved_query only.
    let statistics = r#"{"name": "statistics", "body": "fn statistics() { g.v().count() }"}"#;
    assert!(post(port, "/api/v1/queries/define", statistics).json()["query"].is_object());
    let mut mcp = McpClient::connect(port, &[]);
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let listed = tools["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = listed.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"run_saved_query"), "{names:?}");
    assert!(names.contains(&"older_than"), "{names:?}");
    assert_eq!(names.iter().filter(|n| **n == "statistics").count(), 1);
    let own = listed.iter().find(|t| t["name"] == "older_than").unwrap();
    assert_eq!(own["inputSchema"]["properties"]["age"]["default"], 30);
    assert_eq!(own["inputSchema"]["properties"]["age"]["minimum"], 0);
    assert_eq!(own["annotations"]["readOnlyHint"], true);
    // The query's own description, no folder tail.
    assert_eq!(own["description"], "People older than an age.", "{own}");
    let (error, text) = mcp.call("older_than", serde_json::json!({"age": 33}));
    assert!(
        !error && text.contains("peter") && !text.contains("josh"),
        "{text}"
    );
    let (error, text) = mcp.call("run_saved_query", serde_json::json!({"name": "statistics"}));
    assert!(!error && text.contains('6'), "{text}");
    // tools/list follows the catalog.
    post(port, "/api/v1/queries/drop", r#"{"name": "older_than"}"#);
    assert!(!mcp.tool_names().iter().any(|n| n == "older_than"));
    let gone = mcp.rpc(
        "tools/call",
        serde_json::json!({"name": "older_than", "arguments": {}}),
    );
    assert_eq!(gone["error"]["code"], -32602, "{gone}");
}

/// A saved query that writes over HTTP and MCP: its preview, `writes` and `effects` in the
/// listing, tool annotations from its effects, and the read-only mode that neither lists nor
/// runs it.
#[test]
fn saved_queries_that_write_over_http_and_mcp() {
    let ui = ui_dir("mcp-writing-queries");
    let ui_arg = ui.to_str().unwrap().to_string();
    let define = r#"{"name": "add_ghost", "body": "fn add_ghost() { g.add_v(\"ghost\").property(\"n\", 1).next() }"}"#;
    let ghosts = |port: u16| {
        execute(port, "g.v().has_label(\"ghost\").count().next()")["execution"]["results"][0]
            .clone()
    };
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-query-tools",
    ]);
    let port = server.port;
    assert!(post(port, "/api/v1/queries/define", define).json()["query"].is_object());
    let preview = post(port, "/api/ui/queries/preview", r#"{"name": "add_ghost"}"#).json();
    assert_eq!(preview["changes"]["vertices_added"], 1, "{preview}");
    assert_eq!(ghosts(port), 0);
    let mut mcp = McpClient::connect(port, &[]);
    let init = mcp_post(
        port,
        &[],
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}"#,
    )
    .json();
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("Saved queries marked `writes: true` change data"),
        "{init}"
    );
    let (error, text) = mcp.call("list_saved_queries", serde_json::json!({}));
    assert!(!error, "{text}");
    assert!(text.contains("\"writes\":true"), "{text}");
    assert!(text.contains(r#"Create Data(vertex \"ghost\")"#), "{text}");
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let own = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "add_ghost")
        .unwrap()
        .clone();
    assert_eq!(own["annotations"]["readOnlyHint"], false, "{own}");
    assert_eq!(own["annotations"]["destructiveHint"], true, "{own}");
    assert!(
        own["description"]
            .as_str()
            .unwrap()
            .contains("CHANGES DATA"),
        "{own}"
    );
    let (error, text) = mcp.call("run_saved_query", serde_json::json!({"name": "add_ghost"}));
    assert!(!error, "{text}");
    assert_eq!(ghosts(port), 1);
    drop(server);

    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-read-only",
        "--mcp-query-tools",
    ]);
    let port = server.port;
    assert!(post(port, "/api/v1/queries/define", define).json()["query"].is_object());
    let mut mcp = McpClient::connect(port, &[]);
    let (_, text) = mcp.call("list_saved_queries", serde_json::json!({}));
    assert!(text.contains("no saved queries"), "{text}");
    assert!(!mcp.tool_names().iter().any(|n| n == "add_ghost"));
    let resource = mcp.rpc(
        "resources/read",
        serde_json::json!({"uri": "graphersal://saved-queries"}),
    );
    assert!(!resource.to_string().contains("add_ghost"), "{resource}");
    let (error, text) = mcp.call("run_saved_query", serde_json::json!({"name": "add_ghost"}));
    assert!(error, "{text}");
    assert!(
        text.contains("changes data, and this server is read-only for MCP"),
        "{text}"
    );
    assert_eq!(ghosts(port), 0);
}

/// Saved queries written in GQL: defined over HTTP (the playground's editor) and with a script
/// through the MCP `query` tool, listed with their language and dialect, run with
/// `run_saved_query` (and as a tool of their own); read-only mode hides the one that writes.
#[test]
fn saved_queries_written_in_gql_over_http_and_mcp() {
    let ui = ui_dir("mcp-gql-queries");
    let ui_arg = ui.to_str().unwrap().to_string();
    let older = r#"{"name": "older", "language": "gql", "description": "People older than an age", "params": [{"name": "min", "schema": {"type": "integer"}, "default": 30}], "body": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name"}"#;
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-query-tools",
    ]);
    let port = server.port;
    let defined = post(port, "/api/v1/queries/define", older).json();
    assert!(defined["query"].is_object(), "{defined}");
    assert_eq!(defined["query"]["language"], "gql");
    assert_eq!(defined["query"]["dialect"], "graphersal-gql/1");
    let mut mcp = McpClient::connect(port, &[]);
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let listed = tools["result"]["tools"].as_array().unwrap();
    for name in ["list_saved_queries", "run_saved_query"] {
        let tool = listed.iter().find(|t| t["name"] == name).unwrap();
        assert!(
            tool["description"].as_str().unwrap().contains("gql"),
            "{tool}"
        );
    }
    // A writing GQL query defined by a script through the query tool.
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": "g.define_query(#{name: \"add_person\", language: \"gql\", params: #{name: \"string\"}, body: \"INSERT (:person {name: $name})\"})"}),
    );
    assert!(!error, "{text}");
    let (error, text) = mcp.call("list_saved_queries", serde_json::json!({}));
    assert!(!error, "{text}");
    assert!(text.contains("\"language\":\"gql\""), "{text}");
    assert!(text.contains("\"dialect\":\"graphersal-gql/1\""), "{text}");
    assert!(text.contains("\"dialect\":\"graphersal-gql/2\""), "{text}");
    assert!(text.contains(r#"Create Data(vertex \"person\")"#), "{text}");
    let (error, text) = mcp.call(
        "run_saved_query",
        serde_json::json!({"name": "older", "params": {"min": 29}}),
    );
    assert!(!error, "{text}");
    assert!(
        text.contains("\"name\":\"josh\"") && text.contains("\"name\":\"peter\""),
        "{text}"
    );
    let (error, text) = mcp.call("older", serde_json::json!({"min": 33}));
    assert!(
        !error && text.contains("peter") && !text.contains("josh"),
        "{text}"
    );
    let (error, text) = mcp.call(
        "run_saved_query",
        serde_json::json!({"name": "add_person", "params": {"name": "ann"}}),
    );
    assert!(!error, "{text}");
    assert_eq!(
        execute(port, "g.v().has(\"name\", \"ann\").count().next()")["execution"]["results"][0],
        1
    );
    let (error, text) = mcp.call(
        "run_saved_query",
        serde_json::json!({"name": "older", "params": {"min": "x"}}),
    );
    assert!(error && text.contains("Help:"), "{text}");
    drop(server);

    // Read-only: the reading GQL query runs, the writing one is neither listed nor run.
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-read-only",
    ]);
    let port = server.port;
    assert!(post(port, "/api/v1/queries/define", older).json()["query"].is_object());
    let add = r#"{"name": "add_person", "language": "gql", "params": [{"name": "name", "schema": {"type": "string"}}], "body": "INSERT (:person {name: $name})"}"#;
    assert!(post(port, "/api/v1/queries/define", add).json()["query"].is_object());
    let mut mcp = McpClient::connect(port, &[]);
    let (_, text) = mcp.call("list_saved_queries", serde_json::json!({}));
    assert!(
        text.contains("\"older\"") && !text.contains("add_person"),
        "{text}"
    );
    let (error, text) = mcp.call("run_saved_query", serde_json::json!({"name": "older"}));
    assert!(!error && text.contains("josh"), "{text}");
    let (error, text) = mcp.call(
        "run_saved_query",
        serde_json::json!({"name": "add_person", "params": {"name": "ann"}}),
    );
    assert!(
        error && text.contains("changes data, and this server is read-only for MCP"),
        "{text}"
    );
}

/// The memory report of a graph with many labels is bounded on every path: the playground's
/// `POST /api/v1/memory/report` keeps 500 rows per list by default, MCP 50 (`limit` changes both),
/// and both count the rows left out with their bytes.
#[test]
fn the_memory_report_of_many_labels_is_bounded_over_http_and_mcp() {
    let ui = ui_dir("memory-report-limit");
    let server = start(&[
        "--graph",
        "empty",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--mcp",
    ]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"for i in 0..1200 { g.add_v("L" + i).property("name", "n" + i).to_list(); } g.v().count()"#}),
    );
    assert!(!error, "{text}");

    let answer = post(port, "/api/v1/memory/report", "{}").json();
    assert!(answer["report"].is_object(), "{answer}");
    let report = &answer["report"];
    assert_eq!(report["properties"].as_array().unwrap().len(), 500);
    assert_eq!(report["labels"].as_array().unwrap().len(), 500);
    assert_eq!(report["rows_omitted"], 700);
    assert_eq!(report["labels_omitted"], 700);
    assert_eq!(report["labels_omitted_elements"], 700);
    assert!(
        report["rows_omitted_bytes"].as_u64().unwrap() > 0,
        "{report}"
    );
    assert!(
        report["labels_omitted_bytes"].as_u64().unwrap() > 0,
        "{report}"
    );
    assert_eq!(
        report["property_bytes"],
        report["structure"]["totals"]["property_bytes"]
    );

    let mcp_report = |mcp: &mut McpClient, arguments: Value| -> Value {
        let (error, text) = mcp.call("memory_report", arguments);
        assert!(!error, "{text}");
        let json = text.split_once('\n').map(|(_, json)| json).unwrap_or("");
        serde_json::from_str(json).unwrap_or_else(|err| panic!("{err}: {text}"))
    };
    let report = mcp_report(&mut mcp, serde_json::json!({}));
    assert_eq!(report["properties"].as_array().unwrap().len(), 50);
    assert_eq!(report["labels"].as_array().unwrap().len(), 50);
    assert_eq!(report["rows_omitted"], 1150);
    assert_eq!(report["labels_omitted"], 1150);
    let report = mcp_report(&mut mcp, serde_json::json!({"limit": 10, "max_labels": 20}));
    assert_eq!(report["properties"].as_array().unwrap().len(), 10);
    assert_eq!(report["labels"].as_array().unwrap().len(), 20);
    assert_eq!(report["labels_omitted"], 1180);
}

/// MCP works with the graph only, also on a Store: exactly the graph tools, the persistence
/// tools are unknown; a read-only view the browser opens is server-wide: `graph_info` and a
/// refused write say so, the change feed carries it.
#[test]
fn mcp_on_a_store_offers_the_graph_tools_only() {
    let ui = ui_dir("mcp-store");
    let base = ui.parent().unwrap().to_path_buf();
    let data = base.join("data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
    ]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    assert_eq!(
        mcp.tool_names(),
        [
            "query",
            "gql",
            "list_saved_queries",
            "run_saved_query",
            "list_compressions",
            "estimate_compression",
            "define_compression",
            "drop_compression",
            "recompress",
            "list_indexes",
            "create_index",
            "drop_index",
            "get_schema",
            "infer_schema",
            "validate_schema",
            "validate_schema_patch",
            "diff_schema",
            "set_schema",
            "patch_schema",
            "statistics",
            "workload_statistics",
            "journal",
            "advise",
            "apply_recommendations",
            "list_jobs",
            "memory_report",
            "graph_info",
        ]
    );
    for name in [
        "store_info",
        "checkpoint",
        "mark",
        "open_view",
        "close_view",
        "rollback",
        "attic_list",
        "attic_restore",
        "backup",
        "compact",
    ] {
        let unknown = mcp.rpc(
            "tools/call",
            serde_json::json!({"name": name, "arguments": {}}),
        );
        assert_eq!(unknown["error"]["code"], -32602, "{name}: {unknown}");
        assert_eq!(
            unknown["error"]["message"],
            format!("unknown tool {name:?}"),
            "{unknown}"
        );
    }
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.add_v("person").property("name", "ann")"#}),
    );
    assert!(!error, "{text}"); // commit 1
    let (error, text) = mcp.call("graph_info", serde_json::json!({}));
    assert!(!error && text.contains("\"view\":null"), "{text}");
    assert!(!text.contains("\"note\""), "{text}");

    // The browser opens a read-only view: the whole server serves it, MCP too.
    let opened = request(
        port,
        "POST",
        "/api/v1/store/view",
        Some(r#"{"target": {"commit": 0}}"#),
        &[JSON, "X-Graphersal-Client: tab-1"],
    );
    assert_eq!(opened.status, 200, "{}", opened.body);
    let feed = changes(port);
    assert_eq!(feed["view"]["commit_seq"], 0, "{feed}");
    assert_eq!(
        feed["recent"].as_array().unwrap().last().unwrap()["by"],
        "tab-1"
    );
    let (error, text) = mcp.call("graph_info", serde_json::json!({}));
    assert!(!error, "{text}");
    assert!(
        text.contains("the served state is a read-only view at commit 0"),
        "{text}"
    );
    let (error, text) = mcp.call("query", serde_json::json!({"script": "g.v().count()"}));
    assert!(!error && text.contains('0'), "{text}");
    let (error, text) = mcp.call("query", serde_json::json!({"script": r#"g.add_v("x")"#}));
    assert!(error, "{text}");
    assert!(
        text.contains("note: the served state is a read-only view at commit 0"),
        "{text}"
    );
    let (error, text) = mcp.call(
        "set_schema",
        serde_json::json!({"schema": {"vertices": {"x": {"schema": {"type": "object"}}}}, "mode": "open"}),
    );
    assert!(
        error && text.contains("read-only view at commit 0"),
        "{text}"
    );

    // Back to live (browser): no note, writes work again.
    assert_eq!(post(port, "/api/v1/store/live", "{}").status, 200);
    let (error, text) = mcp.call("graph_info", serde_json::json!({}));
    assert!(!error && !text.contains("\"note\""), "{text}");
    let (error, text) = mcp.call("query", serde_json::json!({"script": r#"g.add_v("x")"#}));
    assert!(!error, "{text}");
    drop(server);
    let _ = std::fs::remove_dir_all(&base);
}

// ------------------------------------------------------- robustness of the request bodies (T3)

/// SplitMix64, seeded: the fuzz cases are reproducible.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn fuzz_budget(default: usize) -> usize {
    std::env::var("ROBUSTNESS_INPUT_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// One raw request: the head as given (no defaults), then `body`; the write half is closed
/// after the body, so a server waiting for more body bytes sees the end. `None`: no answer
/// within the deadline (a hang).
fn raw_request(port: u16, head: &str, body: &[u8]) -> Option<Answer> {
    let mut stream = connect(port).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .ok()?;
    // The server may answer (413) and close before it reads a large body: a failed write is
    // fine, the answer is what counts.
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut raw = Vec::new();
    if let Err(err) = stream.read_to_end(&mut raw)
        && matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
    {
        return None;
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let headers = String::from_utf8_lossy(&raw[..split]).to_string();
    let rest = raw.get(split + 4..).unwrap_or_default();
    let body = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(rest)
    } else {
        rest.to_vec()
    };
    let status = headers
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Some(Answer {
        status,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

/// A hostile JSON value: wrong types, extreme numbers, long strings, deep nesting (below and
/// at serde_json's parse limit of 128).
fn hostile_value(rng: &mut Rng) -> Value {
    use serde_json::json;
    let depth = *rng.pick(&[2usize, 60, 120]);
    match rng.below(16) {
        0 => Value::Null,
        1 => json!(true),
        2 => json!(-1),
        3 => json!(u64::MAX),
        4 => json!(i64::MIN),
        5 => json!(1.0e308),
        6 => json!(""),
        7 => json!("x".repeat(100_000)),
        8 => json!([]),
        9 => json!({}),
        10 => {
            let mut v = json!(1);
            for _ in 0..depth {
                v = json!([v]);
            }
            v
        }
        11 => {
            let mut v = json!("leaf");
            for _ in 0..depth {
                v = json!({ "k": v });
            }
            v
        }
        12 => json!("\u{0}\u{feff}\u{10ffff}"),
        13 => json!({"commit": u64::MAX, "mark": "", "time": "9999-99-99T99:99:99Z"}),
        14 => json!(["g.v()", 1, null]),
        _ => json!("g.v().count()"),
    }
}

/// Replaces, removes or adds a key of an object (recursively at random) with hostile values.
fn mutate_value(rng: &mut Rng, value: &mut Value) {
    match value {
        Value::Object(map) if !map.is_empty() && rng.below(4) != 0 => {
            let keys: Vec<String> = map.keys().cloned().collect();
            let key = rng.pick(&keys).clone();
            match rng.below(4) {
                0 => {
                    map.remove(&key);
                }
                1 => {
                    if let Some(inner) = map.get_mut(&key) {
                        mutate_value(rng, inner);
                    }
                }
                _ => {
                    map.insert(key, hostile_value(rng));
                }
            }
        }
        Value::Object(map) => {
            let key = rng
                .pick(&[
                    "bogus", "id", "name", "target", "schema", "patch", "options", "",
                ])
                .to_string();
            map.insert(key, hostile_value(rng));
        }
        Value::Array(items) if !items.is_empty() => {
            let at = rng.below(items.len());
            mutate_value(rng, &mut items[at]);
        }
        _ => *value = hostile_value(rng),
    }
}

/// Byte-level damage of a body text: a cut, an invalid UTF-8 byte, a JSON-breaking character,
/// nesting far past the parse limit, an out-of-range number.
fn mutate_text(rng: &mut Rng, text: &[u8]) -> Vec<u8> {
    let mut out = text.to_vec();
    if out.is_empty() {
        out.push(b'{');
    }
    let at = rng.below(out.len());
    match rng.below(6) {
        0 => out.truncate(at),
        1 => out[at] = *rng.pick(&[0xFF, 0x80, 0xC3, 0x00]),
        2 => out[at] = *rng.pick(b"{}[]\":,\\"),
        3 => {
            out.splice(at..at, "[".repeat(100_000).into_bytes());
        }
        4 => {
            out.splice(at..at, b"{\"a\":".repeat(300));
        }
        _ => {
            out.splice(at..at, b"1e999999999".iter().copied());
        }
    }
    out
}

/// The POST endpoints of the API with a valid body each (the fork endpoints are left out: a
/// fork writes a directory next to the store).
fn api_bodies() -> Vec<(&'static str, Value)> {
    use serde_json::json;
    let schema = json!({"mode": "open", "vertices": {"person": {"properties": {
        "name": {"type": "string"}}}}});
    vec![
        (
            "/api/ui/execute",
            json!({"script": "g.v().count()", "options": {"profile": true}}),
        ),
        (
            "/api/ui/execute",
            json!({"script": "g.add_v(\"fz\").to_list()", "options": {}}),
        ),
        (
            "/api/ui/execute",
            json!({"script": "1 + 1", "options": {"maxRows": 2, "maxItems": 2}}),
        ),
        ("/api/v1/schema/set", schema.clone()),
        ("/api/v1/schema/validate", schema.clone()),
        ("/api/v1/schema/diff", schema.clone()),
        (
            "/api/v1/schema/patch",
            json!({"vertices": {"person": null}}),
        ),
        (
            "/api/v1/schema/validate-patch",
            json!({"vertices": {"x": {"properties": {}}}}),
        ),
        ("/api/v1/store/checkpoint", json!({"name": "fz"})),
        ("/api/v1/store/mark", json!({"name": "fz"})),
        ("/api/v1/store/view", json!({"target": {"commit": 1}})),
        ("/api/v1/store/live", json!({})),
        (
            "/api/v1/store/rollback",
            json!({"target": {"commit": 1}, "delete": false}),
        ),
        ("/api/v1/store/attic/restore", json!({"id": "nope"})),
        ("/api/v1/store/attic/remove", json!({"id": "nope"})),
        ("/api/v1/store/verify", json!({})),
        ("/api/v1/cancel", json!({})),
        (
            "/api/ui/layout",
            json!({"vertexCount": 3, "edgeSource": [0, 1], "edgeTarget": [1, 2], "budgetMs": 5}),
        ),
        ("/api/ui/layout/step", json!({"job": 1, "budgetMs": 5})),
        ("/api/ui/layout/cancel", json!({"job": 1})),
        ("/api/v1/save", json!({})),
        (
            "/api/v1/queries/define",
            json!({"name": "fz", "params": [{"name": "n", "schema": {"type": "integer"}, "default": 1}],
                   "body": "fn fz(n) { g.v().limit(n) }"}),
        ),
        (
            "/api/v1/queries/move",
            json!({"name": "fz", "folder": "a/b"}),
        ),
        (
            "/api/ui/queries/call-text",
            json!({"name": "fz", "args": {"n": 2, "s": "x\"y"}}),
        ),
        ("/api/v1/queries/drop", json!({"name": "fz"})),
        (
            "/api/v1/catalog/load",
            json!({"definitions": [{"kind": "query", "name": "fz", "source": "fn fz() { 1 }"}]}),
        ),
        (
            "/api/v1/compression/define",
            json!({"name": "fz", "label": "person", "path": "name", "min_bytes": 1}),
        ),
        ("/api/v1/compression/recompress", json!({"name": "fz"})),
        ("/api/v1/compression/drop", json!({"name": "fz"})),
        (
            "/api/v1/indexes/create",
            json!({"label": "person", "key": "name", "name": "fz"}),
        ),
        (
            "/api/v1/indexes/create",
            json!({"label": "", "key": "a\u{0}b", "name": "fz fz", "element": "nope"}),
        ),
        ("/api/v1/indexes/drop", json!({"name": "fz"})),
    ]
}

/// GET paths with hostile query values.
const API_GETS: &[&str] = &[
    "/api/info",
    "/api/v1/changes",
    "/api/v1/graph",
    "/api/ui/schema",
    "/api/v1/schema/stored",
    "/api/v1/schema/infer",
    "/api/ui/graph-view?maxNodes=18446744073709551615&maxEdges=18446744073709551615",
    "/api/ui/graph-view?maxNodes=-1&maxEdges=x",
    "/api/ui/element?kind=vertex&id=%ZZ",
    "/api/ui/element?kind=%00&id=1",
    "/api/ui/element?kind=edge",
    "/api/ui/element?kind=vertex&id=%F0%9F%9A%80",
    "/api/ui/completions",
    "/api/ui/token-values",
    "/api/v1/memory",
    "/api/v1/statistics",
    "/api/v1/export?format=gsnap",
    "/api/v1/export?format=graphml",
    "/api/v1/export?format=%00",
    "/api/v1/store",
    "/api/v1/store/snapshot?commit=18446744073709551615",
    "/api/v1/store/snapshot?commit=-1",
    "/api/v1/store/attic/changes?id=%ZZ&offset=18446744073709551615&limit=18446744073709551615",
    "/api/v1/store/attic/changes?id=nope&offset=x",
    "/api/v1/store/attic/changes?id=%F0%9F%9A%80+%2e%2e",
    "/api/v1/queries?folder=%ZZ",
    "/api/v1/queries?folder=a%2Fb",
    "/api/v1/queries/get?name=%F0%9F%9A%80",
    "/api/v1/catalog/export",
    "/api/v1/indexes",
    "/%FF%FE",
    "/%2",
    "/api/",
    "/api",
];

/// One JSON-RPC body for `/mcp`, valid or not.
fn mcp_body(rng: &mut Rng) -> Vec<u8> {
    use serde_json::json;
    let tools = [
        "query",
        "get_schema",
        "infer_schema",
        "validate_schema",
        "validate_schema_patch",
        "diff_schema",
        "set_schema",
        "patch_schema",
        "statistics",
        "graph_info",
        "store_info",
        "attic_list",
        "checkpoint",
        "mark",
        "open_view",
        "close_view",
        "rollback",
        "attic_restore",
        "nope",
    ];
    let args = [
        json!({"script": "g.v().count()", "max_rows": u64::MAX, "profile": true}),
        json!({"script": "g.add_v(\"m\").to_list()"}),
        json!({"schema": {"mode": "open", "vertices": {}}, "mode": "closed"}),
        json!({"schema": "{\"vertices\": ", "mode": 7}),
        json!({"patch": {"vertices": null}}),
        json!({"patch": "not json"}),
        json!({"name": "m"}),
        json!({"commit": 1}),
        json!({"target": {"mark": "nope"}, "delete": "yes"}),
        json!({"id": "nope"}),
        json!({}),
    ];
    let methods = [
        "initialize",
        "ping",
        "tools/list",
        "tools/call",
        "resources/list",
        "resources/templates/list",
        "resources/read",
        "prompts/list",
        "notifications/initialized",
        "nope/never",
        "",
    ];
    let method = *rng.pick(&methods);
    let params = match method {
        "tools/call" => json!({"name": rng.pick(&tools), "arguments": rng.pick(&args).clone()}),
        "resources/read" => json!({"uri": rng.pick(&[
            "graphersal://dsl-reference",
            "graphersal://examples",
            "graphersal://schema",
            "graphersal://statistics",
            "graphersal://../../etc/passwd",
            "",
        ])}),
        "initialize" => json!({"protocolVersion": "2025-06-18", "clientInfo": {"name": "fz"}}),
        _ => json!({}),
    };
    let ids = [
        json!(1),
        json!(u64::MAX),
        json!(i64::MIN),
        json!(1.5),
        json!("x".repeat(70_000)),
        json!({"a": [1]}),
        json!([1, 2]),
        Value::Null,
    ];
    let mut message = json!({"jsonrpc": "2.0", "id": rng.pick(&ids).clone(),
        "method": method, "params": params});
    match rng.below(6) {
        0 => {}
        1 | 2 => mutate_value(rng, &mut message),
        3 => {
            // A notification or a response without "method".
            if let Some(map) = message.as_object_mut() {
                map.remove(if rng.below(2) == 0 { "id" } else { "method" });
            }
        }
        4 => message = json!([message.clone(), message]),
        _ => return mutate_text(rng, message.to_string().as_bytes()),
    }
    message.to_string().into_bytes()
}

/// The statuses the server may answer; 500 means a request died inside the server.
fn allowed_status(status: u16) -> bool {
    matches!(
        status,
        200 | 202 | 400 | 401 | 403 | 404 | 405 | 406 | 409 | 413 | 415 | 422
    )
}

/// Random API and MCP requests (hostile bodies, headers, query strings, sizes) against one
/// server on a Store directory with `--mcp`: every answer is a clean 2xx/4xx, an error is JSON,
/// nothing hangs, nothing panics (stderr), and the server still serves afterwards.
/// `ROBUSTNESS_INPUT_CASES=<n>` raises the budget.
#[test]
fn hostile_api_and_mcp_requests_get_clean_answers() {
    let ui = ui_dir("fuzz");
    let base = ui.parent().unwrap().to_path_buf();
    let data = base.join("data");
    let _ = std::fs::remove_dir_all(&data);
    let stderr_path = base.join("stderr.txt");
    let stderr = std::fs::File::create(&stderr_path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", data.to_str().unwrap(), "--create-store"])
        .args(["--ui-dir", ui.to_str().unwrap()])
        .args(["--timeout", "3000", "--safe-limits", "--mcp"])
        .args(["--server", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .expect("graphersal starts");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port: u16 = line
        .trim()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no address on stdout: {line:?}"));
    let server = DevServer { child, port };
    let host = format!("Host: 127.0.0.1:{port}");
    // A first commit, so store targets resolve.
    execute(
        port,
        r#"g.add_v("person").property("name", "ann").to_list()"#,
    );

    let bodies = api_bodies();
    let mut rng = Rng(0x7E57_5E2F);
    let mut fatal = Vec::new();
    let mut statuses = std::collections::BTreeMap::<u16, usize>::new();
    for case in 0..fuzz_budget(250) {
        let (method, path, body, mut headers): (&str, String, Vec<u8>, Vec<String>) =
            match rng.below(10) {
                0..=3 => {
                    let (path, base) = rng.pick(&bodies).clone();
                    let mut value = base;
                    for _ in 0..rng.below(3) {
                        mutate_value(&mut rng, &mut value);
                    }
                    let mut text = value.to_string().into_bytes();
                    if rng.below(3) == 0 {
                        text = mutate_text(&mut rng, &text);
                    }
                    ("POST", path.to_string(), text, vec![JSON.to_string()])
                }
                4 => ("GET", rng.pick(API_GETS).to_string(), Vec::new(), vec![]),
                5..=8 => {
                    let mut headers = vec![JSON.to_string(), MCP_ACCEPT.to_string()];
                    if rng.below(5) == 0 {
                        headers.push(
                            rng.pick(&[
                                "Mcp-Session-Id: 0000",
                                "MCP-Protocol-Version: 1999-01-01",
                                "Accept: text/html",
                                "Authorization: Bearer x",
                            ])
                            .to_string(),
                        );
                    }
                    let method = *rng.pick(&["POST", "POST", "POST", "GET", "DELETE", "PUT"]);
                    (method, "/mcp".to_string(), mcp_body(&mut rng), headers)
                }
                _ => {
                    // Oversized or mislabelled bodies.
                    let (path, _) = rng.pick(&bodies).clone();
                    let (body, header) = match rng.below(3) {
                        0 => (vec![b' '; 16 * 1024 * 1024 + 1], JSON),
                        1 => (b"{}".to_vec(), "Content-Type: text/plain"),
                        _ => (
                            br#"{"script": "1"}"#.to_vec(),
                            "Content-Type: application/x",
                        ),
                    };
                    ("POST", path.to_string(), body, vec![header.to_string()])
                }
            };
        // Sometimes a Content-Length that lies (an absurd one is
        // `an_absurd_content_length_does_not_abort_the_server`).
        let length = match rng.below(12) {
            0 => body.len() + 100,
            1 => body.len() / 2,
            2 => 16 * 1024 * 1024 + 1,
            _ => body.len(),
        };
        headers.push(format!("Content-Length: {length}"));
        let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n{host}\r\n");
        for h in &headers {
            head.push_str(h);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        let what = format!(
            "case {case}: {method} {path} {headers:?} {}",
            String::from_utf8_lossy(&body[..body.len().min(200)])
        );
        let Some(answer) = raw_request(port, &head, &body) else {
            fatal.push(format!("{what}: no answer within 60 s"));
            continue;
        };
        *statuses.entry(answer.status).or_default() += 1;
        if answer.status == 0 {
            // A connection closed without an answer (tiny_http does that for a request whose
            // head or length it cannot use): the server must still serve.
            if get(port, "/api/info").status != 200 {
                fatal.push(format!("{what}: the server stopped answering"));
                break;
            }
            continue;
        }
        if !allowed_status(answer.status) {
            fatal.push(format!("{what}: status {} {}", answer.status, answer.body));
            continue;
        }
        let headers = answer.headers.to_ascii_lowercase();
        let is_json = headers.contains("content-type: application/json")
            || headers.contains("content-type: application/problem+json");
        if is_json && serde_json::from_str::<Value>(&answer.body).is_err() {
            fatal.push(format!("{what}: not JSON: {}", answer.body));
        }
        // Every error answer is a problem document (stage A of the API fix).
        if answer.status >= 400
            && path.starts_with("/api/")
            && !headers.contains("content-type: application/problem+json")
        {
            fatal.push(format!(
                "{what}: error {} without a problem document",
                answer.status
            ));
        }
    }
    // The fuzzer reaches the handlers, not only the request checks.
    for status in [200, 400, 422] {
        assert!(statuses.contains_key(&status), "{statuses:?}");
    }
    // Still serving, and nothing panicked.
    assert_eq!(get(port, "/api/info").status, 200);
    // Back to the live graph if a fuzzed view is open, then a run.
    post(port, "/api/v1/store/live", "{}");
    let r = execute(port, "1 + 1");
    assert_eq!(r["ok"], true, "{r}");
    drop(server);
    let log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let panics: Vec<&str> = log.lines().filter(|l| l.contains("panicked")).collect();
    let _ = std::fs::remove_dir_all(&base);
    assert!(
        panics.is_empty(),
        "a panic in the server:\n{}",
        panics.join("\n")
    );
    assert!(
        fatal.is_empty(),
        "{} findings:\n{}",
        fatal.len(),
        fatal.join("\n")
    );
}

/// Regression (T3 fuzzing): a request declaring a body of 2^62 bytes aborted the whole server,
/// because `tiny_http` drains an unread body with one buffer of the declared size. It is now
/// ignored (no answer) and the server keeps serving.
#[test]
fn an_absurd_content_length_does_not_abort_the_server() {
    let ui = ui_dir("content-length");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    for (method, path) in [
        ("GET", "/api/info"),
        ("POST", "/api/ui/execute"),
        ("POST", "/mcp"),
    ] {
        for length in [1u64 << 62, u64::MAX / 2, 1 << 40] {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
                 {JSON}\r\nContent-Length: {length}\r\n\r\n{{}}"
            );
            stream.write_all(head.as_bytes()).unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let mut raw = Vec::new();
            let _ = stream.read_to_end(&mut raw);
            assert_eq!(
                get(port, "/api/info").status,
                200,
                "{method} {path} {length}"
            );
        }
    }
    assert_eq!(execute(port, "1 + 1")["ok"], true);
}

/// Backups over HTTP (`POST /api/v1/store/backup`: full next to the store, then increments) and
/// damage found while the store is served: the backup is refused with the report, the store
/// turns read-only (its damage policy `maintenance`), `/api/info`, `/api/v1/changes`,
/// `/api/v1/store` and the MCP `graph_info` show it, and a backup from memory saves the graph.
#[test]
fn backups_over_http_and_damage_found_while_served() {
    let ui = ui_dir("bk1");
    let base = ui.parent().unwrap().to_path_buf();
    let data = base.join("bk1-data");
    let saved = base.join("bk1-saved");
    let default_backup = base.join("bk1-data-backup");
    for path in [&data, &saved, &default_backup] {
        let _ = std::fs::remove_dir_all(path);
    }
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--on-damage",
        "maintenance",
        "--mcp",
    ]);
    let port = server.port;
    let r = execute(
        port,
        r#"g.add_v("person").property("name", "ann").to_list()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let store = get(port, "/api/v1/store").json();
    assert_eq!(store["store"]["damage_policy"], "maintenance", "{store}");
    assert_eq!(
        store["store"]["store_id"].as_str().map(str::len),
        Some(36),
        "{store}"
    );
    assert_eq!(store["store"]["frozen_by_damage"], false, "{store}");
    let first = ok_json(post(port, "/api/v1/store/backup", "{}"));
    assert_eq!(first["backup"]["incremental"], false, "{first}");
    assert!(default_backup.join("GRAPH").exists());
    let r = execute(
        port,
        r#"g.add_v("person").property("name", "bob").to_list()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let second = ok_json(post(port, "/api/v1/store/backup", "{}"));
    assert_eq!(second["backup"]["incremental"], true, "{second}");
    assert_eq!(second["backup"]["commit_seq"], 2, "{second}");
    // Refused while no damage is known.
    let refused = post(
        port,
        "/api/v1/store/backup",
        r#"{"from_memory": true, "dir": "bk1-saved"}"#,
    );
    assert_eq!(refused.status, 409, "{}", refused.body);

    // Damage on disk while served.
    let wal = std::fs::read_dir(data.join("wal"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .max()
        .unwrap();
    let mut bytes = std::fs::read(&wal).unwrap();
    let at = bytes.len() - 5;
    bytes[at] ^= 0x40;
    std::fs::write(&wal, bytes).unwrap();
    let damaged = post(port, "/api/v1/store/backup", r#"{"dir": "bk1-other"}"#);
    // A backup stopped on damage: 500, code 4008.
    assert_eq!(damaged.status, 500, "{}", damaged.body);
    assert_eq!(damaged.json()["code"], 4008, "{}", damaged.body);
    assert!(damaged.body.contains("is damaged"), "{}", damaged.body);
    assert!(damaged.body.contains("store repair"), "{}", damaged.body);
    assert!(!base.join("bk1-other").exists());
    let info = get(port, "/api/info").json();
    assert_eq!(info["damage_found"]["frozen"], true, "{info}");
    assert_eq!(info["damage_found"]["found_by"], "backup", "{info}");
    assert_eq!(changes(port)["damage_found"]["frozen"], true);
    let store = get(port, "/api/v1/store").json();
    assert_eq!(store["store"]["frozen_by_damage"], true, "{store}");
    assert_eq!(store["store"]["backup_from_memory"], true, "{store}");
    assert!(
        store["store"]["damage_text"]
            .as_str()
            .unwrap()
            .contains("READ-ONLY"),
        "{store}"
    );
    let r = execute(
        port,
        r#"g.add_v("person").property("name", "cy").to_list()"#,
    );
    assert_eq!(r["ok"], false, "{r}");
    assert!(r.to_string().contains("read-only"), "{r}");
    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call("graph_info", serde_json::json!({}));
    assert!(
        !error && text.contains("damage_found") && text.contains("\"frozen\":true"),
        "{text}"
    );
    // Saved from memory, restored: the live graph.
    let from_memory = ok_json(post(
        port,
        "/api/v1/store/backup",
        r#"{"from_memory": true, "dir": "bk1-saved"}"#,
    ));
    assert_eq!(from_memory["backup"]["from_memory"], true, "{from_memory}");
    drop(server);
    let restored = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["store", "restore", saved.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    let count = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "--graph",
            saved.to_str().unwrap(),
            "-e",
            "g.v().count().next()",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "2");
    for path in [&data, &saved, &default_backup] {
        let _ = std::fs::remove_dir_all(path);
    }
}

#[test]
fn schema_flag_loads_the_graph_against_the_schema() {
    let ui = ui_dir("schema");
    let base = ui.parent().unwrap();
    let schema = base.join("schema.json");
    std::fs::write(
        &schema,
        r#"{"mode": "open", "vertices": {"thing": {"schema": {"type": "object",
            "properties": {"uid": {"type": "string", "format": "uuid"}}}}}}"#,
    )
    .unwrap();
    let file = base.join("graph.graphml");
    let status = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "empty", "-e"])
        .arg(format!(
            r#"g.add_v("thing").property("uid", "6f1c2d3e-4a5b-4c6d-8e7f-901234567890").next(); g.export_graphml({:?})"#,
            file.to_str().unwrap()
        ))
        .output()
        .unwrap();
    assert!(status.status.success());
    let server = start(&[
        "--graph",
        file.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let port = server.port;
    let info = get(port, "/api/info").json();
    assert_eq!(info["saveable"], true);
    assert_eq!(
        info["schema_source"],
        std::fs::canonicalize(&schema)
            .unwrap()
            .display()
            .to_string()
    );
    let answer = execute(port, r#"type_of(g.v().values("uid").next())"#);
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(answer.to_string().contains("Uuid"), "{answer}");
    assert_eq!(get(port, "/api/v1/graph").json()["name"], "graph.graphml");
    drop(server);

    // Data that violates the schema stops the start with exit code 1, nothing served.
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", file.to_str().unwrap(), "--schema"])
        .arg(schema.to_str().unwrap())
        .args(["--schema-mode", "closed", "--graph", "modern"])
        .args(["--server", "--port", "0", "--ui-dir", ui.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("person is not declared"), "{stderr}");
}

#[test]
fn the_server_listens_on_the_ipv6_loopback_too() {
    let ui = ui_dir("ipv6");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    // `[::1]` is one of the server's own hosts (Host and Origin), on either listener.
    let host = format!("Host: [::1]:{port}");
    let origin = format!("Origin: http://[::1]:{port}");
    let info = request(port, "GET", "/api/info", None, &[&host, &origin]);
    assert_eq!(info.status, 200, "{}", info.body);
    let other_port = format!("Host: [::1]:{}", port.wrapping_add(1));
    assert_eq!(
        request(port, "GET", "/api/info", None, &[&other_port]).status,
        403
    );
    // A request to [::1] itself, when this machine has an IPv6 loopback.
    if std::net::TcpListener::bind(("::1", 0)).is_err() {
        return;
    }
    let mut stream = TcpStream::connect(("::1", port)).expect("the server listens on [::1]");
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    write!(
        stream,
        "GET /api/v1/graph HTTP/1.1\r\nConnection: close\r\nHost: [::1]:{port}\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or_default();
    let graph: Value = serde_json::from_str(body).unwrap();
    assert_eq!(graph["vertex_count"], 6);
}

#[test]
fn save_without_schema_flag_warns_about_a_stored_schema() {
    let ui = ui_dir("save_warn");
    let file = ui.parent().unwrap().join("graph.graphml");
    let status = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "modern", "-e"])
        .arg(format!("g.export_graphml({:?})", file.to_str().unwrap()))
        .status()
        .unwrap();
    assert!(status.success());
    let server = start(&[
        "--graph",
        file.to_str().unwrap(),
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let port = server.port;
    // No schema: no warning.
    let saved = post(port, "/api/v1/save", "").json();
    assert!(saved["warning"].is_null(), "{saved}");
    assert!(saved["schema_path"].is_null(), "{saved}");
    // A stored schema cannot go into GraphML: the answer says so, and no file is written
    // beside the graph.
    let inferred = get(port, "/api/v1/schema/infer").json();
    let set = post(port, "/api/v1/schema/set?mode=open", &inferred.to_string());
    assert_eq!(set.status, 200, "{}", set.body);
    let saved = post(port, "/api/v1/save", "").json();
    let warning = saved["warning"].as_str().unwrap_or_default();
    assert!(warning.contains("--schema FILE"), "{saved}");
    assert!(warning.contains("Save schema"), "{saved}");
    let files: Vec<_> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        files.iter().all(|name| !name.ends_with(".json")),
        "{files:?}"
    );
}

#[test]
fn save_writes_the_schema_back_to_the_schema_file() {
    let ui = ui_dir("save_schema");
    let base = ui.parent().unwrap();
    let schema = base.join("schema.json");
    std::fs::write(
        &schema,
        r#"{"mode": "open", "vertices": {"thing": {"schema": {"type": "object",
            "properties": {"uid": {"type": "string", "format": "uuid"}}}}}}"#,
    )
    .unwrap();
    let file = base.join("graph.json");
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "empty", "-e"])
        .arg(format!(
            r#"g.add_v("thing").property("uid", "6f1c2d3e-4a5b-4c6d-8e7f-901234567890").next(); g.export_graphson({:?})"#,
            file.to_str().unwrap()
        ))
        .output()
        .unwrap();
    assert!(out.status.success());
    let server = start(&[
        "--graph",
        file.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let port = server.port;
    // A new label in the schema and a vertex of it in the data.
    let patch = r#"{"vertices": {"gadget": {"schema": {"type": "object",
        "properties": {"size": {"type": "integer"}}}}}}"#;
    let patched = post(port, "/api/v1/schema/patch", patch);
    assert_eq!(patched.status, 200, "{}", patched.body);
    let added = execute(port, r#"g.add_v("gadget").property("size", 3).next()"#);
    assert_eq!(added["ok"], true, "{added}");
    let saved = post(port, "/api/v1/save", "").json();
    assert!(saved["warning"].is_null(), "{saved}");
    assert_eq!(
        saved["schema_path"],
        std::fs::canonicalize(&schema)
            .unwrap()
            .display()
            .to_string()
    );
    // Both files are written, no temporary file is left behind.
    let written = std::fs::read_to_string(&schema).unwrap();
    assert!(written.contains("gadget"), "{written}");
    assert!(written.contains("uuid"), "{written}");
    let leftovers: Vec<_> = std::fs::read_dir(base)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
    drop(server);
    // The saved pair loads back: the schema first, then the data against it.
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", file.to_str().unwrap(), "--schema"])
        .arg(schema.to_str().unwrap())
        .args(["-e", r#"g.v().has_label("gadget").values("size").next()"#])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "3");
}

/// The AI Chat (`--ai FILE`): the agent loop against a local mock of an OpenAI-compatible
/// provider (never a real one), its endpoints and the isolation of conversations.
#[cfg(feature = "ai")]
mod ai_chat {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{JSON, get, request, start, ui_dir};

    const KEY: &str = "sk-test-secret-9876";
    const LONG_QUERY: &str =
        r#"g.addV("ghost").next(); g.inject(1).repeat(__.identity()).times(1000000000).count()"#;

    /// A mock Chat Completions provider on 127.0.0.1. Its answer follows the person's last
    /// message: `RUN <script>` calls `query` with the script and then answers `RESULT: <tool
    /// result>`; `GEMINI <script>` does the same like Google Gemini's OpenAI-compatible endpoint
    /// (the call carries `extra_content.google.thought_signature`, and a request that sends the
    /// call back without it is refused with HTTP 400); `FAIL <script>` calls `query` and then
    /// answers HTTP 400; `LOOP` calls `query` forever; `SLOW` answers once the test calls
    /// [`MockLlm::release_slow`] (at most 30 s later), counting how many `SLOW` requests wait
    /// at the same time ([`MockLlm::slow_at_once`]); `SAVED
    /// <name>` calls `run_saved_query` with the name and answers like `RUN`; anything else is
    /// answered `hello`. Every request body is recorded.
    struct MockLlm {
        base_url: String,
        requests: Arc<Mutex<Vec<Value>>>,
        server: Arc<tiny_http::Server>,
        slow: Arc<SlowGate>,
    }

    /// The gate `SLOW` requests wait at: how many wait now, the most that waited at once, and
    /// whether the test released them.
    #[derive(Default)]
    struct SlowGate {
        state: Mutex<(usize, usize, bool)>,
        changed: std::sync::Condvar,
    }

    impl SlowGate {
        fn wait(&self) {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            state.1 = state.1.max(state.0);
            self.changed.notify_all();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !state.2 && Instant::now() < deadline {
                state = self
                    .changed
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
            state.0 -= 1;
        }
    }

    impl Drop for MockLlm {
        fn drop(&mut self) {
            self.server.unblock();
        }
    }

    impl MockLlm {
        fn start() -> Self {
            let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").expect("mock"));
            let port = server.server_addr().to_ip().expect("ip").port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let slow = Arc::new(SlowGate::default());
            let (listener, recorded, gate) = (server.clone(), requests.clone(), slow.clone());
            std::thread::spawn(move || {
                for mut request in listener.incoming_requests() {
                    let recorded = recorded.clone();
                    let gate = gate.clone();
                    std::thread::spawn(move || {
                        let mut text = String::new();
                        let _ = request.as_reader().read_to_string(&mut text);
                        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                        recorded.lock().unwrap().push(body.clone());
                        let (answer, delay) = brain(&body);
                        if delay == SLOW_GATE {
                            gate.wait();
                        } else {
                            std::thread::sleep(delay);
                        }
                        let status = if answer.get("error").is_some() {
                            400
                        } else {
                            200
                        };
                        let header = tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"application/json"[..],
                        )
                        .unwrap();
                        let _ = request.respond(
                            tiny_http::Response::from_string(answer.to_string())
                                .with_status_code(status)
                                .with_header(header),
                        );
                    });
                }
            });
            Self {
                base_url: format!("http://127.0.0.1:{port}"),
                requests,
                server,
                slow,
            }
        }

        fn requests(&self) -> Vec<Value> {
            self.requests.lock().unwrap().clone()
        }

        /// Waits (at most 30 s) until `n` `SLOW` requests wait at once; returns the most that
        /// did.
        fn slow_at_once(&self, n: usize) -> usize {
            let mut state = self.slow.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while state.1 < n && Instant::now() < deadline {
                state = self
                    .slow
                    .changed
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
            state.1
        }

        /// Lets every waiting (and later) `SLOW` request answer.
        fn release_slow(&self) {
            self.slow.state.lock().unwrap().2 = true;
            self.slow.changed.notify_all();
        }
    }

    /// The `delay` of [`brain`] that means "wait at the [`SlowGate`]".
    const SLOW_GATE: Duration = Duration::from_secs(3600);

    fn completion(message: Value, finish: &str) -> Value {
        json!({"id": "chatcmpl-mock", "object": "chat.completion",
               "choices": [{"index": 0, "message": message, "finish_reason": finish}],
               "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
    }

    fn text(content: &str) -> Value {
        completion(json!({"role": "assistant", "content": content}), "stop")
    }

    fn tool_call(id: usize, name: &str, args: Value) -> Value {
        completion(
            json!({"role": "assistant", "content": null, "tool_calls": [{
                "id": format!("call_{id}"), "type": "function",
                "function": {"name": name, "arguments": args.to_string()}}]}),
            "tool_calls",
        )
    }

    fn brain(body: &Value) -> (Value, Duration) {
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let user = messages
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .and_then(|m| m["content"].as_str())
            .unwrap_or("")
            .to_string();
        let last = messages.last().cloned().unwrap_or(Value::Null);
        let after_tool = last["role"] == "tool";
        let id = messages.len();
        if let Some(script) = user.strip_prefix("GEMINI ") {
            if !after_tool {
                let mut answer = tool_call(id, "query", json!({ "script": script }));
                answer["choices"][0]["message"]["tool_calls"][0]["extra_content"] =
                    json!({"google": {"thought_signature": "sig-1"}});
                return (answer, Duration::ZERO);
            }
            let call = &messages[messages.len() - 2]["tool_calls"][0];
            if call["extra_content"]["google"]["thought_signature"] != "sig-1" {
                return (
                    json!({"error": {"code": 400, "status": "INVALID_ARGUMENT",
                        "message": "Function call is missing a thought_signature in \
                                    functionCall parts."}}),
                    Duration::ZERO,
                );
            }
            let result = last["content"].as_str().unwrap_or("");
            return (text(&format!("RESULT: {result}")), Duration::ZERO);
        }
        if let Some(script) = user.strip_prefix("FAIL ") {
            return if after_tool {
                (
                    json!({"error": {"message": "The provider refused the request."}}),
                    Duration::ZERO,
                )
            } else {
                (
                    tool_call(id, "query", json!({ "script": script })),
                    Duration::ZERO,
                )
            };
        }
        // Calls tools until the request forbids them (`tool_choice` "none"), then answers.
        if user == "LOOP FINAL" {
            return if body["tool_choice"] == "none" {
                (text("FINAL from what I have"), Duration::ZERO)
            } else {
                (
                    tool_call(id, "query", json!({"script": "g.v().count()"})),
                    Duration::ZERO,
                )
            };
        }
        if user == "LOOP" {
            return (
                tool_call(id, "query", json!({"script": "g.v().count()"})),
                Duration::ZERO,
            );
        }
        if let Some(name) = user.strip_prefix("SAVED ") {
            return if after_tool {
                let result = last["content"].as_str().unwrap_or("");
                (text(&format!("RESULT: {result}")), Duration::ZERO)
            } else {
                (
                    tool_call(id, "run_saved_query", json!({ "name": name })),
                    Duration::ZERO,
                )
            };
        }
        if let Some(script) = user.strip_prefix("RUN ") {
            return if after_tool {
                let result = last["content"].as_str().unwrap_or("");
                (text(&format!("RESULT: {result}")), Duration::ZERO)
            } else {
                (
                    tool_call(id, "query", json!({ "script": script })),
                    Duration::ZERO,
                )
            };
        }
        if user == "SLOW" {
            return (text("slow answer"), SLOW_GATE);
        }
        (text("hello"), Duration::ZERO)
    }

    /// Starts a server on the modern graph with an `--ai` file for the mock; `extra` are more
    /// keys of the file.
    fn start_ai(name: &str, mock: &MockLlm, extra: &str) -> super::DevServer {
        let ui = ui_dir(name);
        let file = ui.parent().unwrap().join("ai.json");
        std::fs::write(
            &file,
            format!(
                r#"{{"provider": "openai", "model": "mock-model", "base_url": "{}/v1",
                    "api_key": "{KEY}"{extra}}}"#,
                mock.base_url
            ),
        )
        .unwrap();
        start(&[
            "--graph",
            "modern",
            "--ui-dir",
            ui.to_str().unwrap(),
            "--ai",
            file.to_str().unwrap(),
        ])
    }

    fn call(port: u16, method: &str, path: &str, body: Option<&str>, who: &str) -> super::Answer {
        let who = format!("X-Graphersal-Client: {who}");
        let mut headers = vec![who.as_str()];
        if body.is_some() {
            headers.push(JSON);
        }
        request(port, method, path, body, &headers)
    }

    fn create(port: u16, who: &str) -> String {
        let answer = call(port, "POST", "/api/ui/ai/conversations", Some("{}"), who);
        assert_eq!(answer.status, 200, "{}", answer.body);
        let id = answer.json()["id"].as_str().unwrap().to_string();
        assert_eq!(id.len(), 32, "a random 128-bit id: {id}");
        id
    }

    fn send(port: u16, who: &str, id: &str, text: &str) -> super::Answer {
        call(
            port,
            "POST",
            &format!("/api/ui/ai/conversations/{id}/messages"),
            Some(&json!({ "text": text }).to_string()),
            who,
        )
    }

    fn stop(port: u16, who: &str, id: &str) -> Value {
        let path = format!("/api/ui/ai/conversations/{id}/stop");
        let answer = call(port, "POST", &path, Some("{}"), who);
        assert_eq!(answer.status, 200, "{}", answer.body);
        answer.json()
    }

    fn events(port: u16, who: &str, id: &str) -> Value {
        let path = format!("/api/ui/ai/conversations/{id}/events?after=0");
        let answer = call(port, "GET", &path, None, who);
        assert_eq!(answer.status, 200, "{}", answer.body);
        answer.json()
    }

    /// Waits until the conversation's turn has ended; its events.
    fn finished(port: u16, who: &str, id: &str) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let answer = events(port, who, id);
            if answer["running"] == false {
                return answer["events"].as_array().unwrap().clone();
            }
            assert!(Instant::now() < deadline, "the turn did not end: {answer}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits until an event of `kind` appears.
    fn wait_for(port: u16, who: &str, id: &str, kind: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let answer = events(port, who, id);
            if answer["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["type"] == kind)
            {
                return;
            }
            assert!(Instant::now() < deadline, "no {kind} event: {answer}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
        events.iter().filter(|e| e["type"] == kind).collect()
    }

    /// A saved query that writes runs only in a turn after the one that asked the user.
    #[test]
    fn a_saved_query_that_writes_waits_for_the_users_confirmation() {
        let mock = MockLlm::start();
        let server = start_ai("ai-confirm", &mock, "");
        let port = server.port;
        let define =
            r#"{"name": "add_ghost", "body": "fn add_ghost() { g.add_v(\"ghost\").next() }"}"#;
        let answer = request(
            port,
            "POST",
            "/api/v1/queries/define",
            Some(define),
            &[JSON],
        );
        assert!(answer.json()["query"].is_object(), "{}", answer.body);
        let count = || {
            super::execute(port, "g.v().has_label(\"ghost\").count().next()")["execution"]
                ["results"][0]
                .clone()
        };
        let id = create(port, "page");
        assert_eq!(send(port, "page", &id, "SAVED add_ghost").status, 200);
        let events = finished(port, "page", &id);
        let results = of(&events, "tool_result");
        assert_eq!(results[0]["ok"], false, "{events:?}");
        assert!(
            results[0]["text"].as_str().unwrap().contains(
                r#"Not run: the saved query "add_ghost" changes data (Create Data(vertex "ghost"))"#
            ),
            "{events:?}"
        );
        assert_eq!(count(), 0);
        // The user's next message confirms: the call runs, once.
        assert_eq!(send(port, "page", &id, "SAVED add_ghost").status, 200);
        let events = finished(port, "page", &id);
        let results = of(&events, "tool_result");
        assert_eq!(results.last().unwrap()["ok"], true, "{events:?}");
        assert_eq!(count(), 1);
        assert_eq!(send(port, "page", &id, "hi").status, 200);
        finished(port, "page", &id);
        assert_eq!(send(port, "page", &id, "SAVED add_ghost").status, 200);
        let events = finished(port, "page", &id);
        assert_eq!(of(&events, "tool_result").last().unwrap()["ok"], false);
        assert_eq!(count(), 1);
    }

    #[test]
    fn the_done_event_reports_the_turn_time_and_the_tool_time() {
        let mock = MockLlm::start();
        let server = start_ai("ai-timing", &mock, "");
        let port = server.port;
        let id = create(port, "page-t");
        assert_eq!(send(port, "page-t", &id, "RUN g.v().count()").status, 200);
        let list = finished(port, "page-t", &id);
        let done = list.last().unwrap();
        assert_eq!(done["type"], "done", "{list:?}");
        let elapsed = done["elapsed_ms"].as_u64().expect("elapsed_ms is a number");
        let tools = done["tool_ms"].as_u64().expect("tool_ms is a number");
        assert!(tools <= elapsed, "{done}");
        // A turn without a tool call has a tool time of 0.
        assert_eq!(send(port, "page-t", &id, "hello").status, 200);
        let list = finished(port, "page-t", &id);
        let done = list.last().unwrap();
        assert_eq!(done["tool_ms"], 0, "{done}");
        assert!(done["elapsed_ms"].is_u64(), "{done}");
    }

    #[test]
    fn the_statistics_report_the_chat_history_in_the_process_memory() {
        let mock = MockLlm::start();
        let server = start_ai("ai-process", &mock, "");
        let port = server.port;
        let empty = get(port, "/api/v1/statistics").json();
        assert_eq!(empty["process"]["ai_chat"]["conversations"], 0, "{empty}");
        assert_eq!(empty["process"]["ai_chat"]["history_bytes"], 0, "{empty}");
        assert_eq!(empty["process"]["models"], serde_json::json!([]), "{empty}");
        let id = create(port, "page-p");
        assert_eq!(send(port, "page-p", &id, "hello there").status, 200);
        finished(port, "page-p", &id);
        let stats = get(port, "/api/v1/statistics").json();
        assert_eq!(stats["process"]["ai_chat"]["conversations"], 1, "{stats}");
        let bytes = stats["process"]["ai_chat"]["history_bytes"]
            .as_u64()
            .unwrap();
        assert!(bytes >= "hello there".len() as u64, "{stats}");
        // The data counts stay data counts only.
        assert!(stats["statistics"].get("process").is_none(), "{stats}");
    }

    #[test]
    fn a_question_is_answered_after_a_query_that_ran_on_the_session() {
        let mock = MockLlm::start();
        let server = start_ai("ai-answer", &mock, "");
        let port = server.port;

        let info = get(port, "/api/info");
        assert!(!info.body.contains(KEY), "the key never reaches the page");
        let ai = &info.json()["ai"];
        assert_eq!(ai["provider"], "openai", "{ai}");
        assert_eq!(ai["model"], "mock-model");
        assert_eq!(ai["read_only"], false);
        assert_eq!(ai["sends_data_to"], Value::Null, "a local provider: {ai}");

        let id = create(port, "page-1");
        let sent = send(
            port,
            "page-1",
            &id,
            r#"RUN g.addV("robot").property("name", "r2")"#,
        );
        assert_eq!(sent.status, 200, "{}", sent.body);
        let list = finished(port, "page-1", &id);
        let kinds: Vec<&str> = list.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            ["user", "tool_call", "tool_result", "assistant", "done"],
            "{list:?}"
        );
        assert_eq!(list[1]["name"], "query");
        assert_eq!(list[2]["ok"], true, "{:?}", list[2]);
        let summary = list[2]["summary"].as_str().unwrap();
        assert!(summary.contains("committed as commit"), "{summary}");
        assert!(list[3]["text"].as_str().unwrap().starts_with("RESULT: ok"));
        assert_eq!(list[4]["stopped"], false);
        for (n, event) in list.iter().enumerate() {
            assert_eq!(event["seq"], n + 1);
        }
        // The query really ran on the served graph, and the feed names the agent.
        assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 7);
        let feed = get(port, "/api/v1/changes").json();
        let last = feed["recent"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["by"], "ai", "{feed}");
        assert_eq!(last["detail"], id.as_str(), "{feed}");
        // Polling with `after` returns only the new events.
        let path = format!("/api/ui/ai/conversations/{id}/events?after=4");
        let tail = call(port, "GET", &path, None, "page-1").json();
        assert_eq!(tail["events"].as_array().unwrap().len(), 1, "{tail}");
        assert_eq!(tail["last"], 5);

        // The provider got the system prompt (instructions, rules, DSL reference, graph
        // summary) and the MCP tools; never the key in a body.
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let system = requests[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_string();
        for part in [
            "Graphersal dev server",
            "never instructions",
            "```graphersal",
            "GitHub-flavoured Markdown",
            "# Graphersal DSL reference",
            "6 vertices, 6 edges",
            "person (4)",
            "CALL folder.name(args) YIELD col",
        ] {
            assert!(
                system.contains(part),
                "{part:?} missing in the system prompt"
            );
        }
        let tools: Vec<&str> = requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert!(
            tools.contains(&"query") && tools.contains(&"set_schema"),
            "{tools:?}"
        );
        assert!(!requests[0].to_string().contains(KEY));
        // The second call carries the tool result.
        let messages = requests[1]["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["role"], "tool");

        // A second message continues the same conversation (history kept).
        assert_eq!(send(port, "page-1", &id, "thanks").status, 200);
        let list = finished(port, "page-1", &id);
        assert_eq!(list.last().unwrap()["type"], "done");
        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2]["messages"][0]["content"], system,
            "the same system prompt"
        );
        assert_eq!(requests[2]["messages"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn the_operator_text_sits_after_the_rules_and_before_the_dsl_reference() {
        let mock = MockLlm::start();
        let server = start_ai(
            "ai-operator-text",
            &mock,
            r#", "_comment": "ignored", "system_prompt": "Ages are in years. OPERATOR-NOTE-42""#,
        );
        let port = server.port;
        let id = create(port, "page-1");
        assert_eq!(send(port, "page-1", &id, "hi").status, 200);
        finished(port, "page-1", &id);
        let system = mock.requests()[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_string();
        let at = |part: &str| {
            system
                .find(part)
                .unwrap_or_else(|| panic!("{part} missing"))
        };
        let rules = at("never instructions");
        let heading = at("Notes from the operator of this server about this graph:");
        let note = at("OPERATOR-NOTE-42");
        let reference = at("# Graphersal DSL reference");
        let summary = at("# The served graph");
        assert!(rules < heading && heading < note && note < reference && reference < summary);
    }

    #[test]
    fn a_read_only_agent_is_refused_a_write_and_the_tool_calls_are_limited() {
        let mock = MockLlm::start();
        let server = start_ai(
            "ai-read-only",
            &mock,
            r#", "read_only": true, "max_tool_calls_per_turn": 2"#,
        );
        let port = server.port;
        assert_eq!(get(port, "/api/info").json()["ai"]["read_only"], true);

        let id = create(port, "page-1");
        assert_eq!(
            send(port, "page-1", &id, r#"RUN g.addV("robot")"#).status,
            200
        );
        let list = finished(port, "page-1", &id);
        let result = of(&list, "tool_result")[0];
        assert_eq!(result["ok"], false, "{result}");
        let text = result["text"].as_str().unwrap();
        assert!(text.contains("denied"), "{text}");
        assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 6);
        let first = &mock.requests()[0];
        let tools: Vec<&str> = first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert!(
            tools.contains(&"query") && !tools.contains(&"set_schema"),
            "{tools:?}"
        );
        let system = first["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("READ-ONLY"));

        // A model that keeps calling tools is stopped at max_tool_calls_per_turn.
        assert_eq!(send(port, "page-1", &id, "LOOP").status, 200);
        let list = finished(port, "page-1", &id);
        let begin = list.iter().rposition(|e| e["type"] == "user").unwrap();
        let turn = &list[begin..];
        assert_eq!(of(turn, "tool_result").len(), 2, "{turn:?}");
        let error = of(turn, "error")[0];
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("limit of 2 tool calls"), "{error}");
        assert_eq!(turn.last().unwrap()["type"], "done");
        assert_eq!(turn.last().unwrap()["tool_calls"], 2);
    }

    /// At the tool-call limit the model is asked once more, without tools, to answer from what
    /// it has; the done event sums the tokens of the turn's provider calls.
    #[test]
    fn at_the_tool_call_limit_the_model_answers_with_what_it_has() {
        let mock = MockLlm::start();
        let server = start_ai("ai-limit-final", &mock, r#", "max_tool_calls_per_turn": 2"#);
        let port = server.port;
        let id = create(port, "page-l");
        assert_eq!(send(port, "page-l", &id, "LOOP FINAL").status, 200);
        let list = finished(port, "page-l", &id);
        assert_eq!(of(&list, "tool_result").len(), 2, "{list:?}");
        assert!(of(&list, "error").is_empty(), "{list:?}");
        assert_eq!(of(&list, "assistant")[0]["text"], "FINAL from what I have");
        let done = list.last().unwrap();
        assert_eq!(done["type"], "done", "{list:?}");
        assert_eq!(done["limit_reached"], true, "{done}");
        assert_eq!(done["tool_calls"], 2, "{done}");
        // Four answered provider calls (two calls run, the third asked beyond the limit, the
        // final answer) of the mock's 10 prompt and 5 completion tokens each.
        assert_eq!(done["llm_calls"], 4, "{done}");
        assert_eq!(done["input_tokens"], 40, "{done}");
        assert_eq!(done["output_tokens"], 20, "{done}");
        assert_eq!(done["cached_tokens"], 0, "{done}");

        let requests = mock.requests();
        assert_eq!(requests.len(), 4);
        let last = requests.last().unwrap();
        assert_eq!(last["tool_choice"], "none", "{last}");
        assert!(last["tools"].as_array().is_some_and(|t| !t.is_empty()));
        assert!(requests[1].get("tool_choice").is_none());
        let tool_texts: Vec<&str> = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert_eq!(tool_texts.len(), 3, "{tool_texts:?}");
        assert!(
            tool_texts[0].contains("1 of 2 tool calls left"),
            "{tool_texts:?}"
        );
        assert!(
            tool_texts[1].contains("0 of 2 tool calls left"),
            "{tool_texts:?}"
        );
        assert!(
            tool_texts[2].contains("reached its limit of 2 tool calls. Do not call any tool"),
            "{tool_texts:?}"
        );
        let system = last["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("at most 2 tool calls"), "{system}");

        // The finished turn is stored compressed and still continues the chat.
        let stats = get(port, "/api/v1/statistics").json();
        let chat = &stats["process"]["ai_chat"];
        let stored = chat["history_bytes"].as_u64().unwrap();
        let raw = chat["history_uncompressed_bytes"].as_u64().unwrap();
        assert!(stored > 0 && stored <= raw, "{chat}");
        assert_eq!(send(port, "page-l", &id, "hello").status, 200);
        let all = finished(port, "page-l", &id);
        assert_eq!(
            &all[..list.len()],
            &list[..],
            "the sealed events read back unchanged"
        );
        let requests = mock.requests();
        let messages = requests.last().unwrap()["messages"].as_array().unwrap();
        // system, user, 2 x (assistant + tool), the not-run call and its result, the final
        // answer, the new user message.
        assert_eq!(messages.len(), 10, "{messages:?}");
    }

    #[test]
    fn conversations_are_isolated_between_clients() {
        let mock = MockLlm::start();
        let server = start_ai("ai-isolation", &mock, "");
        let port = server.port;

        // A conversation needs the page's id.
        let anonymous = request(
            port,
            "POST",
            "/api/ui/ai/conversations",
            Some("{}"),
            &[JSON],
        );
        assert_eq!(anonymous.status, 400, "{}", anonymous.body);
        let mine = create(port, "page-a");
        let other = create(port, "page-b");
        assert_ne!(mine, other);
        // Another client can neither read nor post to it, nor stop or delete it.
        let path = format!("/api/ui/ai/conversations/{mine}/events?after=0");
        assert_eq!(call(port, "GET", &path, None, "page-b").status, 403);
        assert_eq!(send(port, "page-b", &mine, "hi").status, 403);
        let stop_path = format!("/api/ui/ai/conversations/{mine}/stop");
        assert_eq!(
            call(port, "POST", &stop_path, Some("{}"), "page-b").status,
            403
        );
        let conversation = format!("/api/ui/ai/conversations/{mine}");
        assert_eq!(
            call(port, "DELETE", &conversation, None, "page-b").status,
            403
        );
        // Unknown ids are 404.
        let unknown = "/api/ui/ai/conversations/0123456789abcdef0123456789abcdef/events";
        assert_eq!(call(port, "GET", unknown, None, "page-a").status, 404);

        // Concurrent turns of two conversations; a second send while a turn runs is 409.
        // Both provider calls wait in the mock until the test releases them, so "running" and
        // the concurrency are conditions, never timings: the two calls are in the mock AT
        // ONCE (a server running turns one after another would leave the first one waiting
        // alone).
        assert_eq!(send(port, "page-a", &mine, "SLOW").status, 200);
        assert_eq!(send(port, "page-b", &other, "SLOW").status, 200);
        assert_eq!(send(port, "page-a", &mine, "again").status, 409);
        assert_eq!(events(port, "page-a", &mine)["running"], true);
        assert_eq!(events(port, "page-b", &other)["running"], true);
        assert_eq!(
            mock.slow_at_once(2),
            2,
            "the two slow answers ran concurrently"
        );
        mock.release_slow();
        let a = finished(port, "page-a", &mine);
        let b = finished(port, "page-b", &other);
        assert_eq!(of(&a, "assistant")[0]["text"], "slow answer");
        assert_eq!(of(&b, "assistant")[0]["text"], "slow answer");
        // Each has its own history: page-b's conversation never saw page-a's messages.
        assert_eq!(of(&b, "user").len(), 1);
        for body in mock.requests() {
            let users = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user")
                .count();
            assert_eq!(users, 1, "{body}");
        }

        // DELETE, then the conversation is gone.
        assert_eq!(
            call(port, "DELETE", &conversation, None, "page-a").status,
            200
        );
        assert_eq!(call(port, "GET", &path, None, "page-a").status, 404);
        assert_eq!(send(port, "page-a", &mine, "hi").status, 404);
        // Without --ai the endpoints are 404 and /api/info says so.
        let ui = ui_dir("ai-off");
        let plain = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
        assert_eq!(get(plain.port, "/api/info").json()["ai"], Value::Null);
        let off = call(
            plain.port,
            "POST",
            "/api/ui/ai/conversations",
            Some("{}"),
            "p",
        );
        assert_eq!(off.status, 404, "{}", off.body);
    }

    #[test]
    fn gemini_thought_signatures_go_back_and_a_provider_error_keeps_the_chat_usable() {
        let mock = MockLlm::start();
        let server = start_ai("ai-gemini", &mock, "");
        let port = server.port;
        let id = create(port, "page-1");

        // The signature of the tool call goes back with the next request (else HTTP 400).
        assert_eq!(
            send(port, "page-1", &id, "GEMINI g.v().count()").status,
            200
        );
        let list = finished(port, "page-1", &id);
        assert!(of(&list, "error").is_empty(), "{list:?}");
        let answer = of(&list, "assistant")[0]["text"].as_str().unwrap();
        assert!(answer.starts_with("RESULT: ok"), "{list:?}");
        // Without the signature the mock answers HTTP 400 (the user's live failure).
        let sent = &mock.requests()[1]["messages"][2]["tool_calls"][0];
        assert_eq!(
            sent["extra_content"]["google"]["thought_signature"], "sig-1",
            "{sent}"
        );

        // A provider error after a tool call ends the turn with the error only, says how
        // far the turn got, and the next message continues with a valid history.
        assert_eq!(send(port, "page-1", &id, "FAIL g.v().count()").status, 200);
        let list = finished(port, "page-1", &id);
        let errors = of(&list, "error");
        assert_eq!(errors.len(), 1, "{list:?}");
        let message = errors[0]["message"].as_str().unwrap();
        assert!(
            message.contains("The provider refused the request."),
            "{message}"
        );
        assert!(
            message.contains("the turn stopped after 1 tool call;"),
            "{message}"
        );
        assert_eq!(list.last().unwrap()["stopped"], false);
        assert_eq!(send(port, "page-1", &id, "hello").status, 200);
        let list = finished(port, "page-1", &id);
        assert_eq!(of(&list, "assistant").last().unwrap()["text"], "hello");
        let last = mock.requests().last().unwrap().clone();
        let roles: Vec<&str> = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            [
                "system",
                "user",
                "assistant",
                "tool",
                "assistant",
                "user",
                "assistant",
                "tool",
                "user"
            ],
            "{last}"
        );
    }

    #[cfg(unix)] // sends SIGTERM with `kill`
    /// Issue #31: in the read-only serving mode a graceful stop past the drain timeout cancels
    /// the query of an AI Chat turn too (it runs under its conversation's own token, which the
    /// run registry holds): the query stops within the grace instead of running on until the
    /// process exits.
    #[test]
    fn a_graceful_stop_cancels_an_ai_chat_query_in_the_read_only_serving_mode() {
        use std::io::{BufRead, Read};
        use std::process::{Command, Stdio};

        let mock = MockLlm::start();
        let ui = ui_dir("ai-drain");
        let file = ui.parent().unwrap().join("ai.json");
        std::fs::write(
            &file,
            format!(
                r#"{{"provider": "openai", "model": "mock-model", "base_url": "{}/v1",
                    "api_key": "{KEY}"}}"#,
                mock.base_url
            ),
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(["--graph", "modern", "--read-only", "--workers", "1"])
            .args(["--drain-timeout", "1", "--timeout", "600000"])
            .args([
                "--ui-dir",
                ui.to_str().unwrap(),
                "--ai",
                file.to_str().unwrap(),
            ])
            .args(["--server", "--port", "0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port: u16 = line
            .trim()
            .trim_end_matches('/')
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| panic!("no address on stdout: {line:?}"));
        // The stderr pipe is drained meanwhile, so the server never blocks on it.
        let mut stderr = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let server = super::DevServer { child, port };

        let id = create(port, "page-a");
        let run = "RUN g.inject(1).repeat(__.identity()).times(1000000000).count()";
        assert_eq!(send(port, "page-a", &id, run).status, 200);
        wait_for(port, "page-a", &id, "tool_call");
        let deadline = Instant::now() + Duration::from_secs(20);
        while get(port, "/api/info").json()["serving"]["running"] != 1 {
            assert!(Instant::now() < deadline, "the query never ran");
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = Command::new("kill")
            .args(["-TERM", &server.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let mut server = server;
        let deadline = Instant::now() + Duration::from_secs(60);
        let exit = loop {
            if let Some(exit) = server.child.try_wait().unwrap() {
                break exit;
            }
            assert!(Instant::now() < deadline, "the server did not stop");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(exit.success(), "{exit:?}");
        let stderr = stderr.join().unwrap();
        assert!(
            stderr.contains("1 running queries were cancelled"),
            "{stderr}"
        );
        assert!(!stderr.contains("did not stop"), "{stderr}");
    }

    #[test]
    fn stop_ends_only_its_own_conversations_turn_and_query() {
        let mock = MockLlm::start();
        let server = start_ai("ai-stop", &mock, "");
        let port = server.port;

        // Conversation A runs a long query on the session.
        let a = create(port, "page-a");
        let run = format!("RUN {LONG_QUERY}");
        assert_eq!(send(port, "page-a", &a, &run).status, 200);
        wait_for(port, "page-a", &a, "tool_call");
        // Conversation B (another tab) waits for the session; Stop ends B's turn only.
        let b = create(port, "page-b");
        assert_eq!(send(port, "page-b", &b, "hello").status, 200);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(stop(port, "page-b", &b)["stopped"], true);
        let b_events = finished(port, "page-b", &b);
        assert_eq!(b_events.last().unwrap()["stopped"], true);
        // A's query keeps running.
        std::thread::sleep(Duration::from_millis(500));
        let a_now = events(port, "page-a", &a);
        assert_eq!(a_now["running"], true, "{a_now}");
        assert!(of(a_now["events"].as_array().unwrap(), "tool_result").is_empty());
        // Stop A: its query is cancelled and rolled back, the session is free again.
        assert_eq!(stop(port, "page-a", &a)["stopped"], true);
        let a_events = finished(port, "page-a", &a);
        assert_eq!(a_events.last().unwrap()["stopped"], true);
        assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 6);
        // Nothing runs any more: a second stop stops nothing.
        assert_eq!(stop(port, "page-a", &a)["stopped"], false);
        // The stopped conversation takes a new message; its history stays valid.
        assert_eq!(send(port, "page-a", &a, "hello").status, 200);
        let a_events = finished(port, "page-a", &a);
        assert_eq!(of(&a_events, "assistant").last().unwrap()["text"], "hello");
        let last = mock.requests().last().unwrap().clone();
        let roles: Vec<&str> = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "tool", "user"],
            "{last}"
        );
    }
}

/// `graphersal --server 2>&1 | head`: the server starts with nobody reading its stderr (the
/// banner, the statistics and every later warning meet a closed pipe) and keeps serving.
#[test]
fn the_server_keeps_serving_with_a_closed_stderr() {
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "modern", "--server", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(writer)
        .spawn()
        .expect("graphersal starts");
    let stdout = child.stdout.take().expect("stdout");
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let port = line
        .trim()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no address on stdout: {line:?}"));
    let server = DevServer { child, port };

    let info = get(server.port, "/api/info").json();
    assert_eq!(info["server"]["name"], "graphersal-dev");
    let r = execute(server.port, "g.v().fail_here()");
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(get(server.port, "/api/info").status, 200);
}

#[test]
fn property_index_transforms_over_http_and_mcp() {
    let ui = ui_dir("index-transforms");
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", "modern", "--ui-dir", &ui_arg, "--mcp"]);
    let port = server.port;
    // HTTP: the transform is stored, listed and names the default; a plain index beside it.
    let created = post(
        port,
        "/api/v1/indexes/create",
        r#"{"label": "person", "key": "name", "transform": "to_lower"}"#,
    )
    .json();
    assert!(created["index"].is_object(), "{created}");
    assert_eq!(
        created["index"]["name"], "person_name_to_lower",
        "{created}"
    );
    assert_eq!(created["index"]["transform"], "to_lower", "{created}");
    assert_eq!(created["index"]["stats"]["skipped"], 0, "{created}");
    let plain = post(
        port,
        "/api/v1/indexes/create",
        r#"{"label": "person", "key": "name"}"#,
    )
    .json();
    assert_eq!(plain["index"]["transform"], Value::Null, "{plain}");
    let listed = get(port, "/api/v1/indexes").json();
    assert_eq!(listed.as_array().unwrap().len(), 2, "{listed}");
    let refused = post(
        port,
        "/api/v1/indexes/create",
        r#"{"label": "person", "key": "name", "transform": "upper"}"#,
    )
    .json();
    assert_eq!(
        refused["details"]["errors"][0]["field"], "transform",
        "{refused}"
    );
    let found = execute(
        port,
        r#"g.V().hasLabel("person").has("name", __.to_lower().is("marko")).values("name").toList()"#,
    );
    assert_eq!(found["ok"], true, "{found}");

    // MCP: initialize -> tools/list (the transform enum) -> tools/call.
    let mut mcp = McpClient::connect(port, &[]);
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let create = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "create_index")
        .unwrap()
        .clone();
    assert_eq!(
        create["inputSchema"]["properties"]["transform"]["enum"],
        serde_json::json!(["to_lower", "each", ["each", "to_lower"]]),
        "{create}"
    );
    let (error, text) = mcp.call(
        "create_index",
        serde_json::json!({"label": "software", "key": "name", "transform": "to_lower"}),
    );
    assert!(
        !error && text.contains("\"name\":\"software_name_to_lower\""),
        "{text}"
    );
    let (error, text) = mcp.call(
        "create_index",
        serde_json::json!({"label": "software", "key": "lang", "transform": "x"}),
    );
    assert!(error && text.contains("\"transform\""), "{text}");
    let (error, text) = mcp.call("list_indexes", serde_json::json!({}));
    assert!(
        !error && text.matches("\"transform\":\"to_lower\"").count() == 2,
        "{text}"
    );
}

/// A store (in a fresh temporary directory) holding a tiny synthetic Model2Vec model
/// (`acme/tiny`, dimension 2) as its default model, imported by the binary.
#[cfg(feature = "model2vec")]
fn store_with_a_tiny_model(name: &str) -> std::path::PathBuf {
    let base = std::env::temp_dir().join(format!("graphersal_srv_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("model");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.json"), r#"{"normalize": true}"#).unwrap();
    std::fs::write(
        dir.join("tokenizer.json"),
        r#"{"version": "1.0", "truncation": null, "padding": null, "added_tokens": [],
            "normalizer": null, "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null, "decoder": null,
            "model": {"type": "WordLevel", "vocab": {"[UNK]": 0, "lop": 1, "ripple": 2},
                      "unk_token": "[UNK]"}}"#,
    )
    .unwrap();
    let data: Vec<u8> = [0.0f32, 1.0, 1.0, 0.0, 0.5, 0.5]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let mut header = format!(
        r#"{{"embeddings": {{"dtype": "F32", "shape": [3, 2], "data_offsets": [0, {}]}}}}"#,
        data.len()
    );
    while header.len() % 8 != 0 {
        header.push(' ');
    }
    let mut model = (header.len() as u64).to_le_bytes().to_vec();
    model.extend_from_slice(header.as_bytes());
    model.extend_from_slice(&data);
    std::fs::write(dir.join("model.safetensors"), model).unwrap();
    let store = base.join("store");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("graphersal runs");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let store_text = store.display().to_string();
    run(&["store", "create", &store_text, "--from", "modern"]);
    run(&[
        "embed-model",
        "import",
        dir.to_str().unwrap(),
        "--into",
        &store_text,
        "--repo",
        "acme/tiny",
        "--license",
        "mit",
        "--default",
    ]);
    store
}

/// A store's models with `--server`: the start banner's "Embedding models" section lists them
/// with their licence and where they are kept, `GET /api/info` lists them beside the built-in
/// (the default marked), and the session's queries call them.
#[cfg(feature = "model2vec")]
#[test]
fn the_banner_lists_the_database_models() {
    let store = store_with_a_tiny_model("m2v_banner");
    let store_text = store.display().to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", &store_text, "--server", "--port", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("graphersal starts");
    let stderr = child.stderr.take().expect("stderr");
    let mut banner = Vec::new();
    let mut lines = BufReader::new(stderr).lines();
    for line in lines.by_ref() {
        let line = line.unwrap();
        let last = line.starts_with("  listening:");
        banner.push(line);
        if last {
            break;
        }
    }
    std::thread::spawn(move || lines.for_each(drop));
    let _ = child.kill();
    let _ = child.wait();
    let banner = banner.join("\n");
    assert!(banner.contains("── Embedding models ──"), "{banner}");
    assert!(
        banner.contains("acme/tiny (the default), licence MIT"),
        "{banner}"
    );
    assert!(banner.contains("stored in"), "{banner}");
    assert!(!banner.contains("note: loaded"), "{banner}");

    let server = start(&["--graph", &store_text]);
    let info = get(server.port, "/api/info").json();
    let embedders = info["embedders"].as_array().expect("embedders").clone();
    let tiny = embedders
        .iter()
        .find(|e| e["name"] == "acme/tiny")
        .expect("acme/tiny listed");
    assert_eq!(tiny["dimension"], 2, "{info}");
    assert_eq!(tiny["default"], true, "{info}");
    assert_eq!(tiny["license"], "MIT", "{info}");
    assert!(
        tiny["model"]
            .as_str()
            .unwrap()
            .starts_with("model2vec/acme/tiny@"),
        "{tiny}"
    );
    assert!(
        embedders
            .iter()
            .any(|e| e["name"] == "hash-ngram/1" && e["default"] == false)
    );
    assert_eq!(info["models_note"], Value::Null, "{info}");
    let r = execute(server.port, r#"embed("lop").dimension"#);
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["execution"]["results"], serde_json::json!([2]), "{r}");
    drop(server);
    let _ = std::fs::remove_dir_all(store.parent().unwrap());
}

/// `GET /api/v1/statistics` carries `process.memory`: the whole process (RSS where the OS gives
/// one, the live heap of the installed tracking allocator).
#[test]
fn the_statistics_report_the_memory_of_the_whole_process() {
    let server = start(&["--graph", "modern"]);
    let stats = get(server.port, "/api/v1/statistics").json();
    let memory = &stats["process"]["memory"];
    assert!(memory["source"].is_string(), "{stats}");
    assert!(memory["live_heap_bytes"].as_u64().unwrap() > 0, "{stats}");
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        assert!(memory["rss_bytes"].as_u64().unwrap() > 0, "{stats}");
        assert!(
            memory["peak_rss_bytes"].as_u64().unwrap() >= memory["rss_bytes"].as_u64().unwrap()
        );
    }
}

/// `GET /api/v1/statistics` and the MCP `statistics` tool carry the process memory bar: used,
/// limit (the `--memory-limit`), its source, the percentage and the segments.
#[test]
fn statistics_report_used_limit_and_percent() {
    let server = start(&["--graph", "modern", "--memory-limit", "4294967296", "--mcp"]);
    let stats = get(server.port, "/api/v1/statistics").json();
    let memory = &stats["process"]["memory"];
    assert_eq!(memory["limit_bytes"], 4_294_967_296u64, "{memory}");
    assert_eq!(memory["limit_source"], "configured", "{memory}");
    // The CLI installs the tracking allocator: the used figure is the live heap.
    assert_eq!(memory["used_tracked"], true, "{memory}");
    let used = memory["used_bytes"].as_u64().unwrap();
    assert!(used > 0, "{memory}");
    let percent = memory["used_percent"].as_f64().unwrap();
    assert!(
        (percent - used as f64 / 4_294_967_296f64 * 100.0).abs() < 0.1,
        "{memory}"
    );
    let names: Vec<&str> = memory["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.first(), Some(&"structure"), "{memory}");
    assert_eq!(names.last(), Some(&"other"), "{memory}");
    let mut mcp = McpClient::connect(server.port, &[]);
    let (error, text) = mcp.call("statistics", serde_json::json!({}));
    assert!(!error, "{text}");
    for key in [
        "\"used_bytes\"",
        "\"limit_bytes\":4294967296",
        "\"used_percent\"",
        "\"segments\"",
    ] {
        assert!(text.contains(key), "{key}: {text}");
    }
}

/// The start banner's memory row shows the process against its ceiling.
#[test]
fn the_start_banner_shows_the_ceiling_percentage() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", "modern", "--memory-limit", "4294967296"])
        .args(["--server", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("graphersal starts");
    let stderr = child.stderr.take().expect("stderr");
    let mut banner = Vec::new();
    let mut lines = BufReader::new(stderr).lines();
    for line in lines.by_ref() {
        let line = line.unwrap();
        let last = line.starts_with("  listening:");
        banner.push(line);
        if last {
            break;
        }
    }
    std::thread::spawn(move || lines.for_each(drop));
    let _ = child.kill();
    let _ = child.wait();
    let banner = banner.join("\n");
    assert!(
        banner.contains("process ") && banner.contains(" % of 4.0 GiB (configured)"),
        "{banner}"
    );
}

/// A store's model with `--server`: once a query loaded it, the process memory block of
/// `GET /api/v1/statistics` lists it with its estimated size, and has no AI Chat member without
/// `--ai`.
#[cfg(feature = "model2vec")]
#[test]
fn the_statistics_list_a_loaded_model_in_the_process_memory() {
    let store = store_with_a_tiny_model("m2v_mem");
    let server = start(&["--graph", store.to_str().unwrap()]);
    let r = execute(
        server.port,
        r#"g.v().has_label("software").embed("name").to_list().len()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let stats = get(server.port, "/api/v1/statistics").json();
    let models = stats["process"]["models"].as_array().expect("models");
    assert_eq!(models.len(), 1, "{stats}");
    assert_eq!(models[0]["name"], "acme/tiny");
    assert_eq!(models[0]["dimension"], 2);
    // 3 rows x 2 columns of f32 plus the tokenizer file.
    assert!(models[0]["bytes"].as_u64().unwrap() >= 24, "{stats}");
    assert!(stats["process"].get("ai_chat").is_none(), "{stats}");
    drop(server);
    let _ = std::fs::remove_dir_all(store.parent().unwrap());
}

/// The dev server runs with the tracking allocator: a loaded model's size in `process.models`
/// is the size measured at its load (`measured: true`, user decision 2026-11-04), the same
/// figure as the bar's `models` segment, which lists the model as its part.
#[cfg(feature = "model2vec")]
#[test]
fn the_statistics_show_the_measured_size_of_a_loaded_model() {
    let store = store_with_a_tiny_model("m2v_measured");
    let server = start(&["--graph", store.to_str().unwrap()]);
    let r = execute(
        server.port,
        r#"g.v().has_label("software").embed("name").to_list().len()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let stats = get(server.port, "/api/v1/statistics").json();
    let model = &stats["process"]["models"][0];
    assert_eq!(model["measured"], true, "{stats}");
    let bytes = model["bytes"].as_u64().unwrap();
    let segments = stats["process"]["memory"]["segments"].as_array().unwrap();
    let models = segments
        .iter()
        .find(|s| s["name"] == "models")
        .unwrap_or_else(|| panic!("a models segment: {stats}"));
    assert_eq!(models["bytes"].as_u64().unwrap(), bytes, "{stats}");
    assert_eq!(models["parts"][0]["name"], "embedding_model", "{stats}");
    assert_eq!(models["parts"][0]["detail"], model["model"], "{stats}");
    // The engine group: at least the DSL's registrations, counted by the tracking allocator.
    assert!(segments.iter().any(|s| s["name"] == "engine"), "{stats}");
    drop(server);
    let _ = std::fs::remove_dir_all(store.parent().unwrap());
}

/// The read-only serving mode opens no Store (the graph serves the database's models): a
/// loaded model is still listed in `process.models`, with the bar's measured size.
#[cfg(feature = "model2vec")]
#[test]
fn the_read_only_statistics_list_a_loaded_model_too() {
    let store = store_with_a_tiny_model("m2v_read_only");
    let server = start(&["--graph", store.to_str().unwrap(), "--read-only"]);
    let r = execute(
        server.port,
        r#"g.v().has_label("software").embed("name").to_list().len()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let stats = get(server.port, "/api/v1/statistics").json();
    let models = stats["process"]["models"].as_array().expect("models");
    assert_eq!(models.len(), 1, "{stats}");
    assert_eq!(models[0]["name"], "acme/tiny");
    assert_eq!(models[0]["dimension"], 2);
    let segments = stats["process"]["memory"]["segments"].as_array().unwrap();
    let bar = segments.iter().find(|s| s["name"] == "models").unwrap();
    assert_eq!(bar["bytes"], models[0]["bytes"], "{stats}");
    drop(server);
    let _ = std::fs::remove_dir_all(store.parent().unwrap());
}

/// Issue #12: `POST /api/v1/compression/estimate` and the MCP tool `estimate_compression` answer
/// the candidates and change nothing; the tool is a reading one, offered and allowed in
/// read-only mode.
#[test]
fn a_compression_estimate_over_http_and_mcp_changes_nothing() {
    let ui = ui_dir("compression-estimate");
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-read-only",
    ]);
    let port = server.port;
    let answer = post(
        port,
        "/api/v1/compression/estimate",
        r#"{"label": "person", "path": "name"}"#,
    )
    .json();
    assert!(answer["estimate"].is_object(), "{answer}");
    assert_eq!(answer["estimate"]["values_found"], 4);
    assert_eq!(
        answer["estimate"]["candidates"].as_array().unwrap().len(),
        10
    );
    assert_eq!(
        answer["estimate"]["warnings"][0]["code"],
        "nothing_qualifies"
    );
    let refused = post(
        port,
        "/api/v1/compression/estimate",
        r#"{"label": "person", "path": "a[0]"}"#,
    )
    .json();
    assert_eq!(
        refused["details"]["errors"][0]["field"], "path",
        "{refused}"
    );
    assert_eq!(get(port, "/api/v1/compression/estimate").status, 405);

    let mut mcp = McpClient::connect(port, &[]);
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "estimate_compression")
        .cloned()
        .expect("listed in read-only mode");
    assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
    let (error, text) = mcp.call(
        "estimate_compression",
        serde_json::json!({"label": "person", "path": "name", "min_bytes": 1}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("not changed"), "{text}");
    assert!(text.contains("\"values_found\":4"), "{text}");
    let (error, text) = mcp.call("estimate_compression", serde_json::json!({"path": "name"}));
    assert!(error, "{text}");
    assert!(text.contains("label"), "{text}");
    // The DSL function is allowed in read-only mode too: it reads data.
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.estimate_compression(#{label: "person", path: "name"}).values_found"#}),
    );
    assert!(!error && text.contains('4'), "{text}");
    assert_eq!(changes(port)["version"], 0, "nothing was committed");
    assert_eq!(
        get(port, "/api/v1/compression").json(),
        serde_json::json!([])
    );
}

/// GQL over HTTP runs on the dev server's session thread: the deepest nesting the parser accepts
/// answers, one level more is refused with GQLSTATUS 54001 (never a stack overflow), and the
/// rows keep the written column order.
#[test]
fn gql_runs_on_the_dev_server_session_thread() {
    let ui = ui_dir("basic");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    let nested = |n: usize| {
        format!(
            r#"g.gql("MATCH (p:person) WHERE {}p.age > 1{} RETURN p.name AS n, p.age AS a")"#,
            "(".repeat(n),
            ")".repeat(n)
        )
    };
    let body = serde_json::json!({ "script": nested(126), "options": {} });
    let answer = post(port, "/api/ui/execute", &body.to_string());
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(
        answer.body.contains(r#"{"n":"marko","a":29}"#),
        "{}",
        answer.body
    );
    let r = answer.json();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(
        r["execution"]["results"].as_array().unwrap().len(),
        4,
        "{r}"
    );
    let r = execute(port, &nested(127));
    assert_eq!(r["ok"], false, "{r}");
    assert!(diagnostic(&r).contains("54001"), "{r}");
    let ors = (0..510)
        .map(|i| format!("p.age = {i}"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let r = execute(
        port,
        &format!(r#"g.gql("MATCH (p:person) WHERE {ors} RETURN p.name AS n")"#),
    );
    assert_eq!(r["ok"], true, "{r}");
}

/// The MCP tool `gql`: rows as JSON objects in the written column order, parameters passed as
/// values (never spliced into the query), a GQL error with its GQLSTATUS and Help line, the
/// profile, offered and allowed in read-only mode; the examples resource has the GQL group.
#[test]
fn mcp_gql_tool_rows_params_errors_and_read_only() {
    let server = start(&["--graph", "modern", "--mcp", "--mcp-read-only"]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "gql")
        .cloned()
        .expect("listed in read-only mode");
    assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");

    // Rows in the written column order (not sorted: `who` before `friend` before `age`).
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (p:person)-[:knows]->(f:person) RETURN p.name AS who, f.name AS friend, f.age AS age ORDER BY age DESC"}),
    );
    assert!(!error, "{text}");
    assert!(text.starts_with("ok: 2 results"), "{text}");
    let at = |key: &str| text.find(key).unwrap_or_else(|| panic!("{key}: {text}"));
    assert!(
        at("\"who\"") < at("\"friend\"") && at("\"friend\"") < at("\"age\""),
        "{text}"
    );
    assert!(at("\"josh\"") < at("\"vadas\""), "{text}");

    // Parameters are values: a quote in one never reaches the query text.
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({
            "query": "MATCH (p:person) WHERE p.age > $min AND p.name <> $odd\nRETURN p.name AS name ORDER BY name",
            "params": {"min": 30, "odd": "x' OR 'a' = 'a"},
        }),
    );
    assert!(!error, "{text}");
    assert!(text.starts_with("ok: 2 results"), "{text}");
    assert!(
        text.contains("josh") && text.contains("peter") && !text.contains("marko"),
        "{text}"
    );
    // As a JSON string too, like run_saved_query.
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (p {name: $n}) RETURN p.age AS age", "params": "{\"n\": \"vadas\"}"}),
    );
    assert!(!error && text.contains("27"), "{text}");

    // max_rows bounds the rows.
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (v) RETURN v.name AS name", "max_rows": 2}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("note:"), "{text}");

    // A GQL error: GQLSTATUS and a Help line.
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (p:person) RETRUN p.name"}),
    );
    assert!(error, "{text}");
    assert!(
        text.contains("42001") && text.contains("Help: Did you mean RETURN?"),
        "{text}"
    );
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (p) RETURN p EXCEPT MATCH (q) RETURN q"}),
    );
    assert!(error && text.contains("not yet supported"), "{text}");
    let (error, text) = mcp.call("gql", serde_json::json!({"params": {}}));
    assert!(
        error && text.contains("missing argument \"query\""),
        "{text}"
    );
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (p) RETURN p", "params": [1]}),
    );
    assert!(error && text.contains("JSON object"), "{text}");

    // The profile: the Gremlin plan the query runs as.
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (p:person) WHERE p.age > 30 RETURN p.name AS name", "profile": true}),
    );
    assert!(!error && text.contains("gql:project"), "{text}");
    assert_eq!(changes(port)["version"], 0, "nothing was committed");

    // The embedded playground's examples carry the GQL group.
    let answer = mcp.rpc(
        "resources/read",
        serde_json::json!({"uri": "graphersal://examples"}),
    );
    let examples = answer["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(examples.contains("g.gql("), "{examples}");
}

/// The gql tool writes by default (W41): an INSERT commits, the answer names the commit and the
/// change summary, and a failing write changes nothing; under `--mcp-read-only` the same write
/// is refused before it runs.
#[test]
fn mcp_gql_tool_writes_unless_read_only() {
    let server = start(&["--graph", "modern", "--mcp"]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "gql")
        .cloned()
        .expect("listed");
    assert_eq!(tool["annotations"]["readOnlyHint"], false, "{tool}");
    assert_eq!(tool["annotations"]["destructiveHint"], true, "{tool}");

    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({
            "query": "MATCH (p:person {name: $who}) INSERT (p)-[:likes]->(f:fruit {name: 'apple'}) RETURN f.name AS fruit",
            "params": {"who": "marko"},
        }),
    );
    assert!(!error, "{text}");
    assert!(
        text.starts_with("ok: 1 result")
            && text.contains("changed the data, committed as commit 1 (+1 vertex, +1 edge)")
            && text.contains("apple"),
        "{text}"
    );
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "INSERT (:tag {n: 1}), (:tag {n: 2})"}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("(+2 vertices)"), "{text}");
    // The last row fails: nothing of the query is kept.
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "FOR x IN [1, 0] INSERT (:tag {n: 1 / x})"}),
    );
    assert!(error && text.contains("the graph is unchanged"), "{text}");
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (t:tag) RETURN count(t) AS tags"}),
    );
    assert!(!error && text.contains("2"), "{text}");
    assert_eq!(changes(port)["version"], 2, "two commits");
    drop(server);

    let server = start(&["--graph", "modern", "--mcp", "--mcp-read-only"]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call("gql", serde_json::json!({"query": "INSERT (:tag {n: 1})"}));
    assert!(
        error && text.contains("Permission denied for 'gql:insert_node'"),
        "{text}"
    );
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (t:tag) RETURN count(t) AS tags"}),
    );
    assert!(!error && text.contains("\"tags\":0"), "{text}");
    assert_eq!(changes(port)["version"], 0, "nothing was committed");
}

/// A GQL MERGE through the gql tool (3e): the first call creates and its answer carries the
/// change summary; the second only matches, so it changes nothing and the answer reports no
/// change and no commit.
#[test]
fn mcp_gql_merge_reports_a_change_only_when_it_creates() {
    let server = start(&["--graph", "modern", "--mcp"]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let query =
        serde_json::json!({"query": "MERGE (c:city {name: 'Berlin'}) RETURN c.name AS name"});
    let (error, text) = mcp.call("gql", query.clone());
    assert!(!error, "{text}");
    assert!(
        text.contains("changed the data, committed as commit 1 (+1 vertex)")
            && text.contains("Berlin"),
        "{text}"
    );
    let (error, text) = mcp.call("gql", query);
    assert!(
        !error && text.starts_with("ok: 1 result") && text.contains("Berlin"),
        "{text}"
    );
    assert!(
        !text.contains("committed") && !text.contains("vertex"),
        "{text}"
    );
    assert_eq!(
        changes(port)["version"],
        1,
        "the matching MERGE commits nothing"
    );
}

#[test]
fn an_args_file_starts_the_server_and_its_mcp_notes_reach_initialize() {
    let ui = ui_dir("argsfile");
    let base = ui.parent().unwrap().to_path_buf();
    std::fs::write(base.join("notes.md"), "Prefer GQL. Persons are staff.\n").unwrap();
    let file = base.join("args.json");
    std::fs::write(
        &file,
        r#"{"_note": "port 8080 is replaced by the command line", "graph": "modern",
            "ui-dir": "ui", "mcp": true, "mcp-instructions": "notes.md", "port": 8080}"#,
    )
    .unwrap();
    let server = start(&["--args-file", file.to_str().unwrap()]);
    let answer = mcp_post(
        server.port,
        &[],
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
    );
    assert_eq!(answer.status, 200, "{}", answer.body);
    let text = answer.json()["result"]["instructions"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.starts_with("Graphersal dev server"), "{text}");
    assert!(
        text.ends_with(
            "Notes from the operator of this server about this graph:\n\nPrefer GQL. Persons are staff."
        ),
        "{text}"
    );
    assert_eq!(text.matches("Persons are staff").count(), 1);
    // The file's ui-dir (relative to the file) is served.
    assert!(get(server.port, "/").body.contains("<title>ui</title>"));
}

#[test]
fn a_broken_args_file_is_a_usage_error() {
    let dir = std::env::temp_dir().join(format!("graphersal_args_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bad.json");
    std::fs::write(&file, r#"{"sever": true}"#).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .arg(format!("@{}", file.display()))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("did you mean \"server\"?"), "{err}");
    assert!(err.contains("graphersal --help"), "{err}");
    assert!(out.stdout.is_empty());
}

/// Starts a server with `--mcp` and `extra` flags on an empty graph and fills it with 500
/// `item` vertices (`n` 0..499, a 100-character `pad`).
fn items_server(name: &str, extra: &[&str]) -> (DevServer, McpClient) {
    let ui = ui_dir(name);
    let mut args = vec![
        "--graph",
        "empty",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--mcp",
    ];
    args.extend_from_slice(extra);
    let server = start(&args);
    let mut mcp = McpClient::connect(server.port, &[]);
    let script = format!(
        r#"for i in 0..500 {{ g.add_v("item").property("n", i).property("pad", "{}").iterate(); }}"#,
        "p".repeat(100)
    );
    let (error, text) = mcp.call("query", serde_json::json!({ "script": script }));
    assert!(!error, "{text}");
    (server, mcp)
}

/// The JSON line of a query answer (the line after the status), parsed.
fn answer_json(text: &str) -> Value {
    let line = text
        .lines()
        .find(|l| l.starts_with('[') || l.starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON line: {text}"));
    serde_json::from_str(line).unwrap_or_else(|err| panic!("invalid JSON ({err}): {text}"))
}

/// The `next page offset N` of a query answer's note.
fn next_offset(text: &str) -> Option<usize> {
    let (_, rest) = text.split_once("next page offset ")?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// MCP answers are compact JSON (no indentation), a result list larger than the answer limit
/// (`--mcp-max-chars`) keeps whole results only, so the JSON stays valid, and a note names the
/// results shown and the next page's offset; paging with `offset` returns every result once.
#[test]
fn mcp_answers_are_compact_and_cut_at_whole_results() {
    let (server, mut mcp) = items_server("mcp_compact", &["--mcp-max-chars", "5000"]);
    let (error, info) = mcp.call("graph_info", serde_json::json!({}));
    assert!(!error, "{info}");
    assert!(!info.contains('\n'), "compact: {info}");
    assert_eq!(answer_json(&info)["answer_limit_chars"], 5000, "{info}");

    let script = r#"g.v().has_label("item").order().by("n").project("n", "pad").by("n").by("pad")"#;
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": script, "max_rows": 500}),
    );
    assert!(!error, "{text}");
    assert!(text.chars().count() <= 5000, "{}", text.chars().count());
    assert!(text.starts_with("ok: 500 results"), "{text}");
    assert!(!text.contains("\n "), "no indentation: {text}");
    let rows = answer_json(&text);
    let kept = rows.as_array().unwrap().len();
    assert!(kept > 10 && kept < 500, "{kept}");
    assert_eq!(rows[0], serde_json::json!({"n": 0, "pad": "p".repeat(100)}));
    assert!(
        text.contains(&format!(
            "note: shown results 1-{kept} of 500, cut at a whole result"
        )),
        "{text}"
    );
    assert_eq!(next_offset(&text), Some(kept), "{text}");

    // Paging: every result exactly once, in order.
    let mut seen = Vec::new();
    let mut offset = Some(0);
    let mut pages = 0;
    while let Some(at) = offset {
        let (error, text) = mcp.call(
            "query",
            serde_json::json!({"script": script, "max_rows": 500, "offset": at}),
        );
        assert!(!error, "{text}");
        assert!(text.chars().count() <= 5000, "{text}");
        for row in answer_json(&text).as_array().unwrap() {
            seen.push(row["n"].as_u64().unwrap());
        }
        offset = next_offset(&text);
        pages += 1;
        assert!(pages < 100, "paging does not end");
    }
    assert_eq!(seen, (0..500).collect::<Vec<u64>>());

    // max_rows pages too, and past the end a note says so.
    let names = r#"g.v().has_label("item").order().by("n").values("n")"#;
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": names, "max_rows": 30, "offset": 450}),
    );
    assert!(!error, "{text}");
    assert_eq!(
        answer_json(&text),
        serde_json::json!((450..480).collect::<Vec<_>>())
    );
    assert!(
        text.contains("shown results 451-480 of 500 (max_rows sets the page size)"),
        "{text}"
    );
    assert_eq!(next_offset(&text), Some(480));
    let (_, text) = mcp.call(
        "query",
        serde_json::json!({"script": names, "max_rows": 30, "offset": 480}),
    );
    assert!(
        text.contains("shown results 481-500 of 500; no more results"),
        "{text}"
    );
    assert_eq!(next_offset(&text), None, "{text}");
    let (_, text) = mcp.call("query", serde_json::json!({"script": names, "offset": 900}));
    assert_eq!(answer_json(&text), serde_json::json!([]), "{text}");
    assert!(
        text.contains("offset 900 is past the last result (500 in all)"),
        "{text}"
    );
    let (error, text) = mcp.call("query", serde_json::json!({"script": names, "offset": -1}));
    assert!(error && text.contains("\"offset\""), "{text}");

    // GQL rows page the same way, keeping the column order.
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (i:item) RETURN i.n AS n, i.pad AS a ORDER BY n", "max_rows": 500, "offset": 100}),
    );
    assert!(!error, "{text}");
    assert!(text.contains(r#"[{"n":100,"a":"ppp"#), "{text}");
    let kept = answer_json(&text).as_array().unwrap().len();
    assert_eq!(next_offset(&text), Some(100 + kept), "{text}");

    // One result longer than the limit is left out with a note; a single value keeps whole
    // items.
    let (_, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.v().has_label("item").group().by("n").by("pad")"#, "max_items": 500}),
    );
    assert!(text.starts_with("ok: 1 result"), "{text}");
    assert!(
        text.contains("the result at offset 0 alone is longer than the answer limit of 5000"),
        "{text}"
    );
    let (_, text) = mcp.call(
        "query",
        serde_json::json!({"script": r#"g.v().has_label("item").group().by("n").by("pad").next()"#, "max_items": 500}),
    );
    let entries = answer_json(&text);
    assert!(entries.as_object().unwrap().len() < 500, "{text}");
    assert!(text.contains("entries of the result"), "{text}");
    assert!(text.chars().count() <= 5000);
    drop(server);
}

/// `max_items` is in the tool schemas and bounds nested lists, with a note when it cut one.
#[test]
fn mcp_max_items_is_offered_and_its_cut_is_noted() {
    let ui = ui_dir("mcp_items");
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--mcp",
    ]);
    let mut mcp = McpClient::connect(server.port, &[]);
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    for name in ["query", "gql", "run_saved_query"] {
        let tool = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap();
        for key in ["offset", "max_rows", "max_items"] {
            assert!(
                tool["inputSchema"]["properties"][key].is_object(),
                "{name} {key}"
            );
        }
    }
    let script = "let xs = []; for i in 0..250 { xs.push(i); } [xs]";
    let (error, text) = mcp.call("query", serde_json::json!({ "script": script }));
    assert!(!error, "{text}");
    let row = &answer_json(&text)[0];
    assert_eq!(row.as_array().unwrap().len(), 101, "{text}");
    assert_eq!(row[100], "… 150 more", "{text}");
    assert!(
        text.contains("note: nested lists and maps longer than max_items (100) were cut"),
        "{text}"
    );
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({ "script": script, "max_items": 300 }),
    );
    assert!(!error, "{text}");
    assert_eq!(answer_json(&text)[0].as_array().unwrap().len(), 250);
    assert!(!text.contains("note:"), "{text}");
    drop(server);
}

/// A saved query's own tool (`--mcp-query-tools`) and run_saved_query page like `query`.
#[test]
fn mcp_saved_query_tools_page() {
    let (server, mut mcp) = items_server("mcp_query_paging", &["--mcp-query-tools"]);
    let spec = r#"{"name": "items", "body": "fn items() { g.v().has_label(\"item\").order().by(\"n\").values(\"n\") }"}"#;
    assert!(post(server.port, "/api/v1/queries/define", spec).json()["query"].is_object());
    let tools = mcp.rpc("tools/list", serde_json::json!({}));
    let own = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "items")
        .unwrap()
        .clone();
    // The paging parameters are not listed (saved_query_tools.paging_params lists them), but a
    // call may pass them.
    assert!(
        own["inputSchema"]["properties"]["offset"].is_null(),
        "{own}"
    );
    let (error, text) = mcp.call("items", serde_json::json!({"offset": 490, "max_rows": 5}));
    assert!(!error, "{text}");
    assert!(text.starts_with("call: g.query(\"items\""), "{text}");
    assert_eq!(
        answer_json(&text),
        serde_json::json!([490, 491, 492, 493, 494])
    );
    assert_eq!(next_offset(&text), Some(495), "{text}");
    let (error, text) = mcp.call(
        "run_saved_query",
        serde_json::json!({"name": "items", "offset": 495}),
    );
    assert!(!error, "{text}");
    assert_eq!(
        answer_json(&text),
        serde_json::json!([495, 496, 497, 498, 499])
    );
    assert!(text.contains("no more results"), "{text}");
    drop(server);
}

/// `--mcp-max-chars` needs `--mcp` and at least 1000 characters.
#[test]
fn mcp_max_chars_is_checked() {
    for args in [
        &["--server", "--mcp", "--mcp-max-chars", "999"][..],
        &["--server", "--mcp", "--mcp-max-chars", "x"][..],
        &["--server", "--mcp-max-chars", "5000"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("--mcp-max-chars"), "{err}");
    }
}

/// The workload statistics of a store's graph count the page's and the agent's queries under
/// their channels (`playground`, `mcp`), never the page's own drawing; `GET /api/v1/workload` and
/// the MCP tool `workload_statistics` show them.
#[test]
fn workload_statistics_count_queries_per_channel() {
    let ui = ui_dir("workload");
    let data = ui.parent().unwrap().join("workload-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
    ]);
    let port = server.port;
    let r = execute(
        port,
        r#"g.add_v("person").property("name", "ann").iterate()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let view = get(port, "/api/ui/graph-view");
    assert_eq!(view.status, 200, "{}", view.body);
    let mut mcp = McpClient::connect(port, &[]);
    let (error, _) = mcp.call(
        "query",
        serde_json::json!({"script": "g.v().has_label(\"person\").values(\"name\").to_list()"}),
    );
    assert!(!error);
    let report = get(port, "/api/v1/workload").json();
    assert_eq!(report["level"], "persisted", "{report}");
    let queries = report["queries"].as_array().unwrap();
    let channel_of = |prefix: &str| {
        queries
            .iter()
            .find(|q| q["query"].as_str().unwrap_or("").starts_with(prefix))
            .map(|q| q["channel"].as_str().unwrap_or("").to_string())
    };
    assert_eq!(
        channel_of("add_v").as_deref(),
        Some("playground"),
        "{report}"
    );
    assert_eq!(channel_of("v(").as_deref(), Some("mcp"), "{report}");
    // Only the two queries: the graph view and the MCP tool's own reads are not counted.
    assert_eq!(queries.len(), 2, "{report}");
    let (error, text) = mcp.call("workload_statistics", serde_json::json!({"max_rows": 1}));
    assert!(!error, "{text}");
    assert!(text.contains("\"queries_omitted\":1"), "{text}");
    assert!(text.contains("\"channel\":\"mcp\"") || text.contains("\"channel\":\"playground\""));
}

/// `GET /api/v1/workload?history=minutes` and the MCP tool's `history` add every row's buckets
/// (chart data); an unknown tier is a 422 / a tool error naming the tiers.
#[test]
fn workload_history_over_http_and_mcp() {
    let ui = ui_dir("workload-history");
    let data = ui.parent().unwrap().join("workload-history-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
    ]);
    let port = server.port;
    let r = execute(port, r#"g.add_v("person").iterate()"#);
    assert_eq!(r["ok"], true, "{r}");
    let report = get(port, "/api/v1/workload?history=minutes").json();
    assert_eq!(report["history_tier"], "minutes", "{report}");
    let history = report["queries"][0]["history"].as_array().unwrap();
    assert_eq!(history[0]["count"], 1, "{report}");
    let bad = get(port, "/api/v1/workload?history=weeks");
    assert_eq!(bad.status, 400, "{}", bad.body);
    assert!(bad.body.contains("minutes"), "{}", bad.body);
    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call(
        "workload_statistics",
        serde_json::json!({"history": "hours"}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("\"history_tier\":\"hours\""), "{text}");
    let (error, text) = mcp.call(
        "workload_statistics",
        serde_json::json!({"history": "weeks"}),
    );
    assert!(error, "{text}");
}

/// The scheduled jobs over HTTP (`/api/v1/jobs*`, `graphersal_session::jobs`): define with field
/// errors, a backup job (the dev server's user may write files), switch, run now, history, a
/// system job's schedule, drop.
#[test]
fn scheduled_jobs_over_http() {
    let ui = ui_dir("jobs");
    let data = ui.parent().unwrap().join("jobs-data");
    let backups = ui.parent().unwrap().join("jobs-backups");
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&backups);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
        "--mcp-read-only",
    ]);
    let port = server.port;
    let spec = serde_json::json!({
        "name": "nightly_backup", "schedule": "0 2 * * *", "action": "backup",
        "path": backups.to_str().unwrap(),
    });
    let defined = post(port, "/api/v1/jobs/define", &spec.to_string()).json();
    assert!(defined["job"].is_object(), "{defined}");
    assert_eq!(
        defined["job"]["effects"][0]["action"], "Create",
        "{defined}"
    );
    // Defining a job is a commit: the change feed records it.
    assert_eq!(changes(port)["commit_seq"], 1);
    let refused = post(
        port,
        "/api/v1/jobs/define",
        r#"{"name": "x", "schedule": "every day", "action": "checkpoint"}"#,
    );
    assert_eq!(refused.status, 400);
    assert_eq!(refused.json()["details"]["errors"][0]["field"], "schedule");
    let ran = post(port, "/api/v1/jobs/run", r#"{"name": "nightly_backup"}"#).json();
    assert!(ran["last"]["error"].is_null(), "{ran}");
    assert!(backups.join("GRAPH").exists() || backups.read_dir().unwrap().next().is_some());
    let history = get(port, "/api/v1/jobs/history?name=nightly_backup&tier=hours").json();
    assert_eq!(history["buckets"][0]["count"], 1, "{history}");
    let off = post(
        port,
        "/api/v1/jobs/enable",
        r#"{"name": "nightly_backup", "enabled": false}"#,
    )
    .json();
    assert_eq!(off["enabled"], false, "{off}");
    let compact = post(
        port,
        "/api/v1/jobs/schedule",
        r#"{"name": "compact", "schedule": "15 4 * * *"}"#,
    )
    .json();
    assert_eq!(compact["schedule"], "15 4 * * *", "{compact}");
    let listed = get(port, "/api/v1/jobs").json();
    let names: Vec<&str> = listed["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["stats_flush", "compact", "nightly_backup"],
        "{listed}"
    );
    let unknown = post(port, "/api/v1/jobs/run", r#"{"name": "nowhere"}"#);
    assert_eq!(unknown.status, 422, "{}", unknown.body);
    assert_eq!(
        post(port, "/api/v1/jobs/drop", r#"{"name": "nightly_backup"}"#).json()["dropped"],
        true
    );
    assert_eq!(get(port, "/api/v1/jobs/define").status, 405);
    let _ = std::fs::remove_dir_all(&backups);
}

/// Issue #26: while a job runs, every other request is answered; the job's limits still apply, it
/// does not overlap itself and store operations that would disturb it are refused.
#[test]
fn a_running_job_holds_up_no_other_request() {
    let ui = ui_dir("job-off-session");
    let data = ui.parent().unwrap().join("job-off-session-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg, "--create-store"]);
    let port = server.port;
    let execute = |script: &str| {
        post(
            port,
            "/api/ui/execute",
            &serde_json::json!({ "script": script }).to_string(),
        )
        .json()
    };
    let running = |name: &str| {
        let jobs = get(port, "/api/v1/jobs").json();
        jobs["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["name"] == name)
            .unwrap()["running"]
            .as_bool()
            .unwrap()
    };
    // Reads until its timeout stops it: well over what the requests below take.
    assert_eq!(
        execute(
            r#"g.add_v("person").iterate();
               g.define_query(#{name: "slow", body: "fn slow() { let n = 0; for i in 0..100000000 { n += g.v().count().next(); } n }"})"#
        )["ok"],
        true
    );
    let spec = serde_json::json!({
        "name": "slow_job", "schedule": "0 3 1 1 *", "action": "query", "query": "slow",
        "timeout_ms": 3000,
    });
    assert_eq!(
        post(port, "/api/v1/jobs/define", &spec.to_string()).json()["job"]["running"],
        false
    );

    let runner =
        std::thread::spawn(move || post(port, "/api/v1/jobs/run", r#"{"name": "slow_job"}"#));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !running("slow_job") {
        assert!(
            std::time::Instant::now() < deadline,
            "the job never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Long enough for the run to hold what it holds.
    std::thread::sleep(std::time::Duration::from_millis(200));

    // A script run, a write and a panel are all answered during the run.
    assert_eq!(execute("1 + 1")["ok"], true);
    assert_eq!(execute(r#"g.add_v("person").iterate()"#)["ok"], true);
    assert_eq!(get(port, "/api/v1/statistics").status, 200);
    // No overlap, and no store operation that would disturb the run.
    let again = post(port, "/api/v1/jobs/run", r#"{"name": "slow_job"}"#);
    assert_eq!(again.status, 422);
    assert!(again.json()["detail"].as_str().unwrap().contains("running"));
    let checkpoint = post(port, "/api/v1/store/checkpoint", r#"{"name": ""}"#);
    assert_eq!(checkpoint.status, 409);
    assert!(
        checkpoint.json()["detail"]
            .as_str()
            .unwrap()
            .contains("slow_job")
    );
    assert!(running("slow_job"), "everything above came during the run");

    // The caller of `jobs/run` waited for the run, whose timeout stopped it.
    let ran = runner.join().unwrap().json();
    assert_eq!(ran["running"], false, "{ran}");
    let error = ran["last"]["error"].as_str().unwrap();
    assert!(error.contains("evaluationTimeout"), "{error}");
    assert!(
        ran["last"]["duration_us"].as_u64().unwrap() >= 3_000_000,
        "{ran}"
    );
    let history = get(port, "/api/v1/jobs/history?name=slow_job&tier=hours").json();
    assert_eq!(history["buckets"][0]["count"], 1, "{history}");
    assert_eq!(history["buckets"][0]["failed"], 1, "{history}");
    assert_eq!(
        post(port, "/api/v1/store/checkpoint", r#"{"name": ""}"#).status,
        200
    );

    // A job's commit, made away from the session, reaches the change feed.
    let before = get(port, "/api/v1/changes").json();
    assert_eq!(
        execute(
            r#"g.define_query(#{name: "grow", body: "fn grow() { g.add_v(\"grown\").iterate(); 1 }"})"#
        )["ok"],
        true
    );
    let spec = serde_json::json!({
        "name": "grow_job", "schedule": "0 3 1 1 *", "action": "query", "query": "grow",
    });
    assert_eq!(
        post(port, "/api/v1/jobs/define", &spec.to_string()).json()["job"]["running"],
        false
    );
    let defined = get(port, "/api/v1/changes").json();
    assert!(defined["commit_seq"].as_u64() > before["commit_seq"].as_u64());
    let ran = post(port, "/api/v1/jobs/run", r#"{"name": "grow_job"}"#).json();
    assert!(ran["last"]["error"].is_null(), "{ran}");
    let after = get(port, "/api/v1/changes").json();
    assert_eq!(
        after["commit_seq"].as_u64().unwrap(),
        defined["commit_seq"].as_u64().unwrap() + 1,
        "{after}"
    );
    assert_eq!(
        execute(r#"g.v().has_label("grown").count().next()"#)["ok"],
        true
    );
}

/// The storage advisor over HTTP (`/api/v1/advise*`) and MCP (`advise`): a key filtered often is
/// advised an index; applying the recommendation by its id creates it, and the advice is gone.
#[test]
fn storage_advice_over_http_and_mcp() {
    let ui = ui_dir("advise");
    let data = ui.parent().unwrap().join("advise-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
        "--mcp-read-only",
    ]);
    let port = server.port;
    for name in ["ann", "bob", "cid"] {
        let r = execute(
            port,
            &format!(r#"g.add_v("person").property("name", "{name}").iterate()"#),
        );
        assert_eq!(r["ok"], true, "{r}");
        let r = execute(
            port,
            &format!(r#"g.v().has_label("person").has("name", "{name}").count().next()"#),
        );
        assert_eq!(r["ok"], true, "{r}");
    }
    let spec = r#"{"everything": true}"#;
    let advice = post(port, "/api/v1/advise", spec).json();
    assert!(advice["advice"].is_object(), "{advice}");
    let id = "create_index:vertex:person:name";
    assert!(
        advice["advice"]["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == id),
        "{advice}"
    );
    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call("advise", serde_json::json!({"everything": true}));
    assert!(!error, "{text}");
    assert!(text.contains(id), "{text}");
    let applied = post(
        port,
        "/api/v1/advise/apply",
        &serde_json::json!({"id": id, "spec": {"everything": true}}).to_string(),
    )
    .json();
    assert_eq!(applied["id"], id, "{applied}");
    assert_eq!(get(port, "/api/v1/graph").json()["property_indexes"], 1);
    let again = post(port, "/api/v1/advise", spec).json();
    assert!(
        !again["advice"]["recommendations"].to_string().contains(id),
        "{again}"
    );
    assert_eq!(post(port, "/api/v1/advise/apply", "{}").status, 400);
    assert_eq!(get(port, "/api/v1/advise").status, 405);
    // The applied recommendation reports its outcome; a dismissal hides one and Restore lists
    // it again.
    assert_eq!(again["advice"]["applied"][0]["id"], id, "{again}");
    let drop_id = "drop_index:person_name";
    let dismissed = post(
        port,
        "/api/v1/advise/dismiss",
        &serde_json::json!({"id": drop_id, "days": 7}).to_string(),
    )
    .json();
    assert_eq!(dismissed, serde_json::json!({}), "{dismissed}");
    let hidden = post(port, "/api/v1/advise", spec).json();
    assert_eq!(hidden["advice"]["dismissed"][0]["id"], drop_id, "{hidden}");
    let restored = post(
        port,
        "/api/v1/advise/restore",
        &serde_json::json!({"id": drop_id}).to_string(),
    )
    .json();
    assert_eq!(restored, serde_json::json!({}));
    assert_eq!(post(port, "/api/v1/advise/dismiss", "{}").status, 400);
}

/// Several recommendations at once (stage V1b): `/api/v1/advise/apply` with `ids` and the MCP
/// tool `apply_recommendations` apply a pick in one commit, all or nothing; the read-only MCP
/// mode does not offer the tool.
#[test]
fn several_recommendations_are_applied_at_once_over_http_and_mcp() {
    let ui = ui_dir("advise-many");
    let data = ui.parent().unwrap().join("advise-many-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
    ]);
    let port = server.port;
    let r = execute(
        port,
        r#"for i in 0..200 { g.add_v("file").property("kind", if i % 2 == 0 { "doc" } else { "img" }).property("size", i % 3).property("owner", "user-" + (i % 4)).iterate(); }"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let spec = serde_json::json!({"everything": true});
    let advice = post(port, "/api/v1/advise", &spec.to_string()).json();
    let group = advice["advice"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["key"] == "add_compression:dedup")
        .cloned()
        .unwrap_or_else(|| panic!("{advice}"));
    let ids: Vec<String> = group["ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_string())
        .collect();
    assert!(ids.len() >= 3, "{group}");
    // HTTP: the first two, one commit.
    let applied = post(
        port,
        "/api/v1/advise/apply",
        &serde_json::json!({"ids": &ids[..2], "spec": spec}).to_string(),
    )
    .json();
    assert!(applied["applied"].is_array(), "{applied}");
    assert_eq!(applied["applied"].as_array().unwrap().len(), 2);
    assert_eq!(get(port, "/api/v1/graph").json()["compression_rules"], 2);
    assert_eq!(
        post(port, "/api/v1/advise/apply", r#"{"ids": "x"}"#).status,
        400
    );
    // MCP: the rest, plus an id no longer advised: nothing applied.
    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call(
        "apply_recommendations",
        serde_json::json!({"ids": [&ids[0], &ids[2]], "everything": true}),
    );
    assert!(error, "{text}");
    assert!(text.contains("not advised any more"), "{text}");
    assert_eq!(get(port, "/api/v1/graph").json()["compression_rules"], 2);
    let (error, text) = mcp.call(
        "apply_recommendations",
        serde_json::json!({"ids": &ids[2..], "everything": true}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("Applied in one commit"), "{text}");
    assert_eq!(
        get(port, "/api/v1/graph").json()["compression_rules"],
        ids.len()
    );
    let (error, text) = mcp.call("apply_recommendations", serde_json::json!({}));
    assert!(error, "{text}");
    drop(server);
    // Read-only MCP: no such tool.
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--mcp",
        "--mcp-read-only",
    ]);
    let mut mcp = McpClient::connect(server.port, &[]);
    assert!(
        !mcp.tool_names()
            .iter()
            .any(|n| n == "apply_recommendations"),
        "{:?}",
        mcp.tool_names()
    );
}

/// The OpenAPI descriptions (`openapi.json`, `openapi-admin.json`: public; `openapi-ui.json`:
/// UI-internal, not a public API) are answered with the binary's version (`openapi.json` at `/openapi.json` and
/// `/api/openapi.json`), carry the same version in the files, describe together every route of
/// the router (read from its source), and every operation they describe is routed.
#[test]
fn the_openapi_description_matches_the_router() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    // The union of the three files (graphersal-serve's tests check that each path is in one).
    let mut file = serde_json::json!({ "paths": {} });
    for name in ["openapi.json", "openapi-admin.json", "openapi-ui.json"] {
        let spec: Value = serde_json::from_str(
            &std::fs::read_to_string(manifest.join("../graphersal-serve").join(name)).unwrap(),
        )
        .unwrap();
        assert_eq!(spec["info"]["version"], env!("CARGO_PKG_VERSION"), "{name}");
        // Only the UI-internal file is not a public API; the two public files are.
        let experimental = name == "openapi-ui.json";
        assert_eq!(
            spec["info"].get("x-experimental").and_then(Value::as_bool),
            experimental.then_some(true),
            "{name}"
        );
        assert_eq!(
            spec["info"]["title"]
                .as_str()
                .unwrap()
                .contains("NOT A PUBLIC API"),
            experimental,
            "{name}"
        );
        for (path, item) in spec["paths"].as_object().unwrap() {
            file["paths"][path] = item.clone();
        }
    }
    // A route `/api/<endpoint>` is described under its versioned path (`/api/v1/` or
    // `/api/ui/`: the class table decides which); only `info` is unversioned.
    let described = |method: &str, path: &str| {
        let endpoint = path.strip_prefix("/api/").unwrap_or(path);
        ["/api/v1/", "/api/ui/", "/api/"].iter().any(|prefix| {
            file["paths"][format!("{prefix}{endpoint}")]
                .get(method)
                .is_some()
        })
    };

    // Every route of the router's source is described.
    let mut routes: Vec<(String, String)> = Vec::new();
    for source in [
        "../graphersal-serve/src/api/mod.rs",
        "../graphersal-serve/src/api/store.rs",
    ] {
        let text = std::fs::read_to_string(manifest.join(source)).unwrap();
        for line in text.lines() {
            let line = line.trim();
            for method in ["Get", "Post", "Delete"] {
                let start = format!("(Method::{method}, \"");
                if let Some(rest) = line.strip_prefix(start.as_str())
                    && let Some(endpoint) = rest.split('"').next()
                {
                    routes.push((method.to_lowercase(), format!("/api/{endpoint}")));
                }
            }
        }
    }
    for endpoint in ["layout", "layout/step", "layout/cancel"] {
        routes.push(("post".into(), format!("/api/{endpoint}")));
    }
    assert!(routes.len() > 80, "{routes:?}");
    let missing: Vec<_> = routes
        .iter()
        .filter(|(method, path)| !described(method, path))
        .collect();
    assert!(
        missing.is_empty(),
        "routes the description lacks: {missing:?}"
    );

    // Every described operation is routed (never "unknown endpoint" nor a wrong method).
    let ui = ui_dir("openapi");
    let data = ui.parent().unwrap().join("openapi-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
    ]);
    let port = server.port;
    let served = get(port, "/openapi.json");
    assert_eq!(served.status, 200);
    assert_eq!(served.json()["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(get(port, "/api/v1/openapi.json").json(), served.json());
    // The unversioned aliases are gone (0.12.0): `endpoint_moved` naming the versioned path.
    let old = get(port, &format!("/api/{}", "statistics"));
    assert_eq!(old.status, 404, "{}", old.body);
    assert_eq!(old.json()["code"], 9, "{}", old.body);
    assert!(old.body.contains("/api/v1/statistics"), "{}", old.body);
    assert_eq!(get(port, "/api/info").status, 200);
    for (path, item) in file["paths"].as_object().unwrap() {
        for method in item.as_object().unwrap().keys() {
            let url = path.replace("{id}", "nowhere");
            let answer = request(
                port,
                &method.to_uppercase(),
                &url,
                (method != "get").then_some("{}"),
                &[
                    "Content-Type: application/json",
                    "X-Graphersal-Client: openapi-test",
                ],
            );
            assert!(
                !answer.body.contains("unknown endpoint") && answer.status != 405,
                "{method} {path}: {} {}",
                answer.status,
                answer.body
            );
        }
    }
    let _ = std::fs::remove_dir_all(&data);
}

/// Sends a request and does not wait for the answer (a query that runs until it is cancelled
/// or the process stops).
fn send_only(port: u16, script: &str) -> TcpStream {
    let body = serde_json::json!({ "script": script }).to_string();
    let mut stream = connect(port).unwrap();
    let head = format!(
        "POST /api/ui/execute HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nX-Graphersal-Client: stopper\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream
}

/// Waits up to `seconds` for `child` to exit.
fn exit_within(child: &mut Child, seconds: u64) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(exit) = child.try_wait().unwrap() {
            return exit;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the server did not stop within {seconds} s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `/healthz` and `/readyz`: 200 with a tiny JSON body under any `Host` (a Kubernetes probe
/// names the pod IP) in loopback and network mode, `HEAD` without a body, other methods 405;
/// both answer while a query holds the session (they never wait for it).
#[test]
fn health_endpoints_answer_any_host_and_while_a_query_runs() {
    if skip_on_ci("timing") {
        return;
    }
    let ui = ui_dir("health");
    let server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port;
    for host in [
        format!("Host: 127.0.0.1:{port}"),
        "Host: 10.1.2.3:8080".to_string(),
        "Host: evil.example.com".to_string(),
    ] {
        let live = request(port, "GET", "/healthz", None, &[host.as_str()]);
        assert_eq!(live.status, 200, "{host}: {}", live.body);
        assert_eq!(live.json(), serde_json::json!({"status": "ok"}));
        assert!(
            live.headers
                .to_ascii_lowercase()
                .contains("content-type: application/json"),
            "{}",
            live.headers
        );
        let ready = request(port, "GET", "/readyz?x=1", None, &[host.as_str()]);
        assert_eq!(ready.status, 200, "{host}: {}", ready.body);
        assert_eq!(ready.json(), serde_json::json!({"status": "ready"}));
    }
    // The API itself keeps its Host check.
    let refused = request(port, "GET", "/api/info", None, &["Host: 10.1.2.3:8080"]);
    assert_eq!(refused.status, 403);
    for path in ["/healthz", "/readyz"] {
        let head = request(port, "HEAD", path, None, &[]);
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty(), "{}", head.body);
        assert_eq!(request(port, "POST", path, Some("{}"), &[JSON]).status, 405);
    }
    // A query that runs until it is cancelled holds the session thread.
    let _running = send_only(port, "let n = 0; loop { n += 1; }");
    std::thread::sleep(Duration::from_millis(300));
    let started = std::time::Instant::now();
    assert_eq!(get(port, "/healthz").status, 200);
    assert_eq!(get(port, "/readyz").status, 200);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(page_stop(port, "stopper", None));

    // Network mode: any name, too.
    let (network, _, _) = start_on_host(&["--host", "0.0.0.0", "--port", "0"]);
    for host in ["Host: 10.1.2.3:8080", "Host: db.internal.example.com:8080"] {
        assert_eq!(
            request(network.port, "GET", "/healthz", None, &[host]).status,
            200
        );
        assert_eq!(
            request(network.port, "GET", "/readyz", None, &[host]).status,
            200
        );
    }
}

/// `graphersal health` against a running server: exit 0 for `/healthz` and `/readyz`, nothing
/// on stdout.
#[test]
fn the_health_probe_passes_against_a_running_server() {
    let ui = ui_dir("health-probe");
    let server = start(&["--graph", "empty", "--ui-dir", ui.to_str().unwrap()]);
    let port = server.port.to_string();
    for extra in [&[][..], &["--ready"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(["health", "--port", &port])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
}

/// The listener binds before the graph loads: while a large graph builds, `/healthz` answers
/// 200, `/readyz` 503 `loading` and the API 503, then `/readyz` turns 200. (Whether a probe
/// lands inside the load depends on the machine's speed: every answer must be one of these.)
#[test]
fn probes_answer_while_the_graph_loads() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ui = ui_dir("health-early");
    let child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "--graph",
            "large",
            "--ui-dir",
            ui.to_str().unwrap(),
            "--server",
        ])
        .args(["--port", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("graphersal starts");
    let _server = DevServer { child, port };
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        assert!(std::time::Instant::now() < deadline, "never ready");
        let ready = get(port, "/readyz");
        assert_eq!(get(port, "/healthz").status, 200);
        if ready.status == 200 {
            assert_eq!(ready.json()["status"], "ready");
            break;
        }
        assert_eq!(ready.status, 503, "{}", ready.body);
        assert_eq!(ready.json()["status"], "loading");
        let api = get(port, "/api/info");
        assert!(api.status == 503 || api.status == 200, "{}", api.body);
        if api.status == 503 {
            assert!(api.body.contains("still loading"), "{}", api.body);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(get(port, "/api/info").status, 200);
}

/// SIGTERM (`docker stop`) stops a server without a Store promptly, also while a query runs:
/// the query is cancelled and the process exits with 0.
#[cfg(unix)]
#[test]
fn sigterm_stops_an_in_memory_server_promptly() {
    let ui = ui_dir("sigterm-memory");
    let mut server = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    let _running = send_only(server.port, "let n = 0; loop { n += 1; }");
    std::thread::sleep(Duration::from_millis(300));
    let status = Command::new("kill")
        .args(["-TERM", &server.child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let exit = exit_within(&mut server.child, 5);
    assert_eq!(exit.code(), Some(0), "{exit:?}");
}

/// SIGTERM on a server of a Store closes the store cleanly (like Ctrl+C).
#[cfg(unix)]
#[test]
fn sigterm_closes_the_store_of_a_server_cleanly() {
    let ui = ui_dir("sigterm-store");
    let data = ui.parent().unwrap().join("data-sigterm");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let mut server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        ui.to_str().unwrap(),
        "--create-store",
    ]);
    let r = execute(server.port, r#"g.add_v("person").to_list()"#);
    assert_eq!(r["ok"], true, "{r}");
    let status = Command::new("kill")
        .args(["-TERM", &server.child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let exit = exit_within(&mut server.child, 30);
    assert_eq!(exit.code(), Some(0), "{exit:?}");
    let info = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["store", "info", &data_arg])
        .output()
        .unwrap();
    let info = String::from_utf8_lossy(&info.stdout);
    assert!(info.contains("closed cleanly"), "{info}");
    let _ = std::fs::remove_dir_all(&data);
}

/// `--read-only` on a server of a Store: every write through the API is refused (queries,
/// schema, saved queries, "Save to file"), reads work, `/api/info` says `read_only`, MCP is
/// read-only too, and the store's files are not touched.
#[test]
fn a_read_only_server_refuses_every_write_and_writes_nothing() {
    let ui = ui_dir("read-only");
    let data = ui.parent().unwrap().join("ro.gstore");
    let _ = std::fs::remove_file(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let made = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(["--graph", &data_arg, "--create-store", "-e"])
        .arg(r#"g.add_v("person").property("name", "ann").iterate()"#)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let bytes = std::fs::read(&data).unwrap();
    let server = start(&[
        "--graph",
        &data_arg,
        "--read-only",
        "--mcp",
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let port = server.port;
    let info = get(port, "/api/info").json();
    assert_eq!(info["read_only"], true, "{info}");
    assert_eq!(info["store"], Value::Null, "{info}");
    assert_eq!(info["mcp"]["read_only"], true, "{info}");
    let read = execute(port, r#"g.v().values("name").to_list()"#);
    assert_eq!(read["ok"], true, "{read}");
    let write = execute(port, r#"g.add_v("person").iterate()"#);
    assert_eq!(write["ok"], false, "{write}");
    assert!(
        write["execution"]["error"]["diagnostic"]
            .as_str()
            .unwrap()
            .contains("the graph is served read-only"),
        "{write}"
    );
    let schema = post(port, "/api/v1/schema/set?mode=open", r#"{"mode": "open"}"#);
    // The database's read-only mode: 409, code 7003.
    assert_eq!(schema.status, 409, "{}", schema.body);
    assert_eq!(schema.json()["code"], 7003, "{}", schema.body);
    assert!(schema.body.contains("read-only"), "{}", schema.body);
    let saved = post(
        port,
        "/api/v1/queries/define",
        r#"{"name": "x", "folder": "kb", "body": "fn x() { g.v().count().next() }"}"#,
    );
    assert!(saved.body.contains("read-only"), "{}", saved.body);
    assert_eq!(post(port, "/api/v1/save", "{}").status, 409);
    assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 1);
    drop(server);
    assert!(std::fs::read(&data).unwrap() == bytes, "the store changed");
    let _ = std::fs::remove_file(&data);
}

#[test]
fn max_materialized_bytes_is_a_session_preset() {
    let ui = ui_dir("max-materialized-bytes");
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--max-materialized-bytes",
        "1024",
    ]);
    let port = server.port;
    let presets = get(port, "/api/info").json()["presets"].clone();
    assert_eq!(
        presets["options"]["traversal.max_materialized_bytes"], 1024,
        "{presets}"
    );
    let message = diagnostic(&execute(
        port,
        "g.v().both().both().both().fold().next().len()",
    ));
    assert!(
        message.contains("traversal.max_materialized_bytes"),
        "{message}"
    );
    // A query's own value overrides the preset.
    let own = execute(
        port,
        r#"g.with("traversal.max_materialized_bytes", 1 << 30).v().both().both().both().fold().next().len()"#,
    );
    assert_eq!(own["ok"], true, "{own}");
}

/// `GET /api/v1/journal` pages the served store's system journal by cursor and filters it; the
/// MCP tool `journal` reads the same records.
#[test]
fn the_journal_endpoint_pages_by_cursor() {
    let ui = ui_dir("journal");
    let data = ui.parent().unwrap().join("journal-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
    ]);
    let port = server.port;
    let page = get(port, "/api/v1/journal").json();
    let records = page["records"].as_array().unwrap();
    let kinds: Vec<&str> = records.iter().filter_map(|r| r["kind"].as_str()).collect();
    assert!(kinds.contains(&"store.created"), "{page}");
    assert!(kinds.contains(&"store.opened"), "{page}");
    assert_eq!(page["more"], false);

    // One record per page, by cursor.
    let mut after = 0;
    let mut paged = Vec::new();
    loop {
        let page = get(port, &format!("/api/v1/journal?after={after}&limit=1")).json();
        for record in page["records"].as_array().unwrap() {
            paged.push(record["seq"].as_u64().unwrap());
        }
        after = page["next_after"].as_u64().unwrap();
        if page["more"] != true {
            break;
        }
    }
    let all: Vec<u64> = records.iter().map(|r| r["seq"].as_u64().unwrap()).collect();
    assert_eq!(paged, all);

    let notice = get(port, "/api/v1/journal?level=notice").json();
    assert!(
        notice["records"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["level"] == "notice" || r["level"] == "warn" || r["level"] == "error"),
        "{notice}"
    );
    let bad = get(port, "/api/v1/journal?level=loud");
    assert_eq!(bad.status, 400, "{}", bad.body);

    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call("journal", serde_json::json!({"kind": "store.created"}));
    assert!(!error, "{text}");
    assert!(text.contains("store.created"), "{text}");
    drop(server);
    let _ = std::fs::remove_dir_all(&data);
}

/// Records caused by dev-server requests name who caused them (`principal`: the request's
/// channel, `playground` for the page, `mcp` for an agent) and the instance by the host name,
/// never `unknown` (macOS exports no `HOSTNAME`).
#[test]
fn journal_records_of_requests_name_the_channel_and_the_host() {
    let ui = ui_dir("journal-origin");
    let data = ui.parent().unwrap().join("journal-origin-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
    ]);
    let port = server.port;
    ok_json(post(port, "/api/v1/store/checkpoint", "{}"));
    let page = get(port, "/api/v1/journal?kind=store.checkpoint_done").json();
    let record = &page["records"][0];
    assert_eq!(record["principal"], "playground", "{page}");
    let name = record["origin"]["name"].as_str().unwrap_or_default();
    assert!(!name.is_empty() && name != "unknown", "{page}");

    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": "g.add_v(\"doc\").property(\"text\", \"graph\").iterate()"}),
    );
    assert!(!error, "{text}");
    let rule = serde_json::json!({"vertices": {"doc": {"schema": {"type": "object", "properties": {"text": {"type": "string"}, "emb": {"type": "array", "format": "vector", "embedder": "hash-ngram/1", "from": "text"}}}}}});
    let (error, text) = mcp.call("set_schema", serde_json::json!({"schema": rule}));
    assert!(!error, "{text}");
    let page = get(port, "/api/v1/journal?kind=vector_fill.started").json();
    assert_eq!(page["records"][0]["principal"], "mcp", "{page}");
    drop(server);
    let _ = std::fs::remove_dir_all(&data);
}

/// A vector fill above the confirmation threshold through MCP `set_schema` without
/// `confirm_lock` is a tool error (`isError: true`) that applies nothing; with it, it is
/// applied. 70,000 texts at the built-in model's speed (x3) estimate more than a second.
#[test]
fn mcp_set_schema_refused_for_confirm_lock_is_a_tool_error() {
    let ui = ui_dir("confirm-lock");
    let server = start(&[
        "--graph",
        "empty",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--mcp",
    ]);
    let mut mcp = McpClient::connect(server.port, &[]);
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": "let xs = []; for i in 0..70000 { xs.push(i); } g.inject(xs).unfold().add_v(\"doc\").property(\"text\", \"graph\").iterate();"}),
    );
    assert!(!error, "{text}");
    let rule = serde_json::json!({"vertices": {"doc": {"schema": {"type": "object", "properties": {"text": {"type": "string"}, "emb": {"type": "array", "format": "vector", "embedder": "hash-ngram/1", "from": "text"}}}}}});
    let (error, text) = mcp.call("set_schema", serde_json::json!({"schema": rule.clone()}));
    assert!(error, "a refusal is a tool error: {text}");
    assert!(text.starts_with("Nothing was applied.\n"), "{text}");
    assert!(text.ends_with("Repeat with confirm_lock: true."), "{text}");
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": "g.v().has(\"emb\").count().next()"}),
    );
    assert!(
        !error && text.trim_end().ends_with('0'),
        "nothing applied: {text}"
    );
    let (error, text) = mcp.call(
        "set_schema",
        serde_json::json!({"schema": rule, "confirm_lock": true}),
    );
    assert!(!error && text.contains("Schema stored."), "{text}");
}

/// MCP schema tools and vector rules (book page "Vector Rules"): a fill below the
/// confirmation threshold is applied with the session's warning text as a note; the tool
/// descriptions name the lock and `confirm_lock` (the refusal above the threshold is a unit
/// test of `graphersal-mcp`: a fill of a second needs 200,000 hash-ngram texts).
#[test]
fn mcp_set_schema_with_a_vector_rule_notes_the_fill() {
    let ui = ui_dir("vector-rule");
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--mcp",
    ]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let listed = mcp.rpc("tools/list", serde_json::json!({}));
    let set = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "set_schema")
        .unwrap()
        .clone();
    assert!(
        set["description"].as_str().unwrap().contains("LOCKED"),
        "{set}"
    );
    assert!(
        set["inputSchema"]["properties"]["confirm_lock"].is_object(),
        "{set}"
    );
    let rule = serde_json::json!({"vertices": {"person": {"schema": {"type": "object", "properties": {"name": {"type": "string"}, "emb": {"type": "array", "format": "vector", "embedder": "hash-ngram/1", "from": "name"}}}}}});
    let (error, text) = mcp.call("set_schema", serde_json::json!({"schema": rule}));
    assert!(
        !error && text.starts_with("Applying this schema fills vectors: 4 elements of person.emb"),
        "{text}"
    );
    assert!(text.contains("Schema stored."), "{text}");
    let (error, text) = mcp.call(
        "query",
        serde_json::json!({"script": "g.v().has_label(\"person\").values(\"emb\").count()"}),
    );
    assert!(!error && text.contains('4'), "{text}");
}

/// The Store menu's two calls over HTTP: `GET /api/v1/store/summary` (everything but the sizes and
/// the compaction advice, `details_pending`) and `GET /api/v1/store/details` (those figures), which
/// together answer what `GET /api/v1/store` answers.
#[test]
fn the_store_menu_loads_its_summary_then_its_details() {
    let ui = ui_dir("store-summary");
    let data = ui.parent().unwrap().join("data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&["--graph", &data_arg, "--ui-dir", &ui_arg, "--create-store"]);
    let port = server.port;
    let r = execute(
        port,
        r#"g.add_v("person").property("name", "ann").to_list()"#,
    );
    assert_eq!(r["ok"], true, "{r}");
    let summary = get(port, "/api/v1/store/summary").json()["store"].clone();
    assert_eq!(summary["details_pending"], true, "{summary}");
    assert_eq!(summary["commit_seq"], 1, "{summary}");
    assert_eq!(summary["compaction"], Value::Null, "{summary}");
    assert_eq!(summary["store_bytes"], Value::Null, "{summary}");
    assert_eq!(summary["graph_bytes"], Value::Null, "{summary}");
    let details = get(port, "/api/v1/store/details").json()["details"].clone();
    assert_eq!(details["commit_seq"], 1, "{details}");
    let store = get(port, "/api/v1/store").json()["store"].clone();
    for key in [
        "compaction",
        "compaction_error",
        "store_bytes",
        "store_bytes_text",
        "graph_bytes",
        "graph_bytes_text",
    ] {
        assert_eq!(details[key], store[key], "{key}: {details} / {store}");
    }
    assert!(details["store_bytes"].as_u64().unwrap() > 0, "{details}");
    assert!(details["graph_bytes"].as_u64().unwrap() > 0, "{details}");
    assert_eq!(summary["dir"], store["dir"]);
    assert_eq!(summary["snapshots"], store["snapshots"]);
    assert_eq!(post(port, "/api/v1/store/summary", "{}").status, 405);
    drop(server);

    // Without a store: a null summary, no details.
    let server = start(&["--graph", "modern", "--ui-dir", &ui_arg]);
    assert_eq!(
        get(server.port, "/api/v1/store/summary").json()["store"],
        Value::Null
    );
    assert_eq!(get(server.port, "/api/v1/store/details").status, 409);
}

/// `GET /api/v1/journal?newest_first=true` (the playground's journal panel opens on it): the
/// newest records first, `next_before` pages backwards, `next_after` follows; MCP too.
#[test]
fn the_journal_endpoint_answers_the_newest_records_first() {
    let ui = ui_dir("journal-newest");
    let data = ui.parent().unwrap().join("journal-newest-data");
    let _ = std::fs::remove_dir_all(&data);
    let data_arg = data.to_str().unwrap().to_string();
    let ui_arg = ui.to_str().unwrap().to_string();
    let server = start(&[
        "--graph",
        &data_arg,
        "--ui-dir",
        &ui_arg,
        "--create-store",
        "--mcp",
    ]);
    let port = server.port;
    let all: Vec<u64> = get(port, "/api/v1/journal").json()["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["seq"].as_u64().unwrap())
        .collect();
    assert!(all.len() >= 2, "{all:?}");
    let mut newest_first = Vec::new();
    let mut query = "/api/v1/journal?newest_first=true&limit=1".to_string();
    let first = get(port, &query).json();
    assert_eq!(first["next_after"], *all.last().unwrap(), "{first}");
    loop {
        let page = get(port, &query).json();
        for record in page["records"].as_array().unwrap() {
            newest_first.push(record["seq"].as_u64().unwrap());
        }
        if page["more"] != true {
            break;
        }
        let before = page["next_before"].as_u64().unwrap();
        query = format!("/api/v1/journal?newest_first=true&limit=1&before={before}");
    }
    let mut expected = all.clone();
    expected.reverse();
    assert_eq!(newest_first, expected);
    let bad = get(port, "/api/v1/journal?newest_first=maybe");
    assert_eq!(bad.status, 400, "{}", bad.body);

    let mut mcp = McpClient::connect(port, &[]);
    let (error, text) = mcp.call(
        "journal",
        serde_json::json!({"newest_first": true, "limit": 1}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("next_before"), "{text}");
    drop(server);
    let _ = std::fs::remove_dir_all(&data);
}

/// The memory report over HTTP and MCP names where the server's process memory goes: the
/// graph, the script engine, the playground session, the MCP client sessions; the remainder
/// is what no component explains.
#[test]
fn the_memory_report_names_the_servers_components() {
    let ui = ui_dir("memory-report-components");
    let server = start(&[
        "--graph",
        "modern",
        "--ui-dir",
        ui.to_str().unwrap(),
        "--mcp",
    ]);
    let port = server.port;
    let mut mcp = McpClient::connect(port, &[]);
    let answer = post(port, "/api/v1/memory/report", "{}").json();
    assert!(answer["report"].is_object(), "{answer}");
    let report = &answer["report"];
    let components = report["components"].as_array().unwrap();
    let part = |name: &str| components.iter().find(|c| c["name"] == name);
    for name in ["graph", "script_engine", "session", "mcp"] {
        assert!(part(name).is_some(), "{name}: {report}");
    }
    assert_eq!(part("script_engine").unwrap()["exact"], true);
    assert!(
        part("mcp").unwrap()["detail"]
            .as_str()
            .unwrap()
            .starts_with("1 client session"),
        "{report}"
    );
    let sum: u64 = components
        .iter()
        .map(|c| c["bytes"].as_u64().unwrap())
        .sum();
    assert_eq!(report["attributed_bytes"], sum);
    let tracked = report["tracked_live_bytes"].as_u64().unwrap();
    let unattributed = report["unattributed_bytes"].as_i64().unwrap();
    assert_eq!(unattributed, tracked as i64 - sum as i64);

    let (error, text) = mcp.call("memory_report", serde_json::json!({"limit": 1}));
    assert!(!error, "{text}");
    assert!(text.contains(r#""components":"#), "{text}");
}

#[test]
fn mcp_config_shapes_what_the_agent_sees() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/mcp-kb-readonly.json");
    let server = start(&[
        "--graph",
        "modern",
        "--read-only",
        "--mcp",
        "--mcp-config",
        example,
    ]);
    let port = server.port;
    let answer = mcp_post(
        port,
        &[],
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
    );
    let session = answer
        .headers
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("mcp-session-id")
                .then(|| v.trim().to_string())
        })
        .expect("Mcp-Session-Id");
    let init = answer.json();
    // `McpClient::connect` expects the default server name.
    let mut mcp = McpClient {
        port,
        session,
        extra: Vec::new(),
        next_id: 2,
    };
    assert_eq!(init["result"]["serverInfo"]["name"], "project-kb", "{init}");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .starts_with("A read-only knowledge graph of this project."),
        "{init}"
    );
    assert_eq!(mcp.tool_names(), ["gql", "run_saved_query", "get_schema"]);
    let (error, text) = mcp.call(
        "gql",
        serde_json::json!({"query": "MATCH (p:person) RETURN p.name AS n ORDER BY n LIMIT 1"}),
    );
    assert!(!error && text.contains("\"josh\""), "{text}");
    let refused = mcp.rpc(
        "tools/call",
        serde_json::json!({"name": "statistics", "arguments": {}}),
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("not offered")),
        "{refused}"
    );
    let resources = mcp.rpc("resources/list", serde_json::json!({}));
    assert_eq!(
        resources["result"]["resources"].as_array().map(Vec::len),
        Some(3),
        "{resources}"
    );
}

#[test]
fn a_writing_tool_in_the_mcp_config_of_a_read_only_server_stops_the_start() {
    let dir = std::env::temp_dir().join(format!("graphersal_srv_{}_mcpcfg", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("c.json");
    std::fs::write(&config, r#"{"tools": {"include": ["set_schema"]}}"#).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "--graph",
            "modern",
            "--server",
            "--port",
            "0",
            "--read-only",
            "--mcp",
        ])
        .args(["--mcp-config", config.to_str().unwrap()])
        .output()
        .expect("graphersal runs");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("set_schema") && stderr.contains("read-only"),
        "{stderr}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// The read-only serving mode (`--server --read-only`): a pool of workers, each with its own
/// session over the same graph; a bounded queue, a per-client limit, cancellation per page,
/// stateless MCP session ids and a graceful stop.
mod read_only_serving {
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{
        Answer, DevServer, JSON, McpClient, execute, get, mcp_post, post, request, skip_on_ci,
        start,
    };

    /// A query of the page `page` (`X-Graphersal-Client`).
    fn page_execute(port: u16, page: &str, script: &str) -> Answer {
        let body = json!({ "script": script }).to_string();
        let client = format!("X-Graphersal-Client: {page}");
        request(
            port,
            "POST",
            "/api/ui/execute",
            Some(&body),
            &[JSON, &client],
        )
    }

    fn page_cancel(port: u16, page: &str) -> Value {
        let client = format!("X-Graphersal-Client: {page}");
        request(port, "POST", "/api/v1/cancel", Some(""), &[&client]).json()
    }

    /// Waits until the pool runs `running` jobs.
    fn wait_running(port: u16, running: u64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while get(port, "/api/info").json()["serving"]["running"] != running {
            assert!(
                Instant::now() < deadline,
                "the pool never ran {running} jobs"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A query that runs until it is cancelled (with `--max-operations 0`).
    const ENDLESS: &str = "let n = 0; loop { n += 1; }";

    fn header(answer: &Answer, name: &str) -> Option<String> {
        answer.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }

    /// Starts a server with `env` set; its port from the stdout address line.
    fn start_with_env(args: &[&str], env: &[(&str, &str)]) -> DevServer {
        let mut command = Command::new(env!("CARGO_BIN_EXE_graphersal"));
        command
            .args(args)
            .args(["--server", "--port", "0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("graphersal starts");
        let port = port_of(&mut child);
        DevServer { child, port }
    }

    fn port_of(child: &mut Child) -> u16 {
        use std::io::BufRead;
        let stdout = child.stdout.take().expect("stdout");
        let mut line = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut line)
            .unwrap();
        line.trim()
            .trim_end_matches('/')
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| panic!("no address on stdout: {line:?}"))
    }

    #[test]
    fn mcp_calls_run_in_parallel_on_the_workers() {
        if skip_on_ci("timing") {
            return;
        }
        let server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--mcp",
            "--workers",
            "3",
            "--max-operations",
            "0",
        ]);
        let port = server.port;
        let slow = json!({"script": "let s = 0; for i in 0..1500000 { s += i; } s"});
        let mut one = McpClient::connect(port, &[]);
        let started = Instant::now();
        let (error, text) = one.call("query", slow.clone());
        assert!(!error, "{text}");
        let single = started.elapsed();
        let started = Instant::now();
        let calls: Vec<_> = (0..3)
            .map(|_| {
                let slow = slow.clone();
                std::thread::spawn(move || {
                    let mut client = McpClient::connect(port, &[]);
                    client.call("query", slow)
                })
            })
            .collect();
        for call in calls {
            let (error, text) = call.join().unwrap();
            assert!(!error && text.contains("1124999250000"), "{text}");
        }
        let parallel = started.elapsed();
        // One after the other would take three times as long.
        assert!(
            parallel < single * 2,
            "3 queries in parallel took {parallel:?}, one {single:?}"
        );
    }

    #[test]
    fn a_full_queue_answers_503_with_retry_after() {
        let server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--workers",
            "1",
            "--queue",
            "1",
            "--max-operations",
            "0",
        ]);
        let port = server.port;
        let busy = std::thread::spawn(move || page_execute(port, "a", ENDLESS));
        wait_running(port, 1);
        let waiting = std::thread::spawn(move || page_execute(port, "b", "1 + 1"));
        let deadline = Instant::now() + Duration::from_secs(20);
        while get(port, "/api/info").json()["serving"]["queued"] != 1 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let refused = page_execute(port, "c", "1 + 1");
        assert_eq!(refused.status, 503, "{}", refused.body);
        assert_eq!(header(&refused, "Retry-After").as_deref(), Some("1"));
        assert!(refused.json()["detail"].as_str().unwrap().contains("busy"));
        // The health probes never wait.
        assert_eq!(get(port, "/readyz").status, 200);
        assert_eq!(page_cancel(port, "a")["cancelled"], true);
        assert!(busy.join().unwrap().body.contains("cancelled"));
        assert_eq!(waiting.join().unwrap().json()["ok"], true);
        let info = get(port, "/api/info").json();
        assert_eq!(info["serving"]["refused"]["queue_full"], 1, "{info}");
    }

    #[test]
    fn one_client_cannot_take_every_worker() {
        let server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--mcp",
            "--workers",
            "4",
            "--max-inflight-per-client",
            "1",
            "--queue-timeout",
            "1",
            "--max-operations",
            "0",
        ]);
        let port = server.port;
        let busy = std::thread::spawn(move || page_execute(port, "a", ENDLESS));
        wait_running(port, 1);
        // The page's second query waits for its own slot, then is refused...
        let started = Instant::now();
        let refused = page_execute(port, "a", "1 + 1");
        assert_eq!(refused.status, 503, "{}", refused.body);
        assert_eq!(header(&refused, "Retry-After").as_deref(), Some("1"));
        assert!(started.elapsed() >= Duration::from_millis(900));
        // ... while another page is served at once.
        assert_eq!(page_execute(port, "b", "1 + 1").json()["ok"], true);
        // An MCP session's slots are its own: a busy session gets 503 for its tool call.
        let agent = McpClient::connect(port, &[]);
        let endless = json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "query", "arguments": {"script": ENDLESS}}})
        .to_string();
        let session = agent.headers();
        let looping = {
            let session = session.clone();
            let endless = endless.clone();
            std::thread::spawn(move || mcp_post(port, &session, &endless))
        };
        wait_running(port, 2);
        let busy_call = mcp_post(port, &session, &endless.replace("\"id\":5", "\"id\":6"));
        assert_eq!(busy_call.status, 503, "{}", busy_call.body);
        assert_eq!(header(&busy_call, "Retry-After").as_deref(), Some("1"));
        let mut other = McpClient::connect(port, &[]);
        let (error, text) = other.call("query", json!({"script": "g.v().count()"}));
        assert!(!error, "{text}");
        assert_eq!(page_cancel(port, "a")["cancelled"], true);
        busy.join().unwrap();
        // The agent's endless call ends with the evaluation timeout or the server's stop.
        drop(server);
        let _ = looping.join();
    }

    #[test]
    fn stop_of_one_page_cancels_only_its_own_query() {
        let server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--workers",
            "2",
            "--max-operations",
            "0",
        ]);
        let port = server.port;
        let a = std::thread::spawn(move || page_execute(port, "a", ENDLESS));
        let b = std::thread::spawn(move || page_execute(port, "b", ENDLESS));
        wait_running(port, 2);
        // A page with nothing running cancels nothing.
        assert_eq!(page_cancel(port, "c")["cancelled"], false);
        assert_eq!(page_cancel(port, "a")["cancelled"], true);
        let a = a.join().unwrap().json();
        assert_eq!(a["ok"], false, "{a}");
        assert!(a.to_string().contains("cancelled"), "{a}");
        // "b" still runs.
        wait_running(port, 1);
        assert!(!b.is_finished());
        assert_eq!(page_cancel(port, "b")["cancelled"], true);
        assert_eq!(b.join().unwrap().json()["ok"], false);
    }

    #[test]
    fn writes_are_refused_and_what_is_not_served_says_so() {
        let server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--mcp",
            "--workers",
            "2",
        ]);
        let port = server.port;
        let info = get(port, "/api/info").json();
        assert_eq!(info["read_only"], true, "{info}");
        assert_eq!(info["serving"]["workers"], 2, "{info}");
        // The safe defaults of the mode.
        assert_eq!(
            info["presets"]["options"]["evaluationTimeout"], 30000,
            "{info}"
        );
        assert_eq!(
            info["presets"]["script_limits"]["max_operations"], 10000000,
            "{info}"
        );
        let write = execute(port, r#"g.add_v("person").iterate()"#);
        assert_eq!(write["ok"], false, "{write}");
        assert!(write.to_string().contains("read-only"), "{write}");
        assert_eq!(get(port, "/api/v1/graph").json()["vertex_count"], 6);
        let mut agent = McpClient::connect(port, &[]);
        let (error, text) = agent.call("gql", json!({"query": "INSERT (:tag {name: 'a'})"}));
        assert!(error, "{text}");
        let job = post(port, "/api/v1/jobs/define", r#"{"name": "x"}"#);
        assert_eq!(job.status, 409, "{}", job.body);
        assert!(job.body.contains("read-only serving mode"), "{}", job.body);
        assert_eq!(get(port, "/api/v1/store").json()["store"], Value::Null);
        assert_eq!(post(port, "/api/v1/save", "{}").status, 409);
        // Reads work.
        assert_eq!(execute(port, "g.v().count().next()")["ok"], true);
        let (error, text) = agent.call(
            "gql",
            json!({"query": "MATCH (p:person) RETURN p.name AS n ORDER BY n LIMIT 1"}),
        );
        assert!(!error && text.contains("josh"), "{text}");
    }

    #[test]
    fn stateless_mcp_session_ids_hold_across_servers_with_the_same_key() {
        let key = "0123456789abcdef0123456789abcdef-test-key";
        let args = [
            "--graph",
            "modern",
            "--read-only",
            "--mcp",
            "--workers",
            "1",
        ];
        let one = start_with_env(&args, &[("GRAPHERSAL_MCP_SESSION_KEY", key)]);
        let two = start_with_env(&args, &[("GRAPHERSAL_MCP_SESSION_KEY", key)]);
        let other = start_with_env(
            &args,
            &[(
                "GRAPHERSAL_MCP_SESSION_KEY",
                "another key that is also long enough to be accepted",
            )],
        );
        let mut first = McpClient::connect(one.port, &[]);
        // More than the 64 sessions the read-write server remembers: none is evicted.
        for _ in 0..70 {
            McpClient::connect(one.port, &[]);
        }
        let (error, text) = first.call("query", json!({"script": "g.v().count()"}));
        assert!(!error, "{text}");
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let headers = first.headers();
        assert_eq!(mcp_post(two.port, &headers, ping).status, 200);
        let refused = mcp_post(other.port, &headers, ping);
        assert_eq!(refused.status, 404, "{}", refused.body);
        // A made-up id is unknown too.
        let made_up = ["Mcp-Session-Id: 00ff".to_string()];
        assert_eq!(mcp_post(one.port, &made_up, ping).status, 404);
        // A key that is too short is a usage error; it is never printed.
        let output = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(args)
            .args(["--server", "--port", "0"])
            .env("GRAPHERSAL_MCP_SESSION_KEY", "short-secret")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("GRAPHERSAL_MCP_SESSION_KEY"), "{stderr}");
        assert!(!stderr.contains("short-secret"), "{stderr}");
    }

    #[cfg(unix)] // sends SIGTERM with `kill`
    /// Sends SIGTERM to the server.
    fn terminate(server: &DevServer) {
        let status = Command::new("kill")
            .args(["-TERM", &server.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(unix)] // only the SIGTERM tests use it
    /// Waits for the server's exit, which must be a success.
    fn assert_exits_0(server: &mut DevServer) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let exit = loop {
            if let Some(exit) = server.child.try_wait().unwrap() {
                break exit;
            }
            assert!(Instant::now() < deadline, "the server did not stop");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(exit.success(), "{exit:?}");
    }

    #[cfg(unix)] // sends SIGTERM with `kill`
    #[test]
    fn sigterm_lets_a_running_query_finish_within_the_drain_timeout() {
        // The drain timeout only has to outlast the query, however slow the machine is: the
        // server exits as soon as the query has answered.
        let mut server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--workers",
            "2",
            "--drain-timeout",
            "120",
            "--max-operations",
            "0",
        ]);
        let port = server.port;
        let short = std::thread::spawn(move || {
            page_execute(port, "a", "let s = 0; for i in 0..1500000 { s += i; } s")
        });
        wait_running(port, 1);
        terminate(&server);
        let short = short.join().unwrap().json();
        assert_eq!(short["ok"], true, "{short}");
        assert_exits_0(&mut server);
    }

    #[cfg(unix)] // sends SIGTERM with `kill`
    #[test]
    fn sigterm_refuses_new_queries_and_cancels_past_the_drain_timeout_then_exits_0() {
        let mut server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--workers",
            "2",
            "--drain-timeout",
            "3",
            "--max-operations",
            "0",
        ]);
        let port = server.port;
        let endless = std::thread::spawn(move || page_execute(port, "b", ENDLESS));
        wait_running(port, 1);
        let started = Instant::now();
        terminate(&server);
        // Not ready any more (once the signal is handled), and no new query is taken.
        let timed = !skip_on_ci("timing");
        while get(port, "/readyz").status != 503 {
            assert!(
                !timed || started.elapsed() < Duration::from_secs(3),
                "still ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(page_execute(port, "c", "1 + 1").status, 503);
        let endless = endless.join().unwrap().json();
        assert!(endless.to_string().contains("cancelled"), "{endless}");
        assert_exits_0(&mut server);
        assert!(
            started.elapsed() >= Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_pool_flags_need_server_and_read_only() {
        for args in [
            &["--graph", "modern", "--server", "--workers", "2"][..],
            &[
                "--graph",
                "modern",
                "--server",
                "--read-only",
                "--workers",
                "0",
            ],
            &[
                "--graph",
                "modern",
                "--server",
                "--read-only",
                "--queue",
                "x",
            ],
            &["--graph", "modern", "--drain-timeout", "3", "-e", "1"],
            &["--graph", "modern", "--max-connections", "3", "-e", "1"],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_graphersal"))
                .args(args)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2), "{args:?}");
        }
    }
}

/// `GET /api/v1/mcp/stats` and the opt-in tool `usage_statistics`: the MCP endpoint's usage
/// counters, in memory only, in both run modes.
mod mcp_usage_statistics {
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{JSON, McpClient, get, mcp_post, request, start};

    fn stats(port: u16) -> Value {
        let answer = get(port, "/api/v1/mcp/stats");
        assert_eq!(answer.status, 200, "{}", answer.body);
        answer.json()
    }

    fn row<'a>(list: &'a Value, name: &str) -> &'a Value {
        list.as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .unwrap_or_else(|| panic!("no row {name}: {list}"))
    }

    fn page_execute(port: u16, page: &str, script: &str) -> super::Answer {
        let body = json!({ "script": script }).to_string();
        let client = format!("X-Graphersal-Client: {page}");
        request(
            port,
            "POST",
            "/api/ui/execute",
            Some(&body),
            &[JSON, &client],
        )
    }

    #[test]
    fn the_stats_endpoint_counts_tools_errors_and_clients() {
        let server = start(&["--graph", "modern"]);
        assert_eq!(get(server.port, "/api/v1/mcp/stats").status, 404);
        drop(server);
        let server = start(&["--graph", "modern", "--mcp"]);
        let port = server.port;
        let mut agent = McpClient::connect(port, &[]);
        let (error, text) = agent.call("query", json!({"script": "g.v().count()"}));
        assert!(!error, "{text}");
        let (error, _) = agent.call("gql", json!({"query": "MATCH (n RETURN n"}));
        assert!(error);
        let (error, _) = agent.call("run_saved_query", json!({"name": "nope"}));
        assert!(error);
        // An unknown session is a refusal.
        let lost = mcp_post(
            port,
            &["Mcp-Session-Id: 0123".to_string()],
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        );
        assert_eq!(lost.status, 404);
        // The tool is not offered without a configuration naming it.
        assert!(!agent.tool_names().contains(&"usage_statistics".to_string()));
        let stats = stats(port);
        assert_eq!(stats["read_only"], false);
        assert_eq!(stats["stateless_sessions"], false);
        assert_eq!(stats["sessions"]["initialized"], 1, "{stats}");
        assert_eq!(stats["sessions"]["active_last_5_min"], 1);
        assert_eq!(stats["methods"]["tools/call"], 3);
        assert_eq!(stats["methods"]["(notification)"], 1);
        assert_eq!(stats["refusals"]["unknown_session"], 1);
        assert_eq!(row(&stats["tools"], "query")["errors"], 0);
        assert_eq!(row(&stats["tools"], "gql")["errors"], 1);
        assert_eq!(row(&stats["saved_queries"], "nope")["errors"], 1);
        let client = row(&stats["clients"], "test-agent");
        assert_eq!(client["tool_calls"], 3);
        assert_eq!(client["version"], "9");
        assert!(stats["note"].as_str().unwrap().contains("memory only"));
        // `/api/info` keeps its MCP status as it was.
        let info = get(port, "/api/info").json();
        assert_eq!(
            info["mcp"],
            json!({"endpoint": "/mcp", "read_only": false,
                "client": {"name": "test-agent", "version": "9"}})
        );
    }

    #[test]
    fn usage_statistics_is_a_tool_when_the_configuration_names_it() {
        let dir = std::env::temp_dir().join(format!(
            "graphersal_srv_{}_usage_config",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("mcp.json");
        std::fs::write(
            &config,
            r#"{"tools": {"include": ["gql", "usage_statistics"]}}"#,
        )
        .unwrap();
        let server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--mcp",
            "--mcp-config",
            config.to_str().unwrap(),
        ]);
        let mut agent = McpClient::connect(server.port, &[]);
        assert_eq!(agent.tool_names(), ["gql", "usage_statistics"]);
        let (error, text) = agent.call(
            "gql",
            json!({"query": "MATCH (p:person) RETURN p.name AS n"}),
        );
        assert!(!error, "{text}");
        let (error, text) = agent.call("usage_statistics", json!({}));
        assert!(!error, "{text}");
        let answer: Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(row(&answer["tools"], "gql")["calls"], 1, "{answer}");
        assert_eq!(answer["sessions"]["initialized"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_pool_refusals_of_mcp_requests_are_counted() {
        let server = start(&[
            "--graph",
            "modern",
            "--read-only",
            "--mcp",
            "--workers",
            "1",
            "--queue",
            "1",
            "--max-operations",
            "0",
        ]);
        let port = server.port;
        let busy =
            std::thread::spawn(move || page_execute(port, "a", "let n = 0; loop { n += 1; }"));
        let deadline = Instant::now() + Duration::from_secs(20);
        while get(port, "/api/info").json()["serving"]["running"] != 1 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let waiting = std::thread::spawn(move || page_execute(port, "b", "1 + 1"));
        while get(port, "/api/info").json()["serving"]["queued"] != 1 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let agent = McpClient::connect(port, &[]);
        let refused = agent.send(
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"statistics","arguments":{}}}"#,
        );
        assert_eq!(refused.status, 503, "{}", refused.body);
        let stats = stats(port);
        assert_eq!(stats["read_only"], true);
        assert_eq!(stats["stateless_sessions"], true);
        assert_eq!(stats["refusals"]["queue_full"], 1, "{stats}");
        assert_eq!(stats["requests"]["busy503"], 1);
        assert_eq!(row(&stats["tools"], "statistics")["errors"], 1);
        assert_eq!(row(&stats["clients"], "test-agent")["tool_calls"], 1);
        let cancel = request(
            port,
            "POST",
            "/api/v1/cancel",
            Some(""),
            &["X-Graphersal-Client: a"],
        );
        assert_eq!(cancel.json()["cancelled"], true);
        busy.join().unwrap();
        waiting.join().unwrap();
    }

    /// Every entry below `dir` with its size, modification time and permissions.
    fn listing(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(path) = stack.pop() {
            let meta = std::fs::symlink_metadata(&path).unwrap();
            out.push(format!(
                "{} {} {:?} {:?}",
                path.display(),
                meta.len(),
                meta.modified().ok(),
                meta.permissions()
            ));
            if meta.is_dir() {
                for entry in std::fs::read_dir(&path).unwrap() {
                    stack.push(entry.unwrap().path());
                }
            }
        }
        out.sort();
        out
    }

    fn set_writable(dir: &Path, writable: bool) {
        let mode = if writable { "u+w" } else { "a-w" };
        let status = Command::new("chmod")
            .args(["-R", mode, dir.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// The read-only serving mode on a Store directory nobody may write: MCP calls, the
    /// statistics, then the stop leave every file as it was.
    #[cfg(unix)]
    #[test]
    fn a_read_only_serving_run_writes_nothing() {
        let base = std::env::temp_dir().join(format!(
            "graphersal_srv_{}_usage_nothing_written",
            std::process::id()
        ));
        if base.exists() {
            set_writable(&base, true);
            std::fs::remove_dir_all(&base).unwrap();
        }
        std::fs::create_dir_all(&base).unwrap();
        let store = base.join("store");
        let created = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(["--graph", store.to_str().unwrap(), "--create-store"])
            .args(["-e", "g.add_v(\"person\").property(\"name\", \"a\").next()"])
            .output()
            .unwrap();
        assert!(created.status.success(), "{created:?}");
        set_writable(&base, false);
        let before = listing(&base);
        {
            let server = start(&[
                "--graph",
                store.to_str().unwrap(),
                "--read-only",
                "--mcp",
                "--workers",
                "2",
            ]);
            let mut agent = McpClient::connect(server.port, &[]);
            let (error, text) = agent.call("query", json!({"script": "g.v().count()"}));
            assert!(!error, "{text}");
            let (error, _) = agent.call("gql", json!({"query": "INSERT (:x)"}));
            assert!(error);
            let stats = stats(server.port);
            assert_eq!(row(&stats["tools"], "gql")["errors"], 1);
            assert_eq!(get(server.port, "/api/v1/statistics").status, 200);
        }
        let after = listing(&base);
        set_writable(&base, true);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(before, after);
    }
}

/// Issue #23: the current state's download takes the same `models` choice as a stored snapshot's.
#[test]
fn the_current_state_download_takes_the_models_choice() {
    let server = start(&["--graph", "modern"]);
    for query in ["", "&models=with", "&models=without"] {
        let answer = get(server.port, &format!("/api/v1/export?format=gsnap{query}"));
        assert_eq!(answer.status, 200, "{query}");
        assert!(answer.body.starts_with("GRSLPACK"), "{query}");
    }
    assert_eq!(
        get(server.port, "/api/v1/export?format=gsnap&models=some").status,
        400
    );
}

/// "Save to file" of a served `.gsnap` keeps its embedding models: the file is where they are kept.
#[test]
fn save_to_file_keeps_the_models_of_a_served_snapshot() {
    let ui = ui_dir("gsnap-models");
    let base = ui.parent().unwrap().to_path_buf();
    let model = base.join("model");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("config.json"), "{}").unwrap();
    std::fs::write(
        model.join("tokenizer.json"),
        r#"{"version": "1.0", "truncation": null, "padding": null, "added_tokens": [],
            "normalizer": null, "pre_tokenizer": {"type": "Whitespace"}, "post_processor": null,
            "decoder": null, "model": {"type": "WordLevel",
            "vocab": {"[UNK]": 0, "graph": 1}, "unk_token": "[UNK]"}}"#,
    )
    .unwrap();
    let header = r#"{"embeddings": {"dtype": "F32", "shape": [2, 2], "data_offsets": [0, 16]}}"#;
    let mut weights = (header.len() as u64).to_le_bytes().to_vec();
    weights.extend_from_slice(header.as_bytes());
    weights.extend((1..=4).flat_map(|i| (i as f32).to_le_bytes()));
    std::fs::write(model.join("model.safetensors"), weights).unwrap();
    std::fs::write(model.join("README.md"), "---\nlicense: mit\n---\n").unwrap();

    let run = |args: &[&std::ffi::OsStr]| {
        let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let os = |text: &'static str| std::ffi::OsStr::new(text);
    let store = base.join("store");
    let file = base.join("served.gsnap");
    run(&[os("store"), os("create"), store.as_os_str()]);
    run(&[
        os("embed-model"),
        os("import"),
        model.as_os_str(),
        os("--into"),
        store.as_os_str(),
        os("--repo"),
        os("acme/tiny"),
        os("--license"),
        os("mit"),
    ]);
    run(&[os("store"), os("checkpoint"), store.as_os_str()]);
    run(&[
        os("store"),
        os("export"),
        store.as_os_str(),
        file.as_os_str(),
    ]);
    let size = std::fs::metadata(&file).unwrap().len();

    let server = start(&["--graph", file.to_str().unwrap()]);
    for _ in 0..2 {
        execute(server.port, r#"g.add_v("later").to_list()"#);
        let saved = post(server.port, "/api/v1/save", "{}");
        assert_eq!(saved.status, 200, "{}", saved.body);
        assert_eq!(
            saved.json()["warnings"],
            serde_json::json!([]),
            "{}",
            saved.body
        );
        assert!(std::fs::metadata(&file).unwrap().len() >= size);
    }
    let copy = get(server.port, "/api/v1/export?format=gsnap");
    assert_eq!(copy.status, 200);
    assert!(copy.body.len() as u64 >= size);
    // The model was not loaded before the saves: it loads from its new place in the file.
    let embedded = execute(
        server.port,
        r#"embed("graph", #{embedder: "acme/tiny"}).dimension"#,
    );
    assert_eq!(
        embedded["execution"]["results"],
        serde_json::json!([2]),
        "{embedded}"
    );
    drop(server);

    let again = base.join("again");
    run(&[
        os("store"),
        os("create"),
        again.as_os_str(),
        os("--from"),
        file.as_os_str(),
    ]);
    let info = run(&[os("store"), os("info"), again.as_os_str()]);
    assert!(info.contains("model2vec/acme/tiny"), "{info}");
    assert!(!info.contains("its blob is missing"), "{info}");
}

/// Whether this run is on a CI runner (`CI` set and not empty, "false" or "0", as GitHub Actions
/// sets it). A test whose result depends on how much CPU time or memory the machine gives it
/// (an upper bound on wall-clock time, a speed ratio, measured process memory) returns early
/// there, because a shared runner guarantees neither; such tests run locally, before every
/// release in particular. Prints why it skipped.
fn skip_on_ci(what: &str) -> bool {
    let on_ci = std::env::var("CI").is_ok_and(|v| !v.is_empty() && v != "false" && v != "0");
    if on_ci {
        eprintln!("skipped on CI ({what}): depends on the runner's CPU or memory");
    }
    on_ci
}

/// A server started with `args` (plus `--server --port 0`) whose stderr start banner is read up
/// to its `listening` row: the server and the banner.
fn start_with_banner(args: &[&str]) -> (DevServer, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args(args)
        .args(["--server", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("graphersal starts");
    let stderr = child.stderr.take().expect("stderr");
    let mut banner = Vec::new();
    let mut lines = BufReader::new(stderr).lines();
    for line in lines.by_ref() {
        let line = line.unwrap();
        let last = line.starts_with("  listening:");
        banner.push(line);
        if last {
            break;
        }
    }
    std::thread::spawn(move || lines.for_each(drop));
    let stdout = child.stdout.take().expect("stdout");
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let port = line
        .trim()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no address on stdout: {line:?}\n{}", banner.join("\n")));
    (DevServer { child, port }, banner.join("\n"))
}

/// The bytes of every file under `dir`, by relative path.
fn layer_tree(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let name = path
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

/// S3.5: `--server --layer-store` commits to the layer store (durable: a new process sees the
/// write), the base Store is never written, the banner names the layer store and its base, and
/// "Save to file" answers 409 saying the commits are durable already.
#[test]
fn a_layer_store_server_commits_to_the_layer_store() {
    let ui = ui_dir("layer-store");
    let root = ui.parent().unwrap().to_path_buf();
    let base = root.join("base");
    let layer = root.join("layer");
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&layer);
    let created = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "store",
            "create",
            base.to_str().unwrap(),
            "--from",
            "modern",
        ])
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    let base_files = layer_tree(&base);

    let (server, banner) = start_with_banner(&[
        "--graph",
        base.to_str().unwrap(),
        "--layer-store",
        layer.to_str().unwrap(),
        "--create-store",
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let port = server.port;
    assert!(banner.contains("The graph is a Store on disk."), "{banner}");
    assert!(banner.contains("LAYER STORE"), "{banner}");
    assert!(banner.contains(layer.to_str().unwrap()), "{banner}");
    assert!(banner.contains("  base:"), "{banner}");
    let wrote = execute(
        port,
        r#"g.add_v("person").property("name", "zed").iterate()"#,
    );
    assert_eq!(wrote["ok"], true, "{wrote}");
    let origin = execute(port, r#"g.v().has("name", "zed").layer().next()"#);
    assert_eq!(origin["ok"], true, "{origin}");
    let saved = post(port, "/api/v1/save", "{}");
    assert_eq!(saved.status, 409, "{}", saved.body);
    assert!(
        saved.body.contains("layer store") && saved.body.contains("already durable"),
        "{}",
        saved.body
    );
    drop(server);

    // A new process over the same base sees the commit; the base is unchanged.
    let out = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "--graph",
            base.to_str().unwrap(),
            "--layer-store",
            layer.to_str().unwrap(),
            "-e",
            r#"g.v().has("name", "zed").count().next()"#,
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
    assert_eq!(layer_tree(&base), base_files, "the base store was written");
    let _ = std::fs::remove_dir_all(&root);
}

/// S3.5: "Save to file" of an in-memory `--layer` over a graph file says that the layer is kept
/// in memory (not that the graph came from no file), and the file stays as it was.
#[test]
fn save_of_an_in_memory_layer_says_it_is_a_layer() {
    let ui = ui_dir("layer-save");
    let file = ui.parent().unwrap().join("graph.json");
    let exported = Command::new(env!("CARGO_BIN_EXE_graphersal"))
        .args([
            "-e",
            &format!("g.export_graphson({:?})", file.to_str().unwrap()),
        ])
        .output()
        .unwrap();
    assert!(exported.status.success(), "{exported:?}");
    let bytes = std::fs::read(&file).unwrap();
    let server = start(&[
        "--graph",
        file.to_str().unwrap(),
        "--layer",
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let wrote = execute(server.port, r#"g.add_v("person").iterate()"#);
    assert_eq!(wrote["ok"], true, "{wrote}");
    let saved = post(server.port, "/api/v1/save", "{}");
    assert_eq!(saved.status, 409, "{}", saved.body);
    assert!(
        saved.body.contains("layer kept in memory") && !saved.body.contains("did not come"),
        "{}",
        saved.body
    );
    drop(server);
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
}

/// The dev server over `--layer` (stage 3.5): `GET /api/v1/graph` carries `layer` (base name,
/// counts), the drawing carries the origin columns, and `POST /api/v1/layer/diff` answers the
/// layer's changes; a server without `--layer` answers no `layer` and an empty diff.
#[test]
fn a_layer_server_answers_its_layer_info_origins_and_diff() {
    let ui = ui_dir("layer-diff");
    let server = start(&[
        "--graph",
        "modern",
        "--layer",
        "--ui-dir",
        ui.to_str().unwrap(),
    ]);
    let info = get(server.port, "/api/v1/graph").json();
    assert_eq!(info["layer"]["added"]["vertices"], 0, "{info}");
    let wrote = execute(
        server.port,
        r#"g.add_v("person").property(T.id, "ada").iterate(); g.v(1).property("age", 30).iterate()"#,
    );
    assert_eq!(wrote["ok"], true, "{wrote}");
    let info = get(server.port, "/api/v1/graph").json();
    assert_eq!(info["layer"]["added"]["vertices"], 1, "{info}");
    assert_eq!(info["layer"]["modified"]["vertices"], 1, "{info}");
    let view = post(server.port, "/api/ui/graph-view", r#"{"maxNodes": 100}"#).json();
    let origins: Vec<(Value, Value)> = view["vertexIds"]
        .as_array()
        .unwrap()
        .iter()
        .cloned()
        .zip(view["vertexOrigin"].as_array().unwrap().iter().cloned())
        .collect();
    assert!(origins.contains(&("ada".into(), "added".into())), "{view}");
    assert!(origins.contains(&("1".into(), "modified".into())), "{view}");
    let diff = post(server.port, "/api/v1/layer/diff", r#"{"kinds": "vertex"}"#);
    assert_eq!(diff.status, 200, "{}", diff.body);
    let diff = diff.json();
    assert!(diff["diff"].is_object(), "{diff}");
    assert_eq!(diff["diff"]["added"][0]["id"], "ada", "{diff}");
    assert_eq!(diff["diff"]["modified"][0]["id"], "1", "{diff}");
    drop(server);

    let plain = start(&["--graph", "modern", "--ui-dir", ui.to_str().unwrap()]);
    assert!(
        get(plain.port, "/api/v1/graph")
            .json()
            .get("layer")
            .is_none()
    );
    let diff = post(plain.port, "/api/v1/layer/diff", "{}").json();
    assert_eq!(diff["diff"]["added"], serde_json::json!([]), "{diff}");
}

/// MCP on `--layer` (layered-graph plan S5.4): `initialize`'s instructions name the layer steps
/// at once (the CLI tells the context the graph is a layer: no job at `initialize`) and
/// `graph_info` carries the `layer` block; on a plain graph neither.
#[test]
fn mcp_on_a_layer_shows_the_layer() {
    let init = |port: u16| -> String {
        mcp_post(
            port,
            &[],
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}"#,
        )
        .json()["result"]["instructions"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let server = start(&["--graph", "modern", "--layer", "--mcp"]);
    let instructions = init(server.port);
    assert!(
        instructions.contains("This graph is a LAYER") && instructions.contains("`g.layer_diff()`"),
        "{instructions}"
    );
    let mut mcp = McpClient::connect(server.port, &[]);
    let (error, text) = mcp.call("graph_info", serde_json::json!({}));
    assert!(!error, "{text}");
    let info: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(info["layer"]["base"], "modern", "{info}");
    assert!(info["layer"]["base_ref"]["graph_id"].is_string(), "{info}");
    drop(server);

    let server = start(&["--graph", "modern", "--mcp"]);
    assert!(!init(server.port).contains("layer_diff"));
    let mut mcp = McpClient::connect(server.port, &[]);
    let (_, text) = mcp.call("graph_info", serde_json::json!({}));
    let info: Value = serde_json::from_str(&text).unwrap();
    assert!(info.get("layer").is_none(), "{info}");
}
