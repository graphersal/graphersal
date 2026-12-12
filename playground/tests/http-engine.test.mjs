// Node tests of the HTTP engine (js/engine/http-engine.js, the dev server mode) against a fake
// fetch, and of the readiness gate (js/ready.js) that makes early engine calls wait.
// Run: node --test playground/tests/*.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { HttpEngine, hostHeaders } from '../js/engine/http-engine.js';
import { isProblemDocument, queryAnswer } from '../js/engine/engine.js';

const HOST = { api: 'graphersal-database/1', server: { name: 'graphersal-dev' } };
import { createReadyGate } from '../js/ready.js';

const BASE = 'http://127.0.0.1:8080/';

/** A fake fetch: `routes` maps "METHOD path" to [status, body]; every call is recorded. */
function fakeFetch(routes) {
  const calls = [];
  const fetch = async (url, init = {}) => {
    const u = new URL(url);
    const method = init.method || 'GET';
    calls.push({ method, path: u.pathname + u.search, init });
    const key = `${method} ${u.pathname}`;
    const route = routes[key];
    if (!route) return { ok: false, status: 404, text: async () => '{"error":"not found"}' };
    const [status, body] = typeof route === 'function' ? route(init, u) : route;
    return { ok: status >= 200 && status < 300, status, text: async () => (typeof body === 'string' ? body : JSON.stringify(body)) };
  };
  return { fetch, calls };
}

const INFO = { ...HOST, engine_version: '0.1.0', memory_tracked: true, saveable: true, source: '/tmp/g.json', dev: true };

test('detect: a dev server answers /api/info; anything else is the wasm playground', async () => {
  const { fetch } = fakeFetch({ 'GET /api/info': [200, INFO] });
  const engine = await HttpEngine.detect({ base: BASE, fetch });
  assert.ok(engine instanceof HttpEngine);
  const info = await engine.info();
  assert.equal(info.name, 'server');
  assert.equal(info.server, true);
  assert.equal(info.saveable, true);

  // A static server: 404, HTML, foreign JSON, a network error.
  assert.equal(await HttpEngine.detect({ base: BASE, fetch: fakeFetch({}).fetch }), null);
  const html = fakeFetch({ 'GET /api/info': [200, '<!doctype html>'] });
  assert.equal(await HttpEngine.detect({ base: BASE, fetch: html.fetch }), null);
  const other = fakeFetch({ 'GET /api/info': [200, { server: 'nginx' }] });
  assert.equal(await HttpEngine.detect({ base: BASE, fetch: other.fetch }), null);
  const down = async () => { throw new TypeError('Failed to fetch'); };
  assert.equal(await HttpEngine.detect({ base: BASE, fetch: down }), null);
});

test('info().dev follows the host\'s dev field; an info without api is no engine', async () => {
  assert.equal((await new HttpEngine(INFO, { base: BASE, fetch: fakeFetch({}).fetch }).info()).dev, true);
  const host = { api: 'graphersal-database/1', server: { name: 'graphersal-server' }, engine_version: '0.1.0' };
  const other = await HttpEngine.detect({ base: BASE, fetch: fakeFetch({ 'GET /api/info': [200, host] }).fetch });
  assert.ok(other instanceof HttpEngine, 'any host naming the protocol');
  assert.equal((await other.info()).dev, false, 'not a dev server: no DEV badge');
  assert.equal((await other.info()).server, true);
  const notDev = fakeFetch({ 'GET /api/info': [200, { ...host, dev: 'yes' }] });
  assert.equal((await (await HttpEngine.detect({ base: BASE, fetch: notDev.fetch })).info()).dev, false, 'only true counts');
  const old = fakeFetch({ 'GET /api/info': [200, { server: 'graphersal-dev', dev: true }] });
  assert.equal(await HttpEngine.detect({ base: BASE, fetch: old.fetch }), null, 'the name alone is no engine');
});

test('execute posts the script and options as JSON and returns the server response', async () => {
  const response = { ok: true, terminal: 'execute', execution: { results: [1], error: null, profile: null }, graph: { vertex_count: 6 } };
  const { fetch, calls } = fakeFetch({ 'POST /api/ui/execute': [200, response] });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  const res = await engine.execute('g.v().count()', { profile: true });
  assert.deepEqual(res, response);
  assert.equal(calls[0].init.headers['Content-Type'], 'application/json');
  assert.deepEqual(JSON.parse(calls[0].init.body), { script: 'g.v().count()', options: { profile: true } });
  assert.deepEqual(await engine.graphInfo().catch(() => 'no route'), 'no route');
});

test('statistics is one GET; setSchema passes the mode as a query parameter', async () => {
  const stats = { statistics: { vertex_count: 6 }, memory: null, limits: { presets: { options: {} }, defaults: {} } };
  const info = { name: 'g', schema_mode: 'closed' };
  const { fetch, calls } = fakeFetch({ 'GET /api/v1/statistics': [200, stats], 'POST /api/v1/schema/set': [200, info] });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  assert.deepEqual(await engine.statistics(), stats);
  assert.deepEqual(await engine.setSchema({ mode: 'none' }, 'closed'), info);
  assert.equal(calls[1].path, '/api/v1/schema/set?mode=closed');
  assert.equal(calls[1].init.body, '{"mode":"none"}');
  await engine.setSchema('{}');
  assert.equal(calls[2].path, '/api/v1/schema/set');
});

