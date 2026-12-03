//! Differential test of change capture: random write workloads (property writes and removals,
//! jpath writes, compressed and coded properties, labels, added and dropped elements, stubs,
//! catalog changes, savepoints rolled back and committed) inside one unit; at random points the
//! mutations `derive_mutations_since` derives from every open mark must equal those of the
//! former derivation (`capture_reference.rs`, which restores whole maps), including the key
//! order of the property maps a mutation carries; and the change set a commit hook receives must
//! equal the reference derived right before the commit, and so must its WAL record, byte for byte
//! (feature `persist`).

use std::sync::{Arc, Mutex};

use compact_str::CompactString;

use crate::graph::change::{ChangeSet, Mutation};
use crate::graph::compression::Codec;
use crate::graph::hooks::{CommitHook, HookError, RollbackReason};
use crate::graph::schema::ElementKind;
use crate::graph::storage::UnitMark;
use crate::graph::undo::{OldValue, UndoEntry, mark_position};
use crate::graph::{CompressionDefinition, Definition, GraphStorage, TraversalGraph};
use crate::value::{ElementProperty, JsonPath, PropertyMap};

/// A small deterministic generator (xorshift64*), so a failing seed replays.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<'s, T>(&mut self, items: &'s [T]) -> &'s T {
        &items[self.below(items.len())]
    }
}

const VERTEX_LABELS: [&str; 3] = ["p", "q", "r"];
const EDGE_LABELS: [&str; 2] = ["rel", "knows"];
const KEYS: [&str; 6] = ["age", "name", "text", "kind", "doc", "x"];
const PATHS: [&str; 4] = ["doc.a", "doc.b.c", "doc.b.d", "text.z"];

fn long_text(rng: &mut Rng) -> String {
    format!(
        "{} the quick brown fox jumps over the lazy dog, the quick brown fox jumps again {}",
        rng.below(5),
        rng.below(3)
    )
}

fn value(rng: &mut Rng) -> ElementProperty {
    match rng.below(6) {
        0 => ElementProperty::from(rng.below(100) as i64),
        1 => ElementProperty::from(format!("s{}", rng.below(4))),
        2 | 3 => ElementProperty::from(long_text(rng)),
        4 => ElementProperty::Object(Box::new(
            [
                ("a", ElementProperty::from(rng.below(10) as i64)),
                (
                    "b",
                    ElementProperty::Object(Box::new(
                        [("c", ElementProperty::from(long_text(rng)))]
                            .into_iter()
                            .collect(),
                    )),
                ),
            ]
            .into_iter()
            .collect(),
        )),
        _ => ElementProperty::from(rng.below(3) == 0),
    }
}

fn properties(rng: &mut Rng) -> PropertyMap {
    let mut map = PropertyMap::default();
    // Mostly the same keys in the same order, so the stored maps share shapes.
    let keys: &[&str] = if rng.chance(70) {
        &["age", "name", "text", "kind"]
    } else {
        &KEYS
    };
    for key in keys {
        if rng.chance(85) {
            map.insert(CompactString::from(*key), value(rng));
        }
    }
    map
}

fn labels(rng: &mut Rng) -> Vec<CompactString> {
    let mut labels = vec![CompactString::from(*rng.pick(&VERTEX_LABELS))];
    if rng.chance(20) {
        let second = CompactString::from(*rng.pick(&VERTEX_LABELS));
        if !labels.contains(&second) {
            labels.push(second);
        }
    }
    labels
}

fn compression_rules() -> Vec<Definition> {
    let lz4 = |element, label: &str, path: &str| {
        CompressionDefinition::new(element, label, path)
            .unwrap()
            .with_min_bytes(16)
    };
    let dedup = |element, label: &str, path: &str| {
        CompressionDefinition::new(element, label, path)
            .unwrap()
            .with_codec(Codec::Dedup)
    };
    vec![
        Definition::compression("p_text", lz4(ElementKind::Vertex, "p", "text")),
        Definition::compression("q_doc", lz4(ElementKind::Vertex, "q", "doc.b.c")),
        Definition::compression("p_kind", dedup(ElementKind::Vertex, "p", "kind")),
        Definition::compression("q_name", dedup(ElementKind::Vertex, "q", "name")),
        Definition::compression("rel_w", dedup(ElementKind::Edge, "rel", "kind")),
        Definition::compression("knows_text", lz4(ElementKind::Edge, "knows", "text")),
    ]
}

