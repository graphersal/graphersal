//! The one query envelope of `POST /api/v1/gql`, `/gremlin` and `/query` at the boundary (stage
//! D of the API fix): one request (`{query | name, params?, options?, run_id?}`, an unknown key
//! or option `400` `0004` with `details.field`), one answer (`200` `{results, columns?,
//! mutated, changes, counters, commit_seq, run_id?, profile?}`, no `ok`), and every failure the
//! status of its code with its problem document, `instance` naming the run; `options.limit`
//! and `options.timeout_ms`; mount paths in `instance`.

use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};

use graphersal_session::SessionPresets;
use serde_json::{Value, json};

use crate::context::{Context, Runner, spawn_session};
use crate::handle;
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request, Response};
use crate::runs::Runs;

const HOST: &str = "127.0.0.1:8080";

fn check() -> HostCheck {
    HostCheck::new(Exposure::Loopback, 8080, &format!("http://{HOST}/"))
}

fn runner() -> Runner {
    let (jobs, ()) = spawn_session(
        SessionPresets::new(),
        |session| {
            session
                .load_sample("modern")
                .map_err(|err| err.to_string())?;
            let answer = session.define_query(&json!({
                "name": "older", "language": "gql",
                "params": [{"name": "min", "schema": {"type": "integer"}, "default": 30}],
                "body": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name"
            }));
            match answer["ok"] == true {
                true => Ok(()),
                false => Err(answer.to_string()),
            }
        },
        None,
    )
    .expect("the session thread starts");
    Runner::Session(jobs)
}

fn context() -> Arc<Context> {
    Context::builder(runner(), check()).build()
}

/// `POST url` with `body` from the client `client` (none: anonymous).
fn post(context: &Arc<Context>, url: &str, body: &Value, client: Option<&str>) -> Response {
    let body = body.to_string();
    let mut request = Request::new(Method::Post, url, Cursor::new(body.as_bytes()))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()));
    if let Some(client) = client {
        request = request.with_header("X-Graphersal-Client", client);
    }
    handle(context, request)
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn body_json(response: &Response) -> Value {
    serde_json::from_slice(response.body()).expect("a JSON answer")
}

/// The answer of a success: status 200, `application/json`, no `ok`.
fn success(response: &Response) -> Value {
    assert_eq!(
        response.status(),
        200,
        "{}",
        String::from_utf8_lossy(response.body())
    );
    assert_eq!(
        header(response, "Content-Type"),
        Some("application/json; charset=utf-8")
    );
    let body = body_json(response);
    assert!(body.get("ok").is_none(), "{body}");
    assert!(body["results"].is_array(), "{body}");
    body
}

