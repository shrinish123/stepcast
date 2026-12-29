// Chrome copies what a dedicated worker logs into its page's (or frame's)
// Log, as text. Where the worker's own console is recorded, its copy is the
// same line twice, and left out; where a line of it was left out (its
// budget), the copy stands in for it. Which copy goes with which line is
// told here, by text: the two come through different sessions, in no set
// order between them.

/** How long a worker's line waits for its copy, or a copy for its line, at most, in ms. */
export const COPY_WAIT_MS = 10_000;
/** How far ahead of its own line a copy's timestamp may be and still be its copy: the two clocks are read apart. */
const COPY_SLACK_MS = 50;
/** Lines, and copies, waiting for their other half, of one worker, at most. */
export const MAX_WAITING = 500;
/** The characters of a line's text it is matched by, at most: past that, its length stands for the rest. */
export const KEY_CHARS = 200;
/** The characters of the copies held for one worker, at most: the oldest go past that. */
export const MAX_HELD_CHARS = 2 * 1024 * 1024;

/**
 * The text Chrome's copy of a worker's own console event has, for those it
 * copies: a console call (see copyText), or an exception, copied as
 * "Uncaught Error: message"; null for others.
 */
export function lineText(method, params) {
  if (method === 'Runtime.consoleAPICalled') return copyText(params);
  if (method === 'Runtime.exceptionThrown') {
    const details = params?.exceptionDetails;
    const text = typeof details?.text === 'string' ? details.text : '';
    return details?.exception ? `${text} ${argText(details.exception)}` : text;
  }
  return null;
}

/**
 * The text Chrome puts in a worker's Log copy of a console call (V8's
 * V8ValueStringBuilder): its arguments' JavaScript `String()`, joined by
 * spaces, from the RemoteObjects of `Runtime.consoleAPICalled`. An object
 * reads "[object Object]" (its toStringTag, as Map's "[object Map]"), an
 * array its items joined by commas, null and undefined as words. Not all of
 * a value is in its preview: what cannot be told (a long array, an object
 * in an array) reads as Chrome's preview of it, which then matches no copy.
 */
export function copyText(params) {
  const args = Array.isArray(params?.args) ? params.args : [];
  return args.map((arg) => argText(arg)).join(' ');
}

/** Builtins whose toStringTag is their class name; any other object reads "[object Object]". */
const TAGGED_SUBTYPES = new Set(['map', 'set', 'weakmap', 'weakset', 'promise', 'typedarray', 'arraybuffer', 'dataview', 'generator', 'iterator']);

function argText(arg) {
  if (!arg || typeof arg !== 'object') return '';
  switch (arg.type) {
    case 'string':
      return String(arg.value ?? '');
    case 'undefined':
      return 'undefined';
    case 'number':
      // -0 reads "0"; NaN and Infinity come as unserializableValue.
      if (arg.unserializableValue === '-0') return '0';
      return arg.unserializableValue ?? String(arg.value);
    case 'bigint':
      // "123n", as Chrome writes it too.
      return arg.unserializableValue ?? `${arg.value ?? ''}`;
    case 'boolean':
      return String(arg.value);
    case 'symbol':
      return String(arg.description ?? '');
    case 'function':
      // Its source, which is what the debugger describes it by.
      return String(arg.description ?? '');
    case 'object':
      return objectText(arg);
    default:
      return String(arg.value ?? arg.description ?? '');
  }
}

function objectText(arg) {
  switch (arg.subtype) {
    case 'null':
      return 'null';
    case 'array':
      return arrayText(arg);
    case 'date':
    case 'regexp':
      return String(arg.description ?? '');
    case 'error':
      // "Error: message", without the stack the debugger adds.
      return String(arg.description ?? '').split(/\n\s+at /)[0];
    case 'proxy':
      return '[object Proxy]';
    default:
      return `[object ${TAGGED_SUBTYPES.has(arg.subtype) && arg.className ? arg.className : 'Object'}]`;
  }
}

/** An array's items joined by commas, null and undefined as nothing, from its preview when it holds all of them. */
function arrayText(arg) {
  const preview = arg.preview;
  if (!preview || preview.overflow || !Array.isArray(preview.properties)) return String(arg.description ?? '');
  const length = Number(/\((\d+)\)$/.exec(arg.description ?? '')?.[1] ?? preview.properties.length);
  const items = new Array(length).fill('');
  for (const property of preview.properties) {
    const index = Number(property?.name);
    if (!Number.isInteger(index) || index < 0 || index >= length) continue;
    if (property.type === 'undefined' || property.subtype === 'null') continue;
    // An object or array in it reads as its preview's text: not to be told.
    if (property.type === 'object' && property.subtype !== 'date' && property.subtype !== 'regexp') return String(arg.description ?? '');
    items[index] = property.type === 'number' && property.value === '-0' ? '0' : String(property.value ?? '');
  }
  return items.join(',');
}

/**
 * What a line and its copy are matched by: the first line of their text,
 * without the "Uncaught" Chrome puts before an exception (once, or twice
 * in a copy), any "[object …]" in it as one, as a class instance's tag
 * (its own, or "Object") is not in its RemoteObject; at most KEY_CHARS of
 * it, and its length.
 */
export function copyKey(text) {
  const key = String(text ?? '')
    .split('\n')[0]
    .replace(/^(?:Uncaught\s+)+/, '')
    .replace(/\[object [^\]]*\]/g, '[object]')
    .trimEnd();
  const short = key.length > KEY_CHARS ? `${key.slice(0, KEY_CHARS)}…${key.length}` : key;
  // A copy of its own: V8 keeps a slice of a string as a view of the whole
  // of it, which would keep each long line held in full while it waits.
  return JSON.parse(JSON.stringify(short));
}

