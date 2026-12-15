//! The record of verified files (format spec 4.8, book page "Verify", "Incremental
//! verification"): the sidecar `VERIFIED` at the store root, which an incremental verification
//! ([`VerifyOptions::with_incremental`]) reads to skip what an earlier successful verification
//! of the same store already read whole.
//!
//! The record is instance data, optional and disposable: absent, unreadable, of another store
//! or of an unknown version means "nothing recorded" (a full verification), never damage, never
//! a reason to refuse anything. It is not part of the format versions (its magic is no
//! segment's, WAL segment's or manifest's, so the version guard ignores it), never in a backup,
//! a ZIP backup, a fork, an attic fork, a repair, a conversion or an upgraded copy (`copy_tree`
//! leaves it out; the other copies write only the files they name). Only an open writable store
//! writes it.

use std::collections::BTreeMap;

use super::files::{self, DirPath, EntryKind};
use crate::persist::PersistError;
use crate::persist::codec::{crc, crc_append};
use crate::traversal::CancelToken;

/// The sidecar's file name at the store root.
pub(crate) const VERIFIED_FILE: &str = "VERIFIED";
/// Its magic: none of a segment's, a WAL segment's, a manifest's or a journal segment's.
const MAGIC: &[u8; 8] = b"GRSLVRFD";
/// The version of its layout.
const VERSION: u32 = 1;
/// The largest record read (a larger one is ignored: a full verification).
const MAX_RECORD_BYTES: u64 = 64 << 20;
/// The bytes of a file's head and of its tail its stamp covers.
const STAMP_BYTES: u64 = 4096;

/// The part of a store a verification reads ([`VerifyOptions::with_scope`], format spec 12.9).
///
/// Every verification reads checksums only (no element is decoded, so it needs memory for one
/// chunk, not for the graph). A store is verified in two parts that can run one after the
/// other with a decision of the host between them, or beside each other: what loading the
/// store needs, and everything else. The two reports together hold what one
/// [`VerifyScope::All`] verification reports, except that a note or a finding about the whole
/// store (the `marks` file) may appear in both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum VerifyScope {
    /// Everything (the default).
    #[default]
    All,
    /// What loading the store needs: `GRAPH` and its copy, the WAL set (format spec 9.8), the
    /// newest snapshot with every file it uses, the WAL records after it, and the clean-close
    /// position. A store whose `Load` verification found no problem opens.
    Load,
    /// Everything else: the older snapshots (the donors of format spec 13.1), the WAL before
    /// the newest snapshot's position, the attic, the blobs and models, the system journal,
    /// the holders and the donor rule.
    Rest,
}

/// The options of [`Store::verify_with`](super::Store::verify_with) and
/// [`Store::verify_dir_with`](super::Store::verify_dir_with).
///
/// ```
/// use graphersal::exec::CancelToken;
/// use graphersal::persist::VerifyOptions;
///
/// let token = CancelToken::new();
/// let options = VerifyOptions::new().with_incremental(true).with_cancel(token.clone());
/// assert!(options.is_incremental());
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct VerifyOptions {
    pub(crate) scope: VerifyScope,
    pub(crate) incremental: bool,
    pub(crate) cancel: Option<CancelToken>,
    pub(crate) record: bool,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl VerifyOptions {
    /// The defaults: a FULL verification (every file read whole, as
    /// [`Store::verify`](super::Store::verify) does), not cancellable, recorded in the store's record of
    /// verified files when the store may write it (an open writable store).
    pub fn new() -> Self {
        VerifyOptions {
            scope: VerifyScope::All,
            incremental: false,
            cancel: None,
            record: true,
        }
    }

    /// `true`: an INCREMENTAL verification. A snapshot, a WAL segment other than the newest, an
    /// attic entry or a blob that an earlier successful verification of this store read whole
    /// is not read again when its files are unchanged (the same names, lengths and stamps: a
    /// checksum of each file's first and last 4 KiB, which hold the file's own recorded
    /// checksums); everything new or changed is read whole, and the checks that need only
    /// metadata (`GRAPH`, the WAL set and continuity, lineage, manifests, holders, the donor
    /// rule, the marks file, the system journal) run as in a full verification. Without a
    /// usable record (none, unreadable, of another store) it is a full verification
    /// ([`VerifyReport::incremental`](super::VerifyReport::incremental) `false`).
    ///
    /// It does NOT find damage that appeared inside a file an earlier verification covered
    /// (bit rot in the middle of an old segment): only a full verification reads every byte.
    /// Use it after an unclean shutdown or at a start, and keep a scheduled full verification.
    pub fn with_incremental(mut self, incremental: bool) -> Self {
        self.incremental = incremental;
        self
    }

    /// Checks `token` between files, between the chunks of a snapshot, between WAL records and
    /// between blobs: once it is cancelled the verification stops and fails with
    /// [`StoreFailure::Cancelled`](crate::persist::StoreFailure::Cancelled). A cancelled
    /// verification reports no damage and changes nothing in the store but its record of
    /// verified files, which keeps only what it read whole without a problem.
    pub fn with_cancel(mut self, token: CancelToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// `false`: the verification leaves the store's record of verified files as it is (by
    /// default an open writable store's verification replaces it).
    pub fn with_record(mut self, record: bool) -> Self {
        self.record = record;
        self
    }

    /// Which part of the store is verified ([`VerifyScope`]); by default all of it. A host
    /// that serves a store as soon as it can be opened runs [`VerifyScope::Load`] first and
    /// [`VerifyScope::Rest`] afterwards (or beside the served store).
    pub fn with_scope(mut self, scope: VerifyScope) -> Self {
        self.scope = scope;
        self
    }

    /// The part verified ([`Self::with_scope`]).
    pub fn scope(&self) -> VerifyScope {
        self.scope
    }

    /// Whether the verification is incremental ([`Self::with_incremental`]).
    pub fn is_incremental(&self) -> bool {
        self.incremental
    }

    /// Whether it is cancelled already (a token was given and cancelled).
    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancelToken::is_cancelled)
    }
}

