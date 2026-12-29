// The messages exchanged with the native host. Every message the extension
// sends is built here and every message it receives is checked here, so this
// file and src/protocol.rs (FromExtension and ToExtension) are the two sides
// of one contract. tests/fixtures/extension-protocol.json pins that contract
// from both ends: extension/test/messages.test.js and
// tests/extension_contract.rs both check it.
//
// The host stops reading at the first message it cannot parse, so builders
// never pass through a value of the wrong type: strings stay strings, and
// anything else becomes ''.

/**
 * The version of the messages exchanged with the host, and of those the
 * page scripts (content/*.js, which keep a copy of it) and the offscreen
 * document send the service worker: PROTOCOL in src/protocol.rs, which says
 * when to raise it. The hello carries it, and the host records only for an
 * extension of its own protocol.
 *
 * Chrome keeps running the service worker it registered for an unpacked
 * extension until the extension is reloaded or its version changes, even
 * across browser restarts, while it reads the page scripts from disk each
 * time it injects them. So a worker older than its files is told by the
 * host (the worker's hello is old), and from this version on also by the
 * page scripts, whose messages carry their copy (see background.js).
 */
export const PROTOCOL = 11;

export const STEP_KINDS = Object.freeze(['click', 'input', 'submit', 'navigate', 'switch']);

/** What a page-change step did (Navigation in src/protocol.rs; see src/navigation.js). */
export const NAVIGATIONS = Object.freeze(['open', 'back', 'forward', 'reload']);

/** How a page-change step got to its page (NavigationSource in src/protocol.rs; see src/navigation.js). */
export const NAVIGATION_SOURCES = Object.freeze(['typed', 'link', 'form', 'bookmark', 'redirect', 'reload', 'back-forward']);

/** The fields of `Element` in src/protocol.rs, all strings. */
export const ELEMENT_FIELDS = Object.freeze(['tag', 'role', 'name', 'testid', 'testidAttr', 'id', 'inputType', 'placeholder']);

const text = (value) => (typeof value === 'string' ? value : '');

// A step comes from the page, which can put anything in an id, a test id or
// its address; keep each field to a size a step needs.
const MAX_ELEMENT_FIELD = 200;
const MAX_STEP_URL = 2000;
const MAX_STEP_VALUE = 1000;

/** `value` as a string of at most `max` units. */
const clipped = (value, max) => text(value).slice(0, max);

/** A page address for a step; a data: URL holds a whole document, so only its type is kept. */
function stepUrl(value) {
  const url = text(value);
  if (/^data:/i.test(url)) {
    const comma = url.indexOf(',');
    return `${url.slice(0, comma === -1 ? 0 : Math.min(comma, 100)) || 'data:'},…`;
  }
  return url.slice(0, MAX_STEP_URL);
}
const time = (value) => (Number.isFinite(value) ? value : Date.now());

/** When an environment was read: EnvironmentPhase in src/protocol.rs. */
export const ENVIRONMENT_PHASES = Object.freeze(['start', 'change', 'end']);
const MAX_ENVIRONMENT_TEXT = 200;
const MAX_ENVIRONMENT_URL = 2000;

/** Copies `fields` of `source` that `keep` accepts, by what `keep` makes of them; null when none is. */
function only(source, fields) {
  if (!source || typeof source !== 'object') return null;
  const out = {};
  for (const [field, keep] of Object.entries(fields)) {
    const value = keep(source[field]);
    if (value !== null && value !== undefined) out[field] = value;
  }
  return Object.keys(out).length > 0 ? out : null;
}
const shortText = (value) => (typeof value === 'string' && value !== '' ? value.slice(0, MAX_ENVIRONMENT_TEXT) : null);
const finite = (value) => (Number.isFinite(value) ? value : null);
const pixels = (value) => (Number.isFinite(value) && value >= 0 && value < 2 ** 31 ? Math.round(value) : null);
const offsetMinutes = (value) => (Number.isInteger(value) && Math.abs(value) <= 18 * 60 ? value : null);
const size = (value) => {
  const kept = only(value, { width: pixels, height: pixels });
  return kept?.width !== undefined && kept?.height !== undefined ? kept : null;
};
const software = (value) => {
  const kept = only(value, { name: shortText, version: shortText });
  return kept ? { name: kept.name ?? '', version: kept.version ?? '' } : null;
};

