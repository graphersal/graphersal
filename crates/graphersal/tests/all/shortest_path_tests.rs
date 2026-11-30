//! `shortest_path()` (TinkerPop's `shortestPath()`, run as an OLTP step) and its
//! `with(ShortestPath.x, value)` options: every option, unreachable and self targets, cycles,
//! ties, `maxDistance` by hops and by weight, directions, the search algorithm the profile names
//! (the bidirectional search visits far fewer vertices than the one-sided one and finds the same
//! paths), cancellation, the memory budget, the Rhai spellings and the option errors.

use graphersal::exec::CancelToken;
use graphersal::prelude::*;

/// One path as text: vertex ids joined by `-`, an edge as `[label]` between them.
fn render(value: &ElementProperty) -> String {
    let ElementProperty::Array(items) = value else {
        panic!("expected a path, got {value:?}");
    };
    items
        .iter()
        .map(|item| match item {
            ElementProperty::Vertex(vertex) => vertex.id().to_string(),
            ElementProperty::Edge(edge) => format!("[{}]", edge.label().unwrap_or("")),
            other => panic!("expected a vertex or an edge, got {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// The paths of a result list as sorted texts.
fn paths(result: TraverserResult<Vec<ElementProperty>>) -> Vec<String> {
    let mut texts: Vec<String> = result
        .unwrap_or_else(|err| panic!("the traversal failed: {err}"))
        .iter()
        .map(render)
        .collect();
    texts.sort();
    texts
}

fn sorted(expected: &[&str]) -> Vec<String> {
    let mut texts: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
    texts.sort();
    texts
}

/// A graph of vertices `ids` (label `node`) and edges `(from, to, label, weight)`; a weight
/// below 0 leaves the edge without one.
fn build(ids: &[&str], edges: &[(&str, &str, &str, f64)]) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let mut handles = std::collections::HashMap::new();
    for id in ids {
        let props = PropertyMap::from([("name", ElementProperty::from(*id))]);
        let handle = graph
            .insert_vertex(Some((*id).into()), vec!["node".into()], props)
            .unwrap();
        handles.insert(*id, handle);
    }
    for (from, to, label, weight) in edges {
        let props = if *weight >= 0.0 {
            PropertyMap::from([("weight", ElementProperty::from(*weight))])
        } else {
            PropertyMap::default()
        };
        graph
            .insert_edge(
                None,
                Some((*label).into()),
                handles[from],
                handles[to],
                props,
            )
            .unwrap();
    }
    graph
}

/// A pseudo-random graph of `n` vertices `"0".."n-1"`, each with `degree` outgoing `link`
/// edges to other vertices (a fixed LCG, so every run builds the same graph).
fn random_graph(n: usize, degree: usize, seed: u64) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<_> = (0..n)
        .map(|i| {
            graph
                .insert_vertex(
                    Some(i.to_string().into()),
                    vec!["node".into()],
                    PropertyMap::from([("name", ElementProperty::from(format!("n{i}")))]),
                )
                .unwrap()
        })
        .collect();
    let mut state = seed;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize
    };
    for i in 0..n {
        for _ in 0..degree {
            let j = next() % n;
            if j != i {
                graph
                    .insert_edge(
                        None,
                        Some("link".into()),
                        handles[i],
                        handles[j],
                        PropertyMap::default(),
                    )
                    .unwrap();
            }
        }
    }
    graph
}

/// The profile line of the `shortest_path()` step.
fn search_line(metrics: &graphersal::profile::TraversalMetrics) -> String {
    metrics
        .to_string()
        .lines()
        .find(|line| line.starts_with("shortest_path()"))
        .unwrap_or_else(|| panic!("no shortest_path() line in:\n{metrics}"))
        .to_string()
}

/// The number after `visited: ` in a profile line.
fn visited(line: &str) -> usize {
    let rest = line
        .split("visited: ")
        .nth(1)
        .unwrap_or_else(|| panic!("no visited count in `{line}`"));
    rest.trim_end_matches(|c: char| !c.is_ascii_digit())
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|digits| digits.parse().ok())
        .unwrap_or_else(|| panic!("no number in `{line}`"))
}

