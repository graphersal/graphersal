# Release 0.11.0

A minor release about the dev server's HTTP API. The API is now versioned in its path: the public
endpoints are served under `/api/v1/...` and described by two OpenAPI files, `openapi.json` (data
access) and `openapi-admin.json` (database management), which are no longer EXPERIMENTAL and
follow the new [Compatibility Policy](../compatibility.md). The endpoints only Graphersal's own UI
uses moved to `/api/ui/...` with a third file, `openapi-ui.json`, that promises nothing. The
former unversioned paths `/api/...` keep working as deprecated aliases. A new endpoint,
`POST /api/v1/gql`, runs a GQL query given as plain text with its parameters as a JSON object.
A saved GQL query is planned once per thread instead of being lowered three times per call, and
the playground's counts follow every change at once.

It changes no format: stores, snapshots, journals and backups of 0.10.2 are read and written
exactly as before. The Rust API changes are additive.

## Upgrading from 0.10.2

Nothing breaks: no format change, no upgrade step, no code change needed to build against 0.11.0,
and every HTTP path of 0.10.2 is still answered exactly as before.

- **HTTP clients should move to `/api/v1/...`.** Every former path `/api/<endpoint>` (but
  `GET /api/info`) is **deprecated since 0.11.0**: its answers, errors included, carry the headers
  `Deprecation` (RFC 9745) and `Link`, whose `rel="successor-version"` link names the new path
  (`/api/v1/<endpoint>`, or `/api/ui/<endpoint>` for a UI endpoint) and whose `rel="deprecation"`
  link names the OpenAPI file that documents the deprecation. The aliases stay for at least two
  minor releases: they are removable from 0.13.0 at the earliest, and the release notes of the
  release that removes them will say so.
- **`/api/ui/...` is internal.** The Graph panel, completions, the property editor, saved query
  previews and the AI Chat endpoints are for Graphersal's own UI only and may change in any
  release; a client built on them has no compatibility promise.
- **Clients must ignore unknown answer fields.** The public files grow by additions in any
  release.

## Versioned HTTP API

