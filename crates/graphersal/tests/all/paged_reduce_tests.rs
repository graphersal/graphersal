//! The reducing barriers (`Barrier` category: `sum`, `mean`, `min`, `max`, then `fold`, `group`,
//! `group_count`, ...) fed in pages by the paged start (S5 of the paged pipeline). Over a graph
//! several pages large (pages of 256 under a 1 MB `traversal.max_materialized_bytes`) every
//! answer, and every error, equals the unpaged run: the oracle is the same query under the
//! default limit (one page holds 16 384 elements, so the 3 000-vertex scan runs at once). A
//! profile proves the paged runs really went page by page.
#![cfg(feature = "gql")]

use graphersal::prelude::*;

const LIMIT: &str = "traversal.max_materialized_bytes";
const PERSONS: usize = 3_000;

/// `PERSONS` `Person` vertices: `id` = i, `age` = i % 7 (many ties), `score` = a float with
/// equal values, `mix` = an integer for even i and a float for odd i (`.5` steps), `name`
/// = `n{i % 50}` (absent for every 11th person), `opt` present on every 5th person only, `big` =
/// 4e18 on three vertices spread over pages (their sum overflows `i64`), and two `KNOWS` edges
/// from each person (so vertices are reached by several paths and merge into bulks).
fn graph() -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<_> = (0..PERSONS)
        .map(|i| {
            let mut props = PropertyMap::from([
                ("id", ElementProperty::from(i as i64)),
                ("age", ElementProperty::from((i % 7) as i64)),
                ("score", ElementProperty::from(((i % 5) as f64) / 2.0)),
            ]);
            if i % 2 == 0 {
                props.insert("mix", ElementProperty::from(i as i64));
            } else {
                props.insert("mix", ElementProperty::from(i as f64 + 0.5));
            }
            if i % 11 != 0 {
                props.insert("name", ElementProperty::from(format!("n{}", i % 50)));
            }
            if i % 5 == 0 {
                props.insert("opt", ElementProperty::from((i % 13) as i64));
            }
            if [10, 1500, 2900].contains(&i) {
                props.insert("big", ElementProperty::from(4_000_000_000_000_000_000_i64));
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

type Source<'a> = GraphTraversalSource<'a, &'a TraversalGraph>;
type Build<'a> = fn(Source<'a>) -> Source<'a>;

/// Runs every case paged and unpaged: the answers (errors included, with their step frames) are
/// equal, the paged run went page by page and the oracle ran at once. `empty` cases answer
/// nothing, so only equality is checked.
fn check<'a>(graph: &'a TraversalGraph, cases: Vec<(&str, Build<'a>)>) {
    for (name, build) in cases {
        let paged = build(graph.traversal().with(LIMIT, 1_000_000)).to_list();
        let big = build(graph.traversal()).to_list();
        assert_eq!(format!("{paged:?}"), format!("{big:?}"), "{name}");
        if big.is_err() {
            // A failed run has no profile; the same error is the check.
            continue;
        }
        let calls = |source| build(source).profile().expect(name).metrics()[0].calls();
        assert!(
            calls(graph.traversal().with(LIMIT, 1_000_000)) > 1,
            "{name}"
        );
        assert_eq!(calls(graph.traversal()), 1, "{name}");
    }
}

/// `sum`, `mean`, `min`, `max`: numeric promotion, ties, missing properties, bulks, strings.
#[test]
fn numeric_reducers_answer_the_same_paged_and_unpaged() {
    let graph = graph();
    let cases: Vec<(&str, Build)> = vec![
        ("sum ints", |g| g.v(None).values("age").sum()),
        ("sum floats", |g| g.v(None).values("score").sum()),
        ("sum int/float mix", |g| g.v(None).values("mix").sum()),
        ("sum missing property", |g| g.v(None).values("opt").sum()),
        ("sum after out()", |g| {
            g.v(None).out(None).values("mix").sum()
        }),
        ("mean ints", |g| g.v(None).values("age").mean()),
        ("mean floats", |g| g.v(None).values("score").mean()),
        ("mean mix", |g| g.v(None).values("mix").mean()),
        ("mean missing", |g| g.v(None).values("opt").mean()),
        ("min ints", |g| g.v(None).values("age").min()),
        ("min mix", |g| g.v(None).values("mix").min()),
        ("min strings", |g| g.v(None).values("name").min()),
        ("min missing", |g| g.v(None).values("opt").min()),
        ("max ints", |g| g.v(None).values("age").max()),
        ("max mix", |g| g.v(None).values("mix").max()),
        ("max strings", |g| g.v(None).values("name").max()),
        ("max missing", |g| g.v(None).values("opt").max()),
        ("max after out()", |g| {
            g.v(None).out(None).values("name").max()
        }),
        // An empty or all-null input answers nothing.
        ("sum nothing", |g| g.v(None).values("nope").sum()),
        ("mean nothing", |g| g.v(None).values("nope").mean()),
        ("min nothing", |g| g.v(None).values("nope").min()),
        ("max nothing", |g| g.v(None).values("nope").max()),
        ("sum filtered to nothing", |g| {
            g.v(None).has("age", 99).values("age").sum()
        }),
        // Overflow of the integer sum: the same error, on a row of a later page.
        ("sum overflow", |g| g.v(None).values("big").sum()),
        // A mix of kinds: the same error, at the same row.
        ("min mixed kinds", |g| {
            g.v(None).values("age").values("name").min()
        }),
        ("max of elements", |g| g.v(None).max()),
        ("sum of strings", |g| g.v(None).values("name").sum()),
        // Steps after the reducer see the same row; so does a path.
        ("sum then is", |g| {
            g.v(None).values("age").sum().is(P::Gt(1))
        }),
        ("sum then count", |g| g.v(None).values("age").sum().count()),
        ("empty sum then count", |g| {
            g.v(None).values("nope").sum().count()
        }),
        ("mean as/select", |g| {
            g.v(None).values("age").mean().as_("m").select("m")
        }),
        ("sum then path", |g| {
            g.v(None).as_("a").out(None).values("age").sum().path()
        }),
    ];
    let answering = ["sum ints", "mean mix", "min strings", "max strings"];
    for (name, build) in &cases {
        let result = build(graph.traversal()).to_list();
        if answering.contains(name) {
            assert!(!result.expect(name).is_empty(), "{name}");
        } else if name.contains("overflow") || name.contains("mixed") || name.contains("of ") {
            assert!(result.is_err(), "{name}: {result:?}");
        }
    }
    check(&graph, cases);
}

/// A `count()` right after a feeding barrier counts the barrier's rows, paged or not.
#[test]
fn a_count_after_a_feeding_barrier_is_the_same_paged_and_unpaged() {
    let graph = graph();
    check(
        &graph,
        vec![
            ("dedup().count()", |g| {
                g.v(None).out(None).values("age").dedup().count()
            }),
            ("order().count()", |g| {
                g.v(None).values("age").order().count()
            }),
            ("dedup().count().is()", |g| {
                g.v(None).values("age").dedup().count().is(P::Gt(1))
            }),
        ],
    );
}
