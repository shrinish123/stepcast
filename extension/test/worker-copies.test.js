// Matching a worker's console lines with Chrome's copies of them (#110).

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { COPY_WAIT_MS, CopyLedger, MAX_WAITING, copyKey, copyText } from '../src/worker-copies.js';

const text = (...args) => copyText({ args });

test('copyText writes each argument as JavaScript String() does, as Chrome does in its copy', () => {
  assert.equal(text({ type: 'string', value: 'a' }, { type: 'number', value: 1.5 }, { type: 'boolean', value: false }), 'a 1.5 false');
  assert.equal(text({ type: 'undefined' }, { type: 'object', subtype: 'null', value: null }), 'undefined null');
  assert.equal(text({ type: 'number', unserializableValue: 'NaN' }, { type: 'number', unserializableValue: '-0' }), 'NaN 0');
  assert.equal(text({ type: 'bigint', unserializableValue: '12n' }), '12n');
  assert.equal(text({ type: 'symbol', description: 'Symbol(k)' }), 'Symbol(k)');
  assert.equal(text({ type: 'object', className: 'Object', description: 'Object' }), '[object Object]');
  assert.equal(text({ type: 'object', className: 'Foo', description: 'Foo' }), '[object Object]');
  assert.equal(text({ type: 'object', subtype: 'map', className: 'Map', description: 'Map(1)' }), '[object Map]');
  assert.equal(text({ type: 'object', subtype: 'proxy', className: 'Object', description: 'Proxy(Object)' }), '[object Proxy]');
  assert.equal(text({ type: 'object', subtype: 'error', className: 'Error', description: 'Error: no\n    at f (w.js:1:1)' }), 'Error: no');
  assert.equal(text({ type: 'object', subtype: 'regexp', className: 'RegExp', description: '/a+/g' }), '/a+/g');
});

test('copyText joins an array with commas from its preview, null and undefined as nothing', () => {
  const array = (properties, length = properties.length, overflow = false) => ({
    type: 'object',
    subtype: 'array',
    className: 'Array',
    description: `Array(${length})`,
    preview: { overflow, properties },
  });
  const items = [
    { name: '0', type: 'number', value: '1' },
    { name: '1', type: 'object', subtype: 'null', value: 'null' },
    { name: '2', type: 'string', value: 'x' },
    { name: '3', type: 'undefined', value: 'undefined' },
  ];
  assert.equal(text(array(items)), '1,,x,');
  // A hole at the end: the length says it.
  assert.equal(text(array(items.slice(0, 1), 3)), '1,,');
  // What the preview cannot tell reads as its description, and matches no copy.
  assert.equal(text(array(items, 200, true)), 'Array(200)');
  assert.equal(text(array([{ name: '0', type: 'object', value: 'Object' }])), 'Array(1)');
});

test('copyKey takes every "[object …]" as one: a class instance reads as its own tag in a copy', () => {
  assert.equal(copyKey('a [object Foo] b'), copyKey('a [object Object] b'));
  assert.notEqual(copyKey('a [object Foo] b'), copyKey('a b'));
});

test('a ledger matches lines and copies of one text in order, and gives each up after COPY_WAIT_MS', () => {
  const ledger = new CopyLedger();
  ledger.line('x', 100, true, 0);
  ledger.line('x', 200, false, 0);
  assert.equal(ledger.copy('x', 101, 1), 'refused');
  assert.equal(ledger.copy('x', 201, 1), 'recorded');
  assert.equal(ledger.copy('x', 301, 1), null);
  // Waited too long: forgotten.
  ledger.line('y', undefined, true, 0);
  assert.equal(ledger.copy('y', undefined, COPY_WAIT_MS + 1), null);
  ledger.hold('z', 10, 'held', 0);
  assert.equal(ledger.line('z', 5, true, COPY_WAIT_MS + 1), undefined);
});

test('a ledger keeps MAX_WAITING lines and copies at most', () => {
  const ledger = new CopyLedger();
  for (let n = 0; n < MAX_WAITING + 10; n += 1) {
    ledger.line(`l${n}`, n, false, 0);
    ledger.hold(`c${n}`, n, n, 0);
  }
  assert.equal(ledger.lines.length, MAX_WAITING);
  assert.equal(ledger.flush().length, MAX_WAITING);
  assert.deepEqual(ledger.flush(), []);
});