/**
 * Where the tab is recorded (Environment in src/protocol.rs): only the
 * fields listed there, each of the type the host reads, and none it could
 * not read (left out).
 */
export function environment(session, t, phase, info) {
  return {
    type: 'environment',
    session,
    t: time(t),
    phase: ENVIRONMENT_PHASES.includes(phase) ? phase : 'change',
    info:
      only(info, {
        browser: software,
        os: software,
        viewport: size,
        screen: size,
        devicePixelRatio: finite,
        zoom: finite,
        language: shortText,
        timezone: shortText,
        utcOffsetMinutes: offsetMinutes,
        connection: (value) => only(value, { effectiveType: shortText, downlink: finite, rtt: finite }),
        url: (value) => (typeof value === 'string' && value !== '' ? value.slice(0, MAX_ENVIRONMENT_URL) : null),
        title: shortText,
        extensionVersion: shortText,
      }) ?? {},
  };
}

/** A readable message for an error or rejection value. */
export function errorText(error) {
  if (error instanceof Error) return error.message;
  return String(error);
}

/**
 * The first message on a connection: the manifest version, for the host's
 * log, and the PROTOCOL. `requests: true` tells the host that this
 * extension echoes the `request` of each start it answers, so the host
 * never takes a recording started from the popup as the answer to a start.
 */
export function hello(version) {
  return { type: 'hello', version: text(version), protocol: PROTOCOL, requests: true };
}

/**
 * Whether `value` can be a request ID: the host sends them as u64, so a
 * whole number, never negative, and small enough for JS to keep exact.
 */
const isRequestId = (value) => Number.isSafeInteger(value) && value >= 0;

/**
 * `message` with the `request` of the host's start it answers. A recording
 * the host did not ask for (the popup's) has none, so the field is left out.
 */
function answering(message, request) {
  return isRequestId(request) ? { ...message, request } : message;
}

/** @param {number | null} [request] the start this error answers, if any */
export function error(cause, request) {
  return answering({ type: 'error', error: errorText(cause) }, request);
}

/** Limits a session-start carries at most, and the length of each. */
export const MAX_LIMITS = 4;
export const MAX_LIMIT_LENGTH = 600;

/**
 * @param {{url?: string, title?: string}} tab
 * @param {number | null} [request] the host's start this answers, if any
 * @param {string[]} [limits] what the recording will lack, said for people
 *   (see limitsOf in src/recorder.js); left out when there is nothing
 * @param {boolean} [redact] false for a recording with redaction off, which
 *   the host then saves as it comes; left out when on
 */
export function sessionStart(session, t, tab, request, limits = [], redact = true) {
  // A tab still loading its first page has no `url` yet, only `pendingUrl`.
  const message = { type: 'session-start', session, t: time(t), url: text(tab.url || tab.pendingUrl), title: text(tab.title) };
  const said = (Array.isArray(limits) ? limits : [])
    .filter((limit) => typeof limit === 'string' && limit !== '')
    .slice(0, MAX_LIMITS)
    .map((limit) => limit.slice(0, MAX_LIMIT_LENGTH));
  if (said.length > 0) message.limits = said;
  if (redact === false) message.redact = false;
  return answering(message, request);
}

export function cdp(session, t, method, params) {
  return { type: 'cdp', session, t: time(t), method: text(method), params: params ?? {} };
}

/**
 * A step reported by content/steps.js, or a page change the recorder made a
 * step of (kind `navigate`, with its `navigation`: one of NAVIGATIONS, else
 * 'open'; and its `source` when Chrome said, one of NAVIGATION_SOURCES), or
 * null when the report is malformed. Long fields are cut short.
 * @param {{kind: string, element?: object, url?: string, t?: number, value?: string, navigation?: string, source?: string | null}} step
 */
export function step(session, { kind, element, url, t, value, navigation, source: how }) {
  if (!STEP_KINDS.includes(kind)) return null;
  const source = element && typeof element === 'object' ? element : {};
  const message = {
    type: 'step',
    session,
    t: time(t),
    kind,
    element: Object.fromEntries(ELEMENT_FIELDS.map((field) => [field, clipped(source[field], MAX_ELEMENT_FIELD)])),
    url: stepUrl(url),
    value: typeof value === 'string' ? value.slice(0, MAX_STEP_VALUE) : null,
  };
  // Which element of which document it was: only compared, to fold repeats.
  if (Number.isSafeInteger(source.ordinal) && source.ordinal > 0) message.element.ordinal = source.ordinal;
  if (kind === 'navigate') {
    message.navigation = NAVIGATIONS.includes(navigation) ? navigation : 'open';
    if (NAVIGATION_SOURCES.includes(how)) message.source = how;
  }
  return message;
}

