// Hides what was typed into secret form fields while a screenshot is taken,
// so a card number or password that the steps and the network redact does
// not show in the picture of the field. Both ways of taking a screenshot
// (the debugger's, and chrome.tabs.captureVisibleTab without it) go through
// here. A recording made with redaction off does not (src/recorder.js).
//
// The fields are covered by a stylesheet that chrome.scripting.insertCSS
// adds to every frame of the tab just before the capture and removeCSS takes
// away just after: text fields draw their text with a transparent fill
// (-webkit-text-fill-color), and selects and date or time fields draw none.
// It is a user stylesheet, which the page's own !important rules do not
// override, and which is not in the page's DOM or document.styleSheets: the
// page's scripts cannot see it, and nothing is left behind when it is taken
// away, or when the page is replaced before it is. Hidden fields are never
// drawn, and buttons, checkboxes, radios, sliders and file and colour pickers
// keep what they show. A transparent fill leaves -webkit-text-security as
// the page has it, which content/fields.js reads to tell a field the page
// shows as dots (a password field of its own making): it reads the same
// during a capture as outside one.
//
// Only secret fields stay covered. Meanwhile each frame is asked which of
// its fields content/fields.js finds secret (a password, a card number, a
// one-time code: what the steps print [redacted] and the replay masks), and
// the others are given the covering's uncover attribute, which the
// stylesheet leaves out: a search box shows what was searched. Fail closed:
// a frame that does not answer in time, a field added since it answered, or
// one whose answer failed stays covered; so does every field of a frame
// without content/fields.js. The attribute is taken off again after the
// capture.
//
// What it cannot cover: fields inside shadow roots (a document's stylesheet
// does not reach into them), text typed into rich editors (contenteditable),
// and the video, which films the page as it is. A video's frames taken while a
// screenshot is taken show the secret fields covered for that moment.
//
// Known limits: the page can see the uncover attribute come and go on its
// fields (a MutationObserver), and so learn its name for that capture, and
// copy it onto a secret field to show that field. A check just after the
// capture drops the shot when any element carries the attribute that this
// covering did not give it; a page that copies it on and takes it off again
// within the capture still shows the field in that shot, as a page that
// writes its password into a <div> does.

import { withTimeout } from './timing.js';

/** Inputs that show what was typed or picked as text. */
const TEXT_FIELDS =
  'input:not([type=hidden]):not([type=button]):not([type=submit]):not([type=reset]):not([type=image])' +
  ':not([type=checkbox]):not([type=radio]):not([type=range]):not([type=color]):not([type=file])' +
  ':not([type=date]):not([type=datetime-local]):not([type=month]):not([type=time]):not([type=week])';
const PICKED_FIELDS = 'select, input[type=date], input[type=datetime-local], input[type=month], input[type=time], input[type=week]';
/** Every field the covering may cover: what the frames are asked about. */
export const COVERABLE = `${TEXT_FIELDS}, textarea, ${PICKED_FIELDS}`;
/**
 * A page's own transitions would fade a colour change in over the capture
 * (an important user declaration outranks animations, but not transitions).
 */
const NO_FADE = 'transition: none !important;';

/**
 * How the attribute a field is left uncovered by begins. Each covering
 * names its own, with a random end (see uncoverAttribute), set on the
 * fields found not secret for the capture; content/replay.js and
 * content/settle.js leave the change out. A page cannot keep its fields
 * out of the covering by setting one beforehand, as it cannot know the
 * name.
 */
export const UNCOVER_PREFIX = 'data-stepcast-uncover-';

/** A new uncover attribute, for one covering. */
export function uncoverAttribute() {
  const random = crypto.getRandomValues(new Uint32Array(2));
  return `${UNCOVER_PREFIX}${[...random].map((n) => n.toString(36)).join('')}`;
}

