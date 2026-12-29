// Decides which page changes of a recorded tab are steps of their own:
// "Opened /projects/123", "Went back to /projects", "Reloaded /projects".
//
// content/steps.js in the tab's top document reports each change of its
// page as a `page` message: a document that arrived (a typed address, a
// link, a reload, back or forward, a page back from the back/forward
// cache, a page a script put in place of the last with location.replace),
// timed when its navigation began, and each change of the address within
// the document (history.pushState and replaceState, a new #hash, back and
// forward within a single-page app), timed when it happened. Both come
// from the page's Navigation API, the same with Chrome's debugger and
// without it. A page change is a step unless:
// - it is the page the recording began on (it arrived before the start);
// - a click, input or submit caused it: the step's screenshot still waits
//   for the page (src/settle.js) and the change came within CAUSE_MS of the
//   step, or the step came at most RECENT_MS before the change. The step
//   already says what was done, and its screenshot shows where it led;
// - the page made it as typing not reported yet went on (search as you
//   type that keeps the query in the address): the typing is the step;
// - it is a redirect of a page-change step whose screenshot still waits,
//   with no step of the person's in between: a page put in place of that
//   one (replaceState, location.replace), or one opened within REDIRECT_MS
//   of it (a router that sends `/` on to `/dashboard`). That step takes its
//   address, so it names where it ended up. A page opened later than that
//   is a step of its own, even while the one before still waits: two
//   addresses typed one after the other are two steps;
// - it only replaces the address (history.replaceState) with no step
//   waiting: an app keeping its filters or scroll position in the address;
// - it only changes the #hash to an anchor, within HASH_QUIET_MS of the last
//   change of the #hash: a page that keeps its scroll position in the
//   address. A #hash that names a route (`#/projects`, `#!/projects`) is a
//   page of a hash router, and a step like any other.
//
// Back or forward: within a document the page says which, by the indexes
// of the history entries it leaves and arrives at. A document that arrives
// by back or forward is placed by the key of its history entry among the
// keys seen so far this session (the last MAX_HISTORY of them); one not
// seen (from before the recording) was most likely behind the page.
//
// How the tab got to a new document, for the step to say ("via typing in
// the address bar", "via a link"): chrome.webNavigation.onCommitted says,
// by its transition type and qualifiers (navigationSource), and the
// recorder hands each top-frame commit on (committed). A document's report
// is matched to the commit of its address that came after its navigation
// began; a page-change step that has none yet when it is made looks again
// when it is sent, after its screenshot's wait. The address the step began
// at is looked up first, so a step typed into a page that redirected says
// "typing", not "a redirect". A document that arrived by typing, a
// bookmark, a reload, back or forward was not a click's result, however
// soon after one it came. Changes within a document have no commit, and no
// source.
//
// No Chrome API of its own and no clock: the recorder feeds it reports,
// commits and steps, with the step the screenshot waits for, so the same
// reports always make the same steps (test/navigation.test.js).

import { SETTLE_CAP_MS } from './settle.js';

/** How soon after a step of the person's a page change is that step's result, while the step's screenshot waits. */
export const CAUSE_MS = SETTLE_CAP_MS;
/** How soon after a step a page change is that step's result, whatever its screenshot is doing. */
export const RECENT_MS = 1000;
/**
 * How long after a step a single-page app's own page change is still that
 * step's result (data fetched first): past it, a change is a step of its
 * own (a session that expired, a timer).
 */
export const FOLD_MS = 5000;
/** How soon after a submit a new page loaded is that submit's result (a form posting, then a redirect). */
export const SUBMIT_LOAD_MS = 5000;
/** How soon after a page-change step a page opened is its redirect. */
export const REDIRECT_MS = 1000;
/** How long after the last change of the #hash alone another one is no step. */
export const HASH_QUIET_MS = 2000;
/** History entries kept to tell back from forward: plenty for back and forward a few pages. */
export const MAX_HISTORY = 50;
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

/** How the tab got to a page: NAVIGATION_SOURCES in src/messages.js. */
export const SOURCES = Object.freeze(['typed', 'link', 'form', 'bookmark', 'redirect', 'reload', 'back-forward']);

/** Sources of a document no click, input or submit in the page made. */
const NOT_CAUSED = new Set(['typed', 'bookmark', 'reload', 'back-forward']);
/**
 * Of those, the ones a page's script can make too, when a click runs
 * history.back() or location.reload(): within RECENT_MS of a click or a
 * submit, they are its result, as they were before sources were known.
 * Known limit: the browser's Back or Reload pressed within that second of a
 * click in the page is folded into the click.
 */