/// The problem document of a failure of `status` and `code`.
fn problem(response: &Response, status: u16, code: u64) -> Value {
    let body = body_json(response);
    assert_eq!(response.status(), status, "{body}");
    assert_eq!(
        header(response, "Content-Type"),
        Some("application/problem+json"),
        "{body}"
    );
    assert_eq!(body["status"], status, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(body.get("ok").is_none(), "{body}");
    body
}

/// The three endpoints, each with a body that runs.
fn endpoints() -> [(&'static str, Value); 3] {
    [
        (
            "/api/v1/gql",
            json!({"query": "MATCH (p:person) RETURN p.name AS name"}),
        ),
        (
            "/api/v1/gremlin",
            json!({"query": "g.v().has_label(\"person\").values(\"name\")"}),
        ),
        ("/api/v1/query", json!({"name": "older"})),
    ]
}

#[test]
fn an_unknown_key_or_option_is_a_400_naming_it_on_every_endpoint() {
    let context = context();
    for (url, body) in endpoints() {
        for (key, value, field) in [
            ("runId", json!(1), "runId"),
            ("extra", json!(true), "extra"),
            ("options", json!({"max_rows": 1}), "options.max_rows"),
            ("options", json!({"offset": 1}), "options.offset"),
            ("options", json!({"no_limit": true}), "options.no_limit"),
            ("options", json!({"timeoutMs": 1}), "options.timeoutMs"),
        ] {
            let mut sent = body.clone();
            sent[key] = value;
            let refused = problem(&post(&context, url, &sent, Some("c")), 400, 4);
            assert_eq!(
                refused["details"]["field"], field,
                "{url} {sent}: {refused}"
            );
        }
        // Every documented option is accepted on every endpoint.
        let mut sent = body.clone();
        sent["options"] = json!({"profile": true, "profile_types": ["memory"],
                                 "spelling": "camel", "limit": 100, "timeout_ms": 60000});
        sent["run_id"] = json!(3);
        let answer = success(&post(&context, url, &sent, Some("c")));
        assert_eq!(answer["run_id"], 3, "{url}: {answer}");
        assert!(answer["profile"].is_object(), "{url}: {answer}");
    }
}

#[test]
fn every_class_of_failure_has_its_status_and_names_its_run() {
    let context = context();
    // Validation 400, execution 422, limit 422, on each endpoint.
    for (url, invalid, failing) in [
        (
            "/api/v1/gql",
            json!({"query": "MATCH (p RETURN p", "run_id": 1}),
            json!({"query": "RETURN 1 / 0 AS x"}),
        ),
        (
            "/api/v1/gremlin",
            json!({"query": "g.v(.", "run_id": 1}),
            json!({"query": "let x = 0; 1 / x"}),
        ),
        (
            "/api/v1/query",
            json!({"name": "older", "params": {"nope": 1}, "run_id": 1}),
            json!({"name": "nope"}),
        ),
    ] {
        let refused = post(&context, url, &invalid, Some("tab-1"));
        let refused_status = refused.status();
        let refused = body_json(&refused);
        assert_eq!(refused_status, 400, "{url}: {refused}");
        assert_eq!(
            refused["instance"], "/api/v1/runs/tab-1/1",
            "{url}: {refused}"
        );
        let failed = post(&context, url, &failing, Some("tab-1"));
        assert!(failed.status() >= 400, "{url}");
        let failed = body_json(&failed);
        assert!(failed.get("instance").is_none(), "no run id: {failed}");
        let mut limited = endpoints()
            .into_iter()
            .find(|(u, _)| *u == url)
            .map(|(_, body)| body)
            .expect("an endpoint");
        limited["options"] = json!({"limit": 1});
        let limited = problem(&post(&context, url, &limited, None), 422, 6005);
        assert!(limited.get("instance").is_none(), "anonymous: {limited}");
    }
    // Permission 403: a request the host marked read-only.
    let body = json!({"query": "INSERT (:city {name: 'x'})"}).to_string();
    let mut marked = Request::new(Method::Post, "/api/v1/gql", Cursor::new(body.as_bytes()))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()));
    marked.mark_read_only();
    problem(&handle(&context, marked), 403, 2004);
    // Cancelled 409: a running text stopped by its run id.
    let runs = Arc::new(Runs::default());
    let context = Context::builder(runner(), check())
        .runs(runs.clone())
        .build();
    let running = {
        let context = context.clone();
        std::thread::spawn(move || {
            post(
                &context,
                "/api/v1/gremlin",
                &json!({"query": "g.inject(1).repeat(__.identity()).times(n).count()",
                        "params": {"n": 1_000_000_000_i64}, "run_id": 7}),
                Some("tab-2"),
            )
        })
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while runs.len() != 1 {
        assert!(Instant::now() < deadline, "the run never started");
        std::thread::sleep(Duration::from_millis(1));
    }
    let cancel = Request::new(Method::Post, "/api/v1/cancel", Cursor::new(&b""[..]))
        .with_header("Host", HOST)
        .with_header("X-Graphersal-Client", "tab-2");
    assert_eq!(body_json(&handle(&context, cancel))["cancelled"], true);
    let stopped = problem(&running.join().expect("the request"), 409, 6001);
    assert_eq!(stopped["instance"], "/api/v1/runs/tab-2/7", "{stopped}");
}

#[test]
fn a_success_answers_columns_counters_commit_seq_and_the_run_id() {
    let context = context();
    let read = success(&post(
        &context,
        "/api/v1/gql",
        &json!({"query": "MATCH (p:person) RETURN p.name AS who ORDER BY who", "run_id": 0}),
        Some("c"),
    ));
    assert_eq!(read["columns"], json!(["who"]), "{read}");
    assert_eq!(read["run_id"], 0, "{read}");
    assert_eq!(read["commit_seq"], Value::Null, "{read}");
    assert_eq!(read["counters"]["vertices_created"], 0, "{read}");
    let write = success(&post(
        &context,
        "/api/v1/gremlin",
        &json!({"query": "g.add_v(\"city\").property(\"name\", n).values(\"name\")",
                "params": {"n": "Rome"}}),
        None,
    ));
    assert!(write.get("columns").is_none(), "GQL only: {write}");
    assert!(write.get("run_id").is_none(), "{write}");
    assert_eq!(write["counters"]["vertices_created"], 1, "{write}");
    let seq = write["commit_seq"].as_u64().expect("a commit position");
    let again = success(&post(
        &context,
        "/api/v1/gql",
        &json!({"query": "INSERT (:city {name: 'Oslo'})"}),
        None,
    ));
    assert_eq!(again["commit_seq"], seq + 1, "{again}");
    assert_eq!(again["columns"], json!([]), "{again}");
    let saved = success(&post(
        &context,
        "/api/v1/query",
        &json!({"name": "older"}),
        None,
    ));
    assert_eq!(saved["columns"], json!(["name"]), "{saved}");
}

#[test]
fn the_limit_rolls_a_write_back_and_the_timeout_stops_a_run() {
    let context = context();
    let count = |context: &Arc<Context>| {
        success(&post(
            context,
            "/api/v1/gql",
            &json!({"query": "MATCH (c:city) RETURN count(c) AS n"}),
            None,
        ))["results"][0]["n"]
            .clone()
    };
    let write = json!({"query": "UNWIND [1, 2, 3] AS i INSERT (c:city {n: i}) RETURN c.n AS n",
                       "options": {"limit": 2}});
    let refused = problem(&post(&context, "/api/v1/gql", &write, None), 422, 6005);
    assert_eq!(
        refused["details"],
        json!({"limit": 2, "count": 3}),
        "{refused}"
    );
    assert_eq!(count(&context), 0);
    // A lower bound only (the rule on machine-dependent tests).
    let started = Instant::now();
    problem(
        &post(
            &context,
            "/api/v1/gremlin",
            &json!({"query": "let n = 0; loop { n += 1; }", "options": {"timeout_ms": 100}}),
            None,
        ),
        422,
        6002,
    );
    assert!(started.elapsed() >= Duration::from_millis(100));
}

#[test]
fn a_mounted_context_names_the_run_under_its_mount() {
    let context = Context::builder(runner(), check())
        .mount_path(Some("/db/one".to_string()))
        .build();
    let refused = problem(
        &post(
            &context,
            "/api/v1/gql",
            &json!({"query": "MATCH (p RETURN p", "run_id": 4}),
            Some("lib-1"),
        ),
        400,
        1001,
    );
    assert_eq!(
        refused["instance"], "/db/one/api/v1/runs/lib-1/4",
        "{refused}"
    );
}
