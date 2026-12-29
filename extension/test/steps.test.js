// content/steps.js run in a node:vm context against a small fake DOM: just
// the elements, selectors, open shadow roots and events the script uses.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { PROTOCOL } from '../src/messages.js';

const SOURCE = readFileSync(new URL('../content/steps.js', import.meta.url), 'utf8');
const POSTS = readFileSync(new URL('../content/custom-log.js', import.meta.url), 'utf8');
/** Injected before steps.js, as the recorder does. */
const FIELDS = readFileSync(new URL('../content/fields.js', import.meta.url), 'utf8');
const SHOW_SECRETS = readFileSync(new URL('../content/show-secrets.js', import.meta.url), 'utf8');

/** Matches one compound selector such as `input:not([type])` or `[role=button]`. */
function matchesCompound(el, selector) {
  const [, tag, rest] = /^([a-z]*[0-9]?)(.*)$/i.exec(selector.trim());
  if (tag && el.tagName !== tag.toUpperCase()) return false;
  const parts = rest.match(/:not\(\[[^\]]+\]\)|\[[^\]]+\]/g) ?? [];
  if (parts.join('') !== rest) throw new Error(`the fake DOM does not support the selector ${selector}`);
  return parts.every((part) => {
    const [, name, value] = /\[([\w-]+)(?:=([^\]]+))?\]/.exec(part);
    const has = value === undefined ? el.hasAttribute(name) : el.getAttribute(name) === value;
    return part.startsWith(':not(') ? !has : has;
  });
}

/** Something that takes listeners and honours their AbortSignal. */
function eventTarget() {
  const listeners = [];
  return {
    listeners,
    addEventListener(type, fn, options) {
      const entry = { type, fn, capture: options?.capture };
      listeners.push(entry);
      options?.signal?.addEventListener('abort', () => listeners.splice(listeners.indexOf(entry), 1));
    },
    // As Chrome calls the listeners of the window for its own events: in the
    // order they were added, capture or not, until one stops the event.
    dispatch(type, event) {
      let stopped = false;
      Object.assign(event, { stopImmediatePropagation: () => (stopped = true) });
      for (const { fn } of listeners.filter((entry) => entry.type === type)) {
        if (stopped) break;
        fn(event);
      }
    },
  };
}

/** An open shadow root attached to `host`. */
class FakeShadowRoot {
  constructor(host) {
    this.nodeType = 11;
    this.host = host;
    this.mode = 'open';
    Object.assign(this, eventTarget());
  }

  getElementById() {
    return null;
  }
}

class FakeElement {
  /**
   * @param {string} tag
   * @param {object} [options]
   * @param {Record<string, string>} [options.attrs]
   * @param {FakeElement | FakeShadowRoot} [options.parent]
   * @param {string} [options.text] innerText and textContent
   * @param {object} [options.props] other properties (type, value, labels, control, ...)
   */
  constructor(tag, { attrs = {}, parent = null, text = '', props = {} } = {}) {
    this.tagName = tag.toUpperCase();
    this.attrs = attrs;
    this.parentNode = parent;
    // As in the DOM, an element at the top of a shadow tree has no parent element.
    this.parentElement = parent instanceof FakeElement ? parent : null;
    this.style = {};
    // In the page; a test takes it out to replace it.
    this.isConnected = true;
    this.isContentEditable = false;
    this.innerText = text;
    this.textContent = text;
    this.children = [];
    if (parent instanceof FakeElement) parent.children.push(this);
    Object.defineProperties(this, Object.getOwnPropertyDescriptors(props));
    if (this.type === undefined && ['INPUT', 'BUTTON'].includes(this.tagName)) {
      this.type = (attrs.type ?? (this.tagName === 'BUTTON' ? 'submit' : 'text')).toLowerCase();
    }
  }

  getAttribute(name) {
    return this.attrs[name] ?? null;
  }

  hasAttribute(name) {
    return name in this.attrs;
  }

  matches(selector) {
    if (selector === ':disabled') return Boolean(this.disabled);
    return selector.split(',').some((compound) => matchesCompound(this, compound));
  }

  closest(selector) {
    for (let el = this; el; el = el.parentElement) if (el.matches(selector)) return el;
    return null;
  }

  querySelectorAll(selector) {
    return this.children.flatMap((child) => [...(child.matches(selector) ? [child] : []), ...child.querySelectorAll(selector)]);
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] ?? null;
  }

  getRootNode() {
    let node = this;
    while (node.parentNode) node = node.parentNode;
    return node instanceof FakeShadowRoot ? node : { getElementById: () => null };
  }
}

/** Events that leave shadow roots; the others stay in the tree they start in. */
const COMPOSED = new Set(['click', 'beforeinput', 'input', 'keydown', 'focusin', 'focusout']);

function fakeRuntime(id = 'extension-id') {
  const runtime = {
    id,
    sent: [],
    /** What the service worker answers. */
    reply: undefined,
    sendMessage(message) {
      if (!runtime.id) throw new Error('Extension context invalidated.');
      runtime.sent.push(message);
      return Promise.resolve(runtime.reply);
    },
  };
  return runtime;
}

/**
 * Runs steps.js in a fresh page (a frame inside one with `frame`; without
 * content/fields.js unless `fields`); returns the page and what it sent.
 * `performance` and `navigation` stand for the page's navigation timing and
 * Navigation API; without them the page reports no page change.
 */
function loadPage({ fields = true, frame = false, performance, navigation, showSecrets = false, posts = false } = {}) {
  const document = { ...eventTarget(), visibilityState: 'visible' };
  const window = eventTarget();
  window.top = frame ? eventTarget() : window;
  const page = {
    document,
    window,
    runtime: fakeRuntime(),
    context: null,
    /** The page's address. */
    location: { href: 'https://app.test/page' },
    /** When an array, timers are kept in it for the test to run, not set. */
    held: null,
    /** The delays of the timers set, with the posts listener. */
    waits: [],
    /** What Date.now() says in the page, when set. */
    now: undefined,
    /**
     * Runs steps.js again in the same document, as an injection would; one
     * for a recording with redaction off (`showSecrets`) runs
     * content/show-secrets.js first.
     */
    inject({ showSecrets: show = false } = {}) {
      if (fields && show) vm.runInContext(SHOW_SECRETS, page.context);
      if (fields) vm.runInContext(FIELDS, page.context);
      if (posts) vm.runInContext(POSTS, page.context);
      vm.runInContext(SOURCE, page.context);
    },
    /**
     * A user's (trusted) event on `target`, unless `trusted` is false. It is
     * seen by the document, or, if it does not leave shadow roots and
     * `target` is in one, by that root only.
     */
    fire(type, target, { trusted = true, beforeinput = true, ...fields } = {}) {
      // Typing comes with a beforeinput first; execCommand('insertText') does not (`beforeinput: false`).
      if (type === 'input' && trusted && beforeinput) page.fire('beforeinput', target, fields);
      const path = [];
      for (let node = target; node; node = node instanceof FakeShadowRoot ? node.host : node.parentNode) {
        path.push(node);
        if (!COMPOSED.has(type) && node instanceof FakeShadowRoot) break;
      }
      const root = path.at(-1) instanceof FakeShadowRoot ? path.at(-1) : document;
      if (root === document) path.push(document, window);
      // Dispatched and over (eventPhase 0), not cancelled, unless a test says otherwise.
      root.dispatch(type, { type, isTrusted: trusted, target, composedPath: () => path, eventPhase: 0, defaultPrevented: false, ...fields });
    },
    get sent() {
      return page.runtime.sent;
    },
  };
  page.context = vm.createContext({
    chrome: { runtime: page.runtime },
    document,
    window,
    location: page.location,
    Element: FakeElement,
    ShadowRoot: FakeShadowRoot,
    getComputedStyle: (el) => ({ getPropertyValue: (name) => el.style[name] ?? '' }),
    // The edit pause must not keep the test process alive.
    // With the posts listener, its second before reading a message passes at once.
    setTimeout: (fn, ms) => {
      if (posts) page.waits.push(ms);
      if (page.held) return page.held.push(fn);
      return setTimeout(fn, posts && ms > 500 && ms <= 1000 ? 1 : ms).unref();
    },
    clearTimeout,
    AbortController,
    // The page's clock: real time unless a test sets `page.now`.
    Date: { now: () => page.now ?? Date.now() },
    WeakRef,
    ...(performance ? { performance } : {}),
    ...(navigation ? { navigation } : {}),
  });
  page.inject({ showSecrets });
  return page;
}

test('a click on a button is a step named by its text', () => {
  const page = loadPage();
  const button = new FakeElement('button', { text: ' Create   project ', attrs: { 'data-testid': 'create' } });
  page.fire('click', new FakeElement('span', { parent: button, text: 'Create project' }));
  assert.equal(page.sent.length, 1);
  assert.equal(page.sent[0].kind, 'click');
  // Copied out of the page's realm, whose objects have another prototype.
  const { ordinal, ...element } = page.sent[0].element;
  assert.ok(ordinal > 0);
  assert.deepEqual(element, {
    tag: 'button', role: 'button', name: 'Create project', context: '', testid: 'create', testidAttr: 'data-testid', id: '', inputType: 'submit', placeholder: '',
  });
  assert.equal(page.sent[0].url, 'https://app.test/page');
});

test('events a script made up are not steps', () => {
  const page = loadPage();
  const button = new FakeElement('button', { text: 'Pay' });
  page.fire('click', button, { trusted: false });
  page.fire('submit', new FakeElement('form'), { trusted: false });
  page.fire('change', new FakeElement('input', { props: { value: 'x' } }), { trusted: false });
  assert.deepEqual(page.sent, []);
});

test('a click on something one cannot act on is named from its attributes, never its text', () => {
  const page = loadPage();
  const wrapper = new FakeElement('div', {
    attrs: { title: 'Board' },
    props: {
      get innerText() {
        throw new Error('innerText of a non-actionable element was read');
      },
    },
  });
  page.fire('click', wrapper);
  assert.equal(page.sent[0].element.name, 'Board');
});

test('a submitted form is named from its attributes, not the text of the whole form', () => {
  const page = loadPage();
  const form = new FakeElement('form', {
    attrs: { 'aria-label': 'Sign in' },
    props: {
      get innerText() {
        throw new Error('innerText of the form was read');
      },
    },
  });
  page.fire('submit', form);
  assert.equal(page.sent[0].kind, 'submit');
  assert.equal(page.sent[0].element.name, 'Sign in');
  assert.equal(page.sent[0].element.role, 'form');
});

test('a click on a label is left to the click it passes on to its checkbox', () => {
  const page = loadPage();
  const label = new FakeElement('label', { text: 'Remember me' });
  const checkbox = new FakeElement('input', { attrs: { type: 'checkbox' }, props: { labels: [label] } });
  label.control = checkbox;
  page.fire('click', new FakeElement('span', { parent: label, text: 'Remember me' }));
  page.fire('click', checkbox);
  page.fire('change', checkbox);
  assert.equal(page.sent.length, 1);
  assert.deepEqual(
    { kind: page.sent[0].kind, tag: page.sent[0].element.tag, role: page.sent[0].element.role, name: page.sent[0].element.name },
    { kind: 'click', tag: 'input', role: 'checkbox', name: 'Remember me' },
  );
});

test('a label without a control is a click like any other', () => {
  const page = loadPage();
  page.fire('click', new FakeElement('label', { text: 'Details' }));
  assert.equal(page.sent[0].element.name, 'Details');
});

test('clicking into a text field is not a step; changing it is', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { name: 'email' }, props: { value: 'sam@app.test' } });
  page.fire('click', field);
  page.fire('change', field);
  assert.equal(page.sent.length, 1);
  assert.equal(page.sent[0].kind, 'input');
  assert.equal(page.sent[0].value, 'sam@app.test');
});

test('values of fields that look secret are never sent', () => {
  const secret = [
    { attrs: { type: 'password' } },
    { attrs: { name: 'cvv2' } },
    { attrs: { id: 'cvc2' } },
    { attrs: { name: 'creditcard' } },
    { attrs: { name: 'cardNo' } },
    { attrs: { name: 'creditCardNumber' } },
    { attrs: { placeholder: 'API key' } },
    { attrs: { 'aria-label': 'Verification code' } },
    { attrs: { autocomplete: 'one-time-code' } },
    { attrs: { autocomplete: 'cc-number' } },
    // One box of a six-box code.
    { attrs: { maxlength: '1', inputmode: 'numeric' } },
    { attrs: { maxlength: '1', type: 'tel' } },
    // A text field styled to show dots.
    { attrs: { name: 'answer' }, style: { '-webkit-text-security': 'disc' } },
  ];
  for (const { attrs, style = {} } of secret) {
    const page = loadPage();
    const field = new FakeElement('input', { attrs, props: { value: '4242 4242' } });
    field.style = style;
    page.fire('change', field);
    assert.equal(page.sent[0].value, '[redacted]', JSON.stringify(attrs));
  }
});

test('fields that only look like secret words keep their values', () => {
  const plain = [
    { name: 'shipping' },
    { name: 'spinner' },
    { name: 'company' },
    { maxlength: '1' },
    { maxlength: '1', inputmode: 'text' },
    { maxlength: '10', inputmode: 'numeric' },
  ];
  for (const attrs of plain) {
    const page = loadPage();
    const field = new FakeElement('input', { attrs, props: { value: 'A' } });
    field.style = { '-webkit-text-security': 'none' };
    page.fire('change', field);
    assert.equal(page.sent[0].value, 'A', JSON.stringify(attrs));
  }
});

test('the label of a field counts as a hint that it is secret', () => {
  const page = loadPage();
  const label = new FakeElement('label', { text: 'Card number' });
  page.fire('change', new FakeElement('input', { attrs: { name: 'f1' }, props: { value: '4242', labels: [label] } }));
  assert.equal(page.sent[0].value, '[redacted]');
});

/** A contenteditable editor. */
function editor(text = '', attrs = {}) {
  const el = new FakeElement('div', { attrs, text });
  el.isContentEditable = true;
  return el;
}