test('stop cancels on the server and flags the cancelled run as stopped', async () => {
  let release;
  const pending = new Promise((r) => { release = r; });
  const { fetch, calls } = fakeFetch({
    'POST /api/ui/execute': [200, { ok: false, terminal: 'execute', execution: { results: [], error: { message: 'cancelled' }, profile: null } }],
    'POST /api/v1/cancel': [200, { cancelled: true }],
  });
  // The execute answer arrives only after the cancel.
  const slowFetch = async (url, init) => {
    if (String(url).endsWith('/api/ui/execute')) await pending;
    return fetch(url, init);
  };
  const engine = new HttpEngine(INFO, { base: BASE, fetch: slowFetch });
  const running = engine.execute('loop {}', {}, { runId: 7 });
  const stopped = await engine.stop(7);
  assert.deepEqual(stopped, { restored: null, cancelled: true });
  release();
  const res = await running;
  assert.equal(res.stopped, true);
  assert.deepEqual(calls.map((c) => `${c.method} ${c.path}`), ['POST /api/v1/cancel', 'POST /api/ui/execute']);
  // Both name the run: the server cancels exactly it.
  assert.deepEqual(JSON.parse(calls[0].init.body), { run_id: 7 });
  assert.deepEqual(JSON.parse(calls[1].init.body), { script: 'loop {}', options: {}, run_id: 7 });
});

test('stop without a run id cancels every run of the page (no body)', async () => {
  const { fetch, calls } = fakeFetch({ 'POST /api/v1/cancel': [200, { cancelled: false }] });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  assert.deepEqual(await engine.stop(), { restored: null, cancelled: false });
  assert.equal(calls[0].init.body, '');
});

test('the schema methods, views and saving map to their endpoints', async () => {
  const schema = { mode: 'open', vertices: {} };
  const { fetch, calls } = fakeFetch({
    'GET /api/v1/schema/stored': [200, 'null'],
    'GET /api/v1/schema/infer': [200, schema],
    'POST /api/v1/schema/set': [200, { vertex_count: 6, schema_mode: 'open' }],
    'POST /api/v1/schema/patch': [200, schema],
    'POST /api/v1/schema/validate': [200, { violations: {}, diff: [], compatible: true }],
    'POST /api/v1/schema/validate-patch': [200, { violations: {}, diff: [], compatible: true }],
    'POST /api/v1/schema/diff': [200, { changes: [], compatible: true }],
    'GET /api/ui/schema': [200, { mode: 'open', source: 'stored' }],
    'GET /api/v1/graph': [200, { vertex_count: 6, schema_mode: 'open' }],
    'GET /api/ui/graph-view': [200, { vertexIds: ['1'], vertexLabel: [0], vertexName: [null], edgeIds: ['0'], edgeSource: [0], edgeTarget: [0], edgeLabel: [1], labels: ['a', 'b'] }],
    'GET /api/ui/element': (init, u) => [200, { kind: u.searchParams.get('kind'), id: u.searchParams.get('id'), properties: { name: 'marko' } }],
    'GET /api/ui/completions': [200, []],
    'GET /api/ui/token-values': [200, { Order: ['asc', 'desc', 'shuffle'] }],
    'GET /api/v1/memory': [200, { total_bytes: 1 }],
    'GET /api/v1/export': (init, u) => [200, { text: u.searchParams.get('format'), schema: null, warnings: [] }],
    'POST /api/v1/save': [200, { path: '/tmp/g.json', format: 'graphson', bytes: 10, warnings: [] }],
  });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  assert.equal(await engine.getSchema(), null);
  assert.deepEqual(await engine.inferSchema(), schema);
  assert.equal((await engine.setSchema(schema)).schema_mode, 'open');
  assert.deepEqual(await engine.patchSchema({ mode: 'open' }), schema);
  assert.equal((await engine.validateSchema(schema)).compatible, true);
  assert.equal((await engine.validateSchemaPatch('{"mode":"closed"}')).compatible, true);
  assert.equal((await engine.diffSchema(schema)).compatible, true);
  assert.equal((await engine.schema()).source, 'stored');
  const view = await engine.graphView({ maxNodes: 3, maxEdges: 4 });
  assert.ok(view.edgeSource instanceof Uint32Array, 'typed index columns');
  assert.deepEqual(Array.from(view.edgeSource), [0]);
  assert.deepEqual((await engine.element('vertex', '1')).properties, { name: 'marko' });
  assert.deepEqual(await engine.completions(), []);
  assert.deepEqual(await engine.tokenValues(), { Order: ['asc', 'desc', 'shuffle'] });
  assert.equal((await engine.memoryUsage()).total_bytes, 1);
  assert.deepEqual(await engine.saveGraph('graphml'), { text: 'graphml', schema: null, warnings: [], format: 'graphml' });
  assert.equal((await engine.saveGraph()).format, 'graphson');
  assert.equal((await engine.saveToSource()).path, '/tmp/g.json');
  const sent = calls.find((c) => c.path === '/api/v1/schema/set');
  assert.deepEqual(JSON.parse(sent.init.body), schema);
  assert.ok(calls.some((c) => c.path === '/api/ui/graph-view?maxNodes=3&maxEdges=4'));
  assert.ok(calls.some((c) => c.path === '/api/ui/element?kind=vertex&id=1'));
  // patchSchema refreshes the graph info (schema mode).
  assert.ok(calls.some((c) => c.path === '/api/v1/graph'));
});

