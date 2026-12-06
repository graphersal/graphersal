// The engine boundary of the playground.
//
// The UI talks to the graph engine ONLY through the interface documented here. There are two
// implementations, and `index.js` picks one at start:
// - `wasm-engine.js`: the Graphersal library compiled to WebAssembly (crates/graphersal-wasm),
//   running in a module Web Worker (`worker.js`); the static playground;
// - `http-engine.js`: the CLI's DEV server (`graphersal --graph <src> --server`, unstable, local
//   only), chosen when `GET /api/info` on the serving origin answers as a Graphersal dev server.
// Both run the same Rust session code (crates/graphersal-session), so the answers have the same
// shapes. Every method is async.
//
// The shapes below are the engine's own (snake_case, the Rust map/JSON shape of `Execution` and
// `TraversalMetrics`); see `book/src/users_guide/profiling_and_execute.md` and book/src/users_guide/
// profiling_and_execute.md. When this file and the Rust code disagree, the Rust code wins.

/**
 * @typedef {Object} SampleGraph
 * @property {string} kind         'empty' | 'modern' | 'large' | 'tree' (the argument of `loadGraph`).
 * @property {string} title        Display name.
 * @property {string} description  One or two sentences for the start page.
 * @property {boolean} available   False when this engine cannot build it.
 * @property {string} [reason]     Why it is unavailable.
 */

/**
 * @typedef {Object} GraphInfo
 * @property {string} name          Display name of the loaded graph.
 * @property {string} kind          'empty' | 'modern' | 'large' | 'tree' | 'file'.
 * @property {number} vertex_count
 * @property {number} edge_count
 * @property {string|null} schema_mode  'none' | 'open' | 'closed' when the graph stores a schema.
 * @property {number} [saved_queries]  How many saved queries the graph's catalog holds.
 * @property {string[]} [warnings]  Non-fatal notes from loading.
 */

/**
 * @typedef {Object} ExecuteOptions
 * Options of `execute(script, opts)`. Keys are snake_case like the engine's.
 * @property {boolean} [profile=false]        Collect TraversalMetrics for a traversal without a terminal.
 * @property {string[]} [profile_types=[]]    Extra metric sections, e.g. ['memory'] (ProfileType.Memory).
 * @property {number} [max_rows=100]          Display limit: top-level results shown (data is never cut).
 * @property {number} [max_items=100]         Display limit: items shown of every nested collection.
 * @property {boolean} [no_limit=false]       Display everything.
 * @property {string} [spelling='snake']      Step names in the profile and errors: 'snake' or 'camel'.
 * @property {boolean} [subgraph_degrees=false]  Add `vertexInDegree`/`vertexOutDegree` to the
 *   response's `subgraph`.
 * @property {number} [subgraph_max_elements=50000]  Most vertices + edges of the response's
 *   `subgraph` (the Graph panel's "Query result"; at most 200 000).
 */

/**
 * @typedef {Object} TableData
 * @property {string[]} columns
 * @property {Array<Array<*>>} rows  Cell values: scalars, or nested arrays/objects (rendered as JSON).
 */

/*
 * ---------------------------------------------------------------------------------------------
 * EXTENSIBILITY RULE. Every key is snake_case. A future ProfileType adds a NEW optional section
 * to each Metrics (as `memory` did); existing fields never change meaning or shape. Consumers
 * (this UI included) must ignore unknown keys and render an optional section only when it is
 * present: an optional section is ABSENT (no key), never null. A profile may be present together
 * with `error`: it is the partial profile up to the failure, and `error.step_id` (same numbering
 * as `Metrics.id`) marks the failing step.
 *
 * STEP IDS. Static positions in the optimized plan, not per-traverser occurrences. A top-level
 * step is its index ("3"); a step inside a child traversal alternates step index and child
 * traversal index: `<step>.<child>.<step>...` ("3.1.0" = top-level step 3, its child traversal 1,
 * step 0 in it). Children of a step are numbered in order: arguments first (union/coalesce/choose
 * branches, where/local/repeat bodies, ...), then modulator arguments (by(...), ...).
 * ---------------------------------------------------------------------------------------------
 */

/**
 * @typedef {Object} EngineError
 * The engine's error map.
 * @property {string} message   One line, plain text.
 * @property {string} [help]    The engine's `help()` text: how to fix the query.
 * @property {string} diagnostic The full rendered diagnostic (what the CLI prints).
 * @property {string} [step_id] Runtime errors: the failing step, numbered like `Metrics.id`.
 * @property {Array<{id:string, name:string}>} [step_path]  Runtime errors: from the outermost step
 *   to the failing one, e.g. [{id: "1", name: "union(...)"}, {id: "1.1.1", name: "property(\"x\")"}].
 * @property {{line:number, column:number}} [position]  Script errors (parse, unknown function):
 *   1-based position in the script, when Rhai knows it.
 */

/**
 * @typedef {Object} MemoryMetrics
 * Optional section of Metrics, present with profile_types ['memory'].
 * @property {number} bytes_materialized   Heap bytes the step newly owns.
 * @property {number|null} bytes_retained  Net retained bytes; null unless `source` is "tracked".
 * @property {number|null} alloc_count     Allocator calls; null unless `source` is "tracked".
 * @property {'estimated'|'tracked'} source  "tracked" in the browser build (the module installs
 *   the counting allocator), "estimated" (size_of based) where no allocator hook is installed.
 */

/**
 * @typedef {Object} Metrics
 * One step of the optimized plan.
 * @property {string} id                   Static plan position ("3", "3.1.0"; see STEP IDS).
 * @property {string} name                 Plain step text as in the optimized plan, e.g. `v(labels: ["person"]).count()`.
 * @property {number} duration_ns
 * @property {number} percent_duration     Share of the total duration.
 * @property {{traverser_count:number, element_count:number}} counts
 *   traverser objects out, and the logical traversers they stand for (sum of bulks).
 * @property {number} calls
 * @property {number} count_in
 * @property {Metrics[]} nested            Steps of child traversals (`where`, `by`, `repeat` bodies, ...).
 * @property {{min_duration_ns:number, max_duration_ns:number}} [timing]  Optional: once the step completed a call.
 * @property {{total_loops:number, max_depth:number, avg_loops_per_traverser:number}} [loops]  Optional: `repeat()` only.
 * @property {string} [path_recording]     Optional: the step's path recording mode ("full", "labels(a,b)").
 * @property {MemoryMetrics} [memory]      Optional: with ProfileType Memory.
 */

