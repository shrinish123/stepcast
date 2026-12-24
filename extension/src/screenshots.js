// Makes screenshots smaller before they go to the host. A Retina screen
// captures the viewport at twice its CSS size, so each JPEG can be 1 MB;
// scaled to at most MAX_SHOT_WIDTH pixels wide it stays readable at a
// fraction of that.
//
// Scaling happens here, on the captured image, and not with a clip and scale
// passed to Page.captureScreenshot: Chrome applies those through device
// emulation, which can make the recorded page resize for a moment.

export const MAX_SHOT_WIDTH = 1600;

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

/**
 * `base64` (a JPEG) scaled down to MAX_SHOT_WIDTH, or `base64` itself when it
 * is small enough or cannot be scaled here.
 * @param {string} base64
 * @param {number} quality JPEG quality, 0 to 1
 * @returns {Promise<string>}
 */
export async function shrinkScreenshot(base64, quality) {
  if (typeof createImageBitmap !== 'function' || typeof OffscreenCanvas !== 'function') return base64;
  const bitmap = await createImageBitmap(new Blob([base64ToBytes(base64)], { type: 'image/jpeg' }));
  try {
    const size = scaledSize(bitmap.width, bitmap.height);
    if (!size) return base64;
    const canvas = new OffscreenCanvas(size.width, size.height);
    const context = canvas.getContext('2d');
    context.imageSmoothingQuality = 'high';
    context.drawImage(bitmap, 0, 0, size.width, size.height);
    const jpeg = await canvas.convertToBlob({ type: 'image/jpeg', quality });
    return bytesToBase64(new Uint8Array(await jpeg.arrayBuffer()));
  } finally {
    bitmap.close();
  }
}
