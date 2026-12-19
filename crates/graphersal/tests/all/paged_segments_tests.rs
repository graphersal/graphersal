//! A barrier's output as the source of the next segment, and sources that are not a scan (S6 of
//! the paged pipeline). Plans with several barriers (GQL `WITH count(*) ... ORDER BY`,
//! `DISTINCT ... ORDER BY`, Gremlin `dedup().order()`), and plans that start with an `inject` or
//! a point lookup, run page by page in every segment over a graph several pages large (pages of
//! 256 under a 1 MB `traversal.max_materialized_bytes`). Every answer, and every error with its
//! step frame, equals the unpaged run: the oracle is the same query under the default limit (one
//! page holds 16 384 elements, so every stream here fits one page and runs at once). A profile
//! proves the paged runs really entered a step once per page, and the oracle once.
#![cfg(feature = "gql")]

use graphersal::prelude::*;

const LIMIT: &str = "traversal.max_materialized_bytes";
const PERSONS: usize = 3_000;

/// `PERSONS` `Person` vertices with ids `p{i}`: `age` = i % 7, `name` = `n{i % 50}` (absent for
/// every 11th person), `bucket` = i % 600; and two `KNOWS` edges from each person.
fn graph() -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<_> = (0..PERSONS)
        .map(|i| {
            let mut props = PropertyMap::from([
                ("id", ElementProperty::from(i as i64)),
                ("age", ElementProperty::from((i % 7) as i64)),
                ("bucket", ElementProperty::from((i % 600) as i64)),
            ]);
            if i % 11 != 0 {
                props.insert("name", ElementProperty::from(format!("n{}", i % 50)));
            }
            graph
                .insert_vertex(
                    Some(format!("p{i}").as_str().into()),
                    vec!["Person".into()],
                    props,
                )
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

/// The calls of every step of the profile.
fn calls(source: Source<'_>, name: &str) -> Vec<u64> {
    source
        .profile()
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .metrics()
        .iter()
        .map(|metric| metric.calls())
        .collect()
}

/// Runs `build` paged and unpaged: equal answers (`{:?}`, so errors with their frames too); with
/// `paged_step` the paged run entered that step more than once and the oracle once (a step
/// number of the profile); `None` checks only equality.
fn check<'a>(
    graph: &'a TraversalGraph,
    name: &str,
    paged_step: Option<usize>,
    build: impl Fn(Source<'a>) -> Source<'a>,
) {
    let paged = build(graph.traversal().with(LIMIT, 1_000_000)).to_list();
    let big = build(graph.traversal()).to_list();
    assert_eq!(format!("{paged:?}"), format!("{big:?}"), "{name}");
    let Some(step) = paged_step else {
        return;
    };
    if big.is_err() {
        return;
    }
    let paged_calls = calls(build(graph.traversal().with(LIMIT, 1_000_000)), name);
    let big_calls = calls(build(graph.traversal()), name);
    assert!(paged_calls[step] > 1, "{name}: {paged_calls:?}");
    assert!(big_calls.iter().all(|&c| c == 1), "{name}: {big_calls:?}");
}

/// `check` for a GQL query: `paged_step` is the profile row that must be paged.
fn check_gql(graph: &TraversalGraph, query: &str, paged_step: Option<usize>) {
    check(graph, query, paged_step, |g| g.gql(query));
}

/// Several barriers in a row: each barrier's output is paged into the next one.
#[test]
fn multi_barrier_gql_answers_the_same_paged_and_unpaged() {
    let graph = graph();
    let queries = [
        // aggregate, then ORDER BY (3 000 groups)
        "MATCH (p:Person) RETURN p.id AS id, count(*) AS c ORDER BY c DESC, id",
        // WITH count, a filter, a second aggregate, ORDER BY
        "MATCH (a:Person)-[:KNOWS]->(b:Person) WITH b.id AS id, count(*) AS c WHERE c >= 2 \
         RETURN c, count(*) AS n ORDER BY c",
        // aggregate over the groups of an aggregate
        "MATCH (p:Person) WITH p.bucket AS bucket, count(*) AS c \
         RETURN c, count(*) AS n, min(bucket) AS lo ORDER BY c",
        // DISTINCT, then ORDER BY (with and without a bound)
        "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN DISTINCT b.id AS y ORDER BY y DESC",
        "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN DISTINCT b.id AS y ORDER BY y LIMIT 10",
        "MATCH (p:Person) RETURN DISTINCT p.id AS id ORDER BY id DESC SKIP 5 LIMIT 20",
        // aggregate, DISTINCT, ORDER BY
        "MATCH (p:Person) WITH p.bucket AS bucket, count(*) AS c \
         RETURN DISTINCT c, bucket ORDER BY bucket DESC",
        // ORDER BY on a projection of an aggregate, with NULL keys (names missing)
        "MATCH (p:Person) RETURN p.name AS name, p.age AS age, count(*) AS c \
         ORDER BY name, age DESC",
    ];
    for query in queries {
        let answer = graph.traversal().gql(query).to_list();
        assert!(!answer.expect(query).is_empty(), "{query}");
        // The scan's source is entered once per page; the oracle enters every step once.
        check_gql(&graph, query, Some(0));
    }
    // The sort after a large aggregate or distinct is fed from its output in pages.
    for query in [queries[0], queries[3]] {
        let paged = calls(graph.traversal().with(LIMIT, 1_000_000).gql(query), query);
        assert!(paged.last().is_some_and(|&c| c > 1), "{query}: {paged:?}");
    }
}

/// The step of the profile that is the last paged barrier of the query is entered once per
/// page: a barrier fed from a barrier's output.
#[test]
fn a_barrier_fed_from_a_barrier_is_entered_per_page() {
    let graph = graph();
    let query = "MATCH (p:Person) RETURN p.id AS id, count(*) AS c ORDER BY c DESC, id";
    let paged = calls(graph.traversal().with(LIMIT, 1_000_000).gql(query), query);
    let big = calls(graph.traversal().gql(query), query);
    // v(), gql:aggregate, gql:order (the last may have a project step before it)
    assert!(paged.iter().all(|&c| c > 1), "{paged:?}");
    assert!(big.iter().all(|&c| c == 1), "{big:?}");
}

/// A start that is not a scan: `UNWIND` (the unit row `inject(0)` and `gql:for`), a lookup by
/// id, and the barriers after them.
#[test]
fn non_scan_starts_answer_the_same_paged_and_unpaged() {
    let graph = graph();
    let queries = [
        "UNWIND range(1, 3000) AS x RETURN x % 7 AS k, count(*) AS c ORDER BY k",
        "UNWIND range(1, 3000) AS x WITH x % 1000 AS k, count(*) AS c RETURN k, c ORDER BY c, k",
        "UNWIND range(1, 3000) AS x RETURN DISTINCT x % 800 AS k ORDER BY k DESC",
        "UNWIND range(1, 3000) AS x WITH x AS x WHERE x % 3 = 0 RETURN count(*) AS c",
        "UNWIND range(1, 3000) AS x RETURN x ORDER BY x DESC LIMIT 7",
        "UNWIND [1, 2, 3] AS x RETURN x, count(*) AS c ORDER BY x",
        // a lookup by id, a join, then barriers
        "MATCH (p:Person) WHERE element_id(p) = 'p17' RETURN p.id AS id, count(*) AS c ORDER BY id",
        "MATCH (p:Person) WHERE element_id(p) = 'p17' \
         MATCH (p)-[:KNOWS]->(q:Person)-[:KNOWS]->(r:Person) \
         RETURN DISTINCT r.id AS id ORDER BY id",
        "MATCH (p:Person) WHERE element_id(p) IN ['p1', 'p2', 'p3'] \
         MATCH (p)-[:KNOWS]->(q:Person)-[:KNOWS]->(r:Person)-[:KNOWS]->(s:Person) \
         RETURN s.age AS age, count(*) AS c ORDER BY c DESC, age",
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
    }
    // The barrier after the UNWIND's aggregate is fed in pages.
    let query = "UNWIND range(1, 3000) AS x WITH x % 1000 AS k, count(*) AS c \
                 RETURN k, c ORDER BY c, k";
    let paged = calls(graph.traversal().with(LIMIT, 1_000_000).gql(query), query);
    let big = calls(graph.traversal().gql(query), query);
    assert!(paged.iter().any(|&c| c > 1), "{paged:?}");
    assert!(big.iter().all(|&c| c == 1), "{big:?}");
}

/// A body that cannot take pages (`OPTIONAL MATCH`, `CALL`, a subquery) runs at once between
/// the paged segments; the answers are equal.
#[test]
fn unpaged_bodies_between_segments_answer_the_same() {
    let graph = graph();
    let queries = [
        "MATCH (p:Person) OPTIONAL MATCH (p)-[:KNOWS]->(q:Person) WHERE q.age > 5 \
         RETURN p.age AS age, count(q) AS c ORDER BY age",
        "MATCH (p:Person) WITH p.bucket AS bucket, count(*) AS c \
         OPTIONAL MATCH (q:Person) WHERE q.bucket = bucket AND q.age = 0 \
         RETURN bucket, c, count(q) AS n ORDER BY bucket LIMIT 50",
        "MATCH (p:Person) WITH p.bucket AS bucket, count(*) AS c \
         CALL { WITH bucket MATCH (q:Person) WHERE q.bucket = bucket RETURN count(q) AS m } \
         RETURN bucket, c, m ORDER BY bucket DESC LIMIT 20",
        "MATCH (p:Person) RETURN p.age AS age, collect(p.id) AS ids ORDER BY age",
        "MATCH (p:Person) WITH DISTINCT p.age AS age WHERE age < 2 \
         MATCH (q:Person) WHERE q.age = age \
         RETURN q.bucket AS b, count(*) AS c ORDER BY b LIMIT 30",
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
    }
}

/// Gremlin: two barriers, a flat map between them, and the unfolded output of a reducer.
#[test]
fn multi_barrier_gremlin_answers_the_same_paged_and_unpaged() {
    let graph = graph();
    check(&graph, "dedup().order()", Some(1), |g| {
        g.v(None)
            .out(None)
            .dedup()
            .order()
            .by("age")
            .by("id")
            .values("id")
    });
    check(&graph, "dedup().order() by id", Some(3), |g| {
        g.v(None).out(None).dedup().order().by("id").values("id")
    });
    check(&graph, "group().unfold().order()", None, |g| {
        g.v(None)
            .group()
            .by("id")
            .by("age")
            .unfold()
            .order()
            .by(Column::Keys)
            .by(Order::Desc)
    });
    check(&graph, "group_count().unfold().order()", None, |g| {
        g.v(None)
            .group_count()
            .by("id")
            .unfold()
            .order()
            .by(Column::Values)
            .by(Column::Keys)
            .by(Order::Desc)
    });
    check(&graph, "fold().unfold().sum()", None, |g| {
        g.v(None).values("id").fold().unfold().sum()
    });
    check(&graph, "fold().unfold().dedup().order()", None, |g| {
        g.v(None).values("age").fold().unfold().dedup().order()
    });
    check(&graph, "order().dedup().fold()", Some(2), |g| {
        g.v(None).out(None).values("age").order().dedup().fold()
    });
    check(
        &graph,
        "dedup().group_count().unfold().count()",
        Some(1),
        |g| {
            g.v(None)
                .out(None)
                .dedup()
                .group_count()
                .by("age")
                .unfold()
                .count()
        },
    );
    // A step that cannot take pages between two barriers.
    check(&graph, "order().limit().dedup().order()", Some(1), |g| {
        g.v(None)
            .out(None)
            .values("id")
            .dedup()
            .limit(2000)
            .order()
            .by(Order::Desc)
    });
    check(&graph, "dedup().sample()/coin free tail", Some(1), |g| {
        g.v(None).out(None).dedup().values("age").dedup().order()
    });
    // An error of a later segment: the same error, the same frame.
    check(&graph, "error after a barrier", None, |g| {
        g.v(None)
            .out(None)
            .values("id")
            .dedup()
            .math("_ / (_ - 2000)")
    });
}

/// Gremlin sources that are not a scan: an `inject` of a list and a lookup by ids, then
/// barriers.
#[test]
fn non_scan_gremlin_sources_answer_the_same_paged_and_unpaged() {
    let graph = graph();
    let values: Vec<i64> = (0..3000).map(|i| (i * 37) % 1000).collect();
    check(&graph, "inject().order()", Some(1), |g| {
        g.inject(values.clone()).order().by(Order::Desc)
    });
    check(&graph, "inject().dedup().order()", Some(1), |g| {
        g.inject(values.clone()).dedup().order()
    });
    check(&graph, "inject().sum()", Some(1), |g| {
        g.inject(values.clone()).sum()
    });
    check(&graph, "inject().group_count().unfold()", Some(1), |g| {
        g.inject(values.clone()).group_count().unfold()
    });
    check(&graph, "inject().is().dedup().count()", Some(1), |g| {
        g.inject(values.clone()).is(P::Gt(500)).dedup().count()
    });
    let ids: Vec<String> = (0..1500).map(|i| format!("p{i}")).collect();
    check(&graph, "v(ids).dedup().order()", Some(1), |g| {
        g.v(ids.clone())
            .has_p("age", P::Gt(1))
            .values("bucket")
            .dedup()
            .order()
    });
    check(&graph, "v(ids).values().group_count()", Some(1), |g| {
        g.v(ids.clone()).values("age").group_count()
    });
    // `v(ids).out()` gets a `lazy_barrier` (a merge point, no pages): the plan runs at once.
    check(&graph, "v(ids).out().dedup().order()", None, |g| {
        g.v(ids.clone())
            .out(None)
            .dedup()
            .order()
            .by("id")
            .values("id")
    });
}

/// An error of a segment after a barrier names the step, as the unpaged run does.
#[test]
fn an_error_after_a_barrier_names_its_step() {
    let graph = graph();
    let query = "MATCH (p:Person) WITH p.id AS id, count(*) AS c \
                 RETURN id, c, 10 / (id - 2000) AS r ORDER BY id";
    let paged = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .gql(query)
        .to_list();
    let big = graph.traversal().gql(query).to_list();
    assert!(big.is_err(), "{big:?}");
    assert_eq!(format!("{paged:?}"), format!("{big:?}"));
}

/// The rows a collected segment keeps are charged to the run: a limit that its output does not
/// fit fails at a page boundary with the unpaged error kind, never panics.
#[test]
fn a_collected_segment_respects_the_limit() {
    let graph = graph();
    let query =
        "MATCH (p:Person) WITH p.id AS id, count(*) AS c RETURN id, c, id * 2 AS d ORDER BY d";
    let tiny = graph.traversal().with(LIMIT, 100_000).gql(query).to_list();
    assert!(tiny.is_err(), "{tiny:?}");
    let ok = graph.traversal().gql(query).to_list();
    assert_eq!(ok.expect("answer").len(), PERSONS);
}
