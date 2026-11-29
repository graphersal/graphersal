//! The paged start of a reading plan (issue #37): a count (or a GQL aggregation) over a filtered
//! or expanded scan runs page by page and holds one page at a time, never every scanned element
//! or every match, so it runs under a `traversal.max_materialized_bytes` far below the size of
//! the scan, its peak stays flat as the graph grows, its numbers equal the unpaged run, and the
//! profile shows the same steps with their pages as calls. This binary has no tracking
//! allocator: the figures are the engine's estimate (`QueryMemory`, `MemorySource::Estimated`).
#![cfg(feature = "gql")]

use graphersal::prelude::*;

const LIMIT: &str = "traversal.max_materialized_bytes";

/// `persons` `Person` vertices (`id` = i, `age` = i % 80) and `edges` `KNOWS` edges (`w` = j %
/// 100) from person `j % persons` to person `(j * 7919 + 13) % persons`, the issue's shape.
fn knows_graph(persons: usize, edges: usize) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<_> = (0..persons)
        .map(|i| {
            let props = PropertyMap::from([
                ("id", ElementProperty::from(i as i64)),
                ("age", ElementProperty::from((i % 80) as i64)),
            ]);
            graph
                .insert_vertex(None, vec!["Person".into()], props)
                .expect("vertex")
        })
        .collect();
    for j in 0..edges {
        let (from, to) = endpoints(j, persons);
        let props = PropertyMap::from([("w", ElementProperty::from((j % 100) as i64))]);
        graph
            .insert_edge(
                None,
                Some("KNOWS".into()),
                handles[from],
                handles[to],
                props,
            )
            .expect("edge");
    }
    graph
}

/// The person positions edge `j` joins in [`knows_graph`].
fn endpoints(j: usize, persons: usize) -> (usize, usize) {
    (j % persons, (j * 7919 + 13) % persons)
}

/// The `w > 90` edges of [`knows_graph`], counted by hand.
fn heavy_edges(edges: usize) -> i64 {
    (0..edges).filter(|j| j % 100 > 90).count() as i64
}

/// The edges of [`knows_graph`] whose source is older than their target, counted by hand.
fn older_to_younger(persons: usize, edges: usize) -> i64 {
    (0..edges)
        .filter(|&j| {
            let (from, to) = endpoints(j, persons);
            from % 80 > to % 80
        })
        .count() as i64
}

/// The number of a one-row, one-column GQL answer.
fn gql_number(rows: &[ElementProperty], key: &str) -> i64 {
    assert_eq!(rows.len(), 1, "{rows:?}");
    let value = match &rows[0] {
        ElementProperty::Map(map) => map.get_str(key).cloned(),
        ElementProperty::Object(map) => map.get(key).cloned(),
        other => panic!("not a row map: {other:?}"),
    };
    match value {
        Some(ElementProperty::Number(n)) => n.as_i64().expect("an integer"),
        other => panic!("column {key} is {other:?}"),
    }
}

/// The number of a Gremlin count.
fn number(value: Option<ElementProperty>) -> i64 {
    match value {
        Some(ElementProperty::Number(n)) => n.as_i64().expect("an integer"),
        other => panic!("not a count: {other:?}"),
    }
}

const FILTERED_GQL: &str = "MATCH ()-[r:KNOWS]->() WHERE r.w > 90 RETURN count(r) AS c";
const JOIN_GQL: &str =
    "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age > b.age RETURN count(*) AS c";
const TOP_GQL: &str =
    "MATCH (p:Person)-[:KNOWS]->() RETURN p.id, count(*) AS d ORDER BY d DESC LIMIT 10";

