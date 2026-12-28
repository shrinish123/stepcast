// templates/replay.js, the report's replay player, run in a node:vm context
// with a fake rrweb replayer: the page's assets are put where the page used
// them, and every other URL that would load something is emptied, so the
// report reaches for nothing.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { gzipSync } from 'node:zlib';

const SOURCE = readFileSync(new URL('../../templates/replay.js', import.meta.url), 'utf8');
const BLANK = /^data:image\/gif;base64,/;

/** A Blob that keeps its first part, so a fake blob: URL can name what it holds. */
class TracedBlob extends Blob {
  constructor(parts, options) {
    super(parts, options);
    this.firstPart = parts[0];
  }
}

/** blob: URLs the player made, by play(). */
let made = 0;

/** The parts of the panel the last play() looked up, by selector. */
let lastParts = new Map();

/**
 * Plays `events` in the player and resolves to the events rrweb was given.
 * With `hooks`, its `stage` is the player's stage, its `speed` the speed
 * button, and the replayer and its event handlers are put on it once rrweb
 * starts. The replay starts `hooks.startTime` after the recording (0 by
 * default) and lasts `hooks.totalTime` (1 ms); each time it is paused at is
 * put in `hooks.pauses`.
 */
function play(events, hooks = null) {
  const totalTime = hooks?.totalTime ?? 1;
  const pauses = hooks?.pauses ?? [];
  return new Promise((resolve, reject) => {
    // Any element the player looks up: every method answers another one.
    const stub = () => {
      const element = {
        hidden: true,
        textContent: '',
        style: {},
        dataset: {},
        classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
        listeners: {},
        addEventListener(type, listener) {
          this.listeners[type] = listener;
        },
        removeEventListener() {},
        setAttribute() {},
        removeAttribute() {},
        append() {},
        replaceChildren() {},
        querySelectorAll: () => [],
      };
      element.querySelector = () => stub();
      return element;
    };
    const parts = new Map([
      ...(hooks?.stage ? [['.replay-stage', hooks.stage]] : []),
      ...(hooks?.speed ? [['.replay-speed', hooks.speed]] : []),
    ]);
    lastParts = parts;
    const panel = {
      dataset: { start: '0', ...(hooks?.end ? { end: String(hooks.end) } : {}) },
      querySelector: (selector) => parts.get(selector) ?? parts.set(selector, stub()).get(selector),
      dispatchEvent() {},
    };
    const packed = { textContent: gzipSync(JSON.stringify(events)).toString('base64') };
    class Replayer {
      constructor(given) {
        this.wrapper = { style: {} };
        this.handlers = {};
        if (hooks) hooks.replayer = this;
        resolve(JSON.parse(JSON.stringify(given)));
      }
      getMetaData() {
        return { startTime: hooks?.startTime ?? 0, totalTime };
      }
      on(type, handler) {
        this.handlers[type] = handler;
      }
      pause(at) {
        pauses.push(at);
      }
      play() {}
      isPlaying() {
        return false;
      }
      getCurrentTime() {
        return 0;
      }
      setConfig(config) {
        (this.configs ??= []).push({ ...config });
      }
    }
    const context = vm.createContext({
      window: {},
      document: {
        getElementById: (id) => ({ replay: panel, 'replay-events': packed })[id] ?? null,
        querySelectorAll: () => [],
        createElement: stub,
      },
      rrwebReplay: { Replayer },
      atob,
      Blob: TracedBlob,
      URL: {
        createObjectURL: (blob) => {
          made += 1;
          return `blob:test/${blob.type}/${Buffer.from(blob.firstPart).toString('base64')}`;
        },
      },
      Response,
      DecompressionStream,
      ResizeObserver: class {
        observe() {}
      },
      requestAnimationFrame: () => 0,
      cancelAnimationFrame() {},
      CustomEvent: class {},
      Number,
      String,
      Math,
      JSON,
      Array,
      Object,
      Map,
      Set,
      Uint8Array,
    });
    vm.runInContext(SOURCE, context);
    setTimeout(() => reject(new Error(parts.get('.replay-status')?.textContent || 'rrweb was never started')), 2000).unref();
  });
}

