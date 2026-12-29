// content/replay-assets.js run in a node:vm context with fake page elements:
// what it asks the worker for, what it sends, and what it leaves alone.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../content/replay-assets.js', import.meta.url), 'utf8');
const BASE = 'https://app.test/page';

/** The fake document of the collector made last. */
let pageDocument = null;

/**
 * A fake element; `masked` makes closest() find a masked ancestor; `frame`
 * is the <iframe> its document is in; `computed` is its computed style, by
 * pseudo-element ('' for the element) and property.
 */
function element(tagName, { masked = false, frame = null, ...props } = {}) {
  const listeners = [];
  const doc = frame ? { defaultView: { frameElement: frame } } : pageDocument;
  return {
    nodeType: 1,
    tagName: tagName.toUpperCase(),
    closest: (selector) => (masked && selector.includes('data-stepcast-mask') ? {} : null),
    getRootNode: () => doc,
    ownerDocument: doc,
    getAttribute: () => null,
    addEventListener(type, fn, options) {
      listeners.push({ type, fn });
      options?.signal?.addEventListener('abort', () => listeners.splice(0));
    },
    fire(type) {
      for (const listener of listeners.filter((l) => l.type === type)) listener.fn();
    },
    ...props,
  };
}

/** Just enough of a constructed stylesheet: rules `selector { declarations }`, @font-face skipped. */
class FakeSheet {
  replaceSync(text) {
    this.cssRules = [...text.matchAll(/([^{}]+)\{([^}]*)\}/g)]
      .filter(([, selector]) => !selector.trim().startsWith('@'))
      .map(([, selector, body]) => ({ selectorText: selector.trim(), style: { cssText: body.trim() } }));
  }
}

/**
 * Loads the script and starts a collector. `answers` maps URL to what the
 * worker answers; `resources` are what resource timing lists (as images);
 * `fonts` the page's font faces; `matches` maps a selector to the elements
 * it matches.
 */
function collector({ answers = {}, resources = [], fonts = [], matches = {} } = {}) {
  const nodes = new Map();
  const emitted = [];
  const requests = [];
  const entries = resources.map((name) => ({ name, initiatorType: name.includes('xhr') ? 'xmlhttprequest' : 'img', responseStatus: 200 }));
  const fontListeners = [];
  pageDocument = {
    nodeType: 9,
    baseURI: BASE,
    defaultView: { frameElement: null },
    fonts: {
      forEach: (fn) => fonts.forEach(fn),
      addEventListener: (type, fn) => fontListeners.push(fn),
    },
    querySelectorAll: (selector) => matches[selector] ?? [],
  };
  const context = vm.createContext({
    document: pageDocument,
    getComputedStyle: (el, pseudo) => ({ getPropertyValue: (property) => el.computed?.[pseudo ?? '']?.[property] ?? '' }),
    location: { origin: 'https://app.test' },
    performance: {
      getEntriesByType: () => entries,
      getEntriesByName: (name) => entries.filter((entry) => entry.name === name),
    },
    PerformanceObserver: class {
      observe() {}
      disconnect() {}
    },
    CSSStyleSheet: FakeSheet,
    setTimeout,
    AbortController,
    URL,
    Promise,
  });
  vm.runInContext(SOURCE, context);
  const assets = context.__stepcastReplayAssets({
    mirror: { getNode: (id) => nodes.get(id) ?? null },
    emit: (event) => emitted.push(JSON.parse(JSON.stringify(event))),
    request: (url, kind) => {
      requests.push([url, kind]);
      return Promise.resolve(answers[url] ?? null);
    },
  });
  return { assets, nodes, emitted, requests, context, fontsDone: () => fontListeners.forEach((fn) => fn()) };
}

