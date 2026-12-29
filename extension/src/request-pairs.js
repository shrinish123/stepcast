// Two records of one tab's requests, made into one. A tab a recorded tab
// opens is recorded from chrome.webRequest from the moment Chrome names it
// (its early log: src/recorder.js, takeEarly), as its first requests come
// before its debugger could be on; once it joined, the debugger records it
// too. For a while both see the same requests, under different request IDs,
// and no clock tells them apart reliably: webRequest's times are the
// browser's, the debugger's the page renderer's.
//
// So nothing is split by time. While both record, each request's start (each
// hop of a redirect is one: Network.requestWillBeSent) is held for HOLD_MS,
// with the events of its request after it, waiting for its twin: a start of
// the other record with the same method and URL that came within TWIN_MS of
// it, by the time it reached this worker, which is one clock. Twins are paired
// one to one, the oldest first, and one of each pair is dropped with every
// later event of its request:
// - the early log's, unless the early log already sent part of that request
//   (a redirect whose first hops only it saw): then the debugger's;
// - a start that finds no twin within HOLD_MS is sent, with what was held
//   after it. Nothing unpaired is ever dropped.
// - a start whose twin was sent already (it came more than HOLD_MS later,
//   within TWIN_MS) is the one dropped.
// Events of no request, or of a request whose start was sent before, go on at
// once. Once the early log is done (see finish), everything goes on at once.

/** How long a request's start waits for its twin from the other record. */
export const HOLD_MS = 1000;
/** How far apart, as they reached the worker, twins' starts may be. */
export const TWIN_MS = 1500;
/** Requests followed at once, at most; past it the oldest is forgotten (and sent, if held). */
export const MAX_PAIRING = 5000;

/** The two records of a followed tab's requests. */
export const EARLY = 'early';
export const DEBUGGER = 'debugger';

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
    /** Whether it pairs; once finished, everything goes on at once. */
    this.active = true;
    /**
     * Each request seen, by record and request ID: `{record, id, sent,
     * dropped, held, start, timer}`; `held` the events waiting with its
     * hop's start, `start` that start's `{method, url, at}` while it waits.
     * @type {Map<string, object>}
     */
    this.requests = new Map();
  }

  /** Takes a network message (a `cdp` one) of `record`, EARLY or DEBUGGER. */
  add(record, message) {
    const id = message?.params?.requestId;
    if (typeof id !== 'string') {
      this.send(message);
      return;
    }
    const key = `${record}\u0000${id}`;
    if (!this.active) {
      // A twin dropped stays dropped: its later events are the kept one's again.
      if (this.requests.get(key)?.dropped !== true) this.send(message);
      return;
    }
    let request = this.requests.get(key);
    if (!request) {
      // `last`: its last start sent, which a twin coming late still pairs with, once.
      request = { record, id, sent: false, dropped: false, held: [], start: null, timer: null, last: null };
      this.requests.set(key, request);
      if (this.requests.size > MAX_PAIRING) this.forget(this.requests.keys().next().value);
    }
    if (request.dropped) return;
    if (message.method === 'Network.requestWillBeSent') {
      // A start while one waits (a redirect's next hop came first): the one
      // waiting goes on before anything is paired, so a hop only this record
      // saw is never dropped with its twin's later hops.
      if (request.start) this.release(request);
      const start = { method: message.params.request?.method ?? '', url: message.params.request?.url ?? '', at: this.now() };
      const twin = this.twinOf(request, start);
      if (twin?.sent) {
        // Its twin was sent already: this one goes, with all of its request.
        twin.request.last = null;
        this.dropAll(request);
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
    if (message.method === 'Network.loadingFinished' || message.method === 'Network.loadingFailed') {
      if (!request.start) this.requests.delete(key);
    }
  }

  /**
   * The oldest start of the other record like `start`, within TWIN_MS of it,
   * not paired yet: one waiting, or one sent already, if any.
   */
  twinOf(request, start) {
    let best = null;
    let bestAt = Infinity;
    for (const other of this.requests.values()) {
      if (other.record === request.record || other.dropped) continue;
      for (const [theirs, sent] of [
        [other.start, false],
        [other.last, true],
      ]) {
        if (!theirs || theirs.method !== start.method || theirs.url !== start.url) continue;
        if (Math.abs(theirs.at - start.at) > this.twinMs) continue;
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
   * request's: one of the two is dropped, the other goes on now.
   */
  pair(request, message, twin) {
    const early = request.record === EARLY ? request : twin;
    const debuggers = early === request ? twin : request;
    // The debugger's, unless the early log sent part of the request already.
    const keep = early.sent ? early : debuggers;
    const drop = keep === early ? debuggers : early;
    if (request === keep) {
      request.held.push(message);
    }
    this.dropAll(drop);
    this.release(keep);
    // Paired: it pairs with no other start.
    keep.last = null;
  }

  /** Sends what `request` held, in order: no twin came, or it is the one kept. */
  release(request) {
    if (request.timer !== null) this.clearTimeout(request.timer);
    request.timer = null;
    request.last = request.start;
    request.start = null;
    for (const message of request.held.splice(0)) this.pass(request, message);
  }

  /** Drops `request`, what it held and all its later events. */
  dropAll(request) {
    if (request.timer !== null) this.clearTimeout(request.timer);
    request.timer = null;
    request.start = null;
    request.held = [];
    request.dropped = true;
  }

  pass(request, message) {
    request.sent = true;
    this.send(message);
  }

  /** Forgets the request at `key`, sending what it held. */
  forget(key) {
    const request = this.requests.get(key);
    this.requests.delete(key);
    if (request && !request.dropped) this.release(request);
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
   * tab's only one). What waits goes on now; a request dropped stays dropped
   * (its later events would be the twin's again), the rest pass.
   */
  finish() {
    if (!this.active) return;
    for (const request of this.requests.values()) if (!request.dropped) this.release(request);
    this.active = false;
    for (const [key, request] of [...this.requests]) if (!request.dropped) this.requests.delete(key);
  }

  /** Whether a message of `record` for `id` is one of a request dropped as a twin. */
  isDropped(record, id) {
    return this.requests.get(`${record}\u0000${id}`)?.dropped === true;
  }
}
