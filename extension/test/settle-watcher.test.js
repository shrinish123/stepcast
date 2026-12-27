// content/settle.js run in a node:vm context with a fake MutationObserver,
// animations, animation frames and clock: what it reports while a step's
// screenshot waits for the page.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { PROTOCOL } from '../src/messages.js';
import { FakeClock } from './fake-clock.js';

const SOURCE = readFileSync(new URL('../content/settle.js', import.meta.url), 'utf8');

/** A finite or infinite animation that finishes when the test says. */
function animation({ infinite = false, playState = 'running' } = {}) {
  let finish;
  const finished = new Promise((resolve) => {
    finish = resolve;
  });
  const a = {
    playState,
    pending: false,
    effect: { getComputedTiming: () => ({ endTime: infinite ? Infinity : 500 }) },
    finished,
    finish() {
      a.playState = 'finished';
      finish(a);
    },
  };
  return a;
}

/** Runs settle.js in a fresh page. */
function loadPage({ id = 'extension-id' } = {}) {
  const clock = new FakeClock();
  const page = {
    clock,
    sent: [],
    observers: [],
    animations: [],
    elements: [],
    frames: [],
    runtime: {
      id,
      sendMessage(message) {
        if (!page.runtime.id) throw new Error('Extension context invalidated.');
        page.sent.push(message);
        return Promise.resolve();
      },
    },
    /** Mutation records the observers see. */
    change(records) {
      for (const observer of page.observers.filter((o) => o.observing)) observer.callback(records);
    },
    /** An element added to the page, in the viewport unless `box` says otherwise. */
    mutate(box = { top: 10, left: 10, bottom: 50, right: 200, width: 190, height: 40 }) {
      const added = { nodeType: 1, tagName: 'DIV', isConnected: true, getBoundingClientRect: () => box };
      page.change([{ type: 'childList', target: { nodeType: 1, tagName: 'BODY' }, addedNodes: [added], removedNodes: [] }]);
    },
    /** Paints one frame: runs the animation frame callbacks queued so far. */
    paint() {
      const due = page.frames.splice(0);
      for (const callback of due) callback();
    },
    get observing() {
      return page.observers.filter((o) => o.observing).length;
    },
    get settle() {
      return page.context.__stepcastSettle;
    },
    inject() {
      vm.runInContext(SOURCE, page.context);
    },
  };
  class FakeMutationObserver {
    constructor(callback) {
      this.callback = callback;
      this.observing = false;
      this.targets = [];
      page.observers.push(this);
    }

    observe(target, options) {
      assert.ok(options.subtree && options.childList && options.attributes && options.characterData);
      this.targets.push(target);
      this.observing = true;
    }

    disconnect() {
      this.targets = [];
      this.observing = false;
    }
  }
  page.context = vm.createContext({
    chrome: { runtime: page.runtime },
    document: {
      getAnimations: () => page.animations,
      querySelectorAll: () => page.elements,
    },
    MutationObserver: FakeMutationObserver,
    requestAnimationFrame: (callback) => page.frames.push(callback),
    setTimeout: clock.setTimeout,
    clearTimeout: clock.clearTimeout,
    innerWidth: 1280,
    innerHeight: 800,
    Number,
    Promise,
  });
  page.inject();
  return page;
}

const settled = () => new Promise((resolve) => setImmediate(resolve));
const states = (page) => page.sent.map((m) => `${m.watch}:${m.state}`);

test('nothing is watched until the recorder asks', () => {
  const page = loadPage();
  assert.equal(page.observing, 0);
  assert.equal(page.clock.pending, 0);
});

test('a quiet page is reported quiet after the quiet time and a painted frame', async () => {
  const page = loadPage();
  assert.equal(page.settle.watch(1, 300, 10000), true);
  assert.equal(page.observing, 1);
  page.clock.advance(299);
  await settled();
  assert.deepEqual(page.sent, []);
  page.clock.advance(1);
  await settled();
  assert.deepEqual(page.sent, [], 'waits for a frame to be painted');
  page.paint();
  page.paint();
  await settled();
  // Copied out of the page's realm, whose objects have another prototype.
  assert.deepEqual(page.sent.map((m) => ({ ...m })), [{ stepcast: 'settle', watch: 1, state: 'quiet', protocol: PROTOCOL }]);
});

test('a DOM change starts the quiet time over, and one after quiet says busy', async () => {
  const page = loadPage();
  page.settle.watch(4, 300, 10000);
  page.clock.advance(200);
  page.mutate();
  // Looked at in the next frame.
  page.paint();
  page.clock.advance(200);
  await settled();
  assert.deepEqual(page.sent, [], 'busy is assumed at first, so not said');
  page.clock.advance(100);
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['4:quiet']);
  page.mutate();
  assert.deepEqual(states(page), ['4:quiet']);
  page.paint();
  assert.deepEqual(states(page), ['4:quiet', '4:dom']);
});