test('server errors reject with the server message; the graph cannot be replaced', async () => {
  const { fetch } = fakeFetch({ 'POST /api/v1/schema/set': [422, { error: 'Error: Invalid schema at /mode' }] });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  await assert.rejects(engine.setSchema({ mode: 'bogus' }), /Invalid schema at \/mode/);
  await assert.rejects(engine.loadGraph({ kind: 'modern' }), /--graph/);
  assert.deepEqual(await engine.listSampleGraphs(), []);
  const down = new HttpEngine(INFO, { base: BASE, fetch: async () => { throw new TypeError('Failed to fetch'); } });
  await assert.rejects(down.graphInfo(), /not reachable/);
});

test('ready gate: an action started before the engine exists waits for it', async () => {
  const gate = createReadyGate();
  const order = [];
  let engine = null;
  const early = (async () => {
    await gate.ready;
    order.push(engine ? 'ran with engine' : 'ran without engine');
  })();
  await new Promise((r) => setTimeout(r, 5));
  assert.deepEqual(order, []);
  assert.equal(gate.isOpen(), false);
  engine = {};
  gate.open();
  gate.open(); // idempotent
  await early;
  assert.deepEqual(order, ['ran with engine']);
  assert.equal(gate.isOpen(), true);
});

test('a Store directory: store info, checkpoint, mark, snapshot downloads', async () => {
  const store = { dir: '/tmp/data', commit_seq: 4, snapshots: [{ commit_seq: 2, name: 'm' }], marks: [] };
  const gsnap = new Uint8Array([71, 82, 83, 76]);
  const routes = {
    'GET /api/v1/store': [200, { store }],
    'POST /api/v1/store/checkpoint': (init) => [200, { snapshot: { commit_seq: 4, name: JSON.parse(init.body).name } }],
    'POST /api/v1/store/mark': (init) => [200, { mark: { name: JSON.parse(init.body).name, commit_seq: 4 } }],
  };
  const { fetch: jsonFetch, calls } = fakeFetch(routes);
  const fetch = async (url, init = {}) => {
    const u = new URL(url);
    if (u.pathname === '/api/v1/export' && u.searchParams.get('format') === 'gsnap') {
      return { ok: true, status: 200, arrayBuffer: async () => gsnap.buffer };
    }
    return jsonFetch(url, init);
  };
  const engine = new HttpEngine({ ...INFO, store: '/tmp/data' }, { base: BASE, fetch });
  assert.equal((await engine.info()).store, '/tmp/data');
  assert.deepEqual(await engine.storeInfo(), store);
  assert.deepEqual(await engine.checkpoint('nightly'), { commit_seq: 4, name: 'nightly' });
  assert.deepEqual(await engine.mark('m2'), { name: 'm2', commit_seq: 4 });
  assert.equal(calls[1].init.headers['Content-Type'], 'application/json');
  assert.equal(engine.snapshotUrl(2), `${BASE}api/v1/store/snapshot?commit=2`);
  const saved = await engine.saveGraph('snapshot');
  assert.equal(saved.format, 'snapshot');
  assert.deepEqual([...saved.bytes], [...gsnap]);
  // Without a store the server answers null.
  const plain = new HttpEngine(INFO, { base: BASE, fetch: fakeFetch({ 'GET /api/v1/store': [200, { store: null }] }).fetch });
  assert.equal(await plain.storeInfo(), null);
  assert.equal((await plain.info()).maintenance, null);
});

test('a damaged store: info() carries the maintenance report for the banner', async () => {
  const maintenance = { recoverable: false, commit_seq: 8, damage: [{ kind: 'wal_record', lost: true, text: 'x' }] };
  const engine = new HttpEngine({ ...INFO, store: '/tmp/data', maintenance }, { base: BASE, fetch: fakeFetch({}).fetch });
  const info = await engine.info();
  assert.equal(info.store, '/tmp/data');
  assert.deepEqual(info.maintenance, maintenance);
});

test('a backup directory: info() carries its marker for the read-only banner', async () => {
  const backup = { commit_seq: 7, taken_text: '2026-10-08T04:57:01Z', restore: 'graphersal store restore /tmp/bk' };
  const engine = new HttpEngine({ ...INFO, store: '/tmp/bk', backup }, { base: BASE, fetch: fakeFetch({}).fetch });
  const info = await engine.info();
  assert.deepEqual(info.backup, backup);
  const plain = new HttpEngine(INFO, { base: BASE, fetch: fakeFetch({}).fetch });
  assert.equal((await plain.info()).backup, null);
});

