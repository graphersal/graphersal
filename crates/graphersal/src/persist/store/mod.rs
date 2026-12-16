//! The Store: one directory = one graph (format spec sections 4-6, 9-13) over a
//! [`StoreDir`](super::StoreDir): a path on disk (native) or a `MemDir` (every target).
//!
//! A [`Store`] owns a graph in memory and keeps it on disk: a snapshot directory as the base and
//! a write-ahead log of WAL segment files with every commit since. Opening a store runs the
//! recovery (finish an interrupted operation, remove temporary files, load the latest snapshot,
//! replay the WAL, cut an interrupted last write) and attaches the journal, so every commit of
//! the graph is durable before it returns. See the book's "The Store" pages
//! (`book/src/persistence/store.md`).
//!
//! ```rust
//! use graphersal::persist::{Store, StoreOptions};
//!
//! let dir = std::env::temp_dir().join(format!("doc-store-{}", std::process::id()));
//! # let _ = std::fs::remove_dir_all(&dir);
//! let store = Store::create(&dir, StoreOptions::new()).unwrap();
//! store.graph().write().traversal_mut().add_v("person").property("name", "ann").to_list().unwrap();
//! store.mark("after-ann").unwrap();
//! store.close().unwrap();
//!
//! let store = Store::open(&dir, StoreOptions::new()).unwrap();
//! assert_eq!(store.graph().read().vertex_count(), 1);
//! assert_eq!(store.marks().unwrap()[0].name(), "after-ann");
//! # drop(store);
//! # std::fs::remove_dir_all(&dir).unwrap();
//! ```

mod backup;
mod backup_check;
mod blob_restore;
pub(crate) mod blobs;
mod closed_commit;
mod compaction;
mod damage;
mod files;
mod from_memory;
mod graph;
mod licenses;
mod maintenance;
mod merge;
mod migrate_models;
mod model_catalog;
mod models;
mod packed_load;
mod rollback;
mod snapshot_dir;
pub(crate) mod system_journal;
mod upgrade;
mod verified;
mod wal_files;
mod workload;
#[cfg(feature = "persist-zip")]
mod zip;

use crate::graph::PersistentStorage;
use crate::persist::StoreFailure;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::codec::Codec;
use super::dir::{IntoStoreDir, SpaceUsage, StoreDir};
use super::error::PersistError;
use super::journal::{Durability, DurableEnd, DurablePosition, Journal};
use super::recover::{Recovered, RecoveryTarget};
use super::segment::DEFAULT_CHUNK_BYTES;
use super::snapshot::{ReadOptions, SnapshotInfo, WriteOptions};
use crate::graph::hooks::Mark;
use crate::graph::system_journal::{Event, catalogue};
use crate::graph::{Graph, TraversalGraph};
use graph::{GraphMaker, JournalCell, LiveWrite, LoadPlan, StoreGraph, TraversalGraphs};

pub use backup::BackupMode;
pub use blob_restore::{BlobSource, ConvertOptions, ConvertReport, RestoreBlobsReport};
use blobs::PendingBlob;
pub use closed_commit::ClosedCommitOptions;
pub use compaction::{AdviceRule, CompactReport, CompactionAdvice, CompactionPolicy};
pub use damage::{
    Damage, DamageKind, DamageReport, Diverged, Donor, IdRange, RepairOptions, RepairReport,
};
pub use files::{BackupMarker, DamagePolicy, LineageEntry};
pub use maintenance::{BackupReport, ChangesSince, PruneReport, VerifyProblem, VerifyReport};
pub use model_catalog::{
    ImportModelOptions, ImportModelReport, ModelChangeReport, ModelInfo, ModelSource, ModelState,
};
pub(crate) use models::StoredModel;
pub use models::{ModelCopy, ModelRole, NewModel};
pub use packed_load::SnapshotLoadReport;
#[cfg(not(target_arch = "wasm32"))]
pub use packed_load::read_snapshot_file;
pub use rollback::{AtticEntry, ForkReport, RollbackMode, RollbackReport};
pub(crate) use upgrade::upgradable_from;
pub use upgrade::{ConvertedModel, MissingModel, UpgradeReport, VectorWithoutRule};
pub use verified::{VerifyOptions, VerifyScope};
pub use workload::{NotScheduledJob, UserJobs};

pub(crate) use files::STORE_VERSION;
use files::{
    DirLock, DirPath, GraphFile, Intent, SNAPSHOTS_DIR, TMP_PREFIX, WAL_DIR, list_snapshots,
    list_wal, read_graph_file, remove_path, safe_relative, wal_after, write_graph_file,
};
use snapshot_dir::{
    DirSnapshotReader, NewSnapshotDir, read_listing, read_manifest, write_graph_snapshot,
};
use wal_files::{
    Faults, StoreWalFiles, WalShared, WalWriter, append_mark, create_segment, open_segment_at,
    open_segment_reader, reachable_marks, read_marks, record_wal_head, scan_marks,
    wal_set_problems, write_marks,
};

/// The default size at which a WAL segment closes (16 MiB, as PostgreSQL's).
pub const DEFAULT_WAL_SEGMENT_BYTES: u64 = 16 << 20;
/// The default WAL volume since the last snapshot that triggers an automatic checkpoint:
/// 256 MiB natively, 4 MiB in the browser (wasm32, where the store lives in memory and the
/// checkpoint runs synchronously, see [`Store::run_due_checkpoint`]).
#[cfg(not(target_arch = "wasm32"))]
pub const DEFAULT_CHECKPOINT_AFTER_BYTES: u64 = 256 << 20;
/// The default WAL volume since the last snapshot that triggers an automatic checkpoint:
/// 256 MiB natively, 4 MiB in the browser (wasm32, where the store lives in memory and the
/// checkpoint runs synchronously, see [`Store::run_due_checkpoint`]).
#[cfg(target_arch = "wasm32")]
pub const DEFAULT_CHECKPOINT_AFTER_BYTES: u64 = 4 << 20;

/// The default snapshot segment target of a store (64 MiB): a merge checkpoint reuses every
/// segment the WAL since the last snapshot does not touch and rewrites the touched ones whole,
/// so a store keeps its segments smaller than a packed snapshot's
/// ([`DEFAULT_SEGMENT_BYTES`](super::DEFAULT_SEGMENT_BYTES)).
pub const DEFAULT_STORE_SEGMENT_BYTES: u64 = 64 << 20;

/// The default bound of a merge checkpoint: the WAL bytes after the last snapshot it merges
/// (1 GiB natively, 64 MiB in the browser). Beyond it a checkpoint encodes the loaded graph
/// instead ([`StoreOptions::with_checkpoint_merge_bytes`]).
#[cfg(not(target_arch = "wasm32"))]
pub const DEFAULT_CHECKPOINT_MERGE_BYTES: u64 = 1 << 30;
/// The default bound of a merge checkpoint: the WAL bytes after the last snapshot it merges
/// (1 GiB natively, 64 MiB in the browser). Beyond it a checkpoint encodes the loaded graph
/// instead ([`StoreOptions::with_checkpoint_merge_bytes`]).
#[cfg(target_arch = "wasm32")]
pub const DEFAULT_CHECKPOINT_MERGE_BYTES: u64 = 64 << 20;

/// Options of a [`Store`]. The chunk size is fixed when the store is created (it is a
/// directory setting in `GRAPH`); everything else applies per open.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StoreOptions {
    durability: Durability,
    wal_segment_bytes: u64,
    checkpoint_after_bytes: u64,
    checkpoint_merge_bytes: u64,
    chunk_bytes: u32,
    snapshot_segment_bytes: u64,
    codec: Codec,
    checkpoint_on_close: bool,
    read: ReadOptions,
    compaction: CompactionPolicy,
    auto_compact: bool,
    damage_policy: DamagePolicy,
    workload_level: crate::graph::workload::WorkloadLevel,
    journal_segment_bytes: u64,
    instance_name: Option<String>,
    /// The uncompressed body bytes per WAL Commit part (format spec 9.3.1; a test knob).
    commit_part_bytes: usize,
    /// Injected WAL failures (crate tests only).
    faults: Option<Arc<Faults>>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            durability: Durability::EveryCommit,
            wal_segment_bytes: DEFAULT_WAL_SEGMENT_BYTES,
            checkpoint_after_bytes: DEFAULT_CHECKPOINT_AFTER_BYTES,
            checkpoint_merge_bytes: DEFAULT_CHECKPOINT_MERGE_BYTES,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
            snapshot_segment_bytes: DEFAULT_STORE_SEGMENT_BYTES,
            codec: Codec::Lz4,
            checkpoint_on_close: false,
            read: ReadOptions::default(),
            compaction: CompactionPolicy::default(),
            auto_compact: false,
            damage_policy: DamagePolicy::Maintenance,
            workload_level: crate::graph::workload::WorkloadLevel::Persisted,
            journal_segment_bytes: system_journal::DEFAULT_JOURNAL_SEGMENT_BYTES,
            instance_name: None,
            commit_part_bytes: crate::persist::wal::PART_BODY_BYTES,
            faults: None,
        }
    }
}

impl StoreOptions {
    /// The defaults: fsync per commit, WAL segments of 16 MiB, an automatic checkpoint after
    /// 256 MiB of WAL, checkpoints merged from the last snapshot and up to 1 GiB of WAL, LZ4
    /// chunks of 1 MiB, snapshot segments of 64 MiB, no checkpoint on close.
    pub fn new() -> Self {
        Self::default()
    }

    /// How much workload statistics the store keeps (book page "Workload Statistics"; default
    /// [`WorkloadLevel::Persisted`](crate::workload::WorkloadLevel::Persisted): in memory and in
    /// the sidecar file `WORKLOAD`, read back at the next open). Per open, never stored in
    /// `GRAPH`; `off` keeps nothing, `memory` writes no file.
    pub fn with_workload_level(mut self, level: crate::graph::workload::WorkloadLevel) -> Self {
        self.workload_level = level;
        self
    }

    /// The size after which a segment of the system journal closes (default 4 MiB; book page
    /// "System Journal"). Per open.
    pub fn with_journal_segment_bytes(mut self, bytes: u64) -> Self {
        self.journal_segment_bytes = bytes.max(1);
        self
    }

    /// The readable name of this instance in the system journal's records (default: the host
    /// name). Kept in the instance file `INSTANCE`, which no copy of the store carries. Per
    /// open.
    pub fn with_instance_name(mut self, name: impl Into<String>) -> Self {
        self.instance_name = Some(name.into());
        self
    }

    /// The uncompressed body bytes per WAL Commit part (default 64 MiB): a larger commit is
    /// written in parts (format spec 9.3.1). Per open, not a creation parameter: a reader
    /// accepts any part size. A test knob (small parts without gigabytes of data).
    #[doc(hidden)]
    pub fn with_commit_part_bytes(mut self, bytes: usize) -> Self {
        self.commit_part_bytes = bytes.clamp(1, crate::persist::codec::MAX_BLOCK_BYTES);
        self
    }

    /// When a commit is durable ([`Durability::EveryCommit`] by default).
    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// The size after which a WAL segment closes (a record, and a commit written in parts, is
    /// never split).
    pub fn with_wal_segment_bytes(mut self, bytes: u64) -> Self {
        self.wal_segment_bytes = bytes.max(1);
        self
    }

    /// The WAL volume since the last snapshot that starts an automatic checkpoint: in a
    /// background thread where the platform has threads, otherwise at the next
    /// [`Store::run_due_checkpoint`] (`0`: never; checkpoint by hand).
    pub fn with_checkpoint_after_bytes(mut self, bytes: u64) -> Self {
        self.checkpoint_after_bytes = bytes;
        self
    }

    /// The bound of a merge checkpoint (format spec 12.3; default
    /// [`DEFAULT_CHECKPOINT_MERGE_BYTES`]): a checkpoint builds the new snapshot from the last
    /// one and the WAL after it, without the graph's lock and with memory proportional to that
    /// WAL, as long as the WAL after the last snapshot holds at most `bytes`; beyond it (and
    /// with `0`, never merge) it encodes the loaded graph under its read lock, as
    /// [`Store::checkpoint_dir`] does after loading the store.
    pub fn with_checkpoint_merge_bytes(mut self, bytes: u64) -> Self {
        self.checkpoint_merge_bytes = bytes;
        self
    }

    /// The uncompressed chunk size of snapshots (default 1 MiB): used by [`Store::create`]
    /// only and fixed for the directory's life (the unit of repair).
    pub fn with_chunk_bytes(mut self, bytes: u32) -> Self {
        self.chunk_bytes = bytes.max(1);
        self
    }

    /// The snapshot segment target size (default [`DEFAULT_STORE_SEGMENT_BYTES`], 64 MiB): the
    /// unit a merge checkpoint reuses or rewrites.
    pub fn with_snapshot_segment_bytes(mut self, bytes: u64) -> Self {
        self.snapshot_segment_bytes = bytes.max(1);
        self
    }

    /// The compression of snapshot chunks and large WAL records ([`Codec::Lz4`] by default).
    pub fn with_codec(mut self, codec: Codec) -> Self {
        self.codec = codec;
        self
    }

    /// Whether [`Store::close`] writes a checkpoint first (shorter replay at the next open).
    pub fn with_checkpoint_on_close(mut self, yes: bool) -> Self {
        self.checkpoint_on_close = yes;
        self
    }

    /// The read options of loads (memory limit, value depth).
    pub fn with_read_options(mut self, read: ReadOptions) -> Self {
        self.read = read;
        self
    }

    /// The rule of [`Store::compaction_advice`] (and of the automatic compaction).
    pub fn with_compaction_policy(mut self, policy: CompactionPolicy) -> Self {
        self.compaction = policy;
        self
    }

    /// Whether [`Store::prune`] compacts the backend afterwards when
    /// [`Store::compaction_advice`] recommends it (default `false`: compaction is explicit,
    /// [`Store::compact`]). Only a single-file store keeps garbage to compact.
    pub fn with_auto_compact(mut self, yes: bool) -> Self {
        self.auto_compact = yes;
        self
    }

    /// What the store does when damage is found on disk while it is open (default
    /// [`DamagePolicy::Maintenance`]: it turns read-only; [`DamagePolicy::Continue`]: it keeps
    /// committing and reports the damage). A CREATION parameter like the chunk size: used by
    /// [`Store::create`] (and the other ways to create a store) only, stored in the store's
    /// `GRAPH` file (format spec 5.2 bit 5) and never changed afterwards; an open ignores it
    /// ([`Store::damage_policy`] says what the store has). Forks, repairs, conversions,
    /// backups and restores carry the store's own policy.
    pub fn with_damage_policy(mut self, policy: DamagePolicy) -> Self {
        self.damage_policy = policy;
        self
    }
}

/// The WAL tail cut when a store was opened: an interrupted last write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CutTail {
    /// The WAL segment (its first commit sequence number, the file name).
    pub segment: u64,
    /// Where the incomplete record started (the new end of the file).
    pub offset: u64,
    /// How many bytes were cut.
    pub bytes: u64,
}

/// What opening a store did (the recovery report).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct OpenReport {
    /// Whether the store was closed properly last time (`false`: a crash, or a writer that
    /// never closed it).
    pub clean_close: bool,
    /// The interrupted multi-file operation that was completed (`"prune"`, ...).
    pub intent_completed: Option<String>,
    /// Temporary files and directories removed (an interrupted checkpoint or rewrite).
    pub tmp_removed: usize,
    /// One of `GRAPH` / `GRAPH.copy` was missing, damaged or stale and was rewritten.
    pub graph_file_repaired: Option<String>,
    /// The interrupted last WAL write that was cut off.
    pub torn_tail: Option<CutTail>,
    /// The position of the snapshot loaded.
    pub snapshot_commit_seq: u64,
    /// The position after the replay.
    pub commit_seq: u64,
    /// WAL commits replayed onto the snapshot.
    pub commits_replayed: u64,
    /// The `marks` file was missing or damaged and was rebuilt from the WAL.
    pub marks_rebuilt: bool,
    /// A refused WAL record that could not be cut off when it was refused (a failed `fsync`
    /// followed by a failed truncation) and was cut now: it is never replayed.
    pub refused_cut: Option<CutTail>,
    /// Damage of a redundant copy that did not stop the open (one copy of the latest
    /// snapshot manifest's fixed part); `verify` lists it, `repair_to` writes fresh copies.
    pub warnings: Vec<String>,
    /// The store opened in maintenance mode: damage was found, it is read-only
    /// ([`Store::maintenance`] has the report).
    pub maintenance: bool,
    /// The store opened read-only because it holds something critical this version does not
    /// know (format spec 16 rule 3): the reason ([`Store::read_only_reason`]).
    pub read_only: Option<String>,
}

/// A store's identity, position and files ([`Store::info`], [`Store::inspect`]).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct StoreInfo {
    /// Where the store is ([`StoreDir::location`]: a path, `memory:main`).
    pub location: String,
    /// The format version of the directory.
    pub format_version: u32,
    /// The current lineage id.
    pub graph_id: u128,
    /// The store's identity: a creation parameter (format spec 5.1), random, made by a
    /// create. A fork, attic fork, repair or conversion is another store with a new one; an
    /// in-place rollback, an attic restore and a restored backup keep it. A backup records its
    /// source's, and an incremental backup requires the same (format spec 12.7).
    pub store_id: u128,
    /// The lineage chain, newest first (a fork lists its parents).
    pub lineage: Vec<LineageEntry>,
    /// When the store was created.
    pub created_at: i64,
    /// The snapshot chunk size of the directory.
    pub chunk_bytes: u32,
    /// The last commit (of the open graph, or the last durable one in the files).
    pub commit_seq: u64,
    /// Its time (`0`: none yet).
    pub last_commit_at: i64,
    /// The durable end of the WAL (an open store; `None` from [`Store::inspect`]).
    pub durable: Option<DurablePosition>,
    /// The snapshots, oldest first (listing fields only: `meta` is empty).
    pub snapshots: Vec<SnapshotInfo>,
    /// The marks a target can reach, in order (see [`Store::marks`]).
    pub marks: Vec<Mark>,
    /// WAL segment files.
    pub wal_segments: usize,
    /// Their total size in bytes.
    pub wal_bytes: u64,
    /// Whether the last close was clean (`false` while a writer has it open).
    pub clean: bool,
    /// The attic: history moved aside by in-place rollbacks.
    pub attic: Vec<AtticEntry>,
    /// The bytes of the store's snapshots (their files).
    pub snapshot_bytes: u64,
    /// The backup marker: the directory is a backup, read-only until it is restored
    /// ([`Store::restore_backup`]).
    pub backup: Option<BackupMarker>,
    /// The physical space of a backend that keeps garbage (a single-file store: its size and
    /// live bytes); `None` for a directory.
    pub space: Option<SpaceUsage>,
    /// The definitions of the catalog (saved queries and every other kind): of the open graph
    /// ([`Store::info`]), or from the files ([`Store::inspect`]: the latest snapshot's
    /// definitions table with the WAL's catalog changes after it applied).
    pub definitions: u64,
    /// [`Self::definitions`] per kind, by the kind's name (`query`, `compression`, or
    /// `kind <n>` for a kind this version does not know).
    pub definitions_by_kind: std::collections::BTreeMap<String, u64>,
    /// What the store does when damage is found on disk while it is open: a creation
    /// parameter, fixed for the store's life (format spec 5.2 bit 5).
    pub damage_policy: DamagePolicy,
    /// The damage found on disk while the store is open ([`Store::damage_found`]); empty from
    /// [`Store::inspect`].
    pub damage_found: Vec<FoundDamage>,
    /// Whether the store turned read-only because damage was found while it is open (its
    /// damage policy `maintenance`; [`PersistError::DamageFound`]).
    pub frozen_by_damage: bool,
    /// Why the store stopped after an in-place rollback or attic restore failed part-way
    /// ([`Store::stopped_reason`]); `None`: not stopped (always from [`Store::inspect`]).
    pub stopped: Option<String>,
    /// The embedding models of the store's current position (format spec 4.5, catalog kind
    /// 5), with their licences and states ([`Store::models`]; from the files for
    /// [`Store::inspect`], states by the blobs' lengths).
    pub models: Vec<ModelInfo>,
    /// The repository of the default model, when one is the default.
    pub default_model: Option<String>,
    /// The model identities the schema's `embedder` keywords name (of the open graph, or from
    /// the files for [`Store::inspect`]): a stored model whose identity is among them is in
    /// use; one named here but not stored nor registered is missing.
    pub schema_models: Vec<String>,
    /// The blobs the store holds (format spec 4.6): by names and lengths, no hashing.
    pub blobs: blobs::BlobUsage,
    /// The base of a LAYER store (format spec 7.5; read from its newest snapshot's layer
    /// row): the store holds only a layer's changes to that base and opens only over it
    /// ([`Store::open_layer`]). `None`: a plain store. A layer store lists no models: they are
    /// the base's.
    pub layer_base: Option<crate::graph::BaseRef>,
}

/// Damage found ON DISK while the store was open (by a backup, a checkpoint, a verification):
/// [`Store::damage_found`]. What the store does about it is its [`DamagePolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FoundDamage {
    /// What found it: `"backup"`, `"checkpoint"` or `"verify"`.
    pub found_by: String,
    /// When, microseconds since the Unix epoch, UTC.
    pub at: i64,
    /// The problems, as [`Store::verify`] reports them (paths relative to the store).
    pub problems: Vec<VerifyProblem>,
}

/// What a [`Store`] shares with its checkpoint thread.
struct Shared {
    dir: DirPath,
    /// The live graph, seen through the object-safe [`StoreGraph`].
    graph: Arc<dyn StoreGraph>,
    /// The journal in the graph's journal slot (empty in a read-only, maintenance or backup
    /// store, and after a reload that failed or went read-only).
    journal: JournalCell,
    options: StoreOptions,
    chunk_bytes: u32,
    graph_file: Arc<Mutex<GraphFile>>,
    wal: Arc<WalShared>,
    durable: DurableEnd,
    /// Serializes checkpoint, prune and close.
    maintenance: Mutex<()>,
    shutdown: AtomicBool,
    last_auto_error: Mutex<Option<Arc<PersistError>>>,
    /// Why the store is read-only (format spec 16 rule 3: something critical this version does
    /// not know); `None`: writable (unless in maintenance mode, a backup, or closed).
    read_only: Mutex<Option<String>>,
    /// Why the store stopped after an in-place rollback or attic restore failed part-way
    /// ([`Store::stopped_reason`]); `None`: not stopped.
    stopped: Mutex<Option<String>>,
    /// Damage found on disk while the store is open, in the order it was found.
    found: Mutex<Vec<FoundDamage>>,
    /// The workload statistics (`workload.rs`): read from the sidecar at open, written by the
    /// system job `stats_flush` and at close.
    workload: Arc<crate::graph::workload::WorkloadStats>,
    /// The system journal (`system_journal.rs`): written to `journal/` by a writable store,
    /// read-only with an in-memory overlay otherwise.
    system_journal: Arc<crate::graph::system_journal::SystemJournal>,
    /// The blobs written but not yet referenced by a durable commit (format spec 12.4): no
    /// collection removes them.
    blob_gate: Arc<blobs::BlobGate>,
    /// What each attic entry's WAL references (the blob counts of the info and the compaction
    /// advice read an entry's WAL once, not on every call).
    attic_blobs: blobs::AtticBlobs,
    /// Held (shared) by every operation that writes or copies the store's files (checkpoint,
    /// prune, compact, rollback, attic, verify, backup, fork, export, close); the journal
    /// flusher writes the system journal's batched records only when it gets it exclusively
    /// (`try_write`, never waiting), so the journal never writes in the middle of another
    /// operation. Commits do not take it: the WAL and the journal are other files.
    operations: parking_lot::RwLock<()>,
    /// The base of a layer store (format spec 7.5; `None`: a plain store): its checkpoints
    /// encode the loaded layer (a merge is not layer-aware); its views, forks, rollbacks,
    /// attic operations and verification load over it, and a reload after a rollback or an
    /// attic restore does not rebuild the base's model registry.
    layer: Option<crate::graph::LayerBase>,
}

/// The Store's parts of a memory report (`memory_report::components`): `store` (the journal's
/// record buffers, the attic's blob cache), `store_files` (a store in memory: its files), and
/// `store_graph` (the live graph, when the report is about another graph such as a view).
impl crate::graph::memory_report::MemorySource for Shared {
    fn memory_components(&self, components: &mut crate::graph::memory_report::MemoryComponents) {
        use crate::graph::MemoryComponent;
        let location = self.dir.display();
        let buffers = self.journal.buffer_bytes_now().unwrap_or(0) + self.attic_blobs.heap_bytes();
        components.push(MemoryComponent::estimated("store", buffers).with_detail(location.clone()));
        if let Some(files) = self.dir.store_dir().memory_bytes() {
            components
                .push(MemoryComponent::exact("store_files", files).with_detail(location.clone()));
        }
        let reported = components.reported();
        if reported.is_some_and(|reported| reported != self.graph.storage_address())
            && let Some(bytes) = self.graph.memory_total_now()
        {
            components.push(MemoryComponent::estimated("store_graph", bytes).with_detail(location));
        }
    }
}

/// Registers a new store's [`Shared`] as a memory source (held weakly: gone with the store).
fn register_memory(shared: &Arc<Shared>) {
    let source: Arc<dyn crate::graph::memory_report::MemorySource> = shared.clone();
    crate::graph::memory_report::register_memory_source(&source);
}

/// One graph kept in one directory: snapshot + write-ahead log, recovery on open, checkpoints,
/// marks, point-in-time reads, fork, prune, verify and backup (the storage format spec).
///
/// The directory is a [`StoreDir`]: a path of the file system ([`FsDir`](super::FsDir), what
/// every `impl IntoStoreDir` path argument becomes; native only) or a [`MemDir`](super::MemDir)
/// (in memory, also in the browser: the same functionality, gone with the process).
///
/// - **One writer**: the directory's `LOCK` is held (OS lock) while the store is open; a second
///   open, in this or another process, fails with [`PersistError::Locked`].
/// - **Durable commits**: every commit of [`Store::graph`] is written to the WAL (and synced
///   per [`Durability`]) before it returns; a failed write rolls the commit back. After
///   [`Store::close`] the graph refuses commits.
/// - **Checkpoints** write a new snapshot MERGED from the last one and the WAL after it, without
///   the graph's lock (commits go on), by hand ([`Store::checkpoint`]), in the background when
///   the WAL since the last snapshot exceeds [`StoreOptions::with_checkpoint_after_bytes`]
///   (without threads, wasm32: at the next [`Store::run_due_checkpoint`]), or on a closed store
///   ([`Store::checkpoint_dir`]). Nothing is ever deleted implicitly: [`Store::prune`]
///   removes old snapshots and WAL explicitly.
///
/// # Over your own storage
///
/// `Store` is generic over the graph's storage: `Store` alone is `Store<TraversalGraph>`
/// (opened by [`Store::open`], created by [`Store::create`]); a host's own
/// [`PersistentStorage`] (not covered by the compatibility policy) is kept by a `Store<S>` opened with
/// [`Store::open_in`] or created with [`Store::create_in`]. The files are the same for every
/// storage type (a store written through one opens through any other), and every method below
/// works for every `S`. The storage must claim the capabilities `atomic` and `change_capture`
/// ([`StorageCapabilities`](crate::graph::StorageCapabilities)), else the open fails with
/// [`StoreFailure::MissingCapability`]. Internally a merge checkpoint, a salvage and a repair
/// still work on a [`TraversalGraph`] of their own (they write files, never the host's graph);
/// a store opened in maintenance mode copies the salvaged state into a new `S`.
pub struct Store<S: PersistentStorage = TraversalGraph> {
    /// Everything but the typed graph: non-generic, works on the graph as `dyn StoreGraph`.
    core: Arc<StoreCore>,
    /// The same graph as the core's, typed.
    graph: Arc<Graph<S>>,
}

/// The Store's non-generic core (`book/src/for_developers/custom_storage.md`): every operation
/// of [`Store`] runs here, on the live graph as [`StoreGraph`]; `Store` adds the typed graph.
struct StoreCore {
    shared: Arc<Shared>,
    report: OpenReport,
    /// Set when the store opened in maintenance mode (damage found): read-only.
    maintenance: Option<DamageReport>,
    /// Set when the store is a backup opened read-only ([`Store::open_backup`]).
    backup: Option<BackupMarker>,
    lock: Mutex<Option<DirLock>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The journal flusher ([`spawn_journal_flusher`]): writes the system journal's batched
    /// records within about a second.
    flusher: Mutex<Option<std::thread::JoinHandle<()>>>,
    closed: AtomicBool,
}

impl<S: PersistentStorage> std::fmt::Debug for Store<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("dir", &self.core.shared.dir.display())
            .field("report", &self.core.report)
            .finish_non_exhaustive()
    }
}

fn now() -> i64 {
    crate::graph::undo::now_micros()
}

