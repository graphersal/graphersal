//! Tests of the run identity and the disconnect extension point (stage E1 of the API fix) at
//! the boundary: the optional `X-Graphersal-Client` header, anonymous runs, the integer
//! `run_id`, the duplicate in-flight refusal, and a host's [`Disconnect`] cancelling the runs
//! of its request (queued or running, a write rolled back).

use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};

use graphersal_session::SessionPresets;
use serde_json::{Value, json};

use crate::context::{Context, Runner, spawn_session};
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request, Response};
use crate::{Disconnect, handle, runs::Runs};

const PORT: u16 = 8080;
const HOST: &str = "127.0.0.1:8080";
const ENDLESS: &str = "g.inject(1).repeat(__.identity()).times(100000000).count().next()";

fn check() -> HostCheck {
    HostCheck::new(Exposure::Loopback, PORT, &format!("http://{HOST}/"))
}

fn runner() -> Runner {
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

fn context(runs: Arc<Runs>) -> Arc<Context> {
    Context::builder(runner(), check()).runs(runs).build()
}

fn post<'a>(url: &str, body: &'a [u8]) -> Request<'a> {
    Request::new(Method::Post, url, Cursor::new(body))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()))
}

fn body_json(response: &Response) -> Value {
    serde_json::from_slice(response.body()).expect("a JSON answer")
}

fn text(response: &Response) -> String {
    String::from_utf8_lossy(response.body()).to_string()
}

