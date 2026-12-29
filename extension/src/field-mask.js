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
// Only fields whose values the steps would hide stay covered. Meanwhile
// each frame reads its fields: those content/fields.js finds secret (a
// password, a card number, a one-time code: what the steps print
// [redacted] and the replay masks) stay covered, and the values of the
// others are sent to the host in a `classify` request, which runs them
// through the redaction a step's value goes through and says which it
// would mask. Those stay covered too; the rest are given the covering's
// uncover attribute, which the stylesheet leaves out: a search box shows
// what was searched, and a screenshot hides what the steps hide, by
// construction (no rules of its own here to drift from the host's). What a
// field shows is what is asked about: a select's labels, a text field's
// value as it is and as its step sends it. Date, month and time pickers
// that are not secret show without asking, and fields not drawn stay
// covered. Each frame is read and answered on its own, so a busy one keeps
// only its own fields covered. Fail closed: a frame that does not answer in
// time, a host that does not (or a value too long or too many to ask
// about), a field added or changed since it was read, a number field whose
// text cannot be read, and one whose reading failed stay covered; so does
// every field of a frame without content/fields.js. The attribute is taken
// off again after the capture.
//
// Each capture of a tab has a covering of its own, and they take turns; a
// step's capture whose turn comes after a later step is not taken. After
// the capture, every frame given marks is checked: a mark the page copied
// onto a field of its own skips the shot; a field whose text changed, or a
// frame that loaded a page with fields (which the stylesheet is not in),
// takes it once more under a fresh covering, with the changed field
// covered, and skips it if it happens again.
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

import { MAX_CLASSIFY_CHARS, MAX_CLASSIFY_VALUES } from './messages.js';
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
 * Run in each frame of the tab: reads the fields matching `selector`, for
 * the covering named `uncover`. Fields content/fields.js finds secret, and a
 * number field holding text it cannot read (validity.badInput: its value is
 * empty, yet it shows what was typed), are left as they are (covered). Date,
 * month and time pickers that are not secret are returned with no texts:
 * they show without asking. For every other field it returns the texts it
 * shows, for the host to classify
 * (see uncoverFields): a text field's value, and the same with its spaces
 * collapsed, as its step sends it; a select's chosen labels, as its step
 * sends them; every option's label of a list box, which shows them all.
 * The fields and what they showed are kept in the isolated world, which the
 * page cannot reach. Every field is read before any is changed, so the
 * reads share one layout. Nothing is read once the covering came off (this
 * ran late), in a frame without content/fields.js, or in one whose
 * fields.js is not of a recording with redaction on (a frame left from one
 * with it off). Left covered without asking: fields not drawn (no box, or
 * hidden), and, for a `retake`, fields that changed under the capture
 * before it (a clock, a countdown, typing: see checkUncovered).
 * Nothing is given `uncover` here: only uncoverFields does, in time.
 * @returns {{fields: (string[] | null)[]} | null}
 */