/// Prepares a directory for a new store: it must not exist or be empty.
fn prepare_new_dir(dir: &DirPath) -> Result<(), PersistError> {
    if files::has_entries(dir) {
        return Err(PersistError::DirectoryNotEmpty {
            path: dir.display(),
        });
    }
    for sub in [SNAPSHOTS_DIR, WAL_DIR] {
        dir.join(sub)
            .create_dir_all()
            .map_err(|err| PersistError::io("creating the store directory", err))?;
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(parent) = dir.store_dir().local_path().and_then(|p| p.parent()) {
        let _ = super::FsDir::new(parent).sync_dir("");
    }
    files::sync_dir(dir)
}

/// Removes what a failed create left (the directory's contents; the directory itself only when
/// it did not exist before).
fn undo_create(dir: &DirPath, existed: bool) {
    files::undo_new_dir(dir, existed);
}

impl Store {
    /// Opens the store in `dir` (see [`Store::open`]).
    fn open_at(dir: DirPath, options: StoreOptions) -> Result<Store, PersistError> {
        Self::from_core(StoreCore::open_at(dir, options, &TraversalGraphs)?)
    }

    /// Creates a store for an empty graph in `dir` (which must not exist or be empty) and opens
    /// it.
    pub fn create(dir: impl IntoStoreDir, options: StoreOptions) -> Result<Store, PersistError> {
        Self::create_with(dir, TraversalGraph::new(), options)
    }

    /// Creates a store whose first snapshot is `graph` (its data, schema, lineage id, commit
    /// position and auto-id sequences) and opens it. The graph is freed before the open loads
    /// it back from the new snapshot, so the two never take memory at once; a caller that
    /// only writes the store uses [`Store::create_with_dir`], which loads nothing back.
    pub fn create_with(
        dir: impl IntoStoreDir,
        graph: TraversalGraph,
        options: StoreOptions,
    ) -> Result<Store, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        Self::write_new(&dir, graph, &options)?;
        Self::open_at(dir, options)
    }

    /// Creates a store whose first snapshot is `graph` as [`Store::create_with`] does, WITHOUT
    /// opening it (the closed-store form, like [`Store::create_from_packed_dir`]): the snapshot
    /// is written by the streaming encoder and the graph is freed, so a graph imported from a
    /// file and written as a new store needs no second copy in memory. Open the store later
    /// with [`Store::open`]; it is a store closed cleanly with no journal yet. Nothing is left
    /// in `dir` (which must not exist or be empty) when it fails.
    pub fn create_with_dir(
        dir: impl IntoStoreDir,
        graph: TraversalGraph,
        options: StoreOptions,
    ) -> Result<(), PersistError> {
        Self::write_new(&DirPath::root(dir.into_store_dir()), graph, &options)
    }

    /// Writes a new store whose first snapshot is `graph` and frees the graph.
    fn write_new(
        dir: &DirPath,
        graph: TraversalGraph,
        options: &StoreOptions,
    ) -> Result<(), PersistError> {
        let lineage = vec![LineageEntry {
            graph_id: graph.graph_id(),
            branched_at: 0,
            time: now(),
        }];
        StoreCore::create_lineage(
            dir,
            &graph,
            lineage,
            WriteOptions::new(),
            options,
            ("create", None),
        )
    }

    /// Creates a store from a packed snapshot (`.gsnap`): its sections become the first
    /// snapshot directory by copying (format spec 8), then the store is opened.
    pub fn create_from_packed(
        dir: impl IntoStoreDir,
        packed: impl std::io::Read,
        options: StoreOptions,
    ) -> Result<Store, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        StoreCore::create_from_packed_at(&dir, packed, &options)?;
        Self::open_at(dir, options)
    }

    /// Creates a store from a packed snapshot (`.gsnap`) as [`Store::create_from_packed`] does,
    /// WITHOUT opening it (the closed-store form, like [`Store::import_model_dir`]; CLI
    /// `graphersal store create <dir> --from file.gsnap`), and reports what the file brought
    /// that still needs a decision, in the fields a store upgrade fills ([`UpgradeReport`]):
    /// the model rows of a Graphersal 0.4.0 file, migrated by the new store's first commit
    /// (`models_converted`, `migration_commit`); the models the schema needs that the file does
    /// not carry (`models_missing`: the store is created, and opens once they are imported);
    /// the vector properties without a rule (`vectors_without_rule`, counted in its snapshot);
    /// the saved queries calling a removed function (`saved_queries_using_removed`).
    /// `from_version` is 3 when 0.4.0 model rows were migrated, else the current version;
    /// `in_place` is `true`, `verify` is empty.
    pub fn create_from_packed_dir(
        dir: impl IntoStoreDir,
        packed: impl std::io::Read,
        options: StoreOptions,
    ) -> Result<UpgradeReport, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        let migrated = StoreCore::create_from_packed_at(&dir, packed, &options)?;
        upgrade::report_new_store(&dir, migrated)
    }

    /// Opens the store in `dir` read-write and runs the recovery: takes the `LOCK`, completes
    /// an interrupted multi-file operation (`INTENT`), removes temporary files, loads the
    /// latest snapshot, replays the WAL after it, cuts an interrupted last write (a torn tail;
    /// damage anywhere fails the open), rebuilds a missing `marks` file, attaches the journal
    /// and marks the store open. [`Store::open_report`] says what it did.
    pub fn open(dir: impl IntoStoreDir, options: StoreOptions) -> Result<Store, PersistError> {
        Self::open_at(DirPath::root(dir.into_store_dir()), options)
    }

    /// Creates a SINGLE-FILE store at `path` for an empty graph (a
    /// [`SingleFileDir`](super::SingleFileDir), whatever the extension; native only) and
    /// opens it. A path with the extension `.gstore` becomes one through [`Store::create`] too.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn create_file(
        path: impl AsRef<std::path::Path>,
        options: StoreOptions,
    ) -> Result<Store, PersistError> {
        Self::create(super::SingleFileDir::new(path), options)
    }

    /// Opens the single-file store at `path` read-write ([`Store::open`] of a
    /// [`SingleFileDir`](super::SingleFileDir); an existing file opens as one through
    /// [`Store::open`] too).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_file(
        path: impl AsRef<std::path::Path>,
        options: StoreOptions,
    ) -> Result<Store, PersistError> {
        Self::open(super::SingleFileDir::new(path), options)
    }

    /// Copies the whole store in `from` into `to`, name by name and byte for byte: every
    /// snapshot, the WAL, the marks, the attic, `GRAPH` (last). `to` is a new or empty
    /// directory, or a new single file (`graphersal store convert`: directory <-> single
    /// file, or into memory). `from` must not be open by a writer (its lock is held while it
    /// is copied); the copy is verified. Nothing of `from` changes. The copy's `GRAPH` gets a
    /// NEW store id ([`StoreInfo::store_id`]): it is another store and does not continue the
    /// backups of `from`. Returns the files and bytes copied.
    pub fn convert(
        from: impl IntoStoreDir,
        to: impl IntoStoreDir,
    ) -> Result<(usize, u64), PersistError> {
        let report = Self::convert_with(from, to, ConvertOptions::new())?;
        Ok((report.files_copied, report.bytes_copied))
    }

    /// [`Store::convert`] with options: with [`ConvertOptions::with_fill_missing_blobs`], every
    /// blob the copy's retained history references that `from` lacks (or holds damaged) is
    /// taken from the given [`BlobSource`] into the COPY, checked by length, CRC-32C and hash
    /// before it is renamed into place (a host's shared model directory laid out as
    /// `blobs/<2 hex>/<hash>`: [`BlobSource::store`]). A blob the source does not hold, or holds
    /// with other bytes, fails the conversion with [`StoreFailure::BlobUnavailable`] /
    /// [`StoreFailure::BlobDamaged`] naming it, and the copy is removed. The copy is verified
    /// as [`Store::convert`] verifies it; nothing of `from` changes and the source is only
    /// read. Each filled blob is recorded in the copy's system journal (`blob.repaired`, `how`
    /// = `restored`). The report says what was copied and what was filled.
    ///
    /// With [`ConvertOptions::with_skip_missing_blobs`] a blob missing from `from` (and from
    /// the fill source) does not fail the conversion: the copy is made without it, verified
    /// for everything else, and [`ConvertReport::blobs_missing`] names it. Its model is then
    /// [`ModelState::Missing`] in the copy ([`Store::models_dir`]); fill it later with
    /// [`Store::restore_blobs_from`].
    ///
    /// ```
    /// use graphersal::persist::{BlobSource, ConvertOptions, MemDir, Store, StoreOptions};
    ///
    /// let models = MemDir::new(); // e.g. a host's shared `models/` directory
    /// let from = MemDir::new();
    /// Store::create(&from, StoreOptions::new())?.close()?;
    /// let to = MemDir::new();
    /// let report = Store::convert_with(
    ///     &from,
    ///     &to,
    ///     ConvertOptions::new().with_fill_missing_blobs(BlobSource::store(&models)),
    /// )?;
    /// assert!(report.blobs_filled.is_empty()); // nothing was missing
    /// Store::open(&to, StoreOptions::new())?.close()?;
    /// # Ok::<(), graphersal::persist::PersistError>(())
    /// ```
    pub fn convert_with(
        from: impl IntoStoreDir,
        to: impl IntoStoreDir,
        options: ConvertOptions,
    ) -> Result<ConvertReport, PersistError> {
        let from = DirPath::root(from.into_store_dir());
        let to = DirPath::root(to.into_store_dir());
        // A layer store too (format spec 7.5): its files, the base's identity in its
        // manifests included, are copied as they are.
        files::refuse_other_version_as(&from, files::StoreKind::Either)?;
        if !Self::is_store(from.store_dir())? {
            return Err(PersistError::NotAStore {
                path: from.display(),
                reason: "it has no GRAPH file".into(),
            });
        }
        let _lock = DirLock::exclusive(&from)?;
        if files::has_entries(&to) {
            return Err(PersistError::DirectoryNotEmpty { path: to.display() });
        }
        let existed = to.exists();
        let result = (|| {
            let mut copied = (0usize, 0u64);
            let mut graph_files = Vec::new();
            copy_tree(&from, &to, &from, false, &mut copied, &mut graph_files)?;
            // GRAPH last, with a NEW store identity (format spec 5.1): the copy is another
            // store, so it cannot continue the original's backups (12.7).
            let mut file = read_graph_file(&from)?.file;
            if !graph_files.is_empty() {
                file.store_id = crate::value::uuid::new_v7();
                let bytes = file.encode();
                for name in graph_files {
                    files::write_atomic(&to, &name, &bytes)?;
                    copied.0 += 1;
                    copied.1 += bytes.len() as u64;
                }
            }
            files::sync_dir(&to)?;
            let mut report = ConvertReport {
                files_copied: copied.0,
                bytes_copied: copied.1,
                ..ConvertReport::default()
            };
            if let Some(source) = options.fill_from {
                let filled = blob_restore::restore_into(&to, &file, source)?;
                if let Some(name) = filled.not_found.first()
                    && !options.skip_missing_blobs
                {
                    return Err(PersistError::store(
                        "convert the store",
                        StoreFailure::BlobUnavailable,
                        format!(
                            "the blob {name} is missing from {} and from {} ({} missing: {})",
                            from.display(),
                            filled.source,
                            filled.not_found.len(),
                            filled.not_found.join(", ")
                        ),
                    ));
                }
                if let Some(name) = filled.damaged_in_source.first() {
                    return Err(PersistError::store(
                        "convert the store",
                        StoreFailure::BlobDamaged,
                        format!(
                            "the blob {name} is missing from {} and damaged in {} (its bytes \
                             do not match its name; {} damaged: {})",
                            from.display(),
                            filled.source,
                            filled.damaged_in_source.len(),
                            filled.damaged_in_source.join(", ")
                        ),
                    ));
                }
                files::sync_dir(&to)?;
                report.fill_source = Some(filled.source);
                report.blobs_filled = filled.restored;
                report.bytes_filled = filled.bytes_restored;
            }
            let mut verified = maintenance::verify_as(&to, None, maintenance::VerifyAs::Either)?;
            if options.skip_missing_blobs {
                // Only the absent blobs are tolerated (format spec 4.6: a lost blob is not
                // damage); a damaged one, and every other problem, still fails the copy.
                let missing: std::collections::BTreeSet<String> = verified
                    .blob_faults
                    .iter()
                    .filter(|(_, fault)| *fault == blobs::BlobFault::Missing)
                    .map(|(blob, _)| blobs::blob_name(blob))
                    .collect();
                verified
                    .problems
                    .retain(|problem| !missing.contains(&problem.path));
                report.blobs_missing = missing.into_iter().collect();
            }
            if !verified.is_ok() {
                return Err(PersistError::store(
                    "convert the store",
                    StoreFailure::CopyDoesNotVerify,
                    format!(
                        "the copy in {} does not verify: {:?}",
                        to.display(),
                        verified.problems
                    ),
                ));
            }
            Ok(report)
        })();
        if result.is_err() {
            undo_create(&to, existed);
        }
        result
    }

    /// [`Store::repair_to`] of the store in `dir`, without its lock (nothing in `dir` is
    /// written).
    pub fn repair_dir(
        dir: impl IntoStoreDir,
        new_dir: impl IntoStoreDir,
    ) -> Result<RepairReport, PersistError> {
        Self::repair_dir_with(dir, new_dir, RepairOptions::new())
    }

    /// [`Store::repair_dir`] with options (leaving out the definitions whose blobs are missing
    /// or damaged: [`RepairOptions::with_drop_damaged_blobs`]).
    pub fn repair_dir_with(
        dir: impl IntoStoreDir,
        new_dir: impl IntoStoreDir,
        options: RepairOptions,
    ) -> Result<RepairReport, PersistError> {
        StoreCore::repair_at(
            &DirPath::root(dir.into_store_dir()),
            &DirPath::root(new_dir.into_store_dir()),
            &options,
        )
    }

    /// The damage report of the store in `dir` without opening it (no lock, nothing
    /// written): what maintenance mode would show.
    ///
    /// A layer store (format spec 7.5) is scanned too, without its base: the report lists the
    /// damage of its files and the readable position (a note says it is a layer store; it is
    /// not opened in maintenance mode or repaired).
    pub fn damage_report_dir(dir: impl IntoStoreDir) -> Result<DamageReport, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        let dir = upgrade::older_view(&dir).unwrap_or(dir);
        let mut report = damage::salvage_as(
            &dir,
            &ReadOptions::new().with_max_value_depth(4096),
            files::StoreKind::Either,
        )?
        .report;
        if let Ok(Some(base)) = layer_base_in(&dir) {
            report.notes.push(format!(
                "a layer store over the base {base}: the report covers its own files (the \
                 base is not read); a damaged layer store opens neither in maintenance mode \
                 nor is it repaired: restore a backup of it, or rebuild the layer"
            ));
        }
        Ok(report)
    }

    /// Loads the store in `dir` read-only at `target` (format spec 12.1): the
    /// nearest snapshot at or before the target plus the WAL up to it. Takes no lock and
    /// changes no file, so it works while a writer has the store open (an incomplete last
    /// record is ignored). The graph is unpublished and without a journal: a past state.
    /// Read-write from a past target is [`Store::fork`].
    pub fn open_read_only(
        dir: impl IntoStoreDir,
        target: RecoveryTarget,
    ) -> Result<Recovered, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        let mut recovered = StoreCore::load_at(&dir, target, &ReadOptions::default())?;
        recovered.models = model_catalog::models_of_view(&dir, &recovered.graph)?;
        Ok(recovered)
    }

    /// Writes a snapshot of the CLOSED store in `dir` (`graphersal store checkpoint`): takes
    /// the writer lock (a store open elsewhere is refused with [`PersistError::Locked`]),
    /// completes an interrupted operation (`INTENT`) and removes temporary files as an open
    /// would, then merges the newest snapshot with the whole WAL after it (format spec 12.3)
    /// without loading the graph: memory proportional to that WAL, untouched segments reused
    /// by reference. A torn last record is ignored (the next open cuts it), a recorded cut of a
    /// refused record honoured; no Checkpoint record is appended and `GRAPH` is not changed.
    /// Beyond [`StoreOptions::with_checkpoint_merge_bytes`] the store is loaded and its graph
    /// encoded. `options` gives the codec, segment size and merge bound (the chunk size is the
    /// store's). Damage stops it with the error and nothing written.
    pub fn checkpoint_dir(
        dir: impl IntoStoreDir,
        options: StoreOptions,
        name: Option<&str>,
    ) -> Result<CheckpointReport, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        let (_lock, graph_file) = closed_commit::closed_store_prelude(&dir)?;
        let name = name.unwrap_or_default();
        // The name's uniqueness is checked once the position is known (the merge does it).
        check_snapshot_name(&[], name)?;
        let write = checkpoint_write_options(&options, graph_file.chunk_bytes, name);
        let merged = if options.checkpoint_merge_bytes == 0 {
            merge::Merged::TooLarge { wal_bytes: 0 }
        } else {
            merge::merge_checkpoint(&merge::MergeRequest {
                dir: &dir,
                graph_file: &graph_file,
                durable: None,
                write: &write,
                read: &options.read,
                max_wal_bytes: options.checkpoint_merge_bytes,
            })?
        };
        match merged {
            merge::Merged::Written { info, stats } => Ok(CheckpointReport::merged(*info, &stats)),
            merge::Merged::Current { commit_seq } => {
                let existing = list_snapshot_infos(&dir)?;
                match existing_snapshot(&existing, commit_seq, name)? {
                    Some(same) => Ok(CheckpointReport::existing(same)),
                    None => Err(PersistError::store(
                        "write a checkpoint",
                        StoreFailure::ChangedConcurrently,
                        format!("the snapshot at commit {commit_seq} vanished"),
                    )),
                }
            }
            merge::Merged::TooLarge { .. }
            | merge::Merged::Wide { .. }
            | merge::Merged::NoBase
            | merge::Merged::Layer => {
                let recovered = StoreCore::load_at(&dir, RecoveryTarget::Latest, &options.read)?;
                encode_closed_checkpoint(&dir, &recovered.graph, &write, name)
            }
        }
    }

    /// Identity, position and files of the store in `dir`, read from its files without a lock
    /// (works while a writer has it open): the position is the last complete commit in the WAL.
    pub fn inspect(dir: impl IntoStoreDir) -> Result<StoreInfo, PersistError> {
        let dir = &DirPath::root(dir.into_store_dir());
        // A layer store too (format spec 7.5): its info names the base.
        files::refuse_other_version_as(dir, files::StoreKind::Any)?;
        let file = read_graph_file(dir)?.file;
        let mut info = info_of(dir, &file, BlobCount::Unreferenced, None)?;
        let (commit_seq, time) = maintenance::last_commit_in_files(dir, &info.snapshots)?;
        info.commit_seq = commit_seq;
        info.last_commit_at = time;
        (info.definitions_by_kind, info.schema_models) = maintenance::definitions_in_files(dir)?;
        info.definitions = info.definitions_by_kind.values().sum();
        // A layer store keeps no model: the model definitions of its catalog are the base's.
        if info.layer_base.is_none() {
            info.models = model_catalog::infos_in_files(dir)?;
        }
        info.default_model = info
            .models
            .iter()
            .find(|m| m.default)
            .map(|m| m.repo.clone());
        Ok(info)
    }

    /// [`Store::fork`] of the store in `dir`, read without a lock.
    pub fn fork_dir(
        dir: impl IntoStoreDir,
        target: RecoveryTarget,
        new_dir: impl IntoStoreDir,
    ) -> Result<ForkReport, PersistError> {
        StoreCore::fork_at(
            &DirPath::root(dir.into_store_dir()),
            target,
            &DirPath::root(new_dir.into_store_dir()),
            None,
        )
    }

    /// [`Store::compaction_advice`] of the store in `dir`, without a lock (works while a writer
    /// has it open).
    pub fn compaction_advice_dir(
        dir: impl IntoStoreDir,
        policy: CompactionPolicy,
    ) -> Result<CompactionAdvice, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        files::refuse_other_version_as(&dir, files::StoreKind::Any)?;
        let file = read_graph_file(&dir)?.file;
        let blocked = file.backup.map(|marker| {
            format!(
                "it is a backup (up to commit {}): restore it first",
                marker.commit_seq
            )
        });
        compaction::advise(&dir, policy, blocked, None)
    }

    /// What [`Store::prune`] (or [`Store::prune_backup`] on a backup directory) up to `up_to`
    /// would remove from the store in `dir`, without removing anything and without a lock:
    /// the same estimate the compaction advice makes (names only, plus the `marks` file when a
    /// snapshot would go). Front ends read its [`PruneReport::marks_unreachable`] to ask before
    /// a prune makes marks unreachable (the CLI's `store prune` refuses without
    /// `--drop-marks` then); the prune itself never asks.
    pub fn prune_estimate_dir(
        dir: impl IntoStoreDir,
        up_to: u64,
    ) -> Result<PruneReport, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        files::refuse_other_version_as(&dir, files::StoreKind::Any)?;
        read_graph_file(&dir)?;
        Ok(maintenance::prune_estimate(&dir, up_to, None)?.0)
    }

    /// [`Store::verify`] of the store in `dir`, without a lock (works while a writer has it
    /// open; an incomplete last record is then a note, not damage).
    ///
    /// A layer store (format spec 7.5) is verified without its base: every checksum of its
    /// files and its layer files decoded, its snapshots not loaded (a note says so;
    /// [`Store::verify_layer_dir`] loads them over the base).
    pub fn verify_dir(dir: impl IntoStoreDir) -> Result<VerifyReport, PersistError> {
        maintenance::verify_as(
            &DirPath::root(dir.into_store_dir()),
            None,
            maintenance::VerifyAs::Either,
        )
    }

    /// [`Store::verify_dir`] with options ([`VerifyOptions`]): cancellable and incremental as
    /// for [`Store::verify_with`]. A closed directory takes no lock, so this form only READS
    /// the record of verified files (an open writable store writes it).
    pub fn verify_dir_with(
        dir: impl IntoStoreDir,
        options: &VerifyOptions,
    ) -> Result<VerifyReport, PersistError> {
        let outcome = maintenance::verify_run(
            &DirPath::root(dir.into_store_dir()),
            None,
            maintenance::VerifyAs::Either,
            options,
        )?;
        if outcome.cancelled {
            return Err(verified::cancelled("verify the store"));
        }
        Ok(outcome.report)
    }

    /// [`Store::backup`] of the store in `dir` by another process (no durable end there: the
    /// WAL is copied up to its last complete, valid record).
    pub fn backup_dir(
        dir: impl IntoStoreDir,
        target_dir: impl IntoStoreDir,
    ) -> Result<BackupReport, PersistError> {
        Self::backup_dir_with(dir, target_dir, BackupMode::Auto)
    }

    /// [`Store::backup_dir`] with a [`BackupMode`].
    pub fn backup_dir_with(
        dir: impl IntoStoreDir,
        target_dir: impl IntoStoreDir,
        mode: BackupMode,
    ) -> Result<BackupReport, PersistError> {
        let target = DirPath::root(target_dir.into_store_dir());
        let mut report =
            backup::backup_into(&DirPath::root(dir.into_store_dir()), None, &target, mode)?;
        // A layer store (format spec 7.5): the backup is useless without its base, and it
        // keeps no model.
        let layer = layer_base_in(&target)?;
        if layer.is_none() {
            // The models the backup holds, as the live store's backup reports them.
            report.models = model_catalog::infos_in_files(&target)?;
        }
        report.of_layer(layer);
        Ok(report)
    }

    /// [`Store::backup_zip`] of the store in `dir` by another process.
    #[cfg(feature = "persist-zip")]
    pub fn backup_zip_dir<W>(
        dir: impl IntoStoreDir,
        mut archive: W,
    ) -> Result<BackupReport, PersistError>
    where
        W: std::io::Read + std::io::Write + std::io::Seek + Send,
    {
        Self::backup_zip_dir_with(dir, &mut archive, ModelCopy::Include)
    }

    /// [`Store::backup_zip_with`] of the store in `dir` by another process.
    #[cfg(feature = "persist-zip")]
    pub fn backup_zip_dir_with<W>(
        dir: impl IntoStoreDir,
        mut archive: W,
        models: ModelCopy,
    ) -> Result<BackupReport, PersistError>
    where
        W: std::io::Read + std::io::Write + std::io::Seek + Send,
    {
        let dir = DirPath::root(dir.into_store_dir());
        let mut report = maintenance::backup_to_zip(&dir, None, &mut archive, models)?;
        let layer = layer_base_in(&dir)?;
        if models == ModelCopy::Include && layer.is_none() {
            report.models = model_catalog::infos_in_files(&dir)?;
        }
        report.of_layer(layer);
        Ok(report)
    }

    /// Unpacks a backup ZIP ([`Store::backup_zip`]) into `dir` (which must not exist or be
    /// empty); every entry's CRC is checked. The result is the LIVE store, not a marked backup
    /// (unpacking an archive is the explicit request to restore it): open it with
    /// [`Store::open`]. A ZIP of a store of an older released format (Graphersal 0.1.x) is
    /// upgraded to the current format as it is restored ([`Store::upgrade_in_place`] of the
    /// unpacked store: verified, everything carried); the archive itself is only read.
    #[cfg(feature = "persist-zip")]
    pub fn restore_zip(
        reader: impl std::io::Read,
        dir: impl IntoStoreDir,
    ) -> Result<(), PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        let existed = dir.exists();
        zip::restore(reader, &dir)?;
        // The models' files against their manifests (the archive's CRCs passed already).
        for id in models::model_ids(&dir)? {
            if let Some((path, reason)) = models::check(&dir, &id).1.into_iter().next() {
                files::undo_new_dir(&dir, existed);
                return Err(PersistError::corrupt(
                    format!("backup archive entry {path}"),
                    0,
                    reason,
                ));
            }
        }
        // A backup of a NEWER format (format spec 15): nothing of it is left behind. A layer
        // store's backup becomes a layer store over the same base (format spec 7.5).
        if let Err(err) = files::refuse_newer_version_as(&dir, files::StoreKind::Either) {
            files::undo_new_dir(&dir, existed);
            return Err(err);
        }
        // The blobs are foreign input (format spec 12.8): every one against its hash, length
        // and CRC-32C.
        if let Err((path, reason)) = blobs::check_foreign_dir(&dir) {
            files::undo_new_dir(&dir, existed);
            return Err(PersistError::corrupt(
                format!("backup archive entry {path}"),
                0,
                reason,
            ));
        }
        let mut file = match read_graph_file(&dir) {
            Ok(read) => read.file,
            // A backup of a released older store format is upgraded through the converter
            // (verified; format spec 15.1); a pre-release one leaves nothing behind.
            Err(PersistError::OlderFormat { found, .. }) if upgradable_from(found) => {
                if let Err(err) = upgrade::upgrade_in_place(&dir) {
                    files::undo_new_dir(&dir, existed);
                    return Err(err);
                }
                read_graph_file(&dir)?.file
            }
            Err(err @ PersistError::OlderFormat { .. }) => {
                files::undo_new_dir(&dir, existed);
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        if file.backup.take().is_some() {
            write_graph_file(&dir, &file)?;
        }
        Ok(())
    }

    /// Makes the backup in `dir` the LIVE store, IN PLACE (the "the original is lost, continue
    /// from the backup" case): its backup marker is cleared, so it opens read-write with
    /// [`Store::open`] and keeps the original's lineage (the same `graph_id`). An interrupted
    /// incremental backup into it is rolled back first. Returns the marker that was cleared.
    /// For an independent writable copy that leaves the backup as it is, fork it
    /// ([`Store::fork_dir`]) instead.
    pub fn restore_backup(dir: impl IntoStoreDir) -> Result<BackupMarker, PersistError> {
        backup::restore(&DirPath::root(dir.into_store_dir()))
    }

    /// [`Store::prune`] of the backup in `dir` (a backup has its own retention, by the same
    /// rules): takes the backup directory's writer lock; an interrupted increment is rolled
    /// back first. Fails on a store that is not a backup (open it and prune it).
    pub fn prune_backup(dir: impl IntoStoreDir, up_to: u64) -> Result<PruneReport, PersistError> {
        backup::prune(&DirPath::root(dir.into_store_dir()), up_to)
    }

    /// The backup marker of the directory `dir` (`None`: a store, not a backup).
    pub fn backup_marker_dir(dir: impl IntoStoreDir) -> Result<Option<BackupMarker>, PersistError> {
        backup::marker_of(&DirPath::root(dir.into_store_dir()))
    }

    /// Opens the BACKUP in `dir` READ-ONLY as a [`Store`] (its latest state): listing,
    /// [`Store::info`], [`Store::read_only_at`] (any commit it holds), [`Store::fork`],
    /// [`Store::verify`], [`Store::export_packed`] and backups of it work; every commit of
    /// [`Store::graph`], marks, checkpoints, prune and rollback are refused with
    /// [`PersistError::IsBackup`]. Takes no lock and writes nothing (an incremental backup may
    /// continue it meanwhile; this store keeps the state it loaded). Fails on a directory that
    /// is not a backup ([`Store::open`] opens those).
    pub fn open_backup(
        dir: impl IntoStoreDir,
        options: StoreOptions,
    ) -> Result<Store, PersistError> {
        Self::from_core(StoreCore::open_backup_at(
            DirPath::root(dir.into_store_dir()),
            options,
            &TraversalGraphs,
        )?)
    }

    /// [`Store::attic_list`] of the store in `dir`, without a lock. A listing of the files:
    /// works on a layer store too.
    pub fn attic_list_dir(dir: impl IntoStoreDir) -> Result<Vec<AtticEntry>, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        files::refuse_other_version_as(&dir, files::StoreKind::Any)?;
        rollback::attic_list(&dir)
    }

    /// [`Store::attic_changes`] of the store in `dir`, without a lock. The entry's journal
    /// records: works on a layer store too.
    pub fn attic_changes_dir(
        dir: impl IntoStoreDir,
        id: &str,
    ) -> Result<ChangesSince, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        files::refuse_other_version_as(&dir, files::StoreKind::Any)?;
        StoreCore::attic_changes_at(&dir, id)
    }

    /// [`Store::attic_fork`] of the store in `dir`, without a lock.
    pub fn attic_fork_dir(
        dir: impl IntoStoreDir,
        id: &str,
        new_dir: impl IntoStoreDir,
    ) -> Result<ForkReport, PersistError> {
        rollback::attic_fork(
            &DirPath::root(dir.into_store_dir()),
            id,
            &DirPath::root(new_dir.into_store_dir()),
            None,
        )
    }
}

impl<S: PersistentStorage + Default> Store<S> {
    /// The `Store` of an opened core: the core's graph, typed.
    fn from_core(core: StoreCore) -> Result<Store<S>, PersistError> {
        let graph = core
            .shared
            .graph
            .clone()
            .into_any()
            .downcast::<Graph<S>>()
            .map_err(|_| {
                PersistError::Graph(crate::error::GraphError::unsupported(
                    "a store whose graph is not of the store's storage type",
                ))
            })?;
        // The lock's wait and hold times go to the store's workload statistics.
        graph.attach_workload_stats(Arc::clone(&core.shared.workload));
        // The store's system journal is the graph's (a graph made by the store has none yet).
        graph.attach_system_journal(Arc::clone(&core.shared.system_journal));
        Ok(Store {
            core: Arc::new(core),
            graph,
        })
    }

    /// Opens the store in `dir` read-write as [`Store::open`] does, with the graph held by a
    /// storage of the host's type `S` (not covered by the compatibility policy, like [`PersistentStorage`]): `empty`
    /// builds the empty instance the store is loaded into (through the storage's load sink,
    /// then the WAL replayed by [`PersistentStorage::replay`]). The files are the same for
    /// every storage type, so this opens a store written as `Store<TraversalGraph>` too (and
    /// [`Store::open`] opens one written here).
    ///
    /// The storage must claim `atomic` and `change_capture`
    /// ([`StorageCapabilities`](crate::graph::StorageCapabilities)): the journal writes its
    /// record in `before_commit` and must be able to veto. Without them the open fails with
    /// [`PersistError::Store`] of cause [`StoreFailure::MissingCapability`] naming the missing
    /// one. A store that opens in maintenance mode (damage, [`Store::maintenance`]) holds the
    /// salvaged state copied into a new `S` from `empty`.
    pub fn open_in(
        dir: impl IntoStoreDir,
        options: StoreOptions,
        empty: impl Fn() -> S + Send + Sync + 'static,
    ) -> Result<Store<S>, PersistError> {
        Self::from_core(StoreCore::open_at(
            DirPath::root(dir.into_store_dir()),
            options,
            &graph::Storages(empty),
        )?)
    }

    /// Creates a store whose first snapshot is `graph`, a storage of the host's type `S`
    /// (its data, schema, catalog, lineage id, commit position and auto-id sequences; written
    /// through the read API), and opens it as [`Store::open_in`] does with `S::default` as
    /// the empty instance. `dir` must not exist or be empty. The capability precondition of
    /// [`Store::open_in`] is checked BEFORE anything is written.
    pub fn create_in(
        dir: impl IntoStoreDir,
        graph: S,
        options: StoreOptions,
    ) -> Result<Store<S>, PersistError> {
        graph::require_journal_capabilities(graph.capabilities()?)?;
        // A layer (format spec 7.5) needs its base to open again: `S::default` is not it.
        if graph.layer_parts()?.is_some() {
            return Err(PersistError::store(
                "create the store",
                StoreFailure::LayerStore,
                "the graph is a layer: a layer store is created with Store::create_layer or \
                 Store::create_layer_with, which open it over its base",
            ));
        }
        let dir = DirPath::root(dir.into_store_dir());
        let lineage = vec![LineageEntry {
            graph_id: graph.graph_id(),
            branched_at: 0,
            time: now(),
        }];
        StoreCore::create_lineage(
            &dir,
            &graph,
            lineage,
            WriteOptions::new(),
            &options,
            ("create", None),
        )?;
        drop(graph);
        Self::from_core(StoreCore::open_at(
            dir,
            options,
            &graph::Storages(S::default),
        )?)
    }

