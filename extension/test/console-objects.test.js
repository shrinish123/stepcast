// Console objects whose previews overflow get their properties from the
// debugger (Runtime.getProperties), shaped as the previews the report reads.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_CALLS, MAX_DEPTH, MAX_PROPERTIES, deepPreview, expandable, fullerPreview, propertyPreview, withFullerPreviews } from '../src/console-objects.js';

const object = (objectId, overflow = true, extra = {}) => ({ type: 'object', className: 'Object', description: 'Object', objectId, preview: { type: 'object', description: 'Object', overflow, properties: [] }, ...extra });

test('only objects and arrays whose previews leave something out are asked for, three of a call at most', () => {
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
  assert.deepEqual(expandable(params), [1, 3, 6]);
  // A preview that names a nested object without showing it is short too.
  const named = object('9', false);
  named.preview.properties = [{ name: 'nested', type: 'object', value: 'Object' }];
  assert.deepEqual(expandable({ type: 'log', args: [named] }), [0]);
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

test('objects inside a logged object are read down to MAX_DEPTH levels, within the calls budget', async () => {
  // {password, nested: {a: [1, 2, {b: 3}]}}, as Runtime.getProperties answers it.
  const objects = {
    root: [
      { name: 'password', enumerable: true, isOwn: true, value: { type: 'string', value: 'x' } },
      { name: 'nested', enumerable: true, isOwn: true, value: { type: 'object', description: 'Object', objectId: 'nested' } },
    ],
    nested: [{ name: 'a', enumerable: true, isOwn: true, value: { type: 'object', subtype: 'array', description: 'Array(3)', objectId: 'a' } }],
    a: [
      { name: '0', enumerable: true, isOwn: true, value: { type: 'number', value: 1, description: '1' } },
      { name: '1', enumerable: true, isOwn: true, value: { type: 'number', value: 2, description: '2' } },
      { name: '2', enumerable: true, isOwn: true, value: { type: 'object', description: 'Object', objectId: 'b' } },
      { name: 'length', enumerable: false, isOwn: true, value: { type: 'number', value: 3 } },
    ],
    b: [{ name: 'b', enumerable: true, isOwn: true, value: { type: 'number', value: 3, description: '3' } }],
  };
  const asked = [];
  const ask = async (id) => {
    asked.push(id);
    return { result: objects[id] };
  };
  const preview = await deepPreview(ask, 'root', { type: 'object', description: 'Object', overflow: false, properties: [] }, { calls: MAX_CALLS });
  const b = preview.properties[1].valuePreview.properties[0].valuePreview.properties[2].valuePreview.properties[0];
  assert.deepEqual(b, { name: 'b', type: 'number', value: '3' });
  assert.equal(MAX_DEPTH, 4);
  assert.deepEqual(asked, ['root', 'nested', 'a', 'b']);
  // No calls left: nothing is read, and a failed read gives nothing.
  assert.equal(await deepPreview(ask, 'root', {}, { calls: 0 }), null);
  assert.equal(await deepPreview(async () => null, 'root', {}, { calls: 3 }), null);
  // The budget is shared: one call reads only the top level.
  const shallow = await deepPreview(ask, 'root', {}, { calls: 1 });
  assert.equal(shallow.properties[1].valuePreview, undefined);
});
