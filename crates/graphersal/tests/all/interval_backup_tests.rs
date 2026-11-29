//! Backups of an open Store whose journal syncs at an interval (`Durability::Interval`, issue
//! #45): a backup copies the WAL up to the journal's durable end, which with an interval moves
//! only when a later commit syncs. Every backup form of an open store (full and incremental
//! into a directory, ZIP, the same for a layer store, a store in a file-system directory)
//! syncs the journal first, so the backup holds every commit that returned. With the other
//! durabilities nothing changes (no sync needed: the durable end is the written end).
#![cfg(feature = "persist")]

use std::sync::Arc;
use std::time::Duration;

use graphersal::persist::{
    Durability, FsDir, IntoStoreDir, MemDir, RecoveryTarget, Store, StoreDir, StoreOptions,
};
use graphersal::prelude::*;
use graphersal::storage::{LayerBase, LayeredGraph};

use crate::layered_persist_tests::{base, history, state, unit};
use crate::persist_tests::dump;

/// An interval no test reaches: no commit after the open syncs by itself.
fn hourly() -> StoreOptions {
    StoreOptions::new()
        .with_checkpoint_after_bytes(0)
        .with_durability(Durability::Interval(Duration::from_secs(3600)))
}

fn add_person(store: &Store, name: &str) {
    store
        .graph()
        .write()
        .traversal_mut()
        .add_v("person")
        .property("name", name)
        .to_list()
        .unwrap();
}

/// The latest state of the store in `dir` read from its files: `(commit, dump)`.
fn files_state(dir: &Arc<dyn StoreDir>) -> (u64, Vec<String>) {
    let recovered = Store::open_read_only(dir, RecoveryTarget::Latest).unwrap();
    (recovered.graph.last_commit_seq(), dump(&recovered.graph))
}

/// A store with an hourly journal sync and two commits after its open, which the durable end
/// does not cover yet (the precondition of every test here).
fn store_with_unsynced_commits(dir: impl IntoStoreDir) -> Store {
    let store = Store::create(dir, hourly()).unwrap();
    add_person(&store, "ann");
    add_person(&store, "bob");
    let last = store.graph().read().last_commit_seq();
    assert!(
        store.durable_end().commit_seq < last,
        "the commits must not be durable yet (durable {:?}, last {last})",
        store.durable_end()
    );
    store
}

#[test]
fn a_full_backup_holds_every_commit_that_returned() {
    let store = store_with_unsynced_commits(MemDir::new());
    let last = store.graph().read().last_commit_seq();
    let live = dump(&store.graph().read());
    let backup: Arc<dyn StoreDir> = Arc::new(MemDir::new());
    let report = store.backup(&backup).unwrap();
    assert_eq!(report.commit_seq, last);
    assert_eq!(
        Store::backup_marker_dir(&backup)
            .unwrap()
            .unwrap()
            .commit_seq,
        last
    );
    assert_eq!(files_state(&backup), (last, live.clone()));
    // The backup synced the journal: the durable end now covers the commits.
    assert_eq!(store.durable_end().commit_seq, last);
    // Restored, the backup is the live store with both vertices.
    Store::restore_backup(&backup).unwrap();
    let restored = Store::open(&backup, StoreOptions::new()).unwrap();
    assert_eq!(dump(&restored.graph().read()), live);
}

#[test]
fn an_increment_holds_every_commit_that_returned() {
    let store = store_with_unsynced_commits(MemDir::new());
    let backup: Arc<dyn StoreDir> = Arc::new(MemDir::new());
    store.backup(&backup).unwrap();
    add_person(&store, "cid");
    add_person(&store, "dee");
    let last = store.graph().read().last_commit_seq();
    assert!(store.durable_end().commit_seq < last);
    let report = store.backup(&backup).unwrap();
    assert!(report.incremental);
    assert_eq!(report.commit_seq, last);
    assert_eq!(files_state(&backup), (last, dump(&store.graph().read())));
}

