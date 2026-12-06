//! The client path on a READER (perf wave 3 S3): `Session::run_gql_text_reading` and
//! `Session::run_saved_query_text_reading` on a session of `Session::template` answer, value for
//! value, what `run_gql_text` / `run_saved_query_text` answer on the session itself for every
//! call that reads, and answer `None` (nothing ran, nothing counted, the graph unchanged) for
//! every call that may write or that a reader does not run (a saved query written in Rhai).

use super::*;
use crate::{ApiAnswer, QueryOptions, Session, SessionPresets};
use graphersal::auth::{AccessPolicy, ActionKind, Authorizer, ResourceKind};
use graphersal::exec::CancelToken;
use std::sync::Arc;

fn modern() -> Session {
    let mut s = Session::with_presets(SessionPresets::new());
    s.load_sample("modern").expect("the modern sample");
    define(&mut s);
    s
}

/// The sample in a memory store: the graph keeps workload statistics.
fn counted() -> Session {
    let mut s = Session::with_presets(SessionPresets::new());
    s.set_memory_stores(true);
    s.load_sample("modern").expect("the modern sample");
    define(&mut s);
    s
}

fn define(s: &mut Session) {
    for spec in [
        json!({"name": "older", "language": "gql",
               "params": [{"name": "min", "schema": {"type": "integer"}, "default": 30}],
               "body": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name"}),
        json!({"name": "people", "language": "gql",
               "body": "MATCH (p:person) RETURN p ORDER BY p.name"}),
        json!({"name": "add_person", "language": "gql",
               "params": [{"name": "name", "schema": {"type": "string"}}],
               "body": "INSERT (p:person {name: $name}) RETURN p.name AS name"}),
        json!({"name": "rhai_names", "params": [],
               "body": "fn rhai_names() { g.v().has_label(\"person\").values(\"name\") }"}),
    ] {
        let answer = s.define_query(&spec);
        assert_eq!(answer["ok"], true, "{spec}: {answer}");
    }
}

fn reader_of(s: &Session) -> Session {
    s.template()
        .expect("a template")
        .session()
        .expect("a reader session")
}

fn reading() -> Arc<dyn Authorizer> {
    crate::authorizer_for(true, None)
}

fn playground() -> Arc<dyn Authorizer> {
    crate::playground_authorizer()
}

/// The answer's status and body (`{status, body}`): a reader answers both as the session does.
fn value(answer: &ApiAnswer) -> Value {
    json!({"status": answer.status(), "body": answer.to_value()})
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
    if let Some(profile) = value["body"].get_mut("profile") {
        strip(profile);
    }
    value
}

/// The reading GQL calls of the tests: rows of every kind, parameters, errors, a profile.
fn reading_gql() -> Vec<(&'static str, Value, QueryOptions)> {
    let plain = QueryOptions::default;
    let profiled = || QueryOptions::new().with_profile(true);
    vec![
        (
            "MATCH (p:person) RETURN p.name AS name ORDER BY name",
            json!(null),
            plain(),
        ),
        (
            "MATCH (p:person {name: $name}) RETURN p",
            json!({"name": "marko"}),
            plain(),
        ),
        (
            "MATCH (a)-[e:knows]->(b) RETURN a, e, b ORDER BY b.name",
            json!(null),
            plain(),
        ),
        (
            "MATCH p = (a:person)-[:created]->(s) RETURN p",
            json!(null),
            plain(),
        ),
        (
            "MATCH (p:person) RETURN {n: p.name, a: p.age} AS m ORDER BY p.name",
            json!(null),
            plain(),
        ),
        (
            "MATCH (p:person) WHERE p.age > $min RETURN count(*) AS c",
            json!({"min": 28}),
            plain(),
        ),
        (
            "RETURN $x AS x",
            json!({"x": [1, 2.5, "s", {"k": null}]}),
            plain(),
        ),
        (
            "MATCH (p:person) RETURN p.name ORDER BY p.age DESC LIMIT 2",
            json!(null),
            profiled(),
        ),
        // Errors are answered by the reader as the session answers them.
        ("MATCH (p:person RETURN p", json!(null), plain()),
        (
            "MATCH (p:person {name: $missing}) RETURN p",
            json!(null),
            plain(),
        ),
        ("RETURN $x AS x", json!([1]), plain()),
    ]
}

#[test]
fn a_reader_answers_every_reading_gql_call_like_the_session() {
    let mut session = modern();
    let mut reader = reader_of(&session);
    let cancel = CancelToken::new();
    for (query, params, options) in reading_gql() {
        let on_session = session.run_gql_text(query, &params, &options, playground(), &cancel);
        let on_reader = reader
            .run_gql_text_reading(query, &params, &options, reading(), &cancel)
            .unwrap_or_else(|| panic!("a reader runs {query}"));
        assert_eq!(
            normalized(value(&on_session)),
            normalized(value(&on_reader)),
            "{query}"
        );
    }
}

#[test]
fn a_gql_call_that_may_write_runs_nowhere_on_a_reader() {
    let session = counted();
    let mut reader = reader_of(&session);
    let cancel = CancelToken::new();
    let before = session.save_graphson().expect("saved");
    let report_before = session.workload_report().expect("report");
    for query in [
        "INSERT (:person {name: 'x'})",
        "MATCH (p:person) SET p.age = 1",
        "MATCH (p:person {name: 'marko'}) DETACH DELETE p",
        "MATCH (p:person) REMOVE p.age",
        "MERGE (p:person {name: 'y'})",
        // A writing call the hint of a host would not see: the reader still decides.
        "MATCH (p:person) WITH p INSERT (:copy {of: p.name})",
    ] {
        let answer = reader.run_gql_text_reading(
            query,
            &json!(null),
            &QueryOptions::default(),
            reading(),
            &cancel,
        );
        assert!(answer.is_none(), "{query}: {answer:?}");
    }
    assert_eq!(session.save_graphson().expect("saved"), before);
    assert_eq!(
        session.workload_report().expect("report")["queries"],
        report_before["queries"]
    );
}

#[test]
fn a_reader_answers_gql_saved_queries_that_read_and_hands_back_every_other() {
    let mut session = counted();
    let mut reader = reader_of(&session);
    let cancel = CancelToken::new();
    for (name, params) in [
        ("older", json!(null)),
        ("older", json!({"min": 28})),
        ("people", json!(null)),
        // Refusals are answered by the reader as the session answers them.
        ("older", json!({"min": "x"})),
        ("older", json!({"nope": 1})),
        ("unknown", json!(null)),
        ("older", json!([1])),
    ] {
        let on_session = session.run_saved_query_text(
            name,
            &params,
            &QueryOptions::default(),
            playground(),
            &cancel,
        );
        let on_reader = reader
            .run_saved_query_text_reading(
                name,
                &params,
                &QueryOptions::default(),
                reading(),
                &cancel,
            )
            .unwrap_or_else(|| panic!("a reader runs {name} {params}"));
        assert_eq!(value(&on_session), value(&on_reader), "{name} {params}");
    }
    // A writing query and one written in Rhai: only the definition was read.
    let before = session.save_graphson().expect("saved");
    let report_before = session.workload_report().expect("report");
    for (name, params) in [
        ("add_person", json!({"name": "ann"})),
        ("rhai_names", json!(null)),
    ] {
        let answer = reader.run_saved_query_text_reading(
            name,
            &params,
            &QueryOptions::default(),
            reading(),
            &cancel,
        );
        assert!(answer.is_none(), "{name}: {answer:?}");
    }
    assert_eq!(session.save_graphson().expect("saved"), before);
    assert_eq!(
        session.workload_report().expect("report")["queries"],
        report_before["queries"]
    );
}

#[test]
fn reader_calls_count_in_the_workload_statistics_like_the_sessions() {
    let series = |s: &Session| -> Vec<Value> {
        let report = s.workload_report().expect("the workload report");
        let mut rows: Vec<Value> = report["queries"]
            .as_array()
            .expect("query rows")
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
    let cancel = CancelToken::new();
    let mut on_session = counted();
    let host = counted();
    let mut reader = reader_of(&host);
    for _ in 0..2 {
        for (name, params) in [("older", json!(null)), ("older", json!({"min": "x"}))] {
            on_session.run_saved_query_text(
                name,
                &params,
                &QueryOptions::default(),
                playground(),
                &cancel,
            );
            reader
                .run_saved_query_text_reading(
                    name,
                    &params,
                    &QueryOptions::default(),
                    reading(),
                    &cancel,
                )
                .expect("read");
        }
        let query = "MATCH (p:person) RETURN p.name";
        on_session.run_gql_text(
            query,
            &json!(null),
            &QueryOptions::default(),
            playground(),
            &cancel,
        );
        reader
            .run_gql_text_reading(
                query,
                &json!(null),
                &QueryOptions::default(),
                reading(),
                &cancel,
            )
            .expect("read");
    }
    let new = series(&host);
    assert!(
        new.iter()
            .any(|row| row[0] == "saved:older" && row[2] == 4 && row[3] == 2),
        "{new:?}"
    );
    assert_eq!(series(&on_session), new);
}

#[test]
fn a_reader_reports_no_change_while_another_thread_commits() {
    let session = modern();
    let template = session.template().expect("a template");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writer = {
        let commits = commits.clone();
        let template = template.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut writer = template.session().expect("a writing session");
            let cancel = CancelToken::new();
            let mut written = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) && written < 2000 {
                let answer = writer.run_gql_text(
                    "INSERT (:tick {n: 1})",
                    &json!(null),
                    &QueryOptions::default(),
                    playground(),
                    &cancel,
                );
                assert_eq!(answer.to_value()["mutated"], true, "{answer:?}");
                written += 1;
                commits.store(written, std::sync::atomic::Ordering::Relaxed);
            }
            written
        })
    };
    let mut reader = template.session().expect("a reader session");
    let cancel = CancelToken::new();
    // Reads while the writer commits (at least 50 of its commits), bounded in time.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut seen = std::collections::BTreeSet::new();
    while commits.load(std::sync::atomic::Ordering::Relaxed) < 50 {
        assert!(
            std::time::Instant::now() < deadline,
            "the writer did not commit"
        );
        let answer = reader
            .run_gql_text_reading(
                "MATCH (t:tick) RETURN count(*) AS c",
                &json!(null),
                &QueryOptions::default(),
                reading(),
                &cancel,
            )
            .expect("a read");
        assert_eq!(answer.status(), 200, "{answer:?}");
        let answer = answer.to_value();
        assert_eq!(answer["mutated"], false, "{answer}");
        assert_eq!(
            answer["changes"],
            json!({"data": false, "schema": false, "definitions": false})
        );
        seen.insert(answer["results"][0]["c"].as_i64().unwrap_or(-1));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(writer.join().expect("the writer") >= 50);
    // The reads saw the writer's commits come in (each one complete).
    assert!(seen.len() > 1, "{seen:?}");
}

#[test]
fn a_reader_answers_cancelled_and_denied_calls_like_the_session() {
    let mut session = modern();
    let mut reader = reader_of(&session);
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let query = "MATCH (p:person) RETURN p.name";
    let on_session = session.run_gql_text(
        query,
        &json!(null),
        &QueryOptions::default(),
        playground(),
        &cancelled,
    );
    let on_reader = reader
        .run_gql_text_reading(
            query,
            &json!(null),
            &QueryOptions::default(),
            reading(),
            &cancelled,
        )
        .expect("answered");
    assert_eq!(value(&on_session), value(&on_reader));
    // A policy that denies calling saved queries: the same refusal.
    let policy = AccessPolicy::allow_all().deny(ActionKind::Execute, ResourceKind::Definition);
    let cancel = CancelToken::new();
    let on_session = session.run_saved_query_text(
        "older",
        &json!(null),
        &QueryOptions::default(),
        crate::authorizer_for(false, Some(&policy)),
        &cancel,
    );
    let on_reader = reader
        .run_saved_query_text_reading(
            "older",
            &json!(null),
            &QueryOptions::default(),
            crate::authorizer_for(true, Some(&policy)),
            &cancel,
        )
        .expect("answered");
    assert_eq!(value(&on_session)["status"], 403, "{on_session:?}");
    assert_eq!(value(&on_session), value(&on_reader));
}

#[test]
fn a_reader_never_runs_a_gremlin_text() {
    let s = modern();
    let mut reader = reader_of(&s);
    let answer = reader.run_client_on(
        crate::client::Lane::Reader,
        crate::client::ClientCall::Script {
            text: "g.v().count()",
            params: Vec::new(),
        },
        &QueryOptions::default(),
        reading(),
        &CancelToken::new(),
        || "failed".to_string(),
    );
    assert!(answer.is_none());
}
