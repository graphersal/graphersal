// Node tests of the Optimize panel's model (js/optimize.js): recommendation rows, the workload
// tables with their sparkline buckets, the chart geometry and the memory tables.
// Run: node --test playground/tests/*.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  recommendationRows, adviceSummary, effectText, channels, workloadRows, bucketSeries, sparkPath,
  chartGeometry, formatMicros, memoryRows, labelRows, memoryTotals, TIERS, dismissedRows, appliedRows,
} from '../js/optimize.js';

const MIN = 60e6;
const NOW = 1_800_000_000_000_000;

const ADVICE = {
  workload_level: 'persisted',
  observed_since: NOW - 3 * TIERS.days.width,
  recommendations: [
    { id: 'create_index:vertex:person:age', kind: 'create_index', title: 'Create an index on person.age', evidence: 'filtered 12 times', cost: 'about 1 KiB', memory_bytes: -2048, measured: false, confidence: 'medium', reversible: true, command: 'g.create_index(#{label: "person", key: "age"})' },
    { id: 'add_compression:vertex:customer:cv', kind: 'add_compression', title: 'Compress customer.cv (lz4)', evidence: '1 MiB', cost: 'reads decompress', memory_bytes: 786432, measured: true, confidence: 'high', reversible: true, command: 'g.define_compression(#{..})' },
  ],
};

test('recommendations become rows with their memory effect', () => {
  const rows = recommendationRows(ADVICE);
  assert.equal(rows.length, 2);
  assert.equal(rows[0].badge, 'Index');
  assert.equal(rows[0].effect, 'takes about 2 KiB');
  assert.equal(rows[0].frees, false);
  assert.equal(rows[1].effect, 'frees 768 KiB');
  assert.equal(rows[1].frees, true);
  assert.deepEqual(recommendationRows(null), []);
  assert.equal(effectText(0, true), 'no memory change');
});

test('the summary counts, adds up what can be freed and says what it rests on', () => {
  assert.equal(adviceSummary(ADVICE, NOW), '2 recommendations · up to 768 KiB of memory to free · workload observed for 3 days');
  assert.match(adviceSummary({ workload_level: 'off', recommendations: [] }, NOW), /^0 recommendations · no workload statistics/);
});

const REPORT = {
  level: 'persisted',
  queries: [
    { query: 'v().count()', channel: 'mcp', last_hour: { count: 2, failed: 0, items: 2, total_us: 300, max_us: 200 }, last_two_days: { count: 2, total_us: 300 }, last_ninety_days: { count: 2, total_us: 300 }, history: [{ start: NOW - MIN, count: 2, failed: 0, items: 2, total_us: 300, max_us: 200 }] },
    { query: 'v(labels: [?]).values(?)', channel: 'playground', last_hour: { count: 5, failed: 1, items: 20, total_us: 5000, max_us: 2000 }, last_two_days: { count: 5, total_us: 5000 }, last_ninety_days: { count: 5, total_us: 5000 }, history: [] },
    { query: 'old()', channel: 'cli', last_hour: { count: 0 }, last_two_days: { count: 1, total_us: 10 }, last_ninety_days: { count: 1, total_us: 10 } },
  ],
  properties: [
    { element: 'vertex', label: 'person', key: 'age', access: 'filter_scan', channel: 'mcp', last_hour: { count: 1, items: 4, total_us: 0 }, last_two_days: { count: 1 }, last_ninety_days: { count: 1 } },
  ],
  locks: [],
  jobs: [],
};

test('workload rows: the window, the channel, the most total time first', () => {
  const rows = workloadRows(REPORT, 'queries', 'hour', 'all', NOW);
  assert.deepEqual(rows.map((r) => r.name), ['v(labels: [?]).values(?)', 'v().count()']);
  assert.equal(rows[0].mean, 1000);
  assert.equal(rows[0].failed, 1);
  assert.deepEqual(workloadRows(REPORT, 'queries', 'hour', 'mcp', NOW).map((r) => r.name), ['v().count()']);
  assert.equal(workloadRows(REPORT, 'queries', 'two_days', 'all', NOW).length, 3);
  assert.equal(workloadRows(REPORT, 'properties', 'hour', 'all', NOW)[0].name, 'person.age · filter_scan');
  assert.deepEqual(channels(REPORT), ['cli', 'mcp', 'playground']);
});

