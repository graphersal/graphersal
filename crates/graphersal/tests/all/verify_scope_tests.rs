//! The two parts of a verification (book page "Verify", format spec 12.9):
//! `VerifyOptions::with_scope` with `VerifyScope::Load` (what loading the store needs: the
//! newest snapshot and the WAL after it) and `VerifyScope::Rest` (the donors, the older WAL,
//! the attic, the blobs). Damage in one part is found by its scope and by `All`, never by the
//! other scope; a verification reads checksums only.
#![cfg(feature = "persist")]

use std::sync::Arc;

use graphersal::persist::{
    MemDir, Store, StoreDir, StoreOptions, VerifyOptions, VerifyReport, VerifyScope,
};

fn options() -> StoreOptions {
    StoreOptions::new()
        .with_checkpoint_after_bytes(0)
        .with_chunk_bytes(512)
        .with_wal_segment_bytes(2048)
}

fn add_people(store: &Store, from: usize, count: usize) {
    for i in from..from + count {
        store
            .graph()
            .write()
            .traversal_mut()
            .add_v("person")
            .property("name", format!("person number {i} with a longer name"))
            .property("i", i as i64)
            .to_list()
            .unwrap();
    }
}

/// A closed store with three snapshots (the empty one, 300 and 340 people) and a WAL of
/// several segments after the newest one.
fn closed_store() -> MemDir {
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = Store::create(&dir, options()).unwrap();
    add_people(&store, 0, 300);
    store.checkpoint(None).unwrap();
    add_people(&store, 300, 40);
    store.checkpoint(None).unwrap();
    add_people(&store, 340, 120);
    store.close().unwrap();
    mem
}

fn verify(mem: &MemDir, scope: VerifyScope) -> VerifyReport {
    Store::verify_dir_with(mem, &VerifyOptions::new().with_scope(scope)).unwrap()
}

/// The directories of the snapshots that hold a segment, oldest first.
fn snapshot_dirs(mem: &MemDir) -> Vec<String> {
    let mut dirs: Vec<String> = mem
        .file_names()
        .into_iter()
        .filter(|name| name.starts_with("snapshots/") && name.ends_with(".seg"))
        .filter_map(|name| name.rsplit_once('/').map(|(dir, _)| dir.to_string()))
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn flip_in_the_middle(mem: &MemDir, name: &str) {
    let mut bytes = mem.file(name).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x40;
    mem.put_file(name, bytes);
}

fn largest_segment_in(mem: &MemDir, dir: &str) -> String {
    mem.file_names()
        .into_iter()
        .filter(|name| name.starts_with(dir) && name.ends_with(".seg"))
        .max_by_key(|name| mem.file(name).unwrap().len())
        .unwrap()
}

fn wal_files(mem: &MemDir) -> Vec<String> {
    let mut names: Vec<String> = mem
        .file_names()
        .into_iter()
        .filter(|name| name.starts_with("wal/"))
        .collect();
    names.sort();
    names
}

#[test]
fn the_two_parts_of_an_intact_store_are_both_ok_and_split_the_work() {
    let mem = closed_store();
    let all = verify(&mem, VerifyScope::All);
    let load = verify(&mem, VerifyScope::Load);
    let rest = verify(&mem, VerifyScope::Rest);
    assert!(
        all.is_ok() && load.is_ok() && rest.is_ok(),
        "{all:?} {load:?} {rest:?}"
    );
    assert_eq!(load.snapshots_checked, 1, "the newest snapshot only");
    assert_eq!(rest.snapshots_checked, all.snapshots_checked - 1);
    assert_eq!(
        load.segments_checked + rest.segments_checked,
        all.segments_checked,
        "every WAL segment is in exactly one part"
    );
    assert!(load.segments_checked >= 1 && rest.segments_checked >= 1);
    assert_eq!(
        load.records_checked + rest.records_checked,
        all.records_checked
    );
}

#[test]
fn damage_in_the_newest_snapshot_is_the_loads() {
    let mem = closed_store();
    let dirs = snapshot_dirs(&mem);
    let newest = dirs.last().unwrap();
    flip_in_the_middle(&mem, &largest_segment_in(&mem, newest));
    assert!(!verify(&mem, VerifyScope::Load).is_ok());
    assert!(verify(&mem, VerifyScope::Rest).is_ok());
    assert!(!verify(&mem, VerifyScope::All).is_ok());
}

#[test]
fn damage_in_an_older_snapshot_is_the_rests() {
    let mem = closed_store();
    let dirs = snapshot_dirs(&mem);
    assert!(dirs.len() >= 2, "{dirs:?}");
    flip_in_the_middle(&mem, &largest_segment_in(&mem, &dirs[0]));
    assert!(
        verify(&mem, VerifyScope::Load).is_ok(),
        "the load does not read a donor"
    );
    assert!(!verify(&mem, VerifyScope::Rest).is_ok());
    assert!(!verify(&mem, VerifyScope::All).is_ok());
}

#[test]
fn damage_in_the_wal_after_the_newest_snapshot_is_the_loads() {
    let mem = closed_store();
    let newest = wal_files(&mem).pop().unwrap();
    flip_in_the_middle(&mem, &newest);
    assert!(!verify(&mem, VerifyScope::Load).is_ok());
    assert!(!verify(&mem, VerifyScope::All).is_ok());
}

#[test]
fn damage_in_the_wal_before_the_newest_snapshot_is_the_rests() {
    let mem = closed_store();
    let oldest = wal_files(&mem).remove(0);
    flip_in_the_middle(&mem, &oldest);
    assert!(
        verify(&mem, VerifyScope::Load).is_ok(),
        "the load replays only what follows"
    );
    assert!(!verify(&mem, VerifyScope::Rest).is_ok());
    assert!(!verify(&mem, VerifyScope::All).is_ok());
}

#[test]
fn a_part_run_keeps_the_record_of_the_other_part() {
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = Store::create(&dir, options()).unwrap();
    add_people(&store, 0, 300);
    store.checkpoint(None).unwrap();
    add_people(&store, 300, 120);
    assert!(store.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    let incremental = |scope| {
        store
            .verify_with(
                &VerifyOptions::new()
                    .with_incremental(true)
                    .with_scope(scope),
            )
            .unwrap()
    };
    let load = incremental(VerifyScope::Load);
    assert!(load.is_ok() && load.incremental);
    // The Load run wrote its own units over the record; the Rest part is still recorded.
    let rest = incremental(VerifyScope::Rest);
    assert!(rest.is_ok() && rest.incremental);
    assert!(
        rest.files_skipped > 0,
        "the record of the older files survived the Load run"
    );
    store.close().unwrap();
}
