// The players' shared controls in templates/report.js: problems close
// together share one mark, the keyboard's shortcuts and when they stay out
// of the way, and the link to a moment (`?t=`), run in a node:vm context.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../../templates/report.js', import.meta.url), 'utf8');
const part = SOURCE.slice(SOURCE.indexOf('// <player-helpers>'), SOURCE.indexOf('// </player-helpers>'));
const helpers = {};
vm.runInNewContext(
  `${part}; Object.assign(out, { clockText, groupMarks, shortcut, linkAt, linkTime, linkedMoment, nextStep, prevStep, chainedBack });`,
  { out: helpers, URL, URLSearchParams, String, Number, Math },
);
const { clockText, groupMarks, shortcut, linkAt, linkTime, linkedMoment, nextStep, prevStep, chainedBack } = helpers;

/** A focused element that matches `selectors` (a list of what closest() finds). */
const focused = (...selectors) => ({
  closest: (query) => (selectors.some((s) => query.split(/,\s*/).some((q) => q === s || q.startsWith(`${s}:`))) ? {} : null),
});
const key = (k, target = focused(), extra = {}) => ({ key: k, target, defaultPrevented: false, altKey: false, ctrlKey: false, metaKey: false, ...extra });

test('problems closer than the gap share one mark, at the first of them', () => {
  const items = ['a', 'b', 'c', 'd', 'e'];
  // 20 and 27 are within 18px of 10; 60 starts its own.
  const groups = groupMarks(items, [10, 20, 27, 60, 100], 18);
  assert.deepEqual(JSON.parse(JSON.stringify(groups)), [['a', 'b', 'c'], ['d'], ['e']]);
});

test('a group is never wider than the gap, however many problems chain', () => {
  const x = Array.from({ length: 50 }, (_, i) => i * 5);
  const groups = groupMarks(x, x, 18);
  for (const group of groups) {
    assert.ok(group.at(-1) - group[0] < 18, `${group}`);
  }
  assert.equal(groups.flat().length, 50, 'nothing lost');
  assert.deepEqual(JSON.parse(JSON.stringify(groupMarks([], [], 18))), []);
});

test('the shortcuts: Space, the arrows, comma and full stop, F', () => {
  const seen = [' ', 'ArrowLeft', 'ArrowRight', ',', '.', 'f', 'F', 'x', 'Enter'].map((k) => shortcut(key(k), true));
  assert.deepEqual(seen, ['toggle', 'prev', 'next', 'back', 'forward', 'fullscreen', 'fullscreen', null, null]);
});

test('only on the page itself or the player, in sight: the panes keep their keys to scroll and read', () => {
  for (const k of [' ', 'ArrowLeft', 'ArrowRight', ',', '.', 'f']) {
    assert.equal(shortcut(key(k), false), null, `${k} outside the player`);
  }
});

test('no shortcut with a modifier, held, or once a control took the key', () => {
  for (const mod of ['shiftKey', 'altKey', 'ctrlKey', 'metaKey']) {
    for (const k of [' ', 'ArrowLeft', 'f']) {
      assert.equal(shortcut(key(k, focused(), { [mod]: true }), true), null, `${mod}+${k}`);
    }
  }
  assert.equal(shortcut(key('ArrowRight', focused(), { defaultPrevented: true }), true), null, 'the marks or the tabs used it');
  // A held Space or F toggles once; its repeats are kept from the page (no scrolling) and do nothing.
  assert.equal(shortcut(key(' ', focused(), { repeat: true }), true), 'held');
  assert.equal(shortcut(key('f', focused(), { repeat: true }), true), 'held');
  assert.equal(shortcut(key(' ', focused('video'), { repeat: true }), true), null, 'the video keeps its own');
  assert.equal(shortcut(key('.', focused(), { repeat: true }), true), 'forward');
  // Space presses a button focused from the keyboard; the video plays itself.
  assert.equal(shortcut(key(' ', focused('button')), true), null);
  assert.equal(shortcut(key(' ', focused('video')), true), null);
  assert.equal(shortcut(key('ArrowLeft', focused('video')), true), null);
  assert.equal(shortcut(key('ArrowLeft', focused('button')), true), 'prev');
  assert.equal(shortcut(key('f', focused('button')), true), 'fullscreen');
});