/** The covering stylesheet, which leaves out a field with the attribute `uncover`. */
export function maskCss(uncover) {
  const text = `:is(${TEXT_FIELDS}, textarea):not([${uncover}])`;
  const picked = `:is(${PICKED_FIELDS}):not([${uncover}])`;
  return (
    `${text} { -webkit-text-fill-color: transparent !important; text-shadow: none !important; ${NO_FADE} }\n` +
    // A placeholder is the page's text, not the person's: drawn in its own colour.
    `${text}::placeholder { -webkit-text-fill-color: currentcolor !important; }\n` +
    `${picked} { color: transparent !important; -webkit-text-fill-color: transparent !important; text-shadow: none !important; ${NO_FADE} }\n` +
    // Selected text is drawn in the page's ::selection colour, over the transparent fill.
    `${text}::selection { color: transparent !important; -webkit-text-fill-color: transparent !important; text-shadow: none !important; }`
  );
}

/**
 * Run in each frame of the tab: gives `uncover` to the fields matching
 * `selector` that content/fields.js finds not secret and whose value is
 * clearly plain text, so the covering leaves them out. Every field is read
 * before any is changed, so the reads share one layout. Nothing is given
 * once the covering came off (this ran late), in a frame without
 * content/fields.js, or in one whose fields.js is not of a recording with
 * redaction on (a frame left from one with it off). A date, month or time
 * picker that is not secret always shows: it holds a date, not a secret.
 *
 * Clearly plain is a conservative check, not a copy of the host's rules: a
 * value stays covered if, with ISO dates taken out and spaces, dots,
 * dashes, slashes, `+`, `%20` and no-break and thin spaces taken out, it
 * has a run of 6 or more digits (cards, codes, phone and account numbers);
 * if it has a run of 16 or more letters and digits that mixes both, or a
 * run with `_` and a digit (tokens, keys); if it has `name=`, `name:`,
 * `"name": ` or `<name>` with a name that looks secret (pass, pwd, secret,
 * token, session, cookie, csrf, cred, auth but not author, and as a whole
 * part of the name key, otp, pin, cvv, cvc, sig, sid, ssn, jwt); if a one-time
 * code or PIN of 3 to 8 digits follows OTP, PIN, MPIN, passcode, CVV or CVC;
 * if it has an http(s), ws(s) or ftp address with a query string (other
 * than a search: q, query, search, page, sort and the like, with plain
 * values), an address with a user and password, or a path part that looks
 * like a token (a reset link); if a word starts with a known token prefix
 * and `_`, `-` or `.`, or a credential follows bearer, basic, token or bot
 * (8 or more characters with a digit, mixed case or punctuation); if it has
 * `curl -u user:password` or `mysql -p…`; if it is percent-encoded and its
 * decoded text is not plain; or if it is longer than 20,000 characters.
 * Each check is one pass over the value. Plain words, slugs, dates and
 * short references ("TE-40514") show.
 */
