//! [`PersistError`]: every failure of the persistence formats.

use crate::error::{DiagnosticError, GraphError};
use crate::graph::note_text::NoteText;

/// A failure while writing or reading a snapshot or a journal, or while recovering.
///
/// Every decoder is hostile-input safe: damaged or malicious bytes come back as
/// [`PersistError::Corrupt`] (with the section and byte offset), never as a panic.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum PersistError {
    /// Reading from or writing to the stream failed.
    #[error("I/O error while {context}: {source}")]
    #[non_exhaustive]
    Io {
        /// What was being done.
        context: &'static str,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },

    /// The bytes are not a valid file of the format: a checksum mismatch, a truncated section,
    /// an out-of-range length, an unknown tag, ids out of order, ...
    #[error("Corrupt {location} at byte {offset}: {reason}")]
    #[non_exhaustive]
    Corrupt {
        /// Which part: `"packed snapshot"`, `"manifest"`, `"vertex segment 0"`,
        /// `"journal 1"`, ...
        location: String,
        /// The byte offset within that part (or within the stream for a journal).
        offset: u64,
        /// What is wrong.
        reason: String,
    },

    /// The store or file was written by a newer format version than this build reads (format
    /// spec 15): never damage, nothing is changed.
    #[error(
        "Unsupported format version {found} of the {location}: written by a newer Graphersal \
         (this build reads up to version {supported})"
    )]
    #[non_exhaustive]
    UnsupportedVersion {
        /// Which file or section.
        location: String,
        /// The version in the file.
        found: u32,
        /// The version this build reads and writes.
        supported: u32,
    },

    /// A part of a file whose checksum is valid holds content this version cannot interpret: a
    /// schema keyword, a definition payload or a WAL record body written by a newer Graphersal
    /// (format spec 16). Never damage: nothing is changed, the store is never opened in
    /// maintenance mode or repaired by this version (a repair would drop what it cannot read).
    #[error(
        "Unsupported content in the {location} at byte {offset}: {reason} (its checksum is \
         valid: written by a newer Graphersal, not damage)"
    )]
    #[non_exhaustive]
    UnsupportedContent {
        /// Which file or section.
        location: String,
        /// The byte offset within it.
        offset: u64,
        /// What this version cannot interpret.
        reason: String,
    },

    /// The graph does not fit, refused BEFORE anything was read: the snapshot header's estimate
    /// of the loaded graph (plus, with a tracking allocator, the live heap) is larger than the
    /// process memory ceiling `memory.limit` or a stricter
    /// [`ReadOptions::with_memory_limit`](super::ReadOptions::with_memory_limit). Nothing was
    /// loaded or changed. A graph that grows past the ceiling WHILE it is read (the estimate
    /// passed) stops with [`PersistError::Graph`] holding a
    /// `GraphError::ResourceLimitExceeded` instead.
    #[error(
        "The {operation} needs about {needed} bytes in memory; the {setting} allows {limit} bytes{}",
        in_use_detail(*.in_use)
    )]
    #[non_exhaustive]
    MemoryBudget {
        /// The estimate from the snapshot header.
        needed: u64,
        /// The bound that refused it, in bytes.
        limit: u64,
        /// What was refused: `"snapshot load"`, `"store open"`, `"recovery"` or
        /// `"checkpoint"`.
        operation: &'static str,
        /// The process's live heap at the check when a tracking allocator counts it; the
        /// smallest bound that passes is `in_use + needed`.
        in_use: Option<u64>,
        /// The bound that refused it: `"memory.limit"` (the process ceiling) or
        /// `"ReadOptions::with_memory_limit"`, whichever was lower.
        setting: &'static str,
    },

    /// A journal belongs to another graph lineage than the snapshot (or the first journal).
    #[error("Journal {journal} belongs to graph {found}, not to graph {expected}")]
    #[non_exhaustive]
    LineageMismatch {
        /// The index of the journal in the recovery's list.
        journal: usize,
        /// The lineage id the recovery expects (canonical UUID text).
        expected: String,
        /// The lineage id in the journal header.
        found: String,
    },

    /// A layer snapshot (format spec 7.5, segment kind 128) was loaded over another base than
    /// the one the layer was built over ([`BaseRef`](crate::storage::BaseRef): lineage id,
    /// commit sequence number, commit time). Nothing was loaded.
    #[error(
        "This layer was built over base {expected}, the given base is {given}; rebuild the layer \
         over the given base, or load it over the base it was built on"
    )]
    #[non_exhaustive]
    LayerBaseMismatch {
        /// The base the layer snapshot names (boxed: keeps `PersistError` small).
        expected: Box<crate::graph::BaseRef>,
        /// The base of the layer it was loaded into.
        given: Box<crate::graph::BaseRef>,
    },

    /// The snapshot and the storage it is loaded into are of different kinds: a layer snapshot
    /// (it holds only a layer's changes to its base, format spec 7.5 segment kind 128) loaded
    /// as a whole graph, or a whole-graph snapshot loaded into a layer. Nothing was loaded.
    #[error("{reason}")]
    #[non_exhaustive]
    SnapshotKindMismatch {
        /// Which kind the snapshot is and what it was loaded into.
        reason: String,
    },

    /// The journals do not continue the snapshot without a gap: a commit is missing.
    #[error("Journal {journal} at byte {offset}: expected commit {expected}, found commit {found}")]
    #[non_exhaustive]
    Gap {
        /// The index of the journal in the recovery's list.
        journal: usize,
        /// The byte offset of the record in that journal.
        offset: u64,
        /// The commit sequence number that should come next.
        expected: u64,
        /// The commit sequence number found instead.
        found: u64,
    },

    /// The recovery target is not in the snapshot and journals given.
    #[error("Recovery target {target} not reached: {reason}")]
    #[non_exhaustive]
    TargetNotReached {
        /// The target as text (`commit 12`, `time 1760000000000000`, `mark "x"`).
        target: String,
        /// Why.
        reason: String,
    },

    /// A value or record cannot be written in the format (a vertex as a property value, a
    /// record larger than 4 GiB, a value nested too deeply).
    #[error("Cannot encode {what}: {reason}")]
    #[non_exhaustive]
    Encode {
        /// What was being encoded.
        what: String,
        /// Why it cannot be.
        reason: String,
    },

    /// One commit is too large for the journal: its record body (every mutation of the unit
    /// with its before and after values, before compression) needs more than the largest
    /// number of parts of one commit (format spec 9.3.1: 2^20 parts of 64 MiB, 64 TiB). The
    /// journal refuses (vetoes) the commit, so the unit is rolled back and nothing is written;
    /// the journal stays usable. Split the work into several smaller units.
    #[error(
        "Commit {commit_seq} is too large for the journal: its uncompressed record body is \
         {bytes} bytes, more than the limit of {limit} bytes per commit"
    )]
    #[non_exhaustive]
    CommitTooLarge {
        /// The sequence number the refused commit would have had.
        commit_seq: u64,
        /// The size of its uncompressed record body.
        bytes: usize,
        /// The limit per commit: the part size times the largest number of parts (saturating
        /// at `usize::MAX`).
        limit: usize,
    },

    /// The journal stopped accepting writes after a failed write or sync: the outcome of the
    /// failed commit on disk is unknown, so nothing may follow it.
    #[error("The journal is poisoned by an earlier failure: {reason}")]
    #[non_exhaustive]
    Poisoned {
        /// The earlier failure.
        reason: String,
    },

    /// The Store directory is locked by another writer (another process, or another `Store`
    /// of this process): one directory has one writer.
    #[error("The store {path} is in use: another writer holds its lock")]
    #[non_exhaustive]
    Locked {
        /// The store directory.
        path: String,
    },

    /// The directory is not a Store (no valid `GRAPH` file).
    #[error("{path} is not a Graphersal store: {reason}")]
    #[non_exhaustive]
    NotAStore {
        /// The directory.
        path: String,
        /// Why.
        reason: String,
    },

    /// A new store (a [`Store::create`](super::Store::create), the target of a
    /// [`Store::convert`](super::Store::convert)) needs a new or empty directory, and this one
    /// holds something (perhaps a store already).
    #[error("Cannot create a store in {path}: the directory is not empty")]
    #[non_exhaustive]
    DirectoryNotEmpty {
        /// The directory.
        path: String,
    },

    /// The Store was written by an older store format version (its `GRAPH` file is valid but
    /// of an older version): this build does not open it as it is. `help()` names the
    /// converter for a released version ([`Store::upgrade`](super::Store::upgrade), CLI
    /// `graphersal store upgrade`, which needs no older Graphersal), and for a pre-release
    /// version the migration through a packed snapshot written by the Graphersal that made it.
    #[error(
        "The store {path} has the older format version {found}; this build reads and writes \
         only version {supported}"
    )]
    #[non_exhaustive]
    OlderFormat {
        /// The store directory (or file).
        path: String,
        /// The version in its `GRAPH` file.
        found: u32,
        /// The version this build reads and writes.
        supported: u32,
    },

    /// A Store operation cannot be done in the store's current state (a snapshot name already
    /// taken, a backup running during a prune, the store closed, ...). `cause` says which, for
    /// a caller that reacts to it; `help()` gives the advice per cause.
    #[error("Cannot {operation}: {reason}")]
    #[non_exhaustive]
    Store {
        /// The operation.
        operation: &'static str,
        /// Why not, as one of a closed set of causes.
        cause: StoreFailure,
        /// Why not, in words (names the commit, the snapshot, the entry, ...).
        reason: String,
    },

    /// The store opened in maintenance mode: damage was found when it was opened, so it is
    /// read-only (format spec 13). Commits, marks, checkpoints, prune and rollback are refused.
    #[error(
        "The store {path} is in maintenance mode: {damage} damaged item(s) were found when it \
         was opened, so it is read-only"
    )]
    #[non_exhaustive]
    Maintenance {
        /// The store directory.
        path: String,
        /// How many damaged items the scan found.
        damage: usize,
    },

    /// The store holds something this version does not know and must not write around: a
    /// critical definition of an unknown kind (a property index of a newer version, ...) or a
    /// snapshot file of a critical unknown segment kind (format spec 16 rule 3). It opens
    /// read-only: the data is readable, commits, marks, checkpoints, prune and rollback are
    /// refused.
    #[error("The store {path} is read-only: {reason}")]
    #[non_exhaustive]
    ReadOnly {
        /// The store directory.
        path: String,
        /// What makes it read-only.
        reason: String,
    },

    /// The directory is a backup (its `GRAPH` file carries the backup marker, format spec 12.6):
    /// it opens read-only, so nothing writes to it by accident. Restoring it
    /// ([`Store::restore_backup`](super::Store::restore_backup)) makes it the live store.
    #[error("{path} is a backup (up to commit {commit_seq}): it opens read-only")]
    #[non_exhaustive]
    IsBackup {
        /// The backup directory.
        path: String,
        /// The last commit it holds.
        commit_seq: u64,
    },

    /// A backup was refused (format spec 12.7): the target directory holds a backup of another
    /// graph, of a different store (a fork, repair or copy of the backed-up store: another
    /// store id), one the store was rolled back behind, a store that is not a backup, or the
    /// store no longer has the WAL an increment needs. The target is left as it was.
    #[error("Cannot back up the store: {reason}")]
    #[non_exhaustive]
    BackupRefused {
        /// Why.
        reason: String,
    },

    /// A backup stopped on damage (format spec 12.6): a checksum of what it copies failed in
    /// the store (the source) or in the copy it wrote (the backup). Nothing of the failed
    /// backup is kept: a new backup directory is removed, an increment is rolled back. The
    /// details (which side, the problems as [`Store::verify`](super::Store::verify) reports
    /// them) are in [`BackupDamage`].
    #[error("{0}")]
    BackupDamaged(Box<BackupDamage>),

    /// The open store found damage on disk (a backup, a checkpoint or a verification found
    /// it) and its damage policy is `maintenance` (the default, format spec 5.2 bit 5): it is
    /// read-only from then on. Commits, marks, checkpoints, prune and rollback are refused;
    /// reading and a backup from memory work.
    #[error(
        "The store {path} is read-only: {found_by} found damage on disk ({problems} problem(s)) \
         and its damage policy is \"maintenance\""
    )]
    #[non_exhaustive]
    DamageFound {
        /// The store directory.
        path: String,
        /// What found it first: `"backup"`, `"checkpoint"` or `"verify"`.
        found_by: String,
        /// How many problems it found.
        problems: usize,
    },

    /// A graph operation failed while loading or replaying (a journal record that does not
    /// apply, a sequence overflow, registering the journal).
    #[error(transparent)]
    Graph(#[from] GraphError),

    /// The system journal could not answer (book page "System Journal"); the store itself is
    /// not affected.
    #[error(transparent)]
    Journal(#[from] crate::graph::system_journal::JournalError),
}

/// Which copy a [`BackupDamage`] was found in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DamageSide {
    /// The store being backed up: repair the store (never the backup).
    Store,
    /// The backup directory or archive: the copy written did not read back intact, or the
    /// backup an increment continues is damaged. The store is not affected.
    Backup,
}

