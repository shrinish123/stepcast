// Records tabs through the Chrome debugger protocol and forwards events to the
// native host, which redacts and stores them. One session per recorded tab.
//
// Sessions live in memory only. An attached debugger keeps the service worker
// alive (Chrome 118+, the manifest minimum), so the worker is not suspended
// mid-recording; if it is restarted anyway (a crash), the host connection it
// recorded through is gone too, and `ready` detaches the tabs it left behind.
//
// Each session belongs to the host connection it began on. When that
// connection ends, the host saves what it has and forgets the session, so the
// recorder drops it too instead of sending its events to the next host.
//
// Every start ends in exactly one answer: a session-start sent to the host,
// or an error thrown to the caller. background.js sends that error to the
// host when the start came from the host (`stepcast start` waits for one of
// the two) and shows it in the popup when the start came from there. A start
// gives up after START_TIMEOUT_MS, so the answer comes before the host stops
// waiting.

import * as messages from './messages.js';
import { RECORDED_EVENTS } from './recorded-events.js';
import { shrinkScreenshot } from './screenshots.js';

/** The domains to enable, and how. */
const DOMAINS = [
  // Request bodies past 64 KiB are left out (requestWillBeSent says
  // hasPostData): an upload would otherwise travel to the host in full.
  // Network.enable also takes maxTotalBufferSize and maxResourceBufferSize,
  // the memory Chrome keeps response bodies in for Network.getResponseBody.
  // stepcast never asks for a body, so small values would save memory, but
  // they are experimental and Chrome checks them against each other; they
  // are left at Chrome's defaults until that is tried in a real browser.
  ['Network', { maxPostDataSize: 64 * 1024 }],
  ['Runtime', {}],
  ['Log', {}],
  ['Page', {}],
];
const DEBUGGER_VERSION = '1.3';
const STEP_LISTENER = 'content/steps.js';

// Attaching and enabling the domains wait for the page, which can be stuck in
// a long script. Give up before the host stops waiting for the answer
// (START_TIMEOUT, 15 s, in src/host/control.rs).
const START_TIMEOUT_MS = 10000;
// Injecting or disarming the step listener waits for the page too.
const SCRIPT_TIMEOUT_MS = 3000;
// A frame inside the page loaded a new document. Frames such as ads navigate
// often, so one injection serves every frame that navigates in this time.
const SUBFRAME_INJECT_DELAY_MS = 500;

const SCREENSHOT_QUALITY = 70;
// Chrome does not paint hidden tabs, and captureScreenshot then waits until
// the tab is shown again. Give up rather than hold up a start or a stop.
const SCREENSHOT_TIMEOUT_MS = 3000;
// Give the page a moment to react before the screenshot after a step. Steps
// that come while one is pending share it.
const SCREENSHOT_AFTER_STEP_MS = 400;

/**
 * A session ID that is also a safe folder name for the host, e.g.
 * `2026-12-24T09-30-00-123-t42`. The tab ID keeps two tabs started in the
 * same millisecond apart.
 */
export function newSessionId(tabId, now = new Date()) {
  return `${now.toISOString().replace(/[:.]/g, '-').replace('Z', '')}-t${tabId}`;
}

class TimeoutError extends Error {}

/** `promise`, or a TimeoutError with the message `what` after `ms`. */
function withTimeout(promise, ms, what) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new TimeoutError(what)), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

async function detachQuietly(target) {
  try {
    await chrome.debugger.detach(target);
  } catch {
    // Already detached, for example because the tab closed.
  }
}

/** Run in every frame of a tab when its recording ends (see content/steps.js). */
function disarmSteps() {
  globalThis.__stepcastDisarm?.();
}

/** Disarms the step listener in every frame of `tabId`, if the tab can still be scripted. */
async function disarmTab(tabId, ms = SCRIPT_TIMEOUT_MS) {
  const disarm = (target) =>
    withTimeout(
      chrome.scripting.executeScript({ target, func: disarmSteps }),
      ms,
      'disarming the step listener timed out',
    );
  try {
    await disarm({ tabId, allFrames: true });
  } catch (error) {
    // A busy page runs the disarm when it gets to it.
    if (error instanceof TimeoutError) return;
    try {
      // Some frame could not be scripted; stop at least the top document's listener.
      await disarm({ tabId });
    } catch {
      // The tab closed or cannot be scripted, so it has no listener to stop.
    }
  }
}

const HOST_GONE = 'the stepcast app disconnected, so nothing could be saved';
const ENDED_EARLY = 'recording ended before it began: the tab closed or a stop came in';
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

class Session {
  constructor(tabId, generation) {
    this.id = uniqueSessionId(tabId);
    this.target = { tabId };
    /** The host connection this session was started on. */
    this.generation = generation;
    /** Whether the host has been sent this session's session-start. */
    this.announced = false;
    /** The start gave up (timed out, or a stop came in) before it was known. */
    this.abandoned = false;
    this.stopping = false;
    /** Whether the step listener was told to stop. */
    this.disarmed = false;
    this.pendingShot = null;
    this.pendingInject = null;
  }
}

