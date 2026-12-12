# Release 0.12.0

A minor release that **fixes the HTTP API `/api/v1` in place, once**. `/api/v1` appeared in 0.11.0
and was only days old, so few clients can depend on it; rather than freeze a design with mixed
casing, `200 {ok: false}` errors, several value encodings and a different envelope per query
endpoint, 0.12.0 changes it without the usual deprecation window. This is a one-time exception
to the [Compatibility Policy](../compatibility.md#http-api): from this release on `/api/v1`
follows the policy again (additions keep v1; removals are deprecated for at least two minor
releases). **A client of the 0.11 HTTP API must be updated.** Formats are untouched: stores,
snapshots, journals and backups of 0.11.1 are read and written exactly as before.

## Upgrading from 0.11.1

### HTTP clients

- **Errors are problem documents.** Every error answer is `application/problem+json` (RFC 9457)
  with a numeric `code`, a stable `title` and an HTTP status fixed per code
  ([HTTP API Errors](../http/errors.md)). A failed query is no longer `200 {ok: false}`; validation
  errors are `400` (were `422`); a read-only database is `409`/`7003`; loading and stopping are
  `503` with `Retry-After`. Admin form endpoints answer `400` with `details.errors`.
- **One query envelope.** `POST /api/v1/gql`, `/gremlin` and `/query` take
  `{query | name, params?, options?, run_id?}` and answer
  `{results, columns?, mutated, changes, counters, commit_seq, run_id?, profile?}` (no `ok`).
  Unknown keys or options are `400`/`0004`. New options `limit` and `timeout_ms`.
- **No `ok` member.** No success answer of `/api/v1` carries `ok: true` any more (an error is a
  problem with its status, so the flag said nothing): an answer that was only `{ok: true}` is `{}`,
  the others keep their members (`{query, revision}`, `{rule}`, `{diff}`, ...). `/api/ui` answers and
  the playground's WebAssembly engine keep `ok`.
- **Typed values.** `results` and `params` use the [typed value encoding](../persistence/dev_server.md#the-typed-value-encoding)
  (`g:Vertex`, `g:Edge`, `g:Path` with step labels, `g:UUID`, temporal tags, `g:Int64` beyond
  2^53-1, `graphersal:Vector`, ...). Vertices, edges and paths are refused as parameters; an integer
  beyond int64 is `400`, never a float. `execute`, the UI, MCP and the REPL keep the untyped form.
- **snake_case everywhere** in the public API: `runId` is `run_id` (strings and `runId` refused),
  serve and CLI keys, Store JSON (`drop_marks`, `from_memory`; instants are RFC 3339 strings, were
  microsecond integers), session answers (instants RFC 3339, durations `_ms`/`_us` integers).
  MCP tool arguments and answers are snake_case too.
- **Write answers carry `counters` and `commit_seq`.**
- **Paths.** The unversioned `/api/<endpoint>` aliases (deprecated in 0.11.0) are removed, earlier
  than the announced window; an old path answers `404` `endpoint_moved` naming the right path.
  `execute`, `element`, `schema` and `schema/view` moved to `/api/ui/` (no compatibility promise).
- **Discovery.** `GET /api/info` answers `api: "graphersal-database/1"`, `api_version`,
  `engine_version`, `server {name, version}`, `capabilities`, `read_only` (this request) and
  `database_read_only`; `protocol`, `unstable` and `name` are gone.
- **Run identity.** `X-Graphersal-Client` is optional (validated: malformed is `400`); `run_id` is
  an optional integer echoed in answers; a duplicate in-flight id is `409`/`7009`;
  `POST /api/v1/cancel` takes `run_id` only.
- **Revisions.** `ETag` on the stored schema and saved queries, `If-Match` / `If-None-Match` on
  `schema/set`, `schema/patch`, `queries/define` and `queries/drop` (`412`, codes `5009`, `5010`).
- **Login of a host.** A host's `401` names its login page only in the problem's `details.login`;
  the playground no longer reads a top-level `login` member.

### Rust

- `ElementProperty::Path(Box<PathValue>)`: `to_list()`, `next()` and `execute()` return a path with
  its step labels instead of `ElementProperty::Array`. `as_array()` still gives the objects,
  `as_path()` and `PathValue` (prelude) are new, equality with the plain array still holds. A
  `match` on `ElementProperty` needs the new arm; writing a path as a property stores the plain
  list (`storage::normalize_property_value`).
- `graphersal::error::ErrorCode` (`code()` on every engine error), `script::error_code_of`,
  `HookRefusal::with_code`; the in-band error map of `execute()` carries `code`.
- `graphersal::script`: `ValueEncoding`, `write_value_json`, `TypedValue` (feature `serde`),
  `write_script_results_json_with`; `ScriptExecution::columns()`, `result_count()`.
- `storage::MutationCounts`, `GraphStorage::unit_mutation_counts` (default `None`).
- `GraphSchema::revision()`, `Definition::revision()`.
- `graphersal-session` (internal, not covered by the compatibility policy): the `run_*_text` functions have new signatures and return an
  `ApiAnswer`; `QueryOptions`, `QueryRequest`, `SavedQueryRequest` are new; the public
  `run_gql` / `run_saved_query` Value forms are removed; session `Precondition` and `*_if` ops.
- `graphersal-serve` (internal, not covered by the compatibility policy): `Problem`, `ProblemCode`, `HttpError::coded`, `Disconnect`
  (a client disconnect cancels and rolls back its run; graphersal-server uses it, the dev server
  does not), `VERSION`, `API`, `API_VERSION`, `ContextBuilder::server_version` / `hide_versions`;
  `PROTOCOL` is removed.

## Added

- The page [HTTP API Errors](../http/errors.md), generated from the code table.
- `limit` and `timeout_ms` options of the query endpoints; `columns` of a GQL answer.
- `GET /api/v1/info`, the same answer as `GET /api/info`.
- The public OpenAPI files carry real schemas of the client-core operations, problem responses, the
  code table (`info.x-graphersal-error-codes`) and the markers `x-graphersal-writes`,
  `x-graphersal-query`, `x-graphersal-client-core`.
- `exec::set_query_cache_capacity` / `query_cache_capacity`: the size of the per-thread caches of compiled scripts and prepared GQL queries (256 by default) changes at run time, `0` turns them off; a full cache now evicts the least recently used text instead of emptying itself ([the query text caches](../users_guide/resource_limits.md#the-query-text-caches)).
- `Store::verify_with(&VerifyOptions)` and `Store::verify_dir_with(dir, &VerifyOptions)`: a verification that can be cancelled through a `CancelToken` (`VerifyOptions::with_cancel`; it stops between files, snapshot chunks, WAL records and blobs and fails with the new cause `StoreFailure::Cancelled`, code `CANCELLED`, reporting nothing and leaving the store unchanged), and an incremental one (`VerifyOptions::with_incremental(true)`) that does not read again the snapshots, sealed WAL segments, attic entries and blobs an earlier successful verification of the same store read whole and that are unchanged since; the metadata checks still run every time. What a verification read is kept in the new sidecar `VERIFIED` at the store root: optional instance data outside the format versions, written only by an open writable store, never carried by a backup, fork, repair, conversion or restore; missing or unreadable means a full verification. `VerifyReport` gains `incremental`, `files_checked` and `files_skipped`. `Store::verify()` is unchanged: full, not cancellable, no record ([Verify](../persistence/store_verify.md#cancelling-a-verification), format spec 4.8).
- `storage::loaded_model_memory()` and `LoadedModelMemory`: the embedding models loaded in the process with their memory and repository, read from the model cache alone, without asking any Store or walking any graph and without a graph lock ([Memory and profiling](../users_guide/memory_and_profiling.md)).

## Changed

- Graphersal and GQL are no longer labelled experimental; items without a compatibility promise say so plainly (the [Compatibility Policy](../compatibility.md) lists them: the `GraphStorage` trait and its facade, `LayeredGraph`, the internal crates and the HTTP endpoints only the playground uses).
