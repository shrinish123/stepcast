// The network requests of a tab recorded without the debugger, from
// chrome.webRequest, as the DevTools Protocol events the host already
// redacts and the report already reads: Network.requestWillBeSent,
// responseReceived, loadingFinished and loadingFailed. So the same
// redaction rules apply to them, field for field.
//
// What chrome.webRequest gives, and so what these requests have: the URL,
// method, resource type, request and response headers, status and status
// text, the server's IP address and the protocol (`http/1.1`, `h2`, from the
// status line), the origin that made the request (`initiator`, of type
// `other`: webRequest does not say whether a script or the parser did),
// whether the response came from the cache, redirects, and why a request
// failed. And the request's body, from the `requestBody` option of
// onBeforeRequest, up to 64 KiB as the debugger's maxPostDataSize (a bigger
// one, an uploaded file or one that is not UTF-8 says only hasPostData);
// form data Chrome parsed is sent as application/x-www-form-urlencoded.
//
// What it does not give, and so what these requests lack next to the
// debugger's: the bodies of responses; the timing of each phase (DNS,
// connection, TLS, waiting, download), only when each event came; the sizes
// of the response, encoded or decoded; the initiator's stack; and, without
// the `extraHeaders` option, Cookie, Referer, Origin, Accept-Language and
// Accept-Encoding from the request headers and Set-Cookie from the response
// headers (the debugger's Network.requestWillBeSent leaves out cookies too,
// but its ExtraInfo events carry them). fetch() and XMLHttpRequest are one
// type to chrome.webRequest, shown as XHR. Requests a service worker makes
// have no tab, so they are not seen; the tab's icon, which Chrome fetches
// for the page, is.
//
// Chrome sends a request's events in this order: onBeforeRequest,
// onSendHeaders (with the request headers), then onBeforeRedirect, or
// onResponseStarted and onCompleted, or onErrorOccurred at any point. Its
// start is held back until the request headers come, so each hop is one
// requestWillBeSent with its headers; a request that fails or is answered
// before then (from a cache, or blocked) is announced without them.
// A redirect keeps the request ID, and the next hop's requestWillBeSent
// carries the redirect response, as the debugger sends it.

/** The webRequest events listened to, and what each one asks Chrome to include. */
const EVENTS = [
  ['onBeforeRequest', ['requestBody']],
  ['onSendHeaders', ['requestHeaders']],
  ['onBeforeRedirect', ['responseHeaders']],
  ['onResponseStarted', ['responseHeaders']],
  ['onCompleted', []],
  ['onErrorOccurred', []],
];

/** Requests followed at once; past this a new request is not recorded, so a page cannot grow the map without end. */
export const MAX_OPEN_REQUESTS = 5000;
/** How long a request the debugger saw start is waited for (see NetworkLog.adopt). */
export const ADOPT_MS = 30_000;
/** How far apart the debugger's start of a request and its resource timing's may be. */
const ADOPTED_START_MS = 2000;
/** How far apart chrome.webRequest's end of a request and its resource timing's may be. */
const TOLD_END_MS = 250;
/** Ends of handed-over requests chrome.webRequest told of, kept to tell their resource timing from the others'. */
const MAX_TOLD_ENDS = 200;
/** How far either side of the cut-off a request's resource timing may say it started or ended, as clocks go. */
const CUT_SLACK_MS = 50;

/**
 * The request in `adopted` (see NetworkLog.adopt) that ended as `end`
 * says (`{url, start}`, from the page's resource timing), taken off the
 * list, or null: one with the same address that started before it was
 * handed over and ended after (a request the page makes again after the
 * cut-off is another, and so is one that ended before it), the closest in
 * time to when the debugger saw it start, within ADOPTED_START_MS.
 */
