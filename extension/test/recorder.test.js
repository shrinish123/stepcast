// The recorder against a fake chrome.debugger and a fake host: every start
// ends in one session-start or one error, and sessions never outlive the
// host connection they began on.

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';
import {
  ASSET_BUDGET_UNITS,
  CHILD_CAPS,
  FOLDED,
  NETWORK_BODY_BYTES,
  REPLAY_BUDGET_UNITS,
  REPLAY_RECORDER,
  Recorder,
  SHOW_SECRETS,
  LET_GO_HOT,
  LOG_OFF,
  NOT_STARTED,
  QUIETED,
  QUIETED_NO_COPIES,
  SHARED_NOT_RECORDED,
  THROTTLED,
  chromeMajor,
  copiesOffReason,
} from '../src/recorder.js';
import { NAVIGATION_CAP_MS, NETWORK_QUIET_MS, SETTLE_CAP_MS } from '../src/settle.js';
import { MAX_FRAMES } from '../src/websocket-frames.js';
import { capture, installFakeCanvas } from './fake-canvas.js';
import { FakeClock } from './fake-clock.js';

/** A promise to resolve by hand. */
function deferred() {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

let fake;

/** Just enough of chrome.debugger, chrome.scripting and chrome.storage.session. */
function fakeChrome() {
  const state = {
    calls: [],
    events: [],
    detaches: [],
    /** Awaited by attach, when set. */
    attachGate: null,
    /** Returns the promise a screenshot waits for, when set. */
    shotGate: null,
    /** What the next screenshots capture, base64. */
    shotData: '/9j/AA==',
    failCommand: null,
    /** Error attach rejects with, when set. */
    attachError: null,
    /** Promises a command waits for, by method. */
    commandGates: {},
    /** What a command returns, by method, when not {}. */
    commandResults: {},
    /** Returns what an executeScript call resolves to, when set; [] otherwise. */
    scriptResult: null,
    /** chrome.storage.session. */
    stored: {},
    /** Awaited by chrome.storage.session.get, when set. */
    storageGate: null,
    scripts: [],
    /**
     * Runs before an executeScript call returns, when set: it can wait (a
     * busy page) or throw (a frame that cannot be scripted).
     */
    scriptGate: null,
    /** Tabs that closed: chrome.tabs.get and executeScript fail for them. */
    closed: new Set(),
    /** Tabs that are not the one their window shows. */
    hidden: new Set(),
    /** chrome.tabs.get calls, and what each waits for, by its number, when set. */
    tabGets: 0,
    tabsGetGate: null,
    /** chrome.tabs.onRemoved and onUpdated listeners. */
    removed: [],
    updated: [],
    activated: [],
    /** chrome.webNavigation.onCommitted listeners. */
    committed: [],
    /** Stylesheets in each tab, from insertCSS, and every insert and removal. */
    css: new Map(),
    cssCalls: [],
    /** Whether the fields were covered at each capture, by captureVisibleTab and through the debugger. */
    visibleCaptures: [],
    debuggerCaptures: [],
    /** chrome.webRequest listeners, by event. */
    webRequest: {},
    /** Each debugger command, `[method, sessionId or null for the tab's, params]`. */
    targets: [],
    /** A command that fails in child sessions only, when set. */
    failChildCommand: null,
  };
  const event = (list) => ({ addListener: (listener) => list.push(listener) });
  const webRequestEvent = (name) => ({
    addListener: (listener, filter, extra) => {
      (state.webRequest[name] ??= []).push({ listener, filter, extra });
    },
    removeListener: (listener) => {
      state.webRequest[name] = (state.webRequest[name] ?? []).filter((entry) => entry.listener !== listener);
    },
  });
  state.chrome = {
    runtime: { getURL: (path) => `chrome-extension://stepcast/${path}` },
    tabs: {
      async get(id) {
        state.tabGets += 1;
        if (state.tabsGetGate) await state.tabsGetGate(state.tabGets);
        if (state.closed.has(id)) throw new Error(`No tab with id: ${id}.`);
        return { id, windowId: 1, active: !state.hidden.has(id), url: state.tabUrl ?? 'https://app.test/' };
      },
      async captureVisibleTab(windowId, options) {
        state.calls.push(['captureVisibleTab', windowId, options]);
        state.visibleCaptures.push({ masked: [...state.css.values()].some((sheets) => sheets > 0) });
        return `data:image/jpeg;base64,${state.shotData}`;
      },
      onRemoved: event(state.removed),
      onUpdated: event(state.updated),
      onActivated: event(state.activated),
    },
    webNavigation: { onCommitted: event(state.committed) },
    webRequest: Object.fromEntries(
      ['onBeforeRequest', 'onSendHeaders', 'onBeforeRedirect', 'onResponseStarted', 'onCompleted', 'onErrorOccurred'].map(
        (name) => [name, webRequestEvent(name)],
      ),
    ),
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
        state.targets.push([method, target.sessionId ?? null, params]);
        if (state.commandGates[method]) await state.commandGates[method].promise;
        if (method === state.failCommand) throw new Error(`${method} failed`);
        if (target.sessionId && method === state.failChildCommand) throw new Error(`${method} failed in the child`);
        if (method === 'Page.captureScreenshot') {
          state.debuggerCaptures.push({ masked: [...state.css.values()].some((sheets) => sheets > 0) });
          if (state.shotGate) await state.shotGate();
          return { data: state.shotData };
        }
        return state.commandResults[method] ?? {};
      },
      async getTargets() {
        return [{ type: 'page', tabId: 7, id: 'FRAME-7' }];
      },
      onEvent: { addListener: (listener) => state.events.push(listener) },
      onDetach: { addListener: (listener) => state.detaches.push(listener) },
    },
    scripting: {
      getRegisteredContentScripts: async () => [],
      registerContentScripts: async () => {},
      unregisterContentScripts: async () => {},
      async executeScript(injection) {
        // The environment reading (src/environment.js) is tested on its own.
        if (injection.func?.name === 'readPage') return state.pageEnvironment ? [{ result: state.pageEnvironment }] : [];
        state.scripts.push(injection);
        if (state.closed.has(injection.target.tabId)) throw new Error(`No tab with id: ${injection.target.tabId}.`);
        if (state.scriptGate) await state.scriptGate(injection);
        return state.scriptResult ? state.scriptResult(injection) : [];
      },
      async insertCSS(injection) {
        const { tabId } = injection.target;
        state.cssCalls.push(['insert', tabId, injection.origin]);
        state.css.set(tabId, (state.css.get(tabId) ?? 0) + 1);
      },
      async removeCSS(injection) {
        const { tabId } = injection.target;
        state.cssCalls.push(['remove', tabId]);
        state.css.set(tabId, Math.max(0, (state.css.get(tabId) ?? 0) - 1));
      },
    },
    storage: {
      session: {
        async get(keys) {
          if (state.storageGate) await state.storageGate.promise;
          return keys === null ? { ...state.stored } : {};
        },
        async set(items) {
          Object.assign(state.stored, items);
        },
        async remove(keys) {
          for (const key of [keys].flat()) delete state.stored[key];
        },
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
    /** The environment readings, kept apart: the other tests are about the rest. */
    environments: [],
    /** Every message, in order. */
    all: [],
    send(message) {
      if (!this.connected) return false;
      this.all.push(message);
      (message.type === 'environment' ? this.environments : this.sent).push(message);
      return true;
    },
    types() {
      return this.sent.map((message) => message.type);
    },
  };
}

/** Waits until the fake debugger has been asked to `call`. */
async function called(call) {
  await calledTimes(call, 1);
}

/** Waits until the fake browser has been asked to `call` `times` times. */
async function calledTimes(call, times) {
  while (fake.calls.filter(([name]) => name === call).length < times) await tick();
}

const tick = () => new Promise((resolve) => setImmediate(resolve));

/** What a script run in the tab does, by the function it runs. */
const SCRIPT_FUNCTIONS = { disarmPage: 'disarm', watchSettle: 'watch', unwatchSettle: 'unwatch' };

/**
 * What `script` does: 'inject' for the step listener, 'replay' for the replay
 * recorder, 'disarm' for their stop, 'settle-watcher', 'watch' and 'unwatch'
 * for settling.
 */
const scriptKind = (script) => {
  if (!script.files) return SCRIPT_FUNCTIONS[script.func.name];
  if (script.files.includes('content/settle.js')) return 'settle-watcher';
  return script.files.includes('content/replay.js') ? 'replay' : 'inject';
};

/** Whether `script` is about the step listener or the replay recorder, not settling. */
const isListenerScript = (script) => ['inject', 'replay', 'disarm'].includes(scriptKind(script));

/** The scripts run in the tab for the step listener and the replay: 'inject', 'replay' and 'disarm'. */
const scriptKinds = () => fake.scripts.filter(isListenerScript).map(scriptKind);

/** The same, with the frames each went to: 'inject(all)' or 'inject(top)'. */
const scriptTargets = () =>
  fake.scripts.filter(isListenerScript).map((script) => `${scriptKind(script)}(${script.target.allFrames ? 'all' : 'top'})`);

const tab = (id = 7) => ({ id, url: 'https://app.test/', title: 'App' });

/** Closes a tab as Chrome does: chrome.tabs.onRemoved, then the debugger's detach. */
function closeTab(tabId) {
  fake.closed.add(tabId);
  for (const listener of fake.removed) listener(tabId, { windowId: 1, isWindowClosing: false });
  for (const listener of fake.detaches) listener({ tabId }, 'target_closed');
}

/**
 * Settles a step as soon as it can: the fake page cannot be watched (its
 * executeScript returns nothing), and the network need not stay quiet.
 */
const QUICK_SETTLE = { limits: { networkQuietMs: 0 } };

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

test('request bodies over 64 KiB are not sent with network events, and the page keeps a bounded store of response bodies', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  const [, params] = fake.calls.find(([call]) => call === 'Network.enable');
  assert.equal(params.maxPostDataSize, 65536);
  assert.equal(params.maxResourceBufferSize, NETWORK_BODY_BYTES);
  // Chrome refuses a body limit over the total; a burst of large bodies must fit, Chrome's default must not stand.
  assert.ok(params.maxTotalBufferSize >= 32 * params.maxResourceBufferSize);
  assert.ok(params.maxTotalBufferSize < 200 * 1000 * 1000);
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
  // Nor can it be scripted, so it cannot be recorded without the debugger either.
  fake.scriptGate = () => {
    throw new Error('Cannot access a chrome:// URL');
  };
  await assert.rejects(recorder.start(tab()), /Cannot access a chrome:\/\/ URL/);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  fake.attachError = null;
  fake.scriptGate = null;
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'shot']);
});

test('a tab that closes while its domains are enabled is one error and no session-start', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.commandGates['Runtime.enable'] = deferred();
  const started = recorder.start(tab());
  await called('Runtime.enable');
  closeTab(7);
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
  assert.deepEqual(scriptKinds(), ['inject', 'replay']);
  assert.deepEqual(fake.scripts.find((script) => scriptKind(script) === 'inject').target, { tabId: 7, allFrames: true });
  await recorder.stopAll();
  assert.deepEqual(scriptKinds(), ['inject', 'replay', 'disarm']);
  const disarm = fake.scripts.find((script) => scriptKind(script) === 'disarm');
  assert.deepEqual(disarm.target, { tabId: 7, allFrames: true });
  // The function runs in the page, so it must stand alone.
  assert.match(String(disarm.func), /__stepcastDisarm/);
  assert.match(String(disarm.func), /__stepcastReplayDisarm/);
});

test("the page's disarm answers only once the step listener's last messages are answered", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  await recorder.stopAll();
  const disarm = fake.scripts.find((script) => scriptKind(script) === 'disarm');
  let answered;
  const page = {
    __stepcastDisarm: () => new Promise((resolve) => (answered = resolve)),
    __stepcastReplayDisarm: () => ['rest'],
  };
  const run = new Function('page', `return (${disarm.func}).call(page);`);
  const saved = globalThis.__stepcastDisarm;
  const savedReplay = globalThis.__stepcastReplayDisarm;
  Object.assign(globalThis, page);
  try {
    let result = null;
    const done = run(page).then((value) => (result = value));
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(result, null, 'the last steps are not in yet');
    answered();
    await done;
    assert.deepEqual(result, ['rest']);
  } finally {
    globalThis.__stepcastDisarm = saved;
    globalThis.__stepcastReplayDisarm = savedReplay;
  }
});

test('typing the listener reports as it is disarmed still reaches the host', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  fake.chrome.scripting.executeScript = async (injection) => {
    fake.scripts.push(injection);
    if (injection.func?.name === 'disarmPage') recorder.onStep(7, { kind: 'input', element: { tag: 'div' }, url: 'https://app.test/', value: 'draft' });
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
  closeTab(1);
  recorder.abortAll('the stepcast app disconnected');
  const disarmed = fake.scripts.filter((script) => script.func?.name === 'disarmPage').map((script) => script.target.tabId);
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
  assert.deepEqual(scriptKinds(), ['inject', 'replay', 'inject', 'replay']);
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

test('tabs left attached by a restarted worker are detached and disarmed, and only those', async () => {
  // Noted by the worker before it was restarted; tabs that DevTools or
  // another extension debugs are not noted.
  fake.stored = { 'attached-tab-3': true, unrelated: 1 };
  const recorder = new Recorder(fakeHost());
  await recorder.ready;
  assert.deepEqual(fake.calls, [['detach', 3]]);
  // The step listener, and the console script of a tab recorded without the debugger, in both its worlds.
  assert.deepEqual(
    fake.scripts.map((script) => [script.target.tabId, script.func?.name, script.world ?? 'ISOLATED']).sort(),
    [[3, 'disarmConsoleRelay', 'ISOLATED'], [3, 'disarmConsoleScript', 'MAIN'], [3, 'disarmPage', 'ISOLATED']],
  );
  assert.deepEqual(fake.stored, { unrelated: 1 });
});

test('a tab is noted as attached while it is recorded', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab(1));
  await recorder.start(tab(2));
  assert.deepEqual(Object.keys(fake.stored).sort(), ['attached-tab-1', 'attached-tab-2']);
  closeTab(1);
  assert.deepEqual(Object.keys(fake.stored), ['attached-tab-2']);
  await recorder.stopAll();
  assert.deepEqual(fake.stored, {});
});

test('a stop while a start waits for the worker to be ready ends that start', async () => {
  fake.storageGate = deferred();
  const host = fakeHost();
  const recorder = new Recorder(host);
  const started = recorder.start(tab());
  await recorder.stopAll();
  fake.storageGate.resolve();
  await assert.rejects(started, /ended before it began/);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  assert.equal(fake.calls.some(([call]) => call === 'attach'), false);
});

test('a stop while a start waits behind an earlier start of the tab ends both, with one error each', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachGate = deferred();
  const first = recorder.start(tab());
  await called('attach');
  const second = recorder.start(tab());
  const stopping = recorder.stopAll();
  fake.attachGate.resolve();
  await assert.rejects(first, /ended before it began/);
  await assert.rejects(second, /ended before it began/);
  await stopping;
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  assert.equal(fake.calls.filter(([call]) => call === 'attach').length, 1);
  // A start after the stop goes ahead.
  fake.attachGate = null;
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'shot']);
});

test('an injection that times out is not tried again in the top frame', async () => {
  const recorder = new Recorder(fakeHost(), { scriptTimeoutMs: 20 });
  const page = deferred();
  // The page is busy: scripts wait until it is idle.
  fake.scriptGate = () => page.promise;
  const started = recorder.start(tab());
  await new Promise((resolve) => setTimeout(resolve, 5));
  await recorder.stopAll();
  await started;
  await new Promise((resolve) => setTimeout(resolve, 50));
  page.resolve();
  // In the page's queue the disarm comes after the only injection.
  assert.deepEqual(scriptTargets(), ['inject(all)', 'disarm(all)']);
});

test('an injection that fails after the recording ended is not tried again in the top frame', async () => {
  const recorder = new Recorder(fakeHost());
  const allFrames = deferred();
  fake.scriptGate = async (injection) => {
    if (injection.files && injection.target.allFrames) {
      await allFrames.promise;
      throw new Error('Cannot access contents of the page');
    }
  };
  const started = recorder.start(tab());
  await new Promise((resolve) => setTimeout(resolve, 5));
  await recorder.stopAll();
  allFrames.resolve();
  await started;
  assert.deepEqual(scriptTargets(), ['inject(all)', 'disarm(all)']);
});

test('an injection that fails in some frame is tried again in the top frame while recording', async () => {
  const recorder = new Recorder(fakeHost());
  fake.scriptGate = async (injection) => {
    if (injection.files && injection.target.allFrames) throw new Error('Cannot access contents of the page');
  };
  await recorder.start(tab());
  assert.deepEqual(scriptTargets(), ['inject(all)', 'inject(top)', 'replay(top)']);
  await recorder.stopAll();
});

test('a frame that loads while recording gets the step listener; not once the stop began', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  fake.scripts = [];
  recorder.onFrameLoaded(7);
  recorder.onFrameLoaded(8);
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.deepEqual(scriptKinds(), ['inject']);
  const endShot = deferred();
  fake.shotGate = () => endShot.promise;
  const stopping = recorder.stopAll();
  recorder.onFrameLoaded(7);
  endShot.resolve();
  await stopping;
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.deepEqual(scriptKinds(), ['inject', 'disarm']);
});

test('a host that goes away while the domains are enabled is the host-gone error, with no notice', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.commandGates['Runtime.enable'] = deferred();
  const started = recorder.start(tab());
  await called('Runtime.enable');
  host.connected = false;
  recorder.abortAll('the stepcast app disconnected (Native host has exited.)');
  fake.commandGates['Runtime.enable'].resolve();
  await assert.rejects(started, /disconnected, so nothing could be saved/);
  assert.equal(recorder.notice, null);
});

test('a cancelled debugging banner or a closed tab says why the recording ended', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab(1));
  await recorder.start(tab(2));
  for (const listener of fake.detaches) listener({ tabId: 1 }, 'canceled_by_user');
  assert.equal(recorder.notice, 'The last recording ended because the debugging banner was cancelled.');
  closeTab(2);
  assert.equal(recorder.notice, 'The last recording ended because its tab was closed.');
  // A tab that closes before its recording began is the start's error instead.
  recorder.notice = null;
  fake.commandGates['Runtime.enable'] = deferred();
  const started = recorder.start(tab(3));
  while (fake.calls.filter(([call]) => call === 'Runtime.enable').length < 3) await tick();
  closeTab(3);
  fake.commandGates['Runtime.enable'].resolve();
  await assert.rejects(started, /ended before it began/);
  assert.equal(recorder.notice, null);
});

test('a stop drops the step waiting for its screenshot', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/' });
  const session = recorder.sessions.get(7);
  assert.equal(session.settler.waiting, true);
  await recorder.stopAll();
  assert.equal(session.settler.waiting, false);
  assert.deepEqual(shots(host), ['start', 'end']);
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

/** A batch as content/replay.js sends it. */
const batch = (seq, units = 100, segment = 'seg-1') => ({ segment, seq, events: [{ type: 3, timestamp: seq }], units });

test('the replay recorder runs in the top document only, the fields classifier and rrweb first', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  const replay = fake.scripts.find((script) => scriptKind(script) === 'replay');
  assert.deepEqual(replay.target, { tabId: 7 });
  assert.deepEqual(replay.files, REPLAY_RECORDER);
  assert.deepEqual(REPLAY_RECORDER, ['content/fields.js', 'vendor/rrweb/record.min.js', 'content/replay-assets.js', 'content/replay.js']);
  await recorder.stopAll();
});

test('a recording with redaction off injects content/show-secrets.js just before the fields classifier, covers no field, and says so', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab(), null, { redact: false });
  assert.equal(host.sent[0].type, 'session-start');
  assert.equal(host.sent[0].redact, false);
  const listener = fake.scripts.find((script) => scriptKind(script) === 'inject');
  assert.deepEqual(listener.files, [SHOW_SECRETS, 'content/fields.js', 'content/custom-log.js', 'content/steps.js']);
  const replay = fake.scripts.find((script) => scriptKind(script) === 'replay');
  assert.deepEqual(replay.files, [SHOW_SECRETS, ...REPLAY_RECORDER]);
  assert.equal(host.types().includes('shot'), true, 'the start screenshot is taken');
  assert.deepEqual(fake.cssCalls, [], 'with nothing covered');
  assert.equal(recorder.isRedacted(7), false);
  await recorder.stopAll();
  // The next recording of the tab, as usual: every rule back in force.
  fake.scripts = [];
  const next = fakeHost();
  const again = new Recorder(next);
  await again.start(tab());
  assert.equal('redact' in next.sent[0], false);
  assert.deepEqual(fake.scripts.find((script) => scriptKind(script) === 'inject').files, ['content/fields.js', 'content/custom-log.js', 'content/steps.js']);
  assert.ok(fake.cssCalls.some(([what]) => what === 'insert'), 'the start screenshot covers the secret fields');
  await again.stopAll();
});

test('replay batches from the top document reach the host; others are refused', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  assert.deepEqual(recorder.onReplay(7, 0, batch(0)), { recording: true, replay: true });
  assert.deepEqual(recorder.onReplay(7, 3, batch(1)), { recording: true, replay: false }, 'a subframe');
  assert.deepEqual(recorder.onReplay(8, 0, batch(0)), { recording: false, replay: false }, 'a tab not recorded');
  recorder.onReplay(7, 0, { segment: '../x', seq: 1, events: [] });
  const replays = host.sent.filter((message) => message.type === 'replay');
  assert.deepEqual(replays, [{ type: 'replay', session: recorder.sessions.get(7).id, segment: 'seg-1', seq: 0, events: [{ type: 3, timestamp: 0 }] }]);
  await recorder.stopAll();
});

/** Delivers CDP events for tab 7 to the recorder, as Chrome does. */
const deliver = (method, params) => {
  for (const listener of fake.events) listener({ tabId: 7 }, method, params);
};

/** A response the page received, with its redirects, and its body. */
function respond(id, urls, { type = 'Image', status = 200, size = 100 } = {}) {
  deliver('Network.requestWillBeSent', { requestId: id, type, request: { url: urls[0] } });
  for (const url of urls.slice(1)) deliver('Network.requestWillBeSent', { requestId: id, type, request: { url }, redirectResponse: { status: 302 } });
  deliver('Network.responseReceived', { requestId: id, type, response: { url: urls.at(-1), status, headers: {} } });
  deliver('Network.loadingFinished', { requestId: id, encodedDataLength: size });
}

/** sendCommand answering bodies by request id, and recording the commands. */
function bodies(byId) {
  return async (target, method, params) => {
    fake.calls.push([method, params]);
    if (method === 'Network.getResponseBody') {
      if (!(params.requestId in byId)) throw new Error('No data found for resource with given identifier');
      return byId[params.requestId];
    }
    return {};
  };
}

test("the page's assets for the replay are the bodies of its own responses, by the URL it asked for, read once", async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  respond('r1', ['https://app.test/redir?to=a', 'https://cdn.test/a.png']);
  respond('r2', ['https://app.test/api'], { type: 'XHR' });
  respond('r3', ['https://app.test/404.png'], { status: 404 });
  assert.deepEqual([...session.responses.keys()], ['https://app.test/redir?to=a', 'https://cdn.test/a.png'], 'only what can be an asset, and only what loaded');
  fake.chrome.debugger.sendCommand = bodies({ r1: { body: 'iVBORw==', base64Encoded: true } });
  const answer = await recorder.replayAsset(7, 0, { url: 'https://app.test/redir?to=a', kind: 'asset' });
  assert.deepEqual(answer, { token: 1, size: 6 }, 'the bytes stay in the worker');
  assert.deepEqual(fake.calls.at(-1), ['Network.getResponseBody', { requestId: 'r1' }]);
  // The page's event names it by the token, and the host gets the asset.
  const host = recorder.host;
  const event = (token) => ({ type: 5, timestamp: 2, data: { tag: 'stepcast-asset', payload: { url: 'https://app.test/redir?to=a', type: '', token } } });
  recorder.onReplay(7, 0, { segment: 'seg-1', seq: 0, events: [event(1), event(1), event(99), { type: 3, timestamp: 3 }], units: 10 });
  const sent = host.sent.filter((message) => message.type === 'replay').at(-1).events;
  assert.deepEqual(sent, [
    { type: 5, timestamp: 2, data: { tag: 'stepcast-asset', payload: { url: 'https://app.test/redir?to=a', type: '', data: 'iVBORw==' } } },
    { type: 3, timestamp: 3 },
  ], 'once, and not for a token it does not know');
  assert.equal(fake.calls.some(([method]) => method === 'Page.getResourceContent'), false, 'which loads stylesheets again');
  assert.equal(await recorder.replayAsset(7, 0, { url: 'https://cdn.test/a.png', kind: 'asset' }), null, 'once a session');
  assert.equal(await recorder.replayAsset(7, 0, { url: 'https://app.test/before-start.png', kind: 'asset' }), null, 'no response seen');
  assert.equal(await recorder.replayAsset(7, 3, { url: 'https://cdn.test/b.png', kind: 'asset' }), null, 'a subframe');
  assert.equal(await recorder.replayAsset(8, 0, { url: 'https://cdn.test/b.png', kind: 'asset' }), null, 'a tab not recorded');
  await recorder.stopAll();
});

test('an asset that would not fit is not read, the page is told when the budget is spent, and without the debugger nothing is read', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  respond('big', ['https://app.test/big.png'], { size: 3 * 1024 * 1024 });
  respond('fits', ['https://app.test/fits.png'], { size: 40_000 });
  respond('css', ['https://cdn.test/a.css'], { type: 'Stylesheet', size: 10 });
  fake.chrome.debugger.sendCommand = bodies({ big: { body: 'A'.repeat(4), base64Encoded: true }, fits: { body: 'QUJD', base64Encoded: true }, css: { body: '.a{}', base64Encoded: false } });
  assert.equal(await recorder.replayAsset(7, 0, { url: 'https://app.test/big.png', kind: 'asset' }), null);
  assert.equal(fake.calls.filter(([method]) => method === 'Network.getResponseBody').length, 0, 'not read only to be dropped');
  assert.deepEqual(await recorder.replayAsset(7, 0, { url: 'https://cdn.test/a.css', kind: 'style' }), { token: 1, text: '.a{}' });
  assert.deepEqual(await recorder.replayAsset(7, 0, { url: 'https://cdn.test/a.css', kind: 'style' }), { text: '.a{}', again: true }, 'read for the next page, not sent again');
  session.assetUnits = ASSET_BUDGET_UNITS - 50_000;
  assert.equal(await recorder.replayAsset(7, 0, { url: 'https://app.test/fits.png', kind: 'asset' }), null, 'past what is left');
  session.assetUnits = ASSET_BUDGET_UNITS - 10;
  assert.deepEqual(await recorder.replayAsset(7, 0, { url: 'https://app.test/fits.png', kind: 'asset' }), { full: true });
  session.assetUnits = 0;
  session.debugger = 'detached';
  assert.deepEqual(await recorder.replayAsset(7, 0, { url: 'https://app.test/fits.png', kind: 'asset' }), { off: true });
  session.debugger = 'attached';
  await recorder.stopAll();
});

