// Reads the page's assets for the replay, for content/replay-assets.js,
// which says what the page showed (an image, a stylesheet another origin's
// rules made unreadable, a font it loaded).
//
// stepcast never asks a server for anything the page did not: an asset comes
// only from the body of a response the page received while the debugger was
// attached (Network.getResponseBody), memory-cache hits included. That makes
// no request. (Page.getResourceContent is not used: on its first call in a
// document Chrome loads the document's uncacheable stylesheets again, from
// the network, with cookies.) What the page loaded before the debugger was
// attached is not to be had, and without the debugger the replay gets no new
// assets.
//
// An asset larger than MAX_ASSET_BYTES is not read: its size is checked
// before anything is decoded, and base64 the debugger hands over is passed
// on as it is.

/** The largest asset read, in bytes. content/replay-assets.js and the host have the same limit. */
export const MAX_ASSET_BYTES = 1024 * 1024;
/** How long one read from the debugger may take. */
export const READ_TIMEOUT_MS = 10_000;

// `url(…)`, quoted or not, escapes included, `@import "…"`, and the strings
// of `image-set(…)`, as content/replay-assets.js reads them.
const CSS_URL = /url\(\s*(?:"((?:[^"\\\n]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*)"|'((?:[^'\\\n]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*)'|((?:[^)"'\s\\]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*))\s*\)/gi;
const CSS_IMPORT = /@import\s+(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)')/gi;
const IMAGE_SET = /(?:-webkit-)?image-set\(((?:[^()]|\([^()]*\))*)\)/gi;
const CSS_STRING = /"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)'/g;

/**
 * `css` with its relative URLs made absolute against `base`, as rrweb does
 * for the stylesheets it reads; the same as absoluteCss in
 * content/replay-assets.js, which test/replay-assets.test.js compares.
 */
export function absoluteCss(css, base) {
  if (typeof css !== 'string' || !/url\(|@import|image-set\(/i.test(css)) return css;
  /** A CSS escape: a hex code point and the space that may end it, or another character. */
  const CSS_ESCAPE = /\\(?:([0-9A-Fa-f]{1,6})[ \t\r\n\f]?|([^\n0-9A-Fa-f]))/g;
  const decodeEscape = (_, hex, c) => {
    if (!hex) return c;
    const code = Number.parseInt(hex, 16);
    return String.fromCodePoint(code === 0 || code > 0x10ffff ? 0xfffd : code);
  };
  const unescape = (text) => text.replace(CSS_ESCAPE, decodeEscape);
  const absolute = (url) => {
    const text = unescape(url);
    if (/^(data:|#|[a-z][a-z0-9+.-]*:)/i.test(text)) return url;
    try {
      return new URL(text, base).href.replace(/["\\\n]/g, (c) => `\\${c}`);
    } catch {
      return url;
    }
  };
  return css
    .replace(CSS_URL, (whole, double, single, bare) => {
      const url = double ?? single ?? bare ?? '';
      const made = absolute(url);
      return made === url ? whole : `url("${made}")`;
    })
    .replace(CSS_IMPORT, (whole, double, single) => {
      const url = double ?? single;
      const made = absolute(url);
      return made === url ? whole : `@import "${made}"`;
    })
    .replace(IMAGE_SET, (whole, inside) =>
      whole.replace(
        inside,
        inside.replace(CSS_STRING, (string, double, single) => {
          const url = double ?? single;
          const made = absolute(url);
          return made === url ? string : `"${made}"`;
        }),
      ),
    );
}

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
 * Reads the asset at `request.url`, of `request.kind`, from the response the
 * page received for it: `body()` is Network.getResponseBody for it. Returns
 * `{text}`, `{data}` or null. Nothing here makes a request.
 * @param {{url?: unknown, kind?: unknown}} request
 * @param {{body: () => Promise<{body: string, base64Encoded: boolean}>}} readers
 */
export async function readReplayAsset(request, { body }) {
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
    const response = await inTime(body());
    return assetOf(kind, { content: response?.body, base64Encoded: response?.base64Encoded });
  } catch {
    return null;
  }
}
