//! The mutation counts of a unit (`GraphStorage::unit_mutation_counts`, `Graph::unit_mutation_counts`,
//! `MutationCounts`): derived from the unit's undo log at the moment they are asked (a write
//! pays nothing for them), the same on a `LayeredGraph` as on a `TraversalGraph` for the same
//! writes, through the shared `Graph`'s held unit, and cheap next to the commit of a large unit.
//! The per-item contract (savepoints, add then drop, cascades) is the conformance item
//! `extension::unit_mutation_counts_follow_the_unit` of `graphersal-storage-tests`.

use std::sync::Arc;

use graphersal::changes::{ChangeSet, CommitHook, HookError, RollbackReason};
use graphersal::prelude::*;
use graphersal::storage::{GraphStorage, LayeredGraph, MutationCounts};

use crate::ci_support::skip_on_ci;

/// A commit hook that accepts every change set: change capture on, nothing kept.
struct Accept;

impl CommitHook for Accept {
    fn before_commit(&mut self, _changes: &ChangeSet) -> Result<(), HookError> {
        Ok(())
    }
}

fn props(pairs: &[(&str, ElementProperty)]) -> PropertyMap {
    let mut map = PropertyMap::default();
    for (key, value) in pairs {
        map.insert(*key, value.clone());
    }
    map
}

fn counts(
    vertices_created: u64,
    vertices_deleted: u64,
    edges_created: u64,
    edges_deleted: u64,
    properties_set: u64,
    labels_changed: u64,
) -> MutationCounts {
    let mut counts = MutationCounts::default();
    counts.vertices_created = vertices_created;
    counts.vertices_deleted = vertices_deleted;
    counts.edges_created = edges_created;
    counts.edges_deleted = edges_deleted;
    counts.properties_set = properties_set;
    counts.labels_changed = labels_changed;
    counts
}

/// Writes over the modern graph's elements and new ones in one unit (with a rolled-back and a
/// kept savepoint), answering the counts right before the commit.
fn counted_writes<S: GraphStorage>(s: &mut S) -> MutationCounts {
    let v = |s: &S, id: &str| s.get_vertex_by_id(id).unwrap().expect(id);
    let e = |s: &S, id: &str| s.get_edge_by_id(id).unwrap().expect(id);
    let mark = s.begin_unit().unwrap();
    // Property writes of existing elements: a new value, an identical value, a removal.
    let (vadas, josh, peter) = (v(s, "2"), v(s, "4"), v(s, "6"));
    s.set_vertex_property(vadas, "age".into(), 30.into())
        .unwrap();
    s.set_vertex_property(josh, "name".into(), "josh".into())
        .unwrap();
    s.drop_vertex_property("age", peter).unwrap();
    let knows_josh = e(s, "2");
    s.set_edge_property(knows_josh, "weight".into(), 0.5.into())
        .unwrap();
    // Labels.
    let marko = v(s, "1");
    assert!(s.add_vertex_label(marko, "admin".into()).unwrap());
    let knows_vadas = e(s, "0");
    assert!(s.set_edge_label(knows_vadas, "likes".into()).unwrap());
    // Drops: josh with his three edges (2, 3, 4), the edge 5 (peter to lop).
    s.drop_vertex(josh).unwrap();
    let peter_lop = e(s, "5");
    s.drop_edge(peter_lop).unwrap();
    // A savepoint that is rolled back counts nothing.
    let undone = s.begin_unit().unwrap();
    let lop = v(s, "3");
    s.drop_vertex(lop).unwrap();
    s.insert_vertex(Some("gone".into()), vec!["x".into()], props(&[]))
        .unwrap();
    s.rollback_unit(undone, &RollbackReason::failed(&"savepoint"))
        .unwrap();
    // A kept savepoint: a new vertex with an edge to marko, both dropped again; ripple dropped
    // and created again with its exact state (a layer restores its base element).
    let kept = s.begin_unit().unwrap();
    let n = s
        .insert_vertex(
            Some("n1".into()),
            vec!["x".into()],
            props(&[("k", 1.into())]),
        )
        .unwrap();
    let marko = v(s, "1");
    s.insert_edge(
        Some("n1-1".into()),
        Some("to".into()),
        n,
        marko,
        PropertyMap::default(),
    )
    .unwrap();
    s.drop_vertex(n).unwrap();
    let ripple = v(s, "5");
    s.drop_vertex(ripple).unwrap();
    s.insert_vertex(
        Some("5".into()),
        vec!["software".into()],
        props(&[("name", "ripple".into()), ("lang", "java".into())]),
    )
    .unwrap();
    s.commit_unit(kept).unwrap();
    let counted = s
        .unit_mutation_counts(mark)
        .unwrap()
        .expect("the storage counts");
    s.commit_unit(mark).unwrap();
    counted
}