#[test]
fn without_options_every_vertex_is_a_target_and_the_start_alone_is_a_path() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let found = paths(lock.traversal().v("1").shortest_path().to_list());
    assert_eq!(found, sorted(&["1", "1-2", "1-3", "1-3-6", "1-4", "1-4-5"]));
    // Every start of g.V(): 36 paths, as TinkerPop's g_V_shortestPath.
    assert_eq!(
        lock.traversal()
            .v(None)
            .shortest_path()
            .to_list()
            .unwrap()
            .len(),
        36
    );
}

#[test]
fn target_keeps_only_the_paths_to_matching_vertices() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let found = paths(
        lock.traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_label("software"))
            .to_list(),
    );
    assert_eq!(found, sorted(&["1-3", "1-4-5"]));
    // A target filter that is not a plain filter (values().is()): the same targets.
    let found = paths(
        lock.traversal()
            .v(None)
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::values("name").is(P::Eq("marko")))
            .to_list(),
    );
    assert_eq!(found, sorted(&["1", "2-1", "3-1", "4-1", "5-4-1", "6-3-1"]));
}

#[test]
fn self_as_target_is_the_trivial_path() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let found = paths(
        lock.traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("1"))
            .to_list(),
    );
    assert_eq!(found, sorted(&["1"]));
}

#[test]
fn an_unreachable_target_yields_nothing() {
    let g = build(
        &["a", "b", "c", "island"],
        &[("a", "b", "x", 1.0), ("b", "c", "x", 1.0)],
    );
    for target in ["island", "missing"] {
        let found = paths(
            g.traversal()
                .v("a")
                .shortest_path()
                .with_shortest_path(ShortestPath::Target, __::has_id(target))
                .to_list(),
        );
        assert!(found.is_empty(), "{target}: {found:?}");
    }
    // Against the edge direction nothing is reachable from c going OUT.
    let found = paths(
        g.traversal()
            .v("c")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("a"))
            .with_shortest_path(ShortestPath::Edges, Direction::Out)
            .to_list(),
    );
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn ties_return_every_shortest_path_and_cycles_end() {
    // a diamond a->b->d, a->c->d with a cycle d->a and a longer way a->e->f->d.
    let g = build(
        &["a", "b", "c", "d", "e", "f"],
        &[
            ("a", "b", "x", 1.0),
            ("a", "c", "x", 1.0),
            ("b", "d", "x", 1.0),
            ("c", "d", "x", 1.0),
            ("d", "a", "x", 1.0),
            ("a", "e", "x", 1.0),
            ("e", "f", "x", 1.0),
            ("f", "d", "x", 1.0),
        ],
    );
    for out in [true, false] {
        let mut t = g
            .traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("d"));
        if out {
            t = t.with_shortest_path(ShortestPath::Edges, Direction::Out);
        }
        let found = paths(t.to_list());
        if out {
            assert_eq!(found, sorted(&["a-b-d", "a-c-d"]));
        } else {
            // Both directions: the cycle edge d->a is one hop.
            assert_eq!(found, sorted(&["a-d"]));
        }
    }
    // Without a target the cycle does not loop: one path per reachable vertex and tie.
    let found = paths(
        g.traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Edges, Direction::Out)
            .to_list(),
    );
    assert_eq!(
        found,
        sorted(&["a", "a-b", "a-c", "a-e", "a-b-d", "a-c-d", "a-e-f"])
    );
}

