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
    /** Error attach rejects with, when set. */
    attachError: null,
    /** Promises a command waits for, by method. */
    commandGates: {},
    targets: [],
    scripts: [],
  };
  state.chrome = {
    debugger: {
      async attach(target) {
        state.calls.push(['attach', target.tabId]);
        if (state.attachGate) await state.attachGate.promise;
        if (state.attachError) throw state.attachError;
      },
      async detach(target) {
        state.calls.push(['detach', target.tabId]);
      },
      async sendCommand(target, method, params) {
        state.calls.push([method, params]);
        if (state.commandGates[method]) await state.commandGates[method].promise;
        if (method === state.failCommand) throw new Error(`${method} failed`);
        if (method === 'Page.captureScreenshot') {
          if (state.shotGate) await state.shotGate();
          return { data: '/9j/AA==' };
        }
        return {};
      },
      getTargets: async () => state.targets,
      onEvent: { addListener: (listener) => state.events.push(listener) },
      onDetach: { addListener: (listener) => state.detaches.push(listener) },
    },
    scripting: {
      async executeScript(injection) {
        state.scripts.push(injection);
        return [];
      },
    },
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
  while (!fake.calls.some(([name]) => name === call)) await tick();
}

const tick = () => new Promise((resolve) => setImmediate(resolve));

/** The scripts run in the tab: 'inject' for the step listener, 'disarm' for its stop. */
const scriptKinds = () => fake.scripts.map((script) => (script.files ? 'inject' : 'disarm'));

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

test('a tab that cannot be attached to is one error, and the tab can be tried again', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachError = new Error('Cannot access a chrome:// URL');
  await assert.rejects(recorder.start(tab()), /Cannot access a chrome:\/\/ URL/);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  fake.attachError = null;
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'shot']);
});

test('a tab that closes while its domains are enabled is one error and no session-start', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.commandGates['Runtime.enable'] = deferred();
  const started = recorder.start(tab());
  await called('Runtime.enable');
  for (const listener of fake.detaches) listener({ tabId: 7 }, 'target_closed');
  fake.commandGates['Runtime.enable'].resolve();
  await assert.rejects(started, /ended before it began/);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  // Enabling stopped at the closed tab.
  assert.equal(fake.calls.some(([call]) => call === 'Log.enable'), false);
});

test('a page that never answers fails the start in time, and the tab can be started again', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { startTimeoutMs: 20 });
  fake.commandGates['Runtime.enable'] = deferred();
  await assert.rejects(recorder.start(tab()), /did not answer/);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  assert.deepEqual(fake.calls.at(-1), ['detach', 7]);
  // Not stuck in `starting`: the next start goes ahead.
  delete fake.commandGates['Runtime.enable'];
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'shot']);
});

test('an attach that never answers fails the start, and holds the tab until it settles', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { startTimeoutMs: 20 });
  fake.attachGate = deferred();
  await assert.rejects(recorder.start(tab()), /did not answer/);
  // The late attach would detach a new recording of the tab, so there is none yet.
  await assert.rejects(recorder.start(tab()), /has not answered the last start yet/);
  assert.equal(fake.calls.filter(([call]) => call === 'attach').length, 1);
  fake.attachGate.resolve();
  await called('detach');
  await tick();
  fake.attachGate = null;
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'shot']);
});

test('a stop while a tab is attaching cancels that start', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachGate = deferred();
  const started = recorder.start(tab());
  await called('attach');
  const stopping = recorder.stopAll();
  fake.attachGate.resolve();
  await assert.rejects(started, /ended before it began/);
  await stopping;
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  assert.deepEqual(fake.calls.at(-1), ['detach', 7]);
});

test('a stop while the domains are enabled cancels that start', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.commandGates['Page.enable'] = deferred();
  const started = recorder.start(tab());
  await called('Page.enable');
  const stopping = recorder.stopAll();
  fake.commandGates['Page.enable'].resolve();
  await assert.rejects(started, /ended before it began/);
  await stopping;
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
});

