// The logs and events the recorded page adds itself (README, "Custom logs"),
// as content/steps.js reports them. Each goes to the host as a
// Runtime.consoleAPICalled event, so the rules that redact the page's console
// text redact it too; `stepcast.custom` tells the report it is the page's own
// entry, and whether it is a named event, which the Steps list shows.
//
// Nothing is cut here: a secret cut in two is not recognised. What is too long
// to send is left out whole, and the report cuts the redacted text.

/** Entries kept of one recording; of one frame inside the page; of all those frames together. */
export const MAX_CUSTOM = 1000;
export const MAX_CUSTOM_FRAME = 100;
export const MAX_CUSTOM_FRAMES = 300;
/** content/steps.js sends a message of 16,000 characters and JSON data of 3,000 at most. */
const MAX_TEXT = 16000;
const MAX_DATA = 3000;

const string = (value) => ({ type: 'string', value: value.toWellFormed() });
const whole = (value, max, what) => string(value.length > max ? `[${what} over ${max} characters left out]` : value);

/**
 * `[method, params, t]` for one report `{custom, text, data, t}`, or null
 * when it is malformed. `data` is JSON text, or null. `frame` is the origin
 * of the frame inside the page that sent it, or null for the page itself.
 */
export function customEvent({ custom, text, data, t } = {}, frame = null) {
  if ((custom !== 'log' && custom !== 'event') || typeof text !== 'string') return null;
  const args = [whole(text, MAX_TEXT, 'message')];
  if (typeof data === 'string') args.push(whole(data, MAX_DATA, 'data'));
  const params = { type: 'log', args, stepcast: { custom } };
  if (frame !== null) params.stepcastTarget = { type: 'iframe', origin: frame };
  return ['Runtime.consoleAPICalled', params, Number.isFinite(t) ? t : undefined];
}

const warning = (message) => ['Runtime.consoleAPICalled', { type: 'warning', args: [string(message)] }];

/** The console warning that says further entries are left out. */
const limitEvent = (what) => warning(`stepcast: custom logs and events ${what} were left out`);

/** The console warning of a recording whose posts listener Chrome would not register. */
export const postsMissedEvent = (error) =>
  warning(`stepcast: custom logs and events posted while a page loads may be missing: ${String(error?.message ?? error)}`);

const count = (n) => n.toLocaleString('en-US');

/**
 * What one recording still takes: frames inside the page, which may be other
 * sites' adverts and widgets, get a smaller share, so they cannot use up the
 * page's own.
 */
export class CustomBudget {
  total = 0;
  inFrames = 0;
  frames = new Map();
  said = new Set();

  /** `true` to keep an entry of `frameId`; else the warning to post, the first time, or `false`. */
  admit(frameId) {
    if (this.total >= MAX_CUSTOM) return this.#refuse('total', `past the first ${count(MAX_CUSTOM)}`);
    if (frameId !== 0) {
      const used = this.frames.get(frameId) ?? 0;
      if (used >= MAX_CUSTOM_FRAME || this.inFrames >= MAX_CUSTOM_FRAMES) {
        return this.#refuse('frames', `of frames inside the page past ${MAX_CUSTOM_FRAME} each, or ${MAX_CUSTOM_FRAMES} in all,`);
      }
      this.frames.set(frameId, used + 1);
      this.inFrames += 1;
    }
    this.total += 1;
    return true;
  }

  #refuse(limit, what) {
    if (this.said.has(limit)) return false;
    this.said.add(limit);
    return limitEvent(what);
  }
}