#[test]
fn edges_take_a_direction_or_an_edge_traversal() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let incoming = paths(
        lock.traversal()
            .v("5")
            .shortest_path()
            .with_shortest_path(ShortestPath::Edges, Direction::In)
            .to_list(),
    );
    assert_eq!(incoming, sorted(&["5", "5-4", "5-4-1"]));
    let outgoing = paths(
        lock.traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::Edges, __::out_e("knows"))
            .to_list(),
    );
    assert_eq!(outgoing, sorted(&["1", "1-2", "1-4"]));
    // An edge traversal that is not a plain out_e/in_e/both_e runs per vertex.
    let filtered = paths(
        lock.traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(
                ShortestPath::Edges,
                __::out_e(None).has_p("weight", P::Gte(0.5)),
            )
            .to_list(),
    );
    assert_eq!(filtered, sorted(&["1", "1-2", "1-4", "1-4-5"]));
    // Both directions are the default.
    let both = paths(
        lock.traversal()
            .v("5")
            .shortest_path()
            .with_shortest_path(ShortestPath::Edges, Direction::Both)
            .with_shortest_path(ShortestPath::Target, __::has_id("2"))
            .to_list(),
    );
    assert_eq!(both, sorted(&["5-4-1-2"]));
}

#[test]
fn include_edges_alternates_vertices_and_edges() {
    let modern = GraphSource::tinkerpop_modern();
    let lock = modern.read();
    let found = paths(
        lock.traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("5"))
            .with_shortest_path(ShortestPath::IncludeEdges, true)
            .to_list(),
    );
    assert_eq!(found, sorted(&["1-[knows]-4-[created]-5"]));
    drop(lock);
    // Parallel edges are distinct paths with edges.
    let g = graph_with_parallel_edges();
    let found = paths(
        g.traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("b"))
            .with_shortest_path(ShortestPath::IncludeEdges, true)
            .to_list(),
    );
    assert_eq!(found, sorted(&["a-[p]-b", "a-[q]-b"]));
}

fn graph_with_parallel_edges() -> TraversalGraph {
    build(&["a", "b"], &[("a", "b", "p", 1.0), ("a", "b", "q", 1.0)])
}

#[test]
fn max_distance_bounds_hops_and_weights_inclusively() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let hops = paths(
        lock.traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::MaxDistance, 1)
            .to_list(),
    );
    assert_eq!(hops, sorted(&["1", "1-2", "1-3", "1-4"]));
    let none = paths(
        lock.traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::MaxDistance, 0)
            .to_list(),
    );
    assert_eq!(none, sorted(&["1"]));
    // vadas: marko 0.5, lop 0.9, peter 1.1, josh 1.3 (through lop, inclusive), ripple 2.3.
    let weighted = paths(
        lock.traversal()
            .v("2")
            .shortest_path()
            .with_shortest_path(ShortestPath::Distance, "weight")
            .with_shortest_path(ShortestPath::MaxDistance, 1.3)
            .to_list(),
    );
    assert_eq!(
        weighted,
        sorted(&["2", "2-1", "2-1-3", "2-1-3-4", "2-1-3-6"])
    );
    // A bounded bidirectional search: josh to peter is 2 hops (through lop).
    for (max, expected) in [(1, vec![]), (2, sorted(&["4-3-6"]))] {
        let found = paths(
            lock.traversal()
                .v("4")
                .shortest_path()
                .with_shortest_path(ShortestPath::Target, __::has_id("6"))
                .with_shortest_path(ShortestPath::MaxDistance, max)
                .to_list(),
        );
        assert_eq!(found, expected, "max {max}");
    }
}

