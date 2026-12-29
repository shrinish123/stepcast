// src/video.js against a fake Chrome and a fake offscreen document: each
// video starts by tab capture or by screencast, its pieces reach the host in
// order, and it has ended, last piece sent, before a stop resolves.

import assert from 'node:assert/strict';
import { beforeEach, mock, test } from 'node:test';
import { VideoCapture } from '../src/video.js';

const tick = () => new Promise((resolve) => setImmediate(resolve));

/** Waits until `predicate` holds, up to about two seconds. */
async function until(predicate) {
  for (let i = 0; i < 200 && !predicate(); i += 1) await new Promise((resolve) => setTimeout(resolve, 10));
  assert.ok(predicate(), 'timed out waiting');
}

/** A promise to resolve by hand. */
function deferred() {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

let fake;

function fakeChrome() {
  const state = {
    /** Messages to the offscreen document, and when each was sent. */
    toDocument: [],
    sentAt: new Map(),
    documentOpen: false,
    created: 0,
    closed: 0,
    commands: [],
    /** Tab capture refuses (the extension was not invoked on the tab) when set. */
    captureRefused: false,
    /** The document's reply to 'start', and a gate it waits for. */
    startReply: { ok: true, t: 1000, mime: 'video/webm;codecs=vp9' },
    startGate: null,
    /** The tab is not the one its window shows: Chrome sends it no screencast frames. */
    hidden: false,
  };
  state.chrome = {
    runtime: {
      getURL: (path) => `chrome-extension://stepcast/${path}`,
      getContexts: async () => (state.documentOpen ? [{}] : []),
      async sendMessage(message) {
        state.toDocument.push(message);
        state.sentAt.set(message, Date.now());
        if (message.type !== 'start') return undefined;
        if (state.startGate) await state.startGate.promise;
        return state.startReply;
      },
    },
    offscreen: {
      async createDocument(options) {
        state.created += 1;
        state.createdWith = options;
        state.documentOpen = true;
      },
      async closeDocument() {
        state.closed += 1;
        state.documentOpen = false;
      },
    },
    tabCapture: {
      async getMediaStreamId({ targetTabId }) {
        if (state.captureRefused) throw new Error('Extension has not been invoked for the current page (see activeTab permission).');
        return `stream-for-${targetTabId}`;
      },
    },
    tabs: { get: async (id) => ({ id, width: 1600, height: 1000, active: !state.hidden }) },
    debugger: {
      async sendCommand(target, method, params) {
        state.commands.push([method, params]);
        if (method === 'Page.captureScreenshot') {
          if (state.captureGate) await state.captureGate.promise;
          // A screencast frame answers the capture, as Chrome sends one, when told to.
          if (state.onCapture) state.onCapture();
          return { data: state.captureData ? state.captureData() : `/9j/frame${state.commands.length}` };
        }
        return {};
      },
    },
  };
  return state;
}

const session = { id: 's1', target: { tabId: 7 } };

/** What the host was sent, by type. */
function fakeHost() {
  const sent = [];
  return { sent, post: (message) => sent.push(message) && true, types: () => sent.map((m) => m.type) };
}

const fromDocument = (type, fields) => ({ stepcast: 'video', type, session: 's1', ...fields });
const documentTypes = () => fake.toDocument.map((m) => m.type);

beforeEach(() => {
  fake = fakeChrome();
  globalThis.chrome = fake.chrome;
});

test('a tab the person invoked the extension on is filmed by tab capture', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  assert.equal(await video.start(session, host.post), 'tab');
  assert.equal(fake.created, 1);
  assert.deepEqual(fake.createdWith.reasons, ['USER_MEDIA']);
  assert.deepEqual(fake.toDocument[0], {
    target: 'stepcast-video',
    type: 'start',
    session: 's1',
    source: 'tab',
    streamId: 'stream-for-7',
    // The tab's shape, scaled into 1280 × 800.
    size: { width: 1280, height: 800 },
  });
  assert.deepEqual(host.sent, [{ type: 'video-start', session: 's1', t: 1000, source: 'tab', mime: 'video/webm;codecs=vp9' }]);
  assert.equal(video.has('s1'), true);
  assert.deepEqual(fake.commands, [], 'no screencast');
});

