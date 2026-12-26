// chrome.webRequest events become the DevTools Protocol network events the
// host redacts and the report reads, and noise is left out.

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';
import { MAX_OPEN_REQUESTS, NetworkLog, headerObject, isNoise, isNoiseEvent, postData, statusProtocol, withoutFragment } from '../src/network-log.js';

let listeners;

beforeEach(() => {
  listeners = {};
  const event = (name) => ({
    addListener: (listener, filter, extra) => (listeners[name] ??= []).push({ listener, filter, extra }),
    removeListener: (listener) => {
      listeners[name] = listeners[name].filter((entry) => entry.listener !== listener);
    },
  });
  globalThis.chrome = {
    runtime: { getURL: (path) => `chrome-extension://ours/${path}` },
    webRequest: Object.fromEntries(
      ['onBeforeRequest', 'onSendHeaders', 'onBeforeRedirect', 'onResponseStarted', 'onCompleted', 'onErrorOccurred'].map((name) => [
        name,
        event(name),
      ]),
    ),
  };
});

function fire(name, details) {
  for (const { listener } of listeners[name] ?? []) listener({ tabId: 5, frameId: 0, method: 'GET', type: 'script', ...details });
}

function recording() {
  const events = [];
  const log = new NetworkLog(5, (method, params) => events.push([method, params]));
  log.start();
  return { log, events, methods: () => events.map(([method]) => method) };
}

test('it listens for the tab only, asks for headers and request bodies but no extraHeaders, and stops listening', () => {
  const { log } = recording();
  const all = Object.values(listeners).flat();
  assert.equal(all.length, 6);
  assert.ok(all.every(({ filter }) => filter.tabId === 5 && filter.urls.join() === '<all_urls>'));
  const extras = all.flatMap(({ extra }) => extra ?? []);
  assert.deepEqual([...new Set(extras)].sort(), ['requestBody', 'requestHeaders', 'responseHeaders']);
  assert.deepEqual(listeners.onBeforeRequest[0].extra, ['requestBody']);
  log.stop();
  assert.equal(Object.values(listeners).flat().length, 0);
});

test('a request is one start with its headers, its response and its end', () => {
  const { events, methods } = recording();
  const request = { requestId: '1', url: 'https://a.test/api?k=1', method: 'POST', type: 'xmlhttprequest' };
  fire('onBeforeRequest', request);
  assert.deepEqual(events, [], 'held back until its headers come');
  fire('onSendHeaders', { ...request, requestHeaders: [{ name: 'Authorization', value: 'Bearer x' }, { name: 'Accept', value: '*/*' }] });
  fire('onResponseStarted', {
    ...request,
    statusCode: 404,
    statusLine: 'HTTP/1.1 404 Not Found',
    fromCache: false,
    responseHeaders: [{ name: 'Content-Type', value: 'application/json; charset=utf-8' }, { name: 'X-A', value: '1' }, { name: 'X-A', value: '2' }],
  });
  fire('onCompleted', { ...request, statusCode: 404 });
  assert.deepEqual(methods(), ['Network.requestWillBeSent', 'Network.responseReceived', 'Network.loadingFinished']);
  assert.deepEqual(events[0][1], {
    requestId: 'webrequest-1',
    type: 'XHR',
    request: { url: request.url, method: 'POST', headers: { Authorization: 'Bearer x', Accept: '*/*' } },
  });
  assert.deepEqual(events[1][1].response, {
    url: request.url,
    status: 404,
    statusText: 'Not Found',
    headers: { 'Content-Type': 'application/json; charset=utf-8', 'X-A': '1\n2' },
    mimeType: 'application/json',
    fromDiskCache: false,
    protocol: 'http/1.1',
  });
  assert.deepEqual(events[2][1], { requestId: 'webrequest-1' });
});

test("a request carries its initiator, its body, and the server's address and protocol", () => {
  const { events } = recording();
  const request = { requestId: '2', url: 'https://a.test/login', method: 'POST', type: 'xmlhttprequest', initiator: 'https://a.test' };
  const raw = new TextEncoder().encode('{"user":"sam","password":"hunter2"}');
  fire('onBeforeRequest', { ...request, requestBody: { raw: [{ bytes: raw.slice(0, 10).buffer }, { bytes: raw.slice(10).buffer }] } });
  fire('onSendHeaders', { ...request, requestHeaders: [] });
  fire('onResponseStarted', { ...request, statusCode: 200, statusLine: 'HTTP/2 200', ip: '203.0.113.9', responseHeaders: [] });
  assert.deepEqual(events[0][1], {
    requestId: 'webrequest-2',
    type: 'XHR',
    request: { url: request.url, method: 'POST', headers: {}, hasPostData: true, postData: '{"user":"sam","password":"hunter2"}' },
    initiator: { type: 'other', url: 'https://a.test' },
  });
  assert.equal(events[1][1].response.remoteIPAddress, '203.0.113.9');
  assert.equal(events[1][1].response.protocol, 'http/2');
  assert.equal(events[1][1].response.statusText, '');
});

