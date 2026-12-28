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
  `${part}; Object.assign(out, { clockText, groupMarks, shortcut, linkAt, linkedMoment });`,
  { out: helpers, URL, URLSearchParams, String, Number, Math },
);
const { clockText, groupMarks, shortcut, linkAt, linkedMoment } = helpers;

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
  const seen = [' ', 'ArrowLeft', 'ArrowRight', ',', '.', 'f', 'F', 'x', 'Enter'].map((k) => shortcut(key(k)));
  assert.deepEqual(seen, ['toggle', 'prev', 'next', 'back', 'forward', 'fullscreen', 'fullscreen', null, null]);
});

test('no shortcut while typing in a field, with a modifier, or once a control took the key', () => {
  for (const field of ['input', 'textarea', 'select', '[contenteditable]']) {
    for (const k of [' ', 'ArrowLeft', ',', 'f']) {
      assert.equal(shortcut(key(k, focused(field))), null, `${k} in ${field}`);
    }
  }
  assert.equal(shortcut(key('f', focused(), { metaKey: true })), null, 'Cmd+F finds in the page');
  assert.equal(shortcut(key('ArrowRight', focused(), { altKey: true })), null);
  assert.equal(shortcut(key('ArrowRight', focused(), { defaultPrevented: true })), null, 'a pane used it');
  // Space presses a focused button and the video plays itself; the tabs
  // and the divider move with the arrows.
  assert.equal(shortcut(key(' ', focused('button'))), null);
  assert.equal(shortcut(key(' ', focused('video'))), null);
  assert.equal(shortcut(key('ArrowLeft', focused('[role="tablist"]'))), null);
  assert.equal(shortcut(key('ArrowLeft', focused('[role="separator"]'))), null);
  assert.equal(shortcut(key('ArrowLeft', focused('video'))), null);
  // The position bar, clicked first, keeps Space, comma, full stop and F; its arrows move it.
  for (const [k, action] of [[' ', 'toggle'], [',', 'back'], ['.', 'forward'], ['f', 'fullscreen']]) {
    assert.equal(shortcut(key(k, focused('input[type="range"]', 'input'))), action, `${k} on the bar`);
  }
  assert.equal(shortcut(key('ArrowLeft', focused('input[type="range"]', 'input'))), null);
  // A held Space or F does not repeat.
  assert.equal(shortcut(key(' ', focused(), { repeat: true })), null);
  assert.equal(shortcut(key('f', focused(), { repeat: true })), null);
  assert.equal(shortcut(key('.', focused(), { repeat: true })), 'forward');
  // A button's focus keeps the other shortcuts.
  assert.equal(shortcut(key('ArrowLeft', focused('button'))), 'prev');
  assert.equal(shortcut(key('f', focused('button'))), 'fullscreen');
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
  for (let ms = 0; ms < 20_000; ms += 7.3) {
    const back = linkedMoment(new URL(linkAt('file:///s/r.html', ms)).search);
    assert.ok(back >= ms, `${ms} opened at ${back}`);
    assert.ok(back - ms < 100.001, `${ms} opened at ${back}, more than a tenth later`);
  }
});

test('?t= opens at its moment; anything else is ignored', () => {
  assert.equal(linkedMoment('?t=12.5'), 12_500);
  assert.equal(linkedMoment('?pane=info&t=0'), 0);
  for (const bad of ['', '?t=', '?t=abc', '?t=-3', '?t=Infinity', '?t=%20', '?t=1e300', '?t=2e9']) {
    assert.equal(linkedMoment(bad), null, bad);
  }
  // What the link writes, it reads back.
  assert.equal(linkedMoment(new URL(linkAt('file:///r.html', 12_540)).search), 12_600);
});

test('the clock reads as the replay\'s does', () => {
  assert.deepEqual([0, 12_900, 65_000, 3_725_000, -5].map(clockText), ['0:00', '0:12', '1:05', '1:02:05', '0:00']);
});
