//! Readers in parallel ([`crate::ContextBuilder::readers`], perf wave 3 S3): the client calls
//! that read run on reader threads beside the session thread, every write stays on it, and a
//! reader never sees a commit before it is complete (its commit hooks, a Store's journal sync,
//! included). Contexts on real session threads, requests through [`handle`].

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use graphersal::auth::AccessPolicy;
use graphersal::changes::{ChangeSet, CommitHook, HookError};
use graphersal::persist::{MemDir, Store, StoreOptions};
use graphersal::prelude::{ElementProperty, TraversalGraph};
use graphersal_session::queries::SavedQuerySelection;
use graphersal_session::{Session, SessionPresets};
use serde_json::{Value, json};

use crate::context::{Context, ContextBuilder, Runner, spawn_session};
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request, Response};
use crate::{OpenStore, READ_ONLY_HEADLINE, ServedSource, handle, launch, open_store};

const HOST: &str = "127.0.0.1:8080";
/// How long a test waits for something that must happen (a hang fails instead of blocking).
const WAIT: Duration = Duration::from_secs(60);

fn check() -> HostCheck {
    HostCheck::new(Exposure::Loopback, 8080, &format!("http://{HOST}/"))
}

/// A builder over a session thread with the `modern` sample.
fn modern() -> ContextBuilder {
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
    Context::builder(Runner::Session(jobs), check())
}

/// A Store in memory holding the modern sample, opened.
fn modern_store(name: &str) -> Arc<Store> {
    let dir = MemDir::named(name);
    Store::create_with(
        &dir,
        TraversalGraph::tinkerpop_modern(),
        StoreOptions::new(),
    )
    .expect("the store is created")
    .close()
    .expect("the store closes");
    open_store(&dir, OpenStore::new())
        .expect("the store opens")
        .store
}

/// A builder of a context serving `store`.
fn on_store(store: Arc<Store>) -> ContextBuilder {
    let (launched, ()) = launch(
        ServedSource::Store(store),
        SessionPresets::new(),
        |_: &mut Session| Ok::<_, String>(()),
        None,
    )
    .expect("the launch");
    launched.context_builder(check())
}

fn get<'a>(url: &str) -> Request<'a> {
    Request::new(Method::Get, url, Cursor::new(&b""[..]))
        .with_header("Host", HOST)
        .with_header("X-Graphersal-Client", "tab-1")
}

fn post<'a>(url: &str, body: &'a [u8]) -> Request<'a> {
    post_as("tab-1", url, body)
}

fn post_as<'a>(client: &str, url: &str, body: &'a [u8]) -> Request<'a> {
    Request::new(Method::Post, url, Cursor::new(body))
        .with_header("Host", HOST)
        .with_header("X-Graphersal-Client", client)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()))
}

fn text(response: &Response) -> String {
    String::from_utf8_lossy(response.body()).into_owned()
}

fn body_json(response: &Response) -> Value {
    serde_json::from_slice(response.body()).expect("a JSON answer")
}

/// `POST /api/v1/gql` with `body`: the answer of status 200.
fn gql(context: &Arc<Context>, body: Value) -> Value {
    let body = body.to_string();
    let answer = handle(context, post("/api/v1/gql", body.as_bytes()));
    assert_eq!(answer.status(), 200, "{}", text(&answer));
    body_json(&answer)
}

/// `POST /api/v1/gql` with `body`, answered with any status: `{status, body}`.
fn gql_any(context: &Arc<Context>, body: Value) -> Value {
    let body = body.to_string();
    let answer = handle(context, post("/api/v1/gql", body.as_bytes()));
    json!({"status": answer.status(), "body": body_json(&answer)})
}

/// `POST /api/v1/gql` with `body`, answered with a failure: its problem document.
fn gql_failure(context: &Arc<Context>, body: Value) -> Value {
    let answer = gql_any(context, body);
    let status = answer["status"].as_u64().unwrap_or(0);
    assert!(status >= 400, "{answer}");
    assert_eq!(answer["body"]["status"], status, "{answer}");
    answer["body"].clone()
}

/// `POST /api/v1/query` with `body`, answered with any status: `{status, body}`.
fn query_any(context: &Arc<Context>, body: Value) -> Value {
    let answer = query_request(context, &body);
    json!({"status": answer.status(), "body": body_json(&answer)})
}

