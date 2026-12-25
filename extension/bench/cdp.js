// A small DevTools Protocol client over the browser's WebSocket, with
// flattened sessions, so the benchmark needs no dependency: Node 22 has
// WebSocket built in.

import { spawn } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

/** The Chrome for Testing that Playwright downloads, used unless CHROME names another. */
export const DEFAULT_CHROME = join(
  homedir(),
  'Library/Caches/ms-playwright/chromium-1259/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing',
);

/** How long a command may go unanswered before it fails, so a hung browser cannot hang a run. */
const COMMAND_TIMEOUT_MS = 120000;

export class Cdp {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    /** @type {Map<number, {resolve: Function, reject: Function, method: string}>} */
    this.pending = new Map();
    /** @type {Set<(message: object) => void>} */
    this.listeners = new Set();
    ws.addEventListener('message', (event) => this.received(JSON.parse(event.data)));
    ws.addEventListener('close', () => {
      for (const { reject, method, timer } of this.pending.values()) {
        clearTimeout(timer);
        reject(new Error(`connection closed during ${method}`));
      }
      this.pending.clear();
    });
  }

  static async connect(url) {
    const ws = new WebSocket(url);
    await new Promise((resolve, reject) => {
      ws.addEventListener('open', resolve, { once: true });
      ws.addEventListener('error', () => reject(new Error(`cannot connect to ${url}`)), { once: true });
    });
    return new Cdp(ws);
  }

  received(message) {
    if (message.id !== undefined) {
      const call = this.pending.get(message.id);
      if (!call) return;
      this.pending.delete(message.id);
      clearTimeout(call.timer);
      if (message.error) call.reject(new Error(`${call.method}: ${message.error.message}`));
      else call.resolve(message.result);
      return;
    }
    for (const listener of this.listeners) listener(message);
  }

  /** Sends `method`, to the browser or to the target of `sessionId`. */
  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    const message = { id, method, params };
    if (sessionId) message.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`${method} was not answered in ${COMMAND_TIMEOUT_MS / 1000} s`));
      }, COMMAND_TIMEOUT_MS);
      this.pending.set(id, { resolve, reject, method, timer });
      this.ws.send(JSON.stringify(message));
    });
  }

  /** Calls `listener` with each event; returns a function that stops it. */
  on(listener) {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Resolves with the first event `predicate` accepts, or rejects after `ms`. */
  waitFor(predicate, ms = 30000, what = 'an event') {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        off();
        reject(new Error(`timed out waiting for ${what}`));
      }, ms);
      const off = this.on((message) => {
        if (!predicate(message)) return;
        clearTimeout(timer);
        off();
        resolve(message);
      });
    });
  }

  /** A session on the target `targetId`. */
  async attach(targetId) {
    const { sessionId } = await this.send('Target.attachToTarget', { targetId, flatten: true });
    return new Session(this, sessionId);
  }

  close() {
    this.ws.close();
  }
}

export class Session {
  constructor(cdp, id) {
    this.cdp = cdp;
    this.id = id;
  }

  send(method, params) {
    return this.cdp.send(method, params, this.id);
  }

  /** Evaluates `expression` in the target, awaiting a promise, and returns its value. */
  async evaluate(expression) {
    const { result, exceptionDetails } = await this.send('Runtime.evaluate', {
      expression,
      awaitPromise: true,
      returnByValue: true,
    });
    if (exceptionDetails) throw new Error(`evaluate failed: ${exceptionDetails.exception?.description ?? exceptionDetails.text}`);
    return result.value;
  }
}

/**
 * Starts Chrome headless with `profile` and `args`, and connects to it.
 * Resolves to {cdp, process}.
 */
export async function launch({ chrome, profile, args = [], env = process.env }) {
  const child = spawn(
    chrome,
    [
      '--headless=new',
      `--user-data-dir=${profile}`,
      '--remote-debugging-port=0',
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-sync',
      '--disable-component-update',
      '--disable-background-networking',
      '--metrics-recording-only',
      '--password-store=basic',
      '--use-mock-keychain',
      ...args,
      'about:blank',
    ],
    { env, stdio: ['ignore', 'ignore', 'pipe'] },
  );
  let stderr = '';
  child.stderr.on('data', (chunk) => {
    stderr = (stderr + chunk).slice(-4000);
  });
  try {
    const portFile = join(profile, 'DevToolsActivePort');
    for (let i = 0; i < 600 && !existsSync(portFile); i += 1) {
      if (child.exitCode !== null) throw new Error(`Chrome exited (${child.exitCode}): ${stderr}`);
      await sleep(100);
    }
    const [port, path] = readFileSync(portFile, 'utf8').trim().split('\n');
    const cdp = await Cdp.connect(`ws://127.0.0.1:${port}${path}`);
    return { cdp, child };
  } catch (error) {
    child.kill('SIGKILL');
    throw error;
  }
}
