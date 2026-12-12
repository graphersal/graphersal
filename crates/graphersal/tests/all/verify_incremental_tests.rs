//! Cancellable and incremental verification (book page "Verify", format spec 4.8, 12.9):
//! `Store::verify_with` / `Store::verify_dir_with` with `VerifyOptions`. A cancelled run stops
//! between chunks and fails with `StoreFailure::Cancelled`, leaving the store intact; an
//! incremental run skips what an earlier successful verification read whole (the sidecar
//! `VERIFIED`), re-reads what changed, and falls back to a full run without a usable record;
//! no copy of a store carries the sidecar.
#![cfg(feature = "persist")]

use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use graphersal::error::DiagnosticError;
use graphersal::exec::CancelToken;
use graphersal::persist::{
    DirEntry, DirLockGuard, EntryKind, LockKind, MemDir, PersistError, RecoveryTarget,
    RollbackMode, Store, StoreDir, StoreFailure, StoreFile, StoreOptions, VerifyOptions,
};

const SIDECAR: &str = "VERIFIED";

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

/// A store with two snapshots, several sealed WAL segments and a newest one.
fn populated(dir: &Arc<dyn StoreDir>) -> Store {
    let store = Store::create(dir, options()).unwrap();
    add_people(&store, 0, 300);
    store.checkpoint(None).unwrap();
    add_people(&store, 300, 40);
    store.checkpoint(None).unwrap();
    add_people(&store, 340, 40);
    store
}

fn is_cancelled(err: &PersistError) -> bool {
    matches!(
        err,
        PersistError::Store {
            cause: StoreFailure::Cancelled,
            ..
        }
    )
}

fn has_sidecar(dir: &MemDir) -> bool {
    dir.file_names().iter().any(|name| name == SIDECAR)
}

/// A `MemDir` that remembers which files were opened for a whole read, and can cancel a token
/// once a snapshot segment has been read past `cancel_after` bytes.
#[derive(Debug)]
struct Probe {
    inner: MemDir,
    opened: Mutex<Vec<String>>,
    #[allow(clippy::type_complexity)]
    cancel: Mutex<Option<(CancelToken, u64)>>,
    segment_bytes_read: Arc<AtomicU64>,
}

impl Probe {
    fn new(inner: MemDir) -> Arc<Probe> {
        Arc::new(Probe {
            inner,
            opened: Mutex::new(Vec::new()),
            cancel: Mutex::new(None),
            segment_bytes_read: Arc::new(AtomicU64::new(0)),
        })
    }

    fn take_opened(&self) -> Vec<String> {
        std::mem::take(&mut *self.opened.lock().unwrap())
    }
}

struct CancellingReader {
    inner: Box<dyn Read + Send>,
    read: Arc<AtomicU64>,
    cancel: Option<(CancelToken, u64)>,
}

impl Read for CancellingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let total = self.read.fetch_add(n as u64, Ordering::SeqCst) + n as u64;
        if let Some((token, after)) = &self.cancel
            && total > *after
        {
            token.cancel();
        }
        Ok(n)
    }
}