const settle = async () => {
  for (let i = 0; i < 4; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
};
const snapshot = (...children) => ({ type: 2, data: { node: { type: 0, id: 1, childNodes: children } }, timestamp: 1 });
const payloads = (emitted) => emitted.map((event) => [event.type, event.data.tag, event.data.payload]);
const loadedImage = (src, props = {}) => element('img', { complete: true, naturalWidth: 20, naturalHeight: 20, currentSrc: src, ...props });

test('a loaded image is read as rrweb wrote its URL and sent as an asset event', async () => {
  const c = collector({ answers: { 'https://app.test/b.png': { token: 1, size: 3 } } });
  c.nodes.set(2, loadedImage('https://app.test/b.png'));
  c.assets.scan(
    snapshot({
      type: 2,
      id: 2,
      tagName: 'img',
      attributes: { src: 'https://app.test/a.png', srcset: 'https://app.test/a.png 1x, https://app.test/b.png 2x' },
    }),
  );
  await settle();
  assert.deepEqual(c.requests, [['https://app.test/b.png', 'asset']]);
  assert.deepEqual(payloads(c.emitted), [[5, 'stepcast-asset', { url: 'https://app.test/b.png', type: '', token: 1 }]], 'the bytes stay in the worker');
});

test('an image waits until it loads; a tracking pixel and masked images, in frames too, are left alone', async () => {
  const c = collector({ answers: { 'https://app.test/late.png': { token: 1, size: 3 } } });
  const late = element('img', { complete: false, naturalWidth: 0, naturalHeight: 0, currentSrc: '' });
  c.nodes.set(2, late);
  c.nodes.set(3, element('img', { complete: true, naturalWidth: 1, naturalHeight: 1, currentSrc: 'https://t.test/p.gif' }));
  c.nodes.set(4, loadedImage('https://app.test/s.png', { masked: true }));
  // In a same-origin frame whose <iframe> is inside a masked element.
  c.nodes.set(7, loadedImage('https://app.test/scan.png', { frame: element('iframe', { masked: true }) }));
  c.assets.scan(
    snapshot(
      { type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/late.png' } },
      { type: 2, id: 3, tagName: 'img', attributes: { src: 'https://t.test/p.gif' } },
      { type: 2, id: 4, tagName: 'img', attributes: { src: 'https://app.test/s.png' } },
      { type: 2, id: 7, tagName: 'img', attributes: { src: 'https://app.test/scan.png' } },
      // Marked in the snapshot itself: nothing in it is looked at.
      { type: 2, id: 5, tagName: 'div', attributes: { 'data-stepcast-block': '' }, childNodes: [{ type: 2, id: 6, tagName: 'img', attributes: { src: 'https://app.test/x.png' } }] },
    ),
  );
  await settle();
  assert.deepEqual(c.requests, []);
  Object.assign(late, { complete: true, naturalWidth: 30, naturalHeight: 30, currentSrc: 'https://app.test/late.png' });
  late.fire('load');
  await settle();
  assert.deepEqual(c.requests, [['https://app.test/late.png', 'asset']]);
  assert.equal(c.emitted.length, 1);
});

test('what the worker cannot read is not sent, and nothing is drawn or fetched instead', async () => {
  const c = collector();
  c.context.fetch = () => assert.fail('nothing may be fetched');
  c.nodes.set(2, loadedImage('https://app.test/n.png'));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/n.png' } }));
  await settle();
  assert.equal(c.requests.length, 1);
  assert.deepEqual(c.emitted, []);
});

test('without the debugger the worker says so, and the collector stops asking for images and fonts, not stylesheets', async () => {
  const c = collector({
    answers: { 'https://app.test/a.png': { off: true }, 'https://cdn.test/a.css': { token: 1, text: '.a{color:red}' } },
  });
  const unreadable = {
    get cssRules() {
      throw new Error('SecurityError');
    },
  };
  c.nodes.set(2, loadedImage('https://app.test/a.png'));
  c.nodes.set(3, loadedImage('https://app.test/b.png'));
  c.nodes.set(4, element('link', { sheet: unreadable }));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/a.png' } }));
  await settle();
  c.assets.scan(
    snapshot(
      { type: 2, id: 3, tagName: 'img', attributes: { src: 'https://app.test/b.png' } },
      { type: 2, id: 4, tagName: 'link', attributes: { rel: 'stylesheet', href: 'https://cdn.test/a.css' } },
    ),
  );
  await settle();
  assert.deepEqual(c.requests, [
    ['https://app.test/a.png', 'asset'],
    ['https://cdn.test/a.css', 'style'],
  ]);
  assert.deepEqual(payloads(c.emitted), [[5, 'stepcast-asset', { url: 'https://cdn.test/a.css', type: 'text/css', token: 1 }]]);
});

test('images leave a part of the document budget to stylesheets', async () => {
  const big = 1024 * 1024 - 1;
  const answers = {};
  const unreadable = {
    get cssRules() {
      throw new Error('SecurityError');
    },
  };
  for (let i = 0; i < 6; i += 1) answers[`https://app.test/${i}.png`] = { token: i + 1, size: big };
  answers['https://cdn.test/a.css'] = { token: 9, text: 'a'.repeat(big) };
  const c = collector({ answers });
  const children = [];
  for (let i = 0; i < 6; i += 1) {
    c.nodes.set(10 + i, loadedImage(`https://app.test/${i}.png`));
    children.push({ type: 2, id: 10 + i, tagName: 'img', attributes: { src: `https://app.test/${i}.png` } });
  }
  c.nodes.set(2, element('link', { sheet: unreadable }));
  children.push({ type: 2, id: 2, tagName: 'link', attributes: { rel: 'stylesheet', href: 'https://cdn.test/a.css' } });
  c.assets.scan(snapshot(...children));
  await settle();
  await settle();
  const sent = payloads(c.emitted).map(([, , payload]) => payload.url);
  assert.equal(sent.filter((url) => url.endsWith('.png')).length, 4, 'images stop at 4 MB of 6');
  assert.ok(sent.includes('https://cdn.test/a.css'), 'the stylesheet still fits');
});

test("another origin's stylesheet is read, its URLs made absolute, and the fonts the page uses come after it", async () => {
  const css = [
    '@font-face { font-family: "Inter"; font-weight: 400; src: url(f/inter-latin.woff2) format("woff2"); unicode-range: U+0000-00FF, U+0131; }',
    '@font-face { font-family: "Inter"; font-weight: 400; src: url(f/inter-cyrillic.woff2) format("woff2"); unicode-range: U+0400-045F; }',
    '.hero { background: url("../img/hero.png") }',
  ].join('\n');
  const c = collector({
    answers: {
      'https://fonts.test/css/inter.css': { text: css.replace(/url\(f\//g, 'url(https://fonts.test/css/f/'), token: 7 },
      'https://fonts.test/css/f/inter-latin.woff2': { token: 8, size: 4 },
    },
    fonts: [
      { family: 'Inter', weight: '400', style: 'normal', unicodeRange: 'U+0-FF, U+131', status: 'loaded' },
      { family: 'Inter', weight: '400', style: 'normal', unicodeRange: 'U+400-45F', status: 'unloaded' },
    ],
  });
  const unreadable = {
    get cssRules() {
      throw new Error('SecurityError');
    },
  };
  c.nodes.set(2, element('link', { sheet: unreadable }));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'link', attributes: { rel: 'stylesheet', href: 'https://fonts.test/css/inter.css' } }));
  await settle();
  assert.deepEqual(c.requests, [
    ['https://fonts.test/css/inter.css', 'style'],
    ['https://fonts.test/css/f/inter-latin.woff2', 'asset'],
  ]);
  const [sheet, font] = payloads(c.emitted);
  assert.deepEqual(sheet[2], { url: 'https://fonts.test/css/inter.css', type: 'text/css', token: 7 });
  assert.deepEqual(font[2], { url: 'https://fonts.test/css/f/inter-latin.woff2', type: '', token: 8 });
});

test("a stylesheet rule's image is asked for only if an element outside masked parts shows it", async () => {
  const bg = (url) => ({ '': { 'background-image': `url("${url}")` } });
  const pubAvatar = element('div', { computed: bg('https://app.test/ok.png') });
  const maskedAvatar = element('div', { masked: true, computed: bg('https://app.test/me.png') });
  const c = collector({
    resources: ['https://app.test/me.png', 'https://app.test/ok.png', 'https://app.test/hover.png', 'https://app.test/after.png', 'https://app.test/xhr.png'],
    matches: {
      '.avatar': [maskedAvatar, pubAvatar],
      '.pub .avatar': [pubAvatar],
      '.button': [element('button', { computed: bg('https://app.test/idle.png') })],
      '.tip': [element('span', { computed: { '::after': { content: 'url("https://app.test/after.png")' } } })],
    },
  });
  c.nodes.set(2, element('style'));
  const css = [
    // The cascade: the generic rule's image is only the masked avatar's.
    '.avatar { background: url(https://app.test/me.png) }',
    '.pub .avatar { background: url(https://app.test/ok.png) }',
    '.button:hover { background: url(https://app.test/hover.png) }',
    '.tip::after { content: url(https://app.test/after.png) }',
    '.avatar { background: url(https://app.test/xhr.png) }',
  ].join('\n');
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'style', attributes: {}, childNodes: [{ type: 3, id: 3, isStyle: true, textContent: css }] }));
  c.nodes.set(3, { nodeType: 3, parentNode: c.nodes.get(2) });
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'style', attributes: {}, childNodes: [{ type: 3, id: 3, isStyle: true, textContent: css }] }));
  await settle();
  assert.deepEqual(c.requests, [
    ['https://app.test/ok.png', 'asset'],
    ['https://app.test/after.png', 'asset'],
  ]);
});

