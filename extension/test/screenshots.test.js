import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import {
  CAPTURE_QUALITY,
  MAX_CHANGED_PIXELS,
  MAX_SHOT_WIDTH,
  PIXEL_TOLERANCE,
  SHOT_QUALITY,
  base64ToBytes,
  bytesToBase64,
  captureParams,
  changedPixels,
  encodeCanvas,
  forgetEncoderSupport,
  fingerprintFromPixels,
  looksUnchanged,
  readScreenshot,
  scaledSize,
} from '../src/screenshots.js';
import { capture, installFakeCanvas } from './fake-canvas.js';

let canvas = null;

afterEach(() => {
  canvas?.uninstall();
  canvas = null;
  forgetEncoderSupport();
});

/** The type of a picture, base64, by its first bytes. */
function typeOf(base64) {
  const bytes = base64ToBytes(base64);
  if (bytes[0] === 0xff && bytes[1] === 0xd8) return 'image/jpeg';
  if (String.fromCharCode(...bytes.subarray(8, 12)) === 'WEBP') return 'image/webp';
  return 'other';
}

/** A fingerprint of `width` × `height` grey pixels with the given levels, row by row. */
function fingerprint(width, height, levels) {
  return { width, height, rgb: Uint8Array.from(levels.flatMap((level) => [level, level, level])) };
}

/** A fingerprint of `count` pixels of one colour, given as `#rrggbb`. */
function filled(count, hex) {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));
  return { width: count, height: 1, rgb: Uint8Array.from({ length: count * 3 }, (_, i) => [r, g, b][i % 3]) };
}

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

/** A capture read and then encoded, as the recorder does with one it sends whole. */
async function prepare(base64) {
  const read = await readScreenshot(base64);
  return { data: await read.encode(), fingerprint: read.fingerprint };
}

test('without a canvas the screenshot is sent as captured, at the quality it is sent at', async () => {
  assert.deepEqual(captureParams(), { format: 'jpeg', quality: Math.round(SHOT_QUALITY * 100) });
  assert.deepEqual(await prepare('/9j/AA=='), { data: '/9j/AA==', fingerprint: null });
});

test('with a canvas, Chrome captures a JPEG at high quality and it is sent as a WebP', async () => {
  canvas = installFakeCanvas();
  assert.deepEqual(captureParams(), { format: 'jpeg', quality: CAPTURE_QUALITY });
  assert.ok(CAPTURE_QUALITY > SHOT_QUALITY * 100);
  const { data, fingerprint } = await prepare(capture(40));
  assert.equal(typeOf(data), 'image/webp');
  assert.deepEqual(canvas.encoded, [{ type: 'image/webp', width: MAX_SHOT_WIDTH, height: 911 }]);
  // The fingerprint is the picture sent, so its detail does not shrink as the window grows.
  assert.deepEqual([fingerprint.width, fingerprint.height], [MAX_SHOT_WIDTH, 911]);
  assert.ok(fingerprint.rgb.every((level) => level === 40));
});

test('a screenshot read is encoded only when asked, once, and a released one never', async () => {
  canvas = installFakeCanvas();
  const read = await readScreenshot(capture(40));
  assert.deepEqual([read.fingerprint.width, read.fingerprint.height], [MAX_SHOT_WIDTH, 911]);
  assert.equal(canvas.encoded.length, 0);
  assert.equal(typeOf(await read.encode()), 'image/webp');
  assert.equal(canvas.encoded.length, 1);
  await assert.rejects(read.encode());
  const released = await readScreenshot(capture(50));
  released.release();
  await assert.rejects(released.encode());
  assert.equal(canvas.encoded.length, 1);
});

test('a narrow screenshot keeps its size but is still sent as a WebP', async () => {
  canvas = installFakeCanvas({ width: 1280, height: 720 });
  const { data, fingerprint } = await prepare(capture(40));
  assert.equal(typeOf(data), 'image/webp');
  assert.deepEqual(canvas.encoded, [{ type: 'image/webp', width: 1280, height: 720 }]);
  assert.deepEqual([fingerprint.width, fingerprint.height], [1280, 720]);
});

test('where Chrome cannot encode WebP the screenshot is a JPEG', async () => {
  canvas = installFakeCanvas({ webp: false });
  const { data, fingerprint } = await prepare(capture(40));
  assert.equal(typeOf(data), 'image/jpeg');
  // convertToBlob made a PNG for WebP; it is never sent.
  assert.deepEqual(
    canvas.encoded.map(({ type }) => type),
    ['image/png', 'image/jpeg'],
  );
  assert.ok(fingerprint);
});