/// `POST /api/v1/query` with `body`, answered.
fn query_request(context: &Arc<Context>, body: &Value) -> Response {
    let body = body.to_string();
    handle(context, post("/api/v1/query", body.as_bytes()))
}

fn query(context: &Arc<Context>, body: Value) -> Value {
    let answer = query_request(context, &body);
    assert_eq!(answer.status(), 200, "{}", text(&answer));
    body_json(&answer)
}

/// The number of `city` vertices, read over `POST /api/v1/gql`.
fn cities(context: &Arc<Context>) -> i64 {
    let answer = gql(
        context,
        json!({ "query": "MATCH (c:city) RETURN count(c) AS n" }),
    );
    assert!(answer["results"].is_array(), "{answer}");
    answer["results"][0]["n"]
        .as_i64()
        .unwrap_or_else(|| panic!("a count: {answer}"))
}

fn add_city(context: &Arc<Context>, name: &str) -> Value {
    let answer = gql(
        context,
        json!({ "query": "INSERT (:city {name: $name})", "params": {"name": name} }),
    );
    assert!(answer["results"].is_array(), "{answer}");
    assert_eq!(answer["mutated"], true, "{answer}");
    answer
}

fn define_queries(context: &Arc<Context>) {
    for spec in [
        json!({"name": "ages", "language": "gql",
               "body": "MATCH (p:person) RETURN p.name AS name, p.age AS age ORDER BY name"}),
        json!({"name": "add_city", "language": "gql",
               "params": [{"name": "name", "schema": {"type": "string"}}],
               "body": "INSERT (c:city {name: $name}) RETURN c.name AS name"}),
        json!({"name": "rhai_names", "params": [],
               "body": "fn rhai_names() { g.v().has_label(\"person\").values(\"name\") }"}),
    ] {
        let body = spec.to_string();
        let answer = handle(context, post("/api/v1/queries/define", body.as_bytes()));
        assert_eq!(answer.status(), 200, "{}", text(&answer));
        assert!(body_json(&answer).get("ok").is_none(), "{}", text(&answer));
    }
}

/// `value` without the timings of a profile.
fn normalized(mut value: Value) -> Value {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for key in [
                    "duration_ns",
                    "percent_duration",
                    "timing",
                    "query_memory",
                    "memory",
                ] {
                    map.remove(key);
                }
                map.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    if let Some(profile) = value.get_mut("profile") {
        strip(profile);
    }
    if let Some(profile) = value
        .get_mut("body")
        .and_then(|body| body.get_mut("profile"))
    {
        strip(profile);
    }
    value
}

fn started(context: &Context) -> usize {
    context.readers_started().expect("the reader count")
}

/// The name of the thread a call ran on.
fn thread_name() -> String {
    std::thread::current().name().unwrap_or("").to_string()
}

#[test]
fn readers_are_off_by_default_and_start_lazily() {
    let off = modern().build();
    assert_eq!(off.readers(), 0);
    assert_eq!(cities(&off), 0);
    assert_eq!(started(&off), 0);

    let on = modern().readers(4).build();
    assert_eq!(on.readers(), 4);
    assert_eq!(started(&on), 0, "no reader before a reading call");
    // The playground's jobs, the execute path and a write stay on the session thread.
    let body = json!({ "script": "g.v().count()" }).to_string();
    assert_eq!(
        handle(&on, post("/api/ui/execute", body.as_bytes())).status(),
        200
    );
    assert_eq!(handle(&on, get("/api/v1/graph")).status(), 200);
    assert_eq!(handle(&on, get("/api/info")).status(), 200);
    let gremlin = json!({ "query": "g.V().count()" }).to_string();
    assert_eq!(
        handle(&on, post("/api/v1/gremlin", gremlin.as_bytes())).status(),
        200
    );
    add_city(&on, "Rome");
    assert_eq!(started(&on), 0);
    // A read starts one reader; one at a time needs no second one.
    for _ in 0..5 {
        assert_eq!(cities(&on), 1);
    }
    assert_eq!(started(&on), 1);
    // Clamped to the most a host may configure.
    assert_eq!(modern().readers(1000).build().readers(), crate::MAX_READERS);
}