function readOrdinaryFields(uncover, selector, retake) {
  const done = globalThis.__stepcastUncovered;
  if (done instanceof Set && done.has(uncover)) return null;
  const fields = globalThis.__stepcastFields;
  if (typeof fields?.isSecretValue !== 'function' || fields.mode?.showSecrets !== false) return null;
  const PICKERS = new Set(['date', 'datetime-local', 'month', 'time', 'week']);
  const collapse = (text) => String(text ?? '').replace(/\s+/g, ' ').trim();
  // What `el` shows, as texts; null when that cannot be read.
  const shown = (el) => {
    if (el.tagName === 'SELECT') {
      const box = el.multiple || el.size > 1;
      const options = box ? [...el.options] : [...el.selectedOptions];
      return box ? options.map((option) => collapse(option.label)) : [collapse(options.map((option) => option.label).join(', '))];
    }
    if (el.validity?.badInput) return null;
    if (typeof el.value !== 'string') return null;
    const collapsed = collapse(el.value);
    return collapsed === el.value ? [el.value] : [el.value, collapsed];
  };
  // The fields that changed under the capture before, left covered by its retake only.
  if (!retake || !(globalThis.__stepcastUnstable instanceof WeakSet)) globalThis.__stepcastUnstable = new WeakSet();
  const unstable = retake ? globalThis.__stepcastUnstable : null;
  const drawn = (el) => {
    if (typeof el.getClientRects === 'function' && el.getClientRects().length === 0) return false;
    const style = typeof getComputedStyle === 'function' ? getComputedStyle(el) : null;
    return !style || (style.visibility !== 'hidden' && style.visibility !== 'collapse');
  };
  const ordinary = [];
  for (const el of document.querySelectorAll(selector)) {
    try {
      if (unstable?.has(el) || !drawn(el)) continue;
      if (fields.isSecretValue(el)) continue;
      // A picker shows a date or a time: what it shows is noted, and it is not asked about.
      if (PICKERS.has(el.type) && !el.validity?.badInput) {
        ordinary.push([el, [el.value], true]);
        continue;
      }
      const texts = shown(el);
      if (texts) ordinary.push([el, texts, false]);
    } catch {
      // Not known to be ordinary: it stays covered.
    }
  }
  if (!(globalThis.__stepcastCovers instanceof Map)) globalThis.__stepcastCovers = new Map();
  const covers = globalThis.__stepcastCovers;
  // The fields read, and those given `uncover` with what they showed then.
  covers.set(uncover, { read: ordinary, marked: new Map() });
  if (covers.size > 64) covers.delete(covers.keys().next().value);
  return { fields: ordinary.map(([, texts, picker]) => (picker ? null : texts)) };
}

/**
 * Run in one frame of the tab once the host has answered: gives `uncover`
 * to the fields readOrdinaryFields read at `indexes`, unless the covering
 * came off meanwhile, it runs at or after `until` (Date.now(): the capture
 * may be under way without waiting for it), or the field no longer shows
 * what the host was asked about (the page changed it). Returns how many it
 * gave it to.
 */
function uncoverFields(uncover, indexes, until) {
  const done = globalThis.__stepcastUncovered;
  if (done instanceof Set && done.has(uncover)) return 0;
  if (!(Date.now() < until)) return 0;
  const state = globalThis.__stepcastCovers instanceof Map ? globalThis.__stepcastCovers.get(uncover) : undefined;
  if (!state) return 0;
  const collapse = (text) => String(text ?? '').replace(/\s+/g, ' ').trim();
  const shown = (el, picker) => {
    if (picker) return el.validity?.badInput ? null : [el.value];
    if (el.tagName === 'SELECT') {
      const box = el.multiple || el.size > 1;
      const options = box ? [...el.options] : [...el.selectedOptions];
      return box ? options.map((option) => collapse(option.label)) : [collapse(options.map((option) => option.label).join(', '))];
    }
    if (el.validity?.badInput || typeof el.value !== 'string') return null;
    const collapsed = collapse(el.value);
    return collapsed === el.value ? [el.value] : [el.value, collapsed];
  };
  let given = 0;
  for (const i of indexes) {
    const [el, texts, picker] = state.read[i] ?? [];
    if (!el) continue;
    const now = JSON.stringify(shown(el, picker));
    if (now !== JSON.stringify(texts)) continue;
    el.setAttribute(uncover, '');
    state.marked.set(el, now);
    given += 1;
  }
  return given;
}

/**
 * Run in each frame of the tab just after the capture: how many elements
 * carry `uncover` that readOrdinaryFields and uncoverFields did not give it
 * (`foreign`: the page copied it on, having seen its name come on another
 * field), and how many of those given it no longer show what they showed
 * when they were (`changed`: typing, a password manager's fill, a value the
 * page wrote after it saw the attribute come). A field that changed is
 * left covered when the capture is taken again.
 */