test('time travel on a Store: view, back to live, fork, rollback and the attic', async () => {
  const view = { commit_seq: 2, label: 'Read-only view of commit 2', time_text: '2026-10-08T02:43:00Z' };
  const body = (init) => JSON.parse(init.body);
  const { fetch, calls } = fakeFetch({
    'POST /api/v1/store/view': (init) => [200, { view: { ...view, target: body(init).target }, graph: { name: view.label, vertex_count: 2 } }],
    'POST /api/v1/store/live': [200, { view: null, graph: { name: '/tmp/data', vertex_count: 5 } }],
    'POST /api/v1/store/fork': (init) => [200, { fork: { dir: body(init).dir || '/tmp/data-fork-commit-2', commit_seq: 2, open: 'graphersal --graph /tmp/data-fork-commit-2 --server --port 0' } }],
    'POST /api/v1/store/rollback': (init) => [200, { rollback: { target: 2, previous_commit_seq: 5, attic: body(init).delete ? null : 'a1' }, graph: { vertex_count: 2 }, store: { commit_seq: 2 } }],
    'GET /api/v1/store/attic/changes': (init, u) => [200, { id: u.searchParams.get('id'), commit_count: 3, commits: [] }],
    'POST /api/v1/store/verify': [200, { verify: { ok: true, problems: [], notes: [] } }],
    'GET /api/v1/store/compaction': [200, { compaction: { recommended: false, reason: 'small' } }],
    'POST /api/v1/store/compact': [200, { compact: { bytes_freed: 10 }, compaction: { recommended: false } }],
    'POST /api/v1/store/attic/restore': [200, { restored: { commit_seq: 5 }, graph: { vertex_count: 5 }, store: { commit_seq: 5 } }],
    'POST /api/v1/store/attic/fork': (init) => [200, { fork: { dir: '/tmp/x', commit_seq: 5, id: body(init).id } }],
    'POST /api/v1/store/attic/remove': (init) => [200, { removed: body(init).id }],
  });
  const engine = new HttpEngine({ ...INFO, store: '/tmp/data', view: null }, { base: BASE, fetch });
  assert.equal((await engine.info()).view, null);

  const opened = await engine.openView({ mark: 'm1' });
  assert.deepEqual(opened.view.target, { mark: 'm1' });
  assert.equal((await engine.info()).view.commit_seq, 2, 'info() follows the view');
  assert.equal(engine.graph.vertex_count, 2);
  await engine.closeView();
  assert.equal((await engine.info()).view, null);
  assert.equal(engine.graph.vertex_count, 5);

  const fork = await engine.fork({ commit: 2 });
  assert.equal(fork.fork.dir, '/tmp/data-fork-commit-2');
  assert.deepEqual(body(calls.at(-1).init), { target: { commit: 2 }, dir: '' });
  await engine.fork({ time: '2026-10-08T02:43Z' }, 'branch');
  assert.deepEqual(body(calls.at(-1).init), { target: { time: '2026-10-08T02:43Z' }, dir: 'branch' });

  await engine.openView({ commit: 2 });
  const rolled = await engine.rollback({ commit: 2 });
  assert.equal(rolled.rollback.attic, 'a1');
  assert.deepEqual(body(calls.at(-1).init), { target: { commit: 2 }, delete: false });
  assert.equal((await engine.info()).view, null, 'a rollback ends a view');
  const deleted = await engine.rollback({ commit: 1 }, true);
  assert.equal(deleted.rollback.attic, null);
  assert.equal(body(calls.at(-1).init).delete, true);

  const changes = await engine.atticChanges('2026 a/b');
  assert.equal(changes.id, '2026 a/b');
  assert.equal(calls.at(-1).path, '/api/v1/store/attic/changes?id=2026%20a%2Fb&offset=0&limit=100');
  await engine.atticChanges('a1', 100, 50);
  assert.equal(calls.at(-1).path, '/api/v1/store/attic/changes?id=a1&offset=100&limit=50');
  assert.equal((await engine.verifyStore()).verify.ok, true);
  assert.equal(calls.at(-1).path, '/api/v1/store/verify');
  assert.equal((await engine.compactionAdvice()).compaction.recommended, false);
  assert.equal(calls.at(-1).path, '/api/v1/store/compaction');
  assert.equal(calls.at(-1).method, 'GET');
  assert.equal((await engine.compactStore()).compact.bytes_freed, 10);
  assert.equal(calls.at(-1).path, '/api/v1/store/compact');
  assert.equal(body(calls.at(-1).init).drop_marks, false);
  await engine.compactStore({ drop_marks: true });
  assert.equal(body(calls.at(-1).init).drop_marks, true);
  assert.equal((await engine.atticRestore('a1')).restored.commit_seq, 5);
  assert.equal(engine.graph.vertex_count, 5);
  assert.equal((await engine.atticFork('a1')).fork.id, 'a1');
  assert.equal((await engine.atticRemove('a1')).removed, 'a1');
  for (const c of calls.filter((c) => c.method === 'POST')) {
    assert.equal(c.init.headers['Content-Type'], 'application/json');
  }
});

test('time-travel errors reject with the server message', async () => {
  const { fetch } = fakeFetch({
    'POST /api/v1/store/fork': [409, { error: "'/tmp/b' exists already: a fork needs a new directory" }],
    'POST /api/v1/store/attic/restore': [422, { error: 'Error: cannot restore the attic entry: the store has new commits since the rollback' }],
  });
  const engine = new HttpEngine({ ...INFO, store: '/tmp/data' }, { base: BASE, fetch });
  await assert.rejects(engine.fork({ commit: 1 }, '/tmp/b'), /exists already/);
  await assert.rejects(engine.atticRestore('a1'), /new commits/);
});