function uncoverOrdinaryFields(uncover, selector) {
  const done = globalThis.__stepcastUncovered;
  if (done instanceof Set && done.has(uncover)) return 0;
  const fields = globalThis.__stepcastFields;
  if (typeof fields?.isSecretValue !== 'function' || fields.mode?.showSecrets !== false) return 0;
  // Found anywhere in a name; `auth` but not `author` (`authorization` is).
  const SECRET_WORDS = /pass|pwd|secret|token|session|cookie|csrf|cred|auth(?!or(?!i[sz]))/;
  // Only as a whole part of a name (api_key, apiKey, x-otp): `shipping` holds no pin.
  const SECRET_PARTS = new Set(['key', 'otp', 'pin', 'mpin', 'cvv', 'cvc', 'sig', 'sid', 'ssn', 'jwt']);
  const PREFIXES = new Set(['sk', 'pk', 'rk', 'ghp', 'gho', 'ghu', 'ghs', 'ghr', 'github', 'glpat', 'xoxa', 'xoxb', 'xoxe', 'xoxp', 'xoxr', 'xoxs', 'xapp', 'npm', 'hf', 'shpat', 'shpss', 'shpca', 'shppa', 'sbp', 'whsec', 'sg', 'SG', 'ya29', 'eyJ', 'AKIA', 'ASIA', 'AIza', 'EAA', 'GOCSPX']);
  const SCHEMES = new Set(['bearer', 'basic', 'token', 'bot']);
  // Query keys of a search or a list, whose values show when they are plain.
  const SEARCH_KEYS = new Set(['q', 'query', 'search', 's', 'term', 'keyword', 'keywords', 'page', 'p', 'sort', 'order', 'filter', 'tab', 'view', 'lang', 'hl', 'locale', 'category', 'type', 'limit', 'offset']);
  const isDigit = (c) => c >= 48 && c <= 57;
  const isLetter = (c) => (c >= 65 && c <= 90) || (c >= 97 && c <= 122);
  const isSpace = (c) => c === 32 || c === 9 || c === 10 || c === 13 || c === 160 || c === 0x202f || c === 0x2009 || c === 0x3000;
  const isNameChar = (c) => isDigit(c) || isLetter(c) || c === 95 || c === 45;
  /** Whether a key name looks secret. */
  const secretName = (raw) => {
    if (!raw) return false;
    if (SECRET_WORDS.test(raw.toLowerCase())) return true;
    const parts = raw.replace(/([a-z0-9])([A-Z])/g, '$1 $2').toLowerCase().split(/[^a-z0-9]+/);
    return parts.some((part) => SECRET_PARTS.has(part) || (part.length > 3 && part.endsWith('key')));
  };
  const plain = (value, depth = 0) => {
    if (typeof value !== 'string' || value === '') return true;
    if (value.length > 20000) return false;
    // (a) digits, across separators; an ISO date or time is no number of a person's.
    const numbers = value.replace(/\b\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2})?)?\b/g, 'D');
    let digits = 0;
    for (let i = 0; i < numbers.length; i += 1) {
      const c = numbers.charCodeAt(i);
      if (isDigit(c)) {
        digits += 1;
        if (digits >= 6) return false;
      } else if (c === 37 && numbers.charCodeAt(i + 1) === 50 && numbers.charCodeAt(i + 2) === 48) {
        i += 2; // %20
      } else if (!(isSpace(c) || c === 46 || c === 45 || c === 47 || c === 43)) {
        digits = 0;
      }
    }
    const n = value.length;
    // (b) long mixed runs of letters and digits; runs with _ and a digit.
    let run = 0;
    let letters = false;
    let numerals = false;
    let word = 0;
    let underscore = false;
    let wordDigit = false;
    for (let i = 0; i <= n; i += 1) {
      const c = i < n ? value.charCodeAt(i) : 32;
      if (isDigit(c) || isLetter(c)) {
        run += 1;
        letters ||= isLetter(c);
        numerals ||= isDigit(c);
      } else {
        if (run >= 16 && letters && numerals) return false;
        run = 0;
        letters = false;
        numerals = false;
      }
      if (isNameChar(c)) {
        word += 1;
        underscore ||= c === 95;
        wordDigit ||= isDigit(c);
      } else {
        if (word >= 8 && underscore && wordDigit) return false;
        word = 0;
        underscore = false;
        wordDigit = false;
      }
    }
    // (c) name=value, name: value, "name": value and <name> with a secret-looking
    // name; quotes and spaces before the = or : are passed over.
    for (let i = 0; i < n; i += 1) {
      const c = value.charCodeAt(i);
      if (c !== 61 && c !== 58 && c !== 62) continue;
      let end = i;
      let skipped = 0;
      if (c === 62) {
        // <name> or </name>: the name runs back to a <.
        let start = end;
        while (start > 0 && end - start < 64 && isNameChar(value.charCodeAt(start - 1))) start -= 1;
        if (start > 0 && value.charCodeAt(start - 1) === 60 && secretName(value.slice(start, end))) return false;
        continue;
      }
      while (end > 0 && skipped < 4 && (value.charCodeAt(end - 1) === 32 || value.charCodeAt(end - 1) === 34 || value.charCodeAt(end - 1) === 39)) {
        end -= 1;
        skipped += 1;
      }
      let start = end;
      while (start > 0 && end - start < 64 && isNameChar(value.charCodeAt(start - 1))) start -= 1;
      if (secretName(value.slice(start, end))) return false;
    }
    // (d) a short code or PIN after what names it.
    if (/\b(?:otp|m?pin|passcode|cvv|cvc)\b\D{0,20}?\b\d{3,8}\b/i.test(value)) return false;
    // (e) addresses with a query string, a password or a token in their path;
    // token prefixes, a credential after its scheme ("bearer abc123def456"),
    // and passwords on a command line.
    let from = 0;
    let scheme = false;
    let previous = '';
    const mysql = /\bmysql(?:dump|admin)?\b|\bmariadb\b/i.test(value);
    for (let i = 0; i <= n; i += 1) {
      const c = i < n ? value.charCodeAt(i) : 32;
      if (!isSpace(c)) continue;
      if (i > from) {
        const w = value.slice(from, i);
        const at = w.indexOf('://');
        if (at !== -1) {
          const rest = w.slice(at + 3);
          const slash = rest.indexOf('/');
          const authority = slash === -1 ? rest.split(/[?#]/)[0] : rest.slice(0, slash);
          if (authority.includes('@')) return false;
          const query = rest.indexOf('?');
          if (/^(?:https?|wss?|ftps?)$/i.test(w.slice(0, at)) && query !== -1) {
            const pairs = rest.slice(query + 1).split('#')[0].split('&');
            const search = pairs.every((pair) => {
              const eq = pair.indexOf('=');
              const key = (eq === -1 ? pair : pair.slice(0, eq)).toLowerCase();
              let text = eq === -1 ? '' : pair.slice(eq + 1).replace(/\+/g, ' ');
              try {
                text = decodeURIComponent(text);
              } catch {
                return false;
              }
              return SEARCH_KEYS.has(key) && depth === 0 && plain(text, depth + 1);
            });
            if (!search) return false;
          }
          const path = slash === -1 ? '' : rest.slice(slash).split(/[?#]/)[0];
          for (const part of path.split('/')) {
            if (part.length >= 16 && /^[A-Za-z0-9_-]+$/.test(part) && (/\d/.test(part) || (/[a-z]/.test(part) && /[A-Z]/.test(part)))) return false;
          }
        }
        let end = 0;
        while (end < w.length && end < 12 && (isLetter(w.charCodeAt(end)) || isDigit(w.charCodeAt(end)))) end += 1;
        const sep = w.charCodeAt(end);
        if ((sep === 95 || sep === 45 || sep === 46) && end + 1 < w.length && PREFIXES.has(w.slice(0, end))) return false;
        if (PREFIXES.has(w.slice(0, 3)) && w.length >= 20 && ['EAA', 'eyJ'].includes(w.slice(0, 3))) return false;
        if (scheme && w.length >= 8 && (/\d/.test(w) || (/[a-z]/.test(w) && /[A-Z]/.test(w)) || /[-_.=+/]/.test(w))) return false;
        if ((previous === '-u' || previous === '--user') && w.includes(':')) return false;
        if (w.startsWith('--user=') && w.indexOf(':') > 7) return false;
        if (mysql && /^-p\S/.test(w)) return false;
        scheme = SCHEMES.has(w.toLowerCase());
        previous = w;
      }
      from = i + 1;
    }
    // (f) percent-encoded text (`%22password%22%3A…`) is checked decoded too.
    if (depth === 0 && /%[0-9a-f]{2}/i.test(value)) {
      let decoded;
      try {
        decoded = decodeURIComponent(value.replace(/\+/g, ' '));
      } catch {
        return false;
      }
      if (decoded !== value && !plain(decoded, depth + 1)) return false;
    }
    return true;
  };
  const PICKERS = new Set(['date', 'datetime-local', 'month', 'time', 'week']);
  const ordinary = [];
  for (const el of document.querySelectorAll(selector)) {
    try {
      if (!fields.isSecretValue(el) && (PICKERS.has(el.type) || plain(el.value))) ordinary.push(el);
    } catch {
      // Not known to be ordinary: it stays covered.
    }
  }
  for (const el of ordinary) {
    el.setAttribute(uncover, '');
    // Noted where the page cannot reach (this extension's isolated world),
    // so a check after the capture can tell a field the page gave the
    // attribute itself (see foreignUncovered).
    marked(uncover).add(el);
  }
  return ordinary.length;

  function marked(name) {
    if (!(globalThis.__stepcastMarked instanceof Map)) globalThis.__stepcastMarked = new Map();
    const all = globalThis.__stepcastMarked;
    if (!all.has(name)) {
      all.set(name, new WeakSet());
      if (all.size > 64) all.delete(all.keys().next().value);
    }
    return all.get(name);
  }
}

/**
 * Run in each frame of the tab just after the capture: how many elements
 * carry `uncover` that uncoverOrdinaryFields did not give it, that is, that
 * the page copied it onto (having seen its name come on another field).
 */
function foreignUncovered(uncover) {
  const ours = globalThis.__stepcastMarked instanceof Map ? globalThis.__stepcastMarked.get(uncover) : undefined;
  let foreign = 0;
  for (const el of document.querySelectorAll(`[${uncover}]`)) if (!ours?.has(el)) foreign += 1;
  return foreign;
}

/** Run in each frame of the tab once the covering came off: takes `uncover` off its fields, and keeps a late uncoverOrdinaryFields from setting it. */
function recoverFields(uncover) {
  if (!(globalThis.__stepcastUncovered instanceof Set)) globalThis.__stepcastUncovered = new Set();
  const done = globalThis.__stepcastUncovered;
  done.add(uncover);
  if (done.size > 64) done.delete(done.values().next().value);
  for (const el of document.querySelectorAll(`[${uncover}]`)) el.removeAttribute(uncover);
}

/** Runs `func` with `args` in every frame of `tabId`, or in its top document when some frame refuses. */
async function inFrames(tabId, func, args) {
  const run = (target) => chrome.scripting.executeScript({ target, func, args, injectImmediately: true });
  try {
    return await run({ tabId, allFrames: true });
  } catch {
    return run({ tabId });
  }
}

/** How long a capture waits for the fields to be covered before it goes ahead. */
const COVER_TIMEOUT_MS = 1000;
/**
 * The fields could not be covered (the page did not take the stylesheet in
 * time): a capture that needs them covered is not taken.
 */
export class FieldsUncovered extends Error {}

/** How long a capture waits for a frame painted with the fields covered. */
const PAINT_TIMEOUT_MS = 300;
/**
 * How long a capture waits for the frames to say which fields are not
 * secret, alongside the stylesheet going in; a frame that takes longer
 * keeps every field covered for this capture.
 */
const CLASSIFY_TIMEOUT_MS = 500;

/** How putting the covering in ended. */
const COVERED = 'covered';
const UNSCRIPTABLE = 'unscriptable';
const TIMED_OUT = 'timed out';

const injection = (tabId, css, allFrames = true) => ({ target: allFrames ? { tabId, allFrames } : { tabId }, css, origin: 'USER' });

/**
 * The covering stylesheet of each tab is noted in chrome.storage.session
 * while it is in, so a service worker started after one that stopped
 * mid-capture can take it off: Chrome removes only the exact sheet inserted.
 */
const COVER_PREFIX = 'cover-tab-';

function noteCover(tabId, css) {
  const key = `${COVER_PREFIX}${tabId}`;
  return (css === null ? chrome.storage?.session?.remove(key) : chrome.storage?.session?.set({ [key]: css }))?.catch(() => {});
}

/**
 * Covers the fields of every frame of `tabId` with `css`, or of its top
 * document when some frame refuses (Chrome documents that it skips frames
 * it cannot script, but every other injection here falls back the same way).
 */
async function cover(tabId, css) {
  await noteCover(tabId, css);
  try {
    await chrome.scripting.insertCSS(injection(tabId, css));
  } catch {
    await chrome.scripting.insertCSS(injection(tabId, css, false));
  }
}

/** Takes the covering `css` off every frame, and off the top document on its own, so no refusing frame keeps it there. */
async function uncover(tabId, css) {
  await Promise.allSettled([chrome.scripting.removeCSS(injection(tabId, css)), chrome.scripting.removeCSS(injection(tabId, css, false))]);
  await noteCover(tabId, null);
}

/**
 * Whether `tabId` shows a page no extension may script (chrome://, the Web
 * Store, another extension), which has no typed values of the person's to
 * hide; a page the person did not give this extension access to is not one.
 * (Chrome may not name such a page's address to the extension at all: it is
 * then not taken for one, and its screenshot is skipped.)
 */
async function restricted(tabId) {
  try {
    const { url = '' } = await chrome.tabs.get(tabId);
    return /^(chrome|chrome-extension|devtools|chrome-untrusted|edge):/i.test(url) || /^https:\/\/(chromewebstore\.google\.com|chrome\.google\.com\/webstore)/i.test(url);
  } catch {
    return false;
  }
}

/** Run in the top document: resolves once a frame has been painted since it was called. */
function nextPaint() {
  return new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))));
}

