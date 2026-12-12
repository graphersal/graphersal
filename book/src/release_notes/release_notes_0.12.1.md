# Release 0.12.1 (unreleased)

A patch release of the 0.12 line. It changes how Graphersal labels itself and adds one run-time
setting, a cancellable and incremental store verification and a lock-free figure of the loaded
embedding models. Nothing here breaks existing code, data or clients; formats are untouched (the
new `VERIFIED` sidecar is optional instance data that every version ignores).

## Added

- `exec::set_query_cache_capacity` / `query_cache_capacity`: the size of the per-thread caches of compiled scripts and prepared GQL queries (256 by default) changes at run time, `0` turns them off; a full cache now evicts the least recently used text instead of emptying itself ([the query text caches](../users_guide/resource_limits.md#the-query-text-caches)).

- `Store::verify_with(&VerifyOptions)` and `Store::verify_dir_with(dir, &VerifyOptions)`: a verification that can be cancelled through a `CancelToken` (`VerifyOptions::with_cancel`; it stops between files, snapshot chunks, WAL records and blobs and fails with the new cause `StoreFailure::Cancelled`, code `CANCELLED`, reporting nothing and leaving the store unchanged), and an incremental one (`VerifyOptions::with_incremental(true)`) that does not read again the snapshots, sealed WAL segments, attic entries and blobs an earlier successful verification of the same store read whole and that are unchanged since; the metadata checks still run every time. What a verification read is kept in the new sidecar `VERIFIED` at the store root: optional instance data outside the format versions, written only by an open writable store, never carried by a backup, fork, repair, conversion or restore; missing or unreadable means a full verification. `VerifyReport` gains `incremental`, `files_checked` and `files_skipped`. `Store::verify()` is unchanged: full, not cancellable, no record ([Verify](../persistence/store_verify.md#cancelling-a-verification), format spec 4.8).
- `storage::loaded_model_memory()` and `LoadedModelMemory`: the embedding models loaded in the process with their memory and repository, read from the model cache alone, without asking any Store or walking any graph and without a graph lock ([Memory and profiling](../users_guide/memory_and_profiling.md)).

## Changed

- Graphersal and GQL are no longer labelled experimental; items without a compatibility promise say so plainly (the [Compatibility Policy](../compatibility.md) lists them: the `GraphStorage` trait and its facade, `LayeredGraph`, the internal crates and the HTTP endpoints only the playground uses).
