//! The typed value encoding of the client path (`client.rs`, the answers of `POST /api/v1/gql`,
//! `/gremlin`, `/query`): results carry `g:Vertex`, `g:Edge`, `g:Path` (with the step labels),
//! `g:UUID`, the temporal tags, `g:Int64` beyond 2^53 - 1, `graphersal:Object` and
//! `graphersal:Graph`; parameters are read in the same encoding (`TypedValue`), elements and
//! paths refused; `check_integer_literals` refuses an integer literal beyond the int64 range.

use super::*;
use crate::{QueryOptions, RunOptions, Session, SessionPresets};
use graphersal::exec::CancelToken;

fn modern() -> Session {
    let mut s = Session::with_presets(SessionPresets::new());
    s.load_sample("modern").expect("the modern sample");
    s
}

fn gql(s: &mut Session, query: &str, params: Value) -> Value {
    s.run_gql(
        query,
        &params,
        &RunOptions::default(),
        crate::playground_authorizer(),
        &CancelToken::new(),
    )
}

fn gremlin(s: &mut Session, query: &str, params: Value) -> Value {
    legacy_answer(s.run_gremlin_text(
        query,
        &params,
        &QueryOptions::default(),
        crate::playground_authorizer(),
        &CancelToken::new(),
    ))
}

#[test]
fn gql_rows_carry_typed_elements_and_paths() {
    let mut s = modern();
    let answer = gql(
        &mut s,
        "MATCH p = (a:person {name: 'marko'})-[e:knows]->(b) RETURN a, e, p ORDER BY b.name \
         LIMIT 1",
        json!(null),
    );
    assert_eq!(answer["ok"], true, "{answer}");
    let row = &answer["results"][0];
    assert_eq!(
        row["a"],
        json!({"@type": "g:Vertex", "@value": {"id": "1", "label": "person",
            "labels": ["person"], "properties": {"name": "marko", "age": 29}}})
    );
    assert_eq!(row["e"]["@type"], "g:Edge", "{answer}");
    let edge = &row["e"]["@value"];
    assert_eq!(
        (&edge["out_v"], &edge["out_v_label"], &edge["in_v_label"]),
        (&json!("1"), &json!("person"), &json!("person")),
        "{answer}"
    );
    assert_eq!(row["p"]["@type"], "g:Path", "{answer}");
    let objects = row["p"]["@value"]["objects"].as_array().expect("objects");
    assert_eq!(objects.len(), 3, "{answer}");
    assert_eq!(
        row["p"]["@value"]["labels"].as_array().map(Vec::len),
        Some(3),
        "{answer}"
    );
}

#[test]
fn gremlin_paths_keep_their_step_labels() {
    let mut s = modern();
    let answer = gremlin(
        &mut s,
        r#"g.V(who).as("a").out("knows").as("b", "c").order().by("name").limit(1).path()"#,
        json!({"who": "1"}),
    );
    assert_eq!(answer["ok"], true, "{answer}");
    let path = &answer["results"][0];
    assert_eq!(path["@type"], "g:Path", "{answer}");
    assert_eq!(path["@value"]["labels"], json!([["a"], ["b", "c"]]));
    assert_eq!(path["@value"]["objects"][1]["@value"]["id"], "4"); // josh
}