function checkUncovered(uncover) {
  const state = globalThis.__stepcastCovers instanceof Map ? globalThis.__stepcastCovers.get(uncover) : undefined;
  const collapse = (text) => String(text ?? '').replace(/\s+/g, ' ').trim();
  const PICKERS = new Set(['date', 'datetime-local', 'month', 'time', 'week']);
  const shown = (el) => {
    if (el.tagName === 'SELECT') {
      const box = el.multiple || el.size > 1;
      const options = box ? [...el.options] : [...el.selectedOptions];
      return box ? options.map((option) => collapse(option.label)) : [collapse(options.map((option) => option.label).join(', '))];
    }
    if (PICKERS.has(el.type) && !el.validity?.badInput) return [el.value];
    if (el.validity?.badInput || typeof el.value !== 'string') return null;
    const collapsed = collapse(el.value);
    return collapsed === el.value ? [el.value] : [el.value, collapsed];
  };
  let foreign = 0;
  let changed = 0;
  for (const el of document.querySelectorAll(`[${uncover}]`)) {
    const snapshot = state?.marked.get(el);
    if (snapshot === undefined) foreign += 1;
    else if (JSON.stringify(shown(el)) !== snapshot) {
      changed += 1;
      // The retake leaves it covered, without asking: it changes under the capture.
      if (!(globalThis.__stepcastUnstable instanceof WeakSet)) globalThis.__stepcastUnstable = new WeakSet();
      globalThis.__stepcastUnstable.add(el);
    }
  }
  return { foreign, changed };
}

/** Run in a frame that loaded a page during the capture: how many fields it has that the covering would have covered. */
function countFields(selector) {
  return document.querySelectorAll(selector).length;
}

