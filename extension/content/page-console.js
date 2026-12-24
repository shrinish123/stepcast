// Reports the page's console calls and uncaught errors while its tab is
// recorded without the debugger (see src/page-console.js). Runs in the
// page's own (MAIN) world, the only place that sees the page's console, and
// hands each call to content/console-relay.js in the extension's isolated
// world, which sends it on to the service worker.
//
// Each console method is wrapped: the wrapper reports the call, then calls
// the method it replaced, so the page and DevTools see the same as before
// (DevTools names this file as the caller, though). A page that replaces a
// console method after this ran is not seen through that method; a page that
// replaced one before keeps its own, wrapped. Arguments are described the
// way the DevTools Protocol does (Runtime.RemoteObject), so the host's
// redaction and the report treat them as they treat the debugger's. Only
// what is cheap and has no side effects is read: own data properties, never
// getters, a few of them, and no deeper than one level.
//
// The page can see and call this script, as it shares its world: what it
// reports is no more than what the page could log itself. A disarm, from the
// recorder when the recording ends or the debugger is back, restores every
// console method still wrapped and removes the listeners.
(() => {
  const KEY = '__stepcastConsole';
  const previous = globalThis[KEY];
  if (previous) {
    previous.arm();
    return;
  }

  /** The event the relay listens for, with the entry as JSON in `detail`. */
  const EVENT = '__stepcast-console';
  const METHODS = ['log', 'info', 'warn', 'error', 'debug', 'trace', 'dir', 'dirxml', 'table', 'assert', 'clear', 'group', 'groupCollapsed', 'groupEnd'];
  const MAX_ARGS = 20;
  const MAX_STRING = 4000;
  const MAX_PROPERTIES = 5;

  // Taken now, so a page that replaces them later cannot break the reports.
  const stringify = JSON.stringify;
  const dispatch = EventTarget.prototype.dispatchEvent;
  const Custom = CustomEvent;
  const toString = Object.prototype.toString;
  const describeProperty = Object.getOwnPropertyDescriptor;
  const ownKeys = Object.keys;
  const isArray = Array.isArray;
  const now = Date.now;

  let armed = true;
  /** Whether a report is being made, so a console call it causes is not reported again. */
  let reporting = false;

  /** Reports the entry `describe` returns; nothing the page passed can make it throw. */
  function send(describe) {
    if (!armed || reporting) return;
    reporting = true;
    try {
      dispatch.call(window, new Custom(EVENT, { detail: stringify({ ...describe(), t: now() }) }));
    } catch {
      // A value that cannot be described: the call goes unreported.
    } finally {
      reporting = false;
    }
  }

  const clip = (text) => (text.length > MAX_STRING ? text.slice(0, MAX_STRING) : text);

  function safeString(value) {
    try {
      return clip(String(value));
    } catch {
      return '';
    }
  }

  /** `value` as a Runtime.RemoteObject, without calling any code of the page's. */
  function remote(value) {
    switch (typeof value) {
      case 'string':
        return { type: 'string', value: clip(value) };
      case 'number':
        return Number.isFinite(value) && !Object.is(value, -0)
          ? { type: 'number', value, description: String(value) }
          : { type: 'number', unserializableValue: String(Object.is(value, -0) ? '-0' : value), description: String(value) };
      case 'boolean':
        return { type: 'boolean', value };
      case 'undefined':
        return { type: 'undefined' };
      case 'bigint':
        return { type: 'bigint', unserializableValue: `${value}n`, description: `${value}n` };
      case 'symbol':
        return { type: 'symbol', description: safeString(value.description ?? '') };
      case 'function':
        return { type: 'function', className: 'Function', description: `ƒ ${safeString(value.name)}()` };
      default:
        return object(value);
    }
  }

  function object(value) {
    if (value === null) return { type: 'object', subtype: 'null', value: null };
    let tag = 'Object';
    try {
      tag = toString.call(value).slice(8, -1);
    } catch {
      // A proxy that throws.
    }
    if (value instanceof Error) {
      return { type: 'object', subtype: 'error', className: tag, description: errorText(value) };
    }
    if (isArray(value)) {
      return { type: 'object', subtype: 'array', className: 'Array', description: `Array(${value.length})`, preview: preview(value, true) };
    }
    if (value instanceof Node) {
      return { type: 'object', subtype: 'node', className: tag, description: safeString(value.nodeName).toLowerCase() };
    }
    return { type: 'object', className: tag, description: tag, preview: preview(value, false) };
  }

  /** `name: message` and the stack, read as data, never through a getter. */
  function errorText(error) {
    const stack = describeProperty(error, 'stack');
    if (typeof stack?.value === 'string') return clip(stack.value);
    const message = describeProperty(error, 'message');
    const name = typeof error.constructor?.name === 'string' ? error.constructor.name : 'Error';
    return typeof message?.value === 'string' ? clip(`${name}: ${message.value}`) : name;
  }

  /** The first own data properties of an object or array, each as one short value. */
  function preview(value, array) {
    let keys;
    try {
      keys = ownKeys(value);
    } catch {
      return undefined;
    }
    const properties = [];
    for (const name of keys) {
      if (properties.length === MAX_PROPERTIES) break;
      let property;
      try {
        property = describeProperty(value, name);
      } catch {
        continue;
      }
      if (!property || !('value' in property)) {
        properties.push({ name, type: 'accessor', value: '(...)' });
        continue;
      }
      properties.push({ name, ...short(property.value) });
    }
    return { type: 'object', subtype: array ? 'array' : undefined, overflow: keys.length > MAX_PROPERTIES, properties };
  }

  function short(value) {
    if (value === null) return { type: 'object', subtype: 'null', value: 'null' };
    if (typeof value === 'object') return { type: 'object', value: isArray(value) ? `Array(${value.length})` : 'Object' };
    if (typeof value === 'function') return { type: 'function', value: 'ƒ' };
    return { type: typeof value, value: safeString(value) };
  }

  const args = (list) => Array.prototype.slice.call(list, 0, MAX_ARGS).map(remote);

  /** The DevTools Protocol's names for the console methods whose name differs. */
  const TYPES = { warn: 'warning', group: 'startGroup', groupCollapsed: 'startGroupCollapsed', groupEnd: 'endGroup' };

  /** The wrappers in place, by method, with the methods they replaced. */
  const wrapped = new Map();

  function wrap(name) {
    const original = console[name];
    if (typeof original !== 'function' || wrapped.has(name)) return;
    const wrapper = function (...values) {
      if (name === 'assert') {
        // Only a failed assertion prints.
        if (!values[0]) send(() => ({ kind: 'console', type: 'assert', args: args(values.slice(1)) }));
      } else {
        send(() => ({ kind: 'console', type: TYPES[name] ?? name, args: args(values) }));
      }
      return original.apply(this, values);
    };
    try {
      console[name] = wrapper;
      wrapped.set(name, { wrapper, original });
    } catch {
      // A frozen console.
    }
  }

  function onError(event) {
    // Resource load failures reach a capturing listener on window too; they are not exceptions.
    if (!(event instanceof ErrorEvent)) return;
    send(() => ({
      kind: 'exception',
      details: {
        text: 'Uncaught',
        url: safeString(event.filename ?? ''),
        lineNumber: Math.max(0, (event.lineno || 1) - 1),
        columnNumber: Math.max(0, (event.colno || 1) - 1),
        // A script of another origin gives no error, only "Script error.".
        exception: event.error == null ? { type: 'string', value: safeString(event.message) } : remote(event.error),
      },
    }));
  }

  function onRejection(event) {
    send(() => ({ kind: 'exception', details: { text: 'Uncaught (in promise)', exception: remote(event.reason) } }));
  }

  function arm() {
    armed = true;
    for (const name of METHODS) wrap(name);
    window.addEventListener('error', onError, true);
    window.addEventListener('unhandledrejection', onRejection, true);
  }

  function disarm() {
    armed = false;
    for (const [name, { wrapper, original }] of wrapped) {
      // A method the page replaced since is the page's to keep.
      try {
        if (console[name] === wrapper) console[name] = original;
      } catch {
        // A frozen console.
      }
    }
    wrapped.clear();
    window.removeEventListener('error', onError, true);
    window.removeEventListener('unhandledrejection', onRejection, true);
    delete globalThis[KEY];
  }

  Object.defineProperty(globalThis, KEY, { value: { arm, disarm }, configurable: true });
  arm();
})();