- **Three OpenAPI files** ([Versions, files and deprecation](../persistence/dev_server.md#versions-files-and-deprecation)).
  `openapi.json` describes the public data access under `/api/v1/...` (`execute`, `gql`, `query`,
  `cancel` and their profiling, the saved query list, the graph summary, schema, statistics,
  single elements, the change feed, `GET /api/info`, the probes, `POST /mcp`); `openapi-admin.json`
  the public database management (schema writes, the catalog, jobs, the Store, memory and
  workload reports, the advisor, export and save, layers, the journal, the run administration);
  `openapi-ui.json` the UI-internal endpoints under `/api/ui/...` (`x-internal: true` on every
  operation). A running server answers them at `/openapi.json`, `/openapi-admin.json` and
  `/openapi-ui.json` (also `/api/v1/openapi.json`, `/api/v1/openapi-admin.json`,
  `/api/ui/openapi.json`), each with its own version in `info.version`.
- **The two public files are not EXPERIMENTAL any more**: no `x-experimental`, no EXPERIMENTAL
  in their titles. Additions come in any release; a removal or other breaking change goes
  deprecate-then-remove over at least two minor releases. `openapi-ui.json` stays EXPERIMENTAL.
- **Deprecated aliases.** Each file lists the old path of each of its operations as an operation
  of its own with `deprecated: true`, `x-deprecated-since: "0.11.0"` and `x-replacement` (the new
  path), so generators and checks see the deprecation. The answers carry `Deprecation: @<Unix
  seconds>` (the release date of 0.11.0; RFC 9745 allows only a date there) and one `Link` header
  with the successor and the documenting file, both under the host's mount. A public endpoint
  asked under `/api/ui/`, or a UI endpoint under `/api/v1/`, answers `404` naming the right path.
- **Discovery stays unversioned.** `GET /api/info` (also at `/api/v1/info`) is the
  version-neutral endpoint a client calls first; it now names the prefixes (`apiPaths: {v1, ui}`)
  and the files (`openapiFiles: {data, admin, ui}`) under the host's mount, and `protocol`
  (`graphersal/1`) is documented as the HTTP API's major version: an incompatible redesign would
  come as `/api/v2`. The playground uses the new paths when the host announces them.
- **Allow-list mode** accepts its three endpoints under `/api/v1/` and the deprecated `/api/`
  paths, never under `/api/ui/`.

## GQL over HTTP

- **`POST /api/v1/gql`** runs a GQL query given as plain text, `{query, params?, options?,
  runId?}`, with its parameters as a JSON object: no `g.gql("..")` script for `/api/v1/execute`
  and no saved query needed. It is one unit like `/api/v1/execute` (a write commits, a failure
  rolls everything back) and answers like `/api/v1/query`, `{ok, results, mutated, changes}` with
  every row as JSON, plus `profile` with `{"options": {"profile": true}}`. A request marked
  read-only runs under the reading authorizer; allow-list mode refuses it (403); the run
  administration lists it as kind `gql`
  ([HTTP API](../persistence/dev_server.md#the-http-api),
  [Where you can use it](../gql/index.md#where-you-can-use-it)).

  ```bash
  curl -s -X POST localhost:8080/api/v1/gql -H 'Content-Type: application/json' \
    -d '{"query": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name", "params": {"min": 30}}'
  # {"ok":true,"results":[{"name":"josh"},{"name":"peter"}],"mutated":false,"changes":{...}}
  ```

## Compatibility policy

- **A new book page, [Compatibility Policy](../compatibility.md)**, states for every surface what
  a minor and a patch release may change: the Rust crates, the Gremlin DSL, query behaviour of
  Gremlin and GQL, the Python binding, the store format, the HTTP API, the MCP tools and the
  command line, with a deprecation window of at least two minor releases.
- **The release process checks the public HTTP API.** The test `openapi_compat` of
  `graphersal-serve` compares the two public OpenAPI files with the snapshot of the last release
  (`crates/graphersal-serve/openapi-released/`) and writes `target/openapi-compat-report.md`:
  breaking changes of non-deprecated elements, removals of deprecated ones and new deprecations.
  It warns and never fails; its findings go into the release notes, and the snapshot is refreshed
  at each release ([Release gates](../for_developers/release_plan.md#release-gates)). Against
  0.10.2 it reports no break and 73 newly deprecated operations: the old paths of the public
  files.

## Performance

- **A saved GQL query is planned once per thread.** A read-only saved query with
  `language: "gql"` lowered its body twice more on every call only to find that it writes
  nothing, and each of those lowerings replanned the query in the per-thread GQL plan cache: three
  lowerings and two plans per call. A body whose checked plan writes nothing and calls no saved
  query now runs as it is, with one lowering and no replanning. The GQL plan cache keeps the last
  two plans of a text instead of one, so a writing saved query, which classifies its plan on a
  scratch graph before it runs on the real graph, keeps both plans instead of replanning on every
  call ([Saved queries](../users_guide/saved_queries.md)).

## Playground

- **The counts follow every change.** The Catalog menu's counts and the header's vertex and edge
  counts update right after any catalog or data change: one owner keeps the graph info, the
  information of the request sent last wins (an older read can no longer put old counts back),
  and a run reloads only the catalog lists it touched. In the browser engine the counts were
  stale after element edits, job runs and recompression; they are read from the engine now.

## Fixed

- `cargo doc -p graphersal-serve` without the `mcp` feature failed on broken intra-doc links
  under `-D warnings`.

## Added

- `POST /api/v1/gql` and the run kind `gql` (`graphersal-serve`), `Session::run_gql`
  (`graphersal-session`).
- The versioned paths `/api/v1/...` and `/api/ui/...`, the files `openapi-admin.json` and
  `openapi-ui.json`, `GET /api/info` `apiPaths` and `openapiFiles`.
- The book page [Compatibility Policy](../compatibility.md).

## Changed

- The unversioned `/api/...` paths are deprecated aliases (`Deprecation` and `Link` headers);
  `openapi.json` and `openapi-admin.json` are not EXPERIMENTAL.
- Saved GQL queries are planned once per thread; the GQL plan cache keeps two plans per text.