#[test]
fn distance_runs_dijkstra_with_ties() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let found = paths(
        lock.traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has("name", "josh"))
            .with_shortest_path(ShortestPath::Distance, "weight")
            .to_list(),
    );
    assert_eq!(found, sorted(&["1-3-4"]));
    // Equal weight sums tie (every way from a to d weighs 2); the zero-weight cycle b <-> c
    // does not loop.
    let g = build(
        &["a", "b", "c", "d"],
        &[
            ("a", "b", "x", 1.0),
            ("a", "c", "x", 1.0),
            ("b", "d", "x", 1.0),
            ("c", "d", "x", 1.0),
            ("b", "c", "x", 0.0),
            ("c", "b", "x", 0.0),
        ],
    );
    let found = paths(
        g.traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("d"))
            .with_shortest_path(ShortestPath::Edges, Direction::Out)
            .with_shortest_path(ShortestPath::Distance, "weight")
            .to_list(),
    );
    assert_eq!(found, sorted(&["a-b-c-d", "a-b-d", "a-c-b-d", "a-c-d"]));
    // A distance traversal: the same weights read through values().
    let found = paths(
        g.traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("d"))
            .with_shortest_path(ShortestPath::Edges, Direction::Out)
            .with_shortest_path(ShortestPath::Distance, __::values("weight"))
            .to_list(),
    );
    assert_eq!(found, sorted(&["a-b-c-d", "a-b-d", "a-c-b-d", "a-c-d"]));
}

#[test]
fn a_missing_or_negative_distance_fails_with_its_help() {
    let g = build(
        &["a", "b", "c"],
        &[("a", "b", "x", 1.0), ("b", "c", "x", -1.0)],
    );
    // A missing weight counts 0, as in TinkerPop (user decision 2026-11-30, replacing the
    // earlier rule that it fails the query).
    let found = paths(
        g.traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Distance, "weight")
            .with_shortest_path(ShortestPath::Target, __::has_id("c"))
            .to_list(),
    );
    assert_eq!(found, sorted(&["a-b-c"]));
    let mut g = build(&["a", "b"], &[]);
    let (a, b) = (
        g.get_vertex_by_id("a").unwrap().unwrap(),
        g.get_vertex_by_id("b").unwrap().unwrap(),
    );
    g.insert_edge(
        None,
        Some("x".into()),
        a,
        b,
        PropertyMap::from([("weight", ElementProperty::from(-2))]),
    )
    .unwrap();
    let err = g
        .traversal()
        .v("a")
        .shortest_path()
        .with_shortest_path(ShortestPath::Distance, "weight")
        .to_list()
        .unwrap_err();
    let diagnostic = graphersal::error::format_diagnostic(&*err);
    assert!(diagnostic.contains("got -2"), "{diagnostic}");
}

#[test]
fn a_wrong_option_value_or_step_is_an_invalid_modulator() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let err = lock
        .traversal()
        .v("1")
        .shortest_path()
        .with_shortest_path(ShortestPath::MaxDistance, "far")
        .to_list()
        .unwrap_err();
    let diagnostic = graphersal::error::format_diagnostic(&*err);
    assert!(
        diagnostic.contains("ShortestPath.maxDistance takes a number"),
        "{diagnostic}"
    );
    let err = lock
        .traversal()
        .v("1")
        .out(None)
        .with_shortest_path(ShortestPath::MaxDistance, 2)
        .to_list()
        .unwrap_err();
    let diagnostic = graphersal::error::format_diagnostic(&*err);
    assert!(
        diagnostic.contains("only shortest_path() takes ShortestPath options"),
        "{diagnostic}"
    );
    let err = lock
        .traversal()
        .e(None)
        .shortest_path()
        .to_list()
        .unwrap_err();
    assert!(
        matches!(
            err.root_cause(),
            TraverserError::Value(ValueError::CastException { .. })
        ),
        "{err:?}"
    );
}

#[test]
fn each_incoming_traverser_gets_its_own_result_set() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let target = || __::has_id("3");
    let deduped = lock
        .traversal()
        .v(None)
        .both(None)
        .dedup()
        .shortest_path()
        .with_shortest_path(ShortestPath::Target, target())
        .to_list()
        .unwrap();
    let repeated = lock
        .traversal()
        .v(None)
        .both(None)
        .shortest_path()
        .with_shortest_path(ShortestPath::Target, target())
        .to_list()
        .unwrap();
    assert_eq!(deduped.len(), 6);
    // Every vertex is reached once per incident edge: 12 starts, 12 paths.
    assert_eq!(repeated.len(), 12);
}