/// Issue #37's repro: 20 000 persons, 200 000 edges, a 1 MB limit. The filtered edge count, in
/// the Gremlin DSL and in GQL (also with an inline property map), held every scanned edge
/// (16 MB of traversers) and failed; it now runs a page at a time.
#[test]
fn the_filtered_edge_count_of_issue_37_runs_under_one_megabyte() {
    let graph = knows_graph(20_000, 200_000);
    let expected = heavy_edges(200_000);
    let gremlin = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .e(None)
        .has_label("KNOWS")
        .has_p("w", P::Gt(90))
        .count()
        .next()
        .expect("the Gremlin count runs under 1 MB");
    assert_eq!(number(gremlin), expected);
    let rows = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .gql(FILTERED_GQL)
        .to_list()
        .expect("the GQL count runs under 1 MB");
    assert_eq!(gql_number(&rows, "c"), expected);
    let rows = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .gql("MATCH ()-[r:KNOWS {w: 95}]->() RETURN count(*) AS c")
        .to_list()
        .expect("the inline map form runs under 1 MB");
    assert_eq!(gql_number(&rows, "c"), 2_000);
    // A folded equality on the source (`e().has(k, v)`, count not fused) pages too.
    let folded = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .e(None)
        .has("w", 95)
        .count()
        .next()
        .expect("the folded count runs under 1 MB");
    assert_eq!(number(folded), 2_000);
}

/// The GQL filtered count scans edges, not vertices and their fan-out: the plan is
/// `e(labels).has(..)`, the `MATCH ()-[r]->()` form of issue #20 extended to the edge's own
/// conditions.
#[test]
fn the_gql_filtered_edge_count_is_an_edge_scan() {
    let graph = knows_graph(300, 3_000);
    let profile = graph
        .traversal()
        .gql(FILTERED_GQL)
        .profile()
        .expect("profile");
    let names: Vec<&str> = profile.metrics().iter().map(|m| m.name()).collect();
    assert_eq!(
        names,
        [
            "e(labels: [\"KNOWS\"])",
            "has(\"w\", P.gt(90))",
            "count()",
            "gql:project(\"c\")"
        ],
        "{profile}"
    );
    // A condition on an endpoint keeps the walk.
    let walk = graph
        .traversal()
        .gql("MATCH (a)-[r:KNOWS]->() WHERE r.w > 90 AND a.age > 3 RETURN count(r) AS c")
        .profile()
        .expect("profile");
    assert!(walk.metrics()[0].name().starts_with("v("), "{walk}");
}

/// The peak of the filtered count does not grow with the graph: 2 000 vs 20 000 persons and
/// 20 000 vs 200 000 edges hold the same page. A page is a 256th of
/// `traversal.max_materialized_bytes` in traversers, at least 256 and at most 16 384: under 1 MB
/// a page of 256 edges, under the default 1 GiB one of 16 384.
#[test]
fn the_filtered_count_holds_the_same_peak_at_every_size() {
    let peak = |graph: &TraversalGraph, gql: bool, limit: i64| -> u64 {
        let g = graph.traversal().with(LIMIT, limit);
        let profile = if gql {
            g.gql(FILTERED_GQL).profile_with(ProfileType::Memory)
        } else {
            g.e(None)
                .has_label("KNOWS")
                .has_p("w", P::Gt(90))
                .count()
                .profile_with(ProfileType::Memory)
        };
        profile
            .expect("profile")
            .memory()
            .expect("query memory")
            .peak_bytes()
    };
    let small = knows_graph(2_000, 20_000);
    let large = knows_graph(20_000, 200_000);
    for gql in [false, true] {
        for (limit, page) in [(1_000_000, 256), (1 << 30, 16_384)] {
            let (small, large) = (peak(&small, gql, limit), peak(&large, gql, limit));
            // One page of edge traversers (80 bytes each), the same at both sizes.
            assert_eq!(small, large, "gql: {gql}, limit {limit}");
            assert!(
                large <= page * 80 * 3 / 2,
                "gql: {gql}, limit {limit}: {large}"
            );
        }
    }
}

/// The user's second form (decision 2026-11-29): a filter over a one-hop expansion followed by
/// a count holds a page of matches, not every match. 200 000 matches are 16 MB of traversers;
/// the count runs under 1 MB, and its peak does not grow with the number of persons.
#[test]
fn the_join_count_runs_page_by_page() {
    let graph = knows_graph(20_000, 200_000);
    let rows = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .gql(JOIN_GQL)
        .to_list()
        .expect("the join count runs under 1 MB");
    assert_eq!(gql_number(&rows, "c"), older_to_younger(20_000, 200_000));
    let peak = |graph: &TraversalGraph| {
        graph
            .traversal()
            .with(LIMIT, 1_000_000)
            .gql(JOIN_GQL)
            .profile_with(ProfileType::Memory)
            .expect("profile")
            .memory()
            .expect("query memory")
            .peak_bytes()
    };
    // The same degree (10), ten times the persons: the same page (256 persons under 1 MB).
    let small = peak(&knows_graph(2_000, 20_000));
    let large = peak(&graph);
    assert_eq!(small, large);
}