test('history buckets are laid on the tier slots, ending at now', () => {
  const series = bucketSeries(REPORT.queries[0].history, 'minutes', NOW);
  assert.equal(series.length, 60);
  assert.equal(series[58].count, 2);
  assert.equal(series[58].mean, 150);
  assert.equal(series[59].count, 0);
  // A bucket older than the tier keeps is left out.
  assert.equal(bucketSeries([{ start: NOW - 90 * MIN, count: 1 }], 'minutes', NOW).reduce((s, b) => s + b.count, 0), 0);
  assert.equal(workloadRows(REPORT, 'queries', 'hour', 'mcp', NOW)[0].series.length, 60);
});

test('a sparkline path and the chart geometry scale to their boxes', () => {
  assert.equal(sparkPath([0, 2, 1], 100, 10), 'M0.0 10.0 L50.0 0.0 L100.0 5.0');
  assert.equal(sparkPath([], 100, 10), '');
  const series = [
    { start: 0, count: 4, failed: 1, mean: 10, max: 20 },
    { start: MIN, count: 2, failed: 0, mean: 5, max: 40 },
  ];
  const g = chartGeometry(series, 200, 100, 'minutes');
  assert.equal(g.countMax, 4);
  assert.equal(g.timeMax, 40);
  assert.equal(g.bars[0].h, 100);
  assert.equal(g.bars[0].failedH, 25);
  assert.equal(g.bars[1].x, 100);
  assert.equal(g.max, 'M50.0 50.0 L150.0 0.0');
  assert.match(g.bars[0].title, /4 runs, 1 failed, mean 10 µs, max 20 µs/);
  assert.equal(formatMicros(1500), '1.5 ms');
  assert.equal(formatMicros(2_500_000), '2.50 s');
});

test('memory rows: the most bytes first, with their badges', () => {
  const report = {
    property_bytes: 300,
    properties: [
      { element: 'vertex', label: 'person', path: '$.name', elements: 4, bytes: 100, value_types: [{ type: 'string', count: 4 }], strings: { distinct_estimate: 4 }, rules: [], indexes: ['person_name'], vectors: [] },
      { element: 'vertex', label: 'customer', path: '$.cv', elements: 9, bytes: 200, value_types: [{ type: 'string', count: 9 }], strings: null, rules: ['cv'], indexes: [], vectors: [], max_value_bytes: 50 },
    ],
    labels: [
      { element: 'vertex', label: 'person', elements: 4, slot_bytes: 384, property_bytes: 100, values: 8, degree: { max: 3 } },
      { element: 'edge', label: 'knows', elements: 2, slot_bytes: 224, property_bytes: 64, values: 2, degree: null },
    ],
  };
  const rows = memoryRows(report);
  assert.deepEqual(rows.map((r) => r.target), ['customer.cv', 'person.name']);
  assert.deepEqual(rows[0].badges, ['compressed (cv)']);
  assert.deepEqual(rows[1].badges, ['indexed (person_name)']);
  assert.equal(rows[1].distinct, 4);
  assert.deepEqual(labelRows(report).map((r) => [r.label, r.maxDegree]), [['person', 3], ['knows', null]]);
  assert.deepEqual(memoryTotals(report), [{ label: 'Properties', bytes: 300 }]);
});

