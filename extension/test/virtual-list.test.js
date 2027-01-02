// The virtual list of the Network and Console panes (templates/panels.js):
// a list drawn while its pane already shows (the page opened on that pane)
// still listens to its box's scrolling, so rows come in as it scrolls.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const between = (from, to) => source.slice(source.indexOf(from), source.indexOf(to));
const code = `${between('  function el(', '  /** Text with every')}${between('// <virtual-list>', '// </virtual-list>')}`;

/** Just enough of an element for the list: a tree, listeners, a fixed box. */
class FakeNode {
  constructor() {
    this.children = [];
    this.parentElement = null;
    this.style = {};
    this.listeners = new Map();
    this.overflowY = 'visible';
    this.offsetHeight = 25;
    this.offsetParent = {};
    this.isConnected = true;
  }
  append(...nodes) { for (const n of nodes) this.insertBefore(n, null); }
  insertBefore(node, before) {
    node.remove?.();
    node.parentElement = this;
    const at = before ? this.children.indexOf(before) : -1;
    if (at < 0) this.children.push(node);
    else this.children.splice(at, 0, node);
  }
  remove() {
    if (!this.parentElement) return;
    this.parentElement.children.splice(this.parentElement.children.indexOf(this), 1);
    this.parentElement = null;
  }
  setAttribute() {}
  closest() { return null; }
  contains() { return false; }
  querySelectorAll() { return []; }
  getBoundingClientRect() { return { top: 0, bottom: 500 }; }
  addEventListener(type, fn) { this.listeners.set(type, [...(this.listeners.get(type) ?? []), fn]); }
  removeEventListener(type, fn) { this.listeners.set(type, (this.listeners.get(type) ?? []).filter((f) => f !== fn)); }
}

function setUp() {
  const observers = [];
  const frames = [];
  const context = {
    Node: FakeNode,
    document: { body: new FakeNode(), activeElement: null, createElement: () => new FakeNode(), createTextNode: () => new FakeNode() },
    window: { innerHeight: 800, listeners: new Map(), addEventListener: FakeNode.prototype.addEventListener, removeEventListener: FakeNode.prototype.removeEventListener },
    getComputedStyle: (node) => ({ overflowY: node.overflowY }),
    requestAnimationFrame: (fn) => frames.push(fn),
    ResizeObserver: class { constructor(fn) { observers.push(fn); } observe() {} unobserve() {} },
  };
  vm.runInNewContext(`${code}; this.virtualList = virtualList;`, context);
  return { context, observers, frames };
}

test('a list drawn while its pane shows listens to its box scrolling', () => {
  const { context, observers, frames } = setUp();
  const box = new FakeNode();
  box.overflowY = 'auto';
  box.parentElement = context.document.body;
  const list = context.virtualList({ build: () => new FakeNode(), estimate: () => 25 });
  box.append(list.element);
  // The pane shows from the start: the items are drawn at once, and only
  // then does the list's size observer run.
  list.setItems(Array.from({ length: 500 }, (_, i) => ({ i })));
  for (const fn of observers) fn([]);
  const listeners = box.listeners.get('scroll') ?? [];
  assert.equal(listeners.length, 1, 'one scroll listener on the box');
  // Scrolling asks for a frame, which draws the rows now in sight.
  for (const fn of listeners) fn();
  assert.ok(frames.length > 0);
});

test('the listener moves with the box, and is not added twice', () => {
  const { context, observers } = setUp();
  const first = new FakeNode();
  first.overflowY = 'auto';
  first.parentElement = context.document.body;
  const list = context.virtualList({ build: () => new FakeNode(), estimate: () => 25 });
  first.append(list.element);
  list.setItems([{ i: 0 }]);
  for (const fn of observers) fn([]);
  for (const fn of observers) fn([]);
  assert.equal(first.listeners.get('scroll').length, 1);
  // The box stops scrolling (a wider window): the page's window scrolls instead.
  first.overflowY = 'visible';
  context.window.listeners.delete('scroll');
  for (const fn of observers) fn([]);
  assert.equal(first.listeners.get('scroll').length, 0);
  assert.equal(context.window.listeners.get('scroll').length, 1);
});

test('a row that grows moves the list at the next frame, not inside the observer (no ResizeObserver loop)', () => {
  const { context, observers, frames } = setUp();
  const box = new FakeNode();
  box.overflowY = 'auto';
  box.parentElement = context.document.body;
  const list = context.virtualList({ build: () => new FakeNode(), estimate: () => 25, measure: true });
  box.append(list.element);
  list.setItems(Array.from({ length: 50 }, (_, i) => ({ i })));
  const before = list.element.style.height;
  const row = list.nodeOf(list.items()[0]);
  row.offsetHeight = 60;
  // The first observer the list makes measures its rows.
  observers[0]([{ target: row }]);
  assert.equal(list.element.style.height, before, 'unchanged inside the callback');
  for (const fn of frames.splice(0)) fn();
  assert.notEqual(list.element.style.height, before, 'moved at the next frame');
});

test('rows drawn by render never overlap, whatever height was guessed for them', () => {
  const { context } = setUp();
  const box = new FakeNode();
  box.overflowY = 'auto';
  box.parentElement = context.document.body;
  // Rows 60 px high, guessed at 25 px: drawn and measured in the same render.
  const build = () => {
    const node = new FakeNode();
    node.offsetHeight = 60;
    return node;
  };
  const list = context.virtualList({ build, estimate: () => 25, measure: true });
  box.append(list.element);
  list.setItems(Array.from({ length: 40 }, (_, i) => ({ i })));
  const ys = list.items().map((item) => list.nodeOf(item)).filter(Boolean)
    .map((node) => Number(/translateY\((-?[\d.]+)px\)/.exec(node.style.transform)[1])).sort((a, b) => a - b);
  assert.ok(ys.length > 5);
  for (let k = 1; k < ys.length; k += 1) assert.ok(ys[k] - ys[k - 1] >= 60, `row ${k} at ${ys[k]}, the one above at ${ys[k - 1]}`);
});

test('printing draws every row in the page flow, and the list goes back to the rows in sight after', () => {
  const { context } = setUp();
  const box = new FakeNode();
  box.overflowY = 'auto';
  box.parentElement = context.document.body;
  const list = context.virtualList({ build: () => new FakeNode(), estimate: () => 25 });
  box.append(list.element);
  list.setItems(Array.from({ length: 500 }, (_, i) => ({ i })));
  const rows = () => list.element.children.filter((n) => n.item).length;
  const inSight = rows();
  assert.ok(inSight < 100, `only the rows in sight on screen (${inSight})`);
  const classes = new Set();
  list.element.classList = { toggle: (c, on) => (on ? classes.add(c) : classes.delete(c)) };
  for (const fn of context.window.listeners.get('beforeprint')) fn();
  assert.equal(rows(), 500, 'every row while printing');
  assert.ok(classes.has('printing'));
  // In order, so the print reads top to bottom.
  const order = list.element.children.filter((n) => n.item).map((n) => n.item.i);
  assert.deepEqual(order, Array.from({ length: 500 }, (_, i) => i));
  for (const fn of context.window.listeners.get('afterprint')) fn();
  assert.ok(!classes.has('printing'));
  assert.ok(rows() < 100, 'back to the rows in sight');
});