/// The details of [`PersistError::BackupDamaged`]: where the damage is and what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackupDamage {
    /// Where the damage is.
    pub side: DamageSide,
    /// The store being backed up (its location).
    pub store: String,
    /// The backup directory or archive.
    pub backup: String,
    /// The problems, as [`Store::verify`](super::Store::verify) reports them (paths relative to
    /// the store, or to the backup for [`DamageSide::Backup`]).
    pub problems: Vec<super::VerifyProblem>,
    /// The store is open in this process with an intact graph in memory: a backup from memory
    /// ([`Store::backup_from_memory`](super::Store::backup_from_memory)) can save it.
    pub from_memory: bool,
}

impl std::fmt::Display for BackupDamage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let first = self.problems.first().map_or_else(String::new, |p| {
            format!(
                ": {}{}: {}",
                p.path,
                p.offset
                    .map(|o| format!(" at byte {o}"))
                    .unwrap_or_default(),
                p.reason
            )
        });
        let more = match self.problems.len() {
            0 | 1 => String::new(),
            n => format!(" (and {} more problem(s))", n - 1),
        };
        match self.side {
            DamageSide::Store => write!(
                f,
                "The backup stopped: the store {} is damaged{first}{more}; nothing of the \
                 backup into {} was kept",
                self.store, self.backup
            ),
            DamageSide::Backup => write!(
                f,
                "The backup stopped: the backup {} does not verify{first}{more}; nothing of \
                 this backup was kept, the store is not affected",
                self.backup
            ),
        }
    }
}

/// Why a Store operation was refused: the `cause` of [`PersistError::Store`].
///
/// A caller (a server, a front end) can `match` on it; [`StoreFailure::name`] is its stable
/// snake_case name (the Python exception's `cause` attribute).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StoreFailure {
    /// The store was closed ([`Store::close`](super::Store::close) or
    /// [`Store::shutdown`](super::Store::shutdown)): it accepts no more operations.
    Closed,
    /// An internal lock of the open store is poisoned: a thread panicked while it held it.
    LockPoisoned,
    /// The name is already used: by another snapshot, or (a mark) by a mark whose history a
    /// prune removed (mark names stay unique along the store's whole history).
    NameTaken,
    /// A snapshot name is longer than 255 bytes.
    NameTooLong,
    /// A snapshot at the current commit already exists under another name: a checkpoint with
    /// a new name needs a commit after it.
    SnapshotExists,
    /// The store has no snapshot (at the commit asked for).
    NoSnapshot,
    /// A prune was asked while a backup copies the store's files.
    BackupRunning,
    /// A backup was asked while a prune deletes the store's files.
    PruneRunning,
    /// A rollback or an attic change was asked while a backup, a verification, a fork or an export
    /// reads the store's files.
    FilesInUse,
    /// A rollback target at or after the current commit (or no commit after it in the WAL):
    /// there is nothing to roll back.
    NothingAfterTarget,
    /// No attic entry has that id (or the id is not an attic entry name).
    UnknownAtticEntry,
    /// The store's lineage changed since the attic entry's rollback (another rollback or
    /// restore came after it), so the entry cannot be restored or read as part of the chain.
    AtticLineageChanged,
    /// Commits or marks were made since the attic entry's rollback, so it cannot be restored.
    ChangedSinceRollback,
    /// The base snapshot an attic entry continues is missing from the store.
    AtticBaseMissing,
    /// The directory is a store, not a backup (a backup-only operation such as
    /// [`Store::prune_backup`](super::Store::prune_backup)).
    NotABackup,
    /// A snapshot a prune would keep fails verification: nothing was removed.
    KeptSnapshotDamaged,
    /// A copy just written (a converted or a repaired store) does not verify.
    CopyDoesNotVerify,
    /// A file of the store changed or vanished while the operation read it (another process
    /// or a person changed the store's files).
    ChangedConcurrently,
    /// Syncing the journal, or writing a checkpoint record into it, failed.
    JournalSyncFailed,
    /// The graph's storage does not claim a capability a Store needs to journal it
    /// ([`StorageCapabilities::atomic`](crate::graph::StorageCapabilities) and `change_capture`):
    /// without them a journal cannot honour a veto.
    MissingCapability,
    /// The files of an in-place rollback or attic restore were changed, but loading the new
    /// state into the open graph failed (an I/O error, damage, out of memory, the storage
    /// refusing the data). The graph in memory was emptied (never a partial state), the store
    /// is stopped ([`Store::stopped_reason`](super::Store::stopped_reason)) and writes nothing
    /// more; the files on disk are intact and the change completes (or is undone) at the next
    /// open.
    ReloadFailed,
    /// The store stopped after an in-place rollback or attic restore failed part-way
    /// ([`Store::stopped_reason`](super::Store::stopped_reason)): it writes nothing more until
    /// it is closed and opened again, which completes or undoes the change.
    Stopped,
    /// A store to upgrade ([`Store::upgrade`](super::Store::upgrade)) already has the current
    /// store format version: a copying upgrade has nothing to convert.
    AlreadyCurrent,
    /// A store to upgrade ([`Store::upgrade`](super::Store::upgrade),
    /// [`Store::upgrade_in_place`](super::Store::upgrade_in_place)) does not verify: nothing
    /// was written; repair it into a new current store instead.
    DamagedSource,
    /// The store format version of a store to upgrade in place
    /// ([`Store::upgrade_in_place`](super::Store::upgrade_in_place)) is upgraded only into a NEW
    /// copy (the upgrade table, format spec 15.1): nothing was written.
    UpgradeNeedsCopy,
    /// The store holds no embedding model of that identity or id (format spec 4.5).
    UnknownModel,
    /// An embedding model to add is not usable: a file name or role is missing or not
    /// allowed, a file is too large, the repository or licence is not a valid name.
    InvalidModel,
    /// A blob an operation needs (format spec 4.6) is missing from the store, or is named by
    /// the hash algorithm of a newer version. Blob damage is never store damage: everything
    /// that does not need the blob goes on.
    BlobUnavailable,
    /// A blob an operation needs (format spec 4.6) is damaged: its length, CRC-32C or hash is
    /// not its reference's. Blob damage is never store damage.
    BlobDamaged,
    /// An embedding model the current schema needs (a vector property's `embedder`) cannot be
    /// used: its definition is missing, or its blob is missing or damaged (format spec 4.5).
    /// The store does not open, in any mode, until the model is imported again or the store
    /// is restored.
    ModelUnavailable,
    /// An embedding model the current schema needs does not fit under the process memory
    /// ceiling (its size is known from its definition before anything is read): the store
    /// does not open. The message names the smallest ceiling that fits.
    ModelDoesNotFit,
    /// An embedding model cannot be removed: the current schema needs it (a vector property's
    /// `embedder`). The message names the properties.
    ModelInUse,
    /// Another revision of the model's repository is in the store: an import of a new revision
    /// replaces the current one only when asked to (`ImportModelOptions::with_replace`).
    ModelRevisionExists,
    /// An embedding model a store of store format version 3 (Graphersal 0.4.0) keeps under
    /// `models/` is damaged or incomplete (a file missing, resized or changed against its
    /// manifest, a manifest that does not parse) or cannot be converted into a blob: the
    /// upgrade ([`Store::upgrade`](super::Store::upgrade),
    /// [`Store::upgrade_in_place`](super::Store::upgrade_in_place)) wrote nothing.
    UpgradeModelDamaged,
    /// The automatic checkpoint run by [`Store::run_due_checkpoint`](super::Store::run_due_checkpoint)
    /// failed with a graph error: the copy [`Store::last_auto_checkpoint_error`](super::Store::last_auto_checkpoint_error)
    /// keeps of it (the caller of `run_due_checkpoint` got the error itself). Every other
    /// failure of an automatic checkpoint is kept as it was raised.
    AutoCheckpointFailed,
    /// The store is a LAYER store (format spec 7.5: it holds only a layer's changes to a frozen
    /// base) and the operation does not work on one: it opens only with
    /// [`Store::open_layer`](super::Store::open_layer) and its base; the plain forms that would
    /// load it over no base (`open_read_only`, `open_backup`, `checkpoint_dir`, `fork_dir`,
    /// `attic_fork_dir`) refuse it (their layer forms take the base), and the repair,
    /// maintenance mode and the closed-store model commits do not work on layer stores.
    LayerStore,
    /// The operation was cancelled through its [`CancelToken`](crate::exec::CancelToken) (a
    /// verification with [`VerifyOptions::with_cancel`](super::VerifyOptions::with_cancel)):
    /// it stopped at its next check and reported nothing; the store is unchanged.
    Cancelled,
}

