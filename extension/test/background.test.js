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
  const state = { ports: [], tabs, storage: {}, scripts: [], listeners: { message: [], startup: [], installed: [] } };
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
        remove: async (key) => {
          delete state.storage[key];
        },
      },
      session: {
        get: async () => ({}),
        set: async () => {},
        remove: async () => {},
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
    scripting: {
      async executeScript(injection) {
        state.scripts.push(injection);
        return [];
      },
    },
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

test('a report that could not be built replaces the last report with why', async () => {
  const worker = await startWorker();
  browser.storage.lastReport = '/tmp/old/report.html';
  const reason = 'session s was saved in /tmp/s, but its report could not be built: disk full; rebuild it with `stepcast report s`';
  await worker.onHostMessage({ type: 'report-failed', session: 's', reason });
  assert.equal(browser.storage.lastReport, undefined);
  assert.equal(browser.storage.reportFailed, reason);
  const status = await worker.onPopupMessage({ popup: 'status' });
  assert.equal(status.lastReport, undefined);
  assert.equal(status.reportFailed, reason);
  // The next report clears the failure.
  await worker.onHostMessage({ type: 'report', session: 't', path: '/tmp/t/report.html' });
  assert.equal(browser.storage.lastReport, '/tmp/t/report.html');
  assert.equal(browser.storage.reportFailed, undefined);
  assert.deepEqual(port().types(), ['hello']);
});

test('the answer to a start from the host echoes its request', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', match: 'mail.test', request: 4 });
  assert.equal(port().posted[1].type, 'session-start');
  assert.equal(port().posted[1].request, 4);
  await worker.onHostMessage({ type: 'start', match: 'nowhere.test', request: 5 });
  assert.deepEqual(port().posted.at(-1), { type: 'error', error: 'no open tab\'s address contains "nowhere.test"', request: 5 });
  await worker.onHostMessage({ type: 'start', match: 'mail.test', request: 6 });
  assert.deepEqual(port().posted.at(-1), { type: 'error', error: 'already recording this tab', request: 6 });
  // A start the host sent without a request (an older host) is answered without one.
  await worker.onHostMessage({ type: 'start', match: 'mail.test' });
  assert.deepEqual(port().posted.at(-1), { type: 'error', error: 'already recording this tab' });
  // An error about a malformed message answers no start.
  await worker.onHostMessage({ type: 'report-failed', session: 1, reason: 'x' });
  assert.equal('request' in port().posted.at(-1), false);
  await worker.recorder.stopAll();
});

test('a start from the popup sends no request', async () => {
  const worker = await startWorker();
  assert.deepEqual(await worker.onPopupMessage({ popup: 'start', tabId: 1 }), { ok: true });
  const [, started] = port().posted;
  assert.equal(started.type, 'session-start');
  assert.equal('request' in started, false);
  await worker.recorder.stopAll();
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
  const replies = [];
  assert.equal(listener(step, { tab: { id: 2 } }, (reply) => replies.push(reply)), false);
  listener(step, { tab: { id: 1 } }, (reply) => replies.push(reply));
  listener(step, {}, (reply) => replies.push(reply));
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot', 'step']);
  // The listener in a tab that is not recorded learns it, and disarms.
  assert.deepEqual(replies, [{ recording: true }, { recording: false }]);
  await worker.recorder.stopAll();
});

test("reports about the page reach the recorder from a tab's top frame only", async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const [listener] = browser.listeners.message;
  const seen = [];
  const onPageSettle = worker.recorder.onPageSettle;
  worker.recorder.onPageSettle = (...args) => seen.push(args);
  try {
    const report = { stepcast: 'settle', watch: 3, state: 'quiet' };
    assert.equal(listener(report, { tab: { id: 1 }, frameId: 0 }, () => {}), false);
    listener(report, { tab: { id: 1 }, frameId: 5 }, () => {});
    listener(report, { frameId: 0 }, () => {});
    assert.deepEqual(seen, [[1, 3, 'quiet']]);
  } finally {
    worker.recorder.onPageSettle = onPageSettle;
  }
  await worker.recorder.stopAll();
});

test('a frame that loads in a recorded tab gets the step listener', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const [listener] = browser.listeners.message;
  browser.scripts = [];
  const replies = [];
  assert.equal(listener({ stepcast: 'frame' }, { tab: { id: 2 } }, (reply) => replies.push(reply)), false);
  listener({ stepcast: 'frame' }, { tab: { id: 1 } }, (reply) => replies.push(reply));
  assert.deepEqual(replies, [{ recording: true }, { recording: false }]);
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.deepEqual(browser.scripts.map((script) => [script.target.tabId, Boolean(script.files)]), [[2, true]]);
  await worker.recorder.stopAll();
});

test('a stop forgets the last report, so the popup does not show it as the new one', async () => {
  const worker = await startWorker();
  browser.storage.lastReport = '/tmp/old/report.html';
  // Nothing recorded: the last report stays.
  await worker.onHostMessage({ type: 'stop' });
  assert.equal(browser.storage.lastReport, '/tmp/old/report.html');
  await worker.onHostMessage({ type: 'start' });
  await worker.onPopupMessage({ popup: 'stop' });
  assert.equal(browser.storage.lastReport, undefined);
  // And so is a failure to build the last one.
  browser.storage.reportFailed = 'session s was saved in /tmp/s, but its report could not be built';
  await worker.onHostMessage({ type: 'start' });
  await worker.onHostMessage({ type: 'stop' });
  assert.equal(browser.storage.reportFailed, undefined);
});

test('a start for an address prefers a tab not yet recorded, and sees tabs still loading', async () => {
  browser.tabs.push(
    { id: 3, url: 'https://mail.test/sent', title: 'Sent', active: false },
    { id: 4, url: '', pendingUrl: 'https://loading.test/', title: '', active: false },
  );
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', match: 'mail.test' });
  await worker.onHostMessage({ type: 'start', match: 'mail.test' });
  await worker.onHostMessage({ type: 'start', match: 'loading.test' });
  assert.deepEqual(worker.recorder.recordedTabIds, [1, 3, 4]);
  // Every matching tab is recorded: the error says so.
  await worker.onHostMessage({ type: 'start', match: 'mail.test' });
  assert.deepEqual(port().posted.at(-1), { type: 'error', error: 'already recording this tab' });
  await worker.recorder.stopAll();
});

test('an empty address to match is an error, not every tab', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', match: '' });
  assert.deepEqual(port().types(), ['hello', 'error']);
  assert.match(port().posted[1].error, /empty/);
  assert.equal(worker.recorder.recording, false);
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
