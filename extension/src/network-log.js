// The network requests of a tab recorded without the debugger, from
// chrome.webRequest, as the DevTools Protocol events the host already
// redacts and the report already reads: Network.requestWillBeSent,
// responseReceived, loadingFinished and loadingFailed. So the same
// redaction rules apply to them, field for field.
//
// What chrome.webRequest gives, and so what these requests have: the URL,
// method, resource type, request and response headers, status, whether the
// response came from the cache, redirects, and why a request failed. Not
// their bodies (the `requestBody` option is not asked for), and without the
// `extraHeaders` option Chrome leaves out Cookie, Referer, Origin,
// Accept-Language and Accept-Encoding from the request headers and
// Set-Cookie from the response headers, as the debugger's
// Network.requestWillBeSent leaves out cookies too. fetch() and
// XMLHttpRequest are one type to chrome.webRequest, shown as XHR. Requests a
// service worker makes have no tab, so they are not seen; the tab's icon,
// which Chrome fetches for the page, is.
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
  ['onBeforeRequest', []],
  ['onSendHeaders', ['requestHeaders']],
  ['onBeforeRedirect', ['responseHeaders']],
  ['onResponseStarted', ['responseHeaders']],
  ['onCompleted', []],
  ['onErrorOccurred', []],
];

/** Requests followed at once; past this a new request is not recorded, so a page cannot grow the map without end. */
export const MAX_OPEN_REQUESTS = 5000;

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

function contentType(headers) {
  const name = Object.keys(headers).find((key) => key.toLowerCase() === 'content-type');
  return name ? headers[name].split(';')[0].trim() : '';
}

/** The response part of a debugger event, from a webRequest event that has a status. */
function response(details) {
  const headers = headerObject(details.responseHeaders);
  return {
    url: details.url,
    status: details.statusCode,
    statusText: statusText(details.statusLine),
    headers,
    mimeType: contentType(headers),
    fromDiskCache: details.fromCache === true,
  };
}

/** `Not Found` of `HTTP/1.1 404 Not Found`. */
function statusText(line) {
  return typeof line === 'string' ? line.replace(/^\S+\s+\d+\s*/, '') : '';
}

/** Network.requestWillBeSent for one hop of a request, with the redirect that led to it, if any. */
export function requestWillBeSent(details, requestHeaders, redirect) {
  const params = {
    requestId: requestId(details),
    type: RESOURCE_TYPES[details.type] ?? 'Other',
    request: { url: details.url, method: details.method, headers: headerObject(requestHeaders) },
  };
  if (details.frameId === 0 && details.type === 'main_frame') params.documentURL = details.url;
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

/** One request being followed: its hop not yet announced, and the redirect that led to it. */
class Followed {
  constructor(details) {
    this.details = details;
    this.announced = false;
    this.redirect = null;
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
    if (this.requests.size === 0) this.stop();
  }

  /** Stops listening, dropping the requests in flight. */
  stop() {
    this.taking = false;
    this.requests.clear();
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
    const request = this.requests.get(id);
    // A page Chrome prerenders (speculation rules) is not the tab's page until it is shown.
    if (details.documentLifecycle === 'prerender') return;
    if (name === 'onBeforeRequest') {
      if (details.type === 'main_frame' && details.frameId === 0) this.documentUrl = details.url;
      if (isNoise(details.url, details.initiator)) {
        // A redirect to noise: the hop before it ends with its redirect.
        if (request) {
          if (request.redirect) this.emit('Network.responseReceived', responseReceived(request.redirect));
          this.emit('Network.loadingFinished', { requestId: requestId(details) });
          this.end(id, request);
        }
        return;
      }
      if (request) {
        // The next hop of a redirect: announced with its headers, carrying the redirect.
        request.details = details;
        request.announced = false;
        return;
      }
      if (!this.taking || this.requests.size >= MAX_OPEN_REQUESTS) return;
      this.requests.set(id, new Followed(details));
      return;
    }
    if (!request) return;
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
        this.emit('Network.responseReceived', responseReceived(details));
        break;
      case 'onCompleted':
        this.announce(request);
        this.emit('Network.loadingFinished', { requestId: requestId(details) });
        this.end(id, request);
        break;
      case 'onErrorOccurred':
        this.announce(request);
        this.emit('Network.loadingFailed', loadingFailed(details));
        this.end(id, request);
        break;
    }
  }

  /** Sends the start of the request's current hop, once. */
  announce(request, headers) {
    if (request.announced) return;
    request.announced = true;
    const { details } = request;
    this.emit('Network.requestWillBeSent', requestWillBeSent(details, headers, request.redirect), {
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
    if (!this.taking && this.requests.size === 0) this.stop();
  }
}
