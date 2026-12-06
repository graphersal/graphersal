//! The `*_if` writes of the session (`Precondition`): checked inside the write, with the
//! current revision in the error.

use graphersal_session::{Precondition, Session, SessionError};
use serde_json::json;

const SCHEMA: &str = r#"{"mode":"open","vertices":{"person":{"schema":{"type":"object","properties":{"name":{"type":"string"}}}}}}"#;

fn session() -> Session {
    let mut session = Session::new();
    session.load_sample("modern").unwrap();
    session
}

#[test]
fn a_schema_write_checks_the_revision_it_replaces() {
    let mut session = session();
    let empty = session.schema_revision().unwrap();
    let wrong = Precondition::Match("0".repeat(32));
    match session.set_schema_if(SCHEMA, None, &wrong) {
        Err(SessionError::RevisionMismatch { current, .. }) => {
            assert_eq!(current.as_deref(), Some(empty.as_str()));
        }
        other => panic!("expected a revision mismatch, got {other:?}"),
    }
    assert_eq!(
        session.schema_revision().unwrap(),
        empty,
        "nothing was written"
    );
    let (_, revision) = session
        .set_schema_if(SCHEMA, None, &Precondition::Match(empty))
        .unwrap();
    assert_eq!(session.schema_revision().unwrap(), revision);
    let (_, patched) = session
        .patch_schema_if(r#"{"mode":"none"}"#, &Precondition::Match(revision.clone()))
        .unwrap();
    assert_ne!(patched, revision);
    assert!(
        session
            .patch_schema_if("{}", &Precondition::Match(revision))
            .is_err()
    );
}

#[test]
fn a_query_write_checks_existence_and_revision() {
    let mut session = session();
    let spec = json!({"name": "one", "body": "fn one() { 1 }"});
    let made = session
        .define_query_if(&spec, &Precondition::NoneMatchAny)
        .unwrap();
    assert_eq!(made["ok"], true);
    let revision = made["revision"].as_str().unwrap().to_string();
    assert_eq!(
        session.query_revision_of("one").unwrap().as_deref(),
        Some(revision.as_str())
    );
    assert!(matches!(
        session.define_query_if(&spec, &Precondition::NoneMatchAny),
        Err(SessionError::AlreadyExists(_))
    ));
    assert!(matches!(
        session.drop_query_if("one", &Precondition::Match("x".into())),
        Err(SessionError::RevisionMismatch { .. })
    ));
    assert!(
        session
            .drop_query_if("one", &Precondition::Match(revision))
            .unwrap()
    );
    assert!(matches!(
        session.drop_query_if("one", &Precondition::Exists),
        Err(SessionError::RevisionMismatch { current: None, .. })
    ));
}
