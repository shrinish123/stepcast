// Records tabs through the Chrome debugger protocol and forwards events to the
// native host, which redacts and stores them. One session per recorded tab.
//
// Following tabs. A recording started with `follow` (the popup's "Follow new
// tabs", `stepcast start --follow-tabs`) also records the tabs its tabs open
// (window.open, target=_blank links, OAuth and payment popups), as
// chrome.webNavigation.onCreatedNavigationTarget names them; the person can
// add another tab from the popup too. No other tab is ever recorded. Each
// followed tab is a Session of its own, recorded as a first tab is (its own
// debugger or debugger-free path, settle, screenshots, replay, field
// covering and redaction), which joins its recording (see Recording below):
// the host is told with a tab-open, and its messages go under the scoped
// session name `<session>:<n>` (messages.scopedSession). A tab that closes
// leaves with a tab-close; the first tab's end ends the whole recording,
// its followed tabs first. Bringing another of a recording's tabs to the
// front is a `switch` step of that tab. Only the first tab is filmed.
//
// Sessions live in memory only. An attached debugger keeps the service worker
// alive (Chrome 118+; the manifest minimum is 119), so the worker is not suspended
// mid-recording; if it is restarted anyway (a crash), the host connection it
// recorded through is gone too, and `ready` detaches the tabs it left behind.
// It knows them from chrome.storage.session, where every tab this extension
// attaches to is noted until it detaches, and every tab it records without
// the debugger until that recording ends. Without the debugger, the native
// messaging port alone keeps the worker alive.
//
// Each session belongs to the host connection it began on. When that
// connection ends, the host saves what it has and forgets the session, so the
// recorder drops it too instead of sending its events to the next host.
//
// The page replay: content/replay.js records the top document of the tab
// with rrweb and sends its events here in batches, which go on to the host as
// they are. A session stops taking them once they reach REPLAY_BUDGET_UNITS,
// and its later documents are not recorded for the replay.
//
// A recording can include a video of the tab (src/video.js). Its session
// ends only once the video has: the host takes no piece of video after the
// session-end.
//
// Without the debugger. Chrome refuses to attach the debugger to a page
// that holds a frame of another extension, and detaches it (as
// `target_closed`) the moment such a frame appears: password managers such
// as 1Password put one into pages with a password field. So a refused attach
// does not fail the start, and a detach does not end the recording while the
// tab is still open: it goes on without the debugger, from APIs that need
// none, until the debugger can be attached again (tried REATTACH_LIMIT times
// at most: after REATTACH_DELAY_MS, then after each new page). Only a closed
// tab, the debugging banner cancelled (`canceled_by_user`), a stop or the
// host leaving end it. Attempts Chrome refuses do not count towards that
// limit: they show nothing and take under 3 ms. A tab that is not the one
// showing in its window (an agent's tab, usually) is also tried again
// before each of its screenshots, as nothing else can capture it: the frame
// that kept the debugger out may have gone. Without the debugger:
// - network requests come from chrome.webRequest (src/network-log.js):
//   URLs, methods, statuses, headers, request bodies, the server's address
//   and when each event came, but no response bodies: reading them from the
//   page would change how it behaves;
// - console calls and uncaught errors come from a script in the page
//   (src/page-console.js), with the stacks of errors and warnings;
// - screenshots come from chrome.tabs.captureVisibleTab (src/visible-tab.js),
//   which captures only the tab its window shows; others are skipped, and
//   the host is told why, unless the debugger could be attached again for
//   them;
// - page changes come from chrome.tabs.onUpdated;
// - steps come from the step listener, as with the debugger;
// - a video filmed by tab capture goes on, but a screencast stops.
// The host is sent a capture-mode message each time the recording changes
// mode, with the reason, so the report says which stretch was recorded how.
//
// Frames on other sites and workers. Chrome runs a frame of another site in
// a process of its own (Stripe Elements, an embedded login, an ad), and each
// worker in a thread of its own, and the tab's own debugger session sees none
// of their requests and console messages. So the recorder asks Chrome to
// attach to each of them as it appears, as a child session of the tab's
// (Target.setAutoAttach, flattened: Chrome 125 lets extensions do so), held
// at its start until Network, Runtime and Log are enabled in it; its events
// are recorded as the tab's are, with the frame's or worker's kind and origin
// (`stepcastTarget`), within limits of their own (src/child-limits.js), and
// their bodies apart from the page's (CHILD_LIMITS in
// src/response-bodies.js). Those of a child that could not be recorded are
// said in a Target.notRecorded event. Frames of the page's own site share its
// process, and its session, already. Service and shared workers are not the
// tab's alone (every tab of their site can use them), so they are let go of
// and said not recorded (see SHARED_TYPES and noteSharedTargets). A stop
// lets go of every child first, so their events do not hold it up. Without
// the debugger, chrome.webRequest still sees the requests of every frame and
// of dedicated workers, and the page console script runs in every frame; the
// report says what that misses (service and shared workers' requests,
// workers' console messages).
//
// With the debugger, each request's response body is read once it ended
// (src/response-bodies.js), and the objects a console call logs whose
// previews Chrome cut short are asked for in full (src/console-objects.js).
//
// Screenshots of either kind are taken with the secret form fields covered
// (src/field-mask.js), so a password or card number does not show in them.
// A recording made with redaction off (the popup's "Hide secrets" turned
// off, `stepcast start --no-redact`) covers nothing, and the page scripts
// mask nothing either (content/show-secrets.js).
//
// A start that begins without the debugger tells the host what the
// recording will lack (`limits` in its session-start), which `stepcast
// start` and the MCP start tool pass on, so an agent knows before it works
// that its screenshots or its video will be missing.
//
// Every start ends in exactly one answer: a session-start sent to the host,
// or an error thrown to the caller. background.js sends that error to the
// host when the start came from the host (`stepcast start` waits for one of
// the two) and shows it in the popup when the start came from there. A start
// gives up after START_TIMEOUT_MS, counting the wait for `ready`, so the
// answer comes before the host stops waiting.

import { ALL_CONSOLE, ALL_REQUESTS, ChildLimits, TokenBucket, consoleBytes, consoleSignature } from './child-limits.js';
import { EXPAND_TIMEOUT_MS, EXPAND_TOTAL_MS, MAX_CALLS, MAX_EXPANDING, expandable, expandInto } from './console-objects.js';
import { readEnvironment } from './environment.js';
import { FieldMask, FieldsUncovered, OVERTAKEN, uncoverLeftTabs } from './field-mask.js';
import * as messages from './messages.js';
import { FIRST_TAB, scopedSession } from './messages.js';
import { EVENTS as WEB_REQUEST_EVENTS, NetworkLog, isNoiseEvent } from './network-log.js';
import { DEBUGGER, EARLY, HOLD_MS, RequestPairs } from './request-pairs.js';
import { CustomBudget, customEvent, postsMissedEvent } from './custom-log.js';
import { PostListener } from './post-listener.js';
import { MAX_ENTRIES, armConsole, consoleEvent, disarmConsole, droppedEvent } from './page-console.js';
import { RECORDED_EVENTS } from './recorded-events.js';
import { WebSocketFrames } from './websocket-frames.js';
import { Navigations } from './navigation.js';
import { MAX_ASSET_BYTES, absoluteCss, readReplayAsset } from './replay-assets.js';
import { CHILD_LIMITS, NETWORK_BODY_BYTES, PAGE_LIMITS, ResponseBodies } from './response-bodies.js';
import { captureParams, looksUnchanged, readScreenshot } from './screenshots.js';
import { PAGE_STATES, Settler } from './settle.js';
import { TimeoutError, withTimeout } from './timing.js';
import { VideoCapture } from './video.js';
import { ShotSkipped, VisibleTabCapture } from './visible-tab.js';
import { COPY_WAIT_MS, CopyLedger, lineText } from './worker-copies.js';

/**
 * The response bodies the page's renderer keeps for the debugger
 * (Network.getResponseBody), in bytes, at most: in all, and of one. Chrome
 * drops the oldest past the total, and keeps none larger than one body's
 * limit. A body is read, if at all, as soon as its request ends, but a
 * burst of requests (a page's first load: scripts, then JSON) can end
 * faster than bodies are read, so the total holds dozens of large bodies;
 * at Chrome's default (hundreds of MB) a page that fetched 2 MB of JSON
 * every 2 s held 213 MB after 5 minutes of recording, against 2 MB without
 * stepcast (see extension/bench/README.md).
 */
const NETWORK_BUFFER_BYTES = 64 * 1024 * 1024;
/**
 * The largest body Chrome keeps, and so the largest the recorder can read
 * (src/response-bodies.js reads no larger one): defined there, with the
 * other limits on bodies.
 */
export { NETWORK_BODY_BYTES };

/** The domains to enable, and how. */
const DOMAINS = [
  // Request bodies past 64 KiB are left out (requestWillBeSent says
  // hasPostData): an upload would otherwise travel to the host in full.
  // The response bodies kept are capped (see NETWORK_BUFFER_BYTES). The
  // replay reads the bodies of the page's images and stylesheets from them
  // (see replayAsset), so its largest asset is NETWORK_BODY_BYTES too.
  ['Network', { maxPostDataSize: 64 * 1024, maxTotalBufferSize: NETWORK_BUFFER_BYTES, maxResourceBufferSize: NETWORK_BODY_BYTES }],
  ['Runtime', {}],
  ['Log', {}],
  ['Page', {}],
];
const DEBUGGER_VERSION = '1.3';
/**
 * Attaches to the tab's frames on other sites and its workers as they come,
 * as child sessions of the tab's, each paused at its start until its domains
 * are enabled (see onChildAttached), so its first requests are recorded too.
 */
const AUTO_ATTACH = Object.freeze({ autoAttach: true, waitForDebuggerOnStart: true, flatten: true });
/** Stops attaching to new children, and lets go of those attached, as a recording stops. */
const AUTO_ATTACH_OFF = Object.freeze({ autoAttach: false, waitForDebuggerOnStart: false, flatten: true });
/** The domains enabled in a child session, as in the tab's but for Page: a frame's page changes are not the tab's. */
const CHILD_DOMAINS = DOMAINS.filter(([domain]) => domain !== 'Page');
/**
 * The kinds of child target recorded, and how many of each a recording
 * holds at once: frames on other sites first, as the page's workers are
 * often many alike (a pool). Each child keeps a buffer of response bodies of
 * its own (NETWORK_BUFFER_BYTES at most), so a page of many ad frames would
 * otherwise hold many; those past it are said not recorded. Other kinds
 * (prerendered pages, worklets) are let go.
 */
export const CHILD_CAPS = Object.freeze({ iframe: 48, worker: 16 });
/**
 * The kinds of child target that are not the tab's alone: a service worker
 * or a shared worker serves every tab of its site, and Chrome attaches the
 * site's service worker to a tab even when it does not control it. Recording
 * one would record the other tabs' requests through it, so it is let go,
 * and said not recorded.
 */
const SHARED_TYPES = new Set(['service_worker', 'shared_worker']);
/** How long a child's resume may take before it is let go of instead, so it never stays paused. */
const CHILD_RESUME_TIMEOUT_MS = 5000;
/** Requests of child sessions remembered, to read their bodies from the session they came from. */
const KEPT_CHILD_REQUESTS = 2000;
/** Frames and workers said not recorded in a session, at most: one page can make many alike. */
const MAX_NOT_RECORDED = 50;
/** Why a service or shared worker is not recorded (see SHARED_TYPES). */
export const SHARED_NOT_RECORDED = 'every tab of its site can use it, so recording it would record those tabs too';
/** Why some of a child's requests and console messages were left out (see src/child-limits.js). */
export const THROTTLED = `it sent more than its share of what stepcast records of frames and workers (${ALL_CONSOLE} console messages and ${ALL_REQUESTS} requests a second for all of them), so some of its requests and console messages were left out; its failed requests are kept`;
/** Why a child's console is no longer recorded: it stayed over its budget (see src/child-limits.js). */
export const QUIETED =
  'it logged far more than stepcast records, so its console messages and errors were no longer recorded, but for some of the lines and the errors Chrome copied into its page';
/** The same, for a worker whose copies no longer come either: the Log they came in was turned off before (see copiesOffReason). */
export const QUIETED_NO_COPIES =
  "it logged far more than stepcast records, so its console messages and errors were no longer recorded, and Chrome's copies of them no longer came either, as the Log they came in was turned off before";
/** The same, for a frame, of whose console Chrome makes no copy. */
export const QUIETED_FRAME = 'it logged far more than stepcast records, so its console messages and errors were no longer recorded';
/**
 * Why a child's Log is no longer recorded: Chrome copied its workers'
 * console into it far too fast. Those copies were all there was of the
 * console of its workers not recorded from their own sessions.
 */
export const LOG_OFF =
  "Chrome copied its workers' console into its Log far too fast, so its Log (messages of the browser, such as failed loads, and those copies) was no longer recorded: of its workers whose console was recorded only from those copies, no console message or error was recorded from then on";
/**
 * What is said of a worker whose copies no longer come, as the Log of
 * `carrier` (the frame or worker that runs it) was turned off for `cause`:
 * 'flooded', Chrome copied its workers' console into it far too fast, or
 * 'quieted', the carrier itself logged far more than stepcast records.
 * `state`, what its console was then: 'copies', recorded only from those
 * copies (also one whose Runtime could not be enabled); 'own', recorded
 * from its own session, the copies standing in only for its lines left out
 * by its budget; 'quieted', turned off as over its budget, some of its
 * lines and its errors still coming from the copies. `late`: it started
 * after the Log was turned off, so it never had any copies.
 * @param {{type: string}} carrier
 * @param {'flooded' | 'quieted'} cause
 * @param {'copies' | 'own' | 'quieted'} state
 */
export function copiesOffReason(carrier, cause, state, late = false) {
  const where = carrier.type === 'iframe' ? 'the frame that runs it' : 'the worker that started it';
  const why =
    cause === 'quieted'
      ? 'turned off with its console, as it logged far more than stepcast records'
      : "turned off as Chrome copied its workers' console into it far too fast";
  const log = `the Log of ${where} was ${why}${late ? ' before it started' : ''}`;
  if (state === 'own') {
    return late
      ? `the lines of its console left out by its budget could not be recorded: ${log}, and Chrome's copies there are what would have stood in for them`
      : `the lines of its console left out by its budget can no longer be recorded from then on: ${log}, and Chrome's copies there were what stood in for them`;
  }
  if (state === 'quieted') {
    return `its console, turned off as over its budget, was recorded only from some of Chrome's copies of its lines and its errors, which no longer came: ${log}, so none of its later console messages and errors were recorded`;
  }
  return late
    ? `its console could be recorded only from Chrome's copies, but ${log}, so none of its console messages and errors were recorded`
    : `its console was recorded only from Chrome's copies, which no longer came: ${log}, so none of its later console messages and errors were recorded`;
}
/** Why a child is no longer followed: its requests stayed over their budget. */
export const LET_GO_HOT =
  'it made far more requests than stepcast records for several seconds running, so it was no longer followed: none of its later requests, console messages or errors were recorded';
/** Why a child that did not start in time was let go of. */
export const NOT_STARTED = 'it did not start in time once followed, so it was let go of';
/** Failed requests (400 or above, or not answered) of children kept beyond their budgets, a second and in a burst. */
const ERROR_STUBS_RATE = 10;
const ERROR_STUBS_BURST = 40;
/** Console errors, failed assertions and exceptions of children kept beyond their budgets, a second and in a burst. */
const ERRORS_RATE = 10;
const ERRORS_BURST = 40;
/** A child that sent nothing for this long takes no share of the children's budgets (see activeChildren). */
const ACTIVE_MS = 5000;
/**
 * Chrome's copies, in a Log, of the console of one worker whose own console
 * is not being recorded (past the cap, not followed yet, or turned off)
 * kept a second and in a burst; errors always.
 */
const COPIES_RATE = 20;
const COPIES_BURST = 60;
/** The same, for a worker whose console was turned off as over its budget. */
const QUIETED_COPIES_RATE = 2;
const QUIETED_COPIES_BURST = 10;
/** Workers whose copies are counted at once, at most. */
const MAX_COPY_BUCKETS = 500;
/** How long an ExtraInfo event of a request not seen start is held, to learn whose request it is. */
const EXTRA_HOLD_MS = 2000;
/** ExtraInfo events held at most. */
const MAX_HELD_EXTRA = 500;
/** The ExtraInfo events, which Chrome can send on the tab's session for a worker's request. */
const EXTRA_INFO = new Set(['Network.requestWillBeSentExtraInfo', 'Network.responseReceivedExtraInfo']);
/** Console objects of children asked for in full at once (the page's have MAX_EXPANDING of their own). */
const MAX_CHILD_EXPANDING = 2;
/** Why some of a child's console lines were left out. */
export const FOLDED = 'it repeated console lines within a second, and the repeats were left out';
/** How long the end of a recording waits to look for shared workers. */
const SHARED_WORKERS_END_MS = 500;
/** The first Chrome whose chrome.debugger takes child sessions (DebuggerSession.sessionId). */
export const CHILD_SESSIONS_CHROME = 125;
/** Whether a field is secret, for the step listener and the replay recorder alike (see content/fields.js). */
const FIELDS = 'content/fields.js';
/**
 * Injected just before FIELDS for a recording with redaction off: it tells
 * that run of fields.js that nothing is secret (see content/show-secrets.js).
 */
export const SHOW_SECRETS = 'content/show-secrets.js';
const STEP_LISTENER = 'content/steps.js';
/** Injected before STEP_LISTENER, which arms it: for documents already open (see src/post-listener.js). */
const POSTS_LISTENER = 'content/custom-log.js';
/** The fields' classifier, rrweb's recorder, what collects the page's assets for it, then the script that runs them. */
export const REPLAY_RECORDER = Object.freeze([
  FIELDS,
  'vendor/rrweb/record.min.js',
  'content/replay-assets.js',
  'content/replay.js',
]);

/** `files` to inject for `session`, with SHOW_SECRETS before FIELDS when its redaction is off. */
function forSession(session, files) {
  return session.redact ? files : files.flatMap((file) => (file === FIELDS ? [SHOW_SECRETS, FIELDS] : [file]));
}
/**
 * Replay events a session sends at most, in UTF-16 units of JSON. A backstop
 * above the host's own limit for the replay (MAX_REPLAY_BYTES, 64 MiB, in
 * src/host/replay.rs), which normally ends the replay first: past it the
 * page is no longer recorded for nothing.
 */
export const REPLAY_BUDGET_UNITS = 80 * 1024 * 1024;
/**
 * Base64 characters of the page's assets a session reads for the replay at
 * most (see src/replay-assets.js): the host's MAX_ASSET_BYTES
 * (src/host/replay.rs), which saves no more.
 */
export const ASSET_BUDGET_UNITS = 8 * 1024 * 1024;
/** Responses the page received that a session remembers, for their bodies (see replayAsset). */
const KEPT_RESPONSES = 2000;
/**
 * Assets read and not sent yet that a session keeps, at most: the page
 * sends each within a second, unless it was left meanwhile.
 */
const KEPT_ASSET_BODIES = 4;
/** The longest URL an asset is kept for, as the host (MAX_URL in src/redact/replay/asset.rs). */
const MAX_ASSET_URL = 4096;
/** With less than this left of ASSET_BUDGET_UNITS, the page is told to stop asking. */
const ASSET_BUDGET_SLACK = 32 * 1024;
/** The kinds of response that can be the page's assets. */
const ASSET_RESPONSE_TYPES = new Set(['Image', 'Font', 'Stylesheet', 'Media', 'Other']);
/** Injected into the top frame with the step listener; tells when the page settled after a step (see src/settle.js). */
const SETTLE_WATCHER = 'content/settle.js';

// Attaching and enabling the domains wait for the page, which can be stuck in
// a long script. Give up before the host stops waiting for the answer
// (START_TIMEOUT, 15 s, in src/host/control.rs).
const START_TIMEOUT_MS = 10000;
// Injecting or disarming the step listener waits for the page too.
const SCRIPT_TIMEOUT_MS = 3000;
// A frame inside the page loaded a new document. Frames such as ads navigate
// often, so one injection serves every frame that navigates in this time.
const SUBFRAME_INJECT_DELAY_MS = 500;

// Chrome does not paint hidden tabs, and captureScreenshot then waits until
// the tab is shown again. Give up rather than hold up a start or a stop.
// (When a step's screenshot is taken is up to src/settle.js.)
const SCREENSHOT_TIMEOUT_MS = 3000;

// How long the end of a recording waits to read where the tab ended up.
const ENVIRONMENT_END_TIMEOUT_MS = 500;

// Attaches Chrome lets through again, in all, to a tab recorded without the
// debugger. Each shows Chrome's debugging banner, which resizes the page
// (by 56 px in Chrome for Testing 160), and is cut off again whenever the
// other extension's frame comes back, so the banner would come and go. An
// attempt Chrome refuses shows no banner and leaves the page as it is: it
// does not count (measured in Chrome for Testing: 0.2 ms at the median,
// under 3 ms, with no change to the page's size).
const REATTACH_LIMIT = 3;
// The first attempt comes this long after the debugger was cut off; the
// others after each new page has loaded.
const REATTACH_DELAY_MS = 1000;
/** Network requests the debugger reported that are left out (see isNoiseEvent), remembered to leave out their other events too. */
const MAX_NOISE_IDS = 10000;
// A stop waits this long at most for the response bodies being read, so the
// bodies they bring are sent before the session ends.
const BODY_DRAIN_MS = 1000;
// One read of a response body (Network.getResponseBody) waits this long at most.
const BODY_TIMEOUT_MS = 3000;
/** The debugger's console messages, sent in the order they came (see postConsole). */
const CONSOLE_EVENTS = new Set(['Runtime.consoleAPICalled', 'Runtime.exceptionThrown', 'Log.entryAdded']);