/// The graph every seed starts from: vertices `v0..`, edges `e0..` (some without properties).
fn base_graph(rng: &mut Rng) -> TraversalGraph {
    let mut graph = TraversalGraph::default();
    graph.set_definitions(compression_rules()).unwrap();
    for i in 0..24 {
        let props = properties(rng);
        let labels = labels(rng);
        graph
            .insert_vertex(Some(format!("v{i}").into()), labels, props)
            .unwrap();
    }
    for i in 0..40 {
        let from = graph
            .index
            .get_node(&graph.graph, &format!("v{}", rng.below(24)))
            .unwrap();
        let to = graph
            .index
            .get_node(&graph.graph, &format!("v{}", rng.below(24)))
            .unwrap();
        let props = if rng.chance(25) {
            PropertyMap::default()
        } else {
            properties(rng)
        };
        let label = CompactString::from(*rng.pick(&EDGE_LABELS));
        graph
            .insert_edge(Some(format!("e{i}").into()), Some(label), from, to, props)
            .unwrap();
    }
    graph
}

/// What the workloads exercised, so the test fails if it stops comparing something.
#[derive(Default, Debug)]
struct Coverage {
    comparisons: usize,
    mutations: usize,
    kinds: std::collections::BTreeMap<&'static str, usize>,
    coded_old_values: usize,
    compressed_old_values: usize,
    savepoint_rollbacks: usize,
    hook_change_sets: usize,
    #[cfg(feature = "persist")]
    wal_records: usize,
}

fn kind(mutation: &Mutation) -> &'static str {
    match mutation {
        Mutation::AddVertex { .. } => "AddVertex",
        Mutation::AddEdge { .. } => "AddEdge",
        Mutation::DropVertex { .. } => "DropVertex",
        Mutation::DropEdge { .. } => "DropEdge",
        Mutation::SetProperty { before: None, .. } => "SetProperty(new)",
        Mutation::SetProperty {
            before: Some(_), ..
        } => "SetProperty(replace)",
        Mutation::RemoveProperty { .. } => "RemoveProperty",
        Mutation::AddLabel { .. } => "AddLabel",
        Mutation::RemoveLabel { .. } => "RemoveLabel",
        Mutation::SetEdgeLabel { .. } => "SetEdgeLabel",
        Mutation::SetSchema { .. } => "SetSchema",
        Mutation::SetDefinition { .. } => "SetDefinition",
    }
}

/// The key order of every property map a mutation carries (`PropertyMap` equality ignores it).
fn key_orders(mutations: &[Mutation]) -> Vec<Vec<String>> {
    let keys = |map: &PropertyMap| map.keys().map(|k| k.to_string()).collect::<Vec<_>>();
    mutations
        .iter()
        .filter_map(|mutation| match mutation {
            Mutation::AddVertex { properties, .. } | Mutation::AddEdge { properties, .. } => {
                Some(keys(properties))
            }
            Mutation::DropVertex { before, .. } => Some(keys(&before.properties)),
            Mutation::DropEdge { before, .. } => Some(keys(&before.properties)),
            _ => None,
        })
        .collect()
}