test('stylesheets a masked element holds or adopts are left alone, and so are constructed ones adopted nowhere known', async () => {
  const shown = element('span', { computed: { '': { 'background-image': 'url("https://app.test/a.png")' } } });
  const c = collector({ resources: ['https://app.test/a.png'], matches: { '.icon': [shown] } });
  const shadowRoot = { nodeType: 11, querySelectorAll: () => [shown] };
  const maskedHost = element('div', { masked: true, shadowRoot });
  shadowRoot.host = maskedHost;
  c.nodes.set(5, maskedHost);
  c.nodes.set(1, pageDocument);
  const rules = [{ rule: '.icon { background: url(https://app.test/a.png) }' }];
  c.assets.scan({ type: 3, data: { source: 15, id: 5, styleIds: [1], styles: [{ styleId: 1, rules }] } });
  c.assets.scan({ type: 3, data: { source: 8, styleId: 1, adds: rules } });
  c.assets.scan({ type: 3, data: { source: 8, styleId: 9, adds: rules } });
  await settle();
  assert.deepEqual(c.requests, []);
  // Adopted by the document, it counts.
  c.assets.scan({ type: 3, data: { source: 15, id: 1, styleIds: [2], styles: [{ styleId: 2, rules }] } });
  await settle();
  assert.deepEqual(c.requests, [['https://app.test/a.png', 'asset']]);
});

