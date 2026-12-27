// The limits on what the frames on other sites and the workers of a tab send.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { FOLD_MS, TokenBucket, consoleSignature, isRepeat, takeFrom } from '../src/child-limits.js';

test('a bucket refills at its rate up to its burst, and tokens are taken from all buckets or none', () => {
  const child = new TokenBucket(10, 20, 0);
  const all = new TokenBucket(100, 5, 0);
  assert.equal(takeFrom([child, all], 6, 0), false, 'the smaller bucket has 5');
  assert.equal(child.tokens, 20, 'none taken from the other');
  assert.equal(takeFrom([child, all], 5, 0), true);
  assert.deepEqual([child.tokens, all.tokens], [15, 0]);
  assert.equal(all.level(1000), 5, 'refilled, but not past its burst');
  assert.equal(child.level(1000), 20);
});

test('console lines repeated within a second fold, whatever the values of their objects', () => {
  const line = (id, n = 3) => ({ type: 'log', args: [{ type: 'string', value: 'slot' }, { type: 'number', value: n }, { type: 'object', className: 'Object', objectId: id }] });
  const seen = new Map();
  const at = (params, t) => isRepeat(seen, consoleSignature('Runtime.consoleAPICalled', params), t);
  assert.equal(at(line('a'), 0), false);
  assert.equal(at(line('b'), 10), true, 'another object, the same line');
  assert.equal(at(line('c', 4), 20), false, 'another value is another line');
  assert.equal(at(line('d'), FOLD_MS + 1), false, 'once a second');
  assert.notEqual(
    consoleSignature('Log.entryAdded', { entry: { level: 'info', text: 'a' } }),
    consoleSignature('Log.entryAdded', { entry: { level: 'info', text: 'b' } }),
  );
});