test('typing in a rich editor is sent when the person leaves it', () => {
  const page = loadPage();
  const box = editor('', { 'aria-label': 'Message' });
  box.textContent = 'hello there';
  page.fire('input', box);
  assert.deepEqual(page.sent, []);
  page.fire('focusout', box);
  assert.equal(page.sent.length, 1);
  assert.equal(page.sent[0].value, 'hello there');
  assert.equal(page.sent[0].element.name, 'Message');
});

test('typing not yet sent is sent when the page is hidden or goes away', () => {
  for (const leave of [
    (page) => {
      page.document.visibilityState = 'hidden';
      page.document.dispatch('visibilitychange', {});
    },
    (page) => page.window.dispatch('pagehide', { isTrusted: true }),
  ]) {
    const page = loadPage();
    const box = editor('draft');
    page.fire('input', box);
    leave(page);
    assert.equal(page.sent.length, 1);
    assert.equal(page.sent[0].value, 'draft');
  }
});

test('typing sent as the page goes away says so; other steps do not', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { name: 'query' }, props: { value: '' } });
  page.fire('focusin', field);
  field.value = 'shoes';
  page.fire('input', field);
  page.fire('change', field);
  // The browser says it is about to change, then changes it.
  page.fire('beforeinput', field);
  field.value = 'red shoes';
  page.fire('input', field, { beforeinput: false });
  page.window.dispatch('pagehide', { isTrusted: true });
  assert.deepEqual(
    page.sent.map((m) => [m.kind, m.value ?? null, m.leaving ?? false]),
    [
      ['input', 'shoes', false],
      ['input', 'red shoes', true],
    ],
  );
  // Once the page is shown again (the back/forward cache), steps are ordinary again.
  page.fire('click', new FakeElement('button', { text: 'Search' }));
  assert.equal(page.sent.at(-1).leaving, undefined);
  // A frame inside the page that navigates leaves the page where it is.
  const inner = loadPage({ frame: true });
  const box = new FakeElement('input', { attrs: { name: 'query' }, props: { value: '' } });
  inner.fire('focusin', box);
  box.value = 'socks';
  inner.fire('input', box);
  inner.window.dispatch('pagehide', { isTrusted: true });
  assert.equal(inner.sent.length, 1);
  assert.equal(inner.sent[0].leaving, undefined);
});

test('disarming sends pending typing, then nothing more leaves the page', () => {
  const page = loadPage();
  const box = editor('almost sent');
  page.fire('input', box);
  page.context.__stepcastDisarm();
  assert.equal(page.sent.length, 1);
  assert.equal(page.sent[0].value, 'almost sent');
  page.fire('click', new FakeElement('button', { text: 'Send' }));
  page.fire('input', box);
  page.fire('focusout', box);
  assert.equal(page.sent.length, 1);
  assert.equal(page.document.listeners.length + page.window.listeners.length, 0);
});

test('a disarm resolves once the worker has answered what the listener sent, the last typing too', async () => {
  const page = loadPage();
  const answers = [];
  page.runtime.sendMessage = (message) => {
    page.runtime.sent.push(message);
    return new Promise((resolve) => answers.push(resolve));
  };
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  page.fire('input', editor('last words'));
  let done = false;
  const disarmed = page.context.__stepcastDisarm().then(() => {
    done = true;
  });
  assert.equal(page.sent.length, 2);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(done, false, 'the worker has not taken them yet');
  for (const answer of answers) answer({ recording: true });
  await disarmed;
  assert.equal(done, true);
});

test('a disarm with nothing unanswered resolves at once', async () => {
  const page = loadPage();
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  await new Promise((resolve) => setImmediate(resolve));
  await page.context.__stepcastDisarm();
});

test('injecting again re-arms the listener, once', () => {
  const page = loadPage();
  const listeners = page.document.listeners.length;
  page.inject();
  assert.equal(page.document.listeners.length, listeners);
  page.context.__stepcastDisarm();
  page.inject();
  page.inject();
  assert.equal(page.document.listeners.length, listeners);
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  assert.equal(page.sent.length, 1);
});

test('a copy left by a reloaded extension is replaced, and a stale copy stops by itself', () => {
  const page = loadPage();
  const listeners = page.document.listeners.length;
  // The extension is reloaded: the old copy's runtime is dead.
  const old = page.runtime;
  old.id = undefined;
  page.runtime = fakeRuntime();
  page.context.chrome = { runtime: page.runtime };
  page.inject();
  assert.equal(page.document.listeners.length, listeners);
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  assert.equal(page.runtime.sent.length, 1);
  assert.equal(old.sent.length, 0);

  // A stale copy that is never replaced takes its listeners off at its next event.
  page.runtime.id = undefined;
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  assert.equal(page.document.listeners.length + page.window.listeners.length, 0);
});

/** Waits for the page's pending promise callbacks, such as the service worker's answers. */
const settle = () => new Promise((resolve) => setImmediate(resolve));

/** All listeners the page holds, on the document, the window and `roots`. */
const listenerCount = (page, roots = []) =>
  [page.document, page.window, ...roots].reduce((sum, target) => sum + target.listeners.length, 0);

test('fields and forms inside an open shadow root are recorded once focus goes in', () => {
  const page = loadPage();
  const host = new FakeElement('sign-in');
  const root = new FakeShadowRoot(host);
  const form = new FakeElement('form', { parent: root, attrs: { 'aria-label': 'Sign in' } });
  const email = new FakeElement('input', { parent: form, attrs: { name: 'email' }, props: { value: 'sam@app.test' } });
  page.fire('focusin', email);
  page.fire('input', email);
  page.fire('change', email);
  page.fire('submit', form);
  assert.deepEqual(page.sent.map((m) => [m.kind, m.value]), [['input', 'sam@app.test'], ['submit', undefined]]);
  // Focus going in again adds no second set of listeners.
  const count = listenerCount(page, [root]);
  page.fire('focusin', email);
  assert.equal(listenerCount(page, [root]), count);
  // Disarming takes the root's listeners off too.
  page.context.__stepcastDisarm();
  assert.equal(listenerCount(page, [root]), 0);
});

test('a click inside a shadow root is named by the actionable element around it', () => {
  const page = loadPage();
  const root = new FakeShadowRoot(new FakeElement('app-toolbar'));
  const button = new FakeElement('button', { parent: root, text: 'Publish' });
  page.fire('click', new FakeElement('span', { parent: button, text: 'Publish' }));
  assert.equal(page.sent[0].element.name, 'Publish');
  assert.equal(page.sent[0].element.tag, 'button');
  // The click also readied the root for the submit it may cause.
  const form = new FakeElement('form', { parent: root, attrs: { 'aria-label': 'Post' } });
  page.fire('submit', form);
  assert.equal(page.sent[1].kind, 'submit');
});

test('a step the service worker says is not recorded disarms the listener', async () => {
  const page = loadPage();
  page.runtime.reply = { recording: false };
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  await settle();
  assert.equal(listenerCount(page), 0);
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  assert.equal(page.sent.length, 1);
});

test('an answer that comes after the listener was armed again does not disarm it', async () => {
  const page = loadPage();
  page.runtime.reply = { recording: false };
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  // A new recording injects the listener before the answer comes.
  page.inject();
  await settle();
  assert.notEqual(listenerCount(page), 0);
});

test('a page back from the back/forward cache disarms, unless it is armed again', () => {
  const page = loadPage();
  page.window.dispatch('pagehide', { isTrusted: true, persisted: true });
  page.window.dispatch('pageshow', { isTrusted: true, persisted: true });
  assert.equal(listenerCount(page), 0);

  const again = loadPage();
  again.window.dispatch('pagehide', { isTrusted: true, persisted: true });
  again.inject();
  again.window.dispatch('pageshow', { isTrusted: true, persisted: true });
  assert.notEqual(listenerCount(again), 0);
  // A page that was never in the cache is left alone.
  again.window.dispatch('pageshow', { isTrusted: true, persisted: false });
  assert.notEqual(listenerCount(again), 0);
});

test('a frame that loads asks the service worker for a listener; other loads do not', () => {
  const page = loadPage();
  page.fire('load', new FakeElement('img'));
  page.fire('load', new FakeElement('iframe'));
  const root = new FakeShadowRoot(new FakeElement('ad-slot'));
  const frame = new FakeElement('iframe', { parent: root });
  page.fire('focusin', new FakeElement('input', { parent: root }));
  page.fire('load', frame);
  assert.deepEqual(page.sent.map((m) => ({ ...m })), [{ stepcast: 'frame', protocol: PROTOCOL }, { stepcast: 'frame', protocol: PROTOCOL }]);
});

test('custom text fields are fields: no click step, never named by what they show', () => {
  const page = loadPage();
  const search = new FakeElement('div', { attrs: { role: 'searchbox', 'aria-label': 'Search' }, text: 'my query' });
  page.fire('click', search);
  assert.deepEqual(page.sent, []);
  const combo = new FakeElement('div', { attrs: { role: 'combobox', title: 'Country' }, text: 'India' });
  page.fire('click', combo);
  assert.equal(page.sent[0].element.name, 'Country');
});

test('an editor inside a custom field that looks secret is redacted', () => {
  const page = loadPage();
  const field = new FakeElement('div', { attrs: { role: 'textbox', 'aria-label': 'Password' } });
  const box = editor('hunter2');
  box.parentElement = field;
  box.parentNode = field;
  page.fire('input', box);
  page.fire('focusout', box);
  assert.equal(page.sent[0].value, '[redacted]');
});

/** Makes `el` hold `marked`, as querySelector('[data-stepcast-mask]') finds it. */
function holding(el, marked) {
  el.querySelector = (selector) => (selector === '[data-stepcast-mask]' ? marked : null);
  return el;
}

test('an editor or field marked data-stepcast-mask, or inside a marked element, is redacted', () => {
  const page = loadPage();
  const box = editor('my private note', { 'data-stepcast-mask': '' });
  page.fire('input', box);
  page.fire('focusout', box);
  assert.equal(page.sent[0].value, '[redacted]');
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const field = new FakeElement('input', { attrs: { name: 'title' }, parent: panel, props: { value: 'Q3 plan' } });
  page.fire('change', field);
  assert.equal(page.sent[1].value, '[redacted]');
  const inner = editor('draft');
  inner.parentElement = panel;
  inner.parentNode = panel;
  page.fire('input', inner);
  page.fire('focusout', inner);
  assert.equal(page.sent[2].value, '[redacted]');
});

test('an editor holding a marked part is redacted whole', () => {
  const page = loadPage();
  const host = editor('hello Sam Jones');
  // A mention chip: a plain element inside the editor.
  const chip = new FakeElement('span', { text: 'Sam Jones', parent: host, attrs: { 'data-stepcast-mask': '' } });
  holding(host, chip);
  page.fire('input', host);
  page.fire('focusout', host);
  assert.equal(page.sent[0].value, '[redacted]');
});

test('whether an editor or field is marked is noted when typed in, not when sent', () => {
  // A chat box holding a marked chip, sent with Enter and cleared by the page.
  const chat = loadPage();
  const box = editor();
  box.textContent = 'hello Sam Jones';
  holding(box, new FakeElement('span', { text: 'Sam Jones', parent: box, attrs: { 'data-stepcast-mask': '' } }));
  chat.fire('input', box);
  chat.fire('keydown', box, { key: 'Enter' });
  box.textContent = '';
  holding(box, null);
  chat.fire('focusout', box);
  assert.deepEqual(chat.sent.filter((m) => m.stepcast === 'step').map((m) => m.value), ['[redacted]']);

  // An editor in a marked panel, taken out of it before its typing is sent.
  const page = loadPage();
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const draft = editor('private draft');
  draft.parentElement = panel;
  draft.parentNode = panel;
  page.fire('input', draft);
  draft.parentElement = null;
  draft.parentNode = null;
  page.context.__stepcastDisarm();
  assert.deepEqual(page.sent.filter((message) => message.stepcast === 'step').map((m) => m.value), ['[redacted]']);

  // A focused field in a marked panel, taken out of it before the page goes away.
  const form = loadPage();
  const field = new FakeElement('input', { attrs: { name: 'title' }, parent: panel, props: { value: '' } });
  form.fire('focusin', field);
  field.value = 'private title';
  form.fire('input', field);
  field.parentElement = null;
  field.parentNode = null;
  form.window.dispatch('pagehide', { isTrusted: true });
  assert.deepEqual(form.sent.filter((m) => m.stepcast === 'step').map((m) => m.value), ['[redacted]']);
});

test('a field marked when it got focus is redacted at its change, after the mark is gone', () => {
  const page = loadPage();
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const field = new FakeElement('input', { attrs: { name: 'title' }, parent: panel, props: { value: '' } });
  page.fire('focusin', field);
  field.value = 'private title';
  page.fire('input', field);
  delete panel.attrs['data-stepcast-mask'];
  page.fire('change', field);
  assert.deepEqual(page.sent.map((m) => m.value), ['[redacted]']);
});

test('in a chat box, a marked message sent with Enter does not mark the next one', () => {
  const page = loadPage();
  const box = editor();
  box.textContent = 'hi Sam';
  holding(box, new FakeElement('span', { text: 'Sam', parent: box, attrs: { 'data-stepcast-mask': '' } }));
  page.fire('input', box);
  page.fire('keydown', box, { key: 'Enter' });
  // The page sends it and clears the box, chip and all.
  box.textContent = 'n';
  holding(box, null);
  page.fire('input', box);
  box.textContent = 'next msg';
  page.fire('input', box);
  page.fire('focusout', box);
  assert.deepEqual(page.sent.map((m) => m.value), ['[redacted]', 'next msg']);
});

test('a document whose `host` names one of its elements is not taken for a shadow root', () => {
  const page = loadPage();
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const frame = new FakeElement('iframe', { parent: panel });
  const form = new FakeElement('form', { attrs: { name: 'host' } });
  const field = new FakeElement('input', { attrs: { name: 'title' }, props: { value: 'framed', ownerDocument: { defaultView: { frameElement: frame } } } });
  field.getRootNode = () => ({ host: form, getElementById: () => null });
  page.fire('change', field);
  assert.equal(page.sent[0].value, '[redacted]');
});

