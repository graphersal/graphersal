# Unreleased

Changes on `main` since 0.12.2. No format change.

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
