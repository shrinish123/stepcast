// The response bodies of a tab recorded without the debugger:
// content/page-network.js in a page world of its own (node:vm), what the
// service worker takes of them, and how it matches them to the requests
// chrome.webRequest saw.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { beforeEach, test } from 'node:test';
import vm from 'node:vm';
import { MAX_FINISHED, NetworkLog, pageBody } from '../src/network-log.js';

const SCRIPT = readFileSync(new URL('../content/page-network.js', import.meta.url), 'utf8');
const tick = () => new Promise((resolve) => setImmediate(resolve));
/** Waits until `predicate` holds, or 100 turns of the event loop. */
async function until(predicate) {
  for (let i = 0; i < 100 && !predicate(); i += 1) await tick();
}

/** A page whose fetch answers with `answer(url, init)`, and whose XMLHttpRequest is a stand-in; the bodies the script reports. */
function page(answer) {
  const window = new EventTarget();
  class FakeXhr extends EventTarget {
    open(method, url) {
      this.url = url;
    }
    send() {}
    getResponseHeader(name) {
      return this.headers?.[name.toLowerCase()] ?? null;
    }
    /** Ends as Chrome does, with `fields` (status, responseType, responseText, response, headers). */
    finish(fields) {
      Object.assign(this, { responseURL: this.url, responseType: '', ...fields });
      this.dispatchEvent(new Event('loadend'));
    }
  }
  const fetch = async (input, init) => answer(String(input instanceof Request ? input.url : input), init);
  const context = vm.createContext({ window, fetch, XMLHttpRequest: FakeXhr, EventTarget, Event, CustomEvent, Headers, Response, Request, TextDecoder, Uint8Array });
  const bodies = [];
  window.addEventListener('__stepcast-network', (event) => bodies.push(JSON.parse(event.detail)));
  const run = (code) => vm.runInContext(code, context);
  run(SCRIPT);
  return { window, context, run, bodies, fetch, FakeXhr };
}

const answered = (body, type = 'application/json', init = {}) => {
  const response = new Response(body, { headers: { 'content-type': type, ...(init.headers ?? {}) } });
  Object.defineProperty(response, 'url', { value: init.url ?? 'https://a.test/api' });
  return response;
};

let p;

beforeEach(() => {
  p = page((url) => answered('{"ok":true}', 'application/json', { url }));
});

test('a fetch() response is reported from a clone, and the page still reads its own', async () => {
  const text = await p.run('fetch("https://a.test/api", { method: "post" }).then((r) => r.text())');
  assert.equal(text, '{"ok":true}');
  await until(() => p.bodies.length > 0);
  assert.equal(p.bodies.length, 1);
  const [{ t, ...body }] = p.bodies;
  assert.deepEqual(body, { url: 'https://a.test/api', method: 'POST', mimeType: 'application/json', body: '{"ok":true}', size: 11 });
  assert.ok(Number.isFinite(t));
});

test('only text is reported, up to 1 MiB, and not streams of events', async () => {
  const kinds = {
    '/png': () => answered(new Uint8Array([1, 2, 3]), 'image/png'),
    '/sse': () => answered('data: 1\n\n', 'text/event-stream'),
    '/big': () => answered('x'.repeat(1024 * 1024 + 1), 'text/plain'),
    '/said-big': () => answered('small', 'text/plain', { headers: { 'content-length': String(2 * 1024 * 1024) } }),
    '/latin': () => answered(new Uint8Array([0xe9]), 'text/plain'),
    '/gql': () => answered('{"data":{}}', 'application/graphql-response+json'),
  };
  p = page((url) => kinds[new URL(url).pathname]());
  for (const path of Object.keys(kinds)) await p.run(`fetch("https://a.test${path}")`);
  await until(() => p.bodies.length > 0);
  for (let i = 0; i < 20; i += 1) await tick();
  assert.deepEqual(p.bodies.map((b) => b.body), ['{"data":{}}']);
});

test('an XMLHttpRequest of text or JSON is reported when it ends', () => {
  p.run('globalThis.x = new XMLHttpRequest(); x.open("GET", "https://a.test/x"); x.send()');
  p.context.x.finish({ status: 200, responseText: 'hello', headers: { 'content-type': 'text/plain' } });
  p.run('globalThis.j = new XMLHttpRequest(); j.open("PUT", "https://a.test/j"); j.send()');
  p.context.j.finish({ status: 200, responseType: 'json', response: { a: 1 }, headers: { 'content-type': 'application/json' } });
  p.run('globalThis.b = new XMLHttpRequest(); b.open("GET", "https://a.test/b"); b.send()');
  p.context.b.finish({ status: 200, responseType: 'arraybuffer', response: new ArrayBuffer(2), headers: { 'content-type': 'application/json' } });
  p.run('globalThis.e = new XMLHttpRequest(); e.open("GET", "https://a.test/e"); e.send()');
  p.context.e.finish({ status: 0, responseText: '', headers: {} });
  assert.deepEqual(
    p.bodies.map(({ url, method, body }) => [url, method, body]),
    [
      ['https://a.test/x', 'GET', 'hello'],
      ['https://a.test/j', 'PUT', '{"a":1}'],
    ],
  );
});