test('saved queries map to /api/v1/queries*', async () => {
  const entry = { name: 'q', folder: 'a/b', params: [], status: 'ok' };
  const { fetch, calls } = fakeFetch({
    'GET /api/v1/queries': [200, [entry]],
    'GET /api/v1/queries/get': [200, entry],
    'POST /api/v1/queries/define': [200, { ok: false, errors: [{ field: 'name', message: 'bad' }] }],
    'POST /api/v1/queries/drop': [200, { dropped: true }],
    'POST /api/v1/queries/move': [200, entry],
    'POST /api/ui/queries/call-text': [200, { text: 'g.query("q", #{n: 1})' }],
    'GET /api/v1/catalog/export': [200, '{"definitions":[]}\n'],
    'POST /api/v1/catalog/load': [200, { loaded: 1, graph: { saved_queries: 1 } }],
  });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  assert.deepEqual(await engine.listQueries('a/b'), [entry]);
  assert.ok(calls.some((c) => c.path === '/api/v1/queries?folder=a%2Fb'));
  assert.equal((await engine.getQuery('q')).name, 'q');
  assert.equal((await engine.defineQuery({ name: '1' })).errors[0].field, 'name');
  assert.equal((await engine.dropQuery('q')).dropped, true);
  assert.equal((await engine.moveQuery('q', 'a/b')).folder, 'a/b');
  assert.equal(await engine.queryCallText('q', { n: 1 }), 'g.query("q", #{n: 1})');
  assert.deepEqual(JSON.parse(calls.find((c) => c.path === '/api/ui/queries/call-text').init.body), { name: 'q', args: { n: 1 } });
  assert.equal(await engine.saveCatalog(), '{"definitions":[]}\n');
  const file = { name: 'q.json', text: async () => '{"definitions":[]}' };
  assert.equal((await engine.loadCatalog(file)).loaded, 1);
  await assert.rejects(engine.loadCatalog({ name: 'q.txt', text: async () => '' }), /JSON/);
});

test('compression rules map to /api/v1/compression*', async () => {
  const rule = { name: 'cv', element: 'vertex', label: 'customer', path: '$.cv', min_bytes: 256, dictionary: true, stats: {} };
  const { fetch, calls } = fakeFetch({
    'GET /api/v1/compression': [200, [rule]],
    'POST /api/v1/compression/define': [200, { ok: true, rule }],
    'POST /api/v1/compression/drop': [200, { dropped: true }],
    'POST /api/v1/compression/recompress': [200, rule],
  });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  assert.deepEqual(await engine.listCompressions(), [rule]);
  assert.equal((await engine.defineCompression({ name: 'cv', label: 'customer', path: 'cv' })).ok, true);
  assert.deepEqual(JSON.parse(calls.find((c) => c.path === '/api/v1/compression/define').init.body).path, 'cv');
  assert.equal((await engine.dropCompression('cv')).dropped, true);
  assert.deepEqual(JSON.parse(calls.find((c) => c.path === '/api/v1/compression/drop').init.body), { name: 'cv' });
  assert.equal((await engine.recompress('cv')).name, 'cv');
});

test('a compression estimate maps to POST /api/v1/compression/estimate', async () => {
  const answer = { ok: true, estimate: { values_found: 4, candidates: [], best: null, graph_changed: false } };
  const { fetch, calls } = fakeFetch({ 'POST /api/v1/compression/estimate': [200, answer] });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  const spec = { element: 'vertex', label: 'person', path: 'name' };
  assert.deepEqual(await engine.estimateCompression(spec), answer);
  assert.deepEqual(JSON.parse(calls.find((c) => c.path === '/api/v1/compression/estimate').init.body), spec);
});

test('the snapshot download URL leaves the models out on request', async () => {
  const { HttpEngine } = await import('../js/engine/http-engine.js');
  const engine = new HttpEngine({ store: '/tmp/data' }, { base: 'http://127.0.0.1:1/', fetch: async () => { throw new Error('no fetch'); } });
  assert.equal(engine.snapshotUrl(2), 'http://127.0.0.1:1/api/v1/store/snapshot?commit=2');
  assert.equal(engine.snapshotUrl(2, false), 'http://127.0.0.1:1/api/v1/store/snapshot?commit=2&models=without');
});

test('the Store menu loads in two calls: the summary at once, the sizes and the advice after', async () => {
  const store = { dir: '/tmp/data', commit_seq: 4, compaction: null, store_bytes: null, details_pending: true };
  const details = { commit_seq: 4, compaction: { recommended: false }, store_bytes: 10, store_bytes_text: '10 B' };
  const { fetch, calls } = fakeFetch({
    'GET /api/v1/store/summary': [200, { store }],
    'GET /api/v1/store/details': [200, { details }],
  });
  const engine = new HttpEngine({ ...INFO, store: '/tmp/data' }, { base: BASE, fetch });
  assert.deepEqual(await engine.storeSummary(), store);
  assert.deepEqual(await engine.storeDetails(), details);
  assert.deepEqual(calls.map((c) => c.path), ['/api/v1/store/summary', '/api/v1/store/details']);
  const plain = new HttpEngine(INFO, { base: BASE, fetch: fakeFetch({ 'GET /api/v1/store/summary': [200, { store: null }] }).fetch });
  assert.equal(await plain.storeSummary(), null);
});

