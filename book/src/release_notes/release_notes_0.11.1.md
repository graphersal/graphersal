# Release 0.11.1

A patch release of the 0.11 line about speed. The HTTP API's client calls (`POST /api/v1/gql`,
`POST /api/v1/query` and the new `POST /api/v1/gremlin`, a Gremlin text with bound parameters)
no longer go through the playground's script and response path, and a host can let reading GQL
calls run in parallel beside the session thread. `ORDER BY .. LIMIT` keeps only the rows it needs
(top-k) instead of sorting everything, a degree count no longer builds a row per edge, commits
build their change set more cheaply ([#40](https://github.com/graphersal/graphersal/issues/40)),
filtered scans read each property once, and a repeated GQL call or script is no longer rebuilt
or parsed again. Python gains `Graph.gql` and `Graph.run_saved_query` with bound parameters. Two
fixes: `store export` writes the latest state instead of the newest snapshot, and a saved query
called with a date or time argument no longer refuses it.

It changes no format: stores, snapshots, journals and backups of 0.11.0 are read and written
exactly as before. The API changes are additive: `cargo semver-checks` against 0.11.0 reports no
break of `graphersal`, `graphersal-session`, `graphersal-serve`, `graphersal-mcp` and
`graphersal-storage-tests`, and the public HTTP API's compatibility report shows two added paths
(`/api/v1/gremlin` and its alias) and no break.

## Upgrading from 0.11.0

A drop-in replacement: no format change, no upgrade step, no code change needed to build against
0.11.1. The rows existing queries return do not change. A few things behave differently:

- **`store export` writes the latest state.** `graphersal store export` (without `--commit`),
  `Store::export_packed(None)` / `export_packed_dir` and the session's and Python's export now
  include the commits of the journal after the newest snapshot, which they silently left out
  before (below). A layer store with commits after its newest snapshot refuses the export
  (`StoreFailure::LayerStore`; take a checkpoint first) instead of exporting a stale state.
- **GQL `RETURN .. ORDER BY .. LIMIT` sorts before it projects** (without an aggregation or
  `DISTINCT`, when the sort keys are pattern variables or aliases of a variable or one of its
  properties): only the kept rows are projected, so a `RETURN` expression that would fail only on
  a row outside the top k no longer fails the query, as 0.10.1 already did for a plain `LIMIT`.
  The rows returned are the same.
- **Fewer limit ticks under `degree_count`.** `traversal.max_traversers` and the deadline checks
  count one per vertex there instead of one per edge, so a query that only hit that limit before
  may now pass.
- **Plan texts change.** `.profile()` and the optimizer's rule list show the new rules and fused
  steps (`[top k]`, `[degree]`, the GQL node key inside its start step); the help for an unknown
  `optimizer.disabled` rule lists `top_k` and `degree_count`. Query (workload) statistics key a
  query by its plan text, so a query whose plan changed this way is counted under a new key from
  this release on.
- **Errors of the HTTP client path.** On `POST /api/v1/gql` and on `POST /api/v1/query` for
  saved queries, an error no longer carries a `position` into the internal call text the server
  built before, and a parameter over a script size limit is refused with the `script.max_*`
  limit error instead of a Rhai syntax error. Values are identical; the order of the fields of a
  JSON row may differ.
- **Python: arguments of `run_saved_query` keep their types.** A `Vector` passed to a plain array
  parameter is a type mismatch (declare `format: "vector"`), where `call_query` passed it as a
  list. `call_query` is unchanged.

## Performance

Results are unchanged unless an entry says otherwise. The figures are in-process timings of the
individual changes on one machine (1 000 000 vertices and 10 000 000 edges unless stated); the
end-to-end measurements are in [Measured end to end](#measured-end-to-end).

- **Top-k for `ORDER BY .. LIMIT`.** `order()` followed by `limit(k)`, `range(low, high)` or
  `skip(n).limit(k)`, and GQL `ORDER BY .. [SKIP|OFFSET n] LIMIT k`, keep only the rows the slice
  needs instead of sorting everything: the same rows in the same order, ties included. Fed page
  by page from large scans, they also run under memory limits the full sort exceeded. The new
  optimizer rule `top_k` is on by default (`g.with("optimizer.disabled", ["top_k"])` turns it
  off); `.profile()` shows `[top k]` on the sort. Gremlin top 10 by age 155 -> 33 ms, GQL
  `ORDER BY p.age DESC LIMIT 10` 348 -> 61 ms ([Top-K Rule](../optimizer/top_k.md)).
- **Degree without a row per edge.** The new optimizer rule `degree_count`, on by default: a GQL
  hop to a node nothing reads, right before an aggregation of pattern variables
  (`MATCH (p:Person)-[:KNOWS]->() RETURN p.id, count(*)`), counts each vertex's edges instead of
  building a row per edge. `.profile()` shows `out("KNOWS") [degree]`, its Bulk column the edges
  per row ([Degree Count Rule](../optimizer/degree_count.md)).
- **Cheaper change capture at commit**
  ([#40](https://github.com/graphersal/graphersal/issues/40), fixed). A commit with hooks active
  (every Store and journal write) builds its change set from the undo entries instead of
  restoring property maps: `SET` on every vertex in a Store about 2.1 times faster (100k
  vertices: 77 -> 36 ms; 1M: 0.91 -> 0.41 s), `SET` on 1M edges about 1.8 times. The change set's
  content and the journal's bytes are unchanged.
- **Cheaper repeated GQL calls.** A parameterized GQL call (`gql_with`, `g.gql`, saved GQL
  queries, `POST /api/v1/gql`) no longer rebuilds its steps when its plan is cached, and query
  (workload) statistics no longer render each run's plan: a point lookup about 15 to 25 % faster
  per call, a 2-hop count about 10 to 17 %. A parameter used as `LIMIT`/`OFFSET`, in a constant
  condition, as a regex pattern or inside a list or map literal keeps one cached form per value
  (up to 4 per plan).
- **Repeated scripts parsed once.** A script run again with new parameters (Python `execute`,
  `query` and `dry_run`; Rust `eval_value_with_limits`, `eval_value_atomic`, `eval_value_dry_run`
  and the positional entries; `POST /api/v1/gremlin`) is compiled once per thread (up to 256
  texts of up to 16 KiB each): up to about 30 % less per call for longer scripts. Each lookup is
  a `trace` event (target `graphersal::script::ast_cache`, field `hit`).
- **Faster filtered scans.** A scan filtered by `has(key, P)` reads the property once and
  remembers where the key sits in each element's key list (`WHERE p.age > 60` and the Gremlin
  form: 31 -> 18 ms); `values()`, numeric aggregates and GQL property reads use the same checked
  cache.
- **The GQL node key in its start step.** `MATCH (p:Person {id: $id})` and
  `WHERE p.id = $id` are part of the start step, as in the Gremlin step form: `.profile()` shows
  one `v(labels: ["Person"]).has("id", P.eq(..)) [index: ..]` row. GQL equality (`1 = 1.0`) is
  kept, and a `LIMIT` right after it now bounds that scan ([Plans](../gql/plans.md)).
- **GQL aggregations with many groups** allocate nothing per group (one key, one aggregate) and
  pre-size the group map when keys hardly repeat (top 10 by out-degree 543 -> 439 ms).
- **The HTTP client path without the script interpreter.** `POST /api/v1/gql`, and
  `POST /api/v1/query` for saved queries in GQL or Rhai, no longer build and parse a Rhai call
  text or the playground's response: the parameters become engine values directly and the rows
  are written into the answer once; a Rhai body returning a traversal runs natively, a computed
  value is written straight to JSON. Session time for 10 000 rows 11.7 -> 2.7 ms (GQL) and
  11.1 -> 2.2 ms (a Rhai saved query; 5.4 ms when its body calls `.to_list()`), the fixed cost per
  call 19 -> 4 µs and 18 -> 5 µs. The playground's own requests and the MCP tools are unchanged.
- **Saved-query calls** (script, host, API) read the definition once and do not copy it when it
  is unchanged; in allow-list mode `POST /api/v1/query` no longer analyses the query's effects on
  every call (same behaviour).

## Measured end to end

A network server built on these crates, in Docker with 4 CPUs on a quiet Apple M3, 1 000 000
vertices with 10 000 000 edges, the server on the engine of 0.11.0 and on this release with its
reader threads on, through `POST /api/v1/gql`, one run each:

| Scenario | 0.11.0 | 0.11.1 |
|---|---:|---:|
| point lookups, 1 / 4 / 16 clients | 4.9k / 15.7k / 18.1k qps | 6.5k / 21.1k / 40.8k qps |
| 2-hop counts, 1 / 4 / 16 clients | 4.2k / 12.3k / 12.6k qps | 5.6k / 19.0k / 33.6k qps |
| point updates, 16 clients | 3.7k qps | 4.6k qps |
| top 10 by out-degree | 1.97 s | 0.65 s |
| scan `age > 60` | 36.6 ms | 24.7 ms |

The point updates are bound by the journal's fsync (the commit path is unchanged; the difference
is within the run-to-run spread of writes). In-process from Rust with GQL on the same data:
`ORDER BY age DESC LIMIT 10` 797 -> 197 ms, top 10 by out-degree 2.04 -> 0.70 s, `SET` on every
vertex 1.46 -> 0.59 s, the scan `age > 60` 41.7 -> 41.2 ms (as Rust steps 40.9 -> 23.6 ms). On
the dev server's hosting core natively (100 000 vertices, one load generator), `/api/v1/gql`
lookups went from 13.4k / 32.5k / 33.3k to 19.4k / 52.2k / 70.2k qps at 1 / 4 / 16 clients (the
round trip at 1 client from 75 to 51 µs), and a GQL read no longer runs on the session thread,
which was the bottleneck before. The Docker figures are higher than the in-process timings in
[Performance](#performance); compare each only within its own measurement.

## Gremlin with parameters over HTTP

- **`POST /api/v1/gremlin {query, params?, options?, runId?}`** runs a Gremlin text with its
  parameters bound as script variables (and as the map `params`), never spliced into the text;
  the compiled text is reused per server thread. It answers like `POST /api/v1/gql`
  (`{ok, results, mutated, changes}`, plus `profile` with `options.profile`) and has the same
  access rules: it is not offered in allow-list mode, and a request marked read-only cannot
  write. Its alias `/api/gremlin` is deprecated from the start, like every unversioned path. A
  lookup costs about 9 µs in the session, against about 15 µs through `/api/v1/execute` with the
  value spliced in ([Gremlin with parameters](../persistence/dev_server.md#gremlin-with-parameters)).

  ```bash
  curl -s -X POST localhost:8080/api/v1/gremlin -H 'Content-Type: application/json' \
    -d '{"query": "g.V().has(\"person\", \"name\", who).values(\"age\")", "params": {"who": "marko"}}'
  # {"ok":true,"results":[29],"mutated":false,"changes":{...}}
  ```

## Readers in parallel (graphersal-serve)

- **`ContextBuilder::readers(n)`**, **off by default** (`0`; the CLI's dev server keeps it off;
  ignored with a host queue, `Runner::Queue`): reading `POST /api/v1/gql` calls and reading saved
  GQL queries run on up to `n` lazily started reader threads (at most `MAX_READERS`, 64) beside
  the session thread. Writes, `CALL` texts, `/api/v1/execute`, `/api/v1/gremlin`, Rhai saved
  queries, scheduled jobs and the playground's and MCP's jobs stay on the session thread; a call
  that turns out to write is handed back to it with nothing run. A reader never sees a commit
  before it is complete and its journal synced; a read answered after a write's answer sees that
  write; requests in flight at the same time are not ordered. `Context::readers()` and
  `Context::readers_started()` report the setting and the threads started.
- New session methods (`graphersal-session`): `Session::run_gql_text`, `run_saved_query_text`,
  `run_gremlin_text`, `run_gql_text_reading`, `run_saved_query_text_reading`,
  `offers_saved_query`. `graphersal-mcp` is unchanged.

## Rust API for hosts

For hosts that call the engine without building script text, `graphersal::script` gains
`ScriptGraphTraversalSource::host_source`, `eval_from_host` (a script text with bound
parameters), `query_from_host` (a saved query of any language by name, typed arguments),
`gql_from_host`, and for hosts with reader threads `query_from_host_reading` and
`execute_dynamic_reading`; `ScriptExecution::write_results_json`, `error_json` and
`profile_json`; `write_script_results_json`. Only `gql_from_host` and `query_from_host_reading`
need the feature `gql`.

## Python binding

- **`Graph.gql(query, params=None, *, policy=None)`** runs GQL with bound `$name` values and
  returns the rows as dicts; **`Graph.run_saved_query(name, params=None, *, policy=None)`** runs
  a saved query (Rhai or GQL) by name with typed arguments. No script text is built, so values
  are always data; both work on a Store's graph and honour `policy` and `set_limits`
  ([GQL and saved queries](../library/python.md#gql-and-saved-queries)).
- `execute`, `query` and `dry_run` with parameters reuse the compiled script (above).
- `Store.export(path)` writes the latest state (below).

## Fixed

- **`store export` writes the latest state.** `graphersal store export`,
  `Store::export_packed(None)` / `export_packed_dir`, and the session's and Python's export copied
  the newest snapshot and silently left out every commit of the journal after it; they now merge
  those commits into the packed file (untouched segments copied, no graph load, nothing written
  into the store). `--commit N` is unchanged ([export](../persistence/store_cli.md#export)).
- **`store fork` builds the new store without loading the graph** (the same merge; its memory
  follows the delta, not the graph). A layer store still loads over its base
  ([Fork](../persistence/store_fork.md)).
- **`g.query(name, #{x: date(..)})`** (also `datetime`, `localdatetime`, `time`, `offsettime`,
  `duration`) no longer refuses a date or time argument as "not a data value", as the book
  already said.
- **`SET` on every vertex in one transaction** was slow because each commit with hooks active
  restored property maps to build its change set
  ([#40](https://github.com/graphersal/graphersal/issues/40)): fixed by the cheaper change capture
  (above).

## Added

- `POST /api/v1/gremlin` and its deprecated alias `/api/gremlin` (`graphersal-serve`),
  `ContextBuilder::readers`, `Context::readers`, `Context::readers_started`, `MAX_READERS`; the
  session methods above (`graphersal-session`).
- The optimizer rules `top_k` and `degree_count`.
- The host entries of `graphersal::script` (above).
- Python `Graph.gql` and `Graph.run_saved_query`.

## Changed

- Top-k sorting, degree counts, change capture, repeated GQL calls and scripts, filtered scans,
  the GQL node key and GQL aggregations (above).
- GQL `RETURN .. ORDER BY .. LIMIT` sorts before it projects; `store export` includes the
  journal's commits after the newest snapshot; `store fork` merges instead of loading.