/// What a file is to the record: its length and a cheap stamp (CRC-32C of its first and last
/// [`STAMP_BYTES`] bytes, the whole file when it is shorter than both).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) len: u64,
    pub(crate) stamp: u32,
}

/// The stamp of the file at `path`.
pub(crate) fn stamp(path: &DirPath) -> std::io::Result<FileStamp> {
    let len = path.len()?;
    let stamp = if len <= 2 * STAMP_BYTES {
        crc(&path.read_range(0, len as usize)?)
    } else {
        let head = path.read_range(0, STAMP_BYTES as usize)?;
        let tail = path.read_range(len - STAMP_BYTES, STAMP_BYTES as usize)?;
        crc_append(crc(&head), &tail)
    };
    Ok(FileStamp { len, stamp })
}

/// What a unit is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitKind {
    Snapshot = 1,
    WalSegment = 2,
    AtticEntry = 3,
    Blob = 4,
}

impl UnitKind {
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => UnitKind::Snapshot,
            2 => UnitKind::WalSegment,
            3 => UnitKind::AtticEntry,
            4 => UnitKind::Blob,
            _ => return None,
        })
    }
}

/// What the WAL checks need of a segment that is not read again.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct WalSummary {
    /// The lineage id of its header.
    pub(crate) graph_id: u128,
    /// Its first and last commit (`0`: none).
    pub(crate) first_commit: u64,
    pub(crate) last_commit: u64,
    /// The names of its marks.
    pub(crate) marks: Vec<String>,
}

/// One unit read whole: a snapshot (its manifest, schema and every segment it uses), a WAL
/// segment, an attic entry (every file below it) or a blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unit {
    pub(crate) kind: UnitKind,
    /// Its files (relative to the store) with their stamps, sorted by name.
    pub(crate) files: Vec<(String, FileStamp)>,
    pub(crate) wal: Option<WalSummary>,
}

/// The record: the store it belongs to and its units by key (the snapshot's directory, the
/// segment's, the attic entry's or the blob's name, relative to the store).
#[derive(Debug, Clone, Default)]
pub(crate) struct Record {
    pub(crate) store_id: u128,
    pub(crate) units: BTreeMap<String, Unit>,
}

impl Record {
    pub(crate) fn new(store_id: u128) -> Self {
        Record {
            store_id,
            units: BTreeMap::new(),
        }
    }

