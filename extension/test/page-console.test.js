// The console of a tab recorded without the debugger: content/page-console.js
// in a page world of its own (node:vm), and the checks src/page-console.js
// makes of what it reports.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { beforeEach, test } from 'node:test';
import vm from 'node:vm';
import { consoleEvent, droppedEvent } from '../src/page-console.js';

const SCRIPT = readFileSync(new URL('../content/page-console.js', import.meta.url), 'utf8');

/** A page: its window, its console, which records what it is called with (or runs `methods`), and the entries the script reports. */
function page(methods = {}) {
  const window = new EventTarget();
  const printed = [];
  const console = {};
  for (const name of ['log', 'info', 'warn', 'error', 'debug', 'trace', 'dir', 'dirxml', 'table', 'assert', 'clear', 'group', 'groupCollapsed', 'groupEnd']) {
    console[name] = methods[name] ?? ((...args) => printed.push([name, ...args]));
  }
  const originals = { ...console };
  class ErrorEvent extends Event {
    constructor(type, init) {
      super(type);
      Object.assign(this, init);
    }
  }
  class Node {}
  const context = vm.createContext({ window, console, EventTarget, Event, CustomEvent, ErrorEvent, Node });
  const entries = [];
  window.addEventListener('__stepcast-console', (event) => entries.push(JSON.parse(event.detail)));
  const run = (code) => vm.runInContext(code, context);
  run(SCRIPT);
  return { window, console, originals, printed, entries, context, run, ErrorEvent };
}

let p;

beforeEach(() => {
  p = page();
});

test('console calls are reported, and still printed as before', () => {
  p.console.log('total %d', 3, true);
  p.console.warn('careful');
  assert.deepEqual(p.printed, [['log', 'total %d', 3, true], ['warn', 'careful']]);
  assert.deepEqual(
    p.entries.map(({ kind, type, args }) => ({ kind, type, args })),
    [
      { kind: 'console', type: 'log', args: [{ type: 'string', value: 'total %d' }, { type: 'number', value: 3, description: '3' }, { type: 'boolean', value: true }] },
      { kind: 'console', type: 'warning', args: [{ type: 'string', value: 'careful' }] },
    ],
  );
  assert.ok(p.entries.every((entry) => Number.isFinite(entry.t)));
});

test('objects are described from their own data properties, without running getters', () => {
  let read = 0;
  p.context.value = {
    id: 3,
    name: 'x',
    nested: { deep: true },
    list: [1, 2],
    get secret() {
      read += 1;
      return 'never';
    },
  };
  p.run('console.log(value, [1, "two"], null, undefined, 10n, NaN, new Error("boom"))');
  assert.equal(read, 0);
  const [object, array, nul, undef, big, nan, error] = p.entries[0].args;
  assert.deepEqual(object.preview.properties, [
    { name: 'id', type: 'number', value: '3' },
    { name: 'name', type: 'string', value: 'x' },
    { name: 'nested', type: 'object', value: 'Object' },
    { name: 'list', type: 'object', value: 'Array(2)' },
    { name: 'secret', type: 'accessor', value: '(...)' },
  ]);
  assert.equal(array.subtype, 'array');
  assert.equal(nul.subtype, 'null');
  assert.deepEqual(undef, { type: 'undefined' });
  assert.equal(big.unserializableValue, '10n');
  assert.equal(nan.unserializableValue, 'NaN');
  assert.equal(error.subtype, 'error');
  assert.match(error.description, /^Error: boom/);
});

test('an argument that throws when looked at does not break the call', () => {
  p.run('const trap = new Proxy({}, { ownKeys() { throw new Error("no") }, getPrototypeOf() { throw new Error("no") } }); console.log("a", trap)');
  assert.deepEqual(p.printed.at(-1)[1], 'a');
});

test('only a failed assertion is reported', () => {
  p.console.assert(true, 'fine');
  p.console.assert(false, 'broken');
  assert.deepEqual(p.entries.map((entry) => [entry.type, entry.args]), [['assert', [{ type: 'string', value: 'broken' }]]]);
});

test('uncaught errors and rejections are reported, resource load failures are not', () => {
  p.window.dispatchEvent(new p.ErrorEvent('error', { message: 'Uncaught TypeError: x', filename: 'https://a.test/app.js', lineno: 4, colno: 9, error: new TypeError('x') }));
  p.window.dispatchEvent(new p.ErrorEvent('error', { message: 'Script error.', filename: '', lineno: 0, colno: 0, error: null }));
  p.window.dispatchEvent(new Event('error'));
  const rejection = new Event('unhandledrejection');
  rejection.reason = 'nope';
  p.window.dispatchEvent(rejection);
  assert.deepEqual(
    p.entries.map(({ details }) => [details.text, details.exception.type, details.lineNumber]),
    [
      ['Uncaught', 'object', 3],
      ['Uncaught', 'string', 0],
      ['Uncaught (in promise)', 'string', undefined],
    ],
  );
  assert.equal(p.entries[1].details.exception.value, 'Script error.');
});

test('running it again arms it again, without wrapping twice', () => {
  p.run(SCRIPT);
  p.console.log('once');
  assert.equal(p.entries.length, 1);
});

