//! The full sort (`order()`, GQL `ORDER BY`) and the duplicate removal (`dedup()`, GQL
//! `DISTINCT`) fed in pages by the paged start (S4 of the paged pipeline): over a graph several
//! pages large (pages of 256 under a 1 MB `traversal.max_materialized_bytes`) every answer equals
//! the unpaged run, row for row, in the same order: ties keep their input order (stable sort),
//! `NULL`s and missing keys behave as without paging, duplicates keep their first occurrence, and
//! an error is the same error. The unpaged oracle is the same query under the default limit
//! (one page holds 16 384 elements, so the 3 000-vertex scan fits one page and runs at once),
//!. A profile proves the paged runs really went page by page.
#![cfg(feature = "gql")]

use graphersal::prelude::*;

const LIMIT: &str = "traversal.max_materialized_bytes";
const PERSONS: usize = 3_000;

/// `PERSONS` `Person` vertices: `id` = i, `age` = i % 7 (many ties), `name` = `n{i % 50}` (absent
/// for every 11th person: a missing key / `NULL`), `score` = a float with equal values; and one
/// `KNOWS` edge from each person to `(i * 31 + 7) % PERSONS` and to `(i * 17 + 3) % PERSONS` (so
/// vertices are reached by several paths).
fn graph() -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<_> = (0..PERSONS)
        .map(|i| {
            let mut props = PropertyMap::from([
                ("id", ElementProperty::from(i as i64)),
                ("age", ElementProperty::from((i % 7) as i64)),
                ("score", ElementProperty::from(((i % 5) as f64) / 2.0)),
            ]);
            if i % 11 != 0 {
                props.insert("name", ElementProperty::from(format!("n{}", i % 50)));
            }
            graph
                .insert_vertex(None, vec!["Person".into()], props)
                .expect("vertex")
        })
        .collect();
    for i in 0..PERSONS {
        for to in [(i * 31 + 7) % PERSONS, (i * 17 + 3) % PERSONS] {
            graph
                .insert_edge(
                    None,
                    Some("KNOWS".into()),
                    handles[i],
                    handles[to],
                    PropertyMap::new(),
                )
                .expect("edge");
        }
    }
    graph
}

type Build<'a> = fn(
    GraphTraversalSource<'a, &'a TraversalGraph>,
) -> GraphTraversalSource<'a, &'a TraversalGraph>;

/// Gremlin: the paged run (1 MB) and the run under the default limit answer the same.
#[test]
fn gremlin_barriers_answer_the_same_paged_and_unpaged() {
    let graph = graph();
    let cases: Vec<(&str, Build)> = vec![
        ("order().by(age)", |g| {
            g.v(None).has_label("Person").order().by("age").values("id")
        }),
        ("order().by(age, desc).by(name)", |g| {
            g.v(None)
                .order()
                .by("age")
                .by(Order::Desc)
                .by("name")
                .values("id")
        }),
        ("order() natural", |g| g.v(None).values("score").order()),
        ("order().by(label) all ties", |g| {
            g.v(None).order().by(By::Label).values("id")
        }),
        ("out().order().by(name, desc)", |g| {
            g.v(None)
                .out(None)
                .order()
                .by("name")
                .by(Order::Desc)
                .values("id")
        }),
        ("order().by(traversal)", |g| {
            g.v(None)
                .order()
                .by(__::out_e(None).count())
                .by(Order::Desc)
                .values("id")
        }),
        ("order().by(Order.desc) values", |g| {
            g.v(None).values("age").order().by(Order::Desc)
        }),
        ("dedup() vertices", |g| {
            g.v(None).out(None).dedup().values("id")
        }),
        ("dedup() values", |g| g.v(None).values("age").dedup()),
        ("dedup() floats", |g| g.v(None).values("score").dedup()),
        ("dedup().by(name)", |g| {
            g.v(None).out(None).dedup().by("name").values("id")
        }),
        ("dedup().by(traversal)", |g| {
            g.v(None)
                .out(None)
                .dedup()
                .by(__::out_e(None).count())
                .values("id")
        }),
        ("dedup(a, b)", |g| {
            g.v(None)
                .as_("a")
                .out(None)
                .as_("b")
                .dedup_scoped_labels(Scope::Global, ["a", "b"])
                .by("age")
                .values("id")
        }),
        ("dedup().order()", |g| {
            g.v(None)
                .out(None)
                .dedup()
                .order()
                .by("age")
                .by("id")
                .values("id")
        }),
    ];
    for (name, build) in cases {
        let paged = build(graph.traversal().with(LIMIT, 1_000_000)).to_list();
        let big = build(graph.traversal()).to_list();
        assert!(!big.as_ref().expect(name).is_empty(), "{name}");
        assert_eq!(format!("{paged:?}"), format!("{big:?}"), "{name}");
        // The paged run went page by page, the oracle ran at once.
        let calls = |source| build(source).profile().expect(name).metrics()[0].calls();
        assert!(
            calls(graph.traversal().with(LIMIT, 1_000_000)) > 1,
            "{name}"
        );
        assert_eq!(calls(graph.traversal()), 1, "{name}");
    }
}