test('request bodies are sent as the debugger sends them: up to 64 KiB of UTF-8, form data encoded, files never', () => {
  const bytes = (text) => ({ bytes: new TextEncoder().encode(text).buffer });
  assert.deepEqual(postData({ formData: { q: ['a b'], tag: ['x', 'y&z'] } }), { hasPostData: true, postData: 'q=a+b&tag=x&tag=y%26z' });
  assert.deepEqual(postData({ raw: [bytes('ok')] }), { hasPostData: true, postData: 'ok' });
  assert.deepEqual(postData({ raw: [{ bytes: new Uint8Array(64 * 1024 + 1).buffer }] }), { hasPostData: true });
  assert.deepEqual(postData({ raw: [{ bytes: new Uint8Array(64 * 1024).buffer }] }).postData.length, 64 * 1024);
  assert.deepEqual(postData({ raw: [{ bytes: new Uint8Array([0xff, 0xfe]).buffer }] }), { hasPostData: true });
  assert.deepEqual(postData({ raw: [bytes('a'), { file: '/Users/sam/secret.pdf' }] }), { hasPostData: true });
  assert.deepEqual(postData({ error: 'Unknown error.' }), { hasPostData: true });
  assert.equal(postData(undefined), null);
  assert.equal(postData({ raw: [] }), null);
  assert.equal(statusProtocol('HTTP/1.1 200 OK'), 'http/1.1');
  assert.equal(statusProtocol('HTTP/1.0 404'), 'http/1.0');
  assert.equal(statusProtocol(''), null);
  assert.equal(statusProtocol(undefined), null);
});

test('a redirect keeps the body of the hop it led to, not the one before', () => {
  const { events } = recording();
  const first = { requestId: '3', url: 'https://a.test/form', method: 'POST', type: 'main_frame' };
  fire('onBeforeRequest', { ...first, requestBody: { formData: { a: ['1'] } } });
  fire('onSendHeaders', { ...first, requestHeaders: [] });
  fire('onBeforeRedirect', { ...first, statusCode: 303, statusLine: 'HTTP/1.1 303 See Other', redirectUrl: 'https://a.test/done', responseHeaders: [] });
  const next = { ...first, url: 'https://a.test/done', method: 'GET' };
  fire('onBeforeRequest', next);
  fire('onSendHeaders', { ...next, requestHeaders: [] });
  assert.equal(events[0][1].request.postData, 'a=1');
  assert.equal('postData' in events[1][1].request, false);
  assert.equal(events[1][1].redirectResponse.status, 303);
});

test('a redirect keeps the request and carries its response into the next hop', () => {
  const { events, methods } = recording();
  const first = { requestId: '2', url: 'https://a.test/old', type: 'main_frame' };
  fire('onBeforeRequest', first);
  fire('onSendHeaders', { ...first, requestHeaders: [] });
  fire('onBeforeRedirect', { ...first, statusCode: 301, redirectUrl: 'https://a.test/new', responseHeaders: [{ name: 'Location', value: '/new' }] });
  const second = { ...first, url: 'https://a.test/new' };
  fire('onBeforeRequest', second);
  fire('onSendHeaders', { ...second, requestHeaders: [] });
  fire('onCompleted', second);
  assert.deepEqual(methods(), ['Network.requestWillBeSent', 'Network.requestWillBeSent', 'Network.loadingFinished']);
  assert.equal(events[0][1].documentURL, 'https://a.test/old');
  assert.equal(events[1][1].request.url, 'https://a.test/new');
  assert.equal(events[1][1].redirectResponse.status, 301);
  assert.deepEqual(events[1][1].redirectResponse.headers, { Location: '/new' });
});

test('a request that fails before its headers is still announced, and a cancelled one is not a failure', () => {
  const { events, methods } = recording();
  fire('onBeforeRequest', { requestId: '3', url: 'https://blocked.test/x.js' });
  fire('onErrorOccurred', { requestId: '3', url: 'https://blocked.test/x.js', error: 'net::ERR_BLOCKED_BY_CLIENT' });
  fire('onBeforeRequest', { requestId: '4', url: 'https://a.test/slow' });
  fire('onErrorOccurred', { requestId: '4', url: 'https://a.test/slow', error: 'net::ERR_ABORTED' });
  assert.deepEqual(methods(), ['Network.requestWillBeSent', 'Network.loadingFailed', 'Network.requestWillBeSent', 'Network.loadingFailed']);
  assert.deepEqual(events[0][1].request.headers, {});
  assert.deepEqual(events[1][1], { requestId: 'webrequest-3', errorText: 'net::ERR_BLOCKED_BY_CLIENT', canceled: false });
  assert.equal(events[3][1].canceled, true);
});