export function mark(session, t, note) {
  return { type: 'mark', session, t: time(t), text: text(note) };
}

/** How a step's screenshot waited for the page (ShotWait in src/protocol.rs; see src/settle.js). */
export const WAIT_OUTCOMES = Object.freeze(['settled', 'timeout', 'next-step']);
export const BUSY_REASONS = Object.freeze(['navigation', 'network', 'dom', 'animation']);

/**
 * `message` with the `wait` of a step's screenshot: the step's `t`, the
 * whole milliseconds it waited, how the wait ended, and what was still busy
 * (left out when nothing was). A wait that is not one is left out, as are
 * busy reasons the host does not know.
 */
function waited(message, wait) {
  if (!wait || !Number.isFinite(wait.step) || !Number.isFinite(wait.ms) || !WAIT_OUTCOMES.includes(wait.outcome)) {
    return message;
  }
  const busy = BUSY_REASONS.filter((reason) => Array.isArray(wait.busy) && wait.busy.includes(reason));
  const shotWait = { step: wait.step, ms: Math.max(0, Math.round(wait.ms)), outcome: wait.outcome };
  return { ...message, wait: busy.length > 0 ? { ...shotWait, busy } : shotWait };
}

/**
 * @param {string} data base64 WebP, or JPEG where Chrome cannot encode WebP
 * @param {{step: number, ms: number, outcome: string, busy: string[]} | null} [wait] for a step's screenshot
 */
export function shot(session, t, label, data, wait) {
  return waited({ type: 'shot', session, t: time(t), label: text(label), data: text(data) }, wait);
}

/**
 * A screenshot that looked the same as the last one sent, which stands for
 * it, so it carries no picture.
 */
export function unchangedShot(session, t, label, wait) {
  return waited({ type: 'shot', session, t: time(t), label: text(label), data: '', unchanged: true }, wait);
}

/**
 * A screenshot that was not taken, and why: the tab, recorded without the
 * debugger, was not the one showing in its window, say.
 */
export function shotSkipped(session, t, label, reason) {
  return { type: 'shot-skipped', session, t: time(t), label: text(label), reason: text(reason) };
}

/** How src/recorder.js records a tab: CaptureMode in src/protocol.rs. */
export const CAPTURE_MODES = Object.freeze(['debugger', 'no-debugger']);

/**
 * The recording of a session goes on in `mode` from `t`: through the
 * debugger, or without it (see src/recorder.js), and why it changed.
 * @param {'debugger' | 'no-debugger'} mode
 */
export function captureMode(session, t, mode, reason) {
  return {
    type: 'capture-mode',
    session,
    t: time(t),
    mode: CAPTURE_MODES.includes(mode) ? mode : 'no-debugger',
    reason: text(reason),
  };
}

/** What content/replay.js names a segment with: letters, digits and dashes. */
const SEGMENT = /^[A-Za-z0-9-]{1,64}$/;

/**
 * A batch of rrweb events from content/replay.js, or null when the batch is
 * malformed. The events go to the host as they are: it rebuilds each one
 * from the fields it knows, redacted, and drops the rest.
 * @param {{segment?: unknown, seq?: unknown, events?: unknown}} batch
 */
export function replay(session, { segment, seq, events }) {
  if (typeof segment !== 'string' || !SEGMENT.test(segment)) return null;
  if (!Number.isSafeInteger(seq) || seq < 0 || !Array.isArray(events)) return null;
  return { type: 'replay', session, segment, seq, events };
}

/**
 * The most of a stop's title and description sent: MAX_DETAILS_*_SENT in
 * src/host/store.rs, twice what it keeps, as it redacts before it cuts (a
 * token that runs past the cut is masked whole, never saved in part).
 */
export const MAX_DETAILS_TITLE = 400;
export const MAX_DETAILS_DESCRIPTION = 8000;

/**
 * What the person or the agent said the recording shows, at its stop: the
 * title is one line. Null when both are empty, as nothing is then sent.
 */
