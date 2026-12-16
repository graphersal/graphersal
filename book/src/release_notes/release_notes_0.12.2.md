# Release 0.12.2

A patch release about **checkpoints of a large graph after a mass edit**. A checkpoint of a store
whose graph is large and whose WAL touches a big part of it could take more memory than the graph
itself and be killed by the operating system (in a container: the OOM killer). It now picks the
cheaper way by what the WAL touches, and stops with the memory ceiling's error, writing nothing,
when the process runs out of room while it works.

It changes no format: stores, snapshots, journals and backups of 0.12.1 are read and written
exactly as before. There is no API change.

## Upgrading from 0.12.1

A drop-in replacement: no format change, no upgrade step, no code change needed. What behaves
differently:

- **A mass edit is encoded, not merged.** A checkpoint is merged from the newest snapshot and the
  WAL after it, with a *delta graph* of every element the WAL touches. When the WAL touches more
  than a tenth of the elements of a graph of 100 000 elements or more, the delta graph would be a
  large part of the graph itself, so the loaded graph is encoded instead (streaming, about 24
  bytes per element, whatever was touched). The collection of the touched ids stops as soon as
  that share is passed, before the delta graph exists. Measured on 1.5 million vertices and 6
  million edges with every vertex edited: the merge took 836 MB more memory, the encode 176 MB.
  A small edit of the same graph is merged as before.
- **A checkpoint checks the memory ceiling while it runs.** The encoder checks the process memory
  ceiling (`memory.limit`) at every chunk, in both of its passes, and the collection of the touched
  ids every 4096 mutations. A checkpoint that reaches the ceiling stops with its error, nothing
  visible is written and the store keeps running. The ceiling sees the live heap of the whole
  process (every database in it) when the binary installs the tracking allocator
  (`graphersal::alloc_tracking::TrackingAllocator`); without it the figures are estimates.
- **The dev server's read-only toggle allows a checkpoint and a mark.** They change no data (a
  snapshot file and a journal record beside the graph), so `POST /api/v1/store/checkpoint` and
  `POST /api/v1/store/mark` answer while the runtime read-only toggle is on: a graph nobody may
  change is the one to snapshot. Rollback, attic, compaction and the scheduled jobs' writes are
  still refused with `409`.

See [Checkpoints and Snapshots](../persistence/store_checkpoints.md#how-a-checkpoint-is-written).