test("a mark around a shadow host in the parent frame is seen, though its root is of the parent's realm", () => {
  const page = loadPage();
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const widget = new FakeElement('x-widget', { parent: panel });
  // The parent frame's shadow root: not an instance of this frame's ShadowRoot.
  const parentRealmRoot = { nodeType: 11, host: widget, getElementById: () => null };
  const frame = new FakeElement('iframe', { parent: parentRealmRoot });
  frame.getRootNode = () => parentRealmRoot;
  const field = new FakeElement('input', {
    attrs: { name: 'title' },
    props: { value: 'framed', ownerDocument: { defaultView: { frameElement: frame } } },
  });
  page.fire('change', field);
  assert.equal(page.sent[0].value, '[redacted]');
});

test('a mark is seen around the frame a field is in, when the frame can read its parent', () => {
  const page = loadPage();
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const frame = new FakeElement('iframe', { parent: panel });
  const inFrame = (frameElement) =>
    new FakeElement('input', { attrs: { name: 'title' }, props: { value: 'framed', ownerDocument: { defaultView: frameElement } } });
  page.fire('change', inFrame({ frameElement: frame }));
  assert.equal(page.sent[0].value, '[redacted]');
  const crossOrigin = {
    get frameElement() {
      throw new Error('SecurityError');
    },
  };
  page.fire('change', inFrame(crossOrigin));
  assert.equal(page.sent[1].value, 'framed', 'a parent of another origin cannot be read');
});

test('a select holding a marked option reports no option', () => {
  const page = loadPage();
  const option = new FakeElement('option', { attrs: { 'data-stepcast-mask': '' }, props: { label: 'Sam Jones' } });
  const select = new FakeElement('select', { attrs: { name: 'assignee' }, props: { value: 'u1', selectedOptions: [option] } });
  holding(select, option);
  page.fire('change', select);
  assert.equal(page.sent[0].value, '[redacted]');
});

test('a field in a shadow root under a marked element is redacted', () => {
  const page = loadPage();
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const root = new FakeShadowRoot(new FakeElement('my-field', { parent: panel }));
  const input = new FakeElement('input', { attrs: { name: 'title' }, parent: root, props: { value: 'shadow text' } });
  page.fire('focusin', input);
  page.fire('input', input);
  page.fire('change', input);
  assert.equal(page.sent.at(-1).value, '[redacted]');
});

test('an element is not named by marked text', () => {
  const page = loadPage();
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const name = () => page.sent.at(-1).element.name;
  page.fire('click', new FakeElement('button', { text: 'Pay Sam 500', parent: panel }));
  assert.equal(name(), '');
  page.fire('click', new FakeElement('button', { attrs: { 'aria-label': 'Pay Sam', placeholder: 'Sam' }, parent: panel }));
  assert.equal(name(), '');
  assert.equal(page.sent.at(-1).element.placeholder, '');
  const label = new FakeElement('label', { text: 'Salary 9000', parent: panel });
  page.fire('click', new FakeElement('input', { attrs: { type: 'checkbox', name: 'opt' }, props: { labels: [label] } }));
  assert.equal(name(), 'opt', 'a label inside a marked element does not name');
  const button = new FakeElement('button', { text: 'Pay Sam 500' });
  const amount = new FakeElement('span', { text: 'Sam 500', parent: button, attrs: { 'data-stepcast-mask': '' } });
  holding(button, amount);
  page.fire('click', amount);
  assert.equal(name(), '', 'a button holding marked text is not named by it');
  const marked = new FakeElement('span', { text: 'Sam 500', attrs: { 'data-stepcast-mask': '' } });
  const holder = holding(new FakeElement('span', { text: 'Pay Sam 500' }), marked);
  const plain = new FakeElement('span', { text: 'Pay now' });
  const labelled = (id) => {
    const el = new FakeElement('button', { attrs: { 'aria-labelledby': id, name: 'pay' } });
    el.getRootNode = () => ({ getElementById: (wanted) => ({ marked, holder, plain })[wanted] ?? null });
    return el;
  };
  page.fire('click', labelled('marked'));
  assert.equal(name(), '', 'a marked labelling element does not name');
  page.fire('click', labelled('holder'));
  assert.equal(name(), '', 'nor one holding a mark');
  page.fire('click', labelled('plain'));
  assert.equal(name(), 'Pay now');
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  assert.equal(name(), 'Save', 'unmarked text still names');
});

test('typing in a focused field with no change event yet is sent when disarmed or the page goes away', () => {
  for (const leave of [(page) => page.context.__stepcastDisarm(), (page) => page.window.dispatch('pagehide', { isTrusted: true })]) {
    const page = loadPage();
    const field = new FakeElement('input', { attrs: { name: 'title' }, props: { value: '' } });
    const pin = new FakeElement('input', { attrs: { name: 'pin' }, props: { value: '' } });
    page.fire('focusin', pin);
    pin.value = '1234';
    page.fire('input', pin);
    page.fire('change', pin);
    page.fire('focusout', pin);
    page.fire('focusin', field);
    field.value = 'Quarterly plan';
    page.fire('input', field);
    leave(page);
    assert.deepEqual(page.sent.filter((message) => message.stepcast === 'step').map((m) => m.value), ['[redacted]', 'Quarterly plan']);
  }
});

test('a field whose change was reported is not reported again', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { name: 'title' }, props: { value: '' } });
  page.fire('focusin', field);
  field.value = 'Plan';
  page.fire('input', field);
  page.fire('change', field);
  page.context.__stepcastDisarm();
  assert.deepEqual(page.sent.map((m) => m.value), ['Plan']);
});

test('account numbers, security answers, Aadhaar and PAN fields are secret; panels are not', () => {
  const secret = ['accountNumber', 'account_no', 'routingNumber', 'acct', 'cvn', 'securityAnswer', 'security-question-1', 'aadhaar', 'aadhar_no', 'pan', 'panNumber'];
  for (const name of secret) {
    const page = loadPage();
    page.fire('change', new FakeElement('input', { attrs: { name }, props: { value: '1234' } }));
    assert.equal(page.sent[0].value, '[redacted]', name);
  }
  for (const name of ['panel', 'pandas', 'account', 'company']) {
    const page = loadPage();
    page.fire('change', new FakeElement('input', { attrs: { name }, props: { value: 'A' } }));
    assert.equal(page.sent[0].value, 'A', name);
  }
});

test("an editor's text is read when it is reported, not at every keystroke", () => {
  const page = loadPage();
  const box = editor();
  let reads = 0;
  let text = '';
  Object.defineProperty(box, 'textContent', {
    get() {
      reads += 1;
      return text;
    },
  });
  for (const letter of 'hello') {
    text += letter;
    page.fire('input', box);
  }
  assert.equal(reads, 0);
  page.fire('focusout', box);
  assert.equal(page.sent[0].value, 'hello');
});

test('a chat box cleared after Enter reports what was sent, and a new line does not split the text', () => {
  const page = loadPage();
  const chat = editor();
  chat.textContent = 'hi there';
  page.fire('input', chat);
  page.fire('keydown', chat, { key: 'Enter' });
  // The page sends and clears it; the person types the next message.
  chat.textContent = 'n';
  page.fire('input', chat);
  chat.textContent = 'next';
  page.fire('input', chat);
  page.fire('keydown', chat, { key: 'Enter' });
  chat.textContent = '';
  page.fire('focusout', chat);
  assert.deepEqual(page.sent.map((m) => m.value), ['hi there', 'next']);

  const doc = loadPage();
  const notes = editor();
  notes.textContent = 'line one';
  doc.fire('input', notes);
  doc.fire('keydown', notes, { key: 'Enter' });
  notes.textContent = 'line one\nline two';
  doc.fire('input', notes);
  doc.fire('focusout', notes);
  assert.deepEqual(doc.sent.map((m) => m.value), ['line one line two']);
});

test('a large actionable element is not named by its text', () => {
  const page = loadPage();
  const big = new FakeElement('div', {
    attrs: { role: 'button', title: 'Card' },
    props: {
      textContent: 'x'.repeat(5000),
      get innerText() {
        throw new Error('innerText of a large element was read');
      },
    },
  });
  page.fire('click', big);
  assert.equal(page.sent[0].element.name, 'Card');
});

test('an input step is timed at its first keystroke, not when the field is left', () => {
  const page = loadPage();
  const search = new FakeElement('input', { attrs: { type: 'search', name: 'q' }, props: { value: '' } });
  page.now = 20_000;
  page.fire('focusin', search);
  search.value = 'T';
  page.fire('input', search);
  page.now = 20_400;
  search.value = 'TE-1234';
  page.fire('input', search);
  // The page searched as it went; the person clicks elsewhere much later.
  page.now = 29_300;
  page.fire('change', search);
  page.fire('focusout', search);
  page.fire('click', new FakeElement('button', { text: 'Open build' }));
  assert.deepEqual(page.sent.map((m) => [m.kind, m.t, m.value ?? null]), [
    ['input', 20_000, 'TE-1234'],
    ['click', 29_300, null],
  ]);
  // Typing into it again is a new step, timed by its own first keystroke.
  page.now = 31_000;
  page.fire('focusin', search);
  search.value = 'TE-9';
  page.fire('input', search);
  page.now = 33_000;
  page.fire('change', search);
  assert.deepEqual([page.sent[2].t, page.sent[2].value], [31_000, 'TE-9']);
});

test('a field never typed into is timed when it changes, and a select when it is picked', () => {
  const page = loadPage();
  page.now = 5_000;
  const field = new FakeElement('input', { attrs: { name: 'email' }, props: { value: 'sam@app.test' } });
  // Autofilled: no input event the listener saw.
  page.fire('change', field);
  assert.equal(page.sent[0].t, 5_000);
  const select = new FakeElement('select', { attrs: { name: 'plan' }, props: { value: 'pro', selectedOptions: [{ label: 'Pro' }] } });
  page.now = 6_000;
  page.fire('input', select);
  page.now = 6_001;
  page.fire('change', select);
  assert.deepEqual([page.sent[1].t, page.sent[1].value], [6_000, 'Pro']);
});

test('typing a page script reports first is still timed at its first keystroke', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { name: 'title' }, props: { value: '' } });
  page.now = 1_000;
  page.fire('focusin', field);
  field.value = 'Draft';
  page.fire('input', field);
  page.now = 4_000;
  page.window.dispatch('pagehide', { isTrusted: true });
  assert.deepEqual(page.sent.map((m) => [m.kind, m.t, m.value]), [['input', 1_000, 'Draft']]);
});

test('typing in an editor is timed at its first keystroke, and a message sent with Enter starts the next', () => {
  const page = loadPage();
  const box = editor('', { 'aria-label': 'Message' });
  page.now = 1_000;
  box.textContent = 'h';
  page.fire('input', box);
  page.now = 1_800;
  box.textContent = 'hello';
  page.fire('input', box);
  page.fire('keydown', box, { key: 'Enter' });
  // The chat box sent it and cleared itself; the next message begins.
  page.now = 2_500;
  box.textContent = 'n';
  page.fire('input', box);
  page.now = 3_000;
  box.textContent = 'next';
  page.fire('input', box);
  page.fire('focusout', box);
  assert.deepEqual(page.sent.map((m) => [m.t, m.value]), [[1_000, 'hello'], [2_500, 'next']]);
});

test('a field marked when it got focus is noted secret for the replay too', () => {
  const page = loadPage();
  const marked = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const field = new FakeElement('input', { parent: marked, attrs: { name: 'note' }, props: { value: '' } });
  page.fire('focusin', field);
  // The page moves the field out of the marked element.
  field.parentNode = null;
  field.parentElement = null;
  field.value = 'private';
  page.fire('input', field);
  page.fire('change', field);
  assert.equal(page.sent[0].value, '[redacted]');
  assert.equal(page.context.__stepcastFields.isSecretField(field), true, 'the replay asks the same classifier');
});

test('a stale first keystroke, from typing never reported, does not time the next typing', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { name: 'title' }, props: { value: '' } });
  page.now = 1_000;
  page.fire('focusin', field);
  field.value = 'x';
  page.fire('input', field);
  // Undone before leaving: no change event, no step.
  field.value = '';
  page.fire('focusout', field);
  page.now = 9_000;
  page.fire('focusin', field);
  field.value = 'Draft';
  page.fire('input', field);
  page.now = 9_500;
  page.fire('change', field);
  assert.deepEqual(page.sent.map((m) => [m.t, m.value]), [[9_000, 'Draft']]);
});

test('a password field shown as text before anything is typed stays secret', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { type: 'password', name: 'pw2' }, props: { value: '' } });
  page.document.querySelectorAll = (selector) => (selector.startsWith('input[type=password') ? [field] : []);
  page.inject();
  // The show-password button makes it a text field; then the person types.
  field.type = 'text';
  field.attrs.type = 'text';
  page.fire('focusin', field);
  field.value = 'PWBEFORE_secret2';
  page.fire('input', field);
  page.fire('change', field);
  assert.equal(page.sent[0].value, '[redacted]');
});

test('a field focused as a password stays secret once shown as text', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { type: 'password', name: 'pw' }, props: { value: '' } });
  page.fire('focusin', field);
  field.type = 'text';
  field.attrs.type = 'text';
  field.value = 'PWTOGGLE_secret1';
  page.fire('input', field);
  page.fire('change', field);
  assert.equal(page.sent[0].value, '[redacted]');
});

test('a text field that takes the place of a secret one, by name or id, is secret', () => {
  const page = loadPage();
  const old = new FakeElement('input', { attrs: { type: 'password', name: 'p3', id: 'pw3' }, props: { value: 'PWSWAP' } });
  page.fire('focusin', old);
  old.isConnected = false;
  const swapped = new FakeElement('input', { attrs: { type: 'text', name: 'p3', id: 'pw3' }, props: { value: 'PWSWAP_secret3' } });
  page.fire('change', swapped);
  assert.equal(page.sent[0].value, '[redacted]');
  // While the secret one is still in the page, a field of the same name is not its replacement.
  const other = new FakeElement('input', { attrs: { type: 'password', name: 'q2' }, props: { value: '' } });
  page.fire('focusin', other);
  page.fire('change', new FakeElement('input', { attrs: { name: 'q2' }, props: { value: 'plain' } }));
  assert.equal(page.sent[1].value, 'plain');
});