/**
 * @typedef {Object} TraversalMetrics
 * @property {number} duration_ns
 * @property {Metrics[]} metrics
 * @property {string[]} optimizer_rules_applied  Rules that rewrote the plan (may be empty).
 * @property {{peak_bytes:number, limit_bytes:number, limit:string, source:'estimated'|'tracked'}} [query_memory]
 *   Optional: the most memory the run held at once, against the per-query limit `limit`
 *   (`traversal.max_materialized_bytes`), never the process ceiling. Present on every profile
 *   of a run that started; the Profile panel shows it as the "Peak memory" line.
 */

/**
 * @typedef {Object} Execution
 * What the `execute(opts)` terminal returns, in the Rust map shape.
 * @property {Array<*>} results              What `to_list()` would return (data, never cut).
 * @property {EngineError|null} error        A runtime error is part of the object, not a throw.
 * @property {TraversalMetrics|null} profile When requested; partial when `error` is set.
 * Whether the run changed the graph is `ExecuteResponse.mutated`.
 */

/**
 * @typedef {Object} ExecuteResponse
 * The boundary's answer to `execute(script, opts)`: the engine's Execution plus its display.
 * @property {boolean} ok                 `!execution.error`.
 * @property {string} terminal            How the script ended: 'execute' (explicit, or a traversal
 *   without a terminal), 'to_list', 'next', 'iterate', 'profile', 'to_table', 'to_json',
 *   'to_markdown', 'visualize', 'value' (any other script value), 'unknown' (failed before it ran).
 * @property {boolean} implicit           The traversal had no terminal and ran as execute().
 * @property {boolean} mutated            The script committed a change to the graph (exact: the
 *   graph's commit sequence number advanced; a failed, rolled-back statement does not count).
 * @property {{data:boolean, schema:boolean, definitions:boolean}} changes  What the committed run
 *   changed: the data, the stored schema (`set_schema`, `patch_schema`) and/or the catalog of
 *   saved queries (`define_query`, `drop_query`, ...); all false when nothing was kept.
 * @property {{vertices:number, edges:number, text:string}} [change_summary]  Only when the
 *   committed run changed the data: the net vertex and edge count changes (after minus before)
 *   and both as one line (`+3 vertices, +2 edges`; empty when neither count moved).
 * @property {Execution} execution
 * @property {{table:TableData, json:string, raw:string, notice:?string, total_rows:?number}|null} display
 *   `execution.results` rendered within the display limits (null when the script failed). `raw`
 *   is the engine's own visualizer output (what the CLI prints).
 * @property {GraphView|null} subgraph  Elements the results refer to (at most
 *   `subgraph_max_elements`, default 50 000, and a byte bound; `truncated` and `stoppedBy`
 *   'elements' | 'bytes' when there are more), as columns.
 * @property {string} [preferred_view]    'raw' | 'json' when the script asked (to_table/to_json).
 * @property {number} elapsed_ms          Time spent in the engine.
 * @property {GraphInfo} graph            The graph after the run (counts may have changed).
 */

/**
 * @typedef {Object} GraphView
 * What is drawn, as columns (`CompactGraph` of graphersal-session; js/graph-data.js): no
 * properties, the inspector fetches them per element with `element(kind, id)`.
 * @property {string[]} vertexIds
 * @property {Uint32Array} vertexLabel   Per vertex: index of its primary label in `labels`.
 * @property {Array<string|null>} vertexName  Per vertex: its `name` property as text (the caption).
 * @property {string[]} edgeIds
 * @property {Uint32Array} edgeSource    Per edge: index of its out-vertex in the vertex columns.
 * @property {Uint32Array} edgeTarget    Per edge: index of its in-vertex.
 * @property {Uint32Array} edgeLabel     Per edge: index of its label in `labels`.
 * @property {string[]} labels           The label table (vertex and edge labels).
 * @property {boolean} truncated         More exists than is drawn.
 * @property {number} totalNodes
 * @property {number} totalEdges
 * @property {'elements'|'bytes'} [stoppedBy]  A result's subgraph: which limit stopped it.
 * @property {number} [matchedNodes]  Only with a filter: vertices that pass it, counted exactly
 *   before the maxNodes cut (for a neighbourhood: of the neighbourhood as computed).
 * @property {number} [matchedEdges]  Only with a filter: edges that pass it (both endpoints
 *   visible), before the maxEdges cut. "Filtered: matchedNodes of totalNodes".
 * @property {Uint32Array} [vertexInDegree]   Only when asked (`degrees: true`): per vertex, its
 *   incoming edges in the WHOLE graph (not only the drawn or filtered ones; every parallel edge
 *   counts; a self-loop counts once in and once out). Total degree = in + out.
 * @property {Uint32Array} [vertexOutDegree]  Only when asked: per vertex, its outgoing edges.
 */

/**
 * @typedef {Object} GraphFilterCondition
 * @property {string} key  The property key.
 * @property {'eq'|'neq'|'lt'|'lte'|'gt'|'gte'|'between'|'contains'|'starts_with'|'ends_with'|'regex'|'exists'|'missing'} op
 * @property {*} [value]  Taken literally (a number stays a number, a string a string); none for
 *   `exists`/`missing`; `[low, high]` for `between` (low inclusive, high exclusive, the engine's
 *   `P.between`); a string for the text operators (`regex`: Rust regex dialect, unanchored).
 *   When the graph's schema (mode open/closed) declares the key for that label, the value is
 *   coerced like a write (`"2024-01-01"` compares as a date for a key declared `date`).
 */

/**
 * @typedef {Object} GraphFilter
 * What the Graph panel draws (applied by the engine BEFORE the maxNodes/maxEdges cut; omit the
 * filter to draw everything). Errors (unknown op, wrong value shape, bad regex, a value the
 * schema cannot coerce) reject with a message naming `vertices.<label>[i] (key "k", op "o")`.
 * @property {Object<string, GraphFilterCondition[]>|null} [vertices]  label -> conditions (one
 *   label's conditions are AND). What an UNLISTED label does is `otherVertices`.
 * @property {'visible'|'hidden'} [otherVertices]  Default 'hidden' when `vertices` is given,
 *   'visible' when it is absent/null (no field at all: every label, no conditions).
 *   'hidden' (allow list): a listed label is visible, an unlisted one hidden; labels are OR, a
 *   vertex with several labels is shown when any of its labels is listed with conditions that
 *   hold. 'visible' (restrictions): every label is visible unless `hiddenVertices` names it; a
 *   listed label's conditions restrict the vertices carrying it (a label listed without
 *   conditions restricts nothing); a vertex with several labels is shown when none of them is
 *   hidden and the conditions of every listed one hold. The engine never enumerates the
 *   graph's labels for this form (one scan of the elements), so it covers labels the
 *   statistics do not list.
 * @property {string[]} [hiddenVertices]  Labels hidden in either form (wins over a listing).
 * @property {Object<string, GraphFilterCondition[]>|null} [edges]  The same for edge labels,
 *   with `otherEdges` and `hiddenEdges`. A hidden vertex always hides its edges.
 * @property {'visible'|'hidden'} [otherEdges]
 * @property {string[]} [hiddenEdges]
 * @property {boolean} [hideIsolated=false]  Also hide vertices left without a visible edge.
 */

