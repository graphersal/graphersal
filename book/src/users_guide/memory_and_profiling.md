# Memory Inspection and Memory-Aware Profiling

The structured result of `profile()` and the `execute()` terminal are described in
[Profiling and execute()](profiling_and_execute.md); this page covers the memory figures.

Graphersal has two related tools for answering "how much memory is this using": an on-demand
snapshot of a graph's own footprint, and a per-step memory figure inside `.profile()`. What
the process memory ceiling checks (queries, loads, store opens, checkpoints, ...) and how a host
asks whether an allocation fits (`exec::check_memory_for`, `exec::memory_room`) is described in
[What the ceiling covers](resource_limits.md#what-the-ceiling-covers).

Three different figures, two limits, never mixed:

| Figure | What it is | Against |
|---|---|---|
| the graph's footprint (`g.memory_usage()`, below) | an estimate of the graph's own data | nothing: no percentage |
| the process memory bar (playground Statistics tab and Optimize -> Memory, REPL `/memory`, `/api/v1/statistics`) | the whole process (tracked live heap), split into structure, properties, compressed, indexes, models, live_graph, store, engine and other | the process ceiling `memory.limit` ([Seeing how full the process is](resource_limits.md#seeing-how-full-the-process-is)) |
| a query's peak (`query_memory` of a profile, "Peak memory" in the playground's Profile panel) | the most one execution held at once | the per-query limit `traversal.max_materialized_bytes` |

## `graph.memory_usage()`

```rhai,graph=modern
g.memory_usage()
```

Returns a map with `structure_bytes`, `index_bytes`, `property_bytes` (with its part
`shape_bytes`), `total_bytes`, and `total_mb` — an on-demand, opt-in-by-call snapshot of the
graph's own vertex/edge storage, its label/ID indexes, and its property store. It is entirely separate from traversal execution: it
never touches a running query and cannot regress query performance.

With [compression rules](compressed_properties.md) it also reports `compressed_values` (strings
kept compressed), `compressed_plain_bytes` and `compressed_stored_bytes` (their plain and stored
sizes) and `compression_dictionary_bytes` (the rules' dictionaries, each shared one once; part of
`total_bytes`). `property_bytes` counts the stored, compressed size, so a rule's saving shows there
directly. All four are `0` without rules. The `dedup` rules add `deduped_values` (the values they
hold: coded in the element's row on a top-level key, shared strings under a nested path),
`deduped_plain_bytes` (their plain size: a coded value's 32-byte slot plus its heap, a shared
string's text) and `dedup_table_bytes` (the value dictionaries, the coded rows' layouts and the
nested paths' tables: every value once, part of `property_bytes`); all three are `0` without
`dedup` rules. In the memory report a coded value counts its 4-byte code as its slot and no heap
(its heap is in the dictionary).

With [property indexes](property_indexes.md) it reports `property_index_bytes`, an estimate of
their entries (part of `total_bytes`; `0` without indexes).

A graph in a store also reports `workload_bytes`: the memory of its
[workload statistics](../persistence/workload_statistics.md), held beside the graph and NOT part
of `total_bytes` (which is the graph's own data); `0` for a graph without statistics. The
playground's Profile ▸ Statistics tab shows it as **Workload statistics** below the total.

A graph whose catalog holds [embedding models](../persistence/store_models.md) reports
`model_bytes`: the memory of the models it holds loaded (a model shared by several positions
counted once per graph), also NOT part of `total_bytes`; `0` when none is loaded. The process
memory ceiling counts it.

### How property memory works

Element properties share their key names. Every distinct sequence of keys (a "shape", say
`name, age` in that order) is stored once per graph, and each vertex or edge keeps only its values,
in that order. A property slot therefore costs one value (32 bytes on a 64-bit target) plus
whatever heap the value owns (a string longer than 24 bytes, an array, a nested object, a vector),
no matter how long the key name is or how many elements carry it. `shape_bytes` reports the shared
key lists: the key names, a lookup index for shapes of more than 16 keys, and the graph's table of
shapes. It is part of `property_bytes`, never added to `total_bytes` a second time.
Insertion order stays what every step reports (`valueMap()`, `elementMap()`, `properties()`). The
playground's Statistics tab shows the figure under Properties as "of which key lists (shapes)".

Two elements share a shape only when they have the same keys **in the same order**. Adding the
properties of a label in one consistent order (always `name` then `age`, never sometimes `age`
then `name`) keeps the number of shapes small. Elements that differ (optional properties, a key
added later to some elements) are fine; they just make a few more shapes:

```rhai,graph=empty,script
g.add_v("person").property("name", "ann").property("age", 31).iterate();
let one = g.memory_usage().shape_bytes;
g.add_v("person").property("name", "bob").property("age", 42).iterate();
let same_order = g.memory_usage().shape_bytes;      // unchanged: the second vertex shares the shape
g.add_v("person").property("age", 27).property("name", "cid").iterate();
let other_order = g.memory_usage().shape_bytes;     // grows: age, name is another shape
[one, same_order, other_order]
```

Dropping a property moves the element to the shape without that key; its value slot stays
allocated until the element gains a key again (so a drop followed by an add, or a rollback of
either, allocates nothing). A key list no element uses any more is not released right away: it
goes when the graph has twice as many shapes as after the last release, after a load (opening a
Store, reading a snapshot, a GraphSON or GraphML file read into a new graph), or on
`shrink_to_fit()` (Rust: `TraversalGraph::shrink_to_fit`, also `GraphStorage::shrink_to_fit`). Until then `shape_bytes` still counts it. A shape is never
released while anything still refers to it, such as a rollback image of an open transaction or a
copied property map.

On a test graph of 1 million vertices and 3 million edges with UUID ids, six properties per vertex
and two per edge, shared key lists took the live heap from about 2.2 GB to 1.4 GB.

### IDs and the ID index

Each element's id is stored once, with the element. The ID index (part of `index_bytes`) keeps
only a handle and a 32-bit hash of the id per element (12 bytes plus one control byte per bucket),
and confirms a lookup by comparing the id stored with the element. Long ids such as UUID strings
therefore cost their length once, not twice: choose ids for your data, not for memory. On a
1M/3M test graph with UUID ids and one property per vertex, dropping the index's second copy of
every id saved about 20 % of the live heap. How both structures work inside is described in
[In-Memory Storage Internals](../for_developers/storage_internals.md).

### Accuracy

All figures are **estimates**: they sum `std::mem::size_of`/capacity-based arithmetic over the
structures that back the graph, not a true allocator-level accounting. Every hash map (a nested
object, a free-standing map, the ID and label indexes) counts both of its allocations: the entries
(per slot a cached hash, the key and the value; 64 bytes on a 64-bit target) and the hash index (a
pointer-sized slot and a control byte per bucket, at most 7/8 full). Allocator rounding and
bookkeeping are not counted. Two caveats worth knowing:

- **`structure_bytes` can be a loose bound on a heavily churned graph.** The underlying storage
  never releases a removed vertex/edge's slot immediately (it keeps the slot to preserve other
  indices' stability), so a graph that has added and removed many elements can retain more memory
  than its current live element count would suggest. `structure_bytes` accounts for this using the
  storage's actual retained capacity, not just the live count, but no operation today reclaims the
  vacant slots of removed elements (`shrink_to_fit()`, below, releases only the spare capacity
  above the highest live slot and the indexes' spare room).
- **`property_bytes` is an O(n) walk.** It visits every vertex, every edge, and every property, so
  its cost scales with graph size. On a graph of ~110k elements it completes in roughly a
  millisecond (see the crate's benchmarks for a current number) — fine for interactive use, not
  something to call in a hot loop.

`memory_usage()` is reachable through the `GraphStorage` trait, so any storage backend plugged into
a `GraphTraversalSource` gets it uniformly — not just `TraversalGraph`. A backend that doesn't
support introspection returns `None`.

### Releasing spare capacity: `shrink_to_fit()`

A graph that grows by write queries (`add_v`, `add_e`, GQL `CREATE`, ...) grows its vertex and edge
slot vectors by 1/8 of their size at a time (small ones by doubling) and its hash indexes by
doubling, so after a bulk load part of the slots and index entries can be allocated but unused: the memory report's `structure.vertex_slots.spare` and
`edge_slots.spare`. On 5 million vertices and 10 million edges built with GQL `CREATE` that was
about 1.2 GB of 4.9 GB. A loaded graph never has any: every load (opening a Store, reading a
snapshot, a GraphSON or GraphML file read into a new graph, the sample graphs) allocates its
slots exactly and ends with a shrink.

`g.shrink_to_fit()` releases that spare capacity on the live graph and returns what it released:

```rhai,graph=empty,script
g.inject(1).repeat(__.add_v("p")).times(1000).iterate();
g.shrink_to_fit()   // #{measured: true, before_bytes: .., after_bytes: .., released_bytes: ..}
```

`before_bytes` and `after_bytes` are `memory_usage().total_bytes` measured before and after, under
the same write lock (`measured` is `false` and the figures are `()` for a storage that reports
no memory figures). Call it **once, after a bulk load by queries**, not after every batch: the
next write regrows the vectors from their exact size, so shrinking between batches copies the
whole slot vector again each time. That is also why the engine never shrinks by itself at the end
of a unit.

What it releases: the slots above the highest live vertex and edge, the spare room of the id and
label indexes and of the handle generation arrays, and the shared property key lists no element
uses any more. What stays: the vacant slots of removed elements below the highest live one
(`tombstoned`; handles and slot positions are stable, and new elements reuse those slots first)
and every element, property and index entry. It changes no data and commits nothing: no unit, no
change set, no journal record, the commit position unchanged, so a Store reopens to the same
graph. It takes the write lock for its duration (two memory walks and the reallocation), so
writers and readers wait meanwhile. It asks for `Update` on the data (a read-only policy refuses
it); on a graph the script built itself it asks nothing.

A Store also has a system job for it: `compact` (off by default, daily at 03:00 when enabled,
book page [Scheduled Jobs](../persistence/scheduled_jobs.md)). Elsewhere: Rust
`Graph::shrink_to_fit()` (a `ShrinkReport` with `before_bytes`, `after_bytes` and
`released_bytes()`; also `AnyGraph::shrink_to_fit`, and `GraphStorage::shrink_to_fit` on the
bare storage, which reports nothing), Python `graph.shrink_to_fit()` (the same dict).

## The memory report

`memory_usage()` says how much; the memory report says **where**: per element kind and label and
per top-level property, with the property indexes, the compression rules and the slots. It
reports facts, not advice: what a key holds, how big its values are, how many distinct strings it
has, which vectors. It is computed on demand by one walk over the elements and changes nothing.

```rhai,graph=modern
g.memory_report().properties.filter(|p| p.path == "$.name").map(|p| [p.label, p.elements, p.bytes])
```

The answer is a map:

- `properties`: one row per `(element, label, path)`, most bytes first, at most 500 (see the
  options below; `rows_omitted` counts the rows left out and `rows_omitted_bytes` their bytes).
  `elements` have the key
  out of `label_elements` (sparsity); `value_types` counts the values per logical type (`string`,
  `int64`, `date`, `vector`, `object`, `null`, ...); `bytes` = `slot_bytes` (one 32-byte slot per
  value) + `heap_bytes` (what the values own: strings above 24 bytes, compressed blocks, vectors,
  arrays, nested objects with everything in them); `sizes` is a histogram of the values by their
  heap bytes (`max_bytes` 0 = no heap, then 32 B up to 1 MiB, `null` = above 1 MiB; each bucket
  with `values` and `bytes`, so "how many bytes sit in values above 2 KiB" is a sum);
  `max_value_bytes`; `strings` (`values`, `inline_values`, `heap_bytes`, `plain_bytes` and a
  `distinct_estimate` from a HyperLogLog sketch, exact up to 32 distinct texts, above that about
  6.5 % standard error); `vectors` per element
  kind and dimension; `compressed_*` and `deduped_*` values with the `rules` and `indexes` on the
  key. `leaf` is `false` when some value is an object: the row then aggregates the nested keys
  (`nested_values` counts them). `path` is a jpath (`$.name`); rows are top-level keys today.
- `labels`: per `(element, label)`, at most 500, the largest (`property_bytes` plus
  `slot_bytes`) of both kinds, vertices listed first; `labels_omitted` counts the label rows left
  out, `labels_omitted_elements` their elements, `labels_omitted_bytes` their property and slot
  bytes and `labels_omitted_property_bytes` their property bytes alone. Each row has the
  `elements`, `id_heap_bytes` (ids above 24 bytes),
  `label_bytes` (a vertex's label list), `slot_bytes` (for edges this is the adjacency),
  `property_bytes` (its rows plus `map_overhead_bytes`: value slots kept for reuse after a key was
  dropped) and, for vertices, `degree` (`max_out`, `max_in`, `max`, `p95`: supernodes).
- `shapes`: the number of key sequences met and a histogram of elements per shape.
- `indexes` (each property index with its `entries` and `bytes`) and `compression_rules` (each
  rule with its values and plain, stored and dictionary bytes).
- `structure`: what only the storage knows: `vertex_slots`/`edge_slots` (`live`, `tombstoned`:
  vacant slots of removed elements below the highest live one, `spare`: allocated above it,
  `slot_bytes`), `id_index_bytes`, `label_index_bytes`, `shape_table_shapes` and the `totals` of
  `memory_usage()` (with its `shared_bytes`). A layered graph adds `base_stubs` (base vertices
  holding a slot of the layer: an image or edges of the layer), `removed_base_vertices` and
  `removed_base_edges`; these are `0` for any other graph. `null` for a storage that does not
  report one; everything else is computed for any storage.
- `property_bytes` (equal to `memory_usage().property_bytes` for a full report),
  `estimated_total_bytes`, `shared_bytes` (the memory shared with other graphs, outside the
  estimated total: a layered graph's base, `0` otherwise), `scope` (`"all"` or `"delta"`, see
  below), `tracked_live_bytes` (the process heap where a tracking allocator is
  installed: the CLI, the dev server, the playground, Python; read when the report starts),
  `components`, `attributed_bytes` and `unattributed_bytes` (see
  [Where the process memory goes](#where-the-process-memory-goes)), `sampled`, `sample_every`,
  `visited_elements`, `commit_seq`, `elapsed_ms`.

A vertex with several labels counts once, under its **first** (primary) label.

Options, all optional: `#{max_elements: n}` or `#{sample_every: k}` sample a large graph;
`#{limit: n}` keeps the `n` property rows and the `n` label rows with the most bytes (default
500, so a graph that gives each of a hundred thousand vertices its own label still answers a
small report), `#{max_rows: n}` and `#{max_labels: n}` set one list each and win over `limit`.
The rows left out are counted with their bytes (`rows_omitted`, `labels_omitted` and the fields
above); the totals (`property_bytes`, `structure`, `shapes`) always cover everything. A sample is stratified by label: the
walk still passes every element and counts it under its label, but reads the properties of only
every k-th element of each label (always the first), and scales each label by its exact count. So
a small label is never missed; distinct counts from a sample are flagged `distinct_reliable:
false`. A graph with very many labels reads about one element per label.

```rhai,graph=modern
g.memory_report(#{sample_every: 2, max_rows: 3, max_labels: 2}).sampled   // true
```

`#{scope: "delta"}` reports only what the graph holds of its own. On a
[layered graph](layered_graphs.md) the walk then reads only the added and modified elements
(the layer's delta), the `structure` is the layer's own, and the shared base is the single
figure `shared_bytes`, so a layer does not "weigh" the base it shares with other layers. The
default `#{scope: "all"}` walks every element the graph shows, so a report on a layer has the
same rows as a report on the graph it shows. A plain graph owns everything it shows: there
`"delta"` reports the whole graph, exactly as `"all"`, and does not fail, so a query asking for
the delta works on any graph.

```rhai,graph=modern,script
let r = g.memory_report(#{scope: "delta"});
[r.scope, r.shared_bytes, r.properties.len()]   // ["delta", 0, 6]
```

The walk runs under a read lock: writers wait while it runs. A full report of about 1 million
elements took about 0.9 s in a release build, a sample of 20 000 elements about 50 ms. The
generated `large` graph (111 111 vertices, each with its own label: 333 330 property rows)
reports in about 0.15 s (release) with the default limit; only the rows kept are built.

Elsewhere: Rust `g.memory_report(&MemoryReportRequest::new())` (a `MemoryReport` with typed
rows, `Display` as a terminal summary, `to_property()`/`to_json()` as this map; a
`CancelToken` stops it; `MemoryReportRequest::DEFAULT_LIMIT` is 500, `with_limit(usize::MAX)`
keeps every row); the REPL's `/memory [delta] [max_elements]` prints the summary (the 20 largest labels
and properties, then how many more there are; `delta`: the scope `"delta"`, a layer's own
elements only); the dev server `POST /api/v1/memory/report` (the
playground's Optimize -> Memory, at most 500 rows per list with a "N more not shown" line) and
the MCP tool `memory_report` (at most 50 property and label rows unless `limit` or
`max_rows`/`max_labels` say otherwise); Python `graph.memory_report(max_elements=.., limit=..,
scope=..)`. Rust takes the scope as `MemoryReportRequest::with_scope(MemoryReportScope::Delta)`;
the session, the dev server and the MCP tool take the key `scope`.

```rust
use graphersal::prelude::*;
use graphersal::storage::{ElementKind, MemoryReportRequest, PropertyTarget};

let graph = TraversalGraph::tinkerpop_modern();
let report = graph.traversal().memory_report(&MemoryReportRequest::new()).unwrap();
let name = report
    .property(&PropertyTarget::top_level(ElementKind::Vertex, Some("person"), "name"))
    .unwrap();
assert_eq!(name.elements, 4);
assert_eq!(report.property_bytes(), graph.memory_usage().unwrap().unwrap().property_bytes);
println!("{report}");
```

A storage of your own gets every part except `structure` without any work; it fills that one by
overriding `GraphStorage::memory_structure` (default `None`). The delta scope reads the
storage's `capabilities().layered` and `vertex_layer`/`edge_layer`; a storage without layers
needs nothing for it.

### Where the process memory goes

The graph is often not the largest part of a process. `components` names every part the report
can see, each `{name, detail, bytes, exact}` (`exact`: counted by the tracking allocator or the
exact length of plain buffers; otherwise estimated from the structure):

| `name` | What it is | Figure |
|---|---|---|
| `graph` | the reported graph's own data (`estimated_total_bytes`, broken down in `structure`) | estimated |
| `workload_statistics` | the graph's [workload statistics](../persistence/workload_statistics.md) | estimated |
| `embedding_model` | one per embedding model loaded in the process (`detail`: its identity), shared by every graph that uses it | exact where a tracking allocator counted the load, else the loader's estimate |
| `script_engine` | the DSL's registrations (Rhai's standard library and every step), built once per thread that runs scripts | exact (tracking allocator) |
| `store` | a Store's buffers and caches (`detail`: its location) | estimated |
| `store_files` | the files of a store kept in memory (the playground's databases) | exact |
| `store_graph` | a Store's live graph, when the report is about another graph (a read-only view of a past state) | estimated |
| `session`, `mcp`, `ai_chat` | what the playground session (layouts), the dev server's MCP client sessions and its AI Chat conversations hold | estimated |

`attributed_bytes` is their sum and `unattributed_bytes` the tracked heap minus it: what no
component explains (the estimates' error, other graphs that no Store holds, a host's caches it
did not register, small buffers). It is `null` without a tracking allocator or for a storage
that reports no structure. On the knowledge graph of this repository (44 k vertices, 211 k
edges, a Model2Vec model in the store) the dev server's report reads:

```text
Process memory: where it goes
  embedding_model         513.6 MiB  exact      model2vec/minishlab/potion-multilingual-128M@dc7b0f9e9e87
  graph                   186.8 MiB  estimated
  script_engine             2.0 MiB  exact      the DSL's registrations, built on 1 thread
  workload_statistics       1.2 MiB  estimated
  ...
  unattributed              2.9 MiB  of 1.1 GiB tracked
```

That model is counted when it loads: its embedding matrix takes 489 MiB, its tokenizer about
25 MiB (an 18 MiB file: a Unigram vocabulary of 500 000 tokens). Graphersal keeps a Unigram
vocabulary in a few flat arrays (the tokens' bytes, their scores and a byte trie in
breadth-first order), built when the model loads; the `tokenizers` crate's own form of the same
vocabulary took 442 MiB. The token ids and the vectors are the same bits.

Everything here is computed when the report is asked for, by reading structures that exist
anyway: nothing is counted on the read, write, commit or query paths (a model's bytes and the
script registrations are measured once, when they are built). A Store lists its live graph as
`store_graph` only in a report through the graph's front end (the DSL,
`AnyGraph::memory_report`, the dev server, the playground, Python), which knows which graph is
reported.

A host adds what it holds itself: implement `MemorySource` and register it with
`register_memory_source` (both in `graphersal::storage`); it is held weakly (dropping it
unregisters it) and asked at every report, so the DSL, the REPL and every other front end show
it. A source answers quickly, never waits on a lock a query may hold, and never asks for a
report itself. A part only the caller of one report knows goes in with
`MemoryReport::add_component`.

The process's parts alone, without the report's walk, come from
`AnyGraph::process_memory_components`: the components above except `graph` and
`workload_statistics`, cheap enough for every statistics refresh. The process memory bar
([Seeing how full the process is](resource_limits.md#seeing-how-full-the-process-is)) groups them
into its segments models, live_graph, store and engine.

Only the embedding models, with no Store or other graph looked at at all, come from
`graphersal::storage::loaded_model_memory()`: one `LoadedModelMemory` per model loaded in the
process (identity, repository, bytes, exact or estimated; `to_component()` is the
`embedding_model` component the report lists). It reads only the process-wide model cache, so
it answers at once even while every graph is locked for writing: the call for a host that shows
the models beside figures it computes itself.

```rust
use std::sync::Arc;
use graphersal::prelude::*;
use graphersal::storage::{
    AnyGraph, MemoryComponent, MemoryComponents, MemoryReportRequest, MemorySource,
    register_memory_source,
};

struct ResultCache(Vec<u8>);
impl MemorySource for ResultCache {
    fn memory_components(&self, components: &mut MemoryComponents) {
        components.push(MemoryComponent::exact("result_cache", self.0.capacity() as u64));
    }
}

let cache: Arc<dyn MemorySource> = Arc::new(ResultCache(Vec::with_capacity(4096)));
register_memory_source(&cache);
let graph = Graph::new(TraversalGraph::tinkerpop_modern());
let report = AnyGraph::memory_report(&graph, &MemoryReportRequest::new()).unwrap();
assert!(report.component("result_cache", None).is_some());
```

The resident set (RSS) of a process is usually larger than its tracked heap: the allocator
keeps pages that were freed after a peak (a model load reads its blob whole and converts its
matrix; a checkpoint encodes chunks; an open replays the WAL), and the program itself is not on
the heap. The playground's memory bar shows the RSS beside the tracked heap.

## Graph statistics

```rhai,graph=modern
g.statistics()
```

Returns the element counts the graph keeps up to date as it changes: `vertex_count`,
`edge_count`, and three label maps:

| Key | Counts |
|---|---|
| `vertex_labels` | vertices carrying a label anywhere in their label set (a multi-label vertex counts under every label, like `has_label`) |
| `primary_vertex_labels` | vertices whose primary (first) label it is, what `label()` returns; every labeled vertex counts once |
| `edge_labels` | edges per label |

```console
$ graphersal -e 'g.statistics()'
"edge_count": 6
"edge_labels": #{"created": 4, "knows": 2}
"primary_vertex_labels": #{"person": 4, "software": 2}
"vertex_count": 6
"vertex_labels": #{"person": 4, "software": 2}
```

In Rust, `GraphStorage::statistics()` (and `GraphTraversalSource::statistics()`) returns
`Option<&GraphStatistics>`, with getters such as `vertex_label_count(label)` and
`primary_vertex_label_counts()`. Unlike `memory_usage()` this costs nothing to read: the counts are
maintained incrementally by every mutation (O(labels involved), no allocation except for a label
seen for the first time) and restored exactly by a rollback. A storage backend that keeps no
statistics returns `None`; `GraphStatistics::from_storage(&storage)` computes them with one scan,
and a backend that does report statistics must report exactly that. The optimizer reads label
counts only through this method ([Group Count Pushdown](../optimizer/group_count_pushdown.md)) and
scans when it gets `None`.

The statistics are the place for everything the engine knows *about* the data. Planned
extensions: degree statistics, property statistics (counts, distinct values), histograms, and
persisted statistics stamped with the commit sequence they describe. Everything kept today is
recomputable from the data, so nothing is persisted: loading a graph (GraphML, a change-set
replay) rebuilds the statistics. A serialized form (behind the `serde` feature) will come with
the first statistic that cannot be derived cheaply on load.

In the playground the same counts, the memory footprint and the limits a query runs under are the
**Statistics** tab of the Profile panel:

![The Statistics tab: counts per vertex and edge label, memory footprint and the query limits](../images/playground/statistics.png)

## `.profile_with(ProfileType::Memory)`'s `Mem`/`Retained`/`Allocs` columns

A bare `.profile()` (no argument) collects no memory data: it renders the plain
`Step | Call | In | Out | Time | % Dur` table, at no extra measurement cost. Memory collection and
its columns are opt-in through the `ProfileType` bitmask: `.profile_with(ProfileType::Memory)`
(Rust) or `g.profile(ProfileType::Memory)` / `g.profile(ProfileType.Memory)` (Rhai, both token
forms). `.profile()` is `.profile_with(ProfileType::none())`.

```rhai,graph=modern
g.v().group().by(T.label).profile(ProfileType::Memory)
```

In the playground, tick **Memory** next to **Profile** in the Query toolbar: the Steps tab gets
the `Mem`, `Retained` and `Allocs` columns (shown here on the dev server, whose timings are native;
the browser rounds its timer to 0.1 ms):

![A profile with the memory columns, the figures tracked by the allocator](../images/playground/profile-memory.png)

```text
Traversal Metrics
Step                                                         Call      In     Out       Time       Mem Retained Allocs    % Dur
===============================================================================================================================
v()                                                             1       0       6   13.208µs      480B     480B      1     6.30
group().by(T.label)                                             1       6       1   50.042µs    1.37KB     588B      7    23.87
                                                      TOTAL:             execute:  209.625µs                              30.17
                                                      TOTAL: memory materialized:               1.84KB                         
                                                      TOTAL:        net retained:                        1.04KB                
===============================================================================================================================
```

(real output, captured via `graphersal`.) Compare with a bare `.profile()` on the same query — no `Mem`/
`Retained`/`Allocs` columns, no `TOTAL: memory materialized:`/`TOTAL: net retained:` rows:

```text
Traversal Metrics
Step                                                         Call      In     Out       Time    % Dur
=====================================================================================================
v()                                                             1       0       6    1.750µs     5.01
group().by(T.label)                                             1       6       1    7.041µs    20.14
                                                      TOTAL:             execute:   34.958µs    25.15
=====================================================================================================
```

Every step in a memory-profiled traversal reports `bytes_materialized`: how much heap data that
step *newly owns*, beyond the lazy handles it passes through. Most steps (filters, `has_label`,
`out()`/`in()`/`both()`, `values()` before a terminal materializes them, ...) never own new heap
data at all — they carry lazy vertex/edge handles — so they report `0` at no measurement cost.
Steps that build something new (`group()`, `fold()`, `sum()`, `mean()`, `median()`, `path()`,
`element_map()`) report their aggregation/materialization buffer's size in the `Mem` column, next
to `Retained` (net bytes kept) and `Allocs` (allocator call count) — see the next section for how
to read all three together.

A `~` prefix on a `Mem` figure means it is **estimated**; a plain number means it is **tracked**
(exact). Which one you get depends on how the binary was built — see below. As data, the figures
are the optional `memory` section of every step's [`Metrics`](profiling_and_execute.md)
(`MemoryMetrics`: `bytes_materialized`, `bytes_retained`, `alloc_count`, `source`); a
`Retained`/`Allocs` value of `-` means that figure simply isn't tracked for this run
(`source: "estimated"`, which has no allocator-level figures to show).

The whole query's figure is separate: the peak of the live bytes the query held at once, against
its per-query limit `traversal.max_materialized_bytes`, on every profile as
`TraversalMetrics::memory()` (key `query_memory`) and, with `ProfileType::Memory`, as the line
`Peak memory: .. of .. (traversal.max_materialized_bytes, tracked|estimated)` under the table
(see [Profiling and execute()](profiling_and_execute.md)). It is not the sum of the `Mem` column:
`Mem` counts what each step allocated, the peak what the query held at the same time.

### No `memory` section vs. `Estimated` vs. `Tracked`

- **No `memory` section** (a bare `.profile()`, no `ProfileType` argument): memory profiling wasn't
  asked for. No allocator thread-local is read, no estimate is computed — the executor skips the
  work entirely, not just its display. Every step's `memory` is absent (`None` in Rust, no key in
  the Rhai map and the JSON): "never measured," not "measured and found zero."
- **`Estimated`** (`.profile_with(ProfileType::Memory)` without the `alloc-tracking` feature): a
  `size_of`/capacity-based estimate over the data the step already built, computed inside
  `.profile_with()`'s timing-collection gate. Expect roughly 10-30% divergence from true bytes for
  structures dominated by many small, separately-heap-allocated values, and it cannot see temporary
  allocation churn (memory allocated and freed again within a single step's own execution).
- **`Tracked`** (`.profile_with(ProfileType::Memory)` with `alloc-tracking`): a real allocator-level
  measurement, via the `alloc-tracking` feature's `TrackingAllocator`. This requires two things: the
  feature compiled in, *and* the binary installing `TrackingAllocator` as its own
  `#[global_allocator]` (a library crate cannot do this for you — the attribute can only be set
  once, by the final binary). The CLI (`graphersal`), the web playground's WebAssembly module
  (`graphersal-wasm`) and the Python extension (`py-graphersal`, a `cdylib` that installs it for
  its own Rust heap; Python objects are not counted) all do this by default.

**The trade `alloc-tracking` makes:** once a binary installs `TrackingAllocator`, *every*
allocation in that process pays a small, constant bookkeeping cost (a thread-local counter
increment), whether or not the query in flight is profiled. This is the accepted cost in the `graphersal` command
line, the web playground and the Python extension, for always-exact numbers in the reference
binaries this project ships; the `graphersal` library without the feature, and any other consumer
that doesn't opt in, stay exactly zero-cost. `ProfileType::Memory` gates a further, finer-grained cost on top of that: even in an
`alloc-tracking` build, a query profiled without `ProfileType::Memory` (or not profiled at all)
skips `AllocSnapshot::capture`/`step_memory_metrics` completely for every step.

## Paged starts

The engine runs a traversal one step at a time, each step over its whole input. A count over a
filtered or expanded scan would therefore hold every scanned element and every match at once:
`g.e().has_label("KNOWS").has("w", P.gt(90)).count()` held all `KNOWS` edges, and failed under
the default `traversal.max_materialized_bytes` on 10 million edges (issue #37). A reading query
therefore runs **page by page** when it starts at a source (`v()`, `e()`, `v(ids)`, an index
lookup, GQL's start row) and continues with steps that treat each traverser on its own (filters
such as `has()`, `has_label()`, `where()`, `is()`; maps; `as()`; expansions such as `out()`,
`in_e()`, `in_v()`; GQL's `gql:filter`), up to a `count()` or a step that can take its input in
pieces:

- GQL aggregation (`gql:aggregate`), `ORDER BY` with or without `LIMIT` (`order()`, `gql:order`),
  `RETURN DISTINCT` and `dedup()`;
- the reducing steps `sum()`, `mean()`, `min()`, `max()`, `median()`, `vector_mean()`, `fold()`,
  `group()` and `groupCount()`.

The storage hands a scan out a page at a time, each page runs through the steps, and only what the
ending step keeps is held between pages (a count, the groups, the `k` rows of a bounded sort, or
for an unbounded sort or `DISTINCT` every row or key: that state is inherent). The output of such
a step is then the source of the next run of per-traverser steps, which pages again, so a query
with several of them (`MATCH .. RETURN DISTINCT .. ORDER BY ..`) pages through every one. A page
holds a 256th of `traversal.max_materialized_bytes` in traversers, at least 256 and at most 16 384
elements (16 384 under the default 1 GiB, 256 under 1 MB). With a tracking allocator (the
`graphersal` command line, the playground and the Python binding install one) and a process
memory ceiling, the page also shrinks while the process fills up: halved at 50 %, 70 % and 85 % of
`memory.limit`, never below 256, and wider again when the pressure falls; the result never
depends on it, only the profile's `Call` counts.

```rhai,graph=modern
g.e().has_label("knows").has("weight", P.gt(0.6)).count().profile()
```

The profile shows the same steps. In a paged start the `Call` column counts a step's pages and
`In`/`Out` add up over them; the `count()` after it runs once with the total as its input. A
scan that fits one page (the 6 vertices of the modern graph above) runs as before, one call per
step. The storage reads a scan once in every case: when it knows the size of the scan (its
element count, or the count of the source's label in its statistics) a scan that fits one page is
not paged at all, and otherwise a first page that ends the scan runs as the one page. A source
followed directly by its `count()` (`g.v().has("level", "1").count()`: the equality `has()` is
folded into the source) needs no page either: it counts while it scans, holding no traverser, so
it runs under any `traversal.max_materialized_bytes`; its profile shows the source once with the
matches as its output and the `count()` once with them as its input. Measured on a synthetic graph (persons with `id` and `age`, `KNOWS` edges with an integer
`w`, the `graphersal` command line's tracked allocator, debug build, one run each):

| Peak memory, 20 000 / 200 000 edges | before (fails under 1 MB) | paged, default 1 GiB | paged, under 1 MB |
|---|---|---|---|
| `g.e().has_label("KNOWS").has("w", P.gt(90)).count()` | 2.5 / 20 MiB | 1.3 / 1.3 MiB | 21.7 / 21.7 KiB |
| `MATCH ()-[r:KNOWS]->() WHERE r.w > 90 RETURN count(r)` | 1.5 / 20 MiB | 1.3 / 1.3 MiB | 21.7 / 21.7 KiB |
| `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age > b.age RETURN count(*)` | 1.7 / 21.9 MiB | 1.7 / 21.5 MiB | 347 / 347 KiB |
| `MATCH (p:Person)-[:KNOWS]->() RETURN p.id, count(*) AS d ORDER BY d DESC LIMIT 10` | 1.7 / 21.9 MiB | 1.7 / 21.5 MiB | fails at 1.08 MB (its groups) |

Under the default limit a page holds 16 384 elements, so the join and the grouping over 2 000 or
20 000 persons run in one or two pages: the same as before at this size, bounded by the page on a
larger graph. Under 1 MB the pages hold 256 elements and the counts stay at the same peak at
both sizes. The last query groups by person, one group per person, which it holds whatever the
paging (see below).

What a paged start still holds: one page of the source (and, after an expansion, the page's
fan-out: a page of 256 vertices of degree 10 is 2 560 traversers) with the paths it records, the
count, and for a GQL aggregation one entry per group (its key, its first row, its counters); a
sort holds every row, `DISTINCT` and `dedup()` every distinct key. An aggregation that groups by a
key with many distinct values (`MATCH (p:Person)-[:KNOWS]->() RETURN p.id, count(*) AS d`, one
group per person) therefore needs memory in proportion to its groups, never to its rows; when that
is over the limit, the error's help names grouping by many keys as the cause. Paging removes the
intermediate copies and lets the limit be checked exactly at every page and before a held buffer
grows; it does not shrink the state of a sort or of `DISTINCT`. A storage that does not page its
scans ([Custom Storages](../for_developers/custom_storage.md)) or a source that is not a plain
scan (ids, an index lookup, several labels) runs its scan at once and hands its output on in
pieces, so the steps after it still hold a page at a time.

### What paging changes in a profile and in errors

- **`Call` is the number of pages.** A paged step is entered once per page; `In` and `Out` add up
  over the pages. The step that ends the run is finished with the last page.
- **`Out` can be larger than without paging.** Equal traversers merge into one with a multiplicity
  (bulk) only inside a page, so a step after a source can show more output traversers than before.
  The results are the same.
- **Limits can fire earlier.** What a sort, `DISTINCT` or a reducer holds is charged page by
  page (the source's rows and the barrier's state are both counted) and the growth of its buffers
  is checked before it happens, so a limit error can come while the query is still reading its
  input. In the estimated measure (no tracking allocator) a held row counts as one traverser, 80
  bytes, without its sort keys; the tracked measure is exact.
- **Error order across pages.** Pages run in order, each through all its steps. A failure in a
  later step on page 1 can therefore surface before a failure of an earlier step on page 2.
  Which error a query with two different failures reports is not defined by the step order alone.

### Where a plan does not page

These are current limitations: the query then runs step by step as before, and its memory is
checked at step boundaries and inside the steps (see the
[process memory ceiling](resource_limits.md#the-process-memory-ceiling)) but not cut into pages.

- plans with a write or a side effect (`aggregate()`, `side_effect()`, a mutation);
- `repeat()` and nested (child) traversals, and steps that run bodies of their own for several
  inputs (`union()`, `choose()`, `branch()` with stateful children, GQL `OPTIONAL MATCH` and `CALL`
  bodies, `shortest_path`): they run at once between the paged runs;
- slicing barriers (`limit()`, `range()`, `skip()`, `tail()`, `sample()`, `coin()`) and an explicit
  `barrier()`, and the `lazy_barrier()` the optimizer puts after `v(ids).out()`;
- a plan whose first run does not end in a `count()` or one of the steps above, for example a plain
  `MATCH .. RETURN` without an aggregation, `DISTINCT` or `ORDER BY`;
- a one-row source that fans out (`UNWIND range(1, n)`) is one page: the expansion itself is not
  cut, only the steps after it page;
- `tree()`, `cap()` and `infer_schema()`.

## The `Bulk` column

When equal traversers were merged (`barrier()`, the `repeat()` frontier, the optimizer's
`lazy_barrier()`), `.profile()` shows a `Bulk` column after `Out`. `Out` counts traverser objects
(TinkerPop's "Traversers"); `Bulk` is the sum of their bulks, i.e. how many logical traversers the
step's output stands for (TinkerPop's "Count"). A `lazy_barrier()` row that reads `In 8049, Out 562,
Bulk 8049` merged 8049 traversers into 562 without losing any. A query where nothing merged has no
`Bulk` column at all.

## Gross vs. net: reading `Mem` alongside `Retained`/`Allocs`

Under `Tracked`, a step whose `Mem` figure looks alarmingly large is not automatically a bug. The
`Mem` column (`bytes_materialized`) is **gross** allocation traffic: it sums every byte the step
*ever asked the allocator for* during its execution, including a buffer that was grown by
reallocation and then partly (or wholly) freed again before the step finished. It answers "how much
allocator work did this cost," not "how much memory does this step's output now occupy."

For that second question, a `Tracked` step's row also carries real `Retained`/`Allocs` columns:

```text
Step                                                         Call      In     Out       Time       Mem Retained Allocs    % Dur
===============================================================================================================================
v(labels: ["company"])                                          1       0   88000   29.126ms   11.25MB  10.00MB     33    12.62
in()                                                             1   88000  747988  136.318ms   80.00MB  70.00MB     19    59.04
has_label("country")                                            1  747988   88000   65.371ms       80B  -80.00MB      1    28.31
count()                                                          1   88000       1      375ns        0B        0B      0     0.00
```

(real figures from a 110k-element dataset, `.profile_with(ProfileType::Memory)`: `in()` has a
large fan-out, each input vertex expanding to 8-9 output vertices on average, written into one
amortized-growth output buffer. `has_label("country")`'s `-80.00MB` `Retained` is a genuine
negative delta: it drops `in()`'s large intermediate output as it filters, so it frees far more
than it allocates.)

- **`Retained`** is the **net** figure: live bytes at the step's exit minus live bytes at its
  entry. It is `MemoryMetrics::bytes_retained`, and it can be **smaller** than `Mem` (gross)
  whenever the step freed more than it kept (the reallocation churn described below), and it can
  even be **negative** — a step that frees more than it allocates (for instance, one that drops a
  large intermediate the *previous* step built) genuinely shows a negative delta, and this is
  reported honestly rather than clamped to `0`, as `has_label("country")`'s `-80.00MB` above shows.
  For `in()`, gross (80.00MB) is only modestly larger than retained (70.00MB): about 10MB of that
  80MB was allocated and freed again within the step's own execution (the shared output buffer's
  amortized-doubling growth), not memory the step's output still holds by the time it hands off to
  the next step — a tight `Mem`/`Retained` gap like this, together with a low `Allocs` count
  relative to output size, is the signature of a step writing into one reused buffer rather than
  allocating per item.
- **`Allocs`** is `MemoryMetrics::alloc_count`: the number of distinct calls the step made to
  the allocator (`alloc`/`alloc_zeroed`, plus any `realloc` that grew a buffer). A step that does a
  handful of large, deliberate allocations (`reserve()`d once, filled once, or grown by a shared
  buffer's own amortized doubling — 19 allocations for 747,988 output items above) has a low
  `Allocs` relative to its output size — efficient and expected. A step whose `Allocs` count runs
  into the hundreds of thousands for tens of thousands of output items is very likely allocating
  per-item or per-small-batch, which is exactly the structural symptom a large `Mem`/`Retained`
  gap usually traces back to.

Together, `Retained` and `Allocs` turn "this step's `Mem` figure looks huge" into a diagnosable
statement: high `Mem`, low `Retained`, high `Allocs` reads as "high churn, low net retention" —
a step reallocating a growing buffer many times over — rather than a flat, unexplained number.

Both columns read `-` under `Estimated` (the `size_of`-based path has no allocator to draw them
from), and neither column exists at all — not even as `-` — under a bare `.profile()`, since the
`Mem` column itself isn't rendered without `ProfileType::Memory`.

**This is a lightweight, always-available, in-process diagnostic, not a replacement for external
profiling tools.** It tells you *that* a step is churning and roughly *how much*, at the whole-step
granularity; it does not attribute any individual allocation to a call site (e.g. "this came from
`Vec::push` at line 107"), and it has no peak/high-water-mark figure (the maximum live bytes at any
point *during* a step, as opposed to just at its entry and exit). For that level of detail, reach
for `valgrind --tool=massif`, `heaptrack`, or a sampling allocator profiler — this feature exists so
you rarely need to reach for those tools for a first-pass diagnosis, not so you never do.

## Summary

| | Scope | Cost when unused | Accuracy |
|---|---|---|---|
| `graph.memory_usage()` | The whole graph's storage | N/A — never runs on the query path | Estimate (capacity-based) |
| A bare `.profile()` (no `memory` section) | One query's steps, timing only | Zero — no memory collection at all | N/A — no memory data |
| `.profile_with(ProfileType::Memory)`, `Estimated` | One query's steps | Zero when `ProfileType::Memory` isn't requested | Estimate, ~10-30% divergence possible |
| `.profile_with(ProfileType::Memory)`, `Tracked` | One query's steps | A small, constant, always-on cost per allocation once `alloc-tracking` is installed, plus the per-call cost of requesting `ProfileType::Memory` | Exact (`Mem`, gross); `Retained`/`Allocs` add net and churn figures |