#[test]
fn two_reading_calls_run_at_the_same_time_on_two_readers() {
    let context = modern().readers(2).build();
    // Each call waits until the other one runs too: only possible in parallel.
    let (to_a, from_b) = channel::<()>();
    let (to_b, from_a) = channel::<()>();
    let run = |context: Arc<Context>, tell: Sender<()>, hear: Receiver<()>| {
        std::thread::spawn(move || {
            context.call_reading(
                move |_session| {
                    let _ = tell.send(());
                    let met = hear.recv_timeout(WAIT).is_ok();
                    Some((thread_name(), met))
                },
                |_session| (thread_name(), false),
            )
        })
    };
    let a = run(context.clone(), to_b, from_b);
    let b = run(context.clone(), to_a, from_a);
    for call in [a, b] {
        let (thread, met) = call.join().expect("the call").expect("answered");
        assert!(thread.starts_with("graphersal-reader-"), "{thread}");
        assert!(met, "the two reading calls did not run at the same time");
    }
    assert_eq!(started(&context), 2);
}

#[test]
fn writes_run_on_the_session_thread_by_hint_or_handed_back_by_a_reader() {
    let context = modern().readers(2).build();
    define_queries(&context);
    // A writing GQL text goes to the session thread at once (the hint): no reader.
    let before = body_json(&handle(&context, get("/api/v1/changes")))["version"].clone();
    add_city(&context, "Rome");
    assert_eq!(started(&context), 0);
    let after = body_json(&handle(&context, get("/api/v1/changes")));
    assert_ne!(after["version"], before, "{after}");
    // A writing saved query goes to a reader first, which hands it back unrun.
    let answer = query(
        &context,
        json!({"name": "add_city", "params": {"name": "Oslo"}}),
    );
    assert!(answer["results"].is_array(), "{answer}");
    assert_eq!(answer["mutated"], true, "{answer}");
    assert_eq!(answer["results"], json!([{"name": "Oslo"}]));
    assert_eq!(started(&context), 1);
    assert_eq!(cities(&context), 2);
    // A Rhai saved query (several statements, one unit): the session thread too.
    let names = query(&context, json!({"name": "rhai_names"}));
    assert!(names["results"].is_array(), "{names}");
    // The hand-back at the context: `read` declines, `write` runs on the session thread.
    let (read_on, write_on) = context
        .call_reading(
            |_session| None::<(String, String)>,
            |_session| (String::new(), thread_name()),
        )
        .expect("answered");
    assert_eq!(read_on, "");
    assert_eq!(write_on, "graphersal-session");
    // A reading saved query runs on a reader.
    let ages = query(&context, json!({"name": "ages"}));
    assert!(ages["results"].is_array(), "{ages}");
    assert_eq!(ages["mutated"], false, "{ages}");
    assert_eq!(ages["results"][0], json!({"name": "josh", "age": 32}));
}

#[test]
fn a_read_after_a_writes_answer_sees_the_write() {
    let context = modern().readers(4).build();
    for n in 1..=200 {
        let client = format!("tab-{}", n % 3);
        let insert = json!({"query": "INSERT (:city {n: $n})", "params": {"n": n}}).to_string();
        let answer = handle(&context, post_as(&client, "/api/v1/gql", insert.as_bytes()));
        assert_eq!(body_json(&answer)["mutated"], true, "{}", text(&answer));
        let other = format!("tab-{}", (n + 1) % 3);
        let read = json!({"query": "MATCH (c:city) RETURN count(c) AS n"}).to_string();
        let answer = body_json(&handle(
            &context,
            post_as(&other, "/api/v1/gql", read.as_bytes()),
        ));
        assert_eq!(answer["results"][0]["n"], n, "{answer}");
    }
    assert!(started(&context) >= 1);
}

/// A commit hook that blocks the commit it sees while armed (standing for a slow journal
/// sync), until released.
struct Gate {
    armed: Arc<AtomicBool>,
    entered: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

impl CommitHook for Gate {
    fn name(&self) -> &str {
        "test-gate"
    }

    fn before_commit(&mut self, _: &ChangeSet) -> Result<(), HookError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            if let Ok(entered) = self.entered.lock() {
                let _ = entered.send(());
            }
            if let Ok(release) = self.release.lock() {
                let _ = release.recv_timeout(WAIT);
            }
        }
        Ok(())
    }
}

