import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';
import { MAX_MESSAGE_UNITS, NativeHost, fitsHost } from '../src/native-host.js';

test('messages too large for the host are refused', () => {
  assert.equal(fitsHost({ type: 'shot', data: 'x'.repeat(100) }), true);
  assert.equal(fitsHost({ type: 'shot', data: 'x'.repeat(100) }, 50), false);
  assert.equal(fitsHost({ type: 'cdp', params: { body: 'x'.repeat(100) } }, 50), false);
  assert.equal(fitsHost({ type: 'cdp', params: { body: 'x'.repeat(10) } }, 100), true);
  const cycle = { type: 'cdp' };
  cycle.params = cycle;
  assert.equal(fitsHost(cycle), false);
  // Every byte of UTF-8 the host would read, at three bytes per unit, stays under 64 MiB.
  assert.ok(MAX_MESSAGE_UNITS * 3 < 64 * 1024 * 1024);
});

let ports;
let failConnect;

/** A native messaging port; `exit` closes it the way Chrome does. */
function fakePort() {
  const port = {
    posted: [],
    disconnected: false,
    failPost: false,
    messageListeners: [],
    disconnectListeners: [],
    onMessage: { addListener: (listener) => port.messageListeners.push(listener) },
    onDisconnect: { addListener: (listener) => port.disconnectListeners.push(listener) },
    postMessage(message) {
      if (port.failPost) throw new Error('Attempting to use a disconnected port object');
      port.posted.push(message);
    },
    disconnect() {
      port.disconnected = true;
    },
    exit(lastError = 'Native host has exited.') {
      globalThis.chrome.runtime.lastError = { message: lastError };
      for (const listener of port.disconnectListeners) listener();
      globalThis.chrome.runtime.lastError = undefined;
    },
    deliver(message) {
      for (const listener of port.messageListeners) listener(message);
    },
  };
  return port;
}

beforeEach((t) => {
  ports = [];
  failConnect = null;
  globalThis.chrome = {
    runtime: {
      lastError: undefined,
      getManifest: () => ({ version: '0.1.0' }),
      connectNative(name) {
        assert.equal(name, 'dev.stepcast.host');
        if (failConnect) throw failConnect;
        const port = fakePort();
        ports.push(port);
        return port;
      },
    },
  };
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 0 });
});

function newHost() {
  const seen = { messages: [], disconnects: [] };
  const host = new NativeHost({
    onMessage: (message) => seen.messages.push(message),
    onDisconnect: (reason) => seen.disconnects.push(reason),
  });
  return { host, seen };
}

test('connecting says hello, and connecting again while connected does nothing', () => {
  const { host } = newHost();
  host.connect();
  host.connect();
  assert.equal(ports.length, 1);
  assert.deepEqual(ports[0].posted, [{ type: 'hello', version: '0.1.0', requests: true }]);
  assert.equal(host.connected, true);
  assert.equal(host.generation, 1);
});

test('messages from the host reach the handler', () => {
  const { host, seen } = newHost();
  host.connect();
  ports[0].deliver({ type: 'stop' });
  assert.deepEqual(seen.messages, [{ type: 'stop' }]);
});

test('a host that exits is reconnected with growing waits, and each connection is a new generation', (t) => {
  const { host, seen } = newHost();
  host.connect();
  ports[0].exit();
  assert.equal(host.connected, false);
  assert.equal(host.lastError, 'Native host has exited.');
  assert.deepEqual(seen.disconnects, ['Native host has exited.']);
  assert.equal(host.send({ type: 'mark' }), false);

  const waits = [];
  for (let n = 1; n <= 7; n += 1) {
    let waited = 0;
    while (ports.length === n) {
      t.mock.timers.tick(250);
      waited += 250;
    }
    waits.push(waited);
    assert.equal(host.generation, n + 1);
    ports.at(-1).exit('Specified native messaging host not found.');
  }
  assert.deepEqual(waits, [1000, 2000, 4000, 8000, 16000, 30000, 30000]);
  assert.equal(host.lastError, 'Specified native messaging host not found.');
});

test('a connection that stayed up a while retries quickly when it ends', (t) => {
  const { host } = newHost();
  host.connect();
  for (let n = 0; n < 4; n += 1) {
    ports.at(-1).exit();
    t.mock.timers.tick(30000);
  }
  // Up for longer than the longest wait: healthy, so the wait starts over.
  t.mock.timers.tick(60000);
  const before = ports.length;
  ports.at(-1).exit();
  t.mock.timers.tick(999);
  assert.equal(ports.length, before);
  t.mock.timers.tick(1);
  assert.equal(ports.length, before + 1);
});

test('a host that cannot be started is retried', (t) => {
  const { host } = newHost();
  failConnect = new Error('Access to the specified native messaging host is forbidden.');
  host.connect();
  assert.equal(host.connected, false);
  assert.equal(host.lastError, 'Access to the specified native messaging host is forbidden.');
  failConnect = null;
  t.mock.timers.tick(1000);
  assert.equal(host.connected, true);
  assert.equal(host.generation, 1);
});

test('connecting while a retry waits connects now, and only once', (t) => {
  const { host } = newHost();
  host.connect();
  ports[0].exit();
  // The browser started, say: background.js connects at once.
  host.connect();
  assert.equal(ports.length, 2);
  t.mock.timers.tick(60000);
  assert.equal(ports.length, 2);
});

test('a port that breaks on send ends once, however Chrome reports it after', () => {
  const { host, seen } = newHost();
  host.connect();
  ports[0].failPost = true;
  assert.equal(host.send({ type: 'mark', session: 's', t: 1, text: 'x' }), false);
  assert.equal(host.connected, false);
  assert.equal(ports[0].disconnected, true);
  ports[0].exit();
  assert.equal(seen.disconnects.length, 1);
});

test('an old port closing does not end the new connection', (t) => {
  const { host, seen } = newHost();
  host.connect();
  ports[0].failPost = true;
  host.send({ type: 'mark' });
  t.mock.timers.tick(1000);
  assert.equal(ports.length, 2);
  ports[0].exit();
  assert.equal(host.connected, true);
  assert.equal(host.generation, 2);
  assert.equal(seen.disconnects.length, 1);
});

test('a message too large for the host is dropped, and the port stays open', () => {
  const { host } = newHost();
  host.connect();
  const warn = console.warn;
  console.warn = () => {};
  try {
    assert.equal(host.send({ type: 'shot', session: 's', t: 1, label: 'end', data: 'x'.repeat(MAX_MESSAGE_UNITS) }), false);
  } finally {
    console.warn = warn;
  }
  assert.equal(host.connected, true);
  assert.equal(ports[0].posted.length, 1);
});
