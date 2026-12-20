# Release 0.12.3

A patch release about **memory under the process ceiling** (`memory.limit`) and about GQL start
planning. Queries that sort, group, deduplicate or reduce now read their input in pages and stop
below the ceiling instead of past it, also when many queries run in parallel. It changes no
format: stores, snapshots, journals and backups of 0.12.2 are read and written exactly as before.
There is no change to the public API (the `GraphStorage` trait gained default methods only).

## Upgrading from 0.12.2

A drop-in replacement: no format change, no upgrade step, no code change needed. What behaves
differently is listed below: profiles of reading queries with a barrier count pages, a query can
stop with `memory.limit` earlier or later than before (near the ceiling, with the remaining overshoot documented in Resource Limits), and
the error that surfaces first can differ when a query has several failures.

## GQL planner

- **A node pinned by its id starts the plan.** `WHERE element_id(n) = <constant or parameter>` is
  now ranked as the best start of a pattern, so a labelled node elsewhere in the pattern no longer
  wins the start over it. `element_id(n) IN <list or parameter>` is a point-lookup start too,
  ranked right after a single id.

## Memory ceiling

- **The process ceiling is checked inside a step.** With a tracking allocator, `memory.limit` is
  compared with the live heap every 1024 units of work, not only at step boundaries, so a step
  that builds a large output stops close to the ceiling. Without a tracking allocator the engine's
  charges are still checked at its check points only. The remaining overshoot, measured, and the
  advice for parallel queries are in [Resource Limits](../users_guide/resource_limits.md#how-far-a-query-can-go-over-the-ceiling).
- **Sorts, `DISTINCT` and the reducing steps page.** A reading query with `ORDER BY` (with or
  without `LIMIT`), `RETURN DISTINCT`, `dedup()`, `sum()`, `mean()`, `min()`, `max()`, `median()`,
  `vector_mean()`, `fold()`, `group()` or `groupCount()` takes its input in pages, also after
  another barrier and from sources other than a plain scan. What a sort or `DISTINCT` holds is
  checked before it grows, so the query stops below the ceiling.
- **Pages shrink under memory pressure.** With a tracking allocator and a process ceiling, a page
  is halved at 50 %, 70 % and 85 % of the ceiling. Results do not change.
- **Visible in profiles and errors.** A paged step's `Call` counts its pages, the `Out` of a step
  can be larger because equal traversers merge only inside a page, a limit can fire earlier, and
  with several failures in one query the error that surfaces depends on the page order. What does
  not page is listed in [Paged starts](../users_guide/memory_and_profiling.md#paged-starts).

- **Parallel queries share the room.** Before a large block is allocated, the threads that
  reached the same growth together (one query on one graph reaches the same group count in every
  thread) each saw the same free room and together went over the ceiling: eight grouped queries
  up to +104 MiB, `DISTINCT` +22, `dedup()` +145, `group_count()` +99 and `group()` +315 MiB over
  their rooms in some runs. The growth of the group table, the `DISTINCT` and `dedup()` key sets, the held rows of
  sorts, `fold()` and `median()`, and the result map of `group()`/`groupCount()` now reserves its
  room process-wide until it has allocated, and every check with a tracking allocator counts what
  is reserved. Measured on the same graph and rooms, no run was over the ceiling afterwards (60 to
  100 runs per query). The cost is one atomic add per growth of such a table, not per row.
- **A grouped query no longer reserves its whole estimated table up front.** The up-front
  reserve of a grouped count's table is capped at 8 MiB and its growth is checked before it
  happens (a 1000 MiB room had been passed by 249 to 1021 MiB with eight threads).
- **`LayeredGraph` scans page.** A layered graph serves its vertex and edge scans page by page
  (the base's part, then the delta's), so a reading query over a layered graph pages as well.
