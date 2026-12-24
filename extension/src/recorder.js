// Records tabs through the Chrome debugger protocol and forwards events to the
// native host, which redacts and stores them. One session per recorded tab.
//
// Sessions live in memory only. An attached debugger keeps the service worker
// alive (Chrome 118+, the manifest minimum), so the worker is not suspended
// mid-recording; if it is restarted anyway (a crash), the host connection it
// recorded through is gone too, and `ready` detaches the tabs it left behind.

import * as messages from './messages.js';
import { RECORDED_EVENTS } from './recorded-events.js';

const DOMAINS = ['Network', 'Runtime', 'Log', 'Page'];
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

class Session {
  constructor(tabId) {
    this.id = newSessionId(tabId);
    this.target = { tabId };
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
    /** Tabs between attach and the first screenshot. */
    this.starting = new Set();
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

  /** @param {chrome.tabs.Tab} tab */
  async start(tab) {
    await this.ready;
    if (this.sessions.has(tab.id) || this.starting.has(tab.id)) return;
    if (!this.host.connected) throw new Error('the stepcast app is not connected, so nothing could be saved');
    this.starting.add(tab.id);
    try {
      await this.begin(tab);
    } finally {
      this.starting.delete(tab.id);
    }
  }

  async begin(tab) {
    const session = new Session(tab.id);
    await chrome.debugger.attach(session.target, DEBUGGER_VERSION);
    this.sessions.set(tab.id, session);
    this.host.send(messages.sessionStart(session.id, Date.now(), tab));
    try {
      for (const domain of DOMAINS) {
        await chrome.debugger.sendCommand(session.target, `${domain}.enable`, {});
      }
    } catch (error) {
      // A stop that came in meanwhile has already ended the session.
      if (!this.isCurrent(session)) return;
      await this.stop(tab.id, `could not start: ${messages.errorText(error)}`);
      throw error;
    }
    await this.injectStepListener(tab.id);
    await this.screenshot(session, 'start');
  }

  async stopAll(reason = 'stopped') {
    await Promise.all([...this.sessions.keys()].map((tabId) => this.stop(tabId, reason)));
  }

  async stop(tabId, reason) {
    const session = this.sessions.get(tabId);
    if (!session || session.stopping) return;
    session.stopping = true;
    clearTimeout(session.pendingShot);
    await this.screenshot(session, 'end');
    this.end(tabId, reason);
    try {
      await chrome.debugger.detach(session.target);
    } catch {
      // Already detached, for example because the tab closed.
    }
  }

  /**
   * Drops every session without telling the host, because the host is gone:
   * whatever is recorded now could not be saved.
   */
  abortAll() {
    for (const [tabId, session] of this.sessions) {
      clearTimeout(session.pendingShot);
      this.sessions.delete(tabId);
      chrome.debugger.detach(session.target).catch(() => {});
    }
  }

  mark(text) {
    for (const session of this.sessions.values()) {
      if (session.stopping) continue;
      this.host.send(messages.mark(session.id, Date.now(), text));
      this.screenshot(session, 'note');
    }
  }

  /** A click, input or submit reported by content/steps.js. */
  onStep(tabId, step) {
    const session = this.sessions.get(tabId);
    if (!session || session.stopping) return;
    const message = messages.step(session.id, step);
    if (!message) return;
    this.host.send(message);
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
      this.host.send(messages.cdp(session.id, Date.now(), method, params));
    }
  }

  onDetach(source, reason) {
    // The user cancelled the debugging banner, or the tab closed.
    this.end(source.tabId, reason);
  }

  end(tabId, reason) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    clearTimeout(session.pendingShot);
    this.sessions.delete(tabId);
    this.host.send(messages.sessionEnd(session.id, Date.now(), reason));
  }

  isCurrent(session) {
    return this.sessions.get(session.target.tabId) === session;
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
    if (this.isCurrent(session)) this.host.send(messages.shot(session.id, t, label, data));
  }
}