test('pieces reach the host in order, and a stop resolves once the video ended', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  await video.start(session, host.post);
  video.onDocumentMessage(fromDocument('chunk', { t: 2000, seq: 0, data: 'GkXfow==' }));
  let stopped = false;
  const stopping = video.stop('s1').then(() => {
    stopped = true;
  });
  assert.deepEqual(fake.toDocument.at(-1), { target: 'stepcast-video', type: 'stop', session: 's1', reason: 'stopped' });
  await tick();
  assert.equal(stopped, false, 'the last piece is still on its way');
  video.onDocumentMessage(fromDocument('chunk', { t: 2500, seq: 1, data: 'AAAA' }));
  video.onDocumentMessage(fromDocument('ended', { t: 2600, reason: 'stopped' }));
  await stopping;
  assert.deepEqual(host.types(), ['video-start', 'video-chunk', 'video-chunk', 'video-end']);
  assert.deepEqual(host.sent[2], { type: 'video-chunk', session: 's1', t: 2500, seq: 1, data: 'AAAA' });
  assert.deepEqual(host.sent[3], { type: 'video-end', session: 's1', t: 2600, reason: 'stopped' });
  assert.equal(video.has('s1'), false);
  await tick();
  assert.equal(fake.closed, 1, 'the document closes after the last video');
});

test('a stop gives up on a document that never says the video ended', async () => {
  const video = new VideoCapture({ stopTimeoutMs: 20 });
  const host = fakeHost();
  await video.start(session, host.post);
  await video.stop('s1');
  assert.equal(host.sent.at(-1).type, 'video-end');
  assert.match(host.sent.at(-1).reason, /did not arrive in time/);
  // A late end is ignored.
  video.onDocumentMessage(fromDocument('ended', { t: 1, reason: 'stopped' }));
  assert.equal(host.types().filter((type) => type === 'video-end').length, 1);
});

test('a tab the extension was not invoked on is filmed by screencast, at most 5 frames a second', async () => {
  mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 10_000 });
  try {
    fake.captureRefused = true;
    const video = new VideoCapture();
    const host = fakeHost();
    assert.equal(await video.start(session, host.post), 'screencast');
    assert.equal(fake.toDocument[0].source, 'screencast');
    assert.equal(fake.toDocument[0].streamId, null);
    assert.deepEqual(fake.commands, [['Page.startScreencast', { format: 'jpeg', quality: 70, maxWidth: 1280, maxHeight: 800 }]]);

    video.onScreencastFrame('s1', { data: '/9j/', sessionId: 1 });
    assert.deepEqual(fake.toDocument.at(-1), { target: 'stepcast-video', type: 'frame', session: 's1', data: '/9j/' });
    // The first frame is acknowledged at once: none came before it.
    mock.timers.tick(0);
    assert.deepEqual(fake.commands.at(-1), ['Page.screencastFrameAck', { sessionId: 1 }]);
    // The next one 50 ms later waits until 200 ms have passed since.
    mock.timers.tick(50);
    video.onScreencastFrame('s1', { data: '/9j/', sessionId: 2 });
    mock.timers.tick(100);
    assert.equal(fake.commands.at(-1)[1].sessionId, 1);
    mock.timers.tick(50);
    assert.deepEqual(fake.commands.at(-1), ['Page.screencastFrameAck', { sessionId: 2 }]);

    const stopping = video.stop('s1', 'its tab was closed');
    assert.deepEqual(fake.commands.at(-1), ['Page.stopScreencast', undefined]);
    // Frames after the stop are not passed on.
    video.onScreencastFrame('s1', { data: '/9j/', sessionId: 3 });
    assert.equal(fake.toDocument.at(-1).type, 'stop');
    assert.equal(fake.toDocument.at(-1).reason, 'its tab was closed');
    video.onDocumentMessage(fromDocument('ended', { t: 3, reason: 'its tab was closed' }));
    await stopping;
  } finally {
    mock.timers.reset();
  }
});

