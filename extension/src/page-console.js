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
// security warnings); and the stack of a console call.

import { TimeoutError, withTimeout } from './timing.js';

export const CONSOLE_RELAY = 'content/console-relay.js';
export const PAGE_CONSOLE = 'content/page-console.js';

/** Runtime.consoleAPICalled types the page script reports. */
const CONSOLE_TYPES = new Set([
  'log', 'debug', 'info', 'error', 'warning', 'dir', 'dirxml', 'table', 'trace', 'clear',
  'startGroup', 'startGroupCollapsed', 'endGroup', 'assert',
]);
const MAX_ARGS = 20;
const MAX_TEXT = 4000;
const MAX_PROPERTIES = 5;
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
  const properties = value.preview?.properties;
  if (Array.isArray(properties)) {
    object.preview = {
      type: 'object',
      ...(object.subtype === 'array' ? { subtype: 'array' } : {}),
      overflow: value.preview.overflow === true || properties.length > MAX_PROPERTIES,
      properties: properties.slice(0, MAX_PROPERTIES).map((property) => ({
        name: text(property?.name) ?? '',
        type: REMOTE_TYPES.has(property?.type) ? property.type : 'undefined',
        value: text(property?.value) ?? '',
      })),
    };
  }
  return object;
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
    return ['Runtime.consoleAPICalled', { type: entry.type, args: entry.args.slice(0, MAX_ARGS).map(remoteObject) }, t];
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

/** Run in the page's world of every frame: stops page-console.js. */
function disarmConsoleScript() {
  globalThis.__stepcastConsole?.disarm();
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
  await everyFrame(tabId, { files: [PAGE_CONSOLE], world: 'MAIN' }, ms);
}

/** Stops reporting the console of `tabId`: what is waiting is sent first. */
export async function disarmConsole(tabId, ms) {
  await everyFrame(tabId, { func: disarmConsoleScript, world: 'MAIN' }, ms);
  await everyFrame(tabId, { func: disarmConsoleRelay }, ms);
}
