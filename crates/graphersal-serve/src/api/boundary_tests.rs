//! Unit tests of the HTTP boundary without an HTTP library: a [`Context`] on a real session
//! thread (the `modern` sample), requests built as [`Request`] values and answered by
//! [`handle`]. Routing, the body limit, the `Host`/`Origin` checks, cancellation, the host's
//! hooks and a refusing job queue.

use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};

use graphersal_session::SessionPresets;
use serde_json::{Value, json};

use crate::context::{
    Busy, BusyReason, Client, Context, FEED_OTHER_IDENTITY, Hooks, Job, JobQueue, RequestFilter,
    Runner, spawn_session,
};
use crate::host_check::{Exposure, HostCheck, HostRules};
use crate::http::{HttpError, MAX_BODY_BYTES, Method, Request, Response};
use crate::ui::Ui;
use crate::{handle, runs::Runs};

const PORT: u16 = 8080;
const HOST: &str = "127.0.0.1:8080";

/// A loopback server's checks on [`PORT`].
fn check() -> HostCheck {
    HostCheck::new(Exposure::Loopback, PORT, &format!("http://{HOST}/"))
}

/// A session thread with the `modern` sample loaded.
fn session_runner() -> Runner {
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
    Runner::Session(jobs)
}

/// A context over a fresh session thread, with `runs` shared.
fn context_with(runs: Arc<Runs>, hooks: Option<Arc<dyn Hooks>>) -> Arc<Context> {
    let builder = Context::builder(session_runner(), check()).runs(runs);
    match hooks {
        Some(hooks) => builder.hooks(hooks).build(),
        None => builder.build(),
    }
}

fn context() -> Arc<Context> {
    context_with(Arc::new(Runs::default()), None)
}

/// A request with `Host` set to this server.
fn request<'a>(method: Method, url: &str, body: &'a [u8]) -> Request<'a> {
    Request::new(method, url, Cursor::new(body)).with_header("Host", HOST)
}

/// A JSON request with `Host`, `Content-Type` and the declared length.
fn json_request<'a>(url: &str, body: &'a [u8]) -> Request<'a> {
    request(Method::Post, url, body)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()))
}

