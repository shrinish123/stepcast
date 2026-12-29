// content/replay.js run in a node:vm context with a fake rrweb recorder and
// just enough of a page: batching, segments, stopping, and the style watcher.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../content/replay.js', import.meta.url), 'utf8');
/** Injected before rrweb and replay.js, as the recorder does. */
const FIELDS = readFileSync(new URL('../content/fields.js', import.meta.url), 'utf8');
const SHOW_SECRETS = readFileSync(new URL('../content/show-secrets.js', import.meta.url), 'utf8');

/** rrweb's record(), recording the options it was given; `first` are emitted after its first snapshot. */
function fakeRecord(first = []) {
  const record = (options) => {
    record.calls.push(options);
    record.emit = options.emit;
    record.running = true;
    // rrweb starts with a meta event and a full snapshot.
    options.emit({ type: 4, data: { href: 'https://app.test/', width: 800, height: 600 }, timestamp: 1 });
    options.emit({ type: 2, data: { node: { type: 0, id: 1, childNodes: [] } }, timestamp: 1 });
    for (const event of first) options.emit(event);
    return () => {
      record.running = false;
      record.stops += 1;
    };
  };
  record.calls = [];
  record.stops = 0;
  record.running = false;
  record.ids = new Map();
  record.resets = 0;
  record.mirror = {
    getId: (node) => record.ids.get(node) ?? -1,
    getNode: (id) => [...record.ids].find(([, known]) => known === id)?.[0] ?? null,
    reset: () => {
      record.resets += 1;
    },
  };
  return record;
}

/** A stylesheet whose rules can change behind rrweb's back, as insertRule does. */
function fakeSheet(ownerNode, rules) {
  return {
    ownerNode,
    rules: [...rules],
    get cssRules() {
      return this.rules.map((cssText) => ({ cssText }));
    },
  };
}

/** Runs replay.js in a fresh top document. */
function loadPage({ top = true, first = [], fields = false, passwords = [], elements = [], undefinedElements = [], collectAssets, showSecrets = false, globals = {} } = {}) {
  const listeners = [];
  const window = {
    addEventListener(type, fn, options) {
      const entry = { type, fn };
      listeners.push(entry);
      options?.signal?.addEventListener('abort', () => listeners.splice(listeners.indexOf(entry), 1));
    },
  };
  const page = {
    record: fakeRecord(first),
    runtime: { id: 'extension-id', sent: [], reply: { recording: true, replay: true } },
    document: {
      styleSheets: [],
      visibilityState: 'visible',
      queries: [],
      querySelectorAll(selector) {
        page.document.queries.push(selector);
        if (selector === '*') return elements;
        return selector === ':not(:defined)' ? undefinedElements : passwords;
      },
    },
    timers: [],
    context: null,
    inject() {
      vm.runInContext(SOURCE, page.context);
    },
    fire(type, event) {
      for (const entry of listeners.filter((l) => l.type === type)) entry.fn(event);
    },
    /** Runs the interval timers (the style watcher). */
    tickStyles() {
      for (const timer of page.timers.filter((t) => t.repeat && !t.cleared)) timer.fn();
    },
    /** Runs the pending flush timer, as one second passing would. */
    tickFlush() {
      for (const timer of page.timers.filter((t) => !t.repeat && !t.cleared)) {
        timer.cleared = true;
        timer.fn();
      }
    },
    get batches() {
      return page.runtime.sent;
    },
    get replay() {
      return page.context.__stepcastReplay;
    },
  };
  page.runtime.sendMessage = (message) => {
    if (!page.runtime.id) throw new Error('Extension context invalidated.');
    page.runtime.sent.push(message);
    return Promise.resolve(page.runtime.reply);
  };
  window.top = top ? window : {};
  const timer = (repeat) => (fn) => {
    const handle = { fn, repeat, cleared: false };
    page.timers.push(handle);
    return handle;
  };
  const clear = (handle) => {
    if (handle) handle.cleared = true;
  };
  page.context = vm.createContext({
    window,
    chrome: { runtime: page.runtime },
    document: page.document,
    rrwebRecord: { record: page.record },
    __stepcastReplayAssets: collectAssets,
    crypto: globalThis.crypto,
    setTimeout: timer(false),
    setInterval: timer(true),
    clearTimeout: clear,
    clearInterval: clear,
    AbortController,
    Date,
    JSON,
    Uint32Array,
    getComputedStyle: (el) => ({ getPropertyValue: (name) => el.style?.[name] ?? '' }),
    WeakRef,
    ...globals,
  });
  if (fields && showSecrets) vm.runInContext(SHOW_SECRETS, page.context);
  if (fields) vm.runInContext(FIELDS, page.context);
  page.inject();
  return page;
}

const tick = () => new Promise((resolve) => setImmediate(resolve));

/** `value`, made in the page's realm, as plain values of this one, so deepEqual can compare it. */
const plain = (value) => JSON.parse(JSON.stringify(value));

test('records the top document only, with every input masked', () => {
  assert.equal(loadPage({ top: false }).record.calls.length, 0);
  const page = loadPage();
  assert.equal(page.record.calls.length, 1);
  const options = page.record.calls[0];
  assert.equal(options.maskAllInputs, true);
  assert.equal(options.blockSelector, '[data-stepcast-block]');
  assert.equal(options.slimDOMOptions.script, true);
  assert.equal(options.recordCanvas, false);
  assert.equal(options.inlineImages, false);
  assert.ok(options.sampling.mousemove >= 50, 'pointer moves are throttled');
});

test('rrweb finds a custom element registry that knows no element, not a null that throws', () => {
  // The isolated world has customElements === null, and rrweb calls get() on it for every element.
  const page = loadPage();
  assert.equal(page.context.customElements.get('x-widget'), undefined);
  assert.equal('define' in page.context.customElements, false, 'rrweb does not wrap define() of a registry without one');
  assert.equal(page.record.calls.length, 1);
});

