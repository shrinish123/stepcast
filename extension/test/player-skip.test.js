// templates/report.js and templates/replay.js together, in a node:vm
// context with a small fake page: the steps of the bench session, the
// replay's panel with replay.js's own player over a fake rrweb replayer,
// and a fake <video>. Drives the keys, the report's seeks, the replay's
// bar, the video's own seeks and the players' frames, and reads where
// skips go and what the caption says: the lead-in of a row click, and the
// reader moving a player away from it.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { gzipSync } from 'node:zlib';

const REPORT = readFileSync(new URL('../../templates/report.js', import.meta.url), 'utf8');
const REPLAY = readFileSync(new URL('../../templates/replay.js', import.meta.url), 'utf8');
const STEPS = [[1601, 'Entered blue mug'], [2108, 'Clicked button “Search”'], [3115, 'Clicked button “Add to cart”'], [4124, 'Clicked button “Pay”']];
// The recording started at 1000 (epoch ms, as rrweb times its events); the replay's events start then too.
const START = 1000;
const LENGTH = 45000;

/** An element that answers whatever the report asks of it; `parts` are what its querySelector finds. */
function element(props = {}, parts = new Map()) {
  const listeners = {};
  const self = {
    hidden: false,
    dataset: {},
    style: { setProperty() {}, removeProperty() {} },
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    textContent: '',
    title: '',
    value: '',
    isConnected: true,
    clientWidth: 600,
    clientHeight: 300,
    listeners,
    addEventListener(type, handler) {
      (listeners[type] ??= []).push(handler);
    },
    removeEventListener() {},
    fire(type, event = {}) {
      for (const handler of listeners[type] ?? []) handler({ target: self, ...event });
    },
    setAttribute() {},
    getAttribute: () => null,
    removeAttribute() {},
    hasAttribute: () => false,
    append() {},
    before() {},
    remove() {},
    replaceChildren() {},
    querySelector: (selector) => parts.get(selector) ?? (parts.set(selector, element()), parts.get(selector)),
    querySelectorAll: () => [],
    closest: () => null,
    contains: () => false,
    getBoundingClientRect: () => ({ top: 0, bottom: 300, left: 0, right: 600, width: 600, height: 300 }),
    getClientRects: () => [{}],
    scrollIntoView() {},
    focus() {},
    blur() {},
    dispatchEvent() {},
    cloneNode: () => element({ textContent: self.textContent, querySelectorAll: () => [] }),
    ...props,
  };
  return self;
}

/** A fake rrweb replayer: plays and pauses on a clock the test moves. */
class Replayer {
  constructor() {
    this.wrapper = { style: {} };
    this.t = 0;
    this.on_ = false;
    this.handlers = {};
    Replayer.last = this;
  }
  getMetaData() {
    return { startTime: START, totalTime: LENGTH };
  }
  on(type, handler) {
    this.handlers[type] = handler;
  }
  play(offset) {
    this.t = offset;
    this.on_ = true;
  }
  pause(offset) {
    if (offset !== undefined) this.t = offset;
    this.on_ = false;
  }
  isPlaying() {
    return this.on_;
  }
  getCurrentTime() {
    return this.t;
  }
  setConfig() {}
}

/** A fake <video>: its seeks are the test's to finish (seeking, seeked), as a browser's would. */
function fakeVideo(panel, duration = LENGTH / 1000) {
  const video = element({ id: 'session-video', duration, readyState: 1, paused: true, ended: false, seeking: false, error: null });
  video.dataset.offset = '0';
  let time = 0;
  Object.defineProperty(video, 'currentTime', {
    get: () => time,
    set: (value) => {
      time = Math.min(Math.max(value, 0), video.duration);
      video.pending = true;
    },
  });
  video.play = () => {
    video.paused = false;
    return Promise.resolve();
  };
  video.pause = () => {
    video.paused = true;
  };
  video.closest = () => panel;
  /** The browser carries out the seek that was set: seeking, then seeked. */
  video.finishSeek = () => {
    video.fire('seeking');
    video.pending = false;
    video.fire('seeked');
  };
  return video;
}