/// The group-by of the issue's third query is classified, not streamed: an aggregation holds
/// one entry per group. Since the start is paged it holds the groups (and a page of rows), never
/// every row: 100 000 rows (8 MB of traversers) into 2 000 groups run under 3 MB, and the peak
/// is the same for 2 000 groups of 50 rows as for 2 000 groups of 25. With 20 000 groups the
/// same limit is exceeded by the groups, and the help names grouping by many keys as the cause.
#[test]
fn a_grouping_holds_its_groups_not_its_rows() {
    let few = knows_graph(2_000, 100_000);
    let rows = few
        .traversal()
        .with(LIMIT, 3_000_000)
        .gql(TOP_GQL)
        .to_list()
        .expect("2 000 groups fit in 3 MB");
    assert_eq!(rows.len(), 10);
    for row in &rows {
        assert_eq!(gql_number(std::slice::from_ref(row), "d"), 50, "{row:?}");
    }
    let peak = |graph: &TraversalGraph| {
        graph
            .traversal()
            .with(LIMIT, 3_000_000)
            .gql(TOP_GQL)
            .profile_with(ProfileType::Memory)
            .expect("profile")
            .memory()
            .expect("query memory")
            .peak_bytes()
    };
    // Twice the rows into the same groups: only the pages grow (the fan-out of 256 persons,
    // 25 more rows each, in a buffer up to twice its length), never by the rows themselves.
    let (half, full) = (peak(&knows_graph(2_000, 50_000)), peak(&few));
    let page_growth = 2 * 256 * 25 * 80;
    assert!(full <= half + page_growth + 64 * 1024, "{half} -> {full}");
    assert!(full < 100_000 * 80 / 4, "{full}");
    let many = knows_graph(20_000, 100_000);
    let err = many
        .traversal()
        .with(LIMIT, 3_000_000)
        .gql(TOP_GQL)
        .to_list()
        .expect_err("20 000 groups do not fit in 3 MB");
    match err.root_cause() {
        TraverserError::ResourceLimitExceeded { limit, .. } => assert_eq!(limit, LIMIT),
        other => panic!("expected the limit, got {other}"),
    }
    let help = err.help().expect("help");
    assert!(
        help.starts_with(
            "The gql() query held more memory at once than 'traversal.max_materialized_bytes' \
             allows (3000000 bytes)"
        ),
        "{help}"
    );
    assert!(
        help.contains(
            "An aggregation holds one entry per group (its key, its first row and its \
             counters), never the matched rows themselves: grouping by a key with many \
             distinct values"
        ),
        "{help}"
    );
}