test('a video that cannot start is told to the host, and the document closes', async () => {
  fake.startReply = { ok: false, error: 'Permission denied' };
  const video = new VideoCapture();
  const host = fakeHost();
  assert.equal(await video.start(session, host.post), null);
  assert.deepEqual(host.types(), ['video-end']);
  assert.equal(host.sent[0].reason, 'could not start: Permission denied');
  assert.equal(video.has('s1'), false);
  await tick();
  assert.equal(fake.documentOpen, false);
});

test('a failure nobody read is dropped once its session stops', async () => {
  fake.startReply = { ok: false, error: 'Permission denied' };
  const video = new VideoCapture();
  assert.equal(await video.start(session, fakeHost().post), null);
  // The session ended before anyone asked why.
  await video.stop('s1', 'stopped');
  assert.equal(video.takeFailure('s1'), null);
  assert.equal(video.failures.size, 0);
});

test('a document that does not answer in time is a video that could not start', async () => {
  fake.startGate = deferred();
  const video = new VideoCapture({ startTimeoutMs: 10 });
  const host = fakeHost();
  assert.equal(await video.start(session, host.post), null);
  assert.match(host.sent[0].reason, /^could not start: the tab capture did not start in time/);
  // In case it starts after all, it is told to stop.
  assert.equal(documentTypes().at(-1), 'stop');
});

test('a stop while the video starts stops it once it has', async () => {
  fake.startGate = deferred();
  const video = new VideoCapture();
  const host = fakeHost();
  const starting = video.start(session, host.post);
  await tick();
  const stopping = video.stop('s1');
  assert.deepEqual(documentTypes(), ['start'], 'the document has nothing to stop yet');
  fake.startGate.resolve();
  await starting;
  assert.deepEqual(documentTypes(), ['start', 'stop']);
  video.onDocumentMessage(fromDocument('ended', { t: 5, reason: 'stopped' }));
  await stopping;
  assert.deepEqual(host.types(), ['video-start', 'video-end']);
});

test('a piece that comes before the video-start waits for it', async () => {
  fake.startGate = deferred();
  const video = new VideoCapture();
  const host = fakeHost();
  const starting = video.start(session, host.post);
  await tick();
  video.onDocumentMessage(fromDocument('chunk', { t: 1, seq: 0, data: 'GkXfow==' }));
  assert.deepEqual(host.sent, []);
  fake.startGate.resolve();
  await starting;
  assert.deepEqual(host.types(), ['video-start', 'video-chunk']);
});

test('pieces of a video this worker does not know stop it', () => {
  const video = new VideoCapture();
  video.onDocumentMessage({ stepcast: 'video', type: 'chunk', session: 'old', t: 1, seq: 4, data: 'AAAA' });
  assert.deepEqual(fake.toDocument, [{ target: 'stepcast-video', type: 'stop', session: 'old', reason: 'unknown recording' }]);
});

test('a discarded video sends the host nothing more', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  await video.start(session, host.post);
  video.discard('s1');
  video.onDocumentMessage(fromDocument('chunk', { t: 1, seq: 0, data: 'AAAA' }));
  video.onDocumentMessage(fromDocument('ended', { t: 2, reason: 'the stepcast app disconnected' }));
  assert.deepEqual(host.types(), ['video-start']);
  assert.equal(documentTypes().at(-1), 'stop');
});

test('a worker that starts closes the document a previous one left', async () => {
  fake.documentOpen = true;
  await new VideoCapture().closeOrphans();
  assert.equal(fake.closed, 1);
  // Nothing to close, and no offscreen API at all, are both fine.
  await new VideoCapture().closeOrphans();
  globalThis.chrome = {};
  await new VideoCapture().closeOrphans();
  assert.equal(fake.closed, 1);
});

test('the document is opened once for two videos and closed after the last', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  await Promise.all([video.start(session, host.post), video.start({ id: 's2', target: { tabId: 8 } }, host.post)]);
  assert.equal(fake.created, 1);
  video.onDocumentMessage(fromDocument('ended', { t: 1, reason: 'stopped' }));
  await tick();
  assert.equal(fake.closed, 0, 'one video is still recording');
  video.onDocumentMessage({ stepcast: 'video', type: 'ended', session: 's2', t: 2, reason: 'stopped' });
  await tick();
  assert.equal(fake.closed, 1);
});