test('events go out in numbered batches of one segment, within a second', () => {
  const page = loadPage();
  assert.equal(page.batches.length, 0, 'not at once');
  page.record.emit({ type: 3, data: { source: 3, id: 1, x: 0, y: 10 }, timestamp: 2 });
  page.tickFlush();
  page.record.emit({ type: 3, data: { source: 3, id: 1, x: 0, y: 20 }, timestamp: 3 });
  page.tickFlush();
  assert.deepEqual(page.batches.map((b) => [b.seq, b.events.length]), [[0, 3], [1, 1]]);
  const [first, second] = page.batches;
  assert.equal(first.stepcast, 'replay');
  assert.match(first.segment, /^[A-Za-z0-9-]{1,64}$/);
  assert.equal(second.segment, first.segment);
  assert.equal(first.units, first.events.reduce((sum, event) => sum + JSON.stringify(event).length, 0));
});

test('a large batch goes out at once', () => {
  const page = loadPage();
  page.record.emit({ type: 3, data: { source: 0, adds: [], texts: [{ id: 1, value: 'x'.repeat(600 * 1024) }] }, timestamp: 2 });
  assert.equal(page.batches.length, 1);
});

test('a first snapshot too large to send ends the document recording', () => {
  // rrweb emits the first snapshot before record() returns its stop function.
  const huge = { type: 2, data: { node: { type: 0, id: 1, textContent: 'x'.repeat(9 * 1024 * 1024) } }, timestamp: 1 };
  const page = loadPage({ first: [huge] });
  assert.equal(page.record.running, false, "rrweb's own stop ran");
  assert.equal(page.record.stops, 1);
  page.tickStyles();
  page.tickFlush();
  assert.equal(page.batches.length, 0);
});

/** Whether `el` matches one of a list of attribute selectors such as `[role=textbox]` or `[data-stepcast-mask]`. */
function matchesAttributes(el, selector) {
  // `defined: false` stands for a custom element before customElements.define().
  if (selector === ':defined') return el.defined !== false;
  if (selector === ':not(:defined)') return el.defined === false;
  return selector.split(',').some((part) => {
    const [, name, value] = /^\[([\w-]+)(?:=([^\]]+))?\]$/.exec(part.trim().replace(/:not\(.*\)$/, '')) ?? [];
    if (!name) throw new Error(`the fake element does not support the selector ${part}`);
    return value === undefined ? el.hasAttribute(name) : el.getAttribute(name) === value;
  });
}

/** Just enough of an element for content/fields.js. */
class FakeElement {
  constructor(tag, { attrs = {}, parent = null, editable = false, type, text = '' } = {}) {
    this.tagName = tag.toUpperCase();
    this.attrs = attrs;
    this.parentElement = parent;
    this.isContentEditable = editable;
    this.textContent = text;
    this.innerText = text;
    this.labels = [];
    this.isConnected = true;
    if (tag === 'input') this.type = type ?? attrs.type ?? 'text';
  }

  getAttribute(name) {
    return this.attrs[name] ?? null;
  }

  hasAttribute(name) {
    return name in this.attrs;
  }

  matches(selector) {
    return matchesAttributes(this, selector);
  }

  closest(selector) {
    for (let el = this; el; el = el.parentElement) if (el.matches(selector)) return el;
    return null;
  }

  querySelector() {
    return null;
  }

  getRootNode() {
    return { getElementById: () => null };
  }
}

test('without the fields classifier, every field and editor is masked', () => {
  const { maskInputFn, maskTextFn } = loadPage().record.calls[0];
  const search = new FakeElement('input', { attrs: { name: 'q' } });
  assert.equal(maskInputFn('my query', search), '********');
  assert.equal(maskTextFn('my note', new FakeElement('p', { editable: true })), '** ****');
});

test('the replay masks the fields whose steps are redacted, and keeps the others', () => {
  const { maskAllInputs, maskInputFn } = loadPage({ fields: true }).record.calls[0];
  // Every field's value goes through maskInputFn.
  assert.equal(maskAllInputs, true);
  for (const attrs of [{ name: 'q', type: 'search' }, { name: 'email' }, { placeholder: 'Search builds' }]) {
    assert.equal(maskInputFn('TE-1234', new FakeElement('input', { attrs })), 'TE-1234', JSON.stringify(attrs));
  }
  const secret = [
    { type: 'password' },
    { name: 'otp' },
    { autocomplete: 'one-time-code' },
    { autocomplete: 'cc-number' },
    { name: 'cardNumber' },
    { 'aria-label': 'Verification code' },
    { maxlength: '1', inputmode: 'numeric' },
  ];
  for (const attrs of secret) {
    assert.equal(maskInputFn('4242', new FakeElement('input', { attrs })), '****', JSON.stringify(attrs));
  }
  const marked = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  assert.equal(maskInputFn('Sam', new FakeElement('input', { attrs: { name: 'name' }, parent: marked })), '***');
  assert.equal(maskInputFn('x', null), '*', 'no element is masked');
});

test('with redaction off, the replay masks no field, editor or marked text', () => {
  const { maskInputFn, maskTextFn } = loadPage({ fields: true, showSecrets: true }).record.calls[0];
  for (const attrs of [{ type: 'password' }, { autocomplete: 'cc-number' }, { name: 'otp' }]) {
    assert.equal(maskInputFn('4242', new FakeElement('input', { attrs })), '4242', JSON.stringify(attrs));
  }
  const marked = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  assert.equal(maskInputFn('Sam', new FakeElement('input', { attrs: { name: 'name' }, parent: marked })), 'Sam');
  assert.equal(maskTextFn('my note', new FakeElement('p', { parent: marked })), 'my note');
  assert.equal(maskTextFn('code', new FakeElement('p', { editable: true, attrs: { 'aria-label': 'Recovery code' } })), 'code');
});

