// content/replay-assets.js run in a node:vm context with fake page elements:
// what it asks the worker for, what it sends, and what it leaves alone.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../content/replay-assets.js', import.meta.url), 'utf8');
const BASE = 'https://app.test/page';

/** A fake element; `masked` makes closest() find a masked ancestor; `frame` is the <iframe> its document is in. */
function element(tagName, { masked = false, frame = null, ...props } = {}) {
  const listeners = [];
  const doc = { defaultView: { frameElement: frame } };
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
  const context = vm.createContext({
    document: {
      baseURI: BASE,
      fonts: { forEach: (fn) => fonts.forEach(fn) },
      querySelectorAll: (selector) => matches[selector] ?? [],
    },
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
  return { assets, nodes, emitted, requests, context };
}

const settle = async () => {
  for (let i = 0; i < 4; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
};
const snapshot = (...children) => ({ type: 2, data: { node: { type: 0, id: 1, childNodes: children } }, timestamp: 1 });
const payloads = (emitted) => emitted.map((event) => [event.type, event.data.tag, event.data.payload]);
const loadedImage = (src, props = {}) => element('img', { complete: true, naturalWidth: 20, naturalHeight: 20, currentSrc: src, ...props });

test('a loaded image is read as rrweb wrote its URL and sent as an asset event', async () => {
  const c = collector({ answers: { 'https://app.test/b.png': { data: 'QUJD' } } });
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
  assert.deepEqual(payloads(c.emitted), [[5, 'stepcast-asset', { url: 'https://app.test/b.png', type: '', data: 'QUJD' }]]);
});

test('an image waits until it loads; a tracking pixel and masked images, in frames too, are left alone', async () => {
  const c = collector({ answers: { 'https://app.test/late.png': { data: 'QUJD' } } });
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

test('without the debugger the worker says so, and the collector stops asking', async () => {
  const c = collector({ answers: { 'https://app.test/a.png': { off: true } } });
  c.nodes.set(2, loadedImage('https://app.test/a.png'));
  c.nodes.set(3, loadedImage('https://app.test/b.png'));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/a.png' } }));
  await settle();
  c.assets.scan(snapshot({ type: 2, id: 3, tagName: 'img', attributes: { src: 'https://app.test/b.png' } }));
  await settle();
  assert.deepEqual(c.requests, [['https://app.test/a.png', 'asset']]);
  assert.deepEqual(c.emitted, []);
});

test("another origin's stylesheet is read, its URLs made absolute, and the fonts the page uses come after it", async () => {
  const css = [
    '@font-face { font-family: "Inter"; font-weight: 400; src: url(f/inter-latin.woff2) format("woff2"); unicode-range: U+0000-00FF, U+0131; }',
    '@font-face { font-family: "Inter"; font-weight: 400; src: url(f/inter-cyrillic.woff2) format("woff2"); unicode-range: U+0400-045F; }',
    '.hero { background: url("../img/hero.png") }',
  ].join('\n');
  const c = collector({
    answers: {
      'https://fonts.test/css/inter.css': { text: css },
      'https://fonts.test/css/f/inter-latin.woff2': { data: 'd09GMg==' },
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
  assert.equal(sheet[2].type, 'text/css');
  assert.match(sheet[2].text, /url\("https:\/\/fonts\.test\/css\/f\/inter-latin\.woff2"\)/);
  assert.match(sheet[2].text, /url\("https:\/\/fonts\.test\/img\/hero\.png"\)/);
  assert.equal(font[2].url, 'https://fonts.test/css/f/inter-latin.woff2');
});

test("a stylesheet rule's image is asked for only if an element outside masked parts matches it, and only if the page loaded it", async () => {
  const c = collector({
    resources: ['https://app.test/shown.png', 'https://app.test/masked.png', 'https://app.test/hover.png', 'https://app.test/xhr.png'],
    matches: {
      '.shown': [element('span')],
      '.private': [element('span', { masked: true })],
      '.button': [element('button')],
    },
  });
  c.nodes.set(2, element('style'));
  const css = [
    '.shown { background: url(https://app.test/shown.png) }',
    '.private { background: url(https://app.test/masked.png) }',
    '.button:hover { background: url(https://app.test/hover.png) }',
    '.nothing { background: url(https://app.test/unused.png) }',
    '.shown { background: url(https://app.test/xhr.png) }',
  ].join('\n');
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'style', attributes: {}, childNodes: [{ type: 3, id: 3, isStyle: true, textContent: css }] }));
  await settle();
  assert.deepEqual(c.requests, [
    ['https://app.test/shown.png', 'asset'],
    ['https://app.test/hover.png', 'asset'],
  ]);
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
  const c = collector({ answers: { 'https://app.test/a.png': { data: 'QUJD' } } });
  c.nodes.set(2, loadedImage('https://app.test/a.png'));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/a.png' } }));
  c.assets.stop();
  await settle();
  assert.equal(c.emitted.length, 0);
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/b.png' } }));
  assert.equal(c.requests.length, 1);
});

test('an asset larger than the limit is not sent', async () => {
  const big = 'A'.repeat(Math.ceil((2 * 1024 * 1024 + 3) / 3) * 4);
  const c = collector({ answers: { 'https://app.test/a.png': { data: big } } });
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