/** An element with `box`, counting how often it is measured. */
function element(box, measured = { count: 0 }) {
  return {
    nodeType: 1,
    isConnected: true,
    getBoundingClientRect: () => {
      measured.count += 1;
      return box;
    },
  };
}

const BELOW = { top: 900, left: 0, bottom: 950, right: 100, width: 100, height: 50 };
const IN_VIEW = { top: 100, left: 0, bottom: 120, right: 10, width: 10, height: 20 };
const NO_BOX = { top: 0, left: 0, bottom: 0, right: 0, width: 0, height: 0 };

test('changes out of sight do not count: below the fold, without a box, or detached', async () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  page.clock.advance(200);
  page.mutate(BELOW);
  page.mutate(NO_BOX);
  page.change([{ type: 'attributes', target: { nodeType: 1, isConnected: false } }]);
  // A text change counts by its element.
  const text = { nodeType: 3, parentElement: element({ ...BELOW, top: 2000, bottom: 2010 }) };
  page.change([{ type: 'characterData', target: text }]);
  page.paint();
  page.clock.advance(100);
  await settled();
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['1:quiet'], 'quiet 300 ms after the watch began');
  // One change in view among several out of sight counts.
  page.change([
    { type: 'characterData', target: text },
    { type: 'attributes', target: element(IN_VIEW) },
  ]);
  page.paint();
  assert.deepEqual(states(page), ['1:quiet', '1:dom']);
});

test('an element added to a container with no box of its own counts by its own box', async () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  page.clock.advance(300);
  await settled();
  page.paint();
  page.paint();
  await settled();
  // A toast added to a portal root of no height.
  page.change([{ type: 'childList', target: element(NO_BOX), addedNodes: [element(IN_VIEW)] }]);
  page.paint();
  assert.deepEqual(states(page), ['1:quiet', '1:dom']);
});

test('a script or style added to a visible container does not count; a removal from it does', async () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  const body = element(IN_VIEW);
  page.change([{ type: 'childList', target: body, addedNodes: ['SCRIPT', 'STYLE', 'LINK'].map((tagName) => ({ ...element(IN_VIEW), tagName })), removedNodes: [] }]);
  page.paint();
  page.clock.advance(300);
  await settled();
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['1:quiet']);
  page.change([{ type: 'childList', target: body, addedNodes: [], removedNodes: [{ nodeType: 1 }] }]);
  page.paint();
  assert.deepEqual(states(page), ['1:quiet', '1:dom']);
});

test('changed elements are measured once a frame, not as they change', () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  const measured = { count: 0 };
  const below = element(BELOW, measured);
  for (let i = 0; i < 50; i += 1) page.change([{ type: 'attributes', target: below }]);
  assert.equal(measured.count, 0, 'no layout forced in the page\'s own work');
  page.paint();
  assert.equal(measured.count, 1, 'the same element once');
});

test('a change between the quiet time and the painted frame is not reported quiet', async () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  page.clock.advance(300);
  await settled();
  page.paint();
  page.mutate();
  page.paint();
  await settled();
  assert.deepEqual(page.sent, []);
});

test('finite animations are waited for; infinite and paused ones are not', async () => {
  const page = loadPage();
  const slide = animation();
  page.animations = [animation({ infinite: true }), animation({ playState: 'paused' }), slide];
  page.settle.watch(2, 300, 10000);
  page.clock.advance(300);
  await settled();
  assert.deepEqual(states(page), ['2:animation']);
  slide.finish();
  await settled();
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['2:animation', '2:quiet']);
});

test('an animation out of sight is not waited for', async () => {
  const page = loadPage();
  const offscreen = animation();
  offscreen.effect.target = element(BELOW);
  page.animations = [offscreen];
  page.settle.watch(1, 300, 10000);
  page.clock.advance(300);
  await settled();
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['1:quiet']);
});

test('an animation cancelled meanwhile is not waited for', async () => {
  const page = loadPage();
  const fade = animation();
  fade.finished.catch(() => {});
  let cancel;
  fade.finished = new Promise((_, reject) => {
    cancel = reject;
  });
  page.animations = [fade];
  page.settle.watch(1, 300, 10000);
  page.clock.advance(300);
  await settled();
  fade.playState = 'idle';
  cancel(new Error('AbortError'));
  await settled();
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['1:animation', '1:quiet']);
});

test('unwatch stops the observer and the timers', async () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  page.settle.unwatch();
  assert.equal(page.observing, 0);
  assert.equal(page.clock.pending, 0);
  page.mutate();
  page.clock.advance(1000);
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(page.sent, []);
});

test("an unwatch of an earlier watch leaves the watch in progress be; one without a number stops it", () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  page.settle.watch(2, 300, 10000);
  page.settle.unwatch(1);
  assert.equal(page.observing, 1);
  page.settle.unwatch();
  assert.equal(page.observing, 0);
});

