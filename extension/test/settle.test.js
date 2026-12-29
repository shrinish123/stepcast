// src/settle.js on a fake clock: when each step's screenshot is taken, and
// what its record says about the wait.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { BUSY_REASONS, WAIT_OUTCOMES } from '../src/messages.js';
import {
  DOM_QUIET_MS,
  IGNORED_REQUEST_TYPES,
  NAVIGATION_CAP_MS,
  NETWORK_QUIET_MS,
  NEXT_STEP,
  REQUEST_LOOKBACK_MS,
  SAME_ACTION_MS,
  SETTLED,
  SETTLE_CAP_MS,
  Settler,
  TIMED_OUT,
} from '../src/settle.js';
import { FakeClock } from './fake-clock.js';

/** A Settler on a fake clock, with what it asked of the recorder. */
function settler() {
  const clock = new FakeClock();
  const calls = { shots: [], watches: [], unwatches: 0, unwatched: [] };
  const s = new Settler(
    {
      shoot: (step, wait) => calls.shots.push({ kind: step.kind, at: clock.now(), ...wait }),
      watchPage: (watch, options) => calls.watches.push({ watch, ...options }),
      unwatchPage: (watch) => {
        calls.unwatches += 1;
        calls.unwatched.push(watch);
      },
    },
    { clock, watches: 0 },
  );
  const lastWatch = () => calls.watches.at(-1).watch;
  /** content/settle.js saying the page is quiet for the latest watch. */
  const quiet = () => s.pageState(lastWatch(), 'quiet');
  const step = (kind = 'click') => s.step({ t: clock.now() - 5, kind });
  return { s, clock, calls, quiet, step, lastWatch };
}

test('the outcomes and busy reasons are the ones the host knows', () => {
  for (const outcome of [SETTLED, TIMED_OUT, NEXT_STEP]) assert.ok(WAIT_OUTCOMES.includes(outcome), outcome);
  assert.deepEqual(BUSY_REASONS, ['navigation', 'network', 'dom', 'animation']);
});

test('a quiet page is taken once the network has been quiet long enough and the page said so', () => {
  const { s, clock, calls, quiet, step } = settler();
  const t0 = clock.now();
  step();
  assert.deepEqual(calls.watches, [{ watch: 1, quietMs: DOM_QUIET_MS, forMs: NAVIGATION_CAP_MS }]);
  clock.advance(DOM_QUIET_MS + 20);
  quiet();
  assert.deepEqual(calls.shots, [], 'the network has not been quiet long enough');
  clock.advance(NETWORK_QUIET_MS - DOM_QUIET_MS - 20);
  assert.deepEqual(calls.shots, [
    { kind: 'click', at: t0 + NETWORK_QUIET_MS, step: t0 - 5, ms: NETWORK_QUIET_MS, outcome: SETTLED, busy: [] },
  ]);
  assert.equal(calls.unwatches, 1);
  assert.deepEqual(calls.unwatched, [1], 'the watch that ended, by its number');
  assert.equal(s.waiting, false);
  assert.equal(clock.pending, 0, 'no timer left behind');
});

test('the page reporting quiet last takes the screenshot at that moment', () => {
  const { clock, calls, quiet, step } = settler();
  step();
  clock.advance(800);
  assert.deepEqual(calls.shots, []);
  quiet();
  assert.equal(calls.shots[0].ms, 800);
  assert.equal(calls.shots[0].outcome, SETTLED);
});

test('a request waits for its end, then for the network to stay quiet', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  clock.advance(50);
  s.requestStarted('r1', { type: 'Fetch' });
  quiet();
  clock.advance(1000);
  assert.deepEqual(calls.shots, []);
  s.requestEnded('r1');
  clock.advance(NETWORK_QUIET_MS - 1);
  assert.deepEqual(calls.shots, []);
  clock.advance(1);
  assert.equal(calls.shots[0].ms, 50 + 1000 + NETWORK_QUIET_MS);
  assert.equal(calls.shots[0].outcome, SETTLED);
});