/** Run in each frame of the tab once the covering came off: takes `uncover` off its fields, and keeps a late readOrdinaryFields or uncoverFields from setting it. */
function recoverFields(uncover) {
  if (!(globalThis.__stepcastUncovered instanceof Set)) globalThis.__stepcastUncovered = new Set();
  const done = globalThis.__stepcastUncovered;
  done.add(uncover);
  if (done.size > 64) done.delete(done.values().next().value);
  for (const el of document.querySelectorAll(`[${uncover}]`)) el.removeAttribute(uncover);
  globalThis.__stepcastCovers?.delete?.(uncover);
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

/**
 * The frames of `tabId`, by ID, so each is read and answered on its own and
 * a busy one holds up no other; null when Chrome does not say (every frame
 * is then asked at once, as one).
 */
async function frameIds(tabId) {
  const frames = await documents(tabId);
  return frames === null ? null : [...frames.keys()];
}

/**
 * The document each frame of `tabId` shows, by frame ID; null when Chrome
 * does not say. A frame that loads a page after the covering went in has a
 * new document, which the covering's stylesheet is not in.
 */
async function documents(tabId) {
  try {
    const frames = await chrome.webNavigation.getAllFrames({ tabId });
    const shown = new Map();
    for (const frame of Array.isArray(frames) ? frames : []) {
      if (Number.isSafeInteger(frame?.frameId)) shown.set(frame.frameId, typeof frame.documentId === 'string' ? frame.documentId : null);
    }
    return shown.size > 0 ? shown : null;
  } catch {
    return null;
  }
}

/** How long a capture waits for the fields to be covered before it goes ahead. */
const COVER_TIMEOUT_MS = 1000;
/**
 * The fields could not be covered (the page did not take the stylesheet in
 * time): a capture that needs them covered is not taken.
 */
export class FieldsUncovered extends Error {}

/** Why a step's capture that a later step overtook is not taken (see FieldMask.around). */
export const OVERTAKEN = 'a later step came before it was taken, so it would have shown that step\'s page';

/** A capture taken under a covering that something got past: taken again, once (see FieldMask.coveredCapture). */
class Retake extends Error {}

/** How long a capture waits for a frame painted with the fields covered. */
const PAINT_TIMEOUT_MS = 300;
/**
 * How long a capture waits for each frame to read its fields and the host
 * to say which values it would mask, alongside the stylesheet going in;
 * the fields of a frame not done in time stay covered for this capture,
 * and the other frames' do not wait for it.
 */
const CLASSIFY_TIMEOUT_MS = 750;
/** How long the check after a capture waits for each frame (see check). */
const CHECK_TIMEOUT_MS = 1500;
/** The most characters of field values one classify sends, together. */
const MAX_CLASSIFY_TOTAL = 256 * 1024;

/** How putting the covering in ended. */
const COVERED = 'covered';
const UNSCRIPTABLE = 'unscriptable';
const TIMED_OUT = 'timed out';

const injection = (tabId, css, allFrames = true) => ({ target: allFrames ? { tabId, allFrames } : { tabId }, css, origin: 'USER' });

/**
 * Each covering stylesheet of a tab is noted in chrome.storage.session while
 * it is in (`cover-tab-<tab>-<attribute>`), so a service worker started
 * after one that stopped mid-capture can take it off: Chrome removes only
 * the exact sheet inserted.
 */
const COVER_PREFIX = 'cover-tab-';

const coverKey = (tabId, name) => `${COVER_PREFIX}${tabId}-${name}`;

function noteCover(key, css) {
  return (css === null ? chrome.storage?.session?.remove(key) : chrome.storage?.session?.set({ [key]: css }))?.catch(() => {});
}

/**
 * Covers the fields of every frame of `tabId` with `css`, or of its top
 * document when some frame refuses (Chrome documents that it skips frames
 * it cannot script, but every other injection here falls back the same way).
 */
async function cover(tabId, css, key) {
  await noteCover(key, css);
  try {
    await chrome.scripting.insertCSS(injection(tabId, css));
  } catch {
    await chrome.scripting.insertCSS(injection(tabId, css, false));
  }
}

/** Takes the covering `css` off every frame, and off the top document on its own, so no refusing frame keeps it there. */
async function uncover(tabId, css, key) {
  await Promise.allSettled([chrome.scripting.removeCSS(injection(tabId, css)), chrome.scripting.removeCSS(injection(tabId, css, false))]);
  await noteCover(key, null);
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

/** The noted coverings, as [tabId, key, css]. */
async function notedCovers() {
  const stored = (await chrome.storage?.session?.get(null).catch(() => ({}))) ?? {};
  return Object.entries(stored)
    .filter(([key, css]) => key.startsWith(COVER_PREFIX) && typeof css === 'string')
    .map(([key, css]) => [Number.parseInt(key.slice(COVER_PREFIX.length), 10), key, css])
    .filter(([tabId]) => Number.isInteger(tabId));
}

/**
 * Takes the coverings off `tabId`, for a tab a previous service worker may
 * have left covered when it stopped mid-capture; nothing to take off is fine.
 */
export async function uncoverTab(tabId) {
  const left = (await notedCovers()).filter(([tab]) => tab === tabId);
  await Promise.allSettled(left.map(([, key, css]) => uncover(tabId, css, key)));
}

/**
 * Takes off every covering a previous service worker left noted, whatever
 * the tab: a capture still in flight can note one after the tab's other
 * notes were cleared.
 */
export async function uncoverLeftTabs() {
  await Promise.allSettled((await notedCovers()).map(([tabId, key, css]) => uncover(tabId, css, key)));
}

export class FieldMask {
  /**
   * @param {object} [options]
   * @param {(tabId: number, values: string[]) => Promise<boolean[] | null>} [options.classify]
   *   asks the host which of `values` it would mask in a step of `tabId`'s
   *   session (Recorder.classify); null, or no answer, covers them all
   * @param {number} [options.timeoutMs] for tests, and the other timeouts
   */
  constructor({
    classify = async () => null,
    timeoutMs = COVER_TIMEOUT_MS,
    paintTimeoutMs = PAINT_TIMEOUT_MS,
    classifyTimeoutMs = CLASSIFY_TIMEOUT_MS,
    checkTimeoutMs = CHECK_TIMEOUT_MS,
  } = {}) {
    this.classify = classify;
    this.timeoutMs = timeoutMs;
    this.paintTimeoutMs = paintTimeoutMs;
    this.classifyTimeoutMs = classifyTimeoutMs;
    this.checkTimeoutMs = checkTimeoutMs;
    /** The capture of each tab under way, by tab ID: the next one waits for it. */
    this.queues = new Map();
    /** The removal of each tab's last stylesheet, by tab ID. */
    this.removals = new Map();
  }

  /**
   * Reads the ordinary fields of each frame of `tabId`, asks the host which
   * of their texts it would mask, and gives the fields whose texts it would
   * all show `uncover`: each frame on its own, within `budgetMs`, so
   * a busy frame keeps only its own fields covered and holds up no other.
   * Each frame sent uncoverFields is added to `marked` first (the check
   * after the capture asks them). Never rejects: what failed stays covered.
   */
  async uncoverOrdinary(tabId, uncover, marked, retake = false, budgetMs = this.classifyTimeoutMs) {
    const until = Date.now() + budgetMs;
    const inTime = () => Date.now() < until;
    const ids = await frameIds(tabId);
    const read = (target) =>
      withTimeout(
        chrome.scripting.executeScript({ target, func: readOrdinaryFields, args: [uncover, COVERABLE, retake], injectImmediately: true }),
        Math.max(0, until - Date.now()),
        'the frame did not read its fields in time',
      );
    const one = async (frameId, target) => {
      const results = await read(target);
      await Promise.all(
        (Array.isArray(results) ? results : []).map((frame) => this.answerFrame(tabId, frame?.frameId ?? frameId ?? 0, uncover, frame?.result, until, inTime, marked)),
      );
    };
    const runs = ids === null ? [one(null, { tabId, allFrames: true })] : ids.map((frameId) => one(frameId, { tabId, frameIds: [frameId] }));
    // Each frame on its own: one that fails or is slow leaves the others be.
    await Promise.all(runs.map((run) => run.catch(() => {})));
  }

  /** Asks the host about the texts one frame read, and uncovers the fields it would show, until `until`. */
  async answerFrame(tabId, frameId, uncover, read, until, inTime, marked) {
    if (!read || !Array.isArray(read.fields)) return;
    // What is asked about: the field each text is of, up to the caps; a field with a text past them stays covered.
    const of = [];
    const values = [];
    let total = 0;
    const shown = new Set();
    read.fields.forEach((texts, index) => {
      // A picker shows without asking.
      if (texts === null) {
        shown.add(index);
        return;
      }
      if (!Array.isArray(texts) || texts.length === 0) return;
      if (texts.some((text) => typeof text !== 'string' || text.length > MAX_CLASSIFY_CHARS)) return;
      const size = texts.reduce((sum, text) => sum + text.length, 0);
      if (values.length + texts.length > MAX_CLASSIFY_VALUES || total + size > MAX_CLASSIFY_TOTAL) return;
      total += size;
      shown.add(index);
      for (const text of texts) {
        of.push(index);
        values.push(text);
      }
    });
    // Pickers show at once, whatever the host takes to answer about the rest.
    const pickers = read.fields.flatMap((texts, index) => (texts === null ? [index] : []));
    if (pickers.length > 0 && inTime()) {
      marked.add(frameId);
      await this.uncoverIn(tabId, frameId, uncover, pickers, until);
    }
    for (const index of pickers) shown.delete(index);
    if (values.length > 0) {
      let masked = null;
      try {
        masked = inTime() ? await this.classify(tabId, values) : null;
      } catch {
        // No answer: every field asked about stays covered.
      }
      if (Array.isArray(masked) && masked.length === values.length) {
        masked.forEach((mask, i) => {
          if (mask !== false) shown.delete(of[i]);
        });
      } else {
        for (const index of of) shown.delete(index);
      }
    }
    // An answer that came after the capture went ahead uncovers nothing.
    if (shown.size === 0 || !inTime()) return;
    marked.add(frameId);
    await this.uncoverIn(tabId, frameId, uncover, [...shown], until);
  }

  /** Runs uncoverFields in one frame; a frame that refuses keeps its fields covered. */
  uncoverIn(tabId, frameId, uncover, indexes, until) {
    return chrome.scripting
      .executeScript({ target: { tabId, frameIds: [frameId] }, func: uncoverFields, args: [uncover, indexes, until], injectImmediately: true })
      .catch(() => {});
  }

  /**
   * Rejects with a FieldsUncovered when, in a frame of `tabId` that was
   * sent uncoverFields (`frames`), some element carries `uncover` that this covering did not give it
   * (the page saw the name come on a field and copied it onto another, a
   * secret one), or a field given it no longer shows what the host was asked
   * about (typing, a fill, a value the page wrote then): the shot may show a
   * secret. Fail closed: a frame that cannot be checked in time drops the
   * shot too, said as such, unless Chrome says the frame is gone. Before
   * those, every frame is compared with `before` (documents()): a frame
   * that loaded a page since the covering went in rejects with a Retake.
   * The same for a field that changed. A frame never sent uncoverFields has no field
   * given the name, and no page in it can have seen it come; it is not
   * asked.
   */
  async check(tabId, uncover, frames, before) {
    // The frames now, and the document each shows: one that loaded a page
    // since the covering went in shows that page uncovered, if it has fields.
    const after = before === null ? null : await documents(tabId);
    if (before !== null && after === null) {
      throw new FieldsUncovered('stepcast could not check afterwards which frames the page had loaded');
    }
    const loaded = after === null ? [] : [...after].filter(([frameId, documentId]) => !before.has(frameId) || before.get(frameId) !== documentId).map(([frameId]) => frameId);
    const [results, newFields] = await Promise.all([
      Promise.all(frames.map((frameId) => this.inFrame(tabId, frameId, checkUncovered, [uncover], this.checkTimeoutMs))),
      // A new document with no field in it shows nothing the covering missed (a page adding empty frames).
      Promise.all(loaded.map((frameId) => this.inFrame(tabId, frameId, countFields, [COVERABLE], this.checkTimeoutMs))),
    ]);
    // A frame taken out of the page since has nothing left to show: one
    // missing from the listing after the capture, or from one taken once
    // the frames answered (or failed to: removed meanwhile).
    const since = after === null || [...results, ...newFields].every((answer) => answer !== null && answer !== undefined) ? after : await documents(tabId);
    const gone = (frameId) => (after !== null && !after.has(frameId)) || (since !== null && !since.has(frameId));
    if (results.some((result, i) => (!result || typeof result !== 'object') && !gone(frames[i]))) {
      throw new FieldsUncovered('stepcast could not check afterwards that only the fields it left uncovered showed');
    }
    if (results.some((result) => result?.foreign > 0)) {
      throw new FieldsUncovered('the page gave the cover\'s mark to another field of its own, which might have shown a secret');
    }
    // Both are checked before either is said, so a field that changed is left covered by the retake either way.
    const changed = results.some((result) => result?.changed > 0);
    if (newFields.some((count, i) => count !== 0 && !gone(loaded[i]))) {
      // A frame that answered with fields, or did not answer and is still there.
      throw new Retake('a frame loaded a page with fields while it was taken, which the covering did not reach');
    }
    if (changed) throw new Retake('a field\'s text changed while it was taken (typing, a fill, a clock)');
  }

  /** Runs `func` in one frame of `tabId`, within `timeoutMs`; its result, or null. */
  inFrame(tabId, frameId, func, args, timeoutMs) {
    return withTimeout(chrome.scripting.executeScript({ target: { tabId, frameIds: [frameId] }, func, args, injectImmediately: true }), timeoutMs, 'the frame did not answer in time').then(
      (answer) => answer?.[0]?.result ?? null,
      () => null,
    );
  }

  /**
   * Runs `capture` with the fields of `tabId` covered whose values the host
   * would mask in a step (and those not known in time), and uncovers them
   * after, however it ends. Each capture has a covering of its own, read
   * and asked about afresh, and the captures of a tab take turns. A page
   * that cannot be scripted (a chrome:// page) or does not answer in time
   * is captured as it is.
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
   * @param {object} [options]
   * @param {boolean} [options.waitForPaint] wait for a frame painted with the fields covered (see above)
   * @param {boolean} [options.required] reject with a FieldsUncovered rather than capture a page whose fields could not be covered
   * @param {() => boolean} [options.stale] true once a later step overtook this step's capture: it is then not taken (checked at its turn, before and after the capture)
   * @param {number} [options.classifyMs] how long to wait for the host's answer, at most classifyTimeoutMs: fields not answered for by then stay covered
   * @returns {Promise<T>}
   */
  async around(tabId, capture, options = {}) {
    // One capture of a tab at a time: a second covering's stylesheet would
    // cover what the first one's capture shows. One whose turn comes after
    // it went stale (a later step came: the page is that step's now) is
    // not taken.
    const previous = this.queues.get(tabId) ?? Promise.resolve();
    const turn = previous.then(() => {
      if (options.stale?.()) throw new FieldsUncovered(OVERTAKEN);
      return this.coveredCapture(tabId, capture, options);
    });
    // The next waits until this one's stylesheet came off too, but no longer than a capture may wait to be covered.
    const settled = turn
      .catch(() => {})
      .then(() => withTimeout(this.removals.get(tabId) ?? Promise.resolve(), this.timeoutMs, 'uncovering timed out').catch(() => {}));
    this.queues.set(tabId, settled);
    settled.then(() => {
      if (this.queues.get(tabId) === settled) this.queues.delete(tabId);
    });
    return turn;
  }

  /**
   * One capture, under a covering of its own; taken once more, under a
   * fresh covering, when a frame loaded a page or a field changed under the
   * first (the field is then left covered). Twice in a row, it is skipped.
   */
  async coveredCapture(tabId, capture, options) {
    try {
      return await this.once(tabId, capture, options);
    } catch (error) {
      if (!(error instanceof Retake)) throw error;
      try {
        return await this.once(tabId, capture, { ...options, retake: true });
      } catch (again) {
        if (again instanceof Retake) throw new FieldsUncovered(`${again.message}, and again when it was taken once more`);
        throw again;
      }
    }
  }

  async once(tabId, capture, options = {}) {
    const { waitForPaint = false, required = false, retake = false } = options;
    // A step's capture waits less for the host (classifyMs): fields not answered for stay covered.
    const budgetMs = Math.min(this.classifyTimeoutMs, options.classifyMs ?? this.classifyTimeoutMs);
    const name = uncoverAttribute();
    const css = maskCss(name);
    const key = coverKey(tabId, name);
    // The documents before the stylesheet goes in: one that comes after it has none.
    const before = await documents(tabId);
    // Side by side with the stylesheet: until a frame and the host answer, its fields are covered.
    const marked = new Set();
    const classified = this.uncoverOrdinary(tabId, name, marked, retake, budgetMs);
    const inserted = cover(tabId, css, key).then(
      () => COVERED,
      () => UNSCRIPTABLE,
    );
    const ready = inserted.then(async (how) => {
      if (how === COVERED) await withTimeout(classified, budgetMs + 10, 'classifying the fields timed out').catch(() => {});
      return how;
    });
    try {
      const covered = await withTimeout(ready, this.timeoutMs, 'covering the fields timed out').catch(() => TIMED_OUT);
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
      // Covering may take a while (a slow host): a step's capture that a later step overtook meanwhile is not taken.
      if (options.stale?.()) throw new FieldsUncovered(OVERTAKEN);
      const shot = await capture();
      // And one a later step came during: the picture may show that step's page.
      if (options.stale?.()) throw new FieldsUncovered(OVERTAKEN);
      // Every frame sent its marks, however slow the host was: a page that
      // saw one come may have copied it on. And every frame's document.
      if (covered === COVERED) await this.check(tabId, name, [...marked], before);
      return shot;
    } finally {
      // After the insert, even one that timed out, so the page is never left covered.
      const removed = inserted.then(async () => {
        await uncover(tabId, css, key);
        // Not waited for: a busy page runs it when it gets to it, and the
        // name it takes off is no other covering's.
        inFrames(tabId, recoverFields, [name]).catch(() => {});
      });
      this.removals.set(tabId, removed);
    }
  }
}
