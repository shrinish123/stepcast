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
// Every start ends in exactly one message to the host: a session-start, or
// an error (thrown to the caller, which sends it). The host's `stepcast
// start` waits for one of the two.

import * as messages from './messages.js';
import { RECORDED_EVENTS } from './recorded-events.js';
import { shrinkScreenshot } from './screenshots.js';

/** The domains to enable, and how. */
const DOMAINS = [
  // Request bodies past 64 KiB are left out (requestWillBeSent says
  // hasPostData): an upload would otherwise travel to the host in full.
  ['Network', { maxPostDataSize: 64 * 1024 }],
  ['Runtime', {}],
  ['Log', {}],
  ['Page', {}],
];
const DEBUGGER_VERSION = '1.3';
const STEP_LISTENER = 'content/steps.js';
// A new document in some frame replaced the step listener there. Injection
// waits for the document to be idle, so frameNavigated is early enough.
const NEW_DOCUMENT_EVENTS = new Set(['Page.frameNavigated', 'Page.loadEventFired']);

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

function withTimeout(promise, ms, what) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${what} timed out`)), ms);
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

const HOST_GONE = 'the stepcast app disconnected, so nothing could be saved';
const ENDED_EARLY = 'recording ended before it began: the tab closed or a stop came in';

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
    this.stopping = false;
    this.pendingShot = null;
  }
}

export class Recorder {
  /** @param {import('./native-host.js').NativeHost} host */
  constructor(host) {
    this.host = host;
    /** @type {Map<number, Session>} */
    this.sessions = new Map();
    /** @type {Map<number, Promise<void>>} starts between attach and the first screenshot */
    this.starting = new Map();
    /** Why the last recording ended without a stop, for the popup. */
    this.notice = null;
    chrome.debugger.onEvent.addListener((source, method, params) => this.onDebuggerEvent(source, method, params));
    chrome.debugger.onDetach.addListener((source, reason) => this.onDetach(source, reason));
    this.ready = Recorder.releaseOrphanedTabs();
  }

  /**
   * Detaches from tabs this extension still debugs although no session knows
   * them, which happens only if the service worker was restarted. Detaching a
   * tab that another client debugs fails harmlessly: it detaches only us.
   */
  static async releaseOrphanedTabs() {
    try {
      const targets = await chrome.debugger.getTargets();
      const tabs = targets.filter((target) => target.attached && target.tabId !== undefined);
      await Promise.allSettled(tabs.map((target) => chrome.debugger.detach({ tabId: target.tabId })));
    } catch {
      // Nothing to release.
    }
  }

  get recording() {
    return this.sessions.size > 0;
  }

  /**
   * Starts recording `tab`. Resolves once the host has been sent the
   * session-start; rejects, having sent the host nothing, when the tab
   * cannot be recorded.
   * @param {chrome.tabs.Tab} tab
   */
  async start(tab) {
    await this.ready;
    // A second start for a tab that is starting waits for the first, so the
    // host hears the first one's session-start before this one's error.
    while (this.starting.has(tab.id)) await this.starting.get(tab.id).catch(() => {});
    const current = this.sessions.get(tab.id);
    if (current?.stopping) throw new Error('this tab is still saving its last recording; try again in a moment');
    if (current) throw new Error('already recording this tab');
    if (!this.host.connected) throw new Error('the stepcast app is not connected, so nothing could be saved');
    const begun = this.begin(tab);
    this.starting.set(tab.id, begun);
    try {
      await begun;
    } finally {
      this.starting.delete(tab.id);
    }
  }

  async begin(tab) {
    const session = new Session(tab.id, this.host.generation);
    await chrome.debugger.attach(session.target, DEBUGGER_VERSION);
    // The host may have exited, or been started again, while we attached.
    if (!this.hostKnows(session)) {
      await detachQuietly(session.target);
      throw new Error(HOST_GONE);
    }
    // Known from here, so a stop or a closed tab ends it, but announced to
    // the host only once it is recording, so a failure is one error.
    this.sessions.set(tab.id, session);
    try {
      for (const [domain, params] of DOMAINS) {
        await chrome.debugger.sendCommand(session.target, `${domain}.enable`, params);
      }
    } catch (error) {
      if (!this.isCurrent(session)) throw new Error(ENDED_EARLY);
      this.sessions.delete(tab.id);
      await detachQuietly(session.target);
      throw error;
    }
    if (!this.isCurrent(session)) throw new Error(ENDED_EARLY);
    if (!this.hostKnows(session)) {
      this.abort(session, 'the stepcast app disconnected');
      throw new Error(HOST_GONE);
    }
    session.announced = true;
    this.notice = null;
    this.host.send(messages.sessionStart(session.id, Date.now(), tab));
    await this.injectStepListener(tab.id);
    await this.screenshot(session, 'start');
  }

  async stopAll(reason = 'stopped') {
    await Promise.all([...this.sessions.values()].map((session) => this.finish(session, reason)));
  }

  /** Takes the last screenshot, ends the session with the host and detaches. */
  async finish(session, reason) {
    if (session.stopping || !this.isCurrent(session)) return;
    session.stopping = true;
    clearTimeout(session.pendingShot);
    if (session.announced) await this.screenshot(session, 'end');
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
    clearTimeout(session.pendingShot);
    this.sessions.delete(session.target.tabId);
    this.notice = `The last recording ended because ${reason}.`;
    detachQuietly(session.target);
  }

  mark(text) {
    for (const session of this.sessions.values()) {
      if (session.stopping) continue;
      this.post(session, messages.mark(session.id, Date.now(), text));
      this.screenshot(session, 'note');
    }
  }

  /** A click, input or submit reported by content/steps.js. */
  onStep(tabId, step) {
    const session = this.sessions.get(tabId);
    if (!session || session.stopping) return;
    const message = messages.step(session.id, step);
    if (!message || !this.post(session, message)) return;
    if (session.pendingShot === null) {
      session.pendingShot = setTimeout(() => {
        session.pendingShot = null;
        this.screenshot(session, `after ${message.kind}`);
      }, SCREENSHOT_AFTER_STEP_MS);
    }
  }

  onDebuggerEvent(source, method, params) {
    const session = this.sessions.get(source.tabId);
    if (!session) return;
    if (NEW_DOCUMENT_EVENTS.has(method)) this.injectStepListener(source.tabId);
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
    clearTimeout(session.pendingShot);
    this.sessions.delete(session.target.tabId);
    if (session.announced && this.hostKnows(session)) {
      this.host.send(messages.sessionEnd(session.id, Date.now(), reason));
    }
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

  /** Injects the step listener into every frame of the tab; it ignores a second injection. */
  async injectStepListener(tabId) {
    try {
      await chrome.scripting.executeScript({ target: { tabId, allFrames: true }, files: [STEP_LISTENER] });
    } catch {
      try {
        // Some frame could not be scripted; record at least the top document.
        await chrome.scripting.executeScript({ target: { tabId }, files: [STEP_LISTENER] });
      } catch {
        // Pages such as chrome:// and the Web Store cannot be scripted; steps are skipped there.
      }
    }
  }

  async screenshot(session, label) {
    if (!this.isCurrent(session)) return;
    const t = Date.now();
    let data;
    try {
      ({ data } = await withTimeout(
        chrome.debugger.sendCommand(session.target, 'Page.captureScreenshot', {
          format: 'jpeg',
          quality: SCREENSHOT_QUALITY,
        }),
        SCREENSHOT_TIMEOUT_MS,
        'screenshot',
      ));
    } catch {
      // The tab is hidden or closing; skip this screenshot.
      return;
    }
    data = await shrinkScreenshot(data, SCREENSHOT_QUALITY / 100).catch(() => data);
    if (this.isCurrent(session)) this.post(session, messages.shot(session.id, t, label, data));
  }
}
