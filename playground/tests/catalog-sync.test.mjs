// Node tests of the catalog sync (js/catalog-sync.js): the one place that keeps the page's graph
// info (the Catalog dropdown's counts) and the loaded catalog lists in step with the engine, for
// every path that can change the catalog: a manager's Save/Drop, Optimize's Apply (one or
// several), Load catalog, a run whose answer says `changes.definitions`, a change seen in the
// change feed, a graph load or store swap. A fake engine plays the dev server / the worker:
// it answers in the order it received the requests.
// Run: node --test playground/tests/*.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createCatalogSync, definitionsChanged, listKind, LIST_KINDS } from '../js/catalog-sync.js';
import { catalogMenuItems } from '../js/indexes.js';
import { jobsMenuItem } from '../js/jobs.js';

/** The info `Session::info()` answers for a catalog `{kind: n}`. */
function infoOf(catalog, vertex_count = 6) {
  return {
    name: 'Modern', kind: 'modern', vertex_count, edge_count: 6, schema_mode: null,
    saved_queries: catalog.query || 0,
    compression_rules: catalog.compression || 0,
    property_indexes: (catalog.property_index || 0) + (catalog.property_index_ext || 0),
    catalog: { ...catalog }, warnings: [],
  };
}

/** A promise with its resolve/reject outside. */
function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

const tick = () => new Promise((r) => setImmediate(r));

/**
 * A page around the sync: `state.graph` (what the dropdown reads), the lists, and a fake engine
 * whose `catalog` the test changes (as a commit would). `manual: true` holds every info read until
 * the test releases it (`pending`).
 */
function page({ manual = false, loaded = { query: true, compression: false, property_index: false, job: true } } = {}) {
  const engine = { catalog: {}, vertex_count: 6, reads: 0, pending: [], failNext: false };
  const state = { graph: null, lists: { query: 0, compression: 0, property_index: 0, job: 0 } };
  const sync = createCatalogSync({
    fetchInfo: () => {
      engine.reads++;
      if (engine.failNext) {
        engine.failNext = false;
        return Promise.reject(new Error('The dev server is not reachable'));
      }
      // The info is computed when the engine takes the request (FIFO), not when it arrives.
      const info = infoOf(engine.catalog, engine.vertex_count);
      if (!manual) return Promise.resolve(info);
      const d = deferred();
      engine.pending.push(() => d.resolve(info));
      return d.promise;
    },
    applyInfo: (info) => { state.graph = info; },
    reload: Object.fromEntries(LIST_KINDS.map((k) => [k, async () => { state.lists[k]++; }])),
    isLoaded: (k) => !!loaded[k],
  });
  const menu = () => Object.fromEntries(
    [...catalogMenuItems(state.graph), jobsMenuItem(state.graph, null)].map((i) => [i.id, i.count]),
  );
  return { engine, state, sync, menu };
}

test('definitionsChanged reads the answer\'s changes.definitions only', () => {
  assert.equal(definitionsChanged({ changes: { data: false, schema: false, definitions: true } }), true);
  assert.equal(definitionsChanged({ changes: { data: true, schema: false, definitions: false } }), false);
  assert.equal(definitionsChanged({ mutated: true }), false);
  assert.equal(definitionsChanged(null), false);
});

test('listKind maps catalog kinds and Optimize recommendation kinds to the lists', () => {
  assert.equal(listKind('query'), 'query');
  assert.equal(listKind('compression'), 'compression');
  assert.equal(listKind('property_index'), 'property_index');
  assert.equal(listKind('property_index_ext'), 'property_index');
  assert.equal(listKind('job'), 'job');
  assert.equal(listKind('add_compression'), 'compression');
  assert.equal(listKind('drop_compression'), 'compression');
  assert.equal(listKind('add_index'), 'property_index');
  assert.equal(listKind('drop_index'), 'property_index');
  assert.equal(listKind('embedding_model'), null);
  assert.equal(listKind(undefined), null);
});