test('a screencast starts its frames before the document answers, as the recorder starts at the first one', async () => {
  fake.captureRefused = true;
  fake.startGate = deferred();
  const video = new VideoCapture();
  const host = fakeHost();
  const starting = video.start(session, host.post);
  while (fake.commands.length === 0) await tick();
  assert.equal(fake.commands[0][0], 'Page.startScreencast');
  // The first frame goes to the document while the start is pending.
  video.onScreencastFrame('s1', { data: '/9j/', sessionId: 1 });
  assert.equal(fake.toDocument.at(-1).type, 'frame');
  assert.deepEqual(host.sent, []);
  fake.startGate.resolve();
  assert.equal(await starting, 'screencast');
  assert.deepEqual(host.types(), ['video-start']);
  // Its pending acknowledgement goes with it.
  video.discard('s1');
});

test('a hidden tab, which gets no screencast frames, is filmed from frames captured one by one', async () => {
  fake.captureRefused = true;
  fake.hidden = true;
  fake.startGate = deferred();
  const video = new VideoCapture();
  const host = fakeHost();
  const starting = video.start(session, host.post);
  // The first frame is captured at once, so the document can start without a screencast frame.
  while (!fake.toDocument.some((m) => m.type === 'frame')) await tick();
  assert.deepEqual(
    fake.commands.map(([method]) => method),
    ['Page.startScreencast', 'Page.captureScreenshot'],
  );
  assert.deepEqual(fake.commands[1][1], { format: 'jpeg', quality: 70 });
  assert.match(fake.toDocument.find((m) => m.type === 'frame').data, /^\/9j\/frame/);
  fake.startGate.resolve();
  assert.equal(await starting, 'screencast');
  assert.deepEqual(host.types(), ['video-start']);
  // More come while it stays hidden, POLL_FPS a second...
  await new Promise((resolve) => setTimeout(resolve, 600));
  const captures = () => fake.commands.filter(([method]) => method === 'Page.captureScreenshot').length;
  assert.equal(captures(), 2);
  // ...none once it is shown, where the screencast's own frames come...
  fake.hidden = false;
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.equal(captures(), 2);
  // ...and none after the stop.
  fake.hidden = true;
  const stopped = video.stop('s1');
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.equal(captures(), 2);
  video.onDocumentMessage({ type: 'ended', session: 's1', t: 2000, reason: 'stopped' });
  await stopped;
});

const captures = () => fake.commands.filter(([method]) => method === 'Page.captureScreenshot').length;
const framesSent = () => fake.toDocument.filter((m) => m.type === 'frame').map((m) => m.data);

test('a capture of a hidden tab that Chrome answers with a screencast frame sends that frame alone', async () => {
  fake.captureRefused = true;
  fake.hidden = true;
  const video = new VideoCapture();
  const host = fakeHost();
  let n = 0;
  fake.onCapture = () => {
    n += 1;
    video.onScreencastFrame('s1', { data: `/9j/screencast${n}`, sessionId: n });
  };
  await video.start(session, host.post);
  await new Promise((resolve) => setTimeout(resolve, 700));
  // Each capture's picture stays out: one frame of each moment, at the screencast's size.
  assert.ok(captures() >= 2, String(captures()));
  assert.deepEqual(framesSent(), Array.from({ length: n }, (_, i) => `/9j/screencast${i + 1}`));
  video.discard('s1');
});

test('a hidden tab whose picture stays the same is asked less and less often, and never sent the same frame twice', async () => {
  fake.captureRefused = true;
  fake.hidden = true;
  fake.captureData = () => '/9j/still';
  const video = new VideoCapture();
  const host = fakeHost();
  await video.start(session, host.post);
  // 500 ms, then 1 s, then 2 s between asks: in 2.5 s, three captures at most (a steady 2 a second would be six).
  await new Promise((resolve) => setTimeout(resolve, 2500));
  assert.ok(captures() <= 4, String(captures()));
  assert.deepEqual(framesSent(), ['/9j/still']);
  video.discard('s1');
});

