// src/replay-assets.js: the worker reads the page's assets from the page's
// own copy through the debugger, and never fetches.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_ASSET_BYTES, assetOf, readReplayAsset } from '../src/replay-assets.js';

const PNG_BASE64 = 'iVBORw==';

test("an asset is the body of the page's own response, its base64 passed on as it is, and nothing is fetched", async () => {
  const original = globalThis.fetch;
  globalThis.fetch = () => assert.fail('nothing may be fetched');
  try {
    const body = async () => ({ body: PNG_BASE64, base64Encoded: true });
    assert.deepEqual(await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { body }), { data: PNG_BASE64 });
    const sheet = await readReplayAsset({ url: 'https://cdn.test/a.css', kind: 'style' }, { body: async () => ({ body: '.a{}', base64Encoded: false }) });
    assert.deepEqual(sheet, { text: '.a{}' });
    const svg = await readReplayAsset({ url: 'https://cdn.test/a.svg', kind: 'asset' }, { body: async () => ({ body: '<svg/>', base64Encoded: false }) });
    assert.deepEqual(svg, { data: Buffer.from('<svg/>').toString('base64') });
    const gone = async () => {
      throw new Error('No data found for resource with given identifier');
    };
    assert.equal(await readReplayAsset({ url: 'https://cdn.test/a.png', kind: 'asset' }, { body: gone }), null);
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
  const body = async () => ({ body: PNG_BASE64, base64Encoded: true });
  for (const request of [
    { url: 'javascript:alert(1)', kind: 'asset' },
    { url: 'data:image/png;base64,AAAA', kind: 'asset' },
    { url: 'not a url', kind: 'asset' },
    { url: 'https://cdn.test/a.png', kind: 'script' },
    { url: 42, kind: 'asset' },
    null,
  ]) {
    assert.equal(await readReplayAsset(request, { body }), null, JSON.stringify(request));
  }
});