test('rrweb\'s mark of a former password field, short numeric codes and secret parts of names are secret', () => {
  for (const attrs of [
    { name: 'p', 'data-rr-is-password': 'true' },
    { name: 'code', inputmode: 'numeric', maxlength: '6' },
    { name: 'userPassword' },
    { name: 'authtoken' },
    { name: 'smscode' },
    { autocomplete: 'CC-NUMBER' },
  ]) {
    const page = loadPage();
    page.fire('change', new FakeElement('input', { attrs, props: { value: '481516' } }));
    assert.equal(page.sent[0].value, '[redacted]', JSON.stringify(attrs));
  }
  const page = loadPage();
  page.fire('change', new FakeElement('input', { attrs: { name: 'zipcode', inputmode: 'numeric', maxlength: '6' }, props: { value: '560001' } }));
  assert.equal(page.sent[0].value, '560001');
});

test('a file picker reports how many files, never their path', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { type: 'file', name: 'attachment' }, props: { value: 'C:\\fakepath\\salary.pdf', files: [{}] } });
  page.fire('change', field);
  assert.equal(page.sent[0].value, '1 file(s)');
  assert.equal(page.context.__stepcastFields.isSecretValue(field), true, 'the replay masks the path');
});

test('without the fields classifier, steps are still recorded with every value redacted', () => {
  const page = loadPage({ fields: false });
  page.fire('change', new FakeElement('input', { attrs: { name: 'q' }, props: { value: 'plain' } }));
  page.fire('click', new FakeElement('button', { text: 'Go' }));
  assert.deepEqual(page.sent.map((m) => [m.kind, m.value ?? null, m.element.name]), [['input', '[redacted]', ''], ['click', null, '']]);
});

test('a field with no name or id put where a secret field was removed is secret, for a moment', () => {
  const page = loadPage();
  const wrap = new FakeElement('div');
  wrap.contains = (node) => node.parentElement === wrap;
  const old = new FakeElement('input', { parent: wrap, attrs: { type: 'password' }, props: { value: '' } });
  page.fire('focusin', old);
  old.isConnected = false;
  page.now = 1_000;
  // What the field watcher reports: the field removed from its wrapper.
  page.context.__stepcastFields.noteRemoved(wrap, [old]);
  const swapped = new FakeElement('input', { parent: wrap, attrs: { type: 'text' }, props: { value: 'PWSWAP_c' } });
  page.fire('change', swapped);
  assert.equal(page.sent[0].value, '[redacted]');
});

test('a password field in a shadow root, shown as text before anything is typed, stays secret', () => {
  const page = loadPage();
  const root = new FakeShadowRoot(new FakeElement('pw-field'));
  const field = new FakeElement('input', { parent: root, attrs: { type: 'password', name: 'pw' }, props: { value: '' } });
  root.querySelectorAll = (selector) => (selector.startsWith('input[type=password') ? [field] : []);
  // A click inside the component (its eye button) before the field is shown as text.
  page.fire('click', new FakeElement('button', { parent: root, text: 'show' }));
  field.type = 'text';
  field.attrs.type = 'text';
  page.fire('change', field);
  assert.equal(page.sent.at(-1).value, '[redacted]');
});

test('every field in a wrapper put where a secret field was removed is secret', () => {
  const page = loadPage();
  const place = new FakeElement('div');
  place.contains = (node) => node === place;
  const old = new FakeElement('input', { parent: place, attrs: { type: 'password' }, props: { value: '' } });
  page.fire('focusin', old);
  old.isConnected = false;
  const fields = page.context.__stepcastFields;
  fields.noteRemoved(place, [old]);
  const wrapper = new FakeElement('div', { parent: place });
  const span = new FakeElement('span', { parent: wrapper });
  const deep = new FakeElement('input', { parent: span, attrs: { type: 'text' }, props: { value: 'DEEP_PW' } });
  wrapper.nodeType = 1;
  wrapper.querySelectorAll = () => [deep];
  fields.noteAdded(place, wrapper);
  page.fire('change', deep);
  assert.equal(page.sent[0].value, '[redacted]');
});

/** A page's navigation timing: it arrived at `timeOrigin`, by `type`. */
const timing = (timeOrigin, type = 'navigate') => ({ timeOrigin, getEntriesByType: (kind) => (kind === 'navigation' ? [{ type, activationStart: 0 }] : []) });

/** The page's Navigation API, at the entry `key` (index `index`). */
function fakeNavigation(key = 'k0', index = 0) {
  return { ...eventTarget(), currentEntry: { key, index } };
}

/** The page reports sent so far, as plain objects. */
const pageReports = (page) => page.sent.filter((m) => m.stepcast === 'page').map((m) => ({ ...m }));

/** Lets the arrival report, sent once the injection is done, go out. */
const injected = () => new Promise((resolve) => setTimeout(resolve, 0));

test('the top document reports its arrival once it is armed, with how it came and its history entry', async () => {
  const page = loadPage({ performance: timing(1000.5, 'reload'), navigation: fakeNavigation('k3', 2) });
  assert.deepEqual(pageReports(page), [], 'not before the injection is over');
  await injected();
  assert.deepEqual(pageReports(page), [
    { stepcast: 'page', document: true, t: 1000.5, how: 'reload', url: 'https://app.test/page', key: 'k3', index: 2, protocol: PROTOCOL },
  ]);
  // An injection into a page already armed reports nothing again.
  page.inject();
  await injected();
  assert.equal(pageReports(page).length, 1);
});

test('a prerendered page arrived when it was shown', async () => {
  const performance = timing(1000, 'prerender');
  performance.getEntriesByType = () => [{ type: 'prerender', activationStart: 250 }];
  const page = loadPage({ performance });
  await injected();
  assert.deepEqual(pageReports(page).map(({ t, how }) => [t, how]), [[1250, 'navigate']]);
});

test('changes of the address within the document are reported with the entries they leave and reach', async () => {
  const navigation = fakeNavigation('k0', 0);
  const page = loadPage({ performance: timing(1000), navigation });
  await injected();
  page.now = 5000;
  page.location.href = 'https://app.test/projects/1';
  navigation.currentEntry = { key: 'k1', index: 1 };
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 0 } });
  navigation.currentEntry = { key: 'k1', index: 1 };
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'replace', from: { index: -1 } });
  navigation.currentEntry = { key: 'k0', index: 0 };
  page.location.href = 'https://app.test/page';
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'traverse', from: { index: 1 } });
  assert.deepEqual(
    pageReports(page).slice(1).map(({ document, t, how, url, key, index, from }) => ({ document, t, how, url, key, index, from })),
    [
      { document: false, t: 5000, how: 'push', url: 'https://app.test/projects/1', key: 'k1', index: 1, from: 0 },
      { document: false, t: 5000, how: 'replace', url: 'https://app.test/projects/1', key: 'k1', index: 1, from: -1 },
      { document: false, t: 5000, how: 'traverse', url: 'https://app.test/page', key: 'k0', index: 0, from: 1 },
    ],
  );
});

test('a frame inside the page reports no page change', async () => {
  const navigation = fakeNavigation();
  const page = loadPage({ frame: true, performance: timing(1000), navigation });
  await injected();
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 0 } });
  assert.deepEqual(pageReports(page), []);
});

test('a disarmed page reports no change, and one back from the back/forward cache arrives again when armed', async () => {
  const navigation = fakeNavigation();
  const page = loadPage({ performance: timing(1000), navigation });
  await injected();
  page.window.dispatch('pagehide', { isTrusted: true, persisted: true });
  page.now = 9000;
  page.window.dispatch('pageshow', { isTrusted: true, persisted: true });
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 0 } });
  assert.equal(pageReports(page).length, 1, 'stopped, as no recorder armed it again');
  page.inject();
  await injected();
  assert.deepEqual(pageReports(page).slice(1).map(({ t, how, document }) => [t, how, document]), [[9000, 'back_forward', true]]);
});

test('a page armed again while it was in the back/forward cache reports its return when it is shown', async () => {
  const page = loadPage({ performance: timing(1000), navigation: fakeNavigation() });
  await injected();
  page.window.dispatch('pagehide', { isTrusted: true, persisted: true });
  page.inject();
  await injected();
  page.now = 9000;
  page.window.dispatch('pageshow', { isTrusted: true, persisted: true });
  await injected();
  assert.deepEqual(pageReports(page).map(({ t, how }) => [t, how]), [[1000, 'navigate'], [9000, 'back_forward']]);
});

test('page events a script made up report nothing, and cannot stop the listener', async () => {
  const navigation = fakeNavigation();
  const page = loadPage({ performance: timing(1000), navigation });
  await injected();
  for (let i = 0; i < 3; i += 1) page.window.dispatch('pageshow', { persisted: true });
  navigation.dispatch('currententrychange', { navigationType: 'reload', from: { index: 0 } });
  navigation.dispatch('currententrychange', { navigationType: 'traverse', from: { index: 0 } });
  page.window.dispatch('pagehide', { persisted: true });
  page.window.dispatch('pageshow', { persisted: true });
  await injected();
  assert.equal(pageReports(page).length, 1, 'only the arrival');
  page.fire('click', new FakeElement('button', { text: 'Save' }));
  assert.equal(page.sent.at(-1).kind, 'click', 'still listening');
});

test('a change of the address while typing is not reported yet says so', async () => {
  const navigation = fakeNavigation();
  const page = loadPage({ performance: timing(1000), navigation });
  await injected();
  const field = new FakeElement('input', { attrs: { type: 'search' }, props: { value: '' } });
  page.fire('focusin', field);
  field.value = 'step';
  page.fire('input', field);
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 0 } });
  page.fire('change', field);
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 1 } });
  assert.deepEqual(pageReports(page).slice(1).map((r) => r.typing), [true, undefined]);
});

test('a document that took the place of the last one arrives as a replace', async () => {
  const navigation = { ...fakeNavigation(), activation: { navigationType: 'replace' } };
  const page = loadPage({ performance: timing(1000), navigation });
  await injected();
  assert.equal(pageReports(page)[0].how, 'replace');
});

test('a value a script wrote into a focused field is no typing: not a step, and it hides no page change', async () => {
  const navigation = fakeNavigation();
  const page = loadPage({ performance: timing(1000), navigation });
  await injected();
  // A made-up focusin is ignored; a focus() the script made is not, but nothing was typed.
  const forged = new FakeElement('input', { props: { value: '' } });
  page.fire('focusin', forged, { trusted: false });
  forged.value = 'zzz';
  const field = new FakeElement('input', { attrs: { 'aria-label': 'Amount' }, props: { value: '' } });
  page.fire('focusin', field);
  field.value = 'FORGEDVALUE';
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 0 } });
  page.window.dispatch('pagehide', { isTrusted: true });
  assert.deepEqual(page.sent.filter((m) => m.stepcast === 'step'), []);
  assert.equal(pageReports(page).at(-1).typing, undefined);
});

test('Enter in a field outside a form reports what was typed before the page acts on it', async () => {
  const navigation = fakeNavigation();
  const page = loadPage({ performance: timing(1000), navigation });
  await injected();
  const field = new FakeElement('input', { attrs: { type: 'search' }, props: { value: '' } });
  page.fire('focusin', field);
  field.value = 'enter';
  page.fire('input', field);
  page.fire('keydown', field, { key: 'Enter' });
  // Chrome fires change at Enter too: what was typed is one step.
  page.fire('change', field);
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 0 } });
  const sent = page.sent.filter((m) => m.stepcast === 'step' || m.stepcast === 'page').slice(1);
  assert.deepEqual(sent.map((m) => [m.stepcast, m.value ?? null, m.typing ?? false]), [
    ['step', 'enter', false],
    ['page', null, false],
  ]);
});

test('typing is reported on the page it was typed on, though a click changed the address first', () => {
  const page = loadPage();
  const field = new FakeElement('input', { attrs: { type: 'search' }, props: { value: '' } });
  page.fire('focusin', field);
  field.value = 'cast';
  page.fire('input', field);
  // A suggestion that keeps the focus in the field, and opens its page.
  page.location.href = 'https://app.test/item/2';
  page.window.dispatch('pagehide', { isTrusted: true });
  assert.equal(page.sent.at(-1).url, 'https://app.test/page');
});

/** The steps sent so far, as [kind, value]. */
const stepsSent = (page) => page.sent.filter((m) => m.stepcast === 'step').map((m) => [m.kind, m.value ?? null]);

test('text a script inserted with execCommand is no typing: no step, and no page change hidden', async () => {
  const navigation = fakeNavigation();
  const page = loadPage({ performance: timing(1000), navigation });
  await injected();
  const field = new FakeElement('input', { attrs: { 'aria-label': 'Amount' }, props: { value: '' } });
  page.fire('focusin', field);
  // execCommand('insertText') makes a trusted input with no beforeinput.
  field.value = 'FORGEDEXEC';
  page.fire('input', field, { beforeinput: false });
  navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 0 } });
  page.fire('change', field);
  page.window.dispatch('pagehide', { isTrusted: true });
  const box = editor('', { 'aria-label': 'Note' });
  box.textContent = 'FORGEDEDIT';
  page.fire('input', box, { beforeinput: false });
  page.fire('focusout', box);
  assert.deepEqual(stepsSent(page), []);
  assert.equal(pageReports(page).at(-1).typing, undefined);
});

test('Enter sends what a password manager filled in; a value a script wrote is not sent by Enter alone', () => {
  const page = loadPage();
  const user = new FakeElement('input', { attrs: { 'aria-label': 'Username' }, props: { value: '' } });
  page.fire('focusin', user);
  // The manager fills it, saying so with events of its own.
  user.value = 'ana.pm';
  page.fire('input', user, { trusted: false });
  page.fire('change', user, { trusted: false });
  page.fire('keydown', user, { key: 'Enter' });
  // A page that writes a value by itself, then the person presses Enter.
  const amount = new FakeElement('input', { attrs: { 'aria-label': 'Amount' }, props: { value: '' } });
  page.fire('focusin', amount);
  amount.value = 'FORGEDENTER';
  page.fire('keydown', amount, { key: 'Enter' });
  assert.deepEqual(stepsSent(page), [['input', 'ana.pm']]);
});

