// Node tests of js/typed-values.js: the typed value encoding of the public query endpoints
// (graphersal `script::ValueEncoding::Typed`) turned back into the plain value JSON the profile
// API has always given its modules.
// Run: node --test playground/tests/*.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { untypedValue } from '../js/typed-values.js';

test('JSON-native values pass unchanged', () => {
  for (const v of [null, true, 0, -7, 2.5, 'text', [], {}, [1, 'a', [null]], { a: { b: [1] } }]) {
    assert.deepEqual(untypedValue(v), v);
  }
});

test('elements become untyped GraphSON, paths their objects', () => {
  const vertex = { '@type': 'g:Vertex', '@value': { id: '1', label: 'person', labels: ['person'], properties: { name: 'marko', age: 29 } } };
  assert.deepEqual(untypedValue(vertex), { id: '1', label: 'person', properties: { name: 'marko', age: 29 } });
  const multi = { '@type': 'g:Vertex', '@value': { id: '9', label: 'a', labels: ['a', 'b'], properties: {} } };
  assert.deepEqual(untypedValue(multi), { id: '9', label: 'a', labels: ['a', 'b'], properties: {} });
  const edge = { '@type': 'g:Edge', '@value': { id: '0', label: 'knows', out_v: '1', out_v_label: 'person', in_v: '2', in_v_label: 'person', properties: { weight: 0.5 } } };
  assert.deepEqual(untypedValue(edge), { id: '0', label: 'knows', inVLabel: 'person', outVLabel: 'person', inV: '2', outV: '1', properties: { weight: 0.5 } });
  const path = { '@type': 'g:Path', '@value': { labels: [['a'], []], objects: [vertex, edge] } };
  assert.deepEqual(untypedValue(path), [untypedValue(vertex), untypedValue(edge)]);
  const graph = { '@type': 'graphersal:Graph', '@value': { vertices: [vertex], edges: [edge] } };
  assert.deepEqual(untypedValue(graph), { vertices: [untypedValue(vertex)], edges: [untypedValue(edge)] });
});

test('scalars with tags become their plain forms', () => {
  assert.equal(untypedValue({ '@type': 'g:UUID', '@value': '4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e' }), '4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e');
  assert.equal(untypedValue({ '@type': 'gx:LocalDate', '@value': '2024-03-02' }), '2024-03-02');
  assert.equal(untypedValue({ '@type': 'g:Int64', '@value': '9007199254740993' }), 9007199254740992);
  const nan = { '@type': 'g:Double', '@value': 'NaN' };
  assert.deepEqual(untypedValue(nan), nan);
  assert.deepEqual(untypedValue({ '@type': 'graphersal:Object', '@value': { '@type': 'mine', n: { '@type': 'g:UUID', '@value': 'x' } } }), { '@type': 'mine', n: 'x' });
  assert.deepEqual(untypedValue({ '@type': 'g:Map', '@value': [1, { '@type': 'g:UUID', '@value': 'u' }] }), { '@type': 'g:Map', '@value': [1, 'u'] });
});

test('vectors become their dequantized values', () => {
  assert.deepEqual(untypedValue({ '@type': 'graphersal:Vector', '@value': { element: 'f32', data: [0.1, -2.5] } }), [0.1, -2.5]);
  assert.deepEqual(untypedValue({ '@type': 'graphersal:Vector', '@value': { element: 'i8', scale: 0.5, codes: [2, -1] } }), [1, -0.5]);
  assert.deepEqual(untypedValue({ '@type': 'graphersal:Vector', '@value': { element: 'bit', dimension: 3, bits: 'a0' } }), [1, -1, 1]);
});
