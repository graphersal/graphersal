//! `ElementProperty::Path`: a materialized path keeps its step labels on the Rust value
//! (`PathValue`), while every untyped output (value JSON, tables, script values), equality,
//! hashing and ordering treat it as the plain list of its objects, and a property write stores
//! it as that list.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::script_host::{ScriptExecution, eval_value, rhai};
use graphersal::prelude::*;
use graphersal::storage::{normalize_properties, normalize_property_value};

fn modern() -> Arc<Graph> {
    Arc::new(GraphSource::tinkerpop_modern())
}

fn labels(path: &PathValue) -> Vec<Vec<&str>> {
    path.labels()
        .map(|step| step.iter().map(CompactString::as_str).collect())
        .collect()
}

fn hash_of(value: &ElementProperty) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn path_of(objects: Vec<ElementProperty>) -> ElementProperty {
    ElementProperty::Path(Box::new(PathValue::from_objects(objects)))
}

#[test]
fn the_path_variant_keeps_element_property_at_32_bytes() {
    assert_eq!(std::mem::size_of::<ElementProperty>(), 32);
}

/// The result values (the Rust values a host gets) of `script`'s `execute()`.
fn results(script: &str) -> Vec<ElementProperty> {
    eval_value(modern(), &format!("{script}.execute()"))
        .unwrap()
        .cast::<ScriptExecution>()
        .result_values()
        .unwrap()
}

#[test]
fn a_path_result_carries_its_step_labels() {
    let results = results(r#"g.V("1").as("a").out().as("b").as("c").path()"#);
    assert_eq!(results.len(), 3);
    for result in &results {
        let path = result.as_path().expect("a path value");
        assert_eq!(path.len(), 2);
        assert_eq!(labels(path), vec![vec!["a"], vec!["b", "c"]]);
        assert_eq!(
            path.objects()[0].as_vertex().map(VertexValue::id),
            Some("1")
        );
    }
}

#[test]
fn the_rust_terminals_return_the_labels() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let results = lock
        .traversal()
        .v("1")
        .as_("a")
        .out(None)
        .path()
        .to_list()
        .unwrap();
    assert_eq!(results.len(), 3);
    let path = results[0].as_path().expect("a path value");
    assert_eq!(labels(path), vec![vec!["a"], vec![]]);
}