test('the current state downloads with the models unless they are left out', async () => {
  const gsnap = new Uint8Array([1, 2]);
  const urls = [];
  const fetch = async (url) => { urls.push(String(url)); return new Response(gsnap); };
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  assert.equal((await engine.saveGraph('snapshot')).withoutModels, false);
  assert.equal((await engine.saveGraph('snapshot', { withModels: false })).withoutModels, true);
  assert.deepEqual(urls, [`${BASE}api/v1/export?format=gsnap`, `${BASE}api/v1/export?format=gsnap&models=without`]);
});

test('info() passes the UI profile and the read-only flag on', async () => {
  const plain = new HttpEngine(INFO, { base: BASE, fetch: fakeFetch({}).fetch });
  assert.equal((await plain.info()).uiProfile, null, 'none: the page shows full');
  assert.equal((await plain.info()).readOnly, false);
  const profile = { name: 'memory', title: 'Memory', startTab: 'o', tabs: [{ id: 'o', title: 'O', module: 'o.js' }] };
  for (const uiProfile of ['demo', profile]) {
    const engine = new HttpEngine({ ...INFO, ui_profile: uiProfile, read_only: true }, { base: BASE, fetch: fakeFetch({}).fetch });
    assert.deepEqual((await engine.info()).uiProfile, uiProfile);
    assert.equal((await engine.info()).readOnly, true);
  }
});

test('runSavedQuery posts {name, params} to /api/v1/query; a refusal rejects with the server text', async () => {
  const answer = {
    results: [{ name: 'marko' }], columns: ['name'], mutated: false,
    changes: { data: false, schema: false, definitions: false },
    counters: { vertices_created: 0, vertices_deleted: 0, edges_created: 0, edges_deleted: 0, properties_set: 0, labels_changed: 0 },
    commit_seq: null,
  };
  const { fetch, calls } = fakeFetch({
    'POST /api/v1/query': (init) => {
      const body = JSON.parse(init.body);
      if (body.name === 'hidden') return [403, { type: 'https://graphersal.dev/http/errors.html#2007', title: 'Not offered', status: 403, detail: 'the saved query "hidden" is not offered by this server', code: 2007, retryable: false }];
      if (body.name === 'broken') return [422, { type: 'https://graphersal.dev/http/errors.html#3007', title: 'Arithmetic error', status: 422, detail: 'division by zero', code: 3007, retryable: false, help: 'Check the divisor.' }];
      return [200, answer];
    },
  });
  const engine = new HttpEngine({ ...INFO, api_mode: 'allow-list' }, { base: BASE, fetch });
  assert.deepEqual(await engine.runSavedQuery('people', { min_age: 30, project: 'p' }), answer);
  const call = calls.find((c) => c.path === '/api/v1/query');
  assert.equal(call.method, 'POST');
  assert.equal(call.init.headers['Content-Type'], 'application/json');
  assert.deepEqual(JSON.parse(call.init.body), { name: 'people', params: { min_age: 30, project: 'p' } });
  assert.deepEqual(JSON.parse((await engine.runSavedQuery('people'), calls.at(-1).init.body)), { name: 'people', params: {} });
  await assert.rejects(engine.runSavedQuery('hidden', {}), (e) => e.status === 403 && /not offered by this server/.test(e.message));
  // The query's own failure: the status of its code, its problem document on the error.
  await assert.rejects(engine.runSavedQuery('broken', {}), (e) => e.status === 422 && e.problem.code === 3007
    && e.problem.help === 'Check the divisor.' && e.message === 'division by zero\nCheck the divisor.');
});

test('queryAnswer passes the envelope and throws a problem document like a refusal', () => {
  const envelope = { results: [1], mutated: false, changes: {}, counters: null, commit_seq: null };
  assert.equal(queryAnswer(envelope), envelope);
  assert.equal(isProblemDocument(envelope), false);
  const problem = { type: 'x', title: 'Unknown saved query', status: 404, detail: 'no query "q"', code: 1010, retryable: false };
  assert.equal(isProblemDocument(problem), true);
  assert.throws(() => queryAnswer(problem), (e) => e.status === 404 && e.problem === problem && e.message === 'no query "q"');
  assert.throws(() => queryAnswer({ ...problem, help: 'Define it.' }), (e) => e.message === 'no query "q"\nDefine it.');
});

test('info() names the API mode: allow-list only when the server says so', async () => {
  const plain = new HttpEngine(INFO, { base: BASE, fetch: fakeFetch({}).fetch });
  assert.equal((await plain.info()).apiMode, 'full');
  const allow = new HttpEngine({ ...INFO, api_mode: 'allow-list' }, { base: BASE, fetch: fakeFetch({}).fetch });
  assert.equal((await allow.info()).apiMode, 'allow-list');
  const odd = new HttpEngine({ ...INFO, api_mode: 'something' }, { base: BASE, fetch: fakeFetch({}).fetch });
  assert.equal((await odd.info()).apiMode, 'full');
});

