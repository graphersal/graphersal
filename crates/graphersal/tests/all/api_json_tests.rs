//! The typed API encoding (`graphersal::script::ValueEncoding::Typed`): the answers of the public
//! query endpoints (`/api/v1/gql`, `/gremlin`, `/query`) and its reader `TypedValue` for their
//! parameters. Every data value round-trips exactly (write, then read); vertices, edges, paths
//! and graph values have their tagged shapes and are refused as parameters; JSON-native values
//! stay native; the typed writer is not slower than the plain one on a large result.
#![cfg(all(feature = "script", feature = "serde"))]

use std::sync::Arc;

use crate::ci_support::skip_on_ci;
use crate::script_host::{ScriptExecution, eval_value};
use graphersal::prelude::*;
use graphersal::script::{TypedValue, ValueEncoding, write_value_json};
use graphersal::temporal::TemporalKind;
use graphersal::vector::VectorElement;
use serde::Deserialize;
use serde_json::{Value, json};

fn typed(value: &ElementProperty) -> String {
    let mut out = String::new();
    write_value_json(value, ValueEncoding::Typed, &mut out).expect("typed JSON");
    out
}

fn plain(value: &ElementProperty) -> String {
    let mut out = String::new();
    write_value_json(value, ValueEncoding::Plain, &mut out).expect("plain JSON");
    out
}

fn read(text: &str) -> Result<ElementProperty, String> {
    let mut reader = serde_json::Deserializer::from_str(text);
    TypedValue::deserialize(&mut reader)
        .map(TypedValue::into_value)
        .map_err(|err| err.to_string())
}

fn json_of(value: &ElementProperty) -> Value {
    serde_json::from_str(&typed(value)).expect("valid JSON")
}

/// Writes `value` typed, reads it back and asserts the same value (`PartialEq`, plus the same
/// typed text again, which also tells a float from an integer and NaN from NaN).
fn round_trip(value: ElementProperty) {
    let text = typed(&value);
    let back = read(&text).unwrap_or_else(|err| panic!("{text}: {err}"));
    assert_eq!(typed(&back), text, "{value:?}");
    if !matches!(&value, ElementProperty::Number(n) if n.as_f64().is_some_and(f64::is_nan)) {
        assert_eq!(back, value, "{text}");
    }
}

fn temporal(kind: TemporalKind, text: &str) -> ElementProperty {
    ElementProperty::Temporal(Temporal::parse_as(kind, text).expect(text))
}

fn object(entries: Vec<(&str, ElementProperty)>) -> ElementProperty {
    let mut map = PropertyMap::new();
    for (key, value) in entries {
        map.insert(key, value);
    }
    ElementProperty::Object(Box::new(map))
}

fn uuid() -> ElementProperty {
    ElementProperty::Uuid(0x4b6f3c1e_8a0b_4b5c_9d4e_1f2a3b4c5d6e)
}