const asset = (url, type, data) => ({ type: 5, timestamp: 1, data: { tag: 'stepcast-asset', payload: { url, type, data } } });
const sheet = (url, text) => ({ type: 5, timestamp: 1, data: { tag: 'stepcast-asset', payload: { url, type: 'text/css', text } } });
const element = (id, tagName, attributes, childNodes = []) => ({ type: 2, id, tagName, attributes, childNodes });

/** Every URL in `value` (any depth) that would load something, but a data: URL. */
function remoteUrls(value) {
  const text = JSON.stringify(value);
  return [...text.matchAll(/https?:\/\/[^"')\s\\]+/g)].map((match) => match[0]);
}

test('assets replace the URLs the page loaded them from, and leave the events', async () => {
  const events = [
    { type: 4, data: { href: 'https://app.test/', width: 800, height: 600 }, timestamp: 1 },
    {
      type: 2,
      timestamp: 1,
      data: {
        node: {
          type: 0,
          id: 1,
          childNodes: [
            element(2, 'html', {}, [
              element(3, 'head', {}, [
                element(4, 'link', { rel: 'stylesheet', href: 'https://fonts.test/css' }),
                element(5, 'link', { rel: 'stylesheet', href: 'https://other.test/x.css' }),
                element(6, 'style', {}, [{ type: 3, id: 7, isStyle: true, textContent: '.a{background:url(https://app.test/bg.png)} .b{background:url("https://app.test/gone.png")} @import "https://app.test/i.css";' }]),
              ]),
              element(8, 'body', {}, [
                element(9, 'img', { src: 'https://app.test/a.png', alt: 'A' }),
                element(10, 'img', { src: 'https://app.test/missing.png', alt: 'missing' }),
                element(11, 'img', { src: 'https://app.test/1x.png', srcset: 'https://app.test/1x.png 1x, https://app.test/2x.png 2x' }),
                element(12, 'img', { alt: 'masked, so no src' }),
                element(13, 'div', { style: 'background-image: url(https://app.test/a.png)' }),
                element(14, 'svg', {}, [element(15, 'use', { href: 'https://app.test/sprite.svg#i' }), element(16, 'use', { href: '#local' })]),
                element(17, 'video', { src: 'https://app.test/v.mp4', poster: 'https://app.test/p.png' }),
                element(18, 'image', { href: 'https://app.test/a.png' }),
                element(19, 'a', { href: 'https://app.test/next' }),
                element(21, 'div', { background: 'grey' }),
                element(22, 'td', { background: 'https://app.test/td.png' }),
              ]),
            ]),
          ],
        },
      },
    },
    {
      type: 3,
      timestamp: 2,
      data: {
        source: 0,
        texts: [{ id: 7, value: '.c{background:url(https://app.test/later.png)}' }],
        attributes: [{ id: 9, attributes: { src: 'https://app.test/swap.png' } }, { id: 13, attributes: { style: { background: ['url(https://app.test/a.png)', 'important'] } } }],
        removes: [],
        adds: [{ parentId: 8, nextId: null, node: element(20, 'img', { src: 'https://app.test/a.png' }) }],
      },
    },
    { type: 3, timestamp: 3, data: { source: 8, id: 6, adds: [{ rule: '.d{background:url(https://app.test/a.png)}', index: 0 }] } },
    { type: 3, timestamp: 3, data: { source: 13, id: 6, index: [0], set: { property: 'background', value: 'url(https://app.test/nope.png)' } } },
    asset('https://app.test/a.png', 'image/png', 'QUFB'),
    asset('https://app.test/2x.png', 'image/png', 'MlhY'),
    asset('https://app.test/bg.png', 'image/png', 'QkdC'),
    asset('https://fonts.test/inter.woff2', 'font/woff2', 'd09G'),
    sheet('https://fonts.test/css', '@font-face{font-family:I;src:url("https://fonts.test/inter.woff2") format("woff2")} @font-face{font-family:J;src:url("https://fonts.test/j.woff2")} .e{background:url(https://fonts.test/e.png)}'),
  ];
  const given = await play(events);
  assert.equal(given.length, 5, 'the assets are not events for rrweb');
  const loadable = remoteUrls(given.slice(1)).filter((url) => url !== 'https://app.test/next' && !/^https:\/\/app\.test\/(a|1x)\.png$/.test(url));
  assert.deepEqual(loadable, [], 'nothing left to load, but fragments');
  const [, full, mutation, rule, declaration] = given;
  const [html] = full.data.node.childNodes;
  const [head, body] = html.childNodes;
  const [fonts, other, style] = head.childNodes;
  assert.deepEqual(Object.keys(fonts.attributes), ['_cssText'], 'an embedded stylesheet becomes rrweb inlined CSS');
  assert.match(fonts.attributes._cssText, /font-family:I;src:url\("blob:test\/font\/woff2\/d09G"\)/);
  assert.doesNotMatch(fonts.attributes._cssText, /font-family:J/, 'a font with no file embedded goes');
  assert.deepEqual(other.attributes, { rel: 'stylesheet' }, 'one that was not embedded loads nothing');
  assert.equal(
    style.childNodes[0].textContent,
    '.a{background:url("blob:test/image/png/QkdC")} .b{background:url("")} ',
  );
  const [img, missing, responsive, masked, div, svg, video, image, link, styled, cell] = body.childNodes;
  assert.deepEqual(styled.attributes, { background: 'grey' }, 'an attribute styles pick by is kept');
  assert.deepEqual(cell.attributes, {}, "a table cell's background image that did not come is emptied");
  assert.equal(img.attributes.src, 'blob:test/image/png/QUFB#https://app.test/a.png', 'its address stays, for selectors');
  assert.equal(img.attributes.alt, 'A');
  assert.match(missing.attributes.src, BLANK, 'an empty box, not a broken image');
  assert.equal(responsive.attributes.srcset, 'blob:test/image/png/MlhY 2x');
  assert.equal(responsive.attributes.src, 'blob:test/image/png/MlhY#https://app.test/1x.png');
  assert.match(masked.attributes.src, BLANK);
  assert.equal(div.attributes.style, 'background-image: url("blob:test/image/png/QUFB")');
  assert.deepEqual(svg.childNodes.map((use) => use.attributes), [{}, { href: '#local' }]);
  assert.deepEqual(video.attributes, {});
  assert.equal(image.attributes.href, 'blob:test/image/png/QUFB');
  assert.equal(link.attributes.href, 'https://app.test/next', 'a link loads nothing');
  assert.equal(mutation.data.texts[0].value, '.c{background:url("")}');
  assert.match(mutation.data.attributes[0].attributes.src, BLANK);
  assert.deepEqual(mutation.data.attributes[1].attributes.style.background, ['url("blob:test/image/png/QUFB")', 'important']);
  assert.equal(mutation.data.adds[0].node.attributes.src, 'blob:test/image/png/QUFB#https://app.test/a.png');
  assert.equal(rule.data.adds[0].rule, '.d{background:url("blob:test/image/png/QUFB")}');
  assert.equal(declaration.data.set.value, 'url("")');
});

test('an asset used a thousand times is one blob: URL; escapes, image-set strings and dead page blobs are handled', async () => {
  made = 0;
  const rules = Array.from({ length: 1000 }, (_, i) => `.s${i}{background:url(https://app.test/sprite.png) -${i}px 0}`).join('');
  const given = await play([
    {
      type: 2,
      timestamp: 1,
      data: {
        node: {
          type: 0,
          id: 1,
          childNodes: [
            element(2, 'style', {}, [{ type: 3, id: 3, isStyle: true, textContent: rules }]),
            element(4, 'div', { style: 'background:url(https://app.test/a\\).png); mask:image-set("https://app.test/sprite.png" 1x, "https://app.test/no.png" 2x)' }),
            element(5, 'img', { src: 'blob:https://app.test/0f3c' }),
          ],
        },
      },
    },
    asset('https://app.test/sprite.png', 'image/png', 'U1BS'),
    asset('https://app.test/a).png', 'image/png', 'QUFB'),
  ]);
  assert.equal(made, 2, 'one per asset');
  const [style, div, img] = given[0].data.node.childNodes;
  assert.equal(style.childNodes[0].textContent.match(/blob:test\/image\/png\/U1BS/g).length, 1000);
  assert.equal(div.attributes.style, 'background:url("blob:test/image/png/QUFB"); mask:image-set("blob:test/image/png/U1BS" 1x, "" 2x)');
  assert.match(img.attributes.src, BLANK, "a page's blob: URL is long gone");
});

test('a CSS hex escape in a URL is read as the page reads it', async () => {
  const given = await play([
    {
      type: 2,
      timestamp: 1,
      data: { node: { type: 0, id: 1, childNodes: [element(2, 'div', { style: 'background:url(https://app.test/a\\31 b.png)' })] } },
    },
    asset('https://app.test/a1b.png', 'image/png', 'QUFB'),
  ]);
  assert.equal(given[0].data.node.childNodes[0].attributes.style, 'background:url("blob:test/image/png/QUFB")');
});

test('scrubbing to the end shows the events at the very end, as the text an editor settled to', async () => {
  const pauses = [];
  await play([{ type: 4, timestamp: 0, data: { href: 'https://app.test/', width: 800, height: 600 } }], { totalTime: 5050, pauses });
  const seek = lastParts.get('.replay-seek');
  // As <input type=range step=100> does: a value snaps down to a step, within max.
  seek.step = '100';
  let value = '0';
  Object.defineProperty(seek, 'value', {
    get: () => value,
    set: (v) => {
      value = String(Math.floor(Math.min(Number(v), Number(seek.max)) / 100) * 100);
    },
  });
  for (const at of ['2500', '5049', '5050', '9000']) {
    seek.value = at;
    seek.listeners.input();
  }
  // The end snaps to 5000; rrweb applies the events before the time paused
  // at, so the end is paused past the last.
  assert.deepEqual(pauses.slice(-4), [2500, 5051, 5051, 5051]);
  // The start is the start.
  seek.value = '0';
  seek.listeners.input();
  assert.equal(pauses.at(-1), 0);
});

test('a replay that starts after the recording: the slider counts from the recording, the end is still the end', async () => {
  const pauses = [];
  await play([{ type: 4, timestamp: 1000, data: { href: 'https://app.test/', width: 800, height: 600 } }], {
    startTime: 1000,
    totalTime: 5050,
    pauses,
  });
  const seek = lastParts.get('.replay-seek');
  assert.equal(seek.max, '6050', 'the recording\'s length');
  seek.step = '100';
  let value = '0';
  Object.defineProperty(seek, 'value', {
    get: () => value,
    set: (v) => {
      value = String(Math.floor(Math.min(Number(v), Number(seek.max)) / 100) * 100);
    },
  });
  for (const at of ['2500', '6049', '0']) {
    seek.value = at;
    seek.listeners.input();
  }
  // 2.5 s into the recording is 1.5 s into the replay; the end snaps to
  // 6000 and is the end; the start, before the replay, is its start.
  assert.deepEqual(pauses.slice(-3), [1500, 5051, 0]);
});

test('in a replay shorter than a step, the start of the slider is still the start', async () => {
  const pauses = [];
  await play([{ type: 4, timestamp: 0, data: { href: 'https://app.test/', width: 800, height: 600 } }], { totalTime: 60, pauses });
  const seek = lastParts.get('.replay-seek');
  seek.step = '100';
  seek.value = '0';
  seek.listeners.input();
  assert.equal(pauses.at(-1), 0);
});

test('a stage the report shaped keeps its height: the page is scaled to fit inside it', async () => {
  const meta = { type: 4, data: { href: 'https://app.test/', width: 1280, height: 600 }, timestamp: 1 };
  const shaped = { style: { aspectRatio: '1280 / 700' }, clientWidth: 640, clientHeight: 350, querySelector: () => null, append() {} };
  const hooks = { stage: shaped };
  await play([meta], hooks);
  await new Promise((r) => setTimeout(r, 0));
  hooks.replayer.handlers.resize({ width: 1280, height: 600 });
  assert.equal(hooks.replayer.wrapper.style.transform, 'translate(0px, 25px) scale(0.5)', 'centred');
  assert.equal(shaped.style.height, undefined, 'the stage is not resized');
  // Taller than the shape: fitted by its height.
  hooks.replayer.handlers.resize({ width: 1280, height: 1400 });
  assert.equal(hooks.replayer.wrapper.style.transform, 'translate(160px, 0px) scale(0.25)');
  assert.equal(shaped.style.height, undefined);

  const plain = { style: {}, clientWidth: 640, clientHeight: 0, querySelector: () => null, append() {} };
  const other = { stage: plain };
  await play([meta], other);
  await new Promise((r) => setTimeout(r, 0));
  other.replayer.handlers.resize({ width: 1280, height: 600 });
  assert.equal(plain.style.height, '300px', 'without a shape the stage takes the page\'s height');
});

test('the player runs to the end of the recording, past the replay\'s last change', async () => {
  const meta = { type: 4, data: { href: 'https://app.test/', width: 800, height: 600 }, timestamp: 1000 };
  const given = await play([meta, { type: 2, data: { node: { type: 0, id: 1, childNodes: [] } }, timestamp: 1000 }], { end: 9000 });
  const end = given.at(-1);
  assert.equal(end.type, 5, 'a custom event');
  assert.equal(end.timestamp, 9000);
  assert.equal(end.data.tag, 'stepcast-end');
  // Already reaching the end: nothing added.
  const same = await play([meta], { end: 500 });
  assert.equal(same.length, 1);
});

test('the speed button steps through 1×, 2×, 4× and 8×, then back to 1×', async () => {
  const listeners = {};
  const attributes = {};
  const speed = {
    value: '1',
    textContent: '1×',
    addEventListener: (type, handler) => {
      listeners[type] = handler;
    },
    setAttribute: (name, value) => {
      attributes[name] = value;
    },
  };
  const hooks = { speed };
  await play([{ type: 4, timestamp: 0, data: { width: 800, height: 600 } }], hooks);
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(typeof listeners.click, 'function', 'a click changes the speed');
  const seen = [];
  for (let i = 0; i < 4; i += 1) {
    listeners.click();
    seen.push([speed.value, speed.textContent, attributes['aria-label']]);
  }
  assert.deepEqual(seen, [
    ['2', '2×', 'Playback speed 2×, click to change'],
    ['4', '4×', 'Playback speed 4×, click to change'],
    ['8', '8×', 'Playback speed 8×, click to change'],
    ['1', '1×', 'Playback speed 1×, click to change'],
  ]);
  assert.deepEqual(hooks.replayer.configs, [{ speed: 2 }, { speed: 4 }, { speed: 8 }, { speed: 1 }]);
});

test('without rrweb, the replay says it could not be played instead of loading for ever', () => {
  const status = { textContent: 'Loading the replay…' };
  const panel = { querySelector: (selector) => (selector === '.replay-status' ? status : null) };
  const context = vm.createContext({
    document: { getElementById: (id) => ({ replay: panel, 'replay-events': { textContent: '' } })[id] ?? null },
  });
  vm.runInContext(SOURCE, context);
  assert.equal(status.textContent, 'The replay could not be played.');
});