/// Compares both derivations from every open mark (and from 0).
fn compare(graph: &TraversalGraph, marks: &[UnitMark], seed: u64, coverage: &mut Coverage) {
    let mut froms: Vec<usize> = marks.iter().map(|mark| mark_position(*mark)).collect();
    froms.push(0);
    for from in froms {
        let derived = graph.derive_mutations_since(from);
        let reference = graph.derive_mutations_since_reference(from);
        assert_eq!(derived, reference, "seed {seed}, from {from}");
        assert_eq!(
            key_orders(&derived),
            key_orders(&reference),
            "key order, seed {seed}, from {from}"
        );
        coverage.comparisons += 1;
        if from == 0 {
            coverage.mutations += derived.len();
            for mutation in &derived {
                *coverage.kinds.entry(kind(mutation)).or_default() += 1;
            }
        }
    }
    for entry in graph.undo.entries() {
        if let UndoEntry::VertexProperty { old, .. } | UndoEntry::EdgeProperty { old, .. } = entry {
            match old {
                Some((_, OldValue::Coded(_))) => coverage.coded_old_values += 1,
                Some((_, OldValue::Plain(value))) if value.holds_compressed() => {
                    coverage.compressed_old_values += 1
                }
                _ => {}
            }
        }
    }
}

fn vertex(
    graph: &TraversalGraph,
    rng: &mut Rng,
    added: &[String],
) -> Option<crate::graph::VertexHandle> {
    let id = if !added.is_empty() && rng.chance(30) {
        rng.pick(added).clone()
    } else {
        format!("v{}", rng.below(24))
    };
    graph.index.get_node(&graph.graph, &id)
}

fn edge(
    graph: &TraversalGraph,
    rng: &mut Rng,
    added: &[String],
) -> Option<crate::graph::EdgeHandle> {
    let id = if !added.is_empty() && rng.chance(30) {
        rng.pick(added).clone()
    } else {
        format!("e{}", rng.below(40))
    };
    graph.index.get_edge(&graph.graph, &id)
}

/// One random write (errors are fine: the write then changed nothing).
#[allow(clippy::too_many_lines)]
fn write(
    graph: &mut TraversalGraph,
    rng: &mut Rng,
    step: usize,
    added_vertices: &mut Vec<String>,
    added_edges: &mut Vec<String>,
) {
    let path = |rng: &mut Rng| -> JsonPath { rng.pick(&PATHS).parse().unwrap() };
    match rng.below(20) {
        0..=4 => {
            if let Some(v) = vertex(graph, rng, added_vertices) {
                let key = CompactString::from(*rng.pick(&KEYS));
                let _ = graph.set_vertex_property(v, key, value(rng));
            }
        }
        5 => {
            if let Some(v) = vertex(graph, rng, added_vertices) {
                let _ = graph.set_vertex_property_path(v, &path(rng), value(rng));
            }
        }
        6 => {
            if let Some(v) = vertex(graph, rng, added_vertices) {
                if rng.chance(50) {
                    let _ = graph.drop_vertex_property(rng.pick(&KEYS), v);
                } else {
                    let _ = graph.remove_vertex_property_path(v, &path(rng));
                }
            }
        }
        7 | 8 => {
            if let Some(e) = edge(graph, rng, added_edges) {
                let key = CompactString::from(*rng.pick(&KEYS));
                match rng.below(4) {
                    0 => {
                        let _ = graph.drop_edge_property(&key, e);
                    }
                    1 => {
                        let _ = graph.set_edge_property_path(e, &path(rng), value(rng));
                    }
                    2 => {
                        let _ = graph.remove_edge_property_path(e, &path(rng));
                    }
                    _ => {
                        let _ = graph.set_edge_property(e, key, value(rng));
                    }
                }
            }
        }
        9 => {
            if let Some(v) = vertex(graph, rng, added_vertices) {
                let label = *rng.pick(&VERTEX_LABELS);
                if rng.chance(50) {
                    let _ = graph.add_vertex_label(v, label.into());
                } else {
                    let _ = graph.remove_vertex_label(v, label);
                }
            }
        }
        10 => {
            if let Some(e) = edge(graph, rng, added_edges) {
                let _ = graph.set_edge_label(e, (*rng.pick(&EDGE_LABELS)).into());
            }
        }
        11 | 12 => {
            let id = format!("n{step}");
            let labels = labels(rng);
            let props = properties(rng);
            if graph
                .insert_vertex(Some(id.clone().into()), labels, props)
                .is_ok()
            {
                added_vertices.push(id);
            }
        }
        13 | 14 => {
            let from = vertex(graph, rng, added_vertices);
            let to = vertex(graph, rng, added_vertices);
            if let (Some(from), Some(to)) = (from, to) {
                let id = format!("m{step}");
                let props = if rng.chance(30) {
                    PropertyMap::default()
                } else {
                    properties(rng)
                };
                let label = CompactString::from(*rng.pick(&EDGE_LABELS));
                if graph
                    .insert_edge(Some(id.clone().into()), Some(label), from, to, props)
                    .is_ok()
                {
                    added_edges.push(id);
                }
            }
        }
        15 => {
            if let Some(v) = vertex(graph, rng, added_vertices) {
                let _ = graph.drop_vertex(v);
            }
        }
        16 => {
            if let Some(e) = edge(graph, rng, added_edges) {
                let _ = graph.drop_edge(e);
            }
        }
        17 => {
            // A stub, an edge to it, writes on it, then its completion.
            let id = format!("s{step}");
            let Ok(stub) = graph.insert_vertex_stub(id.clone().into()) else {
                return;
            };
            added_vertices.push(id);
            if let Some(other) = vertex(graph, rng, added_vertices)
                && rng.chance(50)
            {
                let _ = graph.insert_edge(
                    Some(format!("se{step}").into()),
                    Some("rel".into()),
                    other,
                    stub,
                    PropertyMap::default(),
                );
            }
            if rng.chance(60) {
                let labels = labels(rng);
                let props = properties(rng);
                let _ = graph.complete_vertex_stub(stub, labels, props);
            }
        }
        18 => {
            // A catalog change inside the unit (a rule dropped or put back).
            let rules = compression_rules();
            let rule = rng.pick(&rules);
            if rng.chance(50) {
                let _ = graph.remove_definition(rule.kind(), rule.name());
            } else {
                let _ = graph.set_definition(rule.clone());
            }
        }
        _ => {
            // The same property written several times (a chain of restorations).
            if let Some(v) = vertex(graph, rng, added_vertices) {
                for _ in 0..rng.below(4) + 2 {
                    let key = CompactString::from(*rng.pick(&KEYS[..3]));
                    let _ = graph.set_vertex_property(v, key, value(rng));
                }
                if rng.chance(30) {
                    let _ = graph.drop_vertex_property(rng.pick(&KEYS[..3]), v);
                }
            }
        }
    }
}