export function takeEnded(adopted, end, ended = []) {
  const url = withoutFragment(end?.url);
  if (!Number.isFinite(end?.start)) return null;
  // The end of one chrome.webRequest has told of already is that one's.
  const told = ended.findIndex((seen) => seen.url === url && Math.abs(seen.at - end.end) <= TOLD_END_MS);
  if (told !== -1) {
    ended.splice(told, 1);
    return null;
  }
  const candidates = [];
  for (let i = 0; i < adopted.length; i += 1) {
    const request = adopted[i];
    if (request.url !== url || !Number.isFinite(request.t) || end.start > request.cutAt + CUT_SLACK_MS) continue;
    // In flight at the cut-off, it ended after it: an identical request
    // that ended well before (the debugger told of its end) is another.
    if (!Number.isFinite(end.end) || end.end < request.cutAt - CUT_SLACK_MS) continue;
    const apart = Math.abs(request.t - end.start);
    if (apart <= ADOPTED_START_MS) candidates.push({ i, apart, t: request.t });
  }
  if (candidates.length === 0) return null;
  // Of those as close in time as the closest, the oldest (identical
  // requests Chrome's cache lets through one at a time end in the order
  // they were made); ends are taken oldest first too.
  const closest = Math.min(...candidates.map((candidate) => candidate.apart));
  const near = candidates.filter((candidate) => candidate.apart <= closest + CUT_SLACK_MS);
  const best = near.reduce((a, b) => (b.t < a.t ? b : a));
  const [request] = adopted.splice(best.i, 1);
  // Started together, any of them could be this one: it is ended, but
  // with nothing of the response that may be another's (`unsure`).
  return near.length > 1 ? { ...request, unsure: true } : request;
}

/** chrome.webRequest resource types, as the debugger names them. */
const RESOURCE_TYPES = {
  main_frame: 'Document',
  sub_frame: 'Document',
  stylesheet: 'Stylesheet',
  script: 'Script',
  image: 'Image',
  font: 'Font',
  xmlhttprequest: 'XHR',
  ping: 'Ping',
  csp_report: 'CSPViolationReport',
  media: 'Media',
  websocket: 'WebSocket',
  webbundle: 'WebBundle',
};

/** This extension's own origin, `chrome-extension://<id>`, or '' outside Chrome. */
function ownOrigin() {
  try {
    return chrome.runtime.getURL('').replace(/\/$/, '');
  } catch {
    return '';
  }
}

/**
 * Whether a request to `url` is noise rather than something the page asked
 * a server for: a data: or blob: URL (whose address is the whole content:
 * a 200 KB image was recorded whole, twice), or another extension's page or
 * file. `initiator` is the origin or URL the request came from, if known: a
 * request another extension's frame makes is that extension's, not the
 * page's.
 */
export function isNoise(url, initiator = '') {
  if (typeof url !== 'string') return false;
  if (/^(data|blob):/i.test(url)) return true;
  return [url, initiator].some((address) => isOtherExtension(address));
}

function isOtherExtension(address) {
  if (typeof address !== 'string' || !/^chrome-extension:/i.test(address)) return false;
  const own = ownOrigin();
  return !own || !address.toLowerCase().startsWith(own.toLowerCase());
}

/** `url` without its #fragment, which webRequest URLs never have. */
export function withoutFragment(url) {
  const hash = typeof url === 'string' ? url.indexOf('#') : -1;
  return hash === -1 ? url : url.slice(0, hash);
}

/**
 * Whether a Network.requestWillBeSent the debugger sent is noise (see
 * isNoise): its URL, or the document or script that made it.
 */
export function isNoiseEvent(params) {
  const url = params?.request?.url;
  return isNoise(url) || [params?.documentURL, params?.initiator?.url].some((from) => isNoise('', from));
}

/**
 * webRequest headers ([{name, value}]) as the debugger sends them: an object,
 * with repeated headers joined by newlines. Binary values are left out.
 */
export function headerObject(list) {
  const headers = {};
  for (const header of Array.isArray(list) ? list : []) {
    if (typeof header?.name !== 'string' || typeof header.value !== 'string') continue;
    headers[header.name] = header.name in headers ? `${headers[header.name]}\n${header.value}` : header.value;
  }
  return headers;
}

const requestId = (details) => `webrequest-${details.requestId}`;
/** `params` under the debugger's request ID, for a request it saw start. */
const as = (request, params) => (request.id === null ? params : { ...params, requestId: request.id });

function contentType(headers) {
  const name = Object.keys(headers).find((key) => key.toLowerCase() === 'content-type');
  return name ? headers[name].split(';')[0].trim() : '';
}

/** The response part of a debugger event, from a webRequest event that has a status. */
function response(details) {
  const headers = headerObject(details.responseHeaders);
  const response = {
    url: details.url,
    status: details.statusCode,
    statusText: statusText(details.statusLine),
    headers,
    mimeType: contentType(headers),
    fromDiskCache: details.fromCache === true,
  };
  if (typeof details.ip === 'string' && details.ip !== '') response.remoteIPAddress = details.ip;
  const protocol = statusProtocol(details.statusLine);
  if (protocol) response.protocol = protocol;
  return response;
}