test('a request that starts while the network is going quiet starts the quiet over', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  quiet();
  clock.advance(400);
  s.requestStarted('r1', { type: 'XHR' });
  clock.advance(100);
  s.requestEnded('r1');
  clock.advance(NETWORK_QUIET_MS - 1);
  assert.deepEqual(calls.shots, []);
  clock.advance(1);
  assert.equal(calls.shots[0].ms, 400 + 100 + NETWORK_QUIET_MS);
});

test('the page changing again after it said quiet is waited for', () => {
  const { s, clock, calls, quiet, step, lastWatch } = settler();
  step();
  quiet();
  s.pageState(lastWatch(), 'dom');
  clock.advance(NETWORK_QUIET_MS + 100);
  assert.deepEqual(calls.shots, []);
  s.pageState(lastWatch(), 'animation');
  clock.advance(100);
  quiet();
  assert.equal(calls.shots[0].ms, NETWORK_QUIET_MS + 200);
});

test('a page that never settles is taken at the cap, saying what kept it busy', () => {
  const { s, clock, calls, step, lastWatch } = settler();
  step();
  s.requestStarted('slow', { type: 'Fetch' });
  s.pageState(lastWatch(), 'animation');
  clock.advance(SETTLE_CAP_MS - 1);
  assert.deepEqual(calls.shots, []);
  clock.advance(1);
  assert.equal(calls.shots.length, 1);
  assert.equal(calls.shots[0].ms, SETTLE_CAP_MS);
  assert.equal(calls.shots[0].outcome, TIMED_OUT);
  assert.deepEqual(calls.shots[0].busy, ['network', 'animation']);
  assert.equal(clock.pending, 0);
  // Its end later changes nothing.
  s.requestEnded('slow');
  clock.advance(SETTLE_CAP_MS);
  assert.equal(calls.shots.length, 1);
});

test('a page whose DOM keeps changing is taken at the cap as busy with the DOM', () => {
  const { clock, calls, step } = settler();
  step();
  clock.advance(SETTLE_CAP_MS);
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.busy]), [[TIMED_OUT, ['dom']]]);
});

test('a step before the last one settled takes the last one at once, then waits for its own', () => {
  const { s, clock, calls, quiet, step } = settler();
  const t0 = clock.now();
  step('click');
  s.requestStarted('r1', { type: 'Fetch' });
  clock.advance(200);
  step('input');
  assert.deepEqual(calls.shots, [
    { kind: 'click', at: t0 + 200, step: t0 - 5, ms: 200, outcome: NEXT_STEP, busy: ['network', 'dom'] },
  ]);
  // The page is watched again for the new step, without an unwatch between.
  assert.deepEqual(calls.watches.map((w) => w.watch), [1, 2]);
  assert.equal(calls.unwatches, 0);
  // A report for the first step's watch is not about the second.
  s.pageState(1, 'quiet');
  s.requestEnded('r1');
  clock.advance(NETWORK_QUIET_MS);
  assert.equal(calls.shots.length, 1);
  quiet();
  assert.deepEqual(
    calls.shots.map((shot) => [shot.kind, shot.outcome]),
    [
      ['click', NEXT_STEP],
      ['input', SETTLED],
    ],
  );
  assert.equal(calls.shots[1].step, t0 + 200 - 5);
});

test('steps the page reported in the same millisecond share the later one\'s screenshot', () => {
  const { s, clock, calls, quiet } = settler();
  // A click on a submit button, and the submit it causes, in one task.
  s.step({ t: 500, kind: 'click' });
  clock.advance(2);
  s.step({ t: 500, kind: 'submit' });
  assert.deepEqual(calls.shots, [], 'no screenshot for the click on its own');
  assert.equal(calls.watches.length, 1, 'the same wait goes on');
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(calls.shots.map((shot) => [shot.kind, shot.step, shot.ms, shot.outcome]), [['submit', 500, NETWORK_QUIET_MS, SETTLED]]);
});

