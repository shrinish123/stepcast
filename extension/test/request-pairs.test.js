// A followed tab's two records of its requests made into one: each request
// once, never one lost (src/request-pairs.js).

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { DEBUGGER, EARLY, HOLD_MS, RequestPairs, TWIN_MS, VERDICT_MS } from '../src/request-pairs.js';
import { FakeClock } from './fake-clock.js';

/** A record's events of one request: its start (a hop of it with `redirect`), and its end. */
const start = (id, url, { method = 'GET', redirect = false, wall = null, t = undefined } = {}) => ({
  type: 'cdp',
  method: 'Network.requestWillBeSent',
  ...(t === undefined ? {} : { t }),
  // The record's own time of the request, in seconds, when it says one.
  params: { requestId: id, request: { url, method }, ...(wall === null ? {} : { wallTime: wall / 1000 }), ...(redirect ? { redirectResponse: { status: 302 } } : {}) },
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
  pairs.add(EARLY, start('w1', 'https://a.test/x', { wall: 5000 }));
  clock.advance(30);
  pairs.add(DEBUGGER, start('d1', 'https://a.test/x', { wall: 5020 }));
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

test('an early-only request and a debugger-only one to the same URL, 300 ms or 1200 ms apart, are two requests', () => {
  for (const gap of [300, 1200]) {
    const { clock, pairs, starts } = setup();
    // Each says when it began: far enough apart to be two.
    pairs.add(EARLY, start('w1', 'https://a.test/x', { wall: clock.time }));
    clock.advance(gap);
    pairs.add(DEBUGGER, start('d1', 'https://a.test/x', { wall: clock.time }));
    clock.advance(HOLD_MS * 2);
    assert.equal(starts().length, 2, `${gap} ms`);
  }
});

test("a request the early log saw before the tab joined is no twin of a debugger's start that came later", () => {
  const { clock, pairs, starts } = setup();
  // Held until the tab joined, sent as it did: when it came was before.
  pairs.add(EARLY, start('w1', 'https://a.test/x', { t: clock.time - 200 }), true);
  clock.advance(300);
  // No time of its own: a memory-cache hit or a service worker's answer, which webRequest never sees.
  pairs.add(DEBUGGER, start('d1', 'https://a.test/x'));
  clock.advance(HOLD_MS * 2);
  assert.equal(starts().length, 2);
});

test('a copy set aside is sent after all when the debugger says a service worker or its memory cache answered', () => {
  for (const verdict of [
    { type: 'cdp', method: 'Network.responseReceived', params: { requestId: 'd1', response: { status: 200, fromServiceWorker: true } } },
    { type: 'cdp', method: 'Network.requestServedFromCache', params: { requestId: 'd1' } },
  ]) {
    const { clock, pairs, starts } = setup();
    pairs.add(EARLY, start('w1', 'https://a.test/x'));
    pairs.add(DEBUGGER, start('d1', 'https://a.test/x'));
    assert.deepEqual(starts(), ['d1 https://a.test/x']);
    pairs.add(EARLY, end('w1'));
    pairs.add(DEBUGGER, verdict);
    assert.deepEqual(starts(), ['d1 https://a.test/x', 'w1 https://a.test/x'], verdict.method);
    clock.advance(VERDICT_MS);
  }
});

test('a copy set aside is dropped at its twin\'s ordinary answer, its later events too, and its tombstone outlives the map', () => {
  const { clock, pairs, sent, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/x'));
  pairs.add(DEBUGGER, start('d1', 'https://a.test/x'));
  pairs.add(DEBUGGER, { type: 'cdp', method: 'Network.responseReceived', params: { requestId: 'd1', response: { status: 200 } } });
  pairs.add(DEBUGGER, end('d1'));
  pairs.add(EARLY, end('w1'));
  clock.advance(VERDICT_MS);
  assert.deepEqual(starts(), ['d1 https://a.test/x']);
  assert.equal(sent.filter((m) => m.params.requestId === 'w1').length, 0);
  assert.equal(pairs.requests.size, 0, 'both forgotten once done');
  pairs.finish();
  pairs.add(EARLY, { type: 'cdp', method: 'Network.dataReceived', params: { requestId: 'w1' } });
  assert.equal(sent.filter((m) => m.params.requestId === 'w1').length, 0);
});

test('a copy that sent part of its request already is never dropped: two such copies are both kept', () => {
  const { clock, pairs, starts } = setup();
  pairs.add(EARLY, start('w1', 'https://a.test/c?hop=0'));
  pairs.add(DEBUGGER, start('d1', 'https://a.test/z'));
  clock.advance(HOLD_MS);
  // Each sent a hop of its own; their next hops look alike.
  pairs.add(EARLY, start('w1', 'https://a.test/c?hop=1', { redirect: true }));
  pairs.add(DEBUGGER, start('d1', 'https://a.test/c?hop=1', { redirect: true }));
  clock.advance(HOLD_MS);
  assert.equal(starts().filter((s) => s.endsWith('hop=1')).length, 2);
});

test('a record lagging 1.6 s behind the other still pairs its copies: their own times agree', () => {
  for (const [first, second] of [
    [EARLY, DEBUGGER],
    [DEBUGGER, EARLY],
  ]) {
    const { clock, pairs, starts } = setup();
    const began = clock.time;
    pairs.add(first, start(`${first[0]}1`, 'https://a.test/x', { wall: began }));
    clock.advance(1600);
    pairs.add(second, start(`${second[0]}1`, 'https://a.test/x', { wall: began + 5 }));
    pairs.add(DEBUGGER, end('d1'));
    clock.advance(VERDICT_MS);
    assert.equal(starts().length, 1, `${first} first`);
  }
});

test('polling one URL with one record far behind keeps each poll once', () => {
  const { clock, pairs, starts } = setup();
  const began = clock.time;
  const events = [];
  for (let i = 0; i < 20; i += 1) {
    events.push([i * 300 + 1100, EARLY, start(`w${i}`, 'https://a.test/p', { wall: began + i * 300 })]);
    events.push([i * 300, DEBUGGER, start(`d${i}`, 'https://a.test/p', { wall: began + i * 300 + 3 })]);
  }
  events.sort((a, b) => a[0] - b[0]);
  for (const [at, record, message] of events) {
    clock.advance(began + at - clock.time);
    pairs.add(record, message);
  }
  clock.advance(VERDICT_MS);
  assert.equal(starts().length, 20);
});

test("a WebSocket's opening the early log sees once both record is left to the debugger, which reports the socket; one from before the joining is kept", () => {
  const { pairs, sent } = setup();
  const socket = (id) => ({ ...start(id, 'wss://a.test/live'), params: { ...start(id, 'wss://a.test/live').params, type: 'WebSocket' } });
  pairs.add(EARLY, socket('w1'));
  pairs.add(EARLY, { type: 'cdp', method: 'Network.responseReceived', params: { requestId: 'w1', response: { status: 101 } } });
  pairs.add(DEBUGGER, { type: 'cdp', method: 'Network.webSocketCreated', params: { requestId: 'd1', url: 'wss://a.test/live' } });
  assert.deepEqual(
    sent.map((m) => `${m.params.requestId} ${m.method}`),
    ['d1 Network.webSocketCreated'],
  );
  pairs.add(EARLY, socket('w0'), true);
  assert.equal(sent.filter((m) => m.params.requestId === 'w0').length, 0, 'held as any start');
});

test("extra info the debugger sends before a start it never sent (its first hop came before the tab joined) does not keep its later hops from pairing", () => {
  const { clock, pairs, starts } = setup();
  const began = clock.time;
  // The first hop only the early log sent: the debugger's came before the joining.
  pairs.add(EARLY, start('w1', 'https://a.test/self', { wall: began - 1, t: began - 1 }), true);
  pairs.add(DEBUGGER, { type: 'cdp', method: 'Network.responseReceivedExtraInfo', params: { requestId: 'd1', headers: { a: 'b' } } });
  clock.advance(HOLD_MS);
  for (let hop = 1; hop <= 4; hop += 1) {
    clock.advance(2);
    pairs.add(DEBUGGER, start('d1', 'https://a.test/self', { redirect: true, wall: clock.time }));
    pairs.add(EARLY, start('w1', 'https://a.test/self', { redirect: true, wall: clock.time }));
  }
  pairs.add(DEBUGGER, end('d1'));
  pairs.add(EARLY, end('w1'));
  clock.advance(VERDICT_MS);
  assert.equal(starts().length, 5);
});