impl StoreFailure {
    /// The stable snake_case name of the cause (`"name_taken"`, `"backup_running"`, ...).
    pub fn name(self) -> &'static str {
        match self {
            StoreFailure::Closed => "closed",
            StoreFailure::LockPoisoned => "lock_poisoned",
            StoreFailure::NameTaken => "name_taken",
            StoreFailure::NameTooLong => "name_too_long",
            StoreFailure::SnapshotExists => "snapshot_exists",
            StoreFailure::NoSnapshot => "no_snapshot",
            StoreFailure::BackupRunning => "backup_running",
            StoreFailure::PruneRunning => "prune_running",
            StoreFailure::FilesInUse => "files_in_use",
            StoreFailure::NothingAfterTarget => "nothing_after_target",
            StoreFailure::UnknownAtticEntry => "unknown_attic_entry",
            StoreFailure::AtticLineageChanged => "attic_lineage_changed",
            StoreFailure::ChangedSinceRollback => "changed_since_rollback",
            StoreFailure::AtticBaseMissing => "attic_base_missing",
            StoreFailure::NotABackup => "not_a_backup",
            StoreFailure::KeptSnapshotDamaged => "kept_snapshot_damaged",
            StoreFailure::CopyDoesNotVerify => "copy_does_not_verify",
            StoreFailure::ChangedConcurrently => "changed_concurrently",
            StoreFailure::JournalSyncFailed => "journal_sync_failed",
            StoreFailure::MissingCapability => "missing_capability",
            StoreFailure::ReloadFailed => "reload_failed",
            StoreFailure::Stopped => "stopped",
            StoreFailure::AlreadyCurrent => "already_current",
            StoreFailure::DamagedSource => "damaged_source",
            StoreFailure::UpgradeNeedsCopy => "upgrade_needs_copy",
            StoreFailure::UnknownModel => "unknown_model",
            StoreFailure::InvalidModel => "invalid_model",
            StoreFailure::BlobUnavailable => "blob_unavailable",
            StoreFailure::BlobDamaged => "blob_damaged",
            StoreFailure::ModelUnavailable => "model_unavailable",
            StoreFailure::ModelDoesNotFit => "model_does_not_fit",
            StoreFailure::ModelInUse => "model_in_use",
            StoreFailure::ModelRevisionExists => "model_revision_exists",
            StoreFailure::UpgradeModelDamaged => "upgrade_model_damaged",
            StoreFailure::AutoCheckpointFailed => "auto_checkpoint_failed",
            StoreFailure::LayerStore => "layer_store",
            StoreFailure::Cancelled => "cancelled",
        }
    }

    /// The advice for this cause: the `help()` of [`PersistError::Store`], in the note layout
    /// (the prose first, then every CLI command on its own line under a `# comment`).
    fn advice(self) -> String {
        match self {
            StoreFailure::Closed => help_text(
                "The store was closed (Store::close or Store::shutdown) and accepts no more \
                 operations. Open it again (Store::open) and repeat the operation.",
                &[("open the store again", "graphersal --graph <dir>")],
            ),
            StoreFailure::LockPoisoned => {
                "A thread panicked while it held a lock of this open store, so its state in \
                 memory cannot be trusted. End the process (or drop the store) and open the \
                 store again: recovery continues from the last durable commit."
                    .to_string()
            }
            StoreFailure::NameTaken => help_text(
                "Choose another name. Snapshot names are unique in the store \
                 (Store::snapshots); mark names are unique along the store's whole history, \
                 also those of marks a prune made unreachable (Store::marks).",
                &[
                    (
                        "list the snapshots and their names",
                        "graphersal store list <dir>",
                    ),
                    ("list the marks", "graphersal store marks <dir>"),
                ],
            ),
            StoreFailure::NameTooLong => {
                "Use a snapshot name of at most 255 bytes (UTF-8).".to_string()
            }
            StoreFailure::SnapshotExists => help_text(
                "A commit has at most one snapshot, and the one at the current commit has \
                 another name. Commit something first, or checkpoint without a name (or with \
                 that snapshot's name), which returns the existing snapshot.",
                &[("list the snapshots", "graphersal store list <dir>")],
            ),
            StoreFailure::NoSnapshot => help_text(
                "Name a commit that has a snapshot (Store::snapshots), or write one first \
                 (Store::checkpoint).",
                &[
                    ("list the snapshots", "graphersal store list <dir>"),
                    ("write a snapshot", "graphersal store checkpoint <dir>"),
                ],
            ),
            StoreFailure::BackupRunning => help_text(
                "A backup is copying the store's files, and a prune would delete some of them. \
                 Prune again when the backup has finished (Store::prune). A verification, a fork \
                 or an export holds a prune off the same way.",
                &[(
                    "prune again once the backup has finished",
                    "graphersal store prune <dir> --up-to <commit>",
                )],
            ),
            StoreFailure::PruneRunning => help_text(
                "A prune or a rollback is changing files of the store. Back up again when it has \
                 finished (Store::backup); the same for a verification, a fork or an export.",
                &[(
                    "back up again once the prune has finished",
                    "graphersal store backup <dir> <backup_dir>",
                )],
            ),
            StoreFailure::FilesInUse => help_text(
                "A backup, a verification, a fork or an export is reading the store's files, and \
                 this operation would move or remove some of them. Nothing was changed: run it again when that has \
                 finished.",
                &[],
            ),
            StoreFailure::NothingAfterTarget => help_text(
                "A rollback goes back in time: choose a target before the current commit \
                 (Store::info, Store::marks).",
                &[
                    ("show the current commit", "graphersal store info <dir>"),
                    ("list the marks", "graphersal store marks <dir>"),
                ],
            ),
            StoreFailure::UnknownAtticEntry => help_text(
                "Name an existing attic entry by its id (Store::attic_list).",
                &[(
                    "list the attic entries",
                    "graphersal store attic <dir> list",
                )],
            ),
            StoreFailure::AtticLineageChanged => help_text(
                "Another rollback or restore came after this entry's rollback, and attic \
                 entries restore newest first: restore the newer entry first, or fork this one \
                 into a new store (Store::attic_fork).",
                &[
                    (
                        "restore the newer entry first (the message names it)",
                        "graphersal store attic <dir> restore <newer_id>",
                    ),
                    (
                        "or fork this entry into a new store",
                        "graphersal store attic <dir> fork <id> <new_dir>",
                    ),
                ],
            ),
            StoreFailure::ChangedSinceRollback => help_text(
                "A restore would drop what was committed or marked since the rollback. Fork the \
                 entry into a new store instead (Store::attic_fork).",
                &[(
                    "fork the entry into a new store",
                    "graphersal store attic <dir> fork <id> <new_dir>",
                )],
            ),
            StoreFailure::AtticBaseMissing => help_text(
                "The snapshot the attic entry continues is gone from the store (removed by hand, \
                 or damaged). Check the store (Store::verify); when the entry is needed, take it \
                 from a backup of the store, else remove it (Store::attic_remove).",
                &[
                    ("check the store", "graphersal store verify <dir>"),
                    (
                        "remove the entry from the attic",
                        "graphersal store attic <dir> remove <id>",
                    ),
                ],
            ),
            StoreFailure::NotABackup => help_text(
                "The directory is a live store, not a backup: open it as a store (Store::open) \
                 and prune it with Store::prune.",
                &[
                    ("open it as a store", "graphersal --graph <dir>"),
                    ("prune it", "graphersal store prune <dir> --up-to <commit>"),
                ],
            ),
            StoreFailure::KeptSnapshotDamaged => help_text(
                "A snapshot the prune would keep is damaged, so nothing was removed (the older \
                 snapshots are its donors). Check the store (Store::verify) and build a repaired \
                 copy in a new directory (Store::repair_dir).",
                &[
                    ("check the store", "graphersal store verify <dir>"),
                    (
                        "build a repaired copy in a new directory",
                        "graphersal store repair <dir> --to <new_dir>",
                    ),
                ],
            ),
            StoreFailure::CopyDoesNotVerify => help_text(
                "The copy was written but did not read back intact: check the target disk \
                 (free space, I/O errors), remove the copy and repeat the operation into a new \
                 directory.",
                &[(
                    "list what failed in the copy",
                    "graphersal store verify <new_dir>",
                )],
            ),
            StoreFailure::ChangedConcurrently => help_text(
                "A file of the store changed or vanished while the operation read it: never \
                 change a store's files by hand or from another program. Repeat the operation; \
                 when it fails again, check the store (Store::verify).",
                &[("check the store", "graphersal store verify <dir>")],
            ),
            StoreFailure::JournalSyncFailed => {
                "Writing or syncing the journal failed (a full disk, an I/O error), so the \
                 journal refuses further commits. Fix the cause, then reopen the store: \
                 recovery continues from the last durable commit."
                    .to_string()
            }
            StoreFailure::MissingCapability => {
                "A Store journals every commit in a commit hook that runs before the commit is \
                 final, so the storage must roll a unit back on a veto and build a change set \
                 per commit: it must claim StorageCapabilities::atomic and change_capture. Keep \
                 the graph in a storage that does (TraversalGraph does), or implement both."
                    .to_string()
            }
            StoreFailure::ReloadFailed => help_text(
                "The graph in memory was emptied after the failed reload, so queries now read \
                 an empty graph, never a partial one; the store is stopped and writes nothing \
                 more. The files on disk are intact. Close the store and open it again (restart \
                 the server; CLI: run the command again): the open completes the rollback or \
                 restore (or undoes it) and loads the full graph. If the open fails too, check \
                 the disk and the store.",
                &[("check the store", "graphersal store verify <dir>")],
            ),
            StoreFailure::Stopped => {
                "An in-place rollback or attic restore failed part-way, so the store stopped: \
                 it writes nothing more (no commit, mark, checkpoint, prune or rollback). The \
                 files on disk are intact. Close the store and open it again (restart the \
                 server): the open completes the change (or undoes it) and the store is \
                 writable again."
                    .to_string()
            }
            StoreFailure::AlreadyCurrent => help_text(
                "The store already has the current format: open it as it is (Store::open). For \
                 a copy of it use Store::convert or a backup.",
                &[
                    ("open it as it is", "graphersal --graph <dir>"),
                    (
                        "copy it into a new store",
                        "graphersal store convert <dir> <new>",
                    ),
                    (
                        "or back it up",
                        "graphersal store backup <dir> <backup_dir>",
                    ),
                ],
            ),
            StoreFailure::DamagedSource => help_text(
                "Nothing was written: the upgrade only converts an intact store (the message \
                 lists the first problems the scrub found). Repair it instead: \
                 Store::repair_dir reads the older store and writes a NEW store of the current \
                 format with what is intact (it reports what was repaired, lost and diverged; \
                 the damaged store is never changed). Or restore a backup and upgrade that.",
                &[
                    (
                        "write a repaired store of the current format",
                        "graphersal store repair <dir> --to <new_dir>",
                    ),
                    (
                        "or upgrade a restored backup",
                        "graphersal store upgrade <backup_dir> <new_dir>",
                    ),
                ],
            ),
            StoreFailure::UpgradeNeedsCopy => help_text(
                "Nothing was written: an upgrade from this store format version changes more \
                 than the version word, so it is never done in place. Upgrade it into a NEW \
                 store (the older one stays as it is): Store::upgrade (Python \
                 graphersal.Store.upgrade(source, target)). The supported upgrades are listed \
                 in the format versions table of the book (persistence/store_versions.md).",
                &[(
                    "upgrade it into a new store",
                    "graphersal store upgrade <dir> <new_dir>",
                )],
            ),
            StoreFailure::UnknownModel => help_text(
                "List the models the store holds (Store::models) and name one of them by its \
                 repository (owner/name). A model enters a store only by an explicit import \
                 (Store::import_model).",
                &[
                    (
                        "list the models the store holds",
                        "graphersal store models <dir>",
                    ),
                    (
                        "download a model into the local models directory",
                        "graphersal embed-model download <repo>",
                    ),
                    (
                        "import it into the store",
                        "graphersal embed-model import <repo> --into <dir>",
                    ),
                ],
            ),
            StoreFailure::InvalidModel => help_text(
                "Nothing was added. A Model2Vec model is one config, one tokenizer and one \
                 weights file (config.json, tokenizer.json, model.safetensors), plus its card \
                 (README.md) and licence files; file names are 1 to 40 ASCII letters, digits, \
                 '.', '_' and '-'; the model needs its Hugging Face repository name \
                 (ImportModelOptions::with_repo; CLI --repo). Check the model directory and \
                 import it again (Store::import_model).",
                &[(
                    "import the model directory again",
                    "graphersal embed-model import <model_dir> --into <dir>",
                )],
            ),
            StoreFailure::ModelUnavailable => help_text(
                "The store is intact but does not open while a model its schema needs is \
                 missing or damaged. Get the model's files again and import them into the store \
                 (Store::import_model), or restore the store from a backup or a replica that \
                 holds the model.",
                &[
                    (
                        "download the model's files again",
                        "graphersal embed-model download <repo>",
                    ),
                    (
                        "import them into the store",
                        "graphersal embed-model import <repo> --into <dir> --replace",
                    ),
                ],
            ),
            StoreFailure::ModelDoesNotFit => {
                "Nothing was loaded. Raise the process memory ceiling to at least the minimum \
                 the message names (CLI --memory-limit; Rust exec::set_memory_limit; Python \
                 graphersal.set_memory_limit), or open the store on a machine with more memory."
                    .to_string()
            }
            StoreFailure::ModelInUse => {
                "Nothing was changed. The schema's vector properties named in the message use the \
                 model: re-embed them with another model, or drop the properties (or their \
                 `embedder`) from the schema first, then remove the model."
                    .to_string()
            }
            StoreFailure::ModelRevisionExists => help_text(
                "Nothing was changed. The store keeps one revision per repository. Import the new \
                 revision with replace (ImportModelOptions::with_replace(true)): it becomes the \
                 current revision (and the default if the old one was), the old definition is \
                 dropped in the same commit and its blob is removed by the next prune. Vectors \
                 the old revision made must be re-embedded (the message names their \
                 properties).",
                &[(
                    "import the new revision in place of the old one",
                    "graphersal embed-model import <repo> --into <dir> --replace",
                )],
            ),
            StoreFailure::UpgradeModelDamaged => help_text(
                "Nothing was written: the upgrade converts every embedding model the store keeps \
                 under models/ into a blob and refuses a damaged one before it changes anything \
                 (the message names the model and the file). Restore the model's directory \
                 models/<id> from a backup of the store and upgrade again; or move the damaged \
                 directory out of models/ (the store closed), upgrade, and import the model again \
                 afterwards (Store::import_model).",
                &[
                    (
                        "after the upgrade: download the model again",
                        "graphersal embed-model download <repo>",
                    ),
                    (
                        "import it into the upgraded store",
                        "graphersal embed-model import <repo> --into <dir>",
                    ),
                ],
            ),
            StoreFailure::BlobUnavailable | StoreFailure::BlobDamaged => help_text(
                "The store itself is intact and keeps working; only what needs this blob fails. \
                 List every missing or damaged blob (Store::verify). Any copy of a blob with the \
                 same hash is the same bytes: with the store closed, restore-blobs \
                 (Store::restore_blobs_from) copies every missing or damaged blob back from a \
                 backup, a ZIP backup, a .gsnap or another store, and checks it. Without a \
                 copy, a repair with --drop-damaged-blobs \
                 (RepairOptions::with_drop_damaged_blobs) builds a store without the \
                 definitions that reference them (refused while the schema needs one: change \
                 the schema first). By hand: copy the file into blobs/<2 hex>/<hash> (the name \
                 the error gives), or write the content again (Store::write_blob) where you \
                 still have it.",
                &[
                    (
                        "list every missing or damaged blob",
                        "graphersal store verify <dir>",
                    ),
                    (
                        "copy them back from a copy (the store closed)",
                        "graphersal store restore-blobs <dir> --from <backup|file.zip|file.gsnap|other store>",
                    ),
                    (
                        "or build a store without them",
                        "graphersal store repair <dir> --to <new_dir> --drop-damaged-blobs",
                    ),
                ],
            ),
            StoreFailure::AutoCheckpointFailed => help_text(
                "The automatic checkpoint failed; the commits are safe in the journal. It is \
                 tried again at the next commit while it is due (Store::run_due_checkpoint); a \
                 manual checkpoint reports the failure with its own help (Store::checkpoint).",
                &[(
                    "write a checkpoint by hand",
                    "graphersal store checkpoint <dir>",
                )],
            ),
            StoreFailure::LayerStore => help_text(
                "This store holds only a layer's changes to a frozen base, by element id: it \
                 is read only over that very base. Open the base (the Store or .gsnap the \
                 layer was built on, at that commit) and the layer store with \
                 Store::open_layer(dir, &base, options); the error names the base. What loads \
                 the layer from a closed store takes the base too: Store::open_layer_read_only, \
                 open_layer_backup, checkpoint_layer_dir, fork_layer_dir, \
                 attic_fork_layer_dir. A repair and the closed-store model commits do not work \
                 on layer stores: restore a backup of a damaged layer store, and change the \
                 embedding models in the base.",
                &[("show the store and its base", "graphersal store info <dir>")],
            ),
            StoreFailure::Cancelled => help_text(
                "The operation was cancelled through its CancelToken and stopped at its next \
                 check; it reported nothing and changed nothing in the store (a verification \
                 keeps in its record of verified files only what it read whole). Run it again \
                 to completion; an incremental verification (VerifyOptions::with_incremental) \
                 does not read again what was read before.",
                &[("verify the store", "graphersal store verify <dir>")],
            ),
        }
    }
}

