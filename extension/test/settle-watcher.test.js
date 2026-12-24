// content/settle.js run in a node:vm context with a fake MutationObserver,
// animations, animation frames and clock: what it reports while a step's
// screenshot waits for the page.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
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
    frames: [],
    runtime: {
      id,
      sendMessage(message) {
        if (!page.runtime.id) throw new Error('Extension context invalidated.');
        page.sent.push(message);
        return Promise.resolve();
      },
    },
    /** A DOM change the observers see. */
    mutate() {
      for (const observer of page.observers.filter((o) => o.observing)) observer.callback([{ type: 'childList' }]);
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
      page.observers.push(this);
    }

    observe(_target, options) {
      assert.ok(options.subtree && options.childList && options.attributes && options.characterData);
      this.observing = true;
    }

    disconnect() {
      this.observing = false;
    }
  }
  page.context = vm.createContext({
    chrome: { runtime: page.runtime },
    document: { getAnimations: () => page.animations },
    MutationObserver: FakeMutationObserver,
    requestAnimationFrame: (callback) => page.frames.push(callback),
    setTimeout: clock.setTimeout,
    clearTimeout: clock.clearTimeout,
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
  assert.deepEqual(page.sent.map((m) => ({ ...m })), [{ stepcast: 'settle', watch: 1, state: 'quiet' }]);
});

test('a DOM change starts the quiet time over, and one after quiet says busy', async () => {
  const page = loadPage();
  page.settle.watch(4, 300, 10000);
  page.clock.advance(200);
  page.mutate();
  page.clock.advance(200);
  await settled();
  assert.deepEqual(page.sent, [], 'busy is assumed at first, so not said');
  page.clock.advance(100);
  page.paint();
  page.paint();
  await settled();
  assert.deepEqual(states(page), ['4:quiet']);
  page.mutate();
  assert.deepEqual(states(page), ['4:quiet', '4:dom']);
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