/** Settles when `promise` does, or after `ms`, whichever comes first; never rejects. */
function capped(promise, ms) {
  let timer;
  const cap = new Promise((resolve) => {
    timer = setTimeout(resolve, ms);
  });
  return Promise.race([promise.then(() => {}, () => {}), cap]).finally(() => clearTimeout(timer));
}

/**
 * A session ID that is also a safe folder name for the host, e.g.
 * `2026-12-24T09-30-00-123-t42`. The tab ID keeps two tabs started in the
 * same millisecond apart.
 */
export function newSessionId(tabId, now = new Date()) {
  return `${now.toISOString().replace(/[:.]/g, '-').replace('Z', '')}-t${tabId}`;
}

/** The major version of the Chrome this runs in, from its user agent; null where it does not say. */
export function chromeMajor(userAgent = globalThis.navigator?.userAgent) {
  const match = /\bChrome\/(\d+)/.exec(typeof userAgent === 'string' ? userAgent : '');
  return match ? Number(match[1]) : null;
}

/** The origin of `url`, or null for none (about:blank, a value that is not a URL). */
function origin(url) {
  try {
    const { origin } = new URL(url);
    return origin === 'null' ? null : origin;
  } catch {
    return null;
  }
}

/**
 * `params` of an event from the child session `child`, with which frame or
 * worker it came from: `{type, origin}`, Chrome's kind of target (`iframe`,
 * `worker`, `service_worker`, `shared_worker`) and the origin of its address,
 * never more of it. Events of the tab's own session have none.
 */
function tagged(params, child) {
  return { ...params, stepcastTarget: child.tag };
}

/**
 * How long after a followed tab is announced its early log still takes new
 * requests, as the debugger does (see src/request-pairs.js), before it
 * follows only its own to their end.
 */
const EARLY_GRACE_MS = 3000;
/** Times a tab its tabs opened is tried before it is said not recorded, while it stays open. */
const JOIN_ATTEMPTS = 3;
/** How long a tab that could not join yet is given to load a page before it is tried again. */
const JOIN_RETRY_MS = 3000;
/** How long the requests of a tab that went before it could join are still taken: what it sent as it closed. */
const EARLY_LAST_MS = 1000;
/** How long a followed tab's two records are paired at most, however long its early log's own requests take. */
const MAX_PAIRING_MS = 60000;
/** How long the requests of a tab a recorded tab opened are held for it to join (see onTabCreated). */
const EARLY_MS = 10000;
/** Requests a followed tab made before it joined, kept at most (see takeEarly). */
const MAX_EARLY_EVENTS = 500;

/** Requests of a child left out kept until their answer, at most (see admitChildRequest). */
const MAX_REFUSED_PENDING = 100;

/** Adds `id` to `set`, which keeps the latest KEPT_CHILD_REQUESTS. */
function remember(set, id) {
  set.add(id);
  if (set.size > KEPT_CHILD_REQUESTS) set.delete(set.values().next().value);
}

/** Whether a console event is an error: console.error or console.assert, an exception, or a Log entry of level error. */
function isConsoleError(method, params) {
  if (method === 'Runtime.exceptionThrown') return true;
  if (method === 'Runtime.consoleAPICalled') return params?.type === 'error' || params?.type === 'assert';
  return params?.entry?.level === 'error';
}

/** Whether a console event is Chrome's copy, in a page's or frame's Log, of what one of its dedicated workers logged. */
function isWorkerCopy(method, params) {
  return method === 'Log.entryAdded' && params?.entry?.source === 'worker';
}

/** What a child session's `stepcastTarget` says of the target Chrome describes in `info`. */
function targetTag(type, url) {
  const from = origin(url);
  return from ? { type, origin: from } : { type };
}

/**
 * The chrome.storage.session key that notes this extension debugs a tab, or
 * records it without the debugger.
 */
const ATTACHED_PREFIX = 'attached-tab-';

/** Notes in chrome.storage.session that this extension debugs `tabId`, or no longer does. */
function noteAttached(tabId, attached) {
  const key = `${ATTACHED_PREFIX}${tabId}`;
  try {
    const done = attached ? chrome.storage.session.set({ [key]: true }) : chrome.storage.session.remove(key);
    done.catch(() => {});
  } catch {
    // No session storage: the tab is not released after a worker crash.
  }
}

/** chrome.debugger.detach, waited for no longer than `ms`. */
function detach(target, ms = SCRIPT_TIMEOUT_MS) {
  return withTimeout(chrome.debugger.detach(target), ms, 'detaching the debugger timed out');
}

async function detachQuietly(target, ms) {
  // Forgotten first, so a new recording of the tab, noted after its attach,
  // is not forgotten by this detach.
  noteAttached(target.tabId, false);
  try {
    await detach(target, ms);
  } catch {
    // Already detached, for example because the tab closed.
  }
}

/**
 * Run in every frame of a tab when its recording ends: stops the step
 * listener (see content/steps.js), the settle watcher (content/settle.js)
 * and, in the top document, the replay recorder, whose events not sent yet
 * come back as the result. The result comes once the worker has answered
 * the step listener's last messages, so they have arrived by then.
 */
async function disarmPage() {
  // Resolves once the worker has taken the listener's last steps.
  const sent = globalThis.__stepcastDisarm?.();
  globalThis.__stepcastSettle?.unwatch();
  const rest = globalThis.__stepcastReplayDisarm?.() ?? null;
  await sent;
  return rest;
}

/** Run in the top frame: watches the page for a step's screenshot (see content/settle.js). */
function watchSettle(watch, quietMs, forMs) {
  return globalThis.__stepcastSettle?.watch(watch, quietMs, forMs) ?? false;
}

/** Run in the top frame once the step's wait is over: stops watch `watch`, not a later one. */
function unwatchSettle(watch) {
  globalThis.__stepcastSettle?.unwatch(watch);
}

/**
 * Disarms the step listener in every frame of `tabId` and the replay
 * recorder in its top document, if the tab can still be scripted. Resolves
 * to the replay batch the top document had not sent yet, or null.
 */
async function disarmTab(tabId, ms = SCRIPT_TIMEOUT_MS) {
  const disarm = async (target) => {
    const results = await withTimeout(
      chrome.scripting.executeScript({ target, func: disarmPage }),
      ms,
      'disarming the step listener timed out',
    );
    return results?.find((result) => result.frameId === 0)?.result ?? null;
  };
  try {
    return await disarm({ tabId, allFrames: true });
  } catch (error) {
    // A busy page runs the disarm when it gets to it.
    if (error instanceof TimeoutError) return null;
    try {
      // Some frame could not be scripted; stop at least the top document's listener.
      return await disarm({ tabId });
    } catch {
      // The tab closed or cannot be scripted, so it has no listener to stop.
      return null;
    }
  }
}

/** Chrome refused to attach the debugger, or cut it off before the recording began. */
class DebuggerRefused extends Error {
  /**
   * @param {string} reason why, said for people
   * @param {unknown} [cause] the error from chrome.debugger.attach
   */
  constructor(reason, cause) {
    super(reason);
    this.cause = cause;
  }
}

const OTHER_EXTENSION_FRAME = 'a frame of another extension (a password manager, say) is in the page';

/** Why Chrome refused to attach the debugger, from its error, said for people. */
export function refusalReason(error) {
  const message = messages.errorText(error);
  if (/chrome-extension:\/\/ URL of different extension/i.test(message)) {
    return `Chrome refused the debugger: ${OTHER_EXTENSION_FRAME}`;
  }
  return `Chrome refused the debugger (${message})`;
}

/** Why Chrome detached the debugger from a tab that is still open, said for people. */
export function detachReason(reason) {
  switch (reason) {
    case 'target_closed':
      return `Chrome cut off the debugger while the tab stayed open, as it does when, for example, ${OTHER_EXTENSION_FRAME.replace('is in', 'comes into')}`;
    case 'replaced_with_devtools':
      return 'DevTools was opened on the tab and took over the debugger';
    default:
      return `Chrome cut off the debugger (${reason})`;
  }
}

const REATTACHED = 'Chrome let stepcast debug the tab again';
const SHOT_TOO_SLOW = 'Chrome did not capture the tab in time';
/** The Settler's ID for a new page the debugger saw requested before it was cut off. */
const DOCUMENT_ON_ITS_WAY = 'document-before-the-cut-off';
/** How long after the console script was stopped what it sent is still taken. */
const CONSOLE_DRAIN_MS = 1000;
const NO_SCREENCAST =
  'the tab is recorded without the debugger, and without it only tab capture, for a recording started from the popup, can film it';
/**
 * How long a step's screenshot waits for the host to say which fields
 * show; fields not answered for by then stay covered. Steps come fast, and
 * a screenshot taken late would show the next step's page.
 */
const STEP_CLASSIFY_MS = 150;
/** How long a classify request waits for the host's answer; FieldMask gives up sooner. */
const CLASSIFY_WAIT_MS = 5000;
const SCREENCAST_LOST = 'Chrome cut off the debugger, which films the video of a recording an agent starts';
/** A step's screenshot that would show the next page: see onStep. */
export const PAGE_LEFT =
  'the step was reported only as its page was being left, so a screenshot would show the next page instead of what the step did';

const RECORDED_STILL = 'Steps, requests, console messages and the page replay are still recorded.';
const SHOTS_HIDDEN =
  'Without it, Chrome captures a tab only while it is the one showing in its window, and this tab is not: its screenshots ' +
  'are skipped unless it is shown, or Chrome lets stepcast debug it again (asked before each screenshot and after each new page).';
const SHOTS_WHILE_SHOWN =
  'Without it, Chrome captures a tab only while it is the one showing in its window: screenshots are skipped while another tab is in front.';
const NO_VIDEO =
  'No video either, most likely: Chrome films a tab for stepcast through the debugger, or through tab capture, which it allows only on a tab the stepcast popup was opened on.';

const HOST_GONE = 'the stepcast app disconnected, so nothing could be saved';
/** Why a followed tab left as its recording's first tab ended other than by a stop. */
const FIRST_TAB_ENDED = 'the tab the recording started in ended';
const STILL_SAVING = 'this tab is still saving its last recording; try again in a moment';
const ENDED_EARLY = 'recording ended before it began: the tab closed or a stop came in';

/** Chrome's refusal while a client is attached to the tab already. */
const ALREADY_ATTACHED = /Another debugger is already attached/i;

/** Whether a debugger command failed because Chrome detached the debugger meanwhile. */
function isDetachError(error) {
  return /Detached while handling command|Debugger is not attached/i.test(messages.errorText(error));
}

/** Whether `tabId` is still open. */
async function tabExists(tabId) {
  try {
    await chrome.tabs.get(tabId);
    return true;
  } catch {
    return false;
  }
}

/**
 * Whether `tabId` is the tab its window shows, in a window that is not
 * minimised: the only kind chrome.tabs.captureVisibleTab can capture.
 */
async function tabShown(tabId) {
  try {
    const tab = await chrome.tabs.get(tabId);
    if (tab.active !== true) return false;
    const window = await chrome.windows?.get(tab.windowId);
    return window?.state !== 'minimized';
  } catch {
    return false;
  }
}

/** Whether a script can run in the top document of `tabId`: what recording without the debugger needs. */
async function canScript(tabId, ms) {
  try {
    await withTimeout(chrome.scripting.executeScript({ target: { tabId }, func: () => true }), ms, 'the page did not answer');
    return true;
  } catch (error) {
    // A busy page can still be scripted once it answers.
    return error instanceof TimeoutError;
  }
}

/**
 * The DevTools Protocol ID of the top frame of `tabId`: its page target's
 * ID, which chrome.debugger.getTargets gives without attaching. Null when
 * it cannot be told.
 */
async function topFrameIdOf(tabId) {
  try {
    const targets = await chrome.debugger.getTargets();
    const page = targets.find((target) => target.tabId === tabId && target.type === 'page');
    return typeof page?.id === 'string' ? page.id : null;
  } catch {
    return null;
  }
}

/** Why a video stopped, from why its session ended. */
function videoEndReason(reason) {
  return reason === 'stopped' ? 'stopped' : (DETACH_REASONS[reason] ?? reason);
}

/** Why Chrome detached the debugger, as the popup says it. */
const DETACH_REASONS = {
  canceled_by_user: 'the debugging banner was cancelled',
  target_closed: 'its tab was closed',
};
const NOT_ANSWERING =
  'the tab has not answered the last start yet (a script may be keeping the page busy); try again once the page responds';

/** The millisecond of the last session ID handed out, and the IDs handed out in it. */
let issuedAt = 0;
const issued = new Set();

/**
 * A session ID unlike any other this worker has handed out: a tab recorded
 * twice in one millisecond gets a suffix, as the host refuses a folder twice.
 */
export function uniqueSessionId(tabId, now = new Date()) {
  if (now.getTime() !== issuedAt) {
    issuedAt = now.getTime();
    issued.clear();
  }
  const base = newSessionId(tabId, now);
  let id = base;
  for (let n = 2; issued.has(id); n += 1) id = `${base}-${n}`;
  issued.add(id);
  return id;
}

/** The most tabs one recording follows, its first tab included: MAX_TABS in src/host/store.rs. */
export const MAX_TABS = 16;
/** Why a tab its tabs opened did not join a recording that has MAX_TABS. */
export const TABS_FULL = `the recording follows ${MAX_TABS} tabs at most`;
/** Why one did not join as it closed, or could not be recorded, first. */
export const TAB_GONE = 'closed, or could not be recorded, before joining';
/** Why a tab its tabs opened that stays open was not recorded, before Chrome's own error. */
export const CANNOT_JOIN = 'it could not be recorded';

/**
 * The tabs of one recording: the first tab's Session (`lead`), whose ID the
 * host knows the recording by, and the tabs it follows, by number.
 */
class Recording {
  constructor(lead, follow) {
    this.id = lead.id;
    this.lead = lead;
    /** Whether the tabs its tabs open join it. */
    this.follow = follow;
    /** @type {Map<number, Session>} */
    this.tabs = new Map([[FIRST_TAB, lead]]);
    /** Numbers handed out so far, as tabs joined: a tab that left keeps its number. */
    this.numbered = FIRST_TAB;
    /** Tabs its tabs opened that could not join: past MAX_TABS, or gone before they could. */
    this.skipped = 0;
    /** The number of the tab last brought to the front. */
    this.front = FIRST_TAB;
  }

  /** Whether another tab may join. */
  get full() {
    return this.numbered >= MAX_TABS;
  }
}

class Session {
  constructor(tabId, generation, recording = null) {
    /** The recording this tab joined, when it is a followed tab; a first tab's is set once it starts. */
    this.recording = recording;
    /**
     * Its number in its recording: FIRST_TAB for the tab a recording started
     * in; a followed tab's is handed out as it joins (see begin), null until.
     */
    this.tabNumber = recording ? null : FIRST_TAB;
    // A followed tab's name is its recording's and its number, once it has one.
    this.id = recording ? `${recording.id}:joining` : uniqueSessionId(tabId);
    this.target = { tabId };
    /**
     * Whether typed values are masked and fields covered in screenshots:
     * false for a recording the person asked to make with redaction off.
     */
    this.redact = true;
    /** The host connection this session was started on. */
    this.generation = generation;
    /** Whether the host has been sent this session's session-start. */
    this.announced = false;
    /** The start gave up (timed out, or a stop came in) before it was known. */
    this.abandoned = false;
    this.stopping = false;
    /** Whether the step listener was told to stop. */
    this.disarmed = false;
    this.pendingInject = null;
    /** Replay events sent, in UTF-16 units of JSON. */
    this.replayUnits = 0;
    /** Whether the replay reached REPLAY_BUDGET_UNITS. */
    this.replayFull = false;
    /** Base64 characters of the page's assets read for the replay, up to ASSET_BUDGET_UNITS. */
    this.assetUnits = 0;
    /** The responses read for the replay, and those being read, by request id: each is read once a session. */
    this.assetsRead = new Set();
    /**
     * The responses the page received while the debugger was attached that
     * can be its assets: the URLs a request was sent to (the first, and the
     * one a redirect ended at), by request id, until it finishes; then
     * `{id, size}` by each of those URLs, the latest KEPT_RESPONSES.
     */
    this.responding = new Map();
    this.responses = new Map();
    /** The read of the page's assets going on: one at a time, so this worker holds one body at once. */
    this.assetRead = Promise.resolve();
    /**
     * The assets read and not sent yet, by the token the page put in its
     * replay event in their place (see fillAssets): the page never holds an
     * image's bytes, nor passes them back.
     */
    this.assetBodies = new Map();
    /** The URLs of the assets sent this session: each is read and sent once, whatever page shows it. */
    this.assetUrls = new Set();
    this.assetTokens = 0;
    /** Whether the page disarm has run; a replay recorder that answers after it stops. */
    this.pageDisarmed = false;
    /** Times each step's screenshot; set by the recorder. */
    this.settler = null;
    /** Which page changes are steps (src/navigation.js); set once the session starts. */
    this.navigations = null;
    /** The title and description its stop gave, told the host before its end; null without. */
    this.details = null;
    /**
     * The ID of the tab's top frame and the origin of its document, once
     * known, to tell its new documents from those of frames inside it, and
     * frames of the page's own origin from others (see src/settle.js).
     */
    this.topFrame = null;
    this.topOrigin = null;
    /** The read of the top frame's ID going on, or null. */
    this.topFrameLookup = null;
    /** Counts the top-level documents the tab loaded while recorded. */
    this.document = 0;
    /**
     * The fingerprint of the last screenshot sent, the capture it was made
     * from, and the document it shows; a step's screenshot that looks the
     * same is sent as unchanged.
     */
    this.lastShot = null;
    /** The last environment reading sent to the host, without its address, as JSON: an unchanged one is not sent again. */
    this.environment = null;
    /** Settles once the screenshots taken so far are sent, in the order they were taken. */
    this.shotsSent = Promise.resolve();
    /**
     * The debugger: 'attaching' (to begin with, and while it is attached
     * again), 'attached' once its domains are enabled, or 'detached'. In
     * any state but 'attached' the tab is recorded without it.
     */
    this.debugger = 'attaching';
    /** Why the recording is without the debugger, until it is announced to the host. */
    this.noDebuggerReason = null;
    /** Chrome's reason for the last detach. */
    this.detachReason = null;
    /** Attempts made to attach the debugger again. */
    this.reattaches = 0;
    this.pendingReattach = null;
    /** The attempt to attach the debugger again under way, if any (see reattach). */
    this.reattaching = null;
    /** The tab's requests from chrome.webRequest, while without the debugger. */
    this.network = null;
    /** Whether the page console script is wanted in the tab (injected, or about to be). */
    this.consoleArmed = false;
    /** Disarms of the page console script under way: what they send is still taken. */
    this.consoleDraining = 0;
    /** Arming and disarming the page console script, one after another. */
    this.consoleQueue = Promise.resolve();
    /** The top-level document the debugger saw requested ({id, url}), until it arrived or ended. */
    this.documentRequested = null;
    /** IDs of requests the debugger reported that are left out, with their later events. */
    this.noise = new Set();
    /** The response bodies read from the debugger, and the decoded sizes of the requests; set by the recorder. */
    this.bodies = null;
    /** The limits on WebSocket messages (src/websocket-frames.js). */
    this.sockets = new WebSocketFrames();
    /**
     * Settles once the console messages the debugger sent so far are sent,
     * in the order they came: one whose objects are being asked for (see
     * src/console-objects.js) holds back those after it.
     */
    this.consoleSent = Promise.resolve();
    /** Console messages waiting in that order. */
    this.consoleWaiting = 0;
    /** Runtime.getProperties calls under way. */
    this.expanding = 0;
    /**
     * The child sessions recorded, by session id: the tab's frames on other
     * sites and its workers (see onChildAttached), each `{sessionId, parent,
     * type, tag, targetId, debuggee, open}`: `parent` the session id it was
     * attached through (null for the tab's), `tag` its `stepcastTarget`
     * (see tagged), `open` its requests not ended.
     */
    this.children = new Map();
    /** Which child session each of their requests came from, by request id, for its body. */
    this.childRequests = new Map();
    /** What was said not recorded (see notRecorded), so each is said once. */
    this.notRecordedSaid = new Set();
    /** Target.notRecorded events made before the session-start, sent after it. */
    this.notRecordedWaiting = [];
    /** The response bodies of the children's requests, apart from the page's; set by the recorder. */
    this.childBodies = null;
    /** The failed requests of children kept beyond their budgets (see admitChildRequest). */
    this.errorStubs = new TokenBucket(ERROR_STUBS_RATE, ERROR_STUBS_BURST);
    /** The children's requests left out, by request id: their ExtraInfo events on the tab's session are left out too. */
    this.childRefused = new Map();
    /** ExtraInfo events on the tab's session of requests not seen start yet, by request id (see holdExtra). */
    this.heldExtra = new Map();
    this.heldExtraTimer = null;
    /** Forgets the workers' copies and recorded lines that waited too long for each other; left-out lines wait for theirs (see sweepCopies). */
    this.copiesTimer = null;
    /** Notices left out past MAX_NOT_RECORDED, said in a count at the end. */
    this.notRecordedSuppressed = 0;
    /** Whether Chrome follows the tab's frames and workers (Target.setAutoAttach answered). */
    this.childrenFollowed = false;
    /** Whether Chrome refused to follow them (Target.setAutoAttach failed). */
    this.childrenRefused = false;
    /** The children's console errors and exceptions kept beyond their budgets (see onChildEvent). */
    this.childErrors = new TokenBucket(ERRORS_RATE, ERRORS_BURST);
    /** Chrome's copies of workers' console kept, by worker target id (see keepsCopy). */
    this.copyBuckets = new Map();
    /** The errors among them kept, by worker target id. */
    this.copyErrorBuckets = new Map();
    /** The children active lately, counted at most once a second (see activeChildren). */
    this.active = { at: 0, count: 0 };
    /** When the session started, and when Chrome began following its frames and workers. */
    this.startedAt = 0;
    this.followedAt = 0;
    /** Whether the gap between the two was said (see onChildAttached). */
    this.gapSaid = false;
    /** The children's console messages waiting to be sent in order, apart from the page's (see postConsole). */
    this.childConsole = { consoleSent: Promise.resolve(), consoleWaiting: 0, expanding: 0 };
    /** Children's events left out by those limits. */
    this.childDropped = 0;
    /** The service and shared workers said not recorded, by target id (see noteSharedTargets). */
    this.sharedTargets = new Set();
  }