/** `http/1.1` of `HTTP/1.1 200 OK`, as the debugger names protocols, or null. */
export function statusProtocol(line) {
  const first = typeof line === 'string' ? line.trim().split(/\s+/)[0] : '';
  return /^[A-Za-z][\w.+/-]*$/.test(first ?? '') ? first.toLowerCase() : null;
}

/** Request bodies sent at most, in bytes, as the debugger's maxPostDataSize (src/recorder.js). */
export const MAX_POST_DATA_BYTES = 64 * 1024;

/**
 * A request's body from onBeforeRequest's `requestBody`, as the debugger
 * sends it: `{hasPostData: true, postData?}`, or null when it has none.
 * postData is the body as UTF-8 text, up to MAX_POST_DATA_BYTES; a body that
 * is bigger, holds a file, or is not UTF-8 says only hasPostData. Form data
 * Chrome parsed is sent as application/x-www-form-urlencoded.
 */
export function postData(requestBody) {
  if (!requestBody || typeof requestBody !== 'object') return null;
  const has = { hasPostData: true };
  if (requestBody.formData && typeof requestBody.formData === 'object') {
    const form = new URLSearchParams();
    for (const [name, values] of Object.entries(requestBody.formData)) {
      for (const value of Array.isArray(values) ? values : [values]) form.append(name, typeof value === 'string' ? value : String(value));
    }
    const text = form.toString();
    return new TextEncoder().encode(text).length <= MAX_POST_DATA_BYTES ? { ...has, postData: text } : has;
  }
  if (!Array.isArray(requestBody.raw)) return requestBody.error ? has : null;
  if (requestBody.raw.length === 0) return null;
  const parts = [];
  let size = 0;
  for (const part of requestBody.raw) {
    // A file being uploaded: Chrome gives its path, never its bytes.
    if (!(part?.bytes instanceof ArrayBuffer)) return has;
    size += part.bytes.byteLength;
    if (size > MAX_POST_DATA_BYTES) return has;
    parts.push(new Uint8Array(part.bytes));
  }
  const bytes = new Uint8Array(size);
  let at = 0;
  for (const part of parts) {
    bytes.set(part, at);
    at += part.length;
  }
  try {
    return { ...has, postData: new TextDecoder('utf-8', { fatal: true }).decode(bytes) };
  } catch {
    return has;
  }
}

/** `Not Found` of `HTTP/1.1 404 Not Found`. */
function statusText(line) {
  return typeof line === 'string' ? line.replace(/^\S+\s+\d+\s*/, '') : '';
}

/**
 * Network.requestWillBeSent for one hop of a request, with the redirect that
 * led to it, if any, and its body (see postData), if it has one.
 */
export function requestWillBeSent(details, requestHeaders, redirect, body = null) {
  const params = {
    requestId: requestId(details),
    type: RESOURCE_TYPES[details.type] ?? 'Other',
    request: { url: details.url, method: details.method, headers: headerObject(requestHeaders), ...(body ?? {}) },
  };
  if (details.frameId === 0 && details.type === 'main_frame') params.documentURL = details.url;
  if (typeof details.initiator === 'string') params.initiator = { type: 'other', url: details.initiator };
  if (redirect) params.redirectResponse = response(redirect);
  return params;
}

export function responseReceived(details) {
  return { requestId: requestId(details), type: RESOURCE_TYPES[details.type] ?? 'Other', response: response(details) };
}

export function loadingFailed(details) {
  const error = typeof details.error === 'string' ? details.error : 'net::ERR_FAILED';
  // What the debugger says of a request the page or the person called off.
  return { requestId: requestId(details), errorText: error, canceled: error === 'net::ERR_ABORTED' };
}

/**
 * One request being followed: its hop not yet announced, the redirect that
 * led to it, and its body, taken from onBeforeRequest at once (an upload's
 * bytes are not kept).
 */
class Followed {
  constructor(details, id = null) {
    this.announced = false;
    this.redirect = null;
    /** The debugger's request ID, for one it saw start (see NetworkLog.adopt). */
    this.id = id;
    this.hop(details);
  }