    /// Creates a store from a packed snapshot (`.gsnap`) as [`Store::create_from_packed`]
    /// does, and opens it as [`Store::open_in`] does.
    pub fn create_from_packed_in(
        dir: impl IntoStoreDir,
        packed: impl std::io::Read,
        options: StoreOptions,
        empty: impl Fn() -> S + Send + Sync + 'static,
    ) -> Result<Store<S>, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        StoreCore::create_from_packed_at(&dir, packed, &options)?;
        Self::from_core(StoreCore::open_at(dir, options, &graph::Storages(empty))?)
    }

    /// Opens the BACKUP in `dir` read-only as [`Store::open_backup`] does, with the graph held
    /// by a storage of the host's type `S` built by `empty` (see [`Store::open_in`]).
    pub fn open_backup_in(
        dir: impl IntoStoreDir,
        options: StoreOptions,
        empty: impl Fn() -> S + Send + Sync + 'static,
    ) -> Result<Store<S>, PersistError> {
        Self::from_core(StoreCore::open_backup_at(
            DirPath::root(dir.into_store_dir()),
            options,
            &graph::Storages(empty),
        )?)
    }

    /// Loads the store in `dir` read-only at `target` as [`Store::open_read_only`] does, into
    /// `empty`, an empty storage of the host's type `S` (no lock, no file changed; the graph
    /// is unpublished and without a journal).
    pub fn open_read_only_in(
        dir: impl IntoStoreDir,
        target: RecoveryTarget,
        empty: S,
    ) -> Result<Recovered<S>, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        let mut recovered = StoreCore::load_plan_at(
            &dir,
            target,
            &ReadOptions::default(),
            files::StoreKind::Plain,
        )?
        .run_in(empty)?;
        recovered.models = model_catalog::models_of_view(&dir, &recovered.graph)?;
        Ok(recovered)
    }

    /// Why the store is read-only because it holds something critical this version does not
    /// know (format spec 16 rule 3: a critical definition of an unknown kind, a snapshot file of
    /// a critical unknown segment kind): commits, marks, checkpoints, prune and rollback are
    /// refused with [`PersistError::ReadOnly`]; reading, [`Store::fork`], [`Store::backup`] and
    /// [`Store::verify`] work and keep it. `None`: not for that reason.
    ///
    /// Fails with [`StoreFailure::LockPoisoned`] when a thread panicked while it held the
    /// store's lock of that reason (the answer would be a guess).
    pub fn read_only_reason(&self) -> Result<Option<String>, PersistError> {
        self.core.read_only_reason()
    }

    /// The damage report when the store opened in maintenance mode (format spec 13): damage
    /// was found, so it is READ-ONLY (commits, marks, checkpoints, prune and rollback are
    /// refused with [`PersistError::Maintenance`]). Read what is intact; repair with
    /// [`Store::repair_to`]. `None`: the store is healthy and writable.
    pub fn maintenance(&self) -> Option<&DamageReport> {
        self.core.maintenance()
    }

    /// Builds a repaired copy of this store in `new_dir` (format spec 13; never in place: a
    /// failing disk gets no more writes): damaged snapshot chunks are rebuilt from donors
    /// (an older snapshot's chunks for the id range plus the WAL for it), damaged WAL records
    /// a later snapshot covers are skipped, otherwise the replay continues after the gap and
    /// every element whose state differs from a later record's before image is reported as
    /// diverged. The new store has a new lineage whose parent is this one; it is verified
    /// before this returns. The damaged files are never changed or deleted. Works on a healthy
    /// store too (a fresh copy). Marks are not carried (the new lineage starts without any):
    /// [`RepairReport::marks_not_carried`] lists them. The repair works on a `TraversalGraph`
    /// of its own whatever this store's storage type; the files it writes are
    /// storage-independent, so a host opens the new store with [`Store::open_in`].
    pub fn repair_to(&self, new_dir: impl IntoStoreDir) -> Result<RepairReport, PersistError> {
        self.core.repair_to(new_dir, &RepairOptions::new())
    }

    /// [`Store::repair_to`] with options ([`RepairOptions::with_drop_damaged_blobs`]).
    pub fn repair_to_with(
        &self,
        new_dir: impl IntoStoreDir,
        options: RepairOptions,
    ) -> Result<RepairReport, PersistError> {
        self.core.repair_to(new_dir, &options)
    }

    /// [`Store::open_read_only`] of this store's directory into a new `S::default()` (no lock
    /// is taken; the open store is not changed).
    pub fn read_only_at(&self, target: RecoveryTarget) -> Result<Recovered<S>, PersistError> {
        self.core.read_only_at(target, S::default())
    }

    /// What the open did (clean close, recovery, torn tail cut, ...).
    pub fn open_report(&self) -> &OpenReport {
        self.core.open_report()
    }

    /// The graph. Every commit of it goes to the WAL before it returns.
    pub fn graph(&self) -> &Arc<Graph<S>> {
        &self.graph
    }

    /// The store directory.
    pub fn dir(&self) -> &Arc<dyn StoreDir> {
        self.core.dir()
    }

    /// Where the store is, for messages ([`StoreDir::location`]: a path, `memory:main`).
    pub fn location(&self) -> String {
        self.core.location()
    }

    /// The durable end of the WAL (lock-free).
    pub fn durable_end(&self) -> DurablePosition {
        self.core.durable_end()
    }

    /// The error of the last automatic checkpoint, if it failed; `None` again after one
    /// succeeded. A failed automatic checkpoint is retried at the next commit while the WAL since
    /// the last snapshot is still at or above [`StoreOptions::with_checkpoint_after_bytes`]
    /// (at most one attempt per commit, never in a loop of its own; on wasm32 at the next
    /// [`Store::run_due_checkpoint`]). A manual [`Store::checkpoint`] reports its own error.
    /// The error is the checkpoint's own [`PersistError`] (shared: it stays readable until the
    /// next automatic checkpoint). Fails with [`StoreFailure::LockPoisoned`] when a thread
    /// panicked while it held the lock of that error.
    pub fn last_auto_checkpoint_error(&self) -> Result<Option<Arc<PersistError>>, PersistError> {
        self.core.last_auto_checkpoint_error()
    }

    /// Writes a snapshot of the current state (format spec 12.3): MERGED from the newest
    /// snapshot and the WAL after it, without the graph's lock (commits go on meanwhile; the
    /// journal is synced first when the durable end lags the last commit), with memory
    /// proportional to that WAL; segments no commit touched are reused by reference (an
    /// incremental snapshot). Written to `snapshots/tmp-*`, synced, verified, renamed; then a
    /// Checkpoint record goes to the WAL and the next record starts a new WAL segment. Beyond
    /// [`StoreOptions::with_checkpoint_merge_bytes`] the loaded graph is encoded under its read
    /// lock instead. Damage in what the merge reads fails the checkpoint with nothing written.
    ///
    /// A `name` (at most 255 bytes) must be unique in the store. When a snapshot at the current
    /// commit already exists, it is returned unchanged (and a different `name` is an error).
    pub fn checkpoint(&self, name: Option<&str>) -> Result<SnapshotInfo, PersistError> {
        self.core.checkpoint(name)
    }

    /// Sets a mark at the current position ([`GraphStorage::mark`](crate::graph::GraphStorage::mark)); names are unique along
    /// the store's whole history (the `marks` file), also the names of marks a prune made
    /// unreachable.
    pub fn mark(&self, name: &str) -> Result<Mark, PersistError> {
        self.core.mark(name)
    }

    /// The snapshots, oldest first, from their manifests' fixed parts (`meta` is not read).
    pub fn snapshots(&self) -> Result<Vec<SnapshotInfo>, PersistError> {
        self.core.snapshots()
    }

    /// The marks a target can reach, in order (the `marks` file; rebuilt from the WAL when it
    /// is missing): a mark before the oldest snapshot is left out, a prune removed the history
    /// it needs ([`PruneReport::marks_unreachable`] names them).
    pub fn marks(&self) -> Result<Vec<Mark>, PersistError> {
        self.core.marks()
    }

    /// Identity, position and files of this open store.
    pub fn info(&self) -> Result<StoreInfo, PersistError> {
        self.core.info(BlobCount::Unreferenced)
    }

    /// [`Store::info`] for a front end that shows it often (the playground's Store menu): the
    /// same answer, except that [`StoreInfo::blobs`] is a listing by names and lengths
    /// ([`BlobUsage::unreferenced`](blobs::BlobUsage::unreferenced) is `0`: not counted). It
    /// reads only names, lengths and the small metadata files (`GRAPH`, `marks`, the head of every snapshot manifest, every attic
    /// entry's `ATTIC` file), never the WAL, the attic entries' WAL or a blob, so its cost does
    /// not grow with the length of the history. ([`Store::info`] counts the unreferenced blobs
    /// from the snapshots' blob tables and the ledger, and reads the attic entries' WAL only for
    /// a blob neither of them references.)
    pub fn quick_info(&self) -> Result<StoreInfo, PersistError> {
        self.core.info(BlobCount::Listing)
    }

    /// Writes a packed snapshot (`.gsnap`) to `writer`, without any graph lock: with
    /// `commit_seq`, the stored snapshot at that commit, copied; with `None`, the store's latest
    /// durable state: the newest snapshot, copied when no commit follows it, else with the
    /// commits of the WAL after it merged in as a checkpoint merges them (format spec 8, 12.3:
    /// untouched segments copied, touched ones encoded, memory proportional to what the commits
    /// touched; nothing is written into the store). A layer store whose WAL holds commits after
    /// its newest snapshot refuses with [`StoreFailure::LayerStore`]: they are merged only over
    /// its base (checkpoint it first). Waits while a rollback or an attic change moves files;
    /// while it runs (a slow `writer` included) they and a prune are refused.
    pub fn export_packed(
        &self,
        commit_seq: Option<u64>,
        writer: impl std::io::Write,
    ) -> Result<SnapshotInfo, PersistError> {
        self.core
            .export_packed(commit_seq, writer, ModelCopy::Include)
    }

    /// [`Store::export_packed`] that carries the store's embedding models
    /// ([`ModelCopy::Include`], what [`Store::export_packed`] does) or leaves them out
    /// ([`ModelCopy::Exclude`]). The models travel as named extra files of an ignorable kind
    /// (format spec 4.5, 8): a Graphersal without models (0.3.0) loads such a snapshot and
    /// ignores them. Every model file is checked against its manifest first; a damaged one
    /// stops the export (export without models then).
    pub fn export_packed_with(
        &self,
        commit_seq: Option<u64>,
        writer: impl std::io::Write,
        models: ModelCopy,
    ) -> Result<SnapshotInfo, PersistError> {
        self.core.export_packed(commit_seq, writer, models)
    }

    /// Puts the blobs a packed snapshot carries (format spec 4.6, 8: the model blobs its
    /// catalog references) into this open store, leaving its graph alone: a host that loaded a
    /// `.gsnap` into a store through its graph ([`Store::create_with`]) keeps the file's models
    /// this way ([`Store::create_from_packed`] does it itself). Every blob is checked by its
    /// hash, length and CRC-32C; a blob the store holds already stays as it is. Returns the
    /// blobs of the file; a blob no commit of the store references is removed by the next
    /// prune. Refused on a read-only store.
    pub fn import_models_from_packed(
        &self,
        packed: impl std::io::Read,
    ) -> Result<Vec<crate::value::BlobRef>, PersistError> {
        self.core.writable("add the models of a packed snapshot")?;
        let gate = self.core.shared.blob_gate.clone();
        let mut held = Vec::new();
        let result =
            snapshot_dir::import_packed_models(&self.core.shared.dir, packed, &mut |blob| {
                gate.hold(blob);
                held.push(blob.clone());
            });
        for blob in &held {
            gate.release(blob);
        }
        let (legacy, blobs) = result?;
        // The model rows of a Graphersal 0.4.0 file (format spec 4.5, 8) landed in `models/`:
        // each is imported as a blob with its definition (one unit each), then `models/` goes.
        if !legacy.is_empty() {
            let dir = self.core.shared.dir.clone();
            let definitions = self.models()?;
            let mut taken: Vec<String> = Vec::new();
            for model in legacy {
                let legacy = migrate_models::legacy_of(&dir, model)?;
                let suffix = format!("@{}", legacy.short());
                // The catalog keeps one model per repository: a repository another model
                // takes (in the store or earlier in this file) gives `local/<12 hex>`.
                let free = |repo: &str| {
                    !taken.iter().any(|t| t == repo)
                        && definitions
                            .iter()
                            .filter(|m| m.repo == repo)
                            .all(|m| m.identity.ends_with(&suffix))
                };
                let repo = match &legacy.model.repo {
                    Some(repo) if free(repo) => repo.clone(),
                    _ => format!("local/{}", legacy.short()),
                };
                taken.push(repo.clone());
                let prepared = migrate_models::prepared(&dir, &legacy, &repo);
                self.import_prepared(
                    prepared,
                    &ImportModelOptions::new().with_principal(migrate_models::UPGRADE_PRINCIPAL),
                )?;
            }
            migrate_models::remove_models_dir(&dir)?;
        }
        Ok(blobs)
    }

    /// Writes the content `reader` yields as a blob of this open store (format spec 4.6):
    /// streamed into a temporary file with its SHA-256, CRC-32C and length (constant memory),
    /// synced and renamed to `blobs/<2 hex>/<hash>`; a blob of the same content stored already
    /// is kept (deduplicated). The returned [`PendingBlob`] protects the blob from every
    /// collection (prune, attic removal, rollback `delete`) while it lives: reference its
    /// [`BlobRef`](crate::blob::BlobRef) in a catalog definition, commit, then drop it (a blob
    /// no commit references is an orphan the next prune removes). Refused on a read-only store.
    pub fn write_blob(&self, reader: &mut dyn std::io::Read) -> Result<PendingBlob, PersistError> {
        self.core.writable("write a blob")?;
        let gate = self.core.shared.blob_gate.clone();
        let mut held: Option<crate::value::BlobRef> = None;
        let written = blobs::write_blob(&self.core.shared.dir, reader, &mut |blob| {
            gate.hold(blob);
            held = Some(blob.clone());
        });
        let written = match written {
            Ok(written) => written,
            Err(err) => {
                if let Some(blob) = &held {
                    gate.release(blob);
                }
                return Err(err);
            }
        };
        if written.repaired {
            self.core.shared.system_journal.emit(
                &catalogue::BLOB_REPAIRED,
                Event::new(format!(
                    "the damaged blob {} was replaced by intact bytes",
                    blobs::blob_name(&written.blob)
                ))
                .field("hash", written.blob.hash_hex())
                .field("how", "rewritten"),
            );
        }
        Ok(PendingBlob::new(written.blob, gate, written.new))
    }

    /// The content of `blob`, read whole from this store (format spec 4.6): its length checked
    /// first, the process memory ceiling checked before allocating (a blob that does not fit
    /// is [`PersistError::Graph`] with `ResourceLimitExceeded`, operation `"blob read"`), its
    /// CRC-32C after reading. A missing blob is [`StoreFailure::BlobUnavailable`], a damaged
    /// one [`StoreFailure::BlobDamaged`]; either is reported to the system journal
    /// (`blob.damaged`) and never makes the store read-only.
    pub fn read_blob(&self, blob: &crate::value::BlobRef) -> Result<Vec<u8>, PersistError> {
        blobs::read_blob(&self.core.shared.dir, blob).map_err(|err| {
            if let Some(fault) = err.fault() {
                self.core.shared.report_blob_damage(blob, fault, "read");
            }
            err.into_persist("read a blob", blob)
        })
    }

    /// Branches the state at `target` into a NEW store in `new_dir` (format spec 12.5): a new
    /// lineage id with this store's as parent, its first snapshot at the target. This store is
    /// not changed. The snapshot is written from the files without loading the graph: the
    /// newest snapshot at or before the target with the commits after it up to the target
    /// merged in (format spec 12.3; untouched segments copied with the new lineage in their
    /// headers, touched ones encoded; a layer store loads its layer over the base). Marks are
    /// not carried (the new lineage starts without any):
    /// [`ForkReport::marks_not_carried`] lists the ones of the forked history. Waits while a
    /// rollback or an attic change moves files; while it runs they and a prune are refused.
    pub fn fork(
        &self,
        target: RecoveryTarget,
        new_dir: impl IntoStoreDir,
    ) -> Result<ForkReport, PersistError> {
        self.core.fork(target, new_dir)
    }

    /// Removes snapshots and WAL that only serve targets before `up_to` (an explicit bound:
    /// nothing is ever deleted implicitly). Kept: the newest snapshot at or before `up_to`,
    /// everything after it, and always the last two snapshots and the WAL between them (donor
    /// retention, format spec 12.4); the kept snapshots are verified before anything is deleted.
    /// Fails while a backup, a verification, a fork or an export reads the store's files. Runs under an `INTENT`, so an
    /// interruption is completed at the next open.
    pub fn prune(&self, up_to: u64) -> Result<PruneReport, PersistError> {
        self.core.prune(up_to)
    }

    /// Gives disk space back: [`Store::prune`] up to the current commit (the last two
    /// snapshots, the WAL between them and every attic base stay), then the backend's
    /// compaction ([`StoreDir::compact`]): a single-file store copies its live data into a new
    /// file next to it and replaces the old one atomically (the disk needs room for the live
    /// data meanwhile; commits wait while it runs). For a directory store the prune is all
    /// (its removals free the space at once). [`Store::compaction_advice`] says whether it is
    /// worth it.
    pub fn compact(&self) -> Result<CompactReport, PersistError> {
        self.core.compact()
    }

    /// Whether [`Store::compact`] is worth it now, by the options' [`CompactionPolicy`]
    /// ([`StoreOptions::with_compaction_policy`]), with the numbers behind it: the file's
    /// total and live bytes, its garbage, what a prune would free first, the free disk space
    /// a compaction needs. Cheap: the backend's bookkeeping and the names and lengths of the
    /// store's files, no data is read; safe to poll from any thread while the store is in use.
    /// Never recommended while the store cannot change (maintenance mode, a backup, closed)
    /// or when the disk lacks the space.
    pub fn compaction_advice(&self) -> Result<CompactionAdvice, PersistError> {
        self.core.compaction_advice()
    }

    /// [`Store::compaction_advice`] by another policy.
    pub fn compaction_advice_with(
        &self,
        policy: CompactionPolicy,
    ) -> Result<CompactionAdvice, PersistError> {
        self.core.compaction_advice_with(policy)
    }

    /// Scrubs the whole store: every checksum of `GRAPH`, every snapshot (every file against
    /// its manifest; no element is decoded, so it needs memory for one chunk, not for the
    /// graph), every WAL record, commit continuity, lineage, the `marks` file (format spec
    /// 12.9). Run it regularly: it reports damage while donors still exist. A host that wants
    /// to serve the store as soon as it can be opened verifies in two parts
    /// ([`VerifyOptions::with_scope`]).
    ///
    /// Damage it finds in an open store is damage found while the store is open: with the
    /// damage policy `maintenance` the store turns read-only ([`Store::damage_found`]).
    pub fn verify(&self) -> Result<VerifyReport, PersistError> {
        self.core.verify()
    }

    /// [`Store::verify`] with options ([`VerifyOptions`]): cancellable through a
    /// [`CancelToken`](crate::exec::CancelToken) (then it fails with
    /// [`StoreFailure::Cancelled`], reports no damage and changes nothing but the record of
    /// verified files), and incremental (only what an earlier successful verification of this
    /// store did not read whole, or what changed since, is read; book page "Verify").
    ///
    /// Unless [`VerifyOptions::with_record`] says `false`, an open WRITABLE store records what
    /// this verification read whole without a problem in the sidecar `VERIFIED` (format spec
    /// 4.8): instance data that no copy carries, whose loss only means the next incremental
    /// verification reads everything. A verification that finds a problem removes the record
    /// (so a damaged file is never recorded), a cancelled one keeps only what it read whole.
    /// `verify()` reads and writes no record.
    ///
    /// ```
    /// use graphersal::exec::CancelToken;
    /// use graphersal::persist::{MemDir, Store, StoreOptions, VerifyOptions};
    ///
    /// let store = Store::create(MemDir::new(), StoreOptions::new())?;
    /// let full = store.verify_with(&VerifyOptions::new())?;
    /// let again = store.verify_with(&VerifyOptions::new().with_incremental(true))?;
    /// assert!(full.is_ok() && again.is_ok() && again.incremental);
    ///
    /// let token = CancelToken::new();
    /// token.cancel();
    /// let err = store.verify_with(&VerifyOptions::new().with_cancel(token)).unwrap_err();
    /// assert!(matches!(
    ///     err,
    ///     graphersal::persist::PersistError::Store {
    ///         cause: graphersal::persist::StoreFailure::Cancelled,
    ///         ..
    ///     }
    /// ));
    /// # Ok::<(), graphersal::persist::PersistError>(())
    /// ```
    pub fn verify_with(&self, options: &VerifyOptions) -> Result<VerifyReport, PersistError> {
        self.core.verify_with(options)
    }

    /// What the store does when damage is found on disk while it is open (format spec 5.2
    /// bit 5), fixed when the store was created ([`StoreOptions::with_damage_policy`]). Fails
    /// with [`StoreFailure::LockPoisoned`] when a thread panicked while it held the lock of the
    /// store's `GRAPH` file state.
    pub fn damage_policy(&self) -> Result<DamagePolicy, PersistError> {
        self.core.damage_policy()
    }

    /// The store's identity ([`StoreInfo::store_id`], format spec 5.1), fixed when the store
    /// was created; a fork, repair or conversion gets a new one. Fails like
    /// [`Self::damage_policy`].
    pub fn store_id(&self) -> Result<u128, PersistError> {
        self.core.store_id()
    }

    /// The damage found on disk since the store was opened (by [`Store::backup`],
    /// [`Store::checkpoint`] and the automatic checkpoint, [`Store::verify`]), in the order it
    /// was found; empty while none was. It stays reported for as long as the store is open.
    /// With the damage policy `maintenance` the first finding made the store read-only
    /// ([`PersistError::DamageFound`]); save its graph with [`Store::backup_from_memory`] and
    /// repair the store ([`Store::repair_dir`]). Damage found when the store was OPENED is
    /// [`Store::maintenance`] instead. Fails with [`StoreFailure::LockPoisoned`] when a thread
    /// panicked while it held the lock of that list.
    pub fn damage_found(&self) -> Result<Vec<FoundDamage>, PersistError> {
        self.core.damage_found()
    }

    /// Whether the store turned read-only because damage was found on disk while it is open
    /// (its damage policy `maintenance`).
    pub fn is_frozen_by_damage(&self) -> bool {
        self.core.is_frozen_by_damage()
    }

    /// Why the store stopped: an in-place [`Store::rollback_to`] or [`Store::attic_restore`]
    /// failed part-way (its files changed, or loading the new state failed; then the graph in
    /// memory was emptied, [`StoreFailure::ReloadFailed`]). A stopped store writes nothing more:
    /// commits, marks, checkpoints, prune, rollback and restore are refused
    /// ([`StoreFailure::Stopped`]) and closing it writes no `GRAPH`. Close it and open it again:
    /// the open completes the change from its `INTENT` (or undoes it). `None`: not stopped.
    /// Fails with [`StoreFailure::LockPoisoned`] when a thread panicked while it held the lock
    /// of that reason.
    pub fn stopped_reason(&self) -> Result<Option<String>, PersistError> {
        self.core.stopped_reason()
    }

    /// A backup of the store into `target_dir` (format spec 12.6, 12.7), without any graph lock
    /// ([`BackupMode::Auto`]): a FULL backup into an empty or missing directory (the latest
    /// snapshot and the WAL after it up to the journal's durable end), an INCREMENT into a
    /// backup directory of this store (only the snapshots and WAL it does not hold yet: new
    /// snapshots, new WAL segments, and the tail of its last segment up to the durable end,
    /// after checking that the backup's WAL is a prefix of the store's). The store's files
    /// are pinned against `prune` while they are copied (but WAL the backup still needs is not
    /// kept for it: when the store pruned it, the increment is refused and a full backup is
    /// needed).
    ///
    /// The backup holds every commit that returned before it started: with
    /// [`Durability::Interval`], whose durable end moves only when something syncs the journal,
    /// it first syncs the journal once when the durable end lags (under the graph's write lock:
    /// commits wait for that one sync; a failed sync fails the backup with
    /// [`StoreFailure::JournalSyncFailed`]). The other durabilities need no sync.
    ///
    /// The backup keeps the store's lineage and is MARKED in its `GRAPH` file: it opens
    /// read-only ([`Store::open_backup`], [`Store::open_read_only`] at any commit it holds);
    /// [`Store::restore_backup`] makes it the live store. An increment runs under an `INTENT`
    /// in the backup directory: interrupted, it is rolled back at the next backup, restore or
    /// prune of it, and the backup stays a valid store after every step. It follows an
    /// in-place rollback of the store whose target is at or after the backup's position; a
    /// backup of another graph, or one a rollback went behind, is refused.
    pub fn backup(&self, target_dir: impl IntoStoreDir) -> Result<BackupReport, PersistError> {
        self.core.backup(target_dir)
    }

    /// [`Store::backup`] with a [`BackupMode`] ([`BackupMode::Full`]: always a full backup into
    /// an empty or missing directory).
    pub fn backup_with(
        &self,
        target_dir: impl IntoStoreDir,
        mode: BackupMode,
    ) -> Result<BackupReport, PersistError> {
        self.core.backup_with(target_dir, mode)
    }

    /// A backup FROM MEMORY (format spec 12.11): only when the store on disk is damaged
    /// ([`Store::damage_found`] is not empty: a backup, a checkpoint or a verification found
    /// damage while the store is open), its graph in memory is written straight into
    /// `target_dir` by the streaming encoder under the graph's read lock (commits wait): one
    /// snapshot at the graph's commit, `GRAPH` with the backup marker and the store's identity,
    /// lineage and creation parameters, an empty WAL segment after that commit. NOTHING is read
    /// from or written to the store's own directory (a damaged disk gets no more writes).
    ///
    /// Into an empty or missing directory: a full backup. Into a backup of this store
    /// ([`BackupMode::Auto`]): an increment (its snapshot is newer than everything the backup
    /// holds, under an `INTENT` rolled back on failure); a later normal increment of that
    /// backup then needs a full backup and says so. The result is an ordinary marked backup:
    /// [`Store::restore_backup`] makes it the live store, [`Store::fork_dir`] a new one. Marks
    /// are not carried (the backup holds no WAL before its snapshot, like a fork).
    ///
    /// Refused while no damage was found (a normal [`Store::backup`] checks every checksum and
    /// is the right tool then), for a store opened in maintenance mode (its graph is the state
    /// salvaged from donors, not a verified one: [`Store::repair_to`] writes it) and for a
    /// backup opened read-only.
    pub fn backup_from_memory(
        &self,
        target_dir: impl IntoStoreDir,
        mode: BackupMode,
    ) -> Result<BackupReport, PersistError> {
        self.core.backup_from_memory(target_dir, mode)
    }

    /// A full backup as one ZIP archive written to `writer` (stored entries, zip64; feature
    /// `persist-zip`). ZIP backups are always full; the `GRAPH` file inside carries the backup
    /// marker, which [`Store::restore_zip`] clears.
    ///
    /// The archive is written from its current position on and then READ BACK through the
    /// same handle (hence `Read + Seek`: a file opened for reading and writing, a
    /// `Cursor<Vec<u8>>`): every entry's CRC-32 and every checksum of the store files in it.
    /// The store's files are checked before they are copied; damage on either side fails the
    /// backup with [`PersistError::BackupDamaged`] (the caller removes the archive). Like
    /// [`Store::backup`], it holds every commit that returned before it started (with
    /// [`Durability::Interval`] the journal is synced first when its durable end lags).
    #[cfg(feature = "persist-zip")]
    pub fn backup_zip<W>(&self, archive: W) -> Result<BackupReport, PersistError>
    where
        W: std::io::Read + std::io::Write + std::io::Seek + Send,
    {
        self.core.backup_zip(archive, ModelCopy::Include)
    }

    /// [`Store::backup_zip`] that carries the store's embedding models ([`ModelCopy::Include`],
    /// what [`Store::backup_zip`] does) or leaves them out ([`ModelCopy::Exclude`]: an archive
    /// to hand on without the models, which Graphersal 0.3.0 also restores; one with models
    /// it refuses as written by a newer version). Every model file is checked against its
    /// manifest in the store and again in the archive.
    #[cfg(feature = "persist-zip")]
    pub fn backup_zip_with<W>(
        &self,
        archive: W,
        models: ModelCopy,
    ) -> Result<BackupReport, PersistError>
    where
        W: std::io::Read + std::io::Write + std::io::Seek + Send,
    {
        self.core.backup_zip(archive, models)
    }

    /// The backup marker when this store is a backup opened read-only ([`Store::open_backup`]).
    pub fn backup_marker(&self) -> Option<BackupMarker> {
        self.core.backup_marker()
    }

    /// The committed change sets after `commit_seq`, in order, read from the WAL up to its
    /// durable end (CDC, replication, audit). Fails when the WAL after `commit_seq` was pruned.
    /// It does not sync the journal: with [`Durability::Interval`] a commit appears once
    /// something synced it (a later commit after the interval, a checkpoint, a backup, the
    /// close), so a reader never gets a commit a crash of the machine could still lose.
    pub fn changes_since(&self, commit_seq: u64) -> Result<ChangesSince, PersistError> {
        self.core.changes_since(commit_seq)
    }

    /// Rolls the store back IN PLACE to `target` (format spec 12.5): everything after it (later
    /// snapshots, the WAL after it; the WAL segment holding the target is split) moves into
    /// the attic ([`RollbackMode::Move`]) or is deleted ([`RollbackMode::Delete`]); the store
    /// continues as a new lineage (a new `graph_id` whose parent is the old one at the target)
    /// with a new WAL segment. Runs under an `INTENT`, so an interruption is completed at the
    /// next open; commits wait meanwhile. The graph of [`Store::graph`] is replaced in place
    /// (commit hooks the application registered on it are kept).
    ///
    /// Fails when the target is not before the current commit, when no snapshot at or before
    /// it is left, or when the WAL after it cannot be read; refused at once with
    /// [`StoreFailure::FilesInUse`] while a backup, a verification, a fork or an export reads the
    /// files (they wait for a rollback under way).
    pub fn rollback_to(
        &self,
        target: RecoveryTarget,
        mode: RollbackMode,
    ) -> Result<RollbackReport, PersistError> {
        self.core.rollback_to(target, mode)
    }

    /// The attic entries (history moved aside by [`Store::rollback_to`]), oldest first.
    pub fn attic_list(&self) -> Result<Vec<AtticEntry>, PersistError> {
        self.core.attic_list()
    }

    /// The committed change sets of attic entry `id`, in order (who, when, what was rolled
    /// back).
    pub fn attic_changes(&self, id: &str) -> Result<ChangesSince, PersistError> {
        self.core.attic_changes(id)
    }

    /// Puts attic entry `id` back: undoes its rollback (the moved snapshots and WAL return,
    /// the rollback's lineage is dropped). Only while nothing was committed and no mark was
    /// set since that rollback; otherwise fork the entry ([`Store::attic_fork`]). Returns the
    /// commit the store is at afterwards.
    pub fn attic_restore(&self, id: &str) -> Result<u64, PersistError> {
        self.core.attic_restore(id)
    }

    /// Whether [`Store::attic_restore`] of entry `id` would be allowed now, without changing
    /// anything: `Ok(())`, or the error the restore would fail with (new commits or marks since
    /// that rollback, another rollback since, maintenance mode, no such entry). A UI offers
    /// the restore only when this is `Ok` and the fork ([`Store::attic_fork`]) otherwise.
    pub fn attic_can_restore(&self, id: &str) -> Result<(), PersistError> {
        self.core.attic_can_restore(id)
    }

    /// A new store in `new_dir` from the end of attic entry `id` (the rolled-back history),
    /// with a new lineage whose parent is the entry's lineage. This store is not changed. Marks
    /// are not carried: [`ForkReport::marks_not_carried`] lists the ones of the entry's history.
    pub fn attic_fork(
        &self,
        id: &str,
        new_dir: impl IntoStoreDir,
    ) -> Result<ForkReport, PersistError> {
        self.core.attic_fork(id, new_dir)
    }

    /// Deletes attic entry `id` for good (then [`Store::prune`] may remove the snapshot it
    /// needed).
    pub fn attic_remove(&self, id: &str) -> Result<(), PersistError> {
        self.core.attic_remove(id)
    }

    /// Closes the store: an optional checkpoint, the WAL synced, the store marked closed
    /// cleanly, the lock released. The graph refuses commits from then on.
    pub fn close(self) -> Result<(), PersistError> {
        self.core.shutdown()
    }

    /// [`Store::close`] through a shared reference, for a store other threads still hold (a
    /// server's request threads, a signal handler stopping the process): waits for a running
    /// commit, then closes. A second call (and the drop) does nothing.
    pub fn shutdown(&self) -> Result<(), PersistError> {
        self.core.shutdown()
    }

    /// Runs the automatic checkpoint when it is due (the WAL since the last snapshot reached
    /// [`StoreOptions::with_checkpoint_after_bytes`]) and no background thread runs it: on
    /// wasm32 (no threads) the host calls this after a run that committed. Returns the
    /// snapshot written, `None` when none was due (or a thread takes care of it).
    pub fn run_due_checkpoint(&self) -> Result<Option<SnapshotInfo>, PersistError> {
        self.core.run_due_checkpoint()
    }

    /// The WAL bytes written since the last snapshot (the automatic checkpoint's measure).
    pub fn wal_bytes_since_checkpoint(&self) -> u64 {
        self.core.wal_bytes_since_checkpoint()
    }

    /// Writes the system journal's batched records (those below `error`) to the store's files
    /// now, unless another operation of the store runs (book page "System Journal", "When
    /// records appear"). A store on a file system does this by itself within about a second
    /// (a thread of its own); a host without threads (wasm32) or with its own
    /// [`StoreDir`](crate::persist::StoreDir) calls it periodically. Returns `false` when an
    /// operation ran (nothing written; call again later) or the store is closed, `true`
    /// otherwise (also when there was nothing to write). Never closes a group of repeats
    /// (unlike [`SystemJournal::flush`](crate::system_journal::SystemJournal::flush)); a failed
    /// write is counted by [`SystemJournal::lost_records`](crate::system_journal::SystemJournal::lost_records),
    /// never an error of the store.
    pub fn flush_journal(&self) -> Result<bool, PersistError> {
        self.core.flush_journal()
    }
}