  /** Whether the tab is recorded without the debugger. */
  get debuggerFree() {
    return this.debugger !== 'attached';
  }

  /** Whether it is a tab its recording followed, not the one it started in. */
  get followed() {
    return this.tabNumber !== FIRST_TAB;
  }
}

export class Recorder {
  /**
   * @param {import('./native-host.js').NativeHost} host
   * @param {{startTimeoutMs?: number, scriptTimeoutMs?: number, shotTimeoutMs?: number, settle?: object,
   *   reattachDelayMs?: number, visibleTabIntervalMs?: number, bodyTimeoutMs?: number, bodyDrainMs?: number,
   *   expandTimeoutMs?: number, childResumeTimeoutMs?: number, childSessions?: boolean}} [timeouts]
   *   for tests; `settle` is the
   *   Settler's options (src/settle.js); `childSessions` whether to record
   *   frames on other sites and workers (by default, where Chrome can)
   * @param {VideoCapture} [video] films the tabs whose recordings ask for it
   */
  constructor(host, timeouts = {}, video = new VideoCapture()) {
    this.host = host;
    this.video = video;
    this.posts = new PostListener((error, wanted) => this.postsFailed(error, wanted));
    // A worker that was stopped mid-recording may have left it registered.
    this.posts.set(false);
    this.visibleTab = new VisibleTabCapture({ minIntervalMs: timeouts.visibleTabIntervalMs });
    this.mask = new FieldMask({ classify: (tabId, values) => this.classify(tabId, values) });
    /** The host's answers awaited to `classify` requests, by request id, and the last id. */
    this.classifying = new Map();
    this.classifyRequests = 0;
    this.timeouts = {
      start: timeouts.startTimeoutMs ?? START_TIMEOUT_MS,
      script: timeouts.scriptTimeoutMs ?? SCRIPT_TIMEOUT_MS,
      shot: timeouts.shotTimeoutMs ?? SCREENSHOT_TIMEOUT_MS,
      reattach: timeouts.reattachDelayMs ?? REATTACH_DELAY_MS,
      body: timeouts.bodyTimeoutMs ?? BODY_TIMEOUT_MS,
      bodyDrain: timeouts.bodyDrainMs ?? BODY_DRAIN_MS,
      expand: timeouts.expandTimeoutMs ?? EXPAND_TIMEOUT_MS,
      childResume: timeouts.childResumeTimeoutMs ?? CHILD_RESUME_TIMEOUT_MS,
      earlyLast: timeouts.earlyLastMs ?? EARLY_LAST_MS,
      joinRetry: timeouts.joinRetryMs ?? JOIN_RETRY_MS,
      /** How long a followed tab's request waits for its twin (see src/request-pairs.js); a test's is short. */
      pairHold: timeouts.pairHoldMs ?? HOLD_MS,
    };
    this.settleOptions = timeouts.settle ?? {};
    /** The clock the sweep of the workers' lines and copies runs on (see sweepCopies): a test's, or the real one. */
    this.copiesClock = timeouts.copiesClock ?? { now: () => Date.now(), setTimeout: (fn, ms) => setTimeout(fn, ms), clearTimeout: (id) => clearTimeout(id) };
    const major = chromeMajor();
    /** Whether Chrome takes child sessions from extensions (see AUTO_ATTACH). */
    this.childSessions = timeouts.childSessions ?? (major === null || major >= CHILD_SESSIONS_CHROME);
    this.chromeMajor = major;
    /** @type {Map<number, Session>} */
    this.sessions = new Map();
    /**
     * Starts that have not answered yet, from the check that the tab is free
     * to the session-start or the error.
     * @type {Map<number, {session: Session, promise: Promise<void>}>}
     */
    this.starting = new Map();
    /**
     * Attaches in progress. One whose start gave up keeps its tab here until
     * it settles (and detaches), and the tab is not started again meanwhile,
     * so the late detach cannot end a newer recording of the tab.
     * @type {Map<number, Promise<void>>}
     */
    this.lingering = new Map();
    /**
     * Tabs whose stopped session is ending: waiting for the last piece of its
     * video, then detaching. The tab is not started again until then, as
     * its debugger is still attached.
     * @type {Map<number, Promise<void>>}
     */
    this.closing = new Map();
    /** Why the last recording ended without a stop, for the popup. */
    this.notice = null;
    /** Counts stopAll calls, so a start that waited through one gives up. */
    this.stops = 0;
    chrome.debugger.onEvent.addListener((source, method, params) => this.onDebuggerEvent(source, method, params));
    chrome.debugger.onDetach.addListener((source, reason) => this.onDetach(source, reason));
    // Without the debugger, nothing else says that the tab closed or loaded a page.
    chrome.tabs.onRemoved.addListener((tabId) => this.onTabRemoved(tabId));
    chrome.tabs.onUpdated.addListener((tabId, change, tab) => this.onTabUpdated(tabId, change, tab));
    // How each page of a recorded tab came (typed, a link, a form...), for its page-change step.
    chrome.webNavigation?.onCommitted.addListener((details) => this.onCommitted(details));
    // A tab switched to or away from may show or hide a recorded one, whose video then films it otherwise.
    chrome.tabs.onActivated?.addListener(({ tabId, windowId } = {}) => {
      for (const session of this.sessions.values()) this.video.activity(session.id);
      this.onActivated(tabId, windowId);
    });
    // A window brought to the front brings its tab with it: a popup window, or back to the first.
    chrome.windows?.onFocusChanged?.addListener((windowId) => this.onWindowFocused(windowId));
    // A tab a recorded tab opens: window.open, a target=_blank link, a link opened in a new tab.
    chrome.webNavigation?.onCreatedNavigationTarget?.addListener((details) => this.onTabOpened(details));
    // The same tab, told of sooner: its requests are taken from then on (see takeEarly).
    chrome.tabs.onCreated?.addListener((tab) => this.onTabCreated(tab));
    /** Tabs opened by recorded tabs whose requests are taken until they join, by tab id (see takeEarly). */
    this.early = new Map();
    /** The listeners of every tab's requests, while a recording follows tabs (see listenEarly). */
    this.earlyListeners = null;
    this.ready = Promise.all([Recorder.releaseOrphanedTabs(this.timeouts.script), video.closeOrphans()]);
  }

  /**
   * Detaches from tabs this extension still debugs although no session knows
   * them, which happens only if the service worker was restarted, and stops
   * their step listeners. The tabs are the ones noted in
   * chrome.storage.session (see noteAttached), so a tab that only DevTools or
   * another extension debugs is left alone; chrome.debugger.getTargets cannot
   * tell who is attached. Detaching a tab this extension no longer debugs
   * fails harmlessly, and chrome.storage.session is cleared with the browser
   * and with the extension, as the attachments are.
   */
  static async releaseOrphanedTabs(detachMs) {
    try {
      const noted = Object.keys(await chrome.storage.session.get(null)).filter((key) => key.startsWith(ATTACHED_PREFIX));
      const tabIds = noted.map((key) => Number(key.slice(ATTACHED_PREFIX.length))).filter(Number.isInteger);
      await Promise.allSettled(
        tabIds.map((tabId) =>
          Promise.allSettled([
            detachQuietly({ tabId }, detachMs),
            disarmTab(tabId),
            disarmConsole(tabId, SCRIPT_TIMEOUT_MS),
          ]),
        ),
      );
      // Every tab's covering, noted or not with an attachment.
      await uncoverLeftTabs();
      await chrome.storage.session.remove(noted);
    } catch {
      // Nothing to release.
    }
  }

  /** Whether `tabId` is recorded, or a start for it has not answered yet. */
  busy(tabId) {
    return this.sessions.has(tabId) || this.starting.has(tabId);
  }

  get recording() {
    return this.sessions.size > 0;
  }

  /** The tabs being recorded, as the host knows them. */
  get recordedTabIds() {
    return [...this.sessions.values()].filter((session) => session.announced).map((session) => session.target.tabId);
  }

  /**
   * Starts recording `tab`. Resolves once the host has been sent the
   * session-start (and the first screenshot was tried); rejects, having sent
   * the host nothing, when the tab cannot be recorded.
   * @param {chrome.tabs.Tab} tab
   * @param {number | null} [request] the host's start this answers, echoed in
   *   the session-start; none for a start from the popup
   * @param {{video?: boolean, redact?: boolean}} [options] `video` films the
   *   tab too, once the session has started; a video that cannot start does
   *   not fail the start. `redact: false` records the tab with redaction off:
   *   no typed value masked, no field covered in a screenshot, and the host
   *   told so in the session-start. `follow` has the tabs it opens join the
   *   recording (see followTab). `join`, `{recording, opener}`, records the
   *   tab as one more tab of `recording` instead, opened by its tab numbered
   *   `opener` (null for one the person added): announced with a tab-open,
   *   with the recording's redaction, and no video.
   */
  async start(tab, request = null, { video = false, redact = true, follow = false, join = null } = {}) {
    // A stop that comes while this start waits below ends it too.
    const stops = this.stops;
    const deadline = Date.now() + this.timeouts.start;
    await withTimeout(
      this.ready,
      this.timeouts.start,
      'the extension is still releasing the tabs it recorded before it was restarted; try again in a moment',
    );
    // A second start for a tab that is starting waits for the first, so the
    // host hears the first one's session-start before this one's error.
    while (this.starting.has(tab.id)) await this.starting.get(tab.id).promise.catch(() => {});
    if (this.stops !== stops) throw new Error(ENDED_EARLY);
    const current = this.sessions.get(tab.id);
    if (current?.stopping || this.closing.has(tab.id)) throw new Error(STILL_SAVING);
    if (current) throw new Error('already recording this tab');
    if (this.lingering.has(tab.id)) throw new Error(NOT_ANSWERING);
    if (!this.host.connected) throw new Error('the stepcast app is not connected, so nothing could be saved');
    if (join && !this.recordingGoesOn(join.recording)) throw new Error(ENDED_EARLY);
    if (join?.recording.full) throw new Error(TABS_FULL);
    const session = new Session(tab.id, this.host.generation, join?.recording ?? null);
    if (join) {
      session.redact = join.recording.lead.redact;
      session.opener = join.opener;
      session.early = join.early ?? null;
      if (session.early) session.early.session = session;
      video = false;
    } else {
      session.redact = redact !== false;
      session.recording = new Recording(session, follow === true);
    }
    session.settler = this.newSettler(session);
    session.bodies = this.newBodies(session);
    session.childBodies = this.newBodies(session, CHILD_LIMITS);
    const promise = this.begin(session, tab, request, video, deadline);
    this.starting.set(tab.id, { session, promise });
    try {
      await promise;
    } finally {
      this.starting.delete(tab.id);
    }
    // The host has its answer; nothing from here on throws.
    // The tabs it opens have their first requests taken from the moment Chrome names them.
    if (session.recording.follow) this.listenEarly();
    // A popup comes to the front as it opens, before it joined.
    if (session.followed) this.noteFront(tab.id);
    await Promise.all([this.noteEnvironment(session, 'start'), this.injectStepListener(session)]);
    // Waited for only at the end: a busy page can take up to the script
    // timeout to answer, and neither the screenshot nor the video needs it.
    // The shared workers are looked for once the page's origin is known.
    const topFrame = this.findTopFrame(session).then(() => this.noteSharedTargets(session));
    // Waited for, as before the merge: the recorder's start resolves with
    // the page recorded for the replay. (`stepcast start` is answered at the
    // session-start, before this.) On a page slow to snapshot, this holds
    // the start screenshot and the video back by up to the script timeout.
    await this.injectReplayRecorder(session);
    await this.screenshot(session, 'start');
    // The page's frames on other sites and its workers are followed once the
    // start screenshot is taken: a page full of busy ones would otherwise
    // hold it up, on a loaded CPU, past its timeout.
    if (this.isCurrent(session) && !session.stopping && session.debugger === 'attached') await this.autoAttach(session).catch(() => {});
    if (video && this.isCurrent(session) && !session.stopping) {
      let how = null;
      try {
        how = await this.video.start(session, (message) => this.post(session, message), {
          noScreencast: session.debuggerFree ? NO_SCREENCAST : null,
        });
      } finally {
        // The popup says why the video asked for is missing. Taken however
        // the start went, so no failure is left behind for an ended session.
        const failure = this.video.takeFailure?.(session.id) ?? null;
        if (how === null && failure && this.isCurrent(session)) session.videoFailure = failure;
      }
    }
    await topFrame;
  }

  /** Whether `recording` still records: its first tab is recorded and not stopping. */
  recordingGoesOn(recording) {
    const { lead } = recording;
    return this.isCurrent(lead) && lead.announced && !lead.stopping;
  }

  /**
   * A tab opened a new one (chrome.webNavigation.onCreatedNavigationTarget):
   * when the opener is recorded in a recording that follows its tabs, the
   * new tab joins it. Never rejects; a tab that cannot be recorded is left.
   */
  onTabOpened(details) {
    const source = this.sessions.get(details?.sourceTabId);
    const tabId = details?.tabId;
    if (!source?.recording?.follow || !Number.isInteger(tabId) || this.busy(tabId)) return null;
    const { recording } = source;
    if (!this.recordingGoesOn(recording)) return null;
    if (recording.full) {
      this.tabSkipped(recording, details.url, TABS_FULL);
      // What was taken of it since Chrome named it goes, unsent.
      const early = this.early.get(tabId);
      if (early) this.dropEarly(tabId, early);
      return null;
    }
    const early = this.early.get(tabId) ?? this.takeEarly(tabId, details.url);
    if (!early.url && typeof details.url === 'string') early.url = details.url;
    return this.joinTab(recording, tabId, source.tabNumber, early);
  }

  /**
   * A tab was created (chrome.tabs.onCreated), which Chrome says before its
   * first request: one a recorded tab of a recording that follows tabs
   * opened has its requests taken from now, until it joins (see
   * onTabOpened), or for EARLY_MS, after which they are dropped unsent.
   */
  onTabCreated(tab) {
    const source = this.sessions.get(tab?.openerTabId);
    if (!source?.recording?.follow || !Number.isInteger(tab.id) || this.busy(tab.id) || this.early.has(tab.id)) return;
    const early = this.takeEarly(tab.id, tab.pendingUrl ?? (tab.url === 'about:blank' ? '' : tab.url));
    // One that never joins has what was taken of it dropped, unsent.
    setTimeout(() => {
      if (!early.session && this.early.get(tab.id) === early) this.dropEarly(tab.id, early);
    }, EARLY_MS);
  }

  /**
   * Starts taking the requests of tab `tabId`, just opened to go to `url`,
   * from chrome.webRequest, before its debugger is on: a popup's first page
   * (a sign-in that closes at once) is often requested before an attach
   * could be. Held until the tab joins, then sent as its first requests
   * (see flushEarly); no new one is taken once its debugger, or the
   * webRequest log of a tab recorded without it, takes over.
   */
  takeEarly(tabId, url) {
    // `missed`: requests left out past MAX_EARLY_EVENTS before it joined, which its tab-open says.
    const early = { url: typeof url === 'string' ? url : '', events: [], session: null, log: null, grace: null, missed: 0 };
    early.log = new NetworkLog(tabId, (method, params) => {
      const t = Date.now();
      const { session } = early;
      if (session?.announced) {
        if (this.isCurrent(session)) this.postEarly(session, messages.cdp(session.id, t, method, params));
      } else if (early.events.length < MAX_EARLY_EVENTS) {
        early.events.push([t, method, params]);
      } else {
        // Every event left out, a response too: the report says how many.
        early.missed += 1;
      }
    });
    // Handed its events by the listener of every tab's (see listenEarly), there before the tab was.
    early.log.start({ listen: false });
    this.early.get(tabId)?.log.stop();
    this.early.set(tabId, early);
    return early;
  }

  /**
   * Listens to every tab's requests while a recording follows tabs, so a tab
   * one of its tabs opens has its first requests taken: one that starts
   * listening for its own tab only when Chrome names it starts too late, as
   * a popup's first request comes within milliseconds. Each request goes to
   * the tab's early log (see takeEarly), if it has one; any other tab's is
   * dropped at once, and nothing of it is kept.
   */
  listenEarly() {
    if (this.earlyListeners) return;
    this.earlyListeners = [];
    for (const [name, extra] of WEB_REQUEST_EVENTS) {
      const listener = (details) => this.onEarlyRequest(name, details);
      try {
        chrome.webRequest[name].addListener(listener, { urls: ['<all_urls>'] }, extra.length > 0 ? extra : undefined);
        this.earlyListeners.push([name, listener]);
      } catch {
        // No webRequest: a followed tab's requests are taken once its debugger is on.
      }
    }
  }

  /** Stops listening to every tab's requests, once no recording follows tabs and no tab is being taken. */
  unlistenEarly() {
    if (!this.earlyListeners || this.early.size > 0) return;
    const following = [...this.sessions.values()].some((session) => !session.followed && session.recording?.follow && !session.stopping);
    if (following) return;
    for (const [name, listener] of this.earlyListeners) {
      try {
        chrome.webRequest[name].removeListener(listener);
      } catch {
        // Gone with the permission.
      }
    }
    this.earlyListeners = null;
  }

  /** A request event of any tab, while a recording follows tabs: to its tab's early log, if it has one. */
  onEarlyRequest(name, details) {
    const early = this.early.get(details?.tabId);
    if (!early) return;
    early.log.on(name, details);
    if (early.log.done) this.dropEarly(details.tabId, early);
  }

  /** The early log of `tabId` takes no more: its debugger, or the tab's own log, does. */
  earlyDone(tabId, early) {
    if (!early) return;
    early.log.stopNew();
    early.session?.pairs?.earlyStopped();
    if (early.log.done) this.dropEarly(tabId, early);
  }

  /** Forgets the early log of `tabId`, dropping what it follows. */
  dropEarly(tabId, early) {
    early.log.stop();
    // Its record ended: the debugger's is the only one, nothing left to pair.
    early.session?.pairs?.finish();
    if (this.early.get(tabId) === early) this.early.delete(tabId);
    this.unlistenEarly();
  }

  /**
   * The early log of a followed tab recorded without the debugger, which
   * becomes the tab's own (see goWithoutDebugger): one log of its requests,
   * so none is taken twice, and none missed while another would start
   * listening. Null when there is none to take over.
   */
  takeOverEarly(session, emit) {
    const early = session.early;
    if (!early) return null;
    clearTimeout(early.grace);
    early.grace = null;
    // The one record of its requests now: nothing to pair.
    session.pairs?.finish();
    early.log.emit = emit;
    this.early.set(session.target.tabId, early);
    this.listenEarly();
    return early.log;
  }

  /** Sends the requests a tab made before it joined, as it joins. */
  flushEarly(session) {
    const early = session.early;
    if (!early) return;
    // Each as of when it came, and marked as before the tab joined (see src/request-pairs.js).
    for (const [t, method, params] of early.events.splice(0)) this.postEarly(session, messages.cdp(session.id, t, method, params), true);
  }

  /** Sends a message of a followed tab's early log: paired with the debugger's while both record (see src/request-pairs.js). */
  postEarly(session, message, before = false) {
    if (session.pairs?.active) {
      if (session.announced && this.hostKnows(session)) session.pairs.add(EARLY, message, before);
      return;
    }
    this.post(session, message);
  }

  /**
   * A tab `recording`'s tab `opener` opened that went before it could join,
   * having made requests (`early`): it joins and leaves at once, with them,
   * so they are kept as its own and the report says it closed.
   */
  cameAndWent(recording, opener, early, reason = TAB_GONE) {
    const { lead } = recording;
    recording.numbered += 1;
    const number = recording.numbered;
    const id = scopedSession(recording.id, number);
    const t = Date.now();
    if (!this.hostKnows(lead)) return;
    this.host.send(messages.tabOpen(recording.id, early.events[0]?.[0] ?? t, number, { url: early.url, title: '' }, opener, early.missed));
    for (const [at, method, params] of early.events.splice(0)) this.post(lead, messages.cdp(id, at, method, params));
    this.host.send(messages.tabClose(recording.id, t, number, reason));
  }

  /** Tells the host that a tab `recording`'s tabs opened, to go to `url`, was not recorded, and why. */
  tabSkipped(recording, url, reason) {
    recording.skipped += 1;
    const { lead } = recording;
    if (this.isCurrent(lead) && !lead.stopping) this.post(lead, messages.tabSkipped(recording.id, Date.now(), url, reason));
  }

  /**
   * The person adds tab `tabId` to the recording going on, from the popup:
   * the one recording, or of several the one whose first tab is in the
   * same window. Resolves to whether that recording hides secrets, which
   * the tab is then recorded with; rejects when there is none to join, or
   * the tab cannot be recorded.
   */
  async addTab(tabId) {
    const leads = [...this.sessions.values()].filter((session) => !session.followed && session.announced && !session.stopping);
    if (leads.length === 0) throw new Error('nothing is being recorded');
    if (this.busy(tabId)) throw new Error('already recording this tab');
    let lead = leads.length === 1 ? leads[0] : null;
    if (!lead) {
      const { windowId } = await chrome.tabs.get(tabId);
      const windows = await Promise.all(leads.map((each) => chrome.tabs.get(each.target.tabId).then((tab) => tab.windowId, () => null)));
      const here = leads.filter((_, i) => windows[i] === windowId);
      if (here.length === 0) throw new Error('more than one recording is going on, none in this window, so it is not clear which this tab would join');
      if (here.length > 1) throw new Error('more than one recording is going on in this window, so it is not clear which this tab would join');
      [lead] = here;
    }
    if (lead.recording.full) throw new Error(TABS_FULL);
    await this.start(await chrome.tabs.get(tabId), null, { join: { recording: lead.recording, opener: null } });
    return { redact: lead.redact };
  }