test('memory lists: bounded, the rest counted with its bytes', async () => {
  const { MEMORY_LIST_LIMIT, memoryOmitted, memoryReportSpec } = await import('../js/optimize.js');
  assert.equal(MEMORY_LIST_LIMIT, 500);
  assert.deepEqual(memoryReportSpec(), { limit: 500 });
  // The engine's bounded answer: 500 rows shown, the rest counted by the engine.
  const prop = (i) => ({ element: 'vertex', label: `L${i}`, path: '$.name', elements: 1, bytes: 1000 - i });
  const label = (i) => ({ element: 'vertex', label: `L${i}`, elements: 1, slot_bytes: 96, property_bytes: 1000 - i, values: 1 });
  const range = (n) => Array.from({ length: n }, (_, i) => i);
  const bounded = {
    properties: range(500).map(prop),
    rows_omitted: 110611, rows_omitted_bytes: 2048,
    labels: range(500).map(label),
    labels_omitted: 110611, labels_omitted_elements: 110611, labels_omitted_bytes: 4096,
  };
  assert.equal(memoryRows(bounded).length, 500);
  assert.equal(labelRows(bounded).length, 500);
  const fmt = (n) => `${n} B`;
  assert.deepEqual(memoryOmitted(bounded, 'properties', fmt),
    { count: 110611, bytes: 2048, elements: 0, text: '110,611 more properties not shown (2048 B)' });
  assert.equal(memoryOmitted(bounded, 'labels', fmt).text,
    '110,611 more labels not shown (110,611 elements, 4096 B)');
  // An unbounded answer (an older server) is cut by the tab: the smallest rows go, counted.
  const unbounded = { properties: range(800).map(prop), labels: range(501).map(label) };
  const rows = memoryRows(unbounded);
  assert.equal(rows.length, 500);
  assert.equal(rows[0].bytes, 1000);
  assert.equal(rows[499].bytes, 501);
  const cut = memoryOmitted(unbounded, 'properties', fmt);
  assert.equal(cut.count, 300);
  assert.equal(cut.bytes, range(300).reduce((sum, i) => sum + (1000 - (500 + i)), 0));
  assert.equal(labelRows(unbounded).length, 500);
  assert.equal(memoryOmitted(unbounded, 'labels', fmt).text, '1 more label not shown (1 element, 596 B)');
  // Nothing left out: no line.
  assert.equal(memoryOmitted({ properties: [prop(1)], labels: [label(1)] }, 'properties'), null);
  assert.equal(memoryOmitted({ properties: [], labels: [] }, 'labels'), null);
  assert.equal(memoryOmitted(null, 'labels'), null);
});

test('workload rows: only the slow ones, sorted by a column', () => {
  const slow = workloadRows(REPORT, 'queries', 'hour', 'all', NOW, { minMicros: 1000 });
  assert.deepEqual(slow.map((r) => r.name), ['v(labels: [?]).values(?)']);
  const byRuns = workloadRows(REPORT, 'queries', 'hour', 'all', NOW, { sort: 'count' });
  assert.deepEqual(byRuns.map((r) => r.count), [5, 2]);
  const byMax = workloadRows(REPORT, 'queries', 'hour', 'all', NOW, { sort: 'max' });
  assert.equal(byMax[0].max, 2000);
});

test('workload rows sort by channel, failed and either direction', () => {
  const byChannel = workloadRows(REPORT, 'queries', 'two_days', 'all', NOW, { sort: 'channel' });
  assert.deepEqual(byChannel.map((r) => r.channel), ['cli', 'mcp', 'playground']);
  const reversed = workloadRows(REPORT, 'queries', 'two_days', 'all', NOW, { sort: 'channel', desc: true });
  assert.deepEqual(reversed.map((r) => r.channel), ['playground', 'mcp', 'cli']);
  const byFailed = workloadRows(REPORT, 'queries', 'hour', 'all', NOW, { sort: 'failed' });
  assert.equal(byFailed[0].failed, 1);
  const fewestRuns = workloadRows(REPORT, 'queries', 'hour', 'all', NOW, { sort: 'count', desc: false });
  assert.deepEqual(fewestRuns.map((r) => r.count), [2, 5]);
});