test('a revalidated asset is read, a URL sent once is not read again on a later page, and an unsent one is given back', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  respond('r1', ['https://cdn.test/icons.svg'], { status: 304 });
  fake.chrome.debugger.sendCommand = bodies({ r1: { body: '<svg/>', base64Encoded: false }, r2: { body: '<svg/>', base64Encoded: false } });
  const first = await recorder.replayAsset(7, 0, { url: 'https://cdn.test/icons.svg#star', kind: 'asset' });
  assert.equal(first.token, 1, 'a 304 has its body from the cache; the fragment names part of it');
  // The next page loads it again, under a new request.
  respond('r2', ['https://cdn.test/icons.svg']);
  const reads = () => fake.calls.filter(([method]) => method === 'Network.getResponseBody').length;
  const before = reads();
  assert.equal(await recorder.replayAsset(7, 0, { url: 'https://cdn.test/icons.svg', kind: 'asset' }), null);
  assert.equal(reads(), before, 'not read again');
  // Four more, never sent: the oldest is forgotten and its budget given back.
  const spent = session.assetUnits;
  for (let i = 0; i < 4; i += 1) {
    respond(`n${i}`, [`https://cdn.test/n${i}.png`]);
    fake.chrome.debugger.sendCommand = bodies({ [`n${i}`]: { body: 'QUJD', base64Encoded: true } });
    await recorder.replayAsset(7, 0, { url: `https://cdn.test/n${i}.png`, kind: 'asset' });
  }
  assert.equal(session.assetBodies.size, 4);
  const svgUnits = Buffer.from('<svg/>').toString('base64').length;
  assert.equal(session.assetUnits, spent - svgUnits + 4 * 'QUJD'.length);
  assert.equal(session.assetUrls.has('https://cdn.test/icons.svg'), false, 'a later page may send it');
  await recorder.stopAll();
});

test('the replay events a page had not sent come back with the disarm, before the session ends', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  fake.chrome.scripting.executeScript = async (injection) => {
    fake.scripts.push(injection);
    // No field of the page's carries the end screenshot's covering mark.
    if (injection.func?.name === 'checkUncovered') return [{ frameId: 0, result: { foreign: 0, changed: 0 } }];
    return injection.func ? [{ frameId: 2, result: batch(9) }, { frameId: 0, result: batch(4) }] : [];
  };
  await recorder.stopAll();
  assert.deepEqual(host.types(), ['session-start', 'shot', 'replay', 'shot', 'session-end']);
  assert.equal(host.sent[2].seq, 4);
});

test('a session stops taking replay events at its budget, and its next documents are not recorded', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  assert.equal(recorder.onReplay(7, 0, batch(0, REPLAY_BUDGET_UNITS - 10)).replay, true);
  assert.deepEqual(recorder.onReplay(7, 0, batch(1, 20)), { recording: true, replay: false });
  assert.equal(recorder.onReplay(7, 0, batch(2, 1)).replay, false);
  assert.deepEqual(host.sent.filter((message) => message.type === 'replay').map((message) => message.seq), [0]);
  fake.scripts = [];
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.frameNavigated', { frame: { id: 'main' } });
  assert.deepEqual(scriptKinds(), ['inject']);
  await recorder.stopAll();
});

/** Stands in for src/video.js: records what the recorder asks of it. */
function fakeVideo() {
  const video = {
    calls: [],
    filming: new Set(),
    /** Sessions told of activity in their tab, kept apart from `calls`. */
    activities: [],
    activity(id) {
      video.activities.push(id);
    },
    /** Resolves a stop once set to resolved; by default at once. */
    stopGate: null,
    closeOrphans: async () => {},
    has: (id) => video.filming.has(id),
    async start(session, post) {
      video.calls.push(['start', session.id]);
      video.filming.add(session.id);
      post({ type: 'video-start', session: session.id, t: 1, source: 'tab', mime: 'video/webm' });
      return 'tab';
    },
    async stop(id, reason) {
      video.calls.push(['stop', id, reason]);
      if (video.stopGate) await video.stopGate.promise;
      video.filming.delete(id);
    },
    discard(id) {
      video.calls.push(['discard', id]);
      video.filming.delete(id);
    },
    async debuggerLost(id, reason) {
      video.calls.push(['debugger-lost', id, reason]);
    },
    async debuggerBack(id) {
      video.calls.push(['debugger-back', id]);
    },
    onScreencastFrame(id, params) {
      video.calls.push(['frame', id, params.sessionId]);
    },
    onDocumentMessage(message) {
      video.calls.push(['message', message.type]);
    },
  };
  return video;
}

test('a recording films the tab only when asked, after its session-start', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, {}, video);
  await recorder.start(tab(1));
  assert.deepEqual(video.calls, []);
  await recorder.start(tab(2), null, { video: true });
  assert.deepEqual(host.types(), ['session-start', 'shot', 'session-start', 'shot', 'video-start']);
  assert.equal(recorder.hasVideo(2), true);
  assert.equal(recorder.hasVideo(1), false);
});

test('why a video could not start is read however its start went', async () => {
  for (const how of ['throws', 'ends the session first']) {
    const host = fakeHost();
    const video = fakeVideo();
    const recorder = new Recorder(host, {}, video);
    const taken = [];
    video.takeFailure = (id) => {
      taken.push(id);
      return 'could not start: no frame came';
    };
    video.start = async () => {
      if (how === 'throws') throw new Error('the document went away');
      await recorder.stopAll();
      return null;
    };
    await recorder.start(tab(2), null, { video: true }).catch(() => {});
    assert.equal(taken.length, 1, how);
    // The popup says why; a session that ended meanwhile is not given it.
    assert.equal(recorder.videoFailure(2), how === 'throws' ? 'could not start: no frame came' : null, how);
    await recorder.stopAll();
  }
});

test('a step, a new page and a tab switched to tell the video of activity in the tab', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, {}, video);
  await recorder.start(tab(), null, { video: true });
  const { id } = recorder.sessions.get(7);
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/' });
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.frameNavigated', { frame: { id: 'FRAME-7', url: 'https://app.test/next' } });
  // A frame inside the page is not a new page.
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.frameNavigated', { frame: { id: 'ad', parentId: 'FRAME-7', url: 'https://ads.test/' } });
  for (const listener of fake.activated) listener({ tabId: 8, windowId: 1 });
  assert.deepEqual(video.activities, [id, id, id]);
  await recorder.stopAll();
});

test('a stop ends the video before the session, and detaches after', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, {}, video);
  await recorder.start(tab(), null, { video: true });
  const id = host.sent[0].session;
  video.stopGate = deferred();
  const stopping = recorder.stopAll();
  while (!video.calls.some(([call]) => call === 'stop')) await tick();
  assert.deepEqual(video.calls.at(-1), ['stop', id, 'stopped']);
  assert.equal(host.types().includes('session-end'), false, 'the last piece of video comes first');
  assert.equal(fake.calls.some(([call]) => call === 'detach'), false, 'the screencast needs the debugger');
  video.stopGate.resolve();
  await stopping;
  assert.equal(host.types().at(-1), 'session-end');
  assert.deepEqual(fake.calls.at(-1), ['detach', 7]);
});

test('a closed tab ends its video, then its session', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, {}, video);
  await recorder.start(tab(), null, { video: true });
  closeTab(7);
  assert.deepEqual(video.calls.at(-1), ['stop', host.sent[0].session, 'its tab was closed']);
  await tick();
  assert.deepEqual(host.sent.at(-1).type, 'session-end');
  assert.equal(host.sent.at(-1).reason, 'target_closed');
});

test('a recording dropped because the host left drops its video', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, {}, video);
  await recorder.start(tab(), null, { video: true });
  recorder.abortAll('the stepcast app disconnected');
  assert.deepEqual(video.calls.at(-1), ['discard', host.sent[0].session]);
});

test('screencast frames go to the video, not to the host', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, {}, video);
  await recorder.start(tab(), null, { video: true });
  const before = host.sent.length;
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.screencastFrame', { data: '/9j/', sessionId: 3 });
  assert.deepEqual(video.calls.at(-1), ['frame', host.sent[0].session, 3]);
  assert.equal(host.sent.length, before);
  recorder.onVideoMessage({ type: 'chunk' });
  assert.deepEqual(video.calls.at(-1), ['message', 'chunk']);
});

test('a stop that comes while the tab starts means no video', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, {}, video);
  fake.shotGate = () => recorder.stopAll();
  await recorder.start(tab(), null, { video: true });
  assert.equal(video.calls.some(([call]) => call === 'start'), false);
});

test('a tab whose stopped session is still saving its video cannot start again yet', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, {}, video);
  await recorder.start(tab(), null, { video: true });
  video.stopGate = deferred();
  const stopping = recorder.stopAll();
  while (!video.calls.some(([call]) => call === 'stop')) await tick();
  // Its debugger is still attached: say so rather than fail to attach.
  await assert.rejects(recorder.start(tab()), /still saving its last recording/);
  video.stopGate.resolve();
  await stopping;
  await recorder.start(tab());
  assert.equal(recorder.recording, true);
});

// --- Screenshots that show nothing new -------------------------------------

/** Takes a step in tab 7 and waits for its screenshot to be sent. */
async function stepAndShot(recorder, host, kind = 'click') {
  const before = host.sent.length;
  recorder.onStep(7, { kind, element: { tag: 'button' }, url: 'https://app.test/' });
  while (host.sent.length < before + 2) await tick();
}

/** The screenshots sent: their label, and whether each was sent as unchanged. */
const shots = (host) =>
  host.sent.filter((m) => m.type === 'shot').map((m) => `${m.label}${m.unchanged ? ' (unchanged)' : ''}`);

test('a step screenshot that looks like the last one sent is sent as unchanged, without its picture', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.shotData = capture(10);
  await recorder.start(tab());
  await stepAndShot(recorder, host);
  fake.shotData = capture(200);
  await stepAndShot(recorder, host, 'input');
  await stepAndShot(recorder, host, 'submit');
  // Back to the first picture: compared with the last one sent, not the first.
  fake.shotData = capture(10);
  await stepAndShot(recorder, host);
  assert.deepEqual(shots(host), [
    'start',
    'after click (unchanged)',
    'after input',
    'after submit (unchanged)',
    'after click',
  ]);
  const unchanged = host.sent.find((m) => m.unchanged);
  assert.equal(unchanged.data, '');
  assert.ok(host.sent.filter((m) => m.type === 'shot' && !m.unchanged).every((m) => m.data.startsWith('UklGR')));
  await recorder.stopAll();
});

test('an unchanged step screenshot is never encoded, and one captured byte for byte like the last one sent is not even decoded', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.shotData = capture(10);
  await recorder.start(tab());
  assert.deepEqual([canvas.decoded.length, canvas.encoded.length], [1, 1]);
  // Byte for byte the start screenshot: neither decoded nor encoded.
  await stepAndShot(recorder, host);
  assert.deepEqual([canvas.decoded.length, canvas.encoded.length], [1, 1]);
  // Other bytes, the same picture: decoded to compare, not encoded.
  fake.shotData = capture(10, 1);
  await stepAndShot(recorder, host, 'input');
  assert.deepEqual([canvas.decoded.length, canvas.encoded.length], [2, 1]);
  // A new picture: decoded and encoded.
  fake.shotData = capture(200);
  await stepAndShot(recorder, host, 'submit');
  assert.deepEqual([canvas.decoded.length, canvas.encoded.length], [3, 2]);
  assert.deepEqual(shots(host), ['start', 'after click (unchanged)', 'after input (unchanged)', 'after submit']);
  await recorder.stopAll();
});

test('a capture like the last one sent but of another page is read at once, not after the screenshots before it', async (t) => {
  let release;
  const encoding = new Promise((resolve) => {
    release = resolve;
  });
  // The first step's screenshot (level 200) is held in its encode.
  const canvas = installFakeCanvas({ encodeGate: (level) => (level === 200 ? encoding : null) });
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.shotData = capture(10);
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.frameNavigated', { frame: { id: 'top', url: 'https://app.test/next' } });
  fake.shotData = capture(200);
  const first = recorder.screenshot(session, 'after click', { mayBeUnchanged: true });
  while (canvas.decoded.length < 2) await tick();
  // Byte for byte the start screenshot, but of the new page: not unchanged, so it is read while the first is still encoding.
  fake.shotData = capture(10);
  const second = recorder.screenshot(session, 'after input', { mayBeUnchanged: true });
  for (let i = 0; i < 200 && canvas.decoded.length < 3; i += 1) await tick();
  assert.deepEqual(canvas.decoded, [10, 200, 10]);
  release();
  await Promise.all([first, second]);
  assert.deepEqual(shots(host), ['start', 'after click', 'after input']);
  await recorder.stopAll();
});

test('a capture like the last one sent, but of a new page, is decoded and sent whole', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.shotData = capture(10);
  await recorder.start(tab());
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.frameNavigated', { frame: { id: 'top', url: 'https://app.test/next' } });
  await stepAndShot(recorder, host);
  assert.deepEqual(shots(host), ['start', 'after click']);
  assert.deepEqual([canvas.decoded.length, canvas.encoded.length], [2, 2]);
  await recorder.stopAll();
});

test('reading and encoding a screenshot share one time limit, past which it is sent as captured', async (t) => {
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  // Each stage alone fits in the limit; the two together do not.
  const canvas = installFakeCanvas({ gate: (level) => (level === 200 ? wait(120) : null), encodeGate: (level) => (level === 200 ? wait(120) : null) });
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE, shotTimeoutMs: 200 });
  fake.shotData = capture(10);
  await recorder.start(tab());
  fake.shotData = capture(200);
  await stepAndShot(recorder, host);
  const step = host.sent.filter((m) => m.type === 'shot').at(-1);
  assert.equal(step.label, 'after click');
  assert.equal(step.data, capture(200), 'sent as captured');
  await recorder.stopAll();
});

test('the start, note and end screenshots are always sent whole', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.shotData = capture(10);
  await recorder.start(tab());
  recorder.mark('looks the same');
  while (shots(host).length < 2) await tick();
  await stepAndShot(recorder, host);
  await recorder.stopAll();
  assert.deepEqual(shots(host), ['start', 'note', 'after click (unchanged)', 'end']);
});

test('a new page in the tab is never taken for unchanged, a new frame in it can be', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.shotData = capture(10);
  await recorder.start(tab());
  const navigate = (frame) => {
    for (const listener of fake.events) listener({ tabId: 7 }, 'Page.frameNavigated', { frame });
  };
  navigate({ id: 'sub', parentId: 'top', url: 'https://ads.test/' });
  await stepAndShot(recorder, host);
  navigate({ id: 'top', url: 'https://app.test/next' });
  await stepAndShot(recorder, host);
  await stepAndShot(recorder, host);
  assert.deepEqual(shots(host), ['start', 'after click (unchanged)', 'after click', 'after click (unchanged)']);
  await recorder.stopAll();
});

test('screenshots are compared and sent in the order they were taken', async (t) => {
  // The first capture takes longer to decode than the second.
  const slow = deferred();
  const canvas = installFakeCanvas({ gate: (level) => (level === 10 ? slow.promise : null) });
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.shotData = capture(200);
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  fake.shotData = capture(10);
  const first = recorder.screenshot(session, 'after click', { mayBeUnchanged: true });
  await calledTimes('Page.captureScreenshot', 2);
  fake.shotData = capture(200);
  const second = recorder.screenshot(session, 'after input', { mayBeUnchanged: true });
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(shots(host), ['start'], 'the second waits for the first');
  slow.resolve();
  await Promise.all([first, second]);
  // Compared with the first, which differs, not with the start.
  assert.deepEqual(shots(host), ['start', 'after click', 'after input']);
  await recorder.stopAll();
});

test('without a canvas every screenshot is sent whole, as captured', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  await recorder.start(tab());
  await stepAndShot(recorder, host);
  await stepAndShot(recorder, host);
  assert.deepEqual(shots(host), ['start', 'after click', 'after click']);
  assert.ok(host.sent.filter((m) => m.type === 'shot').every((m) => m.data === '/9j/AA=='));
  assert.deepEqual(
    fake.calls.find(([call]) => call === 'Page.captureScreenshot'),
    ['Page.captureScreenshot', { format: 'jpeg', quality: 70 }],
  );
  await recorder.stopAll();
});

test('a screenshot that cannot be prepared in time is sent as captured, and holds up nothing', async (t) => {
  // Decoding a capture of level 10 never finishes.
  const canvas = installFakeCanvas({ gate: (level) => (level === 10 ? new Promise(() => {}) : null) });
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE, shotTimeoutMs: 20 });
  fake.shotData = capture(10);
  await recorder.start(tab());
  fake.shotData = capture(200);
  await stepAndShot(recorder, host);
  await recorder.stopAll();
  assert.deepEqual(shots(host), ['start', 'after click', 'end']);
  assert.equal(host.sent.find((m) => m.label === 'start').data, capture(10), 'as captured');
  assert.equal(host.types().at(-1), 'session-end');
});

test('after a screenshot sent without a fingerprint, the next one is sent whole', async (t) => {
  // Decoding a capture of level 50 never finishes, so it goes out as captured.
  const canvas = installFakeCanvas({ gate: (level) => (level === 50 ? new Promise(() => {}) : null) });
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE, shotTimeoutMs: 20 });
  fake.shotData = capture(10);
  await recorder.start(tab());
  fake.shotData = capture(50);
  await stepAndShot(recorder, host);
  // Looks like the start, but the host's last picture is the one before it.
  fake.shotData = capture(10);
  await stepAndShot(recorder, host);
  assert.deepEqual(shots(host), ['start', 'after click', 'after click']);
  await recorder.stopAll();
});

test('a screenshot the host was not sent leaves the last one sent as the one repeated', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.shotData = capture(10);
  await recorder.start(tab());
  // Too large for the host, say: the picture is not sent.
  const send = host.send;
  host.send = function (message) {
    if (message.type === 'shot' && message.label === 'after input') return false;
    return send.call(this, message);
  };
  fake.shotData = capture(200);
  recorder.onStep(7, { kind: 'input', element: { tag: 'input' }, url: 'https://app.test/', value: 'x' });
  while (!fake.calls.filter(([call]) => call === 'Page.captureScreenshot')[1]) await tick();
  for (let i = 0; i < 20; i += 1) await tick();
  fake.shotData = capture(10);
  await stepAndShot(recorder, host);
  // The host's last picture is the start, which this looks like.
  assert.deepEqual(shots(host), ['start', 'after click (unchanged)']);
  await recorder.stopAll();
});

test('a screenshot taken while a new page comes in is sent whole', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.shotData = capture(10);
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  const capturing = deferred();
  fake.shotGate = () => capturing.promise;
  const shot = recorder.screenshot(session, 'after click', { mayBeUnchanged: true });
  await called('Page.captureScreenshot');
  // The page navigated during the capture, which still shows the old page.
  for (const listener of fake.events) listener({ tabId: 7 }, 'Page.frameNavigated', { frame: { id: 'top', url: 'https://app.test/b' } });
  capturing.resolve();
  await shot;
  fake.shotGate = null;
  // The next one, of the same new page, can be unchanged again.
  await recorder.screenshot(session, 'after click', { mayBeUnchanged: true });
  assert.deepEqual(shots(host), ['start', 'after click', 'after click (unchanged)']);
  await recorder.stopAll();
});

for (const [what, end] of [
  ['a stop', (recorder) => recorder.stopAll()],
  ['a closed tab', () => closeTab(7)],
]) {
  test(`a step screenshot still being prepared when ${what} ends the session is never sent`, async (t) => {
    const decoding = deferred();
    const canvas = installFakeCanvas({ gate: (level) => (level === 200 ? decoding.promise : null) });
    t.after(canvas.uninstall);
    const host = fakeHost();
    const recorder = new Recorder(host, { settle: QUICK_SETTLE });
    fake.shotData = capture(10);
    await recorder.start(tab());
    fake.shotData = capture(200);
    recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/' });
    while (fake.calls.filter(([call]) => call === 'Page.captureScreenshot').length < 2) await tick();
    fake.shotData = capture(30);
    const ending = end(recorder);
    for (let i = 0; i < 20; i += 1) await tick();
    decoding.resolve();
    await ending;
    for (let i = 0; i < 20; i += 1) await tick();
    assert.ok(!shots(host).includes('after click'), shots(host).join());
    assert.equal(host.types().at(-1), 'session-end');
  });
}

// Without the debugger: Chrome refuses it on pages that hold another
// extension's frame, and cuts it off when such a frame appears.

const REFUSED = 'Cannot access a chrome-extension:// URL of different extension';

/** Sends a chrome.webRequest event to the listeners for `tabId`. */
function webRequest(name, details) {
  for (const { listener, filter } of fake.webRequest[name] ?? []) {
    if (filter.tabId === details.tabId) listener(details);
  }
}

/** The number of chrome.webRequest listeners there are. */
const webRequestListeners = () => Object.values(fake.webRequest).reduce((sum, list) => sum + list.length, 0);

/** The capture-mode messages sent: their mode. */
const modes = (host) => host.sent.filter((m) => m.type === 'capture-mode').map((m) => m.mode);

/** Scripts run in the page's own world, and in the isolated world, by what they were. */
const pageScripts = () =>
  fake.scripts
    .filter((script) => script.files?.some((file) => file.includes('console')) || /^disarmConsole(Script|Relay)$/.test(script.func?.name))
    .map((script) => `${script.world ?? 'ISOLATED'}:${script.files ? script.files[0] : 'disarm'}`);

/** Cuts the debugger off as Chrome does when another extension's frame appears, with the tab still open. */
function cutOff(tabId = 7) {
  for (const listener of fake.detaches) listener({ tabId }, 'target_closed');
}

/** Waits until `predicate` holds, a few ticks at a time. */
async function until(predicate) {
  // By the clock, not by ticks: a stop waits 200 ms for the step listener.
  const deadline = Date.now() + 5000;
  while (!predicate() && Date.now() < deadline) await tick();
  assert.ok(predicate(), 'timed out waiting');
}

test('a refused first attach starts the recording without the debugger, and says why', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'capture-mode', 'shot']);
  assert.equal(host.sent[1].mode, 'no-debugger');
  assert.match(host.sent[1].reason, /Chrome refused the debugger: a frame of another extension .* is in the page/);
  // The screenshot came from captureVisibleTab, with the fields covered, and nothing went through the debugger.
  assert.deepEqual(fake.visibleCaptures, [{ masked: true }]);
  assert.equal(fake.calls.some(([call]) => call.endsWith('.enable')), false);
  // Network from chrome.webRequest for this tab only, console from the page script.
  assert.ok(Object.values(fake.webRequest).flat().every(({ filter }) => filter.tabId === 7 && filter.urls[0] === '<all_urls>'));
  assert.equal(webRequestListeners(), 6);
  assert.deepEqual(pageScripts(), ['ISOLATED:content/console-relay.js', 'MAIN:content/page-console.js']);
  assert.equal(recorder.isDebuggerFree(7), true);
  // Noted, so a restarted worker would stop its page scripts.
  assert.deepEqual(Object.keys(fake.stored), ['attached-tab-7']);
  await recorder.stopAll();
  assert.deepEqual(fake.stored, {});
  assert.equal(host.types().at(-1), 'session-end');
  assert.equal(host.sent.at(-1).reason, 'stopped');
  assert.equal(webRequestListeners(), 0);
  assert.deepEqual(pageScripts().slice(-2), ['MAIN:disarm', 'ISOLATED:disarm']);
});

test('a page that cannot be scripted still fails a refused start', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachError = new Error('Cannot access a chrome:// URL');
  fake.scriptGate = (injection) => {
    if (injection.func) throw new Error('Cannot access a chrome:// URL');
  };
  await assert.rejects(recorder.start(tab()), /Cannot access a chrome:\/\/ URL/);
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
});

test('without the debugger, requests come from chrome.webRequest as the events the host redacts', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  host.sent = [];
  const base = { tabId: 7, requestId: '41', frameId: 0, type: 'xmlhttprequest', method: 'POST', url: 'https://app.test/api?token=t0k' };
  webRequest('onBeforeRequest', base);
  webRequest('onSendHeaders', { ...base, requestHeaders: [{ name: 'Authorization', value: 'Bearer abc' }] });
  webRequest('onResponseStarted', { ...base, statusCode: 201, statusLine: 'HTTP/1.1 201 Created', responseHeaders: [] });
  webRequest('onCompleted', { ...base, statusCode: 201 });
  // Another tab's request is not this recording's.
  webRequest('onBeforeRequest', { ...base, tabId: 8, requestId: '42' });
  const events = host.sent.map((m) => [m.type, m.method, m.params.requestId]);
  assert.deepEqual(events, [
    ['cdp', 'Network.requestWillBeSent', 'webrequest-41'],
    ['cdp', 'Network.responseReceived', 'webrequest-41'],
    ['cdp', 'Network.loadingFinished', 'webrequest-41'],
  ]);
  assert.deepEqual(host.sent[0].params.request, { url: base.url, method: 'POST', headers: { Authorization: 'Bearer abc' } });
  assert.equal(host.sent[1].params.response.status, 201);
  await recorder.stopAll();
});

test('a detach with the tab still open goes on without the debugger, tries again, and comes back after a new page', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 0 });
  await recorder.start(tab());
  assert.equal(recorder.isDebuggerFree(7), false);
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  assert.match(host.sent.find((m) => m.type === 'capture-mode').reason, /cut off the debugger while the tab stayed open/);
  assert.equal(recorder.recording, true);
  assert.equal(recorder.isDebuggerFree(7), true);
  // The first attempt, soon after, is refused: the frame is still there.
  await until(() => fake.calls.filter(([call]) => call === 'attach').length === 2);
  await tick();
  assert.equal(recorder.isDebuggerFree(7), true);
  // A request in flight when the debugger comes back is followed to its end.
  const request = { tabId: 7, requestId: '9', frameId: 0, type: 'script', method: 'GET', url: 'https://app.test/a.js' };
  webRequest('onBeforeRequest', request);
  webRequest('onSendHeaders', { ...request, requestHeaders: [] });
  // A new page without the frame loads: the next attempt succeeds.
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  assert.deepEqual(modes(host), ['no-debugger', 'debugger']);
  assert.equal(host.sent.find((m) => m.mode === 'debugger').reason, 'Chrome let stepcast debug the tab again');
  assert.equal(recorder.isDebuggerFree(7), false);
  // The page console script stays for the rest of the recording (see consoleKept).
  assert.ok(!pageScripts().includes('MAIN:disarm'), 'the page console script stays');
  assert.ok(webRequestListeners() > 0, 'the request in flight is still followed');
  webRequest('onCompleted', { ...request, statusCode: 200 });
  assert.equal(host.sent.at(-1).method, 'Network.loadingFinished');
  assert.equal(webRequestListeners(), 0);
  // New requests are the debugger's now.
  webRequest('onBeforeRequest', { ...request, requestId: '10' });
  webRequest('onCompleted', { ...request, requestId: '10' });
  assert.equal(host.sent.filter((m) => m.params?.requestId === 'webrequest-10').length, 0);
  await recorder.stopAll();
  assert.equal(host.sent.at(-1).reason, 'stopped');
});