  /**
   * Records `tabId` as one more tab of `recording`, opened by its tab
   * `opener`, with the requests `early` took. Never rejects: a tab that
   * cannot join is said not recorded.
   */
  async joinTab(recording, tabId, opener, early = null, attempt = 1) {
    try {
      const tab = await chrome.tabs.get(tabId);
      await this.start(tab, null, { join: { recording, opener, early } });
    } catch (error) {
      // Still open: it failed on its way to its first page (about:blank
      // cannot be scripted, a refused debugger then finds nothing to record
      // without it). Tried again once it has a page, its early log taking
      // its requests meanwhile.
      if (error?.message !== TABS_FULL && this.recordingGoesOn(recording) && (await tabExists(tabId))) {
        if (attempt < JOIN_ATTEMPTS) {
          await this.pageOf(tabId);
          if (this.recordingGoesOn(recording) && !this.busy(tabId)) {
            await this.joinTab(recording, tabId, opener, early, attempt + 1);
            return;
          }
        }
        // It stays open, but could not be recorded: its requests so far are kept, and why it was not is said.
        if (early) this.dropEarly(tabId, early);
        if (!this.recordingGoesOn(recording)) return;
        const why = `${CANNOT_JOIN} (${messages.errorText(error)})`;
        if (early?.events.length > 0 && !recording.full) this.cameAndWent(recording, opener, early, why);
        else this.tabSkipped(recording, early?.url ?? '', why);
        return;
      }
      // Closed already (a sign-in that closes at once), or a page that cannot be recorded (chrome://).
      // A request it made just before it went, whose events Chrome had not
      // all sent yet, is taken a moment longer; one it sends as it closes
      // can come after that, or never reach the early log at all.
      if (early && error?.message !== TABS_FULL && this.recordingGoesOn(recording)) {
        await new Promise((resolve) => {
          setTimeout(resolve, this.timeouts.earlyLast);
        });
      }
      if (early) this.dropEarly(tabId, early);
      if (!this.recordingGoesOn(recording)) return;
      if (error?.message === TABS_FULL) this.tabSkipped(recording, early?.url ?? '', TABS_FULL);
      // What it asked for before it went (a silent sign-in's POST) is kept, as a tab that came and went.
      else if (early?.events.length > 0 && !recording.full) this.cameAndWent(recording, opener, early);
      else this.tabSkipped(recording, early?.url ?? '', TAB_GONE);
    }
  }

  /** Waits, JOIN_RETRY_MS at most, until tab `tabId` has left about:blank and loaded. Never rejects. */
  async pageOf(tabId) {
    const until = Date.now() + this.timeouts.joinRetry;
    while (Date.now() < until) {
      try {
        const tab = await chrome.tabs.get(tabId);
        const url = tab.url || tab.pendingUrl || '';
        if (url && url !== 'about:blank' && tab.status === 'complete') return;
      } catch {
        return;
      }
      await new Promise((resolve) => {
        setTimeout(resolve, 100);
      });
    }
  }

  /** A tab became the active one of `windowId`: a switch, if that window is in front. */
  async onActivated(tabId, windowId) {
    if (!this.sessions.has(tabId)) return;
    try {
      const window = await chrome.windows?.get(windowId);
      if (window && window.focused === false) return;
    } catch {
      return;
    }
    this.noteFront(tabId);
  }

  /** A window came to the front: its active tab did too. */
  async onWindowFocused(windowId) {
    if (this.sessions.size === 0 || !Number.isInteger(windowId) || windowId < 0) return;
    try {
      const [tab] = await chrome.tabs.query({ active: true, windowId });
      if (tab) this.noteFront(tab.id);
    } catch {
      // The window closed meanwhile.
    }
  }

  /**
   * `tabId` is in front: when it is a tab of a recording of several tabs
   * that was not, that is a `switch` step of it, with a screenshot of what
   * it shows. A tab that is not recorded changes nothing: what is in front
   * stays the last recorded tab.
   */
  async noteFront(tabId) {
    const session = this.sessions.get(tabId);
    const recording = session?.recording;
    if (!session?.announced || session.stopping || !recording || recording.front === session.tabNumber) return;
    let tab = null;
    try {
      tab = await chrome.tabs.get(tabId);
      // A tab opened behind the one in front (a link opened in a new tab) is not in front yet.
      if (!tab.active) return;
      const window = await chrome.windows?.get(tab.windowId);
      if (window && window.focused === false) return;
    } catch {
      return;
    }
    if (!this.isCurrent(session) || session.stopping || recording.front === session.tabNumber) return;
    recording.front = session.tabNumber;
    const message = messages.step(session.id, { kind: 'switch', element: { name: tab.title ?? '' }, url: tab.url || tab.pendingUrl, t: Date.now() });
    if (!message || !this.post(session, message)) return;
    session.navigations?.userStep(message);
    this.video.activity(session.id);
    session.settler.step({ t: message.t, kind: message.kind });
  }

  /** Times the screenshots of `session`'s steps. */
  /**
   * Reads the response bodies of `session`'s requests from the debugger,
   * and sends them (see src/response-bodies.js): the page's, or with
   * CHILD_LIMITS its children's.
   */
  newBodies(session, limits = PAGE_LIMITS) {
    return new ResponseBodies(
      {
      // From the session the request came from: a worker's body is in the worker.
      read: (requestId) =>
        chrome.debugger.sendCommand(this.debuggeeOf(session, requestId), 'Network.getResponseBody', { requestId }),
      // Never after the session-end: a body read late is dropped.
      post: (params, t) => {
        if (!this.isCurrent(session)) return;
        const child = session.childRequests.get(params.requestId);
        this.post(session, messages.cdp(session.id, t, 'Network.responseBody', child ? tagged(params, child) : params));
      },
      canRead: () => this.isCurrent(session) && session.announced && !session.stopping && session.debugger === 'attached',
      timeoutMs: this.timeouts.body,
      withTimeout,
      isTimeout: (error) => error instanceof TimeoutError,
      errorText: messages.errorText,
      },
      limits,
    );
  }

  /**
   * The ResponseBodies that follows request `id` of a child: the page's when
   * it started there (a frame's document is asked for by its parent), else
   * the children's.
   */
  bodiesFor(session, id) {
    return session.bodies.follows(id) ? session.bodies : session.childBodies;
  }

  newSettler(session) {
    return new Settler(
      {
        shoot: (step, wait) => {
          // A page-change step is sent once its wait is over, with the
          // address a redirect during the wait took it to.
          if (step.kind === 'navigate') this.postNavigation(session, step);
          return this.screenshot(session, `after ${step.kind}`, { mayBeUnchanged: true, wait });
        },
        watchPage: (watch, { quietMs, forMs }) => this.watchPage(session, watch, quietMs, forMs),
        unwatchPage: (watch) => this.unwatchPage(session, watch),
      },
      this.settleOptions,
    );
  }

  /**
   * Learns the ID of the tab's top frame, so a request for a new top-level
   * document is told from one for a frame inside it. Without it, a click on
   * a link is waited for like any other request, without the longer cap. One
   * lookup runs at a time; a step taken while the ID is unknown asks again.
   */
  findTopFrame(session) {
    session.topFrameLookup ??= this.readTopFrame(session).finally(() => {
      session.topFrameLookup = null;
    });
    return session.topFrameLookup;
  }

  async readTopFrame(session) {
    try {
      const { frameTree } = await withTimeout(
        chrome.debugger.sendCommand(session.target, 'Page.getFrameTree'),
        this.timeouts.script,
        'reading the frame tree timed out',
      );
      // A new top document that came meanwhile has told it already.
      if (session.topFrame === null && frameTree?.frame) {
        session.topFrame = frameTree.frame.id ?? null;
        session.topOrigin = origin(frameTree.frame.url);
      }
    } catch {
      // Asked again at the next step, or learnt from the next top-level navigation.
    }
  }

  /**
   * Attaches and enables the domains, within the start timeout, then sends
   * the session-start, with what the recording will lack (see limitsOf).
   */
  async begin(session, tab, request, video, deadline) {
    try {
      await withTimeout(
        this.connect(session),
        // What the waits before this one left of the start's time.
        Math.max(0, deadline - Date.now()),
        `the tab did not answer within ${Math.round(this.timeouts.start / 1000)} s; a script may be keeping the page busy`,
      );
    } catch (error) {
      this.giveUp(session);
      throw error;
    }
    // A followed tab's limits are the report's to say, from its capture modes.
    const limits = session.followed ? [] : await this.limitsOf(session, video && request !== null);
    if (!this.hostKnows(session)) {
      this.abort(session, 'the stepcast app disconnected');
      throw new Error(HOST_GONE);
    }
    // A stop or the tab's end that came while the limits were found.
    if (!this.isCurrent(session)) throw new Error(this.endedEarly(session));
    // A tab that would join a recording that ended, or filled up, meanwhile does not.
    if (session.followed && (!this.recordingGoesOn(session.recording) || session.recording.full)) {
      this.giveUp(session);
      throw new Error(session.recording.full ? TABS_FULL : ENDED_EARLY);
    }
    if (session.followed) {
      // Numbered only now, so a tab that never joined takes no number.
      session.recording.numbered += 1;
      session.tabNumber = session.recording.numbered;
      session.id = scopedSession(session.recording.id, session.tabNumber);
      for (const message of session.notRecordedWaiting) message.session = session.id;
    }
    session.announced = true;
    const t = Date.now();
    session.navigations = new Navigations(t);
    session.startedAt = t;
    if (session.followed) {
      const { recording } = session;
      // One of its tabs from here, so the recording's end ends it first.
      recording.tabs.set(session.tabNumber, session);
      // A tab still on its way to its first page has no address yet: the one Chrome said it opens.
      const shown = tab.url && tab.url !== 'about:blank' ? tab : { ...tab, url: session.early?.url ?? tab.url };
      this.host.send(messages.tabOpen(recording.id, t, session.tabNumber, shown, session.opener, session.early?.missed ?? 0));
      if (session.early) {
        const { early } = session;
        // Both records take its requests for a while: the early log, which
        // saw what it asked for before and while it joined (an OAuth
        // callback's POST), and the debugger from now. Each request is
        // kept once, by pairing them (src/request-pairs.js), never by time:
        // no clock tells reliably which saw a request first. Then the early
        // log takes no new one, following its own to their end, and once
        // it is done the pairing stops.
        session.pairs = new RequestPairs((message) => this.send(session, message), { holdMs: this.timeouts.pairHold });
        this.flushEarly(session);
        early.grace = setTimeout(() => {
          early.grace = null;
          this.earlyDone(session.target.tabId, early);
        }, EARLY_GRACE_MS);
        // However long its own requests take, the pairing stops in the end.
        session.pairsTimer = setTimeout(() => session.pairs?.finish(), MAX_PAIRING_MS);
      }
    } else {
      this.notice = null;
      this.host.send(messages.sessionStart(session.id, t, tab, request, limits, session.redact));
    }
    for (const message of session.notRecordedWaiting.splice(0)) this.post(session, message);
    if (session.debuggerFree) {
      this.goWithoutDebugger(session, session.noDebuggerReason);
      // A page that never loads another (a single-page app) gets one try too.
      this.scheduleReattach(session, this.timeouts.reattach);
    }
  }

  /**
   * What a recording about to begin will lack, said for people: nothing
   * with the debugger; without it, the screenshots of a tab that is not
   * shown, and a video asked for by an agent (`video`), which only the
   * screencast could film: a start from the popup films by tab capture.
   */
  async limitsOf(session, video) {
    if (!session.debuggerFree) return [];
    const shown = await tabShown(session.target.tabId);
    const why = `${session.noDebuggerReason ?? 'Chrome refused the debugger'}.`;
    const limits = [`${why} ${shown ? SHOTS_WHILE_SHOWN : SHOTS_HIDDEN} ${RECORDED_STILL}`];
    if (video) limits.push(NO_VIDEO);
    return limits;
  }

  /**
   * Attaches and enables the domains or, where Chrome refuses the
   * debugger, makes ready to record without it. Throws when the tab cannot
   * be recorded either way.
   */
  async connect(session) {
    try {
      await this.attachAndEnable(session);
    } catch (error) {
      if (!(error instanceof DebuggerRefused)) throw error;
      await this.readyWithoutDebugger(session, error);
    }
  }

  /** Makes ready to record `session` without the debugger, which Chrome `refusal`-ed. */
  async readyWithoutDebugger(session, refusal) {
    const { tabId } = session.target;
    const known = this.isCurrent(session);
    // A page that cannot be scripted (chrome://, the Web Store) has nothing
    // to record without the debugger either: its start fails as it did.
    const scriptable = await canScript(tabId, this.timeouts.script);
    // Asked after the probe, which can wait on a busy page while the tab closes.
    const open = await tabExists(tabId);
    if (known && !this.isCurrent(session)) throw new Error(this.endedEarly(session));
    if (session.abandoned || !open) {
      if (this.isCurrent(session)) this.sessions.delete(tabId);
      this.syncPosts();
      throw new Error(ENDED_EARLY);
    }
    if (!scriptable) {
      if (this.isCurrent(session)) this.sessions.delete(tabId);
      this.syncPosts();
      throw refusal.cause ?? refusal;
    }
    if (!this.hostKnows(session)) throw new Error(HOST_GONE);
    session.debugger = 'detached';
    session.noDebuggerReason = refusal.message;
    this.sessions.set(tabId, session);
    this.syncPosts();
    // Requests the debugger saw start while it was enabled will not end for it.
    session.settler.forgetRequests();
  }

  async attachAndEnable(session) {
    const { tabId } = session.target;
    const attaching = (async () => {
      try {
        await chrome.debugger.attach(session.target, DEBUGGER_VERSION);
      } catch (error) {
        throw new DebuggerRefused(refusalReason(error), error);
      }
      noteAttached(tabId, true);
      // The start gave up while attaching: undo the attach, as nothing else will.
      if (session.abandoned) {
        await detachQuietly(session.target);
        throw new Error(ENDED_EARLY);
      }
    })();
    this.lingering.set(tabId, attaching);
    try {
      await attaching;
    } finally {
      if (this.lingering.get(tabId) === attaching) this.lingering.delete(tabId);
    }
    // The host may have exited, or been started again, while we attached.
    if (!this.hostKnows(session)) {
      await detachQuietly(session.target);
      throw new Error(HOST_GONE);
    }
    // Known from here, so a stop or a closed tab ends it, but announced to
    // the host only once it is recording, so a failure is one error.
    this.sessions.set(tabId, session);
    this.syncPosts();
    session.debugger = 'attached';
    const cutOff = () => new DebuggerRefused(detachReason(session.detachReason));
    try {
      for (const [domain, params] of DOMAINS) {
        await chrome.debugger.sendCommand(session.target, `${domain}.enable`, params);
        if (!this.isCurrent(session) || session.debuggerFree) break;
      }
    } catch (error) {
      if (!this.isCurrent(session)) throw new Error(this.endedEarly(session));
      // Chrome cut the debugger off meanwhile: recorded without it instead.
      // Its detach event may come after the command's error.
      if (isDetachError(error) && session.debugger === 'attached') {
        session.debugger = 'detached';
        session.detachReason ??= 'target_closed';
        noteAttached(tabId, false);
      }
      if (session.debuggerFree) throw cutOff();
      this.sessions.delete(tabId);
      this.syncPosts();
      await detachQuietly(session.target);
      throw error;
    }
    if (!this.isCurrent(session)) throw new Error(this.endedEarly(session));
    if (session.debuggerFree) throw cutOff();
  }

  /**
   * Has Chrome attach to the tab's frames on other sites and its workers, as
   * they come (see onChildAttached). Where it cannot, the recording goes on
   * without them and says so; a detach meanwhile is thrown, as the domains'
   * is.
   */
  async autoAttach(session) {
    if (!this.childSessions) {
      const browser = this.chromeMajor === null ? 'this Chrome' : `Chrome ${this.chromeMajor}`;
      this.notRecorded(session, null, `${browser} does not let extensions follow them (Chrome ${CHILD_SESSIONS_CHROME} does)`);
      return;
    }
    try {
      session.followedAt = Date.now();
      await chrome.debugger.sendCommand(session.target, 'Target.setAutoAttach', AUTO_ATTACH);
      session.childrenFollowed = true;
    } catch (error) {
      if (isDetachError(error)) throw error;
      session.childrenRefused = true;
      this.notRecorded(session, null, `Chrome refused to follow them (${messages.errorText(error)})`);
    }
  }

  /**
   * Tells the host that the requests and console messages of the frame or
   * worker of `child` (or, for null, of the tab's frames on other sites and
   * workers) are not recorded, and why (a clause the report puts after what
   * it is about), in a Target.notRecorded event: once for each,
   * MAX_NOT_RECORDED at most, the rest counted and said at the end (see
   * finish). Kept until the session-start when it comes before.
   */
  notRecorded(session, child, reason) {
    const key = JSON.stringify([child?.tag ?? null, reason]);
    if (session.notRecordedSaid.has(key)) return;
    if (session.notRecordedSaid.size >= MAX_NOT_RECORDED) {
      session.notRecordedSuppressed += 1;
      return;
    }
    session.notRecordedSaid.add(key);
    const message = messages.cdp(session.id, Date.now(), 'Target.notRecorded', child ? { stepcastTarget: child.tag, reason } : { reason });
    if (session.announced) this.post(session, message);
    else session.notRecordedWaiting.push(message);
  }

  /**
   * Chrome attached to a frame on another site or a worker of the tab (see
   * AUTO_ATTACH), through the tab's session or, for `parent`, a child's.
   * Its domains are enabled, it is asked to attach to its own frames and
   * workers, and it is let go on from its start: the commands are sent
   * together, without waiting between them, as Chrome runs a session's
   * commands in order, so the child starts as soon as its domains are on,
   * and a busy browser holds it no longer than it takes to answer them. It
   * is let go on whatever failed, and let go of when its resume does not
   * come in time: a frame left paused would never load. A service or shared
   * worker (SHARED_TYPES), a kind not recorded, or one past its CHILD_CAPS,
   * is let go of; one whose domains could not all be enabled is said not
   * recorded.
   * @param {string | null} parent the child session it came through, if any
   */
  async onChildAttached(session, parent, params) {
    const sessionId = params?.sessionId;
    if (typeof sessionId !== 'string') return;
    const { tabId } = session.target;
    const debuggee = { tabId, sessionId };
    const through = parent === null ? session.target : { tabId, sessionId: parent };
    const info = params.targetInfo ?? {};
    const type = typeof info.type === 'string' ? info.type : 'other';
    const waiting = params.waitingForDebugger === true;
    const child = {
      sessionId,
      parent,
      type,
      tag: targetTag(type, info.url),
      targetId: info.targetId,
      debuggee,
      open: new Set(),
      // Whether its console is recorded: until Runtime.enable answers, it is taken to be.
      console: 'pending',
      limits: new ChildLimits(),
      admitted: new Set(),
      refused: new Set(),
      // Its own console lines and Chrome's copies of them in its page's Log, matched (see keepsCopy).
      copies: new CopyLedger(),
      // Requests left out, kept until their answer, so a failed one is kept as a stub.
      refusedPending: new Map(),
      // What was said of it (see childOverLimit), once each.
      said: new Set(),
      // What it logged before this is its past, which Chrome sends again as its domains are enabled.
      since: Date.now(),
    };
    const live = this.isCurrent(session) && !session.stopping;
    if (live && SHARED_TYPES.has(type)) {
      if (typeof info.targetId === 'string') session.sharedTargets.add(info.targetId);
      this.notRecorded(session, child, SHARED_NOT_RECORDED);
      await this.letGo(through, debuggee, waiting);
      return;
    }
    const cap = CHILD_CAPS[type];
    const wanted = live && cap !== undefined;
    if (!wanted || this.childrenOfType(session, type) >= cap) {
      if (wanted) {
        const kinds = type === 'iframe' ? 'frames on other sites' : 'workers';
        this.notRecorded(
          session,
          child,
          `the page had ${cap} ${kinds} recorded already, so its requests were not recorded, nor its console messages and errors but for those Chrome copied into its page`,
        );
      }
      await this.letGo(through, debuggee, waiting);
      return;
    }
    session.children.set(sessionId, child);
    // One running already when Chrome began following the tab's frames and
    // workers (after the start screenshot): what it did before was missed.
    if (!waiting && !session.gapSaid && session.followedAt > session.startedAt && Date.now() - session.followedAt < 3000) {
      session.gapSaid = true;
      const ms = Math.round(session.followedAt - session.startedAt);
      this.notRecorded(
        session,
        null,
        `what the frames and workers running already did in the first ${ms} ms of the recording, before they were followed, was not recorded`,
      );
    }
    const send = (method, commandParams, ms = this.timeouts.start) =>
      withTimeout(chrome.debugger.sendCommand(debuggee, method, commandParams), ms, 'it did not answer');
    // A worker a frame on another site starts is that frame's child. Asked
    // for first, so a worker it runs already is a child before the frame's
    // Log sends its past, with Chrome's copies of that worker's console.
    // If Chrome refuses, the workers it starts are not followed, and said so.
    const nested = send('Target.setAutoAttach', AUTO_ATTACH).catch((error) => {
      if (this.isCurrent(session)) {
        this.notRecorded(
          session,
          { tag: targetTag('worker', info.url) },
          `Chrome refused to follow the workers of the ${type === 'iframe' ? 'frame' : 'worker'} that started it (${messages.errorText(error)})`,
        );
      }
    });
    // A worker running already when it is followed has its console from its
    // copies in its page's Log (see keepsCopy), not from its Runtime:
    // enabling that makes Chrome send its whole past console again, tens of
    // thousands of lines from a busy one, which held up the page's own.
    const fromCopies = type === 'worker' && !waiting;
    if (fromCopies) child.console = 'copies';
    // One started by a frame or worker whose Log is off already: its copies never come.
    const carrier = parent === null ? null : session.children.get(parent);
    const startedAfterOff = type === 'worker' && Boolean(carrier?.copiesOff);
    if (startedAfterOff) this.tellCopiesOff(session, child, carrier, true);
    const domains = fromCopies ? CHILD_DOMAINS.filter(([domain]) => domain === 'Network') : CHILD_DOMAINS;
    const enables = domains.map(([domain, enable]) => send(`${domain}.enable`, enable));
    const resumed = waiting
      ? send('Runtime.runIfWaitingForDebugger', undefined, this.timeouts.childResume).catch(async () => {
          // Let go of instead, which lets it run too; and said.
          this.onChildDetached(session, sessionId);
          if (this.isCurrent(session)) this.notRecorded(session, child, NOT_STARTED);
          await chrome.debugger.sendCommand(through, 'Target.detachFromTarget', { sessionId }).catch(() => {});
        })
      : null;
    const results = await Promise.allSettled(enables);
    await Promise.all([nested, resumed]);
    const runtime = domains.findIndex(([domain]) => domain === 'Runtime');
    // Unless it was turned off meanwhile, as over its budget.
    if (child.console === 'pending') {
      child.console = results[runtime].status === 'fulfilled';
      // Its lines will not come: the copies held for them are all there is.
      if (!child.console) {
        this.releaseCopies(session, child);
        // Told of only its left-out lines while it was being enabled: it loses its whole console.
        // One that started after the Log was off never had copies: said so again, of its whole console.
        if (carrier?.copiesOff && session.children.get(sessionId) === child) this.tellCopiesOff(session, child, carrier, startedAfterOff);
      }
    }
    const failed = results
      .map((result, i) => (result.status === 'rejected' ? `${domains[i][0]}: ${messages.errorText(result.reason)}` : null))
      .filter(Boolean);
    if (failed.length > 0 && session.children.get(sessionId) === child && this.isCurrent(session)) {
      this.notRecorded(session, child, `Chrome did not let stepcast record it (${failed.join('; ')})`);
    }
  }

