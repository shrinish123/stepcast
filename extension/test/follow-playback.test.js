// A list following the replay (templates/panels.js, followPlayback): once
// the reader takes it over (scrolls, presses a row, moves with the keys), it
// stays where they put it until they act on the player again (play, seek, a
// step or a row's time), however long the replay plays, pauses or skips.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <follow-playback>'), source.indexOf('// </follow-playback>'));

/** A target whose closest(selector) finds it when one of the selector's parts is among `tokens`. */
const target = (...tokens) => ({ closest: (sel) => (sel.split(',').some((s) => tokens.includes(s.trim())) ? {} : null) });

function setUp() {
  let clock = 0;
  let onTime = null;
  const listeners = new Map();
  const documentListeners = new Map();
  const section = { hidden: false, addEventListener: (type, fn) => listeners.set(type, fn) };
  const scrolls = [];
  // 100 rows a second apart; none is ever in sight, so each follow scrolls.
  const items = Array.from({ length: 100 }, (_, i) => ({ at: i * 1000 }));
  const list = { items: () => items, mark() {}, inSight: () => false, scrollToIndex: (i) => scrolls.push(i) };
  const context = {
    performance: { now: () => clock },
    matchMedia: () => ({ matches: true }),
    setTimeout: () => 0,
    document: { addEventListener: (type, fn) => documentListeners.set(type, fn) },
    whenReady: (fn) => fn({ onTime: (f) => { onTime = f; }, now: () => null }),
  };
  vm.runInNewContext(`${part}; this.followPlayback = followPlayback;`, context);
  context.followPlayback(section, list, (item) => item.at, () => true);
  const tick = (at, playing = true) => {
    clock += 250;
    onTime(at, playing);
  };
  const inList = (type, event) => listeners.get(type)({ type, ...event });
  const onPage = (type, event) => documentListeners.get(type)({ type, ...event });
  return { tick, scrolls, inList, onPage };
}

test('the list follows the playhead while the reader leaves it alone', () => {
  const { tick, scrolls } = setUp();
  tick(0, false);
  for (let at = 1000; at <= 5000; at += 1000) tick(at);
  assert.deepEqual(scrolls.slice(-3), [3, 4, 5]);
});

test('scrolling, a press on a row, or arrow keys from a row take the list over', () => {
  for (const takeOver of [
    ['wheel', { target: target('dt-entry') }],
    ['pointerdown', { target: target('[role="row"]') }],
    ['keydown', { key: 'ArrowDown', target: target('[role="row"]') }],
    ['keydown', { key: 'Enter', target: target('[role="row"]') }],
  ]) {
    const { tick, scrolls, inList } = setUp();
    tick(0, false);
    tick(1000);
    inList(...takeOver);
    const before = scrolls.length;
    for (let at = 1250; at <= 60000; at += 250) tick(at);
    assert.equal(scrolls.length, before, JSON.stringify(takeOver[1].key ?? takeOver[0]));
  }
});

test('a row\'s time, or a filter, does not take the list over', () => {
  for (const tokens of [['.seek'], ['.dt-seek'], ['.dt-toolbar']]) {
    const { tick, scrolls, inList } = setUp();
    tick(0, false);
    tick(1000);
    inList('pointerdown', { target: target(...tokens) });
    const before = scrolls.length;
    tick(5000);
    assert.ok(scrolls.length > before, tokens[0]);
  }
});

test('pausing, playing on or a gap in the ticks never brings following back by itself', () => {
  const { tick, scrolls, inList } = setUp();
  tick(0, false);
  tick(1000);
  inList('wheel', { target: target() });
  const before = scrolls.length;
  tick(1250, false); // paused
  tick(1250, true); // played on by a key the page did not see
  tick(9000, true); // a hidden tab: ticks came late
  tick(30000, false);
  assert.equal(scrolls.length, before);
});

test('acting on the player brings following back: a press on it, a time, or a player key', () => {
  for (const act of [
    ['pointerdown', { target: target('.media') }],
    ['pointerdown', { target: target('.seek') }],
    ['pointerdown', { target: target('.timeline li[data-at]') }],
    ['keydown', { key: '.', target: target() }],
    ['keydown', { key: 'ArrowRight', target: target() }],
    ['keydown', { key: 'Enter', target: target('.media') }],
  ]) {
    const { tick, scrolls, inList, onPage } = setUp();
    tick(0, false);
    tick(1000);
    inList('wheel', { target: target() });
    onPage(...act);
    const before = scrolls.length;
    tick(40000);
    assert.ok(scrolls.length > before, JSON.stringify(act[1].key ?? act[0]));
  }
  // Keys in a field or in the lists are not the player's.
  const { tick, scrolls, inList, onPage } = setUp();
  tick(0, false);
  tick(1000);
  inList('wheel', { target: target() });
  onPage('keydown', { key: 'ArrowRight', target: target('input') });
  onPage('keydown', { key: '.', target: target('.devtools') });
  const before = scrolls.length;
  tick(40000);
  assert.equal(scrolls.length, before);
});
