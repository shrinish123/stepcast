// templates/inspect.js, the replay's element inspector: the selectors it
// builds are unique and never hold a masked value, the Playwright locator
// likewise, the pinned node is found again when the replay seeks, the step's
// recorded style is compared with the replay's, and the notice about
// missing stylesheets and fonts only shows when one could apply. Run in a
// node:vm context on a small fake DOM.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../../templates/inspect.js', import.meta.url), 'utf8');
const part = SOURCE.slice(SOURCE.indexOf('// <inspect-helpers>'), SOURCE.indexOf('// </inspect-helpers>'));
const helpers = {};
vm.runInNewContext(
  `${part}; Object.assign(out, { isMasked, selectorFor, xpathFor, locatorFor, accessibleName, roleOf, focusState, refind, recordedStep, compareStyles, missingFor, cleanHtml, KEY_PROPERTIES });`,
  { out: helpers, String, Number, Array, Object, Math, Set, Map, JSON },
);
const { isMasked, selectorFor, xpathFor, locatorFor, accessibleName, roleOf, focusState, refind, recordedStep, compareStyles, missingFor, cleanHtml, KEY_PROPERTIES } = helpers;

/** A small DOM: elements with attributes, children and text. */
class El {
  constructor(tag, attrs = {}, children = []) {
    this.nodeType = 1;
    this.localName = tag;
    this.tagName = tag.toUpperCase();
    this.attrs = new Map(Object.entries(attrs));
    this.parentElement = null;
    this.childNodes = [];
    for (const child of children) this.append(child);
    this.isConnected = true;
  }
  append(child) {
    if (typeof child === 'string') {
      this.childNodes.push({ nodeType: 3, textContent: child });
      return;
    }
    child.parentElement = this;
    this.childNodes.push(child);
  }
  get children() {
    return this.childNodes.filter((c) => c.nodeType === 1);
  }
  get previousElementSibling() {
    const siblings = this.parentElement?.children ?? [];
    return siblings[siblings.indexOf(this) - 1] ?? null;
  }
  get textContent() {
    return this.childNodes.map((c) => c.textContent).join('');
  }
  get attributes() {
    return Array.from(this.attrs, ([name, value]) => ({ name, value }));
  }
  getAttribute(name) {
    return this.attrs.has(name) ? this.attrs.get(name) : null;
  }
  hasAttribute(name) {
    return this.attrs.has(name);
  }
  closest(selector) {
    for (let node = this; node; node = node.parentElement) {
      if (matchesCompound(node, selector)) return node;
    }
    return null;
  }
  *all() {
    for (const child of this.children) {
      yield child;
      yield* child.all();
    }
  }
}

/** One compound selector of the kinds inspect.js writes: tag, #id, .class, [a="v"], :nth-of-type(n). */
function matchesCompound(el, compound) {
  const parts = compound.match(/^[a-z][a-z0-9-]*|#(?:\\.|[^.#[:\s])+|\.(?:\\.|[^.#[:\s])+|\[[^\]]+\]|:nth-of-type\(\d+\)/g) ?? [];
  if (parts.join('') !== compound) throw new Error(`the fake DOM cannot read ${compound}`);
  const unescape = (text) => text.replace(/\\(.)/g, '$1');
  return parts.every((p) => {
    if (p.startsWith('#')) return el.getAttribute('id') === unescape(p.slice(1));
    if (p.startsWith('.')) return String(el.getAttribute('class') ?? '').split(/\s+/).includes(unescape(p.slice(1)));
    if (p.startsWith('[')) {
      const [, name, value] = /^\[([\w-]+)(?:="((?:\\.|[^"])*)")?\]$/.exec(p);
      return value === undefined ? el.hasAttribute(name) : el.getAttribute(name) === value.replace(/\\(.)/g, '$1');
    }
    if (p.startsWith(':nth-of-type')) {
      const n = Number(/\d+/.exec(p)[0]);
      const same = (el.parentElement?.children ?? [el]).filter((s) => s.tagName === el.tagName);
      return same.indexOf(el) === n - 1;
    }
    return el.localName === p;
  });
}

/** Whether `el` matches a selector of compounds joined by ' > ' or ' '. */
function matches(el, selector) {
  const tokens = selector.trim().split(/\s*(>)\s*|\s+/).filter((t) => t !== undefined && t !== '');
  const step = (node, i) => {
    if (!node || !matchesCompound(node, tokens[i])) return false;
    if (i === 0) return true;
    if (tokens[i - 1] === '>') return step(node.parentElement, i - 2);
    for (let up = node.parentElement; up; up = up.parentElement) {
      if (step(up, i - 1)) return true;
    }
    return false;
  };
  return step(el, tokens.length - 1);
}

function page(body) {
  const html = new El('html', {}, [new El('head'), body]);
  const count = (selector) => [...html.all()].filter((el) => matches(el, selector)).length;
  const find = (selector) => [...html.all()].filter((el) => matches(el, selector));
  return { html, count, find };
}