test('a screenshot that never comes does not hold up the start', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { shotTimeoutMs: 20 });
  fake.shotGate = () => new Promise(() => {});
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start']);
  await recorder.stopAll();
  assert.deepEqual(host.types(), ['session-start', 'session-end']);
});

test('the start screenshot is not sent once the stop began', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  const startShot = deferred();
  fake.shotGate = () => {
    fake.shotGate = null;
    return startShot.promise;
  };
  const started = recorder.start(tab());
  await called('Page.captureScreenshot');
  await recorder.stopAll();
  startShot.resolve();
  await started;
  assert.deepEqual(host.types(), ['session-start', 'shot', 'session-end']);
  assert.equal(host.sent[1].label, 'end');
});

test('the step listener is armed when recording begins and disarmed in every frame when it ends', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  assert.deepEqual(scriptKinds(), ['inject']);
  assert.deepEqual(fake.scripts[0].target, { tabId: 7, allFrames: true });
  await recorder.stopAll();
  assert.deepEqual(scriptKinds(), ['inject', 'disarm']);
  assert.deepEqual(fake.scripts[1].target, { tabId: 7, allFrames: true });
  // The function runs in the page, so it must stand alone.
  assert.match(String(fake.scripts[1].func), /__stepcastDisarm/);
});

test('typing the listener reports as it is disarmed still reaches the host', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  fake.chrome.scripting.executeScript = async (injection) => {
    fake.scripts.push(injection);
    if (injection.func) recorder.onStep(7, { kind: 'input', element: { tag: 'div' }, url: 'https://app.test/', value: 'draft' });
    return [];
  };
  await recorder.stopAll();
  assert.deepEqual(host.types(), ['session-start', 'shot', 'step', 'shot', 'session-end']);
  assert.equal(host.sent[3].label, 'end');
});

test('a closed tab or a gone host disarms the step listener too', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab(1));
  await recorder.start(tab(2));
  for (const listener of fake.detaches) listener({ tabId: 1 }, 'target_closed');
  recorder.abortAll('the stepcast app disconnected');
  const disarmed = fake.scripts.filter((script) => script.func).map((script) => script.target.tabId);
  assert.deepEqual(disarmed, [1, 2]);
});

test('the step listener is injected again for a new top document, and once for a burst of frames', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const send = (method, params) => {
    for (const listener of fake.events) listener({ tabId: 7 }, method, params);
  };
  fake.scripts = [];
  send('Page.frameNavigated', { frame: { id: 'main' } });
  send('Page.loadEventFired', {});
  assert.deepEqual(scriptKinds(), ['inject', 'inject']);
  fake.scripts = [];
  for (const id of ['ad1', 'ad2', 'ad3']) send('Page.frameNavigated', { frame: { id, parentId: 'main' } });
  assert.deepEqual(scriptKinds(), []);
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.deepEqual(scriptKinds(), ['inject']);
  await recorder.stopAll();
});

test('a stop drops a pending subframe injection', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  fake.scripts = [];
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.frameNavigated', { frame: { id: 'ad', parentId: 'main' } });
  await recorder.stopAll();
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.deepEqual(scriptKinds(), ['disarm']);
});

test('tabs left attached by a restarted worker are detached and disarmed', async () => {
  fake.targets = [
    { attached: true, tabId: 3, type: 'page' },
    { attached: false, tabId: 4, type: 'page' },
    { attached: true, type: 'worker' },
  ];
  const recorder = new Recorder(fakeHost());
  await recorder.ready;
  assert.deepEqual(fake.calls, [['detach', 3]]);
  assert.deepEqual(fake.scripts.map((script) => [script.target.tabId, Boolean(script.func)]), [[3, true]]);
});

test('the tabs being recorded are the ones the host was told of', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab(1));
  fake.commandGates['Runtime.enable'] = deferred();
  const started = recorder.start(tab(2));
  while (fake.calls.filter(([call]) => call === 'Runtime.enable').length < 2) await tick();
  // Tab 2 is attached, but its start has not answered yet.
  assert.deepEqual(recorder.recordedTabIds, [1]);
  fake.commandGates['Runtime.enable'].resolve();
  await started;
  assert.deepEqual(recorder.recordedTabIds, [1, 2]);
});
