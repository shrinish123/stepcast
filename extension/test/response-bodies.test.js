// Which response bodies are read from the debugger, how they are sent (the
// Network.responseBody params the host redacts and the report reads), and
// the limits that keep a page from making them cost without end.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  CHILD_LIMITS,
  MAX_IN_FLIGHT,
  MAX_QUEUED,
  OMITTED,
  ResponseBodies,
  SESSION_BUDGET_UNITS,
  base64Length,
  bodyKind,
  SENT_TEXT_UNITS,
  bodyParams,
  shortError,
  decodeUtf8,
  isTextType,
  tooLarge,
  utf8Length,
} from '../src/response-bodies.js';
import { TimeoutError, withTimeout } from '../src/timing.js';

const tick = () => new Promise((resolve) => setImmediate(resolve));
const b64 = (text) => Buffer.from(text, 'utf8').toString('base64');

test('bodies are read for documents, fetches and XHR text, small pictures and text of other requests', () => {
  const kind = (type, mimeType, extra = {}) => bodyKind({ type, mimeType, method: 'GET', status: 200, responded: true, ...extra });
  assert.equal(kind('Document', 'text/html'), 'text');
  assert.equal(kind('Fetch', 'application/json'), 'text');
  assert.equal(kind('XHR', 'application/vnd.api+json; charset=utf-8'), 'text');
  assert.equal(kind('XHR', 'application/javascript'), 'text');
  assert.equal(kind('Fetch', ''), 'text', 'no MIME type: read, and kept if it is UTF-8');
  assert.equal(kind('Fetch', 'application/zip'), 'binary');
  assert.equal(kind('EventSource', 'text/event-stream'), 'text');
  assert.equal(kind('Other', 'application/x-www-form-urlencoded'), 'text');
  assert.equal(kind('Other', 'application/javascript'), 'text');
  assert.equal(kind('Fetch', 'application/graphql-response+json'), 'text');
  assert.equal(kind('XHR', 'application/graphql'), 'text');
  assert.equal(kind('Script', 'application/javascript'), null, "the site's own scripts are not read");
  assert.equal(kind('Other', 'application/octet-stream'), null);
  assert.equal(kind('Image', 'image/png'), 'image');
  assert.equal(kind('Image', 'image/vnd.microsoft.icon'), 'image');
  assert.equal(kind('Image', 'image/svg+xml'), 'text');
  assert.equal(kind('Image', 'image/bmp'), null);
  for (const type of ['Script', 'Stylesheet', 'Font', 'Media', 'Manifest', 'Ping', 'WebSocket']) assert.equal(kind(type, 'text/plain'), null, type);
  // A failed request's body says why, whatever its type.
  for (const type of ['Script', 'Stylesheet', 'Font', 'Media', 'Manifest', 'Ping']) assert.equal(kind(type, 'text/html', { status: 404 }), 'text', type);
  assert.equal(kind('Script', 'application/javascript', { status: 500 }), 'text');
  assert.equal(kind('Font', 'font/woff2', { status: 403 }), 'binary');
  assert.equal(kind('Image', 'image/png', { status: 404 }), 'image');
  assert.equal(kind('Image', 'application/octet-stream', { status: 404 }), 'binary');
  assert.equal(kind('Script', '', { status: 502 }), 'text');
  // Nothing to read.
  assert.equal(kind('Preflight', 'text/plain'), null);
  assert.equal(kind('Fetch', 'text/plain', { method: 'OPTIONS' }), null);
  assert.equal(kind('Fetch', 'text/plain', { method: 'head' }), null);
  for (const status of [204, 304, 301, 101]) assert.equal(kind('Fetch', 'text/plain', { status }), null, status);
  assert.equal(kind('Fetch', 'text/plain', { responded: false }), null, 'no response came');
  assert.ok(isTextType('text/csv', 'Other') && isTextType('application/xml', 'Image') && !isTextType('image/png', 'Fetch'));
});

test('sizes are counted in bytes without encoding or decoding', () => {
  assert.equal(utf8Length('aé€😀'), 1 + 2 + 3 + 4);
  assert.equal(utf8Length('\ud800x'), 3 + 1, 'a lone surrogate is three bytes, as TextEncoder makes it');
  assert.equal(base64Length(b64('hello')), 5);
  assert.equal(base64Length(b64('hell')), 4);
  assert.equal(base64Length(`${b64('hello world')}\n`), 11);
  assert.equal(decodeUtf8(b64('héllo')), 'héllo');
  assert.equal(decodeUtf8(Buffer.from([0xff, 0xfe, 0x00]).toString('base64')), null);
  assert.equal(decodeUtf8('not base64!'), null);
});