test('a new watch replaces the last one, whose reports stop', async () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  page.clock.advance(300);
  await settled();
  page.settle.watch(2, 300, 10000);
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(page.sent, [], 'the first watch was replaced before its frame');
  assert.equal(page.observing, 1);
  page.clock.advance(300);
  await settled();
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['2:quiet']);
});

test('a watch nobody ends stops by itself', () => {
  const page = loadPage();
  page.settle.watch(1, 300, 5000);
  page.clock.advance(5000);
  assert.equal(page.observing, 0);
  assert.equal(page.clock.pending, 0);
});

test('injected again, the copy there is kept; after an extension reload it is replaced', async () => {
  const page = loadPage();
  const first = page.settle;
  page.inject();
  assert.equal(page.settle, first);
  first.watch(1, 300, 10000);
  // The extension was reloaded: this copy can no longer send.
  page.runtime.id = undefined;
  page.inject();
  assert.notEqual(page.settle, first);
  assert.equal(page.observing, 0, 'the stale copy stopped watching');
});

test('a copy that can no longer send stops watching when it tries', async () => {
  const page = loadPage();
  page.settle.watch(1, 300, 10000);
  page.runtime.id = undefined;
  page.clock.advance(300);
  await settled();
  page.paint();
  page.paint();
  await settled();
  assert.equal(page.observing, 0);
});

/** An element in view with an open shadow root holding `elements`, running `animations`. */
function shadowHost({ elements = [], animations = [] } = {}) {
  const host = element(IN_VIEW);
  host.shadowRoot = { nodeType: 11, host, querySelectorAll: () => elements, getAnimations: () => animations };
  return host;
}

/** Waits out the quiet time and the painted frame after it. */
async function quietDown(page) {
  page.clock.advance(300);
  await settled();
  page.paint();
  page.paint();
  await settled();
}

test('open shadow roots are watched: those there, those nested in them, and those added', async () => {
  const page = loadPage();
  const inner = shadowHost();
  const outer = shadowHost({ elements: [inner] });
  page.elements = [outer];
  page.settle.watch(1, 300, 10000);
  const [observer] = page.observers;
  assert.ok(observer.targets.includes(outer.shadowRoot) && observer.targets.includes(inner.shadowRoot));
  await quietDown(page);
  assert.deepEqual(states(page), ['1:quiet']);
  // A text at the top level of a shadow root has no parent element: its host is measured.
  page.change([{ type: 'characterData', target: { nodeType: 3, parentElement: null, parentNode: inner.shadowRoot } }]);
  page.paint();
  assert.deepEqual(states(page), ['1:quiet', '1:dom']);
  // And what is removed from a root shows through its host.
  await quietDown(page);
  page.change([{ type: 'childList', target: outer.shadowRoot, addedNodes: [], removedNodes: [{}] }]);
  page.paint();
  assert.deepEqual(states(page).slice(2), ['1:quiet', '1:dom']);
  const added = shadowHost();
  page.change([{ type: 'childList', target: outer.shadowRoot, addedNodes: [added], removedNodes: [] }]);
  assert.ok(observer.targets.includes(added.shadowRoot));
  page.settle.unwatch(1);
  assert.equal(observer.targets.length, 0);
});

test('a shadow root attached to an element already there is found before the page is called quiet', async () => {
  const page = loadPage();
  const host = element(IN_VIEW);
  page.elements = [host];
  page.settle.watch(1, 300, 10000);
  host.shadowRoot = shadowHost().shadowRoot;
  await quietDown(page);
  assert.deepEqual(page.sent, [], 'what it holds is new');
  assert.ok(page.observers[0].targets.includes(host.shadowRoot));
  await quietDown(page);
  assert.deepEqual(states(page), ['1:quiet']);
});

test('a shadow root attached later inside another shadow root is found: nested components upgraded lazily', async () => {
  const page = loadPage();
  // The inner component is in the outer's shadow root, not defined yet.
  const inner = element(IN_VIEW);
  const outer = shadowHost({ elements: [inner] });
  page.elements = [outer];
  page.settle.watch(1, 300, 10000);
  // The outer one has its root already; the inner one is upgraded now.
  inner.shadowRoot = shadowHost().shadowRoot;
  await quietDown(page);
  assert.deepEqual(page.sent, [], 'what it holds is new');
  assert.ok(page.observers[0].targets.includes(inner.shadowRoot));
  await quietDown(page);
  assert.deepEqual(states(page), ['1:quiet']);
});

test('a finite animation inside a shadow root is waited for', async () => {
  const page = loadPage();
  const fade = animation();
  page.elements = [shadowHost({ animations: [fade] })];
  page.settle.watch(1, 300, 10000);
  page.clock.advance(300);
  await settled();
  assert.deepEqual(states(page), ['1:animation']);
  fade.finish();
  await settled();
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['1:animation', '1:quiet']);
});
