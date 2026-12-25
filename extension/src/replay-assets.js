// Reads the page's assets for the replay, for content/replay-assets.js,
// which says what the page showed (an image, a stylesheet another origin's
// rules made unreadable, a font it loaded). The page itself never asks for
// them: a fetch from the page would show in the session's network and console
// logs as the page's own requests, and fail there loudly where a server
// allows no CORS.
//
// Where it reads from, in turn:
// 1. With the debugger attached, the page's own copy (Page.getResourceContent
//    on the top frame): no request at all, and an asset the page loaded before
//    the recording started is there too.
// 2. Otherwise, a request from this worker, which the tab's logs do not see
//    (the debugger and webRequest follow the tab): from the HTTP cache when it
//    can, with cookies only for the page's own origin, as the page loaded it,
//    and without a referrer.
// An asset larger than MAX_ASSET_BYTES, or that takes longer than
// FETCH_TIMEOUT_MS, is not read.

/** The largest asset read, in bytes. content/replay-assets.js and the host have the same limit. */
export const MAX_ASSET_BYTES = 2 * 1024 * 1024;
export const FETCH_TIMEOUT_MS = 10_000;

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

/** Bytes as the asset content/replay-assets.js sends: a stylesheet's text, or base64. */
function asset(kind, bytes, type) {
  if (bytes.length === 0 || bytes.length > MAX_ASSET_BYTES) return null;
  if (kind === 'style') return { text: new TextDecoder().decode(bytes) };
  return { type, data: toBase64(bytes) };
}

/**
 * Reads the asset at `url`, of `kind`, for the page at `pageUrl`. `cached`
 * reads the page's own copy (CDP's Page.getResourceContent), when the
 * debugger is attached. Returns `{text}` for a stylesheet, `{type, data}`
 * (base64) for anything else, or null.
 * @param {{url?: unknown, kind?: unknown}} request
 * @param {{pageUrl?: string, cached?: ((url: string) => Promise<{content: string, base64Encoded: boolean}>) | null, fetchImpl?: typeof fetch}} options
 */
export async function readReplayAsset(request, { pageUrl, cached = null, fetchImpl = fetch } = {}) {
  const { url, kind } = request ?? {};
  if (typeof url !== 'string' || !KINDS.has(kind) || url.length > 4096) return null;
  let target;
  try {
    target = new URL(url);
  } catch {
    return null;
  }
  if (target.protocol !== 'http:' && target.protocol !== 'https:') return null;

  if (cached) {
    try {
      let timer;
      const late = new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error('timed out')), FETCH_TIMEOUT_MS);
      });
      const { content, base64Encoded } = await Promise.race([cached(target.href), late]).finally(() => clearTimeout(timer));
      if (typeof content === 'string') {
        const bytes = base64Encoded
          ? Uint8Array.from(atob(content), (c) => c.charCodeAt(0))
          : new TextEncoder().encode(content);
        const read = asset(kind, bytes, '');
        if (read) return read;
      }
    } catch {
      // Not among the page's resources (gone from its memory, or never
      // loaded by this document): asked for below.
    }
  }

  let sameOrigin = false;
  try {
    sameOrigin = new URL(pageUrl).origin === target.origin;
  } catch {
    // No page address: no cookies.
  }
  try {
    const response = await fetchImpl(target.href, {
      credentials: sameOrigin ? 'include' : 'omit',
      cache: 'force-cache',
      referrerPolicy: 'no-referrer',
      redirect: 'follow',
      signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
    });
    if (!response.ok || Number(response.headers.get('content-length')) > MAX_ASSET_BYTES) return null;
    const bytes = new Uint8Array(await response.arrayBuffer());
    const type = (response.headers.get('content-type') ?? '').split(';')[0].trim().toLowerCase();
    return asset(kind, bytes, type);
  } catch {
    return null;
  }
}
