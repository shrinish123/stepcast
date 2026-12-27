// The bodies of the responses a tab received, read from the debugger while
// it is attached, so the report's network panel can show what a request
// answered, as DevTools' Response tab does.
//
// Chrome keeps the body of each response it reported in memory for a while
// (until its buffer is full, or the page goes), and Network.getResponseBody
// reads it. So once a request ended (Network.loadingFinished) the body is
// asked for, and sent to the host as an event of its own,
// Network.responseBody, which the debugger never sends: stepcast makes it
// up, at the time the request ended. The host redacts it like every other
// event (JSON by parsing it, text by its secret patterns, images kept,
// other binary bodies dropped), so a body is never cut short here: a cut
// JSON body would no longer parse, and would be redacted worse. A body that
// is too big is left out instead, and the event says why (`omitted`).
//
// Which bodies: those a person debugging a page reads. Documents, fetch(),
// XMLHttpRequest and EventSource streams whose type is text (HTML, JSON,
// XML, GraphQL, form data, JavaScript); other requests of a text type; and
// small pictures (PNG, JPEG, GIF, WebP, AVIF, icons; SVG is text). Not
// scripts, stylesheets, fonts, media and the like: they are the site's own
// files, large, and the same for everyone; but every request that failed
// (4xx, 5xx) has its body read, whatever its type, as its error page says
// why. A binary body of a request whose body is read (a fetch() of a ZIP)
// is sent as its size and MIME type alone. Nor what has no body: a
// preflight or OPTIONS request, HEAD, 204, 304, a redirect.
//
// What it costs, and the limits that keep a page from making it cost more:
// a debugger call per body, at most MAX_IN_FLIGHT at once, MAX_QUEUED more
// waiting (past that, a body is left out); a text body up to MAX_TEXT_BYTES,
// a picture up to MAX_IMAGE_BYTES; and at most SESSION_BUDGET_UNITS of bodies
// per recording, after which they are all left out. The requests waiting for
// their end are remembered (their type, method, status, MIME type and the
// bytes received so far), MAX_TRACKED of them at most.
//
// The bodies of the tab's frames on other sites and its workers are read by
// a ResponseBodies of their own, with smaller limits (CHILD_LIMITS: one read
// at a time, a short queue, a budget of their own, and no pictures or
// beacons), so a page full of ad frames never takes the reads or the budget
// of the page's own bodies (see src/recorder.js).
//
// The bytes received are also what the request's Network.loadingFinished is
// sent with, as `decodedBodyLength` (the sum of the dataLength of its
// Network.dataReceived events: the size of the body after it was
// decompressed, which DevTools shows under the size it took on the wire).

/**
 * The largest body Chrome keeps for the debugger to read (its
 * maxResourceBufferSize, which src/recorder.js sets to this): a larger one
 * is not kept, so it could not be read.
 */
export const NETWORK_BODY_BYTES = 1024 * 1024;
/** The text bodies read at most, in bytes of UTF-8; a bigger one is left out, whole. Never more than Chrome keeps. */
export const MAX_TEXT_BYTES = NETWORK_BODY_BYTES;
/** The pictures sent at most, in bytes. */
export const MAX_IMAGE_BYTES = 64 * 1024;
/**
 * Characters of a text body sent, at most: what the report keeps of one
 * (MAX_BODY in src/report/model.rs). The rest is not sent (`truncated`),
 * which keeps the host from redacting four times what anyone sees.
 */
export const SENT_TEXT_UNITS = 256 * 1024;
/** The bodies one recording sends at most, in UTF-16 units of their text (base64 for pictures). */
export const SESSION_BUDGET_UNITS = 32 * 1024 * 1024;
/** Bodies read from the debugger at once. */
export const MAX_IN_FLIGHT = 4;
/** Bodies waiting for one of those reads; past this, a body is left out. */
export const MAX_QUEUED = 200;
/** Requests followed until their end; past this, a new one gets no body and no decoded size. */
export const MAX_TRACKED = 20000;
/** How long one read of a body may take. */
export const READ_TIMEOUT_MS = 3000;

