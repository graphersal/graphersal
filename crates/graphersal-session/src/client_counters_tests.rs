//! The commit fields of the client path's answers (`POST /api/v1/gql|gremlin|query`): `counters`
//! (the committed run unit's `MutationCounts`, read right before the commit) and `commit_seq`
//! (the commit sequence number after a committed write), on the session and on a reader.

use super::*;
use crate::{QueryOptions, RunOptions, Session, SessionPresets};
use graphersal::exec::CancelToken;
use std::sync::Arc;

fn modern() -> Session {
    let mut s = Session::with_presets(SessionPresets::new());
    s.load_sample("modern").expect("the modern sample");
    let answer = s.define_query(&json!({
        "name": "add_person", "language": "gql",
        "params": [{"name": "name", "schema": {"type": "string"}}],
        "body": "INSERT (p:person {name: $name}) RETURN p.name AS name"
    }));
    assert_eq!(answer["ok"], true, "{answer}");
    s
}

fn playground() -> Arc<dyn graphersal::auth::Authorizer> {
    crate::playground_authorizer()
}

fn gql(s: &mut Session, query: &str) -> Value {
    s.run_gql(
        query,
        &Value::Null,
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    )
}

fn gremlin(s: &mut Session, query: &str) -> Value {
    legacy_answer(gremlin_answer(s, query))
}

fn gremlin_answer(s: &mut Session, query: &str) -> crate::ApiAnswer {
    s.run_gremlin_text(
        query,
        &Value::Null,
        &QueryOptions::default(),
        playground(),
        &CancelToken::new(),
    )
}

/// `{vertices_created, vertices_deleted, edges_created, edges_deleted, properties_set,
/// labels_changed}`.
fn counters(vc: u64, vd: u64, ec: u64, ed: u64, ps: u64, lc: u64) -> Value {
    json!({"vertices_created": vc, "vertices_deleted": vd, "edges_created": ec,
           "edges_deleted": ed, "properties_set": ps, "labels_changed": lc})
}

#[test]
fn writes_answer_their_counters_and_commit_seq_reads_zero_and_null() {
    let mut s = modern();
    let read = gql(&mut s, "MATCH (p:person) RETURN p.name AS name");
    assert_eq!(read["counters"], counters(0, 0, 0, 0, 0, 0), "{read}");
    assert_eq!(read["commit_seq"], Value::Null, "{read}");

    let first = gql(
        &mut s,
        "INSERT (:city {name: 'Rome'})-[:in]->(:country {name: 'Italy'})",
    );
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["counters"], counters(2, 0, 1, 0, 0, 0), "{first}");
    let seq = first["commit_seq"]
        .as_u64()
        .expect("a committed write's position");

    let set = gremlin(
        &mut s,
        "g.V().has(\"name\", \"marko\").property(\"age\", 30).iterate(); \
         g.V().has(\"name\", \"vadas\").properties(\"age\").drop().iterate(); \
         g.V().has(\"name\", \"lop\").add_label(\"place\")",
    );
    assert_eq!(set["ok"], true, "{set}");
    assert_eq!(set["counters"], counters(0, 0, 0, 0, 2, 1), "{set}");
    assert_eq!(set["commit_seq"], seq + 1, "one run, one commit: {set}");

    let dropped = gremlin(&mut s, "g.V().has(\"name\", \"josh\").drop()");
    assert_eq!(dropped["counters"], counters(0, 1, 0, 3, 0, 0), "{dropped}");
    assert_eq!(dropped["commit_seq"], seq + 2, "{dropped}");

    let saved = s.run_saved_query(
        "add_person",
        &json!({"name": "ann"}),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(saved["counters"], counters(1, 0, 0, 0, 0, 0), "{saved}");
    assert_eq!(saved["commit_seq"], seq + 3, "{saved}");

    // A whole run: an element added and dropped again counts both.
    let both = gremlin(
        &mut s,
        "g.add_v(\"tmp\").iterate(); g.V().has_label(\"tmp\").drop().iterate(); 1",
    );
    assert_eq!(both["counters"], counters(1, 1, 0, 0, 0, 0), "{both}");
    assert_eq!(both["mutated"], true, "{both}");
}

#[test]
fn a_failed_run_answers_a_problem_without_commit_fields() {
    let mut s = modern();
    let failed = gremlin_answer(&mut s, "g.add_v(\"x\").iterate(); throw \"no\";");
    assert_eq!(failed.status(), 422, "{failed:?}");
    let body = failed.to_value();
    for key in ["counters", "commit_seq", "mutated", "changes", "results"] {
        assert!(body.get(key).is_none(), "{key}: {body}");
    }
    let left = gql(&mut s, "MATCH (n:x) RETURN count(n) AS c");
    assert_eq!(
        left["results"][0]["c"], 0,
        "the write was rolled back: {left}"
    );
    // A refusal before the run (parameters that are not an object): a problem too.
    let refused = s.run_gql_text(
        "MATCH (n) RETURN n",
        &json!([1]),
        &QueryOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(refused.status(), 400, "{refused:?}");
    assert!(refused.to_value().get("counters").is_none(), "{refused:?}");
}

#[test]
fn a_reader_answers_zero_counters_and_no_commit_seq_like_the_session() {
    let mut s = modern();
    let mut reader = s
        .template()
        .expect("a template")
        .session()
        .expect("a reader session");
    let query = "MATCH (p:person) RETURN p.name AS name ORDER BY name";
    let options = QueryOptions::default();
    let cancel = CancelToken::new();
    let on_session = s
        .run_gql_text(query, &Value::Null, &options, playground(), &cancel)
        .to_value();
    let on_reader = (&reader
        .run_gql_text_reading(
            query,
            &Value::Null,
            &options,
            crate::authorizer_for(true, None),
            &cancel,
        )
        .expect("a read runs on a reader"))
        .to_value();
    assert_eq!(on_reader, on_session);
    assert_eq!(on_reader["counters"], counters(0, 0, 0, 0, 0, 0));
    assert_eq!(on_reader["commit_seq"], Value::Null);
}

#[test]
fn a_run_without_a_run_unit_answers_no_counters_after_a_write() {
    let mut s = modern();
    s.set_read_only_runs(true).expect("read-only runs");
    let read = gql(&mut s, "MATCH (p:person) RETURN count(p) AS n");
    assert_eq!(read["counters"], counters(0, 0, 0, 0, 0, 0), "{read}");
    // A host that did not refuse the write: every traversal was a unit of its own, uncounted.
    let wrote = gql(&mut s, "INSERT (:city {name: 'Rome'})");
    assert_eq!(wrote["ok"], true, "{wrote}");
    assert_eq!(wrote["mutated"], true, "{wrote}");
    assert_eq!(wrote["counters"], Value::Null, "{wrote}");
    assert!(wrote["commit_seq"].is_u64(), "{wrote}");
}
