//! `limit()` / `range()` / `skip()` directly after a leading `v()` / `e()` bound its scan (issue
//! #39): the `source_filter_pushdown` rule gives the source the number of elements the slice can
//! keep, so the scan stops there instead of collecting every element first; the slice steps stay
//! and cut as before. Every form is compared with the unbounded plan (the same query with an
//! `identity()` before the slice, which keeps the filters folded and leaves the source without a
//! bound, as before the bound existed) on a graph with removed elements, multi-label vertices and
//! parallel edges; the plans and the traverser counts are checked through the profile. GQL
//! `MATCH (n:L) RETURN .. [OFFSET n] LIMIT k` lowers its slice before the projection, so it ends
//! in the same bounded scan.
#![cfg(feature = "script")]

use std::sync::Arc;

use graphersal::catalog::{Definition, PropertyIndexDefinition};
use graphersal::prelude::*;
use graphersal::profile::TraversalMetrics;
use graphersal::storage::ElementKind;

use crate::script_host::*;

/// 40 vertices labelled `A`, `B` or both, with names `n0`..`n39` and a few removed, so slot order
/// has holes; a chain of edges `T` / `U` between them, some removed too.
fn fixture() -> TraversalGraph {
    let graph = Arc::new(Graph::new(TraversalGraph::new()));
    let _ = eval_value(
        graph.clone(),
        r#"
        for i in 0..40 {
            let labels = if i % 3 == 0 { ["A"] } else if i % 3 == 1 { ["B"] } else { ["A", "B"] };
            g.add_v(labels).property("name", "n" + i).property("i", i).iterate();
        }
        let ids = g.v().id().to_list();
        for k in 0..ids.len() - 1 {
            let label = if k % 2 == 0 { "T" } else { "U" };
            g.v(ids[k]).add_e(label).to(ids[k + 1]).property("w", k).iterate();
        }
        // A parallel edge.
        g.v(ids[0]).add_e("T").to(ids[1]).property("w", 100).iterate();
        for k in [3, 10, 11, 25] { g.v(ids[k]).drop().iterate(); }
        g.e().has("w", 20).drop().iterate();
        "#,
    )
    .unwrap();
    match Arc::try_unwrap(graph) {
        Ok(graph) => graph.into_inner(),
        Err(_) => panic!("the fixture graph is still shared"),
    }
}

fn shared(graph: TraversalGraph) -> Arc<Graph> {
    Arc::new(Graph::new(graph))
}

/// The value of `script` as debug text, run with the default plan (`{cut}` removed) and with the
/// source left unbounded (`{cut}` = `.identity()`, placed right before the slice).
fn both(graph: &Arc<Graph>, script: &str) -> (String, String) {
    let run = |cut: &str| {
        let script = script.replace("{g}", "g").replace("{cut}", cut);
        match eval_value(graph.clone(), &script) {
            Ok(value) => format!("{value:?}"),
            Err(err) => panic!("{script}: {err}"),
        }
    };
    (run(""), run(".identity()"))
}

/// The profile of `script` (ending in `.profile()`; `{g}` = `g`, `{cut}` removed).
fn profile(graph: &Arc<Graph>, script: &str) -> TraversalMetrics {
    let script = script.replace("{g}", "g").replace("{cut}", "");
    eval_value(graph.clone(), &script)
        .unwrap_or_else(|err| panic!("{script}: {err}"))
        .try_cast::<TraversalMetrics>()
        .unwrap_or_else(|| panic!("{script}: not a profile"))
}

/// The top-level step names of the profile of `script` (without `.profile()`).
fn plan(graph: &Arc<Graph>, script: &str) -> Vec<String> {
    profile(graph, &format!("{script}.profile()"))
        .metrics()
        .iter()
        .map(|m| m.name().to_string())
        .collect()
}

