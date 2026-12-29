// background.js against a fake browser: commands from the host reach the
// recorder, and every start the host asks for is answered.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { beforeEach, test } from 'node:test';
import { PROTOCOL } from '../src/messages.js';

let browser;
let loads = 0;

/** A port to a host that answers the hello with its protocol, `hostProtocol`, unless it is null (a host from before the field). */
function fakePort(hostProtocol = PROTOCOL) {
  const port = {
    posted: [],
    messageListeners: [],
    disconnectListeners: [],
    onMessage: { addListener: (listener) => port.messageListeners.push(listener) },
    onDisconnect: { addListener: (listener) => port.disconnectListeners.push(listener) },
    /** The environment readings, kept apart: these tests are about the rest. */
    environments: [],
    postMessage(message) {
      (message.type === 'environment' ? port.environments : port.posted).push(message);
      if (message.type === 'hello' && hostProtocol !== null) port.deliver({ type: 'hello', protocol: hostProtocol, version: '0.1.0' });
    },
    deliver(message) {
      for (const listener of port.messageListeners) listener(message);
    },
    disconnect() {},
    types: () => port.posted.map((message) => message.type),
  };
  return port;
}

function fakeBrowser(tabs) {
  const state = {
    ports: [],
    /** Extension files that differ from the ones in this checkout, by path. */
    files: {},
    /** What the host answers the hello with (see fakePort). */
    hostProtocol: PROTOCOL,
    tabs,
    storage: {},
    scripts: [],
    listeners: { message: [], startup: [], installed: [] },
    /** Messages to the offscreen document, and whether it is open. */
    documentMessages: [],
    documentOpen: false,
  };
  const event = (list) => ({ addListener: (listener) => list.push(listener) });
  state.chrome = {
    runtime: {
      lastError: undefined,
      getManifest: () => ({ version: '0.1.0' }),
      getURL: (path) => `chrome-extension://stepcast/${path}`,
      getContexts: async () => (state.documentOpen ? [{ contextType: 'OFFSCREEN_DOCUMENT' }] : []),
      // The offscreen document, which starts every video it is asked to.
      async sendMessage(message) {
        state.documentMessages.push(message);
        return message.type === 'start' ? { ok: true, t: 5, mime: 'video/webm;codecs=vp9' } : undefined;
      },
      connectNative() {
        const port = fakePort(state.hostProtocol);
        state.ports.push(port);
        return port;
      },
      onMessage: event(state.listeners.message),
      onStartup: event(state.listeners.startup),
      onInstalled: event(state.listeners.installed),
    },
    offscreen: {
      createDocument: async () => {
        state.documentOpen = true;
      },
      closeDocument: async () => {
        state.documentOpen = false;
      },
    },
    tabCapture: { getMediaStreamId: async () => 'stream-1' },
    tabs: {
      async query(query) {
        return query.active ? state.tabs.filter((tab) => tab.active) : state.tabs;
      },
      async get(id) {
        const tab = state.tabs.find((t) => t.id === id);
        if (!tab) throw new Error(`No tab with id: ${id}.`);
        return tab;
      },
      onRemoved: event([]),
      onUpdated: event([]),
    },
    storage: {
      local: {
        get: async (keys) => Object.fromEntries([keys].flat().map((key) => [key, state.storage[key]])),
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
      insertCSS: async () => {},
      removeCSS: async () => {},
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
  // The extension's own files, as the worker reads them from disk.
  globalThis.fetch = async (url) => {
    const file = url.replace('chrome-extension://stepcast/', '');
    return { text: async () => browser.files[file] ?? readFileSync(new URL(`../${file}`, import.meta.url), 'utf8') };
  };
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
  const step = { stepcast: 'step', kind: 'click', element: { tag: 'button' }, url: 'https://app.test/board', t: 1, protocol: PROTOCOL };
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
    const report = { stepcast: 'settle', watch: 3, state: 'quiet', protocol: PROTOCOL };
    assert.equal(listener(report, { tab: { id: 1 }, frameId: 0 }, () => {}), false);
    listener(report, { tab: { id: 1 }, frameId: 5 }, () => {});
    listener(report, { frameId: 0 }, () => {});
    assert.deepEqual(seen, [[1, 3, 'quiet']]);
  } finally {
    worker.recorder.onPageSettle = onPageSettle;
  }
  await worker.recorder.stopAll();
});

test("page changes reach the recorder from a tab's top frame only, and a tab not recorded is told so", async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const [listener] = browser.listeners.message;
  const seen = [];
  const onPage = worker.recorder.onPage;
  worker.recorder.onPage = (...args) => seen.push(args);
  try {
    const report = { stepcast: 'page', document: false, t: 5, how: 'push', url: 'https://app.test/x', protocol: PROTOCOL };
    const replies = [];
    assert.equal(listener(report, { tab: { id: 2 }, frameId: 0 }, (reply) => replies.push(reply)), false);
    listener(report, { tab: { id: 2 }, frameId: 5 }, (reply) => replies.push(reply));
    listener(report, { tab: { id: 1 }, frameId: 0 }, (reply) => replies.push(reply));
    listener(report, { frameId: 0 }, (reply) => replies.push(reply));
    assert.deepEqual(seen.map(([tabId, got]) => [tabId, got.url]), [[2, 'https://app.test/x'], [1, 'https://app.test/x']]);
    assert.deepEqual(replies, [{ recording: true }, { recording: true }, { recording: false }]);
  } finally {
    worker.recorder.onPage = onPage;
  }
  await worker.recorder.stopAll();
});

