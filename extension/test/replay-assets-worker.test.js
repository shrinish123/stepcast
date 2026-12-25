// src/replay-assets.js: the worker reads the page's assets from the page's
// own copy through the debugger, and never fetches.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_ASSET_BYTES, assetOf, readReplayAsset } from '../src/replay-assets.js';

const PNG_BASE64 = 'iVBORw==';

test("the frame's own copy is read first, its base64 passed on as it is", async () => {
  const asked = [];
  const resource = async (url) => {
    asked.push(url);
    return { content: PNG_BASE64, base64Encoded: true };
  };
  let bodies = 0;
  const body = async () => {
    bodies += 1;
    return { body: '', base64Encoded: false };
  };
  assert.deepEqual(await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { resource, body }), { data: PNG_BASE64 });
  assert.deepEqual(asked, ['https://cdn.test/a.png']);
  assert.equal(bodies, 0);
  const sheet = await readReplayAsset({ url: 'https://cdn.test/a.css', kind: 'style' }, { resource: async () => ({ content: '.a{}', base64Encoded: false }) });
  assert.deepEqual(sheet, { text: '.a{}' });
  const svg = await readReplayAsset({ url: 'https://cdn.test/a.svg', kind: 'asset' }, { resource: async () => ({ content: '<svg/>', base64Encoded: false }) });
  assert.deepEqual(svg, { data: Buffer.from('<svg/>').toString('base64') });
});

test('what the frame no longer keeps comes from the response the page received, and nothing else is tried', async () => {
  const gone = async () => {
    throw new Error('No resource with given URL found');
  };
  const body = async () => ({ body: 'd09GMg==', base64Encoded: true });
  assert.deepEqual(await readReplayAsset({ url: 'https://fonts.test/a.woff2', kind: 'asset' }, { resource: gone, body }), { data: 'd09GMg==' });
  assert.equal(await readReplayAsset({ url: 'https://fonts.test/a.woff2', kind: 'asset' }, { resource: gone }), null);
  const original = globalThis.fetch;
  globalThis.fetch = () => assert.fail('nothing may be fetched');
  try {
    assert.equal(await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { resource: gone, body: null }), null);
  } finally {
    globalThis.fetch = original;
  }
});

test('a size past the limit is refused before anything is decoded', () => {
  const tooLong = 'A'.repeat(Math.ceil((MAX_ASSET_BYTES + 3) / 3) * 4);
  assert.equal(assetOf('asset', { content: tooLong, base64Encoded: true }), null);
  assert.equal(assetOf('style', { content: tooLong, base64Encoded: true }), null);
  assert.equal(assetOf('style', { content: 'x'.repeat(MAX_ASSET_BYTES + 1), base64Encoded: false }), null);
  assert.equal(assetOf('asset', { content: '', base64Encoded: true }), null);
  assert.equal(assetOf('asset', {}), null);
});

test('what cannot be read is null', async () => {
  const resource = async () => ({ content: PNG_BASE64, base64Encoded: true });
  for (const request of [
    { url: 'javascript:alert(1)', kind: 'asset' },
    { url: 'data:image/png;base64,AAAA', kind: 'asset' },
    { url: 'not a url', kind: 'asset' },
    { url: 'https://cdn.test/a.png', kind: 'script' },
    { url: 42, kind: 'asset' },
    null,
  ]) {
    assert.equal(await readReplayAsset(request, { resource }), null, JSON.stringify(request));
  }
});