/// Every paged count equals the same count with the paging switched off (a `side_effect_t()`
/// before the `count()` ends the paged start), over a graph several pages large (pages of 256
/// under a 1 MB limit): plain and
/// labelled scans, folded conditions, expansions, path labels, a multi-label source (which
/// runs at once and is handed on in pieces) and ids.
#[test]
fn paged_counts_equal_the_unpaged_counts() {
    let graph = knows_graph(1_500, 9_000);
    type Build<'a> = fn(
        GraphTraversalSource<'a, &'a TraversalGraph>,
    ) -> GraphTraversalSource<'a, &'a TraversalGraph>;
    let cases: Vec<(&str, Build)> = vec![
        ("e().has_label().has_p()", |g| {
            g.e(None).has_label("KNOWS").has_p("w", P::Gt(90))
        }),
        ("e().has()", |g| g.e(None).has("w", 7)),
        ("v().out()", |g| g.v(None).out(None)),
        ("v().has_label().out().has_p()", |g| {
            g.v(None)
                .has_label("Person")
                .out(vec!["KNOWS"])
                .has_p("age", P::Lt(10))
        }),
        ("v().has().out()", |g| g.v(None).has("age", 5).out(None)),
        ("v().out_e().in_v().has_label()", |g| {
            g.v(None).out_e(None).in_v().has_label("Person")
        }),
        ("v().as().out().where(neq)", |g| {
            g.v(None).as_("a").out(None).where_p(P::Neq("a"))
        }),
        ("v().as().count()", |g| g.v(None).as_("a")),
        ("v().has_label(two labels).out()", |g| {
            g.v(None).has_label(vec!["Person", "Nobody"]).out(None)
        }),
        // Full paths recorded per page (and dropped after it).
        ("v().out_e().in_v().simple_path()", |g| {
            g.v(None).out_e(None).in_v().simple_path()
        }),
        ("v().as().out_e().in_v().where(neq)", |g| {
            g.v(None).as_("a").out_e(None).in_v().where_p(P::Neq("a"))
        }),
    ];
    for (name, build) in cases {
        let paged = build(graph.traversal().with(LIMIT, 1_000_000))
            .count()
            .next()
            .expect(name);
        // The unpaged run holds the whole scan: it gets the default limit.
        let unpaged = build(graph.traversal())
            .side_effect_t(__::identity())
            .count()
            .next()
            .expect(name);
        assert_eq!(paged, unpaged, "{name}");
    }
    // GQL: the paged forms against their walk (rows counted outside the query).
    for (query, walk) in [
        (
            FILTERED_GQL,
            "MATCH ()-[r:KNOWS]->() WHERE r.w > 90 RETURN r",
        ),
        (
            JOIN_GQL,
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age > b.age RETURN a",
        ),
    ] {
        let rows = graph
            .traversal()
            .with(LIMIT, 1_000_000)
            .gql(query)
            .to_list()
            .expect(query);
        let walked = graph.traversal().gql(walk).to_list().expect(walk);
        assert_eq!(gql_number(&rows, "c"), walked.len() as i64, "{query}");
    }
    let grouped = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .gql(TOP_GQL)
        .to_list()
        .expect("grouped");
    let unpaged = graph
        .traversal()
        .gql(
            "MATCH (p:Person)-[:KNOWS]->() WITH p, 1 AS one RETURN p.id, count(one) AS d \
             ORDER BY d DESC LIMIT 10",
        )
        .to_list()
        .expect("unpaged");
    assert_eq!(format!("{grouped:?}"), format!("{unpaged:?}"));
}

/// The profile of a paged start shows the steps as written: each step up to the terminal with
/// its pages as calls and the totals as counts, the `count()` once with the total as input.
#[test]
fn the_profile_of_a_paged_start_counts_pages_as_calls() {
    let graph = knows_graph(2_000, 20_000);
    let profile = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .e(None)
        .has_label("KNOWS")
        .has_p("w", P::Gt(90))
        .count()
        .profile()
        .expect("profile");
    let metrics = profile.metrics();
    let names: Vec<&str> = metrics.iter().map(|m| m.name()).collect();
    assert_eq!(
        names,
        ["e(labels: [\"KNOWS\"])", "has(\"w\", P.gt(90))", "count()"],
        "{profile}"
    );
    // 20 000 edges in pages of 256 (under 1 MB).
    let pages = 20_000u64.div_ceil(256);
    assert_eq!(metrics[0].calls(), pages, "{profile}");
    assert_eq!(metrics[0].counts().traverser_count(), 20_000, "{profile}");
    assert_eq!(metrics[1].calls(), pages, "{profile}");
    assert_eq!(metrics[1].count_in(), 20_000, "{profile}");
    assert_eq!(
        metrics[1].counts().traverser_count(),
        heavy_edges(20_000) as u64,
        "{profile}"
    );
    assert_eq!(metrics[2].calls(), 1, "{profile}");
    assert_eq!(
        metrics[2].count_in(),
        heavy_edges(20_000) as u64,
        "{profile}"
    );
    // Under the default limit a page holds 16 384 edges: two pages.
    let profile = graph
        .traversal()
        .e(None)
        .has_label("KNOWS")
        .has_p("w", P::Gt(90))
        .count()
        .profile()
        .expect("profile");
    assert_eq!(profile.metrics()[0].calls(), 2, "{profile}");
    // A scan that fits one page runs as before: one call each.
    let small = knows_graph(100, 200);
    let profile = small
        .traversal()
        .e(None)
        .has_label("KNOWS")
        .has_p("w", P::Gt(90))
        .count()
        .profile()
        .expect("profile");
    assert!(
        profile.metrics().iter().all(|m| m.calls() == 1),
        "{profile}"
    );
}