impl StoreDir for Probe {
    fn location(&self) -> String {
        "memory:probe".into()
    }
    fn entry_kind(&self, name: &str) -> io::Result<Option<EntryKind>> {
        self.inner.entry_kind(name)
    }
    fn list(&self, dir: &str) -> io::Result<Vec<DirEntry>> {
        self.inner.list(dir)
    }
    fn file_len(&self, name: &str) -> io::Result<u64> {
        self.inner.file_len(name)
    }
    fn read(&self, name: &str, max: u64) -> io::Result<Vec<u8>> {
        self.inner.read(name, max)
    }
    fn read_range(&self, name: &str, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.inner.read_range(name, offset, len)
    }
    fn open_read(&self, name: &str) -> io::Result<Box<dyn Read + Send>> {
        self.opened.lock().unwrap().push(name.to_string());
        let inner = self.inner.open_read(name)?;
        if name.ends_with(".seg") {
            return Ok(Box::new(CancellingReader {
                inner,
                read: self.segment_bytes_read.clone(),
                cancel: self.cancel.lock().unwrap().clone(),
            }));
        }
        Ok(inner)
    }
    fn create_dir_all(&self, name: &str) -> io::Result<()> {
        self.inner.create_dir_all(name)
    }
    fn create(&self, name: &str, exclusive: bool) -> io::Result<Box<dyn StoreFile>> {
        self.inner.create(name, exclusive)
    }
    fn open_write(&self, name: &str, offset: u64) -> io::Result<Box<dyn StoreFile>> {
        self.inner.open_write(name, offset)
    }
    fn append(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.inner.append(name, bytes)
    }
    fn write_atomic(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_atomic(name, bytes)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn truncate(&self, name: &str, len: u64) -> io::Result<()> {
        self.inner.truncate(name, len)
    }
    fn remove_file(&self, name: &str) -> io::Result<()> {
        self.inner.remove_file(name)
    }
    fn remove_tree(&self, name: &str) -> io::Result<()> {
        self.inner.remove_tree(name)
    }
    fn sync_dir(&self, name: &str) -> io::Result<()> {
        self.inner.sync_dir(name)
    }
    fn lock(&self, kind: LockKind) -> io::Result<Option<DirLockGuard>> {
        self.inner.lock(kind)
    }
}

#[test]
fn a_cancelled_verify_stops_between_chunks_and_a_full_verify_still_passes() {
    let mem = MemDir::new();
    let probe = Probe::new(mem.clone());
    let dir: Arc<dyn StoreDir> = probe.clone();
    let store = populated(&dir);
    let segment_bytes: u64 = mem
        .file_names()
        .iter()
        .filter(|name| name.starts_with("snapshots/") && name.ends_with(".seg"))
        .map(|name| mem.file(name).unwrap().len() as u64)
        .sum();
    assert!(
        segment_bytes > 16 << 10,
        "many chunks: {segment_bytes} bytes"
    );

    let token = CancelToken::new();
    probe.segment_bytes_read.store(0, Ordering::SeqCst);
    *probe.cancel.lock().unwrap() = Some((token.clone(), 2048));
    let err = store
        .verify_with(&VerifyOptions::new().with_cancel(token.clone()))
        .unwrap_err();
    assert!(is_cancelled(&err), "{err}");
    assert_eq!(err.code(), graphersal::error::ErrorCode::CANCELLED);
    // It stopped promptly: a small part of the snapshot segments was read.
    let read = probe.segment_bytes_read.load(Ordering::SeqCst);
    assert!(read < segment_bytes / 2, "{read} of {segment_bytes}");
    // Nothing was reported: the store stays writable and undamaged.
    assert!(store.damage_found().unwrap().is_empty());
    assert!(!store.is_frozen_by_damage());
    add_people(&store, 1000, 1);

    // A second, full verification passes and reads everything.
    *probe.cancel.lock().unwrap() = None;
    let report = store.verify_with(&VerifyOptions::new()).unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    assert!(!report.incremental);
    assert_eq!(report.files_skipped, 0);
    let reference = store.verify().unwrap();
    assert_eq!(report.snapshots_checked, reference.snapshots_checked);
    assert_eq!(reference.problems, report.problems);
}

#[test]
fn a_verify_cancelled_before_it_starts_returns_at_once() {
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = populated(&dir);
    let token = CancelToken::new();
    token.cancel();
    let options = VerifyOptions::new()
        .with_incremental(true)
        .with_cancel(token);
    assert!(is_cancelled(&store.verify_with(&options).unwrap_err()));
    store.close().unwrap();
    let err = Store::verify_dir_with(&mem, &options).unwrap_err();
    assert!(is_cancelled(&err), "{err}");
    assert_eq!(
        StoreFailure::Cancelled.name(),
        "cancelled",
        "the stable name of the cause"
    );
    assert!(err.help().unwrap().contains("CancelToken"));
}

#[test]
fn an_incremental_verify_skips_unchanged_files_and_reads_new_ones() {
    let mem = MemDir::new();
    let probe = Probe::new(mem.clone());
    let dir: Arc<dyn StoreDir> = probe.clone();
    let store = populated(&dir);

    // verify() neither reads nor writes the record.
    assert!(store.verify().unwrap().is_ok());
    assert!(!has_sidecar(&mem));

    let full = store.verify_with(&VerifyOptions::new()).unwrap();
    assert!(full.is_ok(), "{:?}", full.problems);
    assert!(!full.incremental);
    assert!(full.files_checked > 0);
    assert!(
        has_sidecar(&mem),
        "a successful verification records its files"
    );

    // New commits: a new sealed WAL segment and a grown newest one.
    add_people(&store, 500, 40);
    probe.take_opened();
    let again = store
        .verify_with(&VerifyOptions::new().with_incremental(true))
        .unwrap();
    assert!(again.is_ok(), "{:?}", again.problems);
    assert!(again.incremental);
    assert!(again.files_skipped > 0);
    assert_eq!(again.snapshots_checked, 0, "both snapshots were covered");
    assert!(
        again.segments_checked >= 1,
        "the newest WAL segment is read"
    );
    assert!(again.segments_checked < full.segments_checked + 2);
    let opened = probe.take_opened();
    assert!(
        !opened.iter().any(|name| name.starts_with("snapshots/")),
        "no snapshot file read whole: {opened:?}"
    );
    // The cross-file results equal a full verification's.
    let reference = store.verify().unwrap();
    assert_eq!(
        (again.first_commit, again.last_commit),
        (reference.first_commit, reference.last_commit)
    );

    // A third run reads only the newest segment.
    let third = store
        .verify_with(&VerifyOptions::new().with_incremental(true))
        .unwrap();
    assert_eq!(third.segments_checked, 1);
    assert_eq!(third.files_checked, 1);
}

#[test]
fn an_incremental_verify_rereads_a_file_whose_length_or_stamp_changed() {
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = populated(&dir);
    assert!(store.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    store.close().unwrap();
    let incremental = VerifyOptions::new().with_incremental(true);
    let clean = Store::verify_dir_with(&mem, &incremental).unwrap();
    assert!(clean.is_ok() && clean.incremental);
    assert_eq!(clean.snapshots_checked, 0);

    // A sealed WAL segment: its last byte changed (in its stamp) -> read again, damage found.
    let sealed: Vec<String> = mem
        .file_names()
        .into_iter()
        .filter(|name| name.starts_with("wal/"))
        .collect();
    assert!(sealed.len() >= 3, "{sealed:?}");
    let name = &sealed[0];
    let original = mem.file(name).unwrap();
    let mut bytes = original.clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    mem.put_file(name, bytes);
    let report = Store::verify_dir_with(&mem, &incremental).unwrap();
    assert!(
        report.problems.iter().any(|p| &p.path == name),
        "{:?}",
        report.problems
    );

    // The same segment grown by a byte (another length) -> read again, damage found.
    let mut longer = original.clone();
    longer.push(0);
    mem.put_file(name, longer);
    let report = Store::verify_dir_with(&mem, &incremental).unwrap();
    assert!(
        report.problems.iter().any(|p| &p.path == name),
        "{:?}",
        report.problems
    );
    mem.put_file(name, original);
    assert!(Store::verify_dir_with(&mem, &incremental).unwrap().is_ok());
}

#[test]
fn damage_inside_a_recorded_file_is_found_only_by_a_full_verify() {
    // The documented limitation: the stamp covers a file's first and last 4 KiB, so a flip in
    // the middle of a large recorded file is not seen by an incremental verification.
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = populated(&dir);
    assert!(store.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    store.close().unwrap();
    let (name, mut bytes) = mem
        .file_names()
        .into_iter()
        .filter(|name| name.starts_with("snapshots/") && name.ends_with(".seg"))
        .map(|name| {
            let bytes = mem.file(&name).unwrap();
            (name, bytes)
        })
        .max_by_key(|(_, bytes)| bytes.len())
        .unwrap();
    assert!(bytes.len() > 3 * 4096, "{name}: {} bytes", bytes.len());
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x40;
    mem.put_file(&name, bytes);

    let incremental =
        Store::verify_dir_with(&mem, &VerifyOptions::new().with_incremental(true)).unwrap();
    assert!(incremental.incremental);
    assert!(incremental.is_ok(), "not seen: {:?}", incremental.problems);
    let full = Store::verify_dir_with(&mem, &VerifyOptions::new()).unwrap();
    assert!(!full.is_ok(), "a full verification reads every byte");
}

#[test]
fn a_missing_or_garbled_or_foreign_record_means_a_full_verify() {
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = populated(&dir);
    assert!(store.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    store.close().unwrap();
    let record = mem.file(SIDECAR).unwrap();
    let incremental = VerifyOptions::new().with_incremental(true);
    let full_reading = |report: &graphersal::persist::VerifyReport| {
        assert!(report.is_ok(), "{:?}", report.problems);
        assert!(!report.incremental);
        assert_eq!(report.files_skipped, 0);
        assert_eq!(
            report.snapshots_checked, 3,
            "the creation's and two checkpoints'"
        );
        assert!(report.notes.iter().any(|n| n.contains("incremental")));
    };

    // Garbled.
    let mut garbled = record.clone();
    garbled[20] ^= 0xff;
    mem.put_file(SIDECAR, garbled);
    full_reading(&Store::verify_dir_with(&mem, &incremental).unwrap());
    // Truncated, empty.
    mem.put_file(SIDECAR, record[..record.len() / 2].to_vec());
    full_reading(&Store::verify_dir_with(&mem, &incremental).unwrap());
    mem.put_file(SIDECAR, Vec::new());
    full_reading(&Store::verify_dir_with(&mem, &incremental).unwrap());
    // The record of another store with the same file names.
    let other = MemDir::new();
    let other_dir: Arc<dyn StoreDir> = Arc::new(other.clone());
    populated(&other_dir).close().unwrap();
    other.put_file(SIDECAR, record.clone());
    full_reading(&Store::verify_dir_with(&other, &incremental).unwrap());
    // Deleted (opened and verified by a writable store, which also rewrites a good one).
    mem.put_file(SIDECAR, record);
    let store = Store::open(&mem, options()).unwrap();
    assert!(store.verify_with(&incremental).unwrap().incremental);
    store.close().unwrap();
    let remover = MemDir::new();
    let remover_dir: Arc<dyn StoreDir> = Arc::new(remover.clone());
    let store = populated(&remover_dir);
    assert!(store.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    remover.remove_file(SIDECAR).unwrap();
    let report = store.verify_with(&incremental).unwrap();
    full_reading(&report);
    assert!(has_sidecar(&remover), "written again");
    // Neither form is damage or a reason to refuse the store.
    assert!(store.damage_found().unwrap().is_empty());
}

#[test]
fn a_verify_that_finds_damage_removes_the_record() {
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = Store::create(
        &dir,
        options().with_damage_policy(graphersal::persist::DamagePolicy::Continue),
    )
    .unwrap();
    add_people(&store, 0, 300);
    store.checkpoint(None).unwrap();
    add_people(&store, 300, 40);
    store.checkpoint(None).unwrap();
    assert!(store.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    assert!(has_sidecar(&mem));
    let name = mem
        .file_names()
        .into_iter()
        .find(|name| name.starts_with("snapshots/") && name.ends_with(".seg"))
        .unwrap();
    let mut bytes = mem.file(&name).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x40;
    mem.put_file(&name, bytes);
    let report = store.verify_with(&VerifyOptions::new()).unwrap();
    assert!(!report.is_ok());
    assert!(!has_sidecar(&mem), "no damaged file stays recorded");
}

#[test]
fn no_copy_of_a_store_carries_the_record() {
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = populated(&dir);
    store.mark("m").unwrap();
    add_people(&store, 900, 3);
    assert!(store.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    assert!(has_sidecar(&mem));
    let copies = |what: &str, copy: &MemDir| {
        assert!(!copy.file_names().is_empty(), "{what}: written");
        assert!(!has_sidecar(copy), "{what} carries no record");
    };

    let backup = MemDir::new();
    store.backup(&backup).unwrap();
    copies("a full backup", &backup);
    add_people(&store, 950, 2);
    store.backup(&backup).unwrap();
    copies("an incremental backup", &backup);
    let forked = MemDir::new();
    store.fork(RecoveryTarget::Latest, &forked).unwrap();
    copies("a fork", &forked);
    let repaired = MemDir::new();
    store.repair_to(&repaired).unwrap();
    copies("a repair", &repaired);
    #[cfg(feature = "persist-zip")]
    let archive = {
        let mut archive = io::Cursor::new(Vec::new());
        store.backup_zip(&mut archive).unwrap();
        archive.into_inner()
    };

    // An attic entry, then its fork.
    store
        .rollback_to(RecoveryTarget::Mark("m".into()), RollbackMode::Move)
        .unwrap();
    assert!(store.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    assert!(has_sidecar(&mem));
    let entry = store.attic_list().unwrap().remove(0);
    let attic_fork = MemDir::new();
    store.attic_fork(&entry.id, &attic_fork).unwrap();
    copies("an attic fork", &attic_fork);
    store.close().unwrap();
    assert!(has_sidecar(&mem));

    // Closed forms: fork, repair, conversion (also the copy an upgrade makes: the same
    // copy_tree), restore of a backup in place, restore of a ZIP backup.
    let forked = MemDir::new();
    Store::fork_dir(&mem, RecoveryTarget::Latest, &forked).unwrap();
    copies("a closed fork", &forked);
    let repaired = MemDir::new();
    Store::repair_dir(&mem, &repaired).unwrap();
    copies("a closed repair", &repaired);
    let converted = MemDir::new();
    Store::convert(&mem, &converted).unwrap();
    copies("a conversion", &converted);
    Store::restore_backup(&backup).unwrap();
    copies("a restored backup", &backup);
    #[cfg(feature = "persist-zip")]
    {
        let restored = MemDir::new();
        Store::restore_zip(io::Cursor::new(archive), &restored).unwrap();
        copies("a restored ZIP backup", &restored);
    }
    // Every copy verifies from scratch, then records its own files.
    let store = Store::open(&converted, options()).unwrap();
    let report = store
        .verify_with(&VerifyOptions::new().with_incremental(true))
        .unwrap();
    assert!(report.is_ok() && !report.incremental);
    assert!(has_sidecar(&converted));
}

#[test]
fn backup_opens_and_closed_directories_never_write_the_record() {
    let mem = MemDir::new();
    let dir: Arc<dyn StoreDir> = Arc::new(mem.clone());
    let store = populated(&dir);
    let backup = MemDir::new();
    store.backup(&backup).unwrap();
    store.close().unwrap();
    let opened = Store::open_backup(&backup, options()).unwrap();
    assert!(opened.verify_with(&VerifyOptions::new()).unwrap().is_ok());
    assert!(
        !has_sidecar(&backup),
        "a backup opened read-only writes nothing"
    );
    drop(opened);
    assert!(
        Store::verify_dir_with(&mem, &VerifyOptions::new())
            .unwrap()
            .is_ok()
    );
    assert!(!has_sidecar(&mem), "a closed directory is only read");
}