/// GQL: `ORDER BY` (stable ties, `NULL` last ascending and first descending, several keys, after
/// a join) and `DISTINCT` (`NULL`s equal, `1` and `1.0` one value), paged and unpaged.
#[test]
fn gql_barriers_answer_the_same_paged_and_unpaged() {
    let graph = graph();
    let queries = [
        "MATCH (p:Person) RETURN p.id AS id, p.age AS age ORDER BY p.age",
        "MATCH (p:Person) RETURN p.id AS id ORDER BY p.name",
        "MATCH (p:Person) RETURN p.id AS id ORDER BY p.name DESC, p.age DESC",
        "MATCH (p:Person) RETURN p.name AS name, p.age AS age ORDER BY name, age DESC",
        "MATCH (p:Person) RETURN p.id AS id, p.score AS s ORDER BY s DESC",
        "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a.id AS x, b.id AS y ORDER BY b.age, a.name",
        "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age > b.age \
         RETURN a.id AS x ORDER BY a.age DESC",
        "MATCH (p:Person) RETURN DISTINCT p.age AS age",
        "MATCH (p:Person) RETURN DISTINCT p.name AS name",
        "MATCH (p:Person) RETURN DISTINCT p.score AS s",
        "MATCH (p:Person) RETURN DISTINCT p.age AS age, p.name AS name",
        "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN DISTINCT b.id AS y",
        "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN DISTINCT a.age AS x, b.age AS y",
        "MATCH (p:Person) RETURN DISTINCT p.age AS age ORDER BY age DESC",
        "MATCH (p:Person) RETURN DISTINCT p.name AS name ORDER BY name",
    ];
    for query in queries {
        let paged = graph
            .traversal()
            .with(LIMIT, 1_000_000)
            .gql(query)
            .to_list();
        let big = graph.traversal().gql(query).to_list();
        assert!(!big.as_ref().expect(query).is_empty(), "{query}");
        assert_eq!(format!("{paged:?}"), format!("{big:?}"), "{query}");
        let calls = |g: GraphTraversalSource<'_, &TraversalGraph>| {
            g.gql(query).profile().expect(query).metrics()[0].calls()
        };
        assert!(
            calls(graph.traversal().with(LIMIT, 1_000_000)) > 1,
            "{query}"
        );
        assert_eq!(calls(graph.traversal()), 1, "{query}");
    }
}

/// An error of a key (`by()` or `ORDER BY`) is the same error, whichever way the input is cut.
#[test]
fn a_key_error_is_the_same_paged_and_unpaged() {
    let graph = graph();
    // A division by zero in the key of a row that is not on the first page.
    let query = "MATCH (p:Person) RETURN p.id AS id ORDER BY 1 / (p.id - 2000)";
    let paged = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .gql(query)
        .to_list();
    let big = graph.traversal().gql(query).to_list();
    assert!(big.is_err(), "{big:?}");
    assert_eq!(
        paged.map_err(|e| e.to_string()),
        big.map_err(|e| e.to_string())
    );
    // A `dedup().by(..)` with a second `by()` is refused before any row.
    let bad = |g: GraphTraversalSource<'_, &TraversalGraph>| {
        g.v(None).dedup().by("name").by("age").to_list()
    };
    assert_eq!(
        bad(graph.traversal().with(LIMIT, 1_000_000)).map_err(|e| e.to_string()),
        bad(graph.traversal()).map_err(|e| e.to_string())
    );
}

/// A sort or a distinct whose held rows do not fit the per-query limit fails at a page boundary
/// (the rows it holds are charged), where the limit is exact, not after the whole input is built.
#[test]
fn held_rows_are_charged_per_page() {
    let graph = graph();
    // 3 000 rows of 80 bytes (240 kB) do not fit 200 kB: the sort stops with the limit error.
    let sorted = graph
        .traversal()
        .with(LIMIT, 200_000)
        .v(None)
        .order()
        .by("age")
        .to_list();
    assert!(sorted.is_err(), "{sorted:?}");
    let distinct = graph
        .traversal()
        .with(LIMIT, 200_000)
        .gql("MATCH (p:Person) RETURN DISTINCT p.id AS id")
        .to_list();
    assert!(distinct.is_err(), "{distinct:?}");
    // Under a limit that holds them, the same plans answer.
    assert!(
        graph
            .traversal()
            .with(LIMIT, 2_000_000)
            .v(None)
            .order()
            .by("age")
            .to_list()
            .is_ok()
    );
}