/** The limits of the page's own bodies. */
export const PAGE_LIMITS = Object.freeze({
  maxInFlight: MAX_IN_FLIGHT,
  maxQueued: MAX_QUEUED,
  budgetUnits: SESSION_BUDGET_UNITS,
  budgetOmitted: "the session's body budget (32 MiB) was used up",
  skipTypes: new Set(),
});
/**
 * The limits of the bodies of the tab's frames on other sites and its
 * workers, apart from the page's: an ad frame's pixels and beacons have
 * nothing to read.
 */
export const CHILD_LIMITS = Object.freeze({
  maxInFlight: 1,
  maxQueued: 50,
  budgetUnits: 8 * 1024 * 1024,
  budgetOmitted: "the body budget of the session's frames on other sites and workers (8 MiB) was used up",
  skipTypes: new Set(['Image', 'Ping', 'Media', 'Font']),
});

export const OMITTED = Object.freeze({
  image: 'image larger than 64 KiB',
  binary: 'binary body',
  budget: "the session's body budget (32 MiB) was used up",
  busy: 'too many responses at once',
  timeout: 'reading the body timed out',
  none: 'Chrome returned no body',
  detached: 'the debugger was cut off before the body was read',
  evicted: 'Chrome no longer had the body (too many large responses at once)',
  gone: 'Chrome no longer had the body',
});

/** Why a text body of `bytes` bytes is left out. */
export const tooLarge = (bytes) => `larger than 1 MiB (${bytes} bytes)`;

/** Pictures whose bodies are sent, by MIME type. */
const IMAGE_TYPES = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp', 'image/avif', 'image/x-icon', 'image/vnd.microsoft.icon']);
/** Resource types whose text bodies are sent; Other only when its MIME type is text. */
const TEXT_RESOURCES = new Set(['Document', 'XHR', 'Fetch', 'EventSource']);
/**
 * Resource types whose JavaScript bodies are data the page asked for, or a
 * page itself, not the site's code: a Script's is left out (but for an
 * error, below).
 */
const JAVASCRIPT_RESOURCES = new Set(['XHR', 'Fetch', 'Document', 'Other']);

/** `text/html` of `Text/HTML; charset=utf-8`. */
export function essence(mimeType) {
  return typeof mimeType === 'string' ? mimeType.split(';')[0].trim().toLowerCase() : '';
}

/** Whether `status` says the request failed (4xx, 5xx), when every body is read, whatever its type. */
const isError = (status) => Number.isFinite(status) && status >= 400;

/**
 * Whether a body of `mimeType` is text, for a request of resource `type`
 * answered with `status`: text/*, JSON, XML (SVG too), GraphQL, form data,
 * and JavaScript that is not one of the page's scripts (those are left out
 * by their type, Script, unless they failed).
 */
export function isTextType(mimeType, type, status) {
  const mime = essence(mimeType);
  if (mime.startsWith('text/') || mime.includes('json') || mime.includes('xml') || mime.includes('graphql')) return true;
  if (mime === 'application/x-www-form-urlencoded') return true;
  const script = mime.includes('javascript') || mime.includes('ecmascript');
  return script && (JAVASCRIPT_RESOURCES.has(type) || isError(status));
}

/**
 * What to do with the body of a request that ended: 'text' or 'image' to
 * read it as that, 'binary' to send only its size (read from Chrome when
 * its data events did not say it), or null to send nothing.
 *
 * A failed request (4xx, 5xx) has its body read whatever its type: a
 * script's or a stylesheet's error page says why it failed.
 * @param {{type?: string, method?: string, status?: number, mimeType?: string, responded?: boolean}} request
 */