/** Both scripts on a fake page with the bench's steps; resolves to their handles once the replay has started. */
async function page({ steps = STEPS, videoLength, open = 'replay' } = {}) {
  Replayer.last = null;
  // The Steps pane, whose rows the report marks: .current on the row the player is at.
  const list = element({ parentElement: element() });
  const rows = steps.map(([at, text]) => {
    const title = element({ textContent: text });
    const classes = new Set(['step']);
    return element({
      dataset: { at: String(at) },
      classes,
      classList: { add: (c) => classes.add(c), remove: (...cs) => cs.forEach((c) => classes.delete(c)), toggle: (c, on) => (on ? classes.add(c) : classes.delete(c)), contains: (c) => classes.has(c) },
      querySelector: (s) => (s === '.row-title' ? title : null),
      closest: (s) => (s === 'table, ol, ul' ? list : null),
    });
  });
  const stepsPane = element({ id: 'steps', scrollHeight: 100, clientHeight: 100, querySelectorAll: (s) => (s === '[data-at]' ? rows : []), contains: (node) => rows.includes(node) });
  list.parentElement = element();
  const stepsTab = element({ id: 'devtools-tab-steps', getAttribute: (name) => (name === 'aria-controls' ? 'steps' : null) });
  const devtools = element({ id: 'devtools', closest: () => element() });
  const mediaListeners = [];
  const replay = element({ id: 'replay' });
  replay.dataset.start = String(START);
  replay.dataset.end = String(START + LENGTH);
  replay.dispatchEvent = (event) => {
    replay.player = event.detail;
    for (const handler of mediaListeners) handler({ target: { closest: () => replay }, detail: event.detail });
  };
  const videoPanel = element({ id: 'video' });
  const video = fakeVideo(videoPanel, videoLength);
  const tab = (id) => element({ getAttribute: (name) => (name === 'aria-controls' ? id : null), focus() {} });
  const tabs = [tab('replay'), tab('video')];
  const switcher = element();
  const media = element(
    {
      id: 'media',
      querySelectorAll: (selector) => (selector === ':scope > .panel' ? [replay, videoPanel] : selector === '.media-tab' ? tabs : []),
      addEventListener(type, handler) {
        if (type === 'stepcast:player') mediaListeners.push(handler);
      },
    },
    new Map([['.media-switch', switcher]]),
  );
  const body = element();
  const docListeners = {};
  const frames = [];
  const packed = { textContent: gzipSync(JSON.stringify([{ type: 4, timestamp: START, data: { width: 800, height: 600 } }])).toString('base64') };
  const document = {
    body,
    documentElement: element(),
    activeElement: body,
    fullscreenElement: null,
    fullscreenEnabled: true,
    readyState: 'complete',
    getElementById: (id) => ({ media, replay, video: videoPanel, 'session-video': video, 'replay-events': packed, devtools, steps: stepsPane })[id] ?? null,
    querySelector: () => null,
    querySelectorAll: (selector) => (selector.startsWith('.timeline li[data-at]') ? rows : selector === '.devtools-tabs > [role="tab"]' ? [stepsTab] : []),
    createElement: () => element(),
    addEventListener(type, handler) {
      (docListeners[type] ??= []).push(handler);
    },
    removeEventListener() {},
    dispatchEvent() {},
  };
  const context = vm.createContext({
    document,
    window: { innerHeight: 900, scrollX: 0, scrollY: 0, matchMedia: () => ({ matches: false }), addEventListener() {}, dispatchEvent() {}, scrollTo() {} },
    // The video opens first; these tests are about the replay unless they say so.
    location: new URL(`file:///s/report.html${open ? `?media=${open}` : ''}`),
    history: { state: null, replaceState() {} },
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    navigator: {},
    performance,
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
    requestAnimationFrame: (callback) => frames.push(callback),
    cancelAnimationFrame() {},
    setTimeout,
    clearTimeout,
    getComputedStyle: () => ({ position: 'static' }),
    HashChangeEvent: class {},
    HTMLMediaElement: { HAVE_METADATA: 1 },
    Event: class {},
    CustomEvent: class {
      constructor(type, init) {
        this.type = type;
        this.detail = init?.detail;
      }
    },
    rrwebReplay: { Replayer },
    atob,
    Blob,
    Response,
    DecompressionStream,
    URL,
    URLSearchParams,
    console,
  });
  vm.runInContext(REPORT, context);
  vm.runInContext(REPLAY, context);
  // replay.js unpacks its events first.
  for (let i = 0; i < 50 && !Replayer.last?.handlers.finish; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  const replayer = Replayer.last;
  const bar = replay.querySelector('.replay-seek');
  const press = (key) => {
    for (const handler of docListeners.keydown) {
      handler({ key, target: body, defaultPrevented: false, repeat: false, preventDefault() {} });
    }
  };
  /** The replay plays on to `at` (steps' clock): its next frame reports it. */
  const playTo = (at) => {
    replayer.t = at;
    replayer.on_ = true;
    for (const frame of frames.splice(0)) frame();
  };
  /** The reader drags the replay's bar to `at` and lets go there. */
  const drag = (at, { release = 'change' } = {}) => {
    bar.value = String(at);
    bar.fire('input');
    bar.fire(release);
  };
  const caption = (panel = replay) => panel.querySelector('.player-caption').textContent;
  const showVideo = () => switcher.fire('click', { target: { closest: () => tabs[1] } });
  /** The index of the row marked current in the Steps pane, or -1. */
  const current = () => rows.findIndex((row) => row.classes.has('current'));
  return { stepcast: context.window.stepcast, replayer, video, videoPanel, replay, rows, press, playTo, drag, caption, showVideo, current };
}

test('a row click plays the replay from a second before its step: the caption already says it, and → and ← go from it', async () => {
  for (const key of ['ArrowRight', 'ArrowLeft']) {
    const p = await page();
    p.stepcast.seek(3115);
    assert.equal(Math.round(p.replayer.t), 2115, 'the lead-in starts a second before');
    p.playTo(2400);
    assert.equal(p.caption(), 'Clicked button “Add to cart”', 'the step the row asked for, not step 2');
    p.press(key);
    assert.equal(p.stepcast.now(), key === 'ArrowRight' ? 4124 : 2108, `${key} in the lead-in`);
  }
});

test('the reader dragging the replay\'s bar back to just before the step ends the lead-in', async () => {
  const p = await page();
  p.stepcast.seek(3115);
  p.playTo(2300);
  p.drag(2150);
  assert.equal(p.caption(), 'Clicked button “Search”', 'the caption follows the bar');
  p.press('ArrowRight');
  assert.equal(p.stepcast.now(), 3115, '→ goes to the next step, not past it');
});

test('a lead-in ends once played through: the replay started over from its end does not bring it back', async () => {
  const p = await page();
  p.stepcast.seek(3115);
  p.playTo(3300);
  p.playTo(LENGTH);
  // Play from the end starts over (its own button; no seek of the report's).
  p.replayer.t = 0;
  p.playTo(2500);
  assert.equal(p.caption(), 'Clicked button “Search”');
  p.press('ArrowRight');
  assert.equal(p.stepcast.now(), 3115);
});

test('switching to the video during the lead-in leaves the lead-in with the replay', async () => {
  const p = await page();
  p.stepcast.seek(3115);
  p.playTo(2200);
  p.showVideo();
  p.video.finishSeek();
  assert.equal(p.caption(p.videoPanel), 'Clicked button “Search”', 'the video stands at 2.2 s, in step 2');
  p.press('ArrowRight');
  p.video.finishSeek();
  assert.equal(p.stepcast.now(), 3115, '→ on the video goes to step 3, not step 4');
});

test('a drag of the replay\'s bar that ends where it began still plays on', async () => {
  const p = await page();
  p.stepcast.seek(10000);
  p.playTo(10500);
  assert.equal(p.replayer.isPlaying(), true);
  // The bar dragged and let go on the value it started at: input, then no change event.
  p.drag(10500, { release: 'pointerup' });
  assert.equal(p.replayer.isPlaying(), true, 'playing again after the drag');
});

test('the bar let go with a change event while playing plays on', async () => {
  const p = await page();
  p.stepcast.seek(10000);
  p.playTo(10500);
  p.drag(12000, { release: 'change' });
  assert.equal(p.replayer.isPlaying(), true);
});

// Steps that share a moment: the row chosen stays marked while the player
// stands there, and a seek of the reader's own marks by the moment again.
const SHARED = [[1601, 'Entered blue mug'], [2108, 'Clicked button “Search”'], [2108, 'Clicked button “Search” again'], [4124, 'Clicked button “Pay”']];
const PAST_END = [[1601, 'Entered blue mug'], [2108, 'Clicked button “Search”'], [50000, 'Clicked button “Add to cart”'], [50000, 'Clicked button “Pay”']];

test('on the video, a row chosen is kept by the report\'s seek and dropped by the reader\'s own', async () => {
  const p = await page({ steps: SHARED });
  p.showVideo();
  p.video.finishSeek();
  p.stepcast.seek(2108, { play: false, row: p.rows[1] });
  p.video.finishSeek();
  assert.equal(p.current(), 1, 'the first of the two rows at 2.108 s, as chosen');
  // The reader seeks with the video's own controls, to that same moment.
  p.video.currentTime = 2.108;
  p.video.finishSeek();
  assert.equal(p.current(), 2, 'by the moment now: the last row there');
});

test('on the video, the first of two report seeks landing while the second is pending does not make the second the reader\'s', async () => {
  const p = await page({ steps: SHARED });
  p.showVideo();
  p.video.finishSeek();
  // Two report seeks, A then B, set before the browser reports either.
  p.stepcast.seek(4124, { play: false, row: p.rows[3] });
  p.stepcast.seek(2108, { play: false, row: p.rows[1] });
  // A's seeked arrives while B is still seeking (finishSeek never sets seeking itself).
  p.video.seeking = true;
  p.video.fire('seeked');
  // B's seeking: still the report's.
  p.video.fire('seeking');
  p.video.seeking = false;
  p.video.fire('seeked');
  assert.equal(p.current(), 1, 'the row chosen for B, not the last row at 2.108 s');
});

test('on the video, a row past its end stays chosen: the report\'s seek, clamped by the video, is not taken for the reader\'s', async () => {
  const p = await page({ steps: PAST_END });
  p.showVideo();
  p.video.finishSeek();
  p.stepcast.seek(50000, { play: false, row: p.rows[2] });
  p.video.finishSeek();
  assert.equal(Math.round(p.video.currentTime * 1000), LENGTH, 'the video stands at its end');
  assert.equal(p.current(), 2, 'row 3 (the one chosen), not row 4');
});

test('on the video, the seek that finds its length is not taken for the reader\'s: a row chosen meanwhile stays', async () => {
  // A recorder's WebM has no length: the report seeks far past the end to find it.
  const p = await page({ steps: SHARED, videoLength: Infinity });
  p.showVideo();
  p.stepcast.seek(2108, { play: false, row: p.rows[1] });
  p.video.duration = LENGTH / 1000;
  // The browser finishes the long seek, then the one to the row's moment.
  p.video.finishSeek();
  p.video.finishSeek();
  assert.equal(Math.round(p.video.currentTime * 1000), 2108);
  assert.equal(p.current(), 1, 'the row chosen, not the last row at that moment');
});

test('with a video and a replay, the video opens first and the replay waits a click away', async () => {
  const p = await page({ open: null });
  assert.equal(p.videoPanel.hidden, false, 'the video in sight');
  assert.equal(p.replay.hidden, true, 'the replay behind its tab');
  // A row click plays the video, and only moves the replay to the moment, paused.
  p.stepcast.seek(3115);
  p.video.finishSeek();
  assert.equal(p.replayer.isPlaying(), false, 'the replay is not played');
  assert.equal(Math.round(p.replayer.t), 3115, 'the replay waits at the step');
  assert.equal(Math.round(p.video.currentTime * 1000), 3115, 'the video is at the step');
});

test('I, with the video in sight, shows the replay and turns Inspect on', async () => {
  const p = await page({ open: null });
  let calls = 0;
  p.replay.player.inspect = () => {
    calls += 1;
  };
  p.press('i');
  assert.equal(calls, 1);
  assert.equal(p.replay.hidden, false, 'the replay in sight');
  assert.equal(p.videoPanel.hidden, true);
});
