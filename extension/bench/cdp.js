// A small DevTools Protocol client, with flattened sessions, so the
// benchmark needs no dependency. It talks to Chrome over the pipe of
// --remote-debugging-pipe (file descriptors 3 and 4, messages ended by a
// NUL byte), not a port: when this process ends, however it ends, the pipe
// closes and Chrome exits with it, and its native host with Chrome.

import { spawn } from 'node:child_process';
import { homedir } from 'node:os';
import { join } from 'node:path';

/** The Chrome for Testing that Playwright downloads, used unless CHROME names another. */
export const DEFAULT_CHROME = join(
  homedir(),
  'Library/Caches/ms-playwright/chromium-1259/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing',
);

/** How long a command may go unanswered before it fails, so a hung browser cannot hang a run. */
const COMMAND_TIMEOUT_MS = 120000;

export class Cdp {
  /**
   * @param {import('node:stream').Writable} input Chrome's fd 3, which it reads commands from
   * @param {import('node:stream').Readable} output Chrome's fd 4, which it writes answers and events to
   */
  constructor(input, output) {
    this.input = input;
    this.nextId = 1;
    /** @type {Map<number, {resolve: Function, reject: Function, method: string}>} */
    this.pending = new Map();
    /** @type {Set<(message: object) => void>} */
    this.listeners = new Set();
    let partial = [];
    output.on('data', (chunk) => {
      let from = 0;
      for (let end = chunk.indexOf(0); end !== -1; end = chunk.indexOf(0, from)) {
        partial.push(chunk.subarray(from, end));
        this.received(JSON.parse(Buffer.concat(partial).toString('utf8')));
        partial = [];
        from = end + 1;
      }
      if (from < chunk.length) partial.push(chunk.subarray(from));
    });
    output.on('close', () => this.closed());
    input.on('error', () => this.closed());
  }

  closed() {
    for (const { reject, method, timer } of this.pending.values()) {
      clearTimeout(timer);
      reject(new Error(`connection closed during ${method}`));
    }
    this.pending.clear();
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
      this.input.write(`${JSON.stringify(message)}\0`);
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
    this.input.end();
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
      '--remote-debugging-pipe',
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
    { env, stdio: ['ignore', 'ignore', 'pipe', 'pipe', 'pipe'] },
  );
  let stderr = '';
  child.stderr.on('data', (chunk) => {
    stderr = (stderr + chunk).slice(-4000);
  });
  const cdp = new Cdp(child.stdio[3], child.stdio[4]);
  try {
    // Answered once the browser is up; a browser that exits first fails the launch.
    const exited = new Promise((_, reject) => child.once('exit', (code) => reject(new Error(`Chrome exited (${code}): ${stderr}`))));
    exited.catch(() => {});
    await Promise.race([cdp.send('Browser.getVersion'), exited]);
    return { cdp, child };
  } catch (error) {
    child.kill('SIGKILL');
    throw error;
  }
}
