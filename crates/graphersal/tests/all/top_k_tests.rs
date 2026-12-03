//! `order()` followed by `limit(k)` / `range(low, high)` / `skip(n).limit(k)` (and GQL
//! `ORDER BY .. [SKIP | OFFSET n] LIMIT k`) runs as a bounded top-k (the `top_k` optimizer rule,
//! perf wave 3 E1): the sorting step keeps only the rows the slice takes, renders `[top k]` in
//! the profile, and the slice steps stay. Every form is compared with the full sort (the same
//! query under `optimizer.disabled: ["top_k"]`): same rows, same order, ties in input order,
//! missing keys and `NULL` as before, bulk counted in units, `k` of zero or beyond the input; and
//! a bounded sort takes its input page by page, so it runs under a memory limit the full sort
//! exceeds.
#![cfg(all(feature = "script", feature = "gql"))]

use std::sync::Arc;

use graphersal::prelude::*;
use graphersal::profile::TraversalMetrics;

use crate::script_host::*;

fn shared(graph: TraversalGraph) -> Arc<Graph> {
    Arc::new(Graph::new(graph))
}

fn run(graph: &Arc<Graph>, script: &str) -> String {
    match eval_value(graph.clone(), script) {
        Ok(value) => format!("{value:?}"),
        Err(err) => panic!("{script}: {err}"),
    }
}