test('a frame that loads in a recorded tab gets the step listener', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const [listener] = browser.listeners.message;
  browser.scripts = [];
  const replies = [];
  assert.equal(listener({ stepcast: 'frame', protocol: PROTOCOL }, { tab: { id: 2 } }, (reply) => replies.push(reply)), false);
  listener({ stepcast: 'frame', protocol: PROTOCOL }, { tab: { id: 1 } }, (reply) => replies.push(reply));
  assert.deepEqual(replies, [{ recording: true }, { recording: false }]);
  await new Promise((resolve) => setTimeout(resolve, 600));
  // The settle watcher into its top document, the step listener into all its frames.
  assert.deepEqual(browser.scripts.map((script) => [script.target.tabId, Boolean(script.target.allFrames)]), [[2, false], [2, true]]);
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
  assert.deepEqual(status.tabs, [{ id: 2, title: 'Board', url: 'https://app.test/board', video: false, videoFailure: null, debugger: true, redact: true }]);
  // A recorded tab that just closed is left out.
  browser.tabs = [];
  assert.deepEqual((await worker.onPopupMessage({ popup: 'status' })).tabs, []);
});

test('the popup is told why a video asked for could not start', async () => {
  const worker = await startWorker();
  browser.chrome.runtime.sendMessage = async (message) => {
    browser.documentMessages.push(message);
    return message.type === 'start' ? { ok: false, error: 'this Chrome cannot encode WebM video' } : undefined;
  };
  await worker.onPopupMessage({ popup: 'start', tabId: 2, video: true });
  const [tab] = (await worker.onPopupMessage({ popup: 'status' })).tabs;
  assert.equal(tab.video, false);
  assert.equal(tab.videoFailure, 'could not start: this Chrome cannot encode WebM video');
  await worker.recorder.stopAll();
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

test('a start the host asks for films the tab only when told to', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', match: 'mail.test' });
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot']);
  assert.deepEqual(browser.documentMessages, []);
  await worker.onHostMessage({ type: 'start', match: 'app.test', video: true });
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot', 'session-start', 'shot', 'video-start']);
  assert.deepEqual(port().posted.at(-1), {
    type: 'video-start',
    session: port().posted[3].session,
    t: 5,
    source: 'tab',
    mime: 'video/webm;codecs=vp9',
  });
  const status = await worker.onPopupMessage({ popup: 'status' });
  assert.deepEqual(
    status.tabs.map((tab) => [tab.id, tab.video]),
    [[1, false], [2, true]],
  );
  await worker.recorder.stopAll().catch(() => {});
});

test('the popup asks for video with its toggle', async () => {
  const worker = await startWorker();
  assert.deepEqual(await worker.onPopupMessage({ popup: 'start', tabId: 2, video: true }), { ok: true });
  assert.equal(browser.documentMessages[0].type, 'start');
  assert.equal(browser.documentMessages[0].source, 'tab');
  assert.equal(worker.recorder.hasVideo(2), true);
});

test('the popup and the host turn redaction off only in as many words, and the session-start says so', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', match: 'mail.test', redact: false });
  assert.equal(port().posted[1].type, 'session-start');
  assert.equal(port().posted[1].redact, false);
  assert.equal(worker.recorder.isRedacted(1), false);
  assert.deepEqual(await worker.onPopupMessage({ popup: 'start', tabId: 2 }), { ok: true });
  const started = port().posted.filter((m) => m.type === 'session-start');
  assert.equal('redact' in started[1], false, 'on, and left out, unless asked');
  assert.equal(worker.recorder.isRedacted(2), true);
  const status = await worker.onPopupMessage({ popup: 'status' });
  assert.deepEqual(
    status.tabs.map((tab) => [tab.id, tab.redact]),
    [[1, false], [2, true]],
  );
  await worker.recorder.stopAll().catch(() => {});
  await worker.onPopupMessage({ popup: 'start', tabId: 2, redact: false });
  assert.equal(worker.recorder.isRedacted(2), false);
  await worker.recorder.stopAll().catch(() => {});
});