#[test]
fn the_profile_names_the_algorithm() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let line = search_line(
        &lock
            .traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("5"))
            .profile()
            .unwrap(),
    );
    assert!(
        line.contains("[search: bidirectional bfs, targets: 1, visited: "),
        "{line}"
    );
    // One start and a filter that needs a scan: BFS testing each reached vertex.
    let line = search_line(
        &lock
            .traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has("name", "ripple"))
            .profile()
            .unwrap(),
    );
    assert!(line.contains("[search: bfs, visited: "), "{line}");
    let line = search_line(
        &lock
            .traversal()
            .v("1")
            .shortest_path()
            .with_shortest_path(ShortestPath::Distance, "weight")
            .profile()
            .unwrap(),
    );
    assert!(line.contains("[search: dijkstra, visited: 6]"), "{line}");
    // Several starts resolve the target set once and search towards it.
    let line = search_line(
        &lock
            .traversal()
            .v(None)
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has("name", "ripple"))
            .profile()
            .unwrap(),
    );
    assert!(
        line.contains("[search: bidirectional bfs, targets: 1"),
        "{line}"
    );
    assert!(
        line.starts_with(
            "shortest_path().with(ShortestPath.target, __.has(\"name\", P.eq(\"ripple\")))"
        ) || line
            .starts_with("shortest_path().with(ShortestPath.target, __.has(\"name\", \"ripple\"))"),
        "{line}"
    );
}

/// On a sparse random graph the bidirectional search visits a small part of what the one-sided
/// search visits, and both find exactly the same shortest paths.
#[test]
fn the_bidirectional_search_visits_far_fewer_vertices_and_finds_the_same_paths() {
    let g = random_graph(20_000, 3, 7);
    let mut bidirectional_total = 0;
    let mut one_sided_total = 0;
    let mut compared = 0;
    for (from, to) in [
        ("0", "19999"),
        ("17", "4242"),
        ("123", "9876"),
        ("5", "15000"),
    ] {
        for direction in [Direction::Out, Direction::Both] {
            // has_id: a cheap target set, so the bidirectional search runs.
            let fast = g
                .traversal()
                .v(from)
                .shortest_path()
                .with_shortest_path(ShortestPath::Target, __::has_id(to))
                .with_shortest_path(ShortestPath::Edges, direction);
            let line = search_line(&fast.clone().profile().unwrap());
            assert!(line.contains("bidirectional bfs"), "{line}");
            bidirectional_total += visited(&line);
            // has("name"): one start and a scan filter, so a BFS from the start.
            let slow = g
                .traversal()
                .v(from)
                .shortest_path()
                .with_shortest_path(ShortestPath::Target, __::has("name", format!("n{to}")))
                .with_shortest_path(ShortestPath::Edges, direction);
            let line = search_line(&slow.clone().profile().unwrap());
            assert!(line.contains("[search: bfs"), "{line}");
            one_sided_total += visited(&line);
            let fast_paths = paths(fast.to_list());
            let slow_paths = paths(slow.to_list());
            assert_eq!(fast_paths, slow_paths, "{from} -> {to} {direction}");
            if !fast_paths.is_empty() {
                compared += 1;
            }
        }
    }
    assert!(compared >= 6, "too few reachable pairs: {compared}");
    assert!(
        bidirectional_total * 10 < one_sided_total,
        "bidirectional {bidirectional_total} vs one-sided {one_sided_total}"
    );
}