test('a file picker, a former password field and a classifier that throws are masked', () => {
  const page = loadPage({ fields: true });
  const { maskInputFn, maskTextFn } = page.record.calls[0];
  assert.equal(maskInputFn('C:\\fakepath\\a.pdf', new FakeElement('input', { attrs: { type: 'file' } })), '*'.repeat(17));
  assert.equal(maskInputFn('hunter2', new FakeElement('input', { attrs: { 'data-rr-is-password': 'true' } })), '*******');
  const broken = new FakeElement('input', { attrs: { name: 'q' } });
  broken.getAttribute = () => {
    throw new Error('detached');
  };
  assert.equal(maskInputFn('abc', broken), '***');
  const editor = new FakeElement('p', { editable: true });
  editor.closest = () => {
    throw new Error('detached');
  };
  assert.equal(maskTextFn('ab c', editor), '** *');
});

test('every password field in the page is noted secret when the recording arms', () => {
  const field = new FakeElement('input', { attrs: { type: 'password', name: 'pw2' } });
  const page = loadPage({ fields: true, passwords: [field] });
  // Shown as text by its button before anything is typed.
  field.type = 'text';
  field.attrs.type = 'text';
  assert.equal(page.record.calls[0].maskInputFn('PWBEFORE', field), '********');
});

test('a field found secret once stays masked, however the page changes it', () => {
  const { maskInputFn } = loadPage({ fields: true }).record.calls[0];
  const field = new FakeElement('input', { attrs: { type: 'password' } });
  assert.equal(maskInputFn('hunter2', field), '*******');
  // A show-password toggle makes it a text field.
  field.type = 'text';
  field.attrs.type = 'text';
  assert.equal(maskInputFn('hunter2', field), '*******');
});

test('an editor is recorded as page text, unless it looks secret or is marked to be masked', () => {
  const { maskTextSelector, maskTextFn } = loadPage({ fields: true }).record.calls[0];
  // Editors and marked elements are handed to maskTextFn; other page text is not.
  assert.equal(maskTextSelector, '[data-stepcast-mask],[contenteditable]:not([contenteditable=false]),[slot],[data-stepcast-slot-host]');
  const editor = new FakeElement('div', { attrs: { contenteditable: 'true', 'aria-label': 'Message' }, editable: true });
  const paragraph = new FakeElement('p', { parent: editor, editable: true });
  assert.equal(maskTextFn('hello there', paragraph), 'hello there');
  const secret = new FakeElement('div', { attrs: { contenteditable: 'true', 'aria-label': 'Recovery code' }, editable: true });
  assert.equal(maskTextFn('ab12 cd34', new FakeElement('p', { parent: secret, editable: true })), '**** ****');
  const marked = new FakeElement('span', { attrs: { 'data-stepcast-mask': '' }, parent: paragraph, editable: true });
  assert.equal(maskTextFn('Sam', marked), '***');
  // A part of the editor that cannot be edited is page text.
  const island = new FakeElement('span', { attrs: { contenteditable: 'false' }, parent: secret });
  assert.equal(maskTextFn('Mention', island), 'Mention');
});

test('an event too large to send ends the document recording', () => {
  const page = loadPage();
  page.record.emit({ type: 3, data: { source: 0, texts: [{ id: 1, value: 'x'.repeat(9 * 1024 * 1024) }] }, timestamp: 2 });
  assert.equal(page.record.running, false);
  page.tickFlush();
  assert.equal(page.batches.length, 0, 'what was queued goes nowhere');
});

test('injecting again in a document that records does nothing; a new document starts a new segment', () => {
  const page = loadPage();
  page.inject();
  assert.equal(page.record.calls.length, 1);
  page.tickFlush();
  const next = loadPage();
  next.tickFlush();
  assert.notEqual(next.batches[0].segment, page.batches[0].segment);
  assert.equal(next.batches[0].seq, 0);
});

test('the disarm hands back what was not sent and stops', () => {
  const page = loadPage();
  const rest = page.context.__stepcastReplayDisarm();
  assert.equal(page.record.running, false);
  assert.deepEqual(plain(rest.events.map((event) => event.type)), [4, 2]);
  assert.equal(rest.seq, 0);
  assert.equal(page.context.__stepcastReplayDisarm(), null, 'once');
  page.tickFlush();
  assert.equal(page.batches.length, 0);
});

test("a stopped recording lets go of rrweb's map of the page's nodes", () => {
  const page = loadPage();
  assert.equal(page.record.resets, 0);
  page.context.__stepcastReplayDisarm();
  assert.ok(page.record.resets >= 1);
});

test('an answer that the replay is full or the tab not recorded stops the recording', async () => {
  const page = loadPage();
  page.runtime.reply = { recording: true, replay: false };
  page.tickFlush();
  await tick();
  assert.equal(page.record.running, false);
  const other = loadPage();
  other.runtime.reply = { recording: false };
  other.tickFlush();
  await tick();
  assert.equal(other.record.running, false);
});

test('an answer that the tab is not recorded sends what was queued since before it stops', async () => {
  const page = loadPage();
  page.runtime.reply = { recording: false, replay: true };
  page.tickFlush();
  // More happens in the page before the answer comes.
  page.record.emit({ type: 3, data: { source: 2 }, timestamp: 5 });
  await tick();
  assert.equal(page.record.running, false);
  assert.deepEqual(plain(page.batches.map((b) => b.seq)), [0, 1]);
  assert.deepEqual(plain(page.batches[1].events.map((e) => e.timestamp)), [5]);
  // A full replay takes nothing more.
  const full = loadPage();
  full.runtime.reply = { recording: true, replay: false };
  full.tickFlush();
  full.record.emit({ type: 3, data: { source: 2 }, timestamp: 5 });
  await tick();
  assert.equal(full.record.running, false);
  assert.equal(full.batches.length, 1);
});