test('attaching again is tried after every new page while Chrome refuses', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 0, reattachEveryMs: 60_000 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  const attaches = () => fake.calls.filter(([call]) => call === 'attach').length;
  const loaded = () => {
    for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  };
  await until(() => attaches() === 2);
  for (let i = 3; i <= 7; i += 1) {
    loaded();
    await until(() => attaches() === i);
    await until(() => recorder.sessions.get(7).debugger === 'detached');
  }
  // Let through and cut off again, as often as the frame comes and goes.
  fake.attachError = null;
  for (let i = 1; i <= 5; i += 1) {
    loaded();
    await until(() => recorder.isDebuggerFree(7) === false);
    cutOff();
    await until(() => recorder.isDebuggerFree(7) === true && recorder.sessions.get(7).network !== null);
  }
  assert.equal(recorder.recording, true);
  await recorder.stopAll();
});

test('without the keeper, once the banner has gone, the debugger is attached again only a while after the cut-off', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 0, reattachEveryMs: 10, bannerStaysMs: 0, bannerGoneMs: 300 });
  const attaches = () => fake.calls.filter(([call]) => call === 'attach').length;
  await recorder.start(tab());
  assert.equal(recorder.keeper.held, false, 'this fake Chrome has no offscreen document to keep the banner with');
  const before = attaches();
  const cut = Date.now();
  cutOff();
  await until(() => modes(host).length === 1);
  // A new page does not hurry it either.
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  for (let i = 0; i < 20; i += 1) await tick();
  if (Date.now() - cut < 250) assert.equal(attaches(), before);
  await until(() => recorder.isDebuggerFree(7) === false);
  assert.ok(Date.now() - cut >= 300, `back after ${Date.now() - cut} ms`);
  await recorder.stopAll();
});

test('without the debugger, Chrome is asked again and again, sooner at first, until the frame has gone', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 5, reattachEveryMs: 40 });
  const attaches = () => fake.calls.filter(([call]) => call === 'attach').length;
  await recorder.start(tab());
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  // No new page and no screenshot: the attempts go on by themselves.
  await until(() => attaches() >= 6);
  assert.equal(recorder.isDebuggerFree(7), true);
  // The wait grows to REATTACH_EVERY_MS (here 40 ms), no further.
  await until(() => recorder.sessions.get(7).reattachWait === 40);
  for (let i = 0; i < 5; i += 1) await new Promise((resolve) => setTimeout(resolve, 15));
  assert.equal(recorder.sessions.get(7).reattachWait, 40);
  // The frame goes: back at the next attempt, within the longest wait.
  const gone = Date.now();
  fake.attachError = null;
  await until(() => modes(host).length === 2);
  assert.ok(Date.now() - gone < 1000, `back after ${Date.now() - gone} ms`);
  assert.equal(recorder.isDebuggerFree(7), false);
  await recorder.stopAll();
  // Not after the end.
  const after = attaches();
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(attaches(), after);
});

test('a stop while Chrome is asked again and again ends the asking', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 2, reattachEveryMs: 5 });
  const attaches = () => fake.calls.filter(([call]) => call === 'attach').length;
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  await until(() => attaches() >= 4);
  await recorder.stopAll();
  assert.equal(host.sent.at(-1).type, 'session-end');
  const after = attaches();
  await new Promise((resolve) => setTimeout(resolve, 60));
  assert.equal(attaches(), after);
  assert.equal(recorder.recording, false);
});

test('a tab that closes while Chrome is asked again and again ends its recording and the asking', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 2, reattachEveryMs: 5 });
  const attaches = () => fake.calls.filter(([call]) => call === 'attach').length;
  await recorder.start(tab());
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => attaches() >= 4);
  closeTab(7);
  await until(() => host.sent.at(-1).type === 'session-end');
  assert.equal(host.sent.at(-1).reason, 'target_closed');
  const after = attaches();
  await new Promise((resolve) => setTimeout(resolve, 60));
  assert.equal(attaches(), after);
});

test('the banner is kept by a session on the offscreen document from the first cut-off until the recording ends', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const holds = [];
  video.holdDocument = async () => holds.push('hold');
  video.releaseDocument = () => holds.push('release');
  const offscreen = { type: 'other', id: 'OFFSCREEN', url: 'chrome-extension://stepcast/offscreen/video.html' };
  fake.chrome.debugger.getTargets = async () => [{ type: 'page', tabId: 7, id: 'FRAME-7' }, offscreen];
  // No page's frame keeps the debugger off the extension's own document.
  const attach = fake.chrome.debugger.attach;
  fake.chrome.debugger.attach = async (target) => (target.targetId === 'OFFSCREEN' ? undefined : attach(target));
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 }, video);
  await recorder.start(tab());
  // A recording that keeps the debugger needs none.
  assert.deepEqual(holds, []);
  assert.equal(recorder.keeper.held, false);
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => recorder.keeper.held);
  assert.deepEqual(holds, ['hold']);
  // While it is held, the banner is up: attaching again never moves the page, so it is always tried.
  assert.equal(recorder.bannerUp(), true);
  assert.equal(recorder.mayReattach(recorder.sessions.get(7)), true);
  await recorder.stopAll();
  assert.equal(recorder.keeper.held, false);
  assert.deepEqual(holds, ['hold', 'release']);
});

test('requests in flight when the debugger is cut off end as chrome.webRequest sees them end, under the debugger\'s ids', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  await recorder.start(tab());
  const sent = (url, method = 'GET') => ({ requestId: `R-${url}`, type: 'Fetch', request: { url: `https://app.test/${url}`, method, headers: {} } });
  emit('Network.requestWillBeSent', sent('a'));
  emit('Network.requestWillBeSent', sent('b', 'POST'));
  emit('Network.requestWillBeSent', sent('done'));
  emit('Network.loadingFinished', { requestId: 'R-done' });
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => webRequestListeners() > 0);
  const details = (requestId, url, method = 'GET') => ({ tabId: 7, requestId, frameId: 0, type: 'xmlhttprequest', method, url: `https://app.test/${url}` });
  webRequest('onResponseStarted', { ...details('51', 'a'), statusCode: 200, responseHeaders: [] });
  webRequest('onCompleted', { ...details('51', 'a'), statusCode: 200 });
  webRequest('onErrorOccurred', { ...details('52', 'b', 'POST'), error: 'net::ERR_CONNECTION_RESET' });
  // The same address with another method is another request.
  webRequest('onCompleted', { ...details('53', 'b'), statusCode: 200 });
  const ends = host.sent.filter((m) => m.method === 'Network.loadingFinished' || m.method === 'Network.loadingFailed' || m.method === 'Network.responseReceived');
  assert.deepEqual(
    ends.map((m) => [m.method, m.params.requestId]),
    [
      ['Network.loadingFinished', 'R-done'],
      ['Network.responseReceived', 'R-a'],
      ['Network.loadingFinished', 'R-a'],
      ['Network.loadingFailed', 'R-b'],
    ],
  );
  await recorder.stopAll();
});

test('requests that ended while chrome.webRequest was not yet listening end as the page\'s resource timing says', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, resourceTimingMs: 20 });
  await recorder.start(tab());
  const started = Date.now();
  emit('Network.requestWillBeSent', { requestId: 'R-gone', type: 'Fetch', request: { url: 'https://app.test/gone', method: 'GET', headers: {} } });
  emit('Network.requestWillBeSent', { requestId: 'R-still', type: 'Fetch', request: { url: 'https://app.test/still', method: 'GET', headers: {} } });
  fake.scriptResult = (injection) =>
    injection.func?.name === 'resourceEnds'
      ? [{ frameId: 0, result: [{ url: 'https://app.test/gone', start: started, end: started, status: 204, size: 300 }] }]
      : [];
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => host.sent.some((m) => m.method === 'Network.loadingFinished' && m.params.requestId === 'R-gone'));
  const gone = host.sent.filter((m) => m.params?.requestId === 'R-gone').map((m) => m.method);
  assert.deepEqual(gone, ['Network.requestWillBeSent', 'Network.responseReceived', 'Network.loadingFinished']);
  assert.equal(host.sent.find((m) => m.method === 'Network.responseReceived' && m.params.requestId === 'R-gone').params.response.status, 204);
  assert.equal(host.sent.find((m) => m.method === 'Network.loadingFinished' && m.params.requestId === 'R-gone').t, started);
  // The one still in flight is chrome.webRequest's to end.
  webRequest('onCompleted', { tabId: 7, requestId: '61', frameId: 0, type: 'xmlhttprequest', method: 'GET', url: 'https://app.test/still', statusCode: 200 });
  assert.ok(host.sent.some((m) => m.method === 'Network.loadingFinished' && m.params.requestId === 'R-still'));
  await recorder.stopAll();
});

test('a request in flight across a cut-off and the return ends once, as the debugger reports it', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, resourceTimingMs: 60_000 });
  await recorder.start(tab());
  emit('Network.requestWillBeSent', { requestId: 'R-slow', type: 'Fetch', request: { url: 'https://app.test/slow', method: 'GET', headers: {} } });
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => webRequestListeners() > 0);
  const details = { tabId: 7, requestId: '71', frameId: 0, type: 'xmlhttprequest', method: 'GET', url: 'https://app.test/slow' };
  webRequest('onResponseStarted', { ...details, statusCode: 200, responseHeaders: [] });
  // The debugger is back while it is still in flight.
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  webRequest('onCompleted', { ...details, statusCode: 200 });
  emit('Network.loadingFinished', { requestId: 'R-slow', encodedDataLength: 900 });
  const ends = host.sent.filter((m) => m.method === 'Network.loadingFinished' && m.params.requestId === 'R-slow');
  assert.equal(ends.length, 1);
  assert.equal(ends[0].params.encodedDataLength, 900);
  await recorder.stopAll();
});

test('a console call the debugger reported just before it was cut off is not recorded again from the page console script', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  await recorder.start(tab());
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  // Back, and cut off again: the script is kept from the first cut-off on.
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  const now = Date.now();
  emit('Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'at the cut' }], timestamp: now - 3, executionContextId: 1 });
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 3);
  const entry = (value, t) => ({ kind: 'console', type: 'log', args: [{ type: 'string', value }], t });
  recorder.onPageConsole(7, [entry('at the cut', now - 5), entry('after the cut', now - 1)], 0);
  const logged = host.sent.filter((m) => m.method === 'Runtime.consoleAPICalled').map((m) => m.params.args[0].value);
  assert.deepEqual(logged, ['at the cut', 'after the cut']);
  await recorder.stopAll();
});

test('a WebSocket open across a cut-off and the return keeps its messages from after the return, under its ID', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  await recorder.start(tab());
  emit('Network.webSocketCreated', { requestId: 'WS1', url: 'wss://app.test/live' });
  const frame = (payloadData) => ({ requestId: 'WS1', timestamp: 1, response: { opcode: 1, mask: false, payloadData } });
  emit('Network.webSocketFrameReceived', frame('before'));
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  // Without the debugger no API sees the socket's messages.
  emit('Network.webSocketFrameReceived', frame('while away'));
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  emit('Network.webSocketFrameReceived', frame('after'));
  const payloads = host.sent.filter((m) => m.method === 'Network.webSocketFrameReceived').map((m) => [m.params.requestId, m.params.response.payloadData]);
  assert.deepEqual(payloads, [
    ['WS1', 'before'],
    ['WS1', 'after'],
  ]);
  await recorder.stopAll();
});

test('a keeper that could not attach is not tried again in the same recording', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  let holds = 0;
  video.holdDocument = async () => {
    holds += 1;
  };
  video.releaseDocument = () => {};
  const recorder = new Recorder(host, { reattachDelayMs: 0, reattachEveryMs: 60_000 }, video);
  await recorder.start(tab());
  for (let i = 1; i <= 3; i += 1) {
    fake.attachError = new Error(REFUSED);
    cutOff();
    await until(() => recorder.isDebuggerFree(7) && recorder.sessions.get(7).network !== null);
    await until(() => recorder.sessions.get(7).keeperFailed);
    fake.attachError = null;
    for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
    await until(() => recorder.isDebuggerFree(7) === false);
  }
  // This fake Chrome has no offscreen document to attach to: tried once.
  assert.equal(holds, 1);
  await recorder.stopAll();
});

test('an event from a client Chrome cut off but kept is not recorded, and asks for the debugger at once', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  const attaches = () => fake.calls.filter(([call]) => call === 'attach').length;
  await recorder.start(tab());
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => webRequestListeners() > 0);
  const before = attaches();
  emit('Network.requestWillBeSent', { requestId: 'Z1', type: 'Fetch', request: { url: 'https://app.test/z', method: 'GET', headers: {} } });
  await until(() => attaches() === before + 1);
  assert.equal(host.sent.some((m) => m.params?.requestId === 'Z1'), false);
  await recorder.stopAll();
});

test('with the debugger back, the page console script stays, and adds only what was logged while the debugger was away', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  await recorder.start(tab());
  const cutAt = Date.now();
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  await new Promise((resolve) => setTimeout(resolve, 20));
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  assert.equal(recorder.sessions.get(7).consoleArmed, true);
  await new Promise((resolve) => setTimeout(resolve, 120));
  const away = cutAt + 10;
  const after = Date.now() - 5;
  const call = (type, args, t) => ({ kind: 'console', type, args, t });
  const exception = (t) => ({ kind: 'exception', t, details: { text: 'Uncaught', exception: { type: 'object', subtype: 'error', description: 'Error: boom\n    at x' } } });
  const map = [{ type: 'object', subtype: 'map', className: 'Map', description: 'Map(1)' }];
  // Logged after the return, every kind: the debugger has them all, so none is taken from the script.
  const kinds = [call('log', map, after), exception(after), call('group', [], after), call('groupEnd', [], after), call('trace', [], after), call('assert', [], after)];
  // Logged while it was away: taken, but for what the debugger reported just before it went.
  emit('Runtime.exceptionThrown', { timestamp: cutAt - 20, exceptionDetails: { text: 'Uncaught', exception: { type: 'object', subtype: 'error', className: 'Error', description: 'Error: edge\n    at y' } } });
  emit('Runtime.consoleAPICalled', { type: 'groupEnd', args: [{ type: 'string', value: 'console.groupEnd' }], timestamp: cutAt - 10, executionContextId: 1 });
  const edge = [
    { kind: 'exception', t: cutAt - 15, details: { text: 'Uncaught', exception: { type: 'object', subtype: 'error', description: 'Error: edge\n    at y' } } },
    call('groupEnd', [], cutAt - 5),
  ];
  recorder.onPageConsole(7, [...kinds, ...edge, call('log', [{ type: 'string', value: 'away' }], away)], 0);
  await new Promise((resolve) => setTimeout(resolve, 400));
  const fromScript = host.sent.filter((m) => (m.method === 'Runtime.consoleAPICalled' || m.method === 'Runtime.exceptionThrown') && m.params.executionContextId === undefined && !m.params.timestamp);
  assert.deepEqual(fromScript.map((m) => m.params.args?.[0]?.value ?? m.method), ['away']);
  await recorder.stopAll();
});

test('a burst of console calls while the debugger is attached adds nothing from the page console script, nor a warning', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  await recorder.start(tab());
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  await new Promise((resolve) => setTimeout(resolve, 100));
  const t = Date.now();
  const entries = Array.from({ length: 1000 }, (_, i) => ({ kind: 'console', type: 'log', args: [{ type: 'string', value: i % 2 ? 'same' : `line ${i}` }], t }));
  for (let i = 0; i < 1000; i += 1) emit('Runtime.consoleAPICalled', { type: 'log', args: entries[i].args, timestamp: t, executionContextId: 1 });
  const before = host.sent.length;
  recorder.onPageConsole(7, entries.slice(0, 500), 0);
  recorder.onPageConsole(7, entries.slice(500), 1800);
  await new Promise((resolve) => setTimeout(resolve, 400));
  assert.equal(host.sent.length, before);
  await recorder.stopAll();
  assert.equal(host.sent.some((m) => /logged too fast/.test(JSON.stringify(m.params ?? {}))), false);
});

test('a stop sends what the page console script sent last and was held to be matched', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  await recorder.start(tab());
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  const away = Date.now();
  await new Promise((resolve) => setTimeout(resolve, 5));
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  recorder.onPageConsole(7, [{ kind: 'console', type: 'log', args: [{ type: 'string', value: 'held' }], t: away }], 0);
  await recorder.stopAll();
  const types = host.sent.map((m) => m.params?.args?.[0]?.value ?? m.type);
  assert.ok(types.includes('held') && types.indexOf('held') < types.indexOf('session-end'), types.join());
});

test('with the page console script in the page, a console call points at the page, not at the wrapper', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  await recorder.start(tab());
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  const frame = (url, functionName) => ({ url, functionName, lineNumber: 1, columnNumber: 1, scriptId: '1' });
  emit('Runtime.consoleAPICalled', {
    type: 'log',
    args: [{ type: 'string', value: 'from the page' }],
    timestamp: Date.now(),
    executionContextId: 1,
    stackTrace: { callFrames: [frame('stepcast-page-console.js', 'console.log'), frame('https://app.test/app.js', 'save')] },
  });
  const sent = host.sent.find((m) => m.params?.args?.[0]?.value === 'from the page');
  assert.deepEqual(sent.params.stackTrace.callFrames.map((f) => f.url), ['https://app.test/app.js']);
  await recorder.stopAll();
});

test('identical GraphQL POSTs in flight across a cut-off and the return each end once, none with another\'s status', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, resourceTimingMs: 60_000 });
  await recorder.start(tab());
  const started = Date.now();
  for (const id of ['G1', 'G2', 'G3']) {
    emit('Network.requestWillBeSent', { requestId: id, type: 'Fetch', request: { url: 'https://app.test/graphql', method: 'POST', headers: {} } });
  }
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => webRequestListeners() > 0);
  // One of them answers while the debugger is away: which one, chrome.webRequest cannot say.
  const details = { tabId: 7, requestId: '91', frameId: 0, type: 'xmlhttprequest', method: 'POST', url: 'https://app.test/graphql' };
  webRequest('onResponseStarted', { ...details, statusCode: 202, responseHeaders: [] });
  webRequest('onCompleted', { ...details, statusCode: 202 });
  assert.equal(host.sent.filter((m) => m.method === 'Network.loadingFinished').length, 0);
  // The resource timing tells of one ended; the debugger, back, of the two still in flight.
  fake.scriptResult = (injection) =>
    injection.func?.name === 'resourceEnds' && injection.args?.[1] === false
      ? [{ frameId: 0, result: [{ url: 'https://app.test/graphql', start: started, end: Date.now(), status: 202, size: 50 }] }]
      : [];
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => host.sent.filter((m) => m.method === 'Network.loadingFinished').length === 1);
  const timed = host.sent.find((m) => m.method === 'Network.loadingFinished').params.requestId;
  for (const [id, status] of [['G1', 201], ['G2', 203], ['G3', 204]]) {
    if (id === timed) continue;
    emit('Network.responseReceived', { requestId: id, type: 'Fetch', response: { url: 'https://app.test/graphql', status, headers: {} } });
    emit('Network.loadingFinished', { requestId: id, encodedDataLength: 9 });
  }
  for (const id of ['G1', 'G2', 'G3']) {
    const ends = host.sent.filter((m) => m.method === 'Network.loadingFinished' && m.params.requestId === id);
    assert.equal(ends.length, 1, id);
  }
  // The one the resource timing ended is not given a status it may not have had.
  assert.equal(host.sent.some((m) => m.method === 'Network.responseReceived' && m.params.requestId === timed), false);
  await recorder.stopAll();
});

test('a request ended while the debugger was away is not ended again by the debugger back', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, resourceTimingMs: 60_000 });
  await recorder.start(tab());
  emit('Network.requestWillBeSent', { requestId: 'R-a', type: 'Fetch', request: { url: 'https://app.test/a', method: 'GET', headers: {} } });
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => webRequestListeners() > 0);
  webRequest('onCompleted', { tabId: 7, requestId: '81', frameId: 0, type: 'xmlhttprequest', method: 'GET', url: 'https://app.test/a', statusCode: 200 });
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  // Chrome reports it again on the new session.
  emit('Network.responseReceived', { requestId: 'R-a', type: 'Fetch', response: { url: 'https://app.test/a', status: 200, headers: {} } });
  emit('Network.loadingFinished', { requestId: 'R-a', encodedDataLength: 10 });
  const events = host.sent.filter((m) => m.params?.requestId === 'R-a').map((m) => m.method);
  assert.deepEqual(events, ['Network.requestWillBeSent', 'Network.loadingFinished']);
  await recorder.stopAll();
});

test('a start Chrome refused asks again by itself, without a new page', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 5, reattachEveryMs: 20 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  assert.equal(recorder.isDebuggerFree(7), true);
  await until(() => fake.calls.filter(([call]) => call === 'attach').length >= 3);
  fake.attachError = null;
  await until(() => recorder.isDebuggerFree(7) === false);
  assert.deepEqual(modes(host), ['no-debugger', 'debugger']);
  await recorder.stopAll();
});

test('attaches while the banner is still up do not count, so an overlay that comes and goes gets the debugger back every time', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 0, reattachEveryMs: 20, bannerStaysMs: 60_000 });
  await recorder.start(tab());
  for (let i = 1; i <= 6; i += 1) {
    cutOff();
    // Back so soon that the cut-off and the return may both be in already.
    await until(() => modes(host).length >= 2 * i - 1);
    await until(() => recorder.isDebuggerFree(7) === false && modes(host).length === 2 * i);
  }
  assert.equal(modes(host).length, 12);
  await recorder.stopAll();
});

test('a video that needs the debugger waits for it, and starts once it is back', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const start = video.start;
  const options = [];
  video.start = async (session, post, option) => {
    options.push(option);
    if (option?.noScreencast) return option.later() ? 'later' : null;
    return start(session, post);
  };
  const recorder = new Recorder(host, { reattachDelayMs: 5, reattachEveryMs: 20 }, video);
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab(), null, { video: true });
  assert.equal(options.length, 1);
  assert.match(options[0].noScreencast, /without the debugger/);
  assert.equal(recorder.sessions.get(7).videoLater, true);
  assert.equal(host.sent.filter((m) => m.type === 'video-start' || m.type === 'video-end').length, 0);
  fake.attachError = null;
  await until(() => host.sent.some((m) => m.type === 'video-start'));
  assert.equal(options.length, 2);
  assert.equal(options[1].noScreencast, null);
  const types = host.sent.map((m) => m.mode ?? m.type);
  assert.ok(types.indexOf('debugger') < types.indexOf('video-start'), types.join());
  assert.equal(recorder.sessions.get(7).videoLater, false);
  await recorder.stopAll();
});

test('a video that waited for the debugger in vain says why at the end', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  video.start = async (session, post, option) => (option?.later?.() ? 'later' : null);
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 }, video);
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab(), null, { video: true });
  await recorder.stopAll();
  const types = host.sent.map((m) => m.type);
  const end = host.sent.find((m) => m.type === 'video-end');
  assert.match(end.reason, /^could not start: stepcast did not get the debugger back before the recording ended/);
  assert.ok(types.indexOf('video-end') < types.indexOf('session-end'), types.join());
});

test('a hidden tab without the debugger asks Chrome again before a screenshot, and is captured through it when let in', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  fake.hidden.add(7);
  await recorder.start(tab());
  // Refused at the start, and again for the start screenshot: skipped, saying why.
  assert.deepEqual(host.types(), ['session-start', 'capture-mode', 'shot-skipped']);
  assert.equal(fake.calls.filter(([call]) => call === 'attach').length, 2);
  // The frame has gone (a password manager's menu closed): the next screenshot gets the debugger back.
  fake.attachError = null;
  recorder.mark('menu closed');
  await until(() => host.types().includes('shot'));
  assert.deepEqual(host.types().slice(3), ['mark', 'capture-mode', 'shot']);
  assert.equal(host.sent.at(-2).mode, 'debugger');
  assert.equal(host.sent.at(-1).label, 'note');
  assert.deepEqual(fake.visibleCaptures, [], 'never captureVisibleTab, which cannot capture a hidden tab');
  assert.deepEqual(fake.debuggerCaptures, [{ masked: true }], 'through the debugger, with the fields covered');
  assert.equal(recorder.isDebuggerFree(7), false);
  await recorder.stopAll();
});

test('a stop while a screenshot waits for the debugger ends the recording, and the late attach is undone', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  fake.hidden.add(7);
  await recorder.start(tab());
  fake.attachError = null;
  fake.attachGate = deferred();
  recorder.mark('waiting for the debugger');
  await calledTimes('attach', 3);
  await recorder.stopAll();
  fake.attachGate.resolve();
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(host.types().at(-1), 'session-end');
  assert.deepEqual(modes(host), ['no-debugger'], 'never back to the debugger');
  assert.deepEqual(fake.calls.at(-1), ['detach', 7], 'the late attach is undone');
  assert.deepEqual(fake.debuggerCaptures, []);
  assert.equal(recorder.recording, false);
});

test('two screenshots while the debugger is asked for again share one attempt, and both are taken through it', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  fake.hidden.add(7);
  await recorder.start(tab());
  fake.attachError = null;
  fake.attachGate = deferred();
  recorder.mark('one');
  recorder.mark('two');
  await calledTimes('attach', 3);
  for (let i = 0; i < 10; i += 1) await tick();
  fake.attachGate.resolve();
  await until(() => host.types().filter((type) => type === 'shot').length === 2);
  assert.equal(fake.calls.filter(([call]) => call === 'attach').length, 3, 'the start, its screenshot, and one for both notes');
  assert.deepEqual(fake.debuggerCaptures, [{ masked: true }, { masked: true }]);
  assert.deepEqual(modes(host), ['no-debugger', 'debugger']);
  await recorder.stopAll();
});

test('a screenshot waits for the debugger no longer than a capture may take', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0, shotTimeoutMs: 50 });
  fake.attachError = new Error(REFUSED);
  fake.hidden.add(7);
  await recorder.start(tab());
  fake.attachError = null;
  fake.attachGate = deferred();
  const asked = Date.now();
  recorder.mark('the attach hangs');
  // Real time: the wait is a timer.
  for (let i = 0; i < 200 && host.types().filter((type) => type === 'shot-skipped').length < 2; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  assert.equal(host.types().filter((type) => type === 'shot-skipped').length, 2);
  assert.ok(Date.now() - asked < 1000, `skipped after ${Date.now() - asked} ms`);
  assert.match(host.sent.at(-1).reason, /not the one showing in its window/);
  // The attempt goes on, and the next screenshot has the debugger.
  fake.attachGate.resolve();
  await until(() => recorder.isDebuggerFree(7) === false);
  recorder.mark('now');
  await until(() => host.types().includes('shot'));
  await recorder.stopAll();
});

test('a stop while a start looks up what it will lack sends the host nothing', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  fake.attachError = new Error(REFUSED);
  const gate = deferred();
  // The second tabs.get is limitsOf's (the first, readyWithoutDebugger's).
  fake.tabsGetGate = (n) => (n === 2 ? gate.promise : null);
  const started = recorder.start(tab(), 5);
  await until(() => fake.tabGets === 2);
  const stopped = recorder.stopAll();
  gate.resolve();
  await assert.rejects(started, /recording ended before it began/);
  await stopped;
  assert.deepEqual(host.sent, []);
  assert.equal(recorder.recording, false);
  assert.deepEqual(fake.stored, {});
});