test('a disarm restores the console methods it wrapped and stops listening', () => {
  p.run('globalThis.__stepcastConsole.disarm()');
  for (const name of Object.keys(p.originals)) assert.equal(p.console[name], p.originals[name], name);
  p.console.log('after');
  p.window.dispatchEvent(new p.ErrorEvent('error', { message: 'late', error: new Error('late') }));
  assert.deepEqual(p.entries, []);
  assert.equal(p.run('globalThis.__stepcastConsole'), undefined);
});

test('a console method the page replaces afterwards is the page’s, and stays so after a disarm', () => {
  const own = () => {};
  p.console.log = own;
  p.console.log('not seen');
  p.run('globalThis.__stepcastConsole.disarm()');
  assert.equal(p.console.log, own);
  assert.deepEqual(p.entries, []);
});

test('a page wrapping the wrapper is still reported, until the disarm', () => {
  const wrapper = p.console.error;
  p.console.error = (...args) => wrapper(...args);
  p.console.error('through the page');
  assert.equal(p.entries.length, 1);
  p.run('globalThis.__stepcastConsole.disarm()');
  p.console.error('after');
  assert.equal(p.entries.length, 1);
});

test('what the page reports is checked and kept to what the host reads', () => {
  const now = 1_000_000;
  const [method, params, t] = consoleEvent(
    {
      kind: 'console',
      type: 'log',
      t: now - 5,
      args: [
        { type: 'string', value: 'x'.repeat(10_000) },
        { type: 'object', className: 'Object', description: 'Object', evil: 'dropped', preview: { properties: [{ name: 'a', type: 'number', value: '1', extra: 1 }] } },
        { type: 'weird' },
        ...Array.from({ length: 30 }, () => ({ type: 'number', value: 1 })),
      ],
    },
    now,
  );
  assert.equal(method, 'Runtime.consoleAPICalled');
  assert.equal(t, now - 5);
  assert.equal(params.args.length, 20);
  assert.equal(params.args[0].value.length, 4000);
  assert.deepEqual(params.args[1], {
    type: 'object',
    className: 'Object',
    description: 'Object',
    preview: { type: 'object', overflow: false, properties: [{ name: 'a', type: 'number', value: '1' }] },
  });
  assert.deepEqual(params.args[2], { type: 'undefined' });
  // A time the page made up is not taken.
  assert.equal(consoleEvent({ kind: 'console', type: 'log', args: [], t: now + 10_000 }, now)[2], undefined);
  assert.equal(consoleEvent({ kind: 'console', type: 'log', args: [], t: 0 }, now)[2], undefined);
  assert.equal(consoleEvent({ kind: 'console', type: 'evil', args: [] }), null);
  assert.equal(consoleEvent({ kind: 'console', type: 'log' }), null);
  assert.equal(consoleEvent(null), null);
  const [, exception] = consoleEvent({ kind: 'exception', details: { text: 'Uncaught', url: 'https://a.test/x.js', lineNumber: -4, exception: { type: 'string', value: 'boom' } } });
  assert.deepEqual(exception, {
    exceptionDetails: { text: 'Uncaught', exception: { type: 'string', value: 'boom' }, url: 'https://a.test/x.js', lineNumber: 0, columnNumber: 0 },
  });
  assert.match(droppedEvent(1)[1].args[0].value, /1 more console message was/);
});

test('a large typed array or array is described by its first items, quickly', () => {
  p.run('globalThis.big = new Uint8Array(3e7); big[0] = 7; globalThis.list = new Array(1e7).fill(1)');
  // Listing every key of these took seconds; their first items take next to nothing.
  const started = performance.now();
  p.run('console.log(big, list, new DataView(new ArrayBuffer(8)))');
  assert.ok(performance.now() - started < 200, `${performance.now() - started} ms`);
  const [typed, array, view] = p.entries[0].args;
  assert.equal(typed.description, 'Uint8Array(30000000)');
  assert.equal(typed.subtype, 'array');
  assert.equal(typed.preview.overflow, true);
  assert.deepEqual(typed.preview.properties[0], { name: '0', type: 'number', value: '7' });
  assert.equal(typed.preview.properties.length, 5);
  assert.equal(array.description, 'Array(10000000)');
  assert.equal(view.description, 'DataView(0)');
});

test('when the relay stops on its own, the page script stops too', () => {
  p.window.dispatchEvent(new Event('__stepcast-console-disarm'));
  for (const name of Object.keys(p.originals)) assert.equal(p.console[name], p.originals[name], name);
  assert.equal(p.run('globalThis.__stepcastConsole'), undefined);
});

test('the wrapper is named stepcast-page-console.js in stack traces, not by its extension URL', () => {
  // Chrome files a console call under the extension whose chrome-extension://
  // URL the call's top frame has, so the page's own warnings must not carry one.
  let stack = '';
  const probe = page({ error: () => (stack = new Error('probe').stack) });
  probe.run('console.error("from the page")');
  // The frame just below the probe is the one that called it: the wrapper.
  assert.match(stack.split('\n')[2], /wrapper .*\(stepcast-page-console\.js:\d+:\d+\)/);
  assert.equal(SCRIPT.trimEnd().split('\n').at(-1), '//# sourceURL=stepcast-page-console.js');
});