test('two injections that land after the recording ended leave its answer to stop in force', async () => {
  const page = loadPage();
  page.runtime.reply = { recording: false };
  page.tickFlush();
  // The second of two injections still on their way when the disarm ran.
  page.inject();
  await tick();
  assert.equal(page.record.calls.length, 1);
  assert.equal(page.record.running, false);
});

test('a page put in the back/forward cache stops, and a new injection after its restore starts again', () => {
  const page = loadPage();
  page.fire('pagehide', { persisted: true });
  assert.equal(page.batches.length, 1, 'what was queued is sent first');
  assert.equal(page.record.running, false);
  page.inject();
  assert.equal(page.record.calls.length, 2);
  page.tickFlush();
  assert.notEqual(page.batches[1].segment, page.batches[0].segment);
  assert.equal(page.batches[1].seq, 0);
});

test('a reloaded extension stops the copy it left behind', () => {
  const page = loadPage();
  page.runtime.id = undefined;
  page.tickStyles();
  assert.equal(page.record.running, false);
});

test('stylesheet rules inserted by page scripts are added to the replay', () => {
  const page = loadPage();
  const styleNode = {};
  page.record.ids.set(styleNode, 42);
  const sheet = fakeSheet(styleNode, ['.a{color:red}', '.z{color:blue}']);
  page.document.styleSheets.push(sheet);
  // A full snapshot notes every stylesheet's rules, as it holds them.
  page.record.emit({ type: 2, data: {}, timestamp: 5 });
  page.tickFlush();
  sheet.rules.splice(1, 0, '.b{color:green}', '.c{margin:0}');
  sheet.rules.shift();
  page.tickStyles();
  page.tickStyles();
  page.tickFlush();
  const changes = page.batches.at(-1).events.map((event) => event.data);
  // Deletions first, in an event of their own: rrweb's replayer applies an
  // event's insertions before its deletions.
  assert.deepEqual(plain(changes), [
    { source: 8, id: 42, removes: [{ index: 0 }] },
    {
      source: 8,
      id: 42,
      adds: [
        { rule: '.b{color:green}', index: 0 },
        { rule: '.c{margin:0}', index: 1 },
      ],
    },
  ]);
  // Applied in order, the deletions then the insertions give the page's rules.
  const replayed = ['.a{color:red}', '.z{color:blue}'];
  for (const change of changes) {
    for (const { rule, index } of change.adds ?? []) replayed.splice(index, 0, rule);
    for (const { index } of change.removes ?? []) replayed.splice(index, 1);
  }
  assert.deepEqual(replayed, sheet.rules);
});

test('a stylesheet a mutation adds is noted as rrweb recorded it', () => {
  const page = loadPage();
  const styleNode = { sheet: null };
  styleNode.sheet = fakeSheet(styleNode, ['#done{color:red}']);
  page.record.ids.set(styleNode, 50);
  page.document.styleSheets.push(styleNode.sheet);
  const body = { type: 2, id: 49, tagName: 'div', childNodes: [{ type: 2, id: 50, tagName: 'style', childNodes: [] }] };
  page.record.emit({ type: 3, data: { source: 0, adds: [{ parentId: 1, nextId: null, node: body }] }, timestamp: 6 });
  // A rule the page inserts before the watcher first looks.
  styleNode.sheet.rules.push('.later{}');
  page.tickStyles();
  page.tickFlush();
  const added = page.batches.at(-1).events.filter((event) => event.data.source === 8);
  assert.deepEqual(plain(added.map((event) => event.data)), [{ source: 8, id: 50, adds: [{ rule: '.later{}', index: 1 }] }]);
});

test('stylesheets that cannot be read or have no recorded node are left alone', () => {
  const page = loadPage();
  const unrecorded = fakeSheet({}, ['.a{}']);
  const crossOrigin = {
    ownerNode: {},
    get cssRules() {
      throw new Error('SecurityError');
    },
  };
  page.document.styleSheets.push(unrecorded, crossOrigin);
  page.record.emit({ type: 2, data: {}, timestamp: 5 });
  page.tickFlush();
  const sent = page.batches.length;
  unrecorded.rules.push('.b{}');
  page.tickStyles();
  page.tickFlush();
  assert.equal(page.batches.length, sent);
});

test("the page's assets are collected from rrweb's events, and asked of the worker with the protocol", async () => {
  const made = [];
  const collectAssets = (options) => {
    const collector = { options, scanned: [], stopped: 0, scan: (event) => collector.scanned.push(event.type), stop: () => (collector.stopped += 1) };
    made.push(collector);
    return collector;
  };
  const page = loadPage({ collectAssets });
  const [collector] = made;
  assert.deepEqual(collector.scanned, [4, 2], 'from the first snapshot on');
  assert.equal(collector.options.mirror, page.record.mirror);
  page.runtime.reply = { type: 'image/png', data: 'QUJD' };
  assert.deepEqual(plain(await collector.options.request('https://app.test/a.png', 'asset')), { type: 'image/png', data: 'QUJD' });
  const [asked] = plain(page.runtime.sent);
  assert.equal(asked.stepcast, 'replay-asset');
  assert.equal(asked.url, 'https://app.test/a.png');
  assert.equal(asked.kind, 'asset');
  assert.equal(typeof asked.protocol, 'number');
  // What it sends goes out among the page's events.
  collector.options.emit({ type: 5, data: { tag: 'stepcast-asset', payload: {} }, timestamp: 3 });
  page.tickFlush();
  assert.deepEqual(plain(page.batches.at(-1).events.map((event) => event.type)), [4, 2, 5]);
  page.context.__stepcastReplayDisarm();
  assert.equal(collector.stopped, 1, 'it stops with the recording');
});

