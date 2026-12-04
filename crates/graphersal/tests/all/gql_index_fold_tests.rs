//! The key filter of a GQL node pattern folded into its source (perf wave 3 E7):
//! `MATCH (p:Person {id: $id}) ...` runs as ONE source step, `v(labels: ["Person"]).has("id",
//! P.eq(4)) [index: vertex Person.id]`, as `g.v().has("Person", "id", 4)` does, instead of an
//! index read followed by a separate `has()` step. The folded condition keeps the equality of
//! the `has(key, P.eq(v))` it comes from (`1` equals `1.0`, a string never equals a number, a
//! list never equals a scalar), so every result equals the unfused plan's
//! (`optimizer.disabled: ["source_filter_pushdown"]`) and the plan without any pushdown.
//!
//! A Gremlin `has(key, P.eq(v))` keeps its plan (it does not fold).
#![cfg(feature = "gql")]

use graphersal::catalog::PropertyIndexDefinition;
use graphersal::prelude::*;
use graphersal::storage::ElementKind;

type Params = Vec<(&'static str, ElementProperty)>;

/// Persons 1..=12 (`id` an integer, `name` "p<i>", KNOWS to the next two), a person whose id
/// is the float `21.0`, one with the string id `"5"`, one with the list id `[7]`, one without
/// id, a `Person:Admin` with id 30, a `Robot` with id 1; KNOWS edges carry `w`.
fn graph(indexes: &[(&str, &str)]) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let mut script = String::from("INSERT ");
    let mut parts = Vec::new();
    for i in 1..=12 {
        parts.push(format!("(p{i}:Person {{id: {i}, name: 'p{i}'}})"));
    }
    for i in 1..=12 {
        for j in [i + 1, i + 2] {
            if j <= 12 {
                parts.push(format!("(p{i})-[:KNOWS {{w: {}}}]->(p{j})", (i + j) % 3));
            }
        }
    }
    parts.push("(f:Person {id: 21.0, name: 'f21'})".into());
    parts.push("(s:Person {id: '5', name: 's5'})".into());
    parts.push("(l:Person {id: [7], name: 'l7'})".into());
    parts.push("(n:Person {name: 'noid'})".into());
    parts.push("(a:Person:Admin {id: 30, name: 'a30'})".into());
    parts.push("(r:Robot {id: 1, name: 'r1'})".into());
    parts.push("(f)-[:KNOWS {w: 1}]->(p1)".into());
    parts.push("(a)-[:KNOWS {w: 2}]->(p2)".into());
    parts.push("(r)-[:KNOWS {w: 0}]->(p3)".into());
    script.push_str(&parts.join(", "));
    graph
        .traversal_mut()
        .gql(&script)
        .to_list()
        .unwrap_or_else(|e| panic!("{e}"));
    for (label, key) in indexes {
        graph
            .traversal_mut()
            .create_index(
                &format!("{label}_{key}"),
                PropertyIndexDefinition::new(ElementKind::Vertex, *label, *key),
            )
            .unwrap();
    }
    graph
}

/// The rows of `query` (in order, or sorted when `sorted`) under the optimizer rules
/// `disabled`, or the error text.
fn rows(graph: &TraversalGraph, query: &str, params: &Params, disabled: &[&str]) -> String {
    let source = GraphTraversalSource::new(graph);
    let source = if disabled.is_empty() {
        source
    } else {
        source.with("optimizer.disabled", disabled.to_vec())
    };
    match source.gql_with(query, params.iter().cloned()).to_list() {
        Ok(rows) => {
            let mut text: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
            text.sort();
            text.join("; ")
        }
        Err(err) => format!("error: {err}"),
    }
}

/// The steps of the plan of `query` (names with their annotations, no counts or times).
fn steps(graph: &TraversalGraph, query: &str, params: &Params) -> Vec<String> {
    let profile = GraphTraversalSource::new(graph)
        .gql_with(query, params.iter().cloned())
        .profile()
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    plan_lines(&profile.to_string())
}