/// A LAYER store (format spec 7.5, book page "Layered Graphs"): one project layer over a frozen
/// base, durable and recoverable. Its snapshots hold only the layer's changes to the base (by
/// element id) and name the base ([`BaseRef`](crate::storage::BaseRef)); its WAL holds the
/// layer's commits, which an open replays onto the loaded layer as for any store. The store
/// records only the base's identity, not where the base lives: the base may be a Store opened
/// read-only, a `.gsnap` or an in-memory graph, as long as it is the same graph at the same
/// commit.
///
/// **Not covered by the compatibility policy**, like [`LayeredGraph`](crate::storage::LayeredGraph). Every method of
/// [`Store`] works on it, and every copy (backups, restores, export, fork, attic fork, convert,
/// upgrade) is a layer store over the same base, except: the repair ([`Store::repair_to`],
/// [`Store::repair_dir`]: a salvage rebuilds whole graphs) and the closed-store model commits
/// ([`Store::import_model_dir`] and its siblings: the store keeps no model) refuse with
/// [`StoreFailure::LayerStore`]; so do the plain forms that would load the layer over no base
/// ([`Store::open_read_only`], [`Store::open_backup`], [`Store::checkpoint_dir`],
/// [`Store::fork_dir`], [`Store::attic_fork_dir`]), whose layer forms below take the base. A
/// checkpoint encodes the loaded layer (a merge works on whole graphs); a damaged layer store
/// refuses the open with the damage (no maintenance mode): restore a backup of it. A rollback
/// or attic restore reloads the layer over its base and leaves the base's model registry as it
/// is. The embedding models are the base's ([`LayerBase`](crate::storage::LayerBase)): the
/// store keeps none.
impl Store<crate::graph::LayeredGraph> {
    /// Creates a layer store for an empty layer over `base` in `dir` (which must not exist or
    /// be empty) and opens it ([`Store::open_layer`]).
    ///
    /// # Errors
    ///
    /// As [`Store::create_layer_with`].
    pub fn create_layer(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        options: StoreOptions,
    ) -> Result<Self, PersistError> {
        let layer = crate::graph::LayeredGraph::over_base(base)?;
        Self::create_layer_with(dir, base, layer, options)
    }

    /// Creates a layer store whose first snapshot is `layer` (its changes to `base`, schema,
    /// catalog, lineage id, commit position and auto-id sequences) and opens it over `base`.
    /// `dir` must not exist or be empty.
    ///
    /// # Errors
    ///
    /// [`PersistError::LayerBaseMismatch`] when `layer` was built over another base than
    /// `base` (nothing written); [`PersistError::Graph`] when the base cannot carry a layer;
    /// the errors of [`Store::create`].
    pub fn create_layer_with(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        layer: crate::graph::LayeredGraph,
        options: StoreOptions,
    ) -> Result<Self, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        let maker = Self::write_new_layer(&dir, base, layer, &options)?;
        Self::from_core(StoreCore::open_at(dir, options, &maker)?)
    }

    /// Creates a layer store whose first snapshot is `layer` as [`Store::create_layer_with`]
    /// does, WITHOUT opening it (the closed-store form): the layer is written and freed, nothing
    /// is loaded back. Open it later with [`Store::open_layer`] over the same base. The same
    /// refusals as [`Store::create_layer_with`].
    pub fn create_layer_with_dir(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        layer: crate::graph::LayeredGraph,
        options: StoreOptions,
    ) -> Result<(), PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        Self::write_new_layer(&dir, base, layer, &options).map(|_| ())
    }

    /// Writes a new layer store whose first snapshot is `layer` (checked against `base` first)
    /// and frees the layer; answers the maker that opens it.
    fn write_new_layer(
        dir: &DirPath,
        base: &crate::graph::LayerBase,
        layer: crate::graph::LayeredGraph,
        options: &StoreOptions,
    ) -> Result<graph::LayerGraphs, PersistError> {
        let maker = graph::LayerGraphs(base.clone());
        maker.check()?;
        let given = base_identity(base)?;
        let built_on = layer.base_ref();
        if built_on != given {
            return Err(PersistError::LayerBaseMismatch {
                expected: Box::new(built_on),
                given: Box::new(given),
            });
        }
        let lineage = vec![LineageEntry {
            graph_id: layer.graph_id(),
            branched_at: 0,
            time: now(),
        }];
        StoreCore::create_lineage(
            dir,
            &layer,
            lineage,
            WriteOptions::new(),
            options,
            ("create", None),
        )?;
        Ok(maker)
    }

    /// Opens the layer store in `dir` read-write over `base`, as [`Store::open`] opens a plain
    /// store: recovery (the newest layer snapshot loaded over the base, the WAL after it
    /// replayed, a torn tail cut), the journal attached. The graph serves the base's embedding
    /// models.
    ///
    /// # Errors
    ///
    /// Checked from the store's manifests before the lock and before any file is changed:
    /// [`PersistError::LayerBaseMismatch`] when the store's layer was built over another base
    /// (both named; rebuild the layer over the new base, or open it over its own);
    /// [`PersistError::SnapshotKindMismatch`] when `dir` is a plain store. Damage refuses the
    /// open with the damage (no maintenance mode for layer stores yet). Otherwise the errors
    /// of [`Store::open`].
    pub fn open_layer(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        options: StoreOptions,
    ) -> Result<Self, PersistError> {
        base_identity(base)?;
        Self::from_core(StoreCore::open_at(
            DirPath::root(dir.into_store_dir()),
            options,
            &graph::LayerGraphs(base.clone()),
        )?)
    }

    /// The base this layer store's layer was built over (its newest snapshot's layer row; the
    /// base it was opened over).
    pub fn layer_base(&self) -> Result<crate::graph::BaseRef, PersistError> {
        Ok(self.graph.read_checked()?.base_ref())
    }

    /// Loads the layer store in `dir` read-only at `target` over `base`, as
    /// [`Store::open_read_only`] loads a plain store (no lock, no file changed; the nearest
    /// snapshot at or before the target plus the WAL up to it): a layer over `base` holding
    /// the layer's state at the target, serving the base's embedding models
    /// ([`Recovered::into_graph`]). [`Store::read_only_at`] is the same for an open layer
    /// store.
    ///
    /// # Errors
    ///
    /// [`PersistError::LayerBaseMismatch`] when the store's layer was built over another base,
    /// [`PersistError::SnapshotKindMismatch`] when `dir` is a plain store (both before
    /// anything is loaded); otherwise the errors of [`Store::open_read_only`].
    pub fn open_layer_read_only(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        target: RecoveryTarget,
    ) -> Result<Recovered<crate::graph::LayeredGraph>, PersistError> {
        let given = base_identity(base)?;
        let dir = DirPath::root(dir.into_store_dir());
        let empty = crate::graph::LayeredGraph::over_base(base)?;
        let mut recovered = StoreCore::load_plan_at(
            &dir,
            target,
            &ReadOptions::default(),
            files::StoreKind::Layer(given),
        )?
        .run_in(empty)?;
        recovered.models = base.models();
        Ok(recovered)
    }

    /// Opens the BACKUP of a layer store in `dir` READ-ONLY over `base`, as
    /// [`Store::open_backup`] opens a plain store's backup (its latest state; every commit
    /// refused with [`PersistError::IsBackup`]; no lock, nothing written).
    ///
    /// # Errors
    ///
    /// [`PersistError::LayerBaseMismatch`] when the backed-up layer was built over another
    /// base, [`PersistError::SnapshotKindMismatch`] when `dir` is a backup of a plain store;
    /// otherwise the errors of [`Store::open_backup`].
    pub fn open_layer_backup(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        options: StoreOptions,
    ) -> Result<Self, PersistError> {
        base_identity(base)?;
        Self::from_core(StoreCore::open_backup_at(
            DirPath::root(dir.into_store_dir()),
            options,
            &graph::LayerGraphs(base.clone()),
        )?)
    }

    /// [`Store::verify`] of the layer store in `dir` over `base`, without a lock: every file
    /// checked as [`Store::verify_dir`] checks it, and every snapshot loaded over `base`
    /// ([`Store::verify_dir`] of a layer store checks its snapshots without loading them).
    ///
    /// # Errors
    ///
    /// [`PersistError::LayerBaseMismatch`] when the store's layer was built over another base,
    /// [`PersistError::SnapshotKindMismatch`] when `dir` is a plain store; otherwise the
    /// errors of [`Store::verify_dir`]. Damage is listed in the report, not an error.
    pub fn verify_layer_dir(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
    ) -> Result<VerifyReport, PersistError> {
        base_identity(base)?;
        maintenance::verify_as(
            &DirPath::root(dir.into_store_dir()),
            None,
            maintenance::VerifyAs::Layer(base),
        )
    }

    /// Writes a snapshot of the CLOSED layer store in `dir` over `base`, as
    /// [`Store::checkpoint_dir`] does for a plain store (the writer lock taken, an interrupted
    /// operation completed, temporary files removed, no Checkpoint record, `GRAPH`
    /// unchanged). A layer store's checkpoint is never a merge: the layer is loaded over
    /// `base` and encoded, a layer snapshot the size of its changes (format spec 7.5).
    ///
    /// # Errors
    ///
    /// [`PersistError::LayerBaseMismatch`], [`PersistError::SnapshotKindMismatch`] as
    /// [`Store::open_layer`] (nothing written); otherwise the errors of
    /// [`Store::checkpoint_dir`].
    pub fn checkpoint_layer_dir(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        options: StoreOptions,
        name: Option<&str>,
    ) -> Result<CheckpointReport, PersistError> {
        let given = base_identity(base)?;
        graph::LayerGraphs(base.clone()).check()?;
        let dir = DirPath::root(dir.into_store_dir());
        let kind = files::StoreKind::Layer(given);
        let (_lock, graph_file) = closed_commit::closed_store_prelude_as(&dir, kind)?;
        let name = name.unwrap_or_default();
        check_snapshot_name(&[], name)?;
        let write = checkpoint_write_options(&options, graph_file.chunk_bytes, name);
        let recovered = StoreCore::load_plan_at(&dir, RecoveryTarget::Latest, &options.read, kind)?
            .run_in(crate::graph::LayeredGraph::over_base(base)?)?;
        encode_closed_checkpoint(&dir, &recovered.graph, &write, name)
    }

    /// [`Store::fork`] of the layer store in `dir` over `base`, read without a lock: the
    /// layer's state at `target` loaded over `base` becomes the first snapshot of a NEW layer
    /// store in `new_dir` over the same base (a new lineage whose parent is this store's at the
    /// target, the creation parameters carried, marks not carried). [`Store::fork_dir`] of a
    /// layer store is refused ([`StoreFailure::LayerStore`]): it would load over no base.
    ///
    /// # Errors
    ///
    /// [`PersistError::LayerBaseMismatch`] when the store's layer was built over another base,
    /// [`PersistError::SnapshotKindMismatch`] when `dir` is a plain store (both before anything
    /// is loaded or written); otherwise the errors of [`Store::fork_dir`].
    pub fn fork_layer_dir(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        target: RecoveryTarget,
        new_dir: impl IntoStoreDir,
    ) -> Result<ForkReport, PersistError> {
        StoreCore::fork_at(
            &DirPath::root(dir.into_store_dir()),
            target,
            &DirPath::root(new_dir.into_store_dir()),
            Some(base),
        )
    }

    /// [`Store::attic_fork`] of the layer store in `dir` over `base`, without a lock: the end of
    /// attic entry `id` loaded over `base` becomes a NEW layer store in `new_dir` over the same
    /// base. [`Store::attic_fork_dir`] of a layer store is refused
    /// ([`StoreFailure::LayerStore`]).
    ///
    /// # Errors
    ///
    /// As [`Store::fork_layer_dir`]; otherwise the errors of [`Store::attic_fork_dir`].
    pub fn attic_fork_layer_dir(
        dir: impl IntoStoreDir,
        base: &crate::graph::LayerBase,
        id: &str,
        new_dir: impl IntoStoreDir,
    ) -> Result<ForkReport, PersistError> {
        rollback::attic_fork(
            &DirPath::root(dir.into_store_dir()),
            id,
            &DirPath::root(new_dir.into_store_dir()),
            Some(base),
        )
    }

    /// Writes the layer's current state as a STANDALONE packed snapshot (`.gsnap`) of the
    /// whole graph it shows: the base's elements with the layer's changes applied, the
    /// layer's schema and catalog, its lineage id, position and auto-id sequences (format
    /// spec 8, file format version 4, the [`WriteOptions::with_materialize`] write of the
    /// layer). Unlike [`Store::export_packed`] (a layer snapshot, which loads only over its
    /// base) and every backup of a layer store, it needs no base: [`read_snapshot`](crate::persist::read_snapshot),
    /// [`Store::create_from_packed`] and older Graphersal releases read it. Its size follows
    /// the whole graph. `models` as [`Store::export_packed_with`]: with
    /// [`ModelCopy::Include`] the embedding models the catalog references are carried from
    /// the base, which serves them.
    ///
    /// # Errors
    ///
    /// [`PersistError::Graph`] when the graph cannot be read; the errors of
    /// [`write_graph_snapshot`](crate::persist::write_graph_snapshot).
    pub fn export_materialized(
        &self,
        writer: impl std::io::Write,
        models: ModelCopy,
    ) -> Result<SnapshotInfo, PersistError> {
        super::snapshot::write_graph_snapshot(
            &self.graph,
            writer,
            &WriteOptions::new()
                .with_chunk_bytes(self.core.shared.chunk_bytes)
                .with_codec(self.core.shared.options.codec)
                .with_materialize(true),
            models,
        )
    }
}

/// The encoded checkpoint of a closed store whose latest state `graph` was loaded
/// ([`Store::checkpoint_dir`] beyond the merge bound, [`Store::checkpoint_layer_dir`]).
fn encode_closed_checkpoint<S: PersistentStorage>(
    dir: &DirPath,
    graph: &S,
    write: &WriteOptions,
    name: &str,
) -> Result<CheckpointReport, PersistError> {
    if let Some(reason) = super::definitions::critical_unknown(graph.definitions()?) {
        return Err(PersistError::ReadOnly {
            path: dir.display(),
            reason,
        });
    }
    let seq = graph.last_commit_seq()?;
    let existing = list_snapshot_infos(dir)?;
    if let Some(same) = existing_snapshot(&existing, seq, name)? {
        return Ok(CheckpointReport::existing(same));
    }
    check_snapshot_name(&existing, name)?;
    let snapshot = NewSnapshotDir::begin(dir, seq)?;
    write_graph_snapshot(snapshot.tmp(), graph, write)?;
    let (_, mut info) = snapshot.finish()?;
    info.meta.clear();
    Ok(CheckpointReport::encoded(info))
}

/// What a fork (or an attic fork) writes its new store from: the source store's files and
/// `GRAPH` (`parent`, whose lineage and creation parameters the new store continues), the
/// options carrying those parameters, the new location and the system journal's name of the
/// creation.
pub(super) struct ForkSource<'a> {
    pub(super) dir: &'a DirPath,
    pub(super) parent: &'a GraphFile,
    pub(super) options: &'a StoreOptions,
    pub(super) new_dir: &'a DirPath,
    pub(super) created: &'static str,
}

impl ForkSource<'_> {
    /// Writes `graph` (the forked state, a whole graph or a layer over its base) as the first
    /// snapshot of a new store with a new lineage whose parent is the graph's at its position;
    /// `marks` lists the marks of the forked history up to that position (before anything is
    /// written: a fork that cannot report them writes nothing). The blobs the new snapshot
    /// references are carried; a layer store's copy (`layer`) skips the blobs the source does
    /// not hold, which are the base's (format spec 7.5), and lists no models.
    pub(super) fn write<S: PersistentStorage>(
        &self,
        mut graph: S,
        marks: impl FnOnce(&DirPath, u64) -> Result<Vec<Mark>, PersistError>,
        layer: bool,
    ) -> Result<ForkReport, PersistError> {
        let branched_at = crate::graph::GraphStorage::last_commit_seq(&graph)?;
        let marks_not_carried = marks(self.dir, branched_at)?;
        let parent_id = graph.graph_id();
        graph.set_graph_id(crate::value::uuid::new_v7())?;
        let lineage = self.lineage(graph.graph_id(), branched_at);
        let existed = self.new_dir.exists();
        StoreCore::create_lineage(
            self.new_dir,
            &graph,
            lineage,
            WriteOptions::new().with_parent(parent_id, branched_at),
            self.options,
            (self.created, Some((self.parent.store_id, branched_at))),
        )?;
        drop(graph);
        self.finish(existed, marks_not_carried, layer)
    }

    /// [`ForkSource::write`] of a whole-graph state built by the merge from the source's files
    /// ([`merge::ForkMerge`]): the same new store, its snapshot written without the graph.
    fn write_merged(
        &self,
        merged: &merge::ForkMerge,
        marks: impl FnOnce(&DirPath, u64) -> Result<Vec<Mark>, PersistError>,
    ) -> Result<ForkReport, PersistError> {
        let (parent_id, branched_at) = merged.position();
        let marks_not_carried = marks(self.dir, branched_at)?;
        let graph_id = crate::value::uuid::new_v7();
        let lineage = self.lineage(graph_id, branched_at);
        let existed = self.new_dir.exists();
        StoreCore::create_lineage_with(
            self.new_dir,
            (graph_id, branched_at),
            lineage,
            WriteOptions::new().with_parent(parent_id, branched_at),
            self.options,
            (self.created, Some((self.parent.store_id, branched_at))),
            |tmp, write| merged.write(self.dir, tmp, graph_id, write).map(|_| ()),
        )?;
        self.finish(existed, marks_not_carried, false)
    }

    /// The new store's lineage chain: `graph_id`, branched at `branched_at` now, then the
    /// parent's chain.
    fn lineage(&self, graph_id: u128, branched_at: u64) -> Vec<LineageEntry> {
        let mut lineage = vec![LineageEntry {
            graph_id,
            branched_at,
            time: now(),
        }];
        lineage.extend(self.parent.lineage.iter().copied());
        lineage
    }

    /// After the new store's snapshot and `GRAPH`: its models and blobs carried, the report.
    fn finish(
        &self,
        existed: bool,
        marks_not_carried: Vec<Mark>,
        layer: bool,
    ) -> Result<ForkReport, PersistError> {
        models::carry_into_new(self.dir, self.new_dir, existed)?;
        let (blobs, blobs_not_carried) =
            blobs::carry_state_as(self.dir, self.new_dir, false, layer)
                .inspect_err(|_| files::undo_new_dir(self.new_dir, existed))?;
        // A layer store keeps no model: the model definitions of its catalog are the base's.
        let models = if layer {
            Vec::new()
        } else {
            model_catalog::infos_in_files(self.new_dir)?
        };
        let (_, path) = list_snapshots(self.new_dir)?.pop().ok_or_else(|| {
            PersistError::store(
                "fork the store",
                StoreFailure::ChangedConcurrently,
                "the new store has no snapshot",
            )
        })?;
        Ok(ForkReport {
            snapshot: read_listing(&path)?,
            marks_not_carried,
            models,
            blobs,
            blobs_not_carried,
        })
    }
}

/// The identity of `base`, which a layer store records ([`LayerBase::base_ref`](crate::graph::LayerBase::base_ref)).
fn base_identity(base: &crate::graph::LayerBase) -> Result<crate::graph::BaseRef, PersistError> {
    base.base_ref().copied().ok_or_else(|| {
        PersistError::Graph(crate::error::GraphError::unsupported(
            "a layer store over a base without an identity",
        ))
    })
}

impl StoreCore {
    /// [`Store::open_backup`] with the graph `maker` builds.
    fn open_backup_at(
        dir: DirPath,
        options: StoreOptions,
        maker: &dyn GraphMaker,
    ) -> Result<StoreCore, PersistError> {
        let started = web_time::Instant::now();
        maker.check()?;
        // A backup of a layer store opens over its base only (format spec 7.5).
        files::refuse_other_version_as(&dir, maker.store_kind())?;
        let graph_file = read_graph_file(&dir)?.file;
        guard_version(&dir, graph_file.version)?;
        let Some(marker) = graph_file.backup else {
            return Err(PersistError::NotAStore {
                path: dir.display(),
                reason: "it is a store, not a backup (it has no backup marker): open it with \
                         Store::open"
                    .into(),
            });
        };
        let plan = Self::load_plan_at(
            &dir,
            RecoveryTarget::Latest,
            &options.read,
            maker.store_kind(),
        )?;
        let graph = maker.empty()?;
        let recovered = {
            let mut live = graph.write();
            let recovered = live.reload(&plan)?;
            live.register_guard_hook(Box::new(BackupHook {
                path: dir.display(),
                commit_seq: marker.commit_seq,
            }))?;
            recovered
        };
        graph.clock().raise(recovered.clock_floor);
        let report = OpenReport {
            clean_close: true,
            snapshot_commit_seq: recovered.snapshot_commit_seq,
            commit_seq: recovered.commit_seq,
            commits_replayed: recovered.commits_replayed,
            ..OpenReport::default()
        };
        let wal = Arc::new(WalShared::default());
        wal.closed.store(true, Ordering::Release);
        // A layer store keeps no model: its graph serves the base's (see `open_at`).
        let models = if maker.layer().is_some() {
            model_catalog::ModelsAtOpen::none()
        } else {
            let (definitions, schema) = model_catalog::live_catalog(&*graph)?;
            model_catalog::check_at_open(
                &dir,
                definitions,
                schema.as_ref(),
                &model_catalog::OpenCheck {
                    unchecked: false,
                    journal_writable: false,
                    instance_name: None,
                },
            )?
        };
        let workload_stats = workload::open_stats(&dir, options.workload_level, false);
        let system_journal = open_system_journal(&dir, &options, &graph, false);
        models.finish(&*graph, &system_journal, false)?;
        let shared = Arc::new(Shared {
            chunk_bytes: graph_file.chunk_bytes,
            dir,
            graph,
            journal: JournalCell::default(),
            options,
            graph_file: Arc::new(Mutex::new(graph_file)),
            wal,
            durable: DurableEnd::default(),
            maintenance: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            last_auto_error: Mutex::new(None),
            read_only: Mutex::new(None),
            stopped: Mutex::new(None),
            found: Mutex::new(Vec::new()),
            workload: workload_stats,
            blob_gate: Arc::default(),
            attic_blobs: Default::default(),
            operations: parking_lot::RwLock::new(()),
            system_journal,
            layer: maker.layer().cloned(),
        });
        register_memory(&shared);
        shared.journal_opened(&report, started, true);
        Ok(StoreCore {
            shared,
            report,
            maintenance: None,
            backup: Some(marker),
            lock: Mutex::new(None),
            thread: Mutex::new(None),
            flusher: Mutex::new(None),
            closed: AtomicBool::new(false),
        })
    }

    /// The files of [`Store::create_from_packed`] (the store is not opened), with the migration
    /// of the 0.4.0 model rows.
    fn create_from_packed_at(
        dir: &DirPath,
        packed: impl std::io::Read,
        options: &StoreOptions,
    ) -> Result<migrate_models::Migrated, PersistError> {
        let existed = dir.exists();
        prepare_new_dir(dir)?;
        let result = (|| {
            let (_, fixed) = snapshot_dir::import_packed(dir, packed)?;
            // A layer snapshot (format spec 7.5) does not become a plain store, and a layer
            // store from a `.gsnap` is not supported yet: refused before GRAPH is written, the
            // new directory removed.
            if layer_base_in(dir)?.is_some() {
                return Err(PersistError::store(
                    "create a store from the packed snapshot",
                    StoreFailure::LayerStore,
                    "the packed snapshot is a layer snapshot (it holds only a layer's changes \
                     to its base): read it over its base with persist::read_layer_snapshot; a \
                     layer store from a .gsnap is not supported yet",
                ));
            }
            system_journal::record_created(dir, "packed", None, options.instance_name.as_deref());
            write_graph_file(
                dir,
                &GraphFile {
                    version: STORE_VERSION,
                    clean: true,
                    graph_id: fixed.graph_id,
                    created_at: now(),
                    chunk_bytes: fixed.chunk_bytes.max(1),
                    flags: 0,
                    wal_cut: None,
                    wal_head: None,
                    closed_at: None,
                    backup: None,
                    damage_policy: options.damage_policy,
                    // A new store: a new identity (a fork, attic fork and repair come here
                    // too).
                    store_id: crate::value::uuid::new_v7(),
                    lineage: vec![LineageEntry {
                        graph_id: fixed.graph_id,
                        branched_at: 0,
                        time: now(),
                    }],
                },
            )?;
            // The model rows of a Graphersal 0.4.0 `.gsnap` (format spec 4.5, 8) became
            // `models/`: they are migrated into blobs and definitions by the new store's first
            // commit (format spec 15.1).
            migrate_models::migrate_new_store(dir)
        })();
        if result.is_err() {
            undo_create(dir, existed);
        }
        result
    }

    fn create_lineage<S: PersistentStorage + ?Sized>(
        dir: &DirPath,
        graph: &S,
        lineage: Vec<LineageEntry>,
        write: WriteOptions,
        options: &StoreOptions,
        created: (&str, Option<(u128, u64)>),
    ) -> Result<(), PersistError> {
        Self::create_lineage_with(
            dir,
            (graph.graph_id(), graph.last_commit_seq()?),
            lineage,
            write,
            options,
            created,
            |tmp, write| write_graph_snapshot(tmp, graph, write).map(|_| ()),
        )
    }

    /// [`StoreCore::create_lineage`] whose first snapshot (lineage `graph_id`, at commit
    /// `commit_seq`) `snapshot` writes into the temporary snapshot directory it is given, with
    /// the write options of the new store.
    fn create_lineage_with(
        dir: &DirPath,
        (graph_id, commit_seq): (u128, u64),
        lineage: Vec<LineageEntry>,
        write: WriteOptions,
        options: &StoreOptions,
        created: (&str, Option<(u128, u64)>),
        snapshot: impl FnOnce(&DirPath, &WriteOptions) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        let existed = dir.exists();
        prepare_new_dir(dir)?;
        let result = (|| {
            let write = write
                .with_codec(options.codec)
                .with_chunk_bytes(options.chunk_bytes)
                .with_segment_bytes(options.snapshot_segment_bytes);
            let new_snapshot = NewSnapshotDir::begin(dir, commit_seq)?;
            snapshot(new_snapshot.tmp(), &write)?;
            new_snapshot.finish()?;
            // The journal's first record before GRAPH (best effort): a store whose GRAPH is
            // written is complete.
            system_journal::record_created(
                dir,
                created.0,
                created.1,
                options.instance_name.as_deref(),
            );
            write_graph_file(
                dir,
                &GraphFile {
                    version: STORE_VERSION,
                    clean: true,
                    graph_id,
                    created_at: now(),
                    chunk_bytes: options.chunk_bytes,
                    flags: 0,
                    wal_cut: None,
                    wal_head: None,
                    closed_at: None,
                    backup: None,
                    damage_policy: options.damage_policy,
                    // A new store: a new identity (a fork, attic fork and repair come here
                    // too).
                    store_id: crate::value::uuid::new_v7(),
                    lineage,
                },
            )
        })();
        if result.is_err() {
            undo_create(dir, existed);
        }
        result
    }

    /// [`Store::open`] with the graph `maker` builds.
    fn open_at(
        dir: DirPath,
        options: StoreOptions,
        maker: &dyn GraphMaker,
    ) -> Result<StoreCore, PersistError> {
        let started = web_time::Instant::now();
        maker.check()?;
        // A newer (or older) format is refused before the lock and before any file is read
        // as this version's (format spec 15): never damage, never maintenance mode. So is a
        // layer store opened as a plain one, a plain store opened as a layer, and a layer
        // store over another base (format spec 7.5): checked from the manifests.
        files::refuse_other_version_as(&dir, maker.store_kind())?;
        let layer = maker.layer().cloned();
        if !dir.join(files::GRAPH_FILE).exists() && !dir.join(files::GRAPH_COPY).exists() {
            return Err(PersistError::NotAStore {
                path: dir.display(),
                reason: "it has no GRAPH file".into(),
            });
        }
        let lock = DirLock::exclusive(&dir)?;
        // The backend's own records (a single-file container) come before every store file.
        let backend = crate::persist::dir::backend_check(&**dir.store_dir());
        if !backend.damage.is_empty() {
            let trigger = PersistError::corrupt(
                dir.display(),
                0,
                format!("the container is damaged: {}", backend.damage.join("; ")),
            );
            let report = OpenReport {
                warnings: backend.warnings,
                ..OpenReport::default()
            };
            return Self::open_in_maintenance(dir, lock, options, report, trigger, maker);
        }
        let read = match read_graph_file(&dir) {
            Ok(read) => read,
            // A store of an older format is not damage.
            Err(err @ PersistError::OlderFormat { .. }) => return Err(err),
            // Both copies exist but neither is valid: damage (format spec 13).
            Err(err) => {
                return Self::open_in_maintenance(
                    dir,
                    lock,
                    options,
                    OpenReport::default(),
                    err,
                    maker,
                );
            }
        };
        let mut graph_file = read.file;
        guard_version(&dir, graph_file.version)?;
        if let Some(marker) = graph_file.backup {
            return Err(PersistError::IsBackup {
                path: dir.display(),
                commit_seq: marker.commit_seq,
            });
        }
        let mut report = OpenReport {
            clean_close: graph_file.clean,
            graph_file_repaired: read.repaired,
            warnings: backend.warnings,
            ..OpenReport::default()
        };

        if let Some(intent) = Intent::read(&dir)? {
            complete_intent(&dir, &intent)?;
            report.intent_completed = Some(intent.op);
            // An interrupted rollback or restore rewrote the lineage.
            graph_file = read_graph_file(&dir)?.file;
        }
        report.tmp_removed = remove_tmp(&dir)?;
        if let Some(cut) = graph_file.wal_cut.take() {
            report.refused_cut = apply_wal_cut(&dir, cut)?;
            // The segments after the cut held only refused bytes and are gone.
            if graph_file.wal_head.is_some_and(|head| head > cut.0) {
                graph_file.wal_head = Some(cut.0);
            }
        }

        let graph = maker.empty()?;
        let loaded = match load_latest(
            &dir,
            &options,
            &graph_file,
            &mut report,
            &mut *graph.write(),
        ) {
            Ok(loaded) => loaded,
            Err(err) if is_damage(&err) => {
                return Self::open_in_maintenance(dir, lock, options, report, err, maker);
            }
            Err(err) => return Err(err),
        };
        report.warnings.extend(manifest_copy_warnings(&dir));
        // The instance clock starts at the latest time the files hold (the floor is not stored:
        // format spec 2, "Conventions").
        graph.clock().raise(loaded.clock_floor);
        // The models the schema needs are loaded now: a store whose needed model is missing,
        // damaged or does not fit does not open (format spec 4.5).
        let models = if layer.is_some() {
            // A layer store keeps no model: the model definitions of the layer's catalog are
            // the base's, served by the base's registry, which the layer graph shares
            // (`GraphMaker::empty` of `LayerGraphs`).
            model_catalog::ModelsAtOpen::none()
        } else {
            let (definitions, schema) = model_catalog::live_catalog(&*graph)?;
            model_catalog::check_at_open(
                &dir,
                definitions,
                schema.as_ref(),
                &model_catalog::OpenCheck {
                    unchecked: false,
                    journal_writable: loaded.read_only.is_none(),
                    instance_name: options.instance_name.as_deref(),
                },
            )?
        };
        if let Some(reason) = loaded
            .read_only
            .clone()
            .or_else(|| models.read_only.clone())
        {
            return Self::open_read_only_mode(
                dir, lock, options, graph_file, report, graph, reason, started, models, layer,
            );
        }
        let marks = sync_marks(&dir, &loaded, &options, &mut report)?;
        sync_ledger(
            &dir,
            &loaded,
            (graph_file.graph_id, report.commit_seq),
            report.clean_close,
            &mut report,
        )?;
        let segments = loaded.segments;
        let replay = loaded.replay;

        let chunk_bytes = graph_file.chunk_bytes;
        let graph_file = Arc::new(Mutex::new(graph_file));
        let wal = Arc::new(WalShared::default());
        wal.checkpoint_after
            .store(options.checkpoint_after_bytes, Ordering::Release);
        let journal = JournalCell::default();
        let durable = {
            let mut live = graph.write();
            // Refuses commits once damage found while the store is open froze it (the damage
            // policy `maintenance`, format spec 13.3); a user hook, so a reload keeps it.
            live.register_guard_hook(Box::new(DamageGuard {
                wal: wal.clone(),
                path: dir.display(),
            }))?;
            let durable = attach_journal(
                &dir,
                &mut *live,
                &journal,
                &options,
                &wal,
                &graph_file,
                &segments,
                &replay,
                &marks,
                DurableEnd::default(),
            )?;
            live.attach_journal(journal.slot())?;
            durable
        };
        {
            let mut file = graph_file.lock().map_err(|_| {
                PersistError::store(
                    "open the store",
                    StoreFailure::LockPoisoned,
                    "a store lock is poisoned",
                )
            })?;
            file.clean = false;
            write_graph_file(&dir, &file)?;
        }
        let workload_stats = workload::open_stats(&dir, options.workload_level, true);
        let system_journal = open_system_journal(&dir, &options, &graph, true);
        models.finish(&*graph, &system_journal, true)?;
        let shared = Arc::new(Shared {
            chunk_bytes,
            dir,
            graph,
            journal,
            options,
            graph_file,
            wal,
            durable,
            maintenance: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            last_auto_error: Mutex::new(None),
            read_only: Mutex::new(None),
            stopped: Mutex::new(None),
            found: Mutex::new(Vec::new()),
            workload: workload_stats,
            blob_gate: Arc::default(),
            attic_blobs: Default::default(),
            operations: parking_lot::RwLock::new(()),
            system_journal,
            layer,
        });
        register_memory(&shared);
        let thread = if shared.options.checkpoint_after_bytes > 0 {
            spawn_checkpoint_thread(&shared)
        } else {
            None
        };
        // A WAL already past the threshold at the open: the checkpoint is due now (otherwise
        // only the next commit would wake the thread).
        if thread.is_some()
            && shared.wal.since_checkpoint.load(Ordering::Acquire)
                >= shared.options.checkpoint_after_bytes
        {
            shared.wal.wake();
        }
        shared.journal_opened(&report, started, false);
        let flusher = spawn_journal_flusher(&shared);
        Ok(StoreCore {
            shared,
            report,
            maintenance: None,
            backup: None,
            lock: Mutex::new(Some(lock)),
            thread: Mutex::new(thread),
            flusher: Mutex::new(flusher),
            closed: AtomicBool::new(false),
        })
    }