test('an input step timed at its first keystroke and the submit its Enter makes are one action', () => {
  const { s, clock, calls, quiet } = settler();
  // Typed from t = 500 on; the change and the submit come together at 9000.
  s.step({ t: 500, kind: 'input', at: 9000 });
  s.step({ t: 9000, kind: 'submit', at: 9001 });
  assert.deepEqual(calls.shots, [], 'no screenshot of the input alone');
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(calls.shots.map((shot) => [shot.kind, shot.step, shot.outcome]), [['submit', 9000, SETTLED]]);
});

test('a submit soon after a click is the same action; a later one, or another click, is not', () => {
  const { s, clock, calls, quiet } = settler();
  s.step({ t: 500, kind: 'click' });
  s.step({ t: 500 + SAME_ACTION_MS, kind: 'submit' });
  assert.deepEqual(calls.shots, []);
  s.step({ t: 500 + 2 * SAME_ACTION_MS + 1, kind: 'submit' });
  s.step({ t: 500 + 2 * SAME_ACTION_MS + 2, kind: 'click' });
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(
    calls.shots.map((shot) => `${shot.kind} ${shot.outcome}`),
    ['submit next-step', 'submit next-step', 'click settled'],
  );
});

test('quick steps each get one screenshot, in order', () => {
  const { clock, calls, quiet, step } = settler();
  for (const kind of ['click', 'input', 'click', 'submit']) {
    step(kind);
    // Quicker than the page settles, slower than one action.
    clock.advance(SAME_ACTION_MS + 20);
  }
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(
    calls.shots.map((shot) => `${shot.kind} ${shot.outcome}`),
    ['click next-step', 'input next-step', 'click next-step', 'submit settled'],
  );
});

test('requests in flight at the step count if they started just before it; older ones never do', () => {
  const { s, clock, calls, quiet, step } = settler();
  s.requestStarted('long-poll', { type: 'XHR' });
  clock.advance(REQUEST_LOOKBACK_MS + 1);
  // The click's own request reached the recorder before the click did.
  s.requestStarted('own', { type: 'Fetch' });
  clock.advance(5);
  step();
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(calls.shots, [], 'waits for its own request');
  s.requestEnded('own');
  clock.advance(NETWORK_QUIET_MS);
  assert.equal(calls.shots[0].outcome, SETTLED, 'the long poll still in flight is not waited for');
});

test('connections that stay open and requests the page does not wait for are ignored', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  for (const type of IGNORED_REQUEST_TYPES) s.requestStarted(`r-${type}`, { type });
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.equal(calls.shots[0].outcome, SETTLED);
  assert.deepEqual([...IGNORED_REQUEST_TYPES].sort(), ['CSPViolationReport', 'EventSource', 'Media', 'Ping', 'Prefetch', 'WebSocket']);
});

test("requests of a frame from another origin are ignored, the page's own frames' are not", () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  s.requestStarted('ad', { type: 'Script', foreign: true });
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.equal(calls.shots[0].outcome, SETTLED);
  step();
  s.requestStarted('panel', { type: 'XHR', foreign: false });
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.equal(calls.shots.length, 1);
});

test('a redirect is one request, and an end of a request never seen changes nothing', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  s.requestStarted('r1', { type: 'Document' });
  clock.advance(100);
  s.requestStarted('r1', { type: 'Document' });
  s.requestEnded('unknown');
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(calls.shots, []);
  s.requestEnded('r1');
  clock.advance(NETWORK_QUIET_MS);
  assert.equal(calls.shots[0].outcome, SETTLED);
});

test('a navigation during the wait is followed to the new document, which is watched once ready', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  quiet();
  clock.advance(100);
  s.requestStarted('doc', { type: 'Document', document: true });
  clock.advance(300);
  // A report the old document sent before it went is not about the new one.
  const oldWatch = calls.watches.at(-1).watch;
  s.documentChanged();
  s.pageState(oldWatch, 'quiet');
  s.requestEnded('doc');
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(calls.shots, [], 'the new document has not been watched yet');
  s.documentReady();
  assert.equal(calls.watches.length, 2);
  s.pageState(oldWatch, 'quiet');
  assert.deepEqual(calls.shots, []);
  quiet();
  assert.equal(calls.shots[0].outcome, SETTLED);
  assert.equal(calls.shots[0].ms, 100 + 300 + NETWORK_QUIET_MS);
});

