// Reads the page's assets for the replay, for content/replay-assets.js,
// which says what the page showed (an image, a stylesheet another origin's
// rules made unreadable, a font it loaded).
//
// An asset comes from the body of the response the page received while the
// debugger was attached (Network.getResponseBody), memory-cache hits
// included. That makes no request. (Page.getResourceContent is not used: on
// its first call in a document Chrome loads the document's uncacheable
// stylesheets again, from the network, with cookies.)
//
// A stylesheet another origin's rules made unreadable (a CDN's, as on most
// large sites) the debugger has no response for (loaded before it was
// attached, or without it) is the one exception, as the replay is unstyled
// without it: the worker asks for it again (fetchStylesheet): a GET of the
// address the page loaded it from, with no cookies, no referrer and the
// browser's cache first, read up to MAX_ASSET_BYTES. Chrome's own copy
// (CSS.getStyleSheetText) is not used: enabling the CSS domain makes Chrome
// load again, from the page and with its cookies, any of the document's
// stylesheets its cache does not hold (bench/replay-fidelity shows it).
// Nothing else is ever fetched: images and fonts come only from the
// debugger's responses, so without it the replay has none.
//
// An asset larger than MAX_ASSET_BYTES is not read: its size is checked
// before anything is decoded, and base64 the debugger hands over is passed
// on as it is.

/** The largest asset read, in bytes. content/replay-assets.js and the host have the same limit. */
export const MAX_ASSET_BYTES = 1024 * 1024;
/** How long one read, from the debugger or the network, may take. */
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

/** Content types a stylesheet fetched again may have: CSS, or none said. */
const STYLESHEET_TYPE = /^\s*(text\/css|text\/plain|application\/octet-stream)?\s*(;|$)/i;

/**
 * The text of the stylesheet at `url`, fetched again, for one the debugger
 * has no response for: `{text, url}` (the URL a redirect ended at, which its
 * URLs are relative to), or null when it fails, is not CSS, or is larger
 * than MAX_ASSET_BYTES (read no further than that). Without cookies or a
 * referrer, from the browser's cache when it has it.
 * @param {string} url
 * @param {{fetch?: typeof fetch}} [options]
 */
export async function fetchStylesheet(url, { fetch: get = globalThis.fetch } = {}) {
  let target;
  try {
    target = new URL(url);
  } catch {
    return null;
  }
  if ((target.protocol !== 'http:' && target.protocol !== 'https:') || url.length > 4096) return null;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), READ_TIMEOUT_MS);
  try {
    const response = await get(target.href, {
      credentials: 'omit',
      cache: 'force-cache',
      redirect: 'follow',
      referrerPolicy: 'no-referrer',
      signal: controller.signal,
    });
    const type = response.headers.get('content-type') ?? '';
    const length = Number(response.headers.get('content-length'));
    if (!response.ok || !STYLESHEET_TYPE.test(type) || length > MAX_ASSET_BYTES || !response.body) {
      await response.body?.cancel().catch(() => {});
      return null;
    }
    const reader = response.body.getReader();
    const chunks = [];
    let size = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.length;
      if (size > MAX_ASSET_BYTES) {
        await reader.cancel().catch(() => {});
        return null;
      }
      chunks.push(value);
    }
    const bytes = new Uint8Array(size);
    let at = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, at);
      at += chunk.length;
    }
    const text = new TextDecoder().decode(bytes);
    return text.length > 0 ? { text, url: response.url || target.href } : null;
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}