test('the selector is short when the element has a name of its own, and unique', () => {
  const pay = new El('button', { 'data-testid': 'pay', class: 'btn primary' }, ['Pay']);
  const byId = new El('input', { id: 'email', name: 'email' });
  const { count, find } = page(new El('body', {}, [new El('form', {}, [byId, pay]), new El('button', { class: 'btn' }, ['Back'])]));
  assert.equal(selectorFor(byId, count), '#email');
  assert.equal(selectorFor(pay, count), '[data-testid="pay"]');
  assert.deepEqual(find(selectorFor(pay, count)), [pay]);
});

test('an element without a name gets a structural path that matches it alone', () => {
  const cells = [1, 2, 3].map((n) => new El('td', {}, [`cell ${n}`]));
  const rows = [new El('tr', {}, cells), new El('tr', {}, [new El('td'), new El('td'), new El('td')])];
  const table = new El('table', { id: 'orders' }, [new El('tbody', {}, rows)]);
  const { count, find } = page(new El('body', {}, [new El('div', {}, [table]), new El('table', {}, [new El('tbody', {}, [new El('tr', {}, [new El('td'), new El('td')])])])]));
  for (const el of [cells[1], rows[1].children[2], table]) {
    const selector = selectorFor(el, count);
    assert.deepEqual(find(selector), [el], selector);
  }
  assert.match(selectorFor(cells[1], count), /^#orders /, 'anchored on the nearest unique ancestor');
});

test('every element of a page gets a selector that finds it and only it', () => {
  // Repeated cards with the same classes: the classes alone never single one out.
  const cards = Array.from({ length: 6 }, (_, i) => new El('div', { class: 'card' }, [new El('h2', { class: 'title' }, [`Item ${i}`]), new El('a', { href: '/buy' }, ['Buy'])]));
  const { html, count, find } = page(new El('body', {}, [new El('main', {}, [new El('section', {}, cards.slice(0, 3)), new El('section', {}, cards.slice(3))])]));
  for (const el of html.all()) {
    const selector = selectorFor(el, count);
    assert.deepEqual(find(selector), [el], `${el.localName}: ${selector}`);
  }
});

test('a selector never holds a masked value, and falls back to the structure', () => {
  const values = ['****', '[redacted]', 'user-[redacted]', 'tok_*****'];
  const secretId = new El('input', { id: '****', name: '[redacted]', placeholder: 'tok_*****', class: 'field' });
  const secretTestid = new El('span', { 'data-testid': 'user-[redacted]', class: '**** name' }, ['****']);
  // Inside an area the page marked, even plain-looking values are not used.
  const marked = new El('div', { 'data-stepcast-mask': '' }, [new El('p', { id: 'sam@example.test', class: 'email' }, ['***************'])]);
  const { count, find } = page(new El('body', {}, [new El('form', {}, [secretId, new El('input', { class: 'field' })]), secretTestid, marked]));
  for (const el of [secretId, secretTestid, marked.children[0]]) {
    const selector = selectorFor(el, count);
    for (const value of [...values, 'sam@example.test', 'email']) {
      assert.ok(!selector.includes(value) && !selector.includes(value.replace(/[[\]*@.]/g, (c) => `\\${c}`)), `${selector} holds ${value}`);
    }
    assert.deepEqual(find(selector), [el], selector);
    const locator = locatorFor(el, selector, { sameName: Object.assign(() => 1, { testid: () => 1 }), sameText: () => 1 });
    for (const value of [...values, 'sam@example.test']) {
      assert.ok(!locator.includes(value), `${locator} holds ${value}`);
    }
    assert.ok(!/\*\*/.test(xpathFor(el)), 'the XPath is structure only');
  }
  assert.ok(isMasked('***') && isMasked('a [redacted] b') && !isMasked('a * b') && !isMasked('5 * 3'));
});

test('the Playwright locator prefers a test id, then role and name, then text, else CSS', () => {
  const button = new El('button', { 'data-testid': 'pay' }, ['Pay now']);
  const any = Object.assign(() => 1, { testid: () => 1 });
  assert.equal(locatorFor(button, '[data-testid="pay"]', { sameName: any, sameText: () => 1 }), "page.getByTestId('pay')");
  const link = new El('a', { href: '/help' }, ['Help']);
  assert.equal(locatorFor(link, 'a', { sameName: any, sameText: () => 1 }), "page.getByRole('link', { name: 'Help', exact: true })");
  const twice = Object.assign(() => 2, { testid: () => 2 });
  const span = new El('span', {}, ['Total']);
  assert.equal(locatorFor(span, 'span', { sameName: twice, sameText: () => 1 }), "page.getByText('Total', { exact: true })");
  assert.equal(locatorFor(span, 'main > span', { sameName: twice, sameText: () => 2 }), "page.locator('main > span')");
});

test('accessibility basics: role, name, focusable and disabled', () => {
  const input = new El('input', { id: 'q', type: 'search' });
  const label = new El('label', { for: 'q' }, ['Search orders']);
  const body = new El('body', {}, [label, input]);
  const doc = { getElementById: () => null, querySelectorAll: (s) => (s === 'label' ? [label] : []) };
  for (const el of [input, label, body]) el.ownerDocument = doc;
  assert.equal(roleOf(input), 'searchbox');
  assert.equal(accessibleName(input), 'Search orders');
  assert.deepEqual({ ...focusState(input) }, { focusable: true, disabled: false });
  const off = new El('button', { disabled: '' }, ['Save']);
  off.ownerDocument = doc;
  assert.deepEqual({ ...focusState(off) }, { focusable: false, disabled: true });
  assert.equal(roleOf(new El('div', { role: 'tab' })), 'tab');
  assert.equal(focusState(new El('div', { tabindex: '0' })).focusable, true);
});

test('following the replay: the pinned node is found again at each moment, or is gone', () => {
  const node = new El('li', {}, ['Item']);
  const rebuilt = new El('li', {}, ['Item']);
  // rrweb's mirror maps ids to the nodes of the page shown now; a seek rebuilds them.
  const nodes = new Map([[42, node]]);
  const mirror = { getNode: (id) => nodes.get(id) ?? null };
  assert.equal(refind(mirror, 42), node);
  nodes.set(42, rebuilt);
  assert.equal(refind(mirror, 42), rebuilt, 'the same id, after a seek rebuilt the page');
  rebuilt.isConnected = false;
  assert.equal(refind(mirror, 42), null, 'taken out of the page');
  nodes.delete(42);
  assert.equal(refind(mirror, 42), null, 'not on the page at this moment');
  assert.equal(refind(mirror, 0), null);
});

test('a step’s recorded style is matched by node and moment, and differences are marked', () => {
  const styles = [
    { at: 1000, step: 1, replayId: 7, style: { color: 'rgb(0, 0, 0)' } },
    { at: 9000, step: 4, replayId: 7, style: { color: 'rgb(255, 0, 0)', 'font-size': '14px' } },
    { at: 9100, step: 5, replayId: 8, style: {} },
  ];
  assert.equal(recordedStep(styles, 7, 8500).step, 4);
  assert.equal(recordedStep(styles, 7, 1200).step, 1);
  assert.equal(recordedStep(styles, 7, 5000), null, 'no step on this node near this moment');
  const computed = { color: 'rgb(255,0,0)', 'font-size': '16px' };
  const rows = compareStyles(styles[1].style, (p) => computed[p]);
  assert.deepEqual(JSON.parse(JSON.stringify(rows.map(({ property, differs }) => [property, differs]))), [['font-size', true], ['color', false]]);
  // Sub-pixel rounding is not a difference; half a pixel more is.
  const lengths = compareStyles({ height: '31.5px', width: '100px' }, (p) => ({ height: '31px', width: '101px' })[p]);
  assert.deepEqual(JSON.parse(JSON.stringify(lengths.map(({ property, differs }) => [property, differs]))), [['width', true], ['height', false]]);
  assert.ok(KEY_PROPERTIES.includes('z-index') && KEY_PROPERTIES.includes('overflow'));
});

test('the styles notice names what is missing, and only what could apply', () => {
  const matches = (media) => media !== 'print';
  const missing = { sheets: [{ url: 'https://cdn.test/app.css', media: '' }, { url: 'https://cdn.test/print.css', media: 'print' }], fonts: ['Brand Sans'] };
  const found = missingFor(missing, '"Brand Sans", Arial, sans-serif', matches);
  assert.deepEqual(found.sheets.map((s) => s.url), ['https://cdn.test/app.css'], 'a print sheet cannot style the replay');
  assert.deepEqual([...found.fonts], ['Brand Sans']);
  assert.equal(found.fallback, 'Arial');
  // Text in another font: the lost one does not touch it.
  assert.deepEqual([...missingFor(missing, 'Georgia, "Brand Sans"', matches).fonts], []);
  // Nothing missing: nothing to say.
  const none = missingFor({ sheets: [], fonts: [] }, 'Arial', matches);
  assert.equal(none.sheets.length + none.fonts.length, 0);
});

test('the HTML copied names the page’s images, not the player’s blob: URLs', () => {
  assert.equal(cleanHtml('<img src="blob:null/1234#https://a.test/x.png">'), '<img src="https://a.test/x.png">');
});

test('class names a build tool made up are not used: they change with each build', () => {
  const header = new El('div', { class: 'prc-PageHeader-PageHeader-YLwBQ css-1x2y3z sc-bdVaJa' });
  const { count, find } = page(new El('body', {}, [new El('main', {}, [header, new El('div')])]));
  const selector = selectorFor(header, count);
  assert.ok(!/YLwBQ|css-1x2y3z|sc-bdVaJa/.test(selector), selector);
  assert.deepEqual(find(selector), [header]);
});