test('the old page is not taken at the cap while a new document is on its way', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  s.requestStarted('doc', { type: 'Document', document: true });
  quiet();
  clock.advance(SETTLE_CAP_MS + 2000);
  assert.deepEqual(calls.shots, [], 'held past the cap');
  s.documentChanged();
  clock.advance(500);
  s.documentReady();
  s.requestEnded('doc');
  // The new page gets a cap of its own, and settles within it.
  clock.advance(1000);
  assert.deepEqual(calls.shots, []);
  quiet();
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms]), [[SETTLED, SETTLE_CAP_MS + 3500]]);
});

test('a new page that does not settle is taken at its own cap', () => {
  const { s, clock, calls, step } = settler();
  step();
  s.requestStarted('doc', { type: 'Document', document: true });
  clock.advance(1000);
  s.documentChanged();
  s.documentReady();
  clock.advance(SETTLE_CAP_MS - 1);
  assert.deepEqual(calls.shots, [], 'the step began more than SETTLE_CAP_MS ago, the new page did not');
  clock.advance(1);
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms, shot.busy]), [
    [TIMED_OUT, 1000 + SETTLE_CAP_MS, ['network', 'dom']],
  ]);
});

test('pages that keep replacing each other are taken at the navigation cap', () => {
  const { s, clock, calls, step } = settler();
  step();
  for (let i = 0; i < 10; i += 1) {
    clock.advance(SETTLE_CAP_MS - 500);
    s.documentChanged();
    s.documentReady();
  }
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms]), [[TIMED_OUT, NAVIGATION_CAP_MS]]);
  assert.equal(clock.pending, 0);
});

test('a navigation that never commits is taken at the navigation cap', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  s.requestStarted('doc', { type: 'Document', document: true });
  quiet();
  clock.advance(NAVIGATION_CAP_MS - 1);
  assert.deepEqual(calls.shots, []);
  clock.advance(1);
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms, shot.busy]), [
    [TIMED_OUT, NAVIGATION_CAP_MS, ['navigation', 'network']],
  ]);
  assert.equal(clock.pending, 0);
});

test('a document request that ends without replacing the page (a download) lets the cap take it', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  s.requestStarted('download', { type: 'Document', document: true });
  quiet();
  clock.advance(SETTLE_CAP_MS + 100);
  assert.deepEqual(calls.shots, []);
  s.requestEnded('download');
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms]), [[TIMED_OUT, SETTLE_CAP_MS + 100]]);
});

test('a step while a slow new page is on its way waits for that page too', () => {
  const { s, clock, calls, quiet, step } = settler();
  step('click');
  s.requestStarted('doc', { type: 'Document', document: true });
  clock.advance(REQUEST_LOOKBACK_MS + 500);
  // Another click on the old page, long after the link was clicked.
  step('click');
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.busy]), [[NEXT_STEP, ['navigation', 'network', 'dom']]]);
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.equal(calls.shots.length, 1, 'the old page is not taken as the second step\'s');
  s.documentChanged();
  s.documentReady();
  s.requestEnded('doc');
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(calls.shots.map((shot) => shot.outcome), [NEXT_STEP, SETTLED]);
  // Once the page replaced the old one, its request is forgotten like any other.
  clock.advance(REQUEST_LOOKBACK_MS + 1);
  s.requestStarted('later', { type: 'Fetch' });
  assert.deepEqual([...s.requests.keys()], ['later']);
});

test('a new page asked for longer ago than the navigation cap no longer holds a step', () => {
  const { s, clock, calls, quiet, step } = settler();
  s.requestStarted('hung', { type: 'Document', document: true });
  clock.advance(NAVIGATION_CAP_MS + 1);
  step();
  quiet();
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(calls.shots.map((shot) => shot.outcome), [SETTLED]);
  assert.equal(s.requests.size, 0, 'and it is forgotten');
});