test('a hidden tab still for 9 s is filmed within 800 ms of a step, and every half second for a while after', async () => {
  fake.captureRefused = true;
  fake.hidden = true;
  let picture = '/9j/still';
  fake.captureData = () => picture;
  const video = new VideoCapture();
  const host = fakeHost();
  await video.start(session, host.post);
  await new Promise((resolve) => setTimeout(resolve, 9000));
  // The back-off has reached its cap: a capture every 2 s at most.
  const idle = captures();
  assert.ok(idle <= 8, `${idle} captures while still`);
  // The agent clicks; the page changes.
  const stepAt = Date.now();
  picture = '/9j/after-click';
  video.activity('s1');
  const sentAt = () => fake.sentAt.get(fake.toDocument.find((m) => m.type === 'frame' && m.data === '/9j/after-click'));
  await until(() => sentAt() !== undefined);
  assert.ok(sentAt() - stepAt < 800, `${sentAt() - stepAt} ms after the step`);
  // A toast that comes and goes within the next seconds is filmed too.
  await new Promise((resolve) => setTimeout(resolve, 900));
  picture = '/9j/toast';
  await new Promise((resolve) => setTimeout(resolve, 600));
  picture = '/9j/toast-gone';
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.deepEqual(framesSent().slice(-3), ['/9j/after-click', '/9j/toast', '/9j/toast-gone']);
  video.discard('s1');
});

test('a hidden tab whose captures get no screencast frame sends their own pictures at once', async () => {
  fake.captureRefused = true;
  fake.hidden = true;
  const video = new VideoCapture();
  const host = fakeHost();
  await video.start(session, host.post);
  await new Promise((resolve) => setTimeout(resolve, 1500));
  // The first waits 300 ms for a screencast frame; once none came, the
  // others do not: captures at about 0, 0.8 and 1.3 s (with the wait each
  // time, the third would come at 1.6 s).
  assert.equal(captures(), 3);
  assert.equal(framesSent().length, 3);
  video.discard('s1');
});

test('a screencast frame that answers a capture late is not sent beside its picture', async () => {
  fake.captureRefused = true;
  fake.hidden = true;
  const video = new VideoCapture();
  const host = fakeHost();
  fake.onCapture = () => setTimeout(() => video.onScreencastFrame('s1', { data: '/9j/late-answer', sessionId: 1 }), 320);
  await video.start(session, host.post);
  await new Promise((resolve) => setTimeout(resolve, 700));
  assert.equal(framesSent().includes('/9j/late-answer'), false);
  video.discard('s1');
});

test('a capture of a hidden tab that does not answer is not asked again until it does', async () => {
  fake.captureRefused = true;
  fake.hidden = true;
  fake.captureGate = deferred();
  const video = new VideoCapture();
  const host = fakeHost();
  await video.start(session, host.post);
  await new Promise((resolve) => setTimeout(resolve, 1200));
  assert.equal(captures(), 1, 'one capture in flight, none piled up behind it');
  // Once it answers, the next comes at the usual interval.
  fake.captureGate.resolve();
  fake.captureGate = null;
  await until(() => captures() === 2);
  video.discard('s1');
});

test('a shown tab is filmed from the screencast alone', async () => {
  fake.captureRefused = true;
  const video = new VideoCapture();
  const host = fakeHost();
  await video.start(session, host.post);
  await new Promise((resolve) => setTimeout(resolve, 600));
  assert.equal(captures(), 0);
  video.discard('s1');
});

test('a screencast that never sends a frame is a video that could not start', async () => {
  fake.captureRefused = true;
  fake.startGate = deferred();
  const video = new VideoCapture({ startTimeoutMs: 10 });
  const host = fakeHost();
  assert.equal(await video.start(session, host.post), null);
  assert.match(host.sent[0].reason, /no frame came from the tab in time \(Chrome paints no frames for a hidden tab\)/);
  assert.deepEqual(fake.commands.map(([method]) => method), ['Page.startScreencast', 'Page.stopScreencast']);
});