  /** The children of `type` the session records. */
  childrenOfType(session, type) {
    let n = 0;
    for (const child of session.children.values()) if (child.type === type) n += 1;
    return n;
  }

  /** Lets a child session go on from its start, and detaches from it, which lets it run too: a resume that does not come in time is not waited for. */
  async letGo(through, debuggee, waiting) {
    if (waiting) {
      await withTimeout(chrome.debugger.sendCommand(debuggee, 'Runtime.runIfWaitingForDebugger'), this.timeouts.childResume, '').catch(() => {});
    }
    await chrome.debugger.sendCommand(through, 'Target.detachFromTarget', { sessionId: debuggee.sessionId }).catch(() => {});
  }

  /**
   * A child session ended (its frame went, its worker stopped), with the
   * children attached through it: the requests it had not ended are ended
   * for the step screenshots' wait, and their bodies will not be read.
   */
  onChildDetached(session, sessionId) {
    const child = session.children.get(sessionId);
    if (!child) return;
    session.children.delete(sessionId);
    for (const id of child.open) {
      session.settler.requestEnded(id);
      this.bodiesFor(session, id).loadingFailed({ requestId: id });
    }
    for (const [id, owner] of session.childRequests) {
      if (owner === child) session.childRequests.delete(id);
    }
    for (const other of [...session.children.values()]) {
      if (other.parent === sessionId) this.onChildDetached(session, other.sessionId);
    }
  }

  /** Forgets every child session: they went with the tab's debugger. */
  forgetChildren(session) {
    session.children.clear();
    session.childRequests.clear();
    session.childRefused.clear();
    session.childrenFollowed = false;
  }

  /** A child's target changed (a frame loaded another site's page): its events say the new origin. */
  onChildChanged(session, info) {
    if (typeof info?.targetId !== 'string') return;
    for (const child of session.children.values()) {
      if (child.targetId !== info.targetId) continue;
      const tag = targetTag(child.type, info.url);
      // A frame that loaded another origin's page is said of again, by its new origin.
      if (tag.origin !== child.tag.origin) child.said.clear();
      child.tag = tag;
    }
  }

  /**
   * Says not recorded the shared workers running for the page's origin, or
   * for that of one of its frames on other sites (see SHARED_TYPES): Chrome
   * attaches the site's service worker to the tab, but not a shared worker,
   * so chrome.debugger.getTargets is asked. It lists both as workers of no
   * tab, service workers by their title; those said not recorded already,
   * when Chrome attached them, are known by their id. Looked for at the
   * start, after each page load and at the end, so one the page started at
   * some point is found unless it stopped first. Never rejects.
   */
  async noteSharedTargets(session) {
    if (!this.isCurrent(session) || !session.announced) return;
    let targets;
    try {
      targets = await chrome.debugger.getTargets();
    } catch {
      return;
    }
    if (!this.isCurrent(session)) return;
    const origins = new Set([session.topOrigin, ...[...session.children.values()].map((child) => child.tag.origin)]);
    origins.delete(null);
    origins.delete(undefined);
    for (const target of Array.isArray(targets) ? targets : []) {
      if (target?.type !== 'worker' || target.tabId !== undefined || session.sharedTargets.has(target.id)) continue;
      if (/^Service Worker /.test(target.title ?? '')) continue;
      const from = origin(target.url);
      if (from && origins.has(from)) this.notRecorded(session, { tag: { type: 'shared_worker', origin: from } }, SHARED_NOT_RECORDED);
    }
  }

  /**
   * Whether Chrome's copy, in a Log, of what a worker logged (`entry`) is
   * kept now. It is left out where the worker's console is recorded from
   * its own session (a child whose Runtime is on, or being turned on, since
   * before the line was logged), as the same line twice, unless its line
   * was left out by its budget: the copy stands in. The two come through
   * different sessions, in either order: a copy that comes before its line
   * is held, `carrier` with it, until its line comes (see onWorkerLine),
   * also once the worker's console is turned off, as the lines on their
   * way still come; one whose line never matches (a value its RemoteObject
   * does not tell) is dropped after COPY_WAIT_MS (see sweepCopies), as its
   * line was recorded. Only if the worker's Runtime could not be enabled
   * are the copies held sent: no line of it comes. A line recorded before
   * the console was turned off still has its copy left out.
   * Otherwise the copy is all there is of the line (a worker past the cap,
   * one not followed yet, one whose console is off or failed), and kept
   * (see admitsCopy). The host masks a copy's text as console arguments
   * (#94).
   * @param {object | null} carrier the child whose Log it came in; null for the tab's
   */
  keepsCopy(session, entry, now, carrier = null) {
    const id = entry?.workerId;
    let owner = null;
    for (const child of session.children.values()) {
      if (child.targetId !== id) continue;
      owner = child;
      const at = entry?.timestamp;
      // What it logged before it was followed has no line of its own.
      if (Number.isFinite(at) && at < child.since) break;
      const line = child.copies.copy(entry?.text, at, now);
      if (line === 'recorded') return false;
      if (line === null && (child.console === true || child.console === 'pending')) {
        child.copies.hold(entry?.text, at, { entry, carrier }, now);
        this.sweepCopies(session);
        return false;
      }
      break;
    }
    return this.admitsCopy(session, entry, owner, now);
  }

  /**
   * Whether a copy of `owner`'s line (null: a worker not followed), all
   * there is of it, is kept: within COPIES_RATE a worker, QUIETED_COPIES_RATE
   * for one whose console was turned off as over its budget; an error always,
   * within a budget of its own.
   */
  admitsCopy(session, entry, owner, now) {
    const id = entry?.workerId;
    const quieted = owner?.console === 'off';
    // From before the recording began (Chrome sends a Log's past as it is
    // enabled): not recorded, as the page's own past is not.
    if (Number.isFinite(entry?.timestamp) && entry.timestamp < session.startedAt) return false;
    const key = typeof id === 'string' ? id : '';
    // The page's own worker is part of the page: its copies are kept as main
    // keeps them, all of them; those of its lines its budget left out, and
    // all once its console was turned off.
    if (session.topOrigin !== null && origin(entry?.url) === session.topOrigin) return true;
    if (entry?.level === 'error') {
      // Errors pass the lines' budget, within one of their own.
      let errors = session.copyErrorBuckets.get(key);
      if (!errors) {
        errors = new TokenBucket(ERRORS_RATE, ERRORS_BURST, now);
        session.copyErrorBuckets.set(key, errors);
        if (session.copyErrorBuckets.size > MAX_COPY_BUCKETS) session.copyErrorBuckets.delete(session.copyErrorBuckets.keys().next().value);
      }
      return errors.take(1, now);
    }
    let bucket = session.copyBuckets.get(key);
    if (!bucket) {
      bucket = new TokenBucket(COPIES_RATE, COPIES_BURST, now);
      session.copyBuckets.set(key, bucket);
      if (session.copyBuckets.size > MAX_COPY_BUCKETS) session.copyBuckets.delete(session.copyBuckets.keys().next().value);
    }
    bucket.rate = quieted ? QUIETED_COPIES_RATE : COPIES_RATE;
    bucket.burst = quieted ? QUIETED_COPIES_BURST : COPIES_BURST;
    if (bucket.take(1, now)) return true;
    // A followed worker's line lost: said, once for the worker.
    if (owner) this.childLeftOut(session, owner, THROTTLED);
    return false;
  }

  /**
   * One of a worker's own console lines, recorded or `refused` by its
   * budget, for its copy (see keepsCopy): a copy held for it is dropped, or
   * for a refused line kept in its place.
   */
  onWorkerLine(session, child, method, params, refused, now) {
    if (child.type !== 'worker') return;
    const text = lineText(method, params);
    if (text === null) return;
    const held = child.copies.line(text, params?.timestamp ?? params?.exceptionDetails?.timestamp, refused, now);
    if (held && refused) this.postCopy(session, child, held, now);
    else if (held === undefined) this.sweepCopies(session);
  }

  /**
   * Forgets, every COPY_WAIT_MS while any wait, the copies held and the
   * recorded lines of the workers that waited that long for their other
   * half (see CopyLedger): a held copy is dropped, its line taken as
   * recorded. Left-out lines wait for their copies however long, and keep
   * no sweep going.
   */
  sweepCopies(session) {
    if (session.copiesTimer !== null) return;
    const clock = this.copiesClock;
    session.copiesTimer = clock.setTimeout(() => {
      session.copiesTimer = null;
      if (!this.isCurrent(session)) return;
      const now = clock.now();
      let waiting = false;
      for (const child of session.children.values()) {
        child.copies.forgetOld(now);
        waiting ||= !child.copies.settled();
      }
      if (waiting) this.sweepCopies(session);
    }, COPY_WAIT_MS);
  }

  /** Sends a held copy of `owner`'s line, as it is all there is of it, if admitsCopy keeps it. */
  postCopy(session, owner, { entry, carrier }, now) {
    if (session.stopping || !this.isCurrent(session)) return;
    if (carrier && session.children.get(carrier.sessionId) !== carrier) return;
    if (!this.admitsCopy(session, entry, owner, now)) return;
    this.postConsole(session, now, 'Log.entryAdded', { entry }, carrier);
  }

  /** The copies held for `child`'s lines, which will not come (its Runtime could not be enabled), are sent as all there is of them. */
  releaseCopies(session, child) {
    const now = Date.now();
    for (const held of child.copies.flush(now)) this.postCopy(session, child, held, now);
  }

  /** The children that sent anything in the last ACTIVE_MS, at least 1, among which their budgets are shared. */
  activeChildren(session, now) {
    if (now - session.active.at >= 1000) {
      let n = 0;
      for (const child of session.children.values()) if (now - (child.lastActive ?? 0) < ACTIVE_MS) n += 1;
      session.active = { at: now, count: Math.max(1, n) };
    }
    return session.active.count;
  }

  /** The debugger session the request `requestId` came from: a child's, or the tab's. */
  debuggeeOf(session, requestId) {
    return session.childRequests.get(requestId)?.debuggee ?? session.target;
  }

  /**
   * An event of the child session `sessionId`: its network events and
   * console messages are recorded as the tab's are (see onDebuggerEvent),
   * tagged with the frame or worker they came from, within the limits of
   * src/child-limits.js; none once the recording stops, so its stop is not
   * held up by them. A worker's requests are waited for by a step's
   * screenshot when it is the page's own, as the page's are; those of
   * frames on other sites, as those of frames from other origins, are not.
   */
  onChildEvent(session, sessionId, method, params) {
    const child = session.children.get(sessionId);
    if (!child || session.stopping) return;
    if (session.debugger === 'attaching' && session.announced) return;
    if (method === 'Network.responseBody') return;
    const now = Date.now();
    if (method.startsWith('Network.')) {
      if (this.isNoise(session, method, params)) return;
      if (!this.admitChildRequest(session, child, method, params, now)) return;
      this.noteChildRequest(session, child, method, params);
    }
    if (method === 'Network.dataReceived') {
      this.bodiesFor(session, params?.requestId).dataReceived(params);
      return;
    }
    if (CONSOLE_EVENTS.has(method)) {
      // What it logged before it was followed, which enabling its domains
      // sends again, is left out, as the tab's is before its recording.
      const at = params?.timestamp ?? params?.entry?.timestamp;
      if (Number.isFinite(at) && at < child.since) return;
      if (child.console === 'off') {
        // A worker's lines on their way as it was turned off: left out, but
        // the copies Chrome made of them, held or to come, stand in.
        if (!isWorkerCopy(method, params)) this.onWorkerLine(session, child, method, params, true, now);
        return;
      }
      // Chrome copies the console of a worker it starts into its Log too, as
      // text: kept only where the worker's own console is not recorded (see
      // keepsCopy).
      if (isWorkerCopy(method, params)) {
        if (this.keepsCopy(session, params.entry, now, child)) {
          this.postConsole(session, now, method, params, child);
          return;
        }
        // Copies of busy workers can come by the hundred a second: past
        // that, the child's Log is turned off at the source, as its
        // console's is when it stays over its budget (see childOverLimit).
        child.limits.refuse('copies', now);
        if (child.limits.isHot('copies') && child.log !== 'off') {
          child.log = 'off';
          chrome.debugger.sendCommand(child.debuggee, 'Log.disable').catch(() => {});
          this.childLeftOut(session, child, LOG_OFF);
          this.copiesOff(session, child, 'flooded');
        }
        return;
      }
      if (child.limits.isRepeat(consoleSignature(method, params), now)) {
        this.onWorkerLine(session, child, method, params, true, now);
        child.limits.refuse('console', now);
        this.childLeftOut(session, child, FOLDED);
        this.stopIfHot(session, child, 'console');
        return;
      }
      child.lastActive = now;
      if (!child.limits.admit('console', consoleBytes(method, params), this.activeChildren(session, now), now)) {
        // An error, a failed assertion or an exception is kept beyond the
        // budget, as a failed request is (see admitChildRequest).
        if (!(isConsoleError(method, params) && session.childErrors.take(1, now))) {
          this.onWorkerLine(session, child, method, params, true, now);
          this.childOverLimit(session, child, 'console');
          return;
        }
      }
      this.onWorkerLine(session, child, method, params, false, now);
      this.postConsole(session, now, method, params, child);
    } else if (method.startsWith('Network.webSocket') && RECORDED_EVENTS.has(method)) {
      this.postSocket(session, method, params, now, child);
    } else if (method.startsWith('Network.') && RECORDED_EVENTS.has(method)) {
      this.postChildNetwork(session, child, method, params, now);
      // Its ExtraInfo events on the tab's session that came first, held until it started.
      if (method === 'Network.requestWillBeSent') this.releaseExtra(session, params?.requestId, child);
    }
  }

  /** Sends a WebSocket event within the limits on messages; one of `child` tagged. */
  postSocket(session, method, params, t, child = null) {
    for (const [sent, sentParams] of session.sockets.take(method, params)) {
      if (!this.post(session, messages.cdp(session.id, t, sent, child ? tagged(sentParams, child) : sentParams))) break;
    }
  }

  /** Sends a network event of `child`, tagged, and follows its body. */
  postChildNetwork(session, child, method, params, now) {
    const bodies = this.bodiesFor(session, params?.requestId);
    this.post(session, messages.cdp(session.id, now, method, tagged(this.withBodySize(session, method, params, bodies), child)));
    this.followBody(session, method, params, now, bodies);
  }

  /**
   * Whether a network event of a child is let in: a request is let in or
   * left out whole when it starts, by the child's request budget, and its
   * later events go with it. One left out is kept until its answer: a
   * failed one (400 or above, or not answered) is sent after all, as a stub
   * of its start and its end, within ERROR_STUBS_RATE. An event of a request
   * not seen start (an ExtraInfo can come first, and a frame's document
   * starts in its parent) is let in.
   */
  admitChildRequest(session, child, method, params, now) {
    const id = params?.requestId;
    if (typeof id !== 'string') return true;
    const ended = method === 'Network.loadingFinished' || method === 'Network.loadingFailed';
    if (child.admitted.has(id)) {
      if (ended) child.admitted.delete(id);
      return true;
    }
    if (child.refused.has(id)) {
      const pending = child.refusedPending.get(id);
      const status = method === 'Network.responseReceived' ? params?.response?.status : null;
      const failed = method === 'Network.loadingFailed' || (Number.isFinite(status) && status >= 400);
      if (pending && failed && session.errorStubs.take(1, now)) {
        // Kept after all: its start, then this, and its end when it comes.
        child.refused.delete(id);
        child.refusedPending.delete(id);
        session.childRefused.delete(id);
        if (!ended) remember(child.admitted, id);
        this.noteChildRequest(session, child, 'Network.requestWillBeSent', pending.params);
        this.postChildNetwork(session, child, 'Network.requestWillBeSent', pending.params, pending.t);
        return true;
      }
      if (ended || failed || method === 'Network.responseReceived') child.refusedPending.delete(id);
      if (ended) {
        child.refused.delete(id);
        session.childRefused.delete(id);
      }
      return false;
    }
    if (method !== 'Network.requestWillBeSent') return true;
    child.lastActive = now;
    if (child.limits.admit('request', 0, this.activeChildren(session, now), now)) {
      remember(child.admitted, id);
      return true;
    }
    remember(child.refused, id);
    // Its ExtraInfo events held on the tab's session go with it.
    session.heldExtra.delete(id);
    session.childRefused.set(id, child);
    if (session.childRefused.size > KEPT_CHILD_REQUESTS) session.childRefused.delete(session.childRefused.keys().next().value);
    child.refusedPending.set(id, { params, t: now });
    if (child.refusedPending.size > MAX_REFUSED_PENDING) child.refusedPending.delete(child.refusedPending.keys().next().value);
    this.childOverLimit(session, child, 'request');
    return false;
  }

  /** A child's event left out for `reason`: counted, and said once for the child. */
  childLeftOut(session, child, reason) {
    session.childDropped += 1;
    if (child.said.has(reason)) return;
    child.said.add(reason);
    this.notRecorded(session, child, reason);
  }

  /**
   * A child's event of `stream` left out past its budget. One that stays
   * over it HOT_SECONDS running is stopped at the source: Chrome hands the
   * extension every event before it can be left out, which under a busy
   * CPU held up the page's own by many seconds. A console that stays over
   * has its Runtime and Log domains turned off; requests that stay over
   * have the child let go of whole.
   * @param {'console' | 'request'} stream
   */
  childOverLimit(session, child, stream) {
    this.childLeftOut(session, child, THROTTLED);
    this.stopIfHot(session, child, stream);
  }

  /**
   * `carrier`'s Log is off, for `cause` (see copiesOffReason): Chrome's
   * copies of its workers' console no longer come. Each worker of it is
   * told so (see tellCopiesOff), and the lines of all of them waiting for
   * their copies are given up. A worker it starts later is told as it is
   * followed (see onChildAttached).
   * @param {'flooded' | 'quieted'} cause
   */
  copiesOff(session, carrier, cause) {
    carrier.copiesOff ??= cause;
    for (const worker of session.children.values()) {
      if (worker.parent !== carrier.sessionId || worker.type !== 'worker') continue;
      worker.copies.forgetLines();
      this.tellCopiesOff(session, worker, carrier);
    }
  }

  /**
   * Says of `worker` that its copies in `carrier`'s Log no longer come: of
   * one recorded only from them, that none of its console is recorded from
   * then on; of one recorded from its own session, that its lines left out
   * by its budget are lost.
   */
  tellCopiesOff(session, worker, carrier, late = false) {
    const state = worker.console === true || worker.console === 'pending' ? 'own' : worker.console === 'off' ? 'quieted' : 'copies';
    this.childLeftOut(session, worker, copiesOffReason(carrier, carrier.copiesOff, state, late));
  }

  /** Stops `child`'s `stream` at the source once it has stayed over its budget (see childOverLimit). */
  stopIfHot(session, child, stream) {
    if (!child.limits.isHot(stream)) return;
    if (stream === 'console' && child.console !== 'off') {
      child.console = 'off';
      for (const domain of ['Runtime', 'Log']) chrome.debugger.sendCommand(child.debuggee, `${domain}.disable`).catch(() => {});
      // It stays off: turning it on again makes Chrome send its whole
      // console again, thousands of old lines, which held up the page's own.
      const carrier = child.parent === null ? null : session.children.get(child.parent);
      this.childLeftOut(session, child, child.type === 'iframe' ? QUIETED_FRAME : carrier?.copiesOff ? QUIETED_NO_COPIES : QUIETED);
      // Its Log is off too: copies of its own workers' console no longer come.
      this.copiesOff(session, child, 'quieted');
    } else if (
      stream === 'request' &&
      session.children.get(child.sessionId) === child &&
      // The page's own worker is part of the page: never let go of.
      !(child.type === 'worker' && child.tag.origin !== undefined && child.tag.origin === session.topOrigin)
    ) {
      const through = child.parent === null ? session.target : { tabId: session.target.tabId, sessionId: child.parent };
      this.onChildDetached(session, child.sessionId);
      this.childLeftOut(session, child, LET_GO_HOT);
      chrome.debugger.sendCommand(through, 'Target.detachFromTarget', { sessionId: child.sessionId }).catch(() => {});
    }
  }