test('the params of a body are its ID, MIME type, encoding, body and size, or why it is left out', () => {
  const budget = SESSION_BUDGET_UNITS;
  assert.deepEqual(bodyParams('1', 'application/json', 'text', { body: '{"é":1}', base64Encoded: false }, budget), {
    requestId: '1',
    mimeType: 'application/json',
    base64Encoded: false,
    body: '{"é":1}',
    size: 8,
  });
  // UTF-8 Chrome sent as base64 is sent as text.
  assert.deepEqual(bodyParams('2', 'text/plain', 'text', { body: b64('ok ✓'), base64Encoded: true }, budget), {
    requestId: '2',
    mimeType: 'text/plain',
    base64Encoded: false,
    body: 'ok ✓',
    size: 6,
  });
  const binary = Buffer.from([0xff, 0x00, 0xfe]).toString('base64');
  assert.deepEqual(bodyParams('3', 'text/plain', 'text', { body: binary, base64Encoded: true }, budget), {
    requestId: '3',
    mimeType: 'text/plain',
    base64Encoded: true,
    size: 3,
    omitted: OMITTED.binary,
  });
  const png = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==';
  assert.deepEqual(bodyParams('4', 'image/png', 'image', { body: png, base64Encoded: true }, budget), {
    requestId: '4',
    mimeType: 'image/png',
    base64Encoded: true,
    body: png,
    size: 70,
  });
  const bigPicture = Buffer.alloc(64 * 1024 + 1).toString('base64');
  assert.deepEqual(bodyParams('5', 'image/jpeg', 'image', { body: bigPicture, base64Encoded: true }, budget), {
    requestId: '5',
    mimeType: 'image/jpeg',
    base64Encoded: true,
    size: 65537,
    omitted: OMITTED.image,
  });
  // A big text body is left out whole, never cut short.
  const big = 'x'.repeat(1024 * 1024 + 1);
  assert.deepEqual(bodyParams('6', 'text/html', 'text', { body: big, base64Encoded: false }, budget), {
    requestId: '6',
    mimeType: 'text/html',
    base64Encoded: false,
    size: 1048577,
    omitted: 'larger than 1 MiB (1048577 bytes)',
  });
  assert.equal(bodyParams('7', 'text/html', 'text', { body: b64(big), base64Encoded: true }, budget).omitted, tooLarge(1048577));
  assert.equal(bodyParams('8', 'text/html', 'text', { body: 'abc', base64Encoded: false }, 2).omitted, OMITTED.budget);
  assert.equal(bodyParams('9', 'text/html', 'text', {}, budget).omitted, OMITTED.none);
});

/** ResponseBodies over a fake debugger: `answers` gives each read's answer (a value, or a promise). */
function bodies({ answer = () => ({ body: 'ok', base64Encoded: false }), canRead = () => true, timeoutMs = 3000, limits } = {}) {
  const posted = [];
  const reads = [];
  const log = new ResponseBodies({
    read: (id) => {
      reads.push(id);
      return Promise.resolve(answer(id));
    },
    post: (params, t) => posted.push([params, t]),
    canRead,
    timeoutMs,
    withTimeout,
    isTimeout: (error) => error instanceof TimeoutError,
    errorText: (error) => (error instanceof Error ? error.message : String(error)),
  }, limits);
  return { log, posted, reads };
}

/** A request that ends, through `log`: started, answered with `mimeType`, `chunks` received, finished at `t`. */
function request(log, id, { type = 'Fetch', mimeType = 'application/json', status = 200, method = 'GET', chunks = [], t = 100 } = {}) {
  log.requestWillBeSent({ requestId: id, type, request: { method, url: `https://a.test/${id}` } });
  log.responseReceived({ requestId: id, type, response: { status, mimeType } });
  for (const dataLength of chunks) log.dataReceived({ requestId: id, dataLength });
  const decoded = log.decodedLength(id);
  log.loadingFinished({ requestId: id }, t);
  return decoded;
}

