# Verify

`verify` is the store's scrub: it reads every byte the store holds and checks it against the
checksums the store wrote. It decodes no element, so it needs memory for one chunk, never for the
graph, and it runs at the speed of the disk (the checksums are CRC-32C).
It also checks every [embedding model](store_models.md) the store keeps (each file's size and
SHA-256 against the model's manifest, `VerifyReport::models_checked`): a damaged model is a
problem under `models/<id>/`, but it never makes an open store read-only (it is no graph data);
remove it and add it again. On a writable store a verification waits while a rollback or a prune
changes files, and a rollback, an attic change or a prune is refused while it reads.

A **layer store** ([Layered Graphs](../for_developers/layered_graphs.md)) holds only a layer's
changes to a frozen base, so its snapshots load only over that base: `store.verify()` of an open
layer store and `Store::<LayeredGraph>::verify_layer_dir(dir, &base)` also check that every
layer snapshot names the store's base, while `Store::verify_dir` (CLI `store verify`) checks a
layer store without its base: every checksum, every layer file decoded against its manifest row (a
note says the base was not consulted). The model blobs its catalog names are the base's: a note,
not a problem.

```rust,no_run
# use graphersal::persist::{Store, StoreOptions};
let report = Store::verify_dir("data")?;              // or store.verify() on an open store
println!("{} snapshot(s), {} WAL record(s), commits {}..{}",
         report.snapshots_checked, report.records_checked, report.first_commit, report.last_commit);
for problem in &report.problems {
    println!("DAMAGE: {} at {:?}: {}", problem.path, problem.offset, problem.reason);
}
assert!(report.is_ok());
# Ok::<(), Box<dyn std::error::Error>>(())
```

```text
$ graphersal store verify data/
2 snapshot(s), 2 WAL segment(s), 5 record(s), commits 1..3
ok: no damage found
```

It checks:

- both `GRAPH` copies, and the lineage chain;
- every snapshot: the manifest (both copies of its fixed part), `schema.json`, every segment's
  length and checksum, every chunk's checksum against the manifest's chunk index, the footer.
  No element is decoded: a store the engine wrote and closed cannot hold ids out of order or
  wrong counts behind valid checksums; what damages a file (an interrupted write, a flipped
  bit) is what the checksums see;
- every WAL record's checksums, commit continuity (each commit is the previous + 1, along the
  lineage chain), the set of WAL segments against `GRAPH` (a missing, emptied or replaced newest
  segment, a segment whose header does not match its name, a clean close the files do not reach);
