# Release 0.12.1

A patch release about **verification**. `Store::verify` and every form of it used to decode each
snapshot into a whole graph in memory, only to read its position and throw it away: a verify
needed as much memory as a load, and more time than the checksums it was meant to check. It now
reads **checksums only**, one chunk at a time, so it needs memory for one chunk and runs at the
speed of the disk. A host that wants to serve a store as soon as it can be opened can verify it
in two parts.

It changes no format: stores, snapshots, journals and backups of 0.12.0 are read and written
exactly as before. The API change is additive: `VerifyScope` and `VerifyOptions::with_scope`.

## Upgrading from 0.12.0

A drop-in replacement: no format change, no upgrade step, no code change needed. What behaves
differently:

- **A verification decodes no element.** Every file is checked against the checksums and lengths
  the store wrote (a snapshot: its manifest, `schema.json`, every segment and chunk, the chunk
  index; the WAL: every record), and the WAL's continuity and lineage as before. It no longer
  checks ids in order, ranges and counts inside a snapshot: a snapshot the store wrote and
  closed cannot hold them wrong behind valid checksums, and what damages a file (an interrupted
  write, a flipped bit) is what a checksum sees. A schema of a newer version is still a note,
  never damage.
- **An attic entry's history is checked from the files**: its WAL read record by record, on the
  entry's lineage chain, its commits consecutive, its snapshots verified, instead of being
  rebuilt into a graph. The text of a problem is `its history cannot be replayed: ...` (was
  `cannot be rebuilt`).
- **A layer store is verified the same way with or without its base**: `verify_layer_dir` and
  the open store's `verify()` no longer load the snapshots over the base; they check every
  checksum, decode the layer file against its manifest row and compare the base the snapshot
  names with the store's base.

## New

- **`VerifyScope`** (`VerifyOptions::with_scope`, `Store::verify_with`, `Store::verify_dir_with`):
  `Load` verifies what loading the store needs (`GRAPH` and its copy, the set of WAL segments, the
  newest snapshot with every file it uses, the WAL after it, the clean-close position); `Rest`
  everything else (the older snapshots, the WAL before the newest snapshot, the attic, blobs and
  models, the system journal, holders, the donor rule); `All` (the default) both. A host runs
  them one after the other, with its own decision between them (load the store when `Load` found
  nothing), or beside each other. A run of one part keeps the record of verified files of the
  other. See [Verify](../persistence/store_verify.md#the-two-parts-of-a-verification).

## Measured

On a store of three million vertices (release build), `Store::verify_dir` needs about 11 MB of
memory in total (a verification of a store loaded in 0.12.0 needed about as much as loading it).