/**
 * The lines of one worker's own console waiting for their copies, and its
 * copies waiting for their lines. A worker's lines come in order, and so do
 * its copies, one for each line: a copy goes with the first line of its
 * text still waiting, a line with the first copy. A copy, or a recorded
 * line, waits COPY_WAIT_MS at most; a left-out line waits for its copy
 * however long, as that copy is all there is of it. MAX_WAITING of each,
 * recorded and left out, wait at most, the oldest going first; copies are
 * held MAX_HELD_CHARS at most. A copy Chrome never sent (its Log was
 * turned off) leaves its line waiting, so a later line of that text could
 * take the wrong copy until then, and their timestamps tell most of those
 * apart.
 */
export class CopyLedger {
  constructor() {
    /** @type {{key: string, at: number | undefined, refused: boolean, seen: number}[]} */
    this.lines = [];
    /** @type {{key: string, at: number | undefined, held: unknown, seen: number, chars: number}[]} */
    this.copies = [];
    /** The characters of the copies held. */
    this.heldChars = 0;
  }

  /**
   * One of the worker's own console lines, `refused` when its budget left
   * it out. Returns what was held with the copy that had come first, for
   * the caller to keep (a refused line) or drop; undefined when none had.
   */
  line(text, at, refused, now) {
    this.forgetOld(now);
    const key = copyKey(text);
    const i = this.copies.findIndex((copy) => copy.key === key && !before(copy.at, at));
    if (i >= 0) return this.dropCopy(i).held;
    this.lines.push({ key, at, refused, seen: now });
    // Each kind capped apart: left-out lines waiting long never crowd out the recorded ones.
    if (this.lines.filter((line) => line.refused === refused).length > MAX_WAITING) {
      this.lines.splice(this.lines.findIndex((line) => line.refused === refused), 1);
    }
    return undefined;
  }

  /**
   * A copy: 'refused' when its line was left out (the copy stands in),
   * 'recorded' when its line was recorded, null when no line of its text
   * waits. It goes with the first line of its text waiting that is fresh
   * (no older than COPY_WAIT_MS, by its timestamps and since it came); the
   * lines of its text before that one never had their copy, and are
   * forgotten. Else with the first left-out line of its text however long
   * ago it came, as main keeps a copy that comes late (a busy page's Log
   * can lag its worker by more than that), if the copy's timestamp is
   * within COPY_WAIT_MS of the line's: Chrome stamps a copy with the time it
   * was logged (within a millisecond of the worker's own, in Chrome 160), so
   * a left-out line whose copy never came does not take that of a later
   * line of its text.
   */
  copy(text, at, now) {
    this.forgetOld(now);
    const key = copyKey(text);
    const fresh = (line) => now - line.seen <= COPY_WAIT_MS && !(at - line.at > COPY_WAIT_MS);
    let i = this.lines.findIndex((line) => line.key === key && !before(at, line.at) && fresh(line));
    if (i >= 0) {
      const [line] = this.lines.splice(i, 1);
      this.lines = this.lines.filter((other, j) => j >= i || other.key !== key);
      return line.refused ? 'refused' : 'recorded';
    }
    i = this.lines.findIndex((line) => line.key === key && line.refused && !before(at, line.at) && !(at - line.at > COPY_WAIT_MS));
    if (i < 0) return null;
    this.lines.splice(i, 1);
    return 'refused';
  }

  /** Holds a copy whose line has not come yet, with `held`, what line() gives back. */
  hold(text, at, held, now) {
    const chars = typeof text === 'string' ? text.length : 0;
    this.copies.push({ key: copyKey(text), at, held, seen: now, chars });
    this.heldChars += chars;
    while (this.copies.length > MAX_WAITING || (this.heldChars > MAX_HELD_CHARS && this.copies.length > 1)) this.dropCopy(0);
  }

  /** Takes the copy at `i` out of those held. */
  dropCopy(i) {
    const [copy] = this.copies.splice(i, 1);
    this.heldChars -= copy.chars;
    return copy;
  }

  /** The copies held, given up: their lines will not come. Those held past COPY_WAIT_MS were dropped already. */
  flush(now) {
    this.forgetOld(now);
    this.heldChars = 0;
    return this.copies.splice(0).map((copy) => copy.held);
  }

  /** Whether nothing waits that forgetOld would forget: left-out lines wait for their copies however long. */
  settled() {
    return this.copies.length === 0 && this.lines.every((line) => line.refused);
  }

  /** The lines waiting are given up: their copies will not come. */
  forgetLines() {
    this.lines.length = 0;
  }

  /**
   * Forgets the copies held and the recorded lines that waited past
   * COPY_WAIT_MS; left-out lines stay until their copy comes, MAX_WAITING
   * at most.
   */
  forgetOld(now) {
    const old = (entry) => now - entry.seen > COPY_WAIT_MS;
    if (this.lines.some((line) => !line.refused && old(line))) this.lines = this.lines.filter((line) => line.refused || !old(line));
    while (this.copies.length > 0 && old(this.copies[0])) this.dropCopy(0);
  }
}

/** Whether a copy at `copyAt` was made before its line at `lineAt` could have been logged: then it is not that line's. */
function before(copyAt, lineAt) {
  return Number.isFinite(copyAt) && Number.isFinite(lineAt) && copyAt < lineAt - COPY_SLACK_MS;
}