test('without the asset collector the replay records as before', () => {
  const page = loadPage({ collectAssets: () => {
    throw new Error('broken');
  } });
  assert.equal(page.record.running, true);
});

test('CSS that page scripts insert has its URLs made absolute before it is sent', () => {
  const collectAssets = () => ({ scan() {}, stop() {} });
  collectAssets.absoluteCss = (css, base) => css.replace(/url\(([^)]*)\)/g, (_, url) => `url("${new URL(url, base).href}")`);
  const page = loadPage({ collectAssets });
  page.document.baseURI = 'https://app.test/dir/page';
  page.record.emit({ type: 3, data: { source: 8, id: 4, adds: [{ rule: '.a { background: url(img/x.png) }', index: 0 }] }, timestamp: 2 });
  page.record.emit({ type: 3, data: { source: 13, id: 4, index: [0], set: { property: 'background', value: 'url(/y.png)' } }, timestamp: 3 });
  page.tickFlush();
  const events = plain(page.batches.at(-1).events);
  assert.equal(events.at(-2).data.adds[0].rule, '.a { background: url("https://app.test/dir/img/x.png") }');
  assert.equal(events.at(-1).data.set.value, 'url("https://app.test/y.png")');
});

test('the uncover attribute set on the fields a screenshot leaves uncovered is left out of the replay', () => {
  const page = loadPage();
  const uncover = 'data-stepcast-uncover-k3x9';
  page.record.emit({ type: 3, data: { source: 0, adds: [], removes: [], texts: [], attributes: [{ id: 7, attributes: { [uncover]: null } }] }, timestamp: 2 });
  page.record.emit({
    type: 3,
    data: {
      source: 0,
      adds: [],
      removes: [],
      texts: [],
      // The prefix alone is a page's own attribute.
      attributes: [{ id: 7, attributes: { [uncover]: null, class: 'dots' } }, { id: 8, attributes: { [uncover]: '' } }, { id: 9, attributes: { 'data-stepcast-uncover': '' } }],
    },
    timestamp: 3,
  });
  page.tickFlush();
  const events = page.batches.flatMap((batch) => batch.events).filter((event) => event.type === 3);
  assert.deepEqual(events.map((event) => event.data.attributes), [
    [
      { id: 7, attributes: { class: 'dots' } },
      { id: 9, attributes: { 'data-stepcast-uncover': '' } },
    ],
  ]);
});

test('a field the copy of fields.js in its own frame noted secret is masked by the top frame', () => {
  const { maskInputFn } = loadPage({ fields: true }).record.calls[0];
  // A same-origin frame: content/steps.js and its own fields.js run there.
  const frame = vm.createContext({ getComputedStyle: () => ({ getPropertyValue: () => '' }), WeakRef });
  vm.runInContext(FIELDS, frame);
  const field = new FakeElement('input', { attrs: { name: 'note' } });
  field.ownerDocument = { defaultView: frame };
  assert.equal(maskInputFn('private', field), 'private', 'a plain field');
  // Marked at focus in the frame, say, then moved out of the marked element.
  frame.__stepcastFields.markSecret(field);
  assert.equal(maskInputFn('private', field), '*******');
  // A page's object is no WeakSet: nothing is asked of it, nothing throws.
  const other = new FakeElement('input', { attrs: { name: 'note' } });
  other.ownerDocument = { defaultView: { __stepcastFields: { secretOnce: { has: () => true } } } };
  assert.equal(maskInputFn('plain', other), 'plain');
});

test('text and fields shown in a marked named slot are masked', () => {
  const { maskTextFn, maskInputFn } = loadPage({ fields: true }).record.calls[0];
  const slot = new FakeElement('slot', { attrs: { name: 'amount', 'data-stepcast-mask': '' } });
  const slotted = new FakeElement('span', { attrs: { slot: 'amount' } });
  slotted.assignedSlot = slot;
  assert.equal(maskTextFn('Rs 9000', slotted), '** ****');
  assert.equal(maskTextFn('Rs 9000', new FakeElement('b', { parent: slotted })), '** ****', 'deeper in it');
  const field = new FakeElement('input', { attrs: { name: 'title' }, parent: slotted });
  assert.equal(maskInputFn('Q3', field), '**');
  const open = new FakeElement('span', { attrs: { slot: 'title' } });
  open.assignedSlot = new FakeElement('slot', { attrs: { name: 'title' } });
  assert.equal(maskTextFn('Plan', open), 'Plan', 'an unmarked slot');
});

/** A shadow host with an open root holding `slots`, each given what it shows. */
function shadowHost(slots) {
  const host = new FakeElement('x-card');
  const listeners = [];
  const root = {
    nodeType: 11,
    host,
    listeners,
    addEventListener: (type, fn) => listeners.push({ type, fn }),
    slotQueries: 0,
    querySelectorAll(selector) {
      if (selector !== 'slot') return [];
      root.slotQueries += 1;
      return slots.map(({ slot }) => slot);
    },
    querySelector: (selector) => (selector === 'slot:not([name])' ? (slots.find(({ slot }) => !slot.hasAttribute('name'))?.slot ?? null) : null),
  };
  host.shadowRoot = root;
  for (const entry of slots) {
    entry.slot.getRootNode = () => root;
    entry.slot.assignedElements = () => entry.shows;
  }
  return host;
}

// Enough of setAttribute and removeAttribute for the marks a slot gets.
{
  const el = FakeElement.prototype;
  el.setAttribute = function setAttribute(name, value) {
    this.attrs = { ...this.attrs, [name]: value };
  };
  el.removeAttribute = function removeAttribute(name) {
    const rest = { ...this.attrs };
    delete rest[name];
    this.attrs = rest;
  };
}

