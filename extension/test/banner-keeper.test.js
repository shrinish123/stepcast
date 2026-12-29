// src/banner-keeper.js against a fake chrome.debugger and a fake owner of
// the offscreen document: one session on the document, shared by the
// recordings that need it, let go with the last, and forgotten when Chrome
// detaches it.

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';
import { BannerKeeper } from '../src/banner-keeper.js';

const OFFSCREEN = 'chrome-extension://ours/offscreen/video.html';

/** A promise to resolve by hand. */
function deferred() {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

let calls;
let attachGate;
let attachError;

beforeEach(() => {
  calls = [];
  attachGate = null;
  attachError = null;
  globalThis.chrome = {
    runtime: { getURL: (path) => `chrome-extension://ours/${path}` },
    debugger: {
      getTargets: async () => [{ type: 'page', id: 'PAGE' }, { type: 'other', id: 'OFF', url: OFFSCREEN }],
      async attach(target) {
        calls.push(['attach', target.targetId]);
        if (attachGate) await attachGate.promise;
        if (attachError) throw attachError;
      },
      async detach(target) {
        calls.push(['detach', target.targetId]);
      },
    },
  };
});

function fakeDocument() {
  const document = {
    holds: 0,
    async holdDocument() {
      document.holds += 1;
    },
    releaseDocument() {
      document.holds -= 1;
    },
  };
  return document;
}

test('two recordings share one session on the offscreen document, let go with the last', async () => {
  const document = fakeDocument();
  let detached = 0;
  const keeper = new BannerKeeper(document, () => {
    detached += 1;
  });
  assert.equal(await keeper.hold('a'), true);
  assert.equal(await keeper.hold('b'), true);
  assert.deepEqual(calls, [['attach', 'OFF']]);
  assert.equal(document.holds, 1);
  keeper.release('a');
  assert.equal(keeper.held, true);
  keeper.release('b');
  assert.equal(keeper.held, false);
  assert.deepEqual(calls, [['attach', 'OFF'], ['detach', 'OFF']]);
  assert.equal(document.holds, 0);
  assert.equal(detached, 1);
  // Released twice, or for a recording it was never held for: nothing more.
  keeper.release('b');
  keeper.release('c');
  assert.equal(calls.length, 2);
});

test('a release while the attach is under way lets it go once it is attached', async () => {
  const document = fakeDocument();
  const keeper = new BannerKeeper(document);
  attachGate = deferred();
  const held = keeper.hold('a');
  // A second hold meanwhile waits for the same attach.
  const again = keeper.hold('b');
  keeper.release('a');
  keeper.release('b');
  attachGate.resolve();
  assert.equal(await held, false);
  assert.equal(await again, false);
  assert.equal(keeper.held, false);
  assert.deepEqual(calls, [['attach', 'OFF'], ['detach', 'OFF']]);
  assert.equal(document.holds, 0);
});

test('an attach Chrome refuses leaves the document free, and says so', async () => {
  const document = fakeDocument();
  const keeper = new BannerKeeper(document);
  attachError = new Error('Cannot attach to this target.');
  assert.equal(await keeper.hold('a'), false);
  assert.equal(keeper.held, false);
  assert.equal(document.holds, 0);
});

test('Chrome detaching the keeper (its document closed) is taken as such; another target is not its', async () => {
  const document = fakeDocument();
  const keeper = new BannerKeeper(document);
  await keeper.hold('a');
  assert.equal(keeper.onDetach({ tabId: 7 }), false);
  assert.equal(keeper.onDetach({ targetId: 'PAGE' }), false);
  assert.equal(keeper.held, true);
  assert.equal(keeper.onDetach({ targetId: 'OFF' }), true);
  assert.equal(keeper.held, false);
  assert.equal(document.holds, 0);
  // Held again by the next need, it attaches again.
  assert.equal(await keeper.hold('a'), true);
  assert.deepEqual(calls, [['attach', 'OFF'], ['attach', 'OFF']]);
});