fn plan_lines(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|line| !line.starts_with("====="))
        .skip(1)
        .take_while(|line| !line.starts_with("====="))
        .filter(|line| !line.trim_start().starts_with('[') && !line.contains("TOTAL:"))
        .map(|line| {
            let step = line.trim_start();
            step[..step.find("  ").unwrap_or(step.len())].to_string()
        })
        .collect()
}

const QUERIES: &[&str] = &[
    "MATCH (p:Person {id: $id}) RETURN p.name AS n",
    "MATCH (p:Person {id: $id})-[:KNOWS]->(q) RETURN q.name AS n",
    "MATCH (p:Person {id: $id})-[:KNOWS]->()-[:KNOWS]->(f) RETURN count(DISTINCT f) AS c",
    "MATCH (p:Person {id: $id}) RETURN count(*) AS c",
    "MATCH (p:Person) WHERE p.id = $id RETURN p.name AS n",
    "MATCH (p:Person {id: $id, name: $name}) RETURN p.name AS n",
    "MATCH (p:Person {name: $name}) RETURN p.id AS i",
    "MATCH (p:Person|Robot {id: $id}) RETURN p.name AS n",
    "MATCH (p:Person:Admin {id: $id}) RETURN p.name AS n",
    "MATCH (p {id: $id}) RETURN p.name AS n",
    "MATCH (p:Person {id: $id}) WHERE p.name <> 'p4' RETURN p.name AS n",
    "MATCH (p:Person {id: 21}) RETURN p.name AS n",
    "MATCH (p:Person {id: 21.0}) RETURN p.name AS n",
    "MATCH (p:Person {id: '5'}) RETURN p.name AS n",
    "MATCH (p:Person {name: 'p4', id: 4}) RETURN p.name AS n",
    "MATCH ()-[r:KNOWS {w: $w}]->() RETURN count(r) AS c",
    "MATCH (p:Person)-[r:KNOWS {w: $w}]->(q) RETURN p.name AS a, q.name AS b",
    "MATCH (p:Person {id: $id}) RETURN p {.name, .id} AS m",
];

fn parameter_sets() -> Vec<Params> {
    let values: Vec<ElementProperty> = vec![
        ElementProperty::from(1_i64),
        ElementProperty::from(4_i64),
        ElementProperty::from(21_i64),
        ElementProperty::from(21.0_f64),
        ElementProperty::from(4.0_f64),
        ElementProperty::from(3.5_f64),
        ElementProperty::from("5"),
        ElementProperty::from(5_i64),
        ElementProperty::from(7_i64),
        ElementProperty::from(30_i64),
        ElementProperty::from(99_i64),
        ElementProperty::from(true),
        ElementProperty::Null,
        ElementProperty::Array(vec![ElementProperty::from(7_i64)]),
    ];
    let names = ["p4", "s5", "f21", "nobody"];
    let mut sets = Vec::new();
    for (at, value) in values.into_iter().enumerate() {
        sets.push(vec![
            ("id", value.clone()),
            ("name", ElementProperty::from(names[at % names.len()])),
            ("w", ElementProperty::from((at % 3) as i64)),
        ]);
    }
    sets
}

/// Every query with every parameter set on `graph` answers like the unfused plan and like the
/// plan without any pushdown or index.
fn equal_to_unfused(graph: &TraversalGraph) {
    for query in QUERIES {
        for params in parameter_sets() {
            let fused = rows(graph, query, &params, &[]);
            let unfused = rows(graph, query, &params, &["source_filter_pushdown"]);
            let plain = rows(
                graph,
                query,
                &params,
                &["source_filter_pushdown", "property_index"],
            );
            assert_eq!(fused, unfused, "{query} {params:?}");
            assert_eq!(fused, plain, "{query} {params:?}");
        }
    }
}

#[test]
fn folded_keys_answer_like_the_unfused_plan_without_indexes() {
    equal_to_unfused(&graph(&[]));
}