test('what a marked slot shows is marked for the replay while recording, and unmarked after', () => {
  const amount = new FakeElement('span', { attrs: { slot: 'amount' } });
  const title = new FakeElement('span', { attrs: { slot: 'title' } });
  const entries = [
    { slot: new FakeElement('slot', { attrs: { name: 'amount', 'data-stepcast-mask': '' } }), shows: [amount] },
    { slot: new FakeElement('slot', { attrs: { name: 'title' } }), shows: [title] },
  ];
  const host = shadowHost(entries);
  const page = loadPage({ fields: true, elements: [host] });
  assert.equal(amount.hasAttribute('data-stepcast-mask'), true);
  assert.equal(title.hasAttribute('data-stepcast-mask'), false, 'an unmarked slot');
  assert.equal(host.hasAttribute('data-stepcast-slot-host'), false, 'no default slot is marked');
  // The page puts other content in the marked slot.
  const later = new FakeElement('b');
  entries[0].shows = [later];
  for (const { type, fn } of host.shadowRoot.listeners) if (type === 'slotchange') fn();
  assert.equal(later.hasAttribute('data-stepcast-mask'), true, 'marked again at slotchange');
  page.replay.disarm();
  assert.equal(amount.hasAttribute('data-stepcast-mask'), false, 'the marks it added go when it stops');
  assert.equal(later.hasAttribute('data-stepcast-mask'), false);
});

test("a shadow host's own text, shown in its marked default slot, is masked", () => {
  const entries = [{ slot: new FakeElement('slot', { attrs: { 'data-stepcast-mask': '' } }), shows: [] }];
  const host = shadowHost(entries);
  const page = loadPage({ fields: true, elements: [host] });
  assert.equal(host.hasAttribute('data-stepcast-slot-host'), true);
  const { maskTextFn } = page.record.calls[0];
  assert.equal(maskTextFn('Sam Jones', host), '*** *****');
  // A host whose default slot is not marked keeps its text.
  const plainHost = shadowHost([{ slot: new FakeElement('slot'), shows: [] }]);
  plainHost.setAttribute('data-stepcast-slot-host', '');
  assert.equal(maskTextFn('Sam Jones', plainHost), 'Sam Jones');
});

test('with redaction off, no slot content is marked', () => {
  const shown = new FakeElement('span');
  const host = shadowHost([{ slot: new FakeElement('slot', { attrs: { 'data-stepcast-mask': '' } }), shows: [shown] }]);
  loadPage({ fields: true, showSecrets: true, elements: [host] });
  assert.equal(shown.hasAttribute('data-stepcast-mask'), false);
  assert.equal(host.hasAttribute('data-stepcast-slot-host'), false);
});

/** A MutationObserver the test hands records to. */
function fakeObservers() {
  const made = [];
  class FakeMutationObserver {
    constructor(callback) {
      this.callback = callback;
      this.observed = [];
      made.push(this);
    }
    observe(node) {
      this.observed.push(node);
    }
    disconnect() {
      this.observed = [];
    }
  }
  const deliver = (...records) => {
    for (const observer of made) if (observer.observed.length > 0) observer.callback(records);
  };
  return { made, deliver, globals: { MutationObserver: FakeMutationObserver } };
}

/** A host whose marked default slot shows `shown`. */
function maskedDefaultHost(shown) {
  return shadowHost([{ slot: new FakeElement('slot', { attrs: { 'data-stepcast-mask': '' } }), shows: shown }]);
}

test('a shadow root attached after the start is found at the next change of its host, or by the rescan', () => {
  const added = Object.assign(new FakeElement('b'), { nodeType: 1 });
  const late = maskedDefaultHost([added]);
  const root = late.shadowRoot;
  late.shadowRoot = null;
  const quiet = new FakeElement('span');
  const unseen = Object.assign(maskedDefaultHost([quiet]), { defined: false });
  const unseenRoot = unseen.shadowRoot;
  unseen.shadowRoot = null;
  const observers = fakeObservers();
  const page = loadPage({ fields: true, elements: [late, unseen], undefinedElements: [unseen], globals: observers.globals });
  // customElements.define() upgrades the hosts: no mutation says so.
  late.shadowRoot = root;
  unseen.shadowRoot = unseenRoot;
  unseen.defined = true;
  observers.deliver({ type: 'childList', target: late, addedNodes: [added] });
  assert.equal(added.hasAttribute('data-stepcast-mask'), true, 'the child added to the host');
  assert.equal(late.hasAttribute('data-stepcast-slot-host'), true);
  assert.equal(quiet.hasAttribute('data-stepcast-mask'), false);
  page.tickStyles();
  assert.equal(quiet.hasAttribute('data-stepcast-mask'), true, 'found by the two-second rescan, as an element not defined at the start');
  page.replay.disarm();
});