/// Puts a [`Gate`] on the served graph (a Store's live graph); answers its arm flag, the
/// "entered" receiver and the release sender.
fn gate(context: &Arc<Context>) -> (Arc<AtomicBool>, Receiver<()>, Sender<()>) {
    let armed = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered) = channel();
    let (release, release_rx) = channel();
    let hook = Gate {
        armed: armed.clone(),
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    };
    context
        .call(move |session| {
            let graph = match session.active_store() {
                Some(store) => store.session_graph(),
                None => session.graph().clone(),
            };
            graph.register_hook(Box::new(hook))
        })
        .expect("the session job")
        .expect("the hook is registered");
    (armed, entered, release)
}

/// While a write's commit hook runs, a reading call waits; it answers after the commit with
/// the committed state, never before it.
fn no_read_before_the_commit_is_complete(context: Arc<Context>) {
    // The readers take the session's template first.
    assert_eq!(cities(&context), 0);
    assert_eq!(started(&context), 1);
    let (armed, entered, release) = gate(&context);
    armed.store(true, Ordering::SeqCst);
    let writer = {
        let context = context.clone();
        std::thread::spawn(move || add_city(&context, "Rome"))
    };
    entered
        .recv_timeout(WAIT)
        .expect("the write reached its commit hook");
    let (answered, answer) = channel();
    let reader = {
        let context = context.clone();
        std::thread::spawn(move || {
            let _ = answered.send(cities(&context));
        })
    };
    // A real wait: the reader cannot read while the writer holds the graph for its commit.
    assert!(
        answer.recv_timeout(Duration::from_millis(400)).is_err(),
        "a reader answered while a commit was not complete"
    );
    release.send(()).expect("the gate is released");
    assert_eq!(answer.recv_timeout(WAIT).expect("the read answers"), 1);
    reader.join().expect("the reader");
    writer.join().expect("the writer");
}

#[test]
fn a_reader_never_sees_a_commit_before_its_hooks_are_done() {
    no_read_before_the_commit_is_complete(modern().readers(2).build());
}

#[test]
fn a_reader_never_sees_a_store_commit_before_its_hooks_and_journal_are_done() {
    no_read_before_the_commit_is_complete(on_store(modern_store("readers-d2")).readers(2).build());
}

