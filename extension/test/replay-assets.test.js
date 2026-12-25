// content/replay-assets.js run in a node:vm context with fake page elements:
// what it asks the worker for, what it sends, and what it leaves alone.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../content/replay-assets.js', import.meta.url), 'utf8');
const BASE = 'https://app.test/page';

/** A fake element; `masked` makes closest() find a masked ancestor. */
function element(tagName, { masked = false, ...props } = {}) {
  const listeners = [];
  return {
    nodeType: 1,
    tagName: tagName.toUpperCase(),
    closest: (selector) => (masked && selector.includes('data-stepcast-mask') ? {} : null),
    getRootNode() {
      return this;
    },
    getAttribute: () => null,
    addEventListener(type, fn, options) {
      listeners.push({ type, fn });
      options?.signal?.addEventListener('abort', () => listeners.splice(0));
    },
    fire(type) {
      for (const listener of listeners.filter((l) => l.type === type)) listener.fn();
    },
    listeners,
    ...props,
  };
}

/**
 * Loads the script and starts a collector. `answers` maps URL to what the
 * worker answers; `resources` are what resource timing lists; `fonts` the
 * page's font faces.
 */
function collector({ answers = {}, resources = [], fonts = [] } = {}) {
  const nodes = new Map();
  const emitted = [];
  const requests = [];
  const context = vm.createContext({
    document: {
      baseURI: BASE,
      fonts: { forEach: (fn) => fonts.forEach(fn) },
      createElement: () => ({
        getContext: () => ({ drawImage() {} }),
        toDataURL: () => 'data:image/png;base64,Q0FOVkFT',
      }),
    },
    location: { origin: 'https://app.test' },
    performance: {
      getEntriesByType: () => resources.map((name) => ({ name })),
      getEntriesByName: (name) => (resources.includes(name) ? [{ name }] : []),
    },
    PerformanceObserver: class {
      observe() {}
      disconnect() {}
    },
    AbortController,
    URL,
    TextDecoder,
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
  return { assets, nodes, emitted, requests };
}

const settle = () => new Promise((resolve) => setImmediate(resolve));
const snapshot = (...children) => ({ type: 2, data: { node: { type: 0, id: 1, childNodes: children } }, timestamp: 1 });
const payloads = (emitted) => emitted.map((event) => [event.type, event.data.tag, event.data.payload]);

test('a loaded image is read as rrweb wrote its URL and sent as an asset event', async () => {
  const c = collector({ answers: { 'https://app.test/b.png': { type: 'image/png', data: 'QUJD' } } });
  c.nodes.set(2, element('img', { complete: true, naturalWidth: 20, naturalHeight: 20, currentSrc: 'https://app.test/b.png' }));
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
  assert.deepEqual(payloads(c.emitted), [
    [5, 'stepcast-asset', { url: 'https://app.test/b.png', type: 'image/png', data: 'QUJD' }],
  ]);
});

test('an image waits until it loads; a tracking pixel and a masked image are left alone', async () => {
  const c = collector({ answers: { 'https://app.test/late.png': { type: 'image/png', data: 'QUJD' } } });
  const late = element('img', { complete: false, naturalWidth: 0, naturalHeight: 0, currentSrc: '' });
  c.nodes.set(2, late);
  c.nodes.set(3, element('img', { complete: true, naturalWidth: 1, naturalHeight: 1, currentSrc: 'https://t.test/p.gif' }));
  c.nodes.set(4, element('img', { masked: true, complete: true, naturalWidth: 50, naturalHeight: 50, currentSrc: 'https://app.test/s.png' }));
  c.assets.scan(
    snapshot(
      { type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/late.png' } },
      { type: 2, id: 3, tagName: 'img', attributes: { src: 'https://t.test/p.gif' } },
      { type: 2, id: 4, tagName: 'img', attributes: { src: 'https://app.test/s.png' } },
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

test('a same-origin image the worker cannot read is drawn instead', async () => {
  const c = collector();
  c.nodes.set(2, element('img', { complete: true, naturalWidth: 10, naturalHeight: 10, currentSrc: 'https://app.test/n.png' }));
  c.nodes.set(3, element('img', { complete: true, naturalWidth: 10, naturalHeight: 10, currentSrc: 'https://cdn.test/n.png' }));
  c.assets.scan(
    snapshot(
      { type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/n.png' } },
      { type: 2, id: 3, tagName: 'img', attributes: { src: 'https://cdn.test/n.png' } },
    ),
  );
  await settle();
  assert.deepEqual(payloads(c.emitted), [
    [5, 'stepcast-asset', { url: 'https://app.test/n.png', type: 'image/png', data: 'Q0FOVkFT' }],
  ]);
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
      'https://fonts.test/css/f/inter-latin.woff2': { type: 'font/woff2', data: 'd09GMg==' },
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

test('a readable stylesheet is left to rrweb, and CSS names only what the page loaded', async () => {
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
  c.assets.scan({ type: 3, data: { source: 8, id: 9, adds: [{ rule: '.a { background: url(https://app.test/used.png) }' }] } });
  await settle();
  assert.deepEqual(c.requests, [['https://app.test/used.png', 'asset']], 'once');
});

test('a stopped collector reads and sends nothing more', async () => {
  const c = collector({ answers: { 'https://app.test/a.png': { type: 'image/png', data: 'QUJD' } } });
  c.nodes.set(2, element('img', { complete: true, naturalWidth: 20, naturalHeight: 20, currentSrc: 'https://app.test/a.png' }));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/a.png' } }));
  c.assets.stop();
  await settle();
  assert.equal(c.emitted.length, 0);
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/b.png' } }));
  assert.equal(c.requests.length, 1);
});

test('an asset larger than the limit is not sent', async () => {
  const big = 'A'.repeat(Math.ceil((2 * 1024 * 1024 + 3) / 3) * 4);
  const c = collector({ answers: { 'https://app.test/a.png': { type: 'image/png', data: big } } });
  c.nodes.set(2, element('img', { complete: true, naturalWidth: 20, naturalHeight: 20, currentSrc: 'https://app.test/a.png' }));
  c.assets.scan(snapshot({ type: 2, id: 2, tagName: 'img', attributes: { src: 'https://app.test/a.png' } }));
  await settle();
  assert.equal(c.emitted.length, 0);
});