/// `script` (`{g}` = the source) with the default plan and with the full sort.
fn both(graph: &Arc<Graph>, script: &str) -> (String, String) {
    (
        run(graph, &script.replace("{g}", "g")),
        run(
            graph,
            &script.replace("{g}", r#"g.with("optimizer.disabled", ["top_k"])"#),
        ),
    )
}

fn profile(graph: &Arc<Graph>, script: &str) -> TraversalMetrics {
    eval_value(graph.clone(), script)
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

fn rules(graph: &Arc<Graph>, script: &str) -> Vec<String> {
    profile(graph, &format!("{script}.profile()"))
        .optimizer_rules_applied()
        .to_vec()
}

/// `n` vertices `P` from a fixed LCG: `age` 0..12 (many ties), missing on every 7th, `null` on
/// every 11th, a string on every 13th and a float on every 17th; `name` `n<i>`; `grp` i % 4; and
/// edges `E` to three LCG targets (some repeated, so `both()` reaches vertices several times).
fn fixture(n: usize) -> Arc<Graph> {
    let graph = shared(TraversalGraph::new());
    let script = format!(
        r#"
        let s = 11;
        for i in 0..{n} {{
            s = (s * 1103515245 + 12345) % 2147483648;
            let t = g.add_v("P").property("name", "n" + i).property("grp", i % 4);
            if i % 7 == 0 {{
            }} else if i % 11 == 0 {{
                t = t.property("age", ());
            }} else if i % 13 == 0 {{
                t = t.property("age", "s" + (s % 5));
            }} else if i % 17 == 0 {{
                t = t.property("age", (s % 12).to_float() + 0.5);
            }} else {{
                t = t.property("age", s % 12);
            }}
            t.iterate();
        }}
        let ids = g.v().id().to_list();
        for i in 0..{n} {{
            for k in 0..3 {{
                s = (s * 1103515245 + 12345) % 2147483648;
                g.v(ids[i]).add_e("E").to(ids[s % {n}]).iterate();
            }}
        }}
        "#
    );
    let _ = eval_value(graph.clone(), &script).expect("fixture");
    graph
}

/// The Gremlin forms; `{s}` is the slice.
const GREMLIN: [&str; 12] = [
    r#"{g}.v().has_label("P").order().by("age"){s}.values("name").fold().next()"#,
    r#"{g}.v().order().by("age", Order.desc){s}.values("name").fold().next()"#,
    r#"{g}.v().order().by("age", Order.desc).by("name"){s}.values("name").fold().next()"#,
    r#"{g}.v().order().by("grp").by("name", Order.desc){s}.values("name").fold().next()"#,
    r#"{g}.v().values("age").order(){s}.fold().next()"#,
    r#"{g}.v().values("age").order().by(Order.desc){s}.fold().next()"#,
    r#"{g}.v().order().by(__.out().count(), Order.desc){s}.values("name").fold().next()"#,
    r#"{g}.v().order().by(__.out().values("age")){s}.values("name").fold().next()"#,
    r#"{g}.v().both().barrier().order().by("grp"){s}.values("name").fold().next()"#,
    r#"{g}.v().both().order().by("name"){s}.values("name").fold().next()"#,
    r#"{g}.v().value_map("name", "grp").order().by(__.select("grp")){s}.fold().next()"#,
    r#"{g}.v().order().by(By::Label).by("grp", Order.desc){s}.id().fold().next()"#,
];

/// The GQL forms; `{s}` is the `SKIP` / `OFFSET` / `LIMIT` tail.
const GQL: [&str; 6] = [
    "MATCH (p:P) RETURN p.name AS n, p.age AS a ORDER BY a {s}",
    "MATCH (p:P) RETURN p.name AS n, p.age AS a ORDER BY p.age DESC {s}",
    "MATCH (p:P) RETURN p.name AS n ORDER BY p.grp, p.age DESC, p.name {s}",
    "MATCH (p:P) RETURN p.grp AS gr, count(*) AS c ORDER BY c DESC {s}",
    "MATCH (p:P)-[:E]->(q) RETURN p.name AS n, count(*) AS d ORDER BY d DESC {s}",
    "MATCH (p:P) RETURN DISTINCT p.age AS a ORDER BY a DESC {s}",
];

const GREMLIN_SLICES: [&str; 12] = [
    ".limit(0)",
    ".limit(1)",
    ".limit(3)",
    ".limit(10)",
    ".limit(100000)",
    ".range(0, 0)",
    ".range(2, 7)",
    ".range(5, 100000)",
    ".range(4, -1)",
    ".skip(3).limit(4)",
    ".limit(9).skip(2)",
    ".range(1, 8).limit(3)",
];

const GQL_SLICES: [&str; 7] = [
    "LIMIT 0",
    "LIMIT 1",
    "LIMIT 7",
    "LIMIT 100000",
    "SKIP 3 LIMIT 5",
    "OFFSET 4 LIMIT 2",
    "SKIP 2",
];

/// Every Gremlin and GQL form with every slice equals the full sort, on the fixture with ties,
/// missing keys, `NULL`, mixed kinds and repeated traversers.
#[test]
fn every_form_equals_the_full_sort() {
    let graph = fixture(120);
    for form in GREMLIN {
        for slice in GREMLIN_SLICES {
            let script = form.replace("{s}", slice);
            let (top, full) = both(&graph, &script);
            assert_eq!(top, full, "{script}");
        }
    }
    for form in GQL {
        for slice in GQL_SLICES {
            let query = form.replace("{s}", slice);
            let script = format!(r#"{{g}}.gql("{query}").to_list()"#);
            let (top, full) = both(&graph, &script);
            assert_eq!(top, full, "{query}");
        }
    }
}

/// The same differential on a graph larger than a page under a 1 MB limit, so the bounded sort
/// is fed page by page (the paged start) and the full sort gets the whole stream at once.
#[test]
fn the_paged_bounded_sort_equals_the_full_sort() {
    let graph = fixture(2_000);
    let limited = |script: &str| {
        script.replace(
            "{g}",
            r#"{g}.with("traversal.max_materialized_bytes", 1000000)"#,
        )
    };
    for form in [GREMLIN[0], GREMLIN[1], GREMLIN[2], GREMLIN[4], GREMLIN[6]] {
        for slice in [
            ".limit(1)",
            ".limit(25)",
            ".range(300, 340)",
            ".limit(5000)",
        ] {
            let script = limited(&form.replace("{s}", slice));
            let (top, full) = both(&graph, &script);
            assert_eq!(top, full, "{script}");
        }
    }
    for form in [GQL[0], GQL[1], GQL[2]] {
        for slice in ["LIMIT 3", "SKIP 500 LIMIT 20", "LIMIT 5000"] {
            let query = form.replace("{s}", slice);
            let script = limited(&format!(r#"{{g}}.gql("{query}").to_list()"#));
            let (top, full) = both(&graph, &script);
            assert_eq!(top, full, "{query}");
        }
    }
    // The bounded sort was fed in pages: its step was called once per page.
    let metrics = profile(
        &graph,
        &limited(r#"{g}.v().has_label("P").order().by("age").limit(5).profile()"#)
            .replace("{g}", "g"),
    );
    let order = &metrics.metrics()[1];
    assert_eq!(order.name(), r#"order().by("age") [top 5]"#, "{metrics}");
    assert!(order.calls() > 1, "{metrics}");
}

/// Random data: many seeds, random keys with ties, a random `k` and a random skip.
#[test]
fn random_streams_equal_the_full_sort() {
    let graph = shared(TraversalGraph::new());
    let _ = eval_value(graph.clone(), "1").expect("engine");
    for seed in 1..=25_i64 {
        let n = 20 + (seed * 37) % 180;
        let k = (seed * 13) % 40;
        let skip = (seed * 7) % 9;
        let script = format!(
            r#"
            let s = {seed};
            let xs = [];
            for i in 0..{n} {{
                s = (s * 1103515245 + 12345) % 2147483648;
                xs.push(#{{a: s % 9, b: (s / 9) % 4, i: i}});
            }}
            [
                {{g}}.inject(xs).unfold().order().by(__.select("a")).limit({k}).fold().next(),
                {{g}}.inject(xs).unfold().order().by(__.select("a"), Order.desc)
                    .by(__.select("b")).range({skip}, {skip} + {k}).fold().next(),
                {{g}}.inject(xs).unfold().order().by(__.select("b"), Order.desc)
                    .skip({skip}).limit({k}).fold().next(),
            ]
            "#
        );
        let (top, full) = both(&graph, &script);
        assert_eq!(top, full, "seed {seed}");
    }
}

#[test]
fn the_profile_shows_the_bound_and_keeps_the_slice() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    let cases: [(&str, &[&str]); 6] = [
        (
            r#"g.v().has_label("person").order().by("age", Order.desc).limit(2).values("name")"#,
            &[
                r#"v(labels: ["person"])"#,
                r#"order().by("age", Order.desc) [top 2]"#,
                "limit(2)",
                r#"values("name")"#,
            ],
        ),
        (
            r#"g.v().order().by("name").range(1, 3)"#,
            &["v()", r#"order().by("name") [top 3]"#, "range(1, 3)"],
        ),
        (
            r#"g.v().values("age").order().skip(1).limit(2)"#,
            &[
                "v()",
                r#"values("age")"#,
                "order() [top 3]",
                "skip(1)",
                "limit(2)",
            ],
        ),
        (
            r#"g.gql("MATCH (p:person) RETURN p.name ORDER BY p.age DESC LIMIT 2")"#,
            &[
                r#"v(labels: ["person"])"#,
                r#"gql:order("p.age DESC") [top 2]"#,
                "limit(2)",
                r#"gql:project("p.name")"#,
            ],
        ),
        (
            r#"g.gql("MATCH (p:person) RETURN p.name ORDER BY p.age SKIP 1 LIMIT 2")"#,
            &[
                r#"v(labels: ["person"])"#,
                r#"gql:order("p.age") [top 3]"#,
                "skip(1)",
                "limit(2)",
                r#"gql:project("p.name")"#,
            ],
        ),
        (
            r#"g.gql("MATCH (p:person) RETURN p.name ORDER BY p.age OFFSET 2 LIMIT 1")"#,
            &[
                r#"v(labels: ["person"])"#,
                r#"gql:order("p.age") [top 3]"#,
                "skip(2)",
                "limit(1)",
                r#"gql:project("p.name")"#,
            ],
        ),
    ];
    for (script, want) in cases {
        assert_eq!(plan(&graph, script), want, "{script}");
        assert!(
            rules(&graph, script).iter().any(|rule| rule == "top_k"),
            "{script}"
        );
    }
    // The bounded step's counts: four persons in, two out, then the slice.
    let metrics = profile(
        &graph,
        r#"g.v().has_label("person").order().by("age").limit(2).profile()"#,
    );
    let order = &metrics.metrics()[1];
    assert_eq!(
        (order.count_in(), order.counts().traverser_count()),
        (4, 2),
        "{metrics}"
    );
}

/// No bound: an unbounded tail, an invalid range (it still fails), a step between the sort and
/// the slice, `Order.shuffle`, a display limit, the rule switched off, and a sort inside a child
/// traversal (decision 2026-12-03: top level only).
#[test]
fn what_is_not_bounded() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    let unbounded = [
        r#"g.v().order().by("name").skip(2)"#,
        r#"g.v().order().by("name").range(2, -1)"#,
        r#"g.v().order().by("name").identity().limit(2)"#,
        r#"g.v().order().by("name", Order.shuffle).limit(2)"#,
        r#"g.v().order().by("name").by(Order.shuffle).by("age").limit(2)"#,
        r#"g.with("optimizer.disabled", ["top_k"]).v().order().by("name").limit(2)"#,
        r#"g.v().local(__.out().order().by("name").limit(1))"#,
        r#"g.v().map(__.out().order().by("name").limit(1).fold())"#,
        r#"g.gql("MATCH (p:person) CALL (p) { MATCH (p)-->(f) RETURN f ORDER BY f.name LIMIT 1 } RETURN f.name")"#,
    ];
    for script in unbounded {
        let names = plan(&graph, script);
        assert!(
            names.iter().all(|name| !name.contains("[top")),
            "{script}: {names:?}"
        );
        assert!(
            !rules(&graph, script).iter().any(|rule| rule == "top_k"),
            "{script}"
        );
    }
    // An invalid range is not a bound: it fails as before.
    let invalid = eval_value(
        graph.clone(),
        r#"g.v().order().by("name").range(3, 1).to_list()"#,
    );
    assert!(invalid.is_err());
    // The child's answers equal the full sort's.
    let (top, full) = both(
        &graph,
        r#"{g}.v().local(__.out().order().by("name").limit(1)).values("name").fold().next()"#,
    );
    assert_eq!(top, full);
}

/// Equal keys keep their input order: the first rows of the stable sort, not any rows with the
/// smallest keys.
#[test]
fn ties_keep_the_input_order() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    // Every person has the label "person": the input order (1, 2, 4, 6) is kept.
    let ids = run(
        &graph,
        r#"g.v().has_label("person").order().by(By::Label).limit(2).id().fold().next()"#,
    );
    assert_eq!(ids, run(&graph, r#"["1", "2"]"#));
    let ids = run(
        &graph,
        r#"g.v().order().by(By::Label, Order.desc).range(1, 4).id().fold().next()"#,
    );
    // software (3, 5) first in input order, then persons (1, 2) in input order.
    assert_eq!(ids, run(&graph, r#"["5", "1", "2"]"#));
    // GQL: the persons tie on their label; the stream order of the scan wins.
    let rows = run(
        &graph,
        r#"g.gql("MATCH (p) RETURN p.name AS n ORDER BY labels(p)[0] DESC LIMIT 3").to_list()"#,
    );
    assert_eq!(
        rows,
        run(
            &graph,
            r##"[#{"n": "lop"}, #{"n": "ripple"}, #{"n": "marko"}]"##
        )
    );
}

/// Gremlin drops a traverser without the key (TinkerPop 3.6+); GQL keeps it as `NULL`, last
/// ascending and first descending, as the full sort does.
#[test]
fn missing_keys_and_nulls_as_the_full_sort() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    // The software vertices have no age: dropped.
    let names = run(
        &graph,
        r#"g.v().order().by("age", Order.desc).limit(10).values("name").fold().next()"#,
    );
    assert_eq!(names, run(&graph, r#"["peter", "josh", "marko", "vadas"]"#));
    let rows = run(
        &graph,
        r#"g.gql("MATCH (p) RETURN p.name AS n ORDER BY p.age LIMIT 5").to_list()"#,
    );
    assert_eq!(
        rows,
        run(
            &graph,
            r##"[#{"n": "vadas"}, #{"n": "marko"}, #{"n": "josh"}, #{"n": "peter"}, #{"n": "lop"}]"##
        )
    );
    let rows = run(
        &graph,
        r#"g.gql("MATCH (p) RETURN p.name AS n ORDER BY p.age DESC LIMIT 3").to_list()"#,
    );
    assert_eq!(
        rows,
        run(
            &graph,
            r##"[#{"n": "lop"}, #{"n": "ripple"}, #{"n": "peter"}]"##
        )
    );
}

/// A merged traverser counts as its bulk: the limit cuts inside it, and the bounded sort keeps
/// what the slice needs.
#[test]
fn bulk_counts_as_rows() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    // josh is reached three times by `both()` (from marko, ripple and lop): merged by the
    // barrier into one traverser of bulk 3, then cut to two by the limit.
    let script =
        r#"{g}.v().both().barrier().order().by("name").limit(2).values("name").fold().next()"#;
    let (top, full) = both(&graph, script);
    assert_eq!(top, full);
    assert_eq!(top, run(&graph, r#"["josh", "josh"]"#));
    let script =
        r#"{g}.v().both().barrier().order().by("name").range(2, 5).values("name").fold().next()"#;
    let (top, full) = both(&graph, script);
    assert_eq!(top, full);
    assert_eq!(top, run(&graph, r#"["josh", "lop", "lop"]"#));
    // The barrier merged: fewer traversers reach the sort than there are rows, and the sort
    // hands on one traverser (josh, bulk 3) for the limit of two.
    let metrics = profile(
        &graph,
        r#"g.v().both().barrier().order().by("name").limit(2).profile()"#,
    );
    let order = &metrics.metrics()[3];
    assert!(order.name().ends_with("[top 2]"), "{metrics}");
    assert!(order.count_in() < 12, "{metrics}");
    assert_eq!(order.counts().traverser_count(), 1, "{metrics}");
    assert_eq!(order.counts().element_count(), 3, "{metrics}");
}

/// `k` beyond the input keeps every row; `k` = 0 keeps none (a key error still fails).
#[test]
fn k_beyond_the_input_and_k_zero() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    let all = run(
        &graph,
        r#"g.v().order().by("name").limit(1000).values("name").fold().next()"#,
    );
    assert_eq!(
        all,
        run(
            &graph,
            r#"["josh", "lop", "marko", "peter", "ripple", "vadas"]"#
        )
    );
    let none = run(
        &graph,
        r#"g.v().order().by("name").limit(0).values("name").fold().next()"#,
    );
    assert_eq!(none, run(&graph, "[]"));
    let none = run(
        &graph,
        r#"g.gql("MATCH (p) RETURN p.name ORDER BY p.name LIMIT 0").to_list()"#,
    );
    assert_eq!(none, run(&graph, "[]"));
    // Every row's key is still evaluated: an error in one fails the query, as in the full sort.
    for script in [
        r#"{g}.gql("MATCH (p) RETURN p.name ORDER BY p.name + 1 LIMIT 0").to_list()"#,
        r#"{g}.gql("MATCH (p) RETURN p.name ORDER BY p.name + 1 LIMIT 1").to_list()"#,
    ] {
        for g in ["g", r#"g.with("optimizer.disabled", ["top_k"])"#] {
            let script = script.replace("{g}", g);
            assert!(eval_value(graph.clone(), &script).is_err(), "{script}");
        }
    }
}

/// Several `by()` keys: the first decides, the next ones break its ties.
#[test]
fn several_keys() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    let names = run(
        &graph,
        r#"g.v().order().by(By::Label).by("name", Order.desc).limit(3).values("name").fold().next()"#,
    );
    assert_eq!(names, run(&graph, r#"["vadas", "peter", "marko"]"#));
    let names = run(
        &graph,
        r#"g.v().order().by(__.out_e().count(), Order.desc).by("name").range(1, 4).values("name").fold().next()"#,
    );
    // marko 3, josh 2, peter 1, then lop/ripple/vadas 0 by name.
    assert_eq!(names, run(&graph, r#"["josh", "peter", "lop"]"#));
}

/// Fed page by page, the bounded sort holds the rows it keeps and one page, never the whole
/// scan: it runs under a 1 MB limit that the full sort of 20 000 vertices (1.6 MB of
/// traversers alone) exceeds.
#[test]
fn the_bounded_sort_runs_under_a_limit_the_full_sort_exceeds() {
    let graph = shared(TraversalGraph::new());
    let _ = eval_value(
        graph.clone(),
        r#"for i in 0..20000 { g.add_v("P").property("age", (i * 7919) % 1000).property("name", "n" + i).iterate(); }"#,
    )
    .expect("fixture");
    let script = r#"{g}.with("traversal.max_materialized_bytes", 1000000).v().has_label("P").order().by("age", Order.desc).by("name").limit(3).values("name").fold().next()"#;
    let top = run(&graph, &script.replace("{g}", "g"));
    // age 999 for i * 7919 % 1000 == 999: i % 1000 == 321 (7919 * 321 = 2 541 999); the names
    // ascending as text: n10321, n11321, n12321 before n1321.
    assert_eq!(top, run(&graph, r#"["n10321", "n11321", "n12321"]"#));
    let full = eval_value(
        graph.clone(),
        &script.replace("{g}", r#"g.with("optimizer.disabled", ["top_k"])"#),
    );
    assert!(full.is_err(), "the full sort fits the limit: {full:?}");
    let gql = r#"{g}.with("traversal.max_materialized_bytes", 1000000).gql("MATCH (p:P) RETURN p.name AS n ORDER BY p.age DESC, p.name LIMIT 3").to_list()"#;
    let rows = run(&graph, &gql.replace("{g}", "g"));
    assert_eq!(
        rows,
        run(
            &graph,
            r##"[#{"n": "n10321"}, #{"n": "n11321"}, #{"n": "n12321"}]"##
        )
    );
}

/// The GQL plan of `query` on the modern graph, top-level step names.
fn gql_plan(graph: &Arc<Graph>, query: &str) -> Vec<String> {
    plan(graph, &format!(r#"g.gql("{query}")"#))
}

/// `RETURN .. ORDER BY .. [SKIP n] LIMIT k` whose keys read pattern variables (also through an
/// alias of a variable or of one of its properties) sorts first and projects only the kept rows
/// (perf wave 3 E1, provisional decision 2026-12-03); a key computing over an alias, `DISTINCT`,
/// an aggregation, a slice without `LIMIT` and a materializing `WITH` keep the plan that projects
/// first.
#[test]
fn return_order_by_limit_projects_only_the_kept_rows() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    let sorted_first = [
        (
            "MATCH (p:person) RETURN p.name AS n, p.age AS a ORDER BY p.age DESC LIMIT 2",
            r#"gql:order("p.age DESC") [top 2]"#,
        ),
        (
            "MATCH (p:person) RETURN p.name AS n, p.age AS a ORDER BY a DESC, n SKIP 1 LIMIT 2",
            // The aliases read as the properties they name.
            r#"gql:order("p.age DESC", "p.name") [top 3]"#,
        ),
        (
            "MATCH (p:person) RETURN p ORDER BY p.age LIMIT 1",
            r#"gql:order("p.age") [top 1]"#,
        ),
        (
            "MATCH (p:person) RETURN p.name AS n ORDER BY p.age * 2 + size(p.name) LIMIT 3",
            r#"gql:order("p.age * 2 + size(p.name)") [top 3]"#,
        ),
    ];
    for (query, order) in sorted_first {
        let names = gql_plan(&graph, query);
        let at = |prefix: &str| names.iter().position(|name| name.starts_with(prefix));
        let (Some(o), Some(l), Some(p)) = (at(order), at("limit("), at("gql:project(")) else {
            panic!("{query}: {names:?}");
        };
        assert!(o < l && l < p, "{query}: {names:?}");
        assert_eq!(
            names.last().map(|n| n.starts_with("gql:project(")),
            Some(true)
        );
    }
    // The projection runs only on the kept rows.
    let metrics = profile(
        &graph,
        r#"g.gql("MATCH (p:person) RETURN p.name AS n ORDER BY p.age DESC LIMIT 2").profile()"#,
    );
    let project = metrics
        .metrics()
        .iter()
        .find(|m| m.name().starts_with("gql:project("))
        .expect("project");
    assert_eq!(project.count_in(), 2, "{metrics}");

    let projected_first = [
        "MATCH (p:person) RETURN p.name AS n, p.age AS a ORDER BY a + 1 LIMIT 2",
        "MATCH (p:person) RETURN p.age + 1 AS a ORDER BY a LIMIT 2",
        "MATCH (p:person) RETURN DISTINCT p.age AS a ORDER BY a LIMIT 2",
        "MATCH (p:person) RETURN p.age AS a, count(*) AS c ORDER BY a LIMIT 2",
        "MATCH (p:person) RETURN p.name AS n ORDER BY p.age SKIP 1",
        "MATCH (p:person) RETURN p.name AS n ORDER BY p.age",
        "MATCH (p:person) WITH p.name AS n, p.age AS a ORDER BY a LIMIT 3 RETURN n",
        "MATCH (p:person) RETURN p.name AS n ORDER BY EXISTS { (p)-[:created]->() }, n LIMIT 2",
    ];
    for query in projected_first {
        let names = gql_plan(&graph, query);
        let first = |prefix: &str| names.iter().position(|name| name.starts_with(prefix));
        let projected = first("gql:project(").or(first("gql:aggregate("));
        let ordered = first("gql:order(");
        assert!(
            matches!((projected, ordered), (Some(p), Some(o)) if p < o),
            "{query}: {names:?}"
        );
    }
}

/// A `RETURN` expression is evaluated only on the kept rows: one that fails on a row outside the
/// top k no longer fails the query, one that fails on a kept row still does; a failing sort key
/// fails on any row, as before.
#[test]
fn a_return_expression_fails_only_on_a_kept_row() {
    let graph = shared(GraphSource::tinkerpop_modern().into_inner());
    // `10 / (p.age - 27)` divides by zero for vadas (27), the youngest person.
    let outside =
        "MATCH (p:person) RETURN p.name AS n, 10 / (p.age - 27) AS x ORDER BY p.age DESC LIMIT 2";
    let rows = run(&graph, &format!(r#"g.gql("{outside}").to_list()"#));
    assert_eq!(
        rows,
        run(
            &graph,
            r##"[#{"n": "peter", "x": 1}, #{"n": "josh", "x": 2}]"##
        )
    );
    let inside =
        "MATCH (p:person) RETURN p.name AS n, 10 / (p.age - 27) AS x ORDER BY p.age LIMIT 2";
    assert!(eval_value(graph.clone(), &format!(r#"g.gql("{inside}").to_list()"#)).is_err());
    // Without a LIMIT every row is projected: the division fails.
    let unlimited =
        "MATCH (p:person) RETURN p.name AS n, 10 / (p.age - 27) AS x ORDER BY p.age DESC";
    assert!(eval_value(graph.clone(), &format!(r#"g.gql("{unlimited}").to_list()"#)).is_err());
    // A failing key fails on any row.
    let key = "MATCH (p:person) RETURN p.name AS n ORDER BY 10 / (p.age - 27) LIMIT 1";
    assert!(eval_value(graph.clone(), &format!(r#"g.gql("{key}").to_list()"#)).is_err());
}

/// The sort-first plans answer what the full sort answers (the rule switched off keeps the
/// projection after the sort only in its bound; the rows are the same), on the fixture with
/// ties, missing keys, `NULL` and mixed kinds, also fed page by page.
#[test]
fn sort_first_plans_equal_the_full_sort() {
    let graph = fixture(1_500);
    let forms = [
        "MATCH (p:P) RETURN p.name AS n, p.age AS a ORDER BY a DESC, n {s}",
        "MATCH (p:P) RETURN p.name AS n, p.grp AS gr ORDER BY gr, p.age, n {s}",
        "MATCH (p:P) RETURN p ORDER BY p.age DESC {s}",
        "MATCH (p:P)-[:E]->(q) RETURN p.name AS a, q.name AS b ORDER BY q.age, p.age DESC, a, b {s}",
        "MATCH (p:P) RETURN p.name AS n, {g: p.grp} AS m ORDER BY p.grp DESC {s}",
    ];
    for form in forms {
        for slice in [
            "LIMIT 0",
            "LIMIT 1",
            "LIMIT 9",
            "SKIP 40 LIMIT 15",
            "LIMIT 100000",
        ] {
            let query = form.replace("{s}", slice);
            for limit in ["", r#".with("traversal.max_materialized_bytes", 1000000)"#] {
                let script = format!(r#"{{g}}{limit}.gql("{query}").to_list()"#);
                let (top, full) = both(&graph, &script);
                assert_eq!(top, full, "{query} {limit}");
            }
        }
    }
    // Against the plan that projects first: a materializing `WITH` keeps it, and returns the
    // same rows.
    let pairs = [
        (
            "MATCH (p:P) RETURN p.name AS n, p.age AS a ORDER BY a DESC, n {s}",
            "MATCH (p:P) WITH p.name AS n, p.age AS a ORDER BY a DESC, n {s} RETURN n, a",
        ),
        (
            "MATCH (p:P) RETURN p.name AS n, p.grp AS gr ORDER BY gr, p.age, n {s}",
            "MATCH (p:P) WITH p.name AS n, p.grp AS gr, p.age AS a ORDER BY gr, a, n {s} RETURN n, gr",
        ),
    ];
    for (sorted, projected) in pairs {
        for slice in ["LIMIT 1", "LIMIT 9", "SKIP 40 LIMIT 15", "LIMIT 100000"] {
            let sorted = sorted.replace("{s}", slice);
            let projected = projected.replace("{s}", slice);
            assert_eq!(
                run(&graph, &format!(r#"g.gql("{sorted}").to_list()"#)),
                run(&graph, &format!(r#"g.gql("{projected}").to_list()"#)),
                "{sorted}"
            );
        }
    }
}