  /** The request's next hop (or its first) begins, with `details` from onBeforeRequest. */
  hop(details) {
    const { requestBody, ...rest } = details;
    this.details = rest;
    this.body = postData(requestBody);
    this.announced = false;
  }
}

/**
 * Follows the requests of one tab. `emit(method, params)` gets each event,
 * at the moment it happens. Listening costs Chrome a message to the service
 * worker per request of the tab, so it lasts only while the tab is recorded
 * without the debugger.
 */
export class NetworkLog {
  /**
   * @param {number} tabId
   * @param {(method: string, params: object, frame?: {top: boolean, document: boolean, frameOrigin: string | null}) => void} emit
   *   gets each event; a request's start also says which frame it is for, which the debugger's
   *   events say with frame IDs
   */
  constructor(tabId, emit) {
    this.tabId = tabId;
    this.emit = emit;
    /** @type {Map<string, Followed>} by webRequest request ID */
    this.requests = new Map();
    /** Whether requests that start now are recorded. */
    this.taking = false;
    this.listeners = [];
    /** The address of the last document the tab requested for its top frame, until a page change takes it. */
    this.documentUrl = null;
    /** Requests the debugger saw start and not end, waited for by URL and method (see adopt): {requestId, url, method, until}. */
    this.adopted = [];
    this.adoptTimer = null;
    /** When chrome.webRequest saw handed-over requests end: {url, at} (see takeEnded). */
    this.toldEnds = [];
  }

  /**
   * Follows to their end requests the debugger saw start before it was cut
   * off, `{requestId, url, method}` each, oldest first: chrome.webRequest's
   * next event of a request it was not following, with the same URL and
   * method, is taken for the first of them, and its end is sent under the
   * debugger's request ID. Those not seen within ADOPT_MS are let go.
   */
  adopt(requests) {
    const cutAt = Date.now();
    const until = cutAt + ADOPT_MS;
    for (const request of requests) {
      if (this.adopted.length >= MAX_OPEN_REQUESTS) break;
      this.adopted.push({ ...request, url: withoutFragment(request.url), cutAt, until });
    }
  }

  /** The request the debugger saw start that ended as `end` says, taken off the list (see takeEnded), or null. */
  takeEnded(end) {
    const request = takeEnded(this.adopted, end, this.toldEnds);
    // The caller sends its end now; nothing else may be left to listen for.
    if (request) queueMicrotask(() => this.stopIfDone());
    return request;
  }

  /** The request the debugger saw start that `details` is an event of, taken off the list, or null. */
  takeAdopted(details) {
    const now = Date.now();
    this.adopted = this.adopted.filter((request) => request.until > now);
    const url = withoutFragment(details.url);
    const matching = this.adopted.filter((request) => request.url === url && request.method === details.method);
    // Identical requests in flight at once cannot be told apart by their
    // address: none is guessed at. The resource timing ends them (see
    // takeEnded), by when each started.
    if (matching.length !== 1) return null;
    return this.adopted.splice(this.adopted.indexOf(matching[0]), 1)[0];
  }

  /** Notes that the tab requested `url` for its top frame before this log began (the debugger saw it). */
  documentRequested(url) {
    if (typeof url === 'string') this.documentUrl = withoutFragment(url);
  }

  /**
   * Whether the tab's top frame changed to `url` by loading a new document
   * (it was requested), rather than within its document (history.pushState,
   * a #fragment), which chrome.tabs.onUpdated does not tell apart. A
   * document restored from the back/forward cache is not requested, so it
   * counts as a change within the document.
   */
  takeDocument(url) {
    const requested = this.documentUrl !== null && this.documentUrl === withoutFragment(url);
    if (requested) this.documentUrl = null;
    return requested;
  }

  get listening() {
    return this.listeners.length > 0;
  }

  /** Starts recording the tab's requests. */
  start() {
    this.taking = true;
    if (this.listening) return;
    const filter = { urls: ['<all_urls>'], tabId: this.tabId };
    for (const [name, extra] of EVENTS) {
      const listener = (details) => this.on(name, details);
      try {
        chrome.webRequest[name].addListener(listener, filter, extra.length > 0 ? extra : undefined);
        this.listeners.push([name, listener]);
      } catch {
        // No webRequest permission: the requests go unrecorded.
      }
    }
  }

