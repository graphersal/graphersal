# Release 0.10.1

A patch release of the 0.10 line about query speed and memory. A count over a filtered scan no
longer holds every scanned element: it runs page by page, so
`g.e().has_label("KNOWS").has("w", P.gt(90)).count()` and its GQL form, which failed under the
default memory limit on 10 million edges, now run in a few hundred milliseconds
([#37](https://github.com/graphersal/graphersal/issues/37)). A scan followed by `limit()`,
`range()` or `skip()`, and a GQL `MATCH (n:L) RETURN .. LIMIT k`, stops reading once it has its
rows, so its time no longer grows with the graph
([#39](https://github.com/graphersal/graphersal/issues/39)). A GQL query text is parsed, bound
and planned once per thread and reused on later calls, which halves the time of a point lookup
([#43](https://github.com/graphersal/graphersal/issues/43)). Python takes lists and dicts as
query parameters ([#42](https://github.com/graphersal/graphersal/issues/42)), and a backup of a
store with `Durability::Interval` holds every commit that returned before it
([#45](https://github.com/graphersal/graphersal/issues/45)).

It changes no format: stores, snapshots, journals and backups of 0.10.0 are read and written
exactly as before. The API changes are additive:
`cargo semver-checks` against 0.10.0 reports no break of `graphersal`, `graphersal-session`,
`graphersal-serve`, `graphersal-mcp` and `graphersal-storage-tests`. A few results change where
0.10.0 was wrong or too lenient (read "Upgrading from 0.10.0").

## Upgrading from 0.10.0

A drop-in replacement: no format change, no upgrade step, no code change needed to build against
0.10.1. Four behaviours change:

- **GQL slices before the projection.** Without an aggregation, `DISTINCT` or `ORDER BY`,
  `OFFSET`/`SKIP` and `LIMIT` now cut the rows before `RETURN` projects them, so a row beyond the
  slice is never projected: an expression that would fail on such a row (a division by zero) no
  longer fails the query, as in Neo4j and Memgraph (user decision 2026-11-29). The rows returned
  are the same. `.profile()` shows `limit()` before `gql:project`
  ([OFFSET and LIMIT](../gql/plans.md#offset-and-limit)).
- **A count of a count is 1.** `count().count()` (also after a hop, `as()` or `inject()`)
  returned the first count instead of 1, and `g.v().as("a").count()` returned the vertices instead
  of their number. Both now count.
- **Python refuses a set in `call_query`.** `Graph.call_query(name, params)` passed a `set`
  argument on as its `str()`; it now raises `GraphersalError` naming the argument, like
  `execute`, `query` and `dry_run`.
- **A backup of an `Interval` store syncs the journal first.** With `Durability::Interval` a
  backup of an open store (`backup`, `backup_with`, `backup_zip`, `backup_zip_with`, also of a
  layer store) now syncs the journal once before it copies, under the graph's write lock: commits
  that arrive meanwhile wait for that one fsync. `EveryCommit` and `Os` stores are unchanged.

In `.profile()` of a paged start (below) the `Call` column of the paged steps counts pages, and
`In`/`Out` add up over them.

## Filtered counts stream

- **Paged starts** ([#37](https://github.com/graphersal/graphersal/issues/37)). The engine runs
  one step over its whole input before the next, so a count over a filtered or expanded scan held
  every scanned element and every match against `traversal.max_materialized_bytes`. A reading
  query that starts with a `v()`/`e()` scan, continues with steps that treat each traverser on
  its own (filters, maps, `as()`, expansions, GQL's `gql:filter`) and ends in `count()` or a GQL
  aggregation now runs page by page: each page of the scan goes through those steps, and only the
  count (or the aggregation's groups) is kept between pages. A page holds a 256th of the limit in
  traversers, 256 to 16 384 elements. A scan the storage knows to fit one page is not paged, and
  a scan followed directly by `count()` (with its folded `has()` and label filters) is counted
  while it scans, with no traverser at all
  ([Paged starts](../users_guide/memory_and_profiling.md#paged-starts)).
- **GQL edge counts scan edges.** `MATCH ()-[r:T]->() WHERE <conditions on r> RETURN count(r)`
  is lowered to an edge scan with the conditions, never a walk over each vertex's out-edges
  ([Counts](../gql/plans.md#counts)).
- **A grouping names its groups.** A GQL aggregation is fed the same pages and holds one entry
  per group, never the rows. When its groups go over the limit, the error's help now names
  grouping by a key with many distinct values as the cause.
- **Paged scans for every storage.** `GraphStorage::vertex_scan_page` and
  `GraphStorage::edge_scan_page` (EXPERIMENTAL, like the trait) hand a scan out in pages; their
  default answers `GraphError::Unsupported`, and the engine then scans at once as before.
  `TraversalGraph` implements them; `LayeredGraph` keeps the default
  ([Custom Storages](../for_developers/custom_storage.md)).

Peak memory, measured with the `graphersal` command line's tracked allocator (debug build, one
run each, synthetic persons with `KNOWS` edges, 20 000 and 200 000 edges):

| Query | 0.10.0 | 0.10.1, default 1 GiB limit | 0.10.1, 1 MB limit |
|---|---|---|---|
| `g.e().has_label("KNOWS").has("w", P.gt(90)).count()` | 2.5 / 20 MiB (fails under 1 MB) | 1.3 / 1.3 MiB | 21.7 / 21.7 KiB |
| `MATCH ()-[r:KNOWS]->() WHERE r.w > 90 RETURN count(r)` | 1.5 / 20 MiB (fails under 1 MB) | 1.3 / 1.3 MiB | 21.7 / 21.7 KiB |
| `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age > b.age RETURN count(*)` | 1.7 / 21.9 MiB (fails under 1 MB) | 1.7 / 21.5 MiB | 347 / 347 KiB |

## Scans stop at their limit

- **A bounded leading scan** ([#39](https://github.com/graphersal/graphersal/issues/39)). A
  `v()`/`e()` scan (with or without labels, folded filters or an id list) followed directly by
  `limit()`, `range()` or `skip()` stops once it has produced what the slice can keep. The slice
  steps stay in the plan and cut as before. `.profile()` shows the bound on the source:
  `v(labels: ["Person"]) [stops after 1000]`
  ([Slices](../optimizer/source_filter_pushdown.md#slices-limit-range-skip)).
- **GQL `LIMIT` uses it.** `MATCH (n:L) RETURN .. [OFFSET n] LIMIT k` without `ORDER BY`,
  `DISTINCT` or an aggregation is lowered to the same bounded scan. A top-k (`ORDER BY .. LIMIT`)
  still reads every row.

The issue's repro on a release build of the command line, 20 000 against 200 000 `Person`
vertices: `MATCH (p:Person) RETURN p.id LIMIT 1000` took 1.68 and 14.8 ms, now 0.23 and 0.22 ms;
Gremlin `has_label("Person").limit(1000)` took 0.14 and 0.93 ms, now 0.04 and 0.04 ms.

## GQL queries prepared once per thread

- **Parse, bind and plan reused** ([#43](https://github.com/graphersal/graphersal/issues/43)).
  The first call of a query text on a thread parses, binds and plans it; later calls reuse that
  work and only fill in the parameter values. A cached plan is reused only while the indexes and
  label counts it was chosen from answer the same, so results and `.profile()` are those of a
  fresh plan; create or drop an index, or change a count that decided the start, and the next call
  plans again. Every front end benefits: `gql()`/`gql_with()`, the DSL's `g.gql()`, saved GQL
  queries, the session, the MCP and HTTP front ends and Python. A thread keeps up to 256 texts of
  up to 16 KiB; queries that `CALL` a saved query are prepared on every call; there is no new API
  ([Prepared once per thread](../gql/plans.md#prepared-once-per-thread)).
- **The planner asks for statistics only when they decide.** A node's estimated size is read
  only when the levels of the start candidates tie, so a plan the levels decide (an indexed point
  lookup) survives writes.

Measured on an Apple M3, release build, 1 000 000 `Person` vertices with an index on `id` and
3 000 000 `KNOWS` edges, the mean of 20 000 calls with a changing `$id` after 2 000 warm-up calls:
`MATCH (p:Person {id: $id}) RETURN p.name` 7.67 µs before, 3.84 µs now (the same lookup as Rust
steps: 2.17 µs); the one-hop `MATCH (p:Person {id: $id})-[:KNOWS]->(f) RETURN f.name` 10.43 µs
before, 5.40 µs now.

## Measured end to end

An in-process Rust benchmark of GQL through `gql_with` (Docker Desktop's Linux VM on one
machine, 4 CPUs, 12 GB, 0.10.0 from crates.io against this release's code before the fix of the
paged start's first page; medians of 7 calls over 7 random ids; graphs of 100 000 vertices with
1 million edges and 1 000 000 vertices with 10 million edges, degree 10):

| Scenario | 0.10.0 | 0.10.1 |
|---|---:|---:|
| point lookup by an indexed id, 100k | 20 µs | 8 µs |
| point lookup, 1M, one client over 10 s (p50 of about 1 to 1.8 million calls) | 9.0 µs | 5.2 µs |
| 1-hop neighbours' names, 100k | 40 µs | 18 µs |
| return 10 000 rows (`LIMIT 10000`), 1M | 242 ms | 6.8 ms |
| edge property filter `w > 90`, count, 10M edges | fails under the default 1 GiB | 401 ms |
| edge scan with `a.age > b.age`, count, 10M edges | fails under the default 1 GiB | 5.67 s |
| count of all vertices / all edges, 1M | 11 / 12 µs | 5 / 5 µs |

The run-to-run spread of the same binary in this setup is about ±20 % on the multi-hop rows; the
3-hop, 4-hop, triangle and top-k rows of the benchmark moved within it (the 4-hop path count at
1M the most: 3.10 ms before, 3.71 ms now). Loading the 10 million edges (`UNWIND` batches with
two index lookups each, one run) took 43.9 s before and 48.3 s now; at 100 000 vertices the same
load took 3.34 s and 3.27 s.

## Benchmarks

The regression benchmark (`cargo bench -p graphersal --bench graph`, Divan, Apple M3, rustc
1.100.0, 3 alternating rounds of 0.10.0 and this release's code, 120 cases, measured before the
fix below): geometric mean of the time ratios 0.936; `range()` over the 110 000-element `large`
graph 0.467 ms, now 0.0070 ms.
The first paged start read a scan that fit one page twice and added per-page work; after its fix
the six filtered-count cases it slowed down were measured again and are within 5 % of 0.10.0 or
faster (`has_object` on 10 000 vertices 0.956, `has_property_value_count` on `large` 0.822).

## Added

- **Python list and dict parameters** ([#42](https://github.com/graphersal/graphersal/issues/42)).
  `Graph.execute`, `query`, `dry_run` and `call_query` accept `list` and `tuple` parameters as
  arrays and `dict` parameters with `str` keys as maps, nested up to the script's
  `max_value_depth`, for example a batch of rows for GQL's `UNWIND $rows`. Anything else (a
  `set`, `bytes`, a `dict` key that is not a `str`, another object) raises `GraphersalError`
  naming where it is: `params['rows'][3]['x']: unsupported parameter type 'set'`
  ([Parameters](../library/python.md#parameters)).
- **`graphersal-serve` opens stores with the host's options**
  ([#44](https://github.com/graphersal/graphersal/issues/44)). `open_store_with(dir, open,
  store_options)` and `open_layer_store_with(dir, &base, open, store_options)` take the host's
  `StoreOptions`, such as a journal durability per database (`with_durability`); `open_store` and
  `open_layer_store` call them with `StoreOptions::new()`, and their notes are word for word the
  same (EXPERIMENTAL, like the crate;
  [Serving Layers](../for_developers/serving_layers.md#what-graphersal-provides)).

## Fixed

- **Backups of an `Interval` store hold every returned commit**
  ([#45](https://github.com/graphersal/graphersal/issues/45)). A backup of an open store with
  `Durability::Interval` copied the journal up to its last sync, so it missed the commits and
  marks that had returned since. It now syncs the journal first when it lags. `changes_since`
  still returns only durable commits, as documented
  ([Backup and Restore](../persistence/store_backups.md)).
- `count()` after a count, and `count()` directly after `as()`, count (see "Upgrading from
  0.10.0").
