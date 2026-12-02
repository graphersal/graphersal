//! A store whose WAL holds commits after its newest snapshot: the export (`store export`,
//! `Store::export_packed`) writes its LATEST state, the newest snapshot with those commits
//! merged in (format spec 8, 12.3), and the fork (`store fork`) writes the state at its target
//! with the same merge, without loading the graph: the untouched segments are copied with the
//! new lineage in their headers (format spec 7.1), the rest is encoded. The oracle of both is a
//! load of the snapshot with the WAL replayed (`Store::open_read_only`).
#![cfg(all(feature = "persist", feature = "script"))]

use std::sync::Arc;

use graphersal::blob::BlobCopy;
use graphersal::persist::{
    self, Codec, MemDir, PersistError, ReadOptions, RecoveryTarget, RollbackMode, Store, StoreDir,
    StoreFailure, StoreOptions,
};
use graphersal::prelude::*;
use graphersal::storage::{LayerBase, LayeredGraph, PersistentStorage};

use crate::merge_checkpoint_tests::{Rng, exact, fake_data, history, oracle, shared, small};

/// A store of `people` fake people with a snapshot, then `rounds` mutations of every kind in
/// its WAL (no checkpoint after them).
fn store_with_tail(seed: u64, people: usize, rounds: usize) -> (MemDir, Store, StoreOptions) {
    let (options, _) = small(Codec::Lz4);
    let dir = MemDir::new();
    let store = Store::create(&dir, options.clone()).unwrap();
    fake_data(store.graph(), seed, people);
    store.checkpoint(None).unwrap();
    history(store.graph(), &mut Rng(seed), rounds, 0);
    (dir, store, options)
}

/// The state at `target` of the store in `dir`: its snapshot loaded and the WAL replayed.
fn state_at(dir: &Arc<dyn StoreDir>, target: RecoveryTarget) -> TraversalGraph {
    Store::open_read_only(dir, target).unwrap().graph
}

/// [`exact`] without its first line (the lineage id, position and time).
fn content(graph: &TraversalGraph) -> Vec<String> {
    exact(graph).split_off(1)
}

fn read_packed(packed: &[u8]) -> TraversalGraph {
    persist::read_snapshot(packed, &ReadOptions::new()).unwrap()
}

