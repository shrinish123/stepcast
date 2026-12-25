// Service worker: wires the native host, the recorder, the page step listener
// and the popup together. The exports are for the tests.

import * as messages from './messages.js';
import { NativeHost } from './native-host.js';
import { Recorder } from './recorder.js';
import { OFFSCREEN_URL } from './video-format.js';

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
  // The session-start or error that answers a start echoes its request, so
  // the host can tell which `stepcast start` it answers.
  const request = message.type === 'start' ? message.request : null;
  try {
    switch (message.type) {
      case 'start':
        // Off unless the agent asked: a video is not redacted.
        await recorder.start(await findTab(message.match), request, { video: message.video });
        break;
      case 'stop':
        await stop();
        break;
      case 'mark':
        recorder.mark(message.text);
        break;
      case 'video-stop':
        await recorder.stopVideo(message.session, message.reason);
        break;
      case 'report':
        await chrome.storage.local.remove('reportFailed');
        await chrome.storage.local.set({ lastReport: message.path });
        break;
      case 'report-failed':
        // The session was saved, but has no report to show: say why instead.
        await chrome.storage.local.remove('lastReport');
        await chrome.storage.local.set({ reportFailed: message.reason });
        break;
    }
  } catch (error) {
    host.send(messages.error(error, request));
  }
}

/**
 * Stops every recording. The last report, or why it failed, is forgotten
 * first, so the popup does not show it as this stop's while the host builds
 * that one.
 */
async function stop() {
  const forgetting = recorder.recording
    ? Promise.all([chrome.storage.local.remove('lastReport'), chrome.storage.local.remove('reportFailed')]).catch(() => {})
    : null;
  await recorder.stopAll();
  await forgetting;
}

/**
 * The first tab whose URL contains `match`, preferring one that is not
 * recorded yet, or the active tab when there is no `match`. A match that
 * fits no tab is an error, not some other tab, and so is an empty one, which
 * would fit every tab. A tab still loading its first page has only
 * `pendingUrl`. `tab.url` and `tab.pendingUrl` are set for every page the
 * extension may access (the <all_urls> host permission), so the `tabs`
 * permission is not needed.
 */
async function findTab(match) {
  if (match === '') throw new Error('the tab address to match is empty; leave it out to record the active tab');
  if (match != null) {
    const tabs = await chrome.tabs.query({});
    const hits = tabs.filter((tab) => [tab.url, tab.pendingUrl].some((url) => url?.includes(match)));
    if (hits.length === 0) throw new Error(`no open tab's address contains "${match}"`);
    // A tab already recorded answers "already recording this tab".
    return hits.find((tab) => !recorder.busy(tab.id)) ?? hits[0];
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
      const { reportFailed } = await chrome.storage.local.get('reportFailed');
      return {
        connected: host.connected,
        error: host.lastError,
        recording: recorder.recording,
        tabs: await recordedTabs(),
        notice: recorder.notice,
        lastReport,
        reportFailed,
      };
    }
    case 'start':
      try {
        await recorder.start(await chrome.tabs.get(message.tabId), null, { video: message.video === true });
        return { ok: true };
      } catch (error) {
        return { ok: false, error: messages.errorText(error) };
      }
    case 'stop':
      await stop();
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
        (tab) => ({
          id: tab.id,
          title: tab.title ?? '',
          url: tab.url ?? '',
          video: recorder.hasVideo(tab.id),
          debugger: !recorder.isDebuggerFree(tab.id),
        }),
        () => null,
      ),
    ),
  );
  return tabs.filter(Boolean);
}

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  // Console calls and errors from content/console-relay.js, in a tab recorded without the debugger.
  if (message?.stepcast === 'console') {
    const tabId = sender.tab?.id;
    if (tabId === undefined) return false;
    reply({ recording: recorder.onPageConsole(tabId, message.entries, message.dropped) });
    return false;
  }
  if (message?.stepcast === 'replay') {
    const tabId = sender.tab?.id;
    if (tabId === undefined) return false;
    // A recorder in a tab that is not recorded, or whose replay is full, stops itself.
    reply(recorder.onReplay(tabId, sender.frameId, message));
    return false;
  }
  // content/settle.js watches the top document only; a report from a frame inside it is not about the page.
  if (message?.stepcast === 'settle') {
    if (sender.tab?.id !== undefined && sender.frameId === 0) recorder.onPageSettle(sender.tab.id, message.watch, message.state);
    return false;
  }
  if (message?.stepcast === 'step' || message?.stepcast === 'frame') {
    const tabId = sender.tab?.id;
    if (tabId === undefined) return false;
    if (message.stepcast === 'step') recorder.onStep(tabId, message);
    else recorder.onFrameLoaded(tabId);
    // A listener in a tab that is not recorded (its disarm never reached it) disarms itself.
    reply({ recording: recorder.sessions.has(tabId) });
    return false;
  }
  // Pieces of video from the offscreen document. Answered at once, so the
  // document's send settles and it sends the next piece.
  if (message?.stepcast === 'video' && !sender.tab && sender.url === chrome.runtime.getURL(OFFSCREEN_URL)) {
    recorder.onVideoMessage(message);
    reply({ ok: true });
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