test('a finished request has its body read and posted with the time it finished, and its decoded size counted', async () => {
  const { log, posted, reads } = bodies();
  assert.equal(request(log, 'r1', { chunks: [10, 20], t: 1234 }), 30);
  await tick();
  assert.deepEqual(reads, ['r1']);
  assert.deepEqual(posted, [[{ requestId: 'r1', mimeType: 'application/json', base64Encoded: false, body: 'ok', size: 2 }, 1234]]);
  assert.equal(log.decodedLength('r1'), null, 'forgotten once it ended');
  assert.equal(request(log, 'r2', { type: 'Script', mimeType: 'text/javascript' }), null, 'no data received: no size');
  log.requestWillBeSent({ requestId: 'r3', type: 'XHR', request: { method: 'GET' } });
  log.loadingFailed({ requestId: 'r3' });
  assert.equal(log.requests.size, 0);
  await tick();
  assert.deepEqual(reads, ['r1'], 'scripts are not read');
});

test('a redirect hop is not mistaken for the response', async () => {
  const { log, posted } = bodies();
  log.requestWillBeSent({ requestId: 'r', type: 'Document', request: { method: 'POST' } });
  log.responseReceived({ requestId: 'r', type: 'Document', response: { status: 200, mimeType: 'text/html' } });
  log.dataReceived({ requestId: 'r', dataLength: 5 });
  log.requestWillBeSent({ requestId: 'r', type: 'Document', request: { method: 'GET' }, redirectResponse: { status: 303 } });
  assert.equal(log.decodedLength('r'), null, 'the next hop counts afresh');
  log.loadingFinished({ requestId: 'r' }, 1);
  await tick();
  assert.deepEqual(posted, [], 'a hop whose response has not come has no body yet');
});

test('bodies known to be too big, or binary, are left out without being read', async () => {
  const { log, posted, reads } = bodies();
  request(log, 'big', { mimeType: 'text/html', chunks: [1024 * 1024, 1] });
  request(log, 'pic', { type: 'Image', mimeType: 'image/png', chunks: [70 * 1024] });
  request(log, 'zip', { mimeType: 'application/zip', chunks: [3] });
  await tick();
  assert.deepEqual(reads, []);
  assert.deepEqual(
    posted.map(([params]) => params),
    [
      { requestId: 'big', mimeType: 'text/html', base64Encoded: false, size: 1048577, omitted: tooLarge(1048577) },
      { requestId: 'pic', mimeType: 'image/png', base64Encoded: true, size: 71680, omitted: OMITTED.image },
      { requestId: 'zip', mimeType: 'application/zip', base64Encoded: true, size: 3, omitted: OMITTED.binary },
    ],
  );
});

test('a binary body whose size its data events did not say is read for its size alone', async () => {
  const { log, posted, reads } = bodies({ answer: () => ({ body: Buffer.alloc(10).toString('base64'), base64Encoded: true }) });
  log.budget = 0;
  request(log, 'zip', { mimeType: 'application/zip' });
  for (let i = 0; i < 3; i += 1) await tick();
  assert.deepEqual(reads, ['zip']);
  assert.deepEqual(posted.map(([params]) => params), [
    { requestId: 'zip', mimeType: 'application/zip', base64Encoded: true, size: 10, omitted: OMITTED.binary },
  ]);
});

test('at most four bodies are read at once, two hundred wait, and the rest are left out', async () => {
  const gates = [];
  const { log, posted, reads } = bodies({
    timeoutMs: 100,
    answer: () =>
      new Promise((resolve) => {
        gates.push(() => resolve({ body: 'ok', base64Encoded: false }));
      }),
  });
  for (let i = 0; i < MAX_IN_FLIGHT + MAX_QUEUED + 2; i += 1) request(log, `r${i}`);
  await tick();
  assert.equal(reads.length, MAX_IN_FLIGHT);
  assert.deepEqual(
    posted.map(([params]) => [params.requestId, params.omitted]),
    [
      [`r${MAX_IN_FLIGHT + MAX_QUEUED}`, OMITTED.busy],
      [`r${MAX_IN_FLIGHT + MAX_QUEUED + 1}`, OMITTED.busy],
    ],
  );
  gates.shift()();
  for (let i = 0; i < 5; i += 1) await tick();
  assert.equal(reads.length, MAX_IN_FLIGHT + 1, 'the next one starts when one is done');
  await log.drain(0);
});