test('masked slots in same-origin frames are marked, in frames added or loaded later too', () => {
  const inFrame = new FakeElement('i');
  const frameDoc = (elements) => ({ nodeType: 9, querySelectorAll: (selector) => (selector === '*' ? elements : []) });
  const frame = (doc) => {
    const el = Object.assign(new FakeElement('iframe'), { nodeType: 1, contentDocument: doc, listeners: [] });
    el.addEventListener = (type, fn) => el.listeners.push({ type, fn });
    return el;
  };
  const doc = frameDoc([maskedDefaultHost([inFrame])]);
  const first = frame(doc);
  const observers = fakeObservers();
  const page = loadPage({ fields: true, elements: [first], globals: observers.globals });
  assert.equal(inFrame.hasAttribute('data-stepcast-mask'), true, 'a frame there at the start');
  assert.ok(observers.made[0].observed.includes(doc), "the frame's document is watched");
  const addedShown = new FakeElement('i');
  const second = frame(frameDoc([maskedDefaultHost([addedShown])]));
  observers.deliver({ type: 'childList', target: new FakeElement('div'), addedNodes: [second] });
  assert.equal(addedShown.hasAttribute('data-stepcast-mask'), true, 'a frame added later');
  const loadedShown = new FakeElement('i');
  second.contentDocument = frameDoc([maskedDefaultHost([loadedShown])]);
  for (const { type, fn } of second.listeners) if (type === 'load') fn();
  assert.equal(loadedShown.hasAttribute('data-stepcast-mask'), true, 'the document a frame loads next');
  page.replay.disarm();
  assert.equal(inFrame.hasAttribute('data-stepcast-mask'), false);
});

test('a change marks again only the roots it touches; a mark that comes marks them all', () => {
  const one = maskedDefaultHost([]);
  const two = maskedDefaultHost([]);
  const observers = fakeObservers();
  const page = loadPage({ fields: true, elements: [one, two], globals: observers.globals });
  const counts = () => [one.shadowRoot.slotQueries, two.shadowRoot.slotQueries];
  const [a, b] = counts();
  const inside = Object.assign(new FakeElement('div'), { getRootNode: () => one.shadowRoot });
  observers.deliver({ type: 'childList', target: inside, addedNodes: [] });
  assert.deepEqual(counts(), [a + 1, b], 'only the root the change is in');
  observers.deliver({ type: 'childList', target: new FakeElement('div'), addedNodes: [Object.assign(new FakeElement('p'), { nodeType: 1 })] });
  assert.deepEqual(counts(), [a + 1, b], 'a change outside every root marks none');
  observers.deliver({ type: 'attributes', attributeName: 'data-stepcast-mask', target: new FakeElement('section', { attrs: { 'data-stepcast-mask': '' } }) });
  assert.deepEqual(counts(), [a + 2, b + 1], 'a mark the page set marks every root');
  page.replay.disarm();
});

test('a page that takes a mark away each time it is set gets it back once a tick, not in a loop', () => {
  const shown = new FakeElement('b');
  const host = maskedDefaultHost([shown]);
  const observers = fakeObservers();
  let sets = 0;
  let fighting = false;
  const set = shown.setAttribute.bind(shown);
  shown.setAttribute = (name, value) => {
    set(name, value);
    if (name !== 'data-stepcast-mask') return;
    sets += 1;
    // The page's own observer takes it away at once, and says so.
    if (fighting && sets < 10_000) {
      shown.removeAttribute(name);
      observers.deliver({ type: 'attributes', attributeName: name, target: shown });
    }
  };
  const page = loadPage({ fields: true, elements: [host], globals: observers.globals });
  assert.equal(shown.hasAttribute('data-stepcast-mask'), true, 'marked at the start');
  fighting = true;
  const before = sets;
  shown.removeAttribute('data-stepcast-mask');
  observers.deliver({ type: 'attributes', attributeName: 'data-stepcast-mask', target: shown });
  assert.ok(sets - before <= 1, `set again at most once in the tick: ${sets - before}`);
  for (let tick = 0; tick < 5; tick += 1) page.tickStyles();
  assert.ok(sets - before <= 6, `once a tick: ${sets - before}`);
  // A page that stops fighting keeps the mark.
  fighting = false;
  page.tickStyles();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), true);
  page.replay.disarm();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), false, 'taken away at the stop, once');
});

test('the roots of hosts that left the page are let go', () => {
  const gone = maskedDefaultHost([]);
  const kept = maskedDefaultHost([]);
  const observers = fakeObservers();
  const page = loadPage({ fields: true, elements: [gone, kept], globals: observers.globals });
  gone.isConnected = false;
  page.document.querySelectorAll = (selector) => (selector === '*' ? [kept] : []);
  walkThePage(page);
  const before = [gone.shadowRoot.slotQueries, kept.shadowRoot.slotQueries];
  observers.deliver({ type: 'attributes', attributeName: 'data-stepcast-mask', target: new FakeElement('section', { attrs: { 'data-stepcast-mask': '' } }) });
  assert.deepEqual([gone.shadowRoot.slotQueries, kept.shadowRoot.slotQueries], [before[0], before[1] + 1]);
  page.replay.disarm();
});

/** The two-second ticks between walks of the whole page, as in replay.js. */
const FULL_WALK_TICKS = 15;

/** Runs the ticks up to the next walk of the whole page, and the walk's slices. */
function walkThePage(page) {
  for (let i = 0; i < FULL_WALK_TICKS; i += 1) page.tickStyles();
  for (let i = 0; i < 20; i += 1) page.tickFlush();
}

/** `el`, counting how often its shadowRoot is read. */
function counted(el) {
  let root = el.shadowRoot ?? null;
  el.reads = 0;
  Object.defineProperty(el, 'shadowRoot', {
    get() {
      el.reads += 1;
      return root;
    },
    set(value) {
      root = value;
    },
  });
  return el;
}

test('a tick looks only at the elements not defined yet, not at the whole page', () => {
  const plain = Array.from({ length: 50 }, () => counted(new FakeElement('div')));
  const shown = new FakeElement('span');
  const late = counted(Object.assign(maskedDefaultHost([shown]), { defined: false }));
  const root = late.shadowRoot;
  late.shadowRoot = null;
  const page = loadPage({ fields: true, elements: [...plain, late], undefinedElements: [late], globals: fakeObservers().globals });
  assert.ok(plain.every((el) => el.reads > 0), 'the start looks at every element');
  for (const el of plain) el.reads = 0;
  page.document.queries = [];
  page.tickStyles();
  page.tickStyles();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), false);
  late.shadowRoot = root;
  late.defined = true;
  page.tickStyles();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), true, 'the root attached at define() is found');
  const reads = late.reads;
  page.tickStyles();
  assert.equal(late.reads, reads, 'a defined element is looked at no more');
  assert.deepEqual(plain.map((el) => el.reads), plain.map(() => 0), 'no other element is looked at');
  assert.deepEqual(page.document.queries, [], 'nor is the document searched');
  page.replay.disarm();
});