test('a video whose stop gave up before it started says nothing more to the host', async () => {
  fake.startGate = deferred();
  const video = new VideoCapture({ stopTimeoutMs: 10 });
  const host = fakeHost();
  const starting = video.start(session, host.post);
  await tick();
  await video.stop('s1');
  assert.deepEqual(host.types(), ['video-end']);
  assert.equal(host.sent[0].reason, 'the recording stopped before the video began');
  fake.startGate.resolve();
  assert.equal(await starting, null);
  assert.deepEqual(host.types(), ['video-end'], 'no video-start after its end');
  assert.equal(documentTypes().at(-1), 'stop', 'the document stops it');
});

test('without the debugger a tab that tab capture refuses gets no video, and the host hears why', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  fake.captureRefused = true;
  assert.equal(await video.start(session, host.post, { noScreencast: 'the tab is recorded without the debugger' }), null);
  assert.deepEqual(host.types(), ['video-end']);
  assert.match(host.sent[0].reason, /could not start: the tab is recorded without the debugger/);
  assert.deepEqual(fake.commands, [], 'no screencast was asked for');
  assert.equal(video.has('s1'), false);
});

test('without the debugger or tab capture, a video the recorder will start later tells nothing yet, and can start then', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  fake.captureRefused = true;
  assert.equal(await video.start(session, host.post, { noScreencast: 'the tab is recorded without the debugger', later: () => true }), 'later');
  assert.deepEqual(host.types(), []);
  assert.deepEqual(fake.commands, [], 'no screencast was asked for');
  assert.equal(documentTypes().includes('start'), false);
  assert.equal(video.has('s1'), false);
  assert.equal(video.takeFailure('s1'), null);
  // The debugger is back: it starts as a screencast, and the host hears of it now.
  assert.equal(await video.start(session, host.post, { later: () => false }), 'screencast');
  assert.deepEqual(host.types(), ['video-start']);
  await video.stop('s1');
});

test('a screencast whose debugger is cut off before its first frame waits for it, and starts once it is back', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  fake.captureRefused = true;
  fake.startGate = deferred();
  const started = video.start(session, host.post, { later: () => true });
  await until(() => fake.commands.some(([method]) => method === 'Page.startScreencast'));
  await video.debuggerLost('s1', 'Chrome cut off the debugger, which films the video of a recording an agent starts');
  // Not stopped: it waits, and nothing is told to the host yet.
  assert.equal(documentTypes().includes('stop'), false);
  assert.deepEqual(host.types(), []);
  await video.debuggerBack('s1');
  assert.equal(fake.commands.filter(([method]) => method === 'Page.startScreencast').length, 2);
  fake.startGate.resolve();
  assert.equal(await started, 'screencast');
  assert.deepEqual(host.types(), ['video-start']);
  await video.stop('s1');
});

test('a screencast cut off after its first frame, before it was announced, is paused, not stopped', async () => {
  const video = new VideoCapture({ resumeWindowMs: 10_000 });
  const host = fakeHost();
  fake.captureRefused = true;
  fake.startGate = deferred();
  const started = video.start(session, host.post, { later: () => true });
  await until(() => fake.commands.some(([method]) => method === 'Page.startScreencast'));
  await video.debuggerLost('s1', 'Chrome cut off the debugger');
  fake.startGate.resolve();
  assert.equal(await started, 'screencast');
  assert.deepEqual(host.types(), ['video-start']);
  assert.equal(documentTypes().includes('stop'), false);
  await video.debuggerBack('s1');
  assert.equal(fake.commands.filter(([method]) => method === 'Page.startScreencast').length, 2);
  await video.stop('s1');
});

