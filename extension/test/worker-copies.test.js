// Matching a worker's console lines with Chrome's copies of them (#110).

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';
import { COPY_WAIT_MS, CopyLedger, KEY_CHARS, MAX_HELD_CHARS, MAX_WAITING, copyKey, copyText, lineText } from '../src/worker-copies.js';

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
  // A recorded line that waited too long: forgotten.
  ledger.line('y', undefined, false, 0);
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
  assert.equal(ledger.flush(0).length, MAX_WAITING);
  assert.deepEqual(ledger.flush(0), []);
  assert.ok(ledger.lines.every((line) => line.key.length <= KEY_CHARS + 8));
});

test("an exception reads as Chrome's copy of it does: \"Uncaught\" and its message, without the stack", () => {
  const thrown = (exception, text = 'Uncaught') => ({ exceptionDetails: { text, exception } });
  const error = { type: 'object', subtype: 'error', className: 'TypeError', description: 'TypeError: x is null\n    at f (w.js:2:3)' };
  assert.equal(lineText('Runtime.exceptionThrown', thrown(error)), 'Uncaught TypeError: x is null');
  assert.equal(copyKey(lineText('Runtime.exceptionThrown', thrown(error))), copyKey('Uncaught TypeError: x is null'));
  assert.equal(copyKey('Uncaught Uncaught TypeError: x is null'), copyKey('TypeError: x is null'));
  assert.equal(lineText('Runtime.exceptionThrown', thrown({ type: 'string', value: 'plain' })), 'Uncaught plain');
  assert.equal(lineText('Runtime.exceptionThrown', { exceptionDetails: { text: 'Uncaught Error: late' } }), 'Uncaught Error: late');
  assert.equal(lineText('Log.entryAdded', { entry: { text: 'x' } }), null);
});

test('a long line is matched by its start and its length, so an entry stays small', () => {
  const long = 'x'.repeat(100_000);
  assert.ok(copyKey(long).length <= KEY_CHARS + 8);
  assert.equal(copyKey(long), copyKey(`${long}\nsecond line`));
  assert.notEqual(copyKey(long), copyKey(`${long}y`));
});

test('flush gives up nothing that waited past COPY_WAIT_MS', () => {
  const ledger = new CopyLedger();
  ledger.hold('old', 1, 'old', 0);
  ledger.hold('new', 1, 'new', COPY_WAIT_MS);
  assert.deepEqual(ledger.flush(COPY_WAIT_MS + 1), ['new']);
  assert.equal(ledger.settled(), true);
});

for (const lag of [COPY_WAIT_MS + 100, 30_000]) {
  test(`a left-out line keeps waiting for a copy ${lag} ms late, as main keeps that copy`, () => {
    const ledger = new CopyLedger();
    ledger.line('late', 1_000, true, 0);
    ledger.line('recorded', 1_000, false, 0);
    ledger.forgetOld(lag);
    assert.equal(ledger.settled(), true, 'nothing for the sweep to forget');
    assert.equal(ledger.lines.length, 1);
    // It comes late, stamped as Chrome stamps a copy: when the line was logged.
    assert.equal(ledger.copy('late', 1_001, lag), 'refused');
    assert.equal(ledger.copy('recorded', 1_001, lag), null);
  });
}

test('a fresh line of its text takes the copy before an older left-out one', () => {
  const ledger = new CopyLedger();
  ledger.line('x', 0, true, 0);
  ledger.line('x', 20_000, false, 20_000);
  // The left-out line's copy never came: the recorded line takes this one, and the old line goes.
  assert.equal(ledger.copy('x', 20_001, 20_001), 'recorded');
  assert.equal(ledger.lines.length, 0);
  // With no fresh line, an old left-out one still takes its copy, stamped near it.
  ledger.line('y', 0, true, 0);
  assert.equal(ledger.copy('y', 2, 25_000), 'refused');
});

test("a stale left-out line does not take the copy of a later line of its text that comes before that line", () => {
  const ledger = new CopyLedger();
  // Left out; its copy never comes.
  ledger.line('x', 0, true, 0);
  // A minute later the same text again: its copy comes first, stamped when it was logged.
  assert.equal(ledger.copy('x', 60_000, 60_001), null);
  ledger.hold('x', 60_000, 'the copy', 60_001);
  assert.equal(ledger.line('x', 60_000, false, 60_002), 'the copy', 'its own line takes it: dropped, not recorded twice');
});

test('recorded and left-out lines are capped apart: 500 left-out lines waiting never evict a new recorded one', () => {
  const ledger = new CopyLedger();
  for (let n = 0; n < MAX_WAITING; n += 1) ledger.line(`left ${n}`, n, true, 0);
  ledger.line('recorded', 1_000, false, 0);
  assert.equal(ledger.copy('recorded', 1_001, 1), 'recorded', 'its copy is still told apart');
  for (let n = 0; n < MAX_WAITING + 5; n += 1) ledger.line(`r${n}`, n, false, 0);
  assert.equal(ledger.lines.filter((line) => !line.refused).length, MAX_WAITING);
  assert.equal(ledger.lines.filter((line) => line.refused).length, MAX_WAITING);
  assert.equal(ledger.lines.find((line) => !line.refused).key, 'r5', 'the oldest recorded go');
  ledger.line('one more left out', 0, true, 0);
  assert.equal(ledger.lines.find((line) => line.refused).key, 'left 1', 'the oldest left-out goes');
  assert.equal(ledger.lines.filter((line) => line.refused).length, MAX_WAITING);
});

test('copies held are capped by their size too', () => {
  const ledger = new CopyLedger();
  const big = 'b'.repeat(MAX_HELD_CHARS / 4 + 1);
  for (let n = 0; n < 8; n += 1) ledger.hold(`${n}${big}`, n, n, 0);
  assert.ok(ledger.heldChars <= MAX_HELD_CHARS, String(ledger.heldChars));
  assert.deepEqual(ledger.copies.map((copy) => copy.held), [5, 6, 7]);
  assert.equal(ledger.dropCopy(0).held, 5);
  assert.equal(ledger.heldChars, 2 * (big.length + 1));
  ledger.flush(0);
  assert.equal(ledger.heldChars, 0);
});

test('a waiting line keeps only its key, not the whole of a long line', () => {
  setFlagsFromString('--expose-gc');
  const gc = runInNewContext('gc');
  for (const make of [(i) => `${'a'.repeat(300_000)}${i}`, (i) => `a heading of line ${i}\n${'b'.repeat(300_000)}`]) {
    gc();
    const base = process.memoryUsage().heapUsed;
    const ledger = new CopyLedger();
    // Flat strings, as they come out of a debugger event.
    for (let i = 0; i < MAX_WAITING; i += 1) ledger.line(JSON.parse(JSON.stringify(make(i))), i, true, i);
    gc();
    gc();
    const held = (process.memoryUsage().heapUsed - base) / 1e6;
    // 500 lines of 300 KB would be 150 MB.
    assert.ok(held < 10, `${held.toFixed(1)} MB retained`);
    assert.equal(ledger.lines.length, MAX_WAITING);
  }
});
