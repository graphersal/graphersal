//! The casing and time rules of the session's public answers (v1fix F3): every key is
//! snake_case, an instant is an RFC 3339 UTC string ending in `Z`, a duration an integer whose
//! key names its unit. UI-only answers (graph view, layout, selection, filter, views, edit,
//! create) and user data are exempt; the Store answers are covered by the Store's own test.

use graphersal_session::Session;
use serde_json::{Value, json};

/// The paths of every object key that is not snake_case (dots allowed inside a key: limit names).
fn camel_keys(value: &Value, path: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                let bad = key.chars().any(|c| c.is_ascii_uppercase())
                    && !key.chars().all(|c| c.is_ascii_uppercase() || c == '_');
                // User data (a property, a label, a catalog name) is not a key of the answer.
                if bad {
                    out.push(format!("{path}.{key}"));
                }
                camel_keys(inner, &format!("{path}.{key}"), out);
            }
        }
        Value::Array(items) => {
            for item in items {
                camel_keys(item, path, out);
            }
        }
        _ => {}
    }
}

/// Instants (`*_at`, `start`, `until`, `observed_since`) are RFC 3339 text or null.
fn check_times(value: &Value, path: &str, bad: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                let instant = key.ends_with("_at") || key == "observed_since" || key == "until";
                if instant && !inner.is_null() {
                    let ok = inner
                        .as_str()
                        .is_some_and(|s| s.ends_with('Z') && s.contains('T'));
                    if !ok {
                        bad.push(format!("{path}.{key} = {inner}"));
                    }
                }
                if key.ends_with("_micros") || key.ends_with("Ms") || key == "micros" {
                    bad.push(format!("{path}.{key} is not a `_ms`/`_us` duration"));
                }
                check_times(inner, &format!("{path}.{key}"), bad);
            }
        }
        Value::Array(items) => items.iter().for_each(|i| check_times(i, path, bad)),
        _ => {}
    }
}

#[test]
fn the_session_answers_are_snake_case_with_rfc_3339_instants() {
    let mut session = Session::new();
    session.set_memory_stores(true);
    session.load_sample("modern").unwrap();
    let rule = json!({"name": "names", "label": "person", "path": "name", "min_bytes": 1});
    assert_eq!(session.define_compression(&rule)["ok"], true);
    let mut answers: Vec<(&str, Value)> = vec![
        ("info", session.info().unwrap()),
        ("statistics", session.statistics_with_process().unwrap()),
        ("process_memory", session.process_memory()),
        ("compressions", session.list_compressions().unwrap()),
        (
            "estimate",
            session.estimate_compression(&json!({"label": "person", "path": "name"})),
        ),
        ("indexes", session.list_indexes().unwrap()),
        ("advice", session.advise(&json!({"everything": true}))),
        ("workload", session.workload_report().unwrap()),
        (
            "workload_history",
            session.workload_report_with_history("minutes").unwrap(),
        ),
    ];
    answers.push(("jobs", session.jobs_view().unwrap()));
    let (mut keys, mut times) = (Vec::new(), Vec::new());
    for (name, answer) in &answers {
        camel_keys(answer, name, &mut keys);
        check_times(answer, name, &mut times);
    }
    assert!(keys.is_empty(), "camelCase keys: {keys:#?}");
    assert!(times.is_empty(), "time keys breaking the rule: {times:#?}");
}
