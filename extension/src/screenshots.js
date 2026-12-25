// Makes screenshots smaller before they go to the host, and tells when one
// shows nothing new.
//
// A Retina screen captures the viewport at twice its CSS size, so each
// capture can be 1 MB; scaled to at most MAX_SHOT_WIDTH pixels wide and
// encoded as WebP it stays readable at a fraction of that. WebP at quality
// 0.7 is about 40% smaller than JPEG at the same quality, and text looks the
// same. Where Chrome cannot encode WebP the screenshot is a JPEG; the host
// takes either.
//
// Chrome is asked for a JPEG at CAPTURE_QUALITY, not a WebP: the capture is
// decoded and encoded again here anyway (to scale it, and to compare it with
// the last one), and Chrome encodes a Retina-sized WebP about five times
// slower than a JPEG, for the same result.
//
// Scaling happens here, on the captured image, and not with a clip and scale
// passed to Page.captureScreenshot: Chrome applies those through device
// emulation, which can make the recorded page resize for a moment.

export const MAX_SHOT_WIDTH = 1600;

/** The type screenshots are sent as, and the one used where Chrome cannot encode it. */
export const SHOT_TYPE = 'image/webp';
export const FALLBACK_SHOT_TYPE = 'image/jpeg';
/** Encoder quality of the screenshots sent, 0 to 1. */
export const SHOT_QUALITY = 0.7;
/**
 * JPEG quality Chrome captures at, 0 to 100, when the capture is encoded
 * again here; high, so the second encoding is the one that loses detail.
 * A capture sent as it is uses the quality screenshots are sent at.
 */
export const CAPTURE_QUALITY = 90;

// A fingerprint is the picture that is sent, scaled but not yet encoded, as
// its red, green and blue values. Two screenshots look the same when at most MAX_CHANGED_PIXELS of its
// pixels differ by more than PIXEL_TOLERANCE levels in any channel: each on
// its own, as a blue and a red of the same brightness must not count as the
// same. So anything the rule lets pass is something the report could not show
// either, and its detail does not shrink as the window grows: at most
// MAX_SHOT_WIDTH wide, a pixel covers at most 2.2 CSS pixels of even a
// 3440-pixel-wide window. Measured in 14-pixel text: one digit changed
// changes 73 pixels in a 1440-pixel-wide window and 19 in a 3440-pixel-wide
// one; a point turned into a comma, 12 and 5. A coarser fingerprint (4.5 CSS
// pixels a pixel), or a few changed pixels allowed, missed those changes. The
// tolerance only absorbs noise: on real pages the screenshots this drops were
// captured byte for byte the same as the one before (a click that changed
// nothing).
export const PIXEL_TOLERANCE = 8;
export const MAX_CHANGED_PIXELS = 0;

/**
 * The size to scale a `width` × `height` image to, or null when it is narrow
 * enough already.
 */
export function scaledSize(width, height, maxWidth = MAX_SHOT_WIDTH) {
  if (!(width > maxWidth) || !(height > 0)) return null;
  return { width: maxWidth, height: Math.max(1, Math.round((height * maxWidth) / width)) };
}

export function base64ToBytes(base64) {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

export function bytesToBase64(bytes) {
  const CHUNK = 0x8000;
  let binary = '';
  for (let i = 0; i < bytes.length; i += CHUNK) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + CHUNK));
  }
  return btoa(binary);
}

/** Whether screenshots can be decoded and encoded again here. */
export function canReencode() {
  return typeof createImageBitmap === 'function' && typeof OffscreenCanvas === 'function';
}

/** The Page.captureScreenshot parameters for the next screenshot. */
export function captureParams() {
  return { format: 'jpeg', quality: canReencode() ? CAPTURE_QUALITY : Math.round(SHOT_QUALITY * 100) };
}

/** Whether this browser encodes SHOT_TYPE; null until a screenshot finds out. */
let encodesShotType = null;

/** Forgets whether this browser encodes SHOT_TYPE, for tests. */
export function forgetEncoderSupport() {
  encodesShotType = null;
}

/**
 * The picture on `canvas` as a SHOT_TYPE blob, or a FALLBACK_SHOT_TYPE one
 * where Chrome cannot encode SHOT_TYPE: convertToBlob then makes a PNG, so
 * the first screenshot finds out and the rest go straight to the fallback.
 * @param {OffscreenCanvas} canvas
 * @param {number} quality 0 to 1
 * @returns {Promise<Blob>}
 */