fn body_json(response: &Response) -> Value {
    serde_json::from_slice(response.body()).expect("a JSON answer")
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .iter()
        .find(|(field, _)| field.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[test]
fn methods_parse_case_sensitively_and_print_their_names() {
    assert_eq!(Method::parse("GET"), Method::Get);
    assert_eq!(Method::parse("DELETE"), Method::Delete);
    assert_eq!(Method::parse("get"), Method::Other("get".into()));
    assert_eq!(Method::parse("BREW").to_string(), "BREW");
    assert_eq!(Method::Post.as_str(), "POST");
}

#[test]
fn the_api_routes_known_endpoints_and_refuses_the_rest() {
    let context = context();
    let info = handle(&context, request(Method::Get, "/api/info", b""));
    assert_eq!(info.status(), 200);
    assert_eq!(
        body_json(&info)["server"]["name"],
        crate::DEFAULT_SERVER_NAME
    );
    assert_eq!(body_json(&info)["read_only"], false);
    assert_eq!(body_json(&info)["mcp"], Value::Null);
    assert_eq!(
        header(&info, "Content-Type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(header(&info, "Cache-Control"), Some("no-store"));

    let executed = handle(
        &context,
        json_request(
            "/api/ui/execute",
            br#"{"script": "g.v().has_label(\"person\").count().next()"}"#,
        ),
    );
    assert_eq!(executed.status(), 200);
    assert!(
        String::from_utf8_lossy(executed.body()).contains('4'),
        "{}",
        String::from_utf8_lossy(executed.body())
    );

    let unknown = handle(&context, request(Method::Get, "/api/v1/nowhere", b""));
    assert_eq!(unknown.status(), 404);
    assert_eq!(
        body_json(&unknown)["detail"],
        "unknown endpoint /api/v1/nowhere"
    );

    let wrong_method = handle(&context, request(Method::Delete, "/api/info", b""));
    assert_eq!(wrong_method.status(), 405);
    assert_eq!(
        body_json(&wrong_method)["detail"],
        "method DELETE is not allowed on /api/info"
    );
    let static_post = handle(&context, request(Method::Post, "/index.html", b""));
    assert_eq!(static_post.status(), 405);

    let openapi = handle(&context, request(Method::Get, "/openapi.json", b""));
    assert_eq!(openapi.status(), 200);
    assert_eq!(
        body_json(&openapi)["info"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    // Without the MCP endpoint `/mcp` answers 404, like a server started without `--mcp`.
    let mcp = handle(&context, json_request("/mcp", b"{}"));
    assert_eq!(mcp.status(), 404);
    assert_eq!(
        body_json(&mcp)["detail"],
        "the MCP endpoint is off: start the server with --mcp"
    );
}

#[test]
fn static_files_come_from_the_ui_directory_and_stay_inside_it() {
    let dir = std::env::temp_dir().join(format!("graphersal_serve_ui_{}", std::process::id()));
    std::fs::create_dir_all(dir.join("js")).unwrap();
    std::fs::write(dir.join("index.html"), "<p>ui</p>").unwrap();
    std::fs::write(dir.join("js/x.js"), "export {}").unwrap();
    let ui = Ui::resolve(dir.to_str(), "unused").unwrap();
    let context = Context::builder(session_runner(), check()).ui(ui).build();
    let index = handle(&context, request(Method::Get, "/", b""));
    assert_eq!(index.status(), 200);
    assert_eq!(index.body(), b"<p>ui</p>");
    assert_eq!(
        header(&index, "Content-Type"),
        Some("text/html; charset=utf-8")
    );
    let module = handle(&context, request(Method::Get, "/js/x.js", b""));
    assert_eq!(module.status(), 200);
    assert_eq!(
        header(&module, "Content-Type"),
        Some("text/javascript; charset=utf-8")
    );
    for escape in [
        "/../Cargo.toml",
        "/js/%2e%2e/%2e%2e/etc/passwd",
        "/missing.js",
    ] {
        assert_eq!(
            handle(&context, request(Method::Get, escape, b"")).status(),
            404,
            "{escape}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    let missing = Ui::resolve(Some("/no/such/ui/dir"), "unused")
        .err()
        .expect("a missing directory is refused");
    assert!(
        missing.to_string().contains("(--ui-dir) is not usable"),
        "{missing}"
    );
}

#[test]
fn bodies_are_json_and_limited() {
    let context = context();
    // Not JSON: 415.
    let text = handle(
        &context,
        request(Method::Post, "/api/ui/execute", b"{}").with_header("Content-Type", "text/plain"),
    );
    assert_eq!(text.status(), 415);
    // A declared body beyond the limit: 413 before anything is read.
    let declared = handle(
        &context,
        request(Method::Post, "/api/ui/execute", b"{}")
            .with_header("Content-Type", "application/json")
            .with_body_length(Some(MAX_BODY_BYTES + 1)),
    );
    assert_eq!(declared.status(), 413);
    // A body longer than the limit without a declared length: 413 after reading one byte too
    // many.
    let big = vec![b' '; MAX_BODY_BYTES + 10];
    let undeclared = handle(
        &context,
        request(Method::Post, "/api/ui/execute", &big)
            .with_header("Content-Type", "application/json"),
    );
    assert_eq!(undeclared.status(), 413);
    assert_eq!(
        body_json(&undeclared)["detail"],
        format!("the body is larger than {MAX_BODY_BYTES} bytes")
    );
    // Malformed JSON, a body that is no object, a missing field: 400.
    for body in [&b"{"[..], b"[1]", b"{}"] {
        let answer = handle(&context, json_request("/api/ui/execute", body));
        assert_eq!(
            answer.status(),
            400,
            "{}",
            String::from_utf8_lossy(answer.body())
        );
    }
}

#[test]
fn foreign_hosts_and_origins_are_refused() {
    let context = context();
    let no_host = handle(
        &context,
        Request::new(Method::Get, "/api/info", Cursor::new(&b""[..])),
    );
    assert_eq!(no_host.status(), 403);
    let rebinding = handle(
        &context,
        Request::new(Method::Get, "/api/info", Cursor::new(&b""[..]))
            .with_header("Host", "evil.example:8080"),
    );
    assert_eq!(rebinding.status(), 403);
    assert!(
        body_json(&rebinding)["detail"]
            .as_str()
            .unwrap()
            .starts_with("unknown Host: use http://127.0.0.1:8080/"),
        "{}",
        body_json(&rebinding)
    );
    let cross_site = handle(
        &context,
        request(Method::Get, "/api/info", b"").with_header("Origin", "http://evil.example"),
    );
    assert_eq!(cross_site.status(), 403);
    assert_eq!(
        body_json(&cross_site)["detail"],
        "cross-origin request from http://evil.example refused"
    );
    let same_site = handle(
        &context,
        request(Method::Get, "/api/info", b"").with_header("Origin", "http://localhost:8080"),
    );
    assert_eq!(same_site.status(), 200);
    // The header name is case-insensitive.
    let lower = handle(
        &context,
        Request::new(Method::Get, "/api/info", Cursor::new(&b""[..])).with_header("host", HOST),
    );
    assert_eq!(lower.status(), 200);

    // The network rules: addresses and dotless names on any port, a fully qualified name only
    // when allowed; the origin must be the request's own.
    let allowed = vec!["kb.example.com".to_string()];
    let network = HostRules::new(Exposure::Network, None, &allowed);
    assert!(network.is_own_host("192.168.1.5:9000", PORT));
    assert!(network.is_own_host("graphersal", PORT));
    assert!(!network.is_own_host("rebind.attacker.com", PORT));
    assert!(network.is_own_host("KB.example.com:443", PORT));
    assert!(network.is_own_origin("https://kb.example.com", "localhost:8080", PORT));
    assert!(!network.is_own_origin("http://10.0.0.9:8080", "10.0.0.1:8080", PORT));
    let message =
        HostCheck::new(Exposure::Network, PORT, "http://127.0.0.1:8080/").unknown_host_message();
    assert!(message.contains("--allowed-host"), "{message}");
}

/// A context whose session serves an empty layer over the `modern` sample (the CLI's
/// `--layer`).
fn layer_context() -> Arc<Context> {
    let (jobs, ()) = spawn_session(
        SessionPresets::new(),
        |session| {
            let base = graphersal::storage::LayerBase::from_graph(graphersal::prelude::Graph::new(
                graphersal::TraversalGraph::tinkerpop_modern(),
            ))
            .map_err(|err| err.to_string())?
            .with_name("modern");
            let layer = base.new_layer().map_err(|err| err.to_string())?;
            session
                .load_shared(Arc::new(layer), "modern", "layer")
                .map(|_| ())
                .map_err(|err| err.to_string())
        },
        None,
    )
    .expect("the session thread starts");
    Context::builder(Runner::Session(jobs), check()).build()
}

/// The MCP host knows whether its session serves a layer (`Host::serves_layer`, the layer
/// note of the instructions) without running a job: from the builder (`layered`), else from
/// the first job, refreshed by every job that swaps the graph.
#[cfg(feature = "mcp")]
#[test]
fn the_mcp_host_knows_whether_it_serves_a_layer() {
    use graphersal_mcp::Host;
    let plain = context();
    assert!(!plain.serves_layer(), "unknown: a plain graph");
    handle(&plain, request(Method::Get, "/api/v1/graph", b""));
    assert!(!plain.serves_layer());
    let layer = layer_context();
    assert!(!layer.serves_layer(), "unknown before the first job");
    handle(&layer, request(Method::Get, "/api/v1/graph", b""));
    assert!(layer.serves_layer(), "seen by the first job");
    // A host that knows says so when it builds the context: no job needed.
    let (jobs, ()) = spawn_session(SessionPresets::new(), |_| Ok::<(), String>(()), None)
        .expect("the session thread starts");
    let told = Context::builder(Runner::Session(jobs), check())
        .layered(true)
        .build();
    assert!(told.serves_layer());
}

/// `POST /api/v1/layer/diff`: the session's `layer_diff` (an empty diff on a plain graph, the
/// layer's changes on a layer, `{ok: false, error}` for a bad spec), JSON bodies only, POST
/// only, behind the Host/Origin checks like every API route.
#[test]
fn the_layer_diff_endpoint_answers_the_sessions_diff() {
    let empty = json!({"added": [], "removed": [], "modified": [], "truncated": false});
    let plain = context();
    let answer = handle(&plain, json_request("/api/v1/layer/diff", b"{}"));
    assert_eq!(answer.status(), 200);
    assert_eq!(body_json(&answer), json!({"ok": true, "diff": empty}));
    let info = handle(&plain, request(Method::Get, "/api/v1/graph", b""));
    assert!(
        body_json(&info).get("layer").is_none(),
        "{}",
        body_json(&info)
    );

    let layer = layer_context();
    let info = body_json(&handle(&layer, request(Method::Get, "/api/v1/graph", b"")));
    assert_eq!(info["layer"]["base"], "modern", "{info}");
    let written = handle(
        &layer,
        json_request(
            "/api/ui/execute",
            br#"{"script": "g.v(1).property(\"age\", 30).iterate(); g.add_v(\"person\").iterate()"}"#,
        ),
    );
    assert_eq!(
        written.status(),
        200,
        "{}",
        String::from_utf8_lossy(written.body())
    );
    let answer = body_json(&handle(&layer, json_request("/api/v1/layer/diff", b"{}")));
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(
        answer["diff"]["added"].as_array().unwrap().len(),
        1,
        "{answer}"
    );
    assert_eq!(
        answer["diff"]["modified"][0]["properties"]["age"],
        json!({"base": 29, "layer": 30}),
        "{answer}"
    );
    let vertices_only = body_json(&handle(
        &layer,
        json_request("/api/v1/layer/diff", br#"{"kinds": "edge"}"#),
    ));
    assert_eq!(vertices_only["diff"], empty, "{vertices_only}");
    let info = body_json(&handle(&layer, request(Method::Get, "/api/v1/graph", b"")));
    assert_eq!(info["layer"]["added"]["vertices"], 1, "{info}");
    assert_eq!(info["layer"]["modified"]["vertices"], 1, "{info}");

    let bad = body_json(&handle(
        &layer,
        json_request("/api/v1/layer/diff", br#"{"limit": 0}"#),
    ));
    assert_eq!(bad["status"], 400, "{bad}");
    assert_eq!(bad["code"], 1000, "{bad}");
    assert!(
        bad["detail"]
            .as_str()
            .unwrap()
            .contains("limit must be a positive integer"),
        "{bad}"
    );
    let wrong_method = handle(&layer, request(Method::Get, "/api/v1/layer/diff", b""));
    assert_eq!(wrong_method.status(), 405);
    assert_eq!(
        body_json(&wrong_method)["detail"],
        "method GET is not allowed on /api/v1/layer/diff"
    );
    let not_json = handle(
        &layer,
        request(Method::Post, "/api/v1/layer/diff", b"{}").with_body_length(Some(2)),
    );
    assert_eq!(not_json.status(), 415);
    let cross_site = handle(
        &layer,
        json_request("/api/v1/layer/diff", b"{}").with_header("Origin", "http://evil.example"),
    );
    assert_eq!(cross_site.status(), 403);
    let foreign_host = handle(
        &layer,
        Request::new(Method::Post, "/api/v1/layer/diff", Cursor::new(&b"{}"[..]))
            .with_header("Host", "evil.example:8080")
            .with_header("Content-Type", "application/json")
            .with_body_length(Some(2)),
    );
    assert_eq!(foreign_host.status(), 403);
}

/// `POST /api/v1/layer/reset`: the session's `reset_layer` (one commit; the layer stays, now equal
/// to its base), `{ok: false, error}` on a plain graph, POST only (its access class: the test
/// `a_layer_reset_is_a_write` of `api/access.rs`).
#[test]
fn the_layer_reset_endpoint_discards_the_layers_changes() {
    let plain = context();
    let refused = handle(&plain, json_request("/api/v1/layer/reset", b"{}"));
    assert_eq!(refused.status(), 400);
    let refused = body_json(&refused);
    assert_eq!(refused["code"], 1000, "{refused}");

    let layer = layer_context();
    let written = handle(
        &layer,
        json_request(
            "/api/ui/execute",
            br#"{"script": "g.v(1).property(\"age\", 30).iterate(); g.add_v(\"person\").iterate()"}"#,
        ),
    );
    assert_eq!(written.status(), 200);
    let answer = body_json(&handle(&layer, json_request("/api/v1/layer/reset", b"{}")));
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["reset"]["added"]["vertices"], 1, "{answer}");
    assert_eq!(answer["reset"]["modified"]["vertices"], 1, "{answer}");
    assert_eq!(answer["info"]["layer"]["added"]["vertices"], 0, "{answer}");
    let diff = body_json(&handle(&layer, json_request("/api/v1/layer/diff", b"{}")));
    assert_eq!(
        diff["diff"],
        json!({"added": [], "removed": [], "modified": [], "truncated": false}),
        "{diff}"
    );
    let wrong_method = handle(&layer, request(Method::Get, "/api/v1/layer/reset", b""));
    assert_eq!(wrong_method.status(), 405);
}

/// Waits until `runs` holds `n` runs: the test follows the server, not the clock.
fn wait_for_runs(runs: &Runs, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while runs.len() != n {
        assert!(Instant::now() < deadline, "the runs never reached {n}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_cancel_reaches_only_the_clients_own_run() {
    const ENDLESS: &str = "g.inject(1).repeat(__.identity()).times(100000000).count().next()";
    let runs = Arc::new(Runs::default());
    let context = context_with(runs.clone(), None);
    let body = json!({ "script": ENDLESS, "run_id": 1 }).to_string();
    let running = {
        let context = context.clone();
        std::thread::spawn(move || {
            handle(
                &context,
                json_request("/api/ui/execute", body.as_bytes())
                    .with_header("X-Graphersal-Client", "tab-a"),
            )
        })
    };
    wait_for_runs(&runs, 1);
    // Another client's Stop and another run id of the same client reach nothing.
    let other = handle(
        &context,
        json_request("/api/v1/cancel", br#"{"run_id": 1}"#)
            .with_header("X-Graphersal-Client", "tab-b"),
    );
    assert_eq!(body_json(&other)["cancelled"], false);
    let wrong_id = handle(
        &context,
        json_request("/api/v1/cancel", br#"{"run_id": 2}"#)
            .with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&wrong_id)["cancelled"], false);
    let own = handle(
        &context,
        json_request("/api/v1/cancel", br#"{"run_id": 1}"#)
            .with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&own)["cancelled"], true);
    let answer = running.join().unwrap();
    assert_eq!(answer.status(), 200);
    let text = String::from_utf8_lossy(answer.body()).to_lowercase();
    assert!(text.contains("cancel"), "{text}");
    // The run ended: nothing left to cancel; a body-less Stop of the client answers false.
    wait_for_runs(&runs, 0);
    let stop = handle(
        &context,
        request(Method::Post, "/api/v1/cancel", b"").with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&stop)["cancelled"], false);
    // A run_id that is not an integer is refused.
    let bad = handle(
        &context,
        json_request("/api/v1/cancel", br#"{"run_id": "7"}"#),
    );
    assert_eq!(bad.status(), 400);
}

/// A host's request filter for the run ownership tests: the identity is the request's
/// `X-User` (none without it).
struct UserFilter;

impl RequestFilter for UserFilter {
    fn filter(&self, request: &mut Request<'_>) -> Result<(), HttpError> {
        if let Some(user) = request.header("X-User").map(str::to_string) {
            request.set_identity(user);
        }
        Ok(())
    }
}

/// A context behind [`UserFilter`], with `runs` shared.
fn context_with_identities(runs: Arc<Runs>) -> Arc<Context> {
    Context::builder(session_runner(), check())
        .runs(runs)
        .filter(Arc::new(UserFilter))
        .build()
}

/// A request of `user` (none: anonymous) from the page `tab`.
fn as_user<'a>(request: Request<'a>, user: Option<&str>, tab: &str) -> Request<'a> {
    let request = request.with_header("X-Graphersal-Client", tab);
    match user {
        Some(user) => request.with_header("X-User", user),
        None => request,
    }
}

/// Starts the endless query `run_id` `r1` of `user` from the page `tab` on its own thread.
fn start_endless(
    context: &Arc<Context>,
    user: Option<&'static str>,
    tab: &'static str,
) -> std::thread::JoinHandle<Response> {
    const ENDLESS: &str = "g.inject(1).repeat(__.identity()).times(100000000).count().next()";
    let context = context.clone();
    std::thread::spawn(move || {
        let body = json!({ "script": ENDLESS, "run_id": 1 }).to_string();
        handle(
            &context,
            as_user(json_request("/api/ui/execute", body.as_bytes()), user, tab),
        )
    })
}

/// `POST /api/v1/cancel` of `user` from the page `tab`: the run `r1`, or every run of the page.
fn cancel_as(context: &Arc<Context>, user: Option<&str>, tab: &str, run_id: bool) -> Value {
    let request = if run_id {
        json_request("/api/v1/cancel", br#"{"run_id": 1}"#)
    } else {
        request(Method::Post, "/api/v1/cancel", b"")
    };
    body_json(&handle(context, as_user(request, user, tab)))["cancelled"].clone()
}

/// SEC M3: the page id `X-Graphersal-Client` is chosen by the client, so a run belongs to the
/// request's identity AND the page id; another identity (anonymous included) with the same page
/// id cancels nothing, the same identity does.
#[test]
fn a_cancel_reaches_only_runs_of_the_same_identity() {
    let runs = Arc::new(Runs::default());
    let context = context_with_identities(runs.clone());
    let running = start_endless(&context, Some("alice"), "tab");
    wait_for_runs(&runs, 1);
    for run_id in [true, false] {
        assert_eq!(cancel_as(&context, Some("bob"), "tab", run_id), false);
        assert_eq!(cancel_as(&context, None, "tab", run_id), false);
        // An identity that only looks like a prefix of alice's key reaches nothing either.
        assert_eq!(cancel_as(&context, Some("alic"), "tab", run_id), false);
    }
    assert_eq!(runs.len(), 1, "the run still runs");
    assert_eq!(cancel_as(&context, Some("alice"), "tab", true), true);
    let answer = running.join().unwrap();
    let text = String::from_utf8_lossy(answer.body()).to_lowercase();
    assert!(text.contains("cancel"), "{text}");
    wait_for_runs(&runs, 0);

    // The same identity from the page without a run_id (Stop of every run of the page).
    let running = start_endless(&context, Some("alice"), "tab");
    wait_for_runs(&runs, 1);
    assert_eq!(cancel_as(&context, Some("alice"), "tab", false), true);
    running.join().unwrap();
    wait_for_runs(&runs, 0);
}

/// Without an identity the run belongs to the page id as before: an anonymous request with the
/// same `X-Graphersal-Client` cancels it (the CLI's dev server has no identities); an
/// identified one does not.
#[test]
fn without_an_identity_a_run_belongs_to_the_page_id_as_before() {
    let runs = Arc::new(Runs::default());
    let context = context_with_identities(runs.clone());
    let running = start_endless(&context, None, "tab");
    wait_for_runs(&runs, 1);
    assert_eq!(cancel_as(&context, Some("alice"), "tab", true), false);
    assert_eq!(cancel_as(&context, None, "other-tab", true), false);
    assert_eq!(cancel_as(&context, None, "tab", true), true);
    running.join().unwrap();
    wait_for_runs(&runs, 0);
}

/// The run key: plain without an identity, prefixed by the identity's length and the identity
/// with one, so no identity and page id pair gives another pair's key.
#[test]
fn the_run_key_starts_with_the_identity_and_its_length() {
    let mut client = Client::with_detail("tab", None);
    assert_eq!(client.pool_key(), "page:tab");
    client.identity = Some("alice".into());
    assert_eq!(client.pool_key(), "5:alice/page:tab");
    // "a/page:b" + page "c" vs "a" + page "b/page:c" (not a valid page id, but still apart).
    let mut one = Client::with_detail("c", None);
    one.identity = Some("a/page:b".into());
    let mut two = Client::with_detail("b/page:c", None);
    two.identity = Some("a".into());
    assert_ne!(one.pool_key(), two.pool_key());
}

/// `GET /api/v1/changes` names the page of a change only to a request of the same identity:
/// another identity (anonymous included) sees [`FEED_OTHER_IDENTITY`], never the page id.
#[test]
fn the_change_feed_hides_the_page_ids_of_other_identities() {
    let context = context_with_identities(Arc::new(Runs::default()));
    let write = json!({ "script": "g.add_v(\"thing\").iterate()" }).to_string();
    let written = handle(
        &context,
        as_user(
            json_request("/api/ui/execute", write.as_bytes()),
            Some("alice"),
            "alice-tab",
        ),
    );
    assert_eq!(written.status(), 200);
    let written = handle(
        &context,
        as_user(
            json_request("/api/ui/execute", write.as_bytes()),
            None,
            "anon-tab",
        ),
    );
    assert_eq!(written.status(), 200);
    let feed_of = |user: Option<&str>| {
        let feed = body_json(&handle(
            &context,
            as_user(request(Method::Get, "/api/v1/changes", b""), user, "reader"),
        ));
        feed["recent"]
            .as_array()
            .expect("recent changes")
            .iter()
            .map(|change| change["by"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(feed_of(Some("alice")), ["alice-tab", FEED_OTHER_IDENTITY]);
    assert_eq!(
        feed_of(Some("bob")),
        [FEED_OTHER_IDENTITY, FEED_OTHER_IDENTITY]
    );
    assert_eq!(feed_of(None), [FEED_OTHER_IDENTITY, "anon-tab"]);
}

/// A host adding an `/api/info` field, a process statistic and an endpoint of its own.
struct TestHooks;

impl Hooks for TestHooks {
    fn add_info(&self, _context: &Context, info: &mut Value) {
        info["host"] = json!("test");
    }

    fn add_process_statistics(&self, _context: &Context, statistics: &mut Value) {
        statistics["process"]["test"] = json!(true);
    }

    fn route(
        &self,
        _context: &Arc<Context>,
        request: &mut Request<'_>,
        endpoint: &str,
        _query: &str,
        client: &str,
    ) -> Option<Result<Response, HttpError>> {
        (endpoint == "extra").then(|| match request.method() {
            Method::Get => Ok(Response::json(200, &json!({ "client": client }))),
            _ => Err(HttpError::new(405, "GET only")),
        })
    }
}

#[test]
fn the_hosts_hooks_add_fields_and_endpoints() {
    let context = context_with(Arc::new(Runs::default()), Some(Arc::new(TestHooks)));
    let info = handle(&context, request(Method::Get, "/api/info", b""));
    assert_eq!(body_json(&info)["host"], "test");
    let statistics = handle(&context, request(Method::Get, "/api/v1/statistics", b""));
    assert_eq!(statistics.status(), 200);
    assert_eq!(body_json(&statistics)["process"]["test"], true);
    let extra = handle(
        &context,
        request(Method::Get, "/api/v1/extra", b"").with_header("X-Graphersal-Client", "tab-x"),
    );
    assert_eq!(extra.status(), 200);
    assert_eq!(body_json(&extra)["client"], "tab-x");
    let refused = handle(&context, request(Method::Post, "/api/v1/extra", b""));
    assert_eq!(refused.status(), 405);
    assert_eq!(body_json(&refused)["detail"], "GET only");
    // An endpoint neither knows: 404.
    let unknown = handle(&context, request(Method::Get, "/api/v1/other", b""));
    assert_eq!(unknown.status(), 404);
}

#[test]
fn the_ui_profile_is_answered_in_the_info_only_when_set() {
    // Without one the field is absent (the UI shows its built-in `full` profile).
    let info = body_json(&handle(&context(), request(Method::Get, "/api/info", b"")));
    assert!(info.get("ui_profile").is_none(), "{info}");
    // A name and an object pass through unchanged (the UI validates them).
    for profile in [
        json!("demo"),
        json!({"name": "memory", "title": "Memory", "startTab": "overview",
               "can": {}, "tabs": [{"id": "overview", "title": "Overview",
               "module": "overview.js"}], "files": "/memory/"}),
    ] {
        let context = Context::builder(session_runner(), check())
            .ui_profile(profile.clone())
            .build();
        let info = body_json(&handle(&context, request(Method::Get, "/api/info", b"")));
        assert_eq!(info["ui_profile"], profile);
        assert_eq!(info["server"]["name"], crate::DEFAULT_SERVER_NAME);
    }
}

#[test]
fn every_info_names_the_protocol_and_the_host_sets_its_name_and_dev() {
    // The default: the protocol marker, the default host name, not a development server.
    let info = body_json(&handle(&context(), request(Method::Get, "/api/info", b"")));
    assert_eq!(info["api"], crate::API);
    assert_eq!(info["api"], "graphersal-database/1");
    assert_eq!(info["server"]["name"], "graphersal-dev");
    assert_eq!(info["server"]["name"], crate::DEFAULT_SERVER_NAME);
    assert_eq!(info["dev"], false);
    // A host names itself and says it is a development server; the protocol stays.
    let context = Context::builder(session_runner(), check())
        .server_name("graphersal-server")
        .dev(true)
        .build();
    let info = body_json(&handle(&context, request(Method::Get, "/api/info", b"")));
    assert_eq!(info["api"], crate::API);
    assert_eq!(info["server"]["name"], "graphersal-server");
    assert_eq!(info["dev"], true);
    // A mounted context answers the marker as well.
    let context = Context::builder(session_runner(), check())
        .mount_path(Some("/db/acme".into()))
        .build();
    let info = body_json(&handle(&context, request(Method::Get, "/api/info", b"")));
    assert_eq!(info["api"], crate::API);
}

/// A queue that refuses every job (the read-only serving mode's pool when full).
struct FullQueue;

impl JobQueue for FullQueue {
    fn submit(&self, _key: &str, _job: Job) -> Result<(), Busy> {
        Err(Busy::new(BusyReason::QueueFull, "the queue is full"))
    }

    fn status(&self) -> Value {
        json!({ "workers": 0 })
    }
}

#[test]
fn a_refusing_job_queue_answers_503_with_retry_after() {
    let context = Context::builder(Runner::Queue(Arc::new(FullQueue)), check()).build();
    let busy = handle(&context, request(Method::Get, "/api/v1/graph", b""));
    assert_eq!(busy.status(), 503);
    assert_eq!(header(&busy, "Retry-After"), Some("1"));
    assert_eq!(body_json(&busy)["detail"], "the queue is full");
    // The read-only serving mode: `serving` in `/api/info` (answered without the queue), and no
    // scheduled jobs.
    let info = handle(&context, request(Method::Get, "/api/info", b""));
    assert_eq!(info.status(), 200);
    assert_eq!(body_json(&info)["serving"]["workers"], 0);
    let jobs = handle(
        &context,
        json_request("/api/v1/jobs/run", br#"{"name": "checkpoint"}"#),
    );
    assert_eq!(jobs.status(), 409);
}

#[cfg(feature = "mcp")]
#[test]
fn the_mcp_endpoint_answers_through_the_boundary() {
    let mcp = graphersal_mcp::Mcp::new(true, None, false);
    let context = Context::builder(session_runner(), check())
        .mcp(Some(mcp))
        .build();
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "boundary-test", "version": "1"}},
    })
    .to_string();
    let answer = handle(
        &context,
        json_request("/mcp", initialize.as_bytes()).with_header("Accept", "application/json"),
    );
    assert_eq!(
        answer.status(),
        200,
        "{}",
        String::from_utf8_lossy(answer.body())
    );
    let session = header(&answer, "Mcp-Session-Id")
        .expect("a session id")
        .to_string();
    assert_eq!(body_json(&answer)["id"], 1);
    // The endpoint reads the graph through the context's session thread.
    let call = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "query", "arguments": {"script": "g.v().count().next()"}},
    })
    .to_string();
    let answer = handle(
        &context,
        json_request("/mcp", call.as_bytes())
            .with_header("Accept", "application/json")
            .with_header("Mcp-Session-Id", &session),
    );
    assert_eq!(answer.status(), 200);
    let text = body_json(&answer)["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(text.contains('6'), "{text}");
    // `/api/info` names the endpoint, read-only.
    let info = handle(&context, request(Method::Get, "/api/info", b""));
    assert_eq!(body_json(&info)["mcp"]["read_only"], true);
}

/// Every error answer is an RFC 9457 problem document (stage A of the API fix): media type
/// `application/problem+json`, the code of the table with its title, status and `type` URI, a
/// `detail`; one request per kind of failure the boundary answers.
#[test]
fn every_error_answer_is_a_problem_document() {
    use graphersal_session::problem::{ProblemCode, codes};
    let plain = context();
    let allow_list = Context::builder(session_runner(), check())
        .api_allow_list(
            graphersal_session::queries::SavedQuerySelection::all(),
            graphersal::auth::AccessPolicy::read_only(),
        )
        .build();
    let huge = vec![b' '; crate::MAX_BODY_BYTES + 1];
    let cases: Vec<(&Arc<Context>, Request<'_>, ProblemCode)> = vec![
        (
            &plain,
            request(Method::Get, "/api/v1/nowhere", b""),
            codes::UNKNOWN_ENDPOINT,
        ),
        (
            &plain,
            request(Method::Delete, "/api/v1/info", b""),
            codes::METHOD_NOT_ALLOWED,
        ),
        (
            &plain,
            request(Method::Get, "/api/v1/graph-view", b""),
            codes::ENDPOINT_MOVED,
        ),
        (
            &plain,
            request(Method::Post, "/api/v1/schema/set", b"{}"),
            codes::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            &plain,
            json_request("/api/v1/advise", b"{nope"),
            codes::MALFORMED_JSON,
        ),
        (
            &plain,
            json_request("/api/v1/advise", &huge),
            codes::BODY_TOO_LARGE,
        ),
        (
            &plain,
            json_request("/api/v1/gql", b"{}"),
            codes::INVALID_REQUEST_BODY,
        ),
        (
            &plain,
            request(Method::Get, "/api/ui/element?kind=vertex", b""),
            codes::INVALID_QUERY_PARAMETER,
        ),
        (
            &plain,
            json_request("/api/v1/queries/define", b"{}"),
            codes::INVALID_SAVED_QUERY,
        ),
        (
            &plain,
            json_request("/api/v1/indexes/create", b"{}"),
            codes::INVALID_DEFINITION,
        ),
        (
            &plain,
            json_request("/api/v1/layer/reset", b"{}"),
            codes::INVALID_REQUEST,
        ),
        (
            &plain,
            json_request("/api/v1/store/checkpoint", b"{}"),
            codes::NO_STORE,
        ),
        (
            &plain,
            request(Method::Get, "/api/v1/admin/runs", b""),
            codes::FEATURE_OFF,
        ),
        (
            &plain,
            request(Method::Post, "/mcp", b"{}"),
            codes::FEATURE_OFF,
        ),
        (
            &plain,
            json_request("/api/v1/save", b"{}"),
            codes::NOT_SAVEABLE,
        ),
        (
            &plain,
            request(Method::Get, "/no-such-file.js", b""),
            codes::NOT_FOUND,
        ),
        (
            &plain,
            json_request("/api/v1/cancel", b"{\"run_id\": \"7\"}"),
            codes::INVALID_RUN_ID,
        ),
        (
            &plain,
            Request::new(Method::Get, "/api/v1/info", Cursor::new(&b""[..]))
                .with_header("Host", "evil.example:8080"),
            codes::HOST_REJECTED,
        ),
        (
            &plain,
            request(Method::Get, "/api/v1/info", b"").with_header("Origin", "http://evil.example"),
            codes::ORIGIN_REJECTED,
        ),
        (
            &allow_list,
            request(Method::Get, "/api/v1/graph", b""),
            codes::NOT_OFFERED,
        ),
        (
            &plain,
            json_request("/api/v1/schema/set", b"{\"vertices\": 7}"),
            codes::INVALID_SCHEMA_DOCUMENT,
        ),
        (
            &plain,
            {
                let mut marked = json_request("/api/ui/element/create", b"{}");
                marked.mark_read_only();
                marked
            },
            codes::READ_ONLY_REQUEST,
        ),
    ];
    for (context, request, code) in cases {
        let what = format!("{} {}", request.method(), request.url());
        let answer = handle(context, request);
        let body = body_json(&answer);
        assert_eq!(
            header(&answer, "Content-Type"),
            Some("application/problem+json"),
            "{what}: {body}"
        );
        assert_eq!(body["code"], code.code(), "{what}: {body}");
        assert_eq!(answer.status(), code.status(), "{what}: {body}");
        assert_eq!(body["status"], code.status(), "{what}");
        assert_eq!(body["title"], code.title(), "{what}");
        assert_eq!(body["type"], code.type_uri(), "{what}");
        assert_eq!(body["retryable"], code.retryable(), "{what}");
        assert!(
            body["detail"].as_str().is_some_and(|d| !d.is_empty()),
            "{what}: {body}"
        );
        assert!(
            ProblemCode::of(code.code()).is_some(),
            "{what}: a code of the table"
        );
    }
}

/// Field errors of a refused definition are the problem's `details.errors` (the form a host
/// imitates for its own forms, server hook H12).
#[test]
fn field_errors_are_details_errors() {
    let answer = handle(
        &context(),
        json_request(
            "/api/v1/queries/define",
            br#"{"name": "", "body": "g.v()"}"#,
        ),
    );
    assert_eq!(answer.status(), 400);
    let body = body_json(&answer);
    let errors = body["details"]["errors"]
        .as_array()
        .expect("details.errors");
    assert!(!errors.is_empty(), "{body}");
    assert!(
        errors
            .iter()
            .all(|e| e["field"].is_string() && e["message"].is_string()),
        "{body}"
    );
}

#[test]
fn info_is_the_discovery_answer() {
    let info = body_json(&handle(&context(), request(Method::Get, "/api/info", b"")));
    assert_eq!(info["api"], "graphersal-database/1");
    assert_eq!(info["api_version"], crate::API_VERSION);
    assert_eq!(info["engine_version"], crate::VERSION);
    assert_eq!(info["server"]["name"], crate::DEFAULT_SERVER_NAME);
    assert_eq!(info["server"]["version"], crate::VERSION);
    for gone in ["protocol", "unstable", "name", "version"] {
        assert!(info.get(gone).is_none(), "{gone} is gone: {info}");
    }
    // Only what this context offers: no store, no MCP, no run administration.
    let capabilities: Vec<&str> = info["capabilities"]
        .as_array()
        .expect("capabilities")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for offered in [
        "gql",
        "gremlin",
        "saved_queries",
        "schema",
        "cancel",
        "if_match",
    ] {
        assert!(
            capabilities.contains(&offered),
            "{offered}: {capabilities:?}"
        );
    }
    for absent in ["store", "mcp", "admin_runs"] {
        assert!(
            !capabilities.contains(&absent),
            "{absent}: {capabilities:?}"
        );
    }
    let with_admin = Context::builder(session_runner(), check())
        .admin_runs(None)
        .build();
    let info = body_json(&handle(&with_admin, request(Method::Get, "/api/info", b"")));
    assert!(
        info["capabilities"].to_string().contains("admin_runs"),
        "{info}"
    );
}

#[test]
fn the_host_sets_its_version_and_hides_versions_only_when_it_says_so() {
    let context = Context::builder(session_runner(), check())
        .server_name("graphersal-server")
        .server_version("9.9.9")
        .build();
    let info = body_json(&handle(&context, request(Method::Get, "/api/info", b"")));
    assert_eq!(
        info["server"],
        json!({"name": "graphersal-server", "version": "9.9.9"})
    );
    assert_eq!(info["engine_version"], crate::VERSION);
    // Per request (an anonymous caller of a host that shows versions to signed-in callers).
    let mut hidden = request(Method::Get, "/api/info", b"");
    hidden.mark_hide_versions();
    let info = body_json(&handle(&context, hidden));
    assert_eq!(info["server"], json!({"name": "graphersal-server"}));
    assert!(info.get("engine_version").is_none(), "{info}");
    // The mark is per request: the next one shows them again.
    let info = body_json(&handle(&context, request(Method::Get, "/api/info", b"")));
    assert_eq!(info["server"]["version"], "9.9.9");
    // Statically for the whole context.
    let context = Context::builder(session_runner(), check())
        .hide_versions(true)
        .build();
    let info = body_json(&handle(&context, request(Method::Get, "/api/info", b"")));
    assert_eq!(info["server"], json!({"name": crate::DEFAULT_SERVER_NAME}));
    assert!(info.get("engine_version").is_none(), "{info}");
    assert_eq!(info["api"], "graphersal-database/1");
}

#[test]
fn read_only_is_this_request_and_database_read_only_is_the_mode() {
    let context = Context::builder(session_runner(), check()).build();
    let info = body_json(&handle(&context, request(Method::Get, "/api/info", b"")));
    assert_eq!(info["read_only"], false);
    assert_eq!(info["database_read_only"], false);
    let mut marked = request(Method::Get, "/api/info", b"");
    marked.mark_read_only();
    let info = body_json(&handle(&context, marked));
    assert_eq!(info["read_only"], true);
    assert_eq!(info["database_read_only"], false, "{info}");
    let read_only = Context::builder(session_runner(), check())
        .read_only(true)
        .build();
    let info = body_json(&handle(&read_only, request(Method::Get, "/api/info", b"")));
    assert_eq!(info["read_only"], true);
    assert_eq!(info["database_read_only"], true);
}

#[test]
fn the_change_feed_names_no_client_for_an_anonymous_change() {
    let context = context();
    let write = json_request(
        "/api/v1/gremlin",
        br#"{"query": "g.add_v(\"x\").iterate()"}"#,
    );
    assert_eq!(handle(&context, write).status(), 200);
    let feed = body_json(&handle(
        &context,
        request(Method::Get, "/api/v1/changes", b""),
    ));
    assert!(feed["commit_seq"].is_u64(), "{feed}");
    let recent = feed["recent"].as_array().expect("recent");
    assert!(!recent.is_empty(), "{feed}");
    assert_eq!(recent[0]["by"], Value::Null, "{feed}");
    assert!(recent[0]["commit_seq"].is_u64(), "{feed}");
    assert!(feed.get("commitSeq").is_none() && feed.get("readOnly").is_none());
}

#[test]
fn cancel_refuses_an_unknown_body_key_and_cancels_nothing() {
    const ENDLESS: &str = "g.inject(1).repeat(__.identity()).times(100000000).count().next()";
    let runs = Arc::new(Runs::default());
    let context = context_with(runs.clone(), None);
    let body = json!({ "script": ENDLESS, "run_id": 1 }).to_string();
    let running = {
        let context = context.clone();
        std::thread::spawn(move || {
            handle(
                &context,
                json_request("/api/ui/execute", body.as_bytes())
                    .with_header("X-Graphersal-Client", "tab-a"),
            )
        })
    };
    wait_for_runs(&runs, 1);
    // An old client's camelCase key is a 400 (0004), never "cancel every run of the client".
    let old = handle(
        &context,
        json_request("/api/v1/cancel", br#"{"runId": 1}"#)
            .with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(old.status(), 400);
    let problem = body_json(&old);
    assert_eq!(problem["code"], 4, "{problem}");
    assert_eq!(problem["details"]["field"], "runId", "{problem}");
    assert_eq!(runs.list().unwrap().len(), 1, "the run is still there");
    // Now stop it properly.
    let own = handle(
        &context,
        json_request("/api/v1/cancel", br#"{"run_id": 1}"#)
            .with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&own)["cancelled"], true);
    running.join().unwrap();
}
