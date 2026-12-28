// What every screenshot goes through: the fields covered around the capture
// (src/field-mask.js), and without the debugger, captureVisibleTab of the
// tab on screen only, at Chrome's pace (src/visible-tab.js).

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { beforeEach, test } from 'node:test';
import { MAX_CLASSIFY_CHARS, MAX_CLASSIFY_VALUES } from '../src/messages.js';
import { COVERABLE, FieldMask, FieldsUncovered, UNCOVER_PREFIX, maskCss, uncoverAttribute, uncoverLeftTabs, uncoverTab } from '../src/field-mask.js';

const MASK_CSS = maskCss(`${UNCOVER_PREFIX}test`);
import { NOT_SHOWN, ShotSkipped, VisibleTabCapture } from '../src/visible-tab.js';

/** A promise to resolve by hand. */
function deferred() {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

const tick = () => new Promise((resolve) => setImmediate(resolve));

let fake;

beforeEach(() => {
  fake = {
    log: [],
    sheets: 0,
    insertGate: null,
    insertError: null,
    tab: { id: 3, windowId: 9, active: true },
    /** Runs during a capture, when set: the person switches tabs, say. */
    duringCapture: null,
  };
  globalThis.chrome = {
    scripting: {
      async insertCSS(injection) {
        fake.log.push(['insert', injection.target, injection.origin]);
        if (fake.insertGate) await fake.insertGate.promise;
        if (fake.insertError) throw fake.insertError;
        fake.sheets += 1;
      },
      async removeCSS(injection) {
        fake.log.push(['remove', injection.target, injection.origin]);
        fake.sheets = Math.max(0, fake.sheets - 1);
      },
      // A page with no field of its own carrying the covering's mark, unless a test says otherwise.
      async executeScript({ func }) {
        if (func.name === 'foreignUncovered') return [{ result: 0 }];
        throw new Error('no script runs in this fake page');
      },
    },
    tabs: {
      async get(id) {
        if (id !== fake.tab.id) throw new Error(`No tab with id: ${id}.`);
        return { ...fake.tab };
      },
      async captureVisibleTab(windowId, options) {
        fake.log.push(['capture', windowId, options, Date.now()]);
        fake.duringCapture?.();
        return 'data:image/jpeg;base64,/9j/AA==';
      },
    },
  };
});

test('the stylesheet covers text fields and pickers left without the uncover attribute, but not hidden fields, buttons or checkboxes', () => {
  const [textRule, placeholderRule, pickedRule] = MASK_CSS.split('\n');
  assert.match(textRule, /-webkit-text-fill-color: transparent !important/);
  // A page's own dots (-webkit-text-security) are left as they are, for content/fields.js to read.
  assert.doesNotMatch(MASK_CSS, /text-security|--stepcast-covered/);
  assert.match(textRule, /, textarea\):not\(\[data-stepcast-uncover-test\]\) \{/);
  for (const type of ['hidden', 'button', 'submit', 'checkbox', 'radio', 'range', 'color', 'file', 'image', 'reset']) {
    assert.ok(textRule.includes(`:not([type=${type}])`), type);
  }
  assert.match(placeholderRule, /::placeholder \{ -webkit-text-fill-color: currentcolor !important; \}$/);
  assert.match(pickedRule, /^:is\(select, input\[type=date\].*\):not\(\[data-stepcast-uncover-test\]\) \{ color: transparent !important; -webkit-text-fill-color: transparent !important;/);
  // The frames are asked about every field the stylesheet covers.
  for (const part of ['textarea', 'select', 'input[type=date]', 'input:not([type=hidden])']) assert.ok(COVERABLE.includes(part), part);
});

test('fields are covered during the capture, in every frame, as a user stylesheet, and uncovered after', async () => {
  const mask = new FieldMask();
  const covered = await mask.around(3, async () => fake.sheets);
  await tick();
  assert.equal(covered, 1);
  assert.equal(fake.sheets, 0);
  assert.deepEqual(fake.log, [
    ['insert', { tabId: 3, allFrames: true }, 'USER'],
    ['remove', { tabId: 3, allFrames: true }, 'USER'],
    // And off the top document on its own, so a frame that refuses keeps nothing there.
    ['remove', { tabId: 3 }, 'USER'],
  ]);
});

test('a capture that fails is uncovered too', async () => {
  const mask = new FieldMask();
  await assert.rejects(
    mask.around(3, async () => {
      throw new Error('capture failed');
    }),
    /capture failed/,
  );
  await tick();
  assert.equal(fake.sheets, 0);
});

test('captures that overlap share one covering, which comes off after the last', async () => {
  const mask = new FieldMask();
  const first = deferred();
  const a = mask.around(3, () => first.promise);
  const b = mask.around(3, async () => fake.sheets);
  assert.equal(await b, 1);
  assert.equal(fake.sheets, 1, 'still covered for the first');
  first.resolve('done');
  await a;
  await tick();
  assert.equal(fake.sheets, 0);
  assert.deepEqual(fake.log.map(([what]) => what), ['insert', 'remove', 'remove']);
});

test('a page that does not answer in time is not captured, and is uncovered once the cover went in', async () => {
  const mask = new FieldMask({ timeoutMs: 10 });
  fake.insertGate = deferred();
  let captured = false;
  await assert.rejects(
    mask.around(3, async () => {
      captured = true;
    }),
    (error) => error instanceof FieldsUncovered,
  );
  assert.equal(captured, false);
  assert.deepEqual(fake.log.map(([what]) => what), ['insert'], 'the removal waits for the insert');
  fake.insertGate.resolve();
  for (let i = 0; i < 5; i += 1) await tick();
  assert.equal(fake.sheets, 0);
  assert.deepEqual(fake.log.map(([what]) => what), ['insert', 'remove', 'remove']);
});

test('a page no extension may script is captured as it is; one this extension was not given access to is not', async () => {
  const mask = new FieldMask();
  fake.insertError = new Error('Cannot access a chrome:// URL');
  fake.tab.url = 'chrome://settings/';
  assert.equal(await mask.around(3, async () => 'captured'), 'captured');
  fake.tab.url = 'https://shop.test/checkout';
  fake.insertError = new Error('Cannot access contents of the page. Extension manifest must request permission to access the respective host.');
  await assert.rejects(mask.around(3, async () => 'captured'), (error) => error instanceof FieldsUncovered);
});

test('the tab on screen is captured as a JPEG at the quality asked for', async () => {
  const capture = new VisibleTabCapture({ minIntervalMs: 0 });
  assert.equal(await capture.capture(3, { quality: 90 }, 1000), '/9j/AA==');
  assert.deepEqual(fake.log[0].slice(0, 3), ['capture', 9, { format: 'jpeg', quality: 90 }]);
});

test('the shown tab of a minimised window is skipped, not captured', async () => {
  globalThis.chrome.windows = { get: async (id) => ({ id, state: id === 9 ? 'minimized' : 'normal' }) };
  const capture = new VisibleTabCapture({ minIntervalMs: 0 });
  await assert.rejects(capture.capture(3, { quality: 90 }, 1000), (error) => error instanceof ShotSkipped && error.message === NOT_SHOWN);
  assert.equal(fake.log.filter(([kind]) => kind === 'capture').length, 0);
  // Restored, it is captured.
  globalThis.chrome.windows = { get: async (id) => ({ id, state: 'normal' }) };
  assert.equal(await capture.capture(3, { quality: 90 }, 1000), '/9j/AA==');
});

test('a tab that is not the one its window shows is skipped, not captured', async () => {
  const capture = new VisibleTabCapture({ minIntervalMs: 0 });
  fake.tab.active = false;
  await assert.rejects(capture.capture(3, { quality: 90 }, 1000), (error) => error instanceof ShotSkipped && error.message === NOT_SHOWN);
  assert.deepEqual(fake.log, []);
  await assert.rejects(capture.capture(4, { quality: 90 }, 1000), /the tab had closed/);
});

test('a switch to another tab during the capture drops it', async () => {
  const capture = new VisibleTabCapture({ minIntervalMs: 0 });
  fake.duringCapture = () => {
    fake.tab.active = false;
  };
  await assert.rejects(capture.capture(3, { quality: 90 }, 1000), (error) => error instanceof ShotSkipped);
});

test('captures are spaced out to stay within Chrome’s two a second, and a failed one keeps its place', async () => {
  const capture = new VisibleTabCapture({ minIntervalMs: 60 });
  let fail = true;
  chrome.tabs.captureVisibleTab = async (windowId) => {
    fake.log.push(['capture', windowId, null, Date.now()]);
    if (fail) {
      fail = false;
      throw new Error('This request exceeds the MAX_CAPTURE_VISIBLE_TAB_CALLS_PER_SECOND quota.');
    }
    return 'data:image/jpeg;base64,AA==';
  };
  const results = await Promise.allSettled([1, 2, 3].map(() => capture.capture(3, { quality: 90 }, 1000)));
  assert.equal(results[0].status, 'rejected');
  assert.match(results[0].reason.message, /could not capture the tab \(This request exceeds/);
  assert.deepEqual(results.slice(1).map((r) => r.value), ['AA==', 'AA==']);
  const times = fake.log.map((entry) => entry[3]);
  assert.ok(times[1] - times[0] >= 55 && times[2] - times[1] >= 55, times.join());
});

test('the capture runs inside the covering, after its turn came', async () => {
  const capture = new VisibleTabCapture({ minIntervalMs: 0 });
  const mask = new FieldMask();
  await capture.capture(3, { quality: 90 }, 1000, (take) => mask.around(3, take));
  await tick();
  assert.deepEqual(fake.log.map(([what]) => what), ['insert', 'capture', 'remove', 'remove']);
});

test('the capture can wait for a frame painted with the fields covered', async () => {
  const painted = [];
  chrome.scripting.executeScript = async (injection) => {
    if (injection.func.name === 'nextPaint') painted.push([injection.target, injection.func.name, fake.sheets, injection.injectImmediately]);
    return [{ result: injection.func.name === 'foreignUncovered' ? 0 : true }];
  };
  const mask = new FieldMask();
  await mask.around(3, async () => 'captured', { waitForPaint: true });
  assert.deepEqual(painted, [[{ tabId: 3 }, 'nextPaint', 1, true]]);
  // A page that never paints (hidden) holds the capture only briefly.
  chrome.scripting.executeScript = async ({ func }) => (func.name === 'foreignUncovered' ? [{ result: 0 }] : new Promise(() => {}));
  const quick = new FieldMask({ paintTimeoutMs: 10 });
  assert.equal(await quick.around(3, async () => 'captured', { waitForPaint: true }), 'captured');
});

test('a capture whose caller gave up waiting for its turn is not taken later', async () => {
  const capture = new VisibleTabCapture({ minIntervalMs: 80 });
  await capture.capture(3, { quality: 90 }, 1000);
  await assert.rejects(capture.capture(3, { quality: 90 }, 10), /timed out/);
  await new Promise((resolve) => setTimeout(resolve, 120));
  assert.equal(fake.log.filter(([what]) => what === 'capture').length, 1);
});

test('where some frame refuses the stylesheet, the top document is covered', async () => {
  const insert = chrome.scripting.insertCSS;
  chrome.scripting.insertCSS = async (injection) => {
    if (injection.target.allFrames) {
      fake.log.push(['refused', injection.target]);
      throw new Error('Cannot access contents of the page');
    }
    return insert(injection);
  };
  const mask = new FieldMask();
  assert.equal(await mask.around(3, async () => fake.sheets), 1);
  await tick();
  assert.equal(fake.sheets, 0);
  assert.deepEqual(fake.log.map(([what, target]) => `${what} ${target.allFrames ? 'all' : 'top'}`), [
    'refused all',
    'insert top',
    'remove all',
    'remove top',
  ]);
});

test('a capture that needs the fields covered is refused when they could not be', async () => {
  const mask = new FieldMask({ timeoutMs: 10 });
  fake.insertGate = deferred();
  await assert.rejects(mask.around(3, async () => 'captured', { required: true }), /typed values could not be hidden/);
  fake.insertGate.resolve();
  for (let i = 0; i < 5; i += 1) await tick();
  assert.equal(fake.sheets, 0, 'and uncovered once the cover went in');
});

test('a capture that needs a frame painted with the fields covered is refused when none comes', async () => {
  chrome.scripting.executeScript = () => new Promise(() => {});
  const mask = new FieldMask({ paintTimeoutMs: 10 });
  await assert.rejects(mask.around(3, async () => 'captured', { waitForPaint: true, required: true }), /did not paint with its typed values hidden/);
  await tick();
  assert.equal(fake.sheets, 0);
});

test('the covering turns off the page’s own colour transitions, and leaves its animations be', () => {
  const [text, , picked] = MASK_CSS.split('\n');
  assert.match(picked, /transition: none !important;/);
  assert.match(text, /transition: none !important;/);
  assert.doesNotMatch(MASK_CSS, /animation/);
});

test('each covering names an uncover attribute of its own, and takes off the very sheet it put in', async () => {
  const names = new Set(Array.from({ length: 20 }, uncoverAttribute));
  assert.equal(names.size, 20);
  for (const name of names) assert.match(name, /^data-stepcast-uncover-[a-z0-9]+$/);
  const sheets = [];
  chrome.scripting.insertCSS = async (injection) => sheets.push(['insert', injection.css]);
  chrome.scripting.removeCSS = async (injection) => sheets.push(['remove', injection.css]);
  const mask = new FieldMask();
  await mask.around(3, async () => {});
  await mask.around(3, async () => {});
  await tick();
  const inserted = sheets.filter(([what]) => what === 'insert').map(([, css]) => css);
  assert.equal(inserted.length, 2);
  for (const css of inserted) assert.ok(sheets.some(([what, removed]) => what === 'remove' && removed === css), 'each sheet comes off');
  assert.notEqual(inserted[0], inserted[1], 'the next covering has another name');
});

test('a covering left by a worker that stopped mid-capture is taken off from its note', async () => {
  const stored = {};
  chrome.storage = {
    session: {
      async get(key) {
        return key in stored ? { [key]: stored[key] } : {};
      },
      async set(items) {
        Object.assign(stored, items);
      },
      async remove(key) {
        delete stored[key];
      },
    },
  };
  const removed = [];
  chrome.scripting.removeCSS = async (injection) => removed.push(injection.css);
  const gate = deferred();
  const mask = new FieldMask();
  const capture = mask.around(3, () => gate.promise);
  await tick();
  const css = stored['cover-tab-3'];
  assert.match(css, /data-stepcast-uncover-[a-z0-9]+/);
  // A new worker, which knows only the note.
  await uncoverTab(3);
  assert.ok(removed.includes(css));
  assert.equal(stored['cover-tab-3'], undefined);
  gate.resolve();
  await capture;
});

/** A frame of fields for the covering to ask about: `secret` says which content/fields.js finds secret. */
function frameWith(fields) {
  const elements = fields.map(({ name, secret, throws = false, value = '' }) => ({
    name,
    secret,
    throws,
    value,
    attrs: {},
    setAttribute(attr, value) {
      this.attrs[attr] = value;
    },
    removeAttribute(attr) {
      delete this.attrs[attr];
    },
  }));
  const frame = {
    elements,
    globals: {
      // What the injected functions keep in the frame's isolated world.
      __stepcastRead: undefined,
      __stepcastMarked: undefined,
      __stepcastFields: {
        mode: { showSecrets: false },
        isSecretValue: (el) => {
          if (el.throws) throw new Error('could not read it');
          return el.secret;
        },
      },
    },
    /** Runs a function injected with chrome.scripting.executeScript in this frame. */
    run(func, args) {
      const saved = { document: globalThis.document, own: {} };
      for (const key of Object.keys(frame.globals)) saved.own[key] = globalThis[key];
      Object.assign(globalThis, frame.globals);
      globalThis.document = {
        querySelectorAll: (selector) => (selector.startsWith('[') ? elements.filter((el) => selector.slice(1, -1) in el.attrs) : elements),
      };
      try {
        return func(...args);
      } finally {
        for (const key of Object.keys(frame.globals)) {
          frame.globals[key] = globalThis[key];
          globalThis[key] = saved.own[key];
        }
        if (globalThis.__stepcastUncovered !== undefined) {
          frame.globals.__stepcastUncovered = globalThis.__stepcastUncovered;
          delete globalThis.__stepcastUncovered;
        }
        globalThis.document = saved.document;
      }
    },
  };
  return frame;
}

const uncovered = (frame) => frame.elements.filter((el) => Object.keys(el.attrs).some((name) => name.startsWith(UNCOVER_PREFIX))).map((el) => el.name);

/** A host that masks the values `secret` holds, and says what it was asked. */
function fakeHost(secret = (value) => value.includes('secret')) {
  const host = {
    asked: [],
    classify: async (tabId, values) => {
      host.asked.push([tabId, values]);
      return values.map(secret);
    },
  };
  return host;
}

test('fields the host would mask, and secret ones, stay covered: the others get the covering’s uncover attribute for the capture', async () => {
  const frame = frameWith([
    { name: 'search', secret: false, value: 'blue mug' },
    { name: 'note', secret: false, value: 'a secret plan' },
    { name: 'password', secret: true, value: 'hunter2' },
    { name: 'card', secret: true, value: '4111' },
    { name: 'unreadable', secret: false, throws: true },
  ]);
  const scripts = [];
  chrome.scripting.executeScript = async ({ target, func, args, injectImmediately }) => {
    scripts.push([func.name, target, injectImmediately]);
    return [{ frameId: 0, result: frame.run(func, args) }];
  };
  let css = null;
  const insert = chrome.scripting.insertCSS;
  chrome.scripting.insertCSS = async (injection) => {
    css = injection.css;
    return insert(injection);
  };
  const host = fakeHost();
  const mask = new FieldMask({ classify: host.classify });
  const during = await mask.around(3, async () => uncovered(frame));
  // Secret fields are never sent; one whose reading failed stays covered: fail closed.
  assert.deepEqual(host.asked, [[3, ['blue mug', 'a secret plan']]]);
  assert.deepEqual(during, ['search']);
  const name = Object.keys(frame.elements[0].attrs)[0];
  assert.match(name, /^data-stepcast-uncover-[a-z0-9]+$/);
  assert.ok(css.includes(`:not([${name}])`), 'the stylesheet leaves out what has that attribute');
  for (let i = 0; i < 5; i += 1) await tick();
  assert.deepEqual(uncovered(frame), [], 'taken off after the capture');
  assert.deepEqual(scripts, [
    ['readOrdinaryFields', { tabId: 3, allFrames: true }, true],
    ['uncoverFields', { tabId: 3, frameIds: [0] }, true],
    ['foreignUncovered', { tabId: 3, allFrames: true }, true],
    ['recoverFields', { tabId: 3, allFrames: true }, true],
  ]);
});

test('the fields uncovered are exactly those the host does not mask, for every value of the shared table', async () => {
  const { values } = JSON.parse(readFileSync(new URL('../../tests/fixtures/screenshot-cover-values.json', import.meta.url), 'utf8'));
  // Which the host masks is its own business (src/host/store.rs tests it against the steps): here, every other one.
  const flagged = new Set(values.filter((_, i) => i % 2 === 0));
  const frame = frameWith(values.map((value, i) => ({ name: String(i), secret: false, value })));
  chrome.scripting.executeScript = async ({ func, args }) => [{ frameId: 0, result: frame.run(func, args) }];
  const host = fakeHost((value) => flagged.has(value));
  const shown = await new FieldMask({ classify: host.classify }).around(3, async () => uncovered(frame));
  const asked = host.asked.flatMap(([, sent]) => sent);
  // Up to the cap on how many one request asks about; the rest stay covered.
  assert.deepEqual(asked, values.slice(0, MAX_CLASSIFY_VALUES));
  assert.deepEqual(shown, values.slice(0, MAX_CLASSIFY_VALUES).map((value, i) => [value, i]).filter(([value]) => !flagged.has(value)).map(([, i]) => String(i)));
});

test('without an answer from the host, every field stays covered', async () => {
  for (const [name, classify] of [
    ['no host', undefined],
    ['the host says nothing', async () => null],
    ['an answer of another length', async () => [false]],
    ['the request fails', async () => { throw new Error('the stepcast app disconnected'); }],
    ['the answer comes too late', (_, values) => new Promise((resolve) => setTimeout(() => resolve(values.map(() => false)), 60))],
  ]) {
    const frame = frameWith([{ name: 'search', secret: false, value: 'blue mug' }, { name: 'q', secret: false, value: 'mug' }]);
    chrome.scripting.executeScript = async ({ func, args }) => [{ frameId: 0, result: frame.run(func, args) }];
    const mask = new FieldMask({ classify, classifyTimeoutMs: 20 });
    assert.deepEqual(await mask.around(3, async () => uncovered(frame)), [], name);
    await new Promise((resolve) => setTimeout(resolve, 80));
    assert.deepEqual(uncovered(frame), [], `${name}: nothing later either`);
  }
});

test('a field the page changed after it was read stays covered; one too long to ask about too', async () => {
  const frame = frameWith([
    { name: 'search', secret: false, value: 'blue mug' },
    { name: 'long', secret: false, value: 'x'.repeat(MAX_CLASSIFY_CHARS + 1) },
  ]);
  chrome.scripting.executeScript = async ({ func, args }) => [{ frameId: 0, result: frame.run(func, args) }];
  const classify = async (tabId, values) => {
    // The page writes a card number into the field while the host is asked.
    frame.elements[0].value = '4111 1111 1111 1111';
    return values.map(() => false);
  };
  const shown = await new FieldMask({ classify }).around(3, async () => uncovered(frame));
  assert.deepEqual(shown, []);
});

test('each frame uncovers its own fields', async () => {
  const frames = new Map([
    [0, frameWith([{ name: 'top', secret: false, value: 'blue mug' }])],
    [5, frameWith([{ name: 'child', secret: false, value: 'red mug' }, { name: 'child secret', secret: false, value: 'secret' }])],
  ]);
  chrome.scripting.executeScript = async ({ target, func, args }) => {
    const ids = target.frameIds ?? [...frames.keys()];
    return ids.map((frameId) => ({ frameId, result: frames.get(frameId).run(func, args) }));
  };
  const host = fakeHost();
  const shown = await new FieldMask({ classify: host.classify }).around(3, async () => [...frames.values()].flatMap(uncovered));
  assert.deepEqual(host.asked, [[3, ['blue mug', 'red mug', 'secret']]]);
  assert.deepEqual(shown, ['top', 'child']);
});

test('a shot is dropped when the page copied the covering’s mark onto a field of its own during the capture', async () => {
  const frame = frameWith([
    { name: 'search', secret: false, value: 'blue mug' },
    { name: 'password', secret: true },
  ]);
  chrome.scripting.executeScript = async ({ func, args }) => [{ frameId: 0, result: frame.run(func, args) }];
  const mask = new FieldMask({ classify: fakeHost().classify });
  await assert.rejects(
    mask.around(3, async () => {
      // The page saw the name come on the search box, and gives it to the password field.
      const name = Object.keys(frame.elements[0].attrs)[0];
      frame.elements[1].setAttribute(name, '');
      return 'captured';
    }),
    /gave the covering's mark to a field of its own/,
  );
  // A frame that cannot be checked in time drops the shot too, and says so.
  chrome.scripting.executeScript = async ({ func, args }) => (func.name === 'foreignUncovered' ? new Promise(() => {}) : [{ frameId: 0, result: frame.run(func, args) }]);
  await assert.rejects(new FieldMask({ classify: fakeHost().classify, checkTimeoutMs: 10 }).around(3, async () => 'captured'), /could not check/);
  chrome.scripting.executeScript = async ({ func, args }) => {
    if (func.name === 'foreignUncovered') throw new Error('Frame with ID 0 was removed.');
    return [{ frameId: 0, result: frame.run(func, args) }];
  };
  await assert.rejects(new FieldMask({ classify: fakeHost().classify }).around(3, async () => 'captured'), /could not check/);
});

test('with no field uncovered there is nothing to check after the capture', async () => {
  const frame = frameWith([{ name: 'password', secret: true, value: 'hunter2' }]);
  const scripts = [];
  chrome.scripting.executeScript = async ({ func, args }) => {
    scripts.push(func.name);
    if (func.name === 'foreignUncovered') throw new Error('not expected');
    return [{ frameId: 0, result: frame.run(func, args) }];
  };
  assert.equal(await new FieldMask({ classify: fakeHost().classify }).around(3, async () => 'captured'), 'captured');
  assert.equal(scripts.includes('foreignUncovered'), false);
});

test('a frame that does not read its fields in time keeps all of them covered, and one answering late uncovers none', async () => {
  const frame = frameWith([{ name: 'search', secret: false, value: 'blue mug' }]);
  const late = deferred();
  const pending = [];
  chrome.scripting.executeScript = async ({ func, args }) => {
    if (func.name === 'readOrdinaryFields') {
      pending.push(late.promise.then(() => frame.run(func, args)));
      return pending.at(-1).then((result) => [{ frameId: 0, result }]);
    }
    return [{ frameId: 0, result: frame.run(func, args) }];
  };
  const mask = new FieldMask({ classify: fakeHost().classify, classifyTimeoutMs: 10 });
  assert.deepEqual(await mask.around(3, async () => uncovered(frame)), []);
  for (let i = 0; i < 5; i += 1) await tick();
  late.resolve();
  await Promise.all(pending);
  for (let i = 0; i < 5; i += 1) await tick();
  assert.deepEqual(uncovered(frame), [], 'the covering came off before it answered');
});

test('a frame without content/fields.js keeps all its fields covered', async () => {
  const frame = frameWith([{ name: 'search', secret: false, value: 'blue mug' }]);
  delete frame.globals.__stepcastFields;
  chrome.scripting.executeScript = async ({ func, args }) => [{ frameId: 0, result: frame.run(func, args) }];
  const mask = new FieldMask({ classify: fakeHost().classify });
  assert.deepEqual(await mask.around(3, async () => uncovered(frame)), []);
});

test('selected text in a covered field is transparent too, whatever ::selection colour the page gives it', () => {
  const selection = MASK_CSS.split('\n').find((rule) => rule.includes('::selection'));
  assert.match(selection, /, textarea\):not\(\[data-stepcast-uncover-test\]\)::selection \{ color: transparent !important; -webkit-text-fill-color: transparent !important; text-shadow: none !important; \}/);
});

/** What a value shows as under the covering: the reviewer's must-cover list, and plain text that must show. */
test('a frame whose classifier is not of a recording with redaction on uncovers nothing', async () => {
  for (const mode of [{ showSecrets: true }, undefined]) {
    const frame = frameWith([{ name: 'search', secret: false, value: 'blue mug' }]);
    frame.globals.__stepcastFields.mode = mode;
    chrome.scripting.executeScript = async ({ func, args }) => [{ frameId: 0, result: frame.run(func, args) }];
    assert.deepEqual(await new FieldMask({ classify: fakeHost().classify }).around(3, async () => uncovered(frame)), [], JSON.stringify(mode));
  }
});

test('a date, month or time picker that is not secret shows, without asking the host', async () => {
  const frame = frameWith([
    { name: 'date', secret: false, value: '2026-12-27' },
    { name: 'month', secret: false, value: '2026-12' },
    { name: 'local', secret: false, value: '2026-12-27T10:30' },
    { name: 'secret date', secret: true, value: '2026-12-27' },
  ]);
  frame.elements[0].type = 'date';
  frame.elements[1].type = 'month';
  frame.elements[2].type = 'datetime-local';
  frame.elements[3].type = 'date';
  chrome.scripting.executeScript = async ({ func, args }) => [{ frameId: 0, result: frame.run(func, args) }];
  const host = fakeHost();
  assert.deepEqual(await new FieldMask({ classify: host.classify }).around(3, async () => uncovered(frame)), ['date', 'month', 'local']);
  assert.deepEqual(host.asked, []);
});

test('every covering a stopped worker left noted is taken off, whatever else was noted for its tab', async () => {
  const stored = { 'cover-tab-4': 'a { color: red }', 'cover-tab-7': 'b { color: red }', 'attached-tab-9': true };
  chrome.storage = {
    session: {
      async get(key) {
        if (key === null) return { ...stored };
        return key in stored ? { [key]: stored[key] } : {};
      },
      async set(items) {
        Object.assign(stored, items);
      },
      async remove(key) {
        delete stored[key];
      },
    },
  };
  const removed = [];
  chrome.scripting.removeCSS = async (injection) => removed.push([injection.target.tabId, injection.css]);
  await uncoverLeftTabs();
  assert.ok(removed.some(([tab, css]) => tab === 4 && css === 'a { color: red }'));
  assert.ok(removed.some(([tab, css]) => tab === 7 && css === 'b { color: red }'));
  assert.deepEqual(Object.keys(stored), ['attached-tab-9']);
});

test('the page scripts that leave the uncover attribute out match it by UNCOVER_PREFIX, which they cannot import', () => {
  for (const path of ['../content/replay.js', '../content/settle.js']) {
    const code = readFileSync(new URL(path, import.meta.url), 'utf8');
    const prefixes = [...code.matchAll(/startsWith\('(data-stepcast-uncover[^']*)'\)/g)].map((match) => match[1]);
    assert.ok(prefixes.length > 0, path);
    for (const prefix of prefixes) assert.equal(prefix, UNCOVER_PREFIX, path);
  }
});