test('a web font is asked for when the page has loaded its face, also once fonts finish loading later', async () => {
  const fonts = [{ family: 'Dyn', weight: 'normal', style: 'normal', unicodeRange: 'U+0-10FFFF', status: 'loading' }];
  const c = collector({ fonts });
  c.nodes.set(2, element('style'));
  c.nodes.set(3, { nodeType: 3, parentNode: c.nodes.get(2) });
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'style', attributes: {}, childNodes: [{ type: 3, id: 3, isStyle: true, textContent: '@font-face { font-family: "Dyn"; src: url(https://app.test/f.woff2) format("woff2"); }' }] }));
  await settle();
  assert.deepEqual(c.requests, []);
  fonts[0].status = 'loaded';
  c.fontsDone();
  await settle();
  assert.deepEqual(c.requests, [['https://app.test/f.woff2', 'asset']]);
});

test('a broken image is not asked for; past the budget the collector stops asking', async () => {
  const c = collector({ answers: { 'https://app.test/a.png': { full: true } } });
  c.nodes.set(2, element('img', { complete: true, naturalWidth: 0, naturalHeight: 0, currentSrc: 'https://app.test/broken.png' }));
  c.nodes.set(3, loadedImage('https://app.test/a.png'));
  c.nodes.set(4, loadedImage('https://app.test/b.png'));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/broken.png' } }, { type: 2, id: 3, tagName: 'img', attributes: { src: 'https://app.test/a.png' } }));
  await settle();
  c.assets.scan(snapshot({ type: 2, id: 4, tagName: 'img', attributes: { src: 'https://app.test/b.png' } }));
  await settle();
  assert.deepEqual(c.requests, [['https://app.test/a.png', 'asset']]);
});