/// The scans every slice cuts: `(script, the source's text)`.
const SCANS: [(&str, &str); 6] = [
    ("{g}.v()", "v()"),
    (r#"{g}.v().has_label("A")"#, r#"v(labels: ["A"])"#),
    (r#"{g}.V().hasLabel("A", "B")"#, r#"v(labels: ["A", "B"])"#),
    (r#"{g}.v().has("i", 7)"#, r#"v().has("i", 7)"#),
    ("{g}.e()", "e()"),
    (r#"{g}.e().has_label("T")"#, r#"e(labels: ["T"])"#),
];

/// The slices: `(script, the scan bound)`; `None` for a slice with an unbounded tail.
const SLICES: [(&str, Option<u64>); 17] = [
    (".limit(0)", Some(0)),
    (".limit(1)", Some(1)),
    (".limit(5)", Some(5)),
    (".limit(1000)", Some(1000)),
    (".range(0, 0)", Some(0)),
    (".range(0, 4)", Some(4)),
    (".range(3, 9)", Some(9)),
    (".range(7, -1)", None),
    (".range(1000, -1)", None),
    (".skip(0)", None),
    (".skip(4)", None),
    (".skip(1000)", None),
    (".skip(2).limit(3)", Some(5)),
    (".limit(6).skip(2)", Some(6)),
    (".limit(2).skip(6)", Some(6)),
    (".range(2, 12).limit(4)", Some(6)),
    (".skip(1).range(1, 3).skip(1)", Some(4)),
];

/// The step names of a slice script: `.skip(2).limit(3)` -> `["skip(2)", "limit(3)"]`.
fn slice_steps(slice: &str) -> Vec<String> {
    slice
        .trim_start_matches('.')
        .split(").")
        .map(|step| {
            if step.ends_with(')') {
                step.to_string()
            } else {
                format!("{step})")
            }
        })
        .collect()
}

/// The source's name with the bound.
fn bounded(text: &str, bound: Option<u64>) -> String {
    match bound {
        Some(n) => format!("{text} [stops after {n}]"),
        None => text.to_string(),
    }
}

#[test]
fn every_slice_of_every_scan_equals_the_unbounded_plan() {
    let graph = shared(fixture());
    for (scan, _) in SCANS {
        for (slice, _) in SLICES {
            for tail in [
                ".to_list()",
                ".id().to_list()",
                ".values(\"name\").fold().next()",
            ] {
                let (bounded, unbounded) = both(&graph, &format!("{scan}{{cut}}{slice}{tail}"));
                assert_eq!(bounded, unbounded, "{scan}{slice}{tail}");
            }
        }
    }
}

#[test]
fn the_profile_shows_the_bound_on_the_source_and_keeps_the_slice() {
    let graph = shared(fixture());
    for (scan, text) in SCANS {
        for (slice, bound) in SLICES {
            let names = plan(&graph, &format!("{scan}{slice}.id()"));
            let mut want = vec![bounded(text, bound)];
            want.extend(slice_steps(slice));
            want.push("id()".to_string());
            assert_eq!(names, want, "{scan}{slice}");
        }
    }
    let applied = profile(&graph, "{g}.v().limit(2).profile()")
        .optimizer_rules_applied()
        .to_vec();
    assert_eq!(applied, vec!["source_filter_pushdown".to_string()]);
    // Without the rule, or with a step between, the source has no bound.
    let names = plan(
        &graph,
        r#"g.with("optimizer.disabled", ["source_filter_pushdown"]).v().limit(2)"#,
    );
    assert_eq!(names, vec!["v()", "limit(2)"]);
    let names = plan(&graph, "{g}.v().identity().limit(2)");
    assert_eq!(names, vec!["v()", "identity()", "limit(2)"]);
}

#[test]
fn the_bounded_source_counts_only_the_traversers_it_produces() {
    let graph = shared(fixture());
    let metrics = profile(&graph, r#"{g}.v().has_label("A").range(2, 5).profile()"#);
    let source = &metrics.metrics()[0];
    assert_eq!(source.name(), r#"v(labels: ["A"]) [stops after 5]"#);
    assert_eq!(source.counts().traverser_count(), 5);
    assert_eq!(metrics.metrics()[1].counts().traverser_count(), 3);
    let metrics = profile(&graph, "{g}.e().limit(4).id().profile()");
    assert_eq!(metrics.metrics()[0].counts().traverser_count(), 4);
    assert_eq!(metrics.metrics()[2].counts().traverser_count(), 4);
    // Unbounded, the scan produces every element.
    let metrics = profile(&graph, "{g}.e().identity().limit(4).profile()");
    assert!(metrics.metrics()[0].counts().traverser_count() > 30);
}

#[test]
fn an_invalid_range_stays_a_step_and_still_fails() {
    let graph = shared(fixture());
    for (low, high) in [(5, 2), (-1, 3), (0, -2)] {
        let script = format!(r#"g.v().has_label("A").range({low}, {high}).to_list()"#);
        let err = eval_value(graph.clone(), &script).expect_err("an invalid range fails");
        assert!(err.to_string().contains("range"), "{script}: {err}");
    }
}

#[test]
fn the_steps_after_the_slice_run_on_the_slice() {
    let graph = shared(fixture());
    // A filter, count or group count after the slice runs on the slice.
    for script in [
        r#"{g}.v(){cut}.limit(5).has_label("A").to_list()"#,
        r#"{g}.v(){cut}.skip(2).has("name", "n7").to_list()"#,
        r#"{g}.v(){cut}.limit(9).has_id("1").to_list()"#,
        r#"{g}.v(){cut}.limit(5).count().next()"#,
        r#"{g}.e().has_label("T"){cut}.range(1, 6).count().next()"#,
        r#"{g}.v(){cut}.limit(7).group_count().by(T.label).next()"#,
        r#"{g}.v(){cut}.limit(7).has("i", gt(4)).values("i").to_list()"#,
    ] {
        let (bounded, unbounded) = both(&graph, script);
        assert_eq!(bounded, unbounded, "{script}");
    }
    assert_eq!(
        plan(&graph, r#"{g}.v().limit(5).has_label("A")"#),
        vec!["v() [stops after 5]", "limit(5)", r#"has_label("A")"#]
    );
    assert_eq!(
        plan(&graph, "{g}.v().limit(5).count()"),
        vec!["v() [stops after 5]", "limit(5)", "count()"]
    );
    let count = eval_value(graph.clone(), "g.v().limit(5).count().next()").unwrap();
    assert_eq!(count.as_int().unwrap(), 5);
    // The filters before the slice stay folded into the scan.
    assert_eq!(
        plan(&graph, r#"{g}.v().has_label("B").has("i", 4).limit(1)"#),
        vec![
            r#"v(labels: ["B"]).has("i", 4) [stops after 1]"#,
            "limit(1)"
        ]
    );
}

#[test]
fn id_lists_slice_in_their_own_order() {
    let graph = shared(fixture());
    // Ids repeat in a source's id list (TinkerPop), and a missing id yields nothing.
    let ids =
        r#"let all = g.v().id().to_list(); let ids = [all[5], all[1], all[5], "missing", all[0]];"#;
    for (slice, _) in SLICES {
        for scan in ["{g}.v(ids)", r#"{g}.v(ids).has_label("A")"#] {
            let (bounded, unbounded) =
                both(&graph, &format!("{ids} {scan}{{cut}}{slice}.to_list()"));
            assert_eq!(bounded, unbounded, "{scan}{slice}");
        }
    }
}

#[test]
fn a_mid_traversal_source_slices_the_product_like_the_steps() {
    let graph = shared(fixture());
    for script in [
        r#"{g}.v().has_label("A"){cut}.limit(3).flat_map(__.v().has_label("B"){cut}.range(1, 4)).to_list()"#,
        "{g}.inject(1, 2, 3).flat_map(__.e(){cut}.skip(30)).to_list()",
        "{g}.inject(1, 1, 1).barrier().flat_map(__.v(){cut}.limit(2)).to_list()",
        "{g}.inject(1, 1, 1).barrier().local(__.v(){cut}.limit(2)).to_list()",
        "{g}.inject(1, 2).union(__.v(){cut}.limit(2), __.e(){cut}.skip(29)).to_list()",
        r#"{g}.v(){cut}.limit(2).local(__.v().has_label("A"){cut}.skip(5).limit(2)).to_list()"#,
        r#"{g}.v(){cut}.limit(2).v().has_label("B").limit(3).to_list()"#,
        r#"{g}.v().limit(3).group().by(T.id).by(__.v().has_label("A"){cut}.limit(2)).next()"#,
        "{g}.inject(1, 2).choose(__.is(1), __.v(){cut}.limit(2), __.e(){cut}.skip(30)).to_list()",
    ] {
        let (bounded, unbounded) = both(&graph, script);
        assert_eq!(bounded, unbounded, "{script}");
        assert_ne!(bounded, "[]", "{script}");
    }
}

#[test]
fn a_property_index_serves_the_filters_before_the_slice_only() {
    let mut graph = fixture();
    graph
        .traversal_mut()
        .set_definition(Definition::property_index(
            "a_name",
            PropertyIndexDefinition::new(ElementKind::Vertex, "A", "name"),
        ))
        .unwrap();
    graph
        .traversal_mut()
        .set_definition(Definition::property_index(
            "any_i",
            PropertyIndexDefinition::label_less(ElementKind::Vertex, "i"),
        ))
        .unwrap();
    let graph = shared(graph);
    for script in [
        r#"{g}.v().has_label("A").has("name", "n6"){cut}.limit(1).to_list()"#,
        r#"{g}.v().has_label("A"){cut}.limit(4).has("name", "n6").to_list()"#,
        r#"{g}.v().has_label("A"){cut}.limit(4).has("name", "n2").to_list()"#,
        r#"{g}.v(){cut}.limit(3).has("i", gt(2)).to_list()"#,
        r#"{g}.v().has("i", 7){cut}.skip(1).to_list()"#,
        r#"{g}.v().has("i", 8){cut}.limit(3).to_list()"#,
    ] {
        let (bounded, unbounded) = both(&graph, script);
        assert_eq!(bounded, unbounded, "{script}");
    }
    // `n2` is the second vertex labelled `A`: inside the first four, found through the slice.
    let found = eval_value(
        graph.clone(),
        r#"g.v().has_label("A").limit(4).has("name", "n2").count().next()"#,
    )
    .unwrap();
    assert_eq!(found.as_int().unwrap(), 1);
    let names = plan(
        &graph,
        r#"{g}.v().has_label("A").limit(4).has("name", "n6")"#,
    );
    assert_eq!(
        names,
        vec![
            r#"v(labels: ["A"]) [stops after 4]"#,
            "limit(4)",
            r#"has("name", "n6")"#
        ]
    );
    // The index serves a condition folded before the slice.
    let names = plan(
        &graph,
        r#"{g}.v().has_label("A").has("name", "n6").limit(1)"#,
    );
    assert!(
        names[0].starts_with(r#"v(labels: ["A"]).has("name", "n6") [index: "#)
            && names[0].ends_with(" [stops after 1]"),
        "{names:?}"
    );
    assert_eq!(names[1], "limit(1)");
}

#[test]
fn both_dsl_spellings_bound_the_same() {
    let graph = shared(fixture());
    let snake = eval_value(
        graph.clone(),
        r#"g.v().has_label("A").skip(2).limit(3).values("name").to_list()"#,
    )
    .unwrap();
    let camel = eval_value(
        graph.clone(),
        r#"g.V().hasLabel("A").skip(2).limit(3).values("name").toList()"#,
    )
    .unwrap();
    let range = eval_value(
        graph.clone(),
        r#"g.V().hasLabel("A").range(2, 5).values("name").toList()"#,
    )
    .unwrap();
    assert_eq!(format!("{snake:?}"), format!("{camel:?}"));
    assert_eq!(format!("{snake:?}"), format!("{range:?}"));
    assert_eq!(
        plan(
            &graph,
            r#"{g}.V().hasLabel("A").skip(2).limit(3).values("name")"#
        ),
        vec![
            r#"v(labels: ["A"]) [stops after 5]"#,
            "skip(2)",
            "limit(3)",
            r#"values("name")"#
        ]
    );
}

#[cfg(feature = "gql")]
mod gql {
    use super::*;

    fn rows(graph: &TraversalGraph, query: &str) -> Vec<String> {
        graph
            .traversal()
            .gql(query)
            .to_list()
            .unwrap_or_else(|e| panic!("{query}: {e}"))
            .iter()
            .map(|row| format!("{row:?}"))
            .collect()
    }

    /// The top-level step names of the profile of `query`.
    fn steps(graph: &TraversalGraph, query: &str) -> Vec<String> {
        graph
            .traversal()
            .gql(query)
            .profile()
            .unwrap_or_else(|e| panic!("{query}: {e}"))
            .metrics()
            .iter()
            .map(|m| m.name().to_string())
            .collect()
    }

    /// `rows[skip..skip + limit]`: what `OFFSET skip LIMIT limit` keeps of the unsliced rows.
    fn sliced(rows: &[String], skip: usize, limit: Option<usize>) -> Vec<String> {
        rows.iter()
            .skip(skip)
            .take(limit.unwrap_or(usize::MAX))
            .cloned()
            .collect()
    }

    const PATTERNS: [(&str, &str); 5] = [
        ("MATCH (n:A)", "n.name AS name, n.i AS i"),
        ("MATCH (n)", "n.name AS name"),
        ("MATCH (n:A:B)", "n"),
        ("MATCH (n:B) WHERE n.i > 10", "n.i AS i"),
        ("MATCH ()-[r:T]->()", "r.w AS w"),
    ];

    #[test]
    fn limit_and_offset_equal_the_sliced_rows() {
        let graph = fixture();
        for (pattern, columns) in PATTERNS {
            let all = rows(&graph, &format!("{pattern} RETURN {columns}"));
            assert!(all.len() > 5, "{pattern}");
            for (skip, limit) in [
                (0, Some(0)),
                (0, Some(1)),
                (0, Some(4)),
                (2, Some(3)),
                (5, None),
                (0, Some(1000)),
                (1000, Some(2)),
            ] {
                let mut query = format!("{pattern} RETURN {columns}");
                if skip > 0 {
                    query.push_str(&format!(" SKIP {skip}"));
                }
                if let Some(limit) = limit {
                    query.push_str(&format!(" LIMIT {limit}"));
                }
                assert_eq!(rows(&graph, &query), sliced(&all, skip, limit), "{query}");
                let offset = query.replace(" SKIP ", " OFFSET ");
                assert_eq!(rows(&graph, &offset), sliced(&all, skip, limit), "{offset}");
            }
        }
    }

    #[test]
    fn a_node_scan_with_limit_ends_in_the_bounded_scan() {
        let graph = fixture();
        assert_eq!(
            steps(&graph, "MATCH (p:A) RETURN p.name AS name LIMIT 3"),
            vec![
                r#"v(labels: ["A"]) [stops after 3]"#.to_string(),
                "limit(3)".to_string(),
                r#"gql:project("name")"#.to_string()
            ]
        );
        let plan = steps(&graph, "MATCH (p:A) RETURN p.name AS name SKIP 2 LIMIT 3");
        assert_eq!(
            plan,
            vec![
                r#"v(labels: ["A"]) [stops after 5]"#,
                "skip(2)",
                "limit(3)",
                r#"gql:project("name")"#
            ]
        );
        let plan = steps(&graph, "MATCH (p) RETURN p.name OFFSET 4");
        assert_eq!(plan, vec!["v()", "skip(4)", r#"gql:project("p.name")"#]);
        // A property condition the GQL lowering writes as `has(key, P.eq(..))` stays a filter
        // step (not folded into the scan), so the slice follows it, still before the projection.
        let plan = steps(&graph, "MATCH (p:A {i: 6}) RETURN p.name LIMIT 1");
        assert_eq!(
            plan,
            vec![
                r#"v(labels: ["A"])"#,
                r#"has("i", P.eq(6))"#,
                "limit(1)",
                r#"gql:project("p.name")"#
            ]
        );
        let metrics = graph
            .traversal()
            .gql("MATCH (p:A) RETURN p.name AS name LIMIT 3")
            .profile()
            .unwrap();
        assert_eq!(metrics.metrics()[0].counts().traverser_count(), 3);
        assert_eq!(metrics.metrics()[2].counts().traverser_count(), 3);
    }

    #[test]
    fn order_by_distinct_and_aggregates_keep_their_slice_at_the_end() {
        let graph = fixture();
        // `ORDER BY` an alias of a property, with a `LIMIT`: the sort (bounded by the slice,
        // `top_k`) and the slice come before the projection (perf wave 3 E1).
        let plan = steps(
            &graph,
            "MATCH (p:A) RETURN p.name AS name ORDER BY name LIMIT 3",
        );
        assert_eq!(
            plan,
            vec![
                r#"v(labels: ["A"])"#,
                r#"gql:order("p.name") [top 3]"#,
                "limit(3)",
                r#"gql:project("name")"#
            ],
            "{plan:?}"
        );
        let plan = steps(&graph, "MATCH (p:A) RETURN DISTINCT p.i % 2 AS odd LIMIT 1");
        assert_eq!(
            plan.last().map(String::as_str),
            Some("limit(1)"),
            "{plan:?}"
        );
        let plan = steps(
            &graph,
            "MATCH (p:A) RETURN p.i % 2 AS odd, count(*) AS c LIMIT 1",
        );
        assert_eq!(
            plan.last().map(String::as_str),
            Some("limit(1)"),
            "{plan:?}"
        );
        let ordered = rows(
            &graph,
            "MATCH (p:A) RETURN p.i AS i ORDER BY i DESC LIMIT 2",
        );
        assert_eq!(ordered.len(), 2);
        assert!(ordered[0].contains("39"), "{ordered:?}");
    }

    #[test]
    fn a_row_beyond_the_slice_is_never_projected() {
        let graph = fixture();
        // `n0` (i = 0) is the first `A`, `n2` (i = 2) the second: only the second divides by zero.
        let first = rows(&graph, "MATCH (n:A) RETURN 100 / (n.i - 2) AS x LIMIT 1");
        assert_eq!(first, vec![r#"{"x": -50}"#.to_string()]);
        let err = graph
            .traversal()
            .gql("MATCH (n:A) RETURN 100 / (n.i - 2) AS x LIMIT 2")
            .to_list()
            .expect_err("the second row divides by zero");
        assert!(err.to_string().contains(r#"gql:project("x")"#), "{err}");
    }

    #[test]
    fn a_with_slice_then_a_match_equals_the_filtered_rows() {
        let graph = fixture();
        let limited = rows(
            &graph,
            "MATCH (a:A) WITH a LIMIT 6 MATCH (a)-[:T]->(b) RETURN a.i, b.i",
        );
        let all_is: Vec<i64> = (0..40).filter(|i| i % 3 != 1).collect();
        let kept: Vec<i64> = all_is
            .into_iter()
            .filter(|i| ![3, 10, 11, 25].contains(i))
            .take(6)
            .collect();
        let list = kept
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let expected = rows(
            &graph,
            &format!("MATCH (a:A)-[:T]->(b) WHERE a.i IN [{list}] RETURN a.i, b.i"),
        );
        assert_eq!(limited, expected);
    }
}
