// Reads the page's assets for the replay, for content/replay-assets.js,
// which says what the page showed (an image, a stylesheet another origin's
// rules made unreadable, a font it loaded).
//
// stepcast never asks a server for anything the page did not: an asset comes
// only from the copy the page itself loaded, through the debugger, either
// - from the top frame's resources (Page.getResourceContent), which holds
//   what the page loaded before the recording started too, or
// - from the body of a response the page received while the debugger was
//   attached (Network.getResponseBody), for what the frame's resources no
//   longer keep (the browser drops a web font's bytes once it is decoded).
// Neither makes a request. Without the debugger there is nothing to read,
// and the replay gets no new assets.
//
// An asset larger than MAX_ASSET_BYTES is not read: its size is checked
// before anything is decoded, and base64 the debugger hands over is passed
// on as it is.

/** The largest asset read, in bytes. content/replay-assets.js and the host have the same limit. */
export const MAX_ASSET_BYTES = 2 * 1024 * 1024;
/** How long one read from the debugger may take. */
export const READ_TIMEOUT_MS = 10_000;

/** What content/replay-assets.js asks for: an image or font, or a stylesheet's text. */
const KINDS = new Set(['asset', 'style']);

/** `bytes` as base64, in pieces small enough for String.fromCharCode. */
export function toBase64(bytes) {
  let binary = '';
  for (let i = 0; i < bytes.length; i += 0x8000) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
  }
  return btoa(binary);
}

/** Bytes that base64 text of `length` characters decodes to, at most. */
const decodedLength = (length) => Math.floor((length * 3) / 4);

/**
 * The debugger's `{content, base64Encoded}` as the asset content/replay-assets.js
 * sends: `{text}` for a stylesheet, `{data}` (base64) for anything else, or
 * null when it is too large or not text and base64 as it says.
 */
export function assetOf(kind, { content, base64Encoded } = {}) {
  if (typeof content !== 'string' || content.length === 0) return null;
  if (base64Encoded) {
    if (decodedLength(content.length) > MAX_ASSET_BYTES) return null;
    if (kind === 'asset') return { data: content };
    try {
      const bytes = Uint8Array.from(atob(content), (c) => c.charCodeAt(0));
      return { text: new TextDecoder().decode(bytes) };
    } catch {
      return null;
    }
  }
  // Text: a character takes at least one byte.
  if (content.length > MAX_ASSET_BYTES) return null;
  if (kind === 'style') return { text: content };
  const bytes = new TextEncoder().encode(content);
  return bytes.length <= MAX_ASSET_BYTES ? { data: toBase64(bytes) } : null;
}

/** `promise`, or a rejection after READ_TIMEOUT_MS. */
function inTime(promise) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error('timed out')), READ_TIMEOUT_MS);
  });
  return Promise.race([promise, late]).finally(() => clearTimeout(timer));
}

/**
 * Reads the asset at `request.url`, of `request.kind`, from the page's own
 * copy: `resource(url)` reads the top frame's resources, `body()` the
 * response the page received for it (null when none was seen). Returns
 * `{text}`, `{data}` or null. Nothing here makes a request.
 * @param {{url?: unknown, kind?: unknown}} request
 * @param {{resource: (url: string) => Promise<{content: string, base64Encoded: boolean}>, body?: (() => Promise<{body: string, base64Encoded: boolean}>) | null}} readers
 */
export async function readReplayAsset(request, { resource, body = null }) {
  const { url, kind } = request ?? {};
  if (typeof url !== 'string' || !KINDS.has(kind) || url.length > 4096) return null;
  let target;
  try {
    target = new URL(url);
  } catch {
    return null;
  }
  if (target.protocol !== 'http:' && target.protocol !== 'https:') return null;
  try {
    const read = assetOf(kind, await inTime(resource(target.href)));
    if (read) return read;
  } catch {
    // Not among the frame's resources, or its bytes are gone.
  }
  if (!body) return null;
  try {
    const response = await inTime(body());
    return assetOf(kind, { content: response?.body, base64Encoded: response?.base64Encoded });
  } catch {
    return null;
  }
}