test('Optimize Apply (one or several): the dropdown shows the new counts, the loaded lists reload', async () => {
  const p = page({ loaded: { query: true, compression: true, property_index: false, job: true } });
  p.sync.offer(infoOf({}));
  assert.equal(p.menu().compression, 0);
  // Apply selected: two compression rules and an index in one commit.
  p.engine.catalog = { compression: 2, property_index: 1 };
  await p.sync.changed(['add_compression', 'add_compression', 'add_index']);
  assert.deepEqual(
    { compression: p.menu().compression, indexes: p.menu().indexes },
    { compression: 2, indexes: 1 },
  );
  assert.equal(p.engine.reads, 1, 'one info read');
  // The compression list is loaded (its manager was open once): reloaded once; the indexes list
  // was never read, its manager reads it when it opens; the others are not touched.
  assert.deepEqual(p.state.lists, { query: 0, compression: 1, property_index: 0, job: 0 });
});

test('a manager\'s Save/Drop of each kind updates its count', async () => {
  const p = page();
  p.sync.offer(infoOf({}));
  for (const [kind, id, catalog] of [
    ['query', 'queries', { query: 1 }],
    ['compression', 'compression', { query: 1, compression: 1 }],
    ['property_index', 'indexes', { query: 1, compression: 1, property_index_ext: 1 }],
    ['job', 'jobs', { query: 1, compression: 1, property_index_ext: 1, job: 2 }],
  ]) {
    p.engine.catalog = catalog;
    await p.sync.changed([kind]);
    assert.equal(p.menu()[id], kind === 'job' ? 2 : 1, kind);
  }
  // Dropping everything (Drop selected, a drop of each kind).
  p.engine.catalog = {};
  await p.sync.changed(['compression']);
  assert.deepEqual(p.menu(), { queries: 0, compression: 0, indexes: 0, jobs: 0 });
});

test('a run whose answer says changes.definitions: its info goes in, the loaded lists reload, no extra read', async () => {
  const p = page();
  p.sync.offer(infoOf({}));
  const t = p.sync.ticket();
  await p.sync.answered({
    ok: true, mutated: true, changes: { data: false, schema: false, definitions: true },
    graph: infoOf({ property_index: 1 }),
  }, t);
  assert.equal(p.menu().indexes, 1);
  assert.equal(p.engine.reads, 0);
  assert.deepEqual(p.state.lists, { query: 1, compression: 0, property_index: 0, job: 1 });
});

test('a data-only run reloads no list (no catalog reload per run)', async () => {
  const p = page({ loaded: { query: true, compression: true, property_index: true, job: true } });
  const t = p.sync.ticket();
  await p.sync.answered({ ok: true, mutated: true, changes: { data: true, schema: false, definitions: false }, graph: infoOf({}, 7) }, t);
  await p.sync.answered({ ok: true, mutated: false, changes: { data: false, schema: false, definitions: false }, graph: infoOf({}, 7) }, p.sync.ticket());
  assert.equal(p.state.graph.vertex_count, 7);
  assert.deepEqual(p.state.lists, { query: 0, compression: 0, property_index: 0, job: 0 });
  assert.equal(p.engine.reads, 0);
});

test('a mutating answer without an info (a saved query run) re-reads it', async () => {
  const p = page();
  p.sync.offer(infoOf({}));
  p.engine.catalog = { query: 3 };
  await p.sync.answered({ ok: true, mutated: true, results: [] }, p.sync.ticket());
  assert.equal(p.engine.reads, 1);
  assert.equal(p.menu().queries, 3);
  await p.sync.answered({ ok: true, mutated: false, results: [] }, p.sync.ticket());
  assert.equal(p.engine.reads, 1, 'a reading run changes nothing');
});