#[test]
fn folded_keys_answer_like_the_unfused_plan_with_indexes() {
    equal_to_unfused(&graph(&[
        ("Person", "id"),
        ("Person", "name"),
        ("Robot", "id"),
        ("Admin", "id"),
    ]));
}

#[test]
fn folded_keys_answer_like_the_unfused_plan_with_a_label_less_index() {
    let mut g = graph(&[]);
    g.traversal_mut()
        .create_index(
            "any_id",
            PropertyIndexDefinition::label_less(ElementKind::Vertex, "id"),
        )
        .unwrap();
    equal_to_unfused(&g);
}

#[test]
fn the_folded_equality_is_the_gql_equality() {
    let g = graph(&[("Person", "id")]);
    let q = "MATCH (p:Person {id: $id}) RETURN p.name AS n";
    let one = |v: ElementProperty| rows(&g, q, &vec![("id", v)], &[]);
    // `21` finds the float `21.0`, and `4.0` the integer `4`.
    assert!(one(ElementProperty::from(21_i64)).contains("f21"));
    assert!(one(ElementProperty::from(4.0_f64)).contains("p4"));
    // A string is never a number, a list never a scalar; the Robot is no Person.
    let five = one(ElementProperty::from(5_i64));
    assert!(five.contains("p5") && !five.contains("s5"), "{five}");
    let seven = one(ElementProperty::from(7_i64));
    assert!(seven.contains("p7") && !seven.contains("l7"), "{seven}");
    assert!(!one(ElementProperty::from(1_i64)).contains("r1"));
}

