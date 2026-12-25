// Reports the page's console calls and uncaught errors while its tab is
// recorded without the debugger (see src/page-console.js). Runs in the
// page's own (MAIN) world, the only place that sees the page's console, and
// hands each call to content/console-relay.js in the extension's isolated
// world, which sends it on to the service worker.
//
// Each console method is wrapped: the wrapper reports the call, then calls
// the method it replaced, so the page and DevTools see the same as before
// (DevTools names stepcast-page-console.js as the caller, though: see the
// sourceURL comment at the end). A page that replaces a console method after
// this ran is not seen through that method; a page that replaced one before
// keeps its own, wrapped. Arguments are described the way the DevTools
// Protocol does (Runtime.RemoteObject), so the host's
// redaction and the report treat them as they treat the debugger's. Only
// what is cheap is read: a few own data properties, not their getters, no
// deeper than one level. (A proxy's traps or a constructor's name can still
// run the page's code, in the page's own world.)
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
  /** The event the relay fires when it stops on its own (its extension is gone): this stops too. */
  const RELAY_GONE = '__stepcast-console-disarm';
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
  const hasOwn = Object.prototype.hasOwnProperty;
  const isArray = Array.isArray;
  const isView = ArrayBuffer.isView;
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
    if (isArray(value) || isView(value)) {
      // A typed array, or a DataView, which has no indices: its first items, never all its keys.
      const length = typeof value.length === 'number' ? value.length : 0;
      const name = isArray(value) ? 'Array' : tag;
      return { type: 'object', subtype: 'array', className: name, description: `${name}(${length})`, preview: items(value, length) };
    }
    if (value instanceof Node) {
      return { type: 'object', subtype: 'node', className: tag, description: safeString(value.nodeName).toLowerCase() };
    }
    return { type: 'object', className: tag, description: tag, preview: preview(value) };
  }

  /** `name: message` and the stack, read as data, never through a getter. */
  function errorText(error) {
    const stack = describeProperty(error, 'stack');
    if (typeof stack?.value === 'string') return clip(stack.value);
    const message = describeProperty(error, 'message');
    const name = typeof error.constructor?.name === 'string' ? error.constructor.name : 'Error';
    return typeof message?.value === 'string' ? clip(`${name}: ${message.value}`) : name;
  }

  /** One property of `value` as a preview entry, read as data, never through a getter. */
  function property(value, name) {
    const found = describeProperty(value, name);
    if (!found || !('value' in found)) return { name, type: 'accessor', value: '(...)' };
    return { name, ...short(found.value) };
  }

  /**
   * The first own enumerable properties of an object. (for…in still
   * gathers every key before the loop starts, so a huge dictionary costs
   * time in proportion; arrays and typed arrays, the usual huge values, are
   * read by index instead.)
   */
  function preview(value) {
    const properties = [];
    let overflow = false;
    try {
      for (const name in value) {
        if (!hasOwn.call(value, name)) continue;
        if (properties.length === MAX_PROPERTIES) {
          overflow = true;
          break;
        }
        properties.push(property(value, name));
      }
    } catch {
      // A proxy that throws: what was read so far.
    }
    return { type: 'object', overflow, properties };
  }

  /** The first items of an array or typed array, by index: its keys are never listed. */
  function items(value, length) {
    const properties = [];
    try {
      for (let i = 0; i < Math.min(length, MAX_PROPERTIES); i += 1) properties.push(property(value, String(i)));
    } catch {
      // A proxy that throws: what was read so far.
    }
    return { type: 'object', subtype: 'array', overflow: length > MAX_PROPERTIES, properties };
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
    window.addEventListener(RELAY_GONE, disarm, true);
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
    window.removeEventListener(RELAY_GONE, disarm, true);
    delete globalThis[KEY];
  }

  Object.defineProperty(globalThis, KEY, { value: { arm, disarm }, configurable: true });
  arm();
})();

// Names this script in stack traces. A console call's top frame is the
// wrapper above, and Chrome files every warning and error it sees under the
// extension whose chrome-extension:// URL that frame's script has: without a
// name of its own, every warning and error the page logs while it is recorded
// without the debugger is listed as stepcast's on chrome://extensions. A name
// that is not an extension URL leaves them the page's, in DevTools only.
// This script never logs itself, and its own uncaught errors still carry its
// extension URL (unless DevTools is capturing their stack), so none of
// stepcast's errors leave the list.
//# sourceURL=stepcast-page-console.js