#[track_caller]
fn assert_cause<T: std::fmt::Debug>(result: Result<T, PersistError>, cause: StoreFailure) {
    match result {
        Err(PersistError::Store { cause: found, .. }) => assert_eq!(found, cause),
        other => panic!("expected a {cause:?} refusal, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------------------------

/// The closed and the open store export their latest state, not the newest snapshot alone:
/// every mutation kind of the WAL is in the file, and the file makes a store that verifies.
#[test]
fn an_export_carries_the_commits_after_the_newest_snapshot() {
    for seed in [1, 2, 3] {
        let (dir, store, options) = store_with_tail(seed, 30, 40);
        let snapshot = store.snapshots().unwrap().pop().unwrap().commit_seq;
        let latest = store.graph().read().last_commit_seq();
        assert!(latest > snapshot, "seed {seed}: the WAL holds commits");

        // The open store: its durable state.
        let mut live = Vec::new();
        let info = store.export_packed(None, &mut live).unwrap();
        assert_eq!(info.commit_seq, latest, "seed {seed}");
        assert_eq!(
            exact(&read_packed(&live)),
            exact(&store.graph().read()),
            "seed {seed}: the open store's export"
        );
        store.close().unwrap();

        // The closed store, read without a lock.
        let mut closed = Vec::new();
        let info = Store::export_packed_dir(&dir, None, &mut closed).unwrap();
        assert_eq!(info.commit_seq, latest);
        let expected = exact(&oracle(&shared(&dir)));
        assert_eq!(
            exact(&read_packed(&closed)),
            expected,
            "seed {seed}: closed"
        );

        // The file makes a store holding that state, which verifies.
        let copy = MemDir::new();
        let created = Store::create_from_packed(&copy, closed.as_slice(), options).unwrap();
        assert!(created.verify().unwrap().is_ok());
        assert_eq!(exact(&created.graph().read()), expected, "seed {seed}");
        created.close().unwrap();

        // The newest snapshot by its commit is still the snapshot alone.
        let mut alone = Vec::new();
        Store::export_packed_dir(&dir, Some(snapshot), &mut alone).unwrap();
        assert_eq!(read_packed(&alone).last_commit_seq(), snapshot);
    }
}

/// Nothing after the newest snapshot: the export is that snapshot's bytes, as before.
#[test]
fn an_export_without_commits_after_the_snapshot_copies_it() {
    let (dir, store, _) = store_with_tail(4, 20, 10);
    let at = store.checkpoint(None).unwrap().commit_seq;
    store.close().unwrap();
    let mut latest = Vec::new();
    Store::export_packed_dir(&dir, None, &mut latest).unwrap();
    let mut by_commit = Vec::new();
    Store::export_packed_dir(&dir, Some(at), &mut by_commit).unwrap();
    assert_eq!(latest, by_commit);
}

/// After a rollback the newest snapshot is of the ancestor lineage and the WAL continues in the
/// new one: the export is of the new lineage, every segment rewritten.
#[test]
fn an_export_after_a_rollback_is_of_the_new_lineage() {
    let (dir, store, _) = store_with_tail(5, 30, 10);
    store.checkpoint(None).unwrap();
    let target = store.graph().read().last_commit_seq();
    history(store.graph(), &mut Rng(55), 10, 100);
    let rolled = store
        .rollback_to(RecoveryTarget::CommitSeq(target), RollbackMode::Move)
        .unwrap();
    history(store.graph(), &mut Rng(56), 10, 200);
    let mut packed = Vec::new();
    store.export_packed(None, &mut packed).unwrap();
    let exported = read_packed(&packed);
    assert_eq!(exported.graph_id(), rolled.graph_id);
    assert_eq!(exact(&exported), exact(&store.graph().read()));
    store.close().unwrap();
    assert_eq!(exact(&exported), exact(&oracle(&shared(&dir))));
}

/// A blob referenced only by a commit in the WAL travels with the export (and stays out with
/// `BlobCopy::Exclude`).
#[test]
fn an_export_carries_a_blob_referenced_after_the_snapshot() {
    use crate::blob_store_tests::{define, new_store, write};
    let (_dir, store) = new_store();
    let a = write(&store, b"blob in the snapshot").blob().clone();
    define(&store, "a", &[&a]);
    store.checkpoint(None).unwrap();
    let b = write(&store, b"blob in the wal").blob().clone();
    define(&store, "b", &[&b]);

    let mut packed = Vec::new();
    store.export_packed(None, &mut packed).unwrap();
    let copy = MemDir::new();
    let created = Store::create_from_packed(&copy, packed.as_slice(), StoreOptions::new()).unwrap();
    for blob in [&a, &b] {
        assert_eq!(created.read_blob(blob).unwrap().len() as u64, blob.length());
    }
    assert!(created.verify().unwrap().is_ok());
    created.close().unwrap();

    let mut without = Vec::new();
    store
        .export_packed_with(None, &mut without, BlobCopy::Exclude)
        .unwrap();
    assert!(without.len() < packed.len());
    assert_eq!(
        exact(&read_packed(&without)),
        exact(&read_packed(&packed)),
        "the same graph"
    );
}

/// A layer store's commits after its newest snapshot are merged only over its base: the export
/// refuses (open and closed) rather than leave them out, and exports again after a checkpoint.
#[test]
fn a_layer_store_with_commits_after_its_snapshot_refuses_the_export() {
    use crate::layered_persist_tests::{base, history as layer_history, unit};
    let base = LayerBase::new(base()).with_name("test base");
    let dir = MemDir::new();
    let options = StoreOptions::new().with_checkpoint_after_bytes(0);
    let store = Store::<LayeredGraph>::create_layer(&dir, &base, options).unwrap();
    let mut nothing = Vec::new();
    store.export_packed(None, &mut nothing).unwrap();
    for writes in layer_history().into_iter().take(3) {
        let mut graph = store.graph().write();
        unit(&mut graph, |l| writes(l));
    }
    let mut refused = Vec::new();
    assert_cause(
        store.export_packed(None, &mut refused),
        StoreFailure::LayerStore,
    );
    let at = store.checkpoint(None).unwrap().commit_seq;
    let mut packed = Vec::new();
    assert_eq!(
        store.export_packed(None, &mut packed).unwrap().commit_seq,
        at
    );
    for writes in layer_history().into_iter().skip(3).take(2) {
        let mut graph = store.graph().write();
        unit(&mut graph, |l| writes(l));
    }
    store.close().unwrap();
    let mut closed = Vec::new();
    assert_cause(
        Store::export_packed_dir(&dir, None, &mut closed),
        StoreFailure::LayerStore,
    );
}

// ---------------------------------------------------------------------------------------------
// Fork
// ---------------------------------------------------------------------------------------------

/// The segment files of the newest snapshot of the store in `dir`: `(name, bytes)`.
fn newest_segments(dir: &MemDir) -> Vec<(String, Vec<u8>)> {
    let names = dir.file_names();
    let newest = names
        .iter()
        .filter_map(|name| name.strip_prefix("snapshots/"))
        .filter_map(|rest| rest.split_once('/').map(|(seq, _)| seq))
        .filter(|seq| seq.bytes().all(|b| b.is_ascii_digit()))
        .max()
        .unwrap()
        .to_string();
    names
        .into_iter()
        .filter(|name| name.starts_with(&format!("snapshots/{newest}/")) && name.ends_with(".seg"))
        .map(|name| {
            let bytes = dir.file(&name).unwrap();
            (name, bytes)
        })
        .collect()
}

/// A fork at the latest position holds the source's state under a new lineage whose parent is
/// the source's; the segments the WAL did not touch are the source's bytes with only the
/// lineage id (and the header's CRC) changed.
#[test]
fn a_fork_copies_untouched_segments_under_the_new_lineage() {
    let (options, _) = small(Codec::Lz4);
    let dir = MemDir::new();
    let store = Store::create(&dir, options.clone()).unwrap();
    fake_data(store.graph(), 7, 80);
    store.checkpoint(None).unwrap();
    // A few commits: most segments stay untouched.
    let graph = store.graph().clone();
    crate::merge_checkpoint_tests::run(
        &graph,
        r#"g.add_v("person").property(T.id, "zz-new").iterate();
           g.v("p0").property("touched", true).iterate();"#,
    );
    let source_id = store.graph().read().graph_id();
    store.close().unwrap();

    let fork = MemDir::new();
    let report = Store::fork_dir(&dir, RecoveryTarget::Latest, &fork).unwrap();
    let expected = oracle(&shared(&dir));
    assert_eq!(report.snapshot.commit_seq, expected.last_commit_seq());
    assert_eq!(report.snapshot.parent_graph_id, source_id);
    assert_ne!(report.snapshot.graph_id, source_id);
    let forked = Store::open(&fork, options).unwrap();
    assert!(forked.verify().unwrap().is_ok());
    assert_eq!(content(&forked.graph().read()), content(&expected));
    assert_eq!(forked.graph().read().graph_id(), report.snapshot.graph_id);
    forked.close().unwrap();

    let source = newest_segments(&dir);
    let copied = newest_segments(&fork)
        .into_iter()
        .filter(|(_, bytes)| {
            source
                .iter()
                .any(|(_, s)| s.len() == bytes.len() && s[64..] == bytes[64..])
        })
        .inspect(|(name, bytes)| {
            assert_eq!(
                bytes[16..32],
                report.snapshot.graph_id.to_be_bytes(),
                "{name}: the copy names the new lineage"
            );
        })
        .count();
    assert!(
        copied > 1 && copied < source.len(),
        "untouched segments copied ({copied} of {})",
        source.len()
    );
}

/// Every target a fork takes (a commit between snapshots, a mark, the latest of a WAL over many
/// commits, an incremental newest snapshot, the ancestor lineage after a rollback) gives the
/// state the oracle loads there; the fork verifies and goes on committing.
#[test]
fn a_fork_at_every_target_is_the_state_there() {
    let (dir, store, options) = store_with_tail(8, 40, 15);
    // An incremental snapshot (a merge checkpoint referencing its twins), then more history.
    store.checkpoint(None).unwrap();
    history(store.graph(), &mut Rng(81), 15, 100);
    store.checkpoint(None).unwrap();
    history(store.graph(), &mut Rng(82), 10, 200);
    let middle = store.graph().read().last_commit_seq();
    store.mark("here").unwrap();
    history(store.graph(), &mut Rng(83), 10, 300);
    store.close().unwrap();
    let source = shared(&dir);
    let targets = [
        RecoveryTarget::Latest,
        RecoveryTarget::CommitSeq(middle),
        RecoveryTarget::Mark("here".into()),
        RecoveryTarget::CommitSeq(middle - 3),
    ];
    for target in targets {
        let fork = MemDir::new();
        let report = Store::fork_dir(&dir, target.clone(), &fork).unwrap();
        let expected = state_at(&source, target.clone());
        assert_eq!(
            report.snapshot.commit_seq,
            expected.last_commit_seq(),
            "{target}"
        );
        assert_eq!(
            report.snapshot.parent_graph_id,
            expected.graph_id(),
            "{target}"
        );
        assert!(report.marks_not_carried.len() <= 1, "{target}");
        let forked = Store::open(&fork, options.clone()).unwrap();
        assert!(forked.verify().unwrap().is_ok(), "{target}");
        assert_eq!(
            content(&forked.graph().read()),
            content(&expected),
            "{target}"
        );
        assert!(
            forked.marks().unwrap().is_empty(),
            "{target}: no mark carried"
        );
        history(forked.graph(), &mut Rng(84), 5, 400);
        forked.checkpoint(None).unwrap();
        assert!(forked.verify().unwrap().is_ok(), "{target}: after commits");
        forked.close().unwrap();
    }

    // After a rollback: the newest snapshot is of the ancestor lineage.
    let store = Store::open(&dir, options.clone()).unwrap();
    let back = store.snapshots().unwrap()[1].commit_seq;
    store
        .rollback_to(RecoveryTarget::CommitSeq(back + 2), RollbackMode::Move)
        .unwrap();
    history(store.graph(), &mut Rng(85), 6, 500);
    let fork = MemDir::new();
    let report = store.fork(RecoveryTarget::Latest, &fork).unwrap();
    assert_eq!(
        report.snapshot.parent_graph_id,
        store.graph().read().graph_id()
    );
    let expected = content(&store.graph().read());
    store.close().unwrap();
    let forked = Store::open(&fork, options).unwrap();
    assert!(forked.verify().unwrap().is_ok());
    assert_eq!(content(&forked.graph().read()), expected);
    forked.close().unwrap();
}
