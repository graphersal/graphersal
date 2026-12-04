//! The `degree_count` optimizer rule (perf wave 3 E5, roadmap G2): an adjacency step (`out()`,
//! `in()`, `both()` and their edge forms) right before a `gql:aggregate` that reads only path
//! labels runs as its degree form (`out("KNOWS") [degree]`): one traverser per input with the
//! edge count as its bulk, instead of one per edge. `MATCH (p:Person)-[:KNOWS]->() RETURN p.id,
//! count(*)` groups one row per person.
//!
//! Every form is compared with the same query under `optimizer.disabled: ["degree_count"]` on
//! random graphs (vertex label sets, edge labels, multi-edges, self-loops, vertices without
//! edges, dropped vertices and edges, bulk from an earlier hop), on `TraversalGraph`, on the
//! forwarding storage (the trait's defaults) and on a `LayeredGraph` with base and delta
//! elements, also under `bulk.one`, a sack merge operator and `path.analysis` off; the plan
//! shows the rewrite, and the forms that must not be rewritten keep their plan.
#![cfg(all(feature = "script", feature = "gql"))]

use std::collections::HashMap;
use std::sync::Arc;

use graphersal::TraversalGraph;
use graphersal::profile::TraversalMetrics;
use graphersal::storage::{Graph, IntoAnyGraph, LayeredGraph};

use crate::forwarding::Forwarding;
use crate::script_host::*;

const OFF: &str = r#"g.with("optimizer.disabled", ["degree_count"])"#;

fn run(graph: impl IntoAnyGraph, script: &str) -> String {
    match eval_value_with_limits(graph, script, HashMap::new(), &ScriptLimits::default()) {
        Ok(value) => format!("{value:?}"),
        Err(err) => format!("error: {err}"),
    }
}

fn profile(graph: impl IntoAnyGraph, script: &str) -> TraversalMetrics {
    eval_value_with_limits(graph, script, HashMap::new(), &ScriptLimits::default())
        .unwrap_or_else(|err| panic!("{script}: {err}"))
        .try_cast::<TraversalMetrics>()
        .unwrap_or_else(|| panic!("{script}: not a profile"))
}