test('pieces of video reach the host only from the offscreen document', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', video: true });
  const session = port().posted[1].session;
  const [listener] = browser.listeners.message;
  const piece = { stepcast: 'video', type: 'chunk', session, t: 6, seq: 0, data: 'GkXfow==', protocol: PROTOCOL };
  const replies = [];
  assert.equal(listener(piece, { url: 'chrome-extension://stepcast/offscreen/video.html' }, (r) => replies.push(r)), false);
  listener(piece, { tab: { id: 2 }, url: 'https://app.test/board' }, (r) => replies.push(r));
  listener(piece, { url: 'chrome-extension://stepcast/popup/popup.html' }, (r) => replies.push(r));
  assert.deepEqual(replies, [{ ok: true }]);
  // A piece from a tab, of this worker's protocol, is not a mismatch: it is just not listened to.
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot', 'video-start', 'video-chunk']);
  assert.equal(worker.recorder.recording, true);
  assert.equal((await worker.onPopupMessage({ popup: 'status' })).mismatch, null);
  await worker.recorder.stopAll().catch(() => {});
});

test('a video the host stops saving is stopped in the document', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', video: true });
  const session = port().posted[1].session;
  const stopped = worker.onHostMessage({ type: 'video-stop', session, reason: 'the video reached its size limit' });
  assert.deepEqual(browser.documentMessages.at(-1), {
    target: 'stepcast-video',
    type: 'stop',
    session,
    reason: 'the video reached its size limit',
  });
  // The document hands over its last piece and ends.
  const [listener] = browser.listeners.message;
  const ended = { stepcast: 'video', type: 'ended', session, t: 9, reason: 'the video reached its size limit', protocol: PROTOCOL };
  listener(ended, { url: 'chrome-extension://stepcast/offscreen/video.html' }, () => {});
  await stopped;
  assert.deepEqual(port().posted.at(-1), { type: 'video-end', session, t: 9, reason: 'the video reached its size limit' });
  assert.equal(worker.recorder.recording, true, 'the recording goes on without the video');
});