export class Recorder {
  /**
   * @param {import('./native-host.js').NativeHost} host
   * @param {{startTimeoutMs?: number, scriptTimeoutMs?: number, shotTimeoutMs?: number}} [timeouts] for tests
   */
  constructor(host, timeouts = {}) {
    this.host = host;
    this.timeouts = {
      start: timeouts.startTimeoutMs ?? START_TIMEOUT_MS,
      script: timeouts.scriptTimeoutMs ?? SCRIPT_TIMEOUT_MS,
      shot: timeouts.shotTimeoutMs ?? SCREENSHOT_TIMEOUT_MS,
    };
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
    /** Why the last recording ended without a stop, for the popup. */
    this.notice = null;
    chrome.debugger.onEvent.addListener((source, method, params) => this.onDebuggerEvent(source, method, params));
    chrome.debugger.onDetach.addListener((source, reason) => this.onDetach(source, reason));
    this.ready = Recorder.releaseOrphanedTabs();
  }

  /**
   * Detaches from tabs this extension still debugs although no session knows
   * them, which happens only if the service worker was restarted, and stops
   * their step listeners. Detaching a tab that another client debugs fails
   * harmlessly: it detaches only us.
   */
  static async releaseOrphanedTabs() {
    try {
      const targets = await chrome.debugger.getTargets();
      const tabs = targets.filter((target) => target.attached && target.tabId !== undefined);
      await Promise.allSettled(
        tabs.map((target) => Promise.all([chrome.debugger.detach({ tabId: target.tabId }), disarmTab(target.tabId)])),
      );
    } catch {
      // Nothing to release.
    }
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
   */
  async start(tab) {
    await this.ready;
    // A second start for a tab that is starting waits for the first, so the
    // host hears the first one's session-start before this one's error.
    while (this.starting.has(tab.id)) await this.starting.get(tab.id).promise.catch(() => {});
    const current = this.sessions.get(tab.id);
    if (current?.stopping) throw new Error('this tab is still saving its last recording; try again in a moment');
    if (current) throw new Error('already recording this tab');
    if (this.lingering.has(tab.id)) throw new Error(NOT_ANSWERING);
    if (!this.host.connected) throw new Error('the stepcast app is not connected, so nothing could be saved');
    const session = new Session(tab.id, this.host.generation);
    const promise = this.begin(session, tab);
    this.starting.set(tab.id, { session, promise });
    try {
      await promise;
    } finally {
      this.starting.delete(tab.id);
    }
    // The host has its answer; nothing from here on throws.
    await this.injectStepListener(session);
    await this.screenshot(session, 'start');
  }

  /** Attaches and enables the domains, within the start timeout, then sends the session-start. */
  async begin(session, tab) {
    try {
      await withTimeout(
        this.attachAndEnable(session),
        this.timeouts.start,
        `the tab did not answer within ${Math.round(this.timeouts.start / 1000)} s; a script may be keeping the page busy`,
      );
    } catch (error) {
      this.giveUp(session);
      throw error;
    }
    if (!this.hostKnows(session)) {
      this.abort(session, 'the stepcast app disconnected');
      throw new Error(HOST_GONE);
    }
    session.announced = true;
    this.notice = null;
    this.host.send(messages.sessionStart(session.id, Date.now(), tab));
  }

  async attachAndEnable(session) {
    const { tabId } = session.target;
    const attaching = (async () => {
      await chrome.debugger.attach(session.target, DEBUGGER_VERSION);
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
    try {
      for (const [domain, params] of DOMAINS) {
        await chrome.debugger.sendCommand(session.target, `${domain}.enable`, params);
        if (!this.isCurrent(session)) break;
      }
    } catch (error) {
      if (!this.isCurrent(session)) throw new Error(ENDED_EARLY);
      this.sessions.delete(tabId);
      await detachQuietly(session.target);
      throw error;
    }
    if (!this.isCurrent(session)) throw new Error(ENDED_EARLY);
  }

  /** Undoes a start that will not answer with a session-start. */
  giveUp(session) {
    session.abandoned = true;
    if (!this.isCurrent(session)) return;
    this.sessions.delete(session.target.tabId);
    detachQuietly(session.target);
  }

  /** Stops every recording, and every start that has not answered yet. */
  async stopAll(reason = 'stopped') {
    const starts = [...this.starting.values()];
    for (const { session } of starts) session.abandoned = true;
    await Promise.all([...this.sessions.values()].map((session) => this.finish(session, reason)));
    await Promise.allSettled(starts.map(({ promise }) => promise));
  }

  /** Takes the last screenshot, ends the session with the host and detaches. */
  async finish(session, reason) {
    if (session.stopping || !this.isCurrent(session)) return;
    session.stopping = true;
    this.cancelTimers(session);
    if (session.announced) {
      // Typing not reported yet is reported now, while the session takes it.
      await this.disarmStepListener(session);
      await this.screenshot(session, 'end');
    }
    // The tab may have closed meanwhile, which ended the session already;
    // the tab may even be recorded again by now, so leave its debugger be.
    if (!this.isCurrent(session)) return;
    this.end(session, reason);
    await detachQuietly(session.target);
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
    this.notice = `The last recording ended because ${reason}.`;
    this.disarmStepListener(session);
    detachQuietly(session.target);
  }

  mark(text) {
    for (const session of this.sessions.values()) {
      if (session.stopping) continue;
      this.post(session, messages.mark(session.id, Date.now(), text));
      this.screenshot(session, 'note');
    }
  }

  /**
   * A click, input or submit reported by content/steps.js. Taken while the
   * session stops too, for the typing its listener reports when disarmed.
   */
  onStep(tabId, step) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    const message = messages.step(session.id, step);
    if (!message || !this.post(session, message)) return;
    // The end screenshot is the last one.
    if (session.stopping || session.pendingShot !== null) return;
    session.pendingShot = setTimeout(() => {
      session.pendingShot = null;
      this.screenshot(session, `after ${message.kind}`);
    }, SCREENSHOT_AFTER_STEP_MS);
  }

  onDebuggerEvent(source, method, params) {
    const session = this.sessions.get(source.tabId);
    if (!session) return;
    if (method === 'Page.loadEventFired' || (method === 'Page.frameNavigated' && !params?.frame?.parentId)) {
      // A new top document replaced the step listener. Injection waits for
      // the document to be idle, so frameNavigated is early enough.
      this.injectStepListener(session);
    } else if (method === 'Page.frameNavigated') {
      this.injectSoon(session);
    }
    if (RECORDED_EVENTS.has(method)) {
      this.post(session, messages.cdp(session.id, Date.now(), method, params));
    }
  }

  onDetach(source, reason) {
    // The user cancelled the debugging banner, or the tab closed.
    const session = this.sessions.get(source.tabId);
    if (session) this.end(session, reason);
  }

  /** Forgets `session` and tells the host it ended. */
  end(session, reason) {
    if (!this.isCurrent(session)) return;
    this.cancelTimers(session);
    this.sessions.delete(session.target.tabId);
    this.disarmStepListener(session);
    if (session.announced && this.hostKnows(session)) {
      this.host.send(messages.sessionEnd(session.id, Date.now(), reason));
    }
  }

  cancelTimers(session) {
    clearTimeout(session.pendingShot);
    clearTimeout(session.pendingInject);
    session.pendingInject = null;
  }

  isCurrent(session) {
    return this.sessions.get(session.target.tabId) === session;
  }

  /** Whether the host this session started on is still the one connected. */
  hostKnows(session) {
    return this.host.connected && this.host.generation === session.generation;
  }

  /**
   * Sends a message about `session` to the host. A session whose host has
   * gone is dropped instead.
   * @returns {boolean} whether the message was sent
   */
  post(session, message) {
    // Events from enabling the domains come before the session-start.
    if (!session.announced) return false;
    if (!this.hostKnows(session)) {
      this.abort(session, 'the stepcast app disconnected');
      return false;
    }
    return this.host.send(message);
  }

  /**
   * Injects the step listener into every frame of the tab, which arms it; a
   * frame that has it already only re-arms it.
   */
  async injectStepListener(session) {
    if (!this.isCurrent(session) || !session.announced || session.stopping) return;
    const { tabId } = session.target;
    const inject = (target) =>
      withTimeout(
        chrome.scripting.executeScript({ target, files: [STEP_LISTENER] }),
        this.timeouts.script,
        'injecting the step listener timed out',
      );
    try {
      await inject({ tabId, allFrames: true });
    } catch {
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

  /** Stops the step listener in every frame, once per session. */
  async disarmStepListener(session) {
    if (session.disarmed || !session.announced) return;
    session.disarmed = true;
    await disarmTab(session.target.tabId, this.timeouts.script);
  }

  async screenshot(session, label) {
    // Once a stop began, only its own screenshot is taken, and it is the last.
    const wanted = () => this.isCurrent(session) && (label === 'end' || !session.stopping);
    if (!wanted()) return;
    const t = Date.now();
    let data;
    try {
      ({ data } = await withTimeout(
        chrome.debugger.sendCommand(session.target, 'Page.captureScreenshot', {
          format: 'jpeg',
          quality: SCREENSHOT_QUALITY,
        }),
        this.timeouts.shot,
        'screenshot timed out',
      ));
    } catch {
      // The tab is hidden or closing; skip this screenshot.
      return;
    }
    data = await shrinkScreenshot(data, SCREENSHOT_QUALITY / 100).catch(() => data);
    if (wanted()) this.post(session, messages.shot(session.id, t, label, data));
  }
}