/**
 * @typedef {GraphView} SelectionView
 * A drawing selected from the graph (`neighbourhood`, `labelSample`): a GraphView whose totals
 * count the whole graph, plus:
 * @property {number[]} seeds        Indices of the vertices the request started from.
 * @property {string[]} missing      Requested ids that name no vertex (any more).
 * @property {number} hiddenEdges    Edges from drawn vertices to vertices not drawn (with a
 *   filter: only edges the filter shows, to vertices the filter shows).
 * @property {{nodes:number, edges:number, vertexIds:string[]}} [unfiltered]  A filtered
 *   neighbourhood before its filter (after the limits): the strip's "X of Y" and the vertex set
 *   to keep (`{ids: [], keep: vertexIds, hops: 0}`) when the filter changes or a vertex is
 *   expanded, so vertices the filter hid come back.
 * @property {{vertices:number, edges:number, complete:boolean}} [leftOut]  A neighbourhood the
 *   limits cut: vertices within the depth and edges between drawn vertices that are not drawn.
 * @property {{kind:'vertices'|'edges', shown:number, total:number, complete:boolean}} [sample]
 *   A label sample: how many matching elements are drawn of how many.
 */

/**
 * @typedef {Object} MetaGraph
 * The label meta-graph (`metaGraph()`): vertex labels with their vertex counts (by primary
 * label), label pairs with their edge counts.
 * @property {Array<{label:string, count:number}>} labels  The largest labels (at most 40); '' is
 *   the unlabeled vertices.
 * @property {{labels:number, count:number}|null} other     The remaining labels as one node.
 * @property {Array<{label:string, from:number, to:number, count:number}>} edges  Label pairs (at
 *   most 200, largest first); `from`/`to` index `labels`, `labels.length` is `other`.
 * @property {number} otherPairs @property {number} otherEdges  Pairs (and their edges) not listed.
 * @property {number} labelTotal @property {number} vertexCount @property {number} edgeCount
 * @property {number} scannedEdges @property {boolean} complete  Every edge was counted.
 */

/**
 * @typedef {Object} LayoutStatus
 * A force layout job of the engine (`layoutStart`, `layoutStep`, `layoutCancel`).
 * @property {number} job
 * @property {'running'|'done'|'cancelled'} state
 * @property {number} iterations        Done so far.
 * @property {number} totalIterations   Planned.
 * @property {number} progress          0..1.
 * @property {number} elapsedMs         Time spent in iterations.
 * @property {number} vertexCount
 * @property {boolean} cached           Answered from the engine's cache of finished layouts.
 * @property {Float32Array} [positions] `x, y` per vertex, when the job is no longer running
 *   (centred; the median edge is 70 units long).
 */

/**
 * @typedef {Object} GraphElement
 * One element as the inspector shows it (`element(kind, id)`).
 * @property {'vertex'|'edge'} kind
 * @property {string} id
 * @property {string} label            Primary label ('' when unlabeled).
 * @property {string[]} [labels]       A vertex's full label set.
 * @property {number} [inDegree]       A vertex's number of incoming edges (in the whole graph).
 * @property {number} [outDegree]      A vertex's number of outgoing edges (in the whole graph).
 * @property {string} [source]         An edge's out-vertex id.
 * @property {string} [target]         An edge's in-vertex id.
 * @property {Object<string,*>} properties
 */

/**
 * @typedef {Object} SchemaView
 * @property {TableData} table   One row per (element kind, label, property path): columns
 *   element, label, property (`address.zip`, `roles[].name`), type, required, nullable,
 *   constraints, notes.
 * @property {string} json       The schema in its JSON format (indented text).
 * @property {string} mermaid    Mermaid source of the schema diagram (nested objects as entities).
 * @property {{nodes:Array<{id:string,label:string,count?:number,properties:Object<string,string>}>,
 *             edges:Array<{id:string,label:string,source:string,target:string,properties:Object<string,string>}>}} graph
 *   The schema as a graph: vertex labels as nodes (with their element counts), edge labels (per
 *   connection) as edges.
 * @property {string} mode       'none' | 'open' | 'closed' (a stored schema), or 'inferred'.
 * @property {'stored'|'inferred'} source Whether the graph stores the schema or it is inferred.
 * @property {boolean} truncated More labels than the views show (the first 300 are shown).
 * @property {number} total_labels
 */

/**
 * @typedef {Object} SchemaValidation
 * What `validateSchema` / `validateSchemaPatch` return; nothing is applied.
 * @property {{mode:string, elements_checked:number, violating_elements:number,
 *             total_violations:number, omitted_violations:number,
 *             groups:Array<{kind:string, element:string, label:string, field:string|null,
 *                           example_field:string|null, detail:string|null, count:number, sample_ids:string[],
 *                           omitted_ids:number}>}} violations
 * @property {SchemaChange[]} diff  The changes from the stored schema.
 * @property {boolean} compatible   Every change is backward compatible.
 */

/**
 * @typedef {Object} SchemaChange
 * @property {string} kind  'mode_changed' | 'label_added' | 'property_added' | 'type_changed' | ...
 * @property {string|null} element  'vertex' | 'edge' (null for mode/meta).
 * @property {string|null} label
 * @property {string|null} path  `$`, `$.address.zip`, `$.tags[*]`, or a connection.
 * @property {string|null} before
 * @property {string|null} after
 * @property {boolean} compatible
 */

/**
 * @typedef {Object} Completion
 * @property {string} name        Preferred spelling (snake_case).
 * @property {string[]} aliases   Other spellings (camelCase, `in_` for `in`, ...).
 * @property {string} receiver    What it is called on: 'traversal', 'P', 'TextP', 'By', 'Map', ...
 * @property {number[]} arities   Registered argument counts.
 * @property {string[]} [signatures] Parameter lists per overload, e.g. `(arg1: array)`.
 * @property {string} doc         The doc comment registered with the function ('' when none).
 */

