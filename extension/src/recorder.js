// Records tabs through the Chrome debugger protocol and forwards events to the
// native host, which redacts and stores them. One session per recorded tab.

// Must match the event types with a redaction rule in src/redact/cdp.rs;
// the host drops anything else.
const RECORDED_EVENTS = new Set([
  'Network.requestWillBeSent',
  'Network.responseReceived',
  'Network.loadingFinished',
  'Network.loadingFailed',
  'Runtime.consoleAPICalled',
  'Runtime.exceptionThrown',
  'Log.entryAdded',
  'Page.frameNavigated',
  'Page.navigatedWithinDocument',
  'Page.loadEventFired',
]);
const DOMAINS = ['Network', 'Runtime', 'Log', 'Page'];
const DEBUGGER_VERSION = '1.3';
const SCREENSHOT_QUALITY = 70;
const MIN_SCREENSHOT_GAP_MS = 500;
// Give the page a moment to react before the screenshot after a step.
const SCREENSHOT_AFTER_STEP_MS = 400;

export function newSessionId() {
  return new Date().toISOString().replace(/[:.]/g, '-').replace('Z', '');
}

export class Recorder {
  /** @param {import('./native-host.js').NativeHost} host */
  constructor(host) {
    this.host = host;
    /** @type {Map<number, {id: string, target: {tabId: number}, lastShot: number}>} */
    this.sessions = new Map();
    chrome.debugger.onEvent.addListener((source, method, params) => this.onDebuggerEvent(source, method, params));
    chrome.debugger.onDetach.addListener((source, reason) => this.onDetach(source, reason));
  }

  get recording() {
    return this.sessions.size > 0;
  }

  isRecording(tabId) {
    return this.sessions.has(tabId);
  }

  /** @param {chrome.tabs.Tab} tab */
  async start(tab, id = newSessionId()) {
    if (this.sessions.has(tab.id)) return;
    const target = { tabId: tab.id };
    await chrome.debugger.attach(target, DEBUGGER_VERSION);
    this.sessions.set(tab.id, { id, target, lastShot: 0 });
    this.host.send({ type: 'session-start', session: id, t: Date.now(), url: tab.url ?? '', title: tab.title ?? '' });
    try {
      for (const domain of DOMAINS) {
        await chrome.debugger.sendCommand(target, `${domain}.enable`, {});
      }
    } catch (error) {
      await this.stop(tab.id, `could not start: ${error}`);
      throw error;
    }
    await this.injectStepListener(tab.id);
    await this.screenshot(tab.id, 'start', { force: true });
  }

  async stopAll(reason = 'stopped') {
    for (const tabId of [...this.sessions.keys()]) {
      await this.stop(tabId, reason);
    }
  }

  async stop(tabId, reason) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    await this.screenshot(tabId, 'end', { force: true });
    this.end(tabId, reason);
    try {
      await chrome.debugger.detach(session.target);
    } catch {
      // Already detached, for example because the tab closed.
    }
  }

  mark(text) {
    for (const [tabId, session] of this.sessions) {
      this.host.send({ type: 'mark', session: session.id, t: Date.now(), text });
      this.screenshot(tabId, 'note', { force: true });
    }
  }

  /** A click, input or submit reported by content/steps.js. */
  onStep(tabId, step) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    this.host.send({
      type: 'step',
      session: session.id,
      t: step.t,
      kind: step.kind,
      element: step.element,
      url: step.url,
      value: step.value ?? null,
    });
    setTimeout(() => this.screenshot(tabId, `after ${step.kind}`, { force: true }), SCREENSHOT_AFTER_STEP_MS);
  }

  onDebuggerEvent(source, method, params) {
    const session = this.sessions.get(source.tabId);
    if (!session || !RECORDED_EVENTS.has(method)) return;
    // A full page load replaces the document, and with it the step listener.
    if (method === 'Page.loadEventFired') this.injectStepListener(source.tabId);
    this.host.send({ type: 'cdp', session: session.id, t: Date.now(), method, params });
  }

  onDetach(source, reason) {
    // The user cancelled the debugging banner, or the tab closed.
    this.end(source.tabId, reason);
  }

  end(tabId, reason) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    this.sessions.delete(tabId);
    this.host.send({ type: 'session-end', session: session.id, t: Date.now(), reason });
  }

  async injectStepListener(tabId) {
    try {
      await chrome.scripting.executeScript({ target: { tabId }, files: ['content/steps.js'] });
    } catch {
      // Pages such as chrome:// and the Web Store cannot be scripted; steps are skipped there.
    }
  }

  async screenshot(tabId, label, { force = false } = {}) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    const now = Date.now();
    if (!force && now - session.lastShot < MIN_SCREENSHOT_GAP_MS) return;
    session.lastShot = now;
    try {
      const { data } = await chrome.debugger.sendCommand(session.target, 'Page.captureScreenshot', {
        format: 'jpeg',
        quality: SCREENSHOT_QUALITY,
      });
      this.host.send({ type: 'shot', session: session.id, t: now, label, data });
    } catch {
      // The tab is hidden or closing; skip this screenshot.
    }
  }
}