test('a fill is no typing until Enter: it is not sent as the page goes away', () => {
  const page = loadPage();
  const user = new FakeElement('input', { attrs: { 'aria-label': 'Username' }, props: { value: '' } });
  page.fire('focusin', user);
  user.value = 'bo.pm';
  page.fire('input', user, { trusted: false });
  page.window.dispatch('pagehide', { isTrusted: true });
  assert.deepEqual(stepsSent(page), []);
});

test('a submit sends what was typed in the focused field of its form, and nothing a script filled in', () => {
  const page = loadPage();
  const form = new FakeElement('form');
  const amount = new FakeElement('input', { attrs: { 'aria-label': 'Amount' }, parent: form, props: { value: '' } });
  form.contains = (el) => el === amount;
  // form.requestSubmit() with no act of the person's: a filled value is not sent.
  page.fire('focusin', amount);
  amount.value = 'FORGEDRS';
  page.fire('input', amount, { trusted: false });
  page.fire('submit', form);
  // Typed, then submitted.
  page.fire('beforeinput', amount);
  amount.value = 'FORGEDRS 12';
  page.fire('input', amount, { beforeinput: false });
  page.fire('submit', form);
  assert.deepEqual(stepsSent(page), [['submit', null], ['input', 'FORGEDRS 12'], ['submit', null]]);
});

/** Lets what a key press's handlers did be read, as the listener reads it once they have run. */
const keyHandled = () => new Promise((resolve) => setTimeout(resolve, 0));

test('Enter sends a value an input mask wrote as keys were pressed', async () => {
  const page = loadPage();
  const phone = new FakeElement('input', { attrs: { 'aria-label': 'Phone' }, props: { value: '' } });
  page.fire('focusin', phone);
  for (const digit of '555') {
    page.fire('keydown', phone, { key: digit });
    phone.value += digit;
    await keyHandled();
  }
  page.fire('keydown', phone, { key: 'Enter' });
  assert.deepEqual(stepsSent(page), [['input', '555']]);
});

test('Enter in a text area makes a line, not a step; the text is one step when the person leaves', () => {
  const page = loadPage();
  const notes = new FakeElement('textarea', { attrs: { 'aria-label': 'Notes' }, props: { value: '' } });
  page.fire('focusin', notes);
  for (const [i, line] of ['line one', 'line two'].entries()) {
    page.fire('beforeinput', notes);
    notes.value += (i ? '\n' : '') + line;
    page.fire('input', notes, { beforeinput: false });
    page.fire('keydown', notes, { key: 'Enter' });
  }
  page.fire('change', notes);
  assert.deepEqual(stepsSent(page), [['input', 'line one line two']]);
});

test('the same chat message sent twice is two steps', () => {
  const page = loadPage();
  const box = new FakeElement('input', { attrs: { 'aria-label': 'Message' }, props: { value: '' } });
  page.fire('focusin', box);
  for (const text of ['yes', 'yes']) {
    page.fire('beforeinput', box);
    box.value = text;
    page.fire('input', box, { beforeinput: false });
    page.fire('keydown', box, { key: 'Enter' });
    // The page sends it and clears the box.
    box.value = '';
  }
  assert.deepEqual(stepsSent(page), [['input', 'yes'], ['input', 'yes']]);
});

test('a field the browser autofilled is a step at its change, typed or not', () => {
  const page = loadPage();
  const card = new FakeElement('input', { attrs: { 'aria-label': 'City' }, props: { value: '' } });
  card.matches = (selector) => selector === ':autofill' || FakeElement.prototype.matches.call(card, selector);
  page.fire('focusin', card);
  card.value = 'Pune';
  page.fire('change', card);
  assert.deepEqual(stepsSent(page), [['input', 'Pune']]);
});

test('an element of the page named __stepcast does not stop the listener', () => {
  const page = loadPage();
  // Named access: <div id="__stepcast"> shows up as a global.
  page.context.__stepcast = new FakeElement('div', { attrs: { id: '__stepcast' } });
  page.inject();
  page.fire('click', new FakeElement('button', { text: 'Go on' }));
  assert.equal(page.sent.at(-1).kind, 'click');
});

test('text a page inserts itself as the person pastes or drops into an editor is typing', () => {
  const page = loadPage();
  const box = editor('', { 'aria-label': 'Chat2' });
  // Its paste handler inserts plain text with execCommand: an input with no beforeinput.
  page.fire('paste', box);
  box.textContent = 'PASTEDTEXT';
  page.fire('input', box, { beforeinput: false });
  page.fire('focusout', box);
  // The same outside a paste is a script's, and is not sent.
  const other = editor('', { 'aria-label': 'Note' });
  page.fire('drop', box);
  other.textContent = 'FORGEDEDIT';
  page.fire('input', other, { beforeinput: false });
  page.fire('focusout', other);
  assert.deepEqual(stepsSent(page), [['input', 'PASTEDTEXT']]);
});

test('a paste is over once its handlers have run: a later execCommand is no typing', async () => {
  const page = loadPage();
  const box = editor('', { 'aria-label': 'Chat2' });
  page.fire('paste', box);
  await new Promise((resolve) => setTimeout(resolve, 5));
  box.textContent = 'FORGEDLATER';
  page.fire('input', box, { beforeinput: false });
  page.fire('focusout', box);
  assert.deepEqual(stepsSent(page), []);
});

test('a value an input mask wrote as keys were pressed is sent as its page goes away', async () => {
  const page = loadPage();
  const phone = new FakeElement('input', { attrs: { 'aria-label': 'Phone' }, props: { value: '' } });
  page.fire('focusin', phone);
  for (const digit of '5551234567') {
    page.fire('keydown', phone, { key: digit });
    phone.value = digit === '7' ? '555-123-4567' : phone.value + digit;
    await keyHandled();
  }
  page.window.dispatch('pagehide', { isTrusted: true });
  // A value a script wrote with no key pressed is not.
  const other = loadPage();
  const amount = new FakeElement('input', { attrs: { 'aria-label': 'Amount' }, props: { value: '' } });
  other.fire('focusin', amount);
  amount.value = 'FORGEDLEAVE';
  other.fire('input', amount, { trusted: false });
  other.window.dispatch('pagehide', { isTrusted: true });
  assert.deepEqual(stepsSent(page), [['input', '555-123-4567']]);
  assert.deepEqual(stepsSent(other), []);
});

test('the same message typed again is sent again when the person clicks away', () => {
  const page = loadPage();
  const box = new FakeElement('input', { attrs: { 'aria-label': 'Message' }, props: { value: '' } });
  page.fire('focusin', box);
  page.fire('beforeinput', box);
  box.value = 'yes';
  page.fire('input', box, { beforeinput: false });
  page.fire('keydown', box, { key: 'Enter' });
  box.value = '';
  // Typed again a key at a time, then left by a click elsewhere.
  for (const typedSoFar of ['y', 'ye', 'yes']) {
    page.fire('beforeinput', box);
    box.value = typedSoFar;
    page.fire('input', box, { beforeinput: false });
  }
  page.fire('change', box);
  assert.deepEqual(stepsSent(page), [['input', 'yes'], ['input', 'yes']]);
});

test('clearing a search field with its cancel button is a step', () => {
  const page = loadPage();
  const find = new FakeElement('input', { attrs: { type: 'search', 'aria-label': 'Find' }, props: { value: 'findme' } });
  page.fire('focusin', find);
  // The cancel button empties it as the mouse is released, with an input and no beforeinput.
  page.fire('mouseup', find);
  find.value = '';
  page.fire('input', find, { beforeinput: false });
  page.fire('change', find);
  assert.deepEqual(stepsSent(page), [['input', '']]);
});

test('a value reported at Enter is not reported again by events the browser sends after it', () => {
  const page = loadPage();
  const name = new FakeElement('input', { attrs: { 'aria-label': 'Name' }, props: { value: '' } });
  page.fire('focusin', name);
  page.fire('beforeinput', name);
  name.value = '日本';
  page.fire('input', name, { beforeinput: false });
  page.fire('keydown', name, { key: 'Enter' });
  // An IME may say it is about to change the field once more, and change nothing.
  page.fire('beforeinput', name);
  page.fire('change', name);
  assert.deepEqual(stepsSent(page), [['input', '日本']]);
});

test('a value a script writes after a key that writes nothing is not sent as the page goes away', async () => {
  const page = loadPage();
  const amount = new FakeElement('input', { attrs: { 'aria-label': 'Amount' }, props: { value: '' } });
  page.fire('focusin', amount);
  page.fire('keydown', amount, { key: 'Shift' });
  await keyHandled();
  amount.value = 'KEYEDFORGE';
  page.window.dispatch('pagehide', { isTrusted: true });
  assert.deepEqual(stepsSent(page), []);
});

test('what the page does to a field after Enter reported it is not a second step', async () => {
  for (const after of ['WORLD-REWRITTEN', '']) {
    const page = loadPage();
    const field = new FakeElement('input', { attrs: { 'aria-label': 'Amount' }, props: { value: '' } });
    page.fire('focusin', field);
    for (const typedSoFar of ['w', 'wo', 'wor', 'worl', 'world']) {
      page.fire('keydown', field, { key: typedSoFar.at(-1) });
      page.fire('beforeinput', field);
      field.value = typedSoFar;
      page.fire('input', field, { beforeinput: false });
      await keyHandled();
    }
    page.fire('keydown', field, { key: 'Enter' });
    field.value = after;
    page.window.dispatch('pagehide', { isTrusted: true });
    assert.deepEqual(stepsSent(page), [['input', 'world']], after);
  }
});

test('a code box that submits itself at its last digit sends its code with the submit', async () => {
  const page = loadPage();
  const form = new FakeElement('form');
  const code = new FakeElement('input', { attrs: { 'aria-label': 'Code box' }, parent: form, props: { value: '' } });
  form.contains = (el) => el === code;
  page.fire('focusin', code);
  for (const digit of '4829') {
    page.fire('keydown', code, { key: digit });
    code.value += digit;
    // At the last digit the page submits the form while the key is pressed.
    if (code.value.length === 4) page.fire('submit', form);
    await keyHandled();
  }
  assert.deepEqual(stepsSent(page), [['input', '4829'], ['submit', null]]);
});

test('a script that empties a search field makes no step; the cancel button does', () => {
  const page = loadPage();
  const find = new FakeElement('input', { attrs: { type: 'search', 'aria-label': 'Find' }, props: { value: 'preset' } });
  page.fire('focusin', find);
  // focus(), execCommand('selectAll'), execCommand('delete'): no pointer on it.
  find.value = '';
  page.fire('input', find, { beforeinput: false });
  page.fire('change', find);
  assert.deepEqual(stepsSent(page), []);
});

test('a key that writes nothing makes no insertion a script makes into the field typing', () => {
  const page = loadPage();
  const box = editor('', { 'aria-label': 'Note' });
  page.fire('keydown', box, { key: 'Shift' });
  box.textContent = 'TIMERKEYFORGE';
  page.fire('input', box, { beforeinput: false });
  page.fire('focusout', box);
  assert.deepEqual(stepsSent(page), []);
});

/** A form holding one field, as the page would: its `contains` knows only that field. */
function formWith(page, label) {
  const form = new FakeElement('form');
  const field = new FakeElement('input', { attrs: { 'aria-label': label }, parent: form, props: { value: '' } });
  const button = new FakeElement('button', { parent: form, text: 'Go' });
  form.contains = (el) => el === field || el === button || el === form;
  return { form, field, button };
}

/** A password manager's fill: the value, with events of its own. */
function fill(page, field, value) {
  field.value = value;
  page.fire('input', field, { trusted: false });
}

test('a fill submitted after the person clicked in its form is sent with the submit', () => {
  const page = loadPage();
  page.context.navigator = { userActivation: { isActive: true } };
  const { form, field } = formWith(page, 'Email');
  page.fire('pointerdown', field);
  page.fire('focusin', field);
  page.fire('click', field);
  fill(page, field, 'pm@example.test');
  page.fire('submit', form);
  assert.deepEqual(stepsSent(page).filter(([kind]) => kind !== 'click'), [['input', 'pm@example.test'], ['submit', null]]);
});

test('a fill a page submits in the activation window of an act elsewhere is not sent', () => {
  const cases = {
    'no act of the person at all': (page) => {
      page.context.navigator = { userActivation: { isActive: false } };
    },
    'a click outside the form': (page) => {
      page.fire('click', new FakeElement('button', { text: 'Plain button' }));
    },
    'a click in the form before focus went in by script': (page, { button }) => {
      page.fire('click', button);
    },
    'a key that writes into another field': (page, { field }) => {
      page.fire('click', field);
      page.fire('keydown', new FakeElement('input', { attrs: { 'aria-label': 'Beta' } }), { key: 'k' });
    },
    'a click inside a frame from another site (seen by no listener here)': () => {},
  };
  for (const [name, act] of Object.entries(cases)) {
    const page = loadPage();
    page.context.navigator = { userActivation: { isActive: true } };
    const parts = formWith(page, 'Amount');
    act(page, parts);
    // The page's timer: focus(), a value, an input event, requestSubmit().
    page.fire('focusin', parts.field);
    if (name === 'a key that writes into another field') page.fire('click', parts.field);
    fill(page, parts.field, 'ACTFORGE');
    page.fire('submit', parts.form);
    assert.deepEqual(stepsSent(page).filter(([kind]) => kind === 'input'), [], name);
  }
});

test('a field read during a screenshot is read as the page styles it: the covering changes only its fill', () => {
  const page = loadPage();
  const { isSecretField } = page.context.__stepcastFields;
  const pin = new FakeElement('input', { attrs: { 'aria-label': 'Entry' }, props: { value: '' } });
  const plain = new FakeElement('input', { attrs: { 'aria-label': 'Dest' }, props: { value: '' } });
  const set = [];
  for (const el of [pin, plain]) el.setAttribute = (name) => set.push(name);
  // The covering (maskCss in src/field-mask.js) over the page's own styles.
  page.context.getComputedStyle = (el) => ({
    getPropertyValue: (name) => (name === '-webkit-text-fill-color' ? 'transparent' : (el.style[name] ?? '')),
  });
  assert.equal(isSecretField(plain), false, 'plain under the covering');
  // The page shows it as dots during the capture (a class, a style, a PIN at its sixth digit).
  pin.style['-webkit-text-security'] = 'disc';
  assert.equal(isSecretField(pin), true);
  assert.deepEqual(set, [], 'nothing is set on a field to read it');
});