fn wait_for_runs(runs: &Runs, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while runs.len() != n {
        assert!(Instant::now() < deadline, "the runs never reached {n}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The number of vertices the graph holds now.
fn vertex_count(context: &Arc<Context>) -> i64 {
    let body = json!({ "script": "g.v().count().next()" }).to_string();
    let answer = body_json(&handle(context, post("/api/ui/execute", body.as_bytes())));
    answer["execution"]["results"][0]
        .as_i64()
        .unwrap_or_else(|| panic!("a count: {answer}"))
}

/// Runs the endless query on its own thread, with the optional client, run id and disconnect.
fn spawn_script(
    context: &Arc<Context>,
    script: String,
    client: Option<&'static str>,
    run_id: Option<u64>,
    disconnect: Option<Disconnect>,
) -> std::thread::JoinHandle<Response> {
    let context = context.clone();
    std::thread::spawn(move || {
        let mut body = json!({ "script": script });
        if let Some(id) = run_id {
            body["run_id"] = json!(id);
        }
        let body = body.to_string();
        let mut request = post("/api/ui/execute", body.as_bytes());
        if let Some(client) = client {
            request = request.with_header("X-Graphersal-Client", client);
        }
        if let Some(disconnect) = disconnect {
            request = request.with_disconnect(disconnect);
        }
        handle(&context, request)
    })
}

#[test]
fn a_malformed_client_header_is_a_400() {
    let context = context(Arc::new(Runs::default()));
    let too_long = "a".repeat(65);
    for bad in [
        "",
        "tab 1",
        "tab/1",
        "tab.1",
        "tab\u{e9}",
        too_long.as_str(),
    ] {
        let answer = handle(
            &context,
            post("/api/ui/execute", br#"{"script": "1"}"#).with_header("X-Graphersal-Client", bad),
        );
        assert_eq!(answer.status(), 400, "{bad:?}");
        assert_eq!(body_json(&answer)["code"], 5, "{bad:?}");
    }
    let longest = "a".repeat(64);
    for good in ["t", "tab-1_X", longest.as_str()] {
        let answer = handle(
            &context,
            post("/api/ui/execute", br#"{"script": "1"}"#).with_header("X-Graphersal-Client", good),
        );
        assert_eq!(answer.status(), 200, "{good:?}");
    }
    // The header is optional.
    let answer = handle(&context, post("/api/ui/execute", br#"{"script": "1"}"#));
    assert_eq!(answer.status(), 200);
}

#[test]
fn an_anonymous_run_has_a_key_of_its_own_and_no_cancel_reaches_it() {
    let runs = Arc::new(Runs::default());
    let context = context(runs.clone());
    let a = spawn_script(&context, ENDLESS.into(), None, Some(1), None);
    let b = spawn_script(&context, ENDLESS.into(), None, Some(1), None);
    // Both registered although they share the run id: the keys differ.
    wait_for_runs(&runs, 2);
    let listed = runs.list().expect("the runs");
    let clients: Vec<_> = listed.iter().map(|run| run.info().client()).collect();
    assert!(
        clients.iter().all(|c| c.starts_with("anon:")),
        "{clients:?}"
    );
    assert_ne!(clients[0], clients[1]);
    // A cancel without the header is refused; one with a header reaches neither run.
    let refused = handle(&context, post("/api/v1/cancel", br#"{"run_id": 1}"#));
    assert_eq!(refused.status(), 400);
    assert_eq!(body_json(&refused)["code"], 1041);
    let other = handle(
        &context,
        post("/api/v1/cancel", br#"{"run_id": 1}"#).with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&other)["cancelled"], false);
    let all = handle(
        &context,
        post("/api/v1/cancel", b"").with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&all)["cancelled"], false);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs.cancel_all().expect("cancelled"), 2);
    a.join().unwrap();
    b.join().unwrap();
    wait_for_runs(&runs, 0);
}

#[test]
fn a_cancel_without_a_run_id_stops_every_run_of_the_client() {
    let runs = Arc::new(Runs::default());
    let context = context(runs.clone());
    let a = spawn_script(&context, ENDLESS.into(), Some("tab-a"), Some(1), None);
    let b = spawn_script(&context, ENDLESS.into(), Some("tab-a"), Some(2), None);
    wait_for_runs(&runs, 2);
    let all = handle(
        &context,
        post("/api/v1/cancel", b"").with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&all)["cancelled"], true);
    assert!(text(&a.join().unwrap()).to_lowercase().contains("cancel"));
    assert!(text(&b.join().unwrap()).to_lowercase().contains("cancel"));
    wait_for_runs(&runs, 0);
}

#[test]
fn a_run_id_is_an_integer_up_to_2_pow_53_minus_1() {
    let context = context(Arc::new(Runs::default()));
    let run = |id: Value| {
        let body = json!({ "script": "1", "run_id": id }).to_string();
        handle(
            &context,
            post("/api/ui/execute", body.as_bytes()).with_header("X-Graphersal-Client", "tab-a"),
        )
    };
    for bad in [
        json!("7"),
        json!(-1),
        json!(1.5),
        json!(9_007_199_254_740_992_u64),
        json!(true),
        json!([1]),
    ] {
        let answer = run(bad.clone());
        assert_eq!(answer.status(), 400, "{bad}");
        assert_eq!(body_json(&answer)["code"], 1041, "{bad}");
    }
    for good in [0_u64, 9_007_199_254_740_991] {
        let answer = run(json!(good));
        assert_eq!(answer.status(), 200, "{good}");
        assert_eq!(body_json(&answer)["run_id"], good, "{}", text(&answer));
    }
}

#[test]
fn the_run_id_is_echoed_and_absent_without_one() {
    let context = context(Arc::new(Runs::default()));
    let with = handle(
        &context,
        post("/api/ui/execute", br#"{"script": "1", "run_id": 42}"#),
    );
    assert_eq!(body_json(&with)["run_id"], 42, "{}", text(&with));
    let gql = handle(
        &context,
        post(
            "/api/v1/gql",
            br#"{"query": "RETURN 1 AS one", "run_id": 7}"#,
        ),
    );
    assert_eq!(gql.status(), 200, "{}", text(&gql));
    assert_eq!(body_json(&gql)["run_id"], 7, "{}", text(&gql));
    let without = handle(&context, post("/api/ui/execute", br#"{"script": "1"}"#));
    assert!(body_json(&without).get("run_id").is_none());
}

#[test]
fn a_second_in_flight_run_with_the_same_run_id_is_a_409() {
    let runs = Arc::new(Runs::default());
    let context = context(runs.clone());
    let first = spawn_script(&context, ENDLESS.into(), Some("tab-a"), Some(5), None);
    wait_for_runs(&runs, 1);
    let body = br#"{"script": "1", "run_id": 5}"#;
    let duplicate = handle(
        &context,
        post("/api/ui/execute", body).with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(duplicate.status(), 409, "{}", text(&duplicate));
    assert_eq!(body_json(&duplicate)["code"], 7009);
    let cancel = handle(
        &context,
        post("/api/v1/cancel", br#"{"run_id": 5}"#).with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&cancel)["cancelled"], true);
    first.join().unwrap();
    wait_for_runs(&runs, 0);
    // Another client may use the id; so may the same client once the run ended.
    let other = handle(
        &context,
        post("/api/ui/execute", body).with_header("X-Graphersal-Client", "tab-b"),
    );
    assert_eq!(other.status(), 200, "{}", text(&other));
    let again = handle(
        &context,
        post("/api/ui/execute", body).with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(again.status(), 200, "{}", text(&again));
}

#[test]
fn a_disconnect_cancels_a_running_write_and_it_rolls_back() {
    let runs = Arc::new(Runs::default());
    let context = context(runs.clone());
    let before = vertex_count(&context);
    let disconnect = Disconnect::new();
    let script = format!("g.add_v(\"ghost\").iterate(); {ENDLESS}");
    let running = spawn_script(&context, script, None, None, Some(disconnect.clone()));
    wait_for_runs(&runs, 1);
    assert!(!disconnect.is_signalled());
    disconnect.signal();
    let answer = running.join().unwrap();
    assert!(
        text(&answer).to_lowercase().contains("cancel"),
        "{}",
        text(&answer)
    );
    wait_for_runs(&runs, 0);
    assert_eq!(vertex_count(&context), before, "the write is rolled back");
}

#[test]
fn a_signal_fired_before_the_run_registers_cancels_it_at_once() {
    let runs = Arc::new(Runs::default());
    let context = context(runs.clone());
    let before = vertex_count(&context);
    let disconnect = Disconnect::new();
    disconnect.signal();
    let script = format!("g.add_v(\"ghost\").iterate(); {ENDLESS}");
    let answer = spawn_script(&context, script, None, None, Some(disconnect))
        .join()
        .unwrap();
    assert!(
        text(&answer).to_lowercase().contains("cancel"),
        "{}",
        text(&answer)
    );
    assert_eq!(vertex_count(&context), before);
    wait_for_runs(&runs, 0);
}

#[test]
fn a_disconnect_cancels_a_run_that_is_still_queued() {
    let runs = Arc::new(Runs::default());
    let context = context(runs.clone());
    let before = vertex_count(&context);
    // The session thread is busy with another client's endless run: the second request waits.
    let blocker = spawn_script(&context, ENDLESS.into(), Some("tab-a"), Some(1), None);
    wait_for_runs(&runs, 1);
    let disconnect = Disconnect::new();
    let queued = spawn_script(
        &context,
        "g.add_v(\"ghost\").iterate(); 1".into(),
        Some("tab-b"),
        Some(1),
        Some(disconnect.clone()),
    );
    wait_for_runs(&runs, 2);
    disconnect.signal();
    // Free the session thread: the queued job starts, finds itself cancelled and does nothing.
    let cancel = handle(
        &context,
        post("/api/v1/cancel", b"").with_header("X-Graphersal-Client", "tab-a"),
    );
    assert_eq!(body_json(&cancel)["cancelled"], true);
    blocker.join().unwrap();
    let answer = queued.join().unwrap();
    assert!(
        text(&answer).to_lowercase().contains("cancel"),
        "{}",
        text(&answer)
    );
    wait_for_runs(&runs, 0);
    assert_eq!(vertex_count(&context), before, "the queued write never ran");
}

#[test]
fn a_disconnect_after_the_answer_changes_nothing() {
    let context = context(Arc::new(Runs::default()));
    let before = vertex_count(&context);
    let disconnect = Disconnect::new();
    let answer = spawn_script(
        &context,
        "g.add_v(\"kept\").iterate(); 1".into(),
        None,
        None,
        Some(disconnect.clone()),
    )
    .join()
    .unwrap();
    assert_eq!(body_json(&answer)["ok"], true, "{}", text(&answer));
    disconnect.signal();
    assert_eq!(vertex_count(&context), before + 1, "the commit stays");
}

#[cfg(feature = "mcp")]
#[test]
fn a_disconnect_cancels_an_mcp_tool_call() {
    let runs = Arc::new(Runs::default());
    let mcp = graphersal_mcp::Mcp::new(false, None, false);
    let context = Context::builder(runner(), check())
        .runs(runs.clone())
        .mcp(Some(mcp))
        .build();
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "disconnect-test", "version": "1"}},
    })
    .to_string();
    let answer = handle(
        &context,
        post("/mcp", initialize.as_bytes()).with_header("Accept", "application/json"),
    );
    let session = answer
        .headers()
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Mcp-Session-Id"))
        .map(|(_, value)| value.clone())
        .expect("a session id");
    let disconnect = Disconnect::new();
    let running = {
        let context = context.clone();
        let disconnect = disconnect.clone();
        std::thread::spawn(move || {
            let call = json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "query", "arguments": {"script": ENDLESS}},
            })
            .to_string();
            handle(
                &context,
                post("/mcp", call.as_bytes())
                    .with_header("Accept", "application/json")
                    .with_header("Mcp-Session-Id", &session)
                    .with_disconnect(disconnect),
            )
        })
    };
    wait_for_runs(&runs, 1);
    disconnect.signal();
    let answer = running.join().unwrap();
    assert!(
        text(&answer).to_lowercase().contains("cancel"),
        "{}",
        text(&answer)
    );
    wait_for_runs(&runs, 0);
}
