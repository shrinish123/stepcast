// templates/tabs.js, the tab filter and the players' tab in front in a
// report of a session that followed tabs, run in a node:vm context with a
// small fake page.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../../templates/tabs.js', import.meta.url), 'utf8');

/** An element of the fake page: what tabs.js sets on it is kept. */
function element(tag, props = {}) {
  const node = {
    tagName: tag,
    hidden: false,
    textContent: '',
    value: '',
    className: '',
    dataset: {},
    style: {},
    children: [],
    listeners: {},
    attributes: {},
    append(...children) {
      for (const child of children) {
        child.parent = node;
        node.children.push(child);
      }
    },
    setAttribute(name, value) {
      node.attributes[name] = value;
    },
    addEventListener(type, fn) {
      node.listeners[type] = fn;
    },
    closest: () => node.panel ?? null,
    querySelectorAll: () => [],
    querySelector: () => null,
    ...props,
  };
  return node;
}

/**
 * Runs tabs.js on a page with `tabs` and `spans` (see tabs_data in
 * src/report/view.rs), steps rows of `rowTabs`, screenshots `shots` (`{tab,
 * times}`), and optionally a video panel, at address `search`.
 */
function run({ tabs, spans, rowTabs = [], shots = [], video = false, search = '' }) {
  const rows = rowTabs.map((tab) => element('li', { dataset: { tab: String(tab) } }));
  const headers = Object.fromEntries(['steps', 'console', 'network'].map((id) => [id, element('div')]));
  const shotsPanel = element('section', { id: 'shots' });
  const images = shots.map(({ tab, times }) => element('img', { dataset: { tab: String(tab), times: times.join(' ') } }));
  const shotsStage = element('div', { panel: shotsPanel, querySelectorAll: () => images });
  const videoPanel = video ? element('section', { id: 'video', hidden: true }) : null;
  const events = [];
  let onTime = null;
  const location = { search, pathname: '/report.html', hash: '' };
  const document = {
    head: element('head'),
    getElementById: (id) =>
      id === 'tabs-data' ? { textContent: JSON.stringify({ tabs, spans }) } : id === 'video' ? videoPanel : null,
    querySelector: (selector) => {
      const header = /^#(\w+) > \.panel-header$/.exec(selector);
      if (header) return headers[header[1]];
      if (selector === '#shots .shots-stage') return shots.length ? shotsStage : null;
      return null;
    },
    querySelectorAll: (selector) => (selector.startsWith('#steps') ? rows : []),
    createElement: (tag) => element(tag),
    addEventListener() {},
    dispatchEvent: (event) => events.push(event),
  };
  class Option {
    constructor(text, value) {
      this.text = text;
      this.value = value;
    }
  }
  const context = {
    document,
    location,
    history: {
      state: null,
      replaceState: (_state, _title, url) => {
        location.search = url.includes('?') ? url.slice(url.indexOf('?'), url.indexOf('#') >= 0 ? url.indexOf('#') : undefined) : '';
      },
    },
    URLSearchParams,
    CustomEvent: class {
      constructor(type, init) {
        this.type = type;
        this.detail = init.detail;
      }
    },
    Option,
    console,
  };
  context.window = context;
  context.window.stepcast = { onTime: (fn) => (onTime = fn) };
  context.addEventListener = () => {};
  vm.runInNewContext(SOURCE, context);
  return { context, rows, headers, images, shotsStage, events, videoPanel, location, moved: (at, playing = false) => onTime(at, playing) };
}

const TABS = [
  { n: 1, label: 'Tab 1: App' },
  { n: 2, label: 'Tab 2: Sign in' },
];
const SPANS = [
  { at: 0, tab: 1 },
  { at: 200, tab: 2 },
  { at: 400, tab: 1 },
];

test('the tab in front is the one the last switch before the moment brought', () => {
  const { context } = run({ tabs: TABS, spans: SPANS });
  const { frontAt } = context.stepcastTabs;
  assert.deepEqual([0, 199, 200, 300, 399, 400, 5000].map(frontAt), [1, 1, 2, 2, 2, 1, 1]);
});

test('one choice of tab filters the steps, sets the address and tells the panes', () => {
  const { rows, headers, events, location } = run({ tabs: TABS, spans: SPANS, rowTabs: [1, 2, 2, 1] });
  const selects = Object.values(headers).map((header) => header.children[0]);
  assert.equal(selects.length, 3);
  assert.deepEqual(selects[0].children.map((option) => option.value), ['', '1', '2']);
  selects[1].value = '2';
  selects[1].listeners.change();
  assert.deepEqual(rows.map((row) => row.hidden), [true, false, false, true]);
  assert.equal(location.search, '?tab=2');
  assert.deepEqual(selects.map((select) => select.value), ['2', '2', '2']);
  assert.equal(events.at(-1).type, 'stepcast:tab');
  assert.equal(events.at(-1).detail.tab, 2);
  selects[0].value = '';
  selects[0].listeners.change();
  assert.deepEqual(rows.map((row) => row.hidden), [false, false, false, false]);
  assert.equal(location.search, '');
});

test('the address chooses the tab the steps open filtered by', () => {
  const { rows } = run({ tabs: TABS, spans: SPANS, rowTabs: [1, 2], search: '?tab=1' });
  assert.deepEqual(rows.map((row) => row.hidden), [false, true]);
  // A tab the session does not have filters nothing.
  const other = run({ tabs: TABS, spans: SPANS, rowTabs: [1, 2], search: '?tab=9' });
  assert.deepEqual(other.rows.map((row) => row.hidden), [false, false]);
});

test('the screenshots show the tab in front, and say so when it has none', () => {
  const { images, shotsStage, moved } = run({
    tabs: [...TABS, { n: 3, label: 'Tab 3' }],
    spans: [...SPANS, { at: 600, tab: 3 }],
    shots: [
      { tab: 1, times: [100] },
      { tab: 2, times: [250] },
      { tab: 1, times: [450] },
    ],
  });
  const shown = () => images.map((img) => !img.hidden);
  moved(220);
  assert.deepEqual(shown(), [false, true, false]);
  // Tab 2 in front after its last screenshot: still its own.
  moved(390);
  assert.deepEqual(shown(), [false, true, false]);
  moved(420);
  assert.deepEqual(shown(), [false, false, true]);
  const note = shotsStage.children.find((child) => child.className.includes('tab-note'));
  assert.equal(note.hidden, true);
  moved(650);
  assert.equal(note.hidden, false);
  assert.equal(note.textContent, 'Tab 3 has no screenshot');
  assert.deepEqual(shown(), [false, false, true], 'the last one shown stays');
});

test('the video says when the moment is in a tab it does not film', () => {
  const { videoPanel, moved } = run({ tabs: TABS, spans: SPANS, video: true });
  videoPanel.hidden = false;
  const note = videoPanel.children.find((child) => child.className.includes('tab-note'));
  moved(100);
  assert.equal(note.hidden, true);
  moved(250);
  assert.equal(note.hidden, false);
  assert.match(note.textContent, /Video shows Tab 1: App only; this moment is in Tab 2: Sign in/);
});

test('a report of one tab is left as it is', () => {
  const { headers, context } = run({ tabs: [TABS[0]], spans: [{ at: 0, tab: 1 }] });
  assert.equal(headers.steps.children.length, 0);
  assert.equal(context.stepcastTabs, undefined);
});