fn data_values() -> Vec<ElementProperty> {
    let safe = (1_i64 << 53) - 1;
    let mut map = ValueMap::new();
    map.insert(ElementProperty::from(1_i64), ElementProperty::from("one"));
    map.insert(ElementProperty::from("two"), ElementProperty::from(2.5));
    map.insert(uuid(), ElementProperty::Array(vec![]));
    vec![
        ElementProperty::Null,
        ElementProperty::from(true),
        ElementProperty::from(false),
        ElementProperty::from(0_i64),
        ElementProperty::from(-7_i64),
        ElementProperty::from(safe),
        ElementProperty::from(-safe),
        ElementProperty::from(safe + 1),
        ElementProperty::from(-safe - 1),
        ElementProperty::from(safe + 2),
        ElementProperty::from(-safe - 2),
        ElementProperty::from(i64::MAX),
        ElementProperty::from(i64::MIN),
        ElementProperty::from(2.5),
        ElementProperty::from(2.0),
        ElementProperty::from(-0.0),
        ElementProperty::from(1e300),
        ElementProperty::from(9_007_199_254_740_993.0),
        ElementProperty::from(f64::NAN),
        ElementProperty::from(f64::INFINITY),
        ElementProperty::from(f64::NEG_INFINITY),
        ElementProperty::from(""),
        ElementProperty::from("quote \" back\\slash\nnew line \u{1} Grüße 🙂"),
        ElementProperty::from("2024-03-02"),
        ElementProperty::from("4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"),
        uuid(),
        temporal(TemporalKind::Date, "2024-03-02"),
        temporal(TemporalKind::LocalDateTime, "2024-03-02T10:15:30.123456789"),
        temporal(TemporalKind::DateTime, "2024-03-02T10:15:30+02:00"),
        temporal(TemporalKind::DateTime, "2024-03-02T10:15:30Z"),
        temporal(
            TemporalKind::DateTime,
            "2024-03-02T10:15:30+01:00[Europe/Berlin]",
        ),
        temporal(TemporalKind::Time, "10:15:30.5"),
        temporal(TemporalKind::OffsetTime, "10:15:30-05:00"),
        temporal(TemporalKind::Duration, "PT1H30M"),
        temporal(TemporalKind::Duration, "P1Y2M3D"),
        temporal(TemporalKind::Duration, "P1M2DT3H"),
        ElementProperty::from(Vector::from_f32(vec![0.1, -2.5, 3.0]).expect("f32")),
        ElementProperty::from(
            Vector::from_f32(vec![0.5, 1.0, -0.25])
                .and_then(|v| v.quantize(VectorElement::F16))
                .expect("f16"),
        ),
        ElementProperty::from(
            Vector::from_f32(vec![0.5, 1.0, -0.25])
                .and_then(|v| v.quantize(VectorElement::I8))
                .expect("i8"),
        ),
        ElementProperty::from(
            Vector::from_f32(vec![0.5, -1.0, 0.25, 0.0, 1.0])
                .and_then(|v| v.quantize(VectorElement::Bit))
                .expect("bit"),
        ),
        ElementProperty::Array(vec![]),
        ElementProperty::Array(vec![
            ElementProperty::from(1_i64),
            ElementProperty::from(i64::MAX),
            uuid(),
            ElementProperty::Array(vec![ElementProperty::from(f64::NAN)]),
        ]),
        object(vec![]),
        object(vec![
            ("b", ElementProperty::from(1_i64)),
            ("a", uuid()),
            ("with space", ElementProperty::Null),
            (
                "nested",
                object(vec![("@type", ElementProperty::from("g:UUID"))]),
            ),
        ]),
        // A user map with an `@type` key of its own, and one shaped like a tag.
        object(vec![
            ("@type", ElementProperty::from("person")),
            ("name", ElementProperty::from("ann")),
        ]),
        object(vec![
            ("@type", ElementProperty::from("g:UUID")),
            (
                "@value",
                ElementProperty::from("4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"),
            ),
        ]),
        ElementProperty::Map(Box::new(map)),
    ]
}

#[test]
fn every_data_value_round_trips_exactly() {
    for value in data_values() {
        round_trip(value.clone());
        // Nested in a list and in a map, too.
        round_trip(ElementProperty::Array(vec![value.clone()]));
        round_trip(object(vec![("x", value)]));
    }
}