test('a replay the host stops saving stops in the page', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const session = port().posted[1].session;
  const [listener] = browser.listeners.message;
  const batch = (seq) => ({ stepcast: 'replay', segment: 'seg', seq, events: [{ type: 3, timestamp: seq, data: {} }], units: 10, protocol: PROTOCOL });
  const replies = [];
  listener(batch(0), { tab: { id: 2 }, frameId: 0 }, (r) => replies.push(r));
  assert.equal(port().posted.at(-1).type, 'replay');
  const sent = port().posted.length;
  await worker.onHostMessage({ type: 'replay-stop', session });
  // The page's next batch is not sent, and its answer stops the page's recorder.
  listener(batch(1), { tab: { id: 2 }, frameId: 0 }, (r) => replies.push(r));
  assert.deepEqual(replies, [
    { recording: true, replay: true },
    { recording: true, replay: false },
  ]);
  assert.equal(port().posted.length, sent);
  assert.equal(worker.recorder.recording, true, 'the recording goes on without the replay');
  await worker.recorder.stopAll().catch(() => {});
});

test('a host from before the protocol, which never answers the hello, records nothing', async (t) => {
  browser.hostProtocol = null;
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 0 });
  const worker = await startWorker();
  const { NO_HOST_HELLO, HOST_HELLO_WAIT_MS, HOST_NOT_ANSWERED } = await import('../src/native-host.js');
  // A start the host forwards is decided at once, with no timer: a host of
  // this protocol answers the hello before it forwards any start.
  await worker.onHostMessage({ type: 'start', request: 3 });
  assert.equal(worker.host.helloWaiters.length, 0);
  assert.deepEqual(port().posted.at(-1), { type: 'error', error: NO_HOST_HELLO, request: 3 });
  assert.match(NO_HOST_HELLO, /stepcast app is older than this extension/);
  assert.equal(worker.recorder.recording, false);
  // The popup meanwhile says the app has not answered yet, not that it is old.
  const early = await worker.onPopupMessage({ popup: 'status' });
  assert.equal(early.mismatch, null);
  assert.equal(early.waiting, HOST_NOT_ANSWERED);
  t.mock.timers.tick(HOST_HELLO_WAIT_MS);
  const late = await worker.onPopupMessage({ popup: 'status' });
  assert.equal(late.mismatch, NO_HOST_HELLO);
  assert.equal(late.waiting, null);
  assert.deepEqual(await worker.onPopupMessage({ popup: 'start', tabId: 2 }), { ok: false, error: NO_HOST_HELLO });
});

test('a host slow to answer its hello is not blamed by a start it forwards after answering', async (t) => {
  browser.hostProtocol = null;
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 0 });
  const worker = await startWorker();
  // Its hello comes well past the 2 s the extension used to wait.
  t.mock.timers.tick(5000);
  port().deliver({ type: 'hello', protocol: PROTOCOL, version: '0.1.0' });
  assert.equal((await worker.onPopupMessage({ popup: 'status' })).waiting, null);
  t.mock.timers.reset();
  await worker.onHostMessage({ type: 'start', request: 7 });
  assert.ok(port().types().includes('session-start'));
  assert.ok(!port().posted.some((message) => message.type === 'error'));
  await worker.recorder.stopAll();
});

test('a popup start waits for a host still starting and records once it answers', async (t) => {
  browser.hostProtocol = null;
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 0 });
  const worker = await startWorker();
  const started = worker.onPopupMessage({ popup: 'start', tabId: 2 });
  while (worker.host.helloWaiters.length === 0) await new Promise((resolve) => setImmediate(resolve));
  t.mock.timers.tick(3000);
  port().deliver({ type: 'hello', protocol: PROTOCOL, version: '0.1.0' });
  t.mock.timers.reset();
  assert.deepEqual(await started, { ok: true });
  await worker.recorder.stopAll();
});

test('the on-disk protocol is read from the real messages.js, and as leniently as the Rust guard', async () => {
  const worker = await startWorker();
  const real = readFileSync(new URL('../src/messages.js', import.meta.url), 'utf8');
  assert.equal(worker.parseProtocol(real), PROTOCOL);
  for (const line of ['export const PROTOCOL = 3 ;', 'export const PROTOCOL = 3; ', '  export const PROTOCOL = 3;', 'export const PROTOCOL = 3;\r']) {
    assert.equal(worker.parseProtocol(`// head\n${line}\n// tail`), 3, JSON.stringify(line));
  }
  assert.equal(worker.parseProtocol('export const PROTOCOL = three;'), null);
});

