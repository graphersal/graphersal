// The data model of the process memory bar (components/memory-bar.js), shown in the Profile
// panel's Statistics tab and in Optimize -> Memory: how full the process is against its memory
// ceiling and where the memory goes. Pure functions, no Vue, no DOM (tests/memory-bar.test.mjs).
//
// The figures are computed ONCE, in Rust (crates/graphersal-session `process::MemoryBar`, the
// same numbers the REPL's `/memory` prints): `statistics().process.memory` carries `used_bytes`,
// `used_tracked`, `limit_bytes?`, `limit_source`, `used_percent?`, `segments: [{name, bytes, parts?}]`
// (with the process's components: also `live_graph`, `store`, `engine`; `parts` lists the
// components a segment sums, shown in its tooltip) and
// `compression?: {plain_bytes, stored_bytes}`. This model only renders them; it never recomputes a
// segment.
//
// A LAYER (a layered graph over a shared base) owns only its delta: the segments are the layer's
// own bytes, and the base it shares with every other layer over it is `statistics().memory
// .shared_bytes` (the graph's `memory_usage`; also `info.layer.shared_bytes`). The bar shows it as
// `shared`, a striped track of its own beside the segments, never as one of them: the base is not
// the layer's, and in the tracked process heap it is already part of `other`.
//
// The per-query peak of a PROFILE (`query_memory`, against `traversal.max_materialized_bytes`)
// is a different figure against a different limit: see `queryPeakModel`. The two limits are
// never mixed.

import { formatBytes } from './statistics.js';

/** Percentages from which the figure turns amber, and red above the second. */
export const AMBER_FROM = 70;
export const RED_ABOVE = 90;

/** What each segment holds (the legend's tooltips). */
export const SEGMENT_HINTS = {
  structure: 'vertex and edge slots, ids and labels (the Memory row\'s Structure)',
  properties: 'property values and their key lists, stored plain',
  compressed: 'compressed and deduplicated values with their dictionaries and shared tables',
  indexes: 'the id and label indexes plus the property indexes (the Memory row\'s Indexes and Property indexes)',
  models: 'embedding models held in memory',
  live_graph: 'the store\'s live graph, held beside the view of a past state you are looking at (back to the live graph frees the view)',
  store: 'the store\'s buffers and, for a store kept in memory, its files',
  engine: 'the script engine, the workload statistics, the session\'s layouts and the dev server\'s MCP and AI Chat state',
  other: 'the rest of the process heap no segment explains: query buffers, caches, allocator overhead',
};

/**
 * The components a segment sums (`parts: [{name, detail?, bytes}]`, sent with the process's
 * components) as tooltip lines, the most bytes first: `script_engine 12 MiB (the DSL's ...)`.
 * @param {Array|undefined} parts
 * @returns {string[]}
 */
export function partLines(parts) {
  if (!Array.isArray(parts)) return [];
  return [...parts]
    .sort((a, b) => (b.bytes || 0) - (a.bytes || 0))
    .map((p) => `${p.name} ${formatBytes(p.bytes || 0)}${p.detail ? ` (${p.detail})` : ''}`);
}

/** The hint of a layer's shared base (its tooltip). */
export const SHARED_HINT = 'the base graph this layer reads through: shared with every other layer over it, not the layer\'s own memory (in the process heap it is part of "other" when the heap is tracked)';

/**
 * A layer's shared base for the bar: `{bytes, text, share, hint, label}` (share: of the same
 * whole as the segments, at most 100), or null when the graph shares nothing (`shared_bytes`
 * absent or 0: every plain graph).
 * @param {Object|null} raw  The engine's `statistics()` answer.
 * @param {number} whole     The bytes the bar's full width stands for.
 */
export function sharedSegment(raw, whole) {
  const bytes = raw && raw.memory && typeof raw.memory.shared_bytes === 'number' ? raw.memory.shared_bytes : 0;
  if (!(bytes > 0)) return null;
  const text = formatBytes(bytes);
  return {
    bytes,
    text,
    share: Math.min(100, (bytes / Math.max(whole, 1)) * 100),
    hint: SHARED_HINT,
    label: `shared base ${text}, shared with other layers`,
  };
}

/** The words for a ceiling's source (`MemoryLimitSource`). */
export const SOURCE_TEXT = {
  configured: 'configured',
  cgroup: 'cgroup limit',
  physical: '80 % of RAM',
  wasm: 'WebAssembly default',
  none: 'memory.limit none',
  unknown: 'memory size unknown',
};

/**
 * The colour level of a percentage: `normal` below 70 %, `amber` from 70 to 90 %, `red` above;
 * `null` without a percentage.
 * @param {number|null|undefined} percent
 * @returns {'normal'|'amber'|'red'|null}
 */
export function memoryLevel(percent) {
  if (typeof percent !== 'number' || !Number.isFinite(percent)) return null;
  if (percent > RED_ABOVE) return 'red';
  if (percent >= AMBER_FROM) return 'amber';
  return 'normal';
}