/// An error in a step of a paged start stops the run and names that step, as without paging.
#[test]
fn an_error_in_a_paged_start_names_its_step() {
    let graph = knows_graph(1_000, 5_000);
    let err = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .gql("MATCH (a:Person)-[:KNOWS]->(b) WHERE a.age > b.age + 'x' RETURN count(*) AS c")
        .to_list()
        .expect_err("a string added to a number");
    let report = err.to_string();
    assert!(report.contains("gql:filter"), "{report}");
}

/// `count()` right after `as()` counts (it handed on the labelled traversers before).
#[test]
fn a_count_after_a_label_counts() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let counted = lock
        .traversal()
        .v(None)
        .as_("a")
        .count()
        .to_list()
        .expect("count");
    assert_eq!(counted, vec![ElementProperty::from(6_i64)]);
    let counted = lock
        .traversal()
        .v(None)
        .out(None)
        .as_("a")
        .count()
        .next()
        .expect("count");
    assert_eq!(counted, Some(ElementProperty::from(6_i64)));
}

/// A `count()` after a count (fused into the source, after a hop, after `as()`, after `is()`)
/// counts the one count traverser: 1, not the count before it.
#[test]
fn a_count_after_a_count_is_one() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let one = Some(ElementProperty::from(1_i64));
    let g = || lock.traversal();
    assert_eq!(g().v(None).count().count().next().expect("count"), one);
    assert_eq!(
        g().v(None)
            .has_label("person")
            .count()
            .count()
            .next()
            .expect("count"),
        one
    );
    assert_eq!(g().e(None).count().count().next().expect("count"), one);
    assert_eq!(
        g().v(None).out(None).count().count().next().expect("count"),
        one
    );
    assert_eq!(
        g().v(None).count().count().count().next().expect("count"),
        one
    );
    assert_eq!(
        g().v(None).as_("a").count().count().next().expect("count"),
        one
    );
    assert_eq!(
        g().inject(vec![1_i64, 2, 3])
            .count()
            .count()
            .next()
            .expect("count"),
        one
    );
    // The fused step still reports the elements it counted.
    let profile = g().v(None).count().count().profile().expect("profile");
    assert_eq!(
        profile.metrics()[0].counts().traverser_count(),
        6,
        "{profile}"
    );
}

/// A scan bounded by the `limit()`/`range()` after it (issue #39) is not paged: it stops at its
/// bound by itself (the profile shows `[stops after n]` with one call), and a count after the
/// slice is right under a small limit.
#[test]
fn a_bounded_scan_stops_at_its_bound_and_is_not_paged() {
    let graph = knows_graph(2_000, 20_000);
    let profile = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .e(None)
        .has_label("KNOWS")
        .limit(10)
        .out_v()
        .count()
        .profile()
        .expect("profile");
    let source = &profile.metrics()[0];
    assert!(source.name().ends_with("[stops after 10]"), "{profile}");
    assert_eq!(source.calls(), 1, "{profile}");
    assert_eq!(source.counts().traverser_count(), 10, "{profile}");
    let counted = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .v(None)
        .has_label("Person")
        .range(5, 300)
        .out(vec!["KNOWS"])
        .count()
        .next()
        .expect("count");
    assert_eq!(number(counted), 295 * 10);
    // The same hop without the slice pages, and counts every edge.
    let counted = graph
        .traversal()
        .with(LIMIT, 1_000_000)
        .v(None)
        .has_label("Person")
        .out(vec!["KNOWS"])
        .count()
        .next()
        .expect("count");
    assert_eq!(number(counted), 20_000);
}