#[test]
fn a_layer_counts_like_a_traversal_graph() {
    let mut plain = TraversalGraph::tinkerpop_modern();
    let mut layer = LayeredGraph::over(Arc::new(TraversalGraph::tinkerpop_modern())).unwrap();
    let expected = counts(2, 3, 1, 5, 4, 2);
    assert_eq!(counted_writes(&mut plain), expected);
    assert_eq!(counted_writes(&mut layer), expected);
    // A layer over an empty base holding the modern graph in its delta counts the same.
    let mut delta = LayeredGraph::default();
    let mark = delta.begin_unit().unwrap();
    let modern = TraversalGraph::tinkerpop_modern();
    for v in modern.vertices().unwrap() {
        delta
            .insert_vertex(
                modern.vertex_id(v).unwrap().map(Into::into),
                modern.vertex_labels(v).unwrap().to_vec(),
                modern
                    .vertex_properties(v)
                    .unwrap()
                    .cloned()
                    .unwrap_or_default(),
            )
            .unwrap();
    }
    for e in modern.edges().unwrap() {
        let (from, to) = modern.edge_endpoints(e).unwrap().unwrap();
        let from = modern.vertex_id(from).unwrap().unwrap();
        let to = modern.vertex_id(to).unwrap().unwrap();
        let (from, to) = (
            delta.get_vertex_by_id(&from).unwrap().unwrap(),
            delta.get_vertex_by_id(&to).unwrap().unwrap(),
        );
        delta
            .insert_edge(
                modern.edge_id(e).unwrap().map(Into::into),
                modern.edge_label(e).unwrap().map(Into::into),
                from,
                to,
                modern
                    .edge_properties(e)
                    .unwrap()
                    .cloned()
                    .unwrap_or_default(),
            )
            .unwrap();
    }
    assert_eq!(
        delta.unit_mutation_counts(mark).unwrap(),
        Some(counts(6, 0, 6, 0, 0, 0)),
        "creations only: their properties are part of them"
    );
    delta.commit_unit(mark).unwrap();
    assert_eq!(counted_writes(&mut delta), expected);
}

#[test]
fn outside_a_unit_nothing_is_counted() {
    let mut graph = TraversalGraph::tinkerpop_modern();
    let mark = graph.begin_unit().unwrap();
    GraphTraversalSource::new(&mut graph)
        .add_v("person")
        .next()
        .unwrap();
    graph.commit_unit(mark).unwrap();
    assert_eq!(
        graph.unit_mutation_counts(mark).unwrap(),
        Some(MutationCounts::NONE)
    );
}

#[test]
fn traversal_steps_are_counted() {
    let mut graph = TraversalGraph::tinkerpop_modern();
    let mark = graph.begin_unit().unwrap();
    // A property given with the creation is part of it.
    GraphTraversalSource::new(&mut graph)
        .add_v("person")
        .property("name", "ann")
        .next()
        .unwrap();
    GraphTraversalSource::new(&mut graph)
        .v(None)
        .has("name", "marko")
        .property("age", 30)
        .iterate()
        .unwrap();
    GraphTraversalSource::new(&mut graph)
        .v(None)
        .has("name", "vadas")
        .drop()
        .iterate()
        .unwrap();
    assert_eq!(
        graph.unit_mutation_counts(mark).unwrap(),
        Some(counts(1, 1, 0, 1, 1, 0)),
        "vadas had one edge (0)"
    );
    graph.commit_unit(mark).unwrap();
}