test('an attach refused as if another debugger held the tab lets go of the extension’s own client and asks once more', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  fake.hidden.add(7);
  await recorder.start(tab());
  fake.attachError = new Error('Another debugger is already attached to the tab with id: 7.');
  // Chrome lets the extension's stale client go at its detach; the next attach goes through.
  const realAttach = fake.chrome.debugger.attach;
  fake.chrome.debugger.attach = (target, version) => {
    if (fake.calls.at(-1)?.[0] === 'detach') fake.attachError = null;
    return realAttach(target, version);
  };
  recorder.mark('after the cut-off');
  await until(() => host.types().includes('shot'));
  assert.deepEqual(fake.calls.filter(([call]) => call === 'attach' || call === 'detach').slice(-3), [['attach', 7], ['detach', 7], ['attach', 7]]);
  assert.equal(recorder.isDebuggerFree(7), false);
  await recorder.stopAll();
});

test('a shown tab without the debugger is captured as it is, without asking for the debugger first', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'capture-mode', 'shot']);
  assert.equal(fake.calls.filter(([call]) => call === 'attach').length, 1);
  assert.deepEqual(fake.visibleCaptures, [{ masked: true }]);
  await recorder.stopAll();
});

test('a start without the debugger tells the host what the recording will lack', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  fake.hidden.add(7);
  await recorder.start(tab(), 5, { video: true });
  const [start] = host.sent;
  assert.equal(start.type, 'session-start');
  assert.equal(start.request, 5);
  assert.equal(start.limits.length, 2);
  assert.match(start.limits[0], /^Chrome refused the debugger: a frame of another extension .* is in the page\. /);
  assert.match(start.limits[0], /this tab is not: its screenshots are skipped/);
  assert.match(start.limits[0], /page replay are still recorded\.$/);
  assert.match(start.limits[1], /^The video starts only once Chrome lets stepcast debug the tab/);
  await recorder.stopAll();
  // A shown tab: screenshots only while it stays shown; no video asked, none said.
  const second = fakeHost();
  fake = fakeChrome();
  globalThis.chrome = fake.chrome;
  fake.attachError = new Error(REFUSED);
  const other = new Recorder(second, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  await other.start(tab());
  assert.equal(second.sent[0].limits.length, 1);
  assert.match(second.sent[0].limits[0], /screenshots are skipped while another tab is in front/);
  await other.stopAll();
});

test('a start with the debugger has no limits to tell', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.hidden.add(7);
  await recorder.start(tab(), 5);
  assert.equal('limits' in host.sent[0], false);
  await recorder.stopAll();
});

test('typing reported as its page is left gets no screenshot, and leaves the step waiting be', async () => {
  const host = fakeHost();
  const clock = new FakeClock();
  const recorder = new Recorder(host, { settle: { clock }, reattachDelayMs: 60_000 });
  await recorder.start(tab());
  host.sent = [];
  // A click on a link: its screenshot waits for the new page.
  recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/', t: 1 });
  // The page goes, and content/steps.js reports what was typed in a field as it does.
  recorder.onStep(7, { kind: 'input', element: { tag: 'input' }, url: 'https://app.test/', t: 2, value: 'x', leaving: true });
  for (let i = 0; i < 10; i += 1) await tick();
  assert.deepEqual(host.types(), ['step', 'step', 'shot-skipped']);
  assert.equal(host.sent[2].label, 'after input');
  assert.match(host.sent[2].reason, /reported only as its page was being left/);
  assert.equal('leaving' in host.sent[1], false, 'the host is not sent the flag');
  // The click still waits, and gets its own screenshot.
  assert.equal(recorder.sessions.get(7).settler.waiting, true);
  clock.advance(SETTLE_CAP_MS);
  await until(() => host.types().includes('shot'));
  assert.equal(host.sent.at(-1).label, 'after click');
  await recorder.stopAll();
});

test('a debugger cut off again while it is attached again leaves the tab without it', async () => {
  const host = fakeHost();
  // No attempt of its own meanwhile: the page's load makes the one here.
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  fake.attachError = null;
  fake.commandGates['Runtime.enable'] = deferred();
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await called('Runtime.enable');
  cutOff();
  fake.commandGates['Runtime.enable'].resolve();
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(modes(host), ['no-debugger']);
  assert.equal(recorder.isDebuggerFree(7), true);
  await recorder.stopAll();
});

test('a stop while the debugger is attached again ends the recording and lets the debugger go', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 0 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  fake.attachError = null;
  fake.attachGate = deferred();
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => fake.calls.filter(([call]) => call === 'attach').length === 2);
  await recorder.stopAll();
  fake.attachGate.resolve();
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(host.types().at(-1), 'session-end');
  assert.deepEqual(modes(host), ['no-debugger']);
  assert.deepEqual(fake.calls.at(-1), ['detach', 7], 'the late attach is undone');
  assert.equal(recorder.recording, false);
  // The tab can be recorded again once that attach settled.
  await recorder.start(tab());
  assert.equal(recorder.recording, true);
});

test('a detach because the tab closed ends the recording, and never says it went on without the debugger', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  // Chrome may tell of the detach before it tells of the removal.
  fake.closed.add(7);
  cutOff();
  await until(() => host.types().includes('session-end'));
  assert.equal(host.sent.at(-1).reason, 'target_closed');
  assert.deepEqual(modes(host), []);
  assert.equal(recorder.notice, 'The last recording ended because its tab was closed.');
});

test('a tab recorded without the debugger that closes ends its recording', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  closeTab(7);
  assert.equal(host.sent.at(-1).type, 'session-end');
  assert.equal(host.sent.at(-1).reason, 'target_closed');
  assert.equal(webRequestListeners(), 0);
});

test('the debugging banner cancelled still ends the recording', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 0 });
  await recorder.start(tab());
  for (const listener of fake.detaches) listener({ tabId: 7 }, 'canceled_by_user');
  assert.equal(host.sent.at(-1).reason, 'canceled_by_user');
  for (let i = 0; i < 10; i += 1) await tick();
  assert.equal(fake.calls.filter(([call]) => call === 'attach').length, 1, 'never attached again');
});

test('without the debugger, a screenshot of a tab not on screen is skipped, and the host told why', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  fake.hidden.add(7);
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'capture-mode', 'shot-skipped']);
  assert.equal(host.sent[2].label, 'start');
  assert.match(host.sent[2].reason, /not the one showing in its window/);
  assert.deepEqual(fake.visibleCaptures, []);
  fake.hidden.delete(7);
  recorder.mark('now on screen');
  await until(() => host.types().includes('shot'));
  await recorder.stopAll();
});

test('the fields are covered around every capture, both ways, and uncovered after', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  await recorder.start(tab());
  await recorder.screenshot(recorder.sessions.get(7), 'note');
  assert.deepEqual(fake.debuggerCaptures, [{ masked: true }, { masked: true }]);
  assert.equal(fake.css.get(7), 0);
  assert.deepEqual(fake.cssCalls.slice(0, 3), [['insert', 7, 'USER'], ['remove', 7], ['remove', 7]]);
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  await recorder.screenshot(recorder.sessions.get(7), 'note');
  assert.deepEqual(fake.visibleCaptures, [{ masked: true }]);
  // A capture that fails uncovers them too.
  fake.chrome.tabs.captureVisibleTab = async () => {
    throw new Error('Failed to capture tab: the window is minimised');
  };
  await recorder.screenshot(recorder.sessions.get(7), 'note');
  assert.match(host.sent.at(-1).reason, /could not capture the tab \(Failed to capture tab/);
  await tick();
  assert.equal(fake.css.get(7), 0);
  await recorder.stopAll();
});

test('requests for data: and blob: URLs and other extensions are left out, with their other events', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  host.sent = [];
  const send = (method, params) => {
    for (const listener of fake.events) listener({ tabId: 7 }, method, params);
  };
  send('Network.requestWillBeSent', { requestId: '1', request: { url: 'data:image/png;base64,AAAA' } });
  send('Network.responseReceived', { requestId: '1', response: { status: 200 } });
  send('Network.loadingFinished', { requestId: '1' });
  send('Network.requestWillBeSent', { requestId: '2', request: { url: 'blob:https://app.test/x' } });
  send('Network.requestWillBeSent', { requestId: '3', request: { url: 'chrome-extension://abcdef/frame.html' } });
  send('Network.requestWillBeSent', { requestId: '4', documentURL: 'chrome-extension://abcdef/frame.html', request: { url: 'https://vault.test/' } });
  send('Network.requestWillBeSent', { requestId: '5', request: { url: 'https://app.test/api' } });
  send('Network.loadingFinished', { requestId: '5' });
  assert.deepEqual(host.sent.map((m) => [m.method, m.params.requestId]), [
    ['Network.requestWillBeSent', '5'],
    ['Network.loadingFinished', '5'],
  ]);
  await recorder.stopAll();
});

test('a socket\'s events are sent within the limits on messages, and what was left out is counted at the stop', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  host.sent = [];
  const send = (method, params) => {
    for (const listener of fake.events) listener({ tabId: 7 }, method, params);
  };
  send('Network.webSocketCreated', { requestId: 'ws1', url: 'wss://app.test/live' });
  send('Network.webSocketHandshakeResponseReceived', { requestId: 'ws1', response: { status: 101, headers: {} } });
  for (let i = 0; i < MAX_FRAMES + 3; i++) {
    send('Network.webSocketFrameReceived', { requestId: 'ws1', response: { opcode: 1, mask: false, payloadData: 'tick' } });
  }
  send('Network.webSocketFramesOmitted', { requestId: 'ws1', frames: 99, bytes: 1 });
  const methods = host.sent.map((m) => m.method);
  assert.deepEqual(methods.slice(0, 2), ['Network.webSocketCreated', 'Network.webSocketHandshakeResponseReceived']);
  assert.equal(methods.filter((m) => m === 'Network.webSocketFrameReceived').length, MAX_FRAMES);
  assert.ok(!methods.includes('Network.webSocketFramesOmitted'), 'Chrome\'s event of that name is dropped');
  await recorder.stopAll();
  const omitted = host.sent.find((m) => m.method === 'Network.webSocketFramesOmitted');
  assert.deepEqual(omitted.params, { requestId: 'ws1', frames: 3, bytes: 12, pastText: 0, pastSockets: 0 });
  assert.ok(host.sent.indexOf(omitted) < host.sent.findIndex((m) => m.type === 'session-end'));
});

test('a finished request is sent with its decoded size, then its body, read from the debugger', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  host.sent = [];
  fake.commandResults['Network.getResponseBody'] = { body: '{"ok":true}', base64Encoded: false };
  const send = (method, params) => {
    for (const listener of fake.events) listener({ tabId: 7 }, method, params);
  };
  const finished = { requestId: 'api', timestamp: 5, encodedDataLength: 40 };
  send('Network.requestWillBeSentExtraInfo', { requestId: 'api', headers: { Cookie: 'sid=1' } });
  send('Network.requestWillBeSent', { requestId: 'api', type: 'Fetch', request: { method: 'GET', url: 'https://app.test/api' } });
  send('Network.responseReceived', { requestId: 'api', type: 'Fetch', response: { status: 200, mimeType: 'application/json' } });
  send('Network.responseReceivedExtraInfo', { requestId: 'api', headers: { 'Set-Cookie': 'sid=2' } });
  send('Network.dataReceived', { requestId: 'api', dataLength: 6, encodedDataLength: 0 });
  send('Network.dataReceived', { requestId: 'api', dataLength: 5, encodedDataLength: 0 });
  send('Network.loadingFinished', finished);
  // Not Chrome's: never taken from the debugger.
  send('Network.responseBody', { requestId: 'api', body: 'made up' });
  await until(() => host.sent.some((m) => m.method === 'Network.responseBody'));
  assert.deepEqual(host.sent.map((m) => m.method), [
    'Network.requestWillBeSentExtraInfo',
    'Network.requestWillBeSent',
    'Network.responseReceived',
    'Network.responseReceivedExtraInfo',
    'Network.loadingFinished',
    'Network.responseBody',
  ]);
  const [end, body] = host.sent.slice(-2);
  assert.deepEqual(end.params, { requestId: 'api', timestamp: 5, encodedDataLength: 40, decodedBodyLength: 11 });
  assert.deepEqual(finished, { requestId: 'api', timestamp: 5, encodedDataLength: 40 }, "Chrome's params are left as they are");
  assert.deepEqual(body.params, { requestId: 'api', mimeType: 'application/json', base64Encoded: false, body: '{"ok":true}', size: 11 });
  assert.equal(body.t, end.t, 'at the time the request finished');
  assert.deepEqual(fake.calls.filter(([call]) => call === 'Network.getResponseBody'), [['Network.getResponseBody', { requestId: 'api' }]]);
  // A script's body is not read, and an ExtraInfo of a request known as noise is dropped.
  send('Network.requestWillBeSent', { requestId: 'js', type: 'Script', request: { method: 'GET', url: 'https://app.test/app.js' } });
  send('Network.responseReceived', { requestId: 'js', type: 'Script', response: { status: 200, mimeType: 'text/javascript' } });
  send('Network.loadingFinished', { requestId: 'js' });
  send('Network.requestWillBeSent', { requestId: 'ext', request: { url: 'chrome-extension://abcdef/frame.html' } });
  send('Network.responseReceivedExtraInfo', { requestId: 'ext', headers: {} });
  await tick();
  assert.equal(fake.calls.filter(([call]) => call === 'Network.getResponseBody').length, 1);
  assert.deepEqual(host.sent.slice(6).map((m) => [m.method, m.params.requestId]), [
    ['Network.requestWillBeSent', 'js'],
    ['Network.responseReceived', 'js'],
    ['Network.loadingFinished', 'js'],
  ]);
  await recorder.stopAll();
});

test('a stop sends the bodies being read before the session ends, and reads no more', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const gate = deferred();
  fake.commandGates['Network.getResponseBody'] = gate;
  fake.commandResults['Network.getResponseBody'] = { body: '<p>hi</p>', base64Encoded: false };
  const send = (method, params) => {
    for (const listener of fake.events) listener({ tabId: 7 }, method, params);
  };
  const finish = (id) => {
    send('Network.requestWillBeSent', { requestId: id, type: 'Document', request: { method: 'GET', url: `https://app.test/${id}` } });
    send('Network.responseReceived', { requestId: id, type: 'Document', response: { status: 200, mimeType: 'text/html' } });
    send('Network.loadingFinished', { requestId: id });
  };
  finish('doc');
  await called('Network.getResponseBody');
  const stopping = recorder.stopAll();
  finish('late');
  gate.resolve();
  await stopping;
  const types = host.sent.map((m) => m.method ?? m.type);
  assert.ok(types.indexOf('Network.responseBody') < types.indexOf('session-end'), types.join());
  assert.equal(host.sent.filter((m) => m.method === 'Network.responseBody').length, 1);
  assert.equal(fake.calls.filter(([call]) => call === 'Network.getResponseBody').length, 1, 'nothing read once stopping');
});

test('a logged object whose preview overflows is sent with its properties from the debugger, in order with the rest', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  host.sent = [];
  const gate = deferred();
  fake.commandGates['Runtime.getProperties'] = gate;
  fake.commandResults['Runtime.getProperties'] = {
    result: Array.from({ length: 7 }, (_, i) => ({ name: `k${i}`, enumerable: true, isOwn: true, value: { type: 'number', value: i, description: `${i}` } })),
  };
  const send = (method, params) => {
    for (const listener of fake.events) listener({ tabId: 7 }, method, params);
  };
  const big = { type: 'object', className: 'Object', description: 'Object', objectId: 'obj-1', preview: { type: 'object', description: 'Object', overflow: true, properties: [] } };
  send('Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'first' }, big] });
  send('Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'second' }] });
  send('Page.loadEventFired', {});
  await called('Runtime.getProperties');
  assert.deepEqual(fake.calls.find(([call]) => call === 'Runtime.getProperties'), ['Runtime.getProperties', { objectId: 'obj-1', ownProperties: true, generatePreview: true }]);
  assert.deepEqual(host.sent.map((m) => m.method), ['Page.loadEventFired'], 'the console waits for its first message');
  gate.resolve();
  await until(() => host.sent.length === 3);
  const [first, second] = host.sent.slice(1);
  assert.deepEqual([first.params.args[0].value, second.params.args[0].value], ['first', 'second']);
  assert.deepEqual(first.params.args[1].preview.properties.map((p) => p.name), ['k0', 'k1', 'k2', 'k3', 'k4', 'k5', 'k6']);
  assert.equal(first.params.args[1].preview.overflow, false);
  assert.ok(first.t <= second.t);
  await recorder.stopAll();
});

test('a stop sends the console messages waiting for their objects before the session ends', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { expandTimeoutMs: 50 });
  await recorder.start(tab());
  fake.commandGates['Runtime.getProperties'] = deferred();
  const big = { type: 'object', objectId: 'obj-1', preview: { type: 'object', overflow: true, properties: [{ name: 'a', type: 'number', value: '1' }] } };
  for (const listener of fake.events) listener({ tabId: 7 }, 'Runtime.consoleAPICalled', { type: 'log', args: [big] });
  await recorder.stopAll();
  const types = host.sent.map((m) => m.method ?? m.type);
  assert.ok(types.includes('Runtime.consoleAPICalled') && types.indexOf('Runtime.consoleAPICalled') < types.indexOf('session-end'), types.join());
  // Chrome did not answer in time: sent as Chrome previewed it.
  assert.deepEqual(host.sent.find((m) => m.method === 'Runtime.consoleAPICalled').params.args[0].preview.properties, big.preview.properties);
});

test('console calls the page script reports are recorded only while the debugger is away', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  assert.equal(recorder.onPageConsole(7, [{ kind: 'console', type: 'log', args: [{ type: 'string', value: 'x' }] }], 0), false);
  await recorder.stopAll();
  host.sent = [];
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  host.sent = [];
  const at = Date.now() - 100;
  const kept = recorder.onPageConsole(
    7,
    [
      { kind: 'console', type: 'warning', t: at, args: [{ type: 'string', value: 'password' }, { type: 'string', value: 'hunter2' }] },
      { kind: 'exception', details: { text: 'Uncaught', exception: { type: 'object', subtype: 'error', description: 'Error: boom' } } },
      { kind: 'console', type: 'eval', args: [] },
      'not an entry',
    ],
    3,
  );
  assert.equal(kept, true);
  assert.deepEqual(host.sent.map((m) => m.method), ['Runtime.consoleAPICalled', 'Runtime.exceptionThrown', 'Runtime.consoleAPICalled']);
  assert.equal(host.sent[0].t, at, 'when the page logged it');
  assert.equal(host.sent[0].params.type, 'warning');
  assert.match(host.sent[2].params.args[0].value, /3 more console messages/);
  await recorder.stopAll();
});

test('without the debugger, page changes come from the tab: a requested document is a new page', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  host.sent = [];
  const update = (change) => {
    for (const listener of fake.updated) listener(7, change, { id: 7 });
  };
  webRequest('onBeforeRequest', { tabId: 7, requestId: '1', frameId: 0, type: 'main_frame', method: 'GET', url: 'https://app.test/next' });
  update({ status: 'loading', url: 'https://app.test/next' });
  // history.pushState: no document was requested.
  update({ status: 'loading', url: 'https://app.test/next?tab=2' });
  update({ url: 'https://app.test/next?tab=2#top' });
  const changes = host.sent.filter((m) => m.method?.startsWith('Page.')).map((m) => [m.method, m.params.frame?.url ?? m.params.url]);
  assert.deepEqual(changes, [
    ['Page.frameNavigated', 'https://app.test/next'],
    ['Page.navigatedWithinDocument', 'https://app.test/next?tab=2'],
    ['Page.navigatedWithinDocument', 'https://app.test/next?tab=2#top'],
  ]);
  // With the debugger's own ID of the top frame, from its page target, so the report can follow it across modes.
  assert.ok(host.sent.filter((m) => m.method?.startsWith('Page.')).every((m) => (m.params.frame?.id ?? m.params.frameId) === 'FRAME-7'));
  // Once it has loaded, the step listener and the console script go into it.
  fake.scripts = [];
  update({ status: 'complete' });
  await until(() => fake.scripts.some((script) => script.files?.[0] === 'content/fields.js' && script.files?.[2] === 'content/steps.js') && pageScripts().includes('MAIN:content/page-console.js'));
  assert.ok(pageScripts().includes('MAIN:content/page-console.js'));
  await recorder.stopAll();
});

test('a video asked for without the debugger is not filmed by screencast, and one filmed so stops when the debugger goes', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const options = [];
  const start = video.start;
  video.start = (session, post, option) => {
    options.push(option);
    return start(session, post);
  };
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 }, video);
  await recorder.start(tab(), null, { video: true });
  assert.equal(options.length, 1);
  assert.equal(options[0].noScreencast, null);
  cutOff();
  await until(() => video.calls.some(([call]) => call === 'debugger-lost'));
  assert.match(video.calls.find(([call]) => call === 'debugger-lost')[2], /cut off the debugger/);
  await recorder.stopAll();
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab(), null, { video: true });
  assert.match(options[1].noScreencast, /without the debugger/);
  await recorder.stopAll();
});

test('what the console script sends while it stops is still recorded at the stop, and the debugger\'s return does not stop it', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 0 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  const entry = (value) => [{ kind: 'console', type: 'error', args: [{ type: 'string', value }] }];
  // The relay sends its last batch as it is disarmed.
  fake.scriptGate = (injection) => {
    if (injection.func?.name === 'disarmConsoleRelay') recorder.onPageConsole(7, entry(`last before ${injection.target.tabId}`), 0);
  };
  fake.attachError = null;
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => modes(host).length === 2);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(host.sent.some((m) => m.params?.args?.[0]?.value === 'last before 7'), false);
  fake.attachError = new Error(REFUSED);
  const mainScripts = () => fake.scripts.filter((script) => script.world === 'MAIN' && script.files).length;
  const before = mainScripts();
  cutOff();
  await until(() => modes(host).length === 3);
  await until(() => mainScripts() === before + 1);
  host.sent = [];
  await recorder.stopAll();
  const types = host.sent.map((m) => m.method ?? m.type);
  assert.ok(types.indexOf('Runtime.consoleAPICalled') !== -1 && types.indexOf('Runtime.consoleAPICalled') < types.indexOf('session-end'), types.join());
  // Once stopped, nothing more is taken.
  assert.equal(recorder.onPageConsole(7, entry('late'), 0), false);
});

test('a disarm that comes while the console script is being armed leaves no console wrapped', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  fake.attachError = new Error(REFUSED);
  const relayGate = deferred();
  let gated = false;
  fake.scriptGate = async (injection) => {
    if (!gated && injection.files?.[0] === 'content/console-relay.js') {
      gated = true;
      await relayGate.promise;
    }
  };
  const started = recorder.start(tab());
  await until(() => gated);
  const stopping = recorder.stopAll();
  relayGate.resolve();
  await started;
  await stopping;
  // The page script never went in, and the disarm came after the arm began.
  assert.deepEqual(pageScripts(), ['ISOLATED:content/console-relay.js', 'MAIN:disarm', 'ISOLATED:disarm']);
});

test('without the debugger a screenshot that times out is skipped, and the host told why', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { shotTimeoutMs: 20, visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  fake.chrome.tabs.captureVisibleTab = () => new Promise(() => {});
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'capture-mode', 'shot-skipped']);
  assert.equal(host.sent[2].reason, 'Chrome did not capture the tab in time');
});

// --- Screenshots taken once the page has settled ---------------------------

/** A recorder on a fake clock whose page content/settle.js can watch. */
async function settlingRecorder(video) {
  const clock = new FakeClock();
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: { clock } }, video);
  fake.scriptResult = (injection) => (injection.func?.name === 'watchSettle' ? [{ result: true }] : []);
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'top', url: 'https://app.test/' } } };
  await recorder.start(tab(), null, { video: video !== undefined });
  return { clock, host, recorder };
}

/** A DevTools event in tab 7. */
const emit = (method, params) => fake.events.forEach((listener) => listener({ tabId: 7 }, method, params));

/** The watch calls content/settle.js got: [watch, quietMs, forMs] each. */
const watches = () => fake.scripts.filter((script) => script.func?.name === 'watchSettle').map((script) => script.args);

/** The screenshot messages sent after steps. */
const stepShots = (host) => host.sent.filter((m) => m.type === 'shot' && m.label.startsWith('after '));

test("a step's screenshot waits for its request and the page, and says how long it waited", async () => {
  const { clock, host, recorder } = await settlingRecorder();
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1234.5 });
  emit('Network.requestWillBeSent', { requestId: 'r1', type: 'Fetch', frameId: 'top' });
  await until(() => watches().length === 1);
  const [[watch, quietMs, forMs]] = watches();
  assert.deepEqual([quietMs, forMs], [300, NAVIGATION_CAP_MS]);
  assert.deepEqual(fake.scripts.find((script) => script.func?.name === 'watchSettle').target, { tabId: 7, frameIds: [0] });
  recorder.onPageSettle(7, watch, 'quiet');
  clock.advance(1000);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), [], 'its request is in flight');
  emit('Network.loadingFinished', { requestId: 'r1' });
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.deepEqual(stepShots(host)[0].wait, { step: 1234.5, ms: 1000 + NETWORK_QUIET_MS, outcome: 'settled' });
  await until(() => fake.scripts.some((script) => script.func?.name === 'unwatchSettle'));
  const unwatch = fake.scripts.find((script) => script.func?.name === 'unwatchSettle');
  assert.deepEqual([unwatch.target, unwatch.args], [{ tabId: 7, frameIds: [0] }, [watch]]);
  await recorder.stopAll();
  assert.deepEqual(shots(host), ['start', 'after click', 'end']);
  assert.ok(host.sent.filter((m) => m.type === 'shot' && !m.label.startsWith('after ')).every((m) => !('wait' in m)));
});

test('a frame tree slow to answer holds back neither the start screenshot nor the video', async () => {
  const host = fakeHost();
  const video = fakeVideo();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE }, video);
  let answer;
  fake.commandResults['Page.getFrameTree'] = new Promise((resolve) => {
    answer = resolve;
  });
  let started = false;
  const starting = recorder.start(tab(), null, { video: true }).then(() => {
    started = true;
  });
  await until(() => video.calls.length > 0);
  assert.deepEqual(shots(host), ['start']);
  assert.equal(started, false, 'the start still ends with the top frame known');
  answer({ frameTree: { frame: { id: 'top', url: 'https://app.test/' } } });
  await starting;
  assert.equal(recorder.sessions.get(7).topFrame, 'top');
  await recorder.stopAll();
});

test('a top frame not learnt at the start is asked for again at the next step', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.commandResults['Page.getFrameTree'] = {};
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  assert.equal(session.topFrame, null);
  const asked = () => fake.calls.filter(([method]) => method === 'Page.getFrameTree').length;
  const before = asked();
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'top', url: 'https://app.test/' } } };
  const step = () => recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/', t: 1 });
  step();
  step();
  await until(() => session.topFrame === 'top');
  assert.equal(asked(), before + 1, 'one lookup at a time');
  step();
  assert.equal(asked(), before + 1, 'and none once it is known');
  await recorder.stopAll();
});

