// Connection to the stepcast native host (the Rust binary). Reconnects with
// backoff when the host exits or is not installed yet.
//
// background.js connects whenever the service worker starts, and listens for
// chrome.runtime.onStartup and onInstalled so that Chrome starts the worker,
// and with it the host and the CLI's control socket, when the browser starts
// or the extension is installed or updated. Without those, nothing would wake
// the worker after a browser restart until the popup was opened.
//
// An open native messaging port keeps the service worker alive (Chrome 105+),
// so while the host runs the worker is not suspended. Retry timers do not
// survive a suspended worker; the next wake-up runs background.js again,
// which connects afresh.

import * as messages from './messages.js';

const HOST_NAME = 'dev.stepcast.host';
const RETRY_MIN_MS = 1000;
const RETRY_MAX_MS = 30000;
// The host reads past a message over 64 MiB and drops it (src/host/framing.rs),
// so such a message would be lost without a word; it is dropped here instead,
// with a warning. JSON.stringify counts UTF-16 units, and one unit is at most
// 3 bytes of UTF-8, so 16 Mi units stay well under that.
export const MAX_MESSAGE_UNITS = 16 * 1024 * 1024;
// What a shot or video-chunk message holds besides its data, at most: the
// session ID, the label and the field names.
const DATA_OVERHEAD_UNITS = 1024;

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
    /**
     * Counts connections. A host that is started again knows nothing of the
     * sessions the previous one recorded, so each session remembers the
     * connection it began on.
     */
    this.generation = 0;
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
    this.generation += 1;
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
    if (!fitsHost(message)) {
      console.warn(`stepcast: dropped a ${message.type} message too large for the host`);
      return false;
    }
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

/** Messages whose one large part is their base64 `data`. */
const DATA_MESSAGES = new Set(['shot', 'video-chunk']);

/**
 * Whether `message` is small enough for the host to read it. A screenshot or
 * a piece of video is measured by its data, the only large part of it, as
 * postMessage serialises the message again anyway; other messages are small,
 * so measuring them in full costs little.
 */
export function fitsHost(message, limit = MAX_MESSAGE_UNITS) {
  if (DATA_MESSAGES.has(message?.type) && typeof message.data === 'string') {
    return message.data.length + DATA_OVERHEAD_UNITS <= limit;
  }
  try {
    return JSON.stringify(message).length <= limit;
  } catch {
    // A cycle or a BigInt: postMessage could not send it either.
    return false;
  }
}
