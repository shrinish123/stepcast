// Screenshots of a tab recorded without the debugger, with
// chrome.tabs.captureVisibleTab. It captures what its window shows, so only
// a tab that is the active tab of its window can be captured: a screenshot
// of any other tab is skipped, with the reason, rather than taken of the
// wrong tab. The tab is checked before the capture and again after it, so a
// switch to another tab during the capture drops that screenshot too.
//
// Chrome allows an extension MAX_CAPTURE_VISIBLE_TAB_CALLS_PER_SECOND (2)
// captures a second, across all its tabs, and fails the rest; captures are
// made one after another, at least MIN_INTERVAL_MS apart.

import { FieldsUncovered } from './field-mask.js';
import { withTimeout } from './timing.js';

const MIN_INTERVAL_MS = 550;

export const NOT_SHOWN = 'the tab was not the one showing in its window, and without the debugger Chrome captures only that one';

/** How long Chrome may take over one capture, while the fields stay covered. */
const CAPTURE_TIMEOUT_MS = 2000;

/** A screenshot not taken, and why, said for people. */
export class ShotSkipped extends Error {}

export class VisibleTabCapture {
  /** @param {{minIntervalMs?: number}} [options] for tests */
  constructor({ minIntervalMs = MIN_INTERVAL_MS } = {}) {
    this.minIntervalMs = minIntervalMs;
    this.queue = Promise.resolve();
    this.lastAt = -Infinity;
  }

  /**
   * Captures `tabId` as a base64 JPEG at `params.quality` (0 to 100).
   * Rejects with a ShotSkipped saying why when it cannot, or with a
   * TimeoutError after `timeoutMs`.
   * @param {number} tabId
   * @param {{quality: number}} params
   * @param {number} timeoutMs
   * @param {(capture: () => Promise<string>) => Promise<string>} [around] runs
   *   the capture itself, after the wait for its turn (FieldMask.around)
   */
  capture(tabId, params, timeoutMs, around = (capture) => capture()) {
    const caller = { gaveUp: false };
    const taken = this.queue.then(() => this.take(tabId, params, around, caller));
    // One that failed does not hold up the next, but the next waits for it
    // to settle, even past its timeout, so their spacing is kept.
    this.queue = taken.catch(() => {});
    return withTimeout(taken, timeoutMs, 'screenshot timed out').catch((error) => {
      // Not taken later for nobody: its turn, if it is still to come, is skipped.
      caller.gaveUp = true;
      throw error;
    });
  }

  async take(tabId, { quality }, around, caller) {
    const wait = this.lastAt + this.minIntervalMs - Date.now();
    if (wait > 0) await new Promise((resolve) => setTimeout(resolve, wait));
    if (caller.gaveUp) throw new ShotSkipped('the screenshot waited too long for its turn');
    const before = await shownTab(tabId);
    let dataUrl;
    try {
      dataUrl = await around(() =>
        withTimeout(chrome.tabs.captureVisibleTab(before.windowId, { format: 'jpeg', quality }), CAPTURE_TIMEOUT_MS, 'no picture in time'),
      );
    } catch (error) {
      if (error instanceof FieldsUncovered) throw new ShotSkipped(error.message);
      throw new ShotSkipped(`Chrome could not capture the tab (${error instanceof Error ? error.message : String(error)})`);
    } finally {
      this.lastAt = Date.now();
    }
    const after = await shownTab(tabId);
    if (after.windowId !== before.windowId) throw new ShotSkipped(NOT_SHOWN);
    const comma = typeof dataUrl === 'string' ? dataUrl.indexOf(',') : -1;
    if (comma === -1) throw new ShotSkipped('Chrome returned no picture of the tab');
    return dataUrl.slice(comma + 1);
  }
}

/** The tab, if it is the one its window shows in a window that is not minimised; otherwise a ShotSkipped. */
async function shownTab(tabId) {
  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch {
    throw new ShotSkipped('the tab had closed');
  }
  if (!tab.active) throw new ShotSkipped(NOT_SHOWN);
  const window = await (chrome.windows?.get(tab.windowId) ?? Promise.resolve(null)).catch(() => null);
  if (window?.state === 'minimized') throw new ShotSkipped(NOT_SHOWN);
  return tab;
}
