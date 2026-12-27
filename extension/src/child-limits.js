// What keeps the frames on other sites and the workers of a tab from
// flooding a recording (see src/recorder.js). A page of ad frames, each with
// a frame of its own inside, sends hundreds of events a second: tracking
// pixels, beacons, refreshes and an SDK's chatter. Recorded in full, they
// held up the stop, the page's own response bodies and the screenshots, and
// wrote 15 MB of events a minute. So:
//
// - each child session may send CHILD_RATE events a second (a burst of
//   CHILD_BURST), and all of them together ALL_CHILDREN_RATE (a burst of
//   ALL_CHILDREN_BURST). A request is let in or left out whole, when it
//   starts, for REQUEST_COST events; past the rate, the rest of a child's
//   requests and console messages are left out, counted, and said once;
// - a console message a child repeats (the same text and kinds of values)
//   is sent once each FOLD_MS, and the repeats in between are counted with
//   those left out.

/** Events a second one child session may send, and in a burst. */
export const CHILD_RATE = 20;
export const CHILD_BURST = 60;
/** Events a second the child sessions of a tab may send together, and in a burst. */
export const ALL_CHILDREN_RATE = 50;
export const ALL_CHILDREN_BURST = 150;
/** What a request costs when it starts: about the events one sends (sent, two ExtraInfo, response, end, body). */
export const REQUEST_COST = 6;
/** A console message repeated within this many milliseconds is folded into the first. */
export const FOLD_MS = 1000;
/** Console messages each child remembers, to fold their repeats. */
const KEPT_SIGNATURES = 64;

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
}

/**
 * Takes `cost` tokens from every bucket of `buckets` if each has them, and
 * returns whether it did; takes none otherwise.
 */
export function takeFrom(buckets, cost, now = Date.now()) {
  if (buckets.some((bucket) => bucket.level(now) < cost)) return false;
  for (const bucket of buckets) bucket.tokens -= cost;
  return true;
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