test('the session budget stops bodies once it is used up', async () => {
  const { log, posted } = bodies({ answer: () => ({ body: 'x'.repeat(1000), base64Encoded: false }) });
  log.budget = 1500;
  request(log, 'a');
  await tick();
  await tick();
  request(log, 'b');
  await tick();
  await tick();
  request(log, 'c');
  await tick();
  assert.deepEqual(
    posted.map(([params]) => [params.requestId, params.omitted ?? params.body.length]),
    [
      ['a', 1000],
      ['b', OMITTED.budget],
      ['c', OMITTED.budget],
    ],
  );
});

test('a body Chrome no longer has, or that takes too long, says why it is missing', async () => {
  const { log, posted } = bodies({
    timeoutMs: 5,
    answer: (id) => (id === 'gone' ? Promise.reject(new Error('No resource with given identifier found\nmore')) : new Promise(() => {})),
  });
  request(log, 'gone');
  request(log, 'slow');
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.deepEqual(
    posted.map(([params]) => [params.requestId, params.omitted]),
    [
      ['gone', OMITTED.gone],
      ['slow', OMITTED.timeout],
    ],
  );
});

test('nothing is read while the debugger is away or the recording stops, and a stop waits for the reads under way', async () => {
  let allowed = true;
  const gates = [];
  const { log, posted, reads } = bodies({
    timeoutMs: 100,
    canRead: () => allowed,
    answer: () =>
      new Promise((resolve) => {
        gates.push(() => resolve({ body: 'late', base64Encoded: false }));
      }),
  });
  for (let i = 0; i < 6; i += 1) request(log, `r${i}`);
  await tick();
  assert.equal(reads.length, 4);
  allowed = false;
  request(log, 'after');
  const draining = log.drain(1000);
  gates[0]();
  gates[1]();
  gates[2]();
  gates[3]();
  await draining;
  assert.deepEqual(reads, ['r0', 'r1', 'r2', 'r3'], 'the waiting ones are dropped');
  assert.deepEqual(
    posted.map(([params]) => params.requestId),
    ['r0', 'r1', 'r2', 'r3'],
  );
  // A stop does not wait past its cap.
  allowed = true;
  request(log, 'stuck');
  await tick();
  const started = Date.now();
  await log.drain(10);
  assert.ok(Date.now() - started < 500);
});

test('a text body past SENT_TEXT_UNITS sends its first part, marked, never half a character', () => {
  const long = `${'a'.repeat(SENT_TEXT_UNITS - 1)}😀tail`;
  const params = bodyParams('9', 'text/plain', 'text', { body: long, base64Encoded: false }, 10 * SENT_TEXT_UNITS);
  assert.equal(params.truncated, true);
  assert.equal(params.body, 'a'.repeat(SENT_TEXT_UNITS - 1), 'the emoji is left out whole');
  assert.equal(params.size, new TextEncoder().encode(long).length, 'the size is of the whole body');
  const short = bodyParams('10', 'text/plain', 'text', { body: 'short', base64Encoded: false }, 100);
  assert.equal(short.truncated, undefined);
});

test("Chrome's errors for a body it dropped are said plainly", () => {
  assert.equal(shortError('Request content was evicted from inspector cache'), OMITTED.evicted);
  assert.equal(shortError('No resource with given identifier found'), OMITTED.gone);
  assert.equal(shortError('No data found for resource with given identifier'), OMITTED.gone);
  assert.equal(shortError('Something else\nwith detail'), 'Something else');
});

test("the bodies of frames and workers are read one at a time, from a queue and a budget of their own, and none of their pixels or beacons", async () => {
  const pending = [];
  const { log, posted, reads } = bodies({
    limits: CHILD_LIMITS,
    answer: () => new Promise((resolve) => pending.push(() => resolve({ body: 'x'.repeat(10), base64Encoded: false }))),
  });
  request(log, 'pixel', { type: 'Image', mimeType: 'image/gif' });
  request(log, 'beacon', { type: 'Ping', mimeType: 'text/plain' });
  for (let n = 0; n < CHILD_LIMITS.maxQueued + 3; n += 1) request(log, `f${n}`);
  await tick();
  assert.deepEqual(reads, ['f0'], 'one read at a time');
  assert.equal(posted.filter(([params]) => params.omitted === OMITTED.busy).length, 2, 'past the queue: left out');
  assert.equal(posted.some(([params]) => ['pixel', 'beacon'].includes(params.requestId)), false);
  log.budget = 0;
  request(log, 'late');
  assert.equal(posted.at(-1)[0].omitted, CHILD_LIMITS.budgetOmitted);
  for (const resolve of pending.splice(0)) resolve();
});
