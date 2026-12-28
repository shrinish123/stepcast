// templates/report.js, run in a node:vm context on just enough of a report
// page: the media panel's players (a fake replay and the video) kept in step
// with the steps, the switch between them, and links to a player.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../../templates/report.js', import.meta.url), 'utf8');

/** Whether `element` matches one compound selector: tag, .class, #id, [attr] and [attr="value"]. */
function matchesCompound(element, compound) {
  if (compound === '*' || compound === '') return true;
  const parts = compound.match(/^[a-z][a-z0-9-]*|\.[\w-]+|#[\w-]+|\[[^\]]+\]/gi) ?? [];
  if (parts.join('') !== compound) return false;
  return parts.every((part) => {
    if (part[0] === '.') return element.classList.contains(part.slice(1));
    if (part[0] === '#') return element.id === part.slice(1);
    if (part[0] === '[') {
      const [, name, value] = part.match(/^\[([\w-]+)(?:="([^"]*)")?\]$/);
      const actual = element.getAttribute(name);
      return value === undefined ? actual !== null : actual === value;
    }
    return element.tagName === part.toUpperCase();
  });
}

/** Whether `element` matches `selector`: compounds joined by spaces or `>`, in a comma list. */
function matches(element, selector) {
  return selector.split(',').some((one) => {
    const tokens = one.trim().replace(/\s*>\s*/g, ' > ').split(/\s+/);
    const match = (el, i) => {
      if (!el || !matchesCompound(el, tokens[i])) return false;
      if (i === 0) return true;
      if (tokens[i - 1] === '>') return match(el.parentElement, i - 2);
      for (let up = el.parentElement; up; up = up.parentElement) if (match(up, i - 1)) return true;
      return false;
    };
    return match(element, tokens.length - 1);
  });
}

class FakeElement {
  constructor(tag, { id = '', className = '', data = {}, attrs = {}, hidden = false } = {}) {
    this.tagName = tag.toUpperCase();
    this.id = id;
    this.classes = new Set(className.split(/\s+/).filter(Boolean));
    this.dataset = { ...data };
    this.attrs = new Map(Object.entries(attrs));
    this.hidden = hidden;
    this.children = [];
    this.parentElement = null;
    this.listeners = {};
    this.style = { setProperty() {}, removeProperty() {} };
    this.scrolls = 0;
    this.scrollTop = 0;
    this.scrollHeight = 0;
    this.clientHeight = 0;
    this.textContent = '';
    const classes = this.classes;
    this.classList = {
      add: (...names) => names.forEach((name) => classes.add(name)),
      remove: (...names) => names.forEach((name) => classes.delete(name)),
      toggle: (name, on = !classes.has(name)) => (on ? classes.add(name) : classes.delete(name), on),
      contains: (name) => classes.has(name),
    };
  }

  get className() {
    return [...this.classes].join(' ');
  }

  set className(value) {
    this.classes.clear();
    for (const name of value.split(/\s+/).filter(Boolean)) this.classes.add(name);
  }

  get parentNode() {
    return this.parentElement;
  }

  get isConnected() {
    let top = this;
    while (top.parentElement) top = top.parentElement;
    return top.tagName === 'HTML';
  }

  append(...nodes) {
    for (const node of nodes) {
      node.remove();
      node.parentElement = this;
      this.children.push(node);
    }
  }

  before(node) {
    node.remove();
    const siblings = this.parentElement.children;
    siblings.splice(siblings.indexOf(this), 0, node);
    node.parentElement = this.parentElement;
  }

  remove() {
    if (!this.parentElement) return;
    const siblings = this.parentElement.children;
    siblings.splice(siblings.indexOf(this), 1);
    this.parentElement = null;
  }

  contains(node) {
    for (let at = node; at; at = at.parentElement) if (at === this) return true;
    return false;
  }

  getAttribute(name) {
    if (name.startsWith('data-')) {
      const key = name.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      return key in this.dataset ? this.dataset[key] : null;
    }
    return this.attrs.has(name) ? this.attrs.get(name) : null;
  }

  setAttribute(name, value) {
    this.attrs.set(name, String(value));
  }

  removeAttribute(name) {
    this.attrs.delete(name);
  }

  addEventListener(type, listener) {
    (this.listeners[type] ??= []).push(listener);
  }

  removeEventListener(type, listener) {
    this.listeners[type] = (this.listeners[type] ?? []).filter((known) => known !== listener);
  }

  /** Calls this element's listeners for `type`, with `event` (its target this element unless given). */
  fire(type, event = {}) {
    const full = { target: this, preventDefault() {}, ...event };
    for (const listener of this.listeners[type] ?? []) listener(full);
  }

  dispatchEvent(event) {
    this.fire(event.type, event);
    return true;
  }

  matches(selector) {
    return matches(this, selector);
  }

  closest(selector) {
    for (let at = this; at; at = at.parentElement) if (at.matches(selector)) return at;
    return null;
  }

  descendants() {
    return this.children.flatMap((child) => [child, ...child.descendants()]);
  }

  querySelectorAll(selector) {
    const scoped = selector.match(/^:scope\s*>\s*(.+)$/);
    if (scoped) return this.children.filter((child) => child.matches(scoped[1]));
    return this.descendants().filter((element) => element.matches(selector));
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] ?? null;
  }

  getBoundingClientRect() {
    return { top: 0, bottom: 10, left: 0, right: 100, width: 100, height: 10 };
  }

  getClientRects() {
    return [this.getBoundingClientRect()];
  }

  scrollIntoView() {
    this.scrolls += 1;
  }

  scrollTo() {}
  focus() {}
}

/** A <video> whose length the browser does not know until it has read to its end, as the recorder writes it. */
class FakeVideo extends FakeElement {
  constructor(options) {
    super('video', options);
    this.duration = Infinity;
    this.readyState = 0;
    this.paused = true;
    this.ended = false;
    this.seeking = false;
    this.error = null;
    this.time = 0;
    this.seeks = [];
  }

  get currentTime() {
    return this.time;
  }

  set currentTime(value) {
    this.seeks.push(value);
    this.time = Math.min(value, Number.isFinite(this.duration) ? this.duration : value);
  }

  pause() {
    this.paused = true;
  }

  /** The browser has read the file's start; a long page parsed after this would see readyState instead. */
  loadMetadata() {
    this.readyState = 1;
    this.fire('loadedmetadata');
  }

  /** The seek past the end lands: the browser now knows the length. */
  measured(seconds) {
    this.duration = seconds;
    this.time = seconds;
    this.fire('seeked');
  }
}

/** A replay player as templates/replay.js makes one, recording what it is asked to show. */
function fakeReplay(endAt = 10_000) {
  const player = {
    at: 0,
    shows: [],
    pauses: 0,
    moved: () => {},
    show(at, inSight) {
      player.shows.push([at, inSight]);
      player.at = Math.min(at, endAt);
    },
    now: () => player.at,
    pause() {
      player.pauses += 1;
    },
    end: () => endAt,
    /** The replay got to `at`, playing or not, and says so. */
    go(at, playing) {
      player.at = at;
      player.moved(at, playing);
    },
  };
  return player;
}

/**
 * A report page with the replay and the video in the media panel, the steps
 * at `steps` (ms after the recording started), opened at `href`, with
 * templates/report.js run on it.
 */
function openReport({ href = 'file:///s/report.html', steps = [1000, 2000, 3000], videoOffset = 0, openAt = null } = {}) {
  const html = new FakeElement('html');
  const body = new FakeElement('body');
  html.append(body);
  const media = new FakeElement('section', { id: 'media', className: 'media', data: openAt === null ? {} : { openAt: String(openAt) } });
  const switcher = new FakeElement('div', { className: 'media-switch', attrs: { role: 'tablist' }, hidden: true });
  const tab = (name) =>
    new FakeElement('button', { id: `media-tab-${name}`, className: 'media-tab', attrs: { role: 'tab', 'aria-controls': name } });
  const tabs = { replay: tab('replay'), video: tab('video') };
  switcher.append(tabs.replay, tabs.video);
  const replayPanel = new FakeElement('section', { id: 'replay', className: 'panel replay' });
  const videoPanel = new FakeElement('section', { id: 'video', className: 'panel video-panel' });
  const video = new FakeVideo({ id: 'session-video', data: { offset: String(videoOffset) } });
  videoPanel.append(video);
  media.append(switcher, replayPanel, videoPanel);
  const stepsPane = new FakeElement('section', { id: 'steps', className: 'panel' });
  const list = new FakeElement('ol', { className: 'timeline' });
  const rows = steps.map((at) => new FakeElement('li', { className: 'step', data: { at: String(at) } }));
  list.append(...rows);
  stepsPane.append(list);
  body.append(media, stepsPane);

  const location = new URL(href);
  const windowListeners = {};
  const documentListeners = {};
  const document = {
    documentElement: html,
    readyState: 'complete',
    getElementById: (id) => html.descendants().find((element) => element.id === id) ?? null,
    querySelector: (selector) => html.querySelector(selector),
    querySelectorAll: (selector) => html.querySelectorAll(selector),
    createElement: (tag) => new FakeElement(tag),
    addEventListener: (type, listener) => (documentListeners[type] ??= []).push(listener),
    dispatchEvent: () => true,
  };
  const window = {
    innerHeight: 800,
    matchMedia: () => ({ matches: false }),
    addEventListener: (type, listener) => (windowListeners[type] ??= []).push(listener),
  };
  const history = {
    state: null,
    replaceState(_state, _title, url) {
      const next = new URL(url, location.href);
      location.search = next.search;
      location.hash = next.hash;
    },
  };
  const context = vm.createContext({
    window,
    document,
    location,
    history,
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    URLSearchParams,
    URL,
    Event: class {
      constructor(type) {
        this.type = type;
      }
    },
    HTMLMediaElement: { HAVE_METADATA: 1 },
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
    performance,
    setTimeout,
    clearTimeout,
    requestAnimationFrame: (fn) => setTimeout(fn, 0),
    getComputedStyle: () => ({ position: 'static' }),
    console,
  });
  vm.runInContext(SOURCE, context);
  const api = context.window.stepcast;
  api.registerPanel('steps', stepsPane);
  const report = {
    api,
    tabs,
    video,
    rows,
    switcher,
    replayPanel,
    videoPanel,
    /** The rows marked as current, by their data-at. */
    current: () => rows.filter((row) => row.classList.contains('current')).map((row) => Number(row.dataset.at)),
    past: () => rows.filter((row) => row.classList.contains('past')).map((row) => Number(row.dataset.at)),
    /** replay.js handing its player over, once its events are unpacked. */
    addReplay(player) {
      media.fire('stepcast:player', { target: replayPanel, detail: player });
      return player;
    },
    /** A click on the switch's tab for `name`. */
    choose(name) {
      switcher.fire('click', { target: tabs[name] });
    },
    shown: () => [replayPanel, videoPanel].filter((panel) => !panel.hidden).map((panel) => panel.id),
  };
  return report;
}

test('the rows follow the player in sight: past and current as it plays', () => {
  const report = openReport();
  const replay = report.addReplay(fakeReplay());
  const heard = [];
  report.api.onTime((at, playing) => heard.push([at, playing]));
  replay.go(2500, true);
  assert.deepEqual(report.current(), [2000]);
  assert.deepEqual(report.past(), [1000, 2000]);
  assert.deepEqual(heard, [[2500, true]]);
  assert.equal(report.api.now(), 2500);
  // Back to the start: nothing is current.
  replay.go(500, false);
  assert.deepEqual(report.current(), []);
  assert.deepEqual(report.past(), []);
});

test('a step chosen shows its moment in every player, playing only the one in sight', () => {
  const report = openReport();
  const replay = report.addReplay(fakeReplay());
  report.video.loadMetadata();
  report.video.measured(20);
  report.api.seek(3000, { row: report.rows[2] });
  assert.deepEqual(replay.shows.at(-1), [3000, true]);
  assert.equal(report.video.currentTime, 3);
  assert.deepEqual(report.current(), [3000]);
  // The replay plays from a moment before the step: the row stays marked until it gets there.
  replay.go(2100, true);
  assert.deepEqual(report.current(), [3000]);
  replay.go(3000, true);
  replay.go(3200, true);
  assert.deepEqual(report.current(), [3000]);
});

test('the switch shows one player at a time, at the moment the other was at; the hidden one moves no rows', () => {
  const report = openReport({ videoOffset: 500 });
  const replay = report.addReplay(fakeReplay());
  report.video.loadMetadata();
  report.video.measured(20);
  assert.equal(report.switcher.hidden, false);
  assert.deepEqual(report.shown(), ['replay']);
  replay.go(2500, false);
  report.choose('video');
  assert.deepEqual(report.shown(), ['video']);
  assert.equal(replay.pauses, 1);
  // The video is 0.5 s behind the steps' clock.
  assert.equal(report.video.currentTime, 2);
  assert.equal(report.tabs.video.getAttribute('aria-selected'), 'true');
  assert.equal(report.tabs.replay.getAttribute('aria-selected'), 'false');
  // The replay, out of sight, moves no rows; the video does.
  replay.go(1200, true);
  assert.deepEqual(report.current(), [2000]);
  report.video.time = 0.6;
  report.video.paused = false;
  report.video.fire('timeupdate');
  assert.deepEqual(report.current(), [1000]);
  assert.equal(report.api.now(), 1100);
  // And back, at the video's moment.
  report.choose('replay');
  assert.deepEqual(replay.shows.at(-1), [1100, false]);
});

test('switching away from a video still measuring its length carries the moment it was asked for', () => {
  const report = openReport({ href: 'file:///s/report.html?media=video' });
  report.video.loadMetadata();
  assert.deepEqual(report.video.seeks, [1e101], 'measuring');
  const replay = report.addReplay(fakeReplay());
  assert.deepEqual(report.shown(), ['video']);
  report.api.seek(4000, { play: false });
  // The replay, out of sight, went elsewhere meanwhile (its own position bar).
  replay.at = 7000;
  const before = replay.shows.length;
  report.choose('replay');
  assert.equal(replay.shows.length, before + 1);
  assert.deepEqual(replay.shows.at(-1), [4000, false]);
  assert.equal(report.api.now(), 4000);
  // Once measured, the video goes to that moment.
  report.video.measured(20);
  assert.equal(report.video.currentTime, 4);
});

test('a link to the video shows its panel and scrolls to it', () => {
  const report = openReport({ href: 'file:///s/report.html#video' });
  assert.deepEqual(report.shown(), ['video']);
  assert.equal(report.videoPanel.scrolls, 1);
});

test('a step past the replay end stays marked when the replay stops at its end', () => {
  const report = openReport({ steps: [1000, 2000, 12_000] });
  const replay = report.addReplay(fakeReplay(10_000));
  report.api.seek(12_000, { row: report.rows[2] });
  assert.deepEqual(replay.shows.at(-1), [12_000, true]);
  // It plays up to its end and stops there, short of the step.
  replay.go(9500, true);
  replay.go(10_000, false);
  assert.deepEqual(report.current(), [12_000]);
  // Played again from the start, the rows follow it as usual.
  replay.go(1500, true);
  assert.deepEqual(report.current(), [1000]);
});

test('a step before the end is let go once the player stops elsewhere', () => {
  const report = openReport();
  const replay = report.addReplay(fakeReplay(10_000));
  report.api.seek(3000, { row: report.rows[2] });
  // Paused on the way (or moved with the position bar): the rows follow it.
  replay.go(2100, false);
  assert.deepEqual(report.current(), [2000]);
});