  /**
   * An ExtraInfo event on the tab's session: Chrome sends a worker's there.
   * Returns whether it was taken care of here: one of a child's request is
   * sent tagged, or left out with its request; one of a request not seen
   * start yet is held until it starts (see holdExtra); one of the page's own
   * is left to the caller.
   */
  routeExtraInfo(session, method, params) {
    const id = params?.requestId;
    if (typeof id !== 'string' || !session.childrenFollowed || (session.children.size === 0 && session.heldExtra.size === 0)) return false;
    if (session.childRefused.has(id)) return true;
    const owner = session.childRequests.get(id);
    if (owner) {
      this.post(session, messages.cdp(session.id, Date.now(), method, tagged(params, owner)));
      return true;
    }
    if (session.bodies.follows(id)) return false;
    this.holdExtra(session, method, params);
    return true;
  }

  /**
   * Holds an ExtraInfo event of a request not seen start, EXTRA_HOLD_MS at
   * most: once the request starts, it goes with it (see releaseExtra); one
   * whose request never shows is sent as the page's, as before.
   */
  holdExtra(session, method, params) {
    const id = params.requestId;
    const held = session.heldExtra.get(id) ?? [];
    held.push({ method, params, t: Date.now() });
    session.heldExtra.set(id, held);
    if (session.heldExtra.size > MAX_HELD_EXTRA) this.releaseExtra(session, session.heldExtra.keys().next().value, null);
    this.sweepHeldExtra(session);
  }

  /** Sends, as the page's, the ExtraInfo events held EXTRA_HOLD_MS, once that long has passed. */
  sweepHeldExtra(session) {
    if (session.heldExtraTimer !== null || session.heldExtra.size === 0) return;
    session.heldExtraTimer = setTimeout(() => {
      session.heldExtraTimer = null;
      if (!this.isCurrent(session)) return;
      const old = Date.now() - EXTRA_HOLD_MS;
      for (const [id, events] of [...session.heldExtra]) {
        if (events[0].t <= old) this.releaseExtra(session, id, null);
      }
      this.sweepHeldExtra(session);
    }, EXTRA_HOLD_MS);
  }

  /**
   * Sends the ExtraInfo events held for request `id` (every request when
   * null): as `child`'s, as the page's when null, or not at all when the
   * child left the request out.
   */
  releaseExtra(session, id, child) {
    if (session.heldExtra.size === 0) return;
    const ids = id === null ? [...session.heldExtra.keys()] : [id];
    for (const each of ids) {
      const events = session.heldExtra.get(each);
      if (!events) continue;
      session.heldExtra.delete(each);
      const owner = child ?? null;
      if (owner?.refused.has(each)) continue;
      for (const event of events) {
        this.post(session, messages.cdp(session.id, event.t, event.method, owner ? tagged(event.params, owner) : event.params));
      }
    }
  }

  /** Stops following the tab's frames and workers as its recording stops: no new ones, and those attached are let go. */
  stopFollowingChildren(session) {
    if (session.debugger !== 'attached' || !this.childSessions) return;
    for (const debuggee of [session.target, ...[...session.children.values()].map((child) => child.debuggee)]) {
      chrome.debugger.sendCommand(debuggee, 'Target.setAutoAttach', AUTO_ATTACH_OFF).catch(() => {});
    }
  }

  /** Notes which child a request came from, and tells the Settler of it. */
  noteChildRequest(session, child, method, params) {
    const id = params?.requestId;
    if (typeof id !== 'string') return;
    if (!session.childRequests.has(id)) {
      session.childRequests.set(id, child);
      if (session.childRequests.size > KEPT_CHILD_REQUESTS) session.childRequests.delete(session.childRequests.keys().next().value);
    }
    if (method === 'Network.requestWillBeSent') {
      if (child.open.size < KEPT_CHILD_REQUESTS) child.open.add(id);
      const foreign = child.type !== 'worker' || child.tag.origin === undefined || child.tag.origin !== session.topOrigin;
      session.settler.requestStarted(id, { type: params.type, document: false, foreign });
    } else if (method === 'Network.loadingFinished' || method === 'Network.loadingFailed') {
      child.open.delete(id);
      session.settler.requestEnded(id);
    }
  }

  /** Why a start that was ended by something else failed: the host left, or a stop or the tab did it. */
  endedEarly(session) {
    return this.hostKnows(session) ? ENDED_EARLY : HOST_GONE;
  }

  /** Undoes a start that will not answer with a session-start. */
  giveUp(session) {
    session.abandoned = true;
    if (!this.isCurrent(session)) return;
    this.sessions.delete(session.target.tabId);
    this.syncPosts();
    detachQuietly(session.target);
  }

  /**
   * Stops every recording, and every start that has not answered yet.
   * `details`, the title and description given at the stop (the popup's, or
   * the host's `stop`), are told the host for each session before its end.
   * @param {string} [reason]
   * @param {{title?: string, description?: string}} [details]
   */
  async stopAll(reason = 'stopped', details = undefined) {
    this.stops += 1;
    const starts = [...this.starting.values()];
    for (const { session } of starts) session.abandoned = true;
    for (const session of this.sessions.values()) if (!session.stopping) session.details = details ?? null;
    await Promise.all([...this.sessions.values()].map((session) => this.finish(session, reason)));
    await Promise.allSettled(starts.map(({ promise }) => promise));
  }

  /**
   * Takes the last screenshot, ends the session with the host and detaches.
   * Called again while it runs, it gives the same promise: a first tab's
   * end waits for its followed tabs' (see end).
   */
  finish(session, reason) {
    if (session.finishing) return session.finishing;
    if (session.stopping || !this.isCurrent(session)) return Promise.resolve();
    session.finishing = this.finishNow(session, reason);
    return session.finishing;
  }

  async finishNow(session, reason) {
    session.stopping = true;
    this.stopFollowingChildren(session);
    this.releaseExtra(session, null, null);
    if (session.notRecordedSuppressed > 0) {
      const n = session.notRecordedSuppressed;
      session.notRecordedSuppressed = 0;
      this.post(
        session,
        messages.cdp(session.id, Date.now(), 'Target.notRecorded', {
          reason: `${n} more ${n === 1 ? 'notice' : 'notices'} of frames and workers not recorded in full were left out, past ${MAX_NOT_RECORDED}`,
        }),
      );
    }
    this.flushNavigation(session);
    this.cancelTimers(session);
    if (session.announced) {
      // Typing, replay events, console calls and response bodies not
      // reported yet are reported now, while the session takes them.
      // The disarm answers once the listener's last steps have arrived.
      const disarmed = this.disarmPage(session);
      await Promise.all([
        disarmed,
        this.disarmPageConsole(session),
        session.bodies.drain(this.timeouts.bodyDrain),
        session.childBodies.drain(this.timeouts.bodyDrain),
        // Console calls whose objects are being read wait for them, as long as a read may take.
        capped(Promise.all([session.consoleSent, session.childConsole.consoleSent]), Math.max(this.timeouts.bodyDrain, EXPAND_TOTAL_MS + 250)),
        capped(this.noteSharedTargets(session), SHARED_WORKERS_END_MS),
      ]);
      await this.screenshot(session, 'end');
    }
    // The tab may have closed meanwhile, which ended the session already;
    // the tab may even be recorded again by now, so leave its debugger be.
    if (!this.isCurrent(session)) return;
    // What was left out of the sockets still open, the stop's wait included.
    for (const [method, params] of session.sockets.leftOut()) this.post(session, messages.cdp(session.id, Date.now(), method, params));
    // The screencast needs the debugger until the video has ended.
    const { tabId } = session.target;
    const closing = this.end(session, reason).then(() => detachQuietly(session.target));
    this.closing.set(tabId, closing);
    try {
      await closing;
    } finally {
      if (this.closing.get(tabId) === closing) this.closing.delete(tabId);
    }
  }

  /**
   * Drops every session without telling the host, because the host is gone:
   * it has saved what it had, and whatever is recorded now could not be saved.
   */
  abortAll(reason) {
    for (const session of [...this.sessions.values()]) this.abort(session, reason);
  }

  abort(session, reason) {
    if (!this.isCurrent(session)) return;
    this.cancelTimers(session);
    this.sessions.delete(session.target.tabId);
    this.syncPosts();
    // A start that never began is answered with an error instead.
    if (session.announced) this.notice = `The last recording ended because ${reason}.`;
    this.video.discard(session.id);
    this.disarmPage(session);
    this.stopWithoutDebugger(session);
    detachQuietly(session.target);
  }

  /** A note, once a recording, with a screenshot of the tab in front of it. */
  mark(text) {
    for (const session of this.sessions.values()) {
      if (session.stopping || session.followed) continue;
      this.post(session, messages.mark(session.id, Date.now(), text));
      const front = session.recording?.tabs.get(session.recording.front);
      this.screenshot(front && !front.stopping ? front : session, 'note');
    }
  }