test('no tick runs while the tab is hidden', () => {
  const shown = new FakeElement('span');
  const late = Object.assign(maskedDefaultHost([shown]), { defined: false });
  const root = late.shadowRoot;
  late.shadowRoot = null;
  const page = loadPage({ fields: true, elements: [late], undefinedElements: [late], globals: fakeObservers().globals });
  late.shadowRoot = root;
  late.defined = true;
  page.document.visibilityState = 'hidden';
  for (let i = 0; i < FULL_WALK_TICKS * 2; i += 1) page.tickStyles();
  page.tickFlush();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), false, 'hidden: nothing is looked at');
  page.document.visibilityState = 'visible';
  page.tickStyles();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), true, 'visible again: the next tick finds it');
  page.replay.disarm();
});

test('the whole page is walked every 30 seconds, in slices', () => {
  const plain = Array.from({ length: 2500 }, () => new FakeElement('div'));
  const shown = new FakeElement('span');
  // A defined element that attaches its root later, with no change around it.
  const quiet = maskedDefaultHost([shown]);
  const root = quiet.shadowRoot;
  quiet.shadowRoot = null;
  const page = loadPage({ fields: true, elements: [...plain, quiet], globals: fakeObservers().globals });
  quiet.shadowRoot = root;
  page.document.queries = [];
  for (let i = 1; i < FULL_WALK_TICKS; i += 1) page.tickStyles();
  page.tickFlush();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), false, 'not before 30 seconds');
  assert.deepEqual(page.document.queries, []);
  page.tickStyles();
  assert.deepEqual(page.document.queries, [], 'the walk waits for an idle turn');
  page.tickFlush();
  assert.equal(page.document.queries.filter((q) => q === '*').length, 1, 'the first slice starts the walk');
  page.tickFlush();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), false, 'about 2,000 elements in two slices: the host is the 2,501st');
  page.tickFlush();
  assert.equal(shown.hasAttribute('data-stepcast-mask'), true, 'found in the third slice');
  page.replay.disarm();
});

/** A requestIdleCallback the test runs by hand, with the deadline it is given. */
function fakeIdle() {
  const jobs = [];
  const run = (deadline) => {
    for (const job of jobs.splice(0)) job(deadline);
  };
  return { jobs, run, globals: { requestIdleCallback: (job) => jobs.push(job) } };
}

/** A page of `before` plain elements and then a defined host that attaches its root later; returns it and what its slot shows. */
function quietPage(before, idle) {
  const plain = Array.from({ length: before }, () => new FakeElement('div'));
  const shown = new FakeElement('span');
  const quiet = maskedDefaultHost([shown]);
  const root = quiet.shadowRoot;
  quiet.shadowRoot = null;
  const page = loadPage({ fields: true, elements: [...plain, quiet], globals: { ...fakeObservers().globals, ...idle.globals } });
  quiet.shadowRoot = root;
  for (let i = 0; i < FULL_WALK_TICKS; i += 1) page.tickStyles();
  return { page, shown };
}

test('a walk takes a big slice on a page with no idle time, and as much as the idle time allows', () => {
  // A busy page: the turn comes at the timeout, with no time left.
  const busy = fakeIdle();
  const one = quietPage(4500, busy);
  busy.run({ didTimeout: true, timeRemaining: () => 0 });
  assert.equal(one.shown.hasAttribute('data-stepcast-mask'), true, 'the 4,501st element in the first busy turn');
  one.page.replay.disarm();

  // An idle turn with time to spare goes on past 1,000 elements.
  const idle = fakeIdle();
  const two = quietPage(2500, idle);
  idle.run({ didTimeout: false, timeRemaining: () => 10 });
  assert.equal(two.shown.hasAttribute('data-stepcast-mask'), true, 'the 2,501st element in one idle turn');
  two.page.replay.disarm();

  // An idle turn whose time runs out stops there, and the next one goes on.
  const short = fakeIdle();
  const three = quietPage(300, short);
  short.run({ didTimeout: false, timeRemaining: () => 0 });
  assert.equal(three.shown.hasAttribute('data-stepcast-mask'), false, 'no idle time left after the first 100 elements');
  assert.equal(short.jobs.length, 1, 'the walk waits for the next idle turn');
  short.run({ didTimeout: false, timeRemaining: () => 10 });
  assert.equal(three.shown.hasAttribute('data-stepcast-mask'), true);
  three.page.replay.disarm();
});

test('a mark the page set itself on an element this marked stays when the recording stops', () => {
  const amount = new FakeElement('span', { attrs: { slot: 'amount' } });
  const other = new FakeElement('span', { attrs: { slot: 'amount' } });
  const host = shadowHost([{ slot: new FakeElement('slot', { attrs: { name: 'amount', 'data-stepcast-mask': '' } }), shows: [amount, other] }]);
  const page = loadPage({ fields: true, elements: [host], globals: fakeObservers().globals });
  assert.equal(amount.hasAttribute('data-stepcast-mask'), true);
  // The page marks the element itself, after this did.
  amount.setAttribute('data-stepcast-mask', '');
  page.replay.disarm();
  assert.equal(amount.getAttribute('data-stepcast-mask'), '', "the page's own mark stays");
  assert.equal(other.hasAttribute('data-stepcast-mask'), false, 'the mark this added goes');
});