test('a step just before a page load reaches the navigation cap stops waiting for it there', () => {
  const { s, clock, calls, quiet, step } = settler();
  step('click');
  s.requestStarted('hung', { type: 'Document', document: true });
  clock.advance(NAVIGATION_CAP_MS - 100);
  step('click');
  quiet();
  clock.advance(100);
  assert.equal(calls.shots.length, 1, 'only the first one: the network has not been quiet long enough');
  clock.advance(NETWORK_QUIET_MS - 100);
  assert.deepEqual(calls.shots.slice(1).map((shot) => [shot.outcome, shot.ms]), [[SETTLED, NETWORK_QUIET_MS]]);
  assert.equal(clock.pending, 0);
});

test('a page load from before the lookback is dropped at the cap while the step still waits', () => {
  const { s, clock, calls, quiet, step } = settler();
  s.requestStarted('hung', { type: 'Document', document: true });
  clock.advance(NAVIGATION_CAP_MS / 2);
  assert.ok(NAVIGATION_CAP_MS / 2 > REQUEST_LOOKBACK_MS);
  step('click');
  quiet();
  clock.advance(NAVIGATION_CAP_MS / 2 - 1);
  assert.deepEqual(calls.shots, [], 'held past the settle cap by the page on its way');
  clock.advance(1);
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms, shot.busy]), [[SETTLED, NAVIGATION_CAP_MS / 2, []]]);
  assert.equal(clock.pending, 0);
});

test('a slow page whose request came just before its click times out; it is not dropped as overdue', () => {
  const { s, clock, calls, quiet, step } = settler();
  // The step's own request reaches the recorder before the step does.
  s.requestStarted('doc', { type: 'Document', document: true });
  clock.advance(50);
  step('click');
  quiet();
  clock.advance(NAVIGATION_CAP_MS);
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms, shot.busy]), [[TIMED_OUT, NAVIGATION_CAP_MS, ['navigation', 'network']]]);
  assert.equal(clock.pending, 0);
});

test('a page load dropped at the cap leaves what else keeps the page busy', () => {
  const { s, clock, calls, step } = settler();
  s.requestStarted('hung', { type: 'Document', document: true });
  clock.advance(NAVIGATION_CAP_MS / 2);
  step('click');
  clock.advance(NAVIGATION_CAP_MS / 2);
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms, shot.busy]), [[TIMED_OUT, NAVIGATION_CAP_MS / 2, ['dom']]]);
});

test('the network is quiet from the last request that ended, not from a page load dropped later', () => {
  const { s, clock, calls, quiet, step } = settler();
  s.requestStarted('hung', { type: 'Document', document: true });
  clock.advance(NAVIGATION_CAP_MS - 1000);
  step('click');
  quiet();
  s.requestStarted('data', { type: 'Fetch' });
  clock.advance(900);
  s.requestEnded('data');
  clock.advance(100);
  assert.deepEqual(calls.shots, [], 'dropped, but the request ended 100 ms ago');
  clock.advance(NETWORK_QUIET_MS - 100);
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.ms]), [[SETTLED, 900 + NETWORK_QUIET_MS]]);
});

test('each recording counts its watches from a random number of its own', (t) => {
  const numbers = [0.25, 0.5];
  t.mock.method(Math, 'random', () => numbers.shift());
  const watched = () => {
    const watches = [];
    const s = new Settler({ shoot() {}, watchPage: (watch) => watches.push(watch), unwatchPage() {} }, { clock: new FakeClock() });
    s.step({ t: 1, kind: 'click' });
    return watches;
  };
  assert.deepEqual([watched(), watched()], [[2 ** 30 + 1], [2 ** 31 + 1]]);
});

test('a document already shown before the step is not a navigation on its way', () => {
  const { s, clock, calls, quiet, step } = settler();
  s.requestStarted('doc', { type: 'Document', document: true });
  s.documentChanged();
  clock.advance(10);
  step();
  quiet();
  clock.advance(SETTLE_CAP_MS);
  // Its body was still loading: busy with the network, not held past the cap.
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.busy]), [[TIMED_OUT, ['network']]]);
});

