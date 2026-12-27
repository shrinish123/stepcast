// What keeps the frames on other sites and the workers of a tab from
// flooding a recording (see src/recorder.js). A page of ad frames, each with
// a frame of its own inside, sends hundreds of events a second: tracking
// pixels, beacons, refreshes and an SDK's chatter. Recorded in full, they
// held up the stop, the page's own response bodies and the screenshots, and
// wrote 15 MB of events a minute. So, for each child session:
//
// - its console messages and its requests have budgets of their own, so a
//   chatty console never takes a frame's requests. Each budget is the
//   child's fair share of what all children together may send (ALL_CONSOLE,
//   ALL_REQUESTS, ALL_CONSOLE_BYTES), up to a cap of its own, so one frame
//   never takes the others' share. A request is let in or left out whole,
//   when it starts; console messages are also limited by their size;
// - a console message it repeats (the same text and kinds of values) is
//   sent once each FOLD_MS;
// - one that stays over a budget for HOT_SECONDS seconds running, or goes
//   far over it within one second (HOT_BURST), is told to stop at the
//   source (see src/recorder.js): Chrome delivers every event to the
//   extension before it can be left out, which under a loaded CPU held up
//   the page's own events by many seconds.

/** Console messages a second all children may send together, and one child at most. */
export const ALL_CONSOLE = 30;
export const CHILD_CONSOLE = 10;
/** Requests a second all children may make together, and one child at most. */
export const ALL_REQUESTS = 12;
export const CHILD_REQUESTS = 4;
/** Bytes of console text a second all children may send together, and one child at most. */
export const ALL_CONSOLE_BYTES = 256 * 1024;
export const CHILD_CONSOLE_BYTES = 64 * 1024;
/** A budget holds this many seconds of its rate, for a burst. */
const BURST_SECONDS = 3;
/** A console message repeated within this many milliseconds is folded into the first. */
export const FOLD_MS = 1000;
/** Console messages each child remembers, to fold their repeats. */
const KEPT_SIGNATURES = 64;
/** Seconds running a child stays over a budget before it is told to stop at the source. */
export const HOT_SECONDS = 3;
/** A second counts towards that when the child was refused at least this many times in it, by budget. */
const HOT_REFUSALS = Object.freeze({ console: 20, request: 8, copies: 60 });
/**
 * Refusals within one second that make a child hot at once, without
 * waiting HOT_SECONDS: one sending many times its budget (a worker logging
 * a hundred lines a second) would otherwise pile up thousands of events in
 * the extension, under a loaded CPU, before it is stopped. Never for
 * requests: a burst of them (a page's first load, a retry loop) is let go
 * of only after a streak, as letting a child go loses all that follows.
 */
const HOT_BURST = Object.freeze({ console: 60, request: Infinity, copies: 120 });

/** A token bucket: `rate` tokens a second, `burst` at most, full to begin with. */
export class TokenBucket {
  constructor(rate, burst, now = Date.now()) {
    this.rate = rate;
    this.burst = burst;
    this.tokens = burst;
    this.at = now;
  }

  /** The tokens there are at `now`. */
  level(now = Date.now()) {
    this.tokens = Math.min(this.burst, this.tokens + ((now - this.at) / 1000) * this.rate);
    this.at = now;
    return this.tokens;
  }

  /** Takes `cost` tokens if there are, and returns whether it did. */
  take(cost, now = Date.now()) {
    if (this.level(now) < cost) return false;
    this.tokens -= cost;
    return true;
  }
}

/** Sets `bucket` to the fair share, among `children` (those active lately), of `all` a second, `own` at most. */
function share(bucket, all, own, children) {
  bucket.rate = Math.min(own, all / Math.max(1, children));
  bucket.burst = Math.max(1, bucket.rate * BURST_SECONDS);
  bucket.tokens = Math.min(bucket.tokens, bucket.burst);
}

/** The budgets of one child session (see above). */
export class ChildLimits {
  constructor(now = Date.now()) {
    this.console = new TokenBucket(CHILD_CONSOLE, CHILD_CONSOLE * BURST_SECONDS, now);
    this.request = new TokenBucket(CHILD_REQUESTS, CHILD_REQUESTS * BURST_SECONDS, now);
    this.bytes = new TokenBucket(CHILD_CONSOLE_BYTES, CHILD_CONSOLE_BYTES * BURST_SECONDS, now);
    /** Refusals in the current second of each stream, and the seconds running it was over its budget. */
    this.hot = {
      console: { start: now, refused: 0, seconds: 0 },
      request: { start: now, refused: 0, seconds: 0 },
      // Chrome's copies of its workers' console in its Log, all left out (see src/recorder.js).
      copies: { start: now, refused: 0, seconds: 0 },
    };
    /** Console lines it sent last, by what they say, to fold their repeats. */
    this.seen = new Map();
  }

