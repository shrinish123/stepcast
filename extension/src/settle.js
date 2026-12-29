// Decides when a step's screenshot is taken: once the page has settled after
// the step, so the screenshot shows what the step led to rather than the old
// page or a spinner, and as soon as it has, so a fast page is not waited on.
//
// The page has settled when, at the same time:
// - the network is quiet: no request that counts has been in flight for
//   NETWORK_QUIET_MS. A request counts if it started after the step, or up to
//   REQUEST_LOOKBACK_MS before it (the step's own request can reach the
//   recorder before the step does), and so does a new top-level document
//   still on its way, asked for within NAVIGATION_CAP_MS; once one from
//   before the lookback that has not replaced the page gets that old, it
//   stops counting. Older requests (long polls), kinds that may stay open for
//   the whole session (IGNORED_REQUEST_TYPES), and requests of frames from
//   another origin than the page (ads, embedded sandboxes and players, which
//   load on their own schedule) never count.
// - the page is quiet: content/settle.js, watching the top document only
//   while a step waits, saw no DOM change in the viewport for DOM_QUIET_MS,
//   no finite animation running, and a frame painted since.
// A page that has not settled SETTLE_CAP_MS after the step is taken anyway,
// and says what kept it busy. A new top-level document on its way (a click
// on a link) holds the screenshot past the cap, so the old page is not taken
// as the step's result, and once it replaces the page it gets SETTLE_CAP_MS
// of its own to settle; all within NAVIGATION_CAP_MS of the step.
//
// Each step gets its own screenshot: a step that comes while the one before
// it still waits takes that one's screenshot at once, showing what that step
// left, and then waits for its own. A submit reported within SAME_ACTION_MS
// of the step waiting, and any step in the same millisecond, is part of the
// same action (a click on a submit button, or Enter in a field, and the
// submit it causes): they share the later step's screenshot, as the page
// had no time to show anything between them.
//
// This is a state machine fed by the recorder, with its clock and timers
// injected and no Chrome API of its own, so the same events at the same times
// always give the screenshot at the same point (test/settle.test.js).

/** How long no request that counts must be in flight. */
export const NETWORK_QUIET_MS = 500;
/** How long the DOM must not change; content/settle.js waits this long. */
export const DOM_QUIET_MS = 300;
/** The longest a step's screenshot waits for the page to settle. */
export const SETTLE_CAP_MS = 3000;
/** The longest it waits when a new top-level document comes meanwhile. */
export const NAVIGATION_CAP_MS = 10000;
/** A submit this soon after the step waiting (by the page's clock) is the one that step caused. */
export const SAME_ACTION_MS = 50;
/** Requests that started this long before the step count as the step's. */
export const REQUEST_LOOKBACK_MS = 1000;

/**
 * Resource types (Network.ResourceType) never waited for: connections that
 * may stay open as long as the page (WebSocket, EventSource, media streams),
 * and requests the page does not wait for (beacons, reports, prefetches).
 */
export const IGNORED_REQUEST_TYPES = new Set(['WebSocket', 'EventSource', 'Media', 'Ping', 'CSPViolationReport', 'Prefetch']);

/** How a wait ended, one of WAIT_OUTCOMES in messages.js. */
export const SETTLED = 'settled';
export const TIMED_OUT = 'timeout';
export const NEXT_STEP = 'next-step';

/** What content/settle.js reports about the page: quiet, or what it waits for. */
export const PAGE_STATES = new Set(['quiet', 'dom', 'animation']);

// The page's state while a new top-level document has not been watched yet.
const LOADING = 'loading';