test('a disarm restores fetch and XMLHttpRequest, and reports nothing more', async () => {
  const { prototype } = p.FakeXhr;
  p.run('globalThis.__stepcastNetwork.disarm()');
  assert.equal(p.run('fetch'), p.fetch);
  assert.equal(p.run('XMLHttpRequest.prototype.open'), prototype.open);
  await p.run('fetch("https://a.test/api")');
  for (let i = 0; i < 5; i += 1) await tick();
  assert.deepEqual(p.bodies, []);
  assert.equal(p.run('globalThis.__stepcastNetwork'), undefined);
  // The relay stopping on its own stops it too.
  p.run(SCRIPT);
  p.window.dispatchEvent(new Event('__stepcast-console-disarm'));
  assert.equal(p.run('fetch'), p.fetch);
  assert.equal(SCRIPT.trimEnd().split('\n').at(-1), '//# sourceURL=stepcast-page-network.js');
});

test('what the page reports is checked before it is taken', () => {
  assert.deepEqual(pageBody({ url: 'https://a.test/x#frag', method: 'post', mimeType: 'text/plain', body: 'é', size: 99, t: 5 }), {
    url: 'https://a.test/x',
    method: 'POST',
    mimeType: 'text/plain',
    body: 'é',
    size: 2,
    t: 5,
  });
  assert.equal(pageBody({ url: 'javascript:alert(1)', body: 'x' }), null);
  assert.equal(pageBody({ url: 'https://a.test/', body: 'x'.repeat(1024 * 1024 + 1) }), null);
  assert.equal(pageBody({ url: 'https://a.test/', body: 'é'.repeat(600 * 1024) }), null, 'over 1 MiB of UTF-8');
  assert.equal(pageBody({ url: 'https://a.test/', body: 3 }), null);
  assert.equal(pageBody({ url: 'https://a.test/', method: 'GET DROP', body: '' }).method, 'GET');
  assert.equal(pageBody(null), null);
});

test('a body is matched to the oldest fetch of its address that ended without one, or else to one under way', () => {
  const listeners = {};
  globalThis.chrome = {
    runtime: { getURL: (path) => `chrome-extension://ours/${path}` },
    webRequest: Object.fromEntries(
      ['onBeforeRequest', 'onSendHeaders', 'onBeforeRedirect', 'onResponseStarted', 'onCompleted', 'onErrorOccurred'].map((name) => [
        name,
        { addListener: (listener) => (listeners[name] ??= []).push(listener), removeListener: () => {} },
      ]),
    ),
  };
  const log = new NetworkLog(5, () => {});
  log.start();
  const fire = (name, details) => listeners[name].forEach((listener) => listener({ tabId: 5, frameId: 0, type: 'xmlhttprequest', method: 'GET', ...details }));
  const request = (id, url, end = true, extra = {}) => {
    fire('onBeforeRequest', { requestId: id, url, ...extra });
    fire('onSendHeaders', { requestId: id, url, requestHeaders: [], ...extra });
    if (end) fire('onCompleted', { requestId: id, url, statusCode: 200, ...extra });
  };
  request('1', 'https://a.test/poll');
  request('2', 'https://a.test/poll');
  request('3', 'https://a.test/img', true, { type: 'image' });
  request('4', 'https://a.test/slow', false);
  assert.equal(log.matchBody('https://a.test/poll', 'GET'), 'webrequest-1');
  assert.equal(log.matchBody('https://a.test/poll', 'GET'), 'webrequest-2');
  assert.equal(log.matchBody('https://a.test/poll', 'GET'), null, 'each request takes one body');
  assert.equal(log.matchBody('https://a.test/poll', 'POST'), null);
  assert.equal(log.matchBody('https://a.test/img', 'GET'), null, 'only fetch() and XMLHttpRequest');
  assert.equal(log.matchBody('https://a.test/slow', 'GET'), 'webrequest-4');
  fire('onCompleted', { requestId: '4', url: 'https://a.test/slow', statusCode: 200 });
  assert.equal(log.matchBody('https://a.test/slow', 'GET'), null, 'its body came while it was under way');
  for (let i = 0; i < MAX_FINISHED + 5; i += 1) request(`m${i}`, `https://a.test/m${i}`);
  assert.equal(log.finishedCount, MAX_FINISHED);
  assert.equal(log.matchBody('https://a.test/m0', 'GET'), null, 'the oldest went');
  assert.equal(log.matchBody(`https://a.test/m${MAX_FINISHED + 4}`, 'GET'), `webrequest-m${MAX_FINISHED + 4}`);
});

test('the relay sends the bodies with the console entries, within its limits', async () => {
  const RELAY = readFileSync(new URL('../content/console-relay.js', import.meta.url), 'utf8');
  const window = new EventTarget();
  const sent = [];
  const chrome = { runtime: { id: 'ours', sendMessage: async (message) => (sent.push(message), { recording: true }) } };
  const context = vm.createContext({ window, chrome, CustomEvent, setTimeout, clearTimeout });
  vm.runInContext(RELAY, context);
  const fire = (name, value) => window.dispatchEvent(new CustomEvent(name, { detail: typeof value === 'string' ? value : JSON.stringify(value) }));
  fire('__stepcast-network', { url: 'https://a.test/x', body: 'ok' });
  fire('__stepcast-network', 'x'.repeat(2 * 1024 * 1024 + 1));
  fire('__stepcast-console', { kind: 'console', type: 'log', args: [] });
  await new Promise((resolve) => setTimeout(resolve, 300));
  assert.equal(sent.length, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(sent[0].bodies)), [{ url: 'https://a.test/x', body: 'ok' }]);
  assert.equal(sent[0].entries.length, 1);
  assert.equal(sent[0].dropped, 0, 'a body too big is not a console message lost');
  vm.runInContext('globalThis.__stepcastConsoleRelay.disarm()', context);
});
