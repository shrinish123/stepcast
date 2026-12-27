// The budgets of the frames on other sites and the workers of a tab.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  ALL_CONSOLE,
  CHILD_CONSOLE,
  CHILD_CONSOLE_BYTES,
  CHILD_REQUESTS,
  ChildLimits,
  FOLD_MS,
  HOT_SECONDS,
  TokenBucket,
  consoleBytes,
  consoleSignature,
} from '../src/child-limits.js';

/** How many of `stream` a child is let in at once, from full budgets, with `children` followed. */
function burst(limits, stream, children, bytes = 100) {
  let n = 0;
  while (n < 1000 && limits.admit(stream, bytes, children, 0)) n += 1;
  return n;
}

test('a bucket refills at its rate up to its burst', () => {
  const bucket = new TokenBucket(10, 20, 0);
  assert.equal(bucket.take(21, 0), false);
  assert.equal(bucket.take(15, 0), true);
  assert.equal(bucket.level(1000), 15);
  assert.equal(bucket.level(5000), 20);
});

test("a child's console and requests have budgets of their own, its fair share of all children's", () => {
  const alone = new ChildLimits(0);
  assert.equal(burst(alone, 'console', 1), CHILD_CONSOLE * 3, 'its own cap, alone');
  assert.equal(burst(alone, 'request', 1), CHILD_REQUESTS * 3, 'a chatty console takes none of its requests');
  const crowded = new ChildLimits(0);
  assert.equal(burst(crowded, 'console', 30), Math.floor((ALL_CONSOLE / 30) * 3), 'a thirtieth of all, with 30 followed');
});

test('console messages are limited by their size too', () => {
  const limits = new ChildLimits(0);
  assert.equal(limits.admit('console', CHILD_CONSOLE_BYTES * 3 + 1, 1, 0), false, 'larger than a whole burst');
  assert.equal(limits.admit('console', 1000, 1, 0), true);
  const big = consoleBytes('Runtime.consoleAPICalled', { args: [{ type: 'string', value: 'x'.repeat(512 * 1024) }] });
  assert.ok(big > 512 * 1024);
});

test('a child refused enough, HOT_SECONDS seconds running, is hot; a quiet second ends the streak', () => {
  const limits = new ChildLimits(0);
  let t = 0;
  const second = (sent) => {
    for (let i = 0; i < sent; i += 1) limits.admit('console', 100, 1, t + (i * 900) / sent);
    t += 1000;
  };
  for (let s = 0; s < HOT_SECONDS; s += 1) second(200);
  assert.equal(limits.isHot('console'), false, 'the last second is counted once the next begins');
  second(200);
  assert.equal(limits.isHot('console'), true);
  assert.equal(limits.isHot('request'), false);
  t += 3000;
  second(1);
  assert.equal(limits.isHot('console'), false);
});

test('console lines repeated within a second fold, whatever the values of their objects', () => {
  const line = (id, n = 3) => ({ type: 'log', args: [{ type: 'string', value: 'slot' }, { type: 'number', value: n }, { type: 'object', className: 'Object', objectId: id }] });
  const limits = new ChildLimits(0);
  const at = (params, t) => limits.isRepeat(consoleSignature('Runtime.consoleAPICalled', params), t);
  assert.equal(at(line('a'), 0), false);
  assert.equal(at(line('b'), 10), true, 'another object, the same line');
  assert.equal(at(line('c', 4), 20), false, 'another value is another line');
  assert.equal(at(line('d'), FOLD_MS + 1), false, 'once a second');
});