/**
 * Takes the covering off `tabId`, for a tab a previous service worker may
 * have left covered when it stopped mid-capture; nothing to take off is fine.
 */
export async function uncoverTab(tabId) {
  const key = `${COVER_PREFIX}${tabId}`;
  const css = (await chrome.storage?.session?.get(key).catch(() => ({})))?.[key];
  if (typeof css === 'string') await uncover(tabId, css);
}

/**
 * Takes off every covering a previous service worker left noted, whatever
 * the tab: a capture still in flight can note one after the tab's other
 * notes were cleared.
 */
export async function uncoverLeftTabs() {
  const stored = (await chrome.storage?.session?.get(null).catch(() => ({}))) ?? {};
  const tabIds = Object.keys(stored)
    .filter((key) => key.startsWith(COVER_PREFIX))
    .map((key) => Number(key.slice(COVER_PREFIX.length)))
    .filter(Number.isInteger);
  await Promise.allSettled(tabIds.map((tabId) => uncoverTab(tabId)));
}

/** The covering of one tab: how many captures need it, and its inserts and removals, one after another. */
class Covering {
  constructor() {
    this.users = 0;
    this.queue = Promise.resolve();
    /** Settles once the stylesheet is in, or could not be put in. */
    this.covered = Promise.resolve();
    /** The stylesheet put in, and the uncover attribute of its own it leaves fields out by. */
    this.css = null;
    this.uncover = null;
  }

