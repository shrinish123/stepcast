// src/replay-assets.js: where the worker reads the page's assets from.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_ASSET_BYTES, readReplayAsset } from '../src/replay-assets.js';

/** A fetch that answers `body` and records what it was asked. */
function fakeFetch(body, { status = 200, type = 'image/png', length = null } = {}) {
  const calls = [];
  const fetchImpl = async (url, init) => {
    calls.push({ url, init });
    const headers = new Headers({ 'content-type': type });
    if (length !== null) headers.set('content-length', String(length));
    return new Response(status === 200 ? body : null, { status, headers });
  };
  return { fetchImpl, calls };
}

const PNG = new Uint8Array([0x89, 0x50, 0x4e, 0x47]);

test("with the debugger, the page's own copy is read and nothing is fetched", async () => {
  const { fetchImpl, calls } = fakeFetch(PNG);
  const asked = [];
  const cached = async (url) => {
    asked.push(url);
    return { content: Buffer.from(PNG).toString('base64'), base64Encoded: true };
  };
  const asset = await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { pageUrl: 'https://app.test/', cached, fetchImpl });
  assert.deepEqual(asset, { type: '', data: 'iVBORw==' });
  assert.deepEqual(asked, ['https://cdn.test/a.png']);
  assert.equal(calls.length, 0);
  const sheet = await readReplayAsset(
    { url: 'https://cdn.test/a.css', kind: 'style' },
    { cached: async () => ({ content: '.a{}', base64Encoded: false }), fetchImpl },
  );
  assert.deepEqual(sheet, { text: '.a{}' });
});

test('without the page copy, the worker fetches: cookies for the page origin only, no referrer, cache first', async () => {
  const { fetchImpl, calls } = fakeFetch(PNG);
  const cached = async () => {
    throw new Error('No resource with given URL found');
  };
  const own = await readReplayAsset({ url: 'https://app.test/a.png', kind: 'asset' }, { pageUrl: 'https://app.test/p', cached, fetchImpl });
  assert.deepEqual(own, { type: 'image/png', data: 'iVBORw==' });
  await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { pageUrl: 'https://app.test/p', fetchImpl });
  assert.deepEqual(
    calls.map(({ init }) => [init.credentials, init.cache, init.referrerPolicy]),
    [
      ['include', 'force-cache', 'no-referrer'],
      ['omit', 'force-cache', 'no-referrer'],
    ],
  );
});

test('what cannot be read, or is too large, is null', async () => {
  const ok = fakeFetch(PNG).fetchImpl;
  for (const request of [
    { url: 'javascript:alert(1)', kind: 'asset' },
    { url: 'data:image/png;base64,AAAA', kind: 'asset' },
    { url: 'not a url', kind: 'asset' },
    { url: 'https://cdn.test/a.png', kind: 'script' },
    { url: 42, kind: 'asset' },
    null,
  ]) {
    assert.equal(await readReplayAsset(request, { fetchImpl: ok }), null, JSON.stringify(request));
  }
  const missing = fakeFetch(PNG, { status: 404 }).fetchImpl;
  assert.equal(await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { fetchImpl: missing }), null);
  const announced = fakeFetch(PNG, { length: MAX_ASSET_BYTES + 1 }).fetchImpl;
  assert.equal(await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { fetchImpl: announced }), null);
  const large = fakeFetch(new Uint8Array(MAX_ASSET_BYTES + 1)).fetchImpl;
  assert.equal(await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { fetchImpl: large }), null);
  const failing = async () => {
    throw new TypeError('Failed to fetch');
  };
  assert.equal(await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { fetchImpl: failing }), null);
});