const SCRIPTABLE = new Set(['reload', 'back-forward']);

/** The source a document's own report gives, when no commit says. */
const HOW_SOURCES = Object.freeze({ back_forward: 'back-forward', reload: 'reload' });

/** Top-frame commits kept to match reports with: plenty for a redirect chain. */
export const MAX_COMMITS = 20;

/**
 * The source of a commit, from chrome.webNavigation's `transitionType` and
 * `transitionQualifiers`, or null when they say nothing a step can use (a
 * start page, a frame's own navigation). Back or forward and a reload say
 * so whatever else they were; a redirect the page made (a script, a meta
 * refresh) is a redirect, though Chrome types it a link; an address picked
 * in the address bar is typed, a suggestion or a search alike. A server's
 * redirect keeps the type of the navigation it redirected.
 * @param {string} type
 * @param {string[]} [qualifiers]
 */
export function navigationSource(type, qualifiers = []) {
  const has = (qualifier) => Array.isArray(qualifiers) && qualifiers.includes(qualifier);
  if (has('forward_back')) return 'back-forward';
  if (type === 'reload') return 'reload';
  if (has('client_redirect')) return 'redirect';
  if (has('from_address_bar')) return 'typed';
  switch (type) {
    case 'typed':
    case 'generated':
    case 'keyword':
    case 'keyword_generated':
      return 'typed';
    case 'auto_bookmark':
      return 'bookmark';
    case 'form_submit':
      return 'form';
    case 'link':
      return 'link';
    default:
      return null;
  }
}

/**
 * The session's history entries as far as the reports tell: their keys,
 * and where the tab is among them. At most MAX_HISTORY, around the tab's.
 */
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
    this.keys.length = this.at + 1;
    this.keys.push(key);
    this.at = this.keys.length - 1;
    // The oldest go: the tab is at the newest.
    if (this.keys.length > MAX_HISTORY) {
      this.keys.splice(0, this.keys.length - MAX_HISTORY);
      this.at = this.keys.length - 1;
    }
  }

  /** The current entry is `key` now (a page that replaced it). */
  replace(key) {
    if (key && this.at >= 0) this.keys[this.at] = key;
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
      // An entry not seen: after the last one, or before the first.
      if (guess === 'forward') {
        this.push(key);
      } else {
        this.keys.unshift(key);
        this.at = 0;
        this.keys.length = Math.min(this.keys.length, MAX_HISTORY);
      }
    }
    return guess;
  }
}

/** Whether `t`, the time of a page change, is within `ms` after `step`'s. */
const within = (step, t, ms) => step !== null && Number.isFinite(step?.t) && t >= step.t - CLOCK_SLACK_MS && t - step.t <= ms;

/** `url` without its #hash. */
const withoutHash = (url) => url.split('#')[0];