test('dismissed and applied recommendations become rows', () => {
  const advice = {
    dismissed: [{ id: 'a', title: 'Drop the unused index x', until: null }, { id: 'b', title: 'Compress c', until: NOW + 3 * TIERS.days.width }],
    applied: [{ id: 'c', kind: 'create_index', title: 'Create an index on person.age', at: NOW - 2 * TIERS.days.width, promised_bytes: -2048, measured_bytes: -1024, index_lookups: 12 }],
  };
  assert.deepEqual(dismissedRows(advice, NOW).map((d) => d.until), ['for good', 'for 3 more days']);
  const [row] = appliedRows(advice, NOW);
  assert.equal(row.when, '2 days ago');
  assert.equal(row.promised, 'takes 2 KiB');
  assert.equal(row.measured, 'takes 1 KiB');
  assert.equal(row.lookups, '12 indexed lookups since');
  assert.deepEqual(dismissedRows(null), []);
});

test('a recommendation row names its impact and its share of the graph', async () => {
  const { shareText } = await import('../js/optimize.js');
  assert.equal(shareText(6 * 2 ** 20, 700 * 2 ** 20), '0.9 % of the graph');
  assert.equal(shareText(-140 * 2 ** 20, 700 * 2 ** 20), '20 % of the graph');
  assert.equal(shareText(10, 700 * 2 ** 20), '< 0.1 % of the graph');
  assert.equal(shareText(1024, 0), '');
  assert.equal(shareText(0, 1024), '');
  const advice = {
    graph_bytes: 700 * 2 ** 20,
    recommendations: [{ ...ADVICE.recommendations[1], memory_bytes: 6 * 2 ** 20, impact: 'low', confidence: 'high' }],
  };
  const [row] = recommendationRows(advice);
  assert.equal(row.impact, 'low');
  assert.equal(row.confidence, 'high');
  assert.equal(row.share, '0.9 % of the graph');
  // An older server without impact: no badge.
  assert.equal(recommendationRows(ADVICE)[0].impact, null);
});

test('process memory: components most bytes first, then the unattributed rest', async () => {
  const { memoryComponents } = await import('../js/optimize.js');
  assert.deepEqual(memoryComponents({}), []);
  assert.deepEqual(memoryComponents(null), []);
  const rows = memoryComponents({
    tracked_live_bytes: 1000,
    unattributed_bytes: 50,
    components: [
      { name: 'graph', detail: null, bytes: 200, exact: false },
      { name: 'embedding_model', detail: 'm@1', bytes: 750, exact: true },
    ],
  });
  assert.deepEqual(rows.map((r) => [r.name, r.detail, r.bytes, r.exact, r.share]), [
    ['embedding_model', 'm@1', 750, true, 0.75],
    ['graph', '', 200, false, 0.2],
    ['unattributed', 'the tracked heap no component explains', 50, false, 0.05],
  ]);
  // Without a tracking allocator: no share, no rest.
  const untracked = memoryComponents({ components: [{ name: 'graph', bytes: 10, exact: false }] });
  assert.deepEqual(untracked.map((r) => [r.name, r.share]), [['graph', null]]);
});

test('memoryTotals keeps its doc comment next to it', async () => {
  const { readFile } = await import('node:fs/promises');
  const text = await readFile(new URL('../js/optimize.js', import.meta.url), 'utf8');
  assert.match(text, /\/\*\* The memory totals of a report[^\n]*\*\/\nexport function memoryTotals\(/);
});

test('workload buckets and advice times are RFC 3339 UTC text', () => {
  const iso = (micros) => new Date(micros / 1000).toISOString();
  const series = bucketSeries([{ start: iso(NOW - 2 * MIN), count: 3, total_us: 300, max_us: 200 }], 'minutes', NOW);
  assert.equal(series.reduce((s, b) => s + b.count, 0), 3);
  assert.equal(series.find((b) => b.count === 3).max, 200);
  const summary = adviceSummary({ recommendations: [], observed_since: iso(NOW - 3 * 86400e6) }, NOW);
  assert.match(summary, /workload observed for 3 days/);
});
