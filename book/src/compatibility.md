# Compatibility Policy

What a Graphersal release promises to the code, data and clients built on the previous one, for
every surface: the Rust crates, the Gremlin DSL, query behaviour, the Python binding, the store
format, the HTTP API, the MCP tools and the command line. Nothing is promised beyond what this
page says; where a surface has no deprecation mechanism yet, the page says what applies instead.

## The general rule

- **Version numbers.** Every crate of the workspace, the Python package and the web playground
  share one version number and follow [Semantic Versioning](https://semver.org). Before 1.0, a
  **minor release** (0.10 to 0.11) may break a surface; a **patch release** (0.10.1 to 0.10.2)
  does not, except for the surfaces below that this policy does not cover (internal). Every break is listed in
  the minor release's notes with its upgrade step ([Release Notes](release_notes/release_notes_0.10.0.md)
  are the record; there is no separate changelog).
- **Additive changes are free**: a new step, function, endpoint, field, option, flag or tool can
  come in any release, a patch release included. A client must therefore ignore what it does not
  know (an unknown field of an answer, an unknown key of a result map).
- **Changes go deprecate-then-remove** where the surface has a deprecation mechanism (the Rust API,
  the HTTP API): the element is first marked deprecated, with its replacement, and keeps working.
- **The deprecation window is at least two minor releases**: an element deprecated in 0.N is still
  present in 0.N+1 and may be removed from 0.N+2 on. It may stay longer; it is never removed in a
  patch release.
- **No guarantee** for the items this policy does not cover (internal items): they may change in
  any release, a patch release included. These are the `GraphStorage` trait and its associated types,
  `PersistentStorage`, `AnyGraph`, `StoreDir`, `LayeredGraph`, `graphersal-storage-tests`, the crates
  `graphersal-session`, `graphersal-mcp` and `graphersal-serve` (their Rust API; the public HTTP
  API `graphersal-serve` serves has its own rules below), the WebAssembly engine's JS API,
  the AI Chat, the UI profiles, the host options of the HTTP API (allow-list mode, run administration,
  `Request::mark_read_only`), and the HTTP endpoints only Graphersal's own UI uses (`/api/ui/...`). A crate that
  depends on one of these crates pins its exact version during 0.x.

## Surface by surface

### Rust crates