    #[allow(clippy::too_many_arguments)] // the open's state, handed over piecewise
    fn open_read_only_mode(
        dir: DirPath,
        lock: DirLock,
        options: StoreOptions,
        graph_file: GraphFile,
        mut report: OpenReport,
        graph: Arc<dyn StoreGraph>,
        reason: String,
        started: web_time::Instant,
        models: model_catalog::ModelsAtOpen,
        layer: Option<crate::graph::LayerBase>,
    ) -> Result<StoreCore, PersistError> {
        graph.write().register_guard_hook(Box::new(ReadOnlyHook {
            path: dir.display(),
            reason: reason.clone(),
        }))?;
        tracing::warn!("the store {} opens read-only: {reason}", dir.display());
        report.read_only = Some(reason.clone());
        let wal = Arc::new(WalShared::default());
        wal.closed.store(true, Ordering::Release);
        let workload_stats = workload::open_stats(&dir, options.workload_level, false);
        let system_journal = open_system_journal(&dir, &options, &graph, false);
        models.finish(&*graph, &system_journal, false)?;
        system_journal.emit(
            &catalogue::STORE_READ_ONLY,
            Event::new(format!("the store opens read-only: {reason}"))
                .field("reason", reason.as_str()),
        );
        let shared = Arc::new(Shared {
            chunk_bytes: graph_file.chunk_bytes,
            dir,
            graph,
            journal: JournalCell::default(),
            options,
            graph_file: Arc::new(Mutex::new(graph_file)),
            wal,
            durable: DurableEnd::default(),
            maintenance: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            last_auto_error: Mutex::new(None),
            read_only: Mutex::new(Some(reason)),
            stopped: Mutex::new(None),
            found: Mutex::new(Vec::new()),
            workload: workload_stats,
            blob_gate: Arc::default(),
            attic_blobs: Default::default(),
            operations: parking_lot::RwLock::new(()),
            system_journal,
            layer,
        });
        register_memory(&shared);
        shared.journal_opened(&report, started, true);
        Ok(StoreCore {
            shared,
            report,
            maintenance: None,
            backup: None,
            lock: Mutex::new(Some(lock)),
            thread: Mutex::new(None),
            flusher: Mutex::new(None),
            closed: AtomicBool::new(false),
        })
    }

    pub fn read_only_reason(&self) -> Result<Option<String>, PersistError> {
        Ok(poisoned_or(&self.shared.read_only, "read why the store is read-only")?.clone())
    }

    pub fn stopped_reason(&self) -> Result<Option<String>, PersistError> {
        Ok(poisoned_or(&self.shared.stopped, "read why the store stopped")?.clone())
    }

    /// Whether the store may write nothing to its files: read-only (format spec 16) or stopped;
    /// a poisoned lock of either reason writes nothing as well.
    fn writes_nothing(&self) -> bool {
        !matches!(self.read_only_reason(), Ok(None)) || !matches!(self.stopped_reason(), Ok(None))
    }

    fn open_in_maintenance(
        dir: DirPath,
        lock: DirLock,
        options: StoreOptions,
        mut report: OpenReport,
        trigger: PersistError,
        maker: &dyn GraphMaker,
    ) -> Result<StoreCore, PersistError> {
        // Maintenance mode is not supported for layer stores yet (a salvage works on whole
        // graphs): the damage refuses the open, nothing is written.
        if maker.layer().is_some() {
            drop(lock);
            return Err(trigger);
        }
        let salvage = damage::salvage(&dir, &options.read)?;
        let mut damage = salvage.report;
        damage
            .notes
            .insert(0, format!("the open found damage: {trigger}"));
        if damage.damage.is_empty() {
            damage
                .damage
                .push(damage::Damage::load(trigger.to_string()));
        }
        let graph = maker.salvaged(salvage.graph)?;
        let refusal = PersistError::Maintenance {
            path: dir.display(),
            damage: damage.damage.len(),
        };
        graph
            .write()
            .register_guard_hook(Box::new(MaintenanceHook {
                message: refusal.to_string(),
                damage: damage.damage.len(),
                path: dir.display(),
            }))?;
        tracing::warn!("{refusal}");
        report.maintenance = true;
        report.commit_seq = damage.commit_seq;
        report.snapshot_commit_seq = damage.base_snapshot.unwrap_or(0);
        let wal = Arc::new(WalShared::default());
        wal.closed.store(true, Ordering::Release);
        let workload_stats = workload::open_stats(&dir, options.workload_level, false);
        let system_journal = open_system_journal(&dir, &options, &graph, false);
        system_journal.emit(
            &catalogue::MAINTENANCE_MODE,
            Event::new(format!(
                "the store opened in maintenance mode (read-only): {trigger}"
            ))
            .field("trigger", trigger.to_string()),
        );
        let shared = Arc::new(Shared {
            chunk_bytes: salvage.graph_file.chunk_bytes,
            dir,
            graph,
            journal: JournalCell::default(),
            options,
            graph_file: Arc::new(Mutex::new(salvage.graph_file)),
            wal,
            durable: DurableEnd::default(),
            maintenance: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            last_auto_error: Mutex::new(None),
            read_only: Mutex::new(None),
            stopped: Mutex::new(None),
            found: Mutex::new(Vec::new()),
            workload: workload_stats,
            blob_gate: Arc::default(),
            attic_blobs: Default::default(),
            operations: parking_lot::RwLock::new(()),
            system_journal,
            layer: None,
        });
        register_memory(&shared);
        shared.journal_opened(&report, web_time::Instant::now(), true);
        Ok(StoreCore {
            shared,
            report,
            maintenance: Some(damage),
            backup: None,
            lock: Mutex::new(Some(lock)),
            thread: Mutex::new(None),
            flusher: Mutex::new(None),
            closed: AtomicBool::new(false),
        })
    }

    pub fn maintenance(&self) -> Option<&DamageReport> {
        self.maintenance.as_ref()
    }

    pub fn repair_to(
        &self,
        new_dir: impl IntoStoreDir,
        options: &RepairOptions,
    ) -> Result<RepairReport, PersistError> {
        let report = Self::repair_at(
            &self.shared.dir,
            &DirPath::root(new_dir.into_store_dir()),
            options,
        )?;
        self.shared.system_journal.emit(
            &catalogue::REPAIRED,
            Event::new(format!(
                "the salvaged state was written as a new store in {}",
                report.location
            ))
            .commit(report.commit_seq)
            .field("target", report.location.as_str())
            .count("commit_seq", report.commit_seq)
            .field("diverged", !report.diverged.is_empty()),
        );
        Ok(report)
    }

    fn repair_at(
        dir: &DirPath,
        new_dir: &DirPath,
        options: &RepairOptions,
    ) -> Result<RepairReport, PersistError> {
        // Never a lossy repair of files a newer Graphersal wrote (format spec 15). A layer
        // store is not repaired (format spec 7.5): refused, saying why.
        if let Err(err) = files::refuse_newer_version(dir) {
            return Err(match (&err, layer_base_in(dir)) {
                (
                    PersistError::Store {
                        cause: StoreFailure::LayerStore,
                        ..
                    },
                    Ok(Some(base)),
                ) => files::layer_store_not_repaired(dir, &base),
                _ => err,
            });
        }
        // A store of a released older format is read as upgraded (format spec 15.1): the
        // repaired store is of the current format.
        let models_from = dir.clone();
        let older = upgrade::older_view(dir);
        let dir = older.as_ref().unwrap_or(dir);
        if dir.join(files::GRAPH_FILE).exists() || dir.join(files::GRAPH_COPY).exists() {
            match read_graph_file(dir) {
                Ok(file) => guard_version(dir, file.file.version)?,
                Err(err @ PersistError::OlderFormat { .. }) => return Err(err),
                Err(_) => {}
            }
        } else if !dir.join(SNAPSHOTS_DIR).is_dir() {
            return Err(PersistError::NotAStore {
                path: dir.display(),
                reason: "it has no GRAPH file and no snapshots".into(),
            });
        }
        let mut salvage = damage::salvage(dir, &ReadOptions::new().with_max_value_depth(4096))?;
        let (blobs_dropped, definitions_dropped) = if options.drop_damaged_blobs() {
            drop_damaged_blobs(&models_from, &mut salvage.graph)?
        } else {
            (Vec::new(), Vec::new())
        };
        let options = StoreOptions::new()
            .with_chunk_bytes(salvage.graph_file.chunk_bytes)
            .with_damage_policy(salvage.graph_file.damage_policy);
        let commit_seq = salvage.graph.last_commit_seq();
        let parent_id = salvage.graph.graph_id();
        let graph = salvage.graph.with_graph_id(crate::value::uuid::new_v7());
        let graph_id = graph.graph_id();
        let mut lineage = vec![LineageEntry {
            graph_id,
            branched_at: commit_seq,
            time: now(),
        }];
        lineage.extend(salvage.graph_file.lineage.iter().copied());
        Self::create_lineage(
            new_dir,
            &graph,
            lineage,
            WriteOptions::new()
                .with_parent(parent_id, commit_seq)
                .with_name("repaired"),
            &options,
            // A new store: it does not carry the journal, its first record names the source.
            ("repair", Some((salvage.graph_file.store_id, commit_seq))),
        )?;
        // The marks of a damaged store are a report only: a failure to list them is reported,
        // it does not fail the repair.
        let (marks_not_carried, marks_unreadable) = match marks_up_to(dir, commit_seq) {
            Ok(marks) => (marks, None),
            Err(err) => (Vec::new(), Some(err.to_string())),
        };
        // The intact models are carried; a damaged one is reported (format spec 4.5).
        let (_, mut models_not_carried) = models::copy_all_lenient(&models_from, new_dir);
        // A repaired Graphersal 0.4.0 store's models become blobs and definitions in the new
        // store (format spec 15.1); a model that does not convert is reported, it does not
        // fail the repair.
        if let Err(err) = migrate_models::migrate_new_store(new_dir) {
            models_not_carried.push(format!("the models/ directory was not migrated: {err}"));
            let _ = migrate_models::remove_models_dir(new_dir);
            let _ = files::Intent::clear(new_dir);
        }
        // The blobs the repaired state references, each checked by its hash too (the source
        // is damaged); a missing or damaged one is reported, never fails the repair.
        let (blobs_carried, blobs_not_carried) = blobs::carry_state(&models_from, new_dir, true)?;
        let models = model_catalog::infos_in_files(new_dir)?;
        for model in &models {
            if matches!(
                model.state,
                ModelState::Missing | ModelState::Damaged { .. }
            ) {
                models_not_carried.push(format!(
                    "{} ({}): its blob is missing or damaged in the damaged store",
                    model.repo, model.identity
                ));
            }
        }
        let mut verified = maintenance::verify(new_dir, None)?;
        verified
            .problems
            .retain(|p| !(p.path.starts_with("blobs/") && blobs_not_carried.contains(&p.path)));
        if !verified.is_ok() {
            return Err(PersistError::store(
                "repair the store",
                StoreFailure::CopyDoesNotVerify,
                format!(
                    "the repaired store in {} does not verify: {:?}",
                    new_dir.display(),
                    verified.problems
                ),
            ));
        }
        if !blobs_dropped.is_empty() {
            journal_dropped(new_dir, &blobs_dropped);
        }
        let (blobs_dropped, definitions_dropped): (Vec<String>, Vec<String>) = (
            blobs_dropped
                .iter()
                .map(|(blob, _)| blobs::blob_name(blob))
                .collect(),
            definitions_dropped,
        );
        Ok(RepairReport {
            blobs_dropped,
            definitions_dropped,
            location: new_dir.display(),
            graph_id,
            commit_seq,
            damage: salvage.report,
            repaired: salvage.repaired,
            lost_commits: salvage.lost_commits,
            lost_ranges: salvage.lost_ranges,
            lost_elements: salvage.lost_elements,
            diverged: salvage.diverged,
            marks_not_carried,
            models,
            models_not_carried,
            blobs: blobs_carried,
            blobs_not_carried,
            marks_unreadable,
        })
    }

    pub fn read_only_at<S: PersistentStorage>(
        &self,
        target: RecoveryTarget,
        mut empty: S,
    ) -> Result<Recovered<S>, PersistError> {
        // A layer store (format spec 7.5): the view is a layer over the store's base (the
        // `S::default()` the caller made is a layer over an empty base), serving the base's
        // models.
        if let Some(base) = &self.shared.layer {
            let any: &mut dyn std::any::Any = &mut empty;
            let Some(layer) = any.downcast_mut::<crate::graph::LayeredGraph>() else {
                return Err(files::layer_store_refused(
                    &self.shared.dir,
                    &base_identity(base)?,
                    "load a view of the store into another storage type",
                ));
            };
            *layer = crate::graph::LayeredGraph::over_base(base)?;
        }
        let mut recovered = Self::load_plan_at(
            &self.shared.dir,
            target,
            &self.shared.options.read,
            self.store_kind(),
        )?
        .run_in(empty)?;
        recovered.models = match &self.shared.layer {
            Some(base) => base.models(),
            None => model_catalog::models_of_view(&self.shared.dir, &recovered.graph)?,
        };
        // A view of the past keeps the instance floor (every time the files and this instance
        // wrote), not the target's commit time.
        if let Some(clock) = recovered.graph.commit_clock()? {
            clock.raise(self.shared.graph.clock().floor());
        }
        Ok(recovered)
    }

    fn load_at(
        dir: &DirPath,
        target: RecoveryTarget,
        read: &ReadOptions,
    ) -> Result<Recovered, PersistError> {
        Self::load_plan_at(dir, target, read, files::StoreKind::Plain)?.run()
    }

    /// What [`StoreCore::load_at`] loads: the nearest snapshot at or before `target` and the
    /// WAL after it (up to a recorded cut).
    fn load_plan_at(
        dir: &DirPath,
        target: RecoveryTarget,
        read: &ReadOptions,
        kind: files::StoreKind,
    ) -> Result<LoadPlan, PersistError> {
        files::refuse_other_version_as(dir, kind)?;
        let graph_file = read_graph_file(dir)?.file;
        guard_version(dir, graph_file.version)?;
        let not_reached = |reason: String| PersistError::TargetNotReached {
            target: target.to_string(),
            reason,
        };
        // A mark is resolved through the marks file (or a WAL scan) to its commit.
        let mut segments = list_wal(dir)?;
        drop_refused_segments(&mut segments, graph_file.wal_cut);
        let resolved = match &target {
            RecoveryTarget::Mark(name) => {
                let marks = match read_marks(dir)? {
                    Some(marks) => marks,
                    None => scan_marks(&segments, read.max_value_depth()),
                };
                let mark = marks
                    .iter()
                    .find(|m| m.name() == name)
                    .ok_or_else(|| not_reached("no such mark in the store".into()))?;
                if let Some((oldest, _)) = list_snapshots(dir)?.first()
                    && mark.commit_seq() < *oldest
                {
                    return Err(not_reached(format!(
                        "the mark is at commit {}, before the oldest snapshot (commit {oldest}): \
                         a prune removed the history it needs",
                        mark.commit_seq()
                    )));
                }
                RecoveryTarget::CommitSeq(mark.commit_seq())
            }
            other => other.clone(),
        };
        let mut chosen = None;
        for (seq, path) in list_snapshots(dir)? {
            let listing = read_listing(&path)?;
            let fits = match &resolved {
                RecoveryTarget::CommitSeq(target) => seq <= *target,
                RecoveryTarget::Time(time) => listing.last_commit_at <= *time,
                _ => true,
            };
            if fits {
                chosen = Some((seq, path));
            }
        }
        let Some((seq, path)) = chosen else {
            return Err(not_reached(
                "no snapshot at or before it (pruned, or before the store's start)".into(),
            ));
        };
        Ok(LoadPlan {
            snapshot: path,
            journals: wal_after(&segments, seq)
                .iter()
                .map(|(first, path)| (path.clone(), cut_limit(graph_file.wal_cut, *first)))
                .collect(),
            target: resolved,
            read: read.clone(),
            chain: graph_file.chain(),
        })
    }

    pub fn open_report(&self) -> &OpenReport {
        &self.report
    }

    pub fn dir(&self) -> &Arc<dyn StoreDir> {
        self.shared.dir.store_dir()
    }

    pub fn location(&self) -> String {
        self.shared.dir.display()
    }

    pub fn durable_end(&self) -> DurablePosition {
        self.shared.durable.position()
    }

    pub fn last_auto_checkpoint_error(&self) -> Result<Option<Arc<PersistError>>, PersistError> {
        Ok(poisoned_or(
            &self.shared.last_auto_error,
            "read the last automatic checkpoint error",
        )?
        .clone())
    }

    pub fn checkpoint(&self, name: Option<&str>) -> Result<SnapshotInfo, PersistError> {
        self.writable("write a checkpoint")?;
        if self.closed.load(Ordering::Acquire) {
            return Err(PersistError::store(
                "write a checkpoint",
                StoreFailure::Closed,
                "the store is closed",
            ));
        }
        self.shared
            .checkpoint(name, true)
            .map(|report| report.snapshot)
            .inspect_err(|err| self.shared.report_checkpoint_damage(err))
    }

    pub fn mark(&self, name: &str) -> Result<Mark, PersistError> {
        self.writable("set a mark")?;
        // A listing hides a mark before the oldest snapshot: its name is still taken, say why.
        if let Some(old) = all_marks(&self.shared.dir)?
            .iter()
            .find(|mark| mark.name() == name)
            && !list_marks(&self.shared.dir)?
                .iter()
                .any(|mark| mark.name() == name)
        {
            return Err(PersistError::store(
                "set a mark",
                StoreFailure::NameTaken,
                format!(
                    "the name {name:?} belongs to the mark at commit {}, whose history a prune \
                     removed; mark names stay unique along the store's whole history",
                    old.commit_seq()
                ),
            ));
        }
        Ok(self.shared.graph.write().mark(name)?)
    }

    pub fn snapshots(&self) -> Result<Vec<SnapshotInfo>, PersistError> {
        list_snapshot_infos(&self.shared.dir)
    }

    pub fn marks(&self) -> Result<Vec<Mark>, PersistError> {
        list_marks(&self.shared.dir)
    }

    pub fn info(&self, blobs: BlobCount) -> Result<StoreInfo, PersistError> {
        let (commit_seq, last_commit_at) = {
            let graph = self.shared.graph.read();
            (graph.last_commit_seq()?, graph.last_committed_at())
        };
        let file = self
            .shared
            .graph_file
            .lock()
            .map_err(|_| {
                PersistError::store(
                    "read the store info",
                    StoreFailure::LockPoisoned,
                    "a store lock is poisoned",
                )
            })?
            .clone();
        let mut info = info_of(
            &self.shared.dir,
            &file,
            blobs,
            Some(&self.shared.attic_blobs),
        )?;
        info.commit_seq = commit_seq;
        info.last_commit_at = last_commit_at;
        info.durable = self.durable_position();
        info.clean = self.backup.is_some();
        info.definitions_by_kind =
            count_by_kind(self.shared.graph.read().definition_kinds()?.into_iter());
        info.definitions = info.definitions_by_kind.values().sum();
        info.schema_models = self.shared.graph.read().schema_models()?;
        // A layer store keeps no model: the model definitions of its catalog are the base's.
        if self.shared.layer.is_none() {
            info.models = model_catalog::infos_live(&self.shared.dir, &*self.shared.graph)?;
        }
        info.default_model = info
            .models
            .iter()
            .find(|m| m.default)
            .map(|m| m.repo.clone());
        info.damage_found = self.damage_found()?;
        info.frozen_by_damage = self.is_frozen_by_damage();
        info.stopped = self.stopped_reason()?;
        Ok(info)
    }

    pub fn export_packed(
        &self,
        commit_seq: Option<u64>,
        writer: impl std::io::Write,
        models: ModelCopy,
    ) -> Result<SnapshotInfo, PersistError> {
        let _quiet = self.shared.operations.read();
        let _pin = self.pin_files("export the snapshot")?;
        // The latest state is the durable one: what a later commit adds is not exported.
        let live = match commit_seq {
            Some(_) => None,
            None => Some(LiveExport {
                graph_file: self
                    .shared
                    .graph_file
                    .lock()
                    .map_err(|_| {
                        PersistError::store(
                            "export the snapshot",
                            StoreFailure::LockPoisoned,
                            "a store lock is poisoned",
                        )
                    })?
                    .clone(),
                durable: self.shared.durable.position(),
                options: &self.shared.options,
            }),
        };
        export_packed_from(&self.shared.dir, commit_seq, writer, models, live)
    }

    pub fn fork(
        &self,
        target: RecoveryTarget,
        new_dir: impl IntoStoreDir,
    ) -> Result<ForkReport, PersistError> {
        let _quiet = self.shared.operations.read();
        let _pin = self.pin_files("fork the store")?;
        Self::fork_at(
            &self.shared.dir,
            target,
            &DirPath::root(new_dir.into_store_dir()),
            self.shared.layer.as_ref(),
        )
    }

    /// The fork of the store in `dir` at `target` into `new_dir`: a plain store (`layer`
    /// `None`), or a layer store over `layer`, whose copy is a layer store over the same base
    /// (format spec 7.5; another base: [`PersistError::LayerBaseMismatch`], nothing written).
    fn fork_at(
        dir: &DirPath,
        target: RecoveryTarget,
        new_dir: &DirPath,
        layer: Option<&crate::graph::LayerBase>,
    ) -> Result<ForkReport, PersistError> {
        let kind = match layer {
            Some(base) => files::StoreKind::Layer(base_identity(base)?),
            None => files::StoreKind::Plain,
        };
        files::refuse_other_version_as(dir, kind)?;
        let parent = read_graph_file(dir)?.file;
        let options = StoreOptions::new()
            .with_chunk_bytes(parent.chunk_bytes)
            .with_damage_policy(parent.damage_policy);
        let plan = Self::load_plan_at(dir, target, &options.read, kind)?;
        let forked = ForkSource {
            dir,
            parent: &parent,
            options: &options,
            new_dir,
            created: "fork",
        };
        match layer {
            Some(base) => forked.write(
                plan.run_in(crate::graph::LayeredGraph::over_base(base)?)?
                    .graph,
                marks_up_to,
                true,
            ),
            // A whole-graph store: the fork's snapshot is merged from the files, without
            // loading the graph (a layer snapshot or an unknown critical segment kind: loaded).
            None => match merge::ForkMerge::prepare(&plan)? {
                Some(merged) => forked.write_merged(&merged, marks_up_to),
                None => forked.write(plan.run()?.graph, marks_up_to, false),
            },
        }
    }

    pub fn prune(&self, up_to: u64) -> Result<PruneReport, PersistError> {
        let _quiet = self.shared.operations.read();
        self.writable("prune the store")?;
        let _guard = self.shared.maintenance.lock().map_err(|_| {
            PersistError::store(
                "prune the store",
                StoreFailure::LockPoisoned,
                "a store lock is poisoned",
            )
        })?;
        let bytes =
            maintenance::prune_estimate(&self.shared.dir, up_to, Some(&self.shared.attic_blobs))
                .map_or(0, |(_, bytes)| bytes);
        let report = maintenance::prune(
            &self.shared.dir,
            up_to,
            Some((&self.shared.blob_gate, &self.shared.wal)),
        )?;
        self.shared.journal_pruned(&report, bytes);
        self.shared
            .journal_collected(report.blobs_removed, report.blob_bytes_removed, "prune");
        if self.shared.options.auto_compact
            && compaction::advise(
                &self.shared.dir,
                self.shared.options.compaction,
                None,
                Some(&self.shared.attic_blobs),
            )?
            .recommended
        {
            self.shared
                .dir
                .store_dir()
                .compact()
                .map_err(|err| PersistError::io("compacting the store", err))?;
        }
        Ok(report)
    }

    pub fn compact(&self) -> Result<CompactReport, PersistError> {
        let _quiet = self.shared.operations.read();
        self.writable("compact the store")?;
        let up_to = self.shared.graph.read().last_commit_seq()?;
        let _guard = self.shared.maintenance.lock().map_err(|_| {
            PersistError::store(
                "compact the store",
                StoreFailure::LockPoisoned,
                "a store lock is poisoned",
            )
        })?;
        let bytes =
            maintenance::prune_estimate(&self.shared.dir, up_to, Some(&self.shared.attic_blobs))
                .map_or(0, |(_, bytes)| bytes);
        let prune = maintenance::prune(
            &self.shared.dir,
            up_to,
            Some((&self.shared.blob_gate, &self.shared.wal)),
        )?;
        self.shared.journal_pruned(&prune, bytes);
        self.shared
            .journal_collected(prune.blobs_removed, prune.blob_bytes_removed, "prune");
        let compaction = self
            .shared
            .dir
            .store_dir()
            .compact()
            .map_err(|err| PersistError::io("compacting the store", err))?;
        Ok(CompactReport { prune, compaction })
    }

    pub fn compaction_advice(&self) -> Result<CompactionAdvice, PersistError> {
        self.compaction_advice_with(self.shared.options.compaction)
    }

    pub fn compaction_advice_with(
        &self,
        policy: CompactionPolicy,
    ) -> Result<CompactionAdvice, PersistError> {
        let blocked = self
            .writable("compact the store")
            .err()
            .map(|e| e.to_string());
        compaction::advise(
            &self.shared.dir,
            policy,
            blocked,
            Some(&self.shared.attic_blobs),
        )
    }

    pub fn verify(&self) -> Result<VerifyReport, PersistError> {
        self.verify_with(&VerifyOptions::new().with_record(false))
    }