/// Every shortest path from each start to each of several targets, by the bidirectional search
/// (a known set of 3), by the BFS with a set (more than 16 targets would force it; here the
/// filter form) and by the idiom `repeat(..).until(..)`-free reference: the same.
#[test]
fn bidirectional_and_one_sided_searches_agree_on_all_shortest_paths() {
    let g = random_graph(400, 2, 11);
    for start in ["0", "7", "99", "250"] {
        let fast = paths(
            g.traversal()
                .v(start)
                .shortest_path()
                .with_shortest_path(ShortestPath::Target, __::has_id(vec!["3", "50", "333"]))
                .to_list(),
        );
        let slow = paths(
            g.traversal()
                .v(start)
                .shortest_path()
                .with_shortest_path(
                    ShortestPath::Target,
                    __::values("name").is(P::WithIn(vec!["n3", "n50", "n333"])),
                )
                .to_list(),
        );
        assert_eq!(fast, slow, "start {start}");
        // And the same as filtering the target-less result.
        let all = paths(g.traversal().v(start).shortest_path().to_list());
        let filtered: Vec<String> = all
            .into_iter()
            .filter(|p| {
                let last = p.rsplit('-').next().unwrap_or("");
                ["3", "50", "333"].contains(&last)
            })
            .collect();
        assert_eq!(fast, filtered, "start {start}");
    }
}

#[test]
fn cancelling_stops_a_running_search() {
    // Every path from one vertex of a large sparse graph: a search far longer than the wait.
    let g = random_graph(100_000, 3, 3);
    // A first run measures the graph's footprint for the memory budget (cached afterwards), so
    // the cancelled run spends its time in the search.
    g.traversal().v("0").count().to_list().unwrap();
    let token = CancelToken::new();
    let remote = token.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        remote.cancel();
    });
    let result = token.scope(|| g.traversal().v("0").shortest_path().count().to_list());
    canceller.join().unwrap();
    let err = result.unwrap_err();
    assert!(
        matches!(err.root_cause(), TraverserError::Cancelled { .. }),
        "{err:?}"
    );
    // The search loop noticed it: the error names the step.
    assert!(
        matches!(&*err, TraverserError::StepFailed { step_name, .. } if step_name.starts_with("shortest_path()")),
        "{err:?}"
    );
}

#[test]
fn a_search_over_the_memory_budget_fails_with_the_budget_error() {
    let g = random_graph(20_000, 3, 5);
    let err = g
        .traversal()
        .with("traversal.max_materialized_bytes", 200_000_i64)
        .v("0")
        .shortest_path()
        .count()
        .to_list()
        .unwrap_err();
    assert!(
        matches!(
            err.root_cause(),
            TraverserError::ResourceLimitExceeded { limit, .. }
                if limit == "traversal.max_materialized_bytes"
        ),
        "{err:?}"
    );
    assert!(
        matches!(&*err, TraverserError::StepFailed { step_name, .. } if step_name.starts_with("shortest_path()")),
        "{err:?}"
    );
    // The same search fits a larger budget.
    let n = g
        .traversal()
        .with("traversal.max_materialized_bytes", 2_000_000_000_i64)
        .v("0")
        .shortest_path()
        .count()
        .to_list()
        .unwrap();
    match &n[0] {
        ElementProperty::Number(count) => assert!(count.as_i64().unwrap_or(0) > 1000, "{n:?}"),
        other => panic!("expected a count, got {other:?}"),
    }
}

#[cfg(feature = "script")]
mod script {
    use super::*;
    use std::sync::Arc;

    fn eval(graph: &Arc<Graph>, script: &str) -> rhai::Dynamic {
        crate::script_host::eval_value(graph.clone(), script)
            .unwrap_or_else(|err| panic!("`{script}` failed: {err}"))
    }

    fn int(graph: &Arc<Graph>, script: &str) -> i64 {
        eval(graph, script).as_int().unwrap()
    }

