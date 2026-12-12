# Releases and Versioning

## Versioning

Graphersal follows [Semantic Versioning](https://semver.org). Before 1.0 a minor version (0.1 to 0.2) may break
the API; a patch version (0.2.0 to 0.2.1) does not.

Every crate of the workspace shares one version number (`[workspace.package]` in the root `Cargo.toml`), and the
Python package and the web playground are released with the same number:

| Artifact | Where | Notes |
|---|---|---|
| `graphersal` | crates.io | the library: engine, Rhai DSL, I/O, persistence (feature flags) |
| `graphersal-session` | crates.io | the playground session logic, published because the CLI depends on it; internal, no stability guarantees |
| `graphersal-mcp` | crates.io | the MCP endpoint of the servers (protocol, connections, tools, resources, operator configuration, profiles), published because the CLI depends on it; internal, not covered by the compatibility policy, no stability guarantees (a dependent pins the exact version during 0.x) |
| `graphersal-serve` | crates.io | the hosting core of the dev server (session thread, run registry, the playground HTTP API without an HTTP library, the embedded playground UI, extension points), published because the CLI depends on it; internal, not covered by the compatibility policy, no stability guarantees (a dependent pins the exact version during 0.x) |
| `graphersal-cli` | crates.io | the `graphersal` binary: REPL, one-shot runner, `graphersal store`, the dev server |
| `graphersal` (CLI binaries) | GitHub Release | prebuilt archives of the `graphersal` binary for four platforms, with `SHA256SUMS` and build provenance attestations |
| web playground archive | GitHub Release | `graphersal-playground-v<version>.tar.gz`: the playground's static files with its WebAssembly engine (`playground/build.sh`), for a host that serves a playground running in the browser; in `SHA256SUMS` and the attestations |
| `graphersal-storage-tests` | crates.io | the `GraphStorage` conformance suite, not covered by the compatibility policy like the trait (pin the exact version) |
| `graphersal` (Python) | wheels (abi3, Python 3.10+) | the PyO3 binding from `bindings/py-graphersal` |
| web playground | static files | runs `graphersal-wasm` (not published; its JS API is internal to the playground) |

## Stability in 0.12.x

The same rules hold for every minor line before 1.0 (they held for 0.1.x to 0.10.x as well); a
minor release (0.10 to 0.11) may break them, and its release notes list every break with the upgrade step
([Release Notes 0.11.0](../release_notes/release_notes_0.11.0.md)).

- Stable within 0.12.x (additive changes only): the public API of `graphersal` outside the items the
  compatibility policy does not cover, the DSL and the schema format.
- Not covered by the compatibility policy (may change in any release): the `GraphStorage` trait and its associated types,
  `PersistentStorage`, `AnyGraph`, `StoreDir`, `LayeredGraph` and `graphersal-storage-tests`; pin the exact version.
- Internal: `graphersal-session`, the wasm crate's JS API, the dev server's MCP tools and its
  UI-internal HTTP endpoints (`/api/ui/...`, `openapi-ui.json`; `--server` is a development tool,
  bound to the loopback interface unless `--host` or a container says otherwise), the AI Chat.
- The public HTTP API (`/api/v1/...`, `openapi.json` and `openapi-admin.json`, from 0.11.0 on):
  additions in any release, removals only after a deprecation window of at least two minor
  releases ([Compatibility Policy](../compatibility.md#http-api)).
- Internal, not covered by the compatibility policy, changed in any release (a patch release
  included): `graphersal-mcp` and `graphersal-serve`, the building blocks of Graphersal's own servers;
  a crate that depends on them pins their exact versions during 0.x.
- The storage format has its own version numbers ([Format Versions and Upgrade](../persistence/store_versions.md)):
  a patch release never changes a format version, and every release reads the formats of every
  release before it (an older store is upgraded with `graphersal store upgrade`, no older build needed).

The API rules that keep a change additive (public enums and result structs `#[non_exhaustive]`, default methods
for every new trait method) are checked with [`cargo-semver-checks`](https://github.com/obi1kenobi/cargo-semver-checks):

```bash
cargo install --locked cargo-semver-checks          # one-time
cargo semver-checks --package graphersal --baseline-rev <previous release tag>
```

From 0.1.0 on a reported break is a release blocker unless the version number says so.

## Release gates

Before a version is tagged:

- the CI workflow, started by hand with `full` (`gh workflow run CI -f full=true`: Linux and Windows), is green:
  format, clippy, every test suite incl. the TinkerPop suite, the feature and wasm32 matrices, the MSRV, the
  playground tests;
- the checks CI leaves out pass locally: `RUSTDOCFLAGS="-D warnings" cargo doc` with the feature sets of
  `CLAUDE.md`, `mdbook build book`, the TinkerPop suite on the foreign storage
  (`GRAPHERSAL_TEST_STORAGE=forwarding`), and the tests that depend on the machine's CPU time or
  memory (an upper bound on wall-clock time, a speed ratio, measured process memory): they skip
  themselves on a CI runner (the environment variable `CI`, which GitHub Actions sets, through the
  helper `skip_on_ci`), because a shared runner guarantees neither, so the plain local
  `cargo test` runs (without `CI`) are the only place they are checked;
- `cargo deny check` (licences, RustSec advisories, duplicate crates, sources) passes against `deny.toml`;
- the long fuzz budgets pass: robustness, the merge checkpoint, the verified backups and the closed-store
  catalog commits (below; a fast budget of each runs in every `cargo test`), and the ignored test of a commit
  larger than 1 GiB;
- a benchmark run on a quiet machine shows no unexplained regression against the previous release;
- a dry run of the CLI binaries (`gh workflow run "CLI binaries" --ref <release branch>`, see Publishing) is
  green on all four platforms;
- `cargo publish --dry-run` succeeds for every published crate, `graphersal` first, then the crates that depend on it
  (`graphersal-serve` after `crates/graphersal-serve/prepare-package.sh`, see Publishing);
- the public HTTP API's compatibility report is reviewed: `cargo test -p graphersal-serve
  --all-features openapi_compat` writes `target/openapi-compat-report.md` (it compares
  `openapi.json` and `openapi-admin.json` with the snapshot of the last release in
  `crates/graphersal-serve/openapi-released/`; it never fails, it warns); every remaining break
  goes into the release notes with a minor version bump, every deprecation's `x-deprecated-since`
  and `x-replacement` are set, and a removed deprecated element is at least two minor releases
  old; then the snapshot is refreshed for the release:
  `GRAPHERSAL_UPDATE_OPENAPI_SNAPSHOT=1 cargo test -p graphersal-serve --all-features openapi_compat`
  (review its diff like code);
- the `Deprecation` date constant (`crates/graphersal-serve/src/api/version.rs`
  `DEPRECATION_HEADER`, `@<Unix seconds>`) is set to the release date of the release that first
  ships the deprecation (the version in `x-deprecated-since`; RFC 9745 allows only a date in the
  header); a later release leaves it alone unless it deprecates paths of its own;
- the version's release notes (`book/src/release_notes/`, for 0.2.0
  [Release Notes 0.2.0](../release_notes/release_notes_0.2.0.md)) describe what changed; they are the project's
  record of changes (there is no separate `CHANGELOG.md`) and the text of the GitHub Release.

The long fuzz budgets (release builds with overflow checks and debug assertions kept on):

```bash
CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true \
ROBUSTNESS_CASES=500000 ROBUSTNESS_SEED=23 ROBUSTNESS_THREADS=7 \
  cargo test --release -p graphersal --features script,io,display,serde,persist,gql \
  --test all robustness_fuzz_tests::fuzz_long -- --ignored
ROBUSTNESS_INPUT_CASES=20000 cargo test --release -p graphersal \
  --features script,io,display,serde,persist,gql --test all robustness_input_tests::
ROBUSTNESS_INPUT_CASES=20000 cargo test --release -p graphersal \
  --features script,io,display,serde,persist,gql --test all persist_robustness_tests::
MERGE_FUZZ_CASES=60000 MERGE_FUZZ_SEED=1 MERGE_FUZZ_THREADS=8 cargo test --release -p graphersal \
  --features script,io,display,serde,persist,gql,persist-zip --test all merge_checkpoint_fuzz_tests::
BACKUP_FUZZ_CASES=60000 BACKUP_FUZZ_SEED=1 BACKUP_FUZZ_THREADS=8 cargo test --release -p graphersal \
  --features script,io,display,serde,persist,gql,persist-zip --test all backup_fuzz_tests::
CLOSED_FUZZ_CASES=60000 CLOSED_FUZZ_SEED=1 CLOSED_FUZZ_THREADS=8 cargo test --release -p graphersal \
  --features script,io,display,serde,persist,gql,persist-zip --test all closed_commit_fuzz_tests::
cargo test --release -p graphersal --features script,io,display,serde,persist,gql \
  --test all persist_tests::a_unit_over_one_gib_commits -- --ignored --exact
```

Robustness findings go to `target/robustness-findings.txt` (`ROBUSTNESS_REPLAY=<seed>` replays one case); a failing
merge, backup or closed-commit case prints `MERGE_FUZZ_REPLAY=<seed>`, `BACKUP_FUZZ_REPLAY=<seed>` or
`CLOSED_FUZZ_REPLAY=<seed>`. Memory: the long robustness run (7 threads, each under its own memory ceiling) and the
commit of more than 1 GiB (it peaks at 4.4 to 5.7 GB) need about 9 GB of RAM.

## Benchmarks

`cargo bench -p graphersal --bench graph --features io,script,display,serde` is the regression
benchmark. Every supported step or feature has at least one representative shape in
`crates/graphersal/benches/graph.rs`, run on a graph large enough to surface an O(n²)-class
regression (the 110k-element `large` graph), so a change that reintroduces an allocation- or
complexity-class regression is caught by `cargo bench` rather than by a user profiling a real
dataset. A new step gets its bench shape with the step. Benchmarks run once per release on a quiet
machine and are compared with the previous release, not per change.

## Publishing

1. Tag the release commit: `git tag -a v0.2.0 -m "Graphersal 0.2.0" && git push origin v0.2.0` (the tag equals the workspace `version`).
2. The crates go to crates.io by hand, in dependency order: `cargo publish -p graphersal`, then
   `graphersal-storage-tests`, `graphersal-session`, `graphersal-mcp`, `graphersal-serve` and `graphersal-cli`.
   Before `graphersal-serve`, run `crates/graphersal-serve/prepare-package.sh`: it copies the playground UI
   the crate embeds into its git-ignored `ui/` (check with `cargo package -p graphersal-serve --list`).
   Its `cargo publish -p graphersal-serve` needs `--allow-dirty`: Cargo counts the git-ignored `ui/` copy as
   uncommitted changes.
3. The workflow `release.yml`, started on the tag: `gh workflow run Release --ref v0.2.0`. It checks that the
   tag matches the version and that the version's release notes exist, then runs two independent parts:
   - **PyPI.** It builds the four-platform wheels and the sdist through `python.yml` (which also runs the
     binding's tests and installs each wheel it can run), and uploads them with PyPI Trusted Publishing from
     the environment `pypi` (no token is stored).
   - **CLI binaries and the draft GitHub Release.** It builds the `graphersal` binary through `binaries.yml`
     with the `dist` profile (release + fat LTO + stripped symbols; never `panic = "abort"`, units roll back
     on unwind), natively on each platform's runner: Linux x86_64 and aarch64 as static musl builds,
     macOS arm64, Windows x86_64. Each build is smoke-tested on its runner (`--version`, a query,
     the dev server's `/api/info`) and packed as `graphersal-v<version>-<platform>.tar.gz` (Windows `.zip`)
     with `LICENSE-APACHE`, `NOTICE`, `README.md` and `THIRD-PARTY-LICENSES.html` (cargo-about, `about.toml`).
     The job `playground` builds the web playground with its WebAssembly engine (`playground/build.sh`,
     wasm-bindgen pinned, binaryen's `wasm-opt`), runs the playground's node tests and packs
     `graphersal-playground-v<version>.tar.gz` (index.html, css/, js/, assets/, reset/, pkg/,
     `LICENSE-APACHE`, `NOTICE` and the `THIRD-PARTY-LICENSES.html` of the graphersal-wasm tree).
     A final job writes `SHA256SUMS` over the five archives and creates the GitHub build provenance attestations. The job
     `github-release` then creates a **draft** GitHub Release for the tag, titled "Graphersal <version>",
     with the four CLI archives, the playground archive and `SHA256SUMS` attached; its text is the version's release notes
     (`book/src/release_notes/release_notes_<version>.md`) with the book links made absolute on
     graphersal.dev, the soft line breaks joined and a section about the prebuilt binaries added
     (`.github/scripts/release_notes.py <version>` prints the same text locally).
4. Check the draft on the repository's Releases page: four CLI archives (`linux-x86_64`, `linux-aarch64`,
   `macos-arm64`, `windows-x86_64`), the playground archive plus `SHA256SUMS`; download one archive and check it
   (`sha256sum -c SHA256SUMS --ignore-missing`, `gh attestation verify <archive> --repo graphersal/graphersal`,
   unpack it and run `graphersal --version`); read the release text, its links included. Then publish the
   draft ("Publish release", or `gh release edit v0.2.0 --draft=false`). Only a published release is visible
   to users and to `cargo binstall graphersal-cli` (its metadata in `crates/graphersal-cli/Cargo.toml`
   names the same archives).

Before tagging, the binaries can be built as a dry run on any branch: `gh workflow run "CLI binaries" --ref
<branch>` builds, smoke-tests and uploads the archives as workflow artifacts and publishes nothing (no
attestations). `-f compare_musl=true` adds a job that times the same queries on the `large` graph with a glibc
and a musl build of linux-x86_64 and writes the comparison into the run's summary.