test('encodeCanvas asks for WebP first, then JPEG, at the given quality', async () => {
  const asked = [];
  const fakeCanvas = (supported) => ({
    async convertToBlob(options) {
      asked.push(options);
      return new Blob([], { type: supported.includes(options.type) ? options.type : 'image/png' });
    },
  });
  assert.equal((await encodeCanvas(fakeCanvas(['image/webp', 'image/jpeg']))).type, 'image/webp');
  assert.deepEqual(asked, [{ type: 'image/webp', quality: SHOT_QUALITY }]);
  asked.length = 0;
  forgetEncoderSupport();
  asked.length = 0;
  assert.equal((await encodeCanvas(fakeCanvas(['image/jpeg']), 0.5)).type, 'image/jpeg');
  assert.deepEqual(asked, [
    { type: 'image/webp', quality: 0.5 },
    { type: 'image/jpeg', quality: 0.5 },
  ]);
  // Found out once: no PNG is made for the screenshots after.
  asked.length = 0;
  assert.equal((await encodeCanvas(fakeCanvas(['image/jpeg']), 0.5)).type, 'image/jpeg');
  assert.deepEqual(asked, [{ type: 'image/jpeg', quality: 0.5 }]);
});

test('a fingerprint keeps the red, green and blue of each pixel, not its alpha', () => {
  const rgba = Uint8ClampedArray.from([255, 255, 255, 255, 0, 0, 0, 255, 255, 0, 0, 0, 0, 255, 0, 9]);
  const print = fingerprintFromPixels(rgba, 2, 2);
  assert.deepEqual(print, { width: 2, height: 2, rgb: Uint8Array.from([255, 255, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0]) });
});

test('a colour of the same brightness is a change', () => {
  // Tailwind blue-500 and red-500, a status that turned from fine to failed:
  // their brightness differs by two levels.
  assert.equal(changedPixels(filled(4, '#3b82f6'), filled(4, '#ef4444')), 4);
  assert.equal(changedPixels(filled(4, '#ff0000'), filled(4, '#008000')), 4);
  assert.equal(looksUnchanged(filled(4, '#3b82f6'), filled(4, '#3c83f5')), true, 'within the tolerance');
});

test('pixels count as changed only past the tolerance', () => {
  const before = fingerprint(2, 2, [100, 100, 100, 100]);
  const within = fingerprint(2, 2, [100 + PIXEL_TOLERANCE, 100 - PIXEL_TOLERANCE, 100, 100]);
  const past = fingerprint(2, 2, [100 + PIXEL_TOLERANCE + 1, 100, 100 - PIXEL_TOLERANCE - 1, 100]);
  assert.equal(changedPixels(before, within), 0);
  assert.equal(changedPixels(before, past), 2);
  assert.equal(changedPixels(before, past, 255), 0);
  assert.equal(changedPixels(before, fingerprint(4, 1, [100, 100, 100, 100])), Infinity, 'another size');
  assert.equal(changedPixels(before, fingerprint(2, 2, [0, 0, 0, 0]), PIXEL_TOLERANCE, 1), 2, 'stops past the limit');
});

test('a screenshot looks unchanged only when no pixel changed past the tolerance', () => {
  // Measured on real pages (see the comment on the thresholds): one changed
  // digit changes over a dozen pixels, so not even one may differ.
  assert.equal(MAX_CHANGED_PIXELS, 0);
  const levels = new Array(64).fill(200);
  const same = fingerprint(8, 8, levels);
  assert.equal(looksUnchanged(same, fingerprint(8, 8, levels)), true);
  const noise = levels.map((level, i) => (i % 3 ? level - PIXEL_TOLERANCE : level));
  assert.equal(looksUnchanged(same, fingerprint(8, 8, noise)), true, 'noise within the tolerance');
  const onePixel = [...levels];
  onePixel[37] = 0;
  assert.equal(looksUnchanged(same, fingerprint(8, 8, onePixel)), false);
  assert.equal(looksUnchanged(same, fingerprint(16, 4, levels)), false, 'the window was resized');
  assert.equal(looksUnchanged(null, same), false, 'nothing sent yet');
  assert.equal(looksUnchanged(same, null), false, 'no fingerprint: it could not be decoded');
});