  /**
   * Records no new requests, as the debugger records them again from now
   * on, but follows the ones in flight to their end, announced or not (the
   * debugger saw them start before its events were taken); then stops
   * listening.
   */
  stopNew() {
    this.taking = false;
    // The debugger, back, sends the ends of the requests it saw start that
    // are still in flight, under the same IDs: they are its again. Those
    // not seen yet are returned, for the page's resource timing to end
    // those that ended meanwhile (see Recorder.endFromTiming).
    const left = this.adopted;
    this.adopted = [];
    clearTimeout(this.adoptTimer);
    this.adoptTimer = null;
    for (const [id, request] of this.requests) if (request.id !== null) this.requests.delete(id);
    this.stopIfDone();
    return left;
  }

  /** Stops listening, dropping the requests in flight. */
  stop() {
    this.taking = false;
    this.requests.clear();
    this.adopted = [];
    clearTimeout(this.adoptTimer);
    this.adoptTimer = null;
    for (const [name, listener] of this.listeners.splice(0)) {
      try {
        chrome.webRequest[name].removeListener(listener);
      } catch {
        // Gone with the permission.
      }
    }
  }

  on(name, details) {
    if (details?.tabId !== this.tabId) return;
    const id = String(details.requestId);
    let request = this.requests.get(id);
    // A page Chrome prerenders (speculation rules) is not the tab's page until it is shown.
    if (details.documentLifecycle === 'prerender') return;
    if (name === 'onBeforeRequest') {
      if (details.type === 'main_frame' && details.frameId === 0) this.documentUrl = details.url;
      if (isNoise(details.url, details.initiator)) {
        // A redirect to noise: the hop before it ends with its redirect.
        if (request) {
          if (request.redirect) this.emit('Network.responseReceived', as(request, responseReceived(request.redirect)));
          this.emit('Network.loadingFinished', as(request, { requestId: requestId(details) }));
          this.end(id, request);
        }
        return;
      }
      if (request) {
        // The next hop of a redirect: announced with its headers, carrying the redirect.
        request.hop(details);
        return;
      }
      if (!this.taking || this.requests.size >= MAX_OPEN_REQUESTS) return;
      this.requests.set(id, new Followed(details));
      return;
    }
    if (!request) {
      const adopted = this.adopted.length > 0 ? this.takeAdopted(details) : null;
      if (!adopted) return;
      // Announced already, by the debugger.
      request = new Followed(details, adopted.requestId);
      request.announced = true;
      this.requests.set(id, request);
    }
    switch (name) {
      case 'onSendHeaders':
        this.announce(request, details.requestHeaders);
        break;
      case 'onBeforeRedirect':
        this.announce(request);
        request.redirect = details;
        break;
      case 'onResponseStarted':
        this.announce(request);
        this.emit('Network.responseReceived', as(request, responseReceived(details)));
        break;
      case 'onCompleted':
        this.announce(request);
        this.emit('Network.loadingFinished', as(request, { requestId: requestId(details) }));
        this.end(id, request);
        break;
      case 'onErrorOccurred':
        this.announce(request);
        this.emit('Network.loadingFailed', as(request, loadingFailed(details)));
        this.end(id, request);
        break;
    }
  }

  /** Sends the start of the request's current hop, once. */
  announce(request, headers) {
    if (request.announced) return;
    request.announced = true;
    const { details } = request;
    this.emit('Network.requestWillBeSent', as(request, requestWillBeSent(details, headers, request.redirect, request.body)), {
      top: details.frameId === 0,
      document: details.frameId === 0 && details.type === 'main_frame',
      // The origin of the frame a request is for: a frame's own document is
      // its address, its resources come from that document.
      frameOrigin: details.frameId === 0 ? null : details.type === 'sub_frame' ? details.url : (details.documentUrl ?? details.initiator ?? null),
    });
    request.redirect = null;
  }

  end(id, request) {
    if (this.requests.get(id) === request) this.requests.delete(id);
    if (request.id !== null) {
      this.toldEnds.push({ url: withoutFragment(request.details.url), at: Date.now() });
      if (this.toldEnds.length > MAX_TOLD_ENDS) this.toldEnds.shift();
    }
    this.stopIfDone();
  }

  /** Stops listening once it records no new requests and follows none, nor waits for one the debugger saw start. */
  stopIfDone() {
    if (!this.taking && this.requests.size === 0 && this.adopted.length === 0) this.stop();
  }
}
