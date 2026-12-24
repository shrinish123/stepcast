// Connection to the stepcast native host (the Rust binary). Reconnects with
// backoff when the host exits or is not installed yet.
//
// An open native messaging port keeps the service worker alive (Chrome 105+),
// so while the host runs the worker is not suspended. Retry timers do not
// survive a suspended worker; the next wake-up runs background.js again,
// which connects afresh.

import * as messages from './messages.js';

const HOST_NAME = 'dev.stepcast.host';
const RETRY_MIN_MS = 1000;
const RETRY_MAX_MS = 30000;

export class NativeHost {
  /**
   * @param {object} handlers
   * @param {(message: object) => void} handlers.onMessage a message from the host
   * @param {(reason: string) => void} handlers.onDisconnect the host went away
   */
  constructor({ onMessage, onDisconnect }) {
    this.onMessage = onMessage;
    this.onDisconnect = onDisconnect;
    /** @type {chrome.runtime.Port | null} */
    this.port = null;
    this.connectedAt = 0;
    this.retryMs = RETRY_MIN_MS;
    this.retryTimer = null;
    /** Why the last connection ended, for the popup. */
    this.lastError = null;
  }

  /**
   * Whether a port is open. Chrome reports a missing or broken host only by
   * closing the port shortly after it opens, so this can be true for a moment
   * before the first disconnect.
   */
  get connected() {
    return this.port !== null;
  }

  connect() {
    if (this.port) return;
    this.cancelRetry();
    let port;
    try {
      port = chrome.runtime.connectNative(HOST_NAME);
    } catch (error) {
      this.lastError = messages.errorText(error);
      this.scheduleRetry();
      return;
    }
    this.port = port;
    this.connectedAt = Date.now();
    port.onMessage.addListener((message) => this.onMessage(message));
    port.onDisconnect.addListener(() => {
      this.closed(port, chrome.runtime.lastError?.message ?? 'the stepcast app exited');
    });
    this.send(messages.hello(chrome.runtime.getManifest().version));
  }

  /**
   * @param {object} message one of the FromExtension messages built in messages.js
   * @returns {boolean} whether the message was handed to the port
   */
  send(message) {
    const port = this.port;
    if (!port) return false;
    try {
      port.postMessage(message);
      return true;
    } catch (error) {
      this.closed(port, messages.errorText(error));
      return false;
    }
  }

  /** Handles the end of `port`, once, however it ended. */
  closed(port, reason) {
    if (port !== this.port) return;
    this.port = null;
    try {
      port.disconnect();
    } catch {
      // Already closed.
    }
    this.lastError = reason;
    // A connection that stayed up for a while was healthy: retry quickly.
    if (Date.now() - this.connectedAt > RETRY_MAX_MS) this.retryMs = RETRY_MIN_MS;
    this.onDisconnect(reason);
    this.scheduleRetry();
  }

  scheduleRetry() {
    if (this.retryTimer !== null) return;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      this.connect();
    }, this.retryMs);
    this.retryMs = Math.min(this.retryMs * 2, RETRY_MAX_MS);
  }

  cancelRetry() {
    if (this.retryTimer === null) return;
    clearTimeout(this.retryTimer);
    this.retryTimer = null;
  }
}
