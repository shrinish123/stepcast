// The recorder against a fake chrome.debugger and a fake host: every start
// ends in one session-start or one error, and sessions never outlive the
// host connection they began on.

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';
import { Recorder } from '../src/recorder.js';

/** A promise to resolve by hand. */
function deferred() {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

let fake;

/** Just enough of chrome.debugger and chrome.scripting. */
function fakeChrome() {
  const state = {
    calls: [],
    events: [],
    detaches: [],
    /** Awaited by attach, when set. */
    attachGate: null,
    /** Returns the promise a screenshot waits for, when set. */
    shotGate: null,
    failCommand: null,
  };
  state.chrome = {
    debugger: {
      async attach(target) {
        state.calls.push(['attach', target.tabId]);
        if (state.attachGate) await state.attachGate.promise;
      },
      async detach(target) {
        state.calls.push(['detach', target.tabId]);
      },
      async sendCommand(target, method, params) {
        state.calls.push([method, params]);
        if (method === state.failCommand) throw new Error(`${method} failed`);
        if (method === 'Page.captureScreenshot') {
          if (state.shotGate) await state.shotGate();
          return { data: '/9j/AA==' };
        }
        return {};
      },
      getTargets: async () => [],
      onEvent: { addListener: (listener) => state.events.push(listener) },
      onDetach: { addListener: (listener) => state.detaches.push(listener) },
    },
    scripting: { executeScript: async () => [] },
  };
  return state;
}

/** The host connection, as NativeHost exposes it to the recorder. */
function fakeHost() {
  return {
    connected: true,
    generation: 1,
    sent: [],
    send(message) {
      if (!this.connected) return false;
      this.sent.push(message);
      return true;
    },
    types() {
      return this.sent.map((message) => message.type);
    },
  };
}

/** Waits until the fake debugger has been asked to `call`. */
async function called(call) {
  while (!fake.calls.some(([name]) => name === call)) await new Promise((resolve) => setImmediate(resolve));
}

const tab = (id = 7) => ({ id, url: 'https://app.test/', title: 'App' });

beforeEach(() => {
  fake = fakeChrome();
  globalThis.chrome = fake.chrome;
});

test('a start sends one session-start, and a second start for the tab is an error', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'shot']);
  await assert.rejects(recorder.start(tab()), /already recording this tab/);
  assert.deepEqual(host.types(), ['session-start', 'shot']);
});

test('a start while the tab is starting fails only after the first one began', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachGate = deferred();
  const first = recorder.start(tab());
  const second = recorder.start(tab()).then(
    () => 'resolved',
    (error) => (host.types().includes('session-start') ? error.message : 'rejected before the session-start'),
  );
  fake.attachGate.resolve();
  await first;
  assert.equal(await second, 'already recording this tab');
  assert.equal(fake.calls.filter(([call]) => call === 'attach').length, 1);
});

test('a host that went away while the tab was attaching gets nothing', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachGate = deferred();
  const started = recorder.start(tab());
  // The host exited and Chrome started a new one.
  await called('attach');
  host.generation += 1;
  fake.attachGate.resolve();
  await assert.rejects(started, /disconnected/);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  assert.deepEqual(fake.calls.at(-1), ['detach', 7]);
});

test('events of a session the new host does not know end that session', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  host.sent = [];
  host.generation += 1;
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.loadEventFired', {});
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  assert.match(recorder.notice, /disconnected/);
  assert.deepEqual(fake.calls.at(-1), ['detach', 7]);
});

test('abortAll drops every session without messages to the host, and says why', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab(1));
  await recorder.start(tab(2));
  host.sent = [];
  recorder.abortAll('the stepcast app disconnected (Native host has exited.)');
  assert.equal(recorder.recording, false);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.notice, 'The last recording ended because the stepcast app disconnected (Native host has exited.).');
  await recorder.start(tab(1));
  assert.equal(recorder.notice, null);
});

test('a tab whose domains cannot be enabled is one error and no session-start', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.failCommand = 'Log.enable';
  await assert.rejects(recorder.start(tab()), /Log.enable failed/);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  assert.deepEqual(fake.calls.at(-1), ['detach', 7]);
});

test('request bodies over 64 KiB are not sent with network events', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  assert.deepEqual(
    fake.calls.find(([call]) => call === 'Network.enable'),
    ['Network.enable', { maxPostDataSize: 65536 }],
  );
});

test('a stop that outlives its session leaves the next recording of the tab alone', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const endShot = deferred();
  fake.shotGate = () => endShot.promise;
  const stopping = recorder.stopAll();
  // The person closes the debugging banner during the last screenshot,
  // then records the tab again.
  for (const listener of fake.detaches) listener({ tabId: 7 }, 'canceled_by_user');
  fake.shotGate = null;
  await recorder.start(tab());
  endShot.resolve();
  await stopping;
  assert.equal(recorder.recording, true);
  assert.deepEqual(host.types(), ['session-start', 'shot', 'session-end', 'session-start', 'shot']);
  assert.equal(host.sent[2].reason, 'canceled_by_user');
  assert.notEqual(host.sent[0].session, host.sent[3].session);
  assert.equal(fake.calls.filter(([call]) => call === 'detach').length, 0);
});

test('a stop ends the session after its last screenshot', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  await recorder.stopAll();
  assert.deepEqual(host.types(), ['session-start', 'shot', 'shot', 'session-end']);
  assert.equal(host.sent[2].label, 'end');
  assert.equal(recorder.recording, false);
  assert.deepEqual(fake.calls.at(-1), ['detach', 7]);
});

test('steps are sent for recorded tabs only', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  host.sent = [];
  recorder.onStep(8, { kind: 'click', element: {}, url: 'https://other.test/' });
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/' });
  assert.deepEqual(host.types(), ['step']);
  await recorder.stopAll();
});
