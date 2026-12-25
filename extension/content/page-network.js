// Reports the bodies of the responses the page's own fetch() and
// XMLHttpRequest calls receive, while its tab is recorded without the
// debugger (see src/network-log.js: chrome.webRequest gives no bodies).
// Runs in the page's own (MAIN) world, the only place that sees them, and
// hands each body to content/console-relay.js in the extension's isolated
// world, which sends it on to the service worker with the console's
// entries. The service worker matches it to the request chrome.webRequest
// saw, by its address and method, and sends it as the debugger's would be.
//
// fetch is wrapped, and XMLHttpRequest's open and send: the wrappers call
// what they replaced, and read the body only once the page has it. A
// fetch() response is read from a clone (Response.clone), so the page's own
// copy is untouched; reading stops past MAX_BODY_BYTES, and the clone is
// cancelled. Only text is reported (HTML, JSON, XML, GraphQL, JavaScript,
// form data, text/*), not streams of events, and not bodies bigger than
// MAX_BODY_BYTES, as with the debugger; a response the page cannot read
// (opaque, from another origin without CORS) is not read either.
//
// The page can see and call this script, as it shares its world: what it
// reports is no more than what the page could log itself, and it is
// redacted like the rest. A disarm restores what is still wrapped.
(() => {
  const KEY = '__stepcastNetwork';
  const previous = globalThis[KEY];
  if (previous) {
    previous.arm();
    return;
  }

  /** The event the relay listens for, with the body as JSON in `detail`. */
  const EVENT = '__stepcast-network';
  /** The event the relay fires when it stops on its own (its extension is gone): this stops too. */
  const RELAY_GONE = '__stepcast-console-disarm';
  /** Bodies reported at most, in bytes of UTF-8, as MAX_TEXT_BYTES in src/response-bodies.js. */
  const MAX_BODY_BYTES = 1024 * 1024;

  // Taken now, so a page that replaces them later cannot break the reports.
  const stringify = JSON.stringify;
  const dispatch = EventTarget.prototype.dispatchEvent;
  const listen = EventTarget.prototype.addEventListener;
  const Custom = CustomEvent;
  const now = Date.now;
  const then = Promise.prototype.then;
  const Decoder = TextDecoder;
  const Bytes = Uint8Array;
  const originalFetch = typeof globalThis.fetch === 'function' ? globalThis.fetch : null;
  const Xhr = typeof XMLHttpRequest === 'function' ? XMLHttpRequest : null;
  const xhrOpen = Xhr?.prototype.open;
  const xhrSend = Xhr?.prototype.send;
  const xhrHeader = Xhr?.prototype.getResponseHeader;
  const headersGet = typeof Headers === 'function' ? Headers.prototype.get : null;
  const responseClone = typeof Response === 'function' ? Response.prototype.clone : null;
  const RequestClass = typeof Request === 'function' ? Request : null;
  /** What each XMLHttpRequest was opened with: its method. */
  const opened = new WeakMap();

  let armed = true;

  /** `text/html` of `Text/HTML; charset=utf-8`. */
  function essence(mimeType) {
    return typeof mimeType === 'string' ? mimeType.split(';')[0].trim().toLowerCase() : '';
  }

  /** Whether a body of `mimeType` is text worth reporting, as src/response-bodies.js judges a fetch's. */
  function isText(mimeType) {
    const mime = essence(mimeType);
    if (mime === 'text/event-stream') return false;
    return (
      mime.startsWith('text/') ||
      ['json', 'xml', 'graphql', 'javascript', 'ecmascript'].some((part) => mime.includes(part)) ||
      mime === 'application/x-www-form-urlencoded'
    );
  }

  function utf8Length(text) {
    let bytes = 0;
    for (let i = 0; i < text.length; i += 1) {
      const unit = text.charCodeAt(i);
      if (unit < 0x80) bytes += 1;
      else if (unit < 0x800) bytes += 2;
      else if (unit >= 0xd800 && unit < 0xdc00 && i + 1 < text.length && (text.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
        bytes += 4;
        i += 1;
      } else bytes += 3;
    }
    return bytes;
  }

  /** Reports one body; nothing the page passed can make it throw. */
  function report(url, method, mimeType, body) {
    if (!armed || typeof url !== 'string' || typeof body !== 'string') return;
    try {
      const size = utf8Length(body);
      if (size > MAX_BODY_BYTES) return;
      const detail = stringify({ url, method: String(method || 'GET').toUpperCase(), mimeType: String(mimeType ?? ''), body, size, t: now() });
      dispatch.call(window, new Custom(EVENT, { detail }));
    } catch {
      // Not reported.
    }
  }

  /** The text of a fetch() response's clone, or null past MAX_BODY_BYTES or when it is not UTF-8. */
  async function readText(response) {
    const reader = response.body?.getReader();
    if (!reader) return null;
    const chunks = [];
    let size = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > MAX_BODY_BYTES) {
        reader.cancel().catch(() => {});
        return null;
      }
      chunks.push(value);
    }
    const bytes = new Bytes(size);
    let at = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, at);
      at += chunk.byteLength;
    }
    return new Decoder('utf-8', { fatal: true }).decode(bytes);
  }

  function methodOf(input, init) {
    try {
      if (init && typeof init.method === 'string') return init.method;
      if (RequestClass && input instanceof RequestClass) return input.method;
    } catch {
      // A proxy that throws.
    }
    return 'GET';
  }

  /** Reads the body of a fetch() response the page got, if it is text. */
  function onFetched(response, method) {
    if (!armed || !headersGet || !responseClone) return;
    try {
      if (response.type === 'opaque' || response.type === 'opaqueredirect') return;
      const mimeType = headersGet.call(response.headers, 'content-type') ?? '';
      if (!isText(mimeType)) return;
      const length = Number(headersGet.call(response.headers, 'content-length'));
      if (Number.isFinite(length) && length > MAX_BODY_BYTES) return;
      const url = response.url;
      readText(responseClone.call(response)).then(
        (text) => {
          if (text !== null) report(url, method, mimeType, text);
        },
        () => {},
      );
    } catch {
      // A response that cannot be cloned (its body was used): not reported.
    }
  }

  const fetchWrapper = function fetch(input, init) {
    const result = originalFetch.apply(this, arguments);
    if (armed) {
      const method = methodOf(input, init);
      // Before the page's own callbacks, which are added once this returns:
      // the response is cloned before the page can read its body.
      try {
        then.call(result, (response) => onFetched(response, method), () => {});
      } catch {
        // Not a promise: a page's own fetch.
      }
    }
    return result;
  };

  const openWrapper = function open(method) {
    try {
      opened.set(this, typeof method === 'string' ? method : 'GET');
    } catch {
      // Not an XMLHttpRequest.
    }
    return xhrOpen.apply(this, arguments);
  };

  const sendWrapper = function send() {
    if (armed && opened.has(this)) {
      try {
        listen.call(this, 'loadend', onXhrEnd);
      } catch {
        // Not an XMLHttpRequest.
      }
    }
    return xhrSend.apply(this, arguments);
  };

  /** Reads the body of an XMLHttpRequest that ended, if it is text. */
  function onXhrEnd() {
    if (!armed) return;
    try {
      if (!this.status) return;
      const mimeType = xhrHeader.call(this, 'content-type') ?? '';
      if (!isText(mimeType)) return;
      let body = null;
      if (this.responseType === '' || this.responseType === 'text') body = this.responseText;
      else if (this.responseType === 'json') body = this.response === null ? null : stringify(this.response);
      if (typeof body === 'string') report(this.responseURL, opened.get(this), mimeType, body);
    } catch {
      // Not reported.
    }
  }

  /** What is wrapped, with what it replaced: [object, name, wrapper, original]. */
  const wrapped = [];

  function wrap(object, name, wrapper, original) {
    if (!object || typeof original !== 'function' || wrapped.some(([o, n]) => o === object && n === name)) return;
    try {
      object[name] = wrapper;
      wrapped.push([object, name, wrapper, original]);
    } catch {
      // Frozen.
    }
  }

  function arm() {
    armed = true;
    wrap(globalThis, 'fetch', fetchWrapper, originalFetch);
    wrap(Xhr?.prototype, 'open', openWrapper, xhrOpen);
    wrap(Xhr?.prototype, 'send', sendWrapper, xhrSend);
    window.addEventListener(RELAY_GONE, disarm, true);
  }

  function disarm() {
    armed = false;
    for (const [object, name, wrapper, original] of wrapped.splice(0)) {
      // A method the page replaced since is the page's to keep.
      try {
        if (object[name] === wrapper) object[name] = original;
      } catch {
        // Frozen.
      }
    }
    window.removeEventListener(RELAY_GONE, disarm, true);
    delete globalThis[KEY];
  }

  Object.defineProperty(globalThis, KEY, { value: { arm, disarm }, configurable: true });
  arm();
})();

// Names this script in stack traces, as content/page-console.js does: a
// request's initiator is the page's script, not stepcast's extension URL.
//# sourceURL=stepcast-page-network.js
