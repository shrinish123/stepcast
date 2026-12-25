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
// what is cheap is read: own data properties, not their getters (up to
// MAX_PROPERTIES of an argument, and MAX_NESTED of each object or array one
// of them holds, as the debugger's previews go one level down), and no more
// than PREVIEW_BUDGET characters of them per call, so one call stays a
// message the relay passes on. (A proxy's traps or a constructor's name can
// still run the page's code, in the page's own world.)
//
// The stack of an error, a warning, a trace and a failed assertion is read
// too (from an Error made in the wrapper, its own frames left out), and that
// of an uncaught error (read as data, as its text is), as the debugger's
// stackTrace: at most MAX_FRAMES frames, with lines and columns counted from
// 0 as the debugger counts them.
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
  /** Properties previewed of an argument, and of an object or array one of them holds. */
  const MAX_PROPERTIES = 100;
  const MAX_NESTED = 10;
  /**
   * Levels of objects inside a logged one that are previewed: none. Each
   * object read is a Proxy's traps run if it is one, the page's own code;
   * the debugger, which reads without running any, previews deeper.
   */
  const MAX_LEVELS = 0;
  /** Characters a preview value takes at most, at the top and one level down (DevTools cuts them shorter). */
  const MAX_PREVIEW_STRING = 1000;
  const MAX_NESTED_STRING = 100;
  /**
   * Characters of property names and values one call previews at most, all
   * its arguments together: past it, previews say they overflow. Keeps the
   * entry under the relay's MAX_ENTRY with the arguments' own text.
   */
  const PREVIEW_BUDGET = 96 * 1024;
  /** Stack frames reported at most, and the length of the stack text read. */
  const MAX_FRAMES = 20;
  const MAX_STACK_TEXT = 20000;
  /** The console methods whose call reports its stack, as DevTools shows it. */
  const STACK_TYPES = new Set(['error', 'warn', 'trace', 'assert']);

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
  const NativeError = Error;
  /** V8's getter of an error's `stack`, which every error of this world shares, or undefined where it is a data property. */
  const STACK_GETTER = describeProperty(new NativeError(), 'stack')?.get;
  const parseInt10 = Number.parseInt;

  /** One V8 stack line: `    at fn (url:line:col)` or `    at url:line:col`. */
  const FRAME = /^\s*at (?:(.*?) \()?(.+?):(\d+):(\d+)\)?$/;

  let armed = true;
  /** Whether a report is being made, so a console call it causes is not reported again. */
  let reporting = false;
  /** Characters of previews the call being reported may still take (see PREVIEW_BUDGET). */
  let budget = PREVIEW_BUDGET;

  /** Reports the entry `describe` returns; nothing the page passed can make it throw. */
  function send(describe) {
    if (!armed || reporting) return;
    reporting = true;
    budget = PREVIEW_BUDGET;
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

  /**
   * The stack text of `error`, or undefined: its own `stack`, read as data,
   * or through V8's own getter, which recent versions give errors instead of
   * a data property (it can run the page's Error.prepareStackTrace, as
   * DevTools reading the stack does); never through a getter of the page's.
   */
  function stackText(error) {
    try {
      const stack = describeProperty(error, 'stack');
      if (!stack) return undefined;
      const text = 'value' in stack ? stack.value : stack.get === STACK_GETTER && STACK_GETTER ? STACK_GETTER.call(error) : undefined;
      return typeof text === 'string' ? text : undefined;
    } catch {
      return undefined;
    }
  }

  /** `name: message` and the stack, read as data, never through a getter of the page's. */
  function errorText(error) {
    const stack = stackText(error);
    if (stack !== undefined) return clip(stack);
    const message = describeProperty(error, 'message');
    const name = typeof error.constructor?.name === 'string' ? error.constructor.name : 'Error';
    return typeof message?.value === 'string' ? clip(`${name}: ${message.value}`) : name;
  }

  /**
   * One property of `value` as a preview entry, read as data, never through
   * a getter, or null once the call's budget is spent. An object or array
   * it holds is previewed too (`valuePreview`), down to MAX_LEVELS levels
   * below the logged one (`depth` is 0 for its own properties).
   */
  function property(value, name, depth) {
    const nested = depth > 0;
    if (budget <= 0) return null;
    const found = describeProperty(value, name);
    let entry;
    if (!found || !('value' in found)) {
      entry = { name, type: 'accessor', value: '(...)' };
    } else {
      entry = { name, ...short(found.value, nested ? MAX_NESTED_STRING : MAX_PREVIEW_STRING) };
      if (depth < MAX_LEVELS && isPreviewed(found.value)) {
        // Charged first, so the nested preview cannot spend what this entry needs.
        budget -= name.length + entry.value.length + 32;
        entry.valuePreview = inner(found.value, depth + 1);
        return entry;
      }
    }
    budget -= name.length + entry.value.length + 32;
    return entry;
  }

  /** Whether a property's value gets a preview of its own: a plain object or an array, not an error, node or function. */
  function isPreviewed(value) {
    if (value === null || typeof value !== 'object') return false;
    try {
      return !(value instanceof Error) && !(value instanceof Node);
    } catch {
      return false;
    }
  }

  /** The preview of an object or array a property holds, a level down, as CDP's ObjectPreview. */
  function inner(value, depth) {
    if (isArray(value) || isView(value)) {
      const length = typeof value.length === 'number' ? value.length : 0;
      const name = isArray(value) ? 'Array' : tagOf(value);
      return { ...items(value, length, MAX_NESTED, depth), description: `${name}(${length})` };
    }
    return { ...preview(value, MAX_NESTED, depth), description: tagOf(value) };
  }

  function tagOf(value) {
    try {
      return toString.call(value).slice(8, -1);
    } catch {
      return 'Object';
    }
  }

  /**
   * The first own enumerable properties of an object, `limit` at most.
   * (for…in still gathers every key before the loop starts, so a huge
   * dictionary costs time in proportion, and at most MAX_PROPERTIES of them
   * are read; arrays and typed arrays, the usual huge values, are read by
   * index instead.)
   */
  function preview(value, limit = MAX_PROPERTIES, depth = 0) {
    const properties = [];
    let overflow = false;
    try {
      for (const name in value) {
        if (!hasOwn.call(value, name)) continue;
        if (properties.length === limit) {
          overflow = true;
          break;
        }
        const entry = property(value, name, depth);
        if (entry === null) {
          overflow = true;
          break;
        }
        properties.push(entry);
      }
    } catch {
      // A proxy that throws: what was read so far.
    }
    return { type: 'object', overflow, properties };
  }

  /** The first items of an array or typed array, by index: its keys are never listed. */
  function items(value, length, limit = MAX_PROPERTIES, depth = 0) {
    const properties = [];
    let overflow = length > limit;
    try {
      for (let i = 0; i < Math.min(length, limit); i += 1) {
        const entry = property(value, String(i), depth);
        if (entry === null) {
          overflow = true;
          break;
        }
        properties.push(entry);
      }
    } catch {
      // A proxy that throws: what was read so far.
    }
    return { type: 'object', subtype: 'array', overflow, properties };
  }

  /** A property's value as a preview shows it, its text `max` characters at most. */
  function short(value, max) {
    const cut = (text) => (text.length > max ? text.slice(0, max) : text);
    if (value === null) return { type: 'object', subtype: 'null', value: 'null' };
    if (typeof value === 'object') {
      if (isArray(value)) return { type: 'object', subtype: 'array', value: `Array(${value.length})` };
      if (isView(value)) return { type: 'object', subtype: 'array', value: `${tagOf(value)}(${typeof value.length === 'number' ? value.length : 0})` };
      try {
        if (value instanceof Error) return { type: 'object', subtype: 'error', value: cut(errorText(value).split('\n')[0]) };
        if (value instanceof Node) return { type: 'object', subtype: 'node', value: cut(safeString(value.nodeName).toLowerCase()) };
      } catch {
        // A proxy that throws.
      }
      return { type: 'object', value: cut(tagOf(value)) };
    }
    if (typeof value === 'function') return { type: 'function', value: 'ƒ' };
    return { type: typeof value, value: cut(safeString(value)) };
  }

  /**
   * The frames of a V8 stack text, as the debugger's StackTrace, without
   * those of this script; undefined when it has none.
   */
  function stackTrace(stack) {
    if (typeof stack !== 'string') return undefined;
    const callFrames = [];
    for (const line of stack.slice(0, MAX_STACK_TEXT).split('\n')) {
      if (callFrames.length === MAX_FRAMES) break;
      const frame = FRAME.exec(line);
      if (!frame || frame[2] === OWN_URL) continue;
      callFrames.push({
        functionName: clip((frame[1] ?? '').replace(/^(?:async |new )/, '')),
        url: clip(frame[2]),
        lineNumber: Math.max(0, parseInt10(frame[3], 10) - 1),
        columnNumber: Math.max(0, parseInt10(frame[4], 10) - 1),
      });
    }
    return callFrames.length > 0 ? { callFrames } : undefined;
  }

  /** The stack of the console call being reported: an Error made here, deep enough for this script's own frames too. */
  function callStack() {
    const limit = NativeError.stackTraceLimit;
    try {
      NativeError.stackTraceLimit = MAX_FRAMES + 8;
      return stackTrace(new NativeError().stack);
    } catch {
      return undefined;
    } finally {
      try {
        NativeError.stackTraceLimit = limit;
      } catch {
        // A frozen Error.
      }
    }
  }

  /** The stack an uncaught error carries, read as errorText reads it. */
  function errorStack(error) {
    if (error === null || (typeof error !== 'object' && typeof error !== 'function')) return undefined;
    return stackTrace(stackText(error));
  }

  /** The address this script has in stack traces (its sourceURL), so its own frames are left out. */
  const OWN_URL = (() => {
    try {
      const frame = FRAME.exec(new NativeError().stack.split('\n').find((line) => FRAME.test(line)) ?? '');
      return frame ? frame[2] : 'stepcast-page-console.js';
    } catch {
      return 'stepcast-page-console.js';
    }
  })();

  const args = (list) => Array.prototype.slice.call(list, 0, MAX_ARGS).map(remote);

  /** The DevTools Protocol's names for the console methods whose name differs. */
  const TYPES = { warn: 'warning', group: 'startGroup', groupCollapsed: 'startGroupCollapsed', groupEnd: 'endGroup' };

  /** The wrappers in place, by method, with the methods they replaced. */
  const wrapped = new Map();

  function wrap(name) {
    const original = console[name];
    if (typeof original !== 'function' || wrapped.has(name)) return;
    const withStack = STACK_TYPES.has(name);
    const entry = (type, list) => {
      const reported = { kind: 'console', type, args: args(list) };
      const stack = withStack ? callStack() : undefined;
      if (stack) reported.stackTrace = stack;
      return reported;
    };
    const wrapper = function (...values) {
      if (name === 'assert') {
        // Only a failed assertion prints.
        if (!values[0]) send(() => entry('assert', values.slice(1)));
      } else {
        send(() => entry(TYPES[name] ?? name, values));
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
    send(() => {
      const details = {
        text: 'Uncaught',
        url: safeString(event.filename ?? ''),
        lineNumber: Math.max(0, (event.lineno || 1) - 1),
        columnNumber: Math.max(0, (event.colno || 1) - 1),
        // A script of another origin gives no error, only "Script error.".
        exception: event.error == null ? { type: 'string', value: safeString(event.message) } : remote(event.error),
      };
      const stack = errorStack(event.error);
      if (stack) details.stackTrace = stack;
      return { kind: 'exception', details };
    });
  }

  function onRejection(event) {
    send(() => {
      const details = { text: 'Uncaught (in promise)', exception: remote(event.reason) };
      const stack = errorStack(event.reason);
      if (stack) details.stackTrace = stack;
      return { kind: 'exception', details };
    });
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
