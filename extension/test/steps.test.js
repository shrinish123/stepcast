// content/steps.js run in a node:vm context against a small fake DOM: just
// the elements, selectors and events the script uses.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../content/steps.js', import.meta.url), 'utf8');

/** Matches one compound selector such as `input:not([type])` or `[role=button]`. */
function matchesCompound(el, selector) {
  const [, tag, rest] = /^([a-z]*)(.*)$/i.exec(selector.trim());
  if (tag && el.tagName !== tag.toUpperCase()) return false;
  const parts = rest.match(/:not\(\[[^\]]+\]\)|\[[^\]]+\]/g) ?? [];
  if (parts.join('') !== rest) throw new Error(`the fake DOM does not support the selector ${selector}`);
  return parts.every((part) => {
    const [, name, value] = /\[([\w-]+)(?:=([^\]]+))?\]/.exec(part);
    const has = value === undefined ? el.hasAttribute(name) : el.getAttribute(name) === value;
    return part.startsWith(':not(') ? !has : has;
  });
}

class FakeElement {
  /**
   * @param {string} tag
   * @param {object} [options]
   * @param {Record<string, string>} [options.attrs]
   * @param {FakeElement} [options.parent]
   * @param {string} [options.text] innerText and textContent
   * @param {object} [options.props] other properties (type, value, labels, control, ...)
   */
  constructor(tag, { attrs = {}, parent = null, text = '', props = {} } = {}) {
    this.tagName = tag.toUpperCase();
    this.attrs = attrs;
    this.parentElement = parent;
    this.style = {};
    this.isContentEditable = false;
    this.innerText = text;
    this.textContent = text;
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
    return selector.split(',').some((compound) => matchesCompound(this, compound));
  }

  closest(selector) {
    for (let el = this; el; el = el.parentElement) if (el.matches(selector)) return el;
    return null;
  }

  getRootNode() {
    return { getElementById: () => null };
  }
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
    dispatch(type, event) {
      for (const { fn } of listeners.filter((entry) => entry.type === type)) fn(event);
    },
  };
}

function fakeRuntime(id = 'extension-id') {
  const runtime = {
    id,
    sent: [],
    sendMessage(message) {
      if (!runtime.id) throw new Error('Extension context invalidated.');
      runtime.sent.push(message);
      return Promise.resolve();
    },
  };
  return runtime;
}

/** Runs steps.js in a fresh page; returns the page and what it sent. */
function loadPage() {
  const document = { ...eventTarget(), visibilityState: 'visible' };
  const window = eventTarget();
  const page = {
    document,
    window,
    runtime: fakeRuntime(),
    context: null,
    /** Runs steps.js again in the same document, as an injection would. */
    inject() {
      vm.runInContext(SOURCE, page.context);
    },
    /** A user's (trusted) event on `target`, unless `trusted` is false. */
    fire(type, target, { trusted = true } = {}) {
      document.dispatch(type, { type, isTrusted: trusted, composedPath: () => [target] });
    },
    get sent() {
      return page.runtime.sent;
    },
  };
  page.context = vm.createContext({
    chrome: { runtime: page.runtime },
    document,
    window,
    location: { href: 'https://app.test/page' },
    Element: FakeElement,
    getComputedStyle: (el) => ({ getPropertyValue: (name) => el.style[name] ?? '' }),
    // The edit pause must not keep the test process alive.
    setTimeout: (fn, ms) => setTimeout(fn, ms).unref(),
    clearTimeout,
    AbortController,
    Date,
  });
  page.inject();
  return page;
}

test('a click on a button is a step named by its text', () => {
  const page = loadPage();
  const button = new FakeElement('button', { text: ' Create   project ', attrs: { 'data-testid': 'create' } });
  page.fire('click', new FakeElement('span', { parent: button, text: 'Create project' }));
  assert.equal(page.sent.length, 1);
  assert.equal(page.sent[0].kind, 'click');
  // Copied out of the page's realm, whose objects have another prototype.
  assert.deepEqual({ ...page.sent[0].element }, {
    tag: 'button', role: 'button', name: 'Create project', testid: 'create', id: '', inputType: 'submit', placeholder: '',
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
    (page) => page.window.dispatch('pagehide', {}),
  ]) {
    const page = loadPage();
    const box = editor('draft');
    page.fire('input', box);
    leave(page);
    assert.equal(page.sent.length, 1);
    assert.equal(page.sent[0].value, 'draft');
  }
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