  /** Runs `step` after the steps before it; never rejects (a failed step settles to false). */
  enqueue(step) {
    this.queue = this.queue.then(step).catch(() => false);
    return this.queue;
  }
}

export class FieldMask {
  /** @param {{timeoutMs?: number, paintTimeoutMs?: number, classifyTimeoutMs?: number}} [options] for tests */
  constructor({ timeoutMs = COVER_TIMEOUT_MS, paintTimeoutMs = PAINT_TIMEOUT_MS, classifyTimeoutMs = CLASSIFY_TIMEOUT_MS } = {}) {
    this.timeoutMs = timeoutMs;
    this.paintTimeoutMs = paintTimeoutMs;
    this.classifyTimeoutMs = classifyTimeoutMs;
    /** @type {Map<number, Covering>} by tab ID */
    this.tabs = new Map();
  }

  /**
   * Runs `capture` with the secret fields of `tabId` covered (and those not
   * known to be ordinary in time), and uncovers them after, however it ends. Captures that overlap share one covering, which
   * comes off after the last of them. A page that cannot be scripted (a
   * chrome:// page) or does not answer in time is captured as it is.
   *
   * With `waitForPaint`, the capture also waits (briefly) for a frame painted
   * with the fields covered: chrome.tabs.captureVisibleTab takes the last
   * frame drawn, while the debugger's capture draws a new one. With
   * `required`, a page whose fields could not be covered, or that did not
   * paint with them covered (a hidden window, a busy page), is not
   * captured: it rejects with a FieldsUncovered. Without it, only a page
   * that did not answer in time is not captured; one that cannot be
   * scripted at all (chrome://) is captured as it is.
   * @template T
   * @param {number} tabId
   * @param {() => Promise<T>} capture
   * @param {{waitForPaint?: boolean, required?: boolean}} [options]
   * @returns {Promise<T>}
   */
  /**
   * Rejects with a FieldsUncovered when some element of `tabId` carries
   * `uncover` that this covering did not give it: the page saw the name
   * come on a field and copied it onto another (a secret one) during the
   * capture, so the shot may show that field. Fail closed: a frame that
   * does not answer in time drops the shot too.
   */
  async ownUncoverOnly(tabId, uncover) {
    const results = await withTimeout(inFrames(tabId, foreignUncovered, [uncover]), this.classifyTimeoutMs, 'checking the fields timed out').catch(() => null);
    if (!Array.isArray(results) || results.some((frame) => frame?.result !== 0)) {
      throw new FieldsUncovered('the page gave the covering\'s mark to a field of its own during the capture, so the shot was dropped');
    }
  }

