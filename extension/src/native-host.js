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
//
// The host answers the extension's hello with its own, which says its
// protocol (messages.PROTOCOL). A host of another protocol would lose what it
// does not understand, so the extension records only for a host of its own;
// a host from before the field never answers.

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
/**
 * How long after connecting the popup waits for the host's hello before it
 * takes the host for one older than the field. The host answers at once,
 * but a freshly copied binary on a busy machine can take seconds to start,
 * so this is generous; until then the popup says the app has not answered
 * yet. A start the host forwards does not wait at all (see whyIncompatible).
 */
export const HOST_HELLO_WAIT_MS = 10000;
/** What the popup says while the host has not answered the hello yet. */
export const HOST_NOT_ANSWERED = 'the stepcast app has not answered yet';
const UPDATE_APP = 'update it (`cargo install --path .` in the stepcast checkout), then reload this extension or restart the browser';
/** What a start is told when the host did not answer the hello. */
export const NO_HOST_HELLO = `the stepcast app is older than this extension (it did not answer its hello): ${UPDATE_APP}`;

/**
 * Why a host of `protocol` cannot record for this extension, for people, or
 * null when it can.
 *
 * A host newer than the extension is not a worker Chrome kept running from
 * older files: background.js has checked the files on disk against this
 * worker before it asks (see whyNotRecord there). So the folder Chrome loads
 * the extension from is older than the app, and a Reload alone would load
 * it as it is.
 * @param {number} protocol
 */
export function hostMismatch(protocol) {
  if (protocol === messages.PROTOCOL) return null;
  if (protocol > messages.PROTOCOL) {
    return (
      `this stepcast extension is older than the stepcast app (protocol ${messages.PROTOCOL}; the app speaks ${protocol}): ` +
      'the folder chrome://extensions loads stepcast from is out of date. Update it to the same version as the app ' +
      '(the checkout the app was installed from), then click Reload on stepcast'
    );
  }
  return `the stepcast app is older than this extension (protocol ${protocol}; the extension needs ${messages.PROTOCOL}): ${UPDATE_APP}`;
}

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
    /** The host's hello on this connection, once it came. */
    this.hostHello = null;
    /** Called when the host's hello comes or the connection ends. */
    this.helloWaiters = [];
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
    this.hostHello = null;
    port.onMessage.addListener((message) => this.received(port, message));
    port.onDisconnect.addListener(() => {
      this.closed(port, chrome.runtime.lastError?.message ?? 'the stepcast app exited');
    });
    this.send(messages.hello(chrome.runtime.getManifest().version));
  }

  /** Takes the host's hello; hands any other message on. */
  received(port, message) {
    if (message?.type !== 'hello') {
      this.onMessage(message);
      return;
    }
    if (port !== this.port) return;
    // One this extension cannot read is from a host it does not match.
    this.hostHello = messages.parseHostMessage(message) ?? { type: 'hello', protocol: 0, version: '' };
    this.wakeHelloWaiters();
  }

  wakeHelloWaiters() {
    const waiters = this.helloWaiters;
    this.helloWaiters = [];
    for (const wake of waiters) wake();
  }

  /**
   * Why the connected host cannot record for this extension: it speaks
   * another protocol, or has not answered the hello in HOST_HELLO_WAIT_MS.
   * Null when it can, while it may still answer (see `waiting`), and when
   * nothing is connected (the recorder says so itself).
   * @returns {string | null}
   */
  get mismatch() {
    if (!this.port) return null;
    if (this.hostHello) return hostMismatch(this.hostHello.protocol);
    return Date.now() - this.connectedAt >= HOST_HELLO_WAIT_MS ? NO_HOST_HELLO : null;
  }

  /** Whether the connected host may still answer the hello: it has not, and the wait is not over. */
  get waiting() {
    return this.port !== null && !this.hostHello && this.mismatch === null;
  }

  /**
   * `mismatch`, once it is known.
   *
   * A start the host forwarded (`forwarded`) is decided at once: a host of
   * this protocol answers the hello before it forwards any start, and the
   * port keeps the order, so a host that forwards one without having
   * answered is older than the field, however slowly it started. Any other
   * start, the popup's, waits for the hello while the host may still answer.
   * @param {{ forwarded?: boolean }} [options]
   * @returns {Promise<string | null>}
   */
  async whyIncompatible({ forwarded = false } = {}) {
    if (forwarded) return this.port && !this.hostHello ? NO_HOST_HELLO : this.mismatch;
    const left = this.connectedAt + HOST_HELLO_WAIT_MS - Date.now();
    if (this.port && !this.hostHello && left > 0) {
      await new Promise((resolve) => {
        const wake = () => {
          clearTimeout(timer);
          this.helloWaiters = this.helloWaiters.filter((waiter) => waiter !== wake);
          resolve();
        };
        const timer = setTimeout(wake, left);
        this.helloWaiters.push(wake);
      });
    }
    return this.mismatch;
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
    this.hostHello = null;
    this.wakeHelloWaiters();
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

/** The most UTF-16 units JSON writes for one unit of a string (`\u0000`). */
const ESCAPED_UNITS = 6;

/**
 * An upper bound on the length of `value` as JSON, found without serialising
 * it: a string counts by its length alone. Stops adding once past `room`.
 */
function jsonBound(value, room) {
  if (typeof value === 'string') return value.length * ESCAPED_UNITS + 2;
  // JSON.stringify refuses a BigInt.
  if (typeof value === 'bigint') return Infinity;
  // Numbers are the longest of the rest, at 24 units.
  if (typeof value !== 'object' || value === null) return 25;
  let total = 2;
  for (const key in value) {
    // An array writes no keys, only the commas.
    total += Array.isArray(value) ? 1 : key.length * ESCAPED_UNITS + 4;
    total += jsonBound(value[key], room - total);
    if (total > room) break;
  }
  return total;
}

/**
 * Whether `message` is small enough for the host to read it. A screenshot or
 * a piece of video is measured by its data, the only large part of it.
 * postMessage serialises every message itself, so others are serialised here
 * only when their bound does not already say they fit.
 */
export function fitsHost(message, limit = MAX_MESSAGE_UNITS) {
  if (DATA_MESSAGES.has(message?.type) && typeof message.data === 'string') {
    return message.data.length + DATA_OVERHEAD_UNITS <= limit;
  }
  try {
    if (jsonBound(message, limit) <= limit) return true;
    return JSON.stringify(message).length <= limit;
  } catch {
    // A cycle or a BigInt: postMessage could not send it either.
    return false;
  }
}
