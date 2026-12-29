// Two records of one tab's requests, made into one. A tab a recorded tab
// opens is recorded from chrome.webRequest from the moment Chrome names it
// (its early log: src/recorder.js, takeEarly), as its first requests come
// before its debugger could be on; once it joined, the debugger records it
// too. For a while both see the same requests, under different request IDs.
// Nothing is split by time: the two records are paired.
//
// While both record, each request's start (each hop of a redirect is one:
// Network.requestWillBeSent) is held for HOLD_MS, with the events of its
// request after it, waiting for its twin: a start of the other record
//   - with the same method and URL,
//   - that reached this worker within TWIN_MS of it (one clock: the time its
//     message was made, `t`, which for the early log's requests held until
//     the tab joined is when they came, not when they were sent),
//   - whose own time, where both say one (the debugger's `wallTime`, the
//     early log's from webRequest's `timeStamp`), is within STAMP_MS of its:
//     two requests to one URL a few hundred ms apart are two, whichever
//     record saw each;
//   - and, for a start the early log saw before the tab joined, that came
//     within FLUSHED_MS of its joining: the debugger's events of a request
//     from before then were not sent, so a start of the debugger's later is
//     of another request (a memory-cache hit, one a service worker answered,
//     which webRequest never sees).
// Twins are paired one to one, the oldest first. One of the pair is set
// aside: the early log's, unless the early log sent part of that request
// already (a redirect whose first hops only it saw): then the debugger's. A
// copy that sent a start already (a row in the report) is never set aside;
// two that both did are not paired. What is set aside waits for the verdict of the debugger's copy:
// if Chrome says a service worker or its memory cache answered it
// (`fromServiceWorker`, Network.requestServedFromCache), webRequest cannot
// have seen it, so the two were different requests, and the copy set aside
// is sent after all; otherwise, at the debugger's response or end, or after
// VERDICT_MS, it is dropped with every later event of its request.
// A start that finds no twin within HOLD_MS is sent. Nothing unpaired is
// ever dropped. Once the early log is done (see finish), everything goes on
// at once, but for the later events of a copy dropped.

/** How long a request's start waits for its twin from the other record. */
export const HOLD_MS = 1000;
/** How far apart, as they reached the worker, twins' starts may be: how late one record can be behind the other. Their own times decide (STAMP_MS). */
export const TWIN_MS = 3000;
/** How far apart twins' own times may be, where both records say one. */
export const STAMP_MS = 150;
/** How soon after the pairing began a start of the debugger's may be the twin of one the early log saw before. */
export const FLUSHED_MS = 50;
/** How long a copy set aside waits for its twin's verdict before it is dropped. */
export const VERDICT_MS = 10000;
/** Requests followed at once, at most; past it the oldest is forgotten (and sent, if held). */
export const MAX_PAIRING = 5000;
/** Copies dropped remembered, so their later events stay dropped. */
export const MAX_DROPPED = 10000;
/** Events a copy set aside keeps while it waits for its verdict. */
const MAX_ASIDE = 200;

/** The two records of a followed tab's requests. */
export const EARLY = 'early';
export const DEBUGGER = 'debugger';

/** Whether Chrome's message says a service worker or its memory cache answered the request: webRequest never sees those. */
function unseenByWebRequest(message) {
  if (message.method === 'Network.requestServedFromCache') return true;
  return message.method === 'Network.responseReceived' && message.params?.response?.fromServiceWorker === true;
}

/** Whether a message ends its request. */
/** Whether `message` is of a WebSocket the debugger reports: a row of its own. */
const isSocketEvent = (message) => message.method?.startsWith('Network.webSocket') ?? false;
/** Whether `message` starts a WebSocket's opening (webRequest's type `websocket`). */
const isSocketStart = (message) => message.method === 'Network.requestWillBeSent' && message.params?.type === 'WebSocket';
const ends = (message) => message.method === 'Network.loadingFinished' || message.method === 'Network.loadingFailed';

/**
 * Pairs the requests of a followed tab's two records while both record.
 * @param {(message: object) => void} send sends a message to the host
 * @param {{now?: () => number, setTimeout?: Function, clearTimeout?: Function, holdMs?: number, twinMs?: number}} [options]
 */
export class RequestPairs {
  constructor(send, options = {}) {
    this.send = send;
    this.now = options.now ?? (() => Date.now());
    this.setTimeout = options.setTimeout ?? ((fn, ms) => setTimeout(fn, ms));
    this.clearTimeout = options.clearTimeout ?? ((id) => clearTimeout(id));
    this.holdMs = options.holdMs ?? HOLD_MS;
    this.twinMs = options.twinMs ?? TWIN_MS;
    /** When the pairing began: the tab joined. */
    this.began = this.now();
    /** Whether it pairs; once finished, everything goes on at once. */
    this.active = true;
    /**
     * Each request seen and not done, by record and request ID: `{record,
     * id, sent, held, start, timer, last, aside, ended}`; `held` the events
     * waiting with its hop's start, `start` that start while it waits,
     * `last` its last start sent, which a late twin still pairs with, once;
     * `aside` the pairing it was set aside in, waiting for its verdict.
     * @type {Map<string, object>}
     */
    this.requests = new Map();
    /** The copies dropped, by key: their later events are dropped too. */
    this.dropped = new Set();
  }