/**
 * @typedef {Object} MemoryUsage
 * The DSL's `g.memory_usage()` map: an estimate of the graph's own footprint.
 * @property {number} structure_bytes
 * @property {number} index_bytes
 * @property {number} property_bytes
 * @property {number} total_bytes
 * @property {number} total_mb
 */

/**
 * @typedef {Object} StatisticsView
 * What `statistics()` returns (the Statistics tab of the Profile panel). Two sources side by side:
 * the graph's data counts and footprint, and the limits a query runs under.
 * @property {{vertex_count:number, edge_count:number,
 *             vertex_labels:Array<{label:string, count:number, primary:number}>,
 *             edge_labels:Array<{label:string, count:number}>,
 *             vertex_label_total:number, edge_label_total:number, truncated:boolean}|null} statistics
 *   `g.statistics()`: `count` = vertices carrying the label anywhere in their label set, `primary`
 *   = those whose first label it is; ordered by count, at most 50 labels per kind (`truncated`).
 * @property {MemoryUsage|null} memory  The graph's own footprint (`g.memory_usage()`).
 * @property {{models:Array<{name:string, model:string, dimension:number, bytes:number, default:boolean}>,
 *             memory?:{live_heap_bytes?:number, rss_bytes?:number, peak_rss_bytes?:number,
 *               wasm_memory_bytes?:number, source:string, used_bytes?:number, used_tracked?:boolean,
 *               limit_bytes?:number, limit_source?:string, used_percent?:number,
 *               segments?:Array<{name:string, bytes:number}>,
 *               compression?:{plain_bytes:number, stored_bytes:number},
 *               estimate_above_heap?:boolean, limit_error?:string},
 *             ai_chat?:Object}} process
 *   Memory beside the graph. `memory` (added by the host, volatile) is the whole process and
 *   its ceiling bar, computed in Rust (`graphersal_session::process::MemoryBar`): `used_bytes`
 *   (the tracked live heap, else the known segments: `used_tracked` false), `limit_bytes` and
 *   `used_percent` (absent without a ceiling), `limit_source` (`configured`, `cgroup`, `physical`,
 *   `wasm`, `none`, `unknown`), `segments` (`structure`, `properties`, `compressed`, `indexes`,
 *   `models`, then `other` when tracked). Rendered by `js/memory-bar.js`.
 * @property {{presets:{options:Object<string,*>, script_limits:Object<string,number>, script_timeout_ms:number|null},
 *             defaults:Object<string,*>}} limits
 *   `presets`: what the host applies to every query (the dev server's `--timeout`, `--max-*`, ...;
 *   empty in the WebAssembly playground); `defaults`: the engine's default of every traversal limit
 *   option no preset sets (a query may still set one with `g.with(..)`).
 */

/**
 * @typedef {Object} EngineInfo
 * @property {string} name     'wasm' or 'server' (the dev server).
 * @property {string} version  The engine version.
 * @property {boolean} memoryTracked  Memory profiles report exact ("tracked") figures.
 * @property {boolean} [server]  Dev server mode: one graph (no graph choice), Stop cancels on the
 *   server, `saveToSource()` exists.
 * @property {boolean} [saveable]  Dev server: the graph came from a `--graph` file that
 *   `saveToSource()` writes back.
 * @property {string|null} [source]  Dev server: that file's path.
 * @property {Object|null} [ai]  Dev server started with `--ai FILE`: the AI Chat's `{provider,
 *   model, read_only, sends_data_to, max_tool_calls_per_turn}` (never the key); null or absent otherwise.
 */

/**
 * The interface every engine implements. This class is documentation and a guard: its methods
 * reject, so a missing override fails loudly instead of silently returning `undefined`.
 * @abstract
 */
export class Engine {
  /** @returns {Promise<EngineInfo>} */
  async info() { throw notImplemented('info'); }

  /** @returns {Promise<SampleGraph[]>} */
  async listSampleGraphs() { throw notImplemented('listSampleGraphs'); }

  /**
   * Replaces the current graph. A graph file starts WITHOUT the previous graph's schema; the
   * optional `schemaFile` (JSON in the schema format, not with a snapshot) is set on the new
   * empty graph first and the data imported against it as one unit (a violation rejects, the
   * current graph stays).
   * @param {{kind:'empty'|'modern'|'large'|'tree'|'file', file?:File, schemaFile?:File}} request
   * @returns {Promise<GraphInfo>}
   */
  async loadGraph(request) { throw notImplemented('loadGraph'); }

  /** @returns {Promise<GraphInfo|null>} The loaded graph, or null before `loadGraph`. */
  async graphInfo() { throw notImplemented('graphInfo'); }

  /**
   * Runs a DSL script against the current graph. A traversal left without a terminal runs as
   * `execute(opts)`: results and, with `opts.profile`, metrics in one run. Explicit terminals
   * (`to_list()`, `next()`, `profile()`, `to_table()`, `execute(...)`, ...) are honoured. Never
   * rejects for a failing query: the failure is `execution.error`. Rejects only for engine faults
   * and when the run is stopped (`StoppedError`).
   * `runId` names the run for `stop(runId)` (the dev server cancels exactly that run).
   * @param {string} script
   * @param {ExecuteOptions} [opts]
   * @param {{runId?: number}} [run]
   * @returns {Promise<ExecuteResponse>}
   */
  async execute(script, opts, run) { throw notImplemented('execute'); }

  /** @returns {Promise<SchemaView>} */
  async schema() { throw notImplemented('schema'); }
  /** The schema views of `schema` (an object or JSON text: the editor's draft), with the graph's label counts. */
  async schemaViewOf(schema) { throw notImplemented('schemaViewOf'); }

  /**
   * Elements to draw for the whole graph, at most `limits.maxNodes` vertices (the first ones)
   * and the edges between them (at most `limits.maxEdges`), as columns without properties.
   * With `filter`, the engine applies it first and then cuts (the first `maxNodes` VISIBLE
   * vertices: in storage order, or labels in name order for the allow-list form;
   * `matchedNodes`/`matchedEdges` count all that pass).
   * `limits.degrees: true` adds `vertexInDegree`/`vertexOutDegree`. Without filter and degrees
   * it costs what it always did. Rejects for an invalid filter.
   * @param {{maxNodes?:number, maxEdges?:number, degrees?:boolean}} [limits]
   * @param {GraphFilter|null} [filter]
   * @returns {Promise<GraphView>}
   */
  async graphView(limits, filter) { throw notImplemented('graphView'); }