test('noise is left out: data: and blob: URLs, other extensions, and requests their frames make', () => {
  const { events } = recording();
  fire('onBeforeRequest', { requestId: '5', url: 'data:image/png;base64,AAAA' });
  fire('onBeforeRequest', { requestId: '6', url: 'blob:https://a.test/1' });
  fire('onBeforeRequest', { requestId: '7', url: 'chrome-extension://other/frame.html' });
  fire('onBeforeRequest', { requestId: '8', url: 'https://vault.test/sync', initiator: 'chrome-extension://other' });
  for (const id of ['5', '6', '7', '8']) fire('onCompleted', { requestId: id, url: 'x' });
  assert.deepEqual(events, []);
  assert.equal(isNoise('chrome-extension://ours/popup.html'), false, 'our own extension is not noise');
  assert.equal(isNoise('https://a.test/data:x'), false);
  assert.equal(isNoiseEvent({ request: { url: 'https://a.test/' }, initiator: { type: 'script', url: 'chrome-extension://other/x.js' } }), true);
  assert.equal(isNoiseEvent({ request: { url: 'https://a.test/' }, documentURL: 'https://a.test/' }), false);
});

test('a redirect to noise ends the request at its redirect', () => {
  const { methods } = recording();
  const request = { requestId: '9', url: 'https://a.test/img' };
  fire('onBeforeRequest', request);
  fire('onSendHeaders', { ...request, requestHeaders: [] });
  fire('onBeforeRedirect', { ...request, statusCode: 302, responseHeaders: [] });
  fire('onBeforeRequest', { ...request, url: 'data:image/gif;base64,R0' });
  assert.deepEqual(methods(), ['Network.requestWillBeSent', 'Network.responseReceived', 'Network.loadingFinished']);
});

test('after stopNew the requests already started are followed to their end, new ones are not, then it stops listening', () => {
  const { log, methods } = recording();
  fire('onBeforeRequest', { requestId: '10', url: 'https://a.test/a' });
  fire('onSendHeaders', { requestId: '10', url: 'https://a.test/a', requestHeaders: [] });
  // Started before the debugger's events were taken, announced after: still this log's.
  fire('onBeforeRequest', { requestId: '11', url: 'https://a.test/b' });
  log.stopNew();
  fire('onSendHeaders', { requestId: '11', url: 'https://a.test/b', requestHeaders: [] });
  fire('onBeforeRequest', { requestId: '12', url: 'https://a.test/c' });
  fire('onCompleted', { requestId: '12', url: 'https://a.test/c' });
  fire('onCompleted', { requestId: '10', url: 'https://a.test/a' });
  assert.ok(log.listening);
  fire('onErrorOccurred', { requestId: '11', url: 'https://a.test/b', error: 'net::ERR_ABORTED' });
  assert.deepEqual(methods(), ['Network.requestWillBeSent', 'Network.requestWillBeSent', 'Network.loadingFinished', 'Network.loadingFailed']);
  assert.equal(log.listening, false);
});

test('requests in flight are capped', () => {
  const { log } = recording();
  for (let i = 0; i < MAX_OPEN_REQUESTS + 10; i += 1) fire('onBeforeRequest', { requestId: String(i), url: `https://a.test/${i}` });
  assert.equal(log.requests.size, MAX_OPEN_REQUESTS);
});

test('a page change is a new document only when the tab requested it', () => {
  const { log } = recording();
  fire('onBeforeRequest', { requestId: '20', url: 'https://a.test/next', type: 'main_frame' });
  assert.equal(log.takeDocument('https://a.test/next#section'), true);
  assert.equal(log.takeDocument('https://a.test/next'), false, 'taken once');
  assert.equal(log.takeDocument('https://a.test/other'), false);
  assert.equal(withoutFragment('https://a.test/#x'), 'https://a.test/');
});

test('headers keep repeats, and leave out what is not text', () => {
  assert.deepEqual(
    headerObject([{ name: 'Set-Cookie', value: 'a=1' }, { name: 'Set-Cookie', value: 'b=2' }, { name: 'X-Bin', binaryValue: [1, 2] }, null]),
    { 'Set-Cookie': 'a=1\nb=2' },
  );
  assert.deepEqual(headerObject(undefined), {});
});

test('a page Chrome prerenders is not the tab’s, and does not make the next page change a new document', () => {
  const { log, events } = recording();
  fire('onBeforeRequest', { requestId: '30', url: 'https://a.test/b', type: 'main_frame', frameId: 7, documentLifecycle: 'prerender' });
  fire('onSendHeaders', { requestId: '30', url: 'https://a.test/b', type: 'main_frame', frameId: 7, documentLifecycle: 'prerender', requestHeaders: [] });
  assert.deepEqual(events, []);
  assert.equal(log.takeDocument('https://a.test/b'), false);
});