/// `prose` in the note layout ([`NoteText`]), followed by every `(comment, command)` of
/// `commands` on lines of their own: the layout of every `help()` that names CLI commands.
pub(crate) fn help_text(prose: &str, commands: &[(&str, &str)]) -> String {
    commands
        .iter()
        .fold(NoteText::new(prose), |note, (comment, command)| {
            note.command(comment, command)
        })
        .finish()
}

impl std::fmt::Display for StoreFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl PersistError {
    pub(crate) fn io(context: &'static str, source: std::io::Error) -> Self {
        PersistError::Io { context, source }
    }

    /// A copy of this error, for a failure that is both returned and kept
    /// ([`Store::last_auto_checkpoint_error`](super::Store::last_auto_checkpoint_error) after
    /// [`Store::run_due_checkpoint`](super::Store::run_due_checkpoint)): exact, except that an
    /// I/O source keeps its kind and text only, and a graph error becomes
    /// [`StoreFailure::AutoCheckpointFailed`] with its text (a graph error cannot be copied).
    pub(crate) fn duplicate(&self) -> PersistError {
        match self {
            PersistError::Io { context, source } => PersistError::Io {
                context,
                source: std::io::Error::new(source.kind(), source.to_string()),
            },
            PersistError::Corrupt {
                location,
                offset,
                reason,
            } => PersistError::Corrupt {
                location: location.clone(),
                offset: *offset,
                reason: reason.clone(),
            },
            PersistError::UnsupportedVersion {
                location,
                found,
                supported,
            } => PersistError::UnsupportedVersion {
                location: location.clone(),
                found: *found,
                supported: *supported,
            },
            PersistError::UnsupportedContent {
                location,
                offset,
                reason,
            } => PersistError::UnsupportedContent {
                location: location.clone(),
                offset: *offset,
                reason: reason.clone(),
            },
            PersistError::MemoryBudget {
                needed,
                limit,
                operation,
                in_use,
                setting,
            } => PersistError::MemoryBudget {
                needed: *needed,
                limit: *limit,
                operation,
                in_use: *in_use,
                setting,
            },
            PersistError::LineageMismatch {
                journal,
                expected,
                found,
            } => PersistError::LineageMismatch {
                journal: *journal,
                expected: expected.clone(),
                found: found.clone(),
            },
            PersistError::LayerBaseMismatch { expected, given } => {
                PersistError::LayerBaseMismatch {
                    expected: expected.clone(),
                    given: given.clone(),
                }
            }
            PersistError::SnapshotKindMismatch { reason } => PersistError::SnapshotKindMismatch {
                reason: reason.clone(),
            },
            PersistError::Gap {
                journal,
                offset,
                expected,
                found,
            } => PersistError::Gap {
                journal: *journal,
                offset: *offset,
                expected: *expected,
                found: *found,
            },
            PersistError::TargetNotReached { target, reason } => PersistError::TargetNotReached {
                target: target.clone(),
                reason: reason.clone(),
            },
            PersistError::Encode { what, reason } => PersistError::Encode {
                what: what.clone(),
                reason: reason.clone(),
            },
            PersistError::CommitTooLarge {
                commit_seq,
                bytes,
                limit,
            } => PersistError::CommitTooLarge {
                commit_seq: *commit_seq,
                bytes: *bytes,
                limit: *limit,
            },
            PersistError::Poisoned { reason } => PersistError::Poisoned {
                reason: reason.clone(),
            },
            PersistError::Locked { path } => PersistError::Locked { path: path.clone() },
            PersistError::NotAStore { path, reason } => PersistError::NotAStore {
                path: path.clone(),
                reason: reason.clone(),
            },
            PersistError::DirectoryNotEmpty { path } => {
                PersistError::DirectoryNotEmpty { path: path.clone() }
            }
            PersistError::OlderFormat {
                path,
                found,
                supported,
            } => PersistError::OlderFormat {
                path: path.clone(),
                found: *found,
                supported: *supported,
            },
            PersistError::Store {
                operation,
                cause,
                reason,
            } => PersistError::Store {
                operation,
                cause: *cause,
                reason: reason.clone(),
            },
            PersistError::Maintenance { path, damage } => PersistError::Maintenance {
                path: path.clone(),
                damage: *damage,
            },
            PersistError::ReadOnly { path, reason } => PersistError::ReadOnly {
                path: path.clone(),
                reason: reason.clone(),
            },
            PersistError::IsBackup { path, commit_seq } => PersistError::IsBackup {
                path: path.clone(),
                commit_seq: *commit_seq,
            },
            PersistError::BackupRefused { reason } => PersistError::BackupRefused {
                reason: reason.clone(),
            },
            PersistError::BackupDamaged(damage) => PersistError::BackupDamaged(damage.clone()),
            PersistError::DamageFound {
                path,
                found_by,
                problems,
            } => PersistError::DamageFound {
                path: path.clone(),
                found_by: found_by.clone(),
                problems: *problems,
            },
            PersistError::Graph(err) => PersistError::store(
                "write the automatic checkpoint",
                StoreFailure::AutoCheckpointFailed,
                err.to_string(),
            ),
            PersistError::Journal(err) => PersistError::Journal(err.clone()),
        }
    }

