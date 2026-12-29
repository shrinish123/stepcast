// A list following the replay (templates/panels.js, followPlayback): once
// the reader scrolls it, it stays where they put it until they act on the
// player again (play, seek, a step's time), however long the replay plays.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <follow-playback>'), source.indexOf('// </follow-playback>'));

function setUp() {
  let clock = 0;
  let onTime = null;
  const listeners = new Map();
  const section = { hidden: false, addEventListener: (type, fn) => listeners.set(type, fn) };
  const scrolls = [];
  // 100 rows a second apart; none is ever in sight, so each follow scrolls.
  const items = Array.from({ length: 100 }, (_, i) => ({ at: i * 1000 }));
  const list = { items: () => items, mark() {}, inSight: () => false, scrollToIndex: (i) => scrolls.push(i) };
  const context = {
    performance: { now: () => clock },
    matchMedia: () => ({ matches: true }),
    setTimeout: () => 0,
    whenReady: (fn) => fn({ onTime: (f) => { onTime = f; }, now: () => null }),
  };
  vm.runInNewContext(`${part}; this.followPlayback = followPlayback;`, context);
  context.followPlayback(section, list, (item) => item.at, () => true);
  const tick = (at, playing = true) => {
    clock += 250;
    onTime(at, playing);
  };
  const scrollByReader = () => listeners.get('wheel')({ type: 'wheel', target: {} });
  return { tick, scrolls, scrollByReader };
}

test('the list follows the playhead while the reader leaves it alone', () => {
  const { tick, scrolls } = setUp();
  tick(0, false);
  for (let at = 1000; at <= 5000; at += 1000) tick(at);
  assert.deepEqual(scrolls.slice(-3), [3, 4, 5]);
});

test('after the reader scrolls, playing on never moves the list, even long after', () => {
  const { tick, scrolls, scrollByReader } = setUp();
  tick(0, false);
  tick(1000);
  scrollByReader();
  const before = scrolls.length;
  // A minute of playback, ticks every 250 ms.
  for (let at = 1250; at <= 60000; at += 250) tick(at);
  assert.equal(scrolls.length, before);
});

test('a seek, a pause then play, or a step clicked brings following back', () => {
  for (const act of ['seek-paused', 'seek-playing', 'play']) {
    const { tick, scrolls, scrollByReader } = setUp();
    tick(0, false);
    tick(1000);
    scrollByReader();
    tick(1250);
    const before = scrolls.length;
    if (act === 'seek-paused') tick(40000, false);
    if (act === 'seek-playing') tick(40000, true);
    if (act === 'play') {
      tick(1250, false);
      tick(1500, true);
    }
    assert.ok(scrolls.length > before, act);
  }
});