The public API of `graphersal` outside the items this policy does not cover is stable within a minor line: a
patch release changes it only additively. The rules that keep a change additive (public enums and
result structs `#[non_exhaustive]`, a default for every new trait method, `Result` for every
method that touches shared state) are part of the project's coding rules, and
[`cargo semver-checks`](for_developers/release_plan.md#stability-in-010x) against the previous
release is a release gate: a reported break blocks the release unless the version number says so.
A removed item goes through `#[deprecated(since = "...")]` first where the item can be kept
(today, for example, two `GraphSON` import notes that are no longer emitted).
[Releases and Versioning](for_developers/release_plan.md) has the artifact table and the gates.

### Gremlin DSL (Rhai)

The DSL is stable within a minor line like the Rust API. Every registered function of the DSL is
recorded in a committed surface snapshot (`tests/snapshots/script_surface.txt`); a test fails when
the registered surface and the snapshot differ, so every change of it, an addition included, is
reviewed with the change that made it. TinkerPop steps are registered in both spellings
(`snake_case` and `camelCase`), Graphersal's own extensions in `snake_case` only. There is no
deprecation marker for a DSL function: a removal or rename comes only in a minor release, listed
in its notes.

### Query behaviour (Gremlin and GQL)

What a query returns is held to its specification by the conformance suites: the vendored
TinkerPop 3.8.2 scenarios for Gremlin
([TinkerPop Compliance](for_developers/tinkerpop_compliance.md)) and the openCypher TCK for GQL
([TCK compliance](gql/tck_compliance.md)). Each runs against a ratchet baseline: a scenario that
passes once may not fail again. A step or construct that is not implemented may stay so; one that
is implemented follows the specification, and every deliberate difference is listed with its
reason on [TinkerPop Deviations](for_developers/tinkerpop_deviations.md). A behaviour change of a
supported step that makes it follow the specification is a fix, not a break; it is named in the
release notes.

### Python binding

The `graphersal` Python package is released with the same version number and the general 0.x
rule applies to it: a minor release may change it and its notes list the change. Its surface has
no separate snapshot or deprecation mechanism yet.

### Store format

The storage format has its own version numbers ([Format Versions and Upgrade](persistence/store_versions.md)):

- every release reads the stores, backups and packed snapshots of every release before it (an
  older store is upgraded with `graphersal store upgrade`, no older build needed);
- an older release need not open a store written by a newer one: it refuses it as written by a
  newer version, never as damage;
- a patch release never changes a format version.

The format specification's [section 15](persistence/format.md#15-versioning) defines what counts
as a format change; the upgrade table on the versions page lists every step.

### HTTP API

The HTTP API of `graphersal --server` and of every host built on `graphersal-serve` is versioned
in its path (from 0.11.0 on):

- **Public**, under `/api/v1/...`, described by `openapi.json` (data access: queries, profiling,
  reads, the change feed) and `openapi-admin.json` (database management). These two files are
  covered by this policy (they carry no `x-experimental` marker). Additions come in any
  release; a removal or other breaking change goes deprecate-then-remove with the window above.
  An incompatible redesign would come as a new path version (`/api/v2`), and `GET /api/info`
  `api` (`graphersal-database/1`) names the major version a server speaks.
- **Internal**, under `/api/ui/...`, described by `openapi-ui.json` (not covered by this policy, with
  `x-experimental` and `x-internal: true` on every operation): the endpoints only Graphersal's own UI uses. No guarantee: they may change in
  any release.
- **Deprecation**: a deprecated operation is marked in the OpenAPI file (`deprecated: true`,
  `x-deprecated-since`, `x-replacement`), and every answer of it carries the headers
  `Deprecation` (RFC 9745; its date is the release date of the version in
  `x-deprecated-since`) and `Link` with the successor (`rel="successor-version"`) and the
  server's OpenAPI file that documents the deprecation (`rel="deprecation"`). The former
  unversioned paths `/api/...` (deprecated in 0.11.0) were REMOVED in 0.12.0, earlier than the
  window above, as part of the one-time in-place fix of `/api/v1`; an old path answers `404`
  `endpoint_moved` with the versioned path. Only `GET /api/info` stays unversioned.
- Clients must ignore unknown fields of an answer.

**One-time in-place fix of `/api/v1` in 0.12.0.** `/api/v1` was published in 0.11.0 and was only
days old, with few if any clients depending on it, when its design was found wanting: camelCase
and snake_case keys mixed, errors as `200 {ok: false}`, several value encodings, a different
envelope per query endpoint. Instead of freezing it and adding `/api/v2` at once, 0.12.0 fixed
`/api/v1` in place, ONCE, without the deprecation window. What broke: every camelCase key of the
public API became snake_case (`runId` is `run_id`); errors are problem documents with their HTTP
status instead of `200 {ok: false}`; the query endpoints share one request and answer and write
results in the typed value encoding; the unversioned `/api/<endpoint>` paths were removed; the
`protocol` key of `GET /api/info` became `api`; `execute`, `element`, `schema` and `schema/view`
moved to `/api/ui/`. The list is in the [release notes](release_notes/release_notes_0.12.0.md).
This is an exception, not a precedent: from 0.12.0 on `/api/v1` follows the policy below.

**The policy after 0.12.0.** An additive change (a path, an optional field or option, an answer
field, a new code) keeps `/api/v1`. A removal or an incompatible change is deprecated first
(`deprecated: true`, `x-deprecated-since`, `x-replacement`, the `Deprecation` header) and removed
no sooner than two minor releases later; an incompatible redesign comes as `/api/v2`.

**What the API promises:** the paths and methods of the public files, the names of request and
answer fields and options, the typed value encoding and its tags, the error codes with their
titles and HTTP statuses, `ETag`/`If-Match` semantics, and the keys of `GET /api/info`
(`api`, `api_version`, `capabilities`). **What it does not promise:** the texts of `detail` and
`help` (free text), the `/api/ui/` endpoints and their answers (any casing, any shape), the
internals of a `profile` (its metric names and plan texts), the order of keys inside an object,
and the Rust API of `graphersal-serve` and `graphersal-session`, which this policy does not cover.

A compatibility check compares the two public files with the snapshot of the last release on
every test run and lists breaks, retirements and new deprecations for the release review. The
details: [Dev Server and MCP, versions and deprecation](persistence/dev_server.md#versions-files-and-deprecation).

### MCP tools

The MCP endpoint negotiates the protocol revision in `initialize`, and a client learns the tools,
their arguments and their descriptions from `tools/list` in every session. The tool set is
internal: a tool or argument may change in any minor release (named in its notes). There is no
deprecation mechanism for a tool; an agent that reads `tools/list` adapts by itself.

### Command line

The flags, subcommands, output rules and exit codes of `graphersal` are documented in the
[Command Cheat Sheet](users_guide/command_cheat_sheet.md) (exit codes: `0` ok, `1` the script
failed, `2` an invalid invocation, `141` stdout closed early). They follow the general 0.x rule: a
minor release may change them and lists the change in its notes. There is no deprecated-alias
mechanism for flags today.