test('a page that never settles is taken at the cap, saying it was still busy', async () => {
  const { clock, host, recorder } = await settlingRecorder();
  recorder.onStep(7, { kind: 'submit', element: { tag: 'form' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', { requestId: 'slow', type: 'XHR', frameId: 'top' });
  clock.advance(SETTLE_CAP_MS);
  await until(() => stepShots(host).length === 1);
  assert.deepEqual(stepShots(host)[0].wait, { step: 1, ms: SETTLE_CAP_MS, outcome: 'timeout', busy: ['network', 'dom'] });
  await recorder.stopAll();
});

test('a step before the last one settled sends that one at once, then its own', async () => {
  const { clock, host, recorder } = await settlingRecorder();
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 10 });
  clock.advance(120);
  recorder.onStep(7, { kind: 'input', element: { tag: 'input' }, url: 'https://app.test/', value: 'x', t: 20 });
  await until(() => stepShots(host).length === 1);
  await until(() => watches().length === 2);
  recorder.onPageSettle(7, watches()[1][0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 2);
  assert.deepEqual(
    stepShots(host).map((m) => [m.label, m.wait]),
    [
      ['after click', { step: 10, ms: 120, outcome: 'next-step', busy: ['network', 'dom'] }],
      ['after input', { step: 20, ms: NETWORK_QUIET_MS, outcome: 'settled' }],
    ],
  );
  await recorder.stopAll();
});

test('a click on a link is taken on the new page, not the old one', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const { clock, host, recorder } = await settlingRecorder();
  const session = recorder.sessions.get(7);
  recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', { requestId: 'doc', loaderId: 'doc', type: 'Document', frameId: 'top' });
  // A slow server: past the cap, the old page is still shown.
  clock.advance(SETTLE_CAP_MS + 1000);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), []);
  emit('Page.frameNavigated', { frame: { id: 'top', url: 'https://app.test/next' } });
  await until(() => watches().length === 2);
  // The new page gets a cap of its own.
  clock.advance(SETTLE_CAP_MS);
  await until(() => stepShots(host).length === 1);
  const [shot] = stepShots(host);
  assert.deepEqual(shot.wait, { step: 1, ms: 2 * SETTLE_CAP_MS + 1000, outcome: 'timeout', busy: ['network', 'dom'] });
  assert.ok(!shot.unchanged, 'a new page is never unchanged');
  assert.equal(session.document, 1);
  // Taken once.
  clock.advance(NAVIGATION_CAP_MS);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(stepShots(host).length, 1);
  await recorder.stopAll();
});

test('a navigation within the cap waits for the new document to be quiet', async () => {
  const { clock, host, recorder } = await settlingRecorder();
  recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', { requestId: 'doc', loaderId: 'doc', type: 'Document', frameId: 'top' });
  clock.advance(200);
  emit('Page.frameNavigated', { frame: { id: 'top', url: 'https://app.test/next' } });
  await until(() => watches().length === 2);
  emit('Network.loadingFinished', { requestId: 'doc' });
  clock.advance(NETWORK_QUIET_MS);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), [], 'the new document has not said it is quiet');
  // The old document's watch is not the new one's.
  recorder.onPageSettle(7, watches()[0][0], 'quiet');
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), []);
  clock.advance(100);
  recorder.onPageSettle(7, watches()[1][0], 'quiet');
  await until(() => stepShots(host).length === 1);
  assert.deepEqual(stepShots(host)[0].wait, { step: 1, ms: 200 + NETWORK_QUIET_MS + 100, outcome: 'settled' });
  await recorder.stopAll();
});

test('in a redirect chain only the last document is watched', async () => {
  const { clock, host, recorder } = await settlingRecorder();
  recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/', t: 1 });
  await until(() => watches().length === 1);
  const injections = [deferred(), deferred()];
  let injection = 0;
  fake.scriptGate = (script) => (scriptKind(script) === 'inject' ? injections[injection++]?.promise : null);
  emit('Page.frameNavigated', { frame: { id: 'top', url: 'https://app.test/a' } });
  emit('Page.frameNavigated', { frame: { id: 'top', url: 'https://app.test/b' } });
  // The injection into the first document ends after the second replaced it.
  injections[0].resolve();
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(watches().length, 1, 'the second document has no watcher yet, so it is not watched');
  injections[1].resolve();
  await until(() => watches().length === 2);
  recorder.onPageSettle(7, watches()[1][0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled');
  fake.scriptGate = null;
  await recorder.stopAll();
});

test("a frame's document of the page's origin is waited for, not as a navigation; another origin's is not", async () => {
  const { clock, host, recorder } = await settlingRecorder();
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  const frameDocument = (requestId, url) =>
    emit('Network.requestWillBeSent', { requestId, loaderId: requestId, type: 'Document', frameId: requestId, documentURL: url });
  frameDocument('ad', 'https://ads.test/slot');
  emit('Network.requestWillBeSent', { requestId: 'ad-image', type: 'Image', frameId: 'ad', documentURL: 'https://ads.test/slot' });
  await until(() => watches().length === 1);
  recorder.onPageSettle(7, watches()[0][0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled', "another origin's frame is not waited for");

  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 2 });
  frameDocument('panel', 'https://app.test/panel');
  await until(() => watches().length === 2);
  recorder.onPageSettle(7, watches()[1][0], 'quiet');
  clock.advance(SETTLE_CAP_MS);
  await until(() => stepShots(host).length === 2);
  assert.deepEqual(stepShots(host)[1].wait, { step: 2, ms: SETTLE_CAP_MS, outcome: 'timeout', busy: ['network'] });
  await recorder.stopAll();
});

test('a closed tab drops the step waiting, and leaves no timer', async () => {
  const { clock, host, recorder } = await settlingRecorder();
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  closeTab(7);
  assert.equal(clock.pending, 0);
  clock.advance(NAVIGATION_CAP_MS);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), []);
});

test('reports about the page are taken only from recorded tabs, and only known ones', async () => {
  const { clock, host, recorder } = await settlingRecorder();
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  await until(() => watches().length === 1);
  const [[watch]] = watches();
  recorder.onPageSettle(8, watch, 'quiet');
  recorder.onPageSettle(7, watch, 'asleep');
  clock.advance(NETWORK_QUIET_MS);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), []);
  recorder.onPageSettle(7, watch, 'quiet');
  await until(() => stepShots(host).length === 1);
  await recorder.stopAll();
});

test('a page that cannot be watched is waited for by its network only', async () => {
  const { clock, host, recorder } = await settlingRecorder();
  fake.scriptResult = null;
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'chrome://settings/', t: 1 });
  await until(() => watches().length === 1);
  for (let i = 0; i < 5; i += 1) await tick();
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled');
  await recorder.stopAll();
});

test('an unchanged step screenshot still says how it waited', async (t) => {
  const canvas = installFakeCanvas();
  t.after(canvas.uninstall);
  const { clock, host, recorder } = await settlingRecorder();
  fake.scriptResult = null;
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  await until(() => watches().length === 1);
  for (let i = 0; i < 5; i += 1) await tick();
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.deepEqual(
    { ...stepShots(host)[0], session: undefined },
    { type: 'shot', session: undefined, t: stepShots(host)[0].t, label: 'after click', data: '', unchanged: true, wait: { step: 1, ms: NETWORK_QUIET_MS, outcome: 'settled' } },
  );
  await recorder.stopAll();
});

// --- Settled screenshots and the video together ------------------------------

test('a stop while a step waits ends with the end screenshot, the video, then the session; the step is never taken', async () => {
  const video = fakeVideo();
  const { clock, host, recorder } = await settlingRecorder(video);
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', { requestId: 'r1', type: 'Fetch', frameId: 'top' });
  await until(() => watches().length === 1);
  const [[watch]] = watches();
  video.stopGate = deferred();
  const stopping = recorder.stopAll();
  await until(() => video.calls.some(([call]) => call === 'stop'));
  assert.deepEqual(shots(host), ['start', 'end']);
  assert.equal(host.sent.at(-1).label, 'end', 'the end screenshot comes before the video ends');
  // While the video ends, what would have settled the step comes in.
  const sent = host.sent.length;
  emit('Network.loadingFinished', { requestId: 'r1' });
  recorder.onPageSettle(7, watch, 'quiet');
  clock.advance(NAVIGATION_CAP_MS);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(host.sent.length, sent);
  video.stopGate.resolve();
  await stopping;
  assert.equal(host.types().at(-1), 'session-end');
  assert.deepEqual(stepShots(host), []);
  assert.equal(clock.pending, 0);
});

test("a step's screenshot still being captured when the stop comes is not sent, before or after the session-end", async () => {
  const video = fakeVideo();
  const { clock, host, recorder } = await settlingRecorder(video);
  fake.scriptResult = null;
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  await until(() => watches().length === 1);
  for (let i = 0; i < 5; i += 1) await tick();
  const capture = deferred();
  fake.shotGate = () => capture.promise;
  clock.advance(NETWORK_QUIET_MS);
  await until(() => fake.calls.filter(([call]) => call === 'Page.captureScreenshot').length === 2);
  fake.shotGate = null;
  await recorder.stopAll();
  assert.equal(host.types().at(-1), 'session-end');
  capture.resolve();
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(host.types().at(-1), 'session-end');
  assert.deepEqual(shots(host), ['start', 'end']);
});

test("screencast frames go to the video and leave a step's wait as it was", async () => {
  const video = fakeVideo();
  const { clock, host, recorder } = await settlingRecorder(video);
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  await until(() => watches().length === 1);
  recorder.onPageSettle(7, watches()[0][0], 'quiet');
  for (let i = 0; i < 5; i += 1) {
    emit('Page.screencastFrame', { data: '/9j/', sessionId: i, metadata: {} });
    clock.advance(NETWORK_QUIET_MS / 5);
  }
  await until(() => stepShots(host).length === 1);
  assert.deepEqual(stepShots(host)[0].wait, { step: 1, ms: NETWORK_QUIET_MS, outcome: 'settled' });
  assert.equal(video.calls.filter(([call]) => call === 'frame').length, 5);
  assert.equal(host.sent.some((m) => m.method === 'Page.screencastFrame'), false);
  await recorder.stopAll();
});

test('without the debugger a step screenshot still settles: on chrome.webRequest requests and the page, or at the cap', async () => {
  fake.attachError = new Error(REFUSED);
  const clock = new FakeClock();
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: { clock }, visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  fake.scriptResult = (injection) => (injection.func?.name === 'watchSettle' ? [{ result: true }] : []);
  await recorder.start(tab());
  assert.equal(recorder.isDebuggerFree(7), true);
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  const request = { tabId: 7, requestId: '5', frameId: 0, type: 'xmlhttprequest', method: 'POST', url: 'https://app.test/api' };
  webRequest('onBeforeRequest', request);
  webRequest('onSendHeaders', { ...request, requestHeaders: [] });
  await until(() => watches().length === 1);
  recorder.onPageSettle(7, watches()[0][0], 'quiet');
  clock.advance(1000);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), [], 'its request is in flight');
  webRequest('onCompleted', { ...request, statusCode: 200 });
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled');
  // A page that never goes quiet is taken at the cap, not waited on for ever.
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 2 });
  await until(() => watches().length === 2);
  clock.advance(SETTLE_CAP_MS);
  await until(() => stepShots(host).length === 2);
  assert.equal(stepShots(host)[1].wait.outcome, 'timeout');
  await recorder.stopAll();
});

/** A recorder on a fake clock, refused the debugger, whose page content/settle.js can watch. */
async function settlingWithoutDebugger() {
  fake.attachError = new Error(REFUSED);
  const clock = new FakeClock();
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: { clock }, visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  fake.scriptResult = (injection) => (injection.func?.name === 'watchSettle' ? [{ result: true }] : []);
  await recorder.start(tab());
  return { clock, host, recorder };
}

test('without the debugger a page load to another origin holds the step screenshot until the new page', async () => {
  const { clock, host, recorder } = await settlingWithoutDebugger();
  // The page's origin is known from its first page change.
  webRequest('onBeforeRequest', { tabId: 7, requestId: '1', frameId: 0, type: 'main_frame', method: 'GET', url: 'https://app.test/a' });
  for (const listener of fake.updated) listener(7, { status: 'loading', url: 'https://app.test/a' }, { id: 7 });
  webRequest('onCompleted', { tabId: 7, requestId: '1', frameId: 0, type: 'main_frame', url: 'https://app.test/a' });
  clock.advance(5000);
  recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/a', t: 1 });
  const load = { tabId: 7, requestId: '2', frameId: 0, type: 'main_frame', method: 'GET', url: 'https://other.test/' };
  webRequest('onBeforeRequest', load);
  webRequest('onSendHeaders', { ...load, requestHeaders: [] });
  await until(() => watches().length >= 1);
  recorder.onPageSettle(7, watches().at(-1)[0], 'quiet');
  clock.advance(NETWORK_QUIET_MS + SETTLE_CAP_MS);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), [], 'the old page is not taken as the result');
  // A frame of another origin in the page is not waited for.
  webRequest('onBeforeRequest', { tabId: 7, requestId: '3', frameId: 4, type: 'script', method: 'GET', url: 'https://ads.test/x.js', initiator: 'https://ads.test' });
  webRequest('onSendHeaders', { tabId: 7, requestId: '3', frameId: 4, type: 'script', url: 'https://ads.test/x.js', requestHeaders: [] });
  for (const listener of fake.updated) listener(7, { status: 'loading', url: 'https://other.test/' }, { id: 7 });
  webRequest('onCompleted', { ...load, statusCode: 200 });
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => watches().length >= 2);
  recorder.onPageSettle(7, watches().at(-1)[0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled');
  await recorder.stopAll();
});

test('when the debugger is cut off, the requests it saw start are not waited for, and the load under way is a new page', async () => {
  const clock = new FakeClock();
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: { clock }, visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  fake.scriptResult = (injection) => (injection.func?.name === 'watchSettle' ? [{ result: true }] : []);
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'top', url: 'https://app.test/' } } };
  await recorder.start(tab());
  recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', {
    requestId: 'doc',
    type: 'Document',
    frameId: 'top',
    documentURL: 'https://app.test/login',
    request: { method: 'GET', url: 'https://app.test/login' },
  });
  emit('Network.requestWillBeSent', { requestId: 'api', type: 'Fetch', frameId: 'top' });
  await until(() => watches().length === 1);
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  for (const listener of fake.updated) listener(7, { status: 'loading', url: 'https://app.test/login' }, { id: 7 });
  assert.equal(host.sent.filter((m) => m.method === 'Page.frameNavigated').at(-1)?.params.frame.url, 'https://app.test/login');
  // A route change after it is not.
  for (const listener of fake.updated) listener(7, { status: 'loading', url: 'https://app.test/login?step=2' }, { id: 7 });
  assert.equal(host.sent.at(-1).method, 'Page.navigatedWithinDocument');
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7 });
  await until(() => watches().length === 2);
  recorder.onPageSettle(7, watches().at(-1)[0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled', 'not held to the cap by requests whose ends never come');
  await recorder.stopAll();
});

test('a screenshot the debugger was cut off in the middle of is taken without it', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  await recorder.start(tab());
  fake.attachError = new Error(REFUSED);
  fake.shotGate = async () => {
    cutOff();
    throw new Error('Detached while handling command.');
  };
  await recorder.screenshot(recorder.sessions.get(7), 'note');
  fake.shotGate = null;
  assert.equal(host.sent.filter((m) => m.type === 'shot').at(-1).label, 'note');
  assert.deepEqual(fake.visibleCaptures, [{ masked: true }]);
  await recorder.stopAll();
});

test('without the debugger a reload, its address unchanged, is a new page when its document was requested', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  host.sent = [];
  const update = (change) => {
    for (const listener of fake.updated) listener(7, change, { id: 7, url: 'https://app.test/login' });
  };
  // Loading again, with no document requested (a fragment, or the first load's last word): no page change.
  update({ status: 'loading' });
  assert.equal(host.sent.some((m) => m.method?.startsWith('Page.')), false);
  // A form posted back to its own address.
  webRequest('onBeforeRequest', { tabId: 7, requestId: '9', frameId: 0, type: 'main_frame', method: 'POST', url: 'https://app.test/login' });
  update({ status: 'loading' });
  const changes = host.sent.filter((m) => m.method?.startsWith('Page.'));
  assert.deepEqual(changes.map((m) => [m.method, m.params.frame.url]), [['Page.frameNavigated', 'https://app.test/login']]);
  await recorder.stopAll();
});

test('without the debugger a screenshot whose fields could not be covered is skipped, not taken', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  fake.attachError = new Error(REFUSED);
  fake.chrome.scripting.insertCSS = async () => {
    throw new Error('Cannot access contents of the page');
  };
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'capture-mode', 'shot-skipped']);
  assert.match(host.sent[2].reason, /could not hide the typed values/);
  assert.deepEqual(fake.visibleCaptures, []);
  await recorder.stopAll();
});

test('without the debugger the page origin is known from the start, so other origins’ frames are not waited for', async () => {
  const { clock, host, recorder } = await settlingWithoutDebugger();
  await until(() => recorder.sessions.get(7).topOrigin === 'https://app.test');
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  webRequest('onBeforeRequest', { tabId: 7, requestId: '3', frameId: 4, type: 'script', method: 'GET', url: 'https://ads.test/x.js', initiator: 'https://ads.test' });
  webRequest('onSendHeaders', { tabId: 7, requestId: '3', frameId: 4, type: 'script', url: 'https://ads.test/x.js', requestHeaders: [] });
  await until(() => watches().length >= 1);
  recorder.onPageSettle(7, watches().at(-1)[0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled');
  await recorder.stopAll();
});

// --- The replay with settled screenshots and the video -----------------------

test('a stop with a replay, a video and a step waiting: last batch, end screenshot, video, session; then nothing', async () => {
  const video = fakeVideo();
  const { clock, host, recorder } = await settlingRecorder(video);
  const id = host.sent[0].session;
  // The replay recorder ran in the top document, after the step listener.
  assert.deepEqual(scriptKinds(), ['inject', 'replay']);
  assert.deepEqual(recorder.onReplay(7, 0, batch(0)), { recording: true, replay: true });
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', { requestId: 'r1', type: 'Fetch', frameId: 'top' });
  await until(() => watches().length === 1);
  const [[watch]] = watches();
  // The disarm hands back the batch the page had not sent yet.
  fake.scriptResult = (injection) => (injection.func?.name === 'disarmPage' ? [{ frameId: 0, result: batch(1) }] : []);
  video.stopGate = deferred();
  const stopping = recorder.stopAll();
  await until(() => video.calls.some(([call]) => call === 'stop'));
  assert.deepEqual(video.calls.at(-1), ['stop', id, 'stopped']);
  assert.deepEqual(host.types().slice(1), ['shot', 'video-start', 'replay', 'step', 'cdp', 'replay', 'shot']);
  assert.deepEqual(
    host.sent.filter((m) => m.type === 'replay').map((m) => m.seq),
    [0, 1],
  );
  assert.equal(host.sent.at(-1).label, 'end');
  // While the video ends, the step's wait would end, and the page sends a late batch.
  const sent = host.sent.length;
  emit('Network.loadingFinished', { requestId: 'r1' });
  recorder.onPageSettle(7, watch, 'quiet');
  clock.advance(NAVIGATION_CAP_MS);
  assert.deepEqual(recorder.onReplay(7, 0, batch(2)), { recording: false, replay: false });
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(host.sent.length, sent);
  video.stopGate.resolve();
  await stopping;
  assert.equal(host.types().at(-1), 'session-end');
  // After the session-end, nothing more is sent.
  recorder.onReplay(7, 0, batch(3));
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 2 });
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(host.types().at(-1), 'session-end');
  assert.deepEqual(stepShots(host), []);
  assert.equal(clock.pending, 0);
});

test('a new top document gets the step listener, the settle watcher and the replay recorder again', async () => {
  const { recorder } = await settlingRecorder();
  fake.scripts = [];
  emit('Page.frameNavigated', { frame: { id: 'top', url: 'https://app.test/next' } });
  await until(() => scriptKinds().length === 2);
  assert.deepEqual(scriptKinds(), ['inject', 'replay']);
  // The settle watcher goes into the top document only, and ahead of the step listener.
  assert.deepEqual(
    fake.scripts.slice(0, 2).map((script) => [script.files, script.target]),
    [
      [['content/settle.js'], { tabId: 7 }],
      [['content/fields.js', 'content/custom-log.js', 'content/steps.js'], { tabId: 7, allFrames: true }],
    ],
  );
  await recorder.stopAll();
});

test('a closed tab with a replay and a video ends the video, then the session; a late batch is refused', async () => {
  const video = fakeVideo();
  const { host, recorder } = await settlingRecorder(video);
  const id = host.sent[0].session;
  recorder.onReplay(7, 0, batch(0));
  video.stopGate = deferred();
  closeTab(7);
  assert.deepEqual(video.calls.at(-1), ['stop', id, 'its tab was closed']);
  // The page's last batch, or the disarm's, comes while the video ends: the session is over.
  assert.deepEqual(recorder.onReplay(7, 0, batch(1)), { recording: false, replay: false });
  for (let i = 0; i < 20; i += 1) await tick();
  assert.equal(host.types().includes('session-end'), false, 'the last piece of video comes first');
  video.stopGate.resolve();
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(
    host.sent.filter((m) => m.type === 'replay').map((m) => m.seq),
    [0],
  );
  assert.equal(host.types().at(-1), 'session-end');
  assert.equal(host.sent.at(-1).reason, 'target_closed');
});

test('a replay recorder that arms after the page disarm is told to stop at its first batch', async () => {
  const video = fakeVideo();
  const { host, recorder } = await settlingRecorder(video);
  const capturing = deferred();
  fake.shotGate = () => capturing.promise;
  const stopping = recorder.stopAll();
  // The disarm ran; the end screenshot is being taken.
  await until(() => fake.scripts.some((script) => script.func?.name === 'disarmPage'));
  await until(() => fake.calls.filter(([call]) => call === 'Page.captureScreenshot').length === 2);
  // A late injection armed a recorder in the page after the disarm: its
  // batch is still saved, before the session ends, but it is told to stop.
  assert.deepEqual(recorder.onReplay(7, 0, batch(0)), { recording: false, replay: true });
  capturing.resolve();
  await stopping;
  assert.deepEqual(host.types().slice(-3), ['replay', 'shot', 'session-end']);
  assert.equal(host.sent.at(-2).label, 'end');
});

test('a domain enable that fails because Chrome detached the debugger falls back, even before the detach event', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  fake.chrome.debugger.sendCommand = async (target, method) => {
    fake.calls.push([method]);
    if (method === 'Runtime.enable') throw new Error('Detached while handling command.');
    return {};
  };
  await recorder.start(tab());
  assert.deepEqual(host.types(), ['session-start', 'capture-mode', 'shot']);
  assert.equal(recorder.isDebuggerFree(7), true);
  // The detach event that comes after changes nothing.
  cutOff();
  for (let i = 0; i < 10; i += 1) await tick();
  assert.equal(host.types().filter((type) => type === 'capture-mode').length, 1);
  assert.equal(recorder.recording, true);
  await recorder.stopAll();
});

test('a screenshot whose capture fails as the debugger is detached is taken without it, before the detach event', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  await recorder.start(tab());
  fake.shotGate = async () => {
    throw new Error('Debugger is not attached to the tab with id: 7.');
  };
  await recorder.screenshot(recorder.sessions.get(7), 'note');
  fake.shotGate = null;
  assert.equal(host.sent.filter((m) => m.type === 'shot').at(-1).label, 'note');
  assert.equal(fake.visibleCaptures.length, 1);
  await recorder.stopAll();
});

test('without the debugger a new page gets the replay recorder too', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 60_000 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  fake.scripts = [];
  webRequest('onBeforeRequest', { tabId: 7, requestId: '1', frameId: 0, type: 'main_frame', method: 'GET', url: 'https://app.test/next' });
  for (const listener of fake.updated) listener(7, { status: 'loading', url: 'https://app.test/next' }, { id: 7, url: 'https://app.test/next' });
  await until(() => fake.scripts.some((script) => script.files?.some((file) => file.includes('replay'))));
  await recorder.stopAll();
});

test('a page load the debugger saw start before it was cut off still holds the step screenshot until it arrives', async () => {
  const clock = new FakeClock();
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: { clock }, visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  fake.scriptResult = (injection) => (injection.func?.name === 'watchSettle' ? [{ result: true }] : []);
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'top', url: 'https://app.test/' } } };
  await recorder.start(tab());
  recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', { requestId: 'doc', type: 'Document', frameId: 'top', request: { method: 'GET', url: 'https://app.test/next' } });
  await until(() => watches().length === 1);
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  // The old page says it is quiet: the new one is still on its way.
  recorder.onPageSettle(7, watches()[0][0], 'quiet');
  clock.advance(NETWORK_QUIET_MS + 1000);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), []);
  for (const listener of fake.updated) listener(7, { status: 'loading', url: 'https://app.test/next' }, { id: 7 });
  for (const listener of fake.updated) listener(7, { status: 'complete' }, { id: 7, url: 'https://app.test/next' });
  await until(() => watches().length === 2);
  recorder.onPageSettle(7, watches().at(-1)[0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled');
  await recorder.stopAll();
});

test('with the debugger a screenshot whose fields could not be covered in time is skipped, and the host told why', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  recorder.mask.timeoutMs = 10;
  fake.chrome.scripting.insertCSS = () => new Promise(() => {});
  await recorder.screenshot(recorder.sessions.get(7), 'note');
  assert.equal(host.sent.at(-1).type, 'shot-skipped');
  assert.match(host.sent.at(-1).reason, /typed values could not be hidden/);
  fake.chrome.scripting.insertCSS = async () => {};
  await recorder.stopAll();
});

