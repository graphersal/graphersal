// Node tests of the Statistics tab's data model (js/statistics.js): the rows built from the
// engine's `statistics()` answer, the number formats, and when a run makes it reload.
// Run: node --test playground/tests/*.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { statisticsModel, formatBytes, formatCount, formatLimit, changedData, counted } from '../js/statistics.js';

/** The shape `Session::statistics()` returns for the modern graph in the wasm playground. */
const WASM = {
  statistics: {
    vertex_count: 6,
    edge_count: 6,
    vertex_labels: [{ label: 'person', count: 4, primary: 4 }, { label: 'software', count: 2, primary: 2 }],
    edge_labels: [{ label: 'created', count: 4 }, { label: 'knows', count: 2 }],
    vertex_label_total: 2,
    edge_label_total: 2,
    truncated: false,
  },
  memory: { structure_bytes: 2048, index_bytes: 512, property_bytes: 1536, total_bytes: 4096, total_mb: 0.004 },
  limits: {
    presets: { options: {}, script_limits: {}, script_timeout_ms: null },
    defaults: {
      'bulk.max_expansion': 10000000,
      'repeat.max_loops': 10000,
      'traversal.max_materialized_bytes': 268435456,
      'traversal.max_string_bytes': 16777216,
      'traversal.max_traversers': 10000000,
      'traversal.max_value_depth': 128,
    },
  },
};

test('counts and labels come from g.statistics()', () => {
  const m = statisticsModel(WASM);
  assert.equal(m.counts.vertices, 6);
  assert.equal(m.counts.edges, 6);
  assert.deepEqual(m.counts.vertexLabels[0], { label: 'person', count: 4, primary: 4 });
  assert.deepEqual(m.counts.edgeLabels[1], { label: 'knows', count: 2 });
  assert.equal(m.counts.vertexLabelTotal, 2);
  assert.equal(m.counts.truncated, false);
});

test('memory is shown in binary units', () => {
  const m = statisticsModel(WASM);
  assert.deepEqual(m.memory.map((r) => r.name), ['Structure', 'Indexes', 'Properties', 'Total']);
  assert.equal(m.memory[0].text, '2 KiB');
  assert.equal(m.memory[2].text, '1.5 KiB');
  assert.equal(m.memory[3].text, '4 KiB');
});

test('compressed strings and dictionaries are shown when there are any', () => {
  const m = statisticsModel({
    ...WASM,
    memory: {
      ...WASM.memory,
      compressed_values: 3,
      compressed_plain_bytes: 30720,
      compressed_stored_bytes: 10240,
      compression_dictionary_bytes: 2048,
    },
  });
  assert.deepEqual(m.memory.map((r) => r.name), [
    'Structure', 'Indexes', 'Properties', 'Compressed strings', 'Compression dictionaries', 'Total',
  ]);
  assert.equal(m.memory[3].text, '3 (30 KiB → 10 KiB)');
  assert.equal(m.memory[4].text, '2 KiB');
});

test('wasm: no presets, every engine default is listed', () => {
  const m = statisticsModel(WASM);
  assert.equal(m.noPresets, true);
  assert.equal(m.limits.length, 6);
  assert.ok(m.limits.every((l) => l.source === 'default'));
  const byKey = Object.fromEntries(m.limits.map((l) => [l.key, l.text]));
  assert.equal(byKey['traversal.max_materialized_bytes'], '256 MiB');
  assert.equal(byKey['traversal.max_string_bytes'], '16 MiB');
  assert.equal(byKey['traversal.max_traversers'], '10,000,000');
  assert.equal(byKey['traversal.max_value_depth'], '128');
});

test('dev server: presets first, then script limits, then the remaining defaults', () => {
  const raw = {
    ...WASM,
    limits: {
      presets: {
        options: { evaluationTimeout: 200, 'memory.limit': 64000000, 'traversal.max_traversers': 3 },
        script_limits: { max_operations: 100000000, max_string_size: 1048576 },
        script_timeout_ms: 200,
      },
      defaults: { 'repeat.max_loops': 10000 },
    },
  };
  const m = statisticsModel(raw);
  assert.equal(m.noPresets, false);
  assert.deepEqual(m.limits.map((l) => [l.key, l.text, l.source]), [
    ['evaluationTimeout', '200 ms', 'preset'],
    ['memory.limit', '61 MiB', 'preset'],
    ['traversal.max_traversers', '3', 'preset'],
    ['script timeout', '200 ms', 'preset'],
    ['script.max_operations', '100,000,000', 'script'],
    ['script.max_string_size', '1 MiB', 'script'],
    ['repeat.max_loops', '10,000', 'default'],
  ]);
});

test('a storage without statistics or memory, and an empty answer', () => {
  const m = statisticsModel({ statistics: null, memory: null, limits: WASM.limits });
  assert.equal(m.counts, null);
  assert.equal(m.memory, null);
  assert.equal(m.limits.length, 6);
  const empty = statisticsModel(null);
  assert.equal(empty.counts, null);
  assert.deepEqual(empty.limits, []);
  assert.equal(empty.noPresets, true);
});

test('a truncated label list keeps the totals', () => {
  const raw = { ...WASM, statistics: { ...WASM.statistics, vertex_label_total: 111110, truncated: true } };
  const m = statisticsModel(raw);
  assert.equal(m.counts.truncated, true);
  assert.equal(m.counts.vertexLabelTotal, 111110);
});

