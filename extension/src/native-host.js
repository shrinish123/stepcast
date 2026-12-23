// Connection to the stepcast native host (the Rust binary). Reconnects with
// backoff when the host exits or is not installed yet.

const HOST_NAME = 'dev.stepcast.host';
const RETRY_MIN_MS = 1000;
const RETRY_MAX_MS = 30000;

export class NativeHost {
  /** @param {(message: object) => void} onMessage */
  constructor(onMessage) {
    this.onMessage = onMessage;
    this.port = null;
    this.retryMs = RETRY_MIN_MS;
    this.lastError = null;
  }

  get connected() {
    return this.port !== null;
  }

  connect() {
    try {
      this.port = chrome.runtime.connectNative(HOST_NAME);
    } catch (error) {
      this.fail(String(error));
      return;
    }
    this.port.onMessage.addListener((message) => {
      this.retryMs = RETRY_MIN_MS;
      this.onMessage(message);
    });
    this.port.onDisconnect.addListener(() => this.fail(chrome.runtime.lastError?.message ?? 'disconnected'));
    this.send({ type: 'hello', version: chrome.runtime.getManifest().version });
  }

  /** @param {object} message one of the FromExtension messages in src/protocol.rs */
  send(message) {
    if (!this.port) return false;
    try {
      this.port.postMessage(message);
      return true;
    } catch (error) {
      this.fail(String(error));
      return false;
    }
  }

  fail(reason) {
    this.port = null;
    this.lastError = reason;
    setTimeout(() => this.connect(), this.retryMs);
    this.retryMs = Math.min(this.retryMs * 2, RETRY_MAX_MS);
  }
}