export function bodyKind(request) {
  if (!request?.responded) return null;
  const { type, status } = request;
  const method = typeof request.method === 'string' ? request.method.toUpperCase() : 'GET';
  if (type === 'Preflight' || method === 'OPTIONS' || method === 'HEAD') return null;
  // No content, not modified, informational, and redirects: nothing to read.
  if (status === 204 || status === 304 || (Number.isFinite(status) && status >= 100 && status < 200) || (status >= 300 && status < 400)) return null;
  const mime = essence(request.mimeType);
  if (mime === 'image/svg+xml' && (type === 'Image' || isError(status) || TEXT_RESOURCES.has(type))) return 'text';
  if (IMAGE_TYPES.has(mime) && (type === 'Image' || isError(status))) return 'image';
  if (type === 'Image' && !isError(status)) return null;
  if (TEXT_RESOURCES.has(type) || isError(status)) {
    // No MIME type at all: read it, and send it if it is UTF-8 text.
    if (mime === '' || isTextType(mime, type, status)) return 'text';
    return 'binary';
  }
  if (type === 'Other' && isTextType(mime, type, status)) return 'text';
  return null;
}

/** The bytes of UTF-8 that `text` takes, without encoding it. */
export function utf8Length(text) {
  let bytes = 0;
  for (let i = 0; i < text.length; i += 1) {
    const unit = text.charCodeAt(i);
    if (unit < 0x80) bytes += 1;
    else if (unit < 0x800) bytes += 2;
    else if (unit >= 0xd800 && unit < 0xdc00 && i + 1 < text.length && (text.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
      // A surrogate pair: one character of four bytes.
      bytes += 4;
      i += 1;
    } else bytes += 3;
  }
  return bytes;
}

/** The bytes that base64 `data` stands for, without decoding it. */
export function base64Length(data) {
  const clean = data.replace(/[^A-Za-z0-9+/]/g, '');
  return Math.floor((clean.length * 3) / 4);
}

/** UTF-8 text from base64 `data`, or null when it is not valid UTF-8 (or not base64). */
export function decodeUtf8(data) {
  try {
    const binary = atob(data);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
    return new TextDecoder('utf-8', { fatal: true }).decode(bytes);
  } catch {
    return null;
  }
}

/**
 * The params of a Network.responseBody event for a body of `kind` read from
 * the debugger (`result`, Network.getResponseBody's answer), with `budget`
 * the units the session may still send:
 * `{requestId, mimeType, base64Encoded, body?, size?, omitted?}`, where
 * `size` is the bytes of the body (decoded from base64), and `omitted` says
 * why the body is left out, when it is.
 */
export function bodyParams(requestId, mimeType, kind, result, budget) {
  const params = { requestId, mimeType: typeof mimeType === 'string' ? mimeType : '', base64Encoded: false };
  const body = typeof result?.body === 'string' ? result.body : null;
  if (body === null) return { ...params, omitted: OMITTED.none };
  const base64 = result.base64Encoded === true;
  if (kind === 'binary' && base64) return { ...params, base64Encoded: true, size: base64Length(body), omitted: OMITTED.binary };
  if (kind === 'image') {
    const size = base64 ? base64Length(body) : utf8Length(body);
    if (size > MAX_IMAGE_BYTES) return { ...params, base64Encoded: base64, size, omitted: OMITTED.image };
    return withinBudget({ ...params, base64Encoded: base64, size }, body, false, budget);
  }
  if (!base64) {
    const size = utf8Length(body);
    if (size > MAX_TEXT_BYTES) return { ...params, size, omitted: tooLarge(size) };
    return withinBudget({ ...params, size }, ...firstPart(body), budget);
  }
  // Text Chrome sent as base64 (it does for a body it could not decode as
  // its charset says, or with no MIME type): sent as text when it is UTF-8.
  const encoded = base64Length(body);
  if (encoded > MAX_TEXT_BYTES) return { ...params, base64Encoded: true, size: encoded, omitted: tooLarge(encoded) };
  const text = decodeUtf8(body);
  if (text === null) return { ...params, base64Encoded: true, size: encoded, omitted: OMITTED.binary };
  return withinBudget({ ...params, size: utf8Length(text) }, ...firstPart(text), budget);
}

/** The first SENT_TEXT_UNITS of a text body, never half a character, and whether that is not all of it. */
function firstPart(text) {
  if (text.length <= SENT_TEXT_UNITS) return [text, false];
  let end = SENT_TEXT_UNITS;
  const last = text.charCodeAt(end - 1);
  if (last >= 0xd800 && last <= 0xdbff) end -= 1;
  return [text.slice(0, end), true];
}

function withinBudget(params, body, truncated, budget) {
  if (body.length > budget) return { ...params, omitted: OMITTED.budget };
  return truncated ? { ...params, body, truncated: true } : { ...params, body };
}

/** What is known of one request until it ends. */
class Followed {
  constructor(type, method) {
    this.type = type;
    this.method = method;
    this.status = undefined;
    this.mimeType = '';
    this.responded = false;
    /** The sum of its Network.dataReceived dataLength, or null before the first. */
    this.decoded = null;
  }
}

/**
 * The response bodies of one recording. `read(requestId)` asks the debugger
 * for a body (Network.getResponseBody); `post(params, t)` sends a
 * Network.responseBody event at time `t`; `canRead()` says whether the
 * debugger may be asked now (it is attached, and the recording not
 * stopping).
 */
export class ResponseBodies {
  /**
   * @param {{read: (requestId: string) => Promise<{body?: string, base64Encoded?: boolean}>,
   *   post: (params: object, t: number) => void, canRead: () => boolean, timeoutMs?: number,
   *   withTimeout: (promise: Promise<any>, ms: number, what: string) => Promise<any>,
   *   isTimeout: (error: unknown) => boolean, errorText: (error: unknown) => string}} options
   * @param {typeof PAGE_LIMITS} [limits] PAGE_LIMITS, or CHILD_LIMITS for frames on other sites and workers
   */
  constructor(options, limits = PAGE_LIMITS) {
    this.options = options;
    this.limits = limits;
    /** @type {Map<string, Followed>} by request ID */
    this.requests = new Map();
    /** Bodies to read: [requestId, mimeType, kind, t]. */
    this.queue = [];
    /** Reads under way. */
    this.inFlight = new Set();
    /** Units of bodies the recording may still send. */
    this.budget = limits.budgetUnits;
  }

  /** A Network.requestWillBeSent: a request, or the next hop of a redirect. */
  requestWillBeSent(params) {
    const id = params?.requestId;
    if (typeof id !== 'string') return;
    const method = params.request?.method;
    const known = this.requests.get(id);
    if (known) {
      // The next hop: its response is still to come.
      known.method = method;
      known.type = params.type ?? known.type;
      known.responded = false;
      known.decoded = null;
      return;
    }
    if (this.requests.size >= MAX_TRACKED) return;
    this.requests.set(id, new Followed(params.type, method));
  }

  /** A Network.responseReceived. */
  responseReceived(params) {
    const request = this.requests.get(params?.requestId);
    if (!request) return;
    request.type = params.type ?? request.type;
    request.status = params.response?.status;
    request.mimeType = typeof params.response?.mimeType === 'string' ? params.response.mimeType : '';
    request.responded = true;
    // What the server said it sends: at least the bytes on the wire, a
    // floor for the body when no dataReceived comes (a cached response).
    const headers = params.response?.headers ?? {};
    const name = Object.keys(headers).find((key) => key.toLowerCase() === 'content-length');
    const declared = name === undefined ? NaN : Number(headers[name]);
    request.declared = Number.isSafeInteger(declared) && declared >= 0 ? declared : null;
  }

  /** A Network.dataReceived: counts the bytes of the body. */
  dataReceived(params) {
    const request = this.requests.get(params?.requestId);
    const length = params?.dataLength;
    if (!request || !Number.isSafeInteger(length) || length < 0) return;
    request.decoded = (request.decoded ?? 0) + length;
  }

  /** Whether request `id` is followed until its end. */
  follows(id) {
    return this.requests.has(id);
  }

  /** A Network.loadingFailed: the request is forgotten. */
  loadingFailed(params) {
    this.requests.delete(params?.requestId);
  }

  /**
   * The bytes the body of request `id` took once decoded, as its
   * Network.dataReceived events counted them, or null when none came (or the
   * request is not followed).
   */
  decodedLength(id) {
    return this.requests.get(id)?.decoded ?? null;
  }

  /**
   * A Network.loadingFinished at `t`: the request is forgotten, and its body
   * read if it is wanted (or the reason it is left out sent at once).
   */
  loadingFinished(params, t) {
    const id = params?.requestId;
    const request = this.requests.get(id);
    if (!request) return;
    this.requests.delete(id);
    if (this.limits.skipTypes.has(request.type)) return;
    const kind = bodyKind(request);
    if (kind === null) return;
    const { mimeType } = request;
    // Never read a body known to be too big, from what came in or what the server declared.
    const decoded = request.decoded ?? (request.declared > MAX_TEXT_BYTES ? request.declared : null);
    const say = (fields) => this.options.post({ requestId: id, mimeType, base64Encoded: false, ...fields }, t);
    if (kind === 'binary' && decoded !== null) say({ base64Encoded: true, size: decoded, omitted: OMITTED.binary });
    // Known to be too big from what came in: not read at all.
    else if (decoded !== null && kind === 'text' && decoded > MAX_TEXT_BYTES) say({ size: decoded, omitted: tooLarge(decoded) });
    else if (decoded !== null && kind === 'image' && decoded > MAX_IMAGE_BYTES) say({ base64Encoded: true, size: decoded, omitted: OMITTED.image });
    // A binary body is read only for its size, which takes none of the budget.
    else if (this.budget <= 0 && kind !== 'binary') say({ omitted: this.limits.budgetOmitted });
    else if (!this.options.canRead()) {
      // Stopping, or the debugger is gone: the body cannot be read.
    } else if (this.queue.length >= this.limits.maxQueued) say({ omitted: OMITTED.busy });
    else {
      this.queue.push([id, mimeType, kind, t]);
      this.next();
    }
  }

  /** Starts the reads waiting, up to the limits' maxInFlight at once. */
  next() {
    while (this.inFlight.size < this.limits.maxInFlight && this.queue.length > 0) {
      if (!this.options.canRead()) {
        this.queue.length = 0;
        return;
      }
      const [id, mimeType, kind, t] = this.queue.shift();
      const reading = this.readOne(id, mimeType, kind, t).finally(() => {
        this.inFlight.delete(reading);
        this.next();
      });
      this.inFlight.add(reading);
    }
  }

  async readOne(id, mimeType, kind, t) {
    const { read, post, withTimeout, isTimeout, errorText, timeoutMs = READ_TIMEOUT_MS } = this.options;
    let params;
    try {
      const result = await withTimeout(read(id), timeoutMs, OMITTED.timeout);
      params = bodyParams(id, mimeType, kind, result, this.budget);
      if (params.omitted === OMITTED.budget) params.omitted = this.limits.budgetOmitted;
    } catch (error) {
      let omitted = isTimeout(error) ? OMITTED.timeout : shortError(errorText(error));
      if (!isTimeout(error) && !this.options.canRead() && /detached|not attached|target closed/i.test(omitted)) omitted = OMITTED.detached;
      params = { requestId: id, mimeType: typeof mimeType === 'string' ? mimeType : '', base64Encoded: false, omitted };
    }
    if (typeof params.body === 'string') this.budget -= params.body.length;
    post(params, t);
  }

  /**
   * The recording stops: nothing more is read, the bodies waiting are
   * dropped, and the reads under way are waited for, `ms` at most, so the
   * bodies they bring are sent before the session ends.
   */
  async drain(ms) {
    this.queue.length = 0;
    this.requests.clear();
    if (this.inFlight.size === 0) return;
    let timer;
    const cap = new Promise((resolve) => {
      timer = setTimeout(resolve, ms);
    });
    await Promise.race([Promise.allSettled([...this.inFlight]), cap]);
    clearTimeout(timer);
  }

  /** The debugger is gone: the requests it reported will not end, and their bodies cannot be read. */
  reset() {
    this.queue.length = 0;
    this.requests.clear();
  }
}

/**
 * Why a body could not be read, from the debugger's error: said plainly
 * for the errors Chrome gives when it dropped the body, else the error's
 * first line, at most 200 characters.
 */
export function shortError(text) {
  const line = String(text ?? '').split('\n')[0].trim();
  if (/evicted from inspector cache/i.test(line)) return OMITTED.evicted;
  if (/no (resource|data found for resource) with given identifier/i.test(line)) return OMITTED.gone;
  return (line || 'the body could not be read').slice(0, 200);
}
