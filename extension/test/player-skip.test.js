// templates/report.js as a whole, in a node:vm context with a small fake
// page: the steps of the bench session, the replay's panel, and a fake
// replay player. Drives the keys, the report's seeks and the player's
// reports of where it is (moved), and reads where skips go and what the
// caption says: the lead-in of a row click, and the reader moving the
// player away from it.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../../templates/report.js', import.meta.url), 'utf8');
const STEPS = [[1601, 'Entered blue mug'], [2108, 'Clicked button “Search”'], [3115, 'Clicked button “Add to cart”'], [4124, 'Clicked button “Pay”']];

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
    isConnected: true,
    listeners,
    addEventListener(type, handler) {
      (listeners[type] ??= []).push(handler);
    },
    removeEventListener() {},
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

/** The report on a fake page with the bench's steps and a fake replay; returns its handles. */
function page() {
  const rows = STEPS.map(([at, text]) => {
    const title = element({ textContent: text });
    return element({ dataset: { at: String(at) }, querySelector: (s) => (s === '.row-title' ? title : null) });
  });
  const replay = element({ id: 'replay' });
  const media = element({
    id: 'media',
    querySelectorAll: (selector) => (selector === ':scope > .panel' ? [replay] : []),
  });
  const body = element();
  const docListeners = {};
  const document = {
    body,
    documentElement: element(),
    activeElement: body,
    fullscreenElement: null,
    fullscreenEnabled: true,
    readyState: 'complete',
    getElementById: (id) => ({ media, replay })[id] ?? null,
    querySelector: () => null,
    querySelectorAll: (selector) => (selector.startsWith('.timeline li[data-at]') ? rows : []),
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
    location: new URL('file:///s/report.html'),
    history: { state: null, replaceState() {} },
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    navigator: {},
    performance,
    ResizeObserver: class {
      observe() {}
    },
    requestAnimationFrame: () => 0,
    cancelAnimationFrame() {},
    setTimeout,
    clearTimeout,
    getComputedStyle: () => ({ position: 'static' }),
    HashChangeEvent: class {},
    HTMLMediaElement: { HAVE_METADATA: 1 },
    Event: class {},
    URL,
    URLSearchParams,
    console,
  });
  vm.runInContext(SOURCE, context);
  // The replay: shows a moment paused, or plays from a second before it (its lead-in), as replay.js does.
  const shows = [];
  const player = {
    t: 0,
    on: false,
    leadIn: 1000,
    show(at, play) {
      shows.push(at);
      player.t = Math.max(0, play ? at - 1000 : at);
      player.on = play;
      player.moved(player.t, play);
    },
    now: () => player.t,
    pause() {
      player.on = false;
    },
    play() {
      player.on = true;
    },
    playing: () => player.on,
    rate: () => 1,
    reach: () => ({ from: 0, to: 45000 }),
    range: () => ({ from: 0, to: 45000 }),
  };
  for (const handler of media.listeners['stepcast:player']) {
    handler({ target: { closest: () => replay }, detail: player });
  }
  const press = (key) => {
    for (const handler of docListeners.keydown) {
      handler({ key, target: body, defaultPrevented: false, repeat: false, preventDefault() {} });
    }
  };
  /** Plays on to `at`, as the replay reports each frame. */
  const playTo = (at) => {
    player.t = at;
    player.on = true;
    player.moved(at, true);
  };
  const caption = () => replay.querySelector('.player-caption').textContent;
  return { stepcast: context.window.stepcast, player, shows, press, playTo, caption };
}

test('a row click plays from a second before its step: the caption already says that step, and → and ← go from it', () => {
  for (const key of ['ArrowRight', 'ArrowLeft']) {
    const p = page();
    p.stepcast.seek(3115);
    assert.equal(p.player.t, 2115, 'the lead-in starts a second before');
    p.playTo(2400);
    assert.equal(p.caption(), 'Clicked button “Add to cart”', 'the step the row asked for, not step 2');
    p.press(key);
    assert.equal(p.shows.at(-1), key === 'ArrowRight' ? 4124 : 2108, `${key} in the lead-in`);
  }
});

test('once the reader moves the bar back to just before the step, the lead-in is gone', () => {
  const p = page();
  p.stepcast.seek(3115);
  p.playTo(2300);
  // The replay's bar, dragged to 2.15 s: it moves the player without the report.
  p.player.scrubbed();
  p.player.t = 2150;
  p.player.on = false;
  p.player.moved(2150, false);
  assert.equal(p.caption(), 'Clicked button “Search”', 'the caption follows the bar');
  p.press('ArrowRight');
  assert.equal(p.shows.at(-1), 3115, '→ goes to the next step, not past it');
});

test('a step chosen paused has no lead-in, so the bar back before it changes nothing for →', () => {
  const p = page();
  p.press('ArrowRight');
  p.press('ArrowRight');
  p.press('ArrowRight');
  assert.equal(p.shows.at(-1), 3115);
  // The bar to 2.15 s, with no word to the report (a native or older control).
  p.player.t = 2150;
  p.player.moved(2150, false);
  p.press('ArrowRight');
  assert.equal(p.shows.at(-1), 3115, '→ from 2.15 s is step 3, not step 4');
});