/// The top-level step names of the GQL query's profile on `graph`, and the rules applied.
fn plan(graph: impl IntoAnyGraph + Clone, query: &str) -> (Vec<String>, Vec<String>) {
    let metrics = profile(graph, &format!(r#"g.gql("{query}").profile()"#));
    (
        metrics
            .metrics()
            .iter()
            .map(|m| m.name().to_string())
            .collect(),
        metrics.optimizer_rules_applied().to_vec(),
    )
}

/// `count` vertices with label sets `A`, `B`, `A::B`, `C` from an LCG seeded with `seed`, a
/// `name` (unique), a `k` (`i % 3`: repeated across vertices) and a `w` (an integer, missing on
/// every 5th, `null` on every 7th); `3 * count` edges `T` / `U` between LCG vertices (repeated
/// pairs, self-loops); every 6th vertex gets no out-edge at all.
fn base_script(seed: u64, count: usize) -> String {
    format!(
        r#"
        let s = {seed};
        for i in 0..{count} {{
            s = (s * 1103515245 + 12345) % 2147483648; let r = s / 65536;
            let kind = r % 4;
            let label = if kind == 1 {{ "B" }} else if kind == 3 {{ "C" }} else {{ "A" }};
            let t = g.add_v(label).property("name", "n" + i).property("k", i % 3);
            if i % 7 == 0 {{
                t = t.property("w", ());
            }} else if i % 5 != 0 {{
                t = t.property("w", r % 10);
            }}
            let v = t.id().next();
            if kind == 2 {{
                g.v(v).add_label("B").iterate();
            }}
        }}
        let ids = g.v().id().to_list();
        for e in 0..{edges} {{
            s = (s * 1103515245 + 12345) % 2147483648; let r = s / 65536;
            let from = r % {count};
            if from % 6 == 0 {{ continue; }}
            s = (s * 1103515245 + 12345) % 2147483648; let r = s / 65536;
            let to = if r % 9 == 0 {{ from }} else {{ r % {count} }};
            let label = if r % 3 == 0 {{ "U" }} else {{ "T" }};
            g.v(ids[from]).add_e(label).to(ids[to]).iterate();
        }}
        "#,
        edges = 3 * count
    )
}

/// Writes after the base: new vertices and edges (some to base vertices), then drops of a few
/// vertices (with their edges) and edges.
fn delta_script(seed: u64) -> String {
    format!(
        r#"
        let s = {seed} + 7;
        let ids = g.v().id().to_list();
        let n = ids.len();
        for i in 0..6 {{
            let v = g.add_v("A").property("name", "d" + i).property("k", i % 2).property("w", i).id().next();
            for j in 0..3 {{
                s = (s * 1103515245 + 12345) % 2147483648; let r = s / 65536;
                g.v(v).add_e("T").to(ids[r % n]).iterate();
                g.v(ids[r % n]).add_e("U").to(v).iterate();
            }}
        }}
        for i in 0..3 {{
            s = (s * 1103515245 + 12345) % 2147483648; let r = s / 65536;
            g.v(ids[r % n]).drop().iterate();
        }}
        let es = g.e().id().to_list();
        for i in 0..5 {{
            s = (s * 1103515245 + 12345) % 2147483648; let r = s / 65536;
            g.e(es[r % es.len()]).drop().iterate();
        }}
        "#
    )
}

/// The GQL forms the comparison runs (the rewritten ones and their neighbours).
const QUERIES: &[&str] = &[
    "MATCH (p:A)-[:T]->() RETURN p.name AS n, count(*) AS d",
    "MATCH (p:A)-[:T]->() RETURN p.name AS n, count(*) AS d ORDER BY d DESC, n LIMIT 3",
    "MATCH (p)-[:T|U]->() RETURN p.k AS k, count(*) AS c",
    "MATCH (p:B)<-[:T]-() RETURN p.name AS n, count(*) AS c",
    "MATCH (p)-[]->() RETURN labels(p) AS l, count(*) AS c",
    "MATCH (p:A)-[e]->() RETURN p.name AS n, count(e) AS c, sum(p.w) AS s, avg(p.w) AS a, min(p.w) AS lo, max(p.w) AS hi, count(DISTINCT p.k) AS dk",
    "MATCH (p:A)-[:U]->() RETURN p.k AS k, collect(DISTINCT p.w) AS ws, percentile_cont(p.w, 0.5) AS med, percentile_disc(p.w, 0.3) AS pd",
    "MATCH (p)-[:T]->(q) RETURN p.name AS n, count(q) AS c",
    "MATCH (p:B)-[:T]->() WITH p, count(*) AS d RETURN p.name AS n, d ORDER BY d DESC, n",
    "MATCH (:A)-[:T]->(p)-[:U]->() RETURN p.name AS n, count(*) AS c",
    "MATCH (:A)-[:T]->(p)<-[:T]-() RETURN p.k AS k, count(*) AS c, sum(p.w) AS s",
    "MATCH (p:C)-[:T]->() RETURN count(*) AS c, sum(p.w) AS s",
    "MATCH (p:A)-[:T]->() WHERE p.w > 4 RETURN p.name AS n, count(*) AS c",
    "MATCH (p:A)-[:T]->() RETURN p.name AS n, collect(p.k) AS ks",
    "MATCH (p:A)-[:T]->(q) RETURN q.name AS n, count(*) AS c",
    "MATCH (p:A)-[:T]-() RETURN p.name AS n, count(*) AS c",
    "MATCH (p:A)-[:T]->(:B) RETURN p.name AS n, count(*) AS c",
    "MATCH (p:A) OPTIONAL MATCH (p)-[:T]->() RETURN p.name AS n, count(*) AS c",
    "MATCH (p:A)-[:T]->()-[:T]->() RETURN p.name AS n, count(*) AS c",
];

/// The sources the comparison runs each query from: plain, and with options that change what a
/// bulk above 1 means.
const SOURCES: &[&str] = &[
    "",
    r#".with("bulk.one", true)"#,
    ".with_sack(1, Operator.sum)",
    r#".with("path.analysis", false)"#,
];

/// Each query of [`QUERIES`] from each source of [`SOURCES`], with the rule and without it.
fn compare(graph: impl IntoAnyGraph + Clone, what: &str) -> Vec<String> {
    let mut answers = Vec::new();
    for query in QUERIES {
        for source in SOURCES {
            let on = run(
                graph.clone(),
                &format!(r#"g{source}.gql("{query}").to_list()"#),
            );
            let off = run(
                graph.clone(),
                &format!(r#"{OFF}{source}.gql("{query}").to_list()"#),
            );
            assert_eq!(on, off, "{what}: g{source}.gql(\"{query}\")");
            assert!(!on.starts_with("error"), "{what}: {query}: {on}");
            answers.push(on);
        }
    }
    answers
}

/// The rows of a rendered `to_list()` (`[#{..}, #{..}]`), sorted.
fn sorted_rows(rendered: &str) -> Vec<String> {
    let mut rows: Vec<String> = rendered
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split("}, #{")
        .map(|row| {
            row.trim_matches(|c| c == '#' || c == '{' || c == '}')
                .to_string()
        })
        .collect();
    rows.sort();
    rows
}

fn traversal_graph(script: &str) -> Arc<Graph<TraversalGraph>> {
    let graph = Arc::new(Graph::new(TraversalGraph::new()));
    let _ = eval_value(graph.clone(), script).expect("graph script");
    graph
}

fn into_storage(graph: Arc<Graph<TraversalGraph>>) -> TraversalGraph {
    Arc::try_unwrap(graph)
        .unwrap_or_else(|_| panic!("the graph is shared"))
        .into_inner()
}

#[test]
fn random_graphs_give_what_the_expansion_gives_on_every_storage() {
    for seed in [1u64, 7, 23, 99, 1234] {
        let base = base_script(seed, 40);
        let delta = delta_script(seed);
        let reference = traversal_graph(&format!("{base}\n{delta}"));
        let expected = compare(reference.clone(), &format!("TraversalGraph, seed {seed}"));

        let forwarding = Arc::new(Graph::new(Forwarding::new(into_storage(traversal_graph(
            &format!("{base}\n{delta}"),
        )))));
        let forwarded = compare(forwarding, &format!("Forwarding, seed {seed}"));
        assert_eq!(expected, forwarded, "Forwarding, seed {seed}");

        let layered = Arc::new(Graph::new(
            LayeredGraph::over(Arc::new(into_storage(traversal_graph(&base)))).unwrap(),
        ));
        let _ = eval_value(layered.clone(), &delta).expect("delta script");
        let layered_answers = compare(layered, &format!("LayeredGraph, seed {seed}"));
        // A layer scans its vertices in its own order, so the groups may arrive in another
        // order: the same rows.
        assert_eq!(
            expected
                .iter()
                .map(|rows| sorted_rows(rows))
                .collect::<Vec<_>>(),
            layered_answers
                .iter()
                .map(|rows| sorted_rows(rows))
                .collect::<Vec<_>>(),
            "LayeredGraph, seed {seed}"
        );
    }
}

#[test]
fn the_plan_shows_the_degree_form() {
    let graph = traversal_graph(&base_script(5, 20));
    let (steps, rules) = plan(
        graph.clone(),
        "MATCH (p:A)-[:T]->() RETURN p.name AS n, count(*) AS d ORDER BY d DESC, n LIMIT 3",
    );
    assert_eq!(
        steps,
        [
            r#"v(labels: ["A"])"#,
            r#"as("p")"#,
            r#"out("T") [degree]"#,
            r#"gql:aggregate(["p.name"], ["count(*)"], ["n", "d"])"#,
            r#"gql:order("d DESC", "n") [top 3]"#,
            "limit(3)",
        ]
    );
    assert!(rules.contains(&"degree_count".to_string()), "{rules:?}");

    // Every adjacency form, in a `WITH` too.
    for (query, step) in [
        (
            "MATCH (p)<-[:T|U]-() RETURN p.k, count(*)",
            r#"in("T", "U") [degree]"#,
        ),
        ("MATCH (p)-[]->(q) RETURN p.k, count(q)", "out() [degree]"),
        (
            "MATCH (p:B)-[:T]->() WITH p, count(*) AS d RETURN p.name, d",
            r#"out("T") [degree]"#,
        ),
    ] {
        let (steps, _) = plan(graph.clone(), query);
        assert!(steps.iter().any(|s| s == step), "{query}: {steps:?}");
    }

    // Disabled: the plain hop.
    let metrics = profile(
        graph,
        &format!(r#"{OFF}.gql("MATCH (p:A)-[:T]->() RETURN p.name, count(*)").profile()"#),
    );
    let steps: Vec<String> = metrics
        .metrics()
        .iter()
        .map(|m| m.name().to_string())
        .collect();
    assert!(steps.iter().any(|s| s == r#"out("T")"#), "{steps:?}");
    assert!(
        !metrics
            .optimizer_rules_applied()
            .contains(&"degree_count".to_string())
    );
}

#[test]
fn forms_that_read_the_edge_or_the_far_end_keep_the_hop() {
    let graph = traversal_graph(&base_script(5, 20));
    for query in [
        // a bulk-repeating collect (its `bulk.max_expansion` check runs only with bulk)
        "MATCH (p:A)-[:T]->() RETURN p.name, collect(p.k)",
        // the far end or the edge is read
        "MATCH (p:A)-[:T]->(q) RETURN q.name, count(*)",
        "MATCH (p:A)-[e:T]->() RETURN p.name, sum(e.w)",
        // a filter on the far end, an undirected edge, an optional part, a chain
        "MATCH (p:A)-[:T]->(:B) RETURN p.name, count(*)",
        "MATCH (p:A)-[:T]-() RETURN p.name, count(*)",
        "MATCH (p:A) OPTIONAL MATCH (p)-[:T]->() RETURN p.name, count(*)",
        "MATCH (p:A)-[:T]->()-[:T]->() RETURN p.name, count(*)",
        // a subquery in the aggregation
        "MATCH (p:A)-[:T]->() RETURN EXISTS { (p)-[:U]->() } AS u, count(*)",
        // no aggregation at all
        "MATCH (p:A)-[:T]->() RETURN p.name",
    ] {
        let (steps, rules) = plan(graph.clone(), query);
        assert!(
            !steps.iter().any(|s| s.ends_with("[degree]")),
            "{query}: {steps:?}"
        );
        assert!(!rules.contains(&"degree_count".to_string()), "{query}");
    }
    // Gremlin plans: `count()` after a hop is counted per traverser already, and `group()` /
    // `group_count()` read the current object.
    for script in [
        r#"g.v().out("T").count().profile()"#,
        r#"g.v().out_e("T").group_count().by(By::Label).profile()"#,
        r#"g.v().group().by("k").by(__.out("T").count()).profile()"#,
    ] {
        let metrics = profile(graph.clone(), script);
        assert!(
            !metrics
                .optimizer_rules_applied()
                .contains(&"degree_count".to_string()),
            "{script}"
        );
    }
}

#[test]
fn degrees_count_bulk_zero_degree_and_dropped_elements() {
    // `a` has three `T` edges to `b` (the first one dropped later) and a `T` self-loop; `b`
    // none; `c` one `U` to `a` and one `T` to `d`; `d` one `T` to `a`, and `d` is dropped with
    // its edges.
    let graph = traversal_graph(
        r#"
        let a = g.add_v("P").property("name", "a").id().next();
        let b = g.add_v("P").property("name", "b").id().next();
        let c = g.add_v("P").property("name", "c").id().next();
        let d = g.add_v("P").property("name", "d").id().next();
        let first = g.v(a).add_e("T").to(b).id().next();
        g.v(a).add_e("T").to(b).iterate();
        g.v(a).add_e("T").to(b).iterate();
        g.v(a).add_e("T").to(a).iterate();
        g.v(c).add_e("U").to(a).iterate();
        g.v(d).add_e("T").to(a).iterate();
        g.v(c).add_e("T").to(d).iterate();
        g.v(d).drop().iterate();
        g.e(first).drop().iterate();
        "#,
    );
    let rows = |query: &str| {
        let on = run(graph.clone(), &format!(r#"g.gql("{query}").to_list()"#));
        let off = run(graph.clone(), &format!(r#"{OFF}.gql("{query}").to_list()"#));
        assert_eq!(on, off, "{query}");
        on
    };
    // Out `T`: a has two to b and the self-loop; b none; c's went to the dropped d.
    assert_eq!(
        rows("MATCH (p:P)-[:T]->() RETURN p.name AS n, count(*) AS d"),
        r#"[#{"d": 3, "n": "a"}]"#
    );
    // In `T`: a gets the self-loop (d's edge is gone), b two.
    assert_eq!(
        rows("MATCH (p:P)<-[:T]-() RETURN p.name AS n, count(*) AS d"),
        r#"[#{"d": 1, "n": "a"}, #{"d": 2, "n": "b"}]"#
    );
    // Any label: a 3, c its `U`.
    assert_eq!(
        rows("MATCH (p:P)-[e]->() RETURN p.name AS n, count(e) AS d ORDER BY n"),
        r#"[#{"d": 3, "n": "a"}, #{"d": 1, "n": "c"}]"#
    );
    // Two hops: a reaches b twice (no `T` out) and itself over the self-loop, whose `T` edges
    // count without the self-loop again (an edge appears once in a match).
    assert_eq!(
        rows("MATCH (:P)-[:T]->(p)-[:T]->() RETURN p.name AS n, count(*) AS d"),
        r#"[#{"d": 2, "n": "a"}]"#
    );
    // `U` then `T`: c reaches a once, and a has three `T` edges.
    assert_eq!(
        rows("MATCH (:P)-[:U]->(p)-[:T]->() RETURN p.name AS n, count(*) AS d"),
        r#"[#{"d": 3, "n": "a"}]"#
    );
}

#[test]
fn the_degree_form_takes_its_input_page_by_page() {
    // Above one page of the paged start (256 traversers at this limit), the rewrite still runs
    // through the aggregation's feed and gives the same groups.
    let graph = traversal_graph(&base_script(3, 600));
    let query = "MATCH (p:A)-[:T]->() RETURN p.k AS k, count(*) AS d, sum(p.w) AS s";
    let limit = r#".with("traversal.max_materialized_bytes", 1000000)"#;
    let on = run(
        graph.clone(),
        &format!(r#"g{limit}.gql("{query}").to_list()"#),
    );
    let off = run(graph, &format!(r#"{OFF}{limit}.gql("{query}").to_list()"#));
    assert_eq!(on, off);
    assert!(!on.starts_with("error"), "{on}");
}