test('a start the debugger was cut off during, never answered, is started again later under a new name in the document', async () => {
  const video = new VideoCapture({ startTimeoutMs: 30 });
  const host = fakeHost();
  fake.captureRefused = true;
  fake.startGate = deferred();
  const first = video.start(session, host.post, { later: () => true });
  await until(() => fake.commands.some(([method]) => method === 'Page.startScreencast'));
  await video.debuggerLost('s1', 'Chrome cut off the debugger');
  assert.equal(await first, 'later');
  assert.deepEqual(host.types(), []);
  // The document is told to drop it, by its own name.
  assert.deepEqual(fake.toDocument.find((m) => m.type === 'stop')?.session, 's1');
  fake.startGate.resolve();
  fake.startGate = null;
  assert.equal(await video.start(session, host.post, { later: () => false }), 'screencast');
  const starts = fake.toDocument.filter((m) => m.type === 'start').map((m) => m.session);
  assert.deepEqual(starts, ['s1', 's1#2']);
  // The end of the first, coming late from the document, is not the second's.
  video.onDocumentMessage(fromDocument('ended', { t: 5, reason: 'the recording stopped before the video began' }));
  assert.equal(video.has('s1'), true);
  assert.deepEqual(host.types(), ['video-start']);
  await video.stop('s1');
});

test('a video stopped while it starts says why, not that it was stopped', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  fake.captureRefused = true;
  fake.startGate = deferred();
  const started = video.start(session, host.post);
  await until(() => fake.commands.some(([method]) => method === 'Page.startScreencast'));
  video.stop('s1', 'the host saves no more video');
  fake.startGate.resolve();
  await started;
  assert.equal(fake.toDocument.find((m) => m.type === 'stop')?.reason, 'the host saves no more video');
});

test('a video that cannot start says why in words of its own, not Chrome\'s', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  fake.chrome.offscreen.createDocument = async () => {
    throw new Error('Only a single offscreen document may be created.');
  };
  assert.equal(await video.start(session, host.post), null);
  assert.match(host.sent[0].reason, /^could not start: Chrome did not open the page of this extension that encodes the video$/);
});

test('without the debugger tab capture still films the tab', async () => {
  const video = new VideoCapture();
  const host = fakeHost();
  assert.equal(await video.start(session, host.post, { noScreencast: 'the tab is recorded without the debugger' }), 'tab');
  // And the debugger going later leaves it alone.
  await video.debuggerLost('s1', 'Chrome cut off the debugger');
  assert.equal(video.has('s1'), true);
  assert.equal(documentTypes().includes('stop'), false);
});

test('a screencast whose debugger does not come back in time stops, with the reason', async () => {
  const video = new VideoCapture({ stopTimeoutMs: 20, resumeWindowMs: 30 });
  const host = fakeHost();
  fake.captureRefused = true;
  assert.equal(await video.start(session, host.post), 'screencast');
  await video.debuggerLost('s1', 'Chrome cut off the debugger');
  // Paused, not stopped: the document holds the last picture meanwhile.
  assert.equal(video.has('s1'), true);
  assert.equal(documentTypes().includes('stop'), false);
  await until(() => !video.has('s1'));
  assert.deepEqual(fake.toDocument.find((m) => m.type === 'stop'), { target: 'stepcast-video', type: 'stop', session: 's1', reason: 'Chrome cut off the debugger' });
  assert.equal(host.sent.at(-1).type, 'video-end');
});

test('a screencast cut off by another extension\'s frame goes on when the debugger comes back', async () => {
  const video = new VideoCapture({ stopTimeoutMs: 20, resumeWindowMs: 10_000 });
  const host = fakeHost();
  fake.captureRefused = true;
  assert.equal(await video.start(session, host.post), 'screencast');
  await video.debuggerLost('s1', 'Chrome cut off the debugger');
  // Frames that still come meanwhile are not passed on.
  const framesBefore = fake.toDocument.filter((m) => m.type === 'frame').length;
  video.onScreencastFrame('s1', { data: '/9j/while-paused', sessionId: 1 });
  assert.equal(fake.toDocument.filter((m) => m.type === 'frame').length, framesBefore);
  const startsBefore = fake.commands.filter(([method]) => method === 'Page.startScreencast').length;
  await video.debuggerBack('s1');
  assert.equal(fake.commands.filter(([method]) => method === 'Page.startScreencast').length, startsBefore + 1);
  video.onScreencastFrame('s1', { data: '/9j/after', sessionId: 2 });
  assert.equal(fake.toDocument.at(-1).data, '/9j/after');
  assert.equal(documentTypes().includes('stop'), false);
  assert.equal(video.has('s1'), true);
  await video.stop('s1');
});