#[test]
fn a_shared_graph_counts_the_unit_its_thread_holds() {
    let graph = Graph::new(TraversalGraph::tinkerpop_modern());
    assert!(matches!(
        graph.unit_mutation_counts(Default::default()),
        Err(GraphError::UnitNotHeld { .. })
    ));
    let mark = graph.begin_unit().unwrap();
    assert_eq!(
        graph.unit_mutation_counts(mark).unwrap(),
        Some(MutationCounts::NONE),
        "a unit that has not written counts nothing"
    );
    GraphTraversalSource::new(&mut *graph.write())
        .add_v("person")
        .next()
        .unwrap();
    let inner = graph.begin_unit().unwrap();
    GraphTraversalSource::new(&mut *graph.write())
        .v(None)
        .has("name", "marko")
        .drop()
        .iterate()
        .unwrap();
    assert_eq!(
        graph.unit_mutation_counts(inner).unwrap(),
        Some(counts(0, 1, 0, 3, 0, 0))
    );
    graph
        .rollback_unit(inner, &RollbackReason::failed(&"savepoint"))
        .unwrap();
    assert_eq!(
        graph.unit_mutation_counts(mark).unwrap(),
        Some(counts(1, 0, 0, 0, 0, 0))
    );
    graph.commit_unit(mark).unwrap();
}

/// The counts cost one walk of the undo log at the commit, nothing per write: on a unit of 1M
/// property writes the walk is small next to what the unit costs (its writes and its commit),
/// with and without change capture (a Store's journal derives the change set at the commit),
/// and next to a capturing commit.
/// Prints the numbers (`--nocapture`).
#[test]
fn counting_a_million_changes_costs_little_next_to_their_commit() {
    use std::time::{Duration, Instant};
    if skip_on_ci("timing") {
        return;
    }
    const VERTICES: usize = 100_000;
    const WRITES: usize = 10;
    let keys: Vec<CompactString> = (0..WRITES).map(|k| format!("k{k}").into()).collect();
    // One unit of 1M property writes: (writes, counts walk, commit) of it; no walk unless
    // `count`.
    let unit = |graph: &mut TraversalGraph, round: i64, count: bool| {
        let started = Instant::now();
        let mark = graph.begin_unit().unwrap();
        for i in 0..VERTICES {
            let v = graph.get_vertex_by_id(&i.to_string()).unwrap().unwrap();
            for key in &keys {
                graph
                    .set_vertex_property(v, key.clone(), round.into())
                    .unwrap();
            }
        }
        let writes = started.elapsed();
        let started = Instant::now();
        if count {
            let counts = graph.unit_mutation_counts(mark).unwrap().unwrap();
            assert_eq!(counts.properties_set, (VERTICES * WRITES) as u64);
        }
        let walk = started.elapsed();
        let started = Instant::now();
        graph.commit_unit(mark).unwrap();
        (writes, walk, started.elapsed())
    };
    let median = |mut times: Vec<Duration>| {
        times.sort();
        times[times.len() / 2]
    };
    for capture in [false, true] {
        let mut graph = TraversalGraph::new();
        for i in 0..VERTICES {
            graph
                .insert_vertex(Some(i.to_string().into()), vec!["n".into()], props(&[]))
                .unwrap();
        }
        if capture {
            graph.register_commit_hook(Box::new(Accept)).unwrap();
        }
        let (mut writes, mut walks, mut plain, mut counted) = (vec![], vec![], vec![], vec![]);
        for round in 0..3 {
            let (w, _, commit) = unit(&mut graph, round * 2, false);
            writes.push(w);
            plain.push(commit);
            let (w, walk, commit) = unit(&mut graph, round * 2 + 1, true);
            writes.push(w);
            walks.push(walk);
            counted.push(walk + commit);
        }
        let (writes, walk, plain, counted) = (
            median(writes),
            median(walks),
            median(plain),
            median(counted),
        );
        println!(
            "1M-change unit (change capture {capture}): writes {writes:?}, commit {plain:?}, \
             counts walk {walk:?}, counts + commit {counted:?}; the walk is {:.1} % of the \
             commit, {:.2} % of the unit",
            100.0 * walk.as_secs_f64() / plain.as_secs_f64(),
            100.0 * walk.as_secs_f64() / (writes + plain).as_secs_f64()
        );
        // Measured (release, 2026-12-06): the walk is ~2 ms, ~5 % of the unit without capture
        // (a bare commit only frees the log: about as long as the walk, both bound by memory
        // bandwidth) and ~2 % of the commit with capture.
        assert!(
            walk.as_secs_f64() < 0.10 * (writes + plain).as_secs_f64(),
            "the counts walk ({walk:?}) is not small next to the unit ({writes:?} + {plain:?})"
        );
        if capture {
            assert!(
                walk.as_secs_f64() < 0.10 * plain.as_secs_f64(),
                "the counts walk ({walk:?}) is not small next to a capturing commit ({plain:?})"
            );
        }
    }
}
