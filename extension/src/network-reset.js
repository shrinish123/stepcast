// Chrome's Network domain keeps a record of every request of the page, for
// the inspector, until the page navigates: on a single-page app that never
// does, the page's memory grows all the time it is recorded (#57: Blink's
// heap +25 to +33 MB in 8 minutes at 3 requests a second, against +13 MB
// without stepcast). Turning the domain off and on again drops them (+16 MB
// with that done every minute). A request starting between the two would be
// missed, and a body not read yet could no longer be, so it is done only at
// a quiet moment: no request of the page under way, no body read waiting,
// nothing heard from the network for a while. This tells when.

/** At most once in this long, in ms. */
export const RESET_EVERY_MS = 60_000;
/** Only once this many requests started since the last time: a page making few keeps little. */
export const RESET_REQUESTS = 100;
/** How long nothing must have been heard from the network, in ms. */
export const RESET_QUIET_MS = 500;
/**
 * A request under way for longer than this (an event stream, a long poll)
 * does not hold the reset off: Chrome goes on telling of it after, but its
 * body can no longer be read.
 */
export const LONG_LIVED_MS = 30_000;
/** How long after a reset an event of a request not seen start is taken as one that started during it, in ms. */
const WATCH_MS = 5_000;
/** Requests remembered as seen start since the last reset, at most, while watching. */
const MAX_SEEN = 1_000;
/** Requests under way remembered, at most: one whose end never came is forgotten past that. */
const MAX_OPEN = 2_000;

const ENDS = new Set(['Network.loadingFinished', 'Network.loadingFailed']);
const LATER = new Set(['Network.responseReceived', 'Network.dataReceived', 'Network.loadingFinished', 'Network.loadingFailed']);

export class NetworkReset {
  constructor(now) {
    /** When the records were last dropped (or the recording began). */
    this.at = now;
    /** Requests started since. */
    this.requests = 0;
    /** The page's requests under way: id → when it started. */
    this.open = new Map();
    /** When the network was last heard from. */
    this.heard = now;
    /** The requests seen start since the last reset, until `watchUntil`. */
    this.seen = new Set();
    this.watchUntil = 0;
  }

  /**
   * An event of the page's network. Returns true for a request Chrome tells
   * of after a reset without having told of its start: it started during
   * the reset, and its start was missed.
   */
  event(method, params, now) {
    this.heard = now;
    const id = params?.requestId;
    if (typeof id !== 'string') return false;
    if (method === 'Network.requestWillBeSent') {
      if (!this.open.has(id)) {
        this.requests += 1;
        this.open.set(id, now);
        if (this.open.size > MAX_OPEN) this.open.delete(this.open.keys().next().value);
      }
      if (now < this.watchUntil && this.seen.size < MAX_SEEN) this.seen.add(id);
      return false;
    }
    const missed = now < this.watchUntil && LATER.has(method) && !this.open.has(id) && !this.seen.has(id);
    if (ENDS.has(method)) this.open.delete(id);
    if (missed) this.seen.add(id);
    return missed;
  }

  /** Whether the records are due to be dropped, as far as the network tells: the caller also waits for the bodies. */
  due(now) {
    if (this.requests < RESET_REQUESTS || now - this.at < RESET_EVERY_MS || now - this.heard < RESET_QUIET_MS) return false;
    for (const started of this.open.values()) if (now - started < LONG_LIVED_MS) return false;
    return true;
  }

  /** Whether it is worth waiting for a quiet moment: all but the quiet is there. */
  soon(now) {
    return this.requests >= RESET_REQUESTS && now - this.at >= RESET_EVERY_MS;
  }

  /** The records were dropped at `now`. */
  done(now) {
    this.at = now;
    this.requests = 0;
    this.seen.clear();
    this.watchUntil = now + WATCH_MS;
  }
}