test('a redirect to another extension’s file ends the hop before it, which is recorded, and the step settles', async () => {
  const clock = new FakeClock();
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: { clock } });
  fake.scriptResult = (injection) => (injection.func?.name === 'watchSettle' ? [{ result: true }] : []);
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'top', url: 'https://app.test/' } } };
  await recorder.start(tab());
  recorder.onStep(7, { kind: 'click', element: { tag: 'button' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', { requestId: 'ad', type: 'Script', frameId: 'top', request: { method: 'GET', url: 'https://ads.test/ad.js' } });
  // An ad blocker sends it to its stand-in script.
  emit('Network.requestWillBeSent', {
    requestId: 'ad',
    type: 'Script',
    frameId: 'top',
    request: { method: 'GET', url: 'chrome-extension://blocker/noop.js' },
    redirectResponse: { url: 'https://ads.test/ad.js', status: 307, headers: {} },
  });
  emit('Network.loadingFinished', { requestId: 'ad' });
  const events = host.sent.filter((m) => m.params?.requestId === 'ad').map((m) => m.method);
  assert.deepEqual(events, ['Network.requestWillBeSent', 'Network.responseReceived', 'Network.loadingFinished']);
  assert.equal(host.sent.find((m) => m.method === 'Network.responseReceived').params.response.status, 307);
  await until(() => watches().length === 1);
  recorder.onPageSettle(7, watches()[0][0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.equal(stepShots(host)[0].wait.outcome, 'settled');
  await recorder.stopAll();
});

test('a cut-off past the wait’s cap, with a page on its way, still waits for that page', async () => {
  const clock = new FakeClock();
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: { clock }, visibleTabIntervalMs: 0, reattachDelayMs: 60_000 });
  fake.scriptResult = (injection) => (injection.func?.name === 'watchSettle' ? [{ result: true }] : []);
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'top', url: 'https://app.test/' } } };
  await recorder.start(tab());
  recorder.onStep(7, { kind: 'submit', element: { tag: 'form' }, url: 'https://app.test/', t: 1 });
  emit('Network.requestWillBeSent', { requestId: 'doc', type: 'Document', frameId: 'top', request: { method: 'POST', url: 'https://app.test/next' } });
  await until(() => watches().length === 1);
  recorder.onPageSettle(7, watches()[0][0], 'quiet');
  // Past the cap: only the page on its way holds the screenshot now.
  clock.advance(SETTLE_CAP_MS + 100);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), []);
  fake.attachError = new Error(REFUSED);
  cutOff();
  await until(() => modes(host).length === 1);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(stepShots(host), [], 'not the old page');
  for (const listener of fake.updated) listener(7, { status: 'loading', url: 'https://app.test/next' }, { id: 7 });
  await until(() => stepShots(host).length === 1 || watches().length === 2);
  await recorder.stopAll();
});

test('where the tab is recorded is read at the start, at a page load that changed it, and at a stop', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.pageEnvironment = { viewport: { width: 1280, height: 720 }, screen: { width: 1512, height: 982 }, devicePixelRatio: 2 };
  await recorder.start(tab());
  assert.deepEqual(host.environments.map((m) => m.phase), ['start']);
  const [start] = host.environments;
  assert.equal(start.session, host.sent[0].session);
  assert.deepEqual(start.info.viewport, { width: 1280, height: 720 });
  assert.equal(start.info.url, 'https://app.test/');
  // A page load that changed nothing but the address is not sent again; one that did is.
  fake.tabUrl = 'https://app.test/?q=1';
  emit('Page.loadEventFired', {});
  await new Promise((resolve) => setTimeout(resolve, 10));
  assert.equal(host.environments.length, 1);
  fake.pageEnvironment = { ...fake.pageEnvironment, viewport: { width: 800, height: 600 } };
  emit('Page.loadEventFired', {});
  await until(() => host.environments.length === 2);
  assert.equal(host.environments[1].phase, 'change');
  await recorder.stopAll();
  assert.deepEqual(host.environments.map((m) => m.phase), ['start', 'change', 'end']);
  // The end's reading reaches the host before the session-end.
  assert.deepEqual(host.all.slice(-2).map((m) => m.phase ?? m.type), ['end', 'session-end']);
});

test('a closed tab ends its session at once, without reading where it was', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  closeTab(7);
  assert.equal(host.sent.at(-1).type, 'session-end');
  assert.deepEqual(host.environments.map((m) => m.phase), ['start']);
});

/** The step messages sent, as [kind, url, navigation]. */
const sentSteps = (host) => host.sent.filter((m) => m.type === 'step').map((m) => [m.kind, m.url, m.navigation]);

/** A page change content/steps.js reports in the top document of tab 7. */
const pageChange = (recorder, report) => recorder.onPage(7, { url: 'https://app.test/next', how: 'navigate', document: true, ...report });

test('a page change is a step of its own, sent with its screenshot once the page settled', async () => {
  const { clock, host, recorder } = await settlingRecorder();
  const t = Date.now() + 5;
  pageChange(recorder, { t, url: 'https://app.test/projects/123', key: 'k1' });
  assert.deepEqual(sentSteps(host), [], 'sent when its wait is over, with where a redirect took it');
  await until(() => watches().length === 1);
  pageChange(recorder, { t: t + 200, url: 'https://app.test/projects/123?tab=runs', how: 'replace', document: false, key: 'k1' });
  recorder.onPageSettle(7, watches()[0][0], 'quiet');
  clock.advance(NETWORK_QUIET_MS);
  await until(() => stepShots(host).length === 1);
  assert.deepEqual(sentSteps(host), [['navigate', 'https://app.test/projects/123?tab=runs', 'open']]);
  const step = host.sent.find((m) => m.type === 'step');
  assert.equal(step.t, t);
  assert.deepEqual(step.element, { tag: '', role: '', name: '', testid: '', testidAttr: '', id: '', inputType: '', placeholder: '' });
  assert.deepEqual(stepShots(host)[0].wait, { step: t, ms: NETWORK_QUIET_MS, outcome: 'settled' });
  assert.equal(stepShots(host)[0].label, 'after navigate');
  await recorder.stopAll();
});

test('a top frame not learnt at the start is asked for again at a page-change step', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE });
  fake.commandResults['Page.getFrameTree'] = {};
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  assert.equal(session.topFrame, null);
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'top', url: 'https://app.test/' } } };
  pageChange(recorder, { t: Date.now() + 5 });
  await until(() => session.topFrame === 'top');
  await recorder.stopAll();
});

test('a page change a click caused is no step, nor is the page recording began on', async () => {
  const { host, recorder } = await settlingRecorder();
  pageChange(recorder, { t: Date.now() - 60000, url: 'https://app.test/' });
  const t = Date.now();
  recorder.onStep(7, { kind: 'click', element: { tag: 'a' }, url: 'https://app.test/', t });
  pageChange(recorder, { t: t + 30, url: 'https://app.test/next', how: 'push', document: false });
  // A page script cannot send a page-change step of its own.
  recorder.onStep(7, { kind: 'navigate', url: 'https://app.test/made-up', t: t + 40 });
  await recorder.stopAll();
  assert.deepEqual(sentSteps(host), [['click', 'https://app.test/', undefined]]);
});

test('a stop sends the page-change step still waiting, and the end screenshot shows where it led', async () => {
  const { host, recorder } = await settlingRecorder();
  pageChange(recorder, { t: Date.now() + 5, how: 'back_forward', key: 'k-old' });
  await recorder.stopAll();
  assert.deepEqual(sentSteps(host), [['navigate', 'https://app.test/next', 'back']]);
  assert.deepEqual(shots(host), ['start', 'end']);
  assert.ok(host.types().indexOf('step') < host.types().indexOf('session-end'));
});

/** A top-frame commit in tab 7 (or `tabId`), as chrome.webNavigation reports it. */
const commitIn = (details) => {
  for (const listener of fake.committed) listener({ tabId: 7, frameId: 0, transitionQualifiers: [], ...details });
};

test('a page-change step says how the tab got to the page, from its commit, sent before or after the report', async () => {
  const { host, recorder } = await settlingRecorder();
  const t = Date.now() + 5;
  // Another tab's, and a frame's, say nothing of this page.
  commitIn({ tabId: 8, timeStamp: t + 20, url: 'https://app.test/typed', transitionType: 'link' });
  commitIn({ frameId: 3, timeStamp: t + 20, url: 'https://app.test/typed', transitionType: 'link' });
  commitIn({ timeStamp: t + 20, url: 'https://app.test/typed', transitionType: 'typed', transitionQualifiers: ['from_address_bar'] });
  pageChange(recorder, { t, url: 'https://app.test/typed', key: 'k1' });
  // A commit after the report, while the step waits.
  pageChange(recorder, { t: t + 5000, url: 'https://app.test/linked', key: 'k2' });
  commitIn({ timeStamp: t + 5030, url: 'https://app.test/linked', transitionType: 'link' });
  await recorder.stopAll();
  const steps = host.sent.filter((m) => m.type === 'step').map((m) => [m.url, m.source]);
  assert.deepEqual(steps, [['https://app.test/typed', 'typed'], ['https://app.test/linked', 'link']]);
});

test('a stop\'s title and description go to the host just before each session\'s end, and not without them', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  await recorder.stopAll(undefined, { title: '  Board\nis empty ', description: 'No runs.\nNone at all.' });
  assert.deepEqual(host.types(), ['session-start', 'shot', 'shot', 'details', 'session-end']);
  const details = host.sent[3];
  assert.equal(details.session, host.sent[0].session);
  assert.equal(details.title, 'Board is empty');
  assert.equal(details.description, 'No runs.\nNone at all.');
  // The next recording's stop gives none: nothing is sent, and nothing kept from the last.
  host.sent = [];
  await recorder.start(tab());
  await recorder.stopAll(undefined, { title: '', description: '' });
  assert.deepEqual(host.types(), ['session-start', 'shot', 'shot', 'session-end']);
});

test('without the debugger page changes are steps too, with screenshots of the tab on screen', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { settle: QUICK_SETTLE, reattachDelayMs: 60_000, visibleTabIntervalMs: 0 });
  fake.attachError = new Error(REFUSED);
  await recorder.start(tab());
  pageChange(recorder, { t: Date.now() + 5, how: 'reload', url: 'https://app.test/' });
  await until(() => stepShots(host).length === 1);
  assert.deepEqual(sentSteps(host), [['navigate', 'https://app.test/', 'reload']]);
  assert.ok(fake.calls.some(([call]) => call === 'captureVisibleTab'));
  await recorder.stopAll();
});

test('typing reported as the listener is disarmed reaches the host when the end screenshot fails at once', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  fake.failCommand = 'Page.captureScreenshot';
  fake.chrome.scripting.executeScript = async (injection) => {
    // The listener's step is a message of its own; the disarm answers only
    // once the worker has answered it (see disarmPage), however late it is.
    if (injection.func?.name === 'disarmPage') {
      await new Promise((resolve) => setTimeout(resolve, 20));
      recorder.onStep(7, { kind: 'input', element: { tag: 'div' }, url: 'https://app.test/', value: 'draft' });
    }
    return [];
  };
  await recorder.stopAll();
  assert.deepEqual(host.types(), ['session-start', 'shot', 'step', 'session-end']);
});

test('a start gives up in time when releasing a restarted worker\'s tabs never finishes', async () => {
  fake.storageGate = deferred();
  const host = fakeHost();
  const recorder = new Recorder(host, { startTimeoutMs: 20 });
  await assert.rejects(recorder.start(tab()), /still releasing the tabs/);
  assert.deepEqual(host.sent, []);
  assert.equal(fake.calls.some(([call]) => call === 'attach'), false);
  fake.storageGate.resolve();
});

test('the time spent waiting for the worker to be ready counts towards the start limit', async () => {
  fake.storageGate = deferred();
  fake.attachGate = deferred();
  const host = fakeHost();
  const recorder = new Recorder(host, { startTimeoutMs: 300 });
  const began = Date.now();
  setTimeout(() => fake.storageGate.resolve(), 200);
  await assert.rejects(recorder.start(tab()), /did not answer/);
  // 500 ms if the limit started again after the wait.
  assert.ok(Date.now() - began < 450, `${Date.now() - began} ms`);
  fake.attachGate.resolve();
});

test('an orphaned tab whose detach never answers does not hold up the next start', async () => {
  fake.stored = { 'attached-tab-3': true };
  fake.chrome.debugger.detach = () => new Promise(() => {});
  const host = fakeHost();
  const recorder = new Recorder(host, { scriptTimeoutMs: 20 });
  await recorder.start(tab());
  assert.equal(host.types()[0], 'session-start');
});

test('the session-start of a tab still loading its first page has its pending address', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start({ id: 7, url: '', pendingUrl: 'https://app.test/loading', title: '' });
  assert.equal(host.sent[0].url, 'https://app.test/loading');
});

// Frames on other sites and workers, as child sessions of the tab's.

/** Sends an event as Chrome does, from the tab's session or, with `sessionId`, a child's. */
function emitFrom(sessionId, method, params) {
  const source = sessionId ? { tabId: 7, sessionId } : { tabId: 7 };
  for (const listener of fake.events) listener(source, method, params);
}

/** Chrome attaching to a child target, through the tab's session or `parent`'s. */
function attachChild(sessionId, type, url, { parent = null, waiting = true } = {}) {
  emitFrom(parent, 'Target.attachedToTarget', {
    sessionId,
    targetInfo: { targetId: `T-${sessionId}`, type, url, attached: true },
    waitingForDebugger: waiting,
  });
}

/** The commands sent to the child session `sessionId`, by method. */
const childCommands = (sessionId) => fake.targets.filter(([, id]) => id === sessionId).map(([method]) => method);

/** Waits until `sessionId` was let go on from its start, or let go of. */
async function released(sessionId) {
  await until(() =>
    fake.targets.some(
      ([method, id, params]) =>
        (method === 'Runtime.runIfWaitingForDebugger' && id === sessionId) ||
        (method === 'Target.detachFromTarget' && params?.sessionId === sessionId),
    ),
  );
}

test('the tab asks Chrome to attach to its frames on other sites and its workers, each held at its start', async () => {
  await new Recorder(fakeHost()).start(tab());
  const [, sessionId, params] = fake.targets.find(([method]) => method === 'Target.setAutoAttach');
  assert.equal(sessionId, null, "on the tab's session");
  assert.deepEqual(params, { autoAttach: true, waitForDebuggerOnStart: true, flatten: true });
  const enables = fake.targets.filter(([method]) => method.endsWith('.enable') || method === 'Target.setAutoAttach').map(([m]) => m);
  assert.deepEqual(enables, ['Network.enable', 'Runtime.enable', 'Log.enable', 'Page.enable', 'Target.setAutoAttach'], 'once the domains are on');
});

test("a child's domains are enabled as the tab's, with the same network limits, before it is let go on", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('S1', 'iframe', 'https://pay.test/elements?key=pk_live_x#frag');
  await released('S1');
  assert.deepEqual(childCommands('S1'), ['Target.setAutoAttach', 'Network.enable', 'Runtime.enable', 'Log.enable', 'Runtime.runIfWaitingForDebugger']);
  const network = (id) => fake.targets.find(([method, at]) => method === 'Network.enable' && at === id)[2];
  assert.deepEqual(network('S1'), network(null), 'the same buffer limits');
  assert.deepEqual(fake.targets.find(([m, id]) => m === 'Target.setAutoAttach' && id === 'S1')[2], {
    autoAttach: true,
    waitForDebuggerOnStart: true,
    flatten: true,
  });
  const session = recorder.sessions.get(7);
  assert.deepEqual(session.children.get('S1').tag, { type: 'iframe', origin: 'https://pay.test' }, 'the origin only, never the address');
  await recorder.stopAll();
});

test('a child already running is not resumed, and nothing is sent for it', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  attachChild('S1', 'worker', 'https://app.test/w.js', { waiting: false });
  await until(() => childCommands('S1').includes('Target.setAutoAttach'));
  await tick();
  assert.equal(childCommands('S1').includes('Runtime.runIfWaitingForDebugger'), false);
  await recorder.stopAll();
});

test("a child's requests and console messages are recorded as the tab's, tagged with its kind and origin", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/w.js');
  await released('W1');
  host.sent = [];
  fake.commandResults['Network.getResponseBody'] = { body: '{"token":"x"}', base64Encoded: false };
  emitFrom('W1', 'Network.requestWillBeSent', { requestId: 'w.1', type: 'Fetch', request: { method: 'GET', url: 'https://api.test/x' } });
  emitFrom('W1', 'Network.responseReceived', { requestId: 'w.1', type: 'Fetch', response: { status: 200, mimeType: 'application/json' } });
  emitFrom('W1', 'Network.dataReceived', { requestId: 'w.1', dataLength: 13, encodedDataLength: 0 });
  emitFrom('W1', 'Network.loadingFinished', { requestId: 'w.1', encodedDataLength: 50 });
  emitFrom('W1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'hi' }] });
  emitFrom('W1', 'Log.entryAdded', { entry: { source: 'network', level: 'error', text: 'failed' } });
  emitFrom('W1', 'Runtime.exceptionThrown', { exceptionDetails: { text: 'Uncaught' } });
  // Never a page change of the tab's, nor a made-up body.
  emitFrom('W1', 'Page.frameNavigated', { frame: { id: 'F', url: 'https://app.test/other' } });
  emitFrom('W1', 'Network.responseBody', { requestId: 'w.1', body: 'made up' });
  await until(() => host.sent.some((m) => m.method === 'Network.responseBody'));
  const tag = { type: 'worker', origin: 'https://app.test' };
  assert.deepEqual(
    host.sent.map((m) => [m.method, m.params.stepcastTarget]),
    [
      ['Network.requestWillBeSent', tag],
      ['Network.responseReceived', tag],
      ['Network.loadingFinished', tag],
      ['Runtime.consoleAPICalled', tag],
      ['Log.entryAdded', tag],
      ['Runtime.exceptionThrown', tag],
      ['Network.responseBody', tag],
    ],
  );
  assert.equal(host.sent[2].params.decodedBodyLength, 13);
  assert.deepEqual(
    fake.targets.filter(([m]) => m === 'Network.getResponseBody').map(([, id]) => id),
    ['W1'],
    'the body is read from the session the request came from',
  );
  // The tab's own events carry no tag.
  emitFrom(null, 'Runtime.consoleAPICalled', { type: 'log', args: [] });
  assert.equal('stepcastTarget' in host.sent.at(-1).params, false);
  await recorder.stopAll();
});

test("a child's console objects are asked for in its own session", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  host.sent = [];
  fake.commandResults['Runtime.getProperties'] = { result: [] };
  emitFrom('F1', 'Runtime.consoleAPICalled', {
    type: 'log',
    args: [{ type: 'object', objectId: 'o1', preview: { type: 'object', overflow: true, properties: [] } }],
  });
  await until(() => host.sent.some((m) => m.method === 'Runtime.consoleAPICalled'));
  const asked = fake.targets.filter(([m]) => m === 'Runtime.getProperties').map(([, id]) => id);
  assert.ok(asked.length > 0 && asked.every((id) => id === 'F1'), String(asked));
  assert.deepEqual(host.sent.at(-1).params.stepcastTarget, { type: 'iframe', origin: 'https://widget.test' });
  await recorder.stopAll();
});

test('a child whose domains cannot be enabled is still let go on, and said not recorded', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  fake.failChildCommand = 'Network.enable';
  attachChild('W2', 'worker', 'blob:https://app.test/1234');
  await released('W2');
  await until(() => host.sent.some((m) => m.method === 'Target.notRecorded'));
  const note = host.sent.find((m) => m.method === 'Target.notRecorded');
  assert.deepEqual(note.params.stepcastTarget, { type: 'worker', origin: 'https://app.test' });
  assert.match(note.params.reason, /Network: Network.enable failed in the child/);
  assert.deepEqual(childCommands('W2').slice(-1), ['Runtime.runIfWaitingForDebugger']);
  // A second worker alike, failing alike, is not said again.
  attachChild('W3', 'worker', 'blob:https://app.test/5678');
  await released('W3');
  await tick();
  assert.equal(host.sent.filter((m) => m.method === 'Target.notRecorded').length, 1);
  await recorder.stopAll();
});

test('a child that cannot be let go on from its start is let go of', async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  fake.failChildCommand = 'Runtime.runIfWaitingForDebugger';
  attachChild('F2', 'iframe', 'https://widget.test/');
  await until(() => fake.targets.some(([m, id, p]) => m === 'Target.detachFromTarget' && id === null && p.sessionId === 'F2'));
  await recorder.stopAll();
});

test('a target of a kind not recorded is let go on and let go of, and its events are not recorded', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('P1', 'page', 'https://app.test/prerender');
  await released('P1');
  await until(() => fake.targets.some(([m, , p]) => m === 'Target.detachFromTarget' && p.sessionId === 'P1'));
  assert.deepEqual(childCommands('P1'), ['Runtime.runIfWaitingForDebugger']);
  host.sent = [];
  emitFrom('P1', 'Runtime.consoleAPICalled', { type: 'log', args: [] });
  assert.deepEqual(host.sent, []);
  await recorder.stopAll();
});

test('a nested child is attached through its parent, and goes when its parent does', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  attachChild('W1', 'worker', 'https://widget.test/w.js', { parent: 'F1' });
  await released('W1');
  const session = recorder.sessions.get(7);
  assert.equal(session.children.get('W1').parent, 'F1');
  emitFrom('W1', 'Network.requestWillBeSent', { requestId: 'n.1', type: 'Fetch', request: { url: 'https://widget.test/x' } });
  assert.equal(session.childRequests.get('n.1')?.sessionId, 'W1');
  emitFrom(null, 'Target.detachedFromTarget', { sessionId: 'F1', targetId: 'T-F1' });
  assert.equal(session.children.size, 0, 'its worker went with it');
  assert.equal(session.childRequests.size, 0);
  host.sent = [];
  emitFrom('W1', 'Runtime.consoleAPICalled', { type: 'log', args: [] });
  assert.deepEqual(host.sent, [], 'events after the end are dropped');
  await recorder.stopAll();
});

test("a step's screenshot waits for the page's own worker, not a frame on another site", async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  session.topOrigin = 'https://app.test';
  const started = [];
  const settler = session.settler;
  const original = settler.requestStarted.bind(settler);
  settler.requestStarted = (id, options) => {
    started.push([id, options.foreign]);
    return original(id, options);
  };
  attachChild('W1', 'worker', 'https://app.test/w.js');
  attachChild('W2', 'worker', 'https://cdn.test/w.js');
  attachChild('F1', 'iframe', 'https://widget.test/');
  await Promise.all(['W1', 'W2', 'F1'].map(released));
  for (const id of ['W1', 'W2', 'F1']) emitFrom(id, 'Network.requestWillBeSent', { requestId: `${id}.r`, type: 'Fetch', request: { url: 'https://api.test/' } });
  assert.deepEqual(started, [
    ['W1.r', false],
    ['W2.r', true],
    ['F1.r', true],
  ]);
  await recorder.stopAll();
});

test('frames and workers past their caps are let go of and said not recorded, and workers never crowd out frames', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const workers = CHILD_CAPS.worker;
  for (let n = 0; n <= workers; n += 1) attachChild(`W${n}`, 'worker', 'https://app.test/pool.js');
  await released(`W${workers}`);
  const frames = CHILD_CAPS.iframe;
  for (let n = 0; n <= frames; n += 1) attachChild(`C${n}`, 'iframe', `https://ad${n}.test/`);
  await released(`C${frames}`);
  await until(() => host.sent.filter((m) => m.method === 'Target.notRecorded').length === 2);
  const session = recorder.sessions.get(7);
  assert.equal(recorder.childrenOfType(session, 'worker'), workers);
  assert.equal(recorder.childrenOfType(session, 'iframe'), frames);
  assert.deepEqual(
    host.sent.filter((m) => m.method === 'Target.notRecorded').map((m) => [m.params.stepcastTarget, m.params.reason]),
    [
      [{ type: 'worker', origin: 'https://app.test' }, `the page had ${workers} workers recorded already, so its requests were not recorded, nor its console messages and errors but for those Chrome copied into its page`],
      [{ type: 'iframe', origin: `https://ad${frames}.test` }, `the page had ${frames} frames on other sites recorded already, so its requests were not recorded, nor its console messages and errors but for those Chrome copied into its page`],
    ],
  );
  await recorder.stopAll();
});

test('where Chrome takes no child sessions, the recording says frames and workers are not recorded', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { childSessions: false });
  recorder.chromeMajor = 120;
  await recorder.start(tab());
  assert.equal(fake.targets.some(([m]) => m === 'Target.setAutoAttach'), false);
  assert.deepEqual(host.types().slice(0, 3), ['session-start', 'shot', 'cdp'], 'once the start screenshot is taken');
  const note = host.sent[2];
  assert.equal(note.method, 'Target.notRecorded');
  assert.equal(note.params.stepcastTarget, undefined);
  assert.equal(note.params.reason, 'Chrome 120 does not let extensions follow them (Chrome 125 does)');
  await recorder.stopAll();
});

test('a refused auto-attach does not fail the start, and is said', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  fake.failCommand = 'Target.setAutoAttach';
  await recorder.start(tab());
  assert.equal(recorder.recording, true);
  assert.equal(host.sent.find((m) => m.method === 'Target.notRecorded').params.reason, 'Chrome refused to follow them (Target.setAutoAttach failed)');
  await recorder.stopAll();
});

test("a child session's detach leaves the tab's debugger, and the tab's detach forgets the children", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  attachChild('F2', 'iframe', 'https://other.test/');
  await Promise.all([released('F1'), released('F2')]);
  for (const listener of fake.detaches) listener({ tabId: 7, sessionId: 'F1' }, 'target_closed');
  const session = recorder.sessions.get(7);
  assert.equal(session.debugger, 'attached');
  assert.deepEqual([...session.children.keys()], ['F2']);
  assert.ok(fake.stored['attached-tab-7'], 'still noted as attached');
  for (const listener of fake.detaches) listener({ tabId: 7 }, 'target_closed');
  assert.equal(session.children.size, 0);
  await recorder.stopAll();
});

test('the children are asked for again when the debugger is attached again', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { reattachDelayMs: 0 });
  await recorder.start(tab());
  const autoAttaches = () => fake.targets.filter(([m, id]) => m === 'Target.setAutoAttach' && id === null).length;
  assert.equal(autoAttaches(), 1);
  for (const listener of fake.detaches) listener({ tabId: 7 }, 'target_closed');
  await until(() => recorder.sessions.get(7)?.debugger === 'attached');
  assert.equal(autoAttaches(), 2);
  await recorder.stopAll();
});

test("Chrome's major version is read from its user agent", () => {
  assert.equal(chromeMajor('Mozilla/5.0 (Macintosh) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36'), 146);
  assert.equal(chromeMajor('Node.js/22'), null);
  assert.equal(chromeMajor(undefined), null);
});

test("Chrome's copies of a recorded worker's console in the page's Log are left out; those of a worker not recorded stay", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/w.js');
  await released('W1');
  host.sent = [];
  const copy = (workerId) => ({ entry: { source: 'worker', level: 'info', text: 'password hunter2', workerId } });
  emitFrom(null, 'Log.entryAdded', copy('T-W1'));
  // One of a worker that is not recorded is all there is of its line.
  emitFrom(null, 'Log.entryAdded', copy('T-OTHER'));
  emitFrom(null, 'Log.entryAdded', { entry: { source: 'javascript', level: 'error', text: 'boom' } });
  assert.deepEqual(host.sent.map((m) => m.params.entry.text), ['password hunter2', 'boom']);
  await recorder.stopAll();
  // Where Chrome follows no child, the copy is all there is of a worker's console, as before.
  const old = fakeHost();
  const without = new Recorder(old, { childSessions: false });
  await without.start(tab());
  old.sent = [];
  emitFrom(null, 'Log.entryAdded', copy('T-W1'));
  assert.deepEqual(old.sent.map((m) => m.params.entry.text), ['password hunter2']);
  await without.stopAll();
});