test('a stylesheet the host has already is read for what it names, not sent again', async () => {
  const c = collector({ answers: { 'https://cdn.test/a.css': { text: '.a{color:red}', again: true } } });
  const unreadable = {
    get cssRules() {
      throw new Error('SecurityError');
    },
  };
  c.nodes.set(2, element('link', { sheet: unreadable }));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'link', attributes: { rel: 'stylesheet', href: 'https://cdn.test/a.css' } }));
  await settle();
  assert.deepEqual(c.requests, [['https://cdn.test/a.css', 'style']]);
  assert.deepEqual(c.emitted, []);
});

test("an element's own style names what the page loaded; a readable stylesheet is left to rrweb", async () => {
  const c = collector({ resources: ['https://app.test/used.png'] });
  c.nodes.set(2, element('link', { sheet: { cssRules: [] } }));
  c.nodes.set(3, element('div'));
  c.nodes.set(4, element('div', { masked: true }));
  c.assets.scan(
    snapshot(
      { type: 2, id: 2, tagName: 'link', attributes: { rel: 'stylesheet', href: 'https://app.test/site.css' } },
      { type: 2, id: 3, tagName: 'div', attributes: { style: 'background: url(https://app.test/used.png), url(https://app.test/unused.png)' } },
      { type: 2, id: 4, tagName: 'div', attributes: { style: 'background: url(https://app.test/used.png?masked)' } },
    ),
  );
  await settle();
  assert.deepEqual(c.requests, [['https://app.test/used.png', 'asset']]);
});

test('elements that cannot show anything are not looked up in the page', () => {
  const c = collector();
  let lookups = 0;
  c.nodes.get = () => {
    lookups += 1;
    return null;
  };
  const many = Array.from({ length: 1000 }, (_, i) => ({ type: 2, id: 10 + i, tagName: 'div', attributes: { class: `c${i}` } }));
  c.assets.scan(snapshot(...many));
  assert.equal(lookups, 0);
});

test('a stopped collector reads and sends nothing more', async () => {
  const c = collector({ answers: { 'https://app.test/a.png': { token: 1, size: 3 } } });
  c.nodes.set(2, loadedImage('https://app.test/a.png'));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/a.png' } }));
  c.assets.stop();
  await settle();
  assert.equal(c.emitted.length, 0);
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/b.png' } }));
  assert.equal(c.requests.length, 1);
});

test('an asset larger than the limit is not sent', async () => {
  const c = collector({ answers: { 'https://app.test/a.png': { token: 1, size: 1024 * 1024 + 1 } } });
  c.nodes.set(2, loadedImage('https://app.test/a.png'));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/a.png' } }));
  await settle();
  assert.equal(c.emitted.length, 0);
});

test('CSS URLs are made absolute, escapes and image-set strings included', () => {
  const { absoluteCss, srcsetUrls } = collector().context.__stepcastReplayAssets;
  assert.equal(
    absoluteCss('a{background:url(x\\).png)} b{background:image-set("y.png" 1x, url(z.png) 2x)} c{background:url(data:image/png;base64,AA)}', 'https://app.test/css/s.css'),
    'a{background:url("https://app.test/css/x).png")} b{background:image-set("https://app.test/css/y.png" 1x, url("https://app.test/css/z.png") 2x)} c{background:url(data:image/png;base64,AA)}',
  );
  assert.deepEqual([...srcsetUrls('a.png 1x,data:image/png;base64,AA,BB 2x, c.png')], ['a.png', 'data:image/png;base64,AA,BB', 'c.png']);
});

test("the worker makes a stylesheet's URLs absolute as the page does", async () => {
  const { absoluteCss: worker } = await import('../src/replay-assets.js');
  const { absoluteCss: page } = collector().context.__stepcastReplayAssets;
  const css = 'a{background:url(x\\).png)} b{background:image-set("y.png" 1x, url(z.png) 2x)} @import "i.css"; c{background:url(data:image/png;base64,AA)} d{src:url(\'../f.woff2\')}';
  assert.equal(worker(css, 'https://app.test/css/s.css'), page(css, 'https://app.test/css/s.css'));
});