    #[test]
    fn both_spellings_tokens_and_tinkerpop_strings_configure_the_step() {
        let graph = Arc::new(GraphSource::tinkerpop_modern());
        assert_eq!(int(&graph, "g.V().shortestPath().count().next()"), 36);
        assert_eq!(int(&graph, "g.v().shortest_path().count().next()"), 36);
        assert_eq!(
            int(
                &graph,
                r#"g.V().shortestPath().with("~tinkerpop.shortestPath.target", __.has("name", "marko")).count().next()"#
            ),
            6
        );
        assert_eq!(
            int(
                &graph,
                r#"g.V().has("name", "marko").shortestPath().with(ShortestPath.target, __.hasLabel("software")).count().next()"#
            ),
            2
        );
        assert_eq!(
            int(
                &graph,
                r#"g.V().shortestPath().with(ShortestPath.edges, Direction.IN).count().next()"#
            ),
            13
        );
        assert_eq!(
            int(
                &graph,
                r#"g.V().shortestPath().with("~tinkerpop.shortestPath.edges", __.outE()).count().next()"#
            ),
            13
        );
        assert_eq!(
            int(
                &graph,
                r#"g.V().has("name", "marko").shortestPath().with(ShortestPath.maxDistance, 1).count().next()"#
            ),
            4
        );
        assert_eq!(
            int(
                &graph,
                r#"g.V().has("name", "vadas").shortestPath().with("~tinkerpop.shortestPath.distance", "weight").with("~tinkerpop.shortestPath.maxDistance", 1.3).count().next()"#
            ),
            5
        );
        // includeEdges alone (token or string) means true: paths of 5 objects from marko to ripple.
        for flag in [
            "ShortestPath.includeEdges",
            r#""~tinkerpop.shortestPath.includeEdges""#,
            "ShortestPath::includeEdges",
        ] {
            let script = format!(
                r#"g.V("1").shortestPath().with({flag}).with(ShortestPath.target, __.hasId("5")).unfold().count().next()"#
            );
            assert_eq!(int(&graph, &script), 5, "{script}");
        }
        assert_eq!(
            eval(&graph, "ShortestPath.maxDistance.to_string()")
                .into_string()
                .unwrap(),
            "ShortestPath.maxDistance"
        );
    }

    #[test]
    fn a_wrong_option_fails_with_help_naming_the_options() {
        let graph = Arc::new(GraphSource::tinkerpop_modern());
        let err = crate::script_host::eval_value(
            graph.clone(),
            r#"g.V("1").shortestPath().with(ShortestPath.target, "marko").toList()"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("ShortestPath.target takes a traversal"),
            "{err}"
        );
        let err = crate::script_host::eval_value(
            graph.clone(),
            r#"g.with(ShortestPath.maxDistance, 2).V().toList()"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("with(ShortestPath..) configures the shortest_path() before it"),
            "{err}"
        );
    }
}

/// Child traversals are numbered target, target scan, edges, distance: the step ids of the
/// profile and of a failing child say which one ran.
#[test]
fn child_traversals_have_stable_step_ids() {
    let graph = GraphSource::tinkerpop_modern();
    let lock = graph.read();
    let metrics = lock
        .traversal()
        .v("1")
        .shortest_path()
        .with_shortest_path(ShortestPath::Target, __::has_id("5"))
        .profile()
        .unwrap();
    // Child 0 is the target filter (not run: the set is resolved), child 1 its scan.
    assert_eq!(
        metrics.find("1.1.0").map(|m| m.name().to_string()),
        Some("v(\"5\")".to_string())
    );
    let err = lock
        .traversal()
        .v("1")
        .shortest_path()
        .with_shortest_path(ShortestPath::Edges, __::out_e(None).fail(Some("stop")))
        .to_list()
        .unwrap_err();
    let location = err.step_location().expect("a located error");
    assert_eq!(location.step_id, "1.0.1", "{err:?}");
}