test("shared workers of the page's origin and its frames' are said not recorded, at the start, after a load and at the end", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  let targets = [{ type: 'page', tabId: 7, id: 'FRAME-7' }];
  fake.chrome.debugger.getTargets = async () => targets;
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'FRAME-7', url: 'https://app.test/' } } };
  await recorder.start(tab());
  const notes = () => host.sent.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params);
  await tick();
  assert.deepEqual(notes(), []);
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  targets = [
    ...targets,
    { type: 'worker', id: 'SW', title: 'Service Worker https://app.test/sw.js', url: 'https://app.test/sw.js' },
    { type: 'worker', id: 'EXT', title: 'Service Worker chrome-extension://x/bg.js', url: 'chrome-extension://x/bg.js' },
    { type: 'worker', id: 'SH1', title: '', url: 'https://app.test/shared.js' },
    { type: 'worker', id: 'SH3', title: 'chat', url: 'https://elsewhere.test/shared.js' },
  ];
  emitFrom(null, 'Page.loadEventFired', {});
  await until(() => notes().length === 1);
  assert.deepEqual(notes(), [{ stepcastTarget: { type: 'shared_worker', origin: 'https://app.test' }, reason: SHARED_NOT_RECORDED }]);
  targets.push({ type: 'worker', id: 'SH2', title: '', url: 'https://widget.test/s.js' });
  await recorder.stopAll();
  assert.deepEqual(
    notes().map((note) => note.stepcastTarget.origin),
    ['https://app.test', 'https://widget.test'],
    "the frame's, found at the end, and never one of another site",
  );
  assert.equal(host.sent.at(-1).type, 'session-end');
});

test('a service worker, which other tabs share, is let go on, let go of and said not recorded', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  let targets = [{ type: 'page', tabId: 7, id: 'FRAME-7' }];
  fake.chrome.debugger.getTargets = async () => targets;
  fake.commandResults['Page.getFrameTree'] = { frameTree: { frame: { id: 'FRAME-7', url: 'https://app.test/' } } };
  await recorder.start(tab());
  attachChild('SW', 'service_worker', 'https://app.test/sw.js');
  await until(() => fake.targets.some(([m, id, p]) => m === 'Target.detachFromTarget' && id === null && p.sessionId === 'SW'));
  assert.deepEqual(childCommands('SW'), ['Runtime.runIfWaitingForDebugger'], 'no domain is enabled in it');
  assert.equal(recorder.sessions.get(7).children.size, 0);
  host.sent = [];
  emitFrom('SW', 'Network.requestWillBeSent', { requestId: 'other-tab', type: 'Fetch', request: { url: 'https://app.test/api' } });
  assert.deepEqual(host.sent, [], "another tab's request through it is not recorded");
  // Listed among the browser's targets too, under its id, it is not said again as a shared worker.
  targets = [...targets, { type: 'worker', id: 'T-SW', title: '', url: 'https://app.test/sw.js' }];
  await recorder.stopAll();
  const notes = host.all.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params);
  assert.deepEqual(notes, [{ stepcastTarget: { type: 'service_worker', origin: 'https://app.test' }, reason: SHARED_NOT_RECORDED }]);
});

test("Chrome's copies of a recorded worker's console in its frame's Log are left out; a worker not followed keeps them", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  attachChild('W1', 'worker', 'https://widget.test/w.js', { parent: 'F1' });
  host.sent = [];
  const copy = (workerId) => ({ entry: { source: 'worker', level: 'info', text: 'password hunter2', workerId } });
  emitFrom('F1', 'Log.entryAdded', copy('T-W1'));
  await released('W1');
  emitFrom('F1', 'Log.entryAdded', copy('T-W1'));
  emitFrom('F1', 'Log.entryAdded', { ...copy('T-NEVER-ATTACHED'), entry: { ...copy('T-NEVER-ATTACHED').entry, text: 'not followed' } });
  emitFrom('F1', 'Log.entryAdded', { entry: { source: 'network', level: 'error', text: 'net::ERR_FAILED' } });
  assert.deepEqual(host.sent.map((m) => m.params.entry.text), ['not followed', 'net::ERR_FAILED'], "only the recorded worker's copies are left out");
  await recorder.stopAll();
});

test("a worker whose Runtime domain could not be enabled is said not recorded, and its copies are kept: all there is of its console", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  fake.failChildCommand = 'Runtime.enable';
  attachChild('W1', 'worker', 'https://app.test/w.js');
  await released('W1');
  await until(() => recorder.sessions.get(7).children.get('W1').console === false);
  host.sent = [];
  emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: 'password hunter2', workerId: 'T-W1' } });
  assert.deepEqual(host.sent.map((m) => m.params.entry.text), ['password hunter2']);
  const notes = host.all.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params);
  assert.equal(notes.length, 1);
  assert.match(notes[0].reason, /Runtime: Runtime.enable failed in the child/);
  await recorder.stopAll();
});

test("a frame whose workers Chrome refuses to follow says so, and their copies are kept", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const sendCommand = fake.chrome.debugger.sendCommand;
  fake.chrome.debugger.sendCommand = async (target, method, params) => {
    if (target.sessionId === 'F1' && method === 'Target.setAutoAttach') throw new Error('Not allowed');
    return sendCommand(target, method, params);
  };
  attachChild('F1', 'iframe', 'https://widget.test/frame');
  await released('F1');
  await until(() => host.sent.some((m) => m.method === 'Target.notRecorded'));
  const note = host.sent.find((m) => m.method === 'Target.notRecorded').params;
  assert.deepEqual(note.stepcastTarget, { type: 'worker', origin: 'https://widget.test' });
  assert.equal(note.reason, 'Chrome refused to follow the workers of the frame that started it (Not allowed)');
  host.sent = [];
  emitFrom('F1', 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: 'password hunter2', workerId: 'T-W9' } });
  assert.deepEqual(host.sent.map((m) => m.params.entry.text), ['password hunter2']);
  await recorder.stopAll();
});

test("a child whose resume does not come in time is let go of, forgotten and said not recorded", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host, { childResumeTimeoutMs: 20 });
  await recorder.start(tab());
  fake.commandGates['Runtime.runIfWaitingForDebugger'] = deferred();
  attachChild('W1', 'worker', 'https://app.test/w.js');
  await until(() => fake.targets.some(([m, id, p]) => m === 'Target.detachFromTarget' && id === null && p.sessionId === 'W1'));
  assert.equal(recorder.sessions.get(7).children.has('W1'), false);
  assert.deepEqual(host.sent.filter((m) => m.method === 'Target.notRecorded').map((m) => [m.params.stepcastTarget, m.params.reason]), [
    [{ type: 'worker', origin: 'https://app.test' }, NOT_STARTED],
  ]);
  host.sent = [];
  emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: 'password hunter2', workerId: 'T-W1' } });
  assert.deepEqual(host.sent.map((m) => m.params.entry.text), ['password hunter2'], 'its copies are all there is of its console');
  fake.commandGates['Runtime.runIfWaitingForDebugger'].resolve();
  await recorder.stopAll();
});

test("a child's commands are sent together, and one whose resume does not come is let go of", async () => {
  const recorder = new Recorder(fakeHost(), { childResumeTimeoutMs: 20 });
  await recorder.start(tab());
  fake.commandGates['Network.enable'] = deferred();
  fake.commandGates['Runtime.runIfWaitingForDebugger'] = deferred();
  attachChild('F1', 'iframe', 'https://widget.test/');
  await tick();
  assert.deepEqual(childCommands('F1'), ['Target.setAutoAttach', 'Network.enable', 'Runtime.enable', 'Log.enable', 'Runtime.runIfWaitingForDebugger'], 'not one after the other');
  await until(() => fake.targets.some(([m, id, p]) => m === 'Target.detachFromTarget' && id === null && p.sessionId === 'F1'));
  fake.commandGates['Network.enable'].resolve();
  fake.commandGates['Runtime.runIfWaitingForDebugger'].resolve();
  await recorder.stopAll();
});

test("a child's requests past its rate are left out whole, and said once", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://ads.test/');
  await released('F1');
  host.sent = [];
  // Over its budget, but not so far that it is let go of (see the test of that).
  for (let n = 0; n < 30; n += 1) {
    emitFrom('F1', 'Network.requestWillBeSent', { requestId: `p${n}`, type: 'Image', request: { method: 'GET', url: `https://ads.test/p?${n}` } });
  }
  for (let n = 0; n < 30; n += 1) emitFrom('F1', 'Network.loadingFinished', { requestId: `p${n}` });
  const sent = (method) => host.sent.filter((m) => m.method === method).map((m) => m.params.requestId);
  const admitted = sent('Network.requestWillBeSent');
  assert.ok(admitted.length > 0 && admitted.length < 20, `${admitted.length} of 30`);
  assert.deepEqual(sent('Network.loadingFinished'), admitted, 'a request left out has none of its events sent');
  const notes = host.sent.filter((m) => m.method === 'Target.notRecorded');
  assert.deepEqual(notes.map((m) => m.params.reason), [THROTTLED]);
  assert.equal(recorder.sessions.get(7).childDropped, 30 - admitted.length);
  assert.equal(recorder.sessions.get(7).children.has('F1'), true);
  // The page's own requests are never limited.
  for (let n = 0; n < 50; n += 1) emitFrom(null, 'Network.requestWillBeSent', { requestId: `top${n}`, type: 'Fetch', request: { url: 'https://app.test/' } });
  assert.equal(host.sent.filter((m) => m.params.requestId?.startsWith('top')).length, 50);
  await recorder.stopAll();
});

test("a console line a child repeats within a second is sent once, and the folding said once", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://ads.test/');
  await released('F1');
  host.sent = [];
  const line = (n) => ({ type: 'log', args: [{ type: 'string', value: '[adsdk] slot' }, { type: 'number', value: 3 }, { type: 'object', className: 'Object', objectId: `o${n}` }] });
  for (let n = 0; n < 5; n += 1) emitFrom('F1', 'Runtime.consoleAPICalled', line(n));
  emitFrom('F1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'another line' }] });
  await until(() => host.sent.filter((m) => m.method === 'Runtime.consoleAPICalled').length === 2);
  assert.deepEqual(
    host.sent.filter((m) => m.method === 'Runtime.consoleAPICalled').map((m) => m.params.args[0].value),
    ['[adsdk] slot', 'another line'],
  );
  assert.deepEqual(host.sent.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params.reason), [FOLDED]);
  await recorder.stopAll();
});

test("a child's bodies are read apart from the page's: one at a time, from their own budget, and none of its pixels", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://ads.test/');
  await released('F1');
  const session = recorder.sessions.get(7);
  const pageBudget = session.bodies.budget;
  fake.commandResults['Network.getResponseBody'] = { body: '{"bid":1}', base64Encoded: false };
  const request = (id, type, mimeType) => {
    emitFrom('F1', 'Network.requestWillBeSent', { requestId: id, type, request: { method: 'GET', url: `https://ads.test/${id}` } });
    emitFrom('F1', 'Network.responseReceived', { requestId: id, type, response: { status: 200, mimeType } });
    emitFrom('F1', 'Network.loadingFinished', { requestId: id });
  };
  request('pixel', 'Image', 'image/gif');
  request('bid', 'Fetch', 'application/json');
  await until(() => host.sent.some((m) => m.method === 'Network.responseBody'));
  assert.deepEqual(host.sent.filter((m) => m.method === 'Network.responseBody').map((m) => m.params.requestId), ['bid']);
  assert.equal(session.bodies.budget, pageBudget, "the page's budget is untouched");
  assert.ok(session.childBodies.budget < session.childBodies.limits.budgetUnits);
  assert.equal(session.childBodies.limits.maxInFlight, 1);
  await recorder.stopAll();
});

test('a stop lets go of the children and takes none of their events, and one attached after the end is let go on', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  const stopping = recorder.stopAll();
  const off = fake.targets.filter(([m, , p]) => m === 'Target.setAutoAttach' && p.autoAttach === false).map(([, id]) => id);
  assert.deepEqual(off, [null, 'F1'], 'on the tab and on each child');
  emitFrom('F1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'late' }] });
  await stopping;
  assert.equal(host.all.some((m) => m.params?.args?.[0]?.value === 'late'), false);
  attachChild('F2', 'iframe', 'https://widget.test/');
  await released('F2');
  assert.deepEqual(childCommands('F2'), ['Runtime.runIfWaitingForDebugger']);
});

test("what a child logged before it was followed, which Chrome sends again, is left out, and so are worker copies once the stop began", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  host.sent = [];
  const since = recorder.sessions.get(7).children.get('F1').since;
  emitFrom('F1', 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: 'password hunter2', timestamp: since - 5000, workerId: 'T-OLD' } });
  emitFrom('F1', 'Runtime.consoleAPICalled', { type: 'log', timestamp: since - 10, args: [{ type: 'string', value: 'before' }] });
  emitFrom('F1', 'Runtime.consoleAPICalled', { type: 'log', timestamp: since + 10, args: [{ type: 'string', value: 'after' }] });
  await until(() => host.sent.length === 1);
  assert.deepEqual(host.sent.map((m) => m.params.args?.[0]?.value), ['after']);
  const stopping = recorder.stopAll();
  emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: 'password hunter2', workerId: 'T-W' } });
  await stopping;
  assert.equal(host.all.some((m) => m.params?.entry?.text === 'password hunter2'), false);
});

test("a failed request a child's budget left out is kept as a stub of its start and its end", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('PAY', 'iframe', 'https://pay.test/');
  await released('PAY');
  host.sent = [];
  for (let n = 0; n < 32; n += 1) {
    const id = `card${n}`;
    emitFrom('PAY', 'Network.requestWillBeSent', { requestId: id, type: 'Fetch', request: { method: 'POST', url: 'https://pay.test/charge' } });
    emitFrom('PAY', 'Network.responseReceived', { requestId: id, type: 'Fetch', response: { status: 402, mimeType: 'application/json' } });
    emitFrom('PAY', 'Network.loadingFinished', { requestId: id });
  }
  // And one that never got an answer, and one that succeeded.
  emitFrom('PAY', 'Network.requestWillBeSent', { requestId: 'cut', type: 'Fetch', request: { method: 'GET', url: 'https://pay.test/x' } });
  emitFrom('PAY', 'Network.loadingFailed', { requestId: 'cut', errorText: 'net::ERR_FAILED' });
  emitFrom('PAY', 'Network.requestWillBeSent', { requestId: 'ok', type: 'Fetch', request: { method: 'GET', url: 'https://pay.test/y' } });
  emitFrom('PAY', 'Network.responseReceived', { requestId: 'ok', type: 'Fetch', response: { status: 200 } });
  emitFrom('PAY', 'Network.loadingFinished', { requestId: 'ok' });
  const ended = (id) => host.sent.some((m) => m.params.requestId === id && (m.method === 'Network.loadingFinished' || m.method === 'Network.loadingFailed'));
  const started = (id) => host.sent.some((m) => m.params.requestId === id && m.method === 'Network.requestWillBeSent');
  assert.equal(Array.from({ length: 32 }, (_, n) => `card${n}`).filter((id) => started(id) && ended(id)).length, 32, 'every declined card');
  assert.ok(started('cut') && ended('cut'));
  assert.equal(started('ok'), false, 'a successful one past the budget is left out');
  await recorder.stopAll();
});

test("one chatty frame takes neither another frame's share nor its own requests' budget", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('LOUD', 'iframe', 'https://ads.test/');
  attachChild('QUIET', 'iframe', 'https://widget.test/');
  await Promise.all([released('LOUD'), released('QUIET')]);
  host.sent = [];
  for (let n = 0; n < 500; n += 1) emitFrom('LOUD', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `line ${n}` }] });
  emitFrom('LOUD', 'Network.requestWillBeSent', { requestId: 'loud-req', type: 'Fetch', request: { url: 'https://ads.test/bid' } });
  for (let n = 0; n < 5; n += 1) emitFrom('QUIET', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `quiet ${n}` }] });
  await until(() => host.sent.filter((m) => m.params.args?.[0]?.value?.startsWith('quiet')).length === 5);
  assert.ok(host.sent.some((m) => m.params.requestId === 'loud-req'), 'its console took nothing of its requests');
  assert.ok(host.sent.filter((m) => m.params.args?.[0]?.value?.startsWith('line')).length < 50);
  await recorder.stopAll();
});

test('a child whose console stays over its budget has its Runtime and Log turned off, and is said so', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/hot.js');
  await released('W1');
  const child = recorder.sessions.get(7).children.get('W1');
  child.limits.hot.console.seconds = 3;
  child.limits.hot.console.start = Date.now();
  for (let n = 0; n < 200; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `hot ${n}` }] });
  assert.deepEqual(childCommands('W1').filter((m) => m.endsWith('.disable')), ['Runtime.disable', 'Log.disable']);
  assert.equal(child.console, 'off');
  const reasons = host.sent.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params.reason);
  assert.deepEqual(reasons, [THROTTLED, QUIETED]);
  host.sent = [];
  emitFrom('W1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'late' }] });
  emitFrom('W1', 'Network.requestWillBeSent', { requestId: 'still', type: 'Fetch', request: { url: 'https://app.test/' } });
  assert.deepEqual(host.sent.map((m) => m.method), ['Network.requestWillBeSent'], 'its requests are still recorded');
  await recorder.stopAll();
});

test('a child whose requests stay over their budget is let go of, and said so', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://ads.test/');
  await released('F1');
  const child = recorder.sessions.get(7).children.get('F1');
  child.limits.hot.request.seconds = 3;
  child.limits.hot.request.start = Date.now();
  for (let n = 0; n < 50; n += 1) emitFrom('F1', 'Network.requestWillBeSent', { requestId: `px${n}`, type: 'Image', request: { url: 'https://ads.test/px' } });
  assert.equal(recorder.sessions.get(7).children.has('F1'), false);
  assert.ok(fake.targets.some(([m, id, p]) => m === 'Target.detachFromTarget' && id === null && p.sessionId === 'F1'));
  assert.ok(host.sent.some((m) => m.method === 'Target.notRecorded' && m.params.reason === LET_GO_HOT));
  await recorder.stopAll();
});

test("a worker's ExtraInfo events on the tab's session go with its request: tagged, left out, or held until it starts", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/w.js');
  await released('W1');
  host.sent = [];
  // Seen start first: tagged.
  emitFrom('W1', 'Network.requestWillBeSent', { requestId: 'w.1', type: 'Fetch', request: { url: 'https://app.test/a' } });
  emitFrom(null, 'Network.responseReceivedExtraInfo', { requestId: 'w.1', headers: {} });
  // Came first: held until it starts, then tagged.
  emitFrom(null, 'Network.requestWillBeSentExtraInfo', { requestId: 'w.2', headers: {} });
  assert.equal(host.sent.some((m) => m.params.requestId === 'w.2'), false, 'held');
  emitFrom('W1', 'Network.requestWillBeSent', { requestId: 'w.2', type: 'Fetch', request: { url: 'https://app.test/b' } });
  // The page's own: as before.
  emitFrom(null, 'Network.requestWillBeSent', { requestId: 'top.1', type: 'Fetch', request: { url: 'https://app.test/c' } });
  emitFrom(null, 'Network.responseReceivedExtraInfo', { requestId: 'top.1', headers: {} });
  const extra = host.sent.filter((m) => m.method.endsWith('ExtraInfo')).map((m) => [m.params.requestId, m.params.stepcastTarget?.type ?? 'top']);
  assert.deepEqual(extra, [
    ['w.1', 'worker'],
    ['w.2', 'worker'],
    ['top.1', 'top'],
  ]);
  // One of a request the worker's budget left out is left out too.
  const child = recorder.sessions.get(7).children.get('W1');
  child.limits.request.tokens = 0;
  child.limits.request.rate = 0;
  emitFrom(null, 'Network.requestWillBeSentExtraInfo', { requestId: 'w.3', headers: {} });
  emitFrom('W1', 'Network.requestWillBeSent', { requestId: 'w.3', type: 'Fetch', request: { url: 'https://app.test/d' } });
  emitFrom(null, 'Network.responseReceivedExtraInfo', { requestId: 'w.3', headers: {} });
  await recorder.stopAll();
  assert.equal(host.all.some((m) => m.params?.requestId === 'w.3'), false);
});

test('notices past the cap are counted, and the count said at the end', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  for (let n = 0; n < 60; n += 1) recorder.notRecorded(session, { tag: { type: 'iframe', origin: `https://ad${n}.test` } }, 'a reason');
  await recorder.stopAll();
  const notes = host.all.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params);
  assert.equal(notes.length, 51);
  assert.equal(notes.at(-1).reason, '10 more notices of frames and workers not recorded in full were left out, past 50');
});

test("a frame that loads another origin's page is said of again", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://a.test/');
  await released('F1');
  const line = (n) => ({ type: 'log', args: [{ type: 'string', value: 'same' }], n });
  emitFrom('F1', 'Runtime.consoleAPICalled', line(1));
  emitFrom('F1', 'Runtime.consoleAPICalled', line(2));
  emitFrom(null, 'Target.targetInfoChanged', { targetInfo: { targetId: 'T-F1', type: 'iframe', url: 'https://b.test/' } });
  emitFrom('F1', 'Runtime.consoleAPICalled', line(3));
  await until(() => host.sent.filter((m) => m.method === 'Target.notRecorded').length === 2);
  assert.deepEqual(
    host.sent.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params.stepcastTarget.origin),
    ['https://a.test', 'https://b.test'],
  );
  await recorder.stopAll();
});

test("a child let go of is not waited on for a resume that does not come", async () => {
  const recorder = new Recorder(fakeHost(), { childResumeTimeoutMs: 20 });
  await recorder.start(tab());
  fake.commandGates['Runtime.runIfWaitingForDebugger'] = deferred();
  attachChild('P1', 'page', 'https://app.test/prerender');
  await until(() => fake.targets.some(([m, , p]) => m === 'Target.detachFromTarget' && p.sessionId === 'P1'));
  fake.commandGates['Runtime.runIfWaitingForDebugger'].resolve();
  await recorder.stopAll();
});

test("a child's console objects wait in an order of their own, never holding up the page's", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  fake.commandGates['Runtime.getProperties'] = deferred();
  host.sent = [];
  emitFrom('F1', 'Runtime.consoleAPICalled', {
    type: 'log',
    args: [{ type: 'object', objectId: 'o1', preview: { type: 'object', overflow: true, properties: [] } }],
  });
  emitFrom(null, 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'page' }] });
  assert.deepEqual(host.sent.map((m) => m.params.args[0].value), ['page'], "the page's is sent at once");
  fake.commandGates['Runtime.getProperties'].resolve();
  await recorder.stopAll();
});

test('a child repeating one console line without end is stopped at the source too', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/hot.js');
  await released('W1');
  const child = recorder.sessions.get(7).children.get('W1');
  child.limits.hot.console.seconds = 3;
  child.limits.hot.console.start = Date.now();
  for (let n = 0; n < 50; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'same' }] });
  assert.equal(child.console, 'off');
  assert.deepEqual(childCommands('W1').filter((m) => m.endsWith('.disable')), ['Runtime.disable', 'Log.disable']);
  await recorder.stopAll();
});

test('a worker logging many times its budget is stopped at the source within its first second', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/hot.js');
  await released('W1');
  for (let n = 0; n < 150; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `hot ${n}` }] });
  assert.equal(recorder.sessions.get(7).children.get('W1').console, 'off');
  assert.deepEqual(childCommands('W1').filter((m) => m.endsWith('.disable')), ['Runtime.disable', 'Log.disable']);
  await recorder.stopAll();
});

test("a copy of a worker's line from before its own console was recorded is kept; one after, left out", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/w.js');
  await released('W1');
  const since = recorder.sessions.get(7).children.get('W1').since;
  recorder.sessions.get(7).startedAt = since - 1000;
  host.sent = [];
  const copy = (text, timestamp) => ({ entry: { source: 'worker', level: 'info', text, timestamp, workerId: 'T-W1' } });
  emitFrom(null, 'Log.entryAdded', copy('before it was followed', since - 500));
  emitFrom(null, 'Log.entryAdded', copy('after', since + 500));
  assert.deepEqual(host.sent.map((m) => m.params.entry.text), ['before it was followed']);
  await recorder.stopAll();
});

test("copies of a quieted worker's console are kept within a small budget, and its errors always", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/hot.js');
  await released('W1');
  for (let n = 0; n < 150; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `hot ${n}` }] });
  assert.equal(recorder.sessions.get(7).children.get('W1').console, 'off');
  host.sent = [];
  for (let n = 0; n < 50; n += 1) emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: `copy ${n}`, workerId: 'T-W1' } });
  emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'error', text: 'Uncaught Error: boom', workerId: 'T-W1' } });
  const texts = host.sent.map((m) => m.params.entry.text);
  assert.ok(texts.length > 1 && texts.length <= 12, String(texts.length));
  assert.equal(texts.at(-1), 'Uncaught Error: boom');
  await recorder.stopAll();
});

test("a child's errors and exceptions are kept beyond its console budget", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://pay.test/');
  await released('F1');
  for (let n = 0; n < 45; n += 1) emitFrom('F1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `line ${n}` }] });
  host.sent = [];
  emitFrom('F1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'over' }] });
  emitFrom('F1', 'Runtime.consoleAPICalled', { type: 'error', args: [{ type: 'string', value: 'card declined' }] });
  emitFrom('F1', 'Runtime.exceptionThrown', { exceptionDetails: { text: 'Uncaught', exception: { description: 'Error: payment failed' } } });
  await until(() => host.sent.filter((m) => m.method !== 'Target.notRecorded').length === 2);
  assert.deepEqual(host.sent.filter((m) => m.method !== 'Target.notRecorded').map((m) => m.method), ['Runtime.consoleAPICalled', 'Runtime.exceptionThrown']);
  await recorder.stopAll();
});

test("a burst of requests within one second never lets a child go; the page's own worker is never let go of", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  session.topOrigin = 'https://app.test';
  attachChild('F1', 'iframe', 'https://pay.test/');
  attachChild('W1', 'worker', 'https://app.test/w.js');
  await Promise.all([released('F1'), released('W1')]);
  for (let n = 0; n < 40; n += 1) emitFrom('F1', 'Network.requestWillBeSent', { requestId: `b${n}`, type: 'Fetch', request: { url: 'https://pay.test/x' } });
  assert.equal(session.children.has('F1'), true, 'a one-second burst');
  const worker = session.children.get('W1');
  worker.limits.hot.request.seconds = 3;
  worker.limits.hot.request.start = Date.now();
  for (let n = 0; n < 40; n += 1) emitFrom('W1', 'Network.requestWillBeSent', { requestId: `w${n}`, type: 'Fetch', request: { url: 'https://app.test/x' } });
  assert.equal(session.children.has('W1'), true);
  await recorder.stopAll();
});

test("a quieted console stays off: turning it on again would make Chrome send its whole past again", async () => {
  const recorder = new Recorder(fakeHost());
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://app.test/hot.js');
  await released('W1');
  for (let n = 0; n < 150; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `hot ${n}` }] });
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(recorder.sessions.get(7).children.get('W1').console, 'off');
  assert.equal(childCommands('W1').filter((m) => m === 'Runtime.enable').length, 1);
  await recorder.stopAll();
});