    /// The unit `key` when the record has it with exactly these files.
    pub(crate) fn unchanged(&self, key: &str, files: &[(String, FileStamp)]) -> Option<&Unit> {
        self.units.get(key).filter(|unit| unit.files == files)
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        fn put_str(out: &mut Vec<u8>, text: &str) {
            out.extend_from_slice(&(text.len() as u32).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&self.store_id.to_le_bytes());
        out.extend_from_slice(&(self.units.len() as u32).to_le_bytes());
        for (key, unit) in &self.units {
            out.push(unit.kind as u8);
            put_str(&mut out, key);
            out.extend_from_slice(&(unit.files.len() as u32).to_le_bytes());
            for (name, stamp) in &unit.files {
                put_str(&mut out, name);
                out.extend_from_slice(&stamp.len.to_le_bytes());
                out.extend_from_slice(&stamp.stamp.to_le_bytes());
            }
            if unit.kind == UnitKind::WalSegment {
                let wal = unit.wal.clone().unwrap_or_default();
                out.extend_from_slice(&wal.graph_id.to_le_bytes());
                out.extend_from_slice(&wal.first_commit.to_le_bytes());
                out.extend_from_slice(&wal.last_commit.to_le_bytes());
                out.extend_from_slice(&(wal.marks.len() as u32).to_le_bytes());
                for mark in &wal.marks {
                    put_str(&mut out, mark);
                }
            }
        }
        let sum = crc(&out);
        out.extend_from_slice(&sum.to_le_bytes());
        out
    }

    /// The record in `bytes`; `None` for anything else (hostile-input safe: every count is
    /// checked against the bytes left before anything is allocated).
    pub(crate) fn decode(bytes: &[u8]) -> Option<Record> {
        struct Cursor<'a>(&'a [u8]);
        impl<'a> Cursor<'a> {
            fn take(&mut self, n: usize) -> Option<&'a [u8]> {
                if self.0.len() < n {
                    return None;
                }
                let (head, rest) = self.0.split_at(n);
                self.0 = rest;
                Some(head)
            }
            fn u8(&mut self) -> Option<u8> {
                self.take(1).map(|b| b[0])
            }
            fn u32(&mut self) -> Option<u32> {
                self.take(4)?.try_into().ok().map(u32::from_le_bytes)
            }
            fn u64(&mut self) -> Option<u64> {
                self.take(8)?.try_into().ok().map(u64::from_le_bytes)
            }
            fn u128(&mut self) -> Option<u128> {
                self.take(16)?.try_into().ok().map(u128::from_le_bytes)
            }
            fn count(&mut self, min_each: usize) -> Option<usize> {
                let n = self.u32()? as usize;
                (n.checked_mul(min_each)? <= self.0.len()).then_some(n)
            }
            fn text(&mut self) -> Option<String> {
                let n = self.u32()? as usize;
                String::from_utf8(self.take(n)?.to_vec()).ok()
            }
        }
        let body_len = bytes.len().checked_sub(4)?;
        let (body, sum) = bytes.split_at(body_len);
        if crc(body) != u32::from_le_bytes(sum.try_into().ok()?) {
            return None;
        }
        let mut cur = Cursor(body);
        if cur.take(8)? != MAGIC || cur.u32()? != VERSION {
            return None;
        }
        let store_id = cur.u128()?;
        let mut record = Record::new(store_id);
        for _ in 0..cur.count(9)? {
            let kind = UnitKind::from_code(cur.u8()?)?;
            let key = cur.text()?;
            let mut files = Vec::new();
            for _ in 0..cur.count(16)? {
                let name = cur.text()?;
                let len = cur.u64()?;
                let stamp = cur.u32()?;
                files.push((name, FileStamp { len, stamp }));
            }
            let wal = if kind == UnitKind::WalSegment {
                let graph_id = cur.u128()?;
                let first_commit = cur.u64()?;
                let last_commit = cur.u64()?;
                let mut marks = Vec::new();
                for _ in 0..cur.count(4)? {
                    marks.push(cur.text()?);
                }
                Some(WalSummary {
                    graph_id,
                    first_commit,
                    last_commit,
                    marks,
                })
            } else {
                None
            };
            record.units.insert(key, Unit { kind, files, wal });
        }
        cur.0.is_empty().then_some(record)
    }
}

/// The record of the store at `dir` whose identity is `store_id`, when it has a usable one.
pub(crate) fn read(dir: &DirPath, store_id: u128) -> Option<Record> {
    let bytes = files::read_bounded(&dir.join(VERIFIED_FILE), MAX_RECORD_BYTES).ok()?;
    let record = Record::decode(&bytes);
    if record.is_none() {
        tracing::debug!(
            store = %dir.display(),
            "the record of verified files is not readable; a full verification"
        );
    }
    record.filter(|record| record.store_id == store_id)
}