  async around(tabId, capture, { waitForPaint = false, required = false } = {}) {
    let covering = this.tabs.get(tabId);
    if (!covering) {
      covering = new Covering();
      this.tabs.set(tabId, covering);
    }
    covering.users += 1;
    if (covering.users === 1) {
      const uncover = uncoverAttribute();
      const css = maskCss(uncover);
      covering.css = css;
      covering.uncover = uncover;
      covering.covered = covering.enqueue(async () => {
        // Side by side with the stylesheet: until a frame answers, its fields are all covered.
        const classified = inFrames(tabId, uncoverOrdinaryFields, [uncover, COVERABLE]);
        const answered = withTimeout(classified, this.classifyTimeoutMs, 'classifying the fields timed out').catch(() => {});
        try {
          await cover(tabId, css);
        } catch {
          return UNSCRIPTABLE;
        }
        await answered;
        return COVERED;
      });
    }
    try {
      const covered = await withTimeout(covering.covered, this.timeoutMs, 'covering the fields timed out').catch(() => TIMED_OUT);
      if (covered === TIMED_OUT) throw new FieldsUncovered('the typed values could not be hidden in time, so the tab was not captured');
      if (covered === UNSCRIPTABLE && (required || !(await restricted(tabId)))) {
        throw new FieldsUncovered('stepcast may not script this page, so it could not hide the typed values and did not capture the tab');
      }
      if (waitForPaint && covered === COVERED) {
        // At once, not at the document's idle time: a loading page paints too.
        const painted = chrome.scripting.executeScript({ target: { tabId }, func: nextPaint, injectImmediately: true });
        const shown = await withTimeout(painted, this.paintTimeoutMs, 'no frame was painted in time').then(
          () => true,
          () => false,
        );
        if (required && !shown) {
          throw new FieldsUncovered('the tab did not paint with its typed values hidden (its window may be hidden, or the page busy), so it was not captured');
        }
      }
      const shot = await capture();
      if (covered === COVERED) await this.ownUncoverOnly(tabId, covering.uncover);
      return shot;
    } finally {
      covering.users -= 1;
      if (covering.users === 0) {
        // After the insert, even one that timed out, so the page is never left covered.
        const { css, uncover: name } = covering;
        const removed = covering.enqueue(async () => {
          await uncover(tabId, css);
          // Not waited for: a busy page runs it when it gets to it, and the
          // name it takes off is no other covering's.
          inFrames(tabId, recoverFields, [name]).catch(() => {});
        });
        removed.then(() => {
          if (this.tabs.get(tabId) === covering && covering.users === 0) this.tabs.delete(tabId);
        });
      }
    }
  }
}
