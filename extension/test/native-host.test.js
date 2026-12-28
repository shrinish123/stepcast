import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';
import { PROTOCOL } from '../src/messages.js';
import { HOST_HELLO_WAIT_MS, HOST_NOT_ANSWERED, MAX_MESSAGE_UNITS, NO_HOST_HELLO, NativeHost, fitsHost, hostMismatch } from '../src/native-host.js';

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
  assert.deepEqual(ports[0].posted, [{ type: 'hello', version: '0.1.0', protocol: PROTOCOL, requests: true }]);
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

test("the host's hello is kept for the connection, not handed on", () => {
  const { host, seen } = newHost();
  host.connect();
  assert.equal(host.mismatch, null, 'it may still answer');
  ports[0].deliver({ type: 'hello', protocol: PROTOCOL, version: '0.1.0' });
  assert.deepEqual(seen.messages, []);
  assert.equal(host.mismatch, null);
  // A new connection is a new host, which has to say hello again.
  ports[0].exit();
  host.connect();
  assert.equal(host.hostHello, null);
});

test('a host of another protocol does not match, and the words say which side to update', () => {
  const { host } = newHost();
  host.connect();
  ports[0].deliver({ type: 'hello', protocol: PROTOCOL - 1, version: '0.0.9' });
  assert.equal(host.mismatch, hostMismatch(PROTOCOL - 1));
  assert.match(host.mismatch, /stepcast app is older than this extension .*cargo install --path \./);
  ports[0].deliver({ type: 'hello', protocol: PROTOCOL + 1, version: '0.3.0' });
  assert.match(host.mismatch, /this stepcast extension is older than the stepcast app .*the folder chrome:\/\/extensions loads stepcast from is out of date\. Update it .*then click Reload on stepcast/);
  // One this extension cannot read is from a host it does not match either.
  ports[0].deliver({ type: 'hello', protocol: 'two' });
  assert.equal(host.mismatch, hostMismatch(0));
});

test('a host that has not answered the hello in time is older than the field', async (t) => {
  const { host } = newHost();
  host.connect();
  const why = host.whyIncompatible();
  t.mock.timers.tick(HOST_HELLO_WAIT_MS - 1);
  assert.equal(host.mismatch, null);
  t.mock.timers.tick(1);
  assert.equal(await why, NO_HOST_HELLO);
  assert.equal(host.helloWaiters.length, 0);
  // Its hello, should it come late after all, settles it.
  ports[0].deliver({ type: 'hello', protocol: PROTOCOL, version: '0.1.0' });
  assert.equal(await host.whyIncompatible(), null);
});

test('a forwarded start is decided by whether the hello came, with no wait', async () => {
  const { host } = newHost();
  host.connect();
  assert.equal(host.waiting, true);
  assert.equal(await host.whyIncompatible({ forwarded: true }), NO_HOST_HELLO);
  assert.equal(host.helloWaiters.length, 0);
  ports[0].deliver({ type: 'hello', protocol: PROTOCOL, version: '0.1.0' });
  assert.equal(host.waiting, false);
  assert.equal(await host.whyIncompatible({ forwarded: true }), null);
  ports[0].deliver({ type: 'hello', protocol: PROTOCOL + 1, version: '0.3.0' });
  assert.equal(await host.whyIncompatible({ forwarded: true }), hostMismatch(PROTOCOL + 1));
});

test('the popup waits long enough for a host slow to start', (t) => {
  const { host } = newHost();
  host.connect();
  assert.ok(HOST_HELLO_WAIT_MS >= 10000, 'a debug binary on a busy machine can take over 2 s');
  t.mock.timers.tick(5000);
  assert.equal(host.mismatch, null);
  assert.equal(host.waiting, true);
  assert.match(HOST_NOT_ANSWERED, /has not answered yet/);
  ports[0].exit();
  assert.equal(host.waiting, false, 'nothing connected: nothing to wait for');
});

test('a start waiting for the hello goes on as soon as it comes, or the connection ends', async () => {
  const { host } = newHost();
  host.connect();
  const why = host.whyIncompatible();
  ports[0].deliver({ type: 'hello', protocol: PROTOCOL, version: '0.1.0' });
  assert.equal(await why, null);
  ports[0].exit();
  host.connect();
  const ended = host.whyIncompatible();
  ports[1].exit();
  // Nothing is connected: the recorder says so itself.
  assert.equal(await ended, null);
  assert.equal(host.helloWaiters.length, 0);
});

test('a hello from an old port is not taken for the new connection', (t) => {
  const { host } = newHost();
  host.connect();
  ports[0].exit();
  t.mock.timers.tick(1000);
  assert.equal(ports.length, 2);
  ports[0].deliver({ type: 'hello', protocol: PROTOCOL, version: '0.1.0' });
  assert.equal(host.hostHello, null);
});

test('a message that is surely small enough is not serialised to measure it', (t) => {
  const stringify = t.mock.method(JSON, 'stringify');
  assert.equal(fitsHost({ type: 'cdp', params: { body: 'x'.repeat(1000), list: [1, null, true] } }), true);
  assert.equal(stringify.mock.callCount(), 0);
  // Near the limit the bound cannot tell, and the message is measured.
  assert.equal(fitsHost({ type: 'cdp', params: { body: 'x'.repeat(100) } }, 200), true);
  assert.equal(stringify.mock.callCount(), 1);
});