/// Records the change sets the commits hand to the hooks.
struct Recorder(Arc<Mutex<Vec<ChangeSet>>>);

impl CommitHook for Recorder {
    fn before_commit(&mut self, changes: &ChangeSet) -> Result<(), HookError> {
        if let Ok(mut sets) = self.0.lock() {
            sets.push(changes.clone());
        }
        Ok(())
    }
}

fn run_seed(seed: u64, coverage: &mut Coverage) {
    let mut rng = Rng::new(seed);
    let mut graph = base_graph(&mut rng);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    graph
        .register_commit_hook(Box::new(Recorder(recorded.clone())))
        .unwrap();
    let mut added_vertices = Vec::new();
    let mut added_edges = Vec::new();
    // Two outermost units per seed: the second starts from what the first committed.
    for unit in 0..2 {
        let outer = graph.begin_unit().unwrap();
        let mut savepoints: Vec<UnitMark> = Vec::new();
        let steps = 20 + rng.below(60);
        for step in 0..steps {
            let step = unit * 1000 + step;
            match rng.below(14) {
                0 => savepoints.push(graph.begin_unit().unwrap()),
                1 => {
                    if let Some(mark) = savepoints.pop() {
                        graph.commit_unit(mark).unwrap();
                    }
                }
                2 => {
                    if let Some(mark) = savepoints.pop() {
                        compare(&graph, &savepoints, seed, coverage);
                        graph
                            .rollback_unit(mark, &RollbackReason::failed(&"savepoint"))
                            .unwrap();
                        coverage.savepoint_rollbacks += 1;
                    }
                }
                _ => write(
                    &mut graph,
                    &mut rng,
                    step,
                    &mut added_vertices,
                    &mut added_edges,
                ),
            }
            if rng.chance(10) {
                compare(&graph, &savepoints, seed, coverage);
            }
        }
        compare(&graph, &savepoints, seed, coverage);
        while let Some(mark) = savepoints.pop() {
            graph.commit_unit(mark).unwrap();
        }
        let reference = graph.derive_mutations_since_reference(0);
        let before = recorded.lock().map(|sets| sets.len()).unwrap_or(0);
        graph.commit_unit(outer).unwrap();
        let sets = recorded.lock().unwrap();
        if reference.is_empty() {
            assert_eq!(
                sets.len(),
                before,
                "seed {seed}: an empty unit reached the hook"
            );
        } else {
            let received = sets.last().map(ChangeSet::mutations).unwrap_or_default();
            assert_eq!(received, reference.as_slice(), "hook, seed {seed}");
            assert_eq!(
                key_orders(received),
                key_orders(&reference),
                "hook key order, seed {seed}"
            );
            #[cfg(feature = "persist")]
            if let Some(received) = sets.last() {
                // The WAL record of the commit: byte for byte the reference's.
                let stamp = crate::graph::change::CommitStamp {
                    commit_seq: received.commit_seq(),
                    committed_at: received.committed_at(),
                    node_sequence: received.node_sequence(),
                    edge_sequence: received.edge_sequence(),
                };
                let expected =
                    ChangeSet::new(stamp, received.metadata().clone(), reference.clone());
                let codec = crate::persist::codec::Codec::None;
                assert_eq!(
                    crate::persist::encode_commit(received, codec).unwrap(),
                    crate::persist::encode_commit(&expected, codec).unwrap(),
                    "WAL record, seed {seed}"
                );
                coverage.wal_records += 1;
            }
            coverage.hook_change_sets += 1;
        }
    }
}