  /**
   * The Rhai query that selects the vertices and edges `filter` shows (before any limit), for
   * "Open as query": `#{ vertices: g.v()....to_list(), edges: g.e()....to_list() }`, keys and
   * values escaped as Rhai literals. Rejects for an invalid filter.
   * @param {GraphFilter} filter
   * @returns {Promise<string>}
   */
  async graphFilterQuery(filter) { throw notImplemented('graphFilterQuery'); }

  /**
   * The vertices within `hops` steps (the depth, 1 to 5) along `direction` ('both', 'out',
   * 'in') of the centre `ids`, plus the vertices `keep` (a drawing being expanded), and the edges
   * between them; bounded by `maxNodes` / `maxEdges` (`leftOut: {vertices, edges, complete}`
   * says what the limits cut). Rejects for an unknown id or a depth above 5. `filter` is a
   * DISPLAY filter: the neighbourhood is computed as without it (limits and `leftOut`
   * unchanged), then hidden vertices/edges are dropped (`matchedNodes`/`matchedEdges` = what is
   * left, `unfiltered` = what there was; a hidden centre vertex is dropped too; `hiddenEdges`
   * counts what the filter shows). `degrees: true` adds the degree columns.
   * @param {{ids:string[], hops?:number, direction?:string, keep?:string[], maxNodes?:number, maxEdges?:number, degrees?:boolean}} request
   * @param {GraphFilter|null} [filter]
   * @returns {Promise<SelectionView>}
   */
  async neighbourhood(request, filter) { throw notImplemented('neighbourhood'); }

  /**
   * A sample (the first matches in storage order) of the vertices of some primary labels
   * (`{vertices: {labels, exclude?}}`, `exclude`: every label not listed) or of the edges of one
   * label pair (`{edge: {label, from?, to?}}`, `from`/`to` label filters).
   * @param {Object} request  Also `maxNodes`, `maxEdges`, `degrees` (the degree columns).
   * @returns {Promise<SelectionView>}
   */
  async labelSample(request) { throw notImplemented('labelSample'); }

  /** @returns {Promise<MetaGraph>} The label meta-graph. */
  async metaGraph() { throw notImplemented('metaGraph'); }

  /**
   * One element with its properties, for the inspector (drawings carry none).
   * @param {'vertex'|'edge'} kind @param {string} id
   * @returns {Promise<GraphElement|null>} null when it does not exist (any more).
   */
  async element(kind, id) { throw notImplemented('element'); }

  /**
   * One element for the property editor (js/element-editor.js), its values in the TYPED form
   * `{type, value}` (crates/graphersal-session `edit.rs`: `int64` as decimal text, `float64` a
   * number or "NaN"/"Infinity"/"-Infinity", `uuid` its canonical text, `array` a list of typed
   * values, `object` a list of `[key, typed]` pairs, `null` without `value`).
   * @param {'vertex'|'edge'} kind @param {string} id
   * @returns {Promise<{kind:string, id:string, label:string, labels:string[], source?:string,
   *   target?:string, properties:Array<[string, object]>, readOnly:string|null}|null>}
   *   `readOnly`: why the graph cannot be written now (a read-only view, a backup, maintenance
   *   mode), else null; null when the element does not exist (any more).
   */
  async elementForEdit(kind, id) { throw notImplemented('elementForEdit'); }

  /**
   * The property editor's Save: writes the changed (`set`) and removed (`remove`) top-level
   * properties of one element as ONE unit, validated by the engine; any failing key refuses the
   * whole update. `validateOnly: true` runs it as a dry run (nothing committed).
   * @param {{kind:string, id:string, set:Array<[string, object]>, remove:string[], validateOnly?:boolean}} request
   * @returns {Promise<{ok:true, changed:boolean, element:object} | {ok:false, errors:Array<{field:string, message:string, help?:string}>}>}
   *   `field`: the top-level key a failure belongs to, or 'general'.
   */
  async updateElement(request) { throw notImplemented('updateElement'); }

  /**
   * The labels the Graph panel's edit mode offers for a new element (crates/graphersal-session
   * `create.rs`): the schema's declared labels first, then the graph's own; for an edge only the
   * declared labels whose `connections` allow the pair (`*` matches all; any label of an endpoint
   * matches) and, outside mode `closed`, the graph's other edge labels and the declared labels that
   * connect other labels (`connects: false`).
   * @param {{kind:'vertex'} | {kind:'edge', from:string, to:string}} request
   * @returns {Promise<{kind:string, mode:string, free:boolean, readOnly:string|null,
   *   labels:Array<{label:string, declared:boolean, count:number, connects:boolean|null}>}>}
   *   `free`: a label may be typed by hand (false in mode `closed`).
   */
  async labelChoices(request) { throw notImplemented('labelChoices'); }

  /**
   * Creates a vertex or an edge as ONE unit, validated by the engine; values in the typed form
   * (see `elementForEdit`). `validateOnly: true` is a dry run (nothing committed, no id used up).
   * @param {{kind:'vertex', labels:string[], id?:string, properties:Array<[string, object]>, validateOnly?:boolean}
   *   | {kind:'edge', label:string, from:string, to:string, id?:string, properties:Array<[string, object]>, validateOnly?:boolean}} request
   * @returns {Promise<{ok:true, created:boolean, element:object|null,
   *   drawn:{kind:string, id:string, label:string, caption:string|null, source?:string, target?:string}|null}
   *   | {ok:false, errors:Array<{field:string, message:string, help?:string}>}>}
   *   `field`: a property key, 'label', 'id', 'from'/'to' or 'general'.
   */
  async createElement(request) { throw notImplemented('createElement'); }

  /**
   * Deletes a vertex (with its edges) or an edge as ONE unit; `validateOnly: true` only counts
   * the edges a vertex would take with it.
   * @param {{kind:'vertex'|'edge', id:string, validateOnly?:boolean}} request
   * @returns {Promise<{ok:true, deleted:boolean, edges:number} | {ok:false, errors:Array<{field:string, message:string}>}>}
   */
  async deleteElement(request) { throw notImplemented('deleteElement'); }

