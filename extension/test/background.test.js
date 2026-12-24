// background.js against a fake browser: commands from the host reach the
// recorder, and every start the host asks for is answered.

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';

let browser;
let loads = 0;

function fakePort() {
  const port = {
    posted: [],
    messageListeners: [],
    disconnectListeners: [],
    onMessage: { addListener: (listener) => port.messageListeners.push(listener) },
    onDisconnect: { addListener: (listener) => port.disconnectListeners.push(listener) },
    postMessage: (message) => port.posted.push(message),
    disconnect() {},
    types: () => port.posted.map((message) => message.type),
  };
  return port;
}

function fakeBrowser(tabs) {
  const state = { ports: [], tabs, storage: {}, listeners: { message: [], startup: [], installed: [] } };
  const event = (list) => ({ addListener: (listener) => list.push(listener) });
  state.chrome = {
    runtime: {
      lastError: undefined,
      getManifest: () => ({ version: '0.1.0' }),
      connectNative() {
        const port = fakePort();
        state.ports.push(port);
        return port;
      },
      onMessage: event(state.listeners.message),
      onStartup: event(state.listeners.startup),
      onInstalled: event(state.listeners.installed),
    },
    tabs: {
      async query(query) {
        return query.active ? state.tabs.filter((tab) => tab.active) : state.tabs;
      },
      async get(id) {
        const tab = state.tabs.find((t) => t.id === id);
        if (!tab) throw new Error(`No tab with id: ${id}.`);
        return tab;
      },
    },
    storage: {
      local: {
        get: async (key) => ({ [key]: state.storage[key] }),
        set: async (items) => Object.assign(state.storage, items),
      },
    },
    debugger: {
      attach: async () => {},
      detach: async () => {},
      sendCommand: async (_target, method) => (method === 'Page.captureScreenshot' ? { data: '/9j/AA==' } : {}),
      getTargets: async () => [],
      onEvent: event([]),
      onDetach: event([]),
    },
    scripting: { executeScript: async () => [] },
  };
  return state;
}

/** A fresh copy of the service worker, as Chrome would start it. */
async function startWorker() {
  loads += 1;
  return import(`../src/background.js?worker=${loads}`);
}

/** The port of the worker's current connection. */
const port = () => browser.ports.at(-1);

beforeEach(() => {
  browser = fakeBrowser([
    { id: 1, url: 'https://mail.test/inbox', title: 'Inbox', active: false },
    { id: 2, url: 'https://app.test/board', title: 'Board', active: true },
  ]);
  globalThis.chrome = browser.chrome;
});

test('the worker connects to the host as it starts', async () => {
  await startWorker();
  assert.equal(browser.ports.length, 1);
  assert.deepEqual(port().types(), ['hello']);
});

test('browser startup and installs bring the host up, without a second connection', async () => {
  const worker = await startWorker();
  assert.equal(browser.listeners.startup.length, 1);
  assert.equal(browser.listeners.installed.length, 1);
  browser.listeners.startup[0]();
  browser.listeners.installed[0]({ reason: 'update' });
  assert.equal(browser.ports.length, 1);
  // The host exited; the next browser start connects again at once.
  for (const listener of port().disconnectListeners) listener();
  assert.equal(worker.host.connected, false);
  browser.listeners.startup[0]();
  assert.equal(browser.ports.length, 2);
  assert.equal(worker.host.connected, true);
});

test('a start for a tab address records the first tab that has it', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', match: 'mail.test' });
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot']);
  assert.equal(port().posted[1].url, 'https://mail.test/inbox');
});

test('a start without an address records the active tab', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  assert.equal(port().posted[1].url, 'https://app.test/board');
});

test('a start that fits no tab is an error, not another tab', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', match: 'nowhere.test' });
  assert.deepEqual(port().posted.slice(1), [{ type: 'error', error: 'no open tab\'s address contains "nowhere.test"' }]);
  browser.tabs = [];
  await worker.onHostMessage({ type: 'start' });
  assert.deepEqual(port().posted.at(-1), { type: 'error', error: 'there is no tab to record' });
  assert.equal(worker.recorder.recording, false);
});

test('a second start for a recorded tab is one error', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  await worker.onHostMessage({ type: 'start' });
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot', 'error']);
  assert.equal(port().posted[3].error, 'already recording this tab');
});

test('mark and stop reach the recording', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  await worker.onHostMessage({ type: 'mark', text: 'logged in' });
  // The note's screenshot is taken before the stop comes.
  while (port().posted.length < 5) await new Promise((resolve) => setImmediate(resolve));
  await worker.onHostMessage({ type: 'stop' });
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot', 'mark', 'shot', 'shot', 'session-end']);
  assert.equal(worker.recorder.recording, false);
});

test('a report path is kept for the popup', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'report', session: 's', path: '/tmp/s/report.html' });
  assert.equal(browser.storage.lastReport, '/tmp/s/report.html');
  assert.deepEqual(port().types(), ['hello']);
});

test('an unknown or malformed host message is answered with an error', async () => {
  const worker = await startWorker();
  for (const message of [{ type: 'drive' }, { type: 'start', match: 3 }, 'stop']) {
    await worker.onHostMessage(message);
  }
  const errors = port().posted.slice(1);
  assert.equal(errors.length, 3);
  for (const message of errors) {
    assert.equal(message.type, 'error');
    assert.match(message.error, /^unknown message from the host: /);
  }
});

test('messages on the port are routed like any other', async () => {
  await startWorker();
  for (const listener of port().messageListeners) listener({ type: 'start', match: 'app.test' });
  while (port().posted.length < 3) await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot']);
});

test('steps from a recorded tab reach the host; steps from elsewhere do not', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const [listener] = browser.listeners.message;
  const step = { stepcast: 'step', kind: 'click', element: { tag: 'button' }, url: 'https://app.test/board', t: 1 };
  assert.equal(listener(step, { tab: { id: 2 } }, () => {}), false);
  listener(step, { tab: { id: 1 } }, () => {});
  listener(step, {}, () => {});
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot', 'step']);
  await worker.recorder.stopAll();
});

test('the popup is told which tabs are recording', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const status = await worker.onPopupMessage({ popup: 'status' });
  assert.equal(status.connected, true);
  assert.equal(status.recording, true);
  assert.deepEqual(status.tabs, [{ id: 2, title: 'Board', url: 'https://app.test/board' }]);
  // A recorded tab that just closed is left out.
  browser.tabs = [];
  assert.deepEqual((await worker.onPopupMessage({ popup: 'status' })).tabs, []);
});

test('popup requests get replies, page messages do not', async () => {
  await startWorker();
  const [listener] = browser.listeners.message;
  const reply = await new Promise((resolve) => {
    assert.equal(listener({ popup: 'start', tabId: 1 }, {}, resolve), true);
  });
  assert.deepEqual(reply, { ok: true });
  assert.equal(listener({ popup: 'status' }, { tab: { id: 1 } }, () => {}), false);
  const unknown = await new Promise((resolve) => listener({ popup: 'drive' }, {}, resolve));
  assert.deepEqual(unknown, { ok: false, error: 'unknown request drive' });
});