  /**
   * Whether one more console message of about `bytes` (or, for `request`, one
   * more request) is let in at `now`, with `children` child sessions
   * followed, whose fair share each budget is.
   * @param {'console' | 'request'} stream
   */
  admit(stream, bytes, children, now = Date.now()) {
    this.roll(stream, now);
    let ok;
    if (stream === 'request') {
      share(this.request, ALL_REQUESTS, CHILD_REQUESTS, children);
      ok = this.request.take(1, now);
    } else {
      share(this.console, ALL_CONSOLE, CHILD_CONSOLE, children);
      share(this.bytes, ALL_CONSOLE_BYTES, CHILD_CONSOLE_BYTES, children);
      // A message larger than a whole burst can never fit: left out.
      ok = this.console.level(now) >= 1 && this.bytes.level(now) >= bytes;
      if (ok) {
        this.console.tokens -= 1;
        this.bytes.tokens -= bytes;
      }
    }
    if (!ok) this.hot[stream].refused += 1;
    return ok;
  }

  /** Counts one of `stream` left out otherwise (a folded repeat) towards its streak over budget. */
  refuse(stream, now = Date.now()) {
    this.roll(stream, now);
    this.hot[stream].refused += 1;
  }

  /** Starts a new second of `stream` once one has passed; a second with no traffic at all ends a streak. */
  roll(stream, now) {
    const hot = this.hot[stream];
    if (now - hot.start < 1000) return;
    const quiet = now - hot.start >= 2000;
    hot.seconds = !quiet && hot.refused >= HOT_REFUSALS[stream] ? hot.seconds + 1 : 0;
    hot.refused = 0;
    hot.start = now;
  }

  /** Whether the child has been over its `stream` budget for HOT_SECONDS seconds running, or far over it in this one. */
  isHot(stream) {
    const hot = this.hot[stream];
    return hot.seconds >= HOT_SECONDS || hot.refused >= HOT_BURST[stream];
  }

  /** Whether a console message `signature` at `now` repeats one sent within FOLD_MS, to fold. */
  isRepeat(signature, now = Date.now()) {
    return isRepeat(this.seen, signature, now);
  }
}

/** What a console message says, without its objects' values: equal for the repeats of one line. */
export function consoleSignature(method, params) {
  if (method === 'Runtime.consoleAPICalled') {
    const args = Array.isArray(params?.args) ? params.args : [];
    const parts = args.map((arg) =>
      arg?.type === 'object' || arg?.type === 'function' ? `${arg.type}:${arg.className ?? arg.subtype ?? ''}` : `${arg?.type}:${String(arg?.value ?? arg?.description ?? '')}`,
    );
    return `${params?.type}|${parts.join('|')}`;
  }
  if (method === 'Log.entryAdded') return `log|${params?.entry?.level}|${params?.entry?.source}|${params?.entry?.text}`;
  const details = params?.exceptionDetails;
  return `exception|${details?.text}|${details?.exception?.description ?? ''}`;
}

/** About the bytes a console message takes, from the text it carries; without serialising it. */
export function consoleBytes(method, params) {
  const text = (value) => (typeof value === 'string' ? value.length : 0);
  if (method === 'Runtime.consoleAPICalled') {
    const args = Array.isArray(params?.args) ? params.args : [];
    return 200 + args.reduce((sum, arg) => sum + text(arg?.value) + text(arg?.description) + text(arg?.unserializableValue), 0);
  }
  if (method === 'Log.entryAdded') return 200 + text(params?.entry?.text) + text(params?.entry?.url);
  const details = params?.exceptionDetails;
  return 400 + text(details?.text) + text(details?.exception?.description);
}

/**
 * Whether a child's console message `signature` at `now` is a repeat to
 * fold, by `seen`, the child's map of signatures to when each was last sent.
 */
export function isRepeat(seen, signature, now = Date.now()) {
  const last = seen.get(signature);
  if (last !== undefined && now - last < FOLD_MS) return true;
  seen.delete(signature);
  seen.set(signature, now);
  if (seen.size > KEPT_SIGNATURES) seen.delete(seen.keys().next().value);
  return false;
}