    pub fn verify_with(&self, options: &VerifyOptions) -> Result<VerifyReport, PersistError> {
        if options.cancelled() {
            return Err(verified::cancelled("verify the store"));
        }
        let _quiet = self.shared.operations.read();
        let _pin = self.pin_files("verify the store")?;
        // A layer store's snapshots load over its base (format spec 7.5).
        let kind = match &self.shared.layer {
            Some(base) => maintenance::VerifyAs::Layer(base),
            None => maintenance::VerifyAs::Plain,
        };
        let outcome =
            match maintenance::verify_run(&self.shared.dir, self.durable_position(), kind, options)
            {
                Ok(outcome) => outcome,
                // Both GRAPH copies unusable: damage of the open store's files too.
                Err(err @ PersistError::NotAStore { .. }) => {
                    if self.tracks_damage() {
                        self.shared
                            .report_damage("verify", vec![problem_of(&self.shared.dir, &err)]);
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            };
        // The record of verified files (format spec 4.8): only a writable store writes it.
        if options.record && self.writable("verify the store").is_ok() {
            match &outcome.record {
                Some(record) => verified::write(&self.shared.dir, record),
                None => verified::remove(&self.shared.dir),
            }
        }
        if outcome.cancelled {
            return Err(verified::cancelled("verify the store"));
        }
        let report = outcome.report;
        if !report.is_ok() && self.tracks_damage() {
            self.shared.report_damage("verify", report.problems.clone());
        }
        for (blob, fault) in &report.blob_faults {
            self.shared.report_blob_damage(blob, *fault, "verify");
        }
        let level = if report.is_ok() && report.without_donor.is_empty() {
            crate::graph::system_journal::Level::Info
        } else {
            crate::graph::system_journal::Level::Warn
        };
        self.shared.system_journal.emit(
            &catalogue::VERIFIED,
            Event::new(format!(
                "the store was verified: {} problem(s), {} note(s)",
                report.problems.len(),
                report.notes.len()
            ))
            .level(level)
            .count("problems", report.problems.len() as u64)
            .count("warnings", report.without_donor.len() as u64)
            .count("notes", report.notes.len() as u64),
        );
        Ok(report)
    }

    /// Keeps a rollback, an attic change or a prune off the files while they are read: what moves
    /// would read as damage and freeze the store, or fail a fork or an export with an I/O error. To
    /// be taken before the durable end is read. `None` for a store that cannot change them, which writes nothing either (no pin file
    /// in a read-only directory).
    fn pin_files(&self, operation: &'static str) -> Result<Option<files::BackupPin>, PersistError> {
        if self.writable(operation).is_err() {
            return Ok(None);
        }
        files::BackupPin::shared_for(&self.shared.dir, operation).map(Some)
    }

    fn tracks_damage(&self) -> bool {
        self.maintenance.is_none() && self.backup.is_none()
    }

    pub fn damage_policy(&self) -> Result<DamagePolicy, PersistError> {
        Ok(poisoned_or(&self.shared.graph_file, "read the damage policy")?.damage_policy)
    }

    pub fn store_id(&self) -> Result<u128, PersistError> {
        Ok(poisoned_or(&self.shared.graph_file, "read the store id")?.store_id)
    }

    pub fn damage_found(&self) -> Result<Vec<FoundDamage>, PersistError> {
        Ok(poisoned_or(&self.shared.found, "read the damage found")?.clone())
    }

    pub fn is_frozen_by_damage(&self) -> bool {
        self.shared.wal.frozen().is_some()
    }

    /// How far the WAL is durable, for readers of the files (`changes_since`, backups): the
    /// open journal's end; `None` (the WAL up to its last complete, valid record, like a store
    /// read by another process) when no journal of this open writes it: a backup, maintenance
    /// mode, a read-only store (format spec 16, a model this build cannot load) or a stopped one.
    /// Such an open never set the durable end, so its default (segment 0) would hide every
    /// commit (found reading `changes_since` of a migrated store opened read-only).
    fn durable_position(&self) -> Option<DurablePosition> {
        (self.backup.is_none() && self.maintenance.is_none() && !self.writes_nothing())
            .then(|| self.shared.durable.position())
    }

    /// Makes every commit (and mark) that returned durable before a backup reads the durable
    /// end (issue #45): with [`Durability::Interval`] the durable end moves only when a commit
    /// syncs, so a backup copying the WAL up to it would miss the commits since the last sync.
    /// One sync of the journal under the graph's write lock (lock order graph, then journal:
    /// no commit is half written meanwhile), only when the journal wrote something after its
    /// durable end; nothing with the other durabilities (their durable end is the written end)
    /// or without a journal of this open. A failed sync fails the backup
    /// ([`StoreFailure::JournalSyncFailed`]; the journal poisons itself, as at a close).
    fn sync_for_backup(&self, what: &'static str) -> Result<(), PersistError> {
        if !matches!(self.shared.options.durability, Durability::Interval(_))
            || self.durable_position().is_none()
        {
            return Ok(());
        }
        let _graph = self.shared.graph.write();
        match self.shared.journal.sync_behind() {
            Some(Err(err)) => Err(PersistError::store(
                what,
                StoreFailure::JournalSyncFailed,
                err.to_string(),
            )),
            _ => Ok(()),
        }
    }

    pub fn backup(&self, target_dir: impl IntoStoreDir) -> Result<BackupReport, PersistError> {
        self.backup_with(target_dir, BackupMode::Auto)
    }

    pub fn backup_with(
        &self,
        target_dir: impl IntoStoreDir,
        mode: BackupMode,
    ) -> Result<BackupReport, PersistError> {
        let _quiet = self.shared.operations.read();
        let target = DirPath::root(target_dir.into_store_dir());
        let full = !files::has_entries(&target);
        let result =
            self.sync_for_backup("back up the store")
                .and_then(|()| self.pin_files("back up the store"))
                .and_then(|_pin| {
                    backup::backup_into(&self.shared.dir, self.durable_position(), &target, mode)
                        .map(|mut report| {
                            // A layer store keeps no model (its catalog's models are the base's).
                            if self.shared.layer.is_none() {
                                report.models =
                                    model_catalog::infos_in_files(&target).unwrap_or_default();
                            }
                            report.of_layer(self.layer_ref());
                            report
                        })
                });
        let mode = if full { "full" } else { "increment" };
        self.after_backup(result, &target.display(), mode)
    }

    pub fn backup_from_memory(
        &self,
        target_dir: impl IntoStoreDir,
        mode: BackupMode,
    ) -> Result<BackupReport, PersistError> {
        let _quiet = self.shared.operations.read();
        let refused = |reason: String| PersistError::BackupRefused { reason };
        if let Some(marker) = &self.backup {
            return Err(PersistError::IsBackup {
                path: self.shared.dir.display(),
                commit_seq: marker.commit_seq,
            });
        }
        if self.maintenance.is_some() {
            return Err(refused(format!(
                "the store {} opened in maintenance mode: its graph in memory is the state \
                 salvaged from donors, not a verified one. Build a repaired copy instead \
                 (Store::repair_to; the help shows the command)",
                self.shared.dir
            )));
        }
        if self.damage_found()?.is_empty() {
            return Err(refused(format!(
                "a backup from memory is only for a store whose files are damaged, and no \
                 damage was found in {} while it is open: back up normally (Store::backup; it \
                 reads every checksum and, when it finds damage, says so; then a backup from \
                 memory is possible)",
                self.shared.dir
            )));
        }
        let graph_file = self
            .shared
            .graph_file
            .lock()
            .map_err(|_| {
                PersistError::store(
                    "back up the store",
                    StoreFailure::LockPoisoned,
                    "a store lock is poisoned",
                )
            })?
            .clone();
        let write = checkpoint_write_options(
            &self.shared.options,
            self.shared.chunk_bytes,
            from_memory::FROM_MEMORY_NAME,
        );
        let target = DirPath::root(target_dir.into_store_dir());
        let result = {
            let graph = self.shared.graph.read();
            graph.backup_from_memory(&self.shared.dir, &graph_file, &write, &target, mode)
        }
        .map(|mut report| {
            if self.shared.layer.is_none() {
                report.models = model_catalog::infos_in_files(&target).unwrap_or_default();
            }
            report.of_layer(self.layer_ref());
            report
        });
        self.journal_backup(&result, &target.display(), "memory");
        result
    }

    /// Writes `store.backup_done` / `store.backup_failed`.
    fn journal_backup(
        &self,
        result: &Result<BackupReport, PersistError>,
        target: &str,
        mode: &str,
    ) {
        match result {
            Ok(report) => self.shared.system_journal.emit(
                &catalogue::BACKUP_DONE,
                Event::new(format!(
                    "{} to {target} holds commit {}",
                    backup_phrase(mode),
                    report.commit_seq
                ))
                .commit(report.commit_seq)
                .field("target", target)
                .field("mode", mode)
                .count("commit_seq", report.commit_seq)
                .count("bytes", report.bytes),
            ),
            Err(err) => {
                let side = match err {
                    PersistError::BackupDamaged(damage) => match damage.side {
                        super::DamageSide::Store => "store",
                        super::DamageSide::Backup => "backup",
                    },
                    _ => "none",
                };
                let level = if is_refusal(err) {
                    crate::graph::system_journal::Level::Warn
                } else {
                    crate::graph::system_journal::Level::Error
                };
                self.shared.system_journal.emit(
                    &catalogue::BACKUP_FAILED,
                    Event::new(format!("a backup to {target} failed: {err}"))
                        .level(level)
                        .field("target", target)
                        .field("side", side)
                        .field("error", err.to_string()),
                );
            }
        }
    }

    fn after_backup(
        &self,
        result: Result<BackupReport, PersistError>,
        target: &str,
        mode: &str,
    ) -> Result<BackupReport, PersistError> {
        let result = match result {
            Err(PersistError::BackupDamaged(mut damage))
                if damage.side == super::DamageSide::Store && self.tracks_damage() =>
            {
                self.shared.report_damage("backup", damage.problems.clone());
                damage.from_memory = true;
                Err(PersistError::BackupDamaged(damage))
            }
            other => other,
        };
        self.journal_backup(&result, target, mode);
        result
    }

    #[cfg(feature = "persist-zip")]
    pub fn backup_zip<W>(
        &self,
        mut archive: W,
        models: ModelCopy,
    ) -> Result<BackupReport, PersistError>
    where
        W: std::io::Read + std::io::Write + std::io::Seek + Send,
    {
        let _quiet = self.shared.operations.read();
        let result = self
            .sync_for_backup("back up the store")
            .and_then(|()| self.pin_files("back up the store"))
            .and_then(|_pin| {
                maintenance::backup_to_zip(
                    &self.shared.dir,
                    self.durable_position(),
                    &mut archive,
                    models,
                )
                .map(|mut report| {
                    if models == ModelCopy::Include && self.shared.layer.is_none() {
                        report.models =
                            model_catalog::infos_live(&self.shared.dir, &*self.shared.graph)
                                .unwrap_or_default();
                    }
                    report.of_layer(self.layer_ref());
                    report
                })
            });
        self.after_backup(result, "a ZIP archive", "zip")
    }

    pub fn backup_marker(&self) -> Option<BackupMarker> {
        self.backup
    }

    pub fn changes_since(&self, commit_seq: u64) -> Result<ChangesSince, PersistError> {
        maintenance::changes_since(
            &self.shared.dir,
            commit_seq,
            self.durable_position(),
            self.shared.options.read.max_value_depth(),
        )
    }

    pub fn rollback_to(
        &self,
        target: RecoveryTarget,
        mode: RollbackMode,
    ) -> Result<RollbackReport, PersistError> {
        let _quiet = self.shared.operations.read();
        self.writable("roll the store back")?;
        let _guard = self.shared.maintenance.lock().map_err(|_| {
            PersistError::store(
                "roll the store back",
                StoreFailure::LockPoisoned,
                "a store lock is poisoned",
            )
        })?;
        let _pin = files::BackupPin::moving(&self.shared.dir, "roll the store back")?;
        let mut graph = self.shared.graph.write();
        if let Some(Err(err)) = self.shared.journal.sync_now() {
            return Err(PersistError::store(
                "roll the store back",
                StoreFailure::JournalSyncFailed,
                err.to_string(),
            ));
        }
        let current = graph.last_commit_seq()?;
        let dir = &self.shared.dir;
        let reason = format!("rollback to {target}");
        let target = match target {
            RecoveryTarget::CommitSeq(seq) => seq,
            RecoveryTarget::Latest => current,
            other => self.commit_at(other)?,
        };
        if target >= current {
            return Err(PersistError::store(
                "roll the store back",
                StoreFailure::NothingAfterTarget,
                format!("the store is at commit {current}: there is nothing after commit {target}"),
            ));
        }
        let intent = rollback::plan_rollback(dir, target, current, mode, &reason)?;
        let attic = (mode == RollbackMode::Move)
            .then(|| {
                intent
                    .param("attic")
                    .map(|a| a.trim_start_matches("attic/").to_string())
            })
            .flatten();
        // (Directories without a manifest, holders of referenced files, move too.)
        let snapshots_moved: Vec<u64> = files::list_snapshots(dir)?
            .into_iter()
            .map(|(seq, _)| seq)
            .filter(|seq| *seq > target)
            .collect();
        let segments_moved = intent
            .files
            .iter()
            .filter(|f| f.starts_with("wal/"))
            .count()
            + usize::from(intent.param("split").is_some());
        intent.write(dir)?;
        rollback::apply_rollback(dir, &intent, None)
            .map_err(|err| self.stop_after_failed_change("the in-place rollback", err))?;
        let graph_id = self
            .reload_in_place(&mut *graph)
            .map_err(|err| self.stop_after_failed_reload("roll the store back", "rollback", err))?;
        let mode_name = match mode {
            RollbackMode::Move => "move",
            RollbackMode::Delete => "delete",
        };
        let mut event = Event::new(format!(
            "the store was rolled back from commit {current} to commit {target} ({mode_name})"
        ))
        .commit(target)
        .count("target", target)
        .field("mode", mode_name);
        if let Some(attic) = &attic {
            event = event.field("attic_entry", attic.as_str());
        }
        self.shared
            .system_journal
            .emit(&catalogue::ROLLED_BACK, event);
        if mode == RollbackMode::Delete {
            drop(graph);
            self.shared.collect_blobs("rollback_delete");
        }
        Ok(RollbackReport {
            target,
            previous_commit_seq: current,
            graph_id,
            snapshots_moved,
            segments_moved,
            attic,
        })
    }

    pub fn attic_list(&self) -> Result<Vec<AtticEntry>, PersistError> {
        rollback::attic_list(&self.shared.dir)
    }

    pub fn attic_changes(&self, id: &str) -> Result<ChangesSince, PersistError> {
        Self::attic_changes_at(&self.shared.dir, id)
    }

    fn attic_changes_at(dir: &DirPath, id: &str) -> Result<ChangesSince, PersistError> {
        let (entry, segments) = rollback::attic_segments(dir, id)?;
        Ok(maintenance::changes_over(
            segments,
            entry.target,
            crate::value::depth::DEFAULT_MAX_VALUE_DEPTH,
        ))
    }

    pub fn attic_restore(&self, id: &str) -> Result<u64, PersistError> {
        let _quiet = self.shared.operations.read();
        self.writable("restore the attic entry")?;
        let _guard = self.shared.maintenance.lock().map_err(|_| {
            PersistError::store(
                "restore the attic entry",
                StoreFailure::LockPoisoned,
                "a store lock is poisoned",
            )
        })?;
        let _pin = files::BackupPin::moving(&self.shared.dir, "restore the attic entry")?;
        let mut graph = self.shared.graph.write();
        if let Some(Err(err)) = self.shared.journal.sync_now() {
            return Err(PersistError::store(
                "restore the attic entry",
                StoreFailure::JournalSyncFailed,
                err.to_string(),
            ));
        }
        let dir = &self.shared.dir;
        let intent = rollback::plan_restore(dir, id, graph.last_commit_seq()?)?;
        intent.write(dir)?;
        rollback::apply_restore(dir, &intent, None)
            .map_err(|err| self.stop_after_failed_change("the attic restore", err))?;
        self.reload_in_place(&mut *graph).map_err(|err| {
            self.stop_after_failed_reload("restore the attic entry", "restore", err)
        })?;
        self.shared.system_journal.emit(
            &catalogue::ATTIC_RESTORED,
            Event::new(format!("the attic entry {id} was restored")).field("entry", id),
        );
        Ok(graph.last_commit_seq()?)
    }

    pub fn attic_can_restore(&self, id: &str) -> Result<(), PersistError> {
        self.writable("restore the attic entry")?;
        let commit_seq = self.shared.graph.read().last_commit_seq()?;
        rollback::plan_restore(&self.shared.dir, id, commit_seq).map(|_| ())
    }

    pub fn attic_fork(
        &self,
        id: &str,
        new_dir: impl IntoStoreDir,
    ) -> Result<ForkReport, PersistError> {
        let _pin = self.pin_files("fork the attic entry")?;
        rollback::attic_fork(
            &self.shared.dir,
            id,
            &DirPath::root(new_dir.into_store_dir()),
            self.shared.layer.as_ref(),
        )
    }

    pub fn attic_remove(&self, id: &str) -> Result<(), PersistError> {
        let _quiet = self.shared.operations.read();
        self.writable("remove the attic entry")?;
        let _guard = self.shared.maintenance.lock().map_err(|_| {
            PersistError::store(
                "remove the attic entry",
                StoreFailure::LockPoisoned,
                "a store lock is poisoned",
            )
        })?;
        let _pin = files::BackupPin::moving(&self.shared.dir, "remove the attic entry")?;
        rollback::attic_remove(&self.shared.dir, id)?;
        self.shared.collect_blobs("attic_remove");
        self.shared.system_journal.emit(
            &catalogue::ATTIC_REMOVED,
            Event::new(format!("the attic entry {id} was removed")).field("entry", id),
        );
        Ok(())
    }

    /// Stops the store after an in-place change failed while its files were changed (the
    /// graph in memory still holds the state before it): nothing more is written, the next
    /// open completes or undoes the change from the `INTENT`.
    fn stop_after_failed_change(&self, operation: &str, err: PersistError) -> PersistError {
        self.stop(format!(
            "{operation} failed ({err}); close and reopen the store to complete or undo it"
        ));
        err
    }

    /// Stops the store after the reload of an in-place change failed. The graph was emptied
    /// already ([`Self::reload_in_place`]); the error says so ([`StoreFailure::ReloadFailed`]).
    fn stop_after_failed_reload(
        &self,
        operation: &'static str,
        change: &str,
        err: PersistError,
    ) -> PersistError {
        self.stop(format!(
            "the reload after the {change} failed ({err}): the graph in memory was emptied; \
             close and reopen the store to complete the {change}"
        ));
        PersistError::store(
            operation,
            StoreFailure::ReloadFailed,
            format!(
                "the reload of the graph after the {change} failed ({err}); the graph in \
                 memory was emptied, the store is stopped and writes nothing more; the files \
                 on disk are intact and the {change} completes (or is undone) at the next open: \
                 close and reopen the store"
            ),
        )
    }

    fn stop(&self, reason: String) {
        self.shared.wal.closed.store(true, Ordering::Release);
        if let Ok(mut stopped) = self.shared.stopped.lock() {
            *stopped = Some(reason);
        }
    }

    /// The commit the store's state at `target` is at (a rollback's target given as a time or
    /// a mark): loaded read-only, a layer store's over its base.
    fn commit_at(&self, target: RecoveryTarget) -> Result<u64, PersistError> {
        let plan = Self::load_plan_at(
            &self.shared.dir,
            target,
            &self.shared.options.read,
            self.store_kind(),
        )?;
        match &self.shared.layer {
            Some(base) => Ok(crate::graph::GraphStorage::last_commit_seq(
                &plan
                    .run_in(crate::graph::LayeredGraph::over_base(base)?)?
                    .graph,
            )?),
            None => Ok(plan.run()?.graph.last_commit_seq()),
        }
    }

    /// The kind of the open store ([`files::StoreKind`]): a layer store over its base, else
    /// plain.
    fn store_kind(&self) -> files::StoreKind {
        self.shared.store_kind()
    }

    /// The base identity of a layer store (`None`: a plain store).
    fn layer_ref(&self) -> Option<crate::graph::BaseRef> {
        self.shared
            .layer
            .as_ref()
            .and_then(|base| base.base_ref())
            .copied()
    }

    fn writable(&self, operation: &'static str) -> Result<(), PersistError> {
        if let Some(marker) = &self.backup {
            return Err(PersistError::IsBackup {
                path: self.shared.dir.display(),
                commit_seq: marker.commit_seq,
            });
        }
        if let Some(report) = &self.maintenance {
            return Err(PersistError::Maintenance {
                path: self.shared.dir.display(),
                damage: report.damage.len(),
            });
        }
        if let Some(reason) = self.read_only_reason()? {
            return Err(PersistError::ReadOnly {
                path: self.shared.dir.display(),
                reason,
            });
        }
        if let Some(reason) = self.stopped_reason()? {
            return Err(PersistError::store(
                operation,
                StoreFailure::Stopped,
                reason,
            ));
        }
        if let Some((found_by, problems)) = self.shared.wal.frozen() {
            return Err(PersistError::DamageFound {
                path: self.shared.dir.display(),
                found_by,
                problems,
            });
        }
        if self.closed.load(Ordering::Acquire) || self.shared.wal.closed.load(Ordering::Acquire) {
            return Err(PersistError::store(
                operation,
                StoreFailure::Closed,
                "the store is closed",
            ));
        }
        Ok(())
    }

    /// Loads the store's current state into the live graph after an in-place change. On any
    /// failure the graph is emptied again (an empty graph, never a partial one) before the
    /// error is returned; the caller stops the store.
    fn reload_in_place(&self, graph: &mut dyn LiveWrite) -> Result<u128, PersistError> {
        self.reload_in_place_inner(graph).inspect_err(|_| {
            // The reload's error is the one reported (the caller stops the store); a storage
            // that cannot even empty itself is logged beside it.
            if let Err(err) = graph.clear() {
                tracing::error!("emptying the graph after a failed reload failed too: {err}");
            }
        })
    }

    fn reload_in_place_inner(&self, graph: &mut dyn LiveWrite) -> Result<u128, PersistError> {
        let dir = &self.shared.dir;
        // The old journal goes first: no record may reach its segment any more (commits and
        // marks are refused until the new one is in, also when the reload fails).
        self.shared.journal.set(None);
        let graph_file = read_graph_file(dir)?.file;
        let mut report = OpenReport::default();
        // Cleared and loaded in place: the hooks registered on the graph stay.
        let loaded = load_latest(dir, &self.shared.options, &graph_file, &mut report, graph)?;
        // The same clock as before the reload: a rollback is a later event, its floor stays.
        self.shared.graph.clock().raise(loaded.clock_floor);
        let graph_id = graph_file.graph_id;
        if let Some(reason) = loaded.read_only.clone() {
            // The restored history holds something critical this version does not know: the
            // store goes read-only (no journal), as an open of it would.
            graph.register_guard_hook(Box::new(ReadOnlyHook {
                path: dir.display(),
                reason: reason.clone(),
            }))?;
            if let Ok(mut file) = self.shared.graph_file.lock() {
                *file = graph_file;
            }
            self.shared.wal.closed.store(true, Ordering::Release);
            if let Ok(mut read_only) = self.shared.read_only.lock() {
                *read_only = Some(reason);
            }
            return Ok(graph_id);
        }
        let marks = sync_marks(dir, &loaded, &self.shared.options, &mut report)?;
        let stale = self.shared.wal.ledger_stale.load(Ordering::Acquire);
        sync_ledger(
            dir,
            &loaded,
            (graph_file.graph_id, report.commit_seq),
            !stale,
            &mut report,
        )?;
        self.shared.wal.ledger_stale.store(false, Ordering::Release);
        if let Ok(mut file) = self.shared.graph_file.lock() {
            let clean = file.clean;
            *file = graph_file;
            file.clean = clean;
        }
        attach_journal(
            dir,
            graph,
            &self.shared.journal,
            &self.shared.options,
            &self.shared.wal,
            &self.shared.graph_file,
            &loaded.segments,
            &loaded.replay,
            &marks,
            self.shared.durable.clone(),
        )?;
        self.shared.wal.rotate.store(false, Ordering::Release);
        // A layer store keeps no model: its graph serves the base's registry, which the layer's
        // catalog never rebuilds (format spec 7.5).
        if self.shared.layer.is_none() {
            self.refresh_models(graph)?;
        }
        Ok(graph_id)
    }

    /// Rebuilds the model registry from the reloaded catalog (a rollback, an attic restore)
    /// and loads the models its schema needs; one that does not load is a journal record (the
    /// store keeps working, queries with it fail).
    fn refresh_models(&self, graph: &mut dyn LiveWrite) -> Result<(), PersistError> {
        let definitions = graph.model_definitions()?;
        let schema = graph.schema()?;
        let Some(registry) = self.shared.graph.model_registry() else {
            return Ok(());
        };
        registry.rebuild(definitions);
        for failure in registry.load_needed(&model_catalog::needed_models(schema.as_ref())) {
            self.shared.system_journal.emit(
                &catalogue::MODEL_UNAVAILABLE,
                Event::new(format!(
                    "the model {} the schema needs did not load after the reload: {}",
                    failure.identity,
                    failure.failure.reason()
                ))
                .field("repo", failure.repo.clone().unwrap_or_default())
                .field("identity", failure.identity.as_str())
                .field("cause", failure.failure.cause())
                .field(
                    "recommendation",
                    crate::value::vector::embed::registry::recommendation(
                        failure.repo.as_deref().unwrap_or(&failure.identity),
                    ),
                ),
            );
        }
        Ok(())
    }

    pub fn shutdown(&self) -> Result<(), PersistError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.stop_thread();
        // The workload statistics first (best effort: a failure is logged, the close goes on).
        let writable = self.backup.is_none()
            && self.maintenance.is_none()
            && self
                .shared
                .read_only
                .lock()
                .is_ok_and(|reason| reason.is_none())
            && self
                .shared
                .stopped
                .lock()
                .is_ok_and(|reason| reason.is_none())
            && self.shared.wal.frozen().is_none();
        if let Err(err) = self.shared.flush_workload(writable) {
            tracing::warn!(%err, "the workload statistics were not written at close");
        }
        let mut result = Ok(());
        if self.shared.options.checkpoint_on_close
            && !self.writes_nothing()
            && self.shared.wal.frozen().is_none()
            && let Err(err) = self.shared.checkpoint(None, true)
        {
            result = Err(err);
        }
        let _guard = self.shared.maintenance.lock();
        {
            let _graph = self.shared.graph.write();
            if let Some(Err(err)) = self.shared.journal.sync_now()
                && result.is_ok()
            {
                result = Err(PersistError::store(
                    "close the store",
                    StoreFailure::JournalSyncFailed,
                    err.to_string(),
                ));
            }
            // From now on every commit is refused (vetoed and rolled back).
            self.shared.wal.closed.store(true, Ordering::Release);
        }
        let last_commit = self.shared.graph.read().last_commit_seq()?;
        let clean = result.is_ok()
            && self.maintenance.is_none()
            && self.backup.is_none()
            && !self.writes_nothing()
            && self.shared.wal.frozen().is_none();
        self.shared.system_journal.emit(
            &catalogue::STORE_CLOSED,
            Event::new(format!("the store was closed at commit {last_commit}"))
                .commit(last_commit)
                .count("commit_seq", last_commit)
                .field("clean", clean),
        );
        // The journal writes nothing more into the store's files (the lock goes next).
        self.shared.system_journal.detach_writer();
        // A store frozen by damage found while it was open writes nothing more to its disk
        // (it opens as "not closed cleanly" next time, which is no damage).
        if result.is_ok()
            && self.maintenance.is_none()
            && self.backup.is_none()
            && !self.writes_nothing()
            && self.shared.wal.frozen().is_none()
            && let Ok(mut file) = self.shared.graph_file.lock()
        {
            file.clean = true;
            file.closed_at = Some(last_commit);
            result = write_graph_file(&self.shared.dir, &file);
        }
        if let Ok(mut lock) = self.lock.lock() {
            *lock = None;
        }
        result
    }

    pub fn run_due_checkpoint(&self) -> Result<Option<SnapshotInfo>, PersistError> {
        let has_thread = self.thread.lock().map(|t| t.is_some()).unwrap_or(false);
        let limit = self.shared.wal.checkpoint_after.load(Ordering::Acquire);
        if has_thread
            || limit == 0
            || self.maintenance.is_some()
            || self.writes_nothing()
            || self.shared.wal.frozen().is_some()
            || self.closed.load(Ordering::Acquire)
            || self.shared.wal.since_checkpoint.load(Ordering::Acquire) < limit
        {
            return Ok(None);
        }
        // Only the checkpoint's own record since the last snapshot: nothing to write.
        let current = self.shared.graph.read().last_commit_seq()?;
        if list_snapshot_infos(&self.shared.dir)?
            .last()
            .is_some_and(|s| s.commit_seq == current)
        {
            return Ok(None);
        }
        let result = self
            .shared
            .checkpoint(None, false)
            .map(|report| report.snapshot)
            .inspect_err(|err| self.shared.report_checkpoint_damage(err));
        let failed = match &result {
            Ok(_) => None,
            Err(err) => Some(Arc::new(err.duplicate())),
        };
        *self
            .shared
            .last_auto_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = failed;
        result.map(Some)
    }

    pub fn wal_bytes_since_checkpoint(&self) -> u64 {
        self.shared.wal.since_checkpoint.load(Ordering::Acquire)
    }

    fn stop_thread(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.wal.wake();
        let thread = self.thread.lock().ok().and_then(|mut t| t.take());
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        self.shared.system_journal.wake();
        let flusher = self.flusher.lock().ok().and_then(|mut t| t.take());
        if let Some(flusher) = flusher {
            let _ = flusher.join();
        }
    }

    pub fn flush_journal(&self) -> Result<bool, PersistError> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(false);
        }
        Ok(self.shared.write_journal_batch())
    }
}

impl Drop for StoreCore {
    fn drop(&mut self) {
        if let Err(err) = self.shutdown() {
            tracing::warn!("closing the store {} failed: {err}", self.shared.dir);
        }
    }
}

/// The snapshot at `seq` among `existing`, when there is one: a checkpoint there returns it
/// (a different `name` is an error).
fn existing_snapshot(
    existing: &[SnapshotInfo],
    seq: u64,
    name: &str,
) -> Result<Option<SnapshotInfo>, PersistError> {
    let Some(same) = existing.iter().find(|s| s.commit_seq == seq) else {
        return Ok(None);
    };
    if !name.is_empty() && same.name != name {
        return Err(PersistError::store(
            "write a checkpoint",
            StoreFailure::SnapshotExists,
            format!(
                "a snapshot at commit {seq} already exists{}; commit something first",
                if same.name.is_empty() {
                    String::new()
                } else {
                    format!(" (named {:?})", same.name)
                }
            ),
        ));
    }
    Ok(Some(same.clone()))
}

/// Refuses a name longer than 255 bytes or used by another snapshot.
fn check_snapshot_name(existing: &[SnapshotInfo], name: &str) -> Result<(), PersistError> {
    if name.len() > 255 {
        return Err(PersistError::store(
            "write a checkpoint",
            StoreFailure::NameTooLong,
            "a snapshot name has at most 255 bytes",
        ));
    }
    if !name.is_empty() && existing.iter().any(|s| s.name == name) {
        return Err(PersistError::store(
            "write a checkpoint",
            StoreFailure::NameTaken,
            format!("a snapshot named {name:?} already exists"),
        ));
    }
    Ok(())
}

/// The write options of a store's checkpoint.
fn checkpoint_write_options(options: &StoreOptions, chunk_bytes: u32, name: &str) -> WriteOptions {
    WriteOptions::new()
        .with_name(name)
        .with_codec(options.codec)
        .with_chunk_bytes(chunk_bytes)
        .with_segment_bytes(options.snapshot_segment_bytes)
}

/// What a checkpoint did ([`Store::checkpoint_dir`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CheckpointReport {
    /// The snapshot: the new one, or the existing one at the store's position when nothing was
    /// committed after it.
    pub snapshot: SnapshotInfo,
    /// Whether a new snapshot was written.
    pub written: bool,
    /// Whether it was merged from the previous snapshot and the WAL after it (format spec
    /// 12.3); `false`: encoded from the loaded graph (the WAL since the last snapshot exceeded
    /// [`StoreOptions::with_checkpoint_merge_bytes`]), or not written.
    pub merged: bool,
    /// The snapshot it was merged from (`0` when not merged).
    pub base_commit_seq: u64,
    /// The commits merged into it.
    pub commits_merged: u64,
    /// The segment files of unchanged id ranges the new snapshot references (twins held by
    /// the snapshot before the previous one, format spec 12.3: the new snapshot never shares
    /// a file with the previous one, which stays the donor of every id range).
    pub segments_reused: usize,
    /// The segment files of unchanged id ranges copied byte for byte into the new snapshot
    /// (no twin existed: the first checkpoint after the range was written).
    pub segments_copied: usize,
    /// The bytes of [`Self::segments_copied`].
    pub bytes_copied: u64,
    /// The segment files written from merged data (or encoded from the graph).
    pub segments_written: usize,
}

impl CheckpointReport {
    fn existing(snapshot: SnapshotInfo) -> Self {
        Self {
            snapshot,
            written: false,
            merged: false,
            base_commit_seq: 0,
            commits_merged: 0,
            segments_reused: 0,
            segments_copied: 0,
            bytes_copied: 0,
            segments_written: 0,
        }
    }

    fn encoded(snapshot: SnapshotInfo) -> Self {
        Self {
            segments_written: snapshot.segment_count as usize,
            written: true,
            ..Self::existing(snapshot)
        }
    }

    fn merged(snapshot: SnapshotInfo, stats: &merge::MergeStats) -> Self {
        Self {
            snapshot,
            written: true,
            merged: true,
            base_commit_seq: stats.base_commit_seq,
            commits_merged: stats.commits,
            segments_reused: stats.segments_reused,
            segments_copied: stats.segments_copied,
            bytes_copied: stats.bytes_copied,
            segments_written: stats.segments_written,
        }
    }
}

impl Shared {
    /// Records damage found on disk while the store is open (format spec 13.3): logged, kept
    /// for [`Store::damage_found`], and, with the damage policy `maintenance`, the store turns
    /// read-only (every later commit, mark and checkpoint is refused). Problems of attic
    /// entries only (history moved aside, not the store's own) are reported by `verify` but do
    /// not count here.
    /// Reports a missing or damaged blob to the system journal (`blob.damaged`, collapsed per
    /// hash and failure): never store damage, nothing freezes.
    fn report_blob_damage(
        &self,
        blob: &crate::value::BlobRef,
        fault: blobs::BlobFault,
        found_by: &str,
    ) {
        report_blob_damage_to(&self.system_journal, blob, fault, found_by, &[]);
    }

    fn report_damage(&self, found_by: &str, problems: Vec<VerifyProblem>) {
        let problems: Vec<VerifyProblem> = problems
            .into_iter()
            // Neither the attic nor a model (format spec 4.5) is graph data the store writes.
            .filter(|p| p.path != "attic" && !p.path.starts_with("attic/"))
            .filter(|p| p.path != models::MODELS_DIR && !p.path.starts_with("models/"))
            // Nor the system journal and the instance file (format spec 4.7).
            .filter(|p| {
                p.path != system_journal::JOURNAL_DIR
                    && !p.path.starts_with("journal/")
                    && p.path != system_journal::INSTANCE_FILE
            })
            // Nor a blob or the derived ledger (format spec 4.6, 13): blob damage is reported
            // per blob (`blob.damaged`) and never freezes the store.
            .filter(|p| {
                p.path != blobs::BLOBS_DIR
                    && !p.path.starts_with("blobs/")
                    && p.path != blobs::LEDGER_FILE
            })
            .collect();
        if problems.is_empty() {
            return;
        }
        // A poisoned lock still holds the file as last written: the policy is fixed at
        // creation, so reading it through the poison is exact.
        let policy = self
            .graph_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .damage_policy;
        tracing::warn!(
            "{found_by} found damage in the store {} ({} problem(s), first: {}: {}); damage \
             policy {policy}: {}",
            self.dir,
            problems.len(),
            problems[0].path,
            problems[0].reason,
            match policy {
                DamagePolicy::Maintenance => "the store is read-only from now on",
                DamagePolicy::Continue => "the store keeps committing",
            }
        );
        let count = problems.len();
        // With damage found the journal writes nothing more to the store's files (a frozen
        // store writes nothing at all; one that continues keeps only its WAL going): its
        // records from now on stay in memory (and in the `tracing` mirror).
        self.system_journal.drop_writer();
        self.system_journal.emit(
            &catalogue::DAMAGE_FOUND,
            Event::new(format!(
                "{found_by} found damage in the store ({count} problem(s), first: {}: {})",
                problems[0].path, problems[0].reason
            ))
            .field("found_by", found_by)
            .count("problems", count as u64)
            .field("first_path", problems[0].path.as_str()),
        );
        if let Ok(mut found) = self.found.lock() {
            found.push(FoundDamage {
                found_by: found_by.to_string(),
                at: now(),
                problems,
            });
        }
        if policy == DamagePolicy::Maintenance
            && let Ok(mut frozen) = self.wal.frozen.lock()
            && frozen.is_none()
        {
            *frozen = Some((found_by.to_string(), count));
        }
    }

    /// Reports the damage a failed checkpoint ran into (a merge reads the newest snapshot and
    /// the WAL after it).
    fn report_checkpoint_damage(&self, err: &PersistError) {
        if is_damage(err) {
            self.report_damage("checkpoint", vec![problem_of(&self.dir, err)]);
        }
    }

