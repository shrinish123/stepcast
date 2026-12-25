// The console of a tab recorded without the debugger. The debugger's
// Runtime domain sees every console call and uncaught error in the page;
// without it, content/page-console.js wraps the console methods in the
// page's own world and listens for `error` and `unhandledrejection`, and
// content/console-relay.js sends what it reports to the service worker.
// What arrives is checked here and turned into the Runtime.consoleAPICalled
// and Runtime.exceptionThrown events the host already redacts, so the same
// redaction rules apply to it.
//
// What it misses next to the debugger: calls made before it was injected
// (at the page's idle time) and through console methods the page replaces
// later; the browser's own messages (Log.entryAdded: blocked requests,
// security warnings); the stack of a log, info or debug call (errors,
// warnings, traces and failed assertions have theirs); properties past
// MAX_PROPERTIES, and anything deeper than one level, which the debugger's
// previews do not hold either, but DevTools could still expand.

import { TimeoutError, withTimeout } from './timing.js';

export const CONSOLE_RELAY = 'content/console-relay.js';
export const PAGE_CONSOLE = 'content/page-console.js';
/** Reports the bodies of the page's fetch() and XMLHttpRequest responses (see src/network-log.js), through the same relay. */
export const PAGE_NETWORK = 'content/page-network.js';

/** Runtime.consoleAPICalled types the page script reports. */
const CONSOLE_TYPES = new Set([
  'log', 'debug', 'info', 'error', 'warning', 'dir', 'dirxml', 'table', 'trace', 'clear',
  'startGroup', 'startGroupCollapsed', 'endGroup', 'assert',
]);
const MAX_ARGS = 20;
const MAX_TEXT = 4000;
/** Properties of a preview, and of the preview of a value a property holds, as page-console.js reads them. */
const MAX_PROPERTIES = 100;
const MAX_NESTED_PROPERTIES = 10;
/** Levels of nested previews kept below a logged object, as content/page-console.js sends them. */
const MAX_LEVELS = 3;
const MAX_FRAMES = 20;
const MAX_FRAME_TEXT = 2000;
/** Entries taken from one batch; a page script sends no more than this. */
export const MAX_ENTRIES = 200;

const REMOTE_TYPES = new Set(['object', 'function', 'undefined', 'string', 'number', 'boolean', 'symbol', 'bigint', 'accessor']);
const SUBTYPES = new Set(['array', 'null', 'node', 'error']);

const text = (value) => (typeof value === 'string' ? value.slice(0, MAX_TEXT) : undefined);

/** A Runtime.RemoteObject from the page, with only the fields the host and the report read. */
function remoteObject(value) {
  if (!value || typeof value !== 'object' || !REMOTE_TYPES.has(value.type)) return { type: 'undefined' };
  const object = { type: value.type };
  if (SUBTYPES.has(value.subtype)) object.subtype = value.subtype;
  if (typeof value.value === 'string') object.value = value.value.slice(0, MAX_TEXT);
  else if (typeof value.value === 'number' || typeof value.value === 'boolean' || value.value === null) object.value = value.value;
  for (const field of ['unserializableValue', 'description', 'className']) {
    const kept = text(value[field]);
    if (kept !== undefined) object[field] = kept;
  }
  const preview = objectPreview(value.preview, MAX_PROPERTIES, 0);
  if (preview) {
    if (object.subtype === 'array') preview.subtype = 'array';
    else delete preview.subtype;
    object.preview = preview;
  }
  return object;
}

/**
 * A Runtime.ObjectPreview from the page, `limit` properties at most; each
 * property may hold the preview of its own value (`valuePreview`), down to
 * MAX_LEVELS levels below the logged object (`level` 0 is its own). Null
 * when it has no properties list.
 */
function objectPreview(value, limit, level) {
  const top = level === 0;
  const properties = value?.properties;
  if (!Array.isArray(properties)) return null;
  const preview = { type: 'object' };
  if (SUBTYPES.has(value.subtype)) preview.subtype = value.subtype;
  if (!top) {
    const description = text(value.description);
    if (description !== undefined) preview.description = description;
  }
  preview.overflow = value.overflow === true || properties.length > limit;
  preview.properties = properties.slice(0, limit).map((property) => {
    const kept = {
      name: text(property?.name) ?? '',
      type: REMOTE_TYPES.has(property?.type) ? property.type : 'undefined',
    };
    if (SUBTYPES.has(property?.subtype)) kept.subtype = property.subtype;
    kept.value = text(property?.value) ?? '';
    if (level < MAX_LEVELS) {
      const inner = objectPreview(property?.valuePreview, MAX_NESTED_PROPERTIES, level + 1);
      if (inner) kept.valuePreview = inner;
    }
    return kept;
  });
  return preview;
}