test('an info read sent before a change never puts back the old counts', async () => {
  const p = page({ manual: true });
  p.sync.offer(infoOf({}));
  // A read (e.g. an element edit's) is sent and taken by the engine before the commit ...
  const slow = p.sync.refreshInfo();
  // ... then a run defines a rule; its answer (with the new info) arrives first.
  p.engine.catalog = { compression: 1 };
  const t = p.sync.ticket();
  await p.sync.answered({ ok: true, mutated: true, changes: { definitions: true }, graph: infoOf({ compression: 1 }) }, t);
  assert.equal(p.menu().compression, 1);
  // The old read answers last: dropped.
  p.engine.pending.shift()();
  await slow;
  assert.equal(p.menu().compression, 1);
});

test('changes while a read is in flight: exactly one more read, and it carries the latest counts', async () => {
  const p = page({ manual: true });
  p.sync.offer(infoOf({}));
  const first = p.sync.changed(['compression']);
  assert.equal(p.engine.reads, 1);
  // Two more applies while the first read waits (it was taken before them).
  p.engine.catalog = { compression: 1 };
  const second = p.sync.changed(['compression']);
  p.engine.catalog = { compression: 2 };
  const third = p.sync.changed(['compression']);
  assert.equal(p.engine.reads, 1, 'no read while one is in flight');
  p.engine.pending.shift()();
  await tick();
  assert.equal(p.engine.reads, 2, 'one follow-up read for both');
  p.engine.pending.shift()();
  await Promise.all([first, second, third]);
  assert.equal(p.engine.reads, 2);
  assert.equal(p.menu().compression, 2);
});

test('a failed read keeps the counts and does not reject; the next change reads again', async () => {
  const p = page();
  p.sync.offer(infoOf({ query: 1 }));
  p.engine.catalog = { query: 2 };
  p.engine.failNext = true;
  await p.sync.changed(['query']);
  assert.equal(p.menu().queries, 1);
  await p.sync.changed(['query']);
  assert.equal(p.menu().queries, 2);
});

test('a change seen in the change feed (another client, MCP, AI Chat): the info and every loaded list reload', async () => {
  const p = page({ loaded: { query: true, compression: true, property_index: true, job: true } });
  p.sync.offer(infoOf({}));
  p.engine.catalog = { property_index: 2, job: 1 };
  await p.sync.changed(null);
  assert.equal(p.menu().indexes, 2);
  assert.deepEqual(p.state.lists, { query: 1, compression: 1, property_index: 1, job: 1 });
});

test('Load catalog and a graph load or store swap: the carried info goes in, the loaded lists reload', async () => {
  const p = page({ loaded: { query: true, compression: true, property_index: false, job: true } });
  p.sync.offer(infoOf({}));
  // Load catalog: the answer carries the info, any kind may have come with the file.
  const t = p.sync.ticket();
  p.sync.offer(infoOf({ query: 2, compression: 1 }), t);
  await p.sync.changed(null, { info: false });
  assert.equal(p.engine.reads, 0);
  assert.deepEqual({ q: p.menu().queries, c: p.menu().compression }, { q: 2, c: 1 });
  assert.deepEqual(p.state.lists, { query: 1, compression: 1, property_index: 0, job: 1 });
  // A rollback / view / attic restore / layer reset / another graph: the swap's info.
  p.sync.offer(infoOf({}));
  await p.sync.reloadLists(null);
  assert.deepEqual(p.menu(), { queries: 0, compression: 0, indexes: 0, jobs: 0 });
  assert.deepEqual(p.state.lists, { query: 2, compression: 2, property_index: 0, job: 2 });
});

test('a list reload that fails does not stop the others', async () => {
  const state = { graph: null, done: [] };
  const sync = createCatalogSync({
    fetchInfo: async () => infoOf({}),
    applyInfo: (info) => { state.graph = info; },
    reload: {
      query: async () => { throw new Error('boom'); },
      job: async () => { state.done.push('job'); },
    },
  });
  await sync.changed(null);
  assert.deepEqual(state.done, ['job']);
  assert.ok(state.graph);
});