- every attic entry: its history can be replayed (its base snapshot, and the WAL after it read
  record by record, on the entry's lineage, commits consecutive), its snapshots verified;
- the `marks` file;
- the [donor rule](store_checkpoints.md#the-donor-rule): a segment file the newest snapshot
  shares with the previous one is a **warning** (`report.without_donor`, also a note), not
  damage: that id range has no independent donor until the next checkpoint copies it.

On damage, the CLI prints every problem and the [damage report](store_damage.md) with the donor
of each damaged item, and exits with **1**:

```text
$ graphersal store verify damaged/
Checked the store damaged/
  snapshots: 2
  WAL segments: 2
  records: 3
  commits: 1..2
DAMAGE: wal/00000000000000000002.wal: Corrupt journal 1 at byte 188: record of commit 3: checksum mismatch
DAMAGE: wal: the store was closed cleanly at commit 3, but its files end at commit 2
2 damaged item(s); readable state: snapshot 1 + WAL at commit 2; a repair LOSES data (see the items without a donor)
  DAMAGE wal/00000000000000000002.wal at byte 188: record checksum mismatch; 83 bytes up to the next valid record; commits from 3 on; no donor: LOST
  ...
Error: 2 problem(s) found
Help: keep the store's files (do not prune); build a repaired copy, restore a backup, or fork a target before the damage
        # build a repaired copy in a new directory
        graphersal store repair damaged/ --to <NEW_DIR>
```

- `verify` takes no lock and changes nothing: run it while a dev server or another program has the
  store open, and on a backup. (`verify_with` on an open writable store also writes its record of
  verified files, below.)
- A normal open checks only what it loads (the latest snapshot, the WAL after it, `GRAPH`);
  `verify` checks everything, including the older snapshots that are the donors of a repair.
  **Run it regularly** (a nightly job, before a prune, after copying a store): it finds damage
  while donors still exist.
- Notes (`note: ...`) are not damage: for example a repaired copy of redundant metadata.
- The dev server's Store menu has **Verify the store**, the playground too (`POST
  /api/v1/store/verify`); Python `store.verify()` returns `{"ok", "problems", "notes"}`.

## The two parts of a verification

A store is verified in two parts, which a host runs one after the other, or beside each other:
`VerifyOptions::with_scope(VerifyScope::Load)` checks what **loading the store needs** (`GRAPH`
and its copy, the set of WAL segments, the newest snapshot with every file it uses, the WAL
records after it, the clean-close position); `VerifyScope::Rest` checks everything else (the
older snapshots, the WAL before the newest snapshot, the attic, the blobs and models, the system
journal, the donor rule, the holders). `VerifyScope::All` is the default and what `verify()` does.
Damage is found by the part that holds the file, and by `All`; a store whose `Load` verification
found no problem opens, and a server serves it without waiting for `Rest`. Opening a store is
independent of verifying it: neither starts the other.

```rust,no_run
# use graphersal::persist::{Store, VerifyOptions, VerifyScope};
let load = Store::verify_dir_with("data", &VerifyOptions::new().with_scope(VerifyScope::Load))?;
if load.is_ok() {
    // load the database now, then:
    let rest = Store::verify_dir_with("data", &VerifyOptions::new().with_scope(VerifyScope::Rest))?;
    assert!(rest.is_ok());
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

A run of one part leaves the record of verified files (below) with what the other part recorded.
The `marks` file is checked by both parts.

## Cancelling a verification

A verification of a large store reads every byte and may take long. `Store::verify_with` (and
`Store::verify_dir_with` for a closed directory) take `VerifyOptions`; with a
[`CancelToken`](../users_guide/resource_limits.md) the verification checks it between files,
between the chunks of a snapshot, between WAL records and between blobs. Once it is cancelled the
call returns promptly with `PersistError::Store` of cause `StoreFailure::Cancelled` (code
`CANCELLED`): it reports nothing (no damage, no journal record), and the store is unchanged but
for its record of verified files, which keeps only what was read whole. A server that stops
cancels its background verification instead of abandoning the thread.

```rust,no_run
# use graphersal::persist::{Store, StoreOptions, VerifyOptions};
# use graphersal::exec::CancelToken;
let store = Store::open("data", StoreOptions::new())?;
let token = CancelToken::new();
let options = VerifyOptions::new().with_cancel(token.clone());
// another thread: token.cancel();
match store.verify_with(&options) {
    Ok(report) => println!("{} problem(s)", report.problems.len()),
    Err(err) => println!("stopped: {err}"),
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

`store.verify()` stays as it was: a full verification that cannot be cancelled and neither reads
nor writes the record.

## Incremental verification

A store's files are immutable once written: a snapshot's files, a WAL segment that is not the
newest, a blob. Reading them all again after every unclean shutdown is wasted work, so
`VerifyOptions::with_incremental(true)` skips what an earlier successful verification of the same
store already read whole:

- a snapshot (its manifest, `schema.json` and every segment file it uses), a WAL segment other
  than the newest one, an attic entry (every file below it) or a blob is skipped when all its files
  have the same names, lengths and **stamps** as recorded. A stamp is the CRC-32C of a file's first
  and last 4 KiB (the whole file when it is smaller), which hold the file's own recorded checksums
  (a segment's header and footer, a manifest's two fixed-part copies, a WAL segment's header and
  last record frame); the modification time is never used;
- everything new or changed is read whole, the newest WAL segment always;
- the checks that need only metadata run every time: both `GRAPH` copies, the set of WAL segments,
  commit continuity and lineage across segments (from the recorded first and last commit of a
  skipped segment), the manifests' fixed parts, holders, the donor rule, the `marks` file, the
  system journal.

`VerifyReport::incremental` says whether a record was used, `files_checked` and `files_skipped`
count the files read and skipped (`snapshots_checked`, `segments_checked`, `records_checked` and
`blobs_checked` count only what was read).

**What it does not find:** damage that appeared *inside* a file an earlier verification covered
(bit rot in the middle of an old segment), since only the head and tail of a skipped file are
read. Use an incremental verification after an unclean shutdown or at a start, and keep a
scheduled **full** verification (the default) as the deep check that reads every byte.

### The record of verified files

The record is the file `VERIFIED` at the store root ([format spec 4.8](format.md#48-the-record-of-verified-files)).

- It is written only by `verify_with` on an open **writable** store (not a backup opened
  read-only, not a read-only or maintenance-mode store, not `verify_dir_with`, which takes no lock
  and only reads it), unless `VerifyOptions::with_record(false)`. Both the full and the incremental
  verification write it.
- A verification that finds a problem removes it, so a damaged file is never recorded; a
  cancelled verification keeps what the earlier record held plus what it read whole.
- It is optional and disposable: missing, unreadable, of another store (it names the store's
  identity) or of an unknown version means a full verification, never damage and never a refusal.
  Deleting it is always safe.
- It belongs to this store's files only: no copy carries it (backups, ZIP backups, forks, attic
  forks, repairs, conversions, upgrades into a copy, restores); a copy is a new set of files,
  verified from scratch.
- It is not part of the format versions: older and newer Graphersal versions ignore it.