/** Whether `url`'s #hash names a route of a hash router (`#/…`, `#!/…`) rather than an anchor. */
const routeHash = (url) => /#!?\//.test(url);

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
    /** The latest click, input or submit, `{t, kind}`. */
    this.lastStep = null;
    /** The page's address as last reported. */
    this.url = null;
    /** When the #hash alone last changed. */
    this.hashChanged = -Infinity;
    /** The latest top-frame commits, `{t, url, source}`, oldest first. */
    this.commits = [];
    /**
     * The address each page-change step to a new document began at, by its
     * `page`: the one object a step keeps when it is copied (src/settle.js).
     */
    this.began = new WeakMap();
  }

  /**
   * A top-frame document committed (chrome.webNavigation.onCommitted).
   * @param {{timeStamp: number, url: string, transitionType: string, transitionQualifiers?: string[]}} details
   */
  committed({ timeStamp, url, transitionType, transitionQualifiers } = {}) {
    if (!Number.isFinite(timeStamp) || typeof url !== 'string') return;
    this.commits.push({ t: timeStamp, url, source: navigationSource(transitionType, transitionQualifiers) });
    if (this.commits.length > MAX_COMMITS) this.commits.splice(0, this.commits.length - MAX_COMMITS);
  }

  /** The source of the latest commit of `url` since `t`, a navigation's start, or null. */
  sourceOf(url, t) {
    for (let i = this.commits.length - 1; i >= 0; i -= 1) {
      const commit = this.commits[i];
      if (commit.t < t - CLOCK_SLACK_MS) break;
      if (commit.url === url) return commit.source;
    }
    return null;
  }

  /**
   * The source of page-change step `step` (made by page()), as it is sent:
   * the one it was made with, else that of a commit of the address it began
   * at, else of the one it ended up at. Null when Chrome said nothing.
   */
  sourceFor(step) {
    const page = step?.page;
    if (!page) return null;
    if (page.source) return page.source;
    const began = this.began.get(page);
    if (began === undefined) return null;
    return this.sourceOf(began, step.t) ?? this.sourceOf(page.url, step.t);
  }

  /** A click, input or submit was reported; typing is reported late, so the latest by time is kept. */
  userStep({ t, kind }) {
    if (Number.isFinite(t) && !(this.lastStep && this.lastStep.t > t)) this.lastStep = { t, kind };
  }

  /**
   * A page change reported by content/steps.js. `waiting` is the step whose
   * screenshot is waiting for the page (src/settle.js), or null: a
   * page-change step carries its `page`, which a redirect updates in place.
   *
   * Returns a new step, `{t, kind: 'navigate', page: {url, navigation}}`,
   * to wait for a screenshot of and then send, or null when the change is
   * not a step of its own.
   * @param {{t: number, url: string, how: string, document?: boolean, key?: string, index?: number, from?: number, typing?: boolean}} report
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
        this.url = url;
        return null;
      }
    }
    const previous = this.url;
    this.url = url;
    const navigation = this.navigation(report, key);
    // Only a new document has a commit to say how it came. One back from
    // the back/forward cache may have none Chrome tells of in time (or at
    // all): its own report says it came back or forward, or was reloaded.
    const source = report.document === true ? (this.sourceOf(url, t) ?? HOW_SOURCES[report.how] ?? null) : null;
    const redirect = report.how === 'replace';
    // A change of the #hash alone, and whether the #hash had been still long enough.
    const hashOnly =
      navigation === 'open' && report.document !== true && previous !== null && withoutHash(previous) === withoutHash(url) && !routeHash(url);
    const hashQuiet = t - this.hashChanged >= HASH_QUIET_MS;
    if (hashOnly) this.hashChanged = t;
    const pending = waiting?.kind === 'navigate' && waiting.page ? waiting : null;
    if (pending && (redirect || (navigation === 'open' && within(pending, t, REDIRECT_MS)))) {
      pending.page.url = url;
      return null;
    }
    // The address was replaced, with no step to name where it ended up.
    if (navigation === null) return null;
    // A single-page app moving on after a click, slowly, is that click's
    // result within FOLD_MS; so is the page a submitted form loads, within
    // SUBMIT_LOAD_MS. A new document ends the last step's reach: what that
    // page does by itself later is its own.
    const inDocument = navigation === 'open' && report.document !== true && !hashOnly;
    const submitted = navigation === 'open' && report.document === true && this.lastStep?.kind === 'submit' && within(this.lastStep, t, SUBMIT_LOAD_MS);
    // The last step only, which a new document clears: a click that opened
    // the page being left is no cause of the browser's Back from it.
    const scripted = SCRIPTABLE.has(source) && (this.lastStep?.kind === 'click' || this.lastStep?.kind === 'submit') && within(this.lastStep, t, RECENT_MS);
    const caused = (!NOT_CAUSED.has(source) || scripted) && ((waiting && waiting.kind !== 'navigate' && within(waiting, t, CAUSE_MS)) || within(this.lastStep, t, RECENT_MS)
      || (inDocument && within(this.lastStep, t, FOLD_MS)) || submitted);
    if (report.document === true) this.lastStep = null;
    if (caused || (report.typing === true && navigation === 'open' && report.document !== true)) return null;
    if (hashOnly && !hashQuiet) return null;
    // A page change of its own: a later one is no longer the last step's result.
    this.lastStep = null;
    const step = { t, kind: 'navigate', page: { url, navigation } };
    // A new document's source, found now or as the step is sent (sourceFor).
    if (source) step.page.source = source;
    if (report.document === true) this.began.set(step.page, url);
    return step;
  }

  /**
   * What the change did, keeping the history up to date; null for an
   * address replaced within the document.
   */
  navigation(report, key) {
    switch (report.how) {
      case 'replace':
        this.history.replace(key);
        // A new document in place of the last is a page opened.
        return report.document === true ? 'open' : null;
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