#[test]
fn json_native_values_stay_native() {
    let safe = (1_i64 << 53) - 1;
    assert_eq!(typed(&ElementProperty::from(safe)), "9007199254740991");
    assert_eq!(typed(&ElementProperty::from(-safe)), "-9007199254740991");
    assert_eq!(typed(&ElementProperty::from(2.0)), "2.0");
    assert_eq!(typed(&ElementProperty::from("x")), "\"x\"");
    assert_eq!(typed(&ElementProperty::Null), "null");
    let map = object(vec![
        ("b", ElementProperty::from(1_i64)),
        (
            "a",
            ElementProperty::Array(vec![ElementProperty::from(true)]),
        ),
    ]);
    assert_eq!(typed(&map), r#"{"b":1,"a":[true]}"#);
    // For the JSON-native values both encodings are the same text.
    for value in [
        ElementProperty::from(safe),
        ElementProperty::from(2.5),
        ElementProperty::from("text"),
        map,
    ] {
        assert_eq!(typed(&value), plain(&value));
    }
}

#[test]
fn values_json_would_lose_are_tagged() {
    let safe = (1_i64 << 53) - 1;
    for (value, expected) in [
        (
            ElementProperty::from(safe + 1),
            json!({"@type": "g:Int64", "@value": "9007199254740992"}),
        ),
        (
            ElementProperty::from(-safe - 2),
            json!({"@type": "g:Int64", "@value": "-9007199254740993"}),
        ),
        (
            ElementProperty::from(f64::NAN),
            json!({"@type": "g:Double", "@value": "NaN"}),
        ),
        (
            ElementProperty::from(f64::NEG_INFINITY),
            json!({"@type": "g:Double", "@value": "-Infinity"}),
        ),
        (
            uuid(),
            json!({"@type": "g:UUID", "@value": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"}),
        ),
        (
            temporal(TemporalKind::Date, "2024-03-02"),
            json!({"@type": "gx:LocalDate", "@value": "2024-03-02"}),
        ),
        (
            temporal(TemporalKind::DateTime, "2024-03-02T10:15:30+02:00"),
            json!({"@type": "gx:OffsetDateTime", "@value": "2024-03-02T10:15:30+02:00"}),
        ),
        (
            ElementProperty::from(Vector::from_f32(vec![0.5, -2.0]).expect("f32")),
            json!({"@type": "graphersal:Vector", "@value": {"element": "f32", "data": [0.5, -2.0]}}),
        ),
        (
            object(vec![("@type", ElementProperty::from("person"))]),
            json!({"@type": "graphersal:Object", "@value": {"@type": "person"}}),
        ),
    ] {
        assert_eq!(json_of(&value), expected, "{value:?}");
    }
    let mut map = ValueMap::new();
    map.insert(ElementProperty::from(1_i64), ElementProperty::from("one"));
    assert_eq!(
        json_of(&ElementProperty::Map(Box::new(map))),
        json!({"@type": "g:Map", "@value": [1, "one"]})
    );
}

fn modern() -> Arc<Graph> {
    Arc::new(GraphSource::tinkerpop_modern())
}

/// The results of `script`'s `execute()` written in `encoding`.
fn results_json(graph: Arc<Graph>, script: &str, encoding: ValueEncoding) -> Value {
    let exec = eval_value(graph, &format!("{script}.execute()"))
        .expect("runs")
        .cast::<ScriptExecution>();
    let mut out = String::new();
    exec.write_results_json_with(&mut out, encoding)
        .expect("written");
    serde_json::from_str(&out).expect("valid JSON")
}

#[test]
fn vertices_edges_and_paths_have_their_tagged_shapes() {
    let vertex = results_json(modern(), r#"g.V("1")"#, ValueEncoding::Typed);
    assert_eq!(
        vertex,
        json!([{"@type": "g:Vertex", "@value": {"id": "1", "label": "person",
            "labels": ["person"], "properties": {"name": "marko", "age": 29}}}])
    );
    let edge = results_json(modern(), r#"g.E("0")"#, ValueEncoding::Typed);
    assert_eq!(
        edge,
        json!([{"@type": "g:Edge", "@value": {"id": "0", "label": "knows", "out_v": "1",
            "out_v_label": "person", "in_v": "2", "in_v_label": "person",
            "properties": {"weight": 0.5}}}])
    );
    let path = results_json(
        modern(),
        r#"g.V("1").as("a").out_e("knows").order().by(T.id).limit(1).as("e").in_v().as("b", "c").path()"#,
        ValueEncoding::Typed,
    );
    let path = &path[0];
    assert_eq!(path["@type"], "g:Path", "{path}");
    assert_eq!(
        path["@value"]["labels"],
        json!([["a"], ["e"], ["b", "c"]]),
        "{path}"
    );
    let objects = path["@value"]["objects"].as_array().expect("objects");
    assert_eq!(
        objects
            .iter()
            .map(|o| o["@type"].clone())
            .collect::<Vec<_>>(),
        [json!("g:Vertex"), json!("g:Edge"), json!("g:Vertex")]
    );
    // The plain encoding is unchanged: a path is the list of its objects, a vertex untyped.
    let plain_path = results_json(
        modern(),
        r#"g.V("1").out("knows").path()"#,
        ValueEncoding::Plain,
    );
    assert!(plain_path[0].is_array(), "{plain_path}");
    let plain_vertex = results_json(modern(), r#"g.V("1")"#, ValueEncoding::Plain);
    assert_eq!(plain_vertex[0]["label"], "person");
    // A vertex with several labels lists them all, the first is `label`.
    let graph = Arc::new(GraphSource::empty());
    let _ = eval_value(
        graph.clone(),
        r#"g.add_v("a").property("name", "x").add_label("b").iterate()"#,
    )
    .expect("added");
    let labelled = results_json(graph, "g.V()", ValueEncoding::Typed);
    assert_eq!(
        labelled[0]["@value"]["labels"].as_array().map(Vec::len),
        Some(2)
    );
}

#[test]
fn a_graph_value_is_tagged_with_its_listing() {
    let graph = results_json(
        modern(),
        r#"g.E("0").subgraph("sg").cap("sg")"#,
        ValueEncoding::Typed,
    );
    let graph = &graph[0];
    assert_eq!(graph["@type"], "graphersal:Graph", "{graph}");
    assert_eq!(
        graph["@value"]["vertices"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(graph["@value"]["edges"][0]["@type"], "g:Edge", "{graph}");
}

#[test]
fn a_property_named_at_type_is_escaped_inside_an_element() {
    let graph = Arc::new(GraphSource::empty());
    let _ = eval_value(
        graph.clone(),
        r#"g.add_v("thing").property("@type", "x").iterate()"#,
    )
    .expect("added");
    let rows = results_json(graph, "g.V()", ValueEncoding::Typed);
    assert_eq!(
        rows[0]["@value"]["properties"],
        json!({"@type": "graphersal:Object", "@value": {"@type": "x"}})
    );
}

#[test]
fn elements_paths_graphs_and_reserved_tags_are_no_parameters() {
    let vertex = typed(&results_one(r#"g.V("1")"#));
    let edge = typed(&results_one(r#"g.E("0")"#));
    let path = typed(&results_one(r#"g.V("1").out("knows").limit(1).path()"#));
    for text in [
        vertex.as_str(),
        edge.as_str(),
        path.as_str(),
        r#"{"@type": "graphersal:Graph", "@value": {"vertices": [], "edges": []}}"#,
        r#"{"@type": "graphersal:BlobRef", "@value": {}}"#,
    ] {
        let err = read(text).expect_err(text);
        assert!(err.contains("not a data value"), "{text}: {err}");
    }
    for (text, says) in [
        (r#"{"@type": "g:Set", "@value": [1]}"#, "reserved"),
        (
            r#"{"@type": "g:Nope", "@value": 1}"#,
            "unknown or malformed type tag",
        ),
        (
            r#"{"@type": "g:UUID", "@value": "x"}"#,
            "not a canonical uuid",
        ),
        (
            r#"{"@type": "g:UUID", "@value": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e", "x": 1}"#,
            "may only have the keys",
        ),
        (
            r#"{"@type": "g:Int64", "@value": "9223372036854775808"}"#,
            "int64 range",
        ),
        (r#"{"@type": "g:Int64", "@value": 1.5}"#, "g:Int64"),
        (r#"{"@type": "g:Double", "@value": "nan"}"#, "g:Double"),
        (r#"{"@type": "g:Map", "@value": [1]}"#, "even number"),
        (
            r#"{"@type": "gx:LocalDate", "@value": "03/02/2024"}"#,
            "gx:LocalDate",
        ),
        (r#"{"@type": 5, "@value": 1}"#, "a string"),
        (r#"{"@type": "g:UUID"}"#, "a string"),
        ("9223372036854775808", "exceeding i64::MAX"),
    ] {
        let err = read(text).expect_err(text);
        assert!(err.contains(says), "{text}: {err}");
    }
}

/// An integer literal above `u64::MAX` reaches serde as a float (no arbitrary precision): the
/// reader then sees a float. The text check of the hosts (`graphersal-session`'s
/// `check_integer_literals`) refuses it before parsing; this pins what the reader alone does.
#[test]
fn the_reader_takes_integers_exactly_and_floats_as_floats() {
    assert_eq!(
        read("9007199254740993"),
        Ok(ElementProperty::from(9_007_199_254_740_993_i64))
    );
    assert_eq!(
        read("-9223372036854775808"),
        Ok(ElementProperty::from(i64::MIN))
    );
    assert_eq!(read("2.0"), Ok(ElementProperty::from(2.0)));
    assert_eq!(
        read(r#"{"@type": "g:Int64", "@value": 5}"#),
        Ok(ElementProperty::from(5_i64))
    );
    assert_eq!(
        read(r#"{"@type": "g:Double", "@value": 5}"#),
        Ok(ElementProperty::from(5.0))
    );
    assert_eq!(
        read(r#""2024-03-02""#),
        Ok(ElementProperty::from("2024-03-02"))
    );
    // Beyond u64 the JSON parser itself made a float of the literal (the hosts refuse that text).
    assert_eq!(
        read("18446744073709551616"),
        Ok(ElementProperty::from(1.8446744073709552e19))
    );
}

fn results_one(script: &str) -> ElementProperty {
    eval_value(modern(), &format!("{script}.execute()"))
        .expect("runs")
        .cast::<ScriptExecution>()
        .result_values()
        .expect("values")
        .remove(0)
}

#[test]
fn script_values_are_written_typed_like_their_converted_values() {
    use graphersal::script::{script_value_to_property, write_script_results_json_with};
    for script in [
        r#"[1, 9007199254740993, -9223372036854775807 - 1, 2.5, "x", (), true]"#,
        r#"#{"@type": "person", n: 9007199254740993, u: UUID.from_string("4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e")}"#,
        r#"g.V("1").out_e().to_list()"#,
        r#"[g.inject("2024-03-02").as_date().next(), 0.0 / 0.0, [#{a: [1]}]]"#,
        r#"g.V().group().by(T.label).by(__.count()).next()"#,
    ] {
        let value = eval_value(modern(), script).expect(script);
        let mut written = String::new();
        write_script_results_json_with(&value, 0, ValueEncoding::Typed, &mut written)
            .expect("written");
        let property = script_value_to_property(value.clone(), 0).expect("converted");
        let items = match (value.is_array(), property) {
            (true, ElementProperty::Array(items)) => items,
            (_, other) => vec![other],
        };
        assert_eq!(written, typed(&ElementProperty::Array(items)), "{script}");
        // The plain form is unchanged by the typed one.
        let mut plain_text = String::new();
        graphersal::script::write_script_results_json(&value, 0, &mut plain_text).expect("plain");
        assert!(!plain_text.contains("g:Int64"), "{script}: {plain_text}");
    }
}

/// The typed writer is not slower than the plain one (`lower` + value JSON) on a large result:
/// 100 000 vertices with three properties, and the same rows as maps. Medians of several runs;
/// the typed writer may be at most 10 % slower (it is expected to be faster: no `lower` tree).
#[test]
fn the_typed_writer_is_not_slower_than_the_plain_one() {
    if skip_on_ci("timing") {
        return;
    }
    let graph = Arc::new(GraphSource::empty());
    graph
        .write()
        .traversal_mut()
        .gql("UNWIND range(1, 100000) AS i INSERT (:item {i: i, name: 'n' + toString(i), score: i * 1.5})")
        .iterate()
        .expect("the items");
    for script in ["g.V()", "g.V().value_map()"] {
        let exec = eval_value(graph.clone(), &format!("{script}.execute()"))
            .expect("runs")
            .cast::<ScriptExecution>();
        let time = |encoding: ValueEncoding| {
            let mut runs: Vec<f64> = (0..7)
                .map(|_| {
                    let mut out = String::new();
                    let started = std::time::Instant::now();
                    exec.write_results_json_with(&mut out, encoding)
                        .expect("written");
                    let elapsed = started.elapsed().as_secs_f64();
                    assert!(out.len() > 1_000_000);
                    elapsed
                })
                .collect();
            runs.sort_by(f64::total_cmp);
            runs[runs.len() / 2]
        };
        // Warm up both, then measure alternately.
        time(ValueEncoding::Plain);
        time(ValueEncoding::Typed);
        let plain = time(ValueEncoding::Plain);
        let typed = time(ValueEncoding::Typed);
        eprintln!(
            "{script}: 100000 rows, plain {:.1} ms, typed {:.1} ms ({:.2}x)",
            plain * 1e3,
            typed * 1e3,
            typed / plain
        );
        assert!(
            typed <= plain * 1.10,
            "{script}: typed {typed:.4}s vs plain {plain:.4}s"
        );
    }
}