/**
 * `47.06` -> `47 %`; below 1 one decimal (`0.4 %`) and below 0.1 `< 0.1 %` (the engine sends one
 * decimal), so a small process does not read `0 %`.
 */
export function percentText(percent) {
  if (typeof percent !== 'number' || !Number.isFinite(percent)) return '';
  if (percent < 0.1) return '< 0.1 %';
  if (percent < 1) return `${percent.toFixed(1)} %`;
  return `${Math.round(percent)} %`;
}

/**
 * The bar's model from a `statistics()` answer, or null when the answer has no bar
 * (`process.memory.segments` absent: an older engine, or `limit_error`).
 * @param {Object|null} raw  The engine's `statistics()` answer.
 * @returns {null|{usedText:string, limitText:string|null, sourceText:string, percent:number|null,
 *   percentText:string, level:'normal'|'amber'|'red'|null,
 *   segments:Array<{name:string, bytes:number, text:string, share:number, colour:string, hint:string}>,
 *   shared:null|{bytes:number, text:string, share:number, hint:string, label:string},
 *   label:string, savingText:string|null, notTracked:boolean, noCeiling:boolean,
 *   estimate_above_heap:boolean, error:string|null}}
 */
export function memoryBarModel(raw) {
  const mem = raw && raw.process && raw.process.memory;
  if (!mem || !Array.isArray(mem.segments)) return null;
  const used = typeof mem.used_bytes === 'number' ? mem.used_bytes : 0;
  const limit = typeof mem.limit_bytes === 'number' && mem.limit_bytes > 0 ? mem.limit_bytes : null;
  const percent = limit !== null && typeof mem.used_percent === 'number' ? mem.used_percent : null;
  const noCeiling = percent === null;
  const notTracked = mem.used_tracked === false;
  const known = mem.segments.reduce((sum, s) => sum + (s.bytes || 0), 0);
  // With a ceiling the bar is the ceiling (empty room at the right); without one, the used part.
  const whole = limit !== null ? limit : Math.max(known, used, 1);
  const segments = mem.segments.map((s) => ({
    name: s.name,
    bytes: s.bytes,
    text: formatBytes(s.bytes),
    share: Math.min(100, (s.bytes / whole) * 100),
    colour: `var(--mem-${s.name}, var(--text-faint))`,
    hint: [SEGMENT_HINTS[s.name] || '', ...partLines(s.parts)].filter(Boolean).join('\n'),
  }));
  const source = mem.limit_source || 'unknown';
  const sourceText = SOURCE_TEXT[source] || source;
  let savingText = null;
  const c = mem.compression;
  if (c && typeof c.plain_bytes === 'number' && typeof c.stored_bytes === 'number') {
    if (c.plain_bytes > c.stored_bytes) {
      const saved = c.plain_bytes - c.stored_bytes;
      savingText = `compression saves ${formatBytes(saved)} (plain ${formatBytes(c.plain_bytes)} → ${formatBytes(c.stored_bytes)}, −${Math.round((saved / c.plain_bytes) * 100)} %)`;
    } else {
      savingText = `compression saves nothing (plain ${formatBytes(c.plain_bytes)} → ${formatBytes(c.stored_bytes)})`;
    }
  }
  const shared = sharedSegment(raw, whole);
  const usedText = `${formatBytes(used)}${notTracked ? ' known' : ''}`;
  const limitText = limit !== null ? formatBytes(limit) : null;
  const label = [
    noCeiling ? `Process memory ${usedText}, no ceiling` : `Process memory ${usedText} of ${limitText}, ${percentText(percent)}`,
    ...segments.map((s) => `${s.name} ${s.text}`),
    ...(shared ? [shared.label] : []),
  ].join('; ');
  return {
    usedText,
    limitText,
    sourceText,
    percent,
    percentText: percentText(percent),
    level: memoryLevel(percent),
    segments,
    shared,
    label,
    savingText,
    notTracked,
    noCeiling,
    estimate_above_heap: mem.estimate_above_heap === true,
    error: mem.limit_error || null,
  };
}

/**
 * The PROFILE's per-query peak (`TraversalMetrics.query_memory`: `{peak_bytes, limit_bytes,
 * limit, source}`, against the per-execution limit `traversal.max_materialized_bytes`, never the
 * process ceiling), or null when the profile has none.
 * @param {Object|null} metrics  TraversalMetrics.
 * @returns {null|{text:string, percent:number|null, level:'normal'|'amber'|'red'|null}}
 */
export function queryPeakModel(metrics) {
  const q = metrics && metrics.query_memory;
  if (!q || typeof q.peak_bytes !== 'number') return null;
  const limit = typeof q.limit_bytes === 'number' && q.limit_bytes > 0 ? q.limit_bytes : null;
  const percent = limit !== null ? (q.peak_bytes / limit) * 100 : null;
  const of = limit !== null ? ` of ${formatBytes(limit)} per query` : '';
  const why = [q.limit || 'traversal.max_materialized_bytes', q.source].filter(Boolean).join(', ');
  return {
    text: `Peak memory ${formatBytes(q.peak_bytes)}${of} (${why})`,
    percent,
    level: memoryLevel(percent),
  };
}