/**
 * What details() takes for a space: JavaScript's \s and U+0085 (NEXT LINE),
 * the same set as is_space in src/host/store.rs (Rust's whitespace and
 * U+FEFF), so both cut and join in the same places.
 */
const SPACE = /[\s\u0085]/;
const SPACES = /[\s\u0085]+/g;
const trimSpaces = (value) => value.replace(/^[\s\u0085]+|[\s\u0085]+$/g, '');

export function details(session, t, { title, description } = {}) {
  // Cut by code points, as the host counts, so no emoji is cut in half, and
  // between words, as cut_between_words in src/host/store.rs does: a token
  // cut in half is not redacted as a shorter one no rule recognises.
  const cut = (value, max) => {
    const points = Array.from(value);
    if (points.length <= max) return value;
    const space = (c) => SPACE.test(c);
    const token = (c) => /^[A-Za-z0-9_.~+%-]$/.test(c);
    const back = (test) => {
      let n = 0;
      while (n < max && test(points[max - 1 - n])) n += 1;
      return n;
    };
    let end = max;
    if (!space(points[max])) {
      const word = back((c) => !space(c));
      const runBack = back(token);
      let runOn = 0;
      while (max + runOn < points.length && token(points[max + runOn])) runOn += 1;
      if (word <= 100) end = max - word;
      else if (runBack > 0 && runOn > 0 && runBack + runOn > 16 && runBack <= 100) end = max - runBack;
    }
    return trimSpaces(points.slice(0, end).join(''));
  };
  const line = cut(trimSpaces(text(title).replace(SPACES, ' ')), MAX_DETAILS_TITLE);
  const body = cut(trimSpaces(text(description)), MAX_DETAILS_DESCRIPTION);
  if (!line && !body) return null;
  const message = { type: 'details', session, t: time(t) };
  if (line) message.title = line;
  if (body) message.description = body;
  return message;
}

/**
 * The session name a followed tab's messages go under: `<session>:<tab>`;
 * the tab a recording started in (FIRST_TAB) sends under the session's own
 * (scoped_session in src/protocol.rs).
 */
export const FIRST_TAB = 1;
export function scopedSession(session, tab) {
  return tab === FIRST_TAB ? session : `${session}:${tab}`;
}

const MAX_TAB_TITLE = 200;
const MAX_TAB_URL = 2000;

/**
 * Tab number `tab` joined recording `session`: `tab` is a chrome.tabs.Tab;
 * `opener` the number of the recorded tab that opened it, if any; `missed`
 * how many requests it made before it joined were left out.
 */
export function tabOpen(session, t, number, tab, opener = null, missed = 0) {
  const message = {
    type: 'tab-open',
    session,
    t: time(t),
    tab: number,
    url: stepUrl(tab?.url || tab?.pendingUrl).slice(0, MAX_TAB_URL),
    title: clipped(tab?.title, MAX_TAB_TITLE),
  };
  if (Number.isSafeInteger(opener) && opener >= FIRST_TAB) message.opener = opener;
  // Requests it made before it joined that were left out, past what is held for it.
  if (Number.isSafeInteger(missed) && missed > 0) message.missed = missed;
  return message;
}

/** A tab recording `session`'s tabs opened, to go to `url`, was not recorded, for `reason`. */
export function tabSkipped(session, t, url, reason) {
  return { type: 'tab-skipped', session, t: time(t), url: stepUrl(url).slice(0, MAX_TAB_URL), reason: text(reason) };
}

/** Tab number `tab` left recording `session`, for `reason`; `title` is its last title, left out when unknown. */
export function tabClose(session, t, number, reason, title = '') {
  const message = { type: 'tab-close', session, t: time(t), tab: number, reason: text(reason) };
  const last = clipped(title, MAX_TAB_TITLE);
  if (last) message.title = last;
  return message;
}

export function sessionEnd(session, t, reason) {
  return { type: 'session-end', session, t: time(t), reason: text(reason) };
}

/** How src/video.js films a tab: VideoSource in src/protocol.rs. */
export const VIDEO_SOURCES = Object.freeze(['tab', 'screencast']);

/**
 * @param {'tab' | 'screencast'} source
 * @param {string} mime the encoder's type, e.g. video/webm;codecs=vp9
 */
