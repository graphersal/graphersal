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
            if i % 3 != 0 {
                let vector = Vector::from_f32(vec![i as f32, 1.5, (i % 7) as f32]).expect("vector");
                props.insert("vec", ElementProperty::Vector(vector));
            }
            if i == 5 || i == 2000 {
                let dims = if i == 5 { 2 } else { 3 };
                let vector = Vector::from_f32(vec![1.0; dims]).expect("vector");
                props.insert("vec_bad", ElementProperty::Vector(vector));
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

/// `fold()` (list) and `fold(seed, operator)`: order, seeds, operators, errors, empty input.
#[test]
fn fold_answers_the_same_paged_and_unpaged() {
    let graph = graph();
    check(
        &graph,
        vec![
            ("fold ints", |g| g.v(None).values("age").fold()),
            ("fold strings", |g| g.v(None).values("name").fold()),
            ("fold vertices", |g| g.v(None).fold()),
            ("fold after out()", |g| {
                g.v(None).out(None).values("id").fold()
            }),
            ("fold missing property", |g| g.v(None).values("opt").fold()),
            ("fold nothing", |g| g.v(None).values("nope").fold()),
            ("fold then unfold", |g| {
                g.v(None).values("age").fold().unfold()
            }),
            ("fold_with sum", |g| {
                g.v(None).values("age").fold_with(0, Operator::Sum)
            }),
            ("fold_with sum float seed", |g| {
                g.v(None).values("mix").fold_with(0.5, Operator::Sum)
            }),
            ("fold_with max", |g| {
                g.v(None).values("mix").fold_with(0, Operator::Max)
            }),
            ("fold_with minus (order matters)", |g| {
                g.v(None).values("id").fold_with(0, Operator::Minus)
            }),
            ("fold_with nothing", |g| {
                g.v(None).values("nope").fold_with(7, Operator::Sum)
            }),
            ("fold_with sum overflow", |g| {
                g.v(None).values("big").fold_with(0, Operator::Sum)
            }),
            ("fold_with div by zero", |g| {
                g.v(None).values("age").fold_with(1_000, Operator::Div)
            }),
            ("fold_with addAll", |g| {
                g.v(None).values("age").fold_with(0, Operator::Sum).as_("x")
            }),
        ],
    );
}

/// `group()` and `group_count()`: every value kind (list, count, assign, barrier traversal), keys
/// in first-seen order, missing keys, empty input, errors.
#[test]
fn group_answers_the_same_paged_and_unpaged() {
    let graph = graph();
    check(
        &graph,
        vec![
            ("group by age", |g| g.v(None).group().by("age")),
            ("group by age, id", |g| g.v(None).group().by("age").by("id")),
            ("group by name, id (missing keys)", |g| {
                g.v(None).group().by("name").by("id")
            }),
            ("group by label, id", |g| {
                g.v(None).group().by(By::Label).by(By::Id)
            }),
            ("group by age, opt (absent values)", |g| {
                g.v(None).group().by("age").by("opt")
            }),
            ("group by age, count", |g| {
                g.v(None).group().by("age").by(By::Count)
            }),
            ("group by age, fold of ids", |g| {
                g.v(None).group().by("age").by(__::values("id").fold())
            }),
            ("group by age, sum of ids (barrier traversal)", |g| {
                g.v(None).group().by("age").by(__::values("id").sum())
            }),
            ("group by age, name (assign: last wins)", |g| {
                g.v(None).group().by("age").by(__::values("name"))
            }),
            (
                "group by age, opt (assign: unproductive keys left out)",
                |g| g.v(None).group().by("age").by(__::values("opt")),
            ),
            ("group by traversal key", |g| {
                g.v(None).group().by(__::out_e(None).count()).by("id")
            }),
            ("group over out()", |g| {
                g.v(None).out(None).group().by("age").by("id")
            }),
            ("group nothing", |g| {
                g.v(None).has("age", 99).group().by("age")
            }),
            ("group_count", |g| g.v(None).group_count()),
            ("group_count by age", |g| g.v(None).group_count().by("age")),
            ("group_count by name (missing keys)", |g| {
                g.v(None).group_count().by("name")
            }),
            ("group_count by opt", |g| g.v(None).group_count().by("opt")),
            ("group_count by label", |g| {
                g.v(None).out(None).group_count().by(By::Label)
            }),
            ("group_count over out()", |g| {
                g.v(None).out(None).group_count().by("id")
            }),
            ("group_count by traversal", |g| {
                g.v(None).group_count().by(__::out_e(None).count())
            }),
            ("group_count nothing", |g| {
                g.v(None).has("age", 99).group_count().by("age")
            }),
            ("group_count then unfold", |g| {
                g.v(None).group_count().by("age").unfold()
            }),
            ("group with a path", |g| {
                g.v(None).as_("a").out(None).group_count().by("age").path()
            }),
            // Errors: the step's own checks, whatever the input.
            ("group_count with a second by", |g| {
                g.v(None).group_count().by("age").by("id")
            }),
            ("group with an order as value", |g| {
                g.v(None).group().by("age").by(Order::Desc)
            }),
        ],
    );
}

/// The groups a feed holds are charged per page: a limit they do not fit fails at a page
/// boundary; under a roomy limit the same plans answer.
#[test]
fn held_groups_are_charged_per_page() {
    let graph = graph();
    let plans: Vec<Build> = vec![
        |g| g.v(None).group().by("id"),
        |g| g.v(None).group_count().by("id"),
        |g| g.v(None).values("id").fold(),
    ];
    for plan in plans {
        let failed = plan(graph.traversal().with(LIMIT, 100_000)).to_list();
        assert!(failed.is_err(), "{failed:?}");
        let fits = plan(graph.traversal().with(LIMIT, 4_000_000)).to_list();
        assert!(fits.is_ok(), "{fits:?}");
    }
}

/// A seeded reducer directly before `count()` is never run (the count reads 1): the plan does
/// not page, and the answer is the same under any limit.
#[test]
fn a_seeded_reducer_before_a_count_is_not_run() {
    let graph = graph();
    let plans: Vec<Build> = vec![
        |g| g.v(None).values("age").fold().count(),
        |g| g.v(None).group().by("age").count(),
        |g| g.v(None).group_count().by("age").count(),
    ];
    for plan in plans {
        let paged = plan(graph.traversal().with(LIMIT, 1_000_000)).to_list();
        assert_eq!(format!("{paged:?}"), "Ok([1])");
    }
}

/// `median()` (weighted, sorted once at the end) and `vector_mean()` (component-wise mean).
#[test]
fn median_and_vector_mean_answer_the_same_paged_and_unpaged() {
    let graph = graph();
    check(
        &graph,
        vec![
            ("median ints", |g| g.v(None).values("age").median()),
            ("median floats", |g| g.v(None).values("score").median()),
            ("median mix", |g| g.v(None).values("mix").median()),
            ("median missing", |g| g.v(None).values("opt").median()),
            ("median after out()", |g| {
                g.v(None).out(None).values("mix").median()
            }),
            ("median nothing", |g| g.v(None).values("nope").median()),
            ("median of strings", |g| g.v(None).values("name").median()),
            ("median then is", |g| {
                g.v(None).values("age").median().is(P::Gt(1))
            }),
            ("vector_mean", |g| g.v(None).values("vec").vector_mean()),
            ("vector_mean after out()", |g| {
                g.v(None).out(None).values("vec").vector_mean()
            }),
            ("vector_mean nothing", |g| {
                g.v(None).values("nope").vector_mean()
            }),
            ("vector_mean of numbers", |g| {
                g.v(None).values("age").vector_mean()
            }),
            ("vector_mean mixed dimensions", |g| {
                g.v(None).values("vec_bad").vector_mean()
            }),
        ],
    );
    let median = graph.traversal().v(None).values("mix").median().to_list();
    assert_eq!(median.expect("median").len(), 1);
    let mean = graph
        .traversal()
        .v(None)
        .values("vec")
        .vector_mean()
        .to_list();
    assert_eq!(mean.expect("vector_mean").len(), 1);
    let bad = graph
        .traversal()
        .v(None)
        .values("vec_bad")
        .vector_mean()
        .to_list();
    assert!(bad.is_err(), "{bad:?}");
}