#[test]
fn a_backup_of_a_store_in_a_directory_holds_every_commit_that_returned() {
    let temp = std::env::temp_dir().join(format!(
        "graphersal-interval-backup-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    let store = store_with_unsynced_commits(FsDir::new(temp.join("live")));
    let last = store.graph().read().last_commit_seq();
    let backup: Arc<dyn StoreDir> = Arc::new(FsDir::new(temp.join("backup")));
    assert_eq!(store.backup(&backup).unwrap().commit_seq, last);
    assert_eq!(files_state(&backup), (last, dump(&store.graph().read())));
    drop(store);
    let _ = std::fs::remove_dir_all(&temp);
}

#[cfg(feature = "persist-zip")]
#[test]
fn a_zip_backup_holds_every_commit_that_returned() {
    let store = store_with_unsynced_commits(MemDir::new());
    let last = store.graph().read().last_commit_seq();
    let live = dump(&store.graph().read());
    let mut zip = std::io::Cursor::new(Vec::new());
    let report = store.backup_zip(&mut zip).unwrap();
    assert_eq!(report.commit_seq, last);
    let restored: Arc<dyn StoreDir> = Arc::new(MemDir::new());
    Store::restore_zip(zip.into_inner().as_slice(), &restored).unwrap();
    let opened = Store::open(&restored, StoreOptions::new()).unwrap();
    assert_eq!(opened.graph().read().last_commit_seq(), last);
    assert_eq!(dump(&opened.graph().read()), live);
}

#[test]
fn every_commit_reaches_a_backup_with_the_other_durabilities_too() {
    for durability in [Durability::EveryCommit, Durability::Os] {
        let store = Store::create(
            MemDir::new(),
            StoreOptions::new()
                .with_checkpoint_after_bytes(0)
                .with_durability(durability),
        )
        .unwrap();
        add_person(&store, "ann");
        add_person(&store, "bob");
        let last = store.graph().read().last_commit_seq();
        assert_eq!(store.durable_end().commit_seq, last, "{durability:?}");
        let backup: Arc<dyn StoreDir> = Arc::new(MemDir::new());
        assert_eq!(store.backup(&backup).unwrap().commit_seq, last);
        assert_eq!(
            files_state(&backup),
            (last, dump(&store.graph().read())),
            "{durability:?}"
        );
    }
}

/// A mark written after the last sync reaches the backup as well (it moves no commit
/// sequence number, only the journal's end).
#[test]
fn a_mark_written_after_the_last_sync_reaches_the_backup() {
    let store = store_with_unsynced_commits(MemDir::new());
    store.mark("before-backup").unwrap();
    let backup: Arc<dyn StoreDir> = Arc::new(MemDir::new());
    store.backup(&backup).unwrap();
    let at_mark =
        Store::open_read_only(&backup, RecoveryTarget::Mark("before-backup".into())).unwrap();
    assert_eq!(dump(&at_mark.graph), dump(&store.graph().read()));
}

// ---------------------------------------------------------------------------------------------
// Layer stores
// ---------------------------------------------------------------------------------------------

type LayerStore = Store<LayeredGraph>;

/// A layer store with an hourly journal sync and every history unit committed after its open.
fn layer_store_with_unsynced_commits(base: &LayerBase) -> LayerStore {
    let store = LayerStore::create_layer(MemDir::new(), base, hourly()).unwrap();
    for writes in history() {
        let mut graph = store.graph().write();
        unit(&mut graph, |l| writes(l));
    }
    let last = store.graph().read().last_commit_seq().unwrap();
    assert!(store.durable_end().commit_seq < last);
    store
}

#[test]
fn a_backup_of_a_layer_store_holds_every_commit_that_returned() {
    let base = LayerBase::new(base()).with_name("test base");
    let store = layer_store_with_unsynced_commits(&base);
    let last = store.graph().read().last_commit_seq().unwrap();
    let live = state(&store.graph().read());
    let backup = MemDir::new();
    assert_eq!(store.backup(&backup).unwrap().commit_seq, last);
    let opened = LayerStore::open_layer_backup(&backup, &base, hourly()).unwrap();
    assert_eq!(opened.graph().read().last_commit_seq().unwrap(), last);
    assert_eq!(state(&opened.graph().read()), live);
}

#[cfg(feature = "persist-zip")]
#[test]
fn a_zip_backup_of_a_layer_store_holds_every_commit_that_returned() {
    let base = LayerBase::new(base()).with_name("test base");
    let store = layer_store_with_unsynced_commits(&base);
    let last = store.graph().read().last_commit_seq().unwrap();
    let live = state(&store.graph().read());
    let mut zip = std::io::Cursor::new(Vec::new());
    assert_eq!(store.backup_zip(&mut zip).unwrap().commit_seq, last);
    let restored = MemDir::new();
    Store::restore_zip(zip.into_inner().as_slice(), &restored).unwrap();
    let opened = LayerStore::open_layer(&restored, &base, StoreOptions::new()).unwrap();
    assert_eq!(opened.graph().read().last_commit_seq().unwrap(), last);
    assert_eq!(state(&opened.graph().read()), live);
}