    /// A checkpoint of the open store (format spec 12.3). The new snapshot is merged from the
    /// newest one and the WAL up to the durable end ([`merge`]), without the graph's lock: the
    /// graph is locked only to sync the journal first (`sync`, when the durable end lags the
    /// last commit) and to append the Checkpoint record afterwards. Beyond the merge bound the
    /// loaded graph is encoded under its read lock.
    fn checkpoint(&self, name: Option<&str>, sync: bool) -> Result<CheckpointReport, PersistError> {
        let started = web_time::Instant::now();
        let result = self.checkpoint_inner(name, sync);
        match &result {
            Ok(report) => {
                let seq = report.snapshot.commit_seq;
                let base = self.dir.join(SNAPSHOTS_DIR).join(files::snapshot_name(seq));
                let bytes = base
                    .list()
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(|(name, _)| base.join(name).len().ok())
                            .sum::<u64>()
                    })
                    .unwrap_or(0);
                self.system_journal.emit(
                    &catalogue::CHECKPOINT_DONE,
                    Event::new(format!("a checkpoint wrote the snapshot at commit {seq}"))
                        .commit(seq)
                        .count("commit_seq", seq)
                        .field("merged", report.merged)
                        .count("bytes", bytes)
                        .count("ms", started.elapsed().as_millis() as u64)
                        .field("automatic", !sync),
                );
            }
            Err(err) => {
                // A refusal of the memory ceiling is no failure of the store: a warning,
                // written with the next batch (the refused checkpoint changes no file).
                let level = if is_refusal(err) {
                    crate::graph::system_journal::Level::Warn
                } else {
                    crate::graph::system_journal::Level::Error
                };
                self.system_journal.emit(
                    &catalogue::CHECKPOINT_FAILED,
                    Event::new(format!("a checkpoint failed: {err}"))
                        .level(level)
                        .field("error", err.to_string())
                        .field("automatic", !sync),
                );
            }
        }
        result
    }

    fn checkpoint_inner(
        &self,
        name: Option<&str>,
        sync: bool,
    ) -> Result<CheckpointReport, PersistError> {
        let _quiet = self.operations.read();
        let _guard = self.maintenance.lock().map_err(|_| {
            PersistError::store(
                "write a checkpoint",
                StoreFailure::LockPoisoned,
                "a store lock is poisoned",
            )
        })?;
        if self.wal.closed.load(Ordering::Acquire) {
            return Err(PersistError::store(
                "write a checkpoint",
                StoreFailure::Closed,
                "the store is closed",
            ));
        }
        let name = name.unwrap_or_default();
        if sync {
            let graph = self.graph.write();
            let last = graph.last_commit_seq()?;
            if self.durable.commit_seq() < last
                && let Some(Err(err)) = self.journal.sync_now()
            {
                return Err(PersistError::store(
                    "write a checkpoint",
                    StoreFailure::JournalSyncFailed,
                    err.to_string(),
                ));
            }
        }
        let written_since = self.wal.since_checkpoint.load(Ordering::Acquire);
        let durable = self.durable.position();
        let existing = list_snapshot_infos(&self.dir)?;
        if let Some(same) = existing_snapshot(&existing, durable.commit_seq, name)? {
            return Ok(CheckpointReport::existing(same));
        }
        check_snapshot_name(&existing, name)?;
        let write = checkpoint_write_options(&self.options, self.chunk_bytes, name);
        // A layer store encodes the loaded layer (its delta only, format spec 7.5): a merge
        // works on whole-graph snapshots.
        let merged = if self.options.checkpoint_merge_bytes == 0 || self.layer.is_some() {
            merge::Merged::TooLarge { wal_bytes: 0 }
        } else {
            let graph_file = self
                .graph_file
                .lock()
                .map_err(|_| {
                    PersistError::store(
                        "write a checkpoint",
                        StoreFailure::LockPoisoned,
                        "a store lock is poisoned",
                    )
                })?
                .clone();
            merge::merge_checkpoint(&merge::MergeRequest {
                dir: &self.dir,
                graph_file: &graph_file,
                durable: Some(durable),
                write: &write,
                read: &self.options.read,
                max_wal_bytes: self.options.checkpoint_merge_bytes,
            })?
        };
        let report = match merged {
            merge::Merged::Written { info, stats } => CheckpointReport::merged(*info, &stats),
            merge::Merged::Current { commit_seq } => {
                let existing = list_snapshot_infos(&self.dir)?;
                return match existing_snapshot(&existing, commit_seq, name)? {
                    Some(same) => Ok(CheckpointReport::existing(same)),
                    None => Err(PersistError::store(
                        "write a checkpoint",
                        StoreFailure::ChangedConcurrently,
                        format!("the snapshot at commit {commit_seq} vanished"),
                    )),
                };
            }
            merge::Merged::TooLarge { wal_bytes } => {
                if wal_bytes > 0 {
                    tracing::info!(
                        "checkpoint of {}: {wal_bytes} WAL bytes since the last snapshot exceed \
                         the merge bound; the loaded graph is encoded instead",
                        self.dir
                    );
                }
                self.checkpoint_from_graph(&write, name)?
            }
            merge::Merged::Wide { touched, elements } => {
                tracing::info!(
                    "checkpoint of {}: the WAL touches {touched} of {elements} elements, more \
                     than a merge may hold; the loaded graph is encoded instead",
                    self.dir
                );
                self.checkpoint_from_graph(&write, name)?
            }
            merge::Merged::NoBase | merge::Merged::Layer => {
                self.checkpoint_from_graph(&write, name)?
            }
        };
        if !report.written {
            return Ok(report);
        }
        self.wal.rotate.store(true, Ordering::Release);
        // A compare-exchange loop rather than `fetch_update` (deprecated in Rust 1.99 for
        // `try_update`, which is newer than the MSRV).
        let since = &self.wal.since_checkpoint;
        let mut current = since.load(Ordering::Acquire);
        while let Err(actual) = since.compare_exchange_weak(
            current,
            current.saturating_sub(written_since),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            current = actual;
        }
        let _graph = self.graph.write();
        if let Some(Err(err)) = self
            .journal
            .record_checkpoint(report.snapshot.commit_seq, self.graph.clock().now())
        {
            return Err(PersistError::store(
                "record the checkpoint in the WAL",
                StoreFailure::JournalSyncFailed,
                err.to_string(),
            ));
        }
        Ok(report)
    }

    /// A snapshot encoded from the loaded graph (the streaming encoder of format spec 8): the
    /// read lock is held while the encoder reads the graph and writes the files; syncing the
    /// directory, verifying and renaming run without it.
    fn checkpoint_from_graph(
        &self,
        write: &WriteOptions,
        name: &str,
    ) -> Result<CheckpointReport, PersistError> {
        let snapshot = {
            let graph = self.graph.read();
            let seq = graph.last_commit_seq()?;
            let existing = list_snapshot_infos(&self.dir)?;
            if let Some(same) = existing_snapshot(&existing, seq, name)? {
                return Ok(CheckpointReport::existing(same));
            }
            let snapshot = NewSnapshotDir::begin(&self.dir, seq)?;
            graph.write_snapshot_live(snapshot.tmp(), write)?;
            snapshot
        };
        let (_, mut info) = snapshot.finish()?;
        info.meta.clear();
        Ok(CheckpointReport::encoded(info))
    }
}

impl Shared {
    /// Writes the system journal's batched records when no other operation of the store runs
    /// (the `operations` gate taken exclusively, never waited for): `true` when it ran (also
    /// with nothing to write), `false` when an operation runs (the flusher retries).
    fn write_journal_batch(&self) -> bool {
        let Some(_alone) = self.operations.try_write() else {
            return false;
        };
        if self.system_journal.batched_since().is_some() {
            self.system_journal.sync();
        }
        true
    }
}

/// Starts the journal flusher of a writable store (`None` on wasm32, without threads, where
/// the host calls [`Store::flush_journal`], and for a directory that is no file system path:
/// a [`MemDir`](crate::persist::MemDir) journal is gone with the process anyway, its records are
/// read from memory, and a custom directory's host calls [`Store::flush_journal`] itself).
///
/// The thread sleeps until a record is batched, then writes the batch once the oldest record is
/// [`system_journal::JOURNAL_FLUSH_AFTER`] old, so a record is durable and visible to other
/// processes within about a second, independent of the system job `stats_flush`. It writes only
/// while no other operation of the store runs (`Shared::operations`), retrying every 50 ms,
/// and ends when the store closes or its journal stops writing.
impl Shared {
    /// The kind of the store ([`files::StoreKind`]): a layer store over its base, else plain.
    fn store_kind(&self) -> files::StoreKind {
        match self.layer.as_ref().and_then(|base| base.base_ref()) {
            Some(base) => files::StoreKind::Layer(*base),
            None => files::StoreKind::Plain,
        }
    }
}

fn spawn_journal_flusher(shared: &Arc<Shared>) -> Option<std::thread::JoinHandle<()>> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = shared;
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if shared.dir.store_dir().local_path().is_none() || !shared.system_journal.has_writer() {
            return None;
        }
        let weak = Arc::downgrade(shared);
        let journal = Arc::clone(&shared.system_journal);
        std::thread::Builder::new()
            .name("graphersal-journal".into())
            .spawn(move || journal_flush_loop(&weak, &journal))
            .ok()
    }
}

/// The journal flusher's loop ([`spawn_journal_flusher`]).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn journal_flush_loop(
    shared: &std::sync::Weak<Shared>,
    journal: &crate::graph::system_journal::SystemJournal,
) {
    const IDLE: std::time::Duration = std::time::Duration::from_secs(1);
    const RETRY: std::time::Duration = std::time::Duration::from_millis(50);
    let stopped = || {
        shared
            .upgrade()
            .is_none_or(|shared| shared.shutdown.load(Ordering::Acquire))
            || !journal.has_writer()
    };
    loop {
        if stopped() {
            return;
        }
        let Some(since) = journal.wait_batched(IDLE) else {
            continue;
        };
        let due = since + system_journal::JOURNAL_FLUSH_AFTER;
        let now = web_time::Instant::now();
        if now < due {
            journal.wait_changed(due - now);
            continue;
        }
        if stopped() {
            return;
        }
        let ran = shared
            .upgrade()
            .is_some_and(|shared| shared.write_journal_batch());
        if !ran {
            journal.wait_changed(RETRY);
        }
    }
}

/// The backup a `store.backup_done` record names, by its `mode` field: "a full backup", "an
/// incremental backup", "a backup from memory", "a backup" (its target says "a ZIP archive").
fn backup_phrase(mode: &str) -> String {
    match mode {
        "full" => "a full backup".to_string(),
        "increment" => "an incremental backup".to_string(),
        "memory" => "a backup from memory".to_string(),
        "zip" => "a backup".to_string(),
        other => format!("a backup ({other})"),
    }
}

/// Starts the checkpoint thread (`None` where the platform has no threads: wasm32, where
/// [`Store::run_due_checkpoint`] runs it).
fn spawn_checkpoint_thread(shared: &Arc<Shared>) -> Option<std::thread::JoinHandle<()>> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = shared;
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("graphersal-checkpoint".into())
            .spawn(move || checkpoint_loop(&worker))
            .ok()
    }
}

/// The checkpoint thread: waits for the WAL threshold (or the shutdown) and checkpoints.
///
/// Every WAL record written while the level (WAL bytes since the last snapshot) is at or above
/// the threshold wakes it (wakes coalesce: one pending wake at most). After a checkpoint that
/// WROTE a snapshot the level is checked again at once: commits that landed while it ran may
/// have brought it back above the threshold (a single commit can exceed it), and the next
/// checkpoint covers them without waiting for another commit. After a failure, or a checkpoint
/// that wrote nothing (a snapshot at the durable end exists already), the thread waits for the
/// next wake, i.e. the next commit: a persistently failing checkpoint is retried at most once
/// per commit and never spins on its own.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn checkpoint_loop(shared: &Shared) {
    let mut again = false;
    loop {
        if !again {
            let Ok(mut due) = shared.wal.wake.lock() else {
                return;
            };
            while !*due {
                due = match shared.wal.wake_signal.wait(due) {
                    Ok(due) => due,
                    Err(_) => return,
                };
            }
            *due = false;
        }
        again = false;
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }
        let limit = shared.wal.checkpoint_after.load(Ordering::Acquire);
        let is_due = |shared: &Shared| {
            limit > 0
                && shared.wal.frozen().is_none()
                && !shared.wal.closed.load(Ordering::Acquire)
                && shared.wal.since_checkpoint.load(Ordering::Acquire) >= limit
        };
        if is_due(shared) {
            let result = shared.checkpoint(None, false);
            if let Err(err) = &result {
                tracing::warn!("the automatic checkpoint of {} failed: {err}", shared.dir);
                shared.report_checkpoint_damage(err);
            }
            again = result.as_ref().is_ok_and(|report| report.written) && is_due(shared);
            *shared
                .last_auto_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = result.err().map(Arc::new);
        }
    }
}

/// What the memory checks of a Store open name.
const STORE_OPEN_OPERATION: &str = "store open";

/// Whether a load failure is damage (maintenance mode) rather than a refusal (a version, a
/// memory limit, a lock). A graph that does not fit under the process memory ceiling
/// (`MemoryBudget` before reading, `Graph(ResourceLimitExceeded)` while reading, an `Io` of
/// kind `OutOfMemory` from a store read) is a refusal: never maintenance mode.
fn is_damage(err: &PersistError) -> bool {
    match err {
        PersistError::Corrupt { .. }
        | PersistError::Gap { .. }
        | PersistError::LineageMismatch { .. } => true,
        PersistError::Io { source, .. } => matches!(
            source.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::InvalidData
                | std::io::ErrorKind::UnexpectedEof
        ),
        PersistError::NotAStore { reason, .. } => reason.contains("no snapshot"),
        PersistError::Graph(crate::error::GraphError::ResourceLimitExceeded { .. }) => false,
        PersistError::Graph(_) => true,
        _ => false,
    }
}

/// Whether `err` is a refusal of the process memory ceiling (nothing was changed).
fn is_refusal(err: &PersistError) -> bool {
    match err {
        PersistError::MemoryBudget { .. }
        | PersistError::Graph(crate::error::GraphError::ResourceLimitExceeded { .. }) => true,
        PersistError::Io { source, .. } => source.kind() == std::io::ErrorKind::OutOfMemory,
        _ => false,
    }
}

/// A damage error as a verification problem (the path relative to the store when the error
/// names a file of it).
fn problem_of(dir: &DirPath, err: &PersistError) -> VerifyProblem {
    let root = dir.display();
    let relative = |location: &str| {
        location
            .strip_prefix(&root)
            .map(|rest| rest.trim_start_matches('/').to_string())
            .unwrap_or_else(|| location.to_string())
    };
    match err {
        PersistError::Corrupt {
            location,
            offset,
            reason,
        } => VerifyProblem {
            path: relative(location),
            offset: Some(*offset),
            reason: reason.clone(),
        },
        other => VerifyProblem {
            path: ".".into(),
            offset: None,
            reason: other.to_string(),
        },
    }
}

/// Damage of one copy of the latest snapshot manifest's fixed part (the other copy was used).
/// A best-effort check after the load: a read that fails here is a warning, not a silence.
fn manifest_copy_warnings(dir: &DirPath) -> Vec<String> {
    let snapshots = match list_snapshots(dir) {
        Ok(snapshots) => snapshots,
        Err(err) => {
            return vec![format!(
                "the snapshots could not be listed again to check their manifest copies: {err}"
            )];
        }
    };
    let Some((seq, path)) = snapshots.last() else {
        return Vec::new();
    };
    let bytes = match files::read_bounded(&path.join(snapshot_dir::MANIFEST_FILE), 256 << 20) {
        Ok(bytes) => bytes,
        Err(err) => {
            return vec![
                crate::graph::note_text::NoteText::new(format!(
                    "snapshot {seq}: its manifest could not be read again to check its two \
                     fixed copies ({err})"
                ))
                .command("check the store", "graphersal store verify <dir>")
                .finish(),
            ];
        }
    };
    let fixed = super::manifest::FIXED_BYTES;
    if bytes.len() < 2 * fixed {
        return Vec::new();
    }
    let head = super::manifest::ManifestFixed::decode(&bytes[..fixed]);
    let tail = super::manifest::ManifestFixed::decode(&bytes[bytes.len() - fixed..]);
    match (head, tail) {
        (Ok(head), Ok(tail)) if head == tail => Vec::new(),
        _ => vec![
            crate::graph::note_text::NoteText::new(format!(
                "snapshot {seq}: one copy of the manifest's fixed part is damaged (the other one \
                 was used); plan a repair"
            ))
            .command("check the store", "graphersal store verify <dir>")
            .command(
                "build a repaired copy in a new directory",
                "graphersal store repair <dir> --to <new_dir>",
            )
            .finish(),
        ],
    }
}

/// The commit hook of a store in maintenance mode: refuses every commit.
struct MaintenanceHook {
    message: String,
    damage: usize,
    path: String,
}

impl crate::graph::CommitHook for MaintenanceHook {
    fn name(&self) -> &str {
        "maintenance"
    }

    fn before_commit(
        &mut self,
        _: &crate::graph::ChangeSet,
    ) -> Result<(), crate::graph::HookError> {
        tracing::debug!("{}", self.message);
        Err(Box::new(PersistError::Maintenance {
            path: self.path.clone(),
            damage: self.damage,
        }))
    }
}

/// The commit hook of a store that holds something critical this version does not know
/// (format spec 16 rule 3): refuses every commit.
struct ReadOnlyHook {
    path: String,
    reason: String,
}

impl crate::graph::CommitHook for ReadOnlyHook {
    fn name(&self) -> &str {
        "read-only"
    }

    fn before_commit(
        &mut self,
        _: &crate::graph::ChangeSet,
    ) -> Result<(), crate::graph::HookError> {
        Err(Box::new(PersistError::ReadOnly {
            path: self.path.clone(),
            reason: self.reason.clone(),
        }))
    }
}

/// The commit hook of a backup opened read-only: refuses every commit.
struct BackupHook {
    path: String,
    commit_seq: u64,
}

impl crate::graph::CommitHook for BackupHook {
    fn name(&self) -> &str {
        "backup"
    }

    fn before_commit(
        &mut self,
        _: &crate::graph::ChangeSet,
    ) -> Result<(), crate::graph::HookError> {
        Err(Box::new(PersistError::IsBackup {
            path: self.path.clone(),
            commit_seq: self.commit_seq,
        }))
    }
}

/// The commit hook of every store opened read-write: refuses every commit once damage found
/// on disk while the store is open froze it (its damage policy `maintenance`).
struct DamageGuard {
    wal: Arc<WalShared>,
    path: String,
}

impl crate::graph::CommitHook for DamageGuard {
    fn name(&self) -> &str {
        "damage"
    }

    fn before_commit(
        &mut self,
        _: &crate::graph::ChangeSet,
    ) -> Result<(), crate::graph::HookError> {
        match self.wal.frozen() {
            Some((found_by, problems)) => Err(Box::new(PersistError::DamageFound {
                path: self.path.clone(),
                found_by,
                problems,
            })),
            None => Ok(()),
        }
    }
}

/// What loading a store's files into its graph produced (the graph holds the state).
struct LoadedFiles {
    /// Every WAL segment of the store, in order.
    segments: Vec<(u64, DirPath)>,
    /// The segments replayed onto the snapshot.
    replay: Vec<(u64, DirPath)>,
    /// The marks read from the replayed WAL.
    marks: Vec<Mark>,
    /// Why the state must not be written by this version (format spec 16 rule 3).
    read_only: Option<String>,
    /// The latest time the loaded files hold ([`RecoveryReport::clock_floor`] and the
    /// snapshot manifest's `created_at`): the floor of the instance clock after the open.
    clock_floor: i64,
}

/// Loads the latest snapshot and replays the WAL after it (format spec 12.1, 12.2) into `graph`
/// (cleared first: its hooks stay), cutting an interrupted last write; fills the load part of
/// `report`.
fn load_latest(
    dir: &DirPath,
    options: &StoreOptions,
    graph_file: &GraphFile,
    report: &mut OpenReport,
    graph: &mut dyn LiveWrite,
) -> Result<LoadedFiles, PersistError> {
    let snapshots = list_snapshots(dir)?;
    let Some((snapshot_seq, snapshot_path)) = snapshots.last().cloned() else {
        return Err(PersistError::NotAStore {
            path: dir.display(),
            reason: "it has no snapshot".into(),
        });
    };
    let mut segments = list_wal(dir)?;
    // The set of segments against GRAPH (format spec 9.8): a missing, emptied or replaced
    // segment is damage, never a silently shorter history.
    let problems = wal_set_problems(&segments, graph_file);
    if let Some((name, reason)) = problems.first() {
        return Err(PersistError::corrupt(
            dir.join(name).display(),
            0,
            reason.clone(),
        ));
    }
    // A last segment shorter than its header, newer than the one GRAPH records as started: a
    // crash while it was being started (its header is written and synced before GRAPH records
    // it and before any record goes into it). It holds nothing.
    if let Some((first, path)) = segments.last().cloned()
        && graph_file.wal_head.is_none_or(|head| first > head)
    {
        let len = path
            .len()
            .map_err(|err| PersistError::io("reading the last WAL segment", err))?;
        if len < super::wal::WAL_HEADER_BYTES as u64 {
            remove_path(&path)
                .map_err(|err| PersistError::io("removing a torn WAL segment", err))?;
            files::sync_dir(&dir.join(WAL_DIR))?;
            report.torn_tail = Some(CutTail {
                segment: first,
                offset: 0,
                bytes: len,
            });
            segments.pop();
        }
    }
    let replay = wal_after(&segments, snapshot_seq).to_vec();
    // A graph schema a newer version wrote is shown as no schema and the store opens read-only
    // (format spec 16): only this load is lenient, never a load whose state is written.
    let newer = super::snapshot::NewerContent::default();
    let mut read = options.read.clone();
    read.newer_schema = Some(newer.clone());
    // A graph that does not fit refuses the open (nothing opened, nothing written; never
    // maintenance mode: `is_damage`).
    read.operation = Some(STORE_OPEN_OPERATION);
    let plan = LoadPlan {
        snapshot: snapshot_path.clone(),
        journals: replay
            .iter()
            .map(|(_, path)| (path.clone(), None))
            .collect(),
        target: RecoveryTarget::Latest,
        read,
        chain: graph_file.chain(),
    };
    let recovered = graph.reload(&plan)?;
    if graph.graph_id() != graph_file.graph_id {
        return Err(PersistError::corrupt(
            snapshot_path.display(),
            16,
            "the snapshot and the WAL end in another lineage than the store's GRAPH file",
        ));
    }
    // A clean close recorded its last commit: the files must still hold it.
    if graph_file.clean
        && let Some(closed_at) = graph_file.closed_at
        && recovered.commit_seq < closed_at
    {
        return Err(PersistError::corrupt(
            dir.join(WAL_DIR).display(),
            0,
            format!(
                "the store was closed cleanly at commit {closed_at}, but its files end at commit \
                 {}: the WAL after it is lost",
                recovered.commit_seq
            ),
        ));
    }
    report.snapshot_commit_seq = recovered.snapshot_commit_seq;
    report.commit_seq = recovered.commit_seq;
    report.commits_replayed = recovered.commits_replayed;
    // Something critical this version does not know (format spec 16 rule 3): read-only, so
    // nothing is written from here on, not even the torn-tail cut.
    // The manifest was read by the load just now: a failure here is a real one (an I/O error,
    // or damage that opens the store in maintenance mode), never "nothing critical".
    let manifest = read_manifest(&snapshot_path)?.1;
    let read_only = match graph.critical_definition()?.or_else(|| newer.first()) {
        Some(reason) => Some(reason),
        None => manifest.critical_segment_reason(),
    };
    let clock_floor = recovered.clock_floor.max(manifest.fixed.created_at);
    if read_only.is_some() {
        return Ok(LoadedFiles {
            segments,
            replay,
            marks: recovered.marks,
            read_only,
            clock_floor,
        });
    }
    if let Some(torn) = recovered.torn_tail
        && let Some((first, path)) = replay.get(torn.journal)
    {
        path.truncate(torn.offset)
            .map_err(|err| PersistError::io("cutting the torn WAL tail", err))?;
        report.torn_tail = Some(CutTail {
            segment: *first,
            offset: torn.offset,
            bytes: torn.bytes,
        });
    }
    Ok(LoadedFiles {
        segments,
        replay,
        marks: recovered.marks,
        read_only: None,
        clock_floor,
    })
}

/// The derived `marks` file, completed with marks whose WAL record is durable but whose file
/// append was interrupted (rebuilt from the WAL when missing or damaged).
fn sync_marks(
    dir: &DirPath,
    loaded: &LoadedFiles,
    options: &StoreOptions,
    report: &mut OpenReport,
) -> Result<Vec<Mark>, PersistError> {
    let max_depth = options.read.max_value_depth();
    let mut marks = match read_marks(dir)? {
        Some(marks) => marks,
        None => {
            report.marks_rebuilt = true;
            let marks = scan_marks(&loaded.segments, max_depth);
            write_marks(dir, &marks)?;
            marks
        }
    };
    for mark in &loaded.marks {
        if !marks.iter().any(|m| m.name() == mark.name()) {
            append_mark(dir, mark)
                .map_err(|err| PersistError::io("writing the marks file", err))?;
            marks.push(mark.clone());
        }
    }
    Ok(marks)
}

/// Writes `blob.damaged` for `blob` into `journal` with its referrers and the recommendation.
fn report_blob_damage_to(
    journal: &crate::graph::system_journal::SystemJournal,
    blob: &crate::value::BlobRef,
    fault: blobs::BlobFault,
    found_by: &str,
    referrers: &[String],
) {
    let name = blobs::blob_name(blob);
    let mut event = Event::new(format!(
        "the blob {name} is {} ({found_by})",
        match fault {
            blobs::BlobFault::Missing => "missing",
            _ => "damaged",
        }
    ))
    .field("hash", blob.hash_hex())
    .count("length", blob.length())
    .field("failure", fault.name())
    .field("found_by", found_by);
    if !referrers.is_empty() {
        event = event.field(
            "referrers",
            crate::value::ElementProperty::Array(
                referrers
                    .iter()
                    .map(|r| crate::value::ElementProperty::from(r.as_str()))
                    .collect(),
            ),
        );
    }
    journal.emit(
        &catalogue::BLOB_DAMAGED,
        event.field(
            "recommendation",
            crate::graph::note_text::NoteText::new(format!(
                "copy {name} back from a backup, a ZIP backup, a .gsnap or another copy of the \
                 store (the same hash is the same bytes), or write the content again"
            ))
            .command(
                "with the store closed: copy the blob back",
                "graphersal store restore-blobs <dir> --from <backup>",
            )
            .command("list every blob problem", "graphersal store verify <dir>")
            .finish(),
        ),
    );
}

/// The derived blob ledger (format spec 10.1) made consistent with the WAL at an open: rebuilt
/// from the WAL when it is damaged, or missing while the store holds blobs (a store without
/// blobs needs none); after a crash (`clean` false) completed with the frames of the replayed
/// commits whose append was interrupted, and without frames of the current lineage beyond the
/// recovered end (commits lost with a torn tail). A rebuild is a warning, never damage.
fn sync_ledger(
    dir: &DirPath,
    loaded: &LoadedFiles,
    (graph_id, end): (u128, u64),
    clean: bool,
    report: &mut OpenReport,
) -> Result<(), PersistError> {
    let rebuild = |reason: &str, report: &mut OpenReport| -> Result<(), PersistError> {
        let frames = blobs::scan_frames(&loaded.segments);
        blobs::write_ledger(dir, &frames)?;
        // A store that never had a ledger (made before 0.5, or from a packed snapshot) and
        // whose WAL references no blob gets an empty one without a word.
        if reason == "damaged" || !frames.is_empty() {
            report.warnings.push(format!(
                "the blob ledger was {reason} and was rebuilt from the WAL ({} frames)",
                frames.len()
            ));
        }
        Ok(())
    };
    match blobs::read_ledger(dir)? {
        None if dir.join(blobs::LEDGER_FILE).exists() => rebuild("damaged", report),
        None => {
            let no_blobs = blobs::list_blobs(dir)
                .map_err(|err| PersistError::io("listing the blobs", err))?
                .blobs
                .is_empty();
            if no_blobs {
                Ok(())
            } else {
                rebuild("missing", report)
            }
        }
        Some(_) if clean => Ok(()),
        Some(mut frames) => {
            let before = frames.len();
            frames.retain(|f| f.graph_id != graph_id || f.commit_seq <= end);
            let dropped = frames.len() != before;
            let added = blobs::merge_frames(&mut frames, blobs::scan_frames(&loaded.replay));
            if dropped || added {
                blobs::write_ledger(dir, &frames)?;
            }
            Ok(())
        }
    }
}

/// Puts a new journal for `graph` into the Store's journal cell (the old one, if any, is
/// dropped): it continues the last WAL segment of the graph's lineage, or starts one, and
/// publishes its durable end through `durable`. The graph's journal slot is attached once, at
/// the open ([`LiveWrite::attach_journal`] of [`JournalCell::slot`]).
#[allow(clippy::too_many_arguments)]
fn attach_journal(
    dir: &DirPath,
    graph: &mut dyn LiveWrite,
    cell: &JournalCell,
    options: &StoreOptions,
    wal: &Arc<WalShared>,
    graph_file: &Arc<Mutex<GraphFile>>,
    segments: &[(u64, DirPath)],
    replay: &[(u64, DirPath)],
    marks: &[Mark],
    durable: DurableEnd,
) -> Result<DurableEnd, PersistError> {
    let since: u64 = replay
        .iter()
        .filter_map(|(_, path)| path.len().ok())
        .map(|len| len.saturating_sub(super::wal::WAL_HEADER_BYTES as u64))
        .sum();
    wal.since_checkpoint.store(since, Ordering::Release);
    let (journal, durable) = new_journal(
        dir,
        (graph.graph_id(), graph.last_commit_seq()?),
        options,
        wal,
        graph_file,
        segments,
        marks,
        durable,
    )?;
    cell.set(Some(journal));
    Ok(durable)
}

/// A journal continuing the last WAL segment of the lineage `graph_id` after commit
/// `last_commit_seq`, or starting a new segment (one of an older file format version is never
/// continued), with the Store's segment rotation, refused-record cut and ledger frames
/// (`StoreWalFiles`); used by an open and by a closed-store catalog commit.
#[allow(clippy::too_many_arguments)]
pub(super) fn new_journal(
    dir: &DirPath,
    (graph_id, last_commit_seq): (u128, u64),
    options: &StoreOptions,
    wal: &Arc<WalShared>,
    graph_file: &Arc<Mutex<GraphFile>>,
    segments: &[(u64, DirPath)],
    marks: &[Mark],
    durable: DurableEnd,
) -> Result<(Journal<WalWriter>, DurableEnd), PersistError> {
    let next =
        last_commit_seq
            .checked_add(1)
            .ok_or(crate::error::GraphError::SequenceOverflow {
                sequence: crate::error::COMMIT_SEQUENCE,
            })?;
    let last_lineage = match segments.last() {
        Some((_, path)) => segment_lineage(path)?,
        None => None,
    };
    // A segment of an older file format version (a store upgraded from it, format spec 15.1)
    // is never continued: a record of the current version, which may hold value tags that
    // version does not have, goes into a new segment of the current version (17, writers).
    let continue_last = match segments.last() {
        Some((first, path)) if last_lineage == Some((graph_id, super::codec::FORMAT_VERSION)) => {
            let len = path
                .len()
                .map_err(|err| PersistError::io("opening the last WAL segment", err))?;
            Some((*first, path.clone(), len))
        }
        Some((first, path)) if last_lineage.is_some_and(|(id, _)| id == graph_id) => {
            let len = path
                .len()
                .map_err(|err| PersistError::io("opening the last WAL segment", err))?;
            if *first == next {
                // It holds no commit (it starts at the next commit), but it may hold mark and
                // checkpoint records: a checkpoint rotates into a segment named by the next
                // commit and writes its record there. It is replaced whole, atomically, by a
                // header of the current version under the same name followed by those records
                // (their frames do not depend on the format version); a torn tail after them
                // is cut, as a recovery cuts it.
                let records = carried_records(path, len, next)?;
                let header = super::wal::WalHeader {
                    graph_id,
                    first_commit_seq: next,
                    created_at: crate::graph::undo::now_micros(),
                };
                let mut bytes = header.encode();
                bytes.extend_from_slice(&records);
                path.write_atomic(&bytes)
                    .map_err(|err| PersistError::io("starting a WAL segment", err))?;
                Some((*first, path.clone(), bytes.len() as u64))
            } else {
                None
            }
        }
        _ => None,
    };
    let (file, segment, offset) = match continue_last {
        Some((first, path, len)) => {
            // Written to GRAPH with the open's next write of it.
            if let Ok(mut file) = graph_file.lock() {
                file.wal_head = Some(first);
            }
            (
                open_segment_at(&path, len)
                    .map_err(|err| PersistError::io("opening the last WAL segment", err))?,
                first,
                len,
            )
        }
        None => {
            let file = create_segment(dir, graph_id, next)
                .map_err(|err| PersistError::io("starting a WAL segment", err))?;
            record_wal_head(dir, graph_file, next);
            (file, next, super::wal::WAL_HEADER_BYTES as u64)
        }
    };
    let files = StoreWalFiles {
        dir: dir.clone(),
        graph_id,
        segment_bytes: options.wal_segment_bytes,
        current: segment,
        shared: wal.clone(),
        broken: false,
        graph_file: graph_file.clone(),
        faults: options.faults.clone(),
    };
    let faults = options.faults.clone();
    let (journal, durable) = Journal::new(WalWriter { file }, options.durability)
        .with_sync(move |writer: &mut WalWriter| {
            if let Some(faults) = &faults {
                faults.sync()?;
            }
            writer.file.sync()
        })
        .with_codec(options.codec)
        .with_commit_part_bytes(options.commit_part_bytes)
        .with_known_marks(marks.iter().map(|m| m.name().to_string()))
        .with_files(Box::new(files))
        .with_durable_end(durable)
        .continuing(last_commit_seq, segment, offset);
    Ok((journal, durable))
}

/// How much of WAL segment `first` is valid given a recorded cut of a refused record.
pub(super) fn cut_limit(cut: Option<(u64, u64)>, first: u64) -> Option<u64> {
    match cut {
        Some((segment, offset)) if segment == first => Some(offset),
        _ => None,
    }
}