test("a worker's line left out by its budget keeps its copy; the page's own worker keeps all of its copies", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  session.topOrigin = 'https://app.test';
  attachChild('CDN', 'worker', 'https://cdn.test/w.js');
  attachChild('OWN', 'worker', 'https://app.test/w.js');
  await Promise.all([released('CDN'), released('OWN')]);
  for (let n = 0; n < 40; n += 1) emitFrom('CDN', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `cdn ${n}` }] });
  host.sent = [];
  const copy = (text, workerId, url) => ({ entry: { source: 'worker', level: 'info', text, url, timestamp: Date.now(), workerId } });
  emitFrom(null, 'Log.entryAdded', copy('cdn 39', 'T-CDN', 'https://cdn.test/w.js'));
  emitFrom(null, 'Log.entryAdded', copy('cdn 0', 'T-CDN', 'https://cdn.test/w.js'));
  assert.deepEqual(host.sent.map((m) => m.params.entry.text), ['cdn 39'], 'only the copy of the line left out');
  // The page's own worker, flooding: quieted, and every copy of its lines kept, as main keeps them.
  for (let n = 0; n < 150; n += 1) emitFrom('OWN', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: `own ${n}` }] });
  assert.equal(session.children.get('OWN').console, 'off');
  host.sent = [];
  for (let n = 0; n < 100; n += 1) emitFrom(null, 'Log.entryAdded', copy(`own copy ${n}`, 'T-OWN', 'https://app.test/w.js'));
  assert.equal(host.sent.length, 100);
  await recorder.stopAll();
});

test("copies from before the recording began are not kept, and use none of the copies' budget", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  host.sent = [];
  for (let n = 0; n < 100; n += 1) emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: `old ${n}`, timestamp: session.startedAt - 1000, workerId: 'T-X' } });
  emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: 'new', timestamp: Date.now(), workerId: 'T-X' } });
  assert.deepEqual(host.sent.map((m) => m.params.entry.text), ['new']);
  await recorder.stopAll();
});

test("a quieted worker's error copies are kept within a budget of their own", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  host.sent = [];
  for (let n = 0; n < 100; n += 1) emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'error', text: `boom ${n}`, timestamp: Date.now(), workerId: 'T-X' } });
  const kept = host.sent.length;
  assert.ok(kept >= 40 && kept < 50, String(kept));
  await recorder.stopAll();
});

test("a frame's Log flooded with copies of its workers' console is turned off at the source, its console still recorded", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  for (let n = 0; n < 200; n += 1) emitFrom('F1', 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: `copy ${n}`, workerId: 'T-W' } });
  assert.deepEqual(childCommands('F1').filter((m) => m.endsWith('.disable')), ['Log.disable']);
  assert.ok(host.sent.some((m) => m.method === 'Target.notRecorded' && m.params.reason === LOG_OFF));
  host.sent = [];
  emitFrom('F1', 'Runtime.consoleAPICalled', { type: 'log', args: [{ type: 'string', value: 'own' }] });
  assert.deepEqual(host.sent.map((m) => m.params.args[0].value), ['own']);
  await recorder.stopAll();
});

test("idle children take no share: one busy frame among 39 quiet ones gets a busy frame's budget", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  for (let n = 0; n < 39; n += 1) attachChild(`AD${n}`, 'iframe', `https://ad${n}.test/`);
  attachChild('PAY', 'iframe', 'https://pay.test/');
  await released('PAY');
  host.sent = [];
  for (let n = 0; n < 12; n += 1) emitFrom('PAY', 'Network.requestWillBeSent', { requestId: `p${n}`, type: 'Fetch', request: { url: 'https://pay.test/x' } });
  assert.equal(host.sent.filter((m) => m.method === 'Network.requestWillBeSent').length, 12);
  await recorder.stopAll();
});

test('frames and workers running before they were followed are said to have been missed for that long, once', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const session = recorder.sessions.get(7);
  assert.ok(session.followedAt >= session.startedAt);
  session.startedAt = session.followedAt - 250;
  attachChild('F1', 'iframe', 'https://widget.test/', { waiting: false });
  attachChild('F2', 'iframe', 'https://other.test/', { waiting: false });
  await until(() => host.sent.some((m) => m.method === 'Target.notRecorded'));
  const notes = host.sent.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params.reason);
  assert.deepEqual(notes, ['what the frames and workers running already did in the first 250 ms of the recording, before they were followed, was not recorded']);
  await recorder.stopAll();
});

test("a worker running already when followed has its console from its copies: its Runtime would send its whole past again", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://cdn.test/w.js', { waiting: false });
  await until(() => childCommands('W1').includes('Network.enable'));
  await tick();
  assert.deepEqual(childCommands('W1'), ['Target.setAutoAttach', 'Network.enable']);
  host.sent = [];
  emitFrom(null, 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: 'from its copy', timestamp: Date.now(), workerId: 'T-W1' } });
  assert.deepEqual(host.sent.filter((m) => m.method === 'Log.entryAdded').map((m) => m.params.entry.text), ['from its copy']);
  await recorder.stopAll();
});

test('a screenshot\'s classify request goes to the host with the tab\'s session, and its answer comes back by request', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const asked = recorder.classify(7, ['blue mug', 'password=hunter2sunshine']);
  const request = host.sent.find((m) => m.type === 'classify');
  assert.deepEqual(request.values, ['blue mug', 'password=hunter2sunshine']);
  assert.equal(request.session, host.sent[0].session);
  recorder.onClassified({ request: request.request, masked: [false, true] });
  assert.deepEqual(await asked, [false, true]);
  // An answer of another length, and a tab not recorded, cover everything.
  const short = recorder.classify(7, ['a', 'b']);
  recorder.onClassified({ request: host.sent.filter((m) => m.type === 'classify').at(-1).request, masked: [false] });
  assert.equal(await short, null);
  assert.equal(await recorder.classify(99, ['a']), null);
  // An answer for no request is ignored.
  recorder.onClassified({ request: 12345, masked: [] });
});

test('a step\'s screenshot not yet taken when a later step comes is stale; others never are', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  const session = [...recorder.sessions.values()][0];
  const stale = [];
  recorder.mask.around = async (tabId, take, options) => {
    stale.push(options.stale);
    return take();
  };
  const step = (kind) => recorder.onStep(7, { kind, element: { tag: 'button' }, url: 'https://app.test/', t: Date.now() });
  await recorder.screenshot(session, 'after click');
  assert.equal(stale[0](), false);
  // The next step comes, a moment later.
  await new Promise((resolve) => setTimeout(resolve, 80));
  step('click');
  assert.equal(stale[0](), true, 'the first click\'s, once the second came');
  await recorder.screenshot(session, 'note');
  await new Promise((resolve) => setTimeout(resolve, 80));
  step('click');
  assert.equal(stale.at(-1)(), false, 'a note\'s screenshot is no step\'s');
});

test('typing, then a click on submit and its submit, or Tab and Enter, keep the typing\'s screenshot while it is taken', async () => {
  for (const sequence of [['input', 'click', 'submit'], ['input', 'input', 'click', 'submit']]) {
    const host = fakeHost();
    const recorder = new Recorder(host);
    await recorder.start(tab());
    const gate = [];
    const stale = [];
    recorder.mask.around = async (tabId, take, options) => {
      stale.push(options.stale);
      // The capture is still in flight while the rest of the action comes.
      await new Promise((resolve) => gate.push(resolve));
      return take();
    };
    for (const kind of sequence) {
      recorder.onStep(7, { kind, element: { tag: kind === 'click' ? 'button' : 'input' }, url: 'https://app.test/', t: Date.now(), value: kind === 'input' ? 'mug' : undefined });
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    assert.ok(stale.length >= 1, sequence.join(' '));
    assert.deepEqual(stale.map((overtaken) => overtaken()), stale.map(() => false), sequence.join(' '));
    for (const resolve of gate) resolve();
    recorder.stopAll?.().catch?.(() => {});
  }
});

// Chrome's copies of a worker's console in its page's Log, matched with its own lines (#110).

/** A worker's console line, as its own session sends it. */
const workerLine = (text, timestamp = Date.now()) => ({ type: 'log', timestamp, args: [{ type: 'string', value: text }] });
/** Chrome's copy of a line of the worker `W1` in the tab's Log. */
const copyOf = (text, timestamp = Date.now()) => ({ entry: { source: 'worker', level: 'info', text, timestamp, workerId: 'T-W1' } });
/** The copies the host got. */
const copiesSent = (host) => host.sent.filter((m) => m.method === 'Log.entryAdded').map((m) => m.params.entry.text);

/** A recorded worker W1 whose console budget is spent: its next line is left out. */
async function spentWorker(host) {
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://cdn.test/w.js');
  await released('W1');
  await until(() => recorder.sessions.get(7).children.get('W1').console === true);
  for (let n = 0; n < 45; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', workerLine(`fill ${n}`));
  return recorder;
}

test("a frame's Log turned off says so of each of its workers recorded only from their copies", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  // One running already when followed (from its copies), and one recorded from its own session.
  attachChild('WC', 'worker', 'https://widget.test/a.js', { parent: 'F1', waiting: false });
  attachChild('WR', 'worker', 'https://widget.test/b.js', { parent: 'F1' });
  await Promise.all([until(() => childCommands('WC').includes('Network.enable')), released('WR')]);
  await until(() => recorder.sessions.get(7).children.get('WR').console === true);
  for (let n = 0; n < 200; n += 1) emitFrom('F1', 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: `copy ${n}`, workerId: 'T-OTHER' } });
  const said = host.sent.filter((m) => m.method === 'Target.notRecorded');
  assert.ok(said.some((m) => m.params.reason === LOG_OFF));
  assert.match(LOG_OFF, /only from those copies/);
  const frame = { type: 'iframe' };
  const reasons = said.map((m) => m.params.reason);
  assert.ok(reasons.includes(copiesOffReason(frame, 'flooded', 'copies')), 'the worker recorded from its copies: none of its console');
  assert.ok(reasons.includes(copiesOffReason(frame, 'flooded', 'own')), 'the one recorded from its own session: its lines left out');
  assert.match(copiesOffReason(frame, 'flooded', 'copies'), /only from Chrome's copies, which no longer came: the Log of the frame that runs it/);
  // A worker the frame starts after: told as it is followed.
  attachChild('WL', 'worker', 'https://later.test/c.js', { parent: 'F1', waiting: false });
  await until(() => host.sent.some((m) => m.method === 'Target.notRecorded' && m.params.stepcastTarget?.origin === 'https://later.test'));
  const later = host.sent.filter((m) => m.method === 'Target.notRecorded' && m.params.stepcastTarget?.origin === 'https://later.test');
  assert.deepEqual(later.map((m) => m.params.reason), [copiesOffReason(frame, 'flooded', 'copies', true)]);
  assert.match(later[0].params.reason, /could be recorded only from Chrome's copies, but the Log of the frame that runs it was .* before it started/);
  await recorder.stopAll();
});

test("a frame quieted as over its budget says so of its workers, by that reason, and not as flooded", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  attachChild('WC', 'worker', 'https://widget.test/a.js', { parent: 'F1', waiting: false });
  await until(() => childCommands('WC').includes('Network.enable'));
  for (let n = 0; n < 200; n += 1) emitFrom('F1', 'Runtime.consoleAPICalled', workerLine(`hot ${n}`));
  assert.equal(recorder.sessions.get(7).children.get('F1').console, 'off');
  const reasons = host.sent.filter((m) => m.method === 'Target.notRecorded').map((m) => m.params.reason);
  assert.ok(reasons.includes(copiesOffReason({ type: 'iframe' }, 'quieted', 'copies')));
  assert.ok(!reasons.includes(copiesOffReason({ type: 'iframe' }, 'flooded', 'copies')));
  assert.match(copiesOffReason({ type: 'worker' }, 'quieted', 'own'), /can no longer be recorded from then on: the Log of the worker that started it was turned off with its console/);
  assert.match(copiesOffReason({ type: 'iframe' }, 'flooded', 'quieted'), /^its console, turned off as over its budget, was recorded only from some of Chrome's copies/);
  await recorder.stopAll();
});

test("copies held while a worker's Runtime is being enabled are sent once it fails: no line of it comes", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  fake.commandGates['Runtime.enable'] = deferred();
  fake.failCommand = 'Runtime.enable';
  attachChild('W1', 'worker', 'https://cdn.test/w.js');
  await until(() => childCommands('W1').includes('Runtime.enable'));
  const child = recorder.sessions.get(7).children.get('W1');
  assert.equal(child.console, 'pending');
  host.sent = [];
  emitFrom(null, 'Log.entryAdded', copyOf('while enabling'));
  assert.deepEqual(copiesSent(host), [], 'held for its line');
  fake.commandGates['Runtime.enable'].resolve();
  await until(() => child.console === false);
  assert.deepEqual(copiesSent(host), ['while enabling']);
  fake.failCommand = null;
  delete fake.commandGates['Runtime.enable'];
  await recorder.stopAll();
});

test("the sweep forgets copies and recorded lines that waited too long, and stops once only left-out lines wait", async () => {
  const host = fakeHost();
  const clock = new FakeClock(Date.now());
  const recorder = new Recorder(host, { copiesClock: clock });
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://cdn.test/w.js');
  await released('W1');
  const session = recorder.sessions.get(7);
  const child = session.children.get('W1');
  await until(() => child.console === true);
  host.sent = [];
  emitFrom(null, 'Log.entryAdded', copyOf('never matched'));
  emitFrom('W1', 'Runtime.consoleAPICalled', workerLine('recorded, its copy never comes'));
  child.copies.line('left out', Date.now(), true, Date.now());
  assert.equal(clock.pending, 1, 'one sweep armed');
  // The first sweep finds them not quite that old yet: the next one does.
  clock.advance(20_500);
  assert.equal(child.copies.copies.length, 0, 'the held copy is dropped');
  assert.deepEqual(child.copies.lines.map((line) => line.key), ['left out'], 'only the left-out line waits');
  assert.deepEqual(copiesSent(host), [], 'nothing sent');
  assert.equal(clock.pending, 0, 'not armed again');
  assert.equal(session.copiesTimer, null);
  await recorder.stopAll();
});

test("a line recorded just before a worker's console was turned off has its copy left out after", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://cdn.test/hot.js');
  await released('W1');
  await until(() => recorder.sessions.get(7).children.get('W1').console === true);
  emitFrom('W1', 'Runtime.consoleAPICalled', workerLine('saved draft'));
  for (let n = 0; n < 150; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', workerLine(`hot ${n}`));
  assert.equal(recorder.sessions.get(7).children.get('W1').console, 'off');
  host.sent = [];
  emitFrom(null, 'Log.entryAdded', copyOf('saved draft'));
  emitFrom(null, 'Log.entryAdded', copyOf('after it was quieted'));
  assert.deepEqual(copiesSent(host), ['after it was quieted']);
  await recorder.stopAll();
});

test("a worker's line of objects left out has its copy, which reads them as Chrome writes them, stand in", async () => {
  const host = fakeHost();
  const recorder = await spentWorker(host);
  host.sent = [];
  emitFrom('W1', 'Runtime.consoleAPICalled', {
    type: 'log',
    timestamp: Date.now(),
    args: [
      { type: 'string', value: 'state' },
      { type: 'object', className: 'Object', description: 'Object' },
      { type: 'object', subtype: 'null', value: null },
      { type: 'undefined' },
    ],
  });
  assert.deepEqual(copiesSent(host), []);
  emitFrom(null, 'Log.entryAdded', copyOf('state [object Object] null undefined'));
  assert.deepEqual(copiesSent(host), ['state [object Object] null undefined']);
  await recorder.stopAll();
});

test("a copy that comes before its worker's line waits for it: kept for a line left out, dropped for one recorded", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://cdn.test/w.js');
  await released('W1');
  const child = recorder.sessions.get(7).children.get('W1');
  await until(() => child.console === true);
  child.since -= 60_000;
  recorder.sessions.get(7).startedAt -= 60_000;
  host.sent = [];
  const t = Date.now();
  emitFrom(null, 'Log.entryAdded', copyOf('recorded', t + 1));
  emitFrom('W1', 'Runtime.consoleAPICalled', workerLine('recorded', t));
  assert.deepEqual(copiesSent(host), []);
  assert.equal(child.copies.copies.length, 0, 'its line took it');
  for (let n = 0; n < 45; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', workerLine(`fill ${n}`));
  host.sent = [];
  // A copy made before a line of its text was logged is not its copy.
  emitFrom(null, 'Log.entryAdded', copyOf('left out', t - 1000));
  emitFrom(null, 'Log.entryAdded', copyOf('left out', t + 2));
  assert.deepEqual(copiesSent(host), [], 'held');
  emitFrom('W1', 'Runtime.consoleAPICalled', workerLine('left out', t));
  assert.deepEqual(copiesSent(host), ['left out']);
  assert.equal(child.copies.copies.length, 1, 'the earlier copy still waits');
  await recorder.stopAll();
});

test("a left-out line whose copy never came does not make a later line of its text be recorded twice", async () => {
  const host = fakeHost();
  const recorder = await spentWorker(host);
  const child = recorder.sessions.get(7).children.get('W1');
  child.since -= 60_000;
  const t = Date.now();
  // Left out, and its copy never comes.
  emitFrom('W1', 'Runtime.consoleAPICalled', workerLine('tick', t - 30_000));
  // Budget back: the next one is recorded.
  child.limits = new child.limits.constructor();
  emitFrom('W1', 'Runtime.consoleAPICalled', workerLine('tick', t));
  host.sent = [];
  emitFrom(null, 'Log.entryAdded', copyOf('tick', t + 1));
  assert.deepEqual(copiesSent(host), []);
  assert.equal(child.copies.lines.filter((line) => line.key === 'tick').length, 0, 'the stale line is forgotten');
  await recorder.stopAll();
});

test("a copy held when the worker's console is turned off stands in for its line still on its way; one never matched is dropped", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://cdn.test/hot.js');
  await released('W1');
  const session = recorder.sessions.get(7);
  const child = session.children.get('W1');
  await until(() => child.console === true);
  host.sent = [];
  const t = Date.now();
  emitFrom(null, 'Log.entryAdded', copyOf('in flight when quieted', t + 1));
  // An array of objects, which its RemoteObject does not tell: its line never matches.
  emitFrom(null, 'Log.entryAdded', copyOf('[object Object],[object Object]', t + 1));
  for (let n = 0; n < 150; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', workerLine(`hot ${n}`, t));
  assert.equal(child.console, 'off');
  assert.deepEqual(copiesSent(host), [], 'still held');
  emitFrom('W1', 'Runtime.consoleAPICalled', workerLine('in flight when quieted', t));
  assert.deepEqual(copiesSent(host), ['in flight when quieted']);
  assert.notEqual(session.copiesTimer, null, 'swept');
  child.copies.forgetOld(Date.now() + 11_000);
  assert.equal(child.copies.copies.length, 0, 'the unmatched copy is dropped, never sent');
  assert.deepEqual(copiesSent(host), ['in flight when quieted']);
  await recorder.stopAll();
  assert.equal(session.copiesTimer, null);
});

test("a worker's exception has Chrome's \"Uncaught\" copy of it left out, also once its console is turned off", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('W1', 'worker', 'https://cdn.test/hot.js');
  await released('W1');
  const child = recorder.sessions.get(7).children.get('W1');
  await until(() => child.console === true);
  const exception = (message) => ({
    timestamp: Date.now(),
    exceptionDetails: { text: 'Uncaught', exception: { type: 'object', subtype: 'error', className: 'Error', description: `Error: ${message}\n    at w.js:1:1` } },
  });
  const errorCopy = (text) => ({ entry: { source: 'worker', level: 'error', text, timestamp: Date.now(), workerId: 'T-W1' } });
  emitFrom('W1', 'Runtime.exceptionThrown', exception('first'));
  for (let n = 0; n < 150; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', workerLine(`hot ${n}`));
  assert.equal(child.console, 'off');
  host.sent = [];
  emitFrom(null, 'Log.entryAdded', errorCopy('Uncaught Error: first'));
  emitFrom(null, 'Log.entryAdded', errorCopy('Uncaught Error: after'));
  assert.deepEqual(copiesSent(host), ['Uncaught Error: after']);
  await recorder.stopAll();
});

for (const lag of [10_100, 30_000]) {
  test(`a left-out line's copy ${lag} ms late still stands in for it, as main keeps it`, async () => {
    const host = fakeHost();
    const recorder = await spentWorker(host);
    const child = recorder.sessions.get(7).children.get('W1');
    child.since -= 60_000;
    recorder.sessions.get(7).startedAt -= 60_000;
    host.sent = [];
    const real = Date.now;
    const t = real();
    emitFrom('W1', 'Runtime.consoleAPICalled', workerLine('left out', t));
    try {
      // It comes late, stamped as Chrome stamps a copy: when the line was logged.
      Date.now = () => real() + lag;
      emitFrom(null, 'Log.entryAdded', copyOf('left out', t + 1));
    } finally {
      Date.now = real;
    }
    assert.deepEqual(copiesSent(host), ['left out']);
    await recorder.stopAll();
  });
}

test("workers of a flooded frame are told by what their console was: quieted, or being enabled and then failing", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  const session = recorder.sessions.get(7);
  // One quieted already.
  attachChild('WQ', 'worker', 'https://q.test/a.js', { parent: 'F1' });
  await released('WQ');
  await until(() => session.children.get('WQ').console === true);
  for (let n = 0; n < 150; n += 1) emitFrom('WQ', 'Runtime.consoleAPICalled', workerLine(`hot ${n}`));
  assert.equal(session.children.get('WQ').console, 'off');
  // One whose Runtime is still being enabled, and then fails.
  fake.commandGates['Runtime.enable'] = deferred();
  attachChild('WP', 'worker', 'https://p.test/b.js', { parent: 'F1' });
  await until(() => childCommands('WP').includes('Runtime.enable'));
  for (let n = 0; n < 200; n += 1) emitFrom('F1', 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: `copy ${n}`, workerId: 'T-OTHER' } });
  const reasonsOf = (origin) => host.sent.filter((m) => m.method === 'Target.notRecorded' && m.params.stepcastTarget?.origin === origin).map((m) => m.params.reason);
  const frame = { type: 'iframe' };
  assert.ok(reasonsOf('https://q.test').includes(copiesOffReason(frame, 'flooded', 'quieted')));
  assert.ok(!reasonsOf('https://q.test').includes(copiesOffReason(frame, 'flooded', 'copies')), 'not "recorded only from copies"');
  assert.deepEqual(reasonsOf('https://p.test'), [copiesOffReason(frame, 'flooded', 'own')]);
  fake.failCommand = 'Runtime.enable';
  fake.commandGates['Runtime.enable'].resolve();
  await until(() => session.children.get('WP').console === false);
  assert.ok(reasonsOf('https://p.test').includes(copiesOffReason(frame, 'flooded', 'copies')), 'it loses its whole console');
  fake.failCommand = null;
  delete fake.commandGates['Runtime.enable'];
  await recorder.stopAll();
});

test("a worker attached after its frame's Log is off, recorded from its own session, is told its left-out lines cannot be recorded", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  for (let n = 0; n < 200; n += 1) emitFrom('F1', 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: `copy ${n}`, workerId: 'T-OTHER' } });
  attachChild('WL', 'worker', 'https://late.test/w.js', { parent: 'F1' });
  await released('WL');
  const reasons = host.sent.filter((m) => m.method === 'Target.notRecorded' && m.params.stepcastTarget?.origin === 'https://late.test').map((m) => m.params.reason);
  const late = copiesOffReason({ type: 'iframe' }, 'flooded', 'own', true);
  assert.deepEqual(reasons, [late]);
  assert.match(late, /^the lines of its console left out by its budget could not be recorded: the Log of the frame that runs it was .* before it started, and Chrome's copies there are what would have stood in/);
  await recorder.stopAll();
});

test("a worker quieted after its frame's Log is off is not told copies of it still come", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  attachChild('W1', 'worker', 'https://hot.test/w.js', { parent: 'F1' });
  await released('W1');
  const child = recorder.sessions.get(7).children.get('W1');
  await until(() => child.console === true);
  for (let n = 0; n < 200; n += 1) emitFrom('F1', 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: `copy ${n}`, workerId: 'T-OTHER' } });
  for (let n = 0; n < 150; n += 1) emitFrom('W1', 'Runtime.consoleAPICalled', workerLine(`hot ${n}`));
  assert.equal(child.console, 'off');
  const reasons = host.sent.filter((m) => m.method === 'Target.notRecorded' && m.params.stepcastTarget?.origin === 'https://hot.test').map((m) => m.params.reason);
  assert.ok(reasons.includes(QUIETED_NO_COPIES));
  assert.ok(!reasons.includes(QUIETED), 'not "but for some of the lines Chrome copied"');
  await recorder.stopAll();
});

test("a worker attached after its frame's Log is off whose Runtime then fails is told it never had copies", async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  attachChild('F1', 'iframe', 'https://widget.test/');
  await released('F1');
  for (let n = 0; n < 200; n += 1) emitFrom('F1', 'Log.entryAdded', { entry: { source: 'worker', level: 'info', text: `copy ${n}`, workerId: 'T-OTHER' } });
  fake.failCommand = 'Runtime.enable';
  try {
    attachChild('WF', 'worker', 'https://fails.test/w.js', { parent: 'F1' });
    const session = recorder.sessions.get(7);
    await until(() => session.children.get('WF')?.console === false);
    const reasons = host.sent.filter((m) => m.method === 'Target.notRecorded' && m.params.stepcastTarget?.origin === 'https://fails.test').map((m) => m.params.reason);
    const frame = { type: 'iframe' };
    assert.deepEqual(reasons.filter((r) => r.includes('Log of the frame')), [copiesOffReason(frame, 'flooded', 'own', true), copiesOffReason(frame, 'flooded', 'copies', true)]);
    assert.ok(!reasons.includes(copiesOffReason(frame, 'flooded', 'copies')), 'not "which no longer came"');
  } finally {
    fake.failCommand = null;
    await recorder.stopAll();
  }
});

test('the page’s own entries are posted as console calls, a frame’s with its origin', async () => {
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  recorder.onCustom(7, { custom: 'event', text: 'checkout', data: null, t: 12 });
  recorder.onCustom(8, { custom: 'log', text: 'another tab' });
  recorder.onCustom(7, { custom: 'log', text: 'widget' }, { frameId: 4, origin: 'https://ads.test' });
  const sent = () => host.sent.filter((m) => m.type === 'cdp' && m.method === 'Runtime.consoleAPICalled');
  assert.equal(sent().length, 2);
  assert.equal(sent()[0].t, 12);
  assert.equal(sent()[0].params.stepcastTarget, undefined);
  assert.deepEqual(sent()[1].params.stepcastTarget, { type: 'iframe', origin: 'https://ads.test' });
  for (let i = 0; i < 1100; i += 1) recorder.onCustom(7, { custom: 'log', text: 'x' });
  assert.equal(sent().length, 1001);
  assert.match(sent().at(-1).params.args[0].value, /left out/);
});

test('a posts listener Chrome would not register is said in the recording, once', async () => {
  fake.chrome.scripting.registerContentScripts = async () => {
    throw new Error('refused');
  };
  const host = fakeHost();
  const recorder = new Recorder(host);
  await recorder.start(tab());
  await recorder.posts.set(true);
  const said = host.sent.filter((m) => m.method === 'Runtime.consoleAPICalled').map((m) => m.params.args[0].value);
  assert.deepEqual(said, ['stepcast: custom logs and events posted while a page loads may be missing: refused']);
  await recorder.stopAll();
});