export async function encodeCanvas(canvas, quality = SHOT_QUALITY) {
  if (encodesShotType !== false) {
    const blob = await canvas.convertToBlob({ type: SHOT_TYPE, quality });
    encodesShotType = blob.type === SHOT_TYPE;
    if (encodesShotType) return blob;
  }
  return canvas.convertToBlob({ type: FALLBACK_SHOT_TYPE, quality });
}

/**
 * A fingerprint of `rgba` (`width` × `height` pixels, four bytes each): the
 * red, green and blue of each pixel, without its alpha.
 * @returns {{width: number, height: number, rgb: Uint8Array}}
 */
export function fingerprintFromPixels(rgba, width, height) {
  const rgb = new Uint8Array(width * height * 3);
  for (let i = 0, p = 0; i < rgb.length; i += 3, p += 4) {
    rgb[i] = rgba[p];
    rgb[i + 1] = rgba[p + 1];
    rgb[i + 2] = rgba[p + 2];
  }
  return { width, height, rgb };
}

/**
 * How many pixels of fingerprint `b` differ from `a` by more than
 * `tolerance` in any channel, counting no further than one past `limit`;
 * Infinity for different sizes.
 */
export function changedPixels(a, b, tolerance = PIXEL_TOLERANCE, limit = Infinity) {
  if (a.width !== b.width || a.height !== b.height) return Infinity;
  let changed = 0;
  for (let i = 0; i < a.rgb.length && changed <= limit; i += 3) {
    if (
      Math.abs(a.rgb[i] - b.rgb[i]) > tolerance ||
      Math.abs(a.rgb[i + 1] - b.rgb[i + 1]) > tolerance ||
      Math.abs(a.rgb[i + 2] - b.rgb[i + 2]) > tolerance
    ) {
      changed += 1;
    }
  }
  return changed;
}

/** Whether a screenshot with fingerprint `next` shows nothing that the one with `previous` did not. */
export function looksUnchanged(previous, next) {
  if (!previous || !next) return false;
  return changedPixels(previous, next, PIXEL_TOLERANCE, MAX_CHANGED_PIXELS) <= MAX_CHANGED_PIXELS;
}

/**
 * A captured screenshot (`base64`, a JPEG), decoded and scaled down to
 * MAX_SHOT_WIDTH, with the fingerprint of that picture, but not yet encoded:
 * `encode()` encodes it as SHOT_TYPE (or FALLBACK_SHOT_TYPE), once, and is
 * called only for a screenshot that is sent whole, as encoding is most of
 * what preparing one costs (a WebP of 1600 pixels across takes about 60 ms).
 * `release()` lets go of the picture without encoding it. Where it cannot be
 * encoded again here, `encode()` gives `base64` itself, with no fingerprint.
 * @param {string} base64
 * @returns {Promise<{fingerprint: {width: number, height: number, rgb: Uint8Array} | null,
 *   encode: () => Promise<string>, release: () => void}>}
 */
export async function readScreenshot(base64) {
  if (!canReencode()) return { fingerprint: null, encode: async () => base64, release() {} };
  const bitmap = await createImageBitmap(new Blob([base64ToBytes(base64)], { type: 'image/jpeg' }));
  let canvas;
  let fingerprint;
  try {
    const { width, height } = scaledSize(bitmap.width, bitmap.height) ?? bitmap;
    canvas = new OffscreenCanvas(width, height);
    const context = canvas.getContext('2d', { willReadFrequently: true });
    context.imageSmoothingQuality = 'high';
    context.drawImage(bitmap, 0, 0, width, height);
    fingerprint = fingerprintFromPixels(context.getImageData(0, 0, width, height).data, width, height);
  } finally {
    bitmap.close();
  }
  const release = () => {
    canvas = null;
  };
  return {
    fingerprint,
    async encode() {
      if (!canvas) throw new Error('the screenshot was encoded or released already');
      const drawn = canvas;
      release();
      const blob = await encodeCanvas(drawn);
      return bytesToBase64(new Uint8Array(await blob.arrayBuffer()));
    },
    release,
  };
}

/**
 * A captured screenshot (`base64`, a JPEG) made ready to send: read (see
 * readScreenshot) and encoded at once. Where it cannot be encoded again
 * here, it is `base64` itself, with no fingerprint.
 * @param {string} base64
 * @returns {Promise<{data: string, fingerprint: {width: number, height: number, rgb: Uint8Array} | null}>}
 */
export async function prepareScreenshot(base64) {
  const read = await readScreenshot(base64);
  return { data: await read.encode(), fingerprint: read.fingerprint };
}