    pub(crate) fn corrupt(
        location: impl Into<String>,
        offset: u64,
        reason: impl Into<String>,
    ) -> Self {
        PersistError::Corrupt {
            location: location.into(),
            offset,
            reason: reason.into(),
        }
    }

    pub(crate) fn unsupported_content(
        location: impl Into<String>,
        offset: u64,
        reason: impl Into<String>,
    ) -> Self {
        PersistError::UnsupportedContent {
            location: location.into(),
            offset,
            reason: reason.into(),
        }
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn store(
        operation: &'static str,
        cause: StoreFailure,
        reason: impl Into<String>,
    ) -> Self {
        PersistError::Store {
            operation,
            cause,
            reason: reason.into(),
        }
    }

    pub(crate) fn encode(what: impl Into<String>, reason: impl Into<String>) -> Self {
        PersistError::Encode {
            what: what.into(),
            reason: reason.into(),
        }
    }
}

impl DiagnosticError for PersistError {
    fn help(&self) -> Option<String> {
        Some(match self {
            PersistError::Io { source, .. } => {
                // A read refused by the memory ceiling carries its GraphError inside.
                if let Some(help) = source
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<GraphError>())
                    .and_then(|inner| inner.help())
                {
                    return Some(help);
                }
                "Check that the file or stream is readable and writable, and that the disk is \
                 not full; then repeat the operation."
                    .to_string()
            }
            PersistError::Corrupt { .. } => help_text(
                "The bytes were damaged or are not a Graphersal snapshot or journal. Load an \
                 older copy (another snapshot, a backup); a damaged journal record is never \
                 skipped silently, because the commits after it depend on it. A Store with \
                 damage opens read-only in maintenance mode; build a repaired copy with \
                 Store::repair_to.",
                &[(
                    "build a repaired copy of a store in a new directory",
                    "graphersal store repair <dir> --to <new_dir>",
                )],
            ),
            PersistError::UnsupportedVersion { .. } => "The store or file was written by a \
                 newer Graphersal; open it with that version (or a later one). It is not \
                 damaged: this build refuses it without reading further or changing anything, \
                 and it is never opened in maintenance mode, repaired or upgraded here (a \
                 repair by this build would lose what it cannot read)."
                .to_string(),
            PersistError::UnsupportedContent { .. } => "The store or file holds content a \
                 newer Graphersal wrote (its checksum is valid, so the bytes are intact); open \
                 it with that version (or a later one). It is not damaged: this build changes \
                 nothing, and it never repairs it (a repair by this build would drop what it \
                 cannot read). Do not repair it (store repair) with this version."
                .to_string(),
            PersistError::MemoryBudget {
                needed,
                limit,
                operation,
                in_use,
                setting,
            } => memory_budget_help(operation, *needed, *limit, *in_use, setting),
            PersistError::LineageMismatch { .. } => "Recover each graph from its own snapshot \
                 and journals: a journal is replayed only onto a snapshot of the same graph \
                 lineage (graph_id)."
                .to_string(),
            PersistError::LayerBaseMismatch { expected, .. } => format!(
                "A layer snapshot holds only the layer's changes to its base, by element id, \
                 so it loads only over the very base it was built on: {expected}. Load that \
                 base (the Store or .gsnap it was saved as, at that commit) and read the layer \
                 over it (persist::read_layer_snapshot), or rebuild the layer over the new \
                 base: apply its changes again, or export the old layer whole and start over."
            ),
            PersistError::SnapshotKindMismatch { .. } => "A layer snapshot holds only a layer's \
                 changes to its base: read it over that base with persist::read_layer_snapshot \
                 (or read_snapshot_into an empty LayeredGraph over it). A whole-graph snapshot \
                 is read with persist::read_snapshot (or TraversalGraph::read_snapshot)."
                .to_string(),
            PersistError::Gap { .. } => "Pass every journal written since the snapshot, in \
                 order; when a journal file is lost, recover to a target before the gap \
                 (RecoveryTarget::CommitSeq)."
                .to_string(),
            PersistError::TargetNotReached { .. } => "Choose a target between the snapshot's \
                 position and the end of the journals (RecoveryReport lists the marks and the \
                 last commit), or pass an older snapshot for an earlier target."
                .to_string(),
            PersistError::Encode { .. } => "Only storable property values (null, booleans, \
                 numbers, strings, uuids, arrays and string-keyed objects) can be persisted."
                .to_string(),
            PersistError::CommitTooLarge { .. } => "The journal writes a large commit in \
                 parts of 64 MiB before compression, at most 1048576 parts (64 TiB), and a \
                 unit's commit holds all its changes, dropped elements with their full \
                 properties included; this unit needs more parts. The whole unit was rolled \
                 back and nothing was written; the journal keeps working. Split the \
                 work into several smaller units: in the web playground, which runs a whole \
                 script as one unit, drop the old data in a run of its own (for example \
                 g.v().drop().iterate()) and create the new data over several runs (for example \
                 a part of the input per run); in the CLI, Python and Rust each traversal is \
                 already its own unit, so split a single huge traversal (drop or load in \
                 batches), and in Rust keep transaction(..) blocks and whole-script units \
                 (script::eval_value_atomic) below the limit."
                .to_string(),
            PersistError::Poisoned { .. } => "Recover the graph from its snapshot and journal \
                 (persist::recover) and attach a new journal; the poisoned one accepts no more \
                 commits. A Store: reopen it (the refused record was cut off, or its position \
                 recorded, so it is never replayed); check the disk first."
                .to_string(),
            PersistError::Locked { .. } => help_text(
                "Close the other writer first (stop the server or the program that has the \
                 store open). To only read the data while it runs, use Store::open_read_only \
                 (CLI: store info, list and backup work on a store in use). A change of a \
                 closed store's catalog (embed-model import --into, store models remove; \
                 Store::import_model_dir and its kin) needs the lock too: make it on the open \
                 store instead (Store::import_model, Store::remove_model, \
                 Store::set_default_model; the dev server's Store menu), or close it first.",
                &[
                    (
                        "show what a store in use holds",
                        "graphersal store info <dir>",
                    ),
                    ("list its snapshots", "graphersal store list <dir>"),
                    ("back it up", "graphersal store backup <dir> <backup_dir>"),
                ],
            ),
            PersistError::NotAStore { .. } => help_text(
                "Create a store with Store::create, or name the directory of an existing store \
                 (it holds a GRAPH file).",
                &[
                    ("create a store", "graphersal store create <dir>"),
                    (
                        "or create it while opening it",
                        "graphersal --graph <dir> --create-store",
                    ),
                ],
            ),
            PersistError::DirectoryNotEmpty { path } => help_text(
                "Choose an empty or new directory for the new store, or open the existing store \
                 if it is one (Store::open).",
                &[
                    (
                        "show what it holds",
                        &format!("graphersal store info {path}"),
                    ),
                    ("open it", &format!("graphersal --graph {path}")),
                ],
            ),
            PersistError::OlderFormat { path, found, .. }
                if super::store::upgradable_from(*found) =>
            {
                help_text(
                    "Upgrade it with this build; no older Graphersal is needed: into a new \
                     store (the older one stays as it is; a <new_file>.gstore path for one \
                     file), or in place (back it up first: afterwards the older Graphersal no \
                     longer opens it). In Rust Store::upgrade / Store::upgrade_in_place, in \
                     Python graphersal.Store.upgrade. Everything is carried: the graph, schema \
                     and catalog, the history, marks, attic entries and the store's identity; a \
                     backup directory stays a backup. The embedding models of a Graphersal 0.4.0 \
                     store (its models/ directory) become blobs with one catalog definition \
                     each, added by one commit. The store is verified first; a damaged one is \
                     refused (a repair writes a repaired store of the current format).",
                    &[
                        (
                            "upgrade into a new store",
                            &format!("graphersal store upgrade {path} <new_dir>"),
                        ),
                        (
                            "or upgrade in place",
                            &format!("graphersal store upgrade {path} --in-place"),
                        ),
                        (
                            "a damaged store: write a repaired store of the current format",
                            &format!("graphersal store repair {path} --to <new_dir>"),
                        ),
                    ],
                )
            }
            PersistError::OlderFormat { path, .. } => help_text(
                "This is a pre-release store format the converter does not read. Migrate it \
                 through a packed snapshot: export its current state with the Graphersal that \
                 wrote the store (the older binary; the store closed), then create a new store \
                 from it with this build (a <new_file>.gstore path or --single-file for one \
                 file). The new store has the graph, its schema and its catalog; marks, attic \
                 entries and backups are not carried, so keep the old store until the new one \
                 is verified and backed up.",
                &[
                    (
                        "with the older binary: export the current state",
                        &format!(
                            "graphersal --graph {path} -e 'g.export_snapshot(\"graph.gsnap\")'"
                        ),
                    ),
                    (
                        "with this build: create a new store from it",
                        "graphersal store create <new_dir> --from graph.gsnap",
                    ),
                ],
            ),
            PersistError::Store { cause, .. } => cause.advice(),
            PersistError::Maintenance { path, .. } => help_text(
                "Read what is intact (the data stays queryable). The damage report lists the \
                 damaged files, chunks and records and their donors (Store::maintenance). Build \
                 a repaired copy in ANOTHER directory with Store::repair_to: it reports what was \
                 repaired, lost and diverged; the damaged files are never changed. Then use the \
                 repaired store, or restore a backup.",
                &[
                    (
                        "show the damage report",
                        &format!("graphersal store verify {path}"),
                    ),
                    (
                        "build a repaired copy in another directory",
                        &format!("graphersal store repair {path} --to <new_dir>"),
                    ),
                ],
            ),
            PersistError::ReadOnly { path, .. } => help_text(
                "The store was written by a newer Graphersal that maintains something this \
                 version does not know; a write from this version would leave it inconsistent. \
                 Read the data here (queries work), and open the store read-write with that \
                 newer version. A backup copies it byte for byte; a fork keeps a critical \
                 definition and stays read-only for this version (a graph schema of a newer \
                 version cannot be forked here: this version would drop it). Never repair it \
                 (store repair) with this version.",
                &[(
                    "show the store's position",
                    &format!("graphersal store info {path}"),
                )],
            ),
            PersistError::IsBackup { path, .. } => help_text(
                "Read it read-only: Store::open_backup or Store::open_read_only (CLI: store \
                 info, list, verify and export work on it too). When the original store is \
                 lost and you continue from the backup, make it the live store with the same \
                 graph id (Store::restore_backup). For an independent writable copy, fork it \
                 (Store::fork_dir).",
                &[
                    ("open it read-only", &format!("graphersal --graph {path}")),
                    (
                        "make it the live store",
                        &format!("graphersal store restore {path}"),
                    ),
                    (
                        "or fork it into an independent writable copy",
                        &format!("graphersal store fork {path} <new_dir>"),
                    ),
                ],
            ),
            PersistError::BackupRefused { .. } => help_text(
                "The backup directory is left as it was (a refused or interrupted increment is \
                 rolled back; the backup stays readable). Back up into a new, empty directory \
                 for a full backup (BackupMode::Full), or name the backup directory of this \
                 store: a fork, repair or copy is a different store and never continues the \
                 original's backups, and after a rollback behind the backup the old backup \
                 stays as the archive of the abandoned history. An increment needs the store's \
                 WAL since the backup's position: back up more often than you prune (store \
                 prune --up-to). After a store upgrade that migrated embedding models (store \
                 upgrade), take a full backup: the store and a backup upgraded on their own \
                 each have their own migration commit, so the backup does not continue the \
                 store. A store opened in maintenance mode holds a salvaged graph, not a \
                 verified one: build a repaired copy of it instead (Store::repair_to).",
                &[
                    (
                        "take a full backup into a new, empty directory",
                        "graphersal store backup <dir> <new_dir> --full",
                    ),
                    (
                        "a store in maintenance mode: build a repaired copy",
                        "graphersal store repair <dir> --to <new_dir>",
                    ),
                ],
            ),
            PersistError::BackupDamaged(damage) => match damage.side {
                DamageSide::Store => {
                    let memory = if damage.from_memory {
                        "The store is open in this process and its graph in memory is intact \
                         (it was verified when it was loaded and changed only by commits): \
                         save it first with a backup from memory into a new directory \
                         (Store::backup_from_memory; the dev server's Store menu, Back up from \
                         memory; Python store.backup(path, from_memory=True)), which writes \
                         nothing to the damaged store. "
                    } else {
                        ""
                    };
                    let store = &damage.store;
                    help_text(
                        &format!(
                            "{memory}Repair the MAIN store, never the backup: \
                             Store::repair_dir builds a verified, repaired copy in a new \
                             directory and reports what was repaired, lost and diverged; the \
                             damaged files are never changed. Existing backups stay valid: \
                             keep them until the repaired store is backed up."
                        ),
                        &[
                            (
                                "build a repaired copy of the main store",
                                &format!("graphersal store repair {store} --to <new_dir>"),
                            ),
                            (
                                "show the full damage report",
                                &format!("graphersal store verify {store}"),
                            ),
                        ],
                    )
                }
                DamageSide::Backup => {
                    let backup = &damage.backup;
                    help_text(
                        &format!(
                            "The store verified; the copy written to {backup} did not read back \
                             intact (or the backup an increment continues is damaged). Check the \
                             backup's disk, then back up again, into a new, empty directory when \
                             the old backup is damaged (BackupMode::Full)."
                        ),
                        &[
                            (
                                "check the backup",
                                &format!("graphersal store verify {backup}"),
                            ),
                            (
                                "take a full backup into a new, empty directory",
                                "graphersal store backup <dir> <new_dir> --full",
                            ),
                        ],
                    )
                }
            },
            PersistError::DamageFound { path, .. } => help_text(
                "The data in memory is intact and stays queryable. Save it first with a backup \
                 from memory into a new directory (Store::backup_from_memory; the dev server's \
                 Store menu, Back up from memory; Python store.backup(path, from_memory=True)): \
                 it writes nothing to the damaged store. Then build a repaired copy of the store \
                 in another directory (Store::repair_dir), and continue with it. A store created \
                 with --on-damage continue keeps committing instead (the policy is fixed when a \
                 store is created).",
                &[(
                    "then build a repaired copy in another directory",
                    &format!("graphersal store repair {path} --to <new_dir>"),
                )],
            ),
            PersistError::Graph(err) => return err.help(),
            PersistError::Journal(err) => err.help().to_string(),
        })
    }
}