#[test]
fn computed_values_are_typed() {
    let mut s = modern();
    let answer = gremlin(
        &mut s,
        r#"#{"@type": "kept", big: 9007199254740993, small: 9007199254740991,
             nan: 0.0 / 0.0, id: UUID.from_string("4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"),
             day: g.inject("2024-03-02").as_date().next()}"#,
        json!(null),
    );
    assert_eq!(answer["ok"], true, "{answer}");
    let value = &answer["results"][0];
    assert_eq!(value["@type"], "graphersal:Object", "{answer}");
    let map = &value["@value"];
    assert_eq!(map["@type"], "kept");
    assert_eq!(
        map["big"],
        json!({"@type": "g:Int64", "@value": "9007199254740993"})
    );
    assert_eq!(map["small"], json!(9_007_199_254_740_991_i64));
    assert_eq!(map["nan"], json!({"@type": "g:Double", "@value": "NaN"}));
    assert_eq!(
        map["id"],
        json!({"@type": "g:UUID", "@value": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"})
    );
    assert_eq!(map["day"]["@type"], "gx:OffsetDateTime", "{answer}");
}

#[test]
fn a_graph_value_is_a_tagged_graph() {
    let mut s = modern();
    let answer = gremlin(&mut s, r#"g.E("0").subgraph("sg").cap("sg")"#, json!(null));
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(
        answer["results"][0]["@type"], "graphersal:Graph",
        "{answer}"
    );
    assert_eq!(
        answer["results"][0]["@value"]["edges"][0]["@type"], "g:Edge",
        "{answer}"
    );
    // The graph `g` itself, as a Rhai body answers it.
    let answer = gremlin(&mut s, "g", json!(null));
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(
        answer["results"][0]["@type"], "graphersal:Graph",
        "{answer}"
    );
}

#[test]
fn tagged_parameters_arrive_as_their_values() {
    let mut s = modern();
    let params = json!({
        "id": {"@type": "g:UUID", "@value": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"},
        "big": {"@type": "g:Int64", "@value": "9223372036854775807"},
        "nan": {"@type": "g:Double", "@value": "NaN"},
        "day": {"@type": "gx:LocalDate", "@value": "2024-03-02"},
        "at": {"@type": "gx:OffsetDateTime", "@value": "2024-03-02T10:00:00+02:00"},
        "vec": {"@type": "graphersal:Vector", "@value": {"element": "f32", "data": [0.5, 1.0]}},
        "obj": {"@type": "graphersal:Object", "@value": {"@type": "mine", "n": 1}},
        "keyed": {"@type": "g:Map", "@value": [1, "one", 2, "two"]},
        "nested": {"list": [{"@type": "g:UUID", "@value": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"}]},
    });
    let answer = gremlin(
        &mut s,
        "[type_of(id), type_of(big), type_of(nan), type_of(day), type_of(at), type_of(vec), \
          type_of(obj), type_of(keyed), type_of(nested.list[0])]",
        params.clone(),
    );
    assert_eq!(answer["ok"], true, "{answer}");
    let types: Vec<&str> = answer["results"]
        .as_array()
        .expect("types")
        .iter()
        .map(|t| t.as_str().unwrap_or_default())
        .collect();
    assert_eq!(types[2], "f64", "{answer}");
    assert_eq!(types[1], "i64", "{answer}");
    assert_eq!(types[6], "map", "{answer}");
    assert!(
        !types.contains(&"string"),
        "no tagged value stays a string: {answer}"
    );
    // Each value comes back in the same encoding it was sent in.
    for name in ["id", "big", "nan", "day", "at", "vec", "obj", "keyed"] {
        let echoed = gremlin(&mut s, name, params.clone());
        assert_eq!(echoed["results"], json!([params[name]]), "{name}: {echoed}");
    }
    // A GQL parameter, too.
    let answer = gql(&mut s, "RETURN $id AS id", params.clone());
    assert_eq!(answer["results"][0]["id"], params["id"], "{answer}");
}

#[test]
fn elements_paths_and_malformed_tags_are_refused_as_parameters() {
    let mut s = modern();
    for (value, says) in [
        (
            json!({"@type": "g:Vertex", "@value": {"id": "1", "label": "person", "labels": [], "properties": {}}}),
            "not a data value",
        ),
        (json!({"@type": "g:Edge", "@value": {}}), "not a data value"),
        (
            json!({"@type": "g:Path", "@value": {"labels": [], "objects": []}}),
            "not a data value",
        ),
        (json!({"@type": "g:Set", "@value": []}), "reserved"),
        (
            json!({"@type": "nope", "@value": 1}),
            "unknown or malformed",
        ),
        (
            json!({"@type": "g:UUID", "@value": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e", "x": 1}),
            "may only have the keys",
        ),
        (json!({"@type": "g:Int64", "@value": "1e3"}), "g:Int64"),
    ] {
        for answer in [
            gql(&mut s, "RETURN $x AS x", json!({ "x": value.clone() })),
            gremlin(&mut s, "x", json!({ "x": value.clone() })),
        ] {
            assert_eq!(answer["ok"], false, "{value}: {answer}");
            assert_eq!(answer["mutated"], false, "{answer}");
            let message = answer["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains(says), "{value}: {message}");
        }
    }
}

#[test]
fn integer_literals_beyond_int64_are_refused_on_the_text() {
    use crate::queries::check_integer_literals;
    for ok in [
        r#"{"x": 9223372036854775807, "y": -9223372036854775808}"#,
        r#"{"x": 1e30, "y": 18446744073709551616.0, "z": -1.5E+300}"#,
        r#"{"x": "18446744073709551616", "y": "a \" 99999999999999999999 \\"}"#,
        r#"[0, -0, 12, [3.5e-2]]"#,
        "",
    ] {
        assert!(check_integer_literals(ok).is_ok(), "{ok}");
    }
    for refused in [
        r#"{"x": 9223372036854775808}"#,
        r#"{"x": -9223372036854775809}"#,
        r#"{"a": [1, {"b": 18446744073709551616}]}"#,
        r#"{"s": "\\", "x": 100000000000000000000}"#,
    ] {
        let err = check_integer_literals(refused).expect_err(refused);
        assert!(err.to_string().contains("outside the int64 range"), "{err}");
    }
}