// The host's request headers (`window.GRAPHERSAL_ENGINE = {headers}`, not covered by the compatibility policy).

test('hostHeaders: valid entries are kept, problems name the header but never its value', () => {
  assert.deepEqual(hostHeaders(undefined), { headers: {}, problems: [] });
  assert.deepEqual(hostHeaders({}), { headers: {}, problems: [] });
  const secret = 'Bearer s3cr3t';
  const { headers, problems } = hostHeaders({
    headers: {
      Authorization: secret,
      'X-Extra': 'one',
      'bad name': 'x',
      Accept: 'text/html',
      'x-graphersal-client': 'other',
      'X-Broken': 'a\r\nInjected: 1',
      'X-Number': 7,
    },
  });
  assert.deepEqual(headers, { Authorization: secret, 'X-Extra': 'one' });
  assert.ok(Object.isFrozen(headers));
  assert.equal(problems.length, 5, problems.join('\n'));
  assert.ok(problems.every((p) => !p.includes('s3cr3t') && !p.includes('Injected') && !p.includes('other')), problems.join('\n'));
  assert.match(hostHeaders('token').problems[0], /must be an object/);
  assert.match(hostHeaders({ headers: [] }).problems[0], /headers must be an object/);
});

test('host headers: read once from window.GRAPHERSAL_ENGINE and sent with every request', async () => {
  const response = { ok: true, terminal: 'execute', execution: { results: [1], error: null, profile: null }, graph: {} };
  const gsnap = new Uint8Array([1, 2, 3]);
  const { fetch, calls } = fakeFetch({
    'GET /api/info': [200, INFO],
    'POST /api/ui/execute': [200, response],
    'POST /api/v1/query': [200, { ok: true, results: [] }],
    'GET /api/v1/changes': [200, { seq: 1, changes: [] }],
    'GET /api/v1/catalog/export': [200, '{"definitions":[]}\n'],
  });
  const withBytes = async (url, init = {}) => {
    if (new URL(url).pathname === '/api/v1/export') {
      calls.push({ method: 'GET', path: '/api/v1/export', init });
      return { ok: true, status: 200, arrayBuffer: async () => gsnap.buffer };
    }
    return fetch(url, init);
  };
  globalThis.GRAPHERSAL_ENGINE = { headers: { Authorization: 'Bearer abc' } };
  let engine;
  try {
    engine = await HttpEngine.detect({ base: BASE, fetch: withBytes });
  } finally {
    delete globalThis.GRAPHERSAL_ENGINE;
  }
  // Read once: a later change of the global does not reach the engine.
  globalThis.GRAPHERSAL_ENGINE = { headers: { Authorization: 'Bearer changed' } };
  try {
    await engine.execute('g.v().count()');
    await engine.runSavedQuery('memory.memories', {});
    await engine.changes();
    await engine.saveCatalog();
    await engine.saveGraph('snapshot');
  } finally {
    delete globalThis.GRAPHERSAL_ENGINE;
  }
  assert.deepEqual(calls.map((c) => c.path.split('?')[0]),
    ['/api/info', '/api/ui/execute', '/api/v1/query', '/api/v1/changes', '/api/v1/catalog/export', '/api/v1/export']);
  for (const call of calls) {
    assert.equal(call.init.headers.Authorization, 'Bearer abc', call.path);
    assert.ok(!call.path.includes('abc'), `the token is never in a URL: ${call.path}`);
  }
  // The engine's own headers stay as they were.
  assert.equal(calls[1].init.headers['Content-Type'], 'application/json');
  assert.equal(calls[1].init.headers['X-Graphersal-Client'], engine.clientId);
  // A download link cannot carry a header: no snapshot links then.
  assert.equal(engine.snapshotUrl(3), null);
});

test('host headers: unused, requests and snapshot links are exactly as before', async () => {
  const { fetch, calls } = fakeFetch({ 'GET /api/info': [200, INFO], 'GET /api/v1/changes': [200, { seq: 1, changes: [] }] });
  const engine = await HttpEngine.detect({ base: BASE, fetch });
  await engine.changes();
  assert.deepEqual(calls[0].init.headers, { Accept: 'application/json' });
  assert.deepEqual(calls[1].init.headers, { Accept: 'application/json', 'X-Graphersal-Client': engine.clientId });
  assert.equal(engine.snapshotUrl(3), `${BASE}api/v1/store/snapshot?commit=3`);
  // Invalid host headers are ignored with a warning that names no value.
  const warnings = [];
  const warn = console.warn;
  console.warn = (text) => warnings.push(text);
  globalThis.GRAPHERSAL_ENGINE = { headers: { 'bad name': 'secret-value' } };
  try {
    const odd = new HttpEngine(INFO, { base: BASE, fetch });
    assert.deepEqual(odd.hostHeaders, {});
  } finally {
    delete globalThis.GRAPHERSAL_ENGINE;
    console.warn = warn;
  }
  assert.equal(warnings.length, 1);
  assert.ok(!warnings[0].includes('secret-value'), warnings[0]);
});