/** The clock the recorder runs on; tests pass their own. */
export const realClock = Object.freeze({
  // Monotonic: a change of the wall clock does not move it.
  now: () => performance.now(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (timer) => clearTimeout(timer),
});

/**
 * One recorded tab's step screenshots.
 *
 * The recorder tells it about steps, requests and documents, and passes on
 * what content/settle.js reports; it calls back:
 * - `shoot(step, wait)` to take the screenshot of `step` now, where `wait`
 *   is `{step, ms, outcome, busy}`: the step's `t`, how long it waited, how
 *   the wait ended, and what was still busy (empty when it settled);
 * - `watchPage(watch, {quietMs, forMs})` to have content/settle.js watch the
 *   top document, reporting with the number `watch`, for at most `forMs`;
 * - `unwatchPage(watch)` to stop watch `watch` once the wait is over.
 */
export class Settler {
  /**
   * @param {{shoot: Function, watchPage: Function, unwatchPage: Function}} hooks
   * @param {{clock?: typeof realClock, limits?: object, watches?: number}} [options] limits
   *   override the constants above, by their camelCase names (`networkQuietMs`, ...);
   *   `watches` is the number the watches are counted from, for tests
   */
  constructor(hooks, { clock = realClock, limits = {}, watches = Math.floor(Math.random() * 2 ** 32) } = {}) {
    this.hooks = hooks;
    this.clock = clock;
    this.limits = {
      networkQuietMs: NETWORK_QUIET_MS,
      domQuietMs: DOM_QUIET_MS,
      capMs: SETTLE_CAP_MS,
      navigationCapMs: NAVIGATION_CAP_MS,
      lookbackMs: REQUEST_LOOKBACK_MS,
      sameActionMs: SAME_ACTION_MS,
      ...limits,
    };
    /**
     * Requests in flight that may count for a step, by request ID, in the
     * order they started: `{started, document}`, where `document` marks a new
     * top-level document that has not replaced the page yet.
     * @type {Map<string, {started: number, document: boolean}>}
     */
    this.requests = new Map();
    /** The step waiting for its screenshot, or null. */
    this.wait = null;
    /**
     * Steps taken, a step that is part of the one before's action (see
     * sameAction) not counted, and when the last was: a screenshot not yet
     * taken when one comes would show that step's page (see overtaken).
     */
    this.steps = 0;
    this.lastStepAt = -Infinity;
    /**
     * Numbers each watch of the page, so a report from an earlier one is
     * ignored. Each recording starts at a random number: the page may still
     * hold, or hear from, a watch of the one before.
     */
    this.watches = watches;
  }

  /** Whether a step is waiting for its screenshot. */
  get waiting() {
    return this.wait !== null;
  }

  /** The step waiting for its screenshot, as it was given to step(), or null. */
  get waitingStep() {
    return this.wait?.step ?? null;
  }

  /**
   * A step was taken: takes the screenshot of the step still waiting, if
   * any, and waits for this one's.
   * @param {{t: number, kind: string}} step
   */
  step(taken) {
    // When it was reported, which for typing is long after its `t`.
    const step = { ...taken, at: taken.at ?? this.clock.now() };
    if (this.wait && this.sameAction(this.wait.step, step)) {
      this.wait.step = step;
      return;
    }
    if (this.wait) this.finish(NEXT_STEP, { watchingOn: true });
    // Counted after the screenshot of the step before is asked for, which this step is no later than.
    this.steps += 1;
    this.lastStepAt = this.clock.now();
    const now = this.clock.now();
    this.forgetOldRequests(now);
    const wait = {
      step,
      started: now,
      /** Requests in flight that this step waits for. */
      counted: new Set(),
      /** The request of a new top-level document on its way, or null. */
      navigation: null,
      /** When the network last went quiet: no counted request since. */
      quietSince: now,
      /** What content/settle.js last said, or LOADING before it watches a new document. */
      page: 'dom',
      watch: 0,
      /** Past the cap: taken as soon as no new document is on its way. */
      capped: false,
      timers: { cap: null, navigationCap: null, load: null, quiet: null },
    };
    for (const [id, request] of this.requests) {
      if (!this.mayCount(request, now)) continue;
      wait.counted.add(id);
      if (request.document) wait.navigation = id;
    }
    this.wait = wait;
    this.startCap(wait);
    wait.timers.navigationCap = this.clock.setTimeout(() => this.finish(TIMED_OUT), this.limits.navigationCapMs);
    this.watchPage(wait);
    this.update();
  }

  /**
   * A mark for a screenshot asked for now, and whether a step has
   * overtaken it since: a step that is no part of the same action came,
   * more than SAME_ACTION_MS later (a click, then the submit it made, or
   * Tab, then Enter's click, are one action, whose page the screenshot
   * still shows).
   * @returns {() => boolean}
   */
  overtaken() {
    const steps = this.steps;
    const at = this.clock.now();
    return () => this.steps !== steps && this.lastStepAt - at > this.limits.sameActionMs;
  }

  /**
   * Whether `next` is part of the action that took `step`. An input step is
   * timed at its first keystroke, long before the submit its Enter makes, so
   * that pair goes by when each was reported (`at`).
   */
  sameAction(step, next) {
    // A page change is a step of its own, sent with its screenshot (src/navigation.js).
    if (step.kind === 'navigate' || next.kind === 'navigate') return false;
    const within = (ms) => ms >= 0 && ms <= this.limits.sameActionMs;
    const after = next.t - step.t;
    if (next.kind !== 'submit') return after === 0;
    return after === 0 || within(after) || (step.kind === 'input' && within(next.at - step.at));
  }

  /**
   * A request started (Network.requestWillBeSent). `document` marks the
   * top frame's new document; `foreign` a request of a frame from another
   * origin than the page. A redirect keeps its request's first start.
   */
  requestStarted(id, { type = '', document = false, foreign = false } = {}) {
    if (IGNORED_REQUEST_TYPES.has(type) || foreign || this.requests.has(id)) return;
    const now = this.clock.now();
    this.forgetOldRequests(now);
    this.requests.set(id, { started: now, document });
    const { wait } = this;
    if (!wait) return;
    wait.counted.add(id);
    if (document) wait.navigation = id;
    this.update();
  }

  /** A request finished or failed (Network.loadingFinished or loadingFailed). */
  requestEnded(id) {
    if (!this.requests.delete(id)) return;
    const { wait } = this;
    if (!wait?.counted.delete(id)) return;
    // A document that never replaced the page: a download, a 204, a failure.
    if (wait.navigation === id) wait.navigation = null;
    // Read only once nothing is counted, when this was the last end.
    wait.quietSince = this.clock.now();
    this.update();
  }

  /**
   * Forgets every request in flight but `keep`, as their ends will not be
   * heard (the debugger that reported them was cut off), so no wait holds
   * out for them.
   */
  forgetRequests(keep = null) {
    for (const id of [...this.requests.keys()]) if (id !== keep) this.requestEnded(id);
  }

  /**
   * A new top-level document replaced the page (Page.frameNavigated of the
   * top frame). Its watcher is not there yet; see documentReady.
   */
  documentChanged() {
    for (const request of this.requests.values()) request.document = false;
    const { wait } = this;
    if (!wait) return;
    wait.navigation = null;
    wait.page = LOADING;
    // Reports still on their way from the old document are not about this one.
    wait.watch = ++this.watches;
    // The new page gets as long to settle as a step does.
    this.startCap(wait);
    this.update();
  }

  /** The new top-level document can be watched now (the step listener was injected). */
  documentReady() {
    const { wait } = this;
    if (wait?.page !== LOADING) return;
    this.watchPage(wait);
    this.update();
  }

  /** What content/settle.js reported for watch `watch`: one of PAGE_STATES. */
  pageState(watch, state) {
    const { wait } = this;
    if (!wait || watch !== wait.watch || wait.page === LOADING || !PAGE_STATES.has(state)) return;
    wait.page = state;
    this.update();
  }

  /**
   * Watch `watch` could not be started (a page that cannot be scripted), so
   * the page is taken as quiet and only the network is waited for.
   */
  pageUnwatchable(watch) {
    this.pageState(watch, 'quiet');
  }

  /**
   * Drops the step waiting, without its screenshot: the recording is ending,
   * and the recorder disarms the page's listeners and takes the last
   * screenshot itself.
   */
  cancel() {
    if (!this.wait) return;
    this.clearTimers(this.wait);
    this.wait = null;
  }

  /** Has content/settle.js watch the page for `wait`, under a new number. */
  watchPage(wait) {
    wait.watch = ++this.watches;
    wait.page = 'dom';
    this.hooks.watchPage(wait.watch, { quietMs: this.limits.domQuietMs, forMs: this.limits.navigationCapMs });
  }

  /**
   * Forgets requests too old to count for a step taken at `now`, except
   * those the step waiting counts. Requests are kept in the order they
   * started, so this stops at the first one young enough.
   */
  forgetOldRequests(now) {
    for (const [id, request] of this.requests) {
      if (request.started >= now - this.limits.lookbackMs) break;
      if (!this.mayCount(request, now) && !this.wait?.counted.has(id)) this.requests.delete(id);
    }
  }

  /**
   * Whether `request` counts for a step taken at `now`: it started within
   * the lookback, or it is a new page still on its way, asked for within
   * the navigation cap (a click on a link, then another click on the old
   * page while the server is slow). One older than that (a server that
   * never answers) would only hold every later step to the cap.
   */
  mayCount(request, now) {
    const age = now - request.started;
    return age <= this.limits.lookbackMs || (request.document && age <= this.limits.navigationCapMs);
  }

  /** What keeps the page of `wait` busy now, in the order of BUSY_REASONS in messages.js; empty once it settled. */
  busy(wait, now = this.clock.now()) {
    const busy = [];
    if (wait.navigation !== null || wait.page === LOADING) busy.push('navigation');
    if (wait.counted.size > 0 || now - wait.quietSince < this.limits.networkQuietMs) busy.push('network');
    if (wait.page === 'dom' || wait.page === 'animation') busy.push(wait.page);
    return busy;
  }

  /**
   * Stops `wait` counting the new pages from before its step that have been
   * on their way for the navigation cap, and wakes it when the next one gets
   * that old: a server that never answers holds a step no longer than the
   * step before it.
   */
  dropOverdueLoads(wait, now) {
    this.clock.clearTimeout(wait.timers.load);
    wait.timers.load = null;
    let next = Infinity;
    for (const id of wait.counted) {
      const request = this.requests.get(id);
      if (!request.document) continue;
      const left = request.started + this.limits.navigationCapMs - now;
      // The step's own load is left to the step's cap: one asked for just
      // before the step would age out first and call the old page settled.
      if (request.started >= wait.started - this.limits.lookbackMs) continue;
      if (left > 0) {
        next = Math.min(next, left);
        continue;
      }
      wait.counted.delete(id);
      if (wait.navigation === id) wait.navigation = null;
    }
    if (next !== Infinity) wait.timers.load = this.clock.setTimeout(() => this.update(), next);
  }

  /** Takes the screenshot if the page settled, or past the cap; else waits for the network to be quiet long enough. */
  update() {
    const { wait } = this;
    if (!wait) return;
    const now = this.clock.now();
    this.clock.clearTimeout(wait.timers.quiet);
    wait.timers.quiet = null;
    this.dropOverdueLoads(wait, now);
    const busy = this.busy(wait, now);
    if (busy.length === 0) {
      this.finish(SETTLED);
    } else if (wait.capped && !busy.includes('navigation')) {
      this.finish(TIMED_OUT);
    } else if (wait.counted.size === 0 && busy.includes('network')) {
      const left = wait.quietSince + this.limits.networkQuietMs - now;
      wait.timers.quiet = this.clock.setTimeout(() => this.update(), left);
    }
  }

  /** Takes `wait` as busy SETTLE_CAP_MS from now, unless a new document is on its way then. */
  startCap(wait) {
    this.clock.clearTimeout(wait.timers.cap);
    wait.capped = false;
    wait.timers.cap = this.clock.setTimeout(() => {
      wait.capped = true;
      this.update();
    }, this.limits.capMs);
  }

  /**
   * Ends the wait and takes its screenshot. `watchingOn` when a new step's
   * wait follows at once, which watches the page again anyway.
   */
  finish(outcome, { watchingOn = false } = {}) {
    const { wait } = this;
    const now = this.clock.now();
    this.clearTimers(wait);
    this.wait = null;
    const busy = outcome === SETTLED ? [] : this.busy(wait, now);
    if (!watchingOn) this.hooks.unwatchPage(wait.watch);
    this.hooks.shoot(wait.step, { step: wait.step.t, ms: now - wait.started, outcome, busy });
  }

  clearTimers(wait) {
    for (const timer of Object.values(wait.timers)) this.clock.clearTimeout(timer);
  }
}