test('with redaction off, values of fields that look secret are sent as typed, and nothing marked is masked', () => {
  const page = loadPage({ showSecrets: true });
  assert.equal(page.context.__stepcastShowSecrets, undefined, 'the flag does not outlive its injection');
  const password = new FakeElement('input', { attrs: { type: 'password' }, props: { value: 'hunter2' } });
  page.fire('change', password);
  const card = new FakeElement('input', { attrs: { autocomplete: 'cc-number' }, props: { value: '4242 4242' } });
  page.fire('change', card);
  const marked = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const inside = new FakeElement('input', { attrs: { 'aria-label': 'Note' }, parent: marked, props: { value: 'private note' } });
  page.fire('change', inside);
  assert.deepEqual(
    page.sent.map((m) => m.value),
    ['hunter2', '4242 4242', 'private note'],
  );
  assert.equal(page.sent[2].element.name, 'Note', 'a marked element is named');
});

test('a recording with redaction on after one with it off, in the same document, masks again from its first injection', () => {
  const page = loadPage({ showSecrets: true });
  const fields = page.context.__stepcastFields;
  const password = new FakeElement('input', { attrs: { type: 'password' }, props: { value: 'hunter2' } });
  assert.equal(fields.isSecretValue(password), false);
  // The next recording's injection, without content/show-secrets.js: the
  // copies of steps.js and fields.js that ran before see it too.
  page.inject();
  assert.equal(fields.isSecretValue(password), true, 'the earlier copy of fields.js');
  page.fire('change', password);
  assert.equal(page.sent.at(-1).value, '[redacted]');
  // A page element named like the flag does not turn redaction off.
  page.context.__stepcastShowSecrets = new FakeElement('div');
  page.inject();
  assert.equal(page.context.__stepcastFields.isSecretValue(password), true);
});

test('a fill submitted after the person typed elsewhere, then clicked into the field, is sent', async () => {
  const page = loadPage();
  page.context.navigator = { userActivation: { isActive: true } };
  const { form, field } = formWith(page, 'Username');
  const search = new FakeElement('input', { attrs: { 'aria-label': 'Search' } });
  page.fire('keydown', search, { key: 'a' });
  await keyHandled();
  page.fire('pointerdown', field);
  page.fire('focusin', field);
  page.fire('click', field);
  fill(page, field, 'PMAFTERTYPING');
  page.fire('submit', form);
  assert.deepEqual(stepsSent(page).filter(([kind]) => kind === 'input'), [['input', 'PMAFTERTYPING']]);
});

test('a fill submitted after the person reached the field with Tab is sent; one after Tab and a click elsewhere is not', () => {
  for (const clickElsewhere of [false, true]) {
    const page = loadPage();
    page.context.navigator = { userActivation: { isActive: true } };
    const { form, field } = formWith(page, 'Username');
    page.fire('keydown', new FakeElement('input', { attrs: { 'aria-label': 'Search' } }), { key: 'Tab' });
    page.fire('focusin', field);
    if (clickElsewhere) page.fire('click', new FakeElement('button', { text: 'Plain button' }));
    fill(page, field, 'PMAFTERTAB');
    page.fire('submit', form);
    assert.deepEqual(stepsSent(page).filter(([kind]) => kind === 'input'), clickElsewhere ? [] : [['input', 'PMAFTERTAB']], String(clickElsewhere));
  }
});

test('focus a page moves while the person\'s Tab is still dispatched, after it was cancelled, or later, is not reached by Tab', async () => {
  const cases = {
    'the plain Tab': {},
    'a page Tab handler that calls focus()': { tab: { eventPhase: 2 } },
    'a page Tab handler that cancels the key and calls focus()': { tab: { defaultPrevented: true } },
    'a page timer that calls focus() after the Tab': { later: true },
  };
  for (const [name, { tab = {}, later = false }] of Object.entries(cases)) {
    const page = loadPage();
    page.context.navigator = { userActivation: { isActive: true } };
    const { form, field } = formWith(page, 'Username');
    page.fire('keydown', new FakeElement('input', { attrs: { 'aria-label': 'Search' } }), { key: 'Tab', ...tab });
    if (later) await keyHandled();
    page.fire('focusin', field);
    fill(page, field, 'PMAFTERTAB');
    page.fire('submit', form);
    const recorded = stepsSent(page).some(([kind]) => kind === 'input');
    assert.equal(recorded, name === 'the plain Tab', name);
  }
});

test('a fill is not sent when a key of the person\'s wrote somewhere else after focus came into the field', async () => {
  const page = loadPage();
  page.context.navigator = { userActivation: { isActive: true } };
  const { form, field } = formWith(page, 'Username');
  page.fire('keydown', new FakeElement('input', { attrs: { 'aria-label': 'Search' } }), { key: 'Tab' });
  page.fire('focusin', field);
  // The page blurs the field (no focus event comes), the person types on the page, the page fills and submits.
  page.fire('keydown', new FakeElement('body'), { key: 'k' });
  await keyHandled();
  fill(page, field, 'PMAFTERKEY');
  page.fire('submit', form);
  assert.deepEqual(stepsSent(page).filter(([kind]) => kind === 'input'), []);
});

test('a long label is read whole for secrets: a cut for showing never hides "password" or "CVV" at its end', () => {
  const page = loadPage();
  const fields = page.context.__stepcastFields;
  for (const word of ['password', 'token', 'CVV', 'passcode']) {
    for (let end = 76; end <= 84; end += 1) {
      const head = 'Enter the value sent to you by the administrator for this account and workspace now'
        .slice(0, end - word.length - 1);
      const label = new FakeElement('label', { text: `${head} ${word} then continue to the next page` });
      const field = new FakeElement('input', { props: { value: '', labels: [label] } });
      assert.equal(fields.isSecretField(field), true, `${word} ending at ${end}`);
      // Shown, the name is cut at a word, with an ellipsis.
      const name = fields.accessibleName(field);
      assert.ok(Array.from(name).length <= 80, name);
      assert.ok(name.endsWith('…'), name);
    }
  }
});

/** A message the page posted to its own window. */
const post = (page, data, { source = page.window, trusted = true } = {}) =>
  page.window.dispatch('message', { type: 'message', isTrusted: trusted, source, data });
/** Past the task the messages are read in. */
const read = () => new Promise((resolve) => setTimeout(resolve, 5));
const customSent = (page) => page.sent.filter((m) => m.stepcast === 'custom').map((m) => [m.custom, m.text, m.data]);

test('the page’s own logs and events are sent while recording, and not after', async () => {
  const page = loadPage({ posts: true });
  post(page, { stepcast: 'log', message: 'cart loaded', data: { items: 2 } });
  post(page, { stepcast: 'event', name: 'checkout' });
  // Not for a second, in which the page's own listeners read them: a
  // transferred stream can be received only once.
  assert.deepEqual(customSent(page), []);
  assert.ok(page.waits.filter((ms) => ms > 900 && ms <= 1000).length >= 2, `${page.waits}`);
  await read();
  assert.deepEqual(customSent(page), [
    ['log', 'cart loaded', '{"items":2}'],
    ['event', 'checkout', null],
  ]);
  page.context.__stepcastDisarm();
  post(page, { stepcast: 'log', message: 'after' });
  await read();
  assert.equal(customSent(page).length, 2);
});

test('string data is sent as it is, and a message that is not text is said to be', async () => {
  const page = loadPage({ posts: true });
  const body = '{"password":{"value":"hunter2"}}';
  post(page, { stepcast: 'log', message: 'response', data: body });
  post(page, { stepcast: 'log', message: new String('boxed'), data: new String('a "quoted"\nline\ud800') });
  post(page, { stepcast: 'log', message: 'long', data: 'x'.repeat(3001) });
  post(page, { stepcast: 'log', message: 42 });
  post(page, { stepcast: 'event', name: { id: 1 } });
  await read();
  assert.deepEqual(customSent(page), [
    ['log', 'response', body],
    ['log', 'boxed', 'a "quoted"\nline\ufffd'],
    ['log', 'long', '[data over 3000 characters left out]'],
    ['log', '[message is not a string]', null],
    ['event', '[message is not a string]', null],
  ]);
});

test('a disarm sends what was posted and not read yet', () => {
  const page = loadPage({ posts: true });
  post(page, { stepcast: 'event', name: 'last' });
  page.context.__stepcastDisarm();
  assert.deepEqual(customSent(page), [['event', 'last', null]]);
});

test('only this window’s own posted messages are read', async () => {
  const page = loadPage({ posts: true });
  let reads = 0;
  const event = (isTrusted, source) => ({
    type: 'message',
    isTrusted,
    source,
    get data() {
      reads += 1;
      return { stepcast: 'log', message: 'x' };
    },
  });
  // A made-up event's data is the page's own object, and another window's message is not the page's.
  page.window.dispatch('message', event(false, page.window));
  page.window.dispatch('message', event(true, {}));
  await read();
  assert.equal(reads, 0);
  assert.deepEqual(customSent(page), []);
  for (const data of [null, 'text', 7, {}, { stepcast: 'step' }, { stepcast: 'event' }, { stepcast: 'log' }]) post(page, data);
  await read();
  assert.deepEqual(customSent(page), []);
});

test('text and data are sent whole or not at all, and well formed', async () => {
  const page = loadPage({ posts: true });
  const cycle = {};
  cycle.self = cycle;
  const straddling = `${'m'.repeat(470)} https://bob:pw@db.test/x`;
  post(page, { stepcast: 'log', message: straddling });
  post(page, { stepcast: 'log', message: 'n'.repeat(16001) });
  post(page, { stepcast: 'log', message: 'big', data: { token: 'x'.repeat(5000) } });
  post(page, { stepcast: 'log', message: 'cycle', data: cycle });
  post(page, { stepcast: 'log', message: `${'a'.repeat(499)}\u{1f600} \ud800`, data: { 'k\ud800': ['\udc00', '\u{1f600}', '\\ud800'] } });
  await read();
  const sent = customSent(page);
  assert.equal(sent[0][1], straddling);
  assert.equal(sent[1][1], '[message over 16000 characters left out]');
  assert.equal(sent[2][2], '[data over 3000 characters left out]');
  assert.equal(sent[3][2], '[data that could not be read]');
  assert.equal(sent[4][1], `${'a'.repeat(499)}\u{1f600} \ufffd`);
  assert.deepEqual(JSON.parse(sent[4][2]), { 'k\ufffd': ['\ufffd', '\u{1f600}', '\\ud800'] });
  assert.ok(sent[4][2].includes('\\ufffd') && !/(?<!\\)\\ud[89a-f]/.test(sent[4][2]));
});

test('a flood from one document stops being sent, until the next recording', async () => {
  const page = loadPage({ posts: true });
  for (let i = 0; i < 5000; i += 1) post(page, { stepcast: 'log', message: 'again' });
  await read();
  assert.equal(customSent(page).length, 1001);
  page.context.__stepcastDisarm();
  page.inject();
  post(page, { stepcast: 'log', message: 'fresh' });
  await read();
  assert.equal(customSent(page).at(-1)[1], 'fresh');
});

test('a page listener added before cannot swallow what was listening first', async () => {
  // In a new document the script is there before the page's: nothing the page adds comes first.
  const page = loadPage({ posts: true });
  page.window.addEventListener('message', (event) => event.stopImmediatePropagation(), { capture: true });
  post(page, { stepcast: 'event', name: 'heard' });
  await read();
  assert.deepEqual(customSent(page), [['event', 'heard', null]]);
  // In a page already open, the page's earlier listener wins: the order decides.
  const open = loadPage();
  open.window.addEventListener('message', (event) => event.stopImmediatePropagation());
  vm.runInContext(POSTS, open.context);
  post(open, { stepcast: 'event', name: 'swallowed' });
  await read();
  assert.deepEqual(customSent(open), []);
});

/** content/custom-log.js alone, as it runs at the start of a new document. */
function newDocument(reply) {
  const page = loadPage({ posts: true });
  page.context.__stepcastDisarm();
  vm.runInContext('delete globalThis.__stepcastPosts', page.context);
  page.window.listeners.length = 0;
  page.sent.length = 0;
  page.runtime.reply = reply;
  vm.runInContext(POSTS, page.context);
  return page;
}

test('what a new document posts is sent once the worker says its tab is recorded', async () => {
  const page = newDocument({ recording: true });
  post(page, { stepcast: 'log', message: 'at parse' });
  await read();
  assert.deepEqual(page.sent.map((m) => m.stepcast), ['posts', 'custom']);
  post(page, { stepcast: 'log', message: 'later' });
  await read();
  assert.deepEqual(customSent(page).map(([, text]) => text), ['at parse', 'later']);
});

test('in a tab that is not recorded nothing is read, until a recording arms it', async () => {
  const page = newDocument({ recording: false });
  let reads = 0;
  const message = () => ({ type: 'message', isTrusted: true, source: page.window, get data() {
    reads += 1;
    return { stepcast: 'log', message: 'x' };
  } });
  page.window.dispatch('message', message());
  await read();
  page.window.dispatch('message', message());
  await read();
  assert.equal(reads, 0);
  assert.deepEqual(page.sent.map((m) => m.stepcast), ['posts']);
  page.context.__stepcastPosts.arm();
  page.window.dispatch('message', message());
  await read();
  assert.equal(reads, 1);
});

test('back from the back/forward cache, what the page posts is heard if its tab is recorded', async () => {
  const page = loadPage({ posts: true });
  page.runtime.reply = { recording: true };
  const transition = (type) => page.window.dispatch(type, { type, isTrusted: true, persisted: true });
  transition('pagehide');
  transition('pageshow');
  // Posted by the page's own pageshow listener, before the worker has answered.
  post(page, { stepcast: 'event', name: 'restored' });
  await read();
  assert.deepEqual(customSent(page), [['event', 'restored', null]]);
});