test('a host naming apiPaths is spoken to on api/v1/ (public) and api/ui/ (UI-internal) paths', async () => {
  const versioned = { ...INFO, api_paths: { v1: '/api/v1', ui: '/api/ui' } };
  const { fetch, calls } = fakeFetch({
    'GET /api/info': [200, versioned],
    'POST /api/ui/execute': [200, { ok: true, terminal: 'execute', execution: { results: [1], error: null, profile: null } }],
    'GET /api/ui/graph-view': [200, { vertexIds: [], vertexLabel: [], vertexName: [], edgeIds: [], edgeSource: [], edgeTarget: [], edgeLabel: [], labels: [], truncated: false }],
    'GET /api/v1/store/summary': [200, { store: null }],
    'POST /api/ui/ai/conversations': [200, { id: 'c1' }],
  });
  const engine = await HttpEngine.detect({ base: BASE, fetch });
  await engine.execute('g.v().count()', {});
  await engine.graphView({ maxNodes: 3, maxEdges: 4 }).catch(() => {});
  await engine.aiCreateConversation();
  assert.equal(calls[0].path, '/api/info', 'the probe stays on the discovery endpoint');
  assert.ok(calls.some((c) => c.path === '/api/ui/execute'));
  assert.ok(calls.some((c) => c.path === '/api/ui/graph-view?maxNodes=3&maxEdges=4'));
  assert.ok(calls.some((c) => c.path === '/api/ui/ai/conversations'));
  assert.equal(new URL(engine.snapshotUrl(5, false)).pathname, '/api/v1/store/snapshot');
});

test('apiPath maps an endpoint to its prefix: api/v1/ public, api/ui/ UI-internal', async () => {
  const { apiPath } = await import('../js/engine/http-engine.js');
  assert.equal(apiPath('gql'), 'v1/gql');
  assert.equal(apiPath('store/attic/changes?id=1'), 'v1/store/attic/changes?id=1');
  assert.equal(apiPath('schema/infer'), 'v1/schema/infer');
  assert.equal(apiPath('indexes'), 'v1/indexes');
  assert.equal(apiPath('execute'), 'ui/execute');
  assert.equal(apiPath('element?kind=vertex&id=1'), 'ui/element?kind=vertex&id=1');
  assert.equal(apiPath('schema'), 'ui/schema');
  assert.equal(apiPath('schema/view'), 'ui/schema/view');
  assert.equal(apiPath('element/edit?kind=vertex&id=1'), 'ui/element/edit?kind=vertex&id=1');
  assert.equal(apiPath('ai/conversations/7/events?after=0'), 'ui/ai/conversations/7/events?after=0');
});

test('a problem document rejects with its detail and help; in-band calls resolve to {ok: false}', async () => {
  const problem = {
    type: 'https://graphersal.dev/http/errors.html#1040', title: 'Invalid definition', status: 400,
    detail: 'name: empty', code: 1040, retryable: false, help: 'give it a name',
    details: { errors: [{ field: 'name', message: 'empty' }] },
  };
  const readOnly = { type: 'x', title: 'Database is read-only', status: 409, detail: 'the graph is read-only', code: 7003, retryable: false };
  const routes = {};
  for (const prefix of ['/api/', '/api/v1/']) {
    routes[`POST ${prefix}queries/define`] = [400, problem];
    routes[`POST ${prefix}schema/set`] = [409, readOnly];
  }
  const { fetch } = fakeFetch(routes);
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  const defined = await engine.defineQuery({ name: '' });
  assert.equal(defined.ok, false);
  assert.equal(defined.code, 1040);
  assert.deepEqual(defined.errors, problem.details.errors);
  assert.equal(defined.error, 'name: empty\ngive it a name');
  await assert.rejects(engine.setSchema({ mode: 'none' }, 'closed'), (err) => {
    assert.equal(err.message, 'the graph is read-only');
    assert.equal(err.status, 409);
    assert.equal(err.problem.code, 7003);
    return true;
  });
});

test('in-band endpoints: a public success answer without ok reads as {ok: true}, a problem as {ok: false}', async () => {
  // The wire shapes of 0.12.0: no `ok` member on a success, a problem document with its status on a failure.
  const { fetch } = fakeFetch({
    'POST /api/v1/queries/define': [200, { query: { name: 'q' }, revision: 'r1' }],
    'POST /api/v1/advise/restore': [200, {}],
    'POST /api/v1/memory/report': [200, { report: { total_bytes: 1 } }],
    'POST /api/v1/compression/define': [400, { type: 'about:blank', title: 'Invalid definition', status: 400, code: 1000,
      detail: 'the rule is not valid', details: { errors: [{ field: 'codec', message: 'unknown' }] } }],
  });
  const engine = new HttpEngine(INFO, { base: BASE, fetch });
  assert.deepEqual(await engine.defineQuery({ name: 'q' }), { ok: true, query: { name: 'q' }, revision: 'r1' });
  assert.deepEqual(await engine.restoreRecommendation('x'), { ok: true });
  const memory = await engine.memoryReport({});
  assert.equal(memory.ok, true);
  assert.equal(memory.report.total_bytes, 1);
  const refused = await engine.defineCompression({ name: 'c' });
  assert.equal(refused.ok, false);
  assert.equal(refused.errors[0].field, 'codec');
});