test('files on disk with a space before the semicolon are still checked', async () => {
  browser.files['src/messages.js'] = `export const PROTOCOL = ${PROTOCOL + 1} ;\n`;
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', request: 9 });
  assert.deepEqual(port().posted.at(-1), { type: 'error', error: worker.workerMismatch(PROTOCOL + 1), request: 9 });
});

test('a host of another protocol records nothing, and the popup says which side to update', async () => {
  browser.hostProtocol = PROTOCOL + 1;
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', request: 4 });
  const refused = port().posted.at(-1);
  assert.equal(refused.request, 4);
  // The files on disk match this worker, so it is the folder that is old: a Reload alone would not do.
  assert.match(refused.error, /this stepcast extension is older than the stepcast app .*the folder chrome:\/\/extensions loads stepcast from is out of date\. Update it to the same version as the app .*then click Reload on stepcast$/);
  const status = await worker.onPopupMessage({ popup: 'status' });
  assert.equal(status.mismatch, refused.error);
  assert.deepEqual(await worker.onPopupMessage({ popup: 'start', tabId: 2 }), { ok: false, error: refused.error });
  assert.equal(worker.recorder.recording, false);
});

test('the popup has no mismatch to show with a host of the same protocol', async () => {
  const worker = await startWorker();
  assert.equal((await worker.onPopupMessage({ popup: 'status' })).mismatch, null);
});

test('a page script of another protocol, read from newer files, stops the recording and every start after it', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const [listener] = browser.listeners.message;
  const replies = [];
  // From a page script of before the field: it sends no protocol.
  const step = { stepcast: 'step', kind: 'click', element: { tag: 'button' }, url: 'https://app.test/board', t: 1 };
  assert.equal(listener(step, { tab: { id: 2 } }, (reply) => replies.push(reply)), false);
  // The page script stops itself.
  assert.deepEqual(replies, [{ recording: false, replay: false }]);
  const mismatch = worker.workerMismatch(1);
  assert.match(mismatch, /files \(protocol 1\) do not match the code Chrome runs for it .*click Reload on stepcast/);
  // The host is told, the step is not passed on, and the recording is saved with why it ended.
  assert.deepEqual(port().posted[3], { type: 'error', error: mismatch });
  while (worker.recorder.recording) await new Promise((resolve) => setImmediate(resolve));
  assert.equal(port().posted.at(-1).type, 'session-end');
  assert.equal(port().posted.at(-1).reason, mismatch);
  assert.ok(!port().types().includes('step'));
  // Only once.
  listener({ ...step, protocol: PROTOCOL + 1 }, { tab: { id: 2 } }, () => {});
  assert.equal(port().types().filter((type) => type === 'error').length, 1);
  await worker.onHostMessage({ type: 'start', request: 5 });
  assert.deepEqual(port().posted.at(-1), { type: 'error', error: mismatch, request: 5 });
  assert.equal((await worker.onPopupMessage({ popup: 'status' })).mismatch, mismatch);
});

test('the offscreen document of another protocol is not listened to', async (t) => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start', video: true });
  const session = port().posted[1].session;
  const [listener] = browser.listeners.message;
  const replies = [];
  // The video's stop waits for the document's end, which is not listened to either: its timer runs out.
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const piece = { stepcast: 'video', type: 'chunk', session, t: 6, seq: 0, data: 'GkXfow==', protocol: PROTOCOL + 1 };
  listener(piece, { url: 'chrome-extension://stepcast/offscreen/video.html' }, (reply) => replies.push(reply));
  // Answered, so the document goes on to its end.
  assert.deepEqual(replies, [{ ok: true }]);
  const mismatch = worker.workerMismatch(PROTOCOL + 1);
  assert.equal(port().posted.find((message) => message.type === 'error').error, mismatch);
  listener({ ...piece, type: 'ended', reason: 'stopped' }, { url: 'chrome-extension://stepcast/offscreen/video.html' }, () => {});
  // The stop gives the step listener its grace (200 ms) before it ends the video.
  while (port().posted.at(-1).label !== 'end') await new Promise((resolve) => setImmediate(resolve));
  t.mock.timers.tick(200);
  while (!browser.documentMessages.some((message) => message.type === 'stop')) await new Promise((resolve) => setImmediate(resolve));
  t.mock.timers.tick(3000);
  while (worker.recorder.recording || port().posted.at(-1).type !== 'session-end') await new Promise((resolve) => setImmediate(resolve));
  // The recording ends with why, its video without the pieces of the other protocol.
  assert.ok(!port().types().includes('video-chunk'));
  assert.deepEqual(port().posted.at(-1), { type: 'session-end', session, t: port().posted.at(-1).t, reason: mismatch });
  assert.equal(port().posted.find((message) => message.type === 'video-end').reason, 'the last second of video did not arrive in time');
});