#[test]
fn an_unlabeled_position_has_an_empty_label_list() {
    let results = results(r#"g.V("1").out().as("x").path().by("name")"#);
    let path = results[0].as_path().expect("a path value");
    assert_eq!(labels(path), vec![vec![], vec!["x"]]);
    assert_eq!(path.objects()[0], ElementProperty::from("marko"));
}

#[test]
fn a_nested_path_keeps_its_labels_too() {
    let rows = results(r#"g.V("1").as("start").project("p").by(__.out().path())"#);
    let nested = rows[0]
        .as_object()
        .and_then(|map| map.get("p"))
        .and_then(ElementProperty::as_path)
        .expect("a nested path value");
    assert_eq!(labels(nested), vec![vec!["start"], vec![]]);
    // Collected by a side effect, a path stays a path too.
    let collected_rows = results(r#"g.V("1").as("a").out().path().aggregate("x").cap("x")"#);
    let collected = collected_rows[0].as_array().expect("the bucket");
    assert_eq!(collected.len(), 3);
    assert!(collected.iter().all(|item| item.as_path().is_some()));
}

#[test]
fn a_path_equals_hashes_and_orders_as_the_list_of_its_objects() {
    let objects = vec![ElementProperty::from(1_i64), ElementProperty::from("x")];
    let labeled = ElementProperty::Path(Box::new(PathValue::from_steps([
        (objects[0].clone(), vec![CompactString::new("a")]),
        (objects[1].clone(), Vec::new()),
    ])));
    let plain = path_of(objects.clone());
    let list = ElementProperty::Array(objects);
    assert_eq!(labeled, list);
    assert_eq!(list, labeled);
    assert_eq!(labeled, plain);
    assert_eq!(hash_of(&labeled), hash_of(&list));
    assert_eq!(hash_of(&plain), hash_of(&list));
    assert_eq!(format!("{labeled:?}"), format!("{list:?}"));
    // `PathValue`'s own equality compares the labels too.
    assert_ne!(labeled.as_path(), plain.as_path());
    // A path is a list for `as_array`.
    assert_eq!(labeled.as_array(), list.as_array());
}

#[test]
fn the_untyped_outputs_of_a_path_are_the_plain_list() {
    let script = r#"g.V("1").as("a").out().as("b").path()"#;
    let mut exec = eval_value(modern(), &format!("{script}.execute()"))
        .unwrap()
        .cast::<ScriptExecution>();
    let values = exec.result_values().unwrap();
    assert!(values.iter().all(|value| value.as_path().is_some()));
    // The JSON writers write each path as the list of its objects, exactly like the same
    // objects in a plain list.
    let mut results = String::new();
    exec.write_results_json(&mut results).unwrap();
    let lists: Vec<ElementProperty> = values
        .iter()
        .map(|value| ElementProperty::Array(value.as_array().unwrap().clone()))
        .collect();
    let mut expected = String::from("[");
    for (index, list) in lists.iter().enumerate() {
        if index > 0 {
            expected.push(',');
        }
        expected.push_str(&serde_json::to_string(list).unwrap());
    }
    expected.push(']');
    assert_eq!(results, expected);
    assert!(
        results.starts_with(r#"[[{"id":"1","label":"person""#),
        "{results}"
    );
    let whole: serde_json::Value = serde_json::from_str(&exec.to_json().unwrap()).unwrap();
    let written: serde_json::Value = serde_json::from_str(&results).unwrap();
    assert_eq!(whole["results"], written);
    // Serde of the value itself (the plain physical codec).
    assert_eq!(
        serde_json::to_string(&values[0]).unwrap(),
        serde_json::to_string(&lists[0]).unwrap()
    );
}

#[test]
fn a_script_sees_a_path_as_an_array() {
    let kind = eval_value(modern(), r#"type_of(g.V("1").as("a").out().path().next())"#)
        .unwrap()
        .into_string()
        .unwrap();
    assert_eq!(kind, "array");
    let items = eval_value(modern(), r#"g.V("1").out().path().by("name").to_list()"#)
        .unwrap()
        .cast::<rhai::Array>();
    let first = items[0].clone().cast::<rhai::Array>();
    assert_eq!(first[0].clone().into_string().unwrap(), "marko");
}

#[test]
fn a_property_write_stores_a_path_as_the_list_of_its_objects() {
    let graph = GraphSource::tinkerpop_modern();
    let mut lock = graph.write();
    let v = lock.get_vertex_by_id("1").unwrap().expect("vertex 1");
    let path = ElementProperty::Path(Box::new(PathValue::from_steps([(
        ElementProperty::from("x"),
        vec![CompactString::new("a")],
    )])));
    lock.set_vertex_property(v, "p".into(), path.clone())
        .unwrap();
    let mut nested = PropertyMap::default();
    nested.insert("inner", path.clone());
    lock.set_vertex_property(v, "o".into(), ElementProperty::Object(Box::new(nested)))
        .unwrap();
    let mut inserted = PropertyMap::default();
    inserted.insert("q", ElementProperty::Array(vec![path.clone()]));
    let w = lock
        .insert_vertex(None, vec!["thing".into()], inserted)
        .unwrap();
    let stored = lock.vertex_properties(v).unwrap().expect("properties");
    assert!(matches!(stored.get("p"), Some(ElementProperty::Array(_))));
    assert!(matches!(
        stored
            .get("o")
            .and_then(ElementProperty::as_object)
            .and_then(|o| o.get("inner")),
        Some(ElementProperty::Array(_))
    ));
    let stored = lock.vertex_properties(w).unwrap().expect("properties");
    let Some(ElementProperty::Array(items)) = stored.get("q") else {
        panic!("a list");
    };
    assert!(matches!(items[0], ElementProperty::Array(_)));
}

#[test]
fn a_traversal_writes_a_path_as_the_list_of_its_objects() {
    let graph = modern();
    let script = r#"g.V("1").property("p", __.as("a").out().path().by("name").limit(1)).iterate();
        g.V("1").values("p")"#;
    let written = eval_value(graph, &format!("{script}.execute()"))
        .unwrap()
        .cast::<ScriptExecution>()
        .result_values()
        .unwrap();
    assert!(
        matches!(written[0], ElementProperty::Array(_)),
        "{written:?}"
    );
}

#[test]
fn the_normalizing_write_checks_flatten_paths_and_refuse_elements() {
    let flat = normalize_property_value("p", path_of(vec![1_i64.into()])).unwrap();
    assert_eq!(flat, ElementProperty::Array(vec![1_i64.into()]));
    assert!(flat.as_path().is_none());
    let vertex = ElementProperty::Vertex(Box::new(VertexValue::new(
        "1",
        Vec::new(),
        PropertyMap::default(),
    )));
    assert!(normalize_property_value("p", path_of(vec![vertex])).is_err());
    let mut properties = PropertyMap::default();
    properties.insert("a", path_of(vec![path_of(vec![2_i64.into()])]));
    let properties = normalize_properties(properties).unwrap();
    let Some(ElementProperty::Array(outer)) = properties.get("a") else {
        panic!("a list");
    };
    assert!(matches!(outer[0], ElementProperty::Array(_)));
}

#[test]
fn an_injected_path_value_is_a_path_again() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let path = ElementProperty::Path(Box::new(PathValue::from_steps([
        (ElementProperty::from(1_i64), vec![CompactString::new("a")]),
        (ElementProperty::from(2_i64), Vec::new()),
    ])));
    let back = lock
        .traversal()
        .inject(vec![path.clone()])
        .to_list()
        .unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].as_path(), path.as_path());
}

#[cfg(feature = "gql")]
#[test]
fn a_gql_path_result_is_a_path_value_without_labels() {
    let rows = results(r#"g.gql("MATCH p = (a:person {name: 'marko'})-[:created]->(b) RETURN p")"#);
    assert_eq!(rows.len(), 1);
    let path = rows[0]
        .as_object()
        .and_then(|row| row.get("p"))
        .and_then(ElementProperty::as_path)
        .expect("a path value");
    assert_eq!(path.len(), 3);
    assert!(path.labels().all(<[CompactString]>::is_empty));
}

#[test]
fn an_unlabelled_path_is_equal_across_both_constructors() {
    let steps = || {
        [
            (ElementProperty::from(1_i64), Vec::new()),
            (2_i64.into(), Vec::new()),
        ]
    };
    let a = PathValue::from_steps(steps());
    let b = PathValue::from_objects(vec![1_i64.into(), 2_i64.into()]);
    assert_eq!(a, b);
    assert_eq!(a.labels().count(), 2);
    assert!(a.labels_at(1).is_empty() && a.labels_at(9).is_empty());
}