test('every post is read when timers fire out of order, a later one first', () => {
  const page = loadPage({ posts: true });
  page.held = [];
  for (const name of ['1', '2', '3', '4']) post(page, { stepcast: 'event', name });
  const [first, second, third, fourth] = page.held;
  // The second's timer before the first's, as two a millisecond apart can.
  second();
  assert.deepEqual(customSent(page).map(([, name]) => name), ['1', '2']);
  first();
  third();
  fourth();
  assert.deepEqual(customSent(page).map(([, name]) => name), ['1', '2', '3', '4']);
});

test('what was posted just before the page is left is sent', () => {
  const page = loadPage({ posts: true });
  post(page, { stepcast: 'event', name: 'leaving' });
  page.window.dispatch('pagehide', { type: 'pagehide', isTrusted: true });
  assert.deepEqual(customSent(page), [['event', 'leaving', null]]);
});

test('each element keeps its own number, so repeats of one are told from another', () => {
  const page = loadPage();
  const first = new FakeElement('button', { text: 'Delete' });
  const second = new FakeElement('button', { text: 'Delete' });
  for (const el of [first, first, second]) page.fire('click', el);
  const [a, b, c] = page.sent.map((m) => m.element.ordinal);
  assert.ok(Number.isSafeInteger(a) && a > 0);
  assert.equal(a, b);
  assert.notEqual(a, c);
});

test('a step names the test id attribute the page used, data-testid or data-test', () => {
  const page = loadPage();
  page.fire('click', new FakeElement('button', { text: 'Pay', attrs: { 'data-test': 'pay-now' } }));
  page.fire('click', new FakeElement('button', { text: 'Go', attrs: { 'data-testid': 'go', 'data-test': 'other' } }));
  page.fire('click', new FakeElement('button', { text: 'Plain' }));
  assert.deepEqual(page.sent.map((m) => [m.element.testid, m.element.testidAttr]), [['pay-now', 'data-test'], ['go', 'data-testid'], ['', '']]);
});

test('an element in a marked area gives away no id, test id or placeholder', () => {
  const page = loadPage();
  const panel = new FakeElement('div', { attrs: { 'data-stepcast-mask': '' } });
  const field = new FakeElement('input', { attrs: { id: 'sam@app.test', 'data-testid': 'email-sam@app.test', placeholder: 'sam@app.test' }, parent: panel, props: { value: 'x' } });
  page.fire('change', field);
  const { id, testid, testidAttr, placeholder } = page.sent[0].element;
  assert.deepEqual({ id, testid, testidAttr, placeholder }, { id: '', testid: '', testidAttr: '', placeholder: '' });
});

test('focus a script moves (no sourceCapabilities) right after the person\'s Tab is not reached by Tab', () => {
  for (const [name, focus, recorded] of [
    ['the browser moved focus', { sourceCapabilities: { firesTouchEvents: false } }, true],
    ['a script called focus()', { sourceCapabilities: null }, false],
    ['a browser without sourceCapabilities', {}, true],
  ]) {
    const page = loadPage();
    page.context.navigator = { userActivation: { isActive: true } };
    const { form, field } = formWith(page, 'Username');
    page.fire('keydown', new FakeElement('input', { attrs: { 'aria-label': 'Search' } }), { key: 'Tab' });
    page.fire('focusin', field, focus);
    fill(page, field, 'PMAFTERTAB');
    page.fire('submit', form);
    assert.equal(stepsSent(page).some(([kind]) => kind === 'input'), recorded, name);
  }
});

/** The names of the steps `page` sent. */
const names = (page) => page.sent.map((step) => step.element.name);
const contexts = (page) => page.sent.map((step) => step.element.context);
const el = (tag, options) => new FakeElement(tag, options);
const tick = () => new Promise((resolve) => setTimeout(resolve, 5));

/** A filter as Flipkart draws it: a label around a checkbox and its text. */
function filter() {
  const label = el('label', { text: '4★ & above' });
  const box = el('input', { parent: label, attrs: { type: 'checkbox' }, props: { labels: [label], value: 'on' } });
  label.control = box;
  const caption = el('div', { parent: label, text: '4★ & above' });
  return { label, box, caption };
}

test('a label click the page cancels is a step of its own, told as its control\'s', async () => {
  const page = loadPage();
  const { caption } = filter();
  const event = { defaultPrevented: false };
  page.fire('click', caption, event);
  assert.deepEqual(page.sent, []);
  await tick();
  assert.equal(page.sent.length, 1);
  assert.equal(page.sent[0].kind, 'click');
  assert.equal(page.sent[0].element.role, 'checkbox');
  assert.equal(page.sent[0].element.name, '4★ & above');
});

test('a label click and the click it passes on are one step', async () => {
  const page = loadPage();
  const { caption, box } = filter();
  page.fire('click', caption);
  page.fire('click', box);
  page.fire('change', box);
  await tick();
  assert.equal(page.sent.length, 1);
  assert.equal(page.sent[0].element.name, '4★ & above');
});

test('a cancelled label click is sent before the page change it made, and as the page goes away', async () => {
  const page = loadPage({ navigation: Object.assign(eventTarget(), { currentEntry: { key: 'k', index: 1 } }) });
  const { caption } = filter();
  page.fire('click', caption, { defaultPrevented: true });
  page.context.navigation.dispatch('currententrychange', { isTrusted: true, navigationType: 'push', from: { index: 0 } });
  await tick();
  assert.deepEqual(page.sent.map((m) => m.stepcast), ['step', 'page']);
  page.fire('click', filter().caption, { defaultPrevented: true });
  page.window.dispatch('pagehide', { isTrusted: true });
  assert.equal(page.sent.filter((m) => m.stepcast === 'step').length, 2);
});

test('a label click on a disabled control or a text field is no step', async () => {
  const page = loadPage();
  const { caption, box } = filter();
  box.disabled = true;
  page.fire('click', caption);
  const label = el('label', { text: 'Email' });
  label.control = el('input', { attrs: { type: 'email' }, props: { labels: [label], value: 'me@example.com' } });
  page.fire('click', label);
  await tick();
  assert.deepEqual(page.sent, []);
});

test('an image link is named by its image, a large card too', () => {
  const page = loadPage();
  const link = el('a', { attrs: { href: '/p' } });
  el('img', { parent: link, attrs: { alt: 'Sony WH-CH520 headphones' } });
  page.fire('click', link);
  const card = el('a', { attrs: { href: '/p' }, text: 'x'.repeat(2000) });
  el('img', { parent: card, attrs: { alt: 'boAt Rockerz' } });
  page.fire('click', card);
  assert.deepEqual(names(page), ['Sony WH-CH520 headphones', 'boAt Rockerz']);
});

test('an icon button is named by its svg title or aria-label, clicked on the icon or the button', () => {
  const page = loadPage();
  const button = el('button', { attrs: { type: 'button' } });
  const svg = el('svg', { parent: button });
  el('title', { parent: svg, text: 'Add to wishlist' });
  page.fire('click', el('path', { parent: svg }));
  const labelled = el('button', { attrs: { type: 'button' } });
  el('svg', { parent: labelled, attrs: { 'aria-label': 'Close' } });
  page.fire('click', labelled);
  const bare = el('div');
  const loose = el('svg', { parent: bare });
  el('title', { parent: loose, text: 'Share' });
  page.fire('click', el('path', { parent: loose }));
  assert.deepEqual(names(page), ['Add to wishlist', 'Close', 'Share']);
});

test('an unnamed control has no name, and says where it is in its context', () => {
  const page = loadPage();
  const search = el('form', { attrs: { action: '/search' } });
  el('input', { parent: search, attrs: { type: 'text', name: 'q' } });
  page.fire('click', el('button', { parent: search }));
  const checkout = el('form', { attrs: { 'aria-label': 'Checkout', name: 'aspnetForm' } });
  page.fire('click', el('button', { parent: checkout }));
  page.fire('click', el('button', { parent: el('form', { attrs: { name: 'aspnetForm', id: 'aspnetForm' } }) }));
  const nav = el('nav', { attrs: { 'aria-label': 'Main' } });
  page.fire('click', el('button', { parent: nav, attrs: { type: 'button' } }));
  page.fire('click', el('a', { parent: el('footer'), attrs: { href: '/' } }));
  assert.deepEqual(names(page), ['', '', '', '', '']);
  assert.deepEqual(contexts(page), ['in search form', 'in Checkout form', '', 'in Main navigation', 'in footer']);
});

test('text of an element one cannot act on is never its name, however short', () => {
  const page = loadPage();
  // A sent chat message, a recovery word, a password shown, a code joined from
  // one box per character, a mirror restyled or cut short, a card preview.
  const texts = ['my pin is tiger lily', 'abandon', 'Tr0ub4dor&3', '492817', 'HUNTER2', 'correct hors…', 'Price -- Low to High'];
  for (const text of texts) page.fire('click', el('div', { text }));
  const card = el('div', { text: 'Secret plan' });
  el('h3', { parent: card, text: 'Secret plan' });
  page.context.getComputedStyle = () => ({ cursor: 'pointer', getPropertyValue: () => '' });
  page.fire('click', el('span', { parent: card, text: 'Secret plan' }));
  assert.deepEqual(names(page), Array(texts.length + 1).fill(''));
});

/** An element whose own text nodes are `own`, holding its fake children too. */
function withOwnText(element, own) {
  Object.defineProperty(element, 'childNodes', { get: () => [{ nodeType: 3, textContent: own }, ...element.children] });
  return element;
}

test('a label or button that holds a field is named by its own words, none of what is in its elements', () => {
  const page = loadPage();
  // An autosize textarea's mirror inside the label, and a rich editor's preview.
  const label = withOwnText(el('label', { text: 'Note typed secret' }), 'Note');
  const area = el('textarea', { parent: label, text: 'typed secret', props: { value: 'typed secret', labels: [label] } });
  el('div', { parent: label, text: 'typed secret' });
  label.control = area;
  page.fire('change', area);
  const chip = withOwnText(el('div', { attrs: { onclick: '' }, text: 'Draft typed secret' }), 'Draft');
  el('div', { parent: chip, attrs: { contenteditable: 'true' }, text: 'typed secret' });
  el('div', { parent: chip, text: 'typed secret' });
  page.fire('click', chip);
  assert.deepEqual(names(page), ['Note', 'Draft']);
});

test('text beside a checkbox with no label of its own is not its name', () => {
  const page = loadPage();
  const box = el('input', { attrs: { type: 'checkbox' }, props: { nextElementSibling: el('span', { text: 'typed secret' }) } });
  page.fire('click', box);
  assert.deepEqual(names(page), ['']);
});

test('an image names a link to a page by an alt of several words, and nothing else', () => {
  const page = loadPage();
  const image = (tag, attrs, alt) => {
    const holder = el(tag, { attrs });
    el('img', { parent: holder, attrs: { alt } });
    page.fire('click', holder);
  };
  image('a', { href: '/p' }, 'Sony WH-CH520 headphones');
  // An unshaped secret, a button's or a script's picture, and alts that say nothing.
  image('a', { href: '/p' }, 'Tr0ub4dor&3');
  image('a', { href: '/p' }, 'recovery phrase abandon ability');
  image('a', { href: '#' }, 'typed secret words');
  image('button', { type: 'button' }, 'typed secret words');
  for (const junk of ['true', 'false', 'image unavailable', 'placeholder', '']) image('a', { href: '/p' }, junk);
  page.fire('click', el('img', { attrs: { alt: 'true' } }));
  assert.deepEqual(names(page), ['Sony WH-CH520 headphones', ...Array(10).fill('')]);
});

test('pictures are never joined, and a duration badge does not name a video link', () => {
  const page = loadPage();
  const link = el('a', { attrs: { href: '/watch' } });
  el('img', { parent: link, attrs: { alt: 'true' } });
  el('img', { parent: link, attrs: { alt: 'Lofi beats to study' } });
  el('img', { parent: link, attrs: { alt: 'Channel avatar picture' } });
  el('div', { parent: link, attrs: { 'aria-label': '3 hours, 57 seconds' } });
  page.fire('click', link);
  assert.deepEqual(names(page), ['Lofi beats to study']);
});

test('an icon button is named by its svg title or aria-label, clicked on the icon or the button', () => {
  const page = loadPage();
  const button = el('button', { attrs: { type: 'button' } });
  const svg = el('svg', { parent: button });
  el('title', { parent: svg, text: 'Add to wishlist' });
  page.fire('click', el('path', { parent: svg }));
  const labelled = el('button', { attrs: { type: 'button' } });
  el('svg', { parent: labelled, attrs: { 'aria-label': 'Close' } });
  page.fire('click', labelled);
  const bare = el('svg', { parent: el('div') });
  el('title', { parent: bare, text: 'Share' });
  page.fire('click', el('path', { parent: bare }));
  assert.deepEqual(names(page), ['Add to wishlist', 'Close', 'Share']);
});

test('a container is not named from what is in it', () => {
  const page = loadPage();
  const box = el('div', { attrs: { onclick: '' } });
  el('svg', { parent: box, attrs: { 'aria-label': 'Visa logo' } });
  el('button', { parent: box, text: 'Delete account' });
  page.fire('click', box);
  const header = el('div', { attrs: { onclick: '' }, text: 'Explore Plus Login Become a Seller More Cart '.repeat(3) });
  el('a', { parent: header, attrs: { href: '/login' }, text: 'Login' });
  page.fire('click', header);
  assert.deepEqual(names(page), ['', '']);
});

test('a card link is named by its heading', () => {
  const page = loadPage();
  const link = el('a', { attrs: { href: '/p' }, text: 'Rating 4.3 and more than a name holds '.repeat(4) });
  el('h3', { parent: link, text: 'Keychron K2' });
  page.fire('click', link);
  assert.deepEqual(names(page), ['Keychron K2']);
});

test('a submit a label handler made before it cancelled the click is listed after the click', async () => {
  const page = loadPage();
  const { caption } = filter();
  const form = el('form', { attrs: { 'aria-label': 'Filters' } });
  const event = { defaultPrevented: false };
  page.fire('click', caption, event);
  // As form.requestSubmit() does: a trusted submit, before preventDefault().
  page.fire('submit', form);
  event.defaultPrevented = true;
  await tick();
  assert.deepEqual(page.sent.map((step) => step.kind), ['click', 'submit']);
});