test('on the position bar every key is the player\'s, its arrows going from step to step', () => {
  for (const [k, action] of [[' ', 'toggle'], [',', 'back'], ['.', 'forward'], ['f', 'fullscreen'], ['ArrowLeft', 'prev'], ['ArrowRight', 'next']]) {
    assert.equal(shortcut(key(k, focused('input[type="range"]', 'input')), true), action, `${k} on the bar`);
  }
});

test('a link to a moment keeps the report\'s address and its view, with t in seconds', () => {
  assert.equal(linkAt('file:///Users/a/s/report.html', 12_500), 'file:///Users/a/s/report.html?t=12.5');
  assert.equal(
    linkAt('file:///s/report.html?pane=network&t=3#request-2', 61_000),
    'file:///s/report.html?pane=network&t=61#request-2',
  );
  assert.equal(linkAt('file:///s/r.html', -40), 'file:///s/r.html?t=0');
});

test('a linked moment is never before the moment copied: a step at 3115 ms opens at 3.2 s', () => {
  assert.equal(linkAt('file:///s/r.html', 3115), 'file:///s/r.html?t=3.2');
  // The label says the time the link opens at: 2950 ms is "0:03", as the link.
  assert.equal(clockText(linkTime(2950)), '0:03');
  for (let ms = 0; ms < 20_000; ms += 7.3) {
    const back = linkedMoment(new URL(linkAt('file:///s/r.html', ms)).search);
    assert.ok(back >= ms, `${ms} opened at ${back}`);
    assert.ok(back - ms < 100.001, `${ms} opened at ${back}, more than a tenth later`);
  }
});

test('?t= opens at its moment; anything else is ignored', () => {
  assert.equal(linkedMoment('?t=12.5'), 12_500);
  assert.equal(linkedMoment('?pane=info&t=0'), 0);
  for (const bad of ['', '?t=', '?t=abc', '?t=-3', '?t=Infinity', '?t=%20', '?t=1e300', '?t=2e9', '?t=0x10', '?t=1e3', '?t=.5', '?t=5.', '?t=+3']) {
    assert.equal(linkedMoment(bad), null, bad);
  }
  // What the link writes, it reads back.
  assert.equal(linkedMoment(new URL(linkAt('file:///r.html', 12_540)).search), 12_600);
});

test('the clock reads as the replay\'s does', () => {
  assert.deepEqual([0, 12_900, 65_000, 3_725_000, -5].map(clockText), ['0:00', '0:12', '1:05', '1:02:05', '0:00']);
});

test('next goes to the first step past the playhead, or stays put after the last', () => {
  const times = [1601, 2108, 3115, 4124];
  assert.equal(nextStep(times, 0), 0);
  assert.equal(nextStep(times, 1601), 1, 'at a step: the one after');
  assert.equal(nextStep(times, 1600.5), 1, 'within a millisecond counts as at it');
  assert.equal(nextStep(times, 2500), 2);
  assert.equal(nextStep(times, 4124), -1);
  assert.equal(nextStep([], 0), -1);
});

test('back goes to the step before the playhead, or the start before the first', () => {
  const times = [1601, 2108, 3115, 4124];
  // Paused: the last step before it, by over a millisecond.
  assert.equal(prevStep(times, 3115, false, 1), 1, 'at a step: the one before');
  assert.equal(prevStep(times, 3500, false, 1), 2, 'inside a step: its start');
  assert.equal(prevStep(times, 1601, false, 1), -1, 'at the first: the start');
  assert.equal(prevStep(times, 900, false, 1), -1, 'before the first: the start');
  // Playing: a step passed less than half a second ago (scaled by speed) is passed over.
  assert.equal(prevStep(times, 3400, true, 1), 1);
  assert.equal(prevStep(times, 3700, true, 1), 2);
  assert.equal(prevStep(times, 6000, true, 8), 2, 'at 8x, passed 1.9 s ago is within half a second: one step back, never more');
  assert.equal(prevStep(times, 9000, true, 8), 3, 'passed 4.9 s ago at 8x: its own start');
  // Steps at one moment are passed over together.
  assert.equal(prevStep([1000, 2000, 2000, 2000, 3000], 2000, false, 1), 0);
});

