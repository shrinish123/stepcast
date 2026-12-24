// Service worker: wires the native host, the recorder, the page step listener
// and the popup together. The exports are for the tests.

import * as messages from './messages.js';
import { NativeHost } from './native-host.js';
import { Recorder } from './recorder.js';

export const host = new NativeHost({
  onMessage: (message) => onHostMessage(message),
  // The host saved what it had. Nothing recorded from here on could be
  // saved, and a new host would not know these sessions, so drop them rather
  // than keep the debugger banner up over a recording that goes nowhere.
  onDisconnect: (reason) => recorder.abortAll(`the stepcast app disconnected (${reason})`),
});
export const recorder = new Recorder(host);

/** Commands from the CLI (through the host), and report notices. */
export async function onHostMessage(raw) {
  const message = messages.parseHostMessage(raw);
  if (!message) {
    host.send(messages.error(`unknown message from the host: ${JSON.stringify(raw).slice(0, 200)}`));
    return;
  }
  try {
    switch (message.type) {
      case 'start':
        await recorder.start(await findTab(message.match));
        break;
      case 'stop':
        await recorder.stopAll();
        break;
      case 'mark':
        recorder.mark(message.text);
        break;
      case 'report':
        await chrome.storage.local.set({ lastReport: message.path });
        break;
    }
  } catch (error) {
    host.send(messages.error(error));
  }
}

/**
 * The first tab whose URL contains `match`, or the active tab when there is
 * no `match`. A match that fits no tab is an error, not some other tab.
 * `tab.url` is set for every page the extension may access (the <all_urls>
 * host permission), so the `tabs` permission is not needed.
 */
async function findTab(match) {
  if (match) {
    const tabs = await chrome.tabs.query({});
    const hit = tabs.find((tab) => tab.url?.includes(match));
    if (!hit) throw new Error(`no open tab's address contains "${match}"`);
    return hit;
  }
  const [active] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
  if (!active) throw new Error('there is no tab to record');
  return active;
}

/** Requests from popup/popup.js. Resolves to the reply. */
export async function onPopupMessage(message) {
  switch (message.popup) {
    case 'status': {
      const { lastReport } = await chrome.storage.local.get('lastReport');
      return {
        connected: host.connected,
        error: host.lastError,
        recording: recorder.recording,
        tabs: await recordedTabs(),
        notice: recorder.notice,
        lastReport,
      };
    }
    case 'start':
      try {
        await recorder.start(await chrome.tabs.get(message.tabId));
        return { ok: true };
      } catch (error) {
        return { ok: false, error: messages.errorText(error) };
      }
    case 'stop':
      await recorder.stopAll();
      return { ok: true };
    default:
      return { ok: false, error: `unknown request ${message.popup}` };
  }
}

/** The tabs being recorded, for the popup; a tab that just closed is left out. */
async function recordedTabs() {
  const tabs = await Promise.all(
    recorder.recordedTabIds.map((id) =>
      chrome.tabs.get(id).then(
        (tab) => ({ id: tab.id, title: tab.title ?? '', url: tab.url ?? '' }),
        () => null,
      ),
    ),
  );
  return tabs.filter(Boolean);
}

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  if (message?.stepcast === 'step') {
    if (sender.tab?.id !== undefined) recorder.onStep(sender.tab.id, message);
    return false;
  }
  if (typeof message?.popup === 'string' && !sender.tab) {
    onPopupMessage(message).then(reply, (error) => reply({ ok: false, error: messages.errorText(error) }));
    return true;
  }
  return false;
});

// Chrome starts the worker for these events only if they have listeners, so
// these bring the host, and the control socket `stepcast start` talks to, up
// with the browser and after an install or update. connect() does nothing
// while connected, and the worker connects as it starts anyway.
chrome.runtime.onStartup.addListener(() => host.connect());
chrome.runtime.onInstalled.addListener(() => host.connect());
host.connect();