export function videoStart(session, t, source, mime) {
  return {
    type: 'video-start',
    session,
    t: time(t),
    source: VIDEO_SOURCES.includes(source) ? source : 'screencast',
    mime: text(mime),
  };
}

/**
 * @param {number} seq the piece's number, from 0; the host stops the video at a gap
 * @param {string} data base64 WebM bytes
 */
export function videoChunk(session, t, seq, data) {
  // A number that is not a piece's becomes one the host never expects, so
  // it stops the video rather than save a piece out of place.
  const piece = Number.isSafeInteger(seq) && seq >= 0 ? seq : Number.MAX_SAFE_INTEGER;
  return { type: 'video-chunk', session, t: time(t), seq: piece, data: text(data) };
}

/**
 * The most field values one classify asks about, and the longest sent:
 * MAX_CLASSIFY_* in src/protocol.rs. A field past them stays covered.
 */
export const MAX_CLASSIFY_VALUES = 200;
export const MAX_CLASSIFY_CHARS = 20000;

/**
 * Asks the host which of `values`, what ordinary fields hold just before a
 * screenshot, it would mask in a step (src/field-mask.js covers those).
 * Null when there are too many values, or one is too long or not text:
 * the screenshot then covers every field without asking.
 */
export function classify(session, request, values) {
  if (!isRequestId(request) || !Array.isArray(values) || values.length > MAX_CLASSIFY_VALUES) return null;
  if (!values.every((value) => typeof value === 'string' && value.length <= MAX_CLASSIFY_CHARS)) return null;
  return { type: 'classify', session, request, values };
}

export function videoEnd(session, t, reason) {
  return { type: 'video-end', session, t: time(t), reason: text(reason) };
}

/**
 * Checks a message from the host (ToExtension in src/protocol.rs). Returns
 * the command in a normalised form, or null for anything unknown or malformed.
 * @returns {null | {type: 'hello', protocol: number, version: string}
 *   | {type: 'start', match: string | null, request: number | null, video: boolean, redact: boolean, follow: boolean}
 *   | {type: 'stop', title: string, description: string}
 *   | {type: 'mark', text: string} | {type: 'report', session: string, path: string}
 *   | {type: 'report-failed', session: string, reason: string}
 *   | {type: 'video-stop', session: string, reason: string}
 *   | {type: 'classified', request: number, masked: boolean[]}}
 */
export function parseHostMessage(message) {
  if (!message || typeof message !== 'object') return null;
  switch (message.type) {
    case 'hello':
      // The host's answer to the extension's hello (see native-host.js).
      if (!Number.isSafeInteger(message.protocol)) return null;
      return { type: 'hello', protocol: message.protocol, version: text(message.version) };
    case 'start':
      if (message.match != null && typeof message.match !== 'string') return null;
      if (message.request != null && !isRequestId(message.request)) return null;
      if (message.video != null && typeof message.video !== 'boolean') return null;
      if (message.redact != null && typeof message.redact !== 'boolean') return null;
      if (message.follow != null && typeof message.follow !== 'boolean') return null;
      // An empty match is kept, so it is refused rather than taken for none.
      // Redaction is off only when the host says so in as many words.
      return {
        type: 'start',
        match: message.match ?? null,
        request: message.request ?? null,
        video: message.video === true,
        redact: message.redact !== false,
        follow: message.follow === true,
      };
    case 'stop':
      // A title or a description of another type is none, not a reason to ignore the stop.
      return { type: 'stop', title: text(message.title), description: text(message.description) };
    case 'mark':
      return typeof message.text === 'string' ? { type: 'mark', text: message.text } : null;
    case 'report':
      if (typeof message.session !== 'string' || typeof message.path !== 'string') return null;
      return { type: 'report', session: message.session, path: message.path };
    case 'report-failed':
      if (typeof message.session !== 'string' || typeof message.reason !== 'string') return null;
      return { type: 'report-failed', session: message.session, reason: message.reason };
    case 'video-stop':
      if (typeof message.session !== 'string' || typeof message.reason !== 'string') return null;
      return { type: 'video-stop', session: message.session, reason: message.reason };
    case 'classified':
      if (!isRequestId(message.request) || !Array.isArray(message.masked) || !message.masked.every((m) => typeof m === 'boolean')) return null;
      return { type: 'classified', request: message.request, masked: message.masked };
    default:
      return null;
  }
}