  /**
   * Starts the engine's force layout of a drawing (Barnes-Hut, ForceAtlas2-style; see
   * js/graph/layout-client.js, which drives it) and runs its first slice.
   * @param {{vertexCount:number, edgeSource:Uint32Array, edgeTarget:Uint32Array}} input
   *   The drawing's topology (a view's index columns).
   * @param {{budgetMs?:number, seed?:number, iterations?:number}} [options]
   * @returns {Promise<LayoutStatus>}
   */
  async layoutStart(input, options) { throw notImplemented('layoutStart'); }

  /**
   * Runs the next slice of layout `job` (at most `budgetMs`, at least one iteration).
   * @returns {Promise<LayoutStatus>}
   */
  async layoutStep(job, budgetMs) { throw notImplemented('layoutStep'); }

  /**
   * Cancels layout `job`; the answer carries the positions reached so far.
   * @returns {Promise<LayoutStatus>}
   */
  async layoutCancel(job) { throw notImplemented('layoutCancel'); }

  /** @returns {Promise<Completion[]>} Every DSL function the engine registers. */
  async completions() { throw notImplemented('completions'); }

  /**
   * @returns {Promise<Object<string, string[]>>} The values of the DSL's token classes
   *   (`{Order: ['asc', 'desc', 'shuffle'], T: [...], ...}`), from the engine's registered getters.
   */
  async tokenValues() { throw notImplemented('tokenValues'); }

  /** @returns {Promise<MemoryUsage|null>} */
  async memoryUsage() { throw notImplemented('memoryUsage'); }

  /** @returns {Promise<StatisticsView>} Counts, memory footprint and limits (the Statistics tab). */
  async statistics() { throw notImplemented('statistics'); }

  /**
   * The schema methods of the engine (the same seven as in the DSL and the Rust API; schemas are
   * plain objects in the schema format). `getSchema` returns `null` without a stored schema and
   * never infers; `inferSchema` stores nothing.
   * @returns {Promise<Object|null>}
   */
  async getSchema() { throw notImplemented('getSchema'); }

  /**
   * Replaces the stored schema. `mode` ('none' | 'open' | 'closed', optional) replaces the
   * schema's own mode: `setSchema(await inferSchema(), 'closed')` freezes the structure.
   * @param {Object|string} schema @param {string} [mode] @returns {Promise<GraphInfo>}
   */
  async setSchema(schema, mode) { throw notImplemented('setSchema'); }

  /** @param {Object|string} patch JSON Merge Patch. @returns {Promise<Object>} The new schema. */
  async patchSchema(patch) { throw notImplemented('patchSchema'); }

  /** @param {Object|string} schema @returns {Promise<SchemaValidation>} */
  async validateSchema(schema) { throw notImplemented('validateSchema'); }

  /** @param {Object|string} patch @returns {Promise<SchemaValidation>} */
  async validateSchemaPatch(patch) { throw notImplemented('validateSchemaPatch'); }

  /** @returns {Promise<Object>} The schema the data satisfies (mode `none`). */
  async inferSchema() { throw notImplemented('inferSchema'); }

  /** @param {Object|string} schema @returns {Promise<{changes:SchemaChange[], compatible:boolean}>} */
  async diffSchema(schema) { throw notImplemented('diffSchema'); }

  /**
   * "Save graph": the graph as GraphSON 3.0 (`format` 'graphson', the default; keeps every value
   * type) or GraphML text and, separately, its stored schema as JSON text in the schema format
   * (`null` without one). Neither format carries the schema: loading the graph file together
   * with the schema file (`loadGraph({kind: 'file', file, schemaFile})`) restores elements,
   * types and schema. `warnings` name
   * what does not survive (for GraphML: undeclared uuid/array/object values come back as
   * strings).
   * With `format` 'snapshot' (only when `supportsSnapshots`): the bytes of a packed snapshot
   * (`.gsnap`, lossless, schema included) instead of `text`.
   * @param {'graphson'|'graphml'|'snapshot'} [format]
   * @returns {Promise<{format:'graphson'|'graphml'|'snapshot', text?:string, bytes?:Uint8Array, schema:string|null, warnings:string[]}>}
   */
  async saveGraph(format) { throw notImplemented('saveGraph'); }

  /** Whether `saveGraph('snapshot')` and loading `.gsnap` files work with this engine. */
  get supportsSnapshots() { return false; }

  /**
   * "Load schema": sets the current graph's schema from a schema JSON file. A graph loaded
   * from a file afterwards does NOT keep it (give the schema file with the graph file instead).
   * Rejects (nothing changes) on invalid JSON or data that violates the schema.
   * @param {File} file
   * @returns {Promise<GraphInfo>}
   */
  async loadSchema(file) { throw notImplemented('loadSchema'); }

  // ---------------------------------------------------------------- saved queries
  // The catalog of the graph (crates/graphersal-session/src/queries.rs has the JSON forms; the
  // models are js/saved-queries.js). A change is a commit like any other.

  /**
   * The saved queries (in `folder` and below it): `[{name, folder, description, params: [{name,
   * schema, default?, required, description?}], status: 'ok'|'error', error?}]`.
   * @param {string} [folder] @returns {Promise<Array<Object>>}
   */
  async listQueries(folder) { throw notImplemented('listQueries'); }

  /** The saved query `name` with `body`, `dialect`, `meta`; null when there is none. */
  async getQuery(name) { throw notImplemented('getQuery'); }

  /**
   * Defines or replaces a saved query from the editor's spec `{name, folder, description,
   * params: [{name, schema, default?}], body, replaces?}`. Never rejects for a refused
   * definition: `{ok: true, query}` or `{ok: false, errors: [{field, message, help?}]}`.
   */
  async defineQuery(spec) { throw notImplemented('defineQuery'); }

  /** Drops the saved query `name`: `{dropped}`. */
  async dropQuery(name) { throw notImplemented('dropQuery'); }

  /** Moves the saved query `name` into `folder` ('' = the root); resolves to its entry. */
  async moveQuery(name, folder) { throw notImplemented('moveQuery'); }

  /** The call text `g.query("name", #{..})` of a saved query with named arguments `args`. */
  async queryCallText(name, args) { throw notImplemented('queryCallText'); }

  /**
   * The preview of a call of the saved query `name` with named arguments `args`, run as a dry
   * run and rolled back (the run form shows it before running a query that writes): `{ok: true,
   * changes: {vertices_added, vertices_dropped, edges_added, edges_dropped, properties_set,
   * properties_removed, labels_changed, other}}` or `{ok: false, error}`.
   */
  async previewQuery(name, args) { throw notImplemented('previewQuery'); }

