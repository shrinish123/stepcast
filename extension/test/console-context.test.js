// The console's mixed-in events (templates/panels.js): page changes, failed
// requests and the person's steps, in time order with the messages, behind
// chips the address keeps.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <console-context>'), source.indexOf('// </console-context>'));
const context = {};
vm.runInNewContext(`${part}; this.contextKinds = contextKinds; this.contextParam = contextParam; this.chipOf = chipOf; this.mergeByTime = mergeByTime;`, context);
const { contextKinds, contextParam, chipOf } = context;
// Arrays made in the test's own realm, for deepEqual.
const mergeByTime = (...args) => Array.from(context.mergeByTime(...args));

const keys = (set) => [...set].sort();

test('network errors are on until the address says otherwise', () => {
  assert.deepEqual(keys(contextKinds('')), ['failed']);
  assert.deepEqual(keys(contextKinds('none')), []);
  assert.deepEqual(keys(contextKinds('page,activity')), ['activity', 'page']);
  assert.deepEqual(keys(contextKinds('page,bogus')), ['page']);
});

test('the address keeps only what differs from the default', () => {
  assert.equal(contextParam(new Set(['failed'])), '');
  assert.equal(contextParam(new Set()), 'none');
  assert.equal(contextParam(new Set(['activity', 'page', 'failed'])), 'page,failed,activity');
  for (const value of ['', 'none', 'page', 'failed,activity', 'page,failed,activity']) {
    assert.equal(contextParam(contextKinds(value)), value);
  }
});

test('the video start goes with user activity', () => {
  assert.equal(chipOf({ kind: 'video' }), 'activity');
  assert.equal(chipOf({ kind: 'page' }), 'page');
  assert.equal(chipOf({ kind: 'failed' }), 'failed');
});

test('events go in time order among the messages, before a message of the same moment', () => {
  const messages = [{ at: 10, m: 'a' }, { at: 30, m: 'b' }, { at: 30, m: 'c' }, { at: 90, m: 'd' }];
  const events = [{ at: 0, e: 1 }, { at: 30, e: 2 }, { at: 50, e: 3 }, { at: 100, e: 4 }];
  const merged = mergeByTime(messages, events, (x) => x.at);
  assert.deepEqual(merged.map((x) => x.m ?? x.e), [1, 'a', 2, 'b', 'c', 3, 'd', 4]);
  assert.deepEqual(mergeByTime([], events, (x) => x.at).map((x) => x.e), [1, 2, 3, 4]);
  assert.deepEqual(mergeByTime(messages, [], (x) => x.at).map((x) => x.m), ['a', 'b', 'c', 'd']);
});

test('merging a big session is linear', () => {
  const n = 200_000;
  const a = Array.from({ length: n }, (_, i) => ({ at: i * 2 }));
  const b = Array.from({ length: n }, (_, i) => ({ at: i * 2 + 1 }));
  const started = performance.now();
  const merged = mergeByTime(a, b, (x) => x.at);
  assert.ok(performance.now() - started < 1000);
  assert.equal(merged.length, 2 * n);
  for (let i = 1; i < merged.length; i += 1) assert.ok(merged[i - 1].at <= merged[i].at);
});