/** A Runtime.StackTrace from the page, MAX_FRAMES frames at most, or undefined when it has none. */
function stackTrace(value) {
  const frames = value?.callFrames;
  if (!Array.isArray(frames)) return undefined;
  const short = (field) => (typeof field === 'string' ? field.slice(0, MAX_FRAME_TEXT) : '');
  const number = (field) => (Number.isSafeInteger(field) && field >= 0 ? field : 0);
  const callFrames = frames
    .slice(0, MAX_FRAMES)
    .filter((frame) => frame && typeof frame === 'object')
    .map((frame) => ({
      functionName: short(frame.functionName),
      url: short(frame.url),
      lineNumber: number(frame.lineNumber),
      columnNumber: number(frame.columnNumber),
    }));
  return callFrames.length > 0 ? { callFrames } : undefined;
}

/** How far the time a page gives an entry may be from now: the page's clock is the browser's, but the page sets it. */
const MAX_CLOCK_DRIFT_MS = 60 * 1000;

/** When the page says the entry happened, if that is believable; it was sent a moment later, in a batch. */
function entryTime(t, now) {
  return Number.isFinite(t) && t <= now && now - t <= MAX_CLOCK_DRIFT_MS ? t : undefined;
}

/**
 * One entry content/page-console.js reported, as the DevTools Protocol
 * event it stands for, or null when it is malformed: `[method, params, t]`,
 * where `t` is when it happened, or undefined for now.
 */
export function consoleEvent(entry, now = Date.now()) {
  const t = entryTime(entry?.t, now);
  if (entry?.kind === 'console' && CONSOLE_TYPES.has(entry.type) && Array.isArray(entry.args)) {
    const params = { type: entry.type, args: entry.args.slice(0, MAX_ARGS).map(remoteObject) };
    const stack = stackTrace(entry.stackTrace);
    if (stack) params.stackTrace = stack;
    return ['Runtime.consoleAPICalled', params, t];
  }
  if (entry?.kind === 'exception' && entry.details && typeof entry.details === 'object') {
    const { details } = entry;
    const exceptionDetails = {
      text: text(details.text) ?? 'Uncaught',
      exception: remoteObject(details.exception),
    };
    const url = text(details.url);
    if (url) {
      exceptionDetails.url = url;
      exceptionDetails.lineNumber = Number.isSafeInteger(details.lineNumber) ? Math.max(0, details.lineNumber) : 0;
      exceptionDetails.columnNumber = Number.isSafeInteger(details.columnNumber) ? Math.max(0, details.columnNumber) : 0;
    }
    const stack = stackTrace(details.stackTrace);
    if (stack) exceptionDetails.stackTrace = stack;
    return ['Runtime.exceptionThrown', { exceptionDetails }, t];
  }
  return null;
}

/**
 * The console message that says how many entries a page sent too fast to
 * keep, as the report shows it.
 */
export function droppedEvent(count) {
  const message = `stepcast: ${count} more console ${count === 1 ? 'message was' : 'messages were'} logged too fast to keep`;
  return ['Runtime.consoleAPICalled', { type: 'warning', args: [{ type: 'string', value: message }] }];
}

/** Run in the page's world of every frame: stops page-console.js and page-network.js. */
function disarmConsoleScript() {
  globalThis.__stepcastConsole?.disarm();
  globalThis.__stepcastNetwork?.disarm();
}

/** Run in the isolated world of every frame: stops console-relay.js after it sent what it has. */
function disarmConsoleRelay() {
  globalThis.__stepcastConsoleRelay?.disarm();
}

/**
 * Runs `injection` in every frame of `tabId`, or in the top one when some
 * frame cannot be scripted; a busy page runs it when it gets to it.
 */
async function everyFrame(tabId, injection, ms) {
  const run = (target) => withTimeout(chrome.scripting.executeScript({ ...injection, target }), ms, 'the page did not answer');
  try {
    await run({ tabId, allFrames: true });
  } catch (error) {
    if (error instanceof TimeoutError) return;
    try {
      await run({ tabId });
    } catch {
      // The tab cannot be scripted (chrome:// pages, the Web Store), or closed.
    }
  }
}

/**
 * Starts reporting the console of every frame of `tabId`, or arms it again
 * where it is already. `stillWanted` is asked between the relay and the page
 * script: once it says no, the page script is not injected, so a disarm
 * that came meanwhile leaves no console wrapped.
 */
export async function armConsole(tabId, ms, stillWanted = () => true) {
  // The relay listens first, so nothing the page script reports is lost.
  await everyFrame(tabId, { files: [CONSOLE_RELAY] }, ms);
  if (!stillWanted()) return;
  await everyFrame(tabId, { files: [PAGE_CONSOLE, PAGE_NETWORK], world: 'MAIN' }, ms);
}

/** Stops reporting the console of `tabId`: what is waiting is sent first. */
export async function disarmConsole(tabId, ms) {
  await everyFrame(tabId, { func: disarmConsoleScript, world: 'MAIN' }, ms);
  await everyFrame(tabId, { func: disarmConsoleRelay }, ms);
}