  /**
   * A click, input or submit reported by content/steps.js. Taken while the
   * session stops too, for the typing its listener reports when disarmed.
   */
  onStep(tabId, step) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    // Page changes come as `page` reports, and only onPage makes them steps.
    if (step?.kind === 'navigate') return;
    const message = messages.step(session.id, step);
    if (!message || !this.post(session, message)) return;
    session.navigations?.userStep(message);
    // The end screenshot is the last one.
    if (session.stopping) return;
    // A hidden tab's video asks for frames often again, to film what the step does.
    this.video.activity(session.id);
    // Typing reported as its page was left (`leaving`, at pagehide): the
    // next page has replaced it, or is about to, so a screenshot would show
    // that page under this step. It is skipped, saying so, and a step still
    // waiting for its own (a click on a link) goes on waiting.
    if (step?.leaving === true) {
      this.post(session, messages.shotSkipped(session.id, Date.now(), `after ${message.kind}`, PAGE_LEFT));
      return;
    }
    // Before the request the step may make, so a new page is told from a frame's.
    if (session.topFrame === null && !session.debuggerFree) this.findTopFrame(session);
    session.settler.step({ t: message.t, kind: message.kind });
  }

  /** Has new documents heard from their start while any tab is recorded. */
  syncPosts() {
    this.posts.set(this.sessions.size > 0);
  }

  /** A change of the posts listener Chrome refused: said on the console, and in each recording it costs. */
  postsFailed(error, wanted) {
    console.warn('stepcast: could not change the listener for posted messages', error);
    if (!wanted) return;
    for (const session of this.sessions.values()) {
      if (session.postsWarned) continue;
      session.postsWarned = true;
      const [method, params] = postsMissedEvent(error);
      const message = messages.cdp(session.id, Date.now(), method, params);
      if (session.announced) this.post(session, message);
      else session.notRecordedWaiting.push(message);
    }
  }

  /**
   * A log or event of the page's own (see src/custom-log.js), reported by
   * content/steps.js in the top document (`frameId` 0) or a frame inside it.
   */
  onCustom(tabId, report, { frameId = 0, origin = '' } = {}) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    const entry = customEvent(report, frameId === 0 ? null : origin);
    if (!entry) return;
    session.custom ??= new CustomBudget();
    const admitted = session.custom.admit(frameId);
    if (!admitted) return;
    const [method, params, t] = admitted === true ? entry : admitted;
    this.post(session, messages.cdp(session.id, t ?? Date.now(), method, params));
  }

  /**
   * A page change content/steps.js in the top document of `tabId` reported
   * (see src/navigation.js). One that is a step of its own waits for its
   * screenshot as a step does, and is sent when it is taken.
   */
  onPage(tabId, report) {
    const session = this.sessions.get(tabId);
    if (!session?.announced || session.stopping || !session.navigations) return;
    const step = session.navigations.page(report, session.settler.waitingStep);
    if (!step) return;
    // A hidden tab's video asks for frames often again, to film the new page come in.
    this.video.activity(session.id);
    // As in onStep, so a redirect still to come is told from a frame's request.
    if (session.topFrame === null && !session.debuggerFree) this.findTopFrame(session);
    session.settler.step(step);
  }

  /** A document committed in a tab (chrome.webNavigation): how it came, for the page-change step of a recorded tab's page. */
  onCommitted(details) {
    if (details?.frameId !== 0) return;
    this.sessions.get(details.tabId)?.navigations?.committed(details);
  }

  /** Sends the page-change step `step` (see onPage), once, with how it came when Chrome said. */
  postNavigation(session, step) {
    if (step.sent) return;
    step.sent = true;
    const { url, navigation } = step.page;
    const source = session.navigations?.sourceFor(step) ?? null;
    const message = messages.step(session.id, { kind: 'navigate', url, t: step.t, navigation, source });
    if (message) this.post(session, message);
  }

  /**
   * Sends the page-change step still waiting for its screenshot, as the
   * recording ends: the wait is dropped, and the last screenshot shows where
   * it led.
   */
  flushNavigation(session) {
    const step = session.settler.waitingStep;
    if (step?.kind === 'navigate' && session.announced && this.hostKnows(session)) this.postNavigation(session, step);
  }

  /** What content/settle.js in the top frame of `tabId` said about the page, for watch `watch`. */
  onPageSettle(tabId, watch, state) {
    const session = this.sessions.get(tabId);
    if (!session || session.stopping || !PAGE_STATES.has(state)) return;
    session.settler.pageState(watch, state);
  }

  onDebuggerEvent(source, method, params) {
    const session = this.sessions.get(source.tabId);
    if (!session) {
      // A child Chrome attached as the recording ended, held at its start: let go on.
      if (method === 'Target.attachedToTarget' && params?.waitingForDebugger === true && typeof params.sessionId === 'string') {
        chrome.debugger.sendCommand({ tabId: source.tabId, sessionId: params.sessionId }, 'Runtime.runIfWaitingForDebugger').catch(() => {});
      }
      return;
    }
    // The tab's frames on other sites and its workers (see onChildAttached),
    // told of by the session they were attached through.
    if (method === 'Target.attachedToTarget') {
      this.onChildAttached(session, source.sessionId ?? null, params);
      return;
    }
    if (method === 'Target.detachedFromTarget') {
      this.onChildDetached(session, params?.sessionId);
      return;
    }
    if (method === 'Target.targetInfoChanged') {
      this.onChildChanged(session, params?.targetInfo);
      return;
    }
    if (typeof source.sessionId === 'string') {
      this.onChildEvent(session, source.sessionId, method, params);
      return;
    }
    if (method === 'Page.screencastFrame') {
      this.video.onScreencastFrame(session.id, params);
      return;
    }
    // While the debugger is attached again, chrome.webRequest and the page
    // script still record, until its domains are enabled.
    if (session.debugger === 'attaching' && session.announced) return;
    // An event stepcast makes up itself (see src/response-bodies.js), never Chrome's.
    if (method === 'Network.responseBody') return;
    if (method.startsWith('Network.') && this.isNoise(session, method, params)) return;
    // Counted for the decoded size of the request's body, not recorded: one
    // per chunk of every response.
    if (method === 'Network.dataReceived') {
      session.bodies.dataReceived(params);
      return;
    }
    // Chrome sends a worker's ExtraInfo events on the tab's session.
    if (EXTRA_INFO.has(method) && this.routeExtraInfo(session, method, params)) return;
    if (
      method === 'Network.requestWillBeSent' ||
      method === 'Network.responseReceived' ||
      method === 'Network.loadingFinished' ||
      method === 'Network.loadingFailed'
    ) {
      this.noteResponse(session, method, params);
    }
    const newDocument = method === 'Page.frameNavigated' && !params?.frame?.parentId;
    // A new top document on its way, which the tab's page change tells of
    // if the debugger is cut off before it arrives (see goWithoutDebugger).
    if (method === 'Network.requestWillBeSent' && params?.type === 'Document' && params.frameId != null && params.frameId === session.topFrame) {
      session.documentRequested = typeof params.request?.url === 'string' ? { id: params.requestId, url: params.request.url } : null;
    } else if (
      newDocument ||
      // One that ended without replacing the page: a download, a 204.
      ((method === 'Network.loadingFinished' || method === 'Network.loadingFailed') && params?.requestId === session.documentRequested?.id)
    ) {
      session.documentRequested = null;
    }
    this.trackForSettling(session, method, params, newDocument);
    if (newDocument) {
      session.document += 1;
      // A hidden tab's video asks for frames often again, to film the new page come in.
      this.video.activity(session.id);
      // A new top document replaced the step listener and the replay
      // recorder. Injection waits for the document to be idle, so
      // frameNavigated is early enough; the step's screenshot can watch the
      // document from then on, unless a later document replaced it
      // meanwhile (a redirect), which is watched once its own injection is
      // done.
      const injectedInto = session.document;
      this.injectStepListener(session).then(() => {
        if (session.document === injectedInto) session.settler.documentReady();
      });
      this.injectReplayRecorder(session);
    } else if (method === 'Page.loadEventFired') {
      this.injectStepListener(session);
      this.injectReplayRecorder(session);
      this.noteEnvironment(session, 'change');
      this.noteSharedTargets(session);
    } else if (method === 'Page.frameNavigated') {
      this.injectSoon(session);
    }
    if (CONSOLE_EVENTS.has(method)) {
      // Chrome copies a dedicated worker's console into its page's Log, as
      // text: kept only where the worker's own console is not recorded (see
      // keepsCopy).
      if (isWorkerCopy(method, params) && (session.stopping || !this.keepsCopy(session, params.entry, Date.now()))) return;
      this.postConsole(session, Date.now(), method, params);
    } else if (method.startsWith('Network.webSocket') && RECORDED_EVENTS.has(method)) {
      this.postSocket(session, method, params, Date.now());
    } else if (RECORDED_EVENTS.has(method)) {
      const t = Date.now();
      this.post(session, messages.cdp(session.id, t, method, this.withBodySize(session, method, params)));
      this.followBody(session, method, params, t);
      // Its ExtraInfo events that came first, held until it started.
      if (method === 'Network.requestWillBeSent') this.releaseExtra(session, params?.requestId, null);
    }
  }

  /**
   * Sends a console message the debugger sent at `t`, after those before it;
   * one of the child session `child` is tagged with its frame or worker.
   * A console call whose objects' previews overflow is sent once their
   * properties have been asked for (src/console-objects.js), unless the
   * recording stops or too many are asked for already.
   */
  postConsole(session, t, method, params, child = null) {
    const send = (sent) => {
      if (this.isCurrent(session)) this.post(session, messages.cdp(session.id, t, method, child ? tagged(sent, child) : sent));
    };
    // The children's messages wait in an order of their own, with a smaller
    // budget of objects asked for, so they never hold up the page's.
    const lane = child ? session.childConsole : session;
    const canAsk = method === 'Runtime.consoleAPICalled' && !session.stopping && session.debugger === 'attached';
    const indices = canAsk && lane.expanding < (child ? MAX_CHILD_EXPANDING : MAX_EXPANDING) ? expandable(params) : [];
    if (indices.length === 0 && lane.consoleWaiting === 0) {
      send(params);
      return;
    }
    const ready =
      indices.length === 0 ? Promise.resolve(params) : this.expandConsole(session, params, indices, child?.debuggee ?? session.target, lane);
    lane.consoleWaiting += 1;
    lane.consoleSent = lane.consoleSent
      .then(() => ready)
      .then(send, () => send(params))
      .finally(() => {
        lane.consoleWaiting -= 1;
      });
  }

  /**
   * `params` with the previews of the arguments at `indices` made fuller
   * from the debugger session `debuggee` they were logged in; as they are
   * where it does not answer.
   */
  async expandConsole(session, params, indices, debuggee = session.target, lane = session) {
    lane.expanding += indices.length;
    const ask = (objectId) =>
      withTimeout(
        chrome.debugger.sendCommand(debuggee, 'Runtime.getProperties', { objectId, ownProperties: true, generatePreview: true }),
        this.timeouts.expand,
        'asking for the properties timed out',
      ).catch(() => null);
    // One budget of calls for the whole console call; what is read by the
    // time it runs out is kept.
    const budget = { calls: MAX_CALLS, stopped: false };
    const args = [...params.args];
    let timer;
    try {
      await Promise.race([
        expandInto(ask, args, indices, budget),
        new Promise((resolve) => {
          timer = setTimeout(resolve, EXPAND_TOTAL_MS);
        }),
      ]);
    } catch {
      // A failed read leaves the previews Chrome gave.
    } finally {
      clearTimeout(timer);
      budget.stopped = true;
      lane.expanding -= indices.length;
    }
    return { ...params, args };
  }

  /** A Network.loadingFinished with the decoded size of its body, when its dataReceived events said it; other events as they are. */
  withBodySize(session, method, params, bodies = session.bodies) {
    if (method !== 'Network.loadingFinished') return params;
    const decoded = bodies.decodedLength(params?.requestId);
    return decoded === null ? params : { ...params, decodedBodyLength: decoded };
  }

  /** Tells the session's ResponseBodies of a request's progress; one that ended has its body read, after its end was sent. */
  followBody(session, method, params, t, bodies = session.bodies) {
    switch (method) {
      case 'Network.requestWillBeSent':
        bodies.requestWillBeSent(params);
        break;
      case 'Network.responseReceived':
        bodies.responseReceived(params);
        break;
      case 'Network.loadingFinished':
        bodies.loadingFinished(params, t);
        break;
      case 'Network.loadingFailed':
        bodies.loadingFailed(params);
        break;
    }
  }

  /**
   * Whether a network event the debugger sent is noise (see isNoiseEvent),
   * left out with the other events of its request.
   */
  isNoise(session, method, params) {
    const id = params?.requestId;
    if (typeof id !== 'string') return false;
    if (method === 'Network.requestWillBeSent' && isNoiseEvent(params)) {
      // A redirect to noise (an ad blocker's stand-in script): the hop
      // before it, already recorded, ends with its redirect.
      if (params.redirectResponse && !session.noise.has(id)) this.endRedirectedHop(session, id, params.redirectResponse);
      if (session.noise.size < MAX_NOISE_IDS) session.noise.add(id);
      return true;
    }
    // An ExtraInfo event can come before its request's requestWillBeSent: it
    // is dropped only once the request is known to be noise.
    if (!session.noise.has(id)) return false;
    if (method === 'Network.loadingFinished' || method === 'Network.loadingFailed') session.noise.delete(id);
    return true;
  }

  /** Ends a recorded request at its `redirect` to noise, as its next hop is left out. */
  endRedirectedHop(session, id, redirect) {
    session.settler.requestEnded(id);
    this.bodiesFor(session, id).loadingFailed({ requestId: id });
    const now = Date.now();
    // A child's request says which child, as its other events do.
    const child = session.childRequests.get(id);
    const as = (params) => (child ? tagged(params, child) : params);
    this.post(session, messages.cdp(session.id, now, 'Network.responseReceived', as({ requestId: id, response: redirect })));
    this.post(session, messages.cdp(session.id, now, 'Network.loadingFinished', as({ requestId: id })));
  }

  /**
   * Tells the session's Settler of a request chrome.webRequest saw start,
   * for the frame `frame` says, as trackForSettling does for the debugger's.
   */
  requestForSettling(session, params, { top, document, frameOrigin }) {
    const from = origin(frameOrigin);
    const foreign = !top && session.topOrigin !== null && from !== null && from !== session.topOrigin;
    session.settler.requestStarted(params.requestId, { type: params.type, document, foreign });
  }

  /** Tells the session's Settler of the requests and top-level documents it waits for. */
  trackForSettling(session, method, params, newDocument) {
    const { settler } = session;
    switch (method) {
      case 'Network.requestWillBeSent': {
        const top = params?.frameId != null && params.frameId === session.topFrame;
        // A frame's requests are for its document, documentURL, and so is a
        // frame's own document request. A frame with no origin of its own
        // (about:blank, srcdoc: an editor's frame) shares the page's.
        const frameOrigin = origin(params?.documentURL);
        const foreign = !top && session.topOrigin !== null && frameOrigin !== null && frameOrigin !== session.topOrigin;
        settler.requestStarted(params?.requestId, { type: params?.type, document: top && params.type === 'Document', foreign });
        break;
      }
      case 'Network.loadingFinished':
      case 'Network.loadingFailed':
        settler.requestEnded(params?.requestId);
        break;
      case 'Page.frameNavigated':
        if (newDocument) {
          session.topFrame = params.frame?.id ?? session.topFrame;
          session.topOrigin = origin(params.frame?.url);
          // The page that stood in since a cut-off has come, whoever told of it.
          settler.requestEnded(DOCUMENT_ON_ITS_WAY);
          settler.documentChanged();
        }
        break;
    }
  }

  /**
   * Chrome detached the debugger: the person cancelled the debugging banner,
   * which ends the recording, or the tab closed, or Chrome cut it off with
   * the tab still open, and the recording goes on without it.
   */
  onDetach(source, reason) {
    // A child session's end, should Chrome say it here too: the tab's debugger stays.
    if (typeof source.sessionId === 'string') {
      const session = this.sessions.get(source.tabId);
      if (session) this.onChildDetached(session, source.sessionId);
      return;
    }
    noteAttached(source.tabId, false);
    const session = this.sessions.get(source.tabId);
    if (!session) return;
    this.forgetChildren(session);
    if (session.debugger === 'detached') {
      // Already without it (the command's error came first): still noted.
      this.keepNoted(session);
      return;
    }
    const was = session.debugger;
    session.debugger = 'detached';
    session.detachReason = reason;
    if (reason === 'canceled_by_user') {
      if (session.announced && !session.stopping && !session.followed) this.notice = `The last recording ended because ${DETACH_REASONS[reason]}.`;
      this.end(session, reason);
      return;
    }
    // A start still under way sees it, and goes on without the debugger.
    if (!session.announced) return;
    // Cut off again while it was attached again: still without it.
    if (was === 'attaching') {
      this.keepNoted(session);
      return;
    }
    this.debuggerLost(session, reason);
  }

  /** The debugger of a recorded tab is gone for `reason`, other than the banner cancelled. */
  async debuggerLost(session, reason) {
    const t = Date.now();
    const open = await tabExists(session.target.tabId);
    if (!this.isCurrent(session)) return;
    if (!open) {
      this.onTabRemoved(session.target.tabId);
      return;
    }
    this.video.debuggerLost(session.id, SCREENCAST_LOST);
    // Nor will their bodies be read.
    session.bodies.reset();
    session.childBodies.reset();
    // The ends of the requests the debugger saw start will not come. A new
    // page on its way still holds a step's screenshot, until the tab says it
    // arrived (or the wait's cap).
    // It stands in before the others go, so the wait never finds nothing holding it meanwhile.
    if (session.documentRequested) session.settler.requestStarted(DOCUMENT_ON_ITS_WAY, { type: 'Document', document: true });
    session.settler.forgetRequests(DOCUMENT_ON_ITS_WAY);
    // A stop under way ends it; its last screenshot is taken without the
    // debugger, which the host is told.
    if (session.stopping) {
      this.post(session, messages.captureMode(session.id, t, 'no-debugger', detachReason(reason)));
      return;
    }
    this.goWithoutDebugger(session, detachReason(reason), t);
    this.armPageConsole(session);
    this.scheduleReattach(session, this.timeouts.reattach);
  }

  /** The tab of a recording closed. */
  onTabRemoved(tabId) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    // A followed tab that closes leaves the recording, which goes on.
    if (session.announced && !session.stopping && !session.followed) this.notice = `The last recording ended because ${DETACH_REASONS.target_closed}.`;
    this.end(session, 'target_closed');
  }

  /**
   * A recorded tab changed (chrome.tabs.onUpdated). With the debugger, its
   * events say all this; without it, this is how a new page is known: its
   * address is recorded as a page change, and once it has loaded the page
   * scripts are injected into it and the debugger is tried again.
   */
  onTabUpdated(tabId, change, tab) {
    const session = this.sessions.get(tabId);
    // A followed tab's title, which its tab-close says: it joined before it had one.
    if (session?.followed && typeof change.title === 'string') session.title = change.title;
    if (!session?.announced || session.stopping || !session.debuggerFree) return;
    const network = session.network;
    // Chrome names the address only when it changes: a reload, or a form
    // posted back to its own address, is a page that is loading at the
    // tab's address, and a new page if its document was requested.
    // At 'complete' too, in case its request came after the 'loading'.
    const url = change.url ?? (change.status === 'loading' || change.status === 'complete' ? tab?.url : undefined);
    let newDocument = false;
    if (typeof url === 'string') {
      newDocument = network?.takeDocument(url) === true;
      if (change.url !== undefined || newDocument) this.postPageChange(session, url, newDocument);
    }
    // The injection waits for the new document to be idle; once it has
    // loaded, it goes in again, in case the first went to the old one. A
    // step's screenshot can watch the page once it is in (see onDebuggerEvent).
    if (newDocument || change.status === 'loading' || change.status === 'complete') {
      const injectedInto = session.document;
      this.injectStepListener(session).then(() => {
        if (session.document === injectedInto) session.settler.documentReady();
      });
      this.injectReplayRecorder(session);
    }
    if (change.status === 'complete') {
      this.noteEnvironment(session, 'change');
      this.noteSharedTargets(session);
      this.scheduleReattach(session, 0);
    }
  }

  /**
   * A page change of a tab recorded without the debugger, as the debugger
   * reports it: a new document (Page.frameNavigated) or a change of address
   * within the document (Page.navigatedWithinDocument), both of the top frame.
   */
  postPageChange(session, url, newDocument) {
    // The debugger's own ID for the top frame, so the report can tell its
    // page changes from those of frames inside it, before and after the
    // debugger is back. Left out when unknown, rather than made up.
    const frameId = session.topFrame ?? undefined;
    if (newDocument) {
      const params = { frame: { id: frameId, url } };
      this.trackForSettling(session, 'Page.frameNavigated', params, true);
      session.document += 1;
      this.post(session, messages.cdp(session.id, Date.now(), 'Page.frameNavigated', params));
    } else {
      this.post(session, messages.cdp(session.id, Date.now(), 'Page.navigatedWithinDocument', { frameId, url }));
    }
  }

  /**
   * From `t` on, `session` is recorded without the debugger, because of
   * `reason`: the host is told, and the APIs that need no debugger begin.
   */
  goWithoutDebugger(session, reason, t = Date.now()) {
    if (!this.isCurrent(session)) return;
    this.post(session, messages.captureMode(session.id, t, 'no-debugger', reason));
    // The post finds out when the host is gone, which ends the session.
    if (!this.isCurrent(session)) return;
    // The requests feed the step screenshots' wait for the page to settle, as the debugger's do.
    const emit = (method, params, frame) => {
      if (frame) this.requestForSettling(session, params, frame);
      else this.trackForSettling(session, method, params, false);
      this.post(session, messages.cdp(session.id, Date.now(), method, params));
    };
    // A followed tab's early log is its log: it listens already, to every tab's (see listenEarly).
    const early = session.early?.log ?? null;
    if (early && session.network === early) this.takeOverEarly(session, emit);
    session.network ??= this.takeOverEarly(session, emit) ?? new NetworkLog(session.target.tabId, emit);
    session.network.start(session.network === early ? { listen: false } : undefined);
    // The load the debugger saw start (often the one that brought the other
    // extension's frame) is a new page when the tab says it arrived.
    session.network.documentRequested(session.documentRequested?.url);
    session.documentRequested = null;
    this.keepNoted(session);
    if (session.topFrame === null) {
      topFrameIdOf(session.target.tabId).then((id) => {
        session.topFrame ??= id;
      });
    }
    // The page's origin, so requests of frames from other origins are not waited for.
    if (session.topOrigin === null) {
      chrome.tabs.get(session.target.tabId).then(
        (tab) => {
          session.topOrigin ??= origin(tab.url);
        },
        () => {},
      );
    }
  }

  /**
   * Notes a tab recorded without the debugger as an attached tab is, so a
   * restarted worker stops its page scripts; a detach of the debugger
   * forgets the note, so it is made again.
   */
  keepNoted(session) {
    if (this.isCurrent(session) && session.network && session.debuggerFree) noteAttached(session.target.tabId, true);
  }

  /** The debugger is back on `session`: the APIs that stood in for it stop. */
  backToDebugger(session) {
    session.network?.stopNew();
    this.disarmPageConsole(session);
    this.post(session, messages.captureMode(session.id, Date.now(), 'debugger', REATTACHED));
  }

  /** Stops what records a tab without the debugger, at the end of its recording. */
  stopWithoutDebugger(session) {
    if (session.network && session.debuggerFree) noteAttached(session.target.tabId, false);
    session.network?.stop();
    session.network = null;
    this.disarmPageConsole(session);
  }

  /**
   * Injects the page console script into the tab, or arms it again, while
   * it is recorded without the debugger. Arming and disarming run one after
   * another, so a disarm always comes after the arm before it, and an arm
   * that a disarm overtook injects nothing more.
   */
  armPageConsole(session) {
    const allowed = () => this.isCurrent(session) && session.announced && !session.stopping && session.debuggerFree;
    if (!allowed()) return Promise.resolve();
    session.consoleArmed = true;
    const wanted = () => session.consoleArmed && allowed();
    return this.consoleStep(session, () => (wanted() ? armConsole(session.target.tabId, this.timeouts.script, wanted) : null));
  }

  /**
   * Stops the page console script, if it is in the tab. What it reports
   * while it stops (its last batch) is still taken.
   */
  disarmPageConsole(session) {
    if (!session.consoleArmed) return Promise.resolve();
    session.consoleArmed = false;
    session.consoleDraining += 1;
    return this.consoleStep(session, () => disarmConsole(session.target.tabId, this.timeouts.script)).finally(() => {
      // The relay's last batch is a message of its own, which can come just after.
      setTimeout(() => {
        session.consoleDraining -= 1;
      }, CONSOLE_DRAIN_MS);
    });
  }

  /** Runs `step` on the page console script of `session` after the steps before it; never rejects. */
  consoleStep(session, step) {
    session.consoleQueue = session.consoleQueue.then(step).catch(() => {});
    return session.consoleQueue;
  }

  /**
   * Console calls and errors content/console-relay.js reported from a tab
   * recorded without the debugger. Taken while the session stops too,
   * for those its disarm sends. Returns whether the tab is recorded that
   * way, so a relay that is not wanted stops.
   */
  onPageConsole(tabId, entries, dropped) {
    const session = this.sessions.get(tabId);
    // While it stops, what it sends comes from before (the page script stops first).
    const wanted = session?.consoleDraining > 0 || (session?.consoleArmed && session.debuggerFree);
    if (!session?.announced || !wanted) return false;
    const events = (Array.isArray(entries) ? entries.slice(0, MAX_ENTRIES) : []).map((entry) => consoleEvent(entry)).filter(Boolean);
    if (Number.isSafeInteger(dropped) && dropped > 0) events.push(droppedEvent(dropped));
    const now = Date.now();
    for (const [method, params, at] of events) {
      if (!this.post(session, messages.cdp(session.id, at ?? now, method, params))) break;
    }
    return true;
  }

  /** Tries to attach the debugger again after `delay` ms, unless Chrome let it through REATTACH_LIMIT times already. */
  scheduleReattach(session, delay) {
    // Not before the recording went on without it (debuggerLost is still checking the tab).
    if (!session.network) return;
    if (session.reattaches >= REATTACH_LIMIT || session.pendingReattach !== null || session.debugger !== 'detached') return;
    session.pendingReattach = setTimeout(() => {
      session.pendingReattach = null;
      this.reattach(session);
    }, delay);
  }

  /**
   * Attaches the debugger to a tab recorded without it again, and records
   * through it once its domains are enabled. If Chrome refuses, cuts it off
   * meanwhile, or the recording stops, the tab stays as it was. An attach
   * Chrome lets through counts towards REATTACH_LIMIT, even one that came
   * too late and is undone; a refused one does not. One attempt at a time:
   * a second call while one is under way gets that one's promise.
   */
  reattach(session) {
    if (session.reattaching) return session.reattaching;
    const attempt = this.reattachNow(session);
    session.reattaching = attempt;
    attempt.finally(() => {
      if (session.reattaching === attempt) session.reattaching = null;
    });
    return attempt;
  }

  async reattachNow(session) {
    const { tabId } = session.target;
    if (!this.isCurrent(session) || session.stopping || session.debugger !== 'detached' || this.lingering.has(tabId)) return;
    if (session.reattaches >= REATTACH_LIMIT) return;
    session.debugger = 'attaching';
    // The children of the last attach went with it.
    this.forgetChildren(session);
    const stillWanted = () => this.isCurrent(session) && !session.stopping && session.debugger === 'attaching';
    let gaveUp = false;
    const attempt = (async () => {
      try {
        await chrome.debugger.attach(session.target, DEBUGGER_VERSION);
      } catch (error) {
        if (!ALREADY_ATTACHED.test(messages.errorText(error))) throw error;
        // Chrome can keep this extension's own client of an attach it cut
        // off as the other extension's frame came in, and then refuses
        // every attach as if another debugger held the tab, until the next
        // page. Letting that client go (a detach touches only this
        // extension's) and asking once more gets the debugger back.
        await detach(session.target).catch(() => {});
        await chrome.debugger.attach(session.target, DEBUGGER_VERSION);
      }
      session.reattaches += 1;
      noteAttached(tabId, true);
      if (gaveUp || !stillWanted()) {
        // The stop or the session's end has detached already, or will not.
        await detachQuietly(session.target);
        return false;
      }
      return true;
    })();
    // Like a start's attach, it keeps a new recording of the tab from
    // starting until it settles, so its late detach cannot end that one.
    const settled = attempt.then(
      () => {},
      () => {},
    );
    this.lingering.set(tabId, settled);
    settled.then(() => {
      if (this.lingering.get(tabId) === settled) this.lingering.delete(tabId);
    });
    let attached = false;
    try {
      attached = await withTimeout(attempt, this.timeouts.start, 'attaching again timed out');
    } catch {
      // Refused (the other extension's frame is still there) or too slow.
    }
    if (!attached) {
      gaveUp = true;
      if (session.debugger === 'attaching') session.debugger = 'detached';
      // A late attach is undone (detachQuietly forgets the note); still without the debugger.
      settled.then(() => this.keepNoted(session));
      return;
    }
    let enabled = false;
    try {
      for (const [domain, params] of DOMAINS) {
        await withTimeout(
          chrome.debugger.sendCommand(session.target, `${domain}.enable`, params),
          this.timeouts.start,
          'enabling timed out',
        );
        if (!stillWanted()) return;
      }
      await withTimeout(this.autoAttach(session), this.timeouts.start, 'enabling timed out');
      if (!stillWanted()) return;
      enabled = true;
    } catch {
      // Cut off again, or the page did not answer.
    }
    // Cut off again (onDetach), or the recording ended (its end detaches).
    if (!stillWanted()) return;
    if (!enabled) {
      // The page did not answer: still without the debugger, which is let go.
      session.debugger = 'detached';
      await detachQuietly(session.target);
      this.keepNoted(session);
      return;
    }
    session.debugger = 'attached';
    this.backToDebugger(session);
    // A screencast video paused when the debugger went goes on.
    this.video.debuggerBack(session.id);
  }

  /**
   * A batch of replay events from content/replay.js in `tabId`'s frame
   * `frameId`. Returns whether the tab is recorded and whether its replay
   * still is, for the page's answer.
   * @param {{segment?: unknown, seq?: unknown, events?: unknown, units?: unknown}} batch
   */
  onReplay(tabId, frameId, batch) {
    const session = this.sessions.get(tabId);
    if (!session) return { recording: false, replay: false };
    if (frameId !== 0 || session.replayFull) return { recording: true, replay: false };
    const message = messages.replay(session.id, batch);
    if (message) {
      message.events = this.fillAssets(session, message.events);
      const units = Number.isSafeInteger(batch.units) && batch.units > 0 ? batch.units : 0;
      session.replayUnits += units;
      if (session.replayUnits > REPLAY_BUDGET_UNITS) session.replayFull = true;
      else this.post(session, message);
    }
    return { recording: this.isCurrent(session) && !session.pageDisarmed, replay: !session.replayFull };
  }

  /**
   * `events` with each asset event's token replaced by the asset it stands
   * for, which is then forgotten; an asset event whose asset is not known
   * (sent already, or forgotten) is left out.
   */
  fillAssets(session, events) {
    if (!events.some((event) => event?.type === 5)) return events;
    return events.filter((event) => {
      const payload = event?.type === 5 && event.data?.tag === 'stepcast-asset' ? event.data.payload : null;
      if (!payload || payload.token === undefined) return true;
      const kept = session.assetBodies.get(payload.token);
      session.assetBodies.delete(payload.token);
      if (!kept) return false;
      event.data.payload = { url: payload.url, type: payload.type, ...kept.asset };
      return true;
    });
  }

  /**
   * Notes a response the page received that can be one of its assets, for
   * replayAsset: by the URL the page asked for, which is the one its DOM
   * names, and by the one a redirect ended at.
   */
  noteResponse(session, method, params) {
    const id = params?.requestId;
    if (typeof id !== 'string') return;
    if (method === 'Network.requestWillBeSent') {
      const url = params.request?.url;
      // A redirect sends the request again, under the same id.
      if (
        ASSET_RESPONSE_TYPES.has(params.type) &&
        typeof url === 'string' &&
        url.length <= MAX_ASSET_URL &&
        !session.responding.has(id)
      ) {
        session.responding.set(id, { urls: [url], size: 0, ok: false });
        if (session.responding.size > KEPT_RESPONSES) session.responding.delete(session.responding.keys().next().value);
      }
      return;
    }
    const pending = session.responding.get(id);
    if (method === 'Network.responseReceived') {
      const { url, status, headers } = params.response ?? {};
      if (!pending || !ASSET_RESPONSE_TYPES.has(params.type) || typeof url !== 'string') return;
      // A revalidated one (304) has its body from the cache.
      pending.ok = (status >= 200 && status < 300) || status === 304;
      if (!pending.urls.includes(url) && url.length <= MAX_ASSET_URL) pending.urls.push(url);
      const length = Number(headers?.['content-length'] ?? headers?.['Content-Length']);
      if (Number.isFinite(length) && length > 0) pending.size = length;
      return;
    }
    session.responding.delete(id);
    if (!pending?.ok || method === 'Network.loadingFailed') return;
    const size = Math.max(pending.size, Number(params.encodedDataLength) || 0);
    // A stylesheet's URLs are relative to where a redirect ended.
    const final = pending.urls.at(-1);
    for (const url of pending.urls) {
      session.responses.delete(url);
      session.responses.set(url, { id, size, url: final });
    }
    while (session.responses.size > KEPT_RESPONSES) session.responses.delete(session.responses.keys().next().value);
  }

  /**
   * An asset of the page for the replay, which content/replay-assets.js in
   * `tabId`'s frame `frameId` asked for: the body of a response the page
   * received while the debugger was attached (Network.getResponseBody,
   * which makes no request; see src/replay-assets.js). Nothing is ever
   * fetched, and what the page loaded before the debugger was attached is
   * not to be had. Answers `{off: true}` while the debugger is not attached
   * and `{full: true}` once the asset budget is nearly spent, so the page
   * stops asking. The page gets a token to put in its replay event in the
   * asset's place (see fillAssets), and a stylesheet's text, made absolute,
   * to look through; one read already comes back marked `again`, for the
   * fonts and images the next page finds in it, and is not sent again.
   * Null when the tab's replay is not recorded, the asset was read already,
   * would not fit, or cannot be read.
   * @param {{url?: unknown, kind?: unknown}} request
   */
  async replayAsset(tabId, frameId, request) {
    const session = this.sessions.get(tabId);
    const wanted = (s) => s && this.isCurrent(s) && !s.pageDisarmed && !s.replayFull;
    if (frameId !== 0 || !wanted(session)) return null;
    if (session.debugger !== 'attached') return { off: true };
    if (ASSET_BUDGET_UNITS - session.assetUnits < ASSET_BUDGET_SLACK) return { full: true };
    // A fragment (`icons.svg#star`) names part of what was loaded.
    const url = typeof request?.url === 'string' ? request.url.split('#')[0] : null;
    if (!url) return null;
    const response = session.responses.get(url);
    if (!response) return null;
    // By response and by URL: the URL asked for and the one a redirect ended
    // at are one asset, and one a later page loads again was sent already.
    const again = session.assetsRead.has(response.id) || session.assetUrls.has(url) || session.assetUrls.has(response.url);
    if (again && request.kind !== 'style') return null;
    // Not read in full only to be dropped: past the asset limit, or the budget.
    const units = Math.ceil(response.size / 3) * 4;
    if (response.size > MAX_ASSET_BYTES || (!again && session.assetUnits + units > ASSET_BUDGET_UNITS)) return null;
    session.assetsRead.add(response.id);
    const { target } = session;
    // Checked again in turn: the reads before it may have spent the budget.
    const read = session.assetRead.then(() =>
      wanted(session) && (again || session.assetUnits + units <= ASSET_BUDGET_UNITS)
        ? readReplayAsset(request, {
            body: () => chrome.debugger.sendCommand(target, 'Network.getResponseBody', { requestId: response.id }),
          })
        : null,
    );
    session.assetRead = read.catch(() => null);
    const asset = await read;
    // One that could not be read may be read later (a page that loads it again).
    if (!asset && !again) session.assetsRead.delete(response.id);
    if (!asset || !wanted(session)) return null;
    if (asset.text !== undefined) asset.text = absoluteCss(asset.text, response.url ?? url);
    if (again) return { text: asset.text, again: true };
    const size = asset.text?.length ?? asset.data.length;
    if (session.assetUnits + size > ASSET_BUDGET_UNITS) return null;
    session.assetUnits += size;
    session.assetTokens += 1;
    const token = session.assetTokens;
    const urls = [...new Set([url, response.url ?? url])];
    for (const each of urls) session.assetUrls.add(each);
    session.assetBodies.set(token, { asset, size, urls });
    // Ones the page never sent (it was left) are forgotten after a while,
    // and given back: their budget, and their URLs, for a later page.
    while (session.assetBodies.size > KEPT_ASSET_BODIES) {
      const [oldest, kept] = session.assetBodies.entries().next().value;
      session.assetBodies.delete(oldest);
      session.assetUnits -= kept.size;
      for (const each of kept.urls) session.assetUrls.delete(each);
    }
    return asset.text !== undefined ? { token, text: asset.text } : { token, size: Math.floor((asset.data.length * 3) / 4) };
  }

  /** A frame in `tabId` loaded a document (see content/steps.js); arm the listener in it. */
  onFrameLoaded(tabId) {
    const session = this.sessions.get(tabId);
    if (session?.announced && !session.stopping) this.injectSoon(session);
  }

  /**
   * Forgets `session` and tells the host it ended, after its video has, so
   * the last piece of video is saved. Resolves once the host has been told.
   */
  end(session, reason) {
    if (!this.isCurrent(session)) return Promise.resolve();
    const t = Date.now();
    this.flushNavigation(session);
    this.cancelTimers(session);
    this.sessions.delete(session.target.tabId);
    this.syncPosts();
    this.disarmPage(session);
    this.stopWithoutDebugger(session);
    if (session.early) this.dropEarly(session.target.tabId, session.early);
    if (!session.followed) this.unlistenEarly();
    const { recording } = session;
    if (session.followed) {
      // What waits to be paired goes before it leaves (see src/request-pairs.js).
      clearTimeout(session.pairsTimer);
      session.pairs?.finish();
      // It leaves its recording, which goes on in its other tabs.
      if (recording.tabs.get(session.tabNumber) === session) recording.tabs.delete(session.tabNumber);
      if (session.announced && this.hostKnows(session)) {
        this.host.send(messages.tabClose(recording.id, t, session.tabNumber, reason, session.title ?? ''));
      }
      return Promise.resolve();
    }
    // The first tab's end ends its followed tabs first: nothing of theirs may come after the session-end.
    const followers = [...(recording?.tabs.values() ?? [])].filter((other) => other !== session);
    const followersEnded = Promise.all(followers.map((other) => this.finish(other, reason === 'stopped' ? 'stopped' : FIRST_TAB_ENDED)));
    const tellHost = () => {
      if (session.announced && this.hostKnows(session)) {
        const given = session.details ? messages.details(session.id, t, session.details) : null;
        if (given) this.host.send(given);
        this.host.send(messages.sessionEnd(session.id, t, reason));
      }
    };
    // Where the tab ended up, read while the video stops; a closed tab has
    // nothing more to say, and its end is told at once.
    const environment = reason === 'stopped' ? this.noteEnvironment(session, 'end') : null;
    const final = followers.length > 0 ? Promise.all([environment, followersEnded]) : environment;
    if (!this.video.has(session.id)) {
      if (!final) {
        tellHost();
        return Promise.resolve();
      }
      return final.then(tellHost);
    }
    return Promise.all([final, this.video.stop(session.id, videoEndReason(reason))]).then(tellHost);
  }

  /**
   * Tells the host where `session` is recorded (src/environment.js): at its
   * start, at each page load when something changed, and at its end, within
   * a short wait then. Never rejects.
   * @param {'start' | 'change' | 'end'} phase
   */
  async noteEnvironment(session, phase) {
    // The recording's is its first tab's.
    if (!session.announced || session.followed) return;
    const t = Date.now();
    const wait = phase === 'end' ? ENVIRONMENT_END_TIMEOUT_MS : this.timeouts.script;
    const info = await readEnvironment(session.target.tabId, wait).catch(() => null);
    if (!info || !this.hostKnows(session)) return;
    const message = messages.environment(session.id, t, phase, info);
    // A change is sent when the view or the title changed: the address has
    // its own records (an address changed in the page reads as a load
    // without the debugger), and the network estimate moves all the time.
    const reading = JSON.stringify({ ...message.info, url: undefined, connection: undefined });
    if (phase === 'change' && reading === session.environment) return;
    session.environment = reading;
    // The end is read once the session is no longer current.
    if (phase === 'end' || (this.isCurrent(session) && !session.stopping)) this.host.send(message);
  }

  /** Whether the recording of `tabId` includes a video. */
  hasVideo(tabId) {
    const session = this.sessions.get(tabId);
    return session !== undefined && this.video.has(session.id);
  }

  /** Why the video asked for with the recording of `tabId` could not start, or null. */
  videoFailure(tabId) {
    return this.sessions.get(tabId)?.videoFailure ?? null;
  }

  /** The number of `tabId` in its recording, and whether that recording follows new tabs. */
  tabOf(tabId) {
    const session = this.sessions.get(tabId);
    // A tab still joining is not one of its recording's tabs yet.
    return session?.recording && session.tabNumber !== null
      ? { number: session.tabNumber, follow: session.recording.follow, skipped: session.recording.skipped }
      : null;
  }

  /** Whether the recording of `tabId` hides secrets (it has redaction on). */
  isRedacted(tabId) {
    return this.sessions.get(tabId)?.redact !== false;
  }

  /** Whether the recording of `tabId` goes on without the debugger. */
  isDebuggerFree(tabId) {
    return this.sessions.get(tabId)?.debuggerFree === true;
  }

  /** The host saves no more of a session's video (its size limit, a lost piece): stop encoding it. */
  stopVideo(sessionId, reason) {
    return this.video.stop(sessionId, reason);
  }

  /** A piece of video, or the end of one, from the offscreen document. */
  onVideoMessage(message) {
    this.video.onDocumentMessage(message);
  }

  cancelTimers(session) {
    clearTimeout(session.heldExtraTimer);
    session.heldExtraTimer = null;
    if (session.copiesTimer !== null) this.copiesClock.clearTimeout(session.copiesTimer);
    session.copiesTimer = null;
    session.settler.cancel();
    clearTimeout(session.pendingInject);
    session.pendingInject = null;
    clearTimeout(session.pendingReattach);
    session.pendingReattach = null;
  }

  isCurrent(session) {
    return this.sessions.get(session.target.tabId) === session;
  }

  /** Whether the host this session started on is still the one connected. */
  hostKnows(session) {
    return this.host.connected && this.host.generation === session.generation;
  }

  /**
   * Asks the host which of `values` (what the ordinary fields of `tabId`
   * hold, before a screenshot) it would mask in a step of the tab's
   * session (src/field-mask.js covers those). Resolves to one flag a value,
   * or null when the tab's session is not known to the host or the host
   * does not answer within CLASSIFY_WAIT_MS: the screenshot then covers
   * them all.
   */
  classify(tabId, values) {
    const session = this.sessions.get(tabId);
    this.classifyRequests += 1;
    const request = this.classifyRequests;
    const message = session ? messages.classify(session.id, request, values) : null;
    if (!message || !this.post(session, message)) return Promise.resolve(null);
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        this.classifying.delete(request);
        resolve(null);
      }, CLASSIFY_WAIT_MS);
      this.classifying.set(request, { resolve, timer, count: values.length });
    });
  }

  /** The host's answer to a classify request. */
  onClassified({ request, masked }) {
    const waiting = this.classifying.get(request);
    if (!waiting) return;
    this.classifying.delete(request);
    clearTimeout(waiting.timer);
    waiting.resolve(masked.length === waiting.count ? masked : null);
  }

  /**
   * Sends a message about `session` to the host. A session whose host has
   * gone is dropped instead.
   * @returns {boolean} whether the message was sent
   */
  post(session, message) {
    // A followed tab's network events, while its early log records too, are paired with its (see postEarly).
    if (session.pairs?.active && message?.type === 'cdp' && message.method?.startsWith('Network.') && session.announced) {
      if (!this.hostKnows(session)) return this.send(session, message);
      session.pairs.add(DEBUGGER, message);
      return true;
    }
    return this.send(session, message);
  }

  /** Sends a message about `session` to the host, as `post` does, unpaired. */
  send(session, message) {
    // Events from enabling the domains come before the session-start.
    if (!session.announced) return false;
    if (!this.hostKnows(session)) {
      this.abort(session, 'the stepcast app disconnected');
      return false;
    }
    return this.host.send(message);
  }

  /**
   * Injects the step listener into every frame of the tab, which arms it (a
   * frame that has it already only re-arms it), and the settle watcher into
   * the top frame.
   */
  async injectStepListener(session) {
    if (!this.isCurrent(session) || !session.announced || session.stopping) return;
    const { tabId } = session.target;
    const run = (target, files) =>
      withTimeout(chrome.scripting.executeScript({ target, files }), this.timeouts.script, 'injecting the step listener timed out');
    // The settle watcher watches the top document only. It is asked for
    // first, so it is there before the step listener can report anything.
    const inject = (target) => Promise.all([run({ tabId }, [SETTLE_WATCHER]), run(target, forSession(session, [FIELDS, POSTS_LISTENER, STEP_LISTENER]))]);
    // Without the debugger, the page's console is reported by a script in it too.
    if (session.debuggerFree) this.armPageConsole(session);
    try {
      await inject({ tabId, allFrames: true });
    } catch (error) {
      // A busy page runs the injection when it gets to it. And once the
      // recording ended, its disarm may already have run: a late injection
      // would arm the page again, with nothing to disarm it.
      if (error instanceof TimeoutError || !this.isCurrent(session) || session.stopping) return;
      try {
        // Some frame could not be scripted; record at least the top document.
        await inject({ tabId });
      } catch {
        // Pages such as chrome:// and the Web Store cannot be scripted; steps are skipped there.
      }
    }
  }

  /** Injects the step listener once a burst of frame navigations is over. */
  injectSoon(session) {
    if (session.pendingInject !== null) return;
    session.pendingInject = setTimeout(() => {
      session.pendingInject = null;
      this.injectStepListener(session);
    }, SUBFRAME_INJECT_DELAY_MS);
  }

  /**
   * Injects the replay recorder into the top document of the tab; a
   * document that records already goes on as it is. Not once the session's
   * replay is full.
   */
  async injectReplayRecorder(session) {
    if (!this.isCurrent(session) || !session.announced || session.stopping || session.replayFull) return;
    try {
      await withTimeout(
        chrome.scripting.executeScript({ target: { tabId: session.target.tabId }, files: forSession(session, REPLAY_RECORDER) }),
        this.timeouts.script,
        'injecting the replay recorder timed out',
      );
    } catch {
      // A busy page runs it when it gets to it; a page that cannot be
      // scripted has no replay.
    }
  }

  /**
   * Has content/settle.js in the top frame watch the page for a step's
   * screenshot. A page that cannot be scripted, or has no watcher, is
   * taken as quiet, so only its network is waited for; one too busy to run
   * the call in time reports when it gets to it.
   */
  async watchPage(session, watch, quietMs, forMs) {
    if (!this.isCurrent(session) || session.stopping) return;
    let watching = false;
    try {
      const [frame] = await withTimeout(
        chrome.scripting.executeScript({
          target: { tabId: session.target.tabId, frameIds: [0] },
          func: watchSettle,
          args: [watch, quietMs, forMs],
        }),
        this.timeouts.script,
        'watching the page timed out',
      );
      watching = frame?.result === true;
    } catch (error) {
      if (error instanceof TimeoutError) return;
    }
    if (!watching) session.settler.pageUnwatchable(watch);
  }

  /**
   * Stops content/settle.js watching the page once watch `watch` is over.
   * It is not waited for, and should it land after the next step's watch,
   * it leaves that one be.
   */
  unwatchPage(session, watch) {
    if (!this.isCurrent(session) || session.stopping) return;
    withTimeout(
      chrome.scripting.executeScript({
        target: { tabId: session.target.tabId, frameIds: [0] },
        func: unwatchSettle,
        args: [watch],
      }),
      this.timeouts.script,
      'unwatching the page timed out',
    ).catch(() => {
      // The page went away, or runs it when it gets to it; it stops by itself anyway.
    });
  }

  /**
   * Stops the step listener in every frame and the replay recorder, once
   * per session. The replay events the page had not sent yet come back with
   * the disarm, and are sent now, before the session ends.
   */
  async disarmPage(session) {
    if (session.disarmed || !session.announced) return;
    session.disarmed = true;
    const rest = await disarmTab(session.target.tabId, this.timeouts.script);
    // A replay recorder that armed after this (its injection was still on
    // its way) is told to stop at its first batch.
    session.pageDisarmed = true;
    if (rest && this.isCurrent(session)) this.onReplay(session.target.tabId, 0, rest);
  }

  /**
   * Captures the tab, with its secret fields covered, as a base64 JPEG:
   * through the debugger, or without it with chrome.tabs.captureVisibleTab,
   * which rejects with a ShotSkipped when the tab is not the one on screen.
   * A recording with redaction off covers nothing.
   */
  async capture(session, stale = () => false, { classifyMs } = {}) {
    const { tabId } = session.target;
    const covered = async (take, options) => {
      if (session.redact) return this.mask.around(tabId, take, { ...options, stale, classifyMs });
      // Nothing to cover, but a step's screenshot a later step overtook still would show that step's page.
      if (stale()) throw new FieldsUncovered(OVERTAKEN);
      const shot = await take();
      if (stale()) throw new FieldsUncovered(OVERTAKEN);
      return shot;
    };
    const visible = () =>
      this.visibleTab.capture(tabId, captureParams(), this.timeouts.shot, (take) => covered(take, { waitForPaint: true, required: true }));
    if (session.debuggerFree && !(await this.debuggerForShot(session))) return visible();
    try {
      const { data } = await covered(() =>
        withTimeout(
          chrome.debugger.sendCommand(session.target, 'Page.captureScreenshot', captureParams()),
          this.timeouts.shot,
          'screenshot timed out',
        ),
      );
      return data;
    } catch (error) {
      // Chrome cut the debugger off during the capture, as a frame of
      // another extension came in: captured without it instead (its detach
      // event, which switches the recording over, may come just after).
      if ((session.debuggerFree || isDetachError(error)) && !(error instanceof TimeoutError)) return visible();
      throw error;
    }
  }

  /**
   * Whether the debugger is back for a screenshot of a tab recorded
   * without it that is not the one showing in its window, which
   * captureVisibleTab cannot capture and nothing else can either: Chrome is
   * asked again first, as the frame that kept it out may have gone (a
   * password manager's menu that closed). An attempt under way already
   * (after a new page) is waited for instead. Either is waited for no longer
   * than a capture is, so the screenshot is still of the moment it was
   * wanted; an attempt that takes longer goes on, for the next one. Not
   * while the recording stops.
   */
  async debuggerForShot(session) {
    if (session.stopping) return false;
    if (await tabShown(session.target.tabId)) return false;
    let attempt = null;
    if (session.debugger === 'attaching') attempt = session.reattaching;
    else if (session.debugger === 'detached' && session.reattaches < REATTACH_LIMIT) attempt = this.reattach(session);
    if (!attempt) return false;
    try {
      await withTimeout(attempt, this.timeouts.shot, 'attaching the debugger again for the screenshot timed out');
    } catch {
      return false;
    }
    return session.debugger === 'attached' && this.isCurrent(session) && !session.stopping;
  }

  /**
   * Takes a screenshot and sends it to the host. With `mayBeUnchanged` (a
   * step's screenshot), one that looks the same as the last screenshot sent
   * of the same document is sent as unchanged, without its picture; the
   * start, end and note screenshots are always sent whole. A step's
   * screenshot carries `wait`, how its Settler timed it.
   */
  async screenshot(session, label, { mayBeUnchanged = false, wait = null } = {}) {
    // Once a stop began, only its own screenshot is taken, and it is the last.
    const wanted = () => this.isCurrent(session) && (label === 'end' || !session.stopping);
    if (!wanted()) return;
    const t = Date.now();
    const documentBefore = session.document;
    // A step's screenshot not yet taken when a later step comes would show that step's page.
    const stale = label.startsWith('after ') && session.settler ? session.settler.overtaken() : () => false;
    let data;
    try {
      // A step's screenshot waits only briefly for the host to say which fields show: those it has not answered for stay covered.
      data = await this.capture(session, stale, label.startsWith('after ') ? { classifyMs: STEP_CLASSIFY_MS } : {});
    } catch (error) {
      // Without the debugger, the host hears why; with it, the tab is
      // hidden or closing. Either way this screenshot is skipped.
      const skipped =
        error instanceof ShotSkipped || error instanceof FieldsUncovered
          ? error.message
          : session.debuggerFree && error instanceof TimeoutError
            ? SHOT_TOO_SLOW
            : null;
      if (skipped && wanted()) this.post(session, messages.shotSkipped(session.id, t, label, skipped));
      return;
    }
    // A new page that came during the capture may or may not be in it:
    // such a screenshot is never taken for unchanged.
    const documentNumber = session.document;
    const sameDocument = documentNumber === documentBefore;
    // A capture that cannot be read and encoded in time (one budget for
    // both, from when the reading starts) is sent as captured, so it never
    // holds up the screenshots after it, or the stop. It is then a JPEG at
    // the capture quality, larger than usual, but this is rare.
    const asCaptured = { fingerprint: null, encode: async () => data, release() {} };
    // A step's screenshot captured byte for byte like the last one sent (a
    // click that changed nothing) is unchanged without being decoded; so it
    // is not read until it is known to differ.
    const sameCapture = () => mayBeUnchanged && sameDocument && session.lastShot?.document === documentNumber && session.lastShot.capture === data;
    // Read side by side, but compared and sent in the order taken, so each
    // is compared with the one sent just before it. A read that is not
    // needed after all is let go of unused.
    let reading = null;
    let deadline = null;
    const left = () => Math.max(0, deadline - Date.now());
    const read = () => {
      deadline ??= Date.now() + this.timeouts.shot;
      return (reading ??= withTimeout(readScreenshot(data), left(), 'reading the screenshot timed out').then(
        (got) => {
          if (abandoned) got.release();
          return got;
        },
        () => asCaptured,
      ));
    };
    let abandoned = false;
    if (!sameCapture()) read();
    const sent = session.shotsSent.then(async () => {
      try {
        // A stop does not wait for a screenshot it would not send.
        if (!wanted()) return;
        if (sameCapture()) {
          this.post(session, messages.unchangedShot(session.id, t, label, wait));
          return;
        }
        const shot = await read();
        if (!wanted()) return;
        const last = session.lastShot;
        const comparable = mayBeUnchanged && sameDocument && last?.document === documentNumber;
        if (comparable && looksUnchanged(last.fingerprint, shot.fingerprint)) {
          this.post(session, messages.unchangedShot(session.id, t, label, wait));
          return;
        }
        // Encoded only now that it is sent whole: most of what a screenshot costs.
        const picture = await withTimeout(shot.encode(), left(), 'encoding the screenshot timed out').catch(() => data);
        if (!wanted()) return;
        if (this.post(session, messages.shot(session.id, t, label, picture, wait))) {
          // One sent without a fingerprint is never repeated as unchanged.
          session.lastShot = shot.fingerprint ? { fingerprint: shot.fingerprint, capture: data, document: documentNumber } : null;
        }
        // One the host was not sent leaves the last one sent as it was: an
        // unchanged one after it stands for that one, as on the host.
      } finally {
        abandoned = true;
        reading?.then((got) => got.release());
      }
    });
    // One that failed must not hold up the screenshots after it.
    session.shotsSent = sent.catch(() => {});
    await session.shotsSent;
  }
}
