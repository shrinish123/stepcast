// Decides which page changes of a recorded tab are steps of their own:
// "Opened /projects/123", "Went back to /projects", "Reloaded /projects".
//
// content/steps.js in the tab's top document reports each change of its
// page as a `page` message: a document that arrived (a typed address, a
// link, a reload, back or forward, a page back from the back/forward
// cache), timed when its navigation began, and each change of the address
// within the document (history.pushState and replaceState, a new #hash,
// back and forward within a single-page app), timed when it happened. Both
// come from the page's Navigation API, the same with Chrome's debugger and
// without it. A page change is a step unless:
// - it is the page the recording began on (it arrived before the start);
// - a click, input or submit caused it: the step's screenshot still waits
//   for the page (src/settle.js) and the change came within CAUSE_MS of the
//   step, or the step came at most RECENT_MS before the change. The step
//   already says what was done, and its screenshot shows where it led;
// - it follows a page-change step whose screenshot still waits, without a
//   step of the person's in between, and opens a page (a redirect: a script
//   that sends the page on, a router that replaces `/` with `/dashboard`):
//   that step takes its address instead, so it names where it ended up;
// - it only replaces the address (history.replaceState): an app keeping
//   its filters or scroll position in the address, which no one did.
//
// Back or forward: within a document the page says which, by the indexes
// of the history entries it leaves and arrives at. A document that arrives
// by back or forward is placed by the key of its history entry among the
// keys seen so far this session; one not seen (from before the recording)
// was most likely behind the page.
//
// No Chrome API of its own and no clock: the recorder feeds it reports and
// steps, with the step the screenshot waits for, so the same reports always
// make the same steps (test/navigation.test.js).

import { SETTLE_CAP_MS } from './settle.js';

/** How soon after a step of the person's a page change is that step's result, while the step's screenshot waits. */
export const CAUSE_MS = SETTLE_CAP_MS;
/** How soon after a step a page change is that step's result, whatever its screenshot is doing. */
export const RECENT_MS = 1000;
/**
 * Slack for a page change timed just before the step that caused it: the
 * two clocks are the page's (Date.now() at the click) and, for a new
 * document, the start of its navigation.
 */
const CLOCK_SLACK_MS = 50;

/** How a page change happened, as content/steps.js reports it (`how`). */
export const PAGE_CHANGES = Object.freeze(['navigate', 'reload', 'back_forward', 'push', 'replace', 'traverse']);

/** What a page-change step did: `navigation` of a step in src/protocol.rs. */
export const NAVIGATIONS = Object.freeze(['open', 'back', 'forward', 'reload']);

/** The session's history entries as far as the reports tell: their keys, and where the tab is among them. */
class History {
  constructor() {
    this.keys = [];
    this.at = -1;
  }

  /** The tab is at `key`, with nothing known around it (the page recording began on). */
  reset(key) {
    this.keys = key ? [key] : [];
    this.at = this.keys.length - 1;
  }

  /** A new entry after the current one; the entries ahead of it are gone. */
  push(key) {
    if (!key) return;
    this.keys = [...this.keys.slice(0, this.at + 1), key];
    this.at = this.keys.length - 1;
  }

  /**
   * The tab went to the entry `key`, back or forward: which one, from the
   * keys seen, else from `guess` ('back' or 'forward').
   */
  traverse(key, guess) {
    const index = key ? this.keys.indexOf(key) : -1;
    if (index !== -1 && index !== this.at) {
      const direction = index < this.at ? 'back' : 'forward';
      this.at = index;
      return direction;
    }
    if (index === -1 && key) {
      // An entry not seen: before the first one, or after the last.
      if (guess === 'forward') {
        this.keys = [...this.keys.slice(0, this.at + 1), key];
        this.at = this.keys.length - 1;
      } else {
        this.keys = [key, ...this.keys.slice(this.at)];
        this.at = 0;
      }
    }
    return guess;
  }
}

/** Whether `t`, the time of a page change, is within `ms` after `step`'s. */
const within = (step, t, ms) => step !== null && Number.isFinite(step.t) && t >= step.t - CLOCK_SLACK_MS && t - step.t <= ms;

/**
 * One recorded tab's page changes.
 */
export class Navigations {
  /** @param {number} startedAt when the recording began (Date.now()), to tell the page it began on */
  constructor(startedAt) {
    this.startedAt = startedAt;
    this.history = new History();
    /** When the last document reported arrived: its copy of the step listener reports it at every arming. */
    this.arrived = null;
    /** The last click, input or submit, `{t, kind}`. */
    this.lastStep = null;
  }

  /** A click, input or submit was reported. */
  userStep({ t, kind }) {
    if (Number.isFinite(t)) this.lastStep = { t, kind };
  }

  /**
   * A page change reported by content/steps.js. `waiting` is the step whose
   * screenshot is waiting for the page (src/settle.js), or null: a
   * page-change step carries its `page`, which a redirect updates in place.
   *
   * Returns a new step, `{t, kind: 'navigate', page: {url, navigation}}`,
   * to wait for a screenshot of and then send, or null when the change is
   * not a step of its own.
   * @param {{t: number, url: string, how: string, document?: boolean, key?: string, index?: number, from?: number}} report
   * @param {{t: number, kind: string, page?: {url: string, navigation: string}} | null} waiting
   */
  page(report, waiting) {
    if (!report || !Number.isFinite(report.t) || typeof report.url !== 'string' || !PAGE_CHANGES.includes(report.how)) return null;
    const { t, url } = report;
    const key = typeof report.key === 'string' ? report.key : null;
    if (report.document === true) {
      // A copy of the step listener reports its document each time it is armed.
      if (t === this.arrived) return null;
      this.arrived = t;
      if (t < this.startedAt) {
        this.history.reset(key);
        return null;
      }
    }
    const navigation = this.navigation(report, key);
    if (navigation === null) {
      // The address was replaced: the step waiting names where it ended up.
      if (waiting?.kind === 'navigate' && waiting.page) waiting.page.url = url;
      return null;
    }
    if (waiting?.kind === 'navigate' && waiting.page && navigation === 'open') {
      waiting.page.url = url;
      return null;
    }
    const caused = (waiting && waiting.kind !== 'navigate' && within(waiting, t, CAUSE_MS)) || within(this.lastStep, t, RECENT_MS);
    if (caused) return null;
    return { t, kind: 'navigate', page: { url, navigation } };
  }

  /** What the change did, keeping the history up to date; null for a replaced address. */
  navigation(report, key) {
    switch (report.how) {
      case 'replace':
        return null;
      case 'reload':
        return 'reload';
      case 'navigate':
      case 'push':
        this.history.push(key);
        return 'open';
      default: {
        // Within a document, the entries' indexes say which way it went.
        const { index, from } = report;
        const guess = Number.isInteger(index) && Number.isInteger(from) && from >= 0 && index > from ? 'forward' : 'back';
        return this.history.traverse(key, guess);
      }
    }
  }
}