/// The setting name of [`PersistError::MemoryBudget`] when the process ceiling refused.
pub(crate) const MEMORY_LIMIT_SETTING: &str = "memory.limit";
/// The setting name of [`PersistError::MemoryBudget`] when a stricter
/// `ReadOptions::with_memory_limit` refused.
pub(crate) const READ_OPTIONS_SETTING: &str = "ReadOptions::with_memory_limit";

/// The ` (N in use)` tail of a [`PersistError::MemoryBudget`] message.
fn in_use_detail(in_use: Option<u64>) -> String {
    in_use
        .map(|in_use| format!(" ({in_use} in use)"))
        .unwrap_or_default()
}

/// Help for [`PersistError::MemoryBudget`]: names the operation, the minimum the bound must be
/// raised to (`in_use + needed`), the three host settings of the process ceiling, and
/// `ReadOptions::with_memory_limit` only when it was the bound.
fn memory_budget_help(
    operation: &str,
    needed: u64,
    limit: u64,
    in_use: Option<u64>,
    setting: &str,
) -> String {
    let minimum = in_use.unwrap_or(0).saturating_add(needed);
    let measure = match in_use {
        Some(in_use) => format!(
            "The process holds {in_use} bytes already (the tracked live heap), so the bound \
             must be at least {minimum} bytes."
        ),
        None => format!(
            "Without a tracking allocator only the graph's own estimate is compared, so the \
             bound must be at least {minimum} bytes, and the rest of the process needs room \
             on top."
        ),
    };
    let raise = if setting == READ_OPTIONS_SETTING {
        format!(
            "The bound was the stricter limit of this read: pass a larger \
             ReadOptions::with_memory_limit (at least {minimum}), or none; the process memory \
             ceiling 'memory.limit' still applies."
        )
    } else {
        format!(
            "Raise the process memory ceiling 'memory.limit' to at least {minimum} bytes: the \
             graphersal command line takes --memory-limit <bytes|auto|none>, the Python binding \
             graphersal.set_memory_limit(...), a Rust host \
             exec::set_memory_limit(MemoryLimit::Bytes(n))."
        )
    };
    format!(
        "The graph does not fit: the {operation} was refused before any element was read \
         (it needs about {needed} bytes, the bound '{setting}' allows {limit}), and nothing \
         was opened or changed. {measure} {raise} Or load the graph on a machine with more \
         memory."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn help_of(cause: StoreFailure) -> String {
        PersistError::store("do it", cause, "because")
            .help()
            .unwrap_or_default()
    }

    /// The help of the copy an automatic checkpoint's graph error is kept as (rule 6): the
    /// commits are safe, the checkpoint is retried, a manual one reports its own help.
    #[test]
    fn an_automatic_checkpoint_failure_says_the_commits_are_safe() {
        let help = help_of(StoreFailure::AutoCheckpointFailed);
        assert!(
            help.contains("the commits are safe in the journal"),
            "{help}"
        );
        assert!(help.contains("Store::run_due_checkpoint"), "{help}");
        assert!(help.contains("graphersal store checkpoint <dir>"), "{help}");
        assert_eq!(
            StoreFailure::AutoCheckpointFailed.name(),
            "auto_checkpoint_failed"
        );
    }

    /// A layer store (format spec 7.5) refused by an operation that does not work on one: the
    /// help says how to open it, which layer forms take the base and what does not work on
    /// one, in the note layout.
    #[test]
    fn a_layer_store_refusal_says_how_to_open_it() {
        let help = help_of(StoreFailure::LayerStore);
        assert!(
            help.contains("Store::open_layer(dir, &base, options)"),
            "{help}"
        );
        assert!(help.contains("do not work"), "{help}");
        assert!(help.contains("fork_layer_dir"), "{help}");
        assert!(help.contains("graphersal store info <dir>"), "{help}");
        assert_note_layout(&help);
        assert_eq!(StoreFailure::LayerStore.name(), "layer_store");
    }

    /// The causes that need a fault inside the process (the others are triggered through the
    /// public API in `tests/all/store_error_tests.rs`).
    #[test]
    fn faults_inside_the_process_have_their_own_help() {
        assert!(help_of(StoreFailure::LockPoisoned).contains("A thread panicked"));
        assert!(help_of(StoreFailure::JournalSyncFailed).contains("reopen the store"));
        assert!(help_of(StoreFailure::ChangedConcurrently).contains("never change a store's"));
        assert!(help_of(StoreFailure::CopyDoesNotVerify).contains("check the target disk"));
        // The built-in backends wait for a running prune instead of refusing the backup.
        assert!(help_of(StoreFailure::PruneRunning).contains("Back up again"));
        // A failed in-place reload (store/tests.rs drives it with a failing read).
        assert!(help_of(StoreFailure::ReloadFailed).contains("emptied"));
        assert!(help_of(StoreFailure::Stopped).contains("Close the store and open it again"));
    }

    /// A commit over the journal's per-commit limit names the limit and the fix, also wrapped
    /// in the veto the journal's hook turns it into (a 1 GiB commit cannot be built cheaply in
    /// a test, so the error is built by hand).
    #[test]
    fn a_too_large_commit_says_how_to_split_the_work() {
        let limit = crate::persist::codec::MAX_BLOCK_BYTES;
        let err = PersistError::CommitTooLarge {
            commit_seq: 2,
            bytes: limit + 1,
            limit,
        };
        assert_eq!(
            err.to_string(),
            "Commit 2 is too large for the journal: its uncompressed record body is 1073741825 \
             bytes, more than the limit of 1073741824 bytes per commit"
        );
        let help = err.help().unwrap_or_default();
        assert!(help.contains("in parts of 64 MiB"), "{help}");
        assert!(
            help.contains("drop the old data in a run of its own"),
            "{help}"
        );
        assert!(
            help.contains("each traversal is already its own unit"),
            "{help}"
        );
        let vetoed = crate::error::GraphError::CommitRejected {
            hook: "journal".to_string(),
            source: Box::new(err),
        };
        let help = vetoed.help().unwrap_or_default();
        assert!(
            help.starts_with("The commit hook 'journal' refused the commit"),
            "{help}"
        );
        assert!(
            help.contains("Split the work into several smaller units"),
            "{help}"
        );
    }

    #[test]
    fn every_cause_has_its_own_help_and_name() {
        let causes = [
            StoreFailure::Closed,
            StoreFailure::LockPoisoned,
            StoreFailure::NameTaken,
            StoreFailure::NameTooLong,
            StoreFailure::SnapshotExists,
            StoreFailure::NoSnapshot,
            StoreFailure::BackupRunning,
            StoreFailure::PruneRunning,
            StoreFailure::FilesInUse,
            StoreFailure::NothingAfterTarget,
            StoreFailure::UnknownAtticEntry,
            StoreFailure::AtticLineageChanged,
            StoreFailure::ChangedSinceRollback,
            StoreFailure::AtticBaseMissing,
            StoreFailure::NotABackup,
            StoreFailure::KeptSnapshotDamaged,
            StoreFailure::CopyDoesNotVerify,
            StoreFailure::ChangedConcurrently,
            StoreFailure::JournalSyncFailed,
            StoreFailure::MissingCapability,
            StoreFailure::ReloadFailed,
            StoreFailure::Stopped,
        ];
        let helps: std::collections::HashSet<_> = causes.iter().map(|c| help_of(*c)).collect();
        let names: std::collections::HashSet<_> = causes.iter().map(|c| c.name()).collect();
        assert_eq!(helps.len(), causes.len());
        assert_eq!(names.len(), causes.len());
        let err = PersistError::store("prune the store", StoreFailure::BackupRunning, "busy");
        assert_eq!(err.to_string(), "Cannot prune the store: busy");
    }

    /// Asserts the note layout of a help (issue #19): the prose on the first line names no
    /// shell command; every further line is indented by two spaces, and every command is a line
    /// of its own (starting with `graphersal`) right under a `# comment`. Returns the commands.
    pub(crate) fn assert_note_layout(help: &str) -> Vec<String> {
        let lines: Vec<&str> = help.lines().collect();
        let first = lines.first().copied().unwrap_or_default();
        for command in [
            "graphersal store ",
            "graphersal embed-model ",
            "graphersal --graph",
        ] {
            assert!(!first.contains(command), "a command in the prose: {help}");
        }
        let mut commands = Vec::new();
        for (i, line) in lines.iter().enumerate().skip(1) {
            let body = line
                .strip_prefix("  ")
                .unwrap_or_else(|| panic!("an unindented line {line:?} in: {help}"));
            if body.starts_with("# ") {
                let next = lines.get(i + 1).map(|l| l.trim_start()).unwrap_or_default();
                assert!(
                    next.starts_with("graphersal "),
                    "a comment without a command: {help}"
                );
            } else {
                assert!(
                    body.starts_with("graphersal "),
                    "a line that is no command: {help}"
                );
                assert!(
                    lines[i - 1].trim_start().starts_with("# "),
                    "a command without its comment: {help}"
                );
                assert!(
                    !body.contains(", graphersal") && !body.contains("; graphersal"),
                    "two commands in one line: {help}"
                );
                commands.push(body.to_string());
            }
        }
        commands
    }

    /// Every help naming a CLI command lays it out as a note: the advice in prose, each command
    /// on its own line under a comment (rule 6: the commands stay, the Rust API names too).
    #[test]
    fn every_help_lists_its_commands_on_lines_of_their_own() {
        let causes = [
            StoreFailure::Closed,
            StoreFailure::LockPoisoned,
            StoreFailure::NameTaken,
            StoreFailure::NameTooLong,
            StoreFailure::SnapshotExists,
            StoreFailure::NoSnapshot,
            StoreFailure::BackupRunning,
            StoreFailure::PruneRunning,
            StoreFailure::FilesInUse,
            StoreFailure::NothingAfterTarget,
            StoreFailure::UnknownAtticEntry,
            StoreFailure::AtticLineageChanged,
            StoreFailure::ChangedSinceRollback,
            StoreFailure::AtticBaseMissing,
            StoreFailure::NotABackup,
            StoreFailure::KeptSnapshotDamaged,
            StoreFailure::CopyDoesNotVerify,
            StoreFailure::ChangedConcurrently,
            StoreFailure::JournalSyncFailed,
            StoreFailure::MissingCapability,
            StoreFailure::ReloadFailed,
            StoreFailure::Stopped,
            StoreFailure::AlreadyCurrent,
            StoreFailure::DamagedSource,
            StoreFailure::UpgradeNeedsCopy,
            StoreFailure::UnknownModel,
            StoreFailure::InvalidModel,
            StoreFailure::BlobUnavailable,
            StoreFailure::BlobDamaged,
            StoreFailure::ModelUnavailable,
            StoreFailure::ModelDoesNotFit,
            StoreFailure::ModelInUse,
            StoreFailure::ModelRevisionExists,
            StoreFailure::UpgradeModelDamaged,
            StoreFailure::AutoCheckpointFailed,
        ];
        for cause in causes {
            assert_note_layout(&help_of(cause));
        }
        let path = "kb".to_string();
        let damage = |side, from_memory| {
            PersistError::BackupDamaged(Box::new(BackupDamage {
                side,
                store: "kb".to_string(),
                backup: "kb-backup".to_string(),
                problems: Vec::new(),
                from_memory,
            }))
        };
        let errors = [
            PersistError::corrupt("journal 0", 8, "checksum mismatch"),
            PersistError::Locked { path: path.clone() },
            PersistError::NotAStore {
                path: path.clone(),
                reason: "no GRAPH file".to_string(),
            },
            PersistError::DirectoryNotEmpty { path: path.clone() },
            PersistError::OlderFormat {
                path: path.clone(),
                found: 3,
                supported: 4,
            },
            PersistError::OlderFormat {
                path: path.clone(),
                found: 1,
                supported: 4,
            },
            PersistError::Maintenance {
                path: path.clone(),
                damage: 2,
            },
            PersistError::ReadOnly {
                path: path.clone(),
                reason: "a newer definition".to_string(),
            },
            PersistError::IsBackup {
                path: path.clone(),
                commit_seq: 4,
            },
            PersistError::BackupRefused {
                reason: "another graph".to_string(),
            },
            damage(DamageSide::Store, false),
            damage(DamageSide::Store, true),
            damage(DamageSide::Backup, false),
            PersistError::DamageFound {
                path: path.clone(),
                found_by: "a backup".to_string(),
                problems: 1,
            },
        ];
        for err in &errors {
            let help = err.help().unwrap_or_default();
            assert!(!assert_note_layout(&help).is_empty(), "no command: {help}");
        }
        // The commands name the store, and keep every command the prose used to name.
        let older = errors[4].help().unwrap_or_default();
        assert_eq!(
            assert_note_layout(&older),
            [
                "graphersal store upgrade kb <new_dir>",
                "graphersal store upgrade kb --in-place",
                "graphersal store repair kb --to <new_dir>",
            ]
        );
        assert!(
            older.contains("Store::upgrade / Store::upgrade_in_place"),
            "{older}"
        );
        assert_eq!(
            help_of(StoreFailure::NoSnapshot),
            "Name a commit that has a snapshot (Store::snapshots), or write one first \
             (Store::checkpoint).\n  # list the snapshots\n  graphersal store list <dir>\n  \
             # write a snapshot\n  graphersal store checkpoint <dir>"
        );
        let blobs = help_of(StoreFailure::BlobDamaged);
        assert_eq!(
            assert_note_layout(&blobs),
            [
                "graphersal store verify <dir>",
                "graphersal store restore-blobs <dir> --from <backup|file.zip|file.gsnap|other \
                 store>",
                "graphersal store repair <dir> --to <new_dir> --drop-damaged-blobs",
            ]
        );
        // The journal's model recommendation (`model.*` records) has the same layout.
        assert_eq!(
            assert_note_layout(&crate::value::vector::embed::registry::recommendation(
                "acme/tiny"
            )),
            [
                "graphersal embed-model download acme/tiny",
                "graphersal embed-model import acme/tiny --into <store> --replace",
            ]
        );
        // The rendered diagnostic keeps the commands under `Help:`, indented.
        let report = crate::error::format_diagnostic(&errors[3]);
        assert!(
            report.ends_with(
                "\n        # show what it holds\n        graphersal store info kb\n        \
                 # open it\n        graphersal --graph kb"
            ),
            "{report}"
        );
    }
}