#[test]
fn readers_follow_the_session_to_another_graph() {
    let context = on_store(modern_store("readers-swap")).readers(2).build();
    let mark = handle(
        &context,
        post("/api/v1/store/mark", br#"{"name": "start"}"#),
    );
    assert_eq!(mark.status(), 200, "{}", text(&mark));
    assert_eq!(cities(&context), 0);
    add_city(&context, "Rome");
    assert_eq!(cities(&context), 1);
    let view = handle(
        &context,
        post("/api/v1/store/view", br#"{"target": {"mark": "start"}}"#),
    );
    assert_eq!(view.status(), 200, "{}", text(&view));
    // Answered after the swap: the readers serve the view.
    for _ in 0..4 {
        assert_eq!(cities(&context), 0);
    }
    let live = handle(&context, post("/api/v1/store/live", b"{}"));
    assert_eq!(live.status(), 200, "{}", text(&live));
    for _ in 0..4 {
        assert_eq!(cities(&context), 1);
    }
}

#[test]
fn readers_apply_presets_changed_at_run_time() {
    let capped = || {
        SessionPresets::new()
            .with_option("traversal.max_traversers", ElementProperty::from(2))
            .with_ceilings(true)
    };
    let all = json!({ "query": "MATCH (p) RETURN p.name AS name" });
    let on = modern().readers(2).build();
    let off = modern().build();
    assert!(gql(&on, all.clone())["results"].is_array());
    on.set_presets(capped()).expect("presets set");
    off.set_presets(capped()).expect("presets set");
    let refused = gql_failure(&on, all.clone());
    assert_eq!(refused, gql_failure(&off, all));
    assert!(started(&on) >= 1);
}

#[test]
fn marks_policies_and_the_read_only_toggle_hold_on_readers() {
    // A request marked read-only: reads answered, a write denied in the answer.
    let context = modern().readers(2).build();
    let read = json!({"query": "MATCH (c:city) RETURN count(c) AS n"}).to_string();
    let mut marked = post("/api/v1/gql", read.as_bytes());
    marked.mark_read_only();
    let answer = body_json(&handle(&context, marked));
    assert_eq!(answer["results"][0]["n"], 0, "{answer}");
    let write = json!({"query": "INSERT (:city {name: 'x'})"}).to_string();
    let mut marked = post("/api/v1/gql", write.as_bytes());
    marked.mark_read_only();
    let denied = handle(&context, marked);
    assert_eq!(denied.status(), 403, "{}", text(&denied));
    let answer = body_json(&denied);
    assert!(answer.get("mutated").is_none(), "{answer}");
    assert_eq!(cities(&context), 0);

    // Allow-list mode: the same answers with and without readers.
    let allow = |readers: usize| {
        modern()
            .api_allow_list(
                SavedQuerySelection::of(Vec::<String>::new(), ["ages", "add_city"]),
                AccessPolicy::read_only(),
            )
            .readers(readers)
            .build()
    };
    for readers in [0, 2] {
        let context = allow(readers);
        // The queries are defined through the session (allow-list mode refuses the route).
        context
            .call(|session| {
                for spec in [
                    json!({"name": "ages", "language": "gql",
                           "body": "MATCH (p:person) RETURN p.name AS name ORDER BY name"}),
                    json!({"name": "add_city", "language": "gql",
                           "params": [{"name": "name", "schema": {"type": "string"}}],
                           "body": "INSERT (c:city {name: $name}) RETURN c.name AS name"}),
                    json!({"name": "hidden", "language": "gql",
                           "body": "MATCH (p:person) RETURN p.name AS name"}),
                ] {
                    assert_eq!(session.define_query(&spec)["ok"], true);
                }
            })
            .expect("defined");
        let ages = query(&context, json!({"name": "ages"}));
        assert!(ages["results"].is_array(), "{ages}");
        assert_eq!(ages["results"].as_array().map(Vec::len), Some(4));
        let hidden = query_request(&context, &json!({"name": "hidden"}));
        assert_eq!(hidden.status(), 403, "{}", text(&hidden));
        let unknown = query_request(&context, &json!({"name": "nope"}));
        assert_eq!(unknown.status(), 403, "{}", text(&unknown));
        // The read-only policy denies the write (handed back to the session thread).
        let denied = query_any(
            &context,
            json!({"name": "add_city", "params": {"name": "x"}}),
        );
        assert_eq!(denied["status"], 403, "{denied}");
        assert!(denied["body"].get("mutated").is_none(), "{denied}");
        assert_eq!(started(&context), usize::from(readers > 0));
    }

    // The runtime read-only toggle: reads answered, a write refused with its headline.
    let context = on_store(modern_store("readers-toggle"))
        .runtime_read_only(None)
        .readers(2)
        .build();
    context.set_read_only(true).expect("read-only on");
    assert_eq!(cities(&context), 0);
    let refused = gql_failure(&context, json!({"query": "INSERT (:city {name: 'x'})"}));
    assert_eq!(refused["status"], 409, "{refused}");
    assert!(
        refused.to_string().contains(READ_ONLY_HEADLINE),
        "{refused}"
    );
    context.set_read_only(false).expect("read-only off");
    add_city(&context, "Rome");
    assert_eq!(cities(&context), 1);
}

#[test]
fn a_cancel_reaches_a_reading_call_waiting_for_a_reader() {
    let context = modern().readers(1).build();
    assert_eq!(cities(&context), 0);
    // The one reader is busy until released.
    let (busy_tx, busy) = channel();
    let (release, release_rx) = channel::<()>();
    let blocker = {
        let context = context.clone();
        std::thread::spawn(move || {
            context.call_reading(
                move |_session| {
                    let _ = busy_tx.send(());
                    let _ = release_rx.recv_timeout(WAIT);
                    Some(())
                },
                |_session| (),
            )
        })
    };
    busy.recv_timeout(WAIT).expect("the reader is busy");
    let queued = |run_id: u64| {
        let context = context.clone();
        std::thread::spawn(move || {
            gql_failure(
                &context,
                json!({"query": "MATCH (p:person) RETURN p.name", "run_id": run_id}),
            )
        })
    };
    let by_id = queued(1);
    let by_all = queued(2);
    // Both are registered (and so queued or about to be) before they are cancelled.
    let deadline = Instant::now() + WAIT;
    loop {
        let runs = context.runs().list().expect("the runs");
        let aliases: Vec<_> = runs.iter().filter_map(|run| run.info().alias()).collect();
        if aliases.contains(&"1") && aliases.contains(&"2") {
            break;
        }
        assert!(Instant::now() < deadline, "the calls were not registered");
        std::thread::sleep(Duration::from_millis(5));
    }
    let cancel = handle(&context, post("/api/v1/cancel", br#"{"run_id": 1}"#));
    assert_eq!(body_json(&cancel)["cancelled"], true, "{}", text(&cancel));
    assert!(context.runs().cancel_all().expect("cancelled") >= 1);
    release.send(()).expect("released");
    blocker.join().expect("the blocker").expect("answered");
    for call in [by_id, by_all] {
        let answer = call.join().expect("the call");
        assert_eq!(answer["code"], 6001, "{answer}");
        assert!(
            answer.to_string().to_lowercase().contains("cancel"),
            "{answer}"
        );
    }
}

/// Every reading answer with readers equals the one without (values, profile timings aside).
#[test]
fn reading_answers_are_the_same_with_and_without_readers() {
    let on = modern().readers(3).build();
    let off = modern().build();
    for context in [&on, &off] {
        define_queries(context);
    }
    let gql_calls = [
        json!({"query": "MATCH (p:person) RETURN p.name AS name ORDER BY name"}),
        json!({"query": "MATCH (p:person {name: $name}) RETURN p", "params": {"name": "marko"}}),
        json!({"query": "MATCH (a)-[e:knows]->(b) RETURN a, e, b ORDER BY b.name"}),
        json!({"query": "MATCH p = (a:person)-[:created]->(s) RETURN p ORDER BY a.name"}),
        json!({"query": "MATCH (a:person)-[:knows]->()-[:created]->(s) RETURN count(DISTINCT s) AS c"}),
        json!({"query": "OPTIONAL MATCH (x:nothing) RETURN x"}),
        json!({"query": "RETURN $x AS x", "params": {"x": [1, 2.5, "s", {"k": null}]}}),
        json!({"query": "MATCH (p:person) RETURN p.name ORDER BY p.age DESC LIMIT 2",
               "options": {"profile": true}}),
        json!({"query": "MATCH (p:person RETURN p"}),
        json!({"query": "MATCH (p {name: $missing}) RETURN p"}),
        // The options of the one envelope: a limit kept and one exceeded (6005), a timeout.
        json!({"query": "MATCH (p:person) RETURN p.name AS name", "options": {"limit": 4}}),
        json!({"query": "MATCH (p:person) RETURN p.name AS name", "options": {"limit": 3}}),
        json!({"query": "MATCH (p:person) RETURN p.name AS name",
               "options": {"timeout_ms": 60000}}),
    ];
    for call in gql_calls {
        assert_eq!(
            normalized(gql_any(&on, call.clone())),
            normalized(gql_any(&off, call.clone())),
            "{call}"
        );
    }
    for call in [
        json!({"name": "ages"}),
        json!({"name": "ages", "params": {"nope": 1}}),
        json!({"name": "rhai_names"}),
        json!({"name": "unknown"}),
        json!({"name": "ages", "options": {"limit": 1}}),
    ] {
        assert_eq!(
            query_any(&on, call.clone()),
            query_any(&off, call.clone()),
            "{call}"
        );
    }
    assert!(started(&on) >= 1);
}

#[test]
fn reader_calls_count_in_the_workload_statistics_like_the_sessions() {
    let series = |context: &Arc<Context>| -> Vec<Value> {
        let report = body_json(&handle(context, get("/api/v1/workload")));
        let mut rows: Vec<Value> = report["queries"]
            .as_array()
            .unwrap_or_else(|| panic!("query rows: {report}"))
            .iter()
            .map(|row| {
                let hour = &row["last_hour"];
                json!([
                    row["query"],
                    row["channel"],
                    hour["count"],
                    hour["failed"],
                    hour["items"]
                ])
            })
            .collect();
        rows.sort_by_key(|row| row.to_string());
        rows
    };
    let on = on_store(modern_store("readers-workload-on"))
        .readers(2)
        .build();
    let off = on_store(modern_store("readers-workload-off")).build();
    for context in [&on, &off] {
        define_queries(context);
        for _ in 0..3 {
            query(context, json!({"name": "ages"}));
            query_any(context, json!({"name": "ages", "params": {"nope": 1}}));
            gql(
                context,
                json!({"query": "MATCH (p:person) WHERE p.age > $a RETURN p.name",
                       "params": {"a": 30}}),
            );
        }
        add_city(context, "Rome");
    }
    let rows = series(&on);
    assert!(
        rows.iter()
            .any(|row| row[0] == "saved:ages" && row[2] == 6 && row[3] == 3),
        "{rows:?}"
    );
    assert_eq!(rows, series(&off));
    assert!(started(&on) >= 1);
}

#[test]
fn dropping_the_context_ends_the_readers_and_releases_the_store() {
    let store = modern_store("readers-release");
    let weak = Arc::downgrade(&store);
    let context = on_store(store).readers(3).build();
    // Several readers busy at once (each call holds its reader until all three run).
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let calls: Vec<_> = (0..3)
        .map(|_| {
            let context = context.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                context.call_reading(
                    move |session| {
                        barrier.wait();
                        Some(session.graph().vertex_count().unwrap_or(0))
                    },
                    |_session| 0,
                )
            })
        })
        .collect();
    for call in calls {
        assert_eq!(call.join().expect("the call").expect("answered"), 6);
    }
    assert_eq!(started(&context), 3);
    drop(context);
    let deadline = Instant::now() + WAIT;
    while weak.strong_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "the Store is still held after the context was dropped"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Readers and a writer hammering one graph: every call answers (no lock order problem
/// between readers and the writer's units), within a deadline.
#[test]
fn readers_and_a_writer_never_deadlock() {
    let context = on_store(modern_store("readers-stress")).readers(4).build();
    define_queries(&context);
    let (done_tx, done) = channel::<Result<usize, String>>();
    let until = Instant::now() + Duration::from_millis(1500);
    let reads = [
        "MATCH (p:person) RETURN p.name ORDER BY p.name",
        "MATCH (a)-[:knows]->(b)-[:created]->(s) RETURN count(DISTINCT s) AS c",
        "MATCH (c:city) RETURN count(c) AS n",
        "MATCH (p:person) WHERE p.age > 30 RETURN p.name, p.age ORDER BY p.age DESC LIMIT 2",
        "MATCH (p:person) OPTIONAL MATCH (p)-[:created]->(s) RETURN p.name, count(s) AS n",
    ];
    for worker in 0..4 {
        let context = context.clone();
        let done_tx = done_tx.clone();
        std::thread::spawn(move || {
            let mut calls = 0;
            while Instant::now() < until {
                let query = reads[(worker + calls) % reads.len()];
                let answer = gql_any(&context, json!({ "query": query }));
                if answer["status"] != 200 {
                    let _ = done_tx.send(Err(answer.to_string()));
                    return;
                }
                let ages = query_request(&context, &json!({"name": "ages"}));
                if ages.status() != 200 {
                    let _ = done_tx.send(Err(text(&ages)));
                    return;
                }
                calls += 1;
            }
            let _ = done_tx.send(Ok(calls));
        });
    }
    {
        let context = context.clone();
        let done_tx = done_tx.clone();
        std::thread::spawn(move || {
            let mut writes = 0;
            while Instant::now() < until {
                let answer = gql_any(
                    &context,
                    json!({"query": "INSERT (:city {n: $n})", "params": {"n": writes}}),
                );
                let set = gql_any(
                    &context,
                    json!({"query": "MATCH (c:city) SET c.seen = true"}),
                );
                let saved = query_any(
                    &context,
                    json!({"name": "add_city", "params": {"name": "w"}}),
                );
                if answer["status"] != 200 || set["status"] != 200 || saved["status"] != 200 {
                    let _ = done_tx.send(Err(format!("{answer} {set} {saved}")));
                    return;
                }
                writes += 1;
            }
            let _ = done_tx.send(Ok(writes));
        });
    }
    drop(done_tx);
    for _ in 0..5 {
        let worker = done
            .recv_timeout(WAIT)
            .expect("a worker hung: readers and the writer deadlocked");
        assert!(worker.expect("every call answered") > 0);
    }
}