/// Leaves out the WAL segments after a recorded cut (they can only hold refused bytes).
pub(super) fn drop_refused_segments(segments: &mut Vec<(u64, DirPath)>, cut: Option<(u64, u64)>) {
    if let Some((segment, _)) = cut {
        segments.retain(|(first, _)| *first <= segment);
    }
}

/// Cuts a refused record that could not be cut when it was refused (format spec 9.7): the
/// segment back to the recorded offset, later segments removed.
fn apply_wal_cut(
    dir: &DirPath,
    (segment, offset): (u64, u64),
) -> Result<Option<CutTail>, PersistError> {
    let mut cut = None;
    for (first, path) in list_wal(dir)? {
        if first == segment {
            let len = path
                .len()
                .map_err(|err| PersistError::io("reading a WAL segment", err))?;
            if len > offset {
                path.truncate(offset)
                    .map_err(|err| PersistError::io("cutting a refused WAL record", err))?;
                cut = Some(CutTail {
                    segment,
                    offset,
                    bytes: len - offset,
                });
            }
        } else if first > segment {
            remove_path(&path)
                .map_err(|err| PersistError::io("removing a refused WAL segment", err))?;
        }
    }
    files::sync_dir(&dir.join(WAL_DIR))?;
    Ok(cut)
}

/// Copies the tree below `at` (a name of `from`) into `to` ([`Store::convert`], an upgrade into
/// a copy): directories first, files with their bytes (synced); `GRAPH` and `GRAPH.copy` are
/// collected for last, the locks and temporary files are left out. `same_store`: the copy is
/// the same store (an upgrade), so it keeps the workload statistics `WORKLOAD`; a conversion
/// (another store) leaves them out (format spec 4.4: instance data).
fn copy_tree(
    from: &DirPath,
    to: &DirPath,
    at: &DirPath,
    same_store: bool,
    copied: &mut (usize, u64),
    graph_files: &mut Vec<String>,
) -> Result<(), PersistError> {
    let io = |err| PersistError::io("copying the store", err);
    let relative = at.relative_to(from);
    to.join(&relative).create_dir_all().map_err(io)?;
    let mut entries = at.list().map_err(io)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, kind) in entries {
        let source = at.join(&name);
        let path = source.relative_to(from);
        if kind == files::EntryKind::Dir {
            if !name.starts_with(TMP_PREFIX) {
                copy_tree(from, to, &source, same_store, copied, graph_files)?;
            }
            continue;
        }
        if relative.is_empty() {
            match name.as_str() {
                files::GRAPH_FILE | files::GRAPH_COPY => {
                    graph_files.push(name);
                    continue;
                }
                // Instance-local (format spec 4.7): never copied.
                "LOCK" | "BACKUP" | system_journal::INSTANCE_FILE => continue,
                workload::WORKLOAD_FILE if !same_store => continue,
                // The record of verified files (format spec 4.8): a copy is a new file set,
                // verified from scratch (an upgraded copy too: its files are rewritten).
                verified::VERIFIED_FILE => continue,
                _ if name.ends_with(".tmp") => continue,
                _ => {}
            }
        }
        // A blob being written (format spec 4.6) is never copied.
        if relative == blobs::BLOBS_DIR && name.starts_with(TMP_PREFIX) {
            continue;
        }
        let len = source.len().map_err(io)?;
        let mut out = to.join(&path).create(true).map_err(io)?;
        maintenance::copy_exact(&source, len, &mut out)?;
        out.sync().map_err(io)?;
        copied.0 += 1;
        copied.1 += len;
    }
    files::sync_dir(&to.join(&relative))
}

/// The system journal of the store in `dir` (`writable`: written to its files; otherwise its
/// stored records are readable and new ones stay in memory), on the graph's instance clock.
fn open_system_journal(
    dir: &DirPath,
    options: &StoreOptions,
    graph: &Arc<dyn StoreGraph>,
    writable: bool,
) -> Arc<crate::graph::system_journal::SystemJournal> {
    system_journal::open_journal(system_journal::OpenJournal {
        dir,
        clock: graph.clock(),
        writable,
        instance_name: options.instance_name.as_deref(),
        segment_bytes: options.journal_segment_bytes,
    })
}

impl Shared {
    /// Writes `store.prune_done`.
    /// Writes `blob.collected` when a collection removed blobs.
    fn journal_collected(&self, count: u64, bytes: u64, by: &str) {
        if count == 0 {
            return;
        }
        self.system_journal.emit(
            &catalogue::BLOB_COLLECTED,
            Event::new(format!(
                "{count} unreferenced blob(s) removed ({bytes} bytes) by {by}"
            ))
            .count("count", count)
            .count("bytes", bytes)
            .field("by", by),
        );
    }

    /// Removes the blobs no retained history references after an attic removal or a rollback
    /// `delete` (format spec 12.5); a failure is logged (the next prune collects them).
    fn collect_blobs(&self, by: &str) {
        if !self.dir.join(blobs::BLOBS_DIR).exists() {
            return;
        }
        let chain = match read_graph_file(&self.dir) {
            Ok(read) => read.file.chain(),
            Err(err) => {
                tracing::warn!("blob collection after {by} skipped: {err}");
                return;
            }
        };
        let _ledger = self
            .wal
            .ledger_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stale = self.wal.ledger_stale.load(Ordering::Acquire);
        match blobs::collect(&self.dir, &chain, stale, Some(&self.blob_gate)) {
            Ok(collected) => self.journal_collected(collected.count, collected.bytes, by),
            Err(err) => {
                tracing::warn!("blob collection after {by} failed (the next prune collects): {err}")
            }
        }
    }

    fn journal_pruned(&self, report: &PruneReport, bytes: u64) {
        self.system_journal.emit(
            &catalogue::PRUNE_DONE,
            Event::new(format!(
                "pruned: {} snapshot(s) and {} WAL segment(s) removed, history kept from commit {}",
                report.snapshots_removed.len(),
                report.segments_removed.len(),
                report.kept_from
            ))
            .count("up_to", report.kept_from)
            .count("snapshots_removed", report.snapshots_removed.len() as u64)
            .count("segments_removed", report.segments_removed.len() as u64)
            .count("bytes", bytes)
            .count("marks_unreachable", report.marks_unreachable.len() as u64),
        );
    }

    /// Writes `index.unique_duplicates` for every unique property index the open left
    /// unserved because its data holds repeated values (the open never fails for it).
    fn journal_unique_duplicates(&self) {
        let problems = match self.graph.read().unique_index_problems() {
            Ok(problems) => problems,
            Err(err) => {
                tracing::warn!("listing the unique indexes after the open failed: {err}");
                return;
            }
        };
        for (name, index, report) in problems {
            let query = crate::error::unique_duplicates_query(
                index.element(),
                index.label(),
                index.key(),
                index.transform().map(|t| t.as_str()),
            );
            self.system_journal.emit(
                &catalogue::INDEX_UNIQUE_DUPLICATES,
                Event::new(format!(
                    "the unique index '{name}' is not served: {} value(s) of '{}' repeat",
                    report.total,
                    index.key()
                ))
                .field("name", name.as_str())
                .field("key", index.key())
                .count("repeated", report.total)
                .field("values", report.summary())
                .field(
                    "recommendation",
                    format!(
                        "list the repeats with {query}, give them other values, then \
                         g.drop_index(\"{name}\") and create the index again"
                    ),
                ),
            );
        }
    }

    /// Writes `store.opened` (and `store.recovered` when the open repaired traces of a crash or
    /// of an interrupted operation).
    fn journal_opened(&self, report: &OpenReport, started: web_time::Instant, read_only: bool) {
        for warning in &report.warnings {
            if let Some(rest) = warning.strip_prefix("the blob ledger was ") {
                let reason = rest.split_whitespace().next().unwrap_or("missing");
                let frames = rest
                    .rsplit_once('(')
                    .and_then(|(_, n)| n.split_whitespace().next())
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or(0);
                self.system_journal.emit(
                    &catalogue::LEDGER_REBUILT,
                    Event::new(warning.clone())
                        .count("frames", frames)
                        .field("reason", reason),
                );
            }
        }
        let torn = report.torn_tail.map_or(0, |cut| cut.bytes);
        if torn > 0
            || report.intent_completed.is_some()
            || report.tmp_removed > 0
            || report.refused_cut.is_some()
        {
            self.system_journal.emit(
                &catalogue::STORE_RECOVERED,
                Event::new("the open repaired the traces of a crash or an interrupted operation")
                    .count("torn_tail_cut_bytes", torn)
                    .field(
                        "intent_completed",
                        report.intent_completed.clone().unwrap_or_default(),
                    )
                    .count("tmp_removed", report.tmp_removed as u64)
                    .field("wal_cut", report.refused_cut.is_some()),
            );
        }
        self.journal_unique_duplicates();
        let load_ms = started.elapsed().as_millis() as u64;
        self.system_journal.emit(
            &catalogue::STORE_OPENED,
            Event::new(format!(
                "the store was opened at commit {}{}",
                report.commit_seq,
                if read_only { " (read-only)" } else { "" }
            ))
            .commit(report.commit_seq)
            .count("commit_seq", report.commit_seq)
            .count("replayed", report.commits_replayed)
            .count("load_ms", load_ms)
            .field("read_only", read_only),
        );
    }
}

/// Refuses a newer format version (an older one never decodes: `read_graph_file` refuses it
/// with [`PersistError::OlderFormat`]).
fn guard_version(dir: &DirPath, version: u32) -> Result<(), PersistError> {
    if version > STORE_VERSION {
        return Err(PersistError::UnsupportedVersion {
            location: format!("store {}", dir.display()),
            found: version,
            supported: STORE_VERSION,
        });
    }
    Ok(())
}

/// Completes an interrupted multi-file operation (idempotent steps).
fn complete_intent(dir: &DirPath, intent: &Intent) -> Result<(), PersistError> {
    match intent.op.as_str() {
        "prune" => {
            for relative in &intent.files {
                let path = safe_relative(dir, relative).ok_or_else(|| {
                    PersistError::corrupt(
                        files::INTENT_FILE,
                        0,
                        format!("unsafe path {relative:?}"),
                    )
                })?;
                remove_path(&path).map_err(|err| PersistError::io("completing a prune", err))?;
            }
            files::sync_dir(&dir.join(SNAPSHOTS_DIR))?;
            files::sync_dir(&dir.join(WAL_DIR))?;
        }
        // Both clear the intent themselves, as their last step.
        "rollback" => return rollback::apply_rollback(dir, intent, None),
        "attic_restore" => return rollback::apply_restore(dir, intent, None),
        // Clears the intent itself.
        backup::INCREMENT_OP => return backup::undo_increment(dir, intent),
        // An interrupted migration of a 0.4.0 store's models (format spec 11.1, 15.1): its
        // `GRAPH` is of this version already; completed idempotently, clears the intent.
        migrate_models::UPGRADE_MODELS_OP => {
            let file = read_graph_file(dir)?.file;
            migrate_models::complete(dir, file, migrate_models::intent_from(intent))?;
            return Ok(());
        }
        // An operation of a newer version: it cannot be completed here, and it is not damage
        // (format spec 16); the store is left as it is.
        other => {
            return Err(PersistError::unsupported_content(
                files::INTENT_FILE,
                0,
                format!(
                    "an interrupted operation {other:?} this version does not know (written by \
                     a newer Graphersal?); complete it with that version"
                ),
            ));
        }
    }
    Intent::clear(dir)
}

/// Removes `snapshots/tmp-*` and stray `*.tmp` files; returns how many.
fn remove_tmp(dir: &DirPath) -> Result<usize, PersistError> {
    let mut removed = 0;
    let snapshots_dir = dir.join(SNAPSHOTS_DIR);
    let snapshots = snapshots_dir
        .list()
        .map_err(|err| PersistError::io("listing snapshots", err))?;
    for (name, _) in snapshots {
        if name.starts_with(TMP_PREFIX) {
            remove_path(&snapshots_dir.join(&name))
                .map_err(|err| PersistError::io("removing a temporary snapshot", err))?;
            removed += 1;
        }
    }
    let root = dir
        .list()
        .map_err(|err| PersistError::io("listing the store", err))?;
    for (name, kind) in root {
        if name.ends_with(".tmp") && kind == files::EntryKind::File {
            remove_path(&dir.join(&name))
                .map_err(|err| PersistError::io("removing a temporary file", err))?;
            removed += 1;
        }
    }
    removed += rollback::remove_interrupted(dir);
    removed += models::remove_tmp(dir);
    removed += blobs::remove_tmp(dir);
    // `journal/tmp-*` (format spec 4.7).
    let journal = dir.join(system_journal::JOURNAL_DIR);
    if let Ok(entries) = journal.list() {
        for (name, _) in entries {
            if name.starts_with(TMP_PREFIX) && remove_path(&journal.join(&name)).is_ok() {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        files::sync_dir(&dir.join(SNAPSHOTS_DIR))?;
        files::sync_dir(dir)?;
    }
    Ok(removed)
}

/// The lineage id in a WAL segment's header (`None`: no valid header). A failed read is an
/// error, never "another lineage": the caller would otherwise start a new segment over it and
/// report that follow-on failure instead of the read error.
/// With the lineage, the file format version of the header (format spec 9.1, 15).
/// The record bytes (after the header) of a WAL segment of an older format version that starts
/// at commit `next`, the next commit of its lineage, for [`new_journal`]: its whole mark and
/// checkpoint records, without a torn tail. A commit record in it is damage (the commit it
/// holds is not committed yet: the store's state ends before it).
fn carried_records(path: &DirPath, len: u64, next: u64) -> Result<Vec<u8>, PersistError> {
    let start = super::wal::WAL_HEADER_BYTES as u64;
    if len <= start {
        return Ok(Vec::new());
    }
    let source = open_segment_reader(path, Some(len))?;
    let mut reader =
        super::wal::JournalReader::open(source, 0, crate::value::depth::DEFAULT_MAX_VALUE_DEPTH)
            .map_err(|err| relocated(err, path))?;
    let not_committed = |at: u64| {
        PersistError::corrupt(
            path.display(),
            at,
            format!("it starts at commit {next}, which is not committed yet"),
        )
    };
    loop {
        let at = reader.offset();
        match reader.next_record() {
            Ok(None) => break,
            Ok(Some((_, _, super::wal::JournalRecord::Mark(_))))
            | Ok(Some((_, _, super::wal::JournalRecord::Checkpoint { .. }))) => {}
            Ok(Some((_, _, super::wal::JournalRecord::Commit(_))))
            | Err(PersistError::UnsupportedContent { .. }) => return Err(not_committed(at)),
            Err(err) => return Err(relocated(err, path)),
        }
    }
    let end = reader.offset();
    let keep = usize::try_from(end - start).map_err(|_| not_committed(start))?;
    path.read_range(start, keep)
        .map_err(|err| PersistError::io("reading the last WAL segment", err))
}

/// A reader's [`PersistError::Corrupt`] (which names `journal 0`) naming the segment `path`.
fn relocated(err: PersistError, path: &DirPath) -> PersistError {
    match err {
        PersistError::Corrupt { offset, reason, .. } => {
            PersistError::corrupt(path.display(), offset, reason)
        }
        other => other,
    }
}

fn segment_lineage(path: &DirPath) -> Result<Option<(u128, u32)>, PersistError> {
    let source = open_segment_reader(path, Some(super::wal::WAL_HEADER_BYTES as u64))?;
    match super::wal::JournalReader::open(source, 0, 1) {
        Ok(reader) => Ok(Some((reader.graph_id(), reader.format_version()))),
        Err(err @ PersistError::Io { .. }) => Err(err),
        Err(_) => Ok(None),
    }
}

fn list_snapshot_infos(dir: &DirPath) -> Result<Vec<SnapshotInfo>, PersistError> {
    list_snapshots(dir)?
        .iter()
        .map(|(_, path)| read_listing(path))
        .collect()
}

/// The marks a target can reach (format spec 10): the `marks` file (a WAL scan when it is
/// missing) without the marks before the oldest snapshot, whose history a prune removed.
fn list_marks(dir: &DirPath) -> Result<Vec<Mark>, PersistError> {
    reachable_marks(dir, all_marks(dir)?)
}

/// The marks a target can reach at or before `up_to`, for the reports of a fork or repair that
/// does not carry them. A fork computes them before it writes anything and fails when they
/// cannot be read; a repair (of a damaged store) reports the failure in
/// [`RepairReport::marks_unreadable`] instead.
fn marks_up_to(dir: &DirPath, up_to: u64) -> Result<Vec<Mark>, PersistError> {
    let mut marks = list_marks(dir)?;
    marks.retain(|mark| mark.commit_seq() <= up_to);
    Ok(marks)
}

/// The guard of `lock`, or [`StoreFailure::LockPoisoned`] naming `operation` when a thread
/// panicked while it held it (what it guards may be half-changed: never answered as a value).
fn poisoned_or<'a, T>(
    lock: &'a Mutex<T>,
    operation: &'static str,
) -> Result<std::sync::MutexGuard<'a, T>, PersistError> {
    lock.lock().map_err(|_| {
        PersistError::store(
            operation,
            StoreFailure::LockPoisoned,
            "a store lock is poisoned: a thread panicked while it held it",
        )
    })
}

/// Every mark of the `marks` file (a WAL scan when it is missing), reachable or not.
fn all_marks(dir: &DirPath) -> Result<Vec<Mark>, PersistError> {
    Ok(match read_marks(dir)? {
        Some(marks) => marks,
        None => scan_marks(
            &list_wal(dir)?,
            crate::value::depth::DEFAULT_MAX_VALUE_DEPTH,
        ),
    })
}

/// How far [`info_of`] counts the store's blobs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BlobCount {
    /// Names and lengths, and which of them no retained history references
    /// ([`BlobUsage::unreferenced`](blobs::BlobUsage::unreferenced); may read the attic entries' WAL).
    Unreferenced,
    /// Names and lengths only ([`Store::quick_info`]).
    Listing,
}

fn info_of(
    dir: &DirPath,
    file: &GraphFile,
    blobs: BlobCount,
    attic: Option<&blobs::AtticBlobs>,
) -> Result<StoreInfo, PersistError> {
    // The 0.4.0 model directories (`models/`, migrated by the upgrade) must be readable: an
    // unreadable one fails the info, never an empty answer.
    models::model_ids(dir)?;
    let segments = list_wal(dir)?;
    let wal_bytes = segments
        .iter()
        .filter_map(|(_, path)| path.len().ok())
        .sum();
    Ok(StoreInfo {
        location: dir.display(),
        format_version: file.version,
        graph_id: file.graph_id,
        lineage: file.lineage.clone(),
        created_at: file.created_at,
        chunk_bytes: file.chunk_bytes,
        commit_seq: 0,
        last_commit_at: 0,
        durable: None,
        snapshots: list_snapshot_infos(dir)?,
        marks: list_marks(dir)?,
        wal_segments: segments.len(),
        wal_bytes,
        clean: file.clean,
        attic: rollback::attic_list(dir)?,
        snapshot_bytes: rollback::tree_bytes(&dir.join(SNAPSHOTS_DIR)),
        backup: file.backup,
        space: dir
            .store_dir()
            .space_usage()
            .map_err(|err| PersistError::io("reading the space usage of the store", err))?,
        definitions: 0,
        definitions_by_kind: Default::default(),
        damage_policy: file.damage_policy,
        store_id: file.store_id,
        damage_found: Vec::new(),
        frozen_by_damage: false,
        stopped: None,
        models: Vec::new(),
        default_model: None,
        schema_models: Vec::new(),
        blobs: match blobs {
            BlobCount::Unreferenced => blobs::usage(dir, &file.chain(), attic)?,
            BlobCount::Listing => blobs::listing_usage(dir)?,
        },
        layer_base: layer_base_in(dir)?,
    })
}

/// The base the newest snapshot of the store in `dir` names when it is a layer snapshot
/// (format spec 7.5: a layer store); `None` for a plain store or one without a snapshot.
pub(super) fn layer_base_in(dir: &DirPath) -> Result<Option<crate::graph::BaseRef>, PersistError> {
    use super::manifest::{FIXED_BYTES, ManifestFixed};
    let Some((_, path)) = list_snapshots(dir)?.pop() else {
        return Ok(None);
    };
    // Only a manifest of file format version 5 is a layer manifest: the fixed part tells (the
    // tail copy when the head is damaged); a plain store reads nothing more, and a damaged
    // manifest is left to the operations that load it.
    let file = path.join(snapshot_dir::MANIFEST_FILE);
    let version = |at: u64| {
        file.read_range(at, FIXED_BYTES)
            .ok()
            .and_then(|bytes| ManifestFixed::decode(&bytes).ok())
            .map(|fixed| fixed.version.0)
    };
    let tail = file
        .len()
        .ok()
        .and_then(|len| len.checked_sub(FIXED_BYTES as u64));
    let layer = version(0)
        .or_else(|| tail.and_then(version))
        .is_some_and(|v| v == super::codec::LAYER_FORMAT_VERSION);
    if !layer {
        return Ok(None);
    }
    super::layer::layer_row(&read_manifest(&path)?.1.segments)
}

/// What an export of an open store's latest state reads: its `GRAPH`, its durable end (the WAL
/// is read up to it, never beyond) and its options.
struct LiveExport<'a> {
    graph_file: GraphFile,
    durable: DurablePosition,
    options: &'a StoreOptions,
}

/// Writes the packed snapshot of the store in `dir` (format spec 8): at `commit_seq`, the stored
/// snapshot there, copied; `None`, the latest state, which is the newest snapshot copied when no
/// commit follows it, else that snapshot with the commits of the WAL after it merged in
/// ([`merge::merge_packed`]; `live` for an open store, else its files are read as a closed
/// store's). A layer store whose WAL holds commits after its newest snapshot is refused: they
/// are merged only over its base.
fn export_packed_from(
    dir: &DirPath,
    commit_seq: Option<u64>,
    mut writer: impl std::io::Write,
    models: ModelCopy,
    live: Option<LiveExport<'_>>,
) -> Result<SnapshotInfo, PersistError> {
    if commit_seq.is_none() {
        let defaults = StoreOptions::new();
        let (graph_file, durable, options) = match live {
            Some(live) => (live.graph_file, Some(live.durable), live.options),
            None => (read_graph_file(dir)?.file, None, &defaults),
        };
        let write = checkpoint_write_options(options, graph_file.chunk_bytes, "");
        let request = merge::MergeRequest {
            dir,
            graph_file: &graph_file,
            durable,
            write: &write,
            read: &options.read,
            max_wal_bytes: u64::MAX,
        };
        let mut extras = |manifest: &super::manifest::Manifest| match models {
            ModelCopy::Include => {
                let mut files = models::packed_files(dir)?.0;
                files.extend(blobs::packed_files_of(dir, &manifest.blobs)?);
                Ok(files)
            }
            ModelCopy::Exclude => Ok(Vec::new()),
        };
        match merge::merge_packed(&request, &mut writer, &mut extras)? {
            merge::PackedMerge::Written(info) => return Ok(*info),
            // The newest snapshot is the latest state: copied below (no snapshot: refused there).
            merge::PackedMerge::Current | merge::PackedMerge::NoBase => {}
            merge::PackedMerge::Layer { commits } => {
                return Err(PersistError::store(
                    "export the snapshot",
                    StoreFailure::LayerStore,
                    format!(
                        "the layer store {} holds {commits} commit(s) after its newest snapshot, \
                         which are merged only over its base: write a checkpoint over the base \
                         first (Store::checkpoint_layer_dir, `graphersal store checkpoint <dir> \
                         --base <source>`) and export again, or write the whole graph without \
                         its base (`graphersal store materialize`)",
                        dir.display()
                    ),
                ));
            }
        }
    }
    let snapshots = list_snapshots(dir)?;
    let found = match commit_seq {
        None => snapshots.last(),
        Some(seq) => snapshots.iter().find(|(s, _)| *s == seq),
    };
    let Some((_, path)) = found else {
        return Err(PersistError::store(
            "export the snapshot",
            StoreFailure::NoSnapshot,
            match commit_seq {
                Some(seq) => format!("the store has no snapshot at commit {seq}"),
                None => "the store has no snapshot".into(),
            },
        ));
    };
    // A layer snapshot (format spec 7.5) never carries model blobs: they stay with the base.
    let layer = read_listing(path)?.layer_base.is_some();
    let model_files = match models {
        ModelCopy::Include if !layer => {
            let mut files = models::packed_files(dir)?.0;
            files.extend(blobs::packed_files(dir, path)?);
            files
        }
        ModelCopy::Include | ModelCopy::Exclude => Vec::new(),
    };
    let mut reader = DirSnapshotReader::open_with_models(path, model_files)?;
    std::io::copy(&mut reader, &mut writer)
        .map_err(|err| PersistError::io("exporting a packed snapshot", err))?;
    writer
        .flush()
        .map_err(|err| PersistError::io("exporting a packed snapshot", err))?;
    read_listing(path)
}

impl Store {
    /// [`Store::export_packed`] of the store in `dir`, without a lock. Its latest state is what
    /// its files hold: a WAL is read to its end (a torn last record ignored, a recorded cut
    /// honoured), also while another process writes it.
    pub fn export_packed_dir(
        dir: impl IntoStoreDir,
        commit_seq: Option<u64>,
        writer: impl std::io::Write,
    ) -> Result<SnapshotInfo, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        // A layer store too (format spec 7.5): its snapshot is a layer snapshot.
        files::refuse_other_version_as(&dir, files::StoreKind::Either)?;
        export_packed_from(&dir, commit_seq, writer, ModelCopy::Include, None)
    }

    /// [`Store::export_packed_with`] of the store in `dir`, without a lock.
    pub fn export_packed_dir_with(
        dir: impl IntoStoreDir,
        commit_seq: Option<u64>,
        writer: impl std::io::Write,
        models: ModelCopy,
    ) -> Result<SnapshotInfo, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        // A layer store too (format spec 7.5): its snapshot is a layer snapshot.
        files::refuse_other_version_as(&dir, files::StoreKind::Either)?;
        export_packed_from(&dir, commit_seq, writer, models, None)
    }

    /// [`Store::models`] of the store in `dir`, without a lock: the models of the latest
    /// state in its files (states by the blobs' lengths: nothing is loaded).
    pub fn models_dir(dir: impl IntoStoreDir) -> Result<Vec<ModelInfo>, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        // A layer store keeps no model (its models are the base's): none listed.
        files::refuse_other_version_as(&dir, files::StoreKind::Any)?;
        read_graph_file(&dir)?;
        if layer_base_in(&dir)?.is_some() {
            return Ok(Vec::new());
        }
        model_catalog::infos_in_files(&dir)
    }

    /// The snapshots of the store in `dir`, without a lock.
    pub fn snapshots_dir(dir: impl IntoStoreDir) -> Result<Vec<SnapshotInfo>, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        files::refuse_other_version_as(&dir, files::StoreKind::Any)?;
        list_snapshot_infos(&dir)
    }

    /// The marks of the store in `dir` a target can reach (see [`Store::marks`]), without a
    /// lock.
    pub fn marks_dir(dir: impl IntoStoreDir) -> Result<Vec<Mark>, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        files::refuse_other_version_as(&dir, files::StoreKind::Any)?;
        list_marks(&dir)
    }

    /// Whether `dir` holds a store (a `GRAPH` or `GRAPH.copy` file, or a single-file store of a
    /// newer container version, which every operation then refuses as newer). A missing
    /// directory is `Ok(false)`; a directory or file that cannot be read is
    /// [`PersistError::Io`] (never "not a store").
    pub fn is_store(dir: impl IntoStoreDir) -> Result<bool, PersistError> {
        let dir = DirPath::root(dir.into_store_dir());
        // A single-file store of a newer container version is a store, which this build does
        // not read: the operation refuses it as newer (format spec 15), never "not a store".
        if files::refuse_newer_container(&dir).is_err() {
            return Ok(true);
        }
        let kind = |at: &DirPath| {
            at.try_kind()
                .map_err(|err| PersistError::io("read a store directory", err))
        };
        Ok(kind(&dir)? == Some(files::EntryKind::Dir)
            && (kind(&dir.join(files::GRAPH_FILE))? == Some(files::EntryKind::File)
                || kind(&dir.join(files::GRAPH_COPY))? == Some(files::EntryKind::File)))
    }
}

#[cfg(test)]
mod backup_check_tests;
#[cfg(test)]
mod merge_tests;
#[cfg(test)]
mod tests;

/// Counts definitions per kind, keyed by the kind's display name (`query`, `compression`,
/// `kind <n>`).
pub(crate) fn count_by_kind(
    kinds: impl Iterator<Item = crate::graph::DefinitionKind>,
) -> std::collections::BTreeMap<String, u64> {
    let mut counts = std::collections::BTreeMap::new();
    for kind in kinds {
        *counts.entry(kind.to_string()).or_insert(0) += 1;
    }
    counts
}

/// Leaves out of the salvaged `graph` every catalog definition that references a blob missing
/// or damaged in the store at `from` (a repair with
/// [`RepairOptions::with_drop_damaged_blobs`]): the dropped blobs with their referrers
/// (`kind:name`), and every dropped definition. Refused (nothing written yet) while the schema
/// needs a dropped definition.
#[allow(clippy::type_complexity)]
fn drop_damaged_blobs(
    from: &DirPath,
    graph: &mut TraversalGraph,
) -> Result<(Vec<(crate::value::BlobRef, Vec<String>)>, Vec<String>), PersistError> {
    let mut bad: Vec<(crate::value::BlobRef, Vec<String>)> = Vec::new();
    let mut dropped: Vec<(crate::graph::DefinitionKind, String)> = Vec::new();
    for definition in graph.definitions.iter() {
        let mut refs = Vec::new();
        definition.blob_refs(&mut refs);
        let mut faulty = false;
        for blob in refs {
            let fault = match blobs::check_blob(from, &blob, true) {
                Ok(()) => false,
                Err(blobs::BlobError::Fault(_)) => true,
                Err(blobs::BlobError::Io(err)) => {
                    return Err(PersistError::io("checking a blob", err));
                }
                Err(blobs::BlobError::DoesNotFit(err)) => return Err(PersistError::Graph(err)),
                Err(blobs::BlobError::Unsupported) => false,
            };
            if !fault {
                continue;
            }
            faulty = true;
            let referrer = format!("{}:{}", definition.kind(), definition.name());
            match bad.iter_mut().find(|(b, _)| *b == blob) {
                Some((_, referrers)) => referrers.push(referrer),
                None => bad.push((blob, vec![referrer])),
            }
        }
        if faulty {
            dropped.push((definition.kind(), definition.name().to_string()));
        }
    }
    let schema = crate::graph::GraphStorage::get_schema(&*graph).map_err(PersistError::Graph)?;
    let mut needed = Vec::new();
    for (identity, places) in model_catalog::needed_models(schema.as_ref()) {
        let base = model_catalog::base_identity(&identity);
        if dropped
            .iter()
            .any(|(kind, name)| *kind == crate::graph::DefinitionKind::MODEL && name == base)
        {
            needed.extend(places.into_iter().map(|p| format!("{p} ({base})")));
        }
    }
    if !needed.is_empty() {
        return Err(PersistError::store(
            "repair the store",
            StoreFailure::BlobUnavailable,
            format!(
                "--drop-damaged-blobs would leave out models the schema needs: the vector \
                 properties {} name them. Restore their blobs first (restore-blobs, \
                 Store::restore_blobs_from; the help shows the command), or change the schema so \
                 no property names them; nothing was written",
                needed.join(", ")
            ),
        ));
    }
    for (kind, name) in &dropped {
        graph.definitions.remove(*kind, name);
    }
    Ok((
        bad,
        dropped
            .into_iter()
            .map(|(kind, name)| format!("{kind}:{name}"))
            .collect(),
    ))
}

/// Writes `blob.dropped` for every blob a repair left out into the repaired store's journal.
fn journal_dropped(dir: &DirPath, dropped: &[(crate::value::BlobRef, Vec<String>)]) {
    let clock = crate::graph::CommitClock::new();
    let journal = system_journal::open_journal(system_journal::OpenJournal {
        dir,
        clock: &clock,
        writable: true,
        instance_name: None,
        segment_bytes: system_journal::DEFAULT_JOURNAL_SEGMENT_BYTES,
    });
    for (blob, referrers) in dropped {
        journal.emit(
            &catalogue::BLOB_DROPPED,
            Event::new(format!(
                "the repair left out the missing or damaged blob {} and {}",
                blobs::blob_name(blob),
                referrers.join(", ")
            ))
            .field("hash", blob.hash_hex())
            .field(
                "referrers",
                crate::value::ElementProperty::Array(
                    referrers
                        .iter()
                        .map(|r| crate::value::ElementProperty::from(r.as_str()))
                        .collect(),
                ),
            ),
        );
    }
    journal.detach_writer();
}