test('a page message of a type this worker does not know is checked too', async () => {
  const worker = await startWorker();
  await worker.onHostMessage({ type: 'start' });
  const [listener] = browser.listeners.message;
  const replies = [];
  // Of this worker's protocol: nothing to say about it.
  listener({ stepcast: 'scroll', protocol: PROTOCOL }, { tab: { id: 2 } }, (reply) => replies.push(reply));
  assert.equal(worker.recorder.recording, true);
  assert.ok(!port().types().includes('error'));
  // From newer page scripts, which sent a type this worker has never heard of.
  listener({ stepcast: 'scroll', protocol: PROTOCOL + 1 }, { tab: { id: 2 } }, (reply) => replies.push(reply));
  assert.deepEqual(replies, [{ recording: false, replay: false }]);
  const mismatch = worker.workerMismatch(PROTOCOL + 1);
  assert.deepEqual(port().posted.find((message) => message.type === 'error'), { type: 'error', error: mismatch });
  while (worker.recorder.recording) await new Promise((resolve) => setImmediate(resolve));
  assert.equal(port().posted.at(-1).reason, mismatch);
});

test('files on disk of another protocol than the running worker are found before a start', async () => {
  const worker = await startWorker();
  // The folder was updated while Chrome kept running the old worker.
  browser.files['src/messages.js'] = `// newer\nexport const PROTOCOL = ${PROTOCOL + 1};\n`;
  await worker.onHostMessage({ type: 'start', request: 6 });
  const mismatch = worker.workerMismatch(PROTOCOL + 1);
  assert.deepEqual(port().posted.slice(1), [
    { type: 'error', error: mismatch },
    { type: 'error', error: mismatch, request: 6 },
  ]);
  assert.equal(worker.recorder.recording, false);
  assert.deepEqual(await worker.onPopupMessage({ popup: 'start', tabId: 2 }), { ok: false, error: mismatch });
});

test('the popup says to reload when the files on disk are newer, not that the folder is old', async () => {
  // A folder updated while Chrome ran the old worker, for an app updated with it.
  browser.hostProtocol = PROTOCOL + 1;
  const worker = await startWorker();
  browser.files['src/messages.js'] = `export const PROTOCOL = ${PROTOCOL + 1};\n`;
  const status = await worker.onPopupMessage({ popup: 'status' });
  assert.equal(status.mismatch, worker.workerMismatch(PROTOCOL + 1));
  assert.match(status.mismatch, /click Reload on stepcast$/);
  // Asking is not starting: the host is told nothing yet.
  assert.deepEqual(port().types(), ['hello']);
});

test('files that cannot be read do not keep a start from recording', async () => {
  const worker = await startWorker();
  globalThis.fetch = async () => {
    throw new TypeError('Failed to fetch');
  };
  await worker.onHostMessage({ type: 'start' });
  assert.deepEqual(port().types(), ['hello', 'session-start', 'shot']);
  await worker.recorder.stopAll();
});

test('with a DevTools window focused last, a start records the active tab of the current window', async () => {
  const worker = await startWorker();
  const query = browser.chrome.tabs.query;
  browser.chrome.tabs.query = async (info) => (info.lastFocusedWindow ? [] : query(info));
  await worker.onHostMessage({ type: 'start' });
  assert.equal(port().posted[1].url, 'https://app.test/board');
});
