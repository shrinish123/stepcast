// What the report's Info pane says of where a tab was recorded: the browser
// and its full version, the platform and its version, the page's viewport,
// the screen, the pixel ratio, the tab's zoom, the language, the time zone,
// the network estimate, the tab's address and title, and this extension's
// version. Nothing else is read: no fingerprint beyond what a bug report
// needs. The host redacts the address and the title like any other.
//
// Read at the start of a recording, at each page load (the viewport and the
// zoom can differ from page to page), and at its end. A page that cannot be
// scripted (chrome://) has no viewport, screen or pixel ratio; the rest is
// read in the service worker, which the page cannot change.

import { withTimeout } from './timing.js';

/** The high-entropy hints asked for: the browser's full version and the platform's version, no more. */
const HINTS = ['fullVersionList', 'platformVersion'];

/** Brands Chrome lists that name no browser (its GREASE brands look like "Not A(Brand"). */
const isFiller = (brand) => /not.?a.?brand/i.test(brand) || brand === 'Chromium';

/**
 * The browser's brand and full version: the first brand that is not
 * Chromium itself or a filler, else Chromium.
 * @param {{brand: string, version: string}[]} list
 */
export function browserBrand(list) {
  if (!Array.isArray(list)) return null;
  const named = list.find((entry) => typeof entry?.brand === 'string' && !isFiller(entry.brand));
  const chosen = named ?? list.find((entry) => entry?.brand === 'Chromium');
  return chosen ? { name: chosen.brand, version: String(chosen.version ?? '') } : null;
}

/** What the service worker read of the browser, with its full versions: it does not change. */
let browser = null;

async function browserInfo() {
  if (browser) return browser;
  const data = globalThis.navigator?.userAgentData;
  let high = null;
  try {
    high = (await data?.getHighEntropyValues?.(HINTS)) ?? null;
  } catch {
    // The low-entropy brands are still there; the next reading asks again.
  }
  const read = {
    browser: browserBrand(high?.fullVersionList) ?? browserBrand(data?.brands),
    os: data?.platform ? { name: data.platform, version: high?.platformVersion ?? '' } : null,
  };
  // Kept for the worker's life only once the full versions were read.
  if (high) browser = read;
  return read;
}

/** Run in the top document of the tab: what only the page knows. */
function readPage() {
  return {
    viewport: { width: innerWidth, height: innerHeight },
    screen: { width: screen.width, height: screen.height },
    devicePixelRatio,
  };
}

/** The network estimate, where the browser gives one. */
function connection() {
  const c = globalThis.navigator?.connection;
  if (!c) return null;
  return { effectiveType: c.effectiveType, downlink: c.downlink, rtt: c.rtt };
}

/**
 * What can be read of where `tabId` is recorded, within `timeoutMs`; parts
 * that cannot be read are left out.
 * @param {number} tabId
 * @param {number} timeoutMs
 */
export async function readEnvironment(tabId, timeoutMs) {
  // Each part on its own: one that fails or hangs leaves the others.
  const settle = (read) => withTimeout(Promise.resolve().then(read), timeoutMs, 'timed out').catch(() => null);
  const [known, tab, zoom, injected] = await Promise.all([
    settle(browserInfo),
    settle(() => chrome.tabs.get(tabId)),
    settle(() => chrome.tabs.getZoom(tabId)),
    settle(() => chrome.scripting.executeScript({ target: { tabId }, func: readPage, injectImmediately: true })),
  ]);
  const page = injected?.[0]?.result ?? {};
  return {
    ...known,
    ...page,
    zoom,
    language: globalThis.navigator?.language,
    timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    utcOffsetMinutes: -new Date().getTimezoneOffset(),
    connection: connection(),
    url: tab?.url,
    title: tab?.title,
    extensionVersion: chrome.runtime.getManifest?.().version,
  };
}