#[test]
fn derived_mutations_equal_the_map_restoring_reference() {
    let seeds: u64 = std::env::var("CAPTURE_DIFF_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(400);
    let mut coverage = Coverage::default();
    for seed in 0..seeds {
        run_seed(seed, &mut coverage);
    }
    // The workloads really compare: every mutation kind the walk derives from data and catalog
    // entries occurred, coded and compressed old values went through it, savepoints rolled back.
    for kind in [
        "AddVertex",
        "AddEdge",
        "DropVertex",
        "DropEdge",
        "SetProperty(new)",
        "SetProperty(replace)",
        "RemoveProperty",
        "AddLabel",
        "RemoveLabel",
        "SetEdgeLabel",
        "SetDefinition",
    ] {
        assert!(
            coverage.kinds.get(kind).copied().unwrap_or(0) > 10,
            "{kind} too rare: {coverage:?}"
        );
    }
    assert!(coverage.coded_old_values > 10, "{coverage:?}");
    assert!(coverage.compressed_old_values > 10, "{coverage:?}");
    assert!(coverage.savepoint_rollbacks > 50, "{coverage:?}");
    assert!(coverage.hook_change_sets > seeds as usize, "{coverage:?}");
    assert!(coverage.comparisons > 1000, "{coverage:?}");
    #[cfg(feature = "persist")]
    assert_eq!(
        coverage.wal_records, coverage.hook_change_sets,
        "{coverage:?}"
    );
}

/// A whole-unit `SET` of one property on every vertex (the shape of the slow case): the derived
/// mutations equal the reference.
#[test]
fn set_on_every_vertex_equals_the_reference() {
    let mut rng = Rng::new(7);
    let mut graph = base_graph(&mut rng);
    let mark = graph.begin_unit().unwrap();
    for i in 0..24 {
        let v = graph
            .index
            .get_node(&graph.graph, &format!("v{i}"))
            .unwrap();
        graph
            .set_vertex_property(v, "age".into(), ElementProperty::from(i as i64))
            .unwrap();
    }
    let derived = graph.derive_mutations_since(0);
    assert_eq!(derived.len(), 24);
    assert_eq!(derived, graph.derive_mutations_since_reference(0));
    graph
        .rollback_unit(mark, &RollbackReason::failed(&"savepoint"))
        .unwrap();
}