/// Replaces the record of `dir` (best effort: a failure is logged, never an error).
pub(crate) fn write(dir: &DirPath, record: &Record) {
    if let Err(err) = files::write_atomic(dir, VERIFIED_FILE, &record.encode()) {
        tracing::warn!(
            store = %dir.display(),
            error = %err,
            "the record of verified files was not written; the next incremental verification \
             reads more"
        );
    }
}

/// Removes the record of `dir` (best effort).
pub(crate) fn remove(dir: &DirPath) {
    let path = dir.join(VERIFIED_FILE);
    if path.exists()
        && let Err(err) = files::remove_path(&path)
    {
        tracing::warn!(
            store = %dir.display(),
            error = %err,
            "the record of verified files was not removed"
        );
    }
}

/// Every file below `at` (relative to `dir`), sorted, with its stamp (`with_stamps` false: a
/// zero stamp, for counting); `None` when one cannot be read (the unit is then read whole and
/// not recorded).
pub(crate) fn tree_stamps(
    dir: &DirPath,
    at: &DirPath,
    with_stamps: bool,
) -> Option<Vec<(String, FileStamp)>> {
    fn walk(dir: &DirPath, at: &DirPath, depth: usize, names: &mut Vec<String>) -> Option<()> {
        if depth > 6 {
            return None;
        }
        for (name, kind) in at.list().ok()? {
            let path = at.join(&name);
            match kind {
                EntryKind::Dir => walk(dir, &path, depth + 1, names)?,
                EntryKind::File => names.push(path.relative_to(dir)),
            }
        }
        Some(())
    }
    let mut names = Vec::new();
    walk(dir, at, 0, &mut names)?;
    stamps_of(dir, names, with_stamps)
}

/// The stamps of `names` (relative to `dir`), sorted (`with_stamps` false: zero stamps, for
/// counting); `None` when one cannot be read.
pub(crate) fn stamps_of(
    dir: &DirPath,
    names: impl IntoIterator<Item = String>,
    with_stamps: bool,
) -> Option<Vec<(String, FileStamp)>> {
    let mut out = Vec::new();
    for name in names {
        let stamp = if with_stamps {
            stamp(&dir.join(&name)).ok()?
        } else {
            FileStamp { len: 0, stamp: 0 }
        };
        out.push((name, stamp));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    Some(out)
}

/// A reader that fails once `token` is cancelled (between the reads of a snapshot load).
pub(crate) struct CancelRead<R> {
    pub(crate) inner: R,
    pub(crate) token: Option<CancelToken>,
}

impl<R: std::io::Read> std::io::Read for CancelRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.token.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(std::io::Error::other("the verification was cancelled"));
        }
        self.inner.read(buf)
    }
}

/// The error of a cancelled verification.
pub(crate) fn cancelled(operation: &'static str) -> PersistError {
    PersistError::store(
        operation,
        crate::persist::StoreFailure::Cancelled,
        "the verification was cancelled (its CancelToken); nothing is reported, the store is \
         unchanged",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_and_rejects_every_damaged_form() {
        let mut record = Record::new(7);
        let stamp = FileStamp { len: 10, stamp: 3 };
        record.units.insert(
            "wal/1.wal".into(),
            Unit {
                kind: UnitKind::WalSegment,
                files: vec![("wal/1.wal".into(), stamp)],
                wal: Some(WalSummary {
                    graph_id: 9,
                    first_commit: 1,
                    last_commit: 4,
                    marks: vec!["m".into()],
                }),
            },
        );
        record.units.insert(
            "snapshots/1".into(),
            Unit {
                kind: UnitKind::Snapshot,
                files: vec![("snapshots/1/manifest".into(), stamp)],
                wal: None,
            },
        );
        let bytes = record.encode();
        let back = Record::decode(&bytes).unwrap();
        assert_eq!(back.store_id, 7);
        assert_eq!(back.units, record.units);
        for cut in 0..bytes.len() {
            assert!(Record::decode(&bytes[..cut]).is_none(), "cut at {cut}");
        }
        for at in 0..bytes.len() {
            let mut flipped = bytes.clone();
            flipped[at] ^= 0x10;
            assert!(Record::decode(&flipped).is_none(), "flip at {at}");
        }
    }
}