test('pressed again and again, back walks every step to the start, and next every step to the end', () => {
  const times = [1601, 2108, 2108, 3115, 4124];
  let at = 5000;
  const back = [];
  for (let i = 0; i < 6; i += 1) {
    const index = prevStep(times, at, false, 1);
    at = index < 0 ? 0 : times[index];
    back.push(at);
  }
  assert.deepEqual(back, [4124, 3115, 2108, 1601, 0, 0]);
  const forward = [];
  for (let i = 0; i < 6; i += 1) {
    const index = nextStep(times, at);
    if (index >= 0) at = times[index];
    forward.push(at);
  }
  assert.deepEqual(forward, [1601, 2108, 3115, 4124, 4124, 4124]);
});

test('back while playing goes one step back however close the steps and fast the speed', () => {
  const times = [1000, 1100, 1200, 1300, 1400];
  for (const speed of [4, 8]) {
    assert.equal(prevStep(times, 1450, true, speed), 3, `${speed}x, just past the last`);
    assert.equal(prevStep(times, 1250, true, speed), 1, `${speed}x, just past the third`);
    assert.equal(prevStep(times, 1000, true, speed), -1, `${speed}x, at the first: the start`);
  }
  // Steps at one moment, closely spaced, at 8x: still one moment back.
  assert.equal(prevStep([1000, 1050, 1050, 1100], 1120, true, 8), 2);
  assert.equal(prevStep([1000, 1050, 1050, 1100], 1060, true, 8), 0);
});

/**
 * Presses back `presses` times while playing at `speed`, `gap` ms apart,
 * from `now`, on a player that can show from `floor`: where each lands.
 */
function walkBack(times, { now, speed, gap, presses, floor = 0 }) {
  let last = null;
  let clamped = null;
  const landed = [];
  for (let i = 0; i < presses; i += 1) {
    const elapsed = last ? gap : Infinity;
    const clampedFrom = clamped && Math.abs(now - clamped.landed) <= 1 ? clamped.at : null;
    const chainedFrom = chainedBack(last, now, elapsed, speed);
    const from = clampedFrom ?? chainedFrom ?? now;
    const index = prevStep(times, from, clampedFrom === null && chainedFrom === null, speed);
    const at = index < 0 ? 0 : times[index];
    const where = Math.max(at, floor);
    clamped = where !== at ? { at, landed: where } : null;
    last = { at, landed: where };
    landed.push(at);
    // Playing on until the next press (clears the hold, as moved() does).
    now = where + gap * speed;
    clamped = null;
  }
  return landed;
}

test('back pressed every 800 ms while playing walks every step back, at 1x and 8x', () => {
  const times = [800, 1600, 2400, 3200, 4000];
  assert.deepEqual(walkBack(times, { now: 4300, speed: 1, gap: 800, presses: 6 }), [3200, 2400, 1600, 800, 0, 0]);
  assert.deepEqual(walkBack(times, { now: 4300, speed: 8, gap: 800, presses: 6 }), [3200, 2400, 1600, 800, 0, 0]);
});

test('back walks past the first frame of a video that starts late', () => {
  // The video starts at 3.5 s: steps before it are held at that frame.
  const times = [1601, 2108, 3115, 4124];
  assert.deepEqual(walkBack(times, { now: 4500, speed: 1, gap: 800, presses: 5, floor: 3500 }), [3115, 2108, 1601, 0, 0]);
});

test('back after a pause or a seek elsewhere goes from the playhead', () => {
  const last = { at: 2400, landed: 2400 };
  assert.equal(chainedBack(last, 2900, 400, 1), 2400, 'still just past it');
  assert.equal(chainedBack(last, 9000, 400, 1), null, 'moved far since (a seek)');
  assert.equal(chainedBack(last, 2000, 400, 1), null, 'before it');
  assert.equal(chainedBack(last, 2600, 1600, 1), null, 'too long ago');
  assert.equal(chainedBack(null, 2600, 0, 1), null);
});
