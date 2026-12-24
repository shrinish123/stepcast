import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_SHOT_WIDTH, base64ToBytes, bytesToBase64, scaledSize, shrinkScreenshot } from '../src/screenshots.js';

test('wide screenshots are scaled to the maximum width, keeping their shape', () => {
  assert.deepEqual(scaledSize(2880, 1800), { width: MAX_SHOT_WIDTH, height: 1000 });
  assert.equal(scaledSize(MAX_SHOT_WIDTH, 900), null);
  assert.equal(scaledSize(1280, 800), null);
  assert.equal(scaledSize(0, 0), null);
  assert.equal(scaledSize(NaN, 10), null);
});

test('base64 survives the trip through bytes, also past one chunk', () => {
  const bytes = new Uint8Array(100_000).map((_, i) => (i * 31) % 256);
  const base64 = bytesToBase64(bytes);
  assert.equal(base64, Buffer.from(bytes).toString('base64'));
  assert.deepEqual(base64ToBytes(base64), bytes);
});

test('without a canvas the screenshot is sent as captured', async () => {
  assert.equal(await shrinkScreenshot('/9j/AA==', 0.7), '/9j/AA==');
});