  /**
   * Takes a network message (a `cdp` one) of `record`, EARLY or DEBUGGER.
   * `before`: an early log's message of before the tab joined, sent as it
   * joined.
   */
  add(record, message, before = false) {
    const id = message?.params?.requestId;
    if (typeof id !== 'string') {
      this.send(message);
      return;
    }
    const key = `${record}\u0000${id}`;
    if (this.dropped.has(key)) return;
    if (!this.active) {
      this.send(message);
      return;
    }
    let request = this.requests.get(key);
    if (!request) {
      request = { key, record, id, sent: false, held: [], start: null, timer: null, last: null, aside: null, ended: false };
      this.requests.set(key, request);
      if (this.requests.size > MAX_PAIRING) this.forget(this.requests.values().next().value);
    }
    if (request.aside) {
      this.whileAside(request, message);
      return;
    }
    // The verdict of a debugger's copy for the copy set aside with it.
    if (record === DEBUGGER && request.pairedWith?.aside) this.verdict(request, message);
    // A WebSocket's opening the debugger reports as a socket of its own
    // (Network.webSocketCreated), never as a start to pair: once both
    // record, the early log's copy would be a second row of it.
    if (record === EARLY && !before && !request.sent && !request.start && isSocketStart(message)) {
      this.drop(request);
      return;
    }
    if (message.method === 'Network.requestWillBeSent') {
      // A start while one waits (a redirect's next hop came first): the one
      // waiting goes on before anything is paired, so a hop only this record
      // saw is never dropped with its twin's later hops.
      if (request.start) this.release(request);
      const start = this.startOf(record, message, before);
      const twin = this.twinOf(request, start);
      if (twin?.sent) {
        // Its twin was sent already: this copy is set aside, unless it sent anything itself.
        twin.request.last = null;
        if (request.sent) this.pass(request, message);
        else this.setAside(request, twin.request, [message]);
        return;
      }
      if (twin) {
        this.pair(request, message, twin.request);
        return;
      }
      request.start = start;
      request.held.push(message);
      request.timer = this.setTimeout(() => this.release(request), this.holdMs);
      return;
    }
    if (request.start) request.held.push(message);
    else this.pass(request, message);
    if (ends(message)) {
      request.ended = true;
      if (!request.start) this.done(request);
    }
  }

  /** What is compared of a start: its method, URL, when it reached the worker, and its own time where it says one. */
  startOf(record, message, before) {
    const params = message.params;
    const wall = Number.isFinite(params.wallTime) ? params.wallTime * 1000 : null;
    return {
      method: params.request?.method ?? '',
      url: params.request?.url ?? '',
      at: Number.isFinite(message.t) ? message.t : this.now(),
      wall,
      before: record === EARLY && before,
    };
  }

  /** Whether `a` and `b`, starts of the two records, can be one request's. */
  twins(a, b) {
    if (a.method !== b.method || a.url !== b.url) return false;
    if (Math.abs(a.at - b.at) > this.twinMs) return false;
    if (a.wall !== null && b.wall !== null && Math.abs(a.wall - b.wall) > STAMP_MS) return false;
    // One the early log saw before the tab joined, and a debugger's start that came after it joined.
    const early = a.before ? a : b.before ? b : null;
    if (early) {
      const other = early === a ? b : a;
      if (other.at > this.began + FLUSHED_MS) return false;
    }
    return true;
  }

  /**
   * The oldest start of the other record that can be `start`'s twin, not
   * paired yet: one waiting, or one sent already, if any; `sent` says which.
   */
  twinOf(request, start) {
    let best = null;
    let bestAt = Infinity;
    for (const other of this.requests.values()) {
      if (other.record === request.record || other.aside) continue;
      for (const [theirs, sent] of [
        [other.start, false],
        [other.last, true],
      ]) {
        if (!theirs || !this.twins(theirs, start)) continue;
        if (theirs.at < bestAt) {
          best = { request: other, sent };
          bestAt = theirs.at;
        }
      }
    }
    return best;
  }

  /**
   * `request`'s start `message` and the start `twin` waits with are one
   * request's: one of the two is set aside, the other goes on now. Two that
   * both sent part of their request already are not paired.
   */
  pair(request, message, twin) {
    const early = request.record === EARLY ? request : twin;
    const debuggers = early === request ? twin : request;
    if (early.sent && debuggers.sent) {
      // Each sent part of its own: neither is set aside. Both go on.
      request.start = null;
      this.pass(request, message);
      this.release(twin);
      return;
    }
    // The debugger's, unless the early log sent part of the request already.
    const keep = early.sent ? early : debuggers;
    if (request === keep) {
      request.held.push(message);
      this.setAside(twin, keep, twin.held.splice(0));
    } else {
      this.setAside(request, keep, [message]);
    }
    this.release(keep);
    // Paired: it pairs with no other start.
    keep.last = null;
  }