#[test]
fn an_indexed_key_is_one_source_step() {
    let g = graph(&[("Person", "id"), ("Person", "name")]);
    let id = |v: i64| vec![("id", ElementProperty::from(v))];
    // A parameter, then the 2-hop from it.
    assert_eq!(
        steps(&g, "MATCH (p:Person {id: $id}) RETURN p.name AS n", &id(4)),
        [
            r#"v(labels: ["Person"]).has("id", P.eq(4)) [index: vertex Person.id]"#,
            r#"gql:project("n")"#,
        ]
    );
    let hop2 = steps(
        &g,
        "MATCH (p:Person {id: $id})-[:KNOWS]->()-[:KNOWS]->(f) RETURN count(DISTINCT f) AS c",
        &id(4),
    );
    assert_eq!(
        hop2[0],
        r#"v(labels: ["Person"]).has("id", P.eq(4)) [index: vertex Person.id]"#
    );
    assert!(!hop2[1].starts_with("has("), "{hop2:?}");
    // A literal folds the same.
    assert_eq!(
        steps(&g, "MATCH (p:Person {id: 4}) RETURN p.name AS n", &vec![])[0],
        r#"v(labels: ["Person"]).has("id", P.eq(4)) [index: vertex Person.id]"#
    );
    // A string served exactly: the index answers it, nothing re-checks it.
    assert_eq!(
        steps(
            &g,
            "MATCH (p:Person {name: $name}) RETURN p.id AS i",
            &vec![("name", ElementProperty::from("p4"))]
        )[0],
        r#"v(labels: ["Person"]).has("name", P.eq("p4")) [index: vertex Person.name, exact]"#
    );
    // Several keys: all folded, the index serves one.
    let both = steps(
        &g,
        "MATCH (p:Person {id: $id, name: 'p4'}) RETURN p.name AS n",
        &id(4),
    );
    assert!(
        both[0].starts_with(r#"v(labels: ["Person"]).has("id", P.eq(4)).has("name", P.eq("p4"))"#),
        "{both:?}"
    );
    assert!(both[0].contains("[index: vertex Person."), "{both:?}");
    assert_eq!(both[1], r#"gql:project("n")"#, "{both:?}");
}

#[test]
fn a_key_without_an_index_is_folded_into_the_scan() {
    let g = graph(&[("Person", "id")]);
    assert_eq!(
        steps(
            &g,
            "MATCH (p:Person {name: $name}) RETURN p.id AS i",
            &vec![("name", ElementProperty::from("p4"))]
        ),
        [
            r#"v(labels: ["Person"]).has("name", P.eq("p4"))"#,
            r#"gql:project("i")"#,
        ]
    );
    let none = graph(&[]);
    assert_eq!(
        steps(
            &none,
            "MATCH (p:Person {id: $id}) RETURN p.name AS n",
            &vec![("id", ElementProperty::from(4_i64))]
        )[0],
        r#"v(labels: ["Person"]).has("id", P.eq(4))"#
    );
}

#[test]
fn label_disjunctions_fold_and_a_second_label_factor_stops_the_fold() {
    let g = graph(&[("Person", "id"), ("Robot", "id")]);
    let id = |v: i64| vec![("id", ElementProperty::from(v))];
    assert_eq!(
        steps(
            &g,
            "MATCH (p:Person|Robot {id: $id}) RETURN p.name AS n",
            &id(1)
        )[0],
        r#"v(labels: ["Person", "Robot"]).has("id", P.eq(1)) [index: vertex Person.id, vertex Robot.id]"#
    );
    // `:Person:Admin` is `has_label("Person").has_label("Admin")`: the fold stops at the second
    // label filter, as it does for `g.v().has_label("Person").has_label("Admin").has("id", 30)`;
    // the index still serves the key.
    let both = steps(
        &g,
        "MATCH (p:Person:Admin {id: $id}) RETURN p.name AS n",
        &id(30),
    );
    assert_eq!(
        both[..3],
        [
            r#"v(labels: ["Person"]) [index: vertex Person.id]"#.to_string(),
            r#"has_label("Admin")"#.to_string(),
            r#"has("id", P.eq(30))"#.to_string(),
        ],
        "{both:?}"
    );
}

#[test]
fn the_fold_is_the_optimizers_and_gremlin_has_p_keeps_its_plan() {
    let g = graph(&[("Person", "id")]);
    let profile = GraphTraversalSource::new(&g)
        .with("optimizer.disabled", vec!["source_filter_pushdown"])
        .gql_with(
            "MATCH (p:Person {id: $id}) RETURN p.name AS n",
            [("id", ElementProperty::from(4_i64))],
        )
        .profile()
        .unwrap()
        .to_string();
    let lines = plan_lines(&profile);
    assert!(
        lines.iter().any(|l| l == r#"has("id", P.eq(4))"#),
        "{lines:?}"
    );
    // The Gremlin step `has(key, P.eq(v))` is not folded (its plan is unchanged).
    let gremlin = GraphTraversalSource::new(&g)
        .v(None)
        .has_label("Person")
        .has_p("id", P::Eq(4_i64))
        .values("name")
        .profile()
        .unwrap()
        .to_string();
    let lines = plan_lines(&gremlin);
    assert_eq!(lines[1], r#"has("id", P.eq(4))"#, "{lines:?}");
}

#[test]
fn a_cached_plan_folds_every_call_value() {
    let g = graph(&[("Person", "id")]);
    let q = "MATCH (p:Person {id: $id}) RETURN p.name AS n";
    for value in [
        ElementProperty::from(4_i64),
        ElementProperty::from("5"),
        ElementProperty::from(21.0_f64),
        ElementProperty::from(true),
        ElementProperty::from(6_i64),
    ] {
        let params = vec![("id", value.clone())];
        let first = steps(&g, q, &params);
        assert!(
            first[0].starts_with(r#"v(labels: ["Person"]).has("id", P.eq("#),
            "{first:?}"
        );
        assert_eq!(first[1], r#"gql:project("n")"#, "{first:?}");
        assert_eq!(
            rows(&g, q, &params, &[]),
            rows(&g, q, &params, &["source_filter_pushdown"]),
            "{value:?}"
        );
    }
}