  /**
   * One run of the saved query `name` with the named arguments `params` (the profile API's
   * `query`; the dev server's `POST /api/v1/query`): the one answer envelope `{results,
   * columns?, mutated, changes, counters, commit_seq}` (results in the typed value encoding,
   * never cut). A failure rejects with an Error carrying `status` and `problem` (the RFC 9457
   * problem document: `detail`, `help`, `code`; `queryAnswer`).
   */
  async runSavedQuery(name, params) { throw notImplemented('runSavedQuery'); }

  /**
   * "Catalog ▸ Save catalog": the whole catalog (saved queries, compression rules, every other
   * kind) as JSON text (`{"definitions": [..]}`).
   */
  async saveCatalog() { throw notImplemented('saveCatalog'); }

  /**
   * "Catalog ▸ Load catalog": stores the definitions of a catalog file in one commit (replacing
   * those of the same kind and name; a compression rule re-encodes its values). A graph loaded
   * from a GraphSON/GraphML file afterwards keeps them.
   * @param {File} file @returns {Promise<{loaded:number, graph:GraphInfo}>}
   */
  async loadCatalog(file) { throw notImplemented('loadCatalog'); }

  /**
   * The compression rules with their current stats: `[{name, element, label, path, codec,
   * min_bytes, dictionary, stats: {compressed_values, plain_bytes, stored_bytes, dictionary_bytes}}]`.
   */
  async listCompressions() { throw notImplemented('listCompressions'); }

  /**
   * Defines or replaces a compression rule from the form's spec `{name, element, label, path,
   * min_bytes, dictionary, replaces?}`. Never rejects for a refused rule: `{ok: true, rule}` or
   * `{ok: false, errors: [{field, message, help?}]}`.
   */
  async defineCompression(spec) { throw notImplemented('defineCompression'); }

  /** Drops the compression rule `name` (its values are decompressed): `{dropped}`. */
  async dropCompression(name) { throw notImplemented('dropCompression'); }

  /** Rebuilds the rule's dictionary and re-encodes its values (no data change): its entry. */
  async recompress(name) { throw notImplemented('recompress'); }

  /**
   * Estimates compression rules for `{label, path, element?, codec?, min_bytes?, dictionary?}`
   * without changing the graph: `{ok: true, estimate: {values_found, string_values, histogram,
   * candidates: [{codec, min_bytes, dictionary, compressed_values, plain_bytes, stored_bytes,
   * dictionary_bytes, saved_bytes, ratio, current, decode_bytes_per_sec, ...}], best, current,
   * warnings, graphChanged: false, ...}}` or `{ok: false, errors: [{field, message, help?}]}`.
   */
  async estimateCompression(spec) { throw notImplemented('estimateCompression'); }

  /**
   * The property indexes with their current stats: `[{name, element, label, key, served,
   * stats: {entries, distinct_values, bytes} | null}]` (`stats` null when the storage does not
   * serve indexes).
   */
  async listIndexes() { throw notImplemented('listIndexes'); }

  /**
   * Creates a property index from the form's spec `{label, key, element?, name?}` (built from
   * the data in the same commit). Never rejects for a refused index: `{ok: true, index}` or
   * `{ok: false, errors: [{field, message, help?}]}`.
   */
  async createIndex(spec) { throw notImplemented('createIndex'); }

  /** Drops the property index `name`: `{dropped}`. */
  async dropIndex(name) { throw notImplemented('dropIndex'); }

  /**
   * The scheduled jobs (graphersal_session::jobs `jobs_view`): `{time_zone, store, jobs: [{name,
   * kind: "system"|"user", schedule, enabled, next_at, last: {started_at, duration_us, error} | null,
   * timeout_ms, memory_limit, scheduled, reason, runs, setting? (system), action?, query?, args?,
   * path?, run_on?, description?, effects?, served? (user)}]}` (`next_at`, `started_at`: RFC 3339 UTC instants).
   */
  async jobs() { throw notImplemented('jobs'); }

  /**
   * Defines or replaces a job of a user from the form's spec `{name, schedule, action, query?,
   * args?, path?, enabled?, timeout_ms?, description?}`: `{ok: true, job}` or `{ok: false,
   * errors: [{field, message, help?}]}`.
   */
  async defineJob(spec) { throw notImplemented('defineJob'); }

  /** Drops the job of a user `name`: `{dropped}`. */
  async dropJob(name) { throw notImplemented('dropJob'); }

  /** Switches job `name` on or off: its entry. */
  async setJobEnabled(name, enabled) { throw notImplemented('setJobEnabled'); }

  /** A system job's schedule (`null`: its built-in one): its entry. */
  async setJobSchedule(name, schedule) { throw notImplemented('setJobSchedule'); }

  /** Runs job `name` now: its entry (`last` = this run). */
  async runJobNow(name) { throw notImplemented('runJobNow'); }

  /** The runs of job `name` per bucket of `tier`: `{tier, buckets}`. */
  async jobHistory(name, tier) { throw notImplemented('jobHistory'); }

  /**
   * The memory report of the graph for a spec `{max_rows?, max_labels?, sample_every?, ...}`
   * (`{}`: a full report): `{ok: true, report}` or `{ok: false, error}` (graphersal_session's
   * `memory_report`; snake_case keys). Read-only.
   */
  async memoryReport(spec) { throw notImplemented('memoryReport'); }

  /**
   * A LAYER's changes against its base (graphersal_session's `layer_diff`; dev server `POST
   * /api/layer/diff`): `spec` = `{kinds?: 'vertex'|'edge'|[..], labels?: string|[string],
   * limit?: n}`; answers `{ok: true, diff: {added: [entry], removed: [entry], modified: [change],
   * truncated}}` or `{ok: false, error}` (entry `{kind, id, labels, properties, out?, in?}`,
   * change `{kind, id, base_labels, labels, out?, in?, properties: {name: {base?, layer?}}}`).
   * A plain graph answers an empty diff. Read-only. Model: js/layer-diff.js.
   */
  async layerDiff(spec) { throw notImplemented('layerDiff'); }

  /**
   * WebAssembly only (`engineInfo.layers`): freezes the loaded graph as the base and continues on
   * a layer over it: `{ok: true, info}` (the new graph info, with `layer`) or `{ok: false, error}`.
   * The memory store is closed (a layer has no store). The dev server's layer comes from its
   * command line.
   */
  async startLayer() { throw notImplemented('startLayer'); }