#[test]
fn a_missing_weight_counts_zero_as_in_tinkerpop() {
    // a -5-> b directly, or a -(none)-> c -1-> b: the unweighted edge counts 0, so the detour
    // (distance 1) beats the direct edge (distance 5).
    let g = build(
        &["a", "b", "c"],
        &[
            ("a", "b", "x", 5.0),
            ("a", "c", "x", -1.0),
            ("c", "b", "x", 1.0),
        ],
    );
    let found = paths(
        g.traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("b"))
            .with_shortest_path(ShortestPath::Distance, "weight")
            .to_list(),
    );
    assert_eq!(found, sorted(&["a-c-b"]));
    // An edge traversal yielding nothing for an edge counts 0 too.
    let found = paths(
        g.traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Target, __::has_id("b"))
            .with_shortest_path(ShortestPath::Distance, __::values("weight"))
            .to_list(),
    );
    assert_eq!(found, sorted(&["a-c-b"]));
    // Zero-weight cycles still end: every edge without a weight, a cycle a -> c -> a.
    let g = build(
        &["a", "b", "c"],
        &[
            ("a", "c", "x", -1.0),
            ("c", "a", "x", -1.0),
            ("c", "b", "x", -1.0),
        ],
    );
    let found = paths(
        g.traversal()
            .v("a")
            .shortest_path()
            .with_shortest_path(ShortestPath::Distance, "weight")
            .with_shortest_path(ShortestPath::Edges, Direction::Out)
            .to_list(),
    );
    assert!(found.contains(&"a-c-b".to_string()), "{found:?}");
}

#[test]
fn a_negative_weight_fails_naming_the_edge_and_dijkstra() {
    let g = build(
        &["a", "b", "c"],
        &[("a", "b", "x", 1.0), ("b", "c", "y", 1.0)],
    );
    let mut g = g;
    let (b, c) = (
        g.get_vertex_by_id("b").unwrap().unwrap(),
        g.get_vertex_by_id("c").unwrap().unwrap(),
    );
    g.insert_edge(
        Some("neg".into()),
        Some("z".into()),
        b,
        c,
        PropertyMap::from([("weight", ElementProperty::from(-0.5))]),
    )
    .unwrap();
    let err = g
        .traversal()
        .v("a")
        .shortest_path()
        .with_shortest_path(ShortestPath::Distance, "weight")
        .to_list()
        .unwrap_err();
    assert!(
        matches!(
            err.root_cause(),
            TraverserError::Value(ValueError::ShortestPathDistance { negative: true, .. })
        ),
        "{err:?}"
    );
    let diagnostic = graphersal::error::format_diagnostic(&*err);
    assert!(
        diagnostic.contains("got -0.5 on edge neg (z)"),
        "{diagnostic}"
    );
    let help = err.help().unwrap_or_default();
    assert!(
        help.contains("Negative weights are not supported"),
        "{help}"
    );
    assert!(help.contains("Dijkstra"), "{help}");
    assert!(
        help.contains("with(ShortestPath.edges, __.out_e().has(\"weight\", P.gte(0)))"),
        "{help}"
    );
}

#[test]
fn a_non_numeric_weight_fails_as_in_tinkerpop() {
    let mut g = build(&["a", "b"], &[]);
    let (a, b) = (
        g.get_vertex_by_id("a").unwrap().unwrap(),
        g.get_vertex_by_id("b").unwrap().unwrap(),
    );
    g.insert_edge(
        Some("w".into()),
        Some("x".into()),
        a,
        b,
        PropertyMap::from([("weight", ElementProperty::from("heavy"))]),
    )
    .unwrap();
    let err = g
        .traversal()
        .v("a")
        .shortest_path()
        .with_shortest_path(ShortestPath::Distance, "weight")
        .to_list()
        .unwrap_err();
    assert!(
        matches!(
            err.root_cause(),
            TraverserError::Value(ValueError::ShortestPathDistance {
                negative: false,
                ..
            })
        ),
        "{err:?}"
    );
    let diagnostic = graphersal::error::format_diagnostic(&*err);
    assert!(diagnostic.contains("on edge w (x)"), "{diagnostic}");
    let help = err.help().unwrap_or_default();
    assert!(help.contains("a missing weight counts 0"), "{help}");
}