test('formats', () => {
  assert.equal(formatBytes(0), '0 B');
  assert.equal(formatBytes(1023), '1023 B');
  assert.equal(formatBytes(1024 * 1024 * 1024), '1 GiB');
  assert.equal(formatBytes(150 * 1024 + 300), '150 KiB');
  assert.equal(formatCount(1234567), '1,234,567');
  assert.equal(counted(1, 'vertex label', 'vertex labels'), '1 vertex label');
  assert.equal(counted(1200, 'vertex', 'vertices'), '1,200 vertices');
  assert.equal(formatLimit('memory.limit', 'auto'), 'auto');
  assert.equal(formatLimit('x', null), 'none');
});

test('only a run that changed the data makes the block reload', () => {
  assert.equal(changedData({ ok: true, changes: { data: true, schema: false } }), true);
  assert.equal(changedData({ ok: true, changes: { data: false, schema: true } }), false);
  assert.equal(changedData({ ok: false, changes: { data: false, schema: false } }), false);
  assert.equal(changedData(null), false);
});

test('the process memory section lists models and the AI Chat history, and is hidden when empty', () => {
  assert.equal(statisticsModel({ ...WASM, process: { models: [] } }).process, null);
  assert.equal(statisticsModel(WASM).process, null);
  const m = statisticsModel({
    ...WASM,
    process: {
      models: [{ name: 'tiny', model: 'model2vec@abc', dimension: 256, bytes: 2097152, default: true }],
      ai_chat: { conversations: 2, history_bytes: 5120 },
    },
  });
  assert.deepEqual(m.process, [
    { name: 'Model tiny', text: `${formatBytes(2097152)} (256 dimensions, default)` },
    { name: 'AI Chat history', text: `${formatBytes(5120)} (2 conversations)` },
  ]);
});

test('the process memory section shows the RSS with its peak, the live heap and the wasm memory', () => {
  const rows = (memory) => statisticsModel({ ...WASM, process: { models: [], memory } }).process;
  assert.deepEqual(rows({ rss_bytes: 2097152, peak_rss_bytes: 4194304, live_heap_bytes: 1048576, source: 'proc' }), [
    { name: 'Process memory (RSS)', text: `${formatBytes(2097152)} (peak ${formatBytes(4194304)})` },
    { name: 'Live heap', text: formatBytes(1048576) },
  ]);
  assert.deepEqual(rows({ rss_bytes: 2097152, source: 'ps' }), [
    { name: 'Process memory (RSS)', text: formatBytes(2097152) },
  ]);
  assert.deepEqual(rows({ wasm_memory_bytes: 100663296, source: 'wasm' }), [
    { name: 'WebAssembly memory', text: formatBytes(100663296) },
  ]);
  assert.equal(rows({ source: 'none' }), null);
});

test('the shared key lists (shapes) show under Properties and are not counted twice', () => {
  const memory = { ...WASM.memory, shape_bytes: 512 };
  const m = statisticsModel({ ...WASM, memory });
  assert.deepEqual(m.memory.map((r) => r.name), [
    'Structure', 'Indexes', 'Properties', 'of which key lists (shapes)', 'Total',
  ]);
  assert.equal(m.memory[3].text, '512 B');
  assert.match(m.memory[3].hint, /Part of Properties/);
  // The total is the engine's total_bytes (shapes already inside property_bytes), unchanged.
  assert.equal(m.memory[4].text, '4 KiB');
  // Hidden when the graph has no shapes (no element has a property, or an older engine).
  const none = statisticsModel({ ...WASM, memory: { ...WASM.memory, shape_bytes: 0 } });
  assert.deepEqual(none.memory.map((r) => r.name), ['Structure', 'Indexes', 'Properties', 'Total']);
});

test('dedup and shapes together keep their order', () => {
  const memory = {
    ...WASM.memory,
    shape_bytes: 256,
    deduped_values: 4,
    deduped_plain_bytes: 4096,
    dedup_table_bytes: 1024,
  };
  assert.deepEqual(statisticsModel({ ...WASM, memory }).memory.map((r) => r.name), [
    'Structure', 'Indexes', 'Properties', 'of which key lists (shapes)', 'Shared strings (dedup)', 'Total',
  ]);
});

test('the workload statistics of a store are shown after the total, not in it', () => {
  const m = statisticsModel({ ...WASM, memory: { ...WASM.memory, workload_bytes: 3072 } });
  const names = m.memory.map((r) => r.name);
  assert.deepEqual(names.slice(-2), ['Total', 'Workload statistics']);
  assert.equal(m.memory.at(-1).text, '3 KiB');
  assert.match(m.memory.at(-1).hint, /Not part of Total/);
  // A graph without statistics: no row.
  assert.ok(!statisticsModel(WASM).memory.some((r) => r.name === 'Workload statistics'));
});

test('a model size is marked as an estimate only when it was not measured', async () => {
  const { processMemoryRows } = await import('../js/statistics.js');
  const rows = processMemoryRows({
    models: [
      { name: 'a/measured', bytes: 931 * 1024 * 1024, dimension: 256, default: true, measured: true },
      { name: 'b/estimated', bytes: 531 * 1024 * 1024, dimension: 256, default: false, measured: false },
    ],
  });
  assert.deepEqual(rows.map((r) => r.text), [
    '931 MiB (256 dimensions, default)',
    '531 MiB (256 dimensions, estimate)',
  ]);
});