test('a label click on a checkbox a fieldset disables is no step', async () => {
  const page = loadPage();
  const { caption, box } = filter();
  box.matches = (selector) => selector === ':disabled';
  page.fire('click', caption);
  await tick();
  assert.deepEqual(page.sent, []);
});

test('the options of a select neither name its label nor make it too large to be named', () => {
  const page = loadPage();
  const label = el('label', {
    text: 'x'.repeat(2000),
    props: {
      get childNodes() {
        return [{ nodeType: 3, textContent: 'Country' }, this.children[0]];
      },
    },
  });
  const select = el('select', { parent: label, text: 'India', props: { labels: [label], selectedOptions: [{ label: 'India' }] } });
  label.control = select;
  page.fire('change', select);
  assert.deepEqual(names(page), ['Country']);
});

test('a click on blank space is no step, unless the page changed with it', async () => {
  const watchers = [];
  const page = loadPage();
  page.context.MutationObserver = class {
    constructor(changed) {
      this.changed = changed;
    }
    observe() {
      watchers.push(this);
    }
    takeRecords() {
      return [];
    }
    disconnect() {}
  };
  const body = el('body');
  page.context.document.body = body;
  page.fire('click', body);
  await tick();
  assert.deepEqual(page.sent, []);
  page.fire('click', body);
  watchers.at(-1).changed();
  await tick();
  assert.equal(page.sent.length, 1);
});


test('a label around a field keeps its caption, never what mirrors the field', () => {
  const page = loadPage();
  const labelled = (...children) => {
    const label = withOwnText(el('label', { text: 'Email typed secret' }), '');
    for (const [tag, options] of children) el(tag, { parent: label, ...options });
    const input = label.querySelector('input') ?? label.querySelector('textarea');
    input.labels = [label];
    page.fire('change', input);
  };
  const input = ['input', { attrs: { type: 'text' }, props: { value: 'typed secret' } }];
  const mirror = ['span', { text: 'typed secret' }];
  labelled(['span', { text: 'Email' }], input, mirror);
  labelled(input, mirror);
  labelled(['span', { text: 'typed secret', props: { checkVisibility: () => false } }], input);
  assert.deepEqual(names(page), ['Email', '', '']);
});

test('a checkbox keeps the name of a long label that has a link in it', () => {
  const page = loadPage();
  const label = el('label', { text: 'I agree to the terms of service and to the privacy policy of the company and its partners' });
  el('a', { parent: label, attrs: { href: '/terms' }, text: 'terms of service' });
  const box = el('input', { attrs: { type: 'checkbox' }, props: { labels: [label] } });
  page.fire('click', box);
  assert.match(names(page)[0], /^I agree to the terms/);
});

/** A page whose document holds `fields`, as a scan for typed values finds them, and one of them typed `value` into. */
function typedPage(value, { type = 'text', tag = 'input' } = {}) {
  const page = loadPage();
  const field = el(tag, { attrs: { type }, props: { value } });
  const fields = [field];
  page.context.document.querySelectorAll = (selector) => (selector.includes('password') ? fields.filter((one) => one.type === 'password') : fields);
  // Arming looks at the fields there are.
  page.inject();
  return { page, field, fields };
}

/** The name and context of a click on an element that `make` builds to repeat what was typed. */
function clicked(page, make) {
  page.fire('click', make());
  const { name, context } = page.sent.at(-1).element;
  return `${name}|${context}`;
}

test('nothing a step says about an element repeats a secret, however the page split or restyled it', () => {
  const { page } = typedPage('violet harbor 4821', { type: 'password' });
  const button = (options) => el('button', { ...options, attrs: { type: 'button', ...options.attrs } });
  const echoes = [
    () => button({ text: 'Copy violet harbor 4821' }),
    () => button({ text: 'VIOLET  Harbor' }),
    // Cut short, split in boxes, and its digits alone.
    () => button({ text: 'viol…' }),
    () => button({ text: '4 8\n2 1' }),
    () => button({ text: 'Card ending 821' }),
    () => button({ attrs: { 'aria-label': 'violet harbor' } }),
    () => button({ attrs: { title: 'violet harbor' } }),
    () => el('a', { attrs: { href: '/p', title: 'Open violet harbor' } }),
    () => el('div', { attrs: { title: 'violet harbor' } }),
  ];
  for (const make of echoes) assert.equal(clicked(page, make), '|');
  assert.equal(clicked(page, () => button({ text: 'Save' })), 'Save|');
});

test('where an element is is blanked too, and so is a placeholder, a test id and an id', () => {
  const { page } = typedPage('hunter2pass', { type: 'password' });
  const nav = el('nav', { attrs: { 'aria-label': 'hunter2pass' } });
  const button = el('button', { parent: nav, attrs: { type: 'button', placeholder: 'hunter', id: 'row-hunter2pass', 'data-testid': 'hunter2pass' } });
  page.fire('click', button);
  const { name, context, placeholder, id, testid } = page.sent[0].element;
  assert.deepEqual([name, context, placeholder, id, testid], ['', '', '', '', '']);
});

test('a field since cleared still counts, typed or written by a password manager', () => {
  const { page, field } = typedPage('', { type: 'password' });
  for (const value of ['s', 'sec', 'secret plan', '']) {
    field.value = value;
    page.fire('input', field, { trusted: value !== 'sec' });
  }
  assert.equal(clicked(page, () => el('button', { text: 'Send secret plan' })), '|');
});

test('the boxes of a code typed a character each stand for one value', () => {
  const { page, fields } = typedPage('');
  const boxes = ['4', '8', '2', '1'].map((value) => el('input', { attrs: { type: 'text', maxlength: '1' }, props: { value } }));
  fields.splice(0, 1, ...boxes);
  page.inject();
  assert.equal(clicked(page, () => el('button', { text: 'Code 4821' })), '|');
});

test('what is typed in an editor is kept out, though the message was sent and the editor cleared', () => {
  const page = loadPage();
  const editor = el('div', { attrs: { contenteditable: 'true', 'aria-label': 'Recovery phrase' }, props: { isContentEditable: true } });
  editor.textContent = 'meet at the harbor';
  page.fire('input', editor);
  page.fire('keydown', editor, { key: 'Enter' });
  editor.textContent = '';
  page.fire('click', el('button', { text: 'meet at the harbor' }));
  assert.equal(page.sent.at(-1).element.name, '');
});

test('an input step says what its field was called before anything was typed', () => {
  const page = loadPage();
  const label = el('label', { text: 'Email' });
  const field = el('input', { attrs: { type: 'email' }, props: { labels: [label], value: '' } });
  page.fire('focusin', field);
  page.fire('input', field);
  // The page copies the typing into the caption, and the value shares a part with the caption.
  field.value = 'mail@example.com';
  label.innerText = 'mail@example.com';
  page.fire('input', field);
  page.fire('change', field);
  assert.equal(page.sent.at(-1).element.name, 'Email');
});

test('aria-label comes before aria-labelledby, as secret detection reads them', () => {
  const page = loadPage();
  const button = el('button', { attrs: { 'aria-label': 'Copy', 'aria-labelledby': 'preview' } });
  button.getRootNode = () => ({ getElementById: () => el('div', { text: 'other words' }) });
  page.fire('click', button);
  assert.deepEqual(names(page), ['Copy']);
});

test('a context says its kind once, and keeps it however long the name is', () => {
  const page = loadPage();
  const inside = (tag, attrs) => el('button', { parent: el(tag, { attrs }), attrs: { type: 'button' } });
  page.fire('click', inside('nav', { 'aria-label': 'Main navigation' }));
  page.fire('click', inside('div', { role: 'dialog', 'aria-label': 'Share Dialog' }));
  page.fire('click', inside('nav', { 'aria-label': 'word '.repeat(40) }));
  const [first, second, third] = contexts(page);
  assert.equal(first, 'in Main navigation');
  assert.equal(second, 'in Share Dialog');
  assert.match(third, /^in word .*… navigation$/);
  assert.ok(third.length <= 84);
});

test('a thumbnail link is not named by the length on its badge', () => {
  const page = loadPage();
  const link = el('a', { attrs: { href: '/watch' }, text: '3:46' });
  el('img', { parent: link, attrs: { alt: '' } });
  el('div', { parent: link, attrs: { role: 'img', 'aria-label': '3 minutes, 46 seconds' } });
  page.fire('click', link);
  assert.deepEqual(names(page), ['']);
});

test('a blank click waits for a late change, and holds up nothing meanwhile', () => {
  const page = loadPage();
  let observed;
  page.context.MutationObserver = class {
    constructor(changed) {
      observed = changed;
    }
    observe() {}
    takeRecords() {
      return [];
    }
    disconnect() {}
  };
  const body = el('body');
  page.context.document.body = body;
  page.fire('click', body);
  assert.deepEqual(page.sent, []);
  // A render after a request.
  observed();
  assert.equal(page.sent.length, 1);
});

/** The name of a button that says `text`, on a page where a field made with `options` holds `value`. */
function said(value, text, { attrs = { type: 'text' } } = {}) {
  const { page, fields } = typedPage('');
  fields.splice(0, 1, el(attrs.type === 'textarea' ? 'textarea' : 'input', { attrs, props: { value } }));
  page.inject();
  return clicked(page, () => el('button', { text })).split('|')[0];
}

test('a value its own input step shows is not looked for: names that hold it are kept', () => {
  for (const [value, text] of [
    ['headphones', 'Sony WH-1000XM5 Wireless Headphones'],
    ['boat', 'boAt Airdopes 141'],
    ['the launch date moved to friday', 'the launch date moved to friday'],
    ['violet harbor', 'Open violet-harbor'],
  ]) {
    assert.equal(said(value, text), text);
    assert.equal(said(value, text, { attrs: { type: 'search', name: 'q' } }), text);
  }
});

test('a name field is looked for by each of its words', () => {
  for (const attrs of [{ type: 'text', autocomplete: 'name' }, { type: 'text', autocomplete: 'given-name' }, { type: 'text', name: 'full_name' }]) {
    assert.equal(said('Priya Sharma', 'Hi, Priya', { attrs }), '', JSON.stringify(attrs));
    assert.equal(said('Priya Sharma', 'Sharma, Priya', { attrs }), '');
    assert.equal(said('Priya Sharma', 'Priyanka shoes', { attrs }), 'Priyanka shoes');
  }
});

test('an email address is looked for by its local part and its squashed form, a phone number by its digits', () => {
  const email = { type: 'email' };
  assert.equal(said('priya.s@example.com', 'Account of priya.s', { attrs: email }), '');
  assert.equal(said('priyasharma@example.com', 'priyasharma-example-com', { attrs: email }), '');
  assert.equal(said('priya@example.com', 'Email preferences', { attrs: email }), 'Email preferences');
  // Typed in a field of another kind, it is hidden by its shape.
  assert.equal(said('priya@example.com', 'Signed in as priya'), '');
  assert.equal(said('98765 43210', 'Call +91 98765-43210', { attrs: { type: 'tel' } }), '');
  assert.equal(said('98765 43210', 'Sale 2026', { attrs: { type: 'tel' } }), 'Sale 2026');
});

test("a sign-in form's own words are not the password that holds them", () => {
  const password = { type: 'password' };
  for (const [value, text] of [
    ['Passw0rd!x9', 'Forgot password?'],
    ['Passw0rd!x9', 'Show password'],
    ['mylogin2024', 'Log in'],
    ['password', 'Show password'],
    ['sunshine@123', 'Sunday offers'],
    ['google-fan-77', 'Continue with Google'],
  ]) {
    assert.equal(said(value, text, { attrs: password }), text, `${value} ${text}`);
  }
  assert.equal(said('password123', 'Copy password123', { attrs: password }), '');
  assert.equal(said('correct horse battery', 'correct hor…', { attrs: password }), '');
  assert.equal(said('violet harbor', 'harbor', { attrs: password }), '');
  assert.equal(said('mylogin2024', 'Year 2024', { attrs: password }), '');
});

test('a field that leaves the page is let go of, and what it held still counts', () => {
  const { page, fields } = typedPage('');
  const field = el('input', { attrs: { type: 'password' }, props: { value: 'violet harbor' } });
  fields.splice(0, 1, field);
  page.inject();
  field.isConnected = false;
  fields.splice(0, 1);
  assert.equal(clicked(page, () => el('button', { text: 'violet harbor' })), '|');
  assert.equal(clicked(page, () => el('button', { text: 'violet harbor' })), '|');
});

test('hidden values are handed to the worker as the page goes, and taken from it on the next', async () => {
  const { page } = typedPage('violet harbor', { type: 'password' });
  page.window.dispatch('pagehide', { isTrusted: true });
  const carried = page.sent.find((message) => message.stepcast === 'typed');
  assert.deepEqual(JSON.parse(JSON.stringify(carried.values)), [['secret', 'violet harbor']]);
  const next = loadPage({ performance: { timeOrigin: 1, getEntriesByType: () => [] } });
  next.runtime.reply = { recording: true, typed: carried.values };
  await tick();
  assert.equal(clicked(next, () => el('button', { text: 'Continue as violet harbor' })), '|');
});

test('a value shaped like a secret is one, wherever it is typed', () => {
  for (const [value, text] of [
    ['4111 1111 1111 1111', 'Card 1111'],
    ['ghp_abcdefghijklmnopqrstuvwxyz012345', 'ghp_abcdef'],
  ]) {
    const { page } = typedPage(value);
    assert.equal(clicked(page, () => el('button', { text })), '|', value);
  }
});

test('a password, a one-time code and a card field are secret fields', () => {
  for (const attrs of [{ type: 'text', autocomplete: 'one-time-code' }, { type: 'text', autocomplete: 'cc-number' }, { type: 'text', name: 'otp' }]) {
    const { page, fields } = typedPage('');
    fields.splice(0, 1, el('input', { attrs, props: { value: '918273' } }));
    page.inject();
    assert.equal(clicked(page, () => el('button', { text: 'Ends 273' })), '|', JSON.stringify(attrs));
  }
});

test('what a field held before it was cut back or replaced still counts', () => {
  const { page, field } = typedPage('', { type: 'password' });
  for (const value of ['violet', 'violet harbor', 'violet', 'x']) {
    field.value = value;
    page.fire('input', field);
  }
  assert.equal(clicked(page, () => el('button', { text: 'Send violet harbor' })), '|');
});