test('a frame inside the page navigating is a request like any other', () => {
  const { s, clock, calls, quiet, step } = settler();
  step();
  s.requestStarted('frame-doc', { type: 'Document', document: false });
  quiet();
  clock.advance(SETTLE_CAP_MS);
  assert.deepEqual(calls.shots.map((shot) => [shot.outcome, shot.busy]), [[TIMED_OUT, ['network']]]);
});

test('a cancel during the wait takes no screenshot and leaves no timer', () => {
  const { s, clock, calls, step } = settler();
  step();
  s.requestStarted('r1', { type: 'Fetch' });
  s.cancel();
  assert.equal(s.waiting, false);
  assert.equal(clock.pending, 0);
  s.requestEnded('r1');
  clock.advance(NAVIGATION_CAP_MS);
  assert.deepEqual(calls.shots, []);
  assert.equal(calls.unwatches, 0, 'the recorder disarms the page itself');
});

test('a page that cannot be watched is waited for by its network only', () => {
  const { s, clock, calls, step, lastWatch } = settler();
  step();
  s.pageUnwatchable(lastWatch());
  clock.advance(NETWORK_QUIET_MS);
  assert.equal(calls.shots[0].outcome, SETTLED);
});

test('unknown page states and reports with no step waiting are ignored', () => {
  const { s, clock, calls, step, lastWatch } = settler();
  s.pageState(1, 'quiet');
  s.documentReady();
  step();
  s.pageState(lastWatch(), 'sleepy');
  clock.advance(NETWORK_QUIET_MS);
  assert.deepEqual(calls.shots, []);
});

test('old requests are forgotten, so a long session keeps few', () => {
  const { s, clock } = settler();
  for (let i = 0; i < 1000; i += 1) {
    s.requestStarted(`hanging-${i}`, { type: 'Fetch' });
    clock.advance(10);
  }
  assert.ok(s.requests.size <= REQUEST_LOOKBACK_MS / 10 + 1, String(s.requests.size));
});

test('the same events at the same times give the screenshot at the same point', () => {
  const run = () => {
    const { s, clock, calls, quiet, step, lastWatch } = settler();
    step();
    clock.advance(30);
    s.requestStarted('a', { type: 'Fetch' });
    clock.advance(70);
    s.pageState(lastWatch(), 'animation');
    clock.advance(250);
    s.requestEnded('a');
    clock.advance(120);
    quiet();
    clock.advance(1000);
    return calls.shots;
  };
  const first = run();
  assert.equal(first.length, 1);
  assert.deepEqual(run(), first);
  assert.equal(first[0].ms, 30 + 70 + 250 + NETWORK_QUIET_MS);
});

test('a screenshot is overtaken only by a step of another action, more than SAME_ACTION_MS after it was asked for', () => {
  const { s, clock } = settler();
  // Typing, then a click on the submit button, and the submit it makes.
  const marks = [];
  s.hooks.shoot = () => marks.push(s.overtaken());
  s.step({ t: clock.now(), kind: 'input' });
  clock.advance(200);
  s.step({ t: clock.now(), kind: 'click' });
  // The click took the input's screenshot; the submit is the click's own action.
  assert.equal(marks.length, 1);
  clock.advance(10);
  s.step({ t: clock.now(), kind: 'submit' });
  assert.equal(marks[0](), false, 'the submit is part of the click: the input\'s screenshot is not overtaken');
  // Tab, then Enter: Enter's click comes within SAME_ACTION_MS of the typing it took the screenshot of.
  clock.advance(SAME_ACTION_MS);
  s.step({ t: clock.now(), kind: 'input' });
  const tabEnter = marks.at(-1);
  clock.advance(5);
  s.step({ t: clock.now(), kind: 'click' });
  assert.equal(tabEnter(), false, 'a click right after is the same moment');
  // A later step of its own, while the screenshot is still to be taken, overtakes it.
  clock.advance(SAME_ACTION_MS + 1);
  s.step({ t: clock.now(), kind: 'click' });
  assert.equal(tabEnter(), true);
});
