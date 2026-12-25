// Console objects whose previews overflow get their properties from the
// debugger (Runtime.getProperties), shaped as the previews the report reads.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_PROPERTIES, expandable, fullerPreview, propertyPreview, withFullerPreviews } from '../src/console-objects.js';

const object = (objectId, overflow = true, extra = {}) => ({ type: 'object', className: 'Object', description: 'Object', objectId, preview: { type: 'object', description: 'Object', overflow, properties: [] }, ...extra });

test('only plain objects whose previews overflow are asked for, three of a call at most', () => {
  const params = {
    type: 'log',
    args: [
      { type: 'string', value: 'x' },
      object('1'),
      object('2', false),
      object('3', true, { subtype: 'array' }),
      object('4', true, { subtype: 'map' }),
      { ...object('5'), objectId: undefined },
      object('6'),
      object('7'),
      object('8'),
    ],
  };
  assert.deepEqual(expandable(params), [1, 6, 7]);
  assert.deepEqual(expandable({ type: 'log' }), []);
});

test('property descriptors become previews: enumerable own ones, accessors as (...), values as DevTools shows them', () => {
  assert.deepEqual(propertyPreview({ name: 'id', enumerable: true, isOwn: true, value: { type: 'number', value: 3, description: '3' } }), { name: 'id', type: 'number', value: '3' });
  assert.deepEqual(propertyPreview({ name: 's', enumerable: true, isOwn: true, value: { type: 'string', value: 'hi' } }), { name: 's', type: 'string', value: 'hi' });
  assert.deepEqual(propertyPreview({ name: 'n', enumerable: true, value: { type: 'object', subtype: 'null', value: null } }), { name: 'n', type: 'object', subtype: 'null', value: 'null' });
  assert.deepEqual(propertyPreview({ name: 'u', enumerable: true, value: { type: 'undefined' } }), { name: 'u', type: 'undefined', value: 'undefined' });
  assert.deepEqual(propertyPreview({ name: 'big', enumerable: true, value: { type: 'bigint', unserializableValue: '10n', description: '10n' } }).value, '10n');
  assert.deepEqual(propertyPreview({ name: 'g', enumerable: true, isOwn: true, get: { type: 'function' } }), { name: 'g', type: 'accessor', value: '(...)' });
  const nested = { type: 'object', overflow: false, properties: [{ name: 'a', type: 'number', value: '1' }] };
  assert.deepEqual(propertyPreview({ name: 'o', enumerable: true, value: { type: 'object', description: 'Object', preview: nested } }), {
    name: 'o',
    type: 'object',
    value: 'Object',
    valuePreview: nested,
  });
  assert.equal(propertyPreview({ name: 'length', enumerable: false, value: { type: 'number', value: 1 } }), null);
  assert.equal(propertyPreview({ name: 'x', enumerable: true, isOwn: false, value: { type: 'number', value: 1 } }), null);
  assert.equal(propertyPreview({ name: 'Symbol(k)', enumerable: true, symbol: { type: 'symbol' }, value: { type: 'number', value: 1 } }), null);
  assert.equal(propertyPreview({ name: 's', enumerable: true, value: { type: 'string', value: 'x'.repeat(5000) } }).value.length, 4000);
});

test('a fuller preview holds up to 100 properties, says whether there are more, and leaves Chrome’s object alone', () => {
  const descriptors = Array.from({ length: 130 }, (_, i) => ({ name: `k${i}`, enumerable: true, isOwn: true, value: { type: 'number', value: i, description: `${i}` } }));
  const preview = { type: 'object', description: 'Object', overflow: true, properties: [] };
  const fuller = fullerPreview(preview, { result: descriptors });
  assert.equal(fuller.properties.length, MAX_PROPERTIES);
  assert.equal(fuller.overflow, true);
  assert.equal(fuller.description, 'Object');
  assert.equal(fullerPreview(preview, { result: descriptors.slice(0, 7) }).overflow, false);
  assert.equal(fullerPreview(preview, { result: [] }), null);
  assert.equal(fullerPreview(preview, {}), null);
  const params = { type: 'log', args: [object('1'), object('2')] };
  const before = JSON.stringify(params);
  const out = withFullerPreviews(params, [0, 1], [{ result: descriptors.slice(0, 2) }, null]);
  assert.equal(JSON.stringify(params), before);
  assert.deepEqual(out.args[0].preview.properties.map((p) => p.name), ['k0', 'k1']);
  assert.deepEqual(out.args[1], params.args[1], 'a failed call leaves the preview as Chrome sent it');
});
