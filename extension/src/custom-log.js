// The logs and events the recorded page adds itself (README, "Custom logs"),
// as content/steps.js reports them. Each goes to the host as a
// Runtime.consoleAPICalled event, so the rules that redact the page's console
// text redact it too; `stepcast.custom` tells the report it is the page's own
// entry, and whether it is a named event, which the Steps list shows.

/** Entries kept of one recording. */
export const MAX_CUSTOM = 1000;
const MAX_TEXT = 500;
/** content/steps.js sends JSON of 3,000 characters at most. */
const MAX_DATA = 3100;

const string = (value) => ({ type: 'string', value });

/**
 * `[method, params, t]` for one report `{custom, text, data, t}`, or null
 * when it is malformed. `data` is JSON text, or null.
 */
export function customEvent({ custom, text, data, t } = {}) {
  if ((custom !== 'log' && custom !== 'event') || typeof text !== 'string') return null;
  const args = [string(text.slice(0, MAX_TEXT))];
  if (typeof data === 'string') args.push(string(data.slice(0, MAX_DATA)));
  return ['Runtime.consoleAPICalled', { type: 'log', args, stepcast: { custom } }, Number.isFinite(t) ? t : undefined];
}

/** The console warning that says further entries are left out. */
export function customLimitEvent() {
  const message = `stepcast: custom logs and events past the first ${MAX_CUSTOM.toLocaleString('en-US')} were left out`;
  return ['Runtime.consoleAPICalled', { type: 'warning', args: [string(message)] }];
}