  /**
   * WebAssembly only: discards the layer `startLayer` started and continues on its base (kept as a
   * memory store again): `{ok: true, info}` or `{ok: false, error}`.
   */
  async dropLayer() { throw notImplemented('dropLayer'); }

  /**
   * Discards every change of the served layer (data, schema, catalog: graphersal_session's
   * `reset_layer`; dev server `POST /api/layer/reset`) and keeps serving it, now equal to its
   * base: `{ok: true, reset: {added, modified, removed: {vertices, edges}, schema, definitions},
   * info}` or `{ok: false, error}` (not a layer, read-only). One commit.
   */
  async resetLayer() { throw notImplemented('resetLayer'); }

  /**
   * The workload statistics of the graph: `{level, queries, properties, locks, jobs}`; with
   * `history` (`minutes`, `hours`, `days`) every row has `history: [{start, count, failed,
   * items, total_us, max_us}]` of that tier (chart data). Read-only.
   */
  async workloadReport(history) { throw notImplemented('workloadReport'); }

  /**
   * One page of the graph's system journal (graphersal_session's `journal`): `spec` =
   * `{after?, level?, since?, until?, source?, kind?, op?, origin?, limit?}` (`after` is the
   * cursor, `level` that level and the more severe ones, `source` a prefix); answers
   * `{records, next_after, truncated, more, notes}`, records oldest first, each `{seq, origin,
   * origin_seq, time (µs), level, source, kind, message, fields, op?, parent?, commit?,
   * principal?}`. Read-only; the WebAssembly playground reads its graph's in-memory journal
   * (or its store's), the dev server `GET /api/journal`.
   */
  async journal(spec) { throw notImplemented('journal'); }

  /**
   * The usage statistics of the dev server's MCP endpoint (`GET /api/mcp/stats`, kept in the
   * server's memory only); only the dev server with --mcp has them.
   */
  async mcpStats() { throw notImplemented('mcpStats'); }

  /**
   * The run administration of a server that turned it on (`info().adminRuns`): every queued or
   * running run, whatever its client (`GET /api/admin/runs`); `token` when it needs one.
   */
  async adminRuns(token) { throw notImplemented('adminRuns'); }

  /** The run administration's kill of a run by its id (`POST /api/admin/runs/cancel`). */
  async adminKillRun(id, token) { throw notImplemented('adminKillRun'); }

  /**
   * The storage advisor's recommendations for a spec of thresholds (`{}`: the defaults,
   * `{everything: true}`: every candidate): `{ok: true, advice: {workload_level, observed_since,
   * commit_seq, property_bytes, memory_bytes, graph_bytes, estimates, recommendations: [{id,
   * kind, element, label, key, title, evidence, cost, memory_bytes, measured, impact,
   * confidence, reversible, command, action}]}}`
   * or `{ok: false, error}`. Read-only.
   */
  async advise(spec) { throw notImplemented('advise'); }

  /**
   * Applies the recommendation `id` of the advice for `spec` (one commit through the catalog's
   * own operation): `{ok: true, id, kind, result}` or `{ok: false, error}`.
   */
  async applyRecommendation(id, spec) { throw notImplemented('applyRecommendation'); }

  /**
   * Applies the recommendations `ids` of the advice for `spec` in ONE commit, all or nothing:
   * `{ok: true, applied: [{id, kind, title, memory_bytes}], memory_bytes}` or `{ok: false, error}`.
   */
  async applyRecommendations(ids, spec) { throw notImplemented('applyRecommendations'); }

  /** Dismisses the recommendation `id` for `days` (null: for good): `{ok}` or `{ok: false, error}`. */
  async dismissRecommendation(id, days) { throw notImplemented('dismissRecommendation'); }

  /** Lists the dismissed recommendation `id` again: `{ok}` or `{ok: false, error}`. */
  async restoreRecommendation(id) { throw notImplemented('restoreRecommendation'); }

  /**
   * AI Chat (dev server with `--ai` only; js/ai-chat.js): `aiCreateConversation() -> {id}`,
   * `aiSend(id, text) -> {turn}`, `aiEvents(id, after) -> {events, running, last}`,
   * `aiStop(id) -> {stopped}`, `aiDelete(id)`. Errors carry the HTTP status as `status`. The
   * WebAssembly engine rejects them (the agent needs the local server: AI_CHAT_UNAVAILABLE).
   */
  async aiCreateConversation() { throw notImplemented('aiCreateConversation'); }
  async aiSend(id, text) { throw notImplemented('aiSend'); }
  async aiEvents(id, after) { throw notImplemented('aiEvents'); }
  async aiStop(id) { throw notImplemented('aiStop'); }
  async aiDelete(id) { throw notImplemented('aiDelete'); }

  /**
   * Stops a running query: the WebAssembly engine restarts and restores the graph from the last
   * loaded or saved state (`{restored}`); the dev server cancels the run `runId` of `execute`
   * (`{restored: null, cancelled}`). @param {number} [runId]
   * @returns {Promise<{restored:string|null, cancelled?:boolean}>}
   */
  async stop(runId) { throw notImplemented('stop'); }
}

/**
 * Whether `body` is a problem document of the HTTP API (RFC 9457, `application/problem+json`):
 * an object with a numeric `status` and `code` and a text `detail`.
 */
export function isProblemDocument(body) {
  return !!body && typeof body === 'object' && !Array.isArray(body)
    && typeof body.status === 'number' && typeof body.code === 'number' && typeof body.detail === 'string';
}

/**
 * The answer of a query endpoint body (`POST /api/v1/query`, `/gql`, `/gremlin`; the
 * WebAssembly engine's `runSavedQuery`, which answers the same body): the envelope as it is; a
 * problem document is thrown as an Error whose message is its `detail` (and `help` on the next
 * line), with `status` and `problem`, as the dev server's refusals reject.
 */
export function queryAnswer(body) {
  if (!isProblemDocument(body)) return body;
  const err = new Error(body.help ? `${body.detail}\n${body.help}` : body.detail);
  err.status = body.status;
  err.problem = body;
  throw err;
}

/** Why the AI Chat is not available in the WebAssembly playground (decision 6 of the AI Chat). */
export const AI_CHAT_UNAVAILABLE =
  'AI Chat is available when you run Graphersal locally: graphersal --server --ai ai.json';

/** Default display limits (camelCase in the UI's settings), identical to the CLI. */
export const DEFAULT_LIMITS = Object.freeze({ maxRows: 100, maxItems: 100, noLimit: false });

function notImplemented(method) {
  return new Error(`Engine.${method}() is not implemented by this engine`);
}