test('a screencast that cannot start again on the debugger pauses again, and stops once the wait runs out', async () => {
  const video = new VideoCapture({ stopTimeoutMs: 20, resumeWindowMs: 40 });
  const host = fakeHost();
  fake.captureRefused = true;
  assert.equal(await video.start(session, host.post), 'screencast');
  await video.debuggerLost('s1', 'Chrome cut off the debugger');
  const send = fake.chrome.debugger.sendCommand;
  fake.chrome.debugger.sendCommand = async (target, method, params) => {
    if (method === 'Page.startScreencast') throw new Error('Debugger is not attached to the tab');
    return send(target, method, params);
  };
  await video.debuggerBack('s1');
  // Paused again, not stopped: the debugger may come back once more.
  assert.equal(video.has('s1'), true);
  assert.equal(documentTypes().includes('stop'), false);
  await until(() => !video.has('s1'));
  assert.match(fake.toDocument.find((m) => m.type === 'stop').reason, /could not start again.*not attached/);
});

test('a detach while the screencast starts again leaves it paused, and the next return starts it', async () => {
  const video = new VideoCapture({ stopTimeoutMs: 20, resumeWindowMs: 10_000 });
  const host = fakeHost();
  fake.captureRefused = true;
  assert.equal(await video.start(session, host.post), 'screencast');
  await video.debuggerLost('s1', 'Chrome cut off the debugger');
  const send = fake.chrome.debugger.sendCommand;
  let refuse = true;
  fake.chrome.debugger.sendCommand = async (target, method, params) => {
    if (method === 'Page.startScreencast' && refuse) {
      // Cut off again while it starts.
      await video.debuggerLost('s1', 'Chrome cut off the debugger');
      throw new Error('Debugger is not attached to the tab');
    }
    return send(target, method, params);
  };
  await video.debuggerBack('s1');
  assert.equal(video.has('s1'), true);
  refuse = false;
  await video.debuggerBack('s1');
  video.onScreencastFrame('s1', { data: '/9j/back', sessionId: 3 });
  assert.equal(fake.toDocument.at(-1).data, '/9j/back');
  assert.equal(documentTypes().includes('stop'), false);
  await video.stop('s1');
});

test('every screencast frame is acknowledged, so both frames Chrome keeps in flight stay in flight', async () => {
  mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 10_000 });
  try {
    fake.captureRefused = true;
    const video = new VideoCapture();
    const host = fakeHost();
    await video.start(session, host.post);
    // Two frames before the first is acknowledged.
    video.onScreencastFrame('s1', { data: '/9j/', sessionId: 1 });
    video.onScreencastFrame('s1', { data: '/9j/', sessionId: 2 });
    video.onScreencastFrame('s1', { data: '/9j/', sessionId: 3 });
    const acks = () => fake.commands.filter(([method]) => method === 'Page.screencastFrameAck').map(([, params]) => params.sessionId);
    mock.timers.tick(0);
    assert.deepEqual(acks(), [1]);
    // Each FRAME_INTERVAL_MS after the one before: still at most 5 a second.
    mock.timers.tick(199);
    assert.deepEqual(acks(), [1]);
    mock.timers.tick(1);
    assert.deepEqual(acks(), [1, 2]);
    mock.timers.tick(200);
    assert.deepEqual(acks(), [1, 2, 3]);
    video.onScreencastFrame('s1', { data: '/9j/', sessionId: 4 });
    const stopping = video.stop('s1');
    mock.timers.tick(1000);
    assert.deepEqual(acks(), [1, 2, 3], 'no acknowledgement after the stop');
    video.onDocumentMessage(fromDocument('ended', { t: 3, reason: 'stopped' }));
    await stopping;
  } finally {
    mock.timers.reset();
  }
});
