// A followed tab's two records of its requests made into one: each request
// once, never one lost (src/request-pairs.js).

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { DEBUGGER, EARLY, HOLD_MS, RequestPairs, TWIN_MS } from '../src/request-pairs.js';
import { FakeClock } from './fake-clock.js';

/** A record's events of one request: its start (a hop of it with `redirect`), and its end. */
const start = (id, url, { method = 'GET', redirect = false, time = 0 } = {}) => ({
  type: 'cdp',
  method: 'Network.requestWillBeSent',
  // Each record's own clock, which pairing never reads: skewed on purpose.
  params: { requestId: id, request: { url, method }, wallTime: time, timestamp: time, ...(redirect ? { redirectResponse: { status: 302 } } : {}) },
});
const end = (id) => ({ type: 'cdp', method: 'Network.loadingFinished', params: { requestId: id } });

function setup() {
  const clock = new FakeClock();
  const sent = [];
  const pairs = new RequestPairs((message) => sent.push(message), clock);
  const starts = () => sent.filter((m) => m.method === 'Network.requestWillBeSent').map((m) => `${m.params.requestId} ${m.params.request.url}`);
  return { clock, sent, pairs, starts };
}

test('twins are one request, kept as the debugger saw it; their later events go with the one kept', () => {
  const { clock, pairs, sent, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/x', { time: 9e12 }));
  clock.advance(30);
  pairs.add(DEBUGGER, start('d1', 'https://a.test/x', { time: 1 }));
  pairs.add(EARLY, end('w1'));
  pairs.add(DEBUGGER, end('d1'));
  clock.advance(HOLD_MS * 2);
  assert.deepEqual(starts(), ['d1 https://a.test/x']);
  assert.deepEqual(sent.filter((m) => m.method === 'Network.loadingFinished').map((m) => m.params.requestId), ['d1']);
});

test('a request only one record saw is kept, after the wait, with what came after its start', () => {
  const { clock, pairs, sent, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/before'));
  pairs.add(EARLY, end('w1'));
  pairs.add(DEBUGGER, start('d9', 'https://a.test/after'));
  assert.deepEqual(sent, [], 'held for a twin');
  clock.advance(HOLD_MS);
  assert.deepEqual(starts(), ['w1 https://a.test/before', 'd9 https://a.test/after']);
  assert.deepEqual(sent.map((m) => m.method), ['Network.requestWillBeSent', 'Network.loadingFinished', 'Network.requestWillBeSent']);
});

test('pairs are one to one, the oldest first: the same address asked for twice is two requests', () => {
  const { clock, pairs, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/poll'));
  clock.advance(10);
  pairs.add(EARLY, start('w2', 'https://a.test/poll'));
  clock.advance(10);
  pairs.add(DEBUGGER, start('d1', 'https://a.test/poll'));
  clock.advance(10);
  pairs.add(DEBUGGER, start('d2', 'https://a.test/poll'));
  clock.advance(HOLD_MS * 2);
  assert.deepEqual(starts().sort(), ['d1 https://a.test/poll', 'd2 https://a.test/poll']);
  // A third the early log alone saw is kept too.
  pairs.add(EARLY, start('w3', 'https://a.test/poll'));
  clock.advance(HOLD_MS);
  assert.equal(starts().length, 3);
});

test('a redirect whose first hop only the early log saw stays the early log\'s; the debugger\'s copy of its later hops goes', () => {
  const { clock, pairs, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/chain?hop=0'));
  clock.advance(HOLD_MS);
  // Then the tab joined: both see the next hops.
  pairs.add(EARLY, start('w1', 'https://a.test/chain?hop=1', { redirect: true }));
  pairs.add(DEBUGGER, start('d1', 'https://a.test/chain?hop=1', { redirect: true }));
  pairs.add(DEBUGGER, start('d1', 'https://a.test/chain?hop=2', { redirect: true }));
  pairs.add(EARLY, start('w1', 'https://a.test/chain?hop=2', { redirect: true }));
  pairs.add(DEBUGGER, end('d1'));
  pairs.add(EARLY, end('w1'));
  clock.advance(HOLD_MS * 2);
  assert.deepEqual(starts(), ['w1 https://a.test/chain?hop=0', 'w1 https://a.test/chain?hop=1', 'w1 https://a.test/chain?hop=2']);
});

test('a redirect well after the tab joined is followed through every hop, by the debugger alone once the early log stopped', () => {
  const { clock, pairs, starts } = setup();
  pairs.earlyStopped();
  clock.advance(4000);
  for (const [n, redirect] of [[0, false], [1, true], [2, true]]) {
    pairs.add(DEBUGGER, start('d5', `https://a.test/late?hop=${n}`, { redirect }));
    clock.advance(400);
  }
  pairs.add(DEBUGGER, end('d5'));
  clock.advance(HOLD_MS);
  assert.deepEqual(starts(), ['d5 https://a.test/late?hop=0', 'd5 https://a.test/late?hop=1', 'd5 https://a.test/late?hop=2']);
});

test('a twin that comes after its other half was sent, within the twin window, is the one dropped; one later is another request', () => {
  const { clock, pairs, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/slow'));
  clock.advance(HOLD_MS + 100);
  assert.equal(starts().length, 1);
  pairs.add(DEBUGGER, start('d1', 'https://a.test/slow'));
  pairs.add(DEBUGGER, end('d1'));
  clock.advance(HOLD_MS);
  assert.deepEqual(starts(), ['w1 https://a.test/slow']);
  // Long after: a request of its own.
  clock.advance(TWIN_MS * 3);
  pairs.add(DEBUGGER, start('d2', 'https://a.test/slow'));
  clock.advance(HOLD_MS);
  assert.deepEqual(starts(), ['w1 https://a.test/slow', 'd2 https://a.test/slow']);
});

test('finished, it holds nothing: what waited goes on, and a twin dropped stays dropped', () => {
  const { clock, pairs, sent, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/x'));
  pairs.add(DEBUGGER, start('d1', 'https://a.test/x'));
  pairs.add(DEBUGGER, start('d2', 'https://a.test/y'));
  pairs.finish();
  assert.deepEqual(starts(), ['d1 https://a.test/x', 'd2 https://a.test/y']);
  pairs.add(EARLY, end('w1'));
  pairs.add(DEBUGGER, end('d1'));
  assert.deepEqual(sent.filter((m) => m.method === 'Network.loadingFinished').map((m) => m.params.requestId), ['d1']);
  pairs.add(DEBUGGER, start('d3', 'https://a.test/z'));
  assert.equal(starts().length, 3, 'passed at once');
  assert.equal(clock.pending, 0);
});

test('a message of no request goes on at once', () => {
  const { pairs, sent } = setup();
  pairs.add(DEBUGGER, { type: 'cdp', method: 'Network.webSocketCreated', params: {} });
  assert.equal(sent.length, 1);
});

test('a wall clock stepped back loses nothing: no request is judged by its time against a cutoff', () => {
  const { clock, pairs, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/a'));
  clock.time -= 10_000;
  pairs.add(DEBUGGER, start('d2', 'https://a.test/b'));
  pairs.add(EARLY, start('w3', 'https://a.test/c'));
  clock.advance(HOLD_MS * 2);
  clock.time += 20_000;
  clock.advance(HOLD_MS * 2);
  assert.deepEqual(starts().sort(), ['d2 https://a.test/b', 'w1 https://a.test/a', 'w3 https://a.test/c']);
});

test("a hop only the early log saw, still waiting when its next hop pairs with the debugger's, is sent, never dropped with it", () => {
  const { clock, pairs, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/c?hop=0'));
  pairs.add(DEBUGGER, start('d1', 'https://a.test/c?hop=1', { redirect: true }));
  pairs.add(EARLY, start('w1', 'https://a.test/c?hop=1', { redirect: true }));
  pairs.add(DEBUGGER, start('d1', 'https://a.test/c?hop=2', { redirect: true }));
  pairs.add(EARLY, start('w1', 'https://a.test/c?hop=2', { redirect: true }));
  clock.advance(HOLD_MS * 2);
  assert.deepEqual(starts(), ['w1 https://a.test/c?hop=0', 'w1 https://a.test/c?hop=1', 'w1 https://a.test/c?hop=2']);
});