  /**
   * Sets `request` aside as `keep`'s twin, with `messages`, its own so far:
   * dropped once `keep`'s debugger copy shows it was the same request, sent
   * if it shows it was not (see verdict).
   */
  setAside(request, keep, messages) {
    if (request.timer !== null) this.clearTimeout(request.timer);
    request.timer = null;
    request.start = null;
    request.aside = { keep, messages: messages.slice(0, MAX_ASIDE) };
    keep.pairedWith = request;
    const judge = request.record === DEBUGGER ? request : keep;
    request.aside.judge = judge;
    request.aside.timer = this.setTimeout(() => this.drop(request), VERDICT_MS);
  }

  /** An event of a copy set aside: kept with it; it judges itself when it is the debugger's. */
  whileAside(request, message) {
    const { aside } = request;
    if (aside.messages.length < MAX_ASIDE) aside.messages.push(message);
    if (aside.judge === request) this.judge(request, message);
  }

  /** An event of the debugger's copy `request`, kept, whose twin waits for its verdict. */
  verdict(request, message) {
    const twin = request.pairedWith;
    if (twin?.aside?.judge === request) this.judge(twin, message);
  }

  /**
   * The verdict, from one of the debugger's copy's events, on the copy
   * `aside` set aside: answered by a service worker or the memory cache, so
   * not the early log's request, which is sent; answered otherwise, or
   * ended, so the same, which is dropped.
   */
  judge(aside, message) {
    if (unseenByWebRequest(message)) this.unset(aside);
    else if (message.method === 'Network.responseReceived' || ends(message)) this.drop(aside);
  }

  /** The copy set aside was another request after all: what it had goes on, and it is followed again. */
  unset(request) {
    const { aside } = request;
    this.clearTimeout(aside.timer);
    request.aside = null;
    if (aside.keep.pairedWith === request) aside.keep.pairedWith = null;
    for (const message of aside.messages) this.pass(request, message);
    if (aside.messages.some(ends)) this.done(request);
  }

  /** Drops `request`: what it had and every later event of its request. */
  drop(request) {
    if (request.aside) {
      this.clearTimeout(request.aside.timer);
      if (request.aside.keep.pairedWith === request) request.aside.keep.pairedWith = null;
    }
    if (request.timer !== null) this.clearTimeout(request.timer);
    this.requests.delete(request.key);
    this.dropped.add(request.key);
    if (this.dropped.size > MAX_DROPPED) this.dropped.delete(this.dropped.values().next().value);
  }

  /** Sends what `request` held, in order: no twin came, or it is the one kept. */
  release(request) {
    if (request.timer !== null) this.clearTimeout(request.timer);
    request.timer = null;
    request.last = request.start;
    request.start = null;
    for (const message of request.held.splice(0)) this.pass(request, message);
    if (request.ended) this.done(request);
  }

  pass(request, message) {
    // Only a start makes a row of the request (the host keeps other events
    // of a request it has no row of aside, unshown: extra info Chrome sends
    // before the start, events of a start sent before the tab joined).
    if (message.method === 'Network.requestWillBeSent' || isSocketEvent(message)) request.sent = true;
    this.send(message);
  }

  /** A request that ended: forgotten, unless its twin still waits on its verdict. */
  done(request) {
    if (request.pairedWith?.aside) return;
    if (this.requests.get(request.key) === request) this.requests.delete(request.key);
  }

  /** Forgets `request` past MAX_PAIRING: what it held goes on; one set aside is dropped. */
  forget(request) {
    if (request.aside) this.drop(request);
    else {
      this.requests.delete(request.key);
      this.release(request);
    }
  }

  /**
   * The early log takes no new request from now (its debugger has the
   * tab's new ones alone): a start of the debugger's can only be the twin of
   * a start of the early log's still waiting (a later hop of a request it
   * follows), not of one it sent before.
   */
  earlyStopped() {
    for (const request of this.requests.values()) if (request.record === EARLY) request.last = null;
  }

  /**
   * Stops pairing: one record is left (the early log is done, or is the
   * tab's only one). What waits goes on now; a copy set aside is dropped,
   * as its twin was kept; a copy dropped stays dropped.
   */
  finish() {
    if (!this.active) return;
    for (const request of [...this.requests.values()]) {
      if (request.aside) this.drop(request);
      else this.release(request);
    }
    this.active = false;
    this.requests.clear();
  }

  /** Whether a message of `record` for `id` is one of a copy dropped as a twin. */
  isDropped(record, id) {
    return this.dropped.has(`${record}\u0000${id}`);
  }
}
