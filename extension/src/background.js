// Service worker: wires the native host, the recorder, the page step listener
// and the popup together. The exports are for the tests.

import * as messages from './messages.js';
import { HOST_NOT_ANSWERED, NativeHost } from './native-host.js';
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

/**
 * Why this service worker does not match the extension's files on disk,
 * once a page script or the offscreen document has said so (their messages
 * carry their copy of messages.PROTOCOL): Chrome runs the worker it
 * registered, while it reads those files afresh. Null until then.
 */
let staleWorker = null;

/** What a start is told while this worker does not match its files. */
export function workerMismatch(theirs) {
  return (
    `the stepcast extension's files (protocol ${theirs}) do not match the code Chrome runs for it ` +
    `(protocol ${messages.PROTOCOL}): open chrome://extensions and click Reload on stepcast`
  );
}

/**
 * Notes that the extension's files are of protocol `theirs`, not this
 * worker's: stops every recording, which would go on with parts that do
 * not understand each other, and tells the host, whose log keeps it. Once.
 */
function filesDiffer(theirs) {
  if (staleWorker !== null) return;
  staleWorker = workerMismatch(theirs);
  console.error(`stepcast: ${staleWorker}`);
  host.send(messages.error(staleWorker));
  stop(staleWorker).catch(() => {});
}

/** Whether `message`, from a page script or the offscreen document, is of this worker's protocol. */
function sameProtocol(message) {
  if (message.protocol === messages.PROTOCOL) return true;
  // A page script from before the field sends none: protocol 1.
  filesDiffer(Number.isSafeInteger(message.protocol) ? message.protocol : 1);
  return false;
}

/**
 * The PROTOCOL a copy of src/messages.js declares, or null. As lenient as
 * the Rust guard in tests/extension_contract.rs, which trims the line: a
 * stray space would otherwise pass there and skip the check here unseen.
 * @param {string} source
 */
export function parseProtocol(source) {
  const match = /^[ \t]*export const PROTOCOL = (\d+)[ \t]*;[ \t]*\r?$/m.exec(source);
  return match ? Number(match[1]) : null;
}

/**
 * The PROTOCOL of the extension's files on disk, from src/messages.js, or
 * null when it cannot be read. A worker Chrome kept running from older
 * files (the folder was updated while the browser ran, or before it
 * started again) does not match it.
 */
async function filesProtocol() {
  try {
    const response = await fetch(chrome.runtime.getURL('src/messages.js'));
    return parseProtocol(await response.text());
  } catch {
    // The page scripts' messages tell instead.
    return null;
  }
}

/**
 * The PROTOCOL of the files on disk when it is not this worker's, or null:
 * when they match, cannot be read, or are known to differ already.
 */
async function differingFiles() {
  if (staleWorker !== null) return null;
  const onDisk = await filesProtocol();
  return onDisk !== null && onDisk !== messages.PROTOCOL ? onDisk : null;
}

/**
 * Why nothing can be recorded now: this worker does not match its files,
 * or the host speaks another protocol. Null when recording can go on.
 *
 * The files come first, so that what the host's protocol says is about
 * the files too: with a worker that matches them, a host newer than the
 * extension means a folder older than the app (see hostMismatch).
 */
async function whyNotRecord(forwarded) {
  const onDisk = await differingFiles();
  if (onDisk !== null) filesDiffer(onDisk);
  return staleWorker ?? (await host.whyIncompatible({ forwarded }));
}

/**
 * Starts recording `tab`, unless the parts of stepcast do not match.
 * `forwarded` says the host forwarded the start (see whyIncompatible).
 */
async function startRecording(tab, request, options, forwarded = false) {
  const mismatch = await whyNotRecord(forwarded);
  if (mismatch) throw new Error(mismatch);
  await recorder.start(tab, request, options);
}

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
        await startRecording(
          await findTab(message.match),
          request,
          { video: message.video, redact: message.redact, follow: message.follow },
          true,
        );
        break;
      case 'stop':
        // `stepcast stop --title … --description …`: saved in every session it ends.
        await stop(undefined, { title: message.title, description: message.description });
        break;
      case 'mark':
        recorder.mark(message.text);
        break;
      case 'video-stop':
        await recorder.stopVideo(message.session, message.reason);
        break;
      case 'classified':
        recorder.onClassified(message);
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
 * that one. `details`, a title and a description given at the stop, are
 * saved in each session it ends (see Recorder.stopAll).
 */
async function stop(reason, details) {
  const forgetting = recorder.recording
    ? Promise.all([chrome.storage.local.remove('lastReport'), chrome.storage.local.remove('reportFailed')]).catch(() => {})
    : null;
  await recorder.stopAll(reason, details);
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
  let [active] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
  // A DevTools window that was focused last has no tab of its own.
  if (!active) [active] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (!active) throw new Error('there is no tab to record');
  return active;
}

/** Requests from popup/popup.js. Resolves to the reply. */
export async function onPopupMessage(message) {
  switch (message.popup) {
    case 'status': {
      const { lastReport, reportFailed } = await chrome.storage.local.get(['lastReport', 'reportFailed']);
      // Checked as a start checks them, so the popup gives the same advice;
      // only a start stops anything over it.
      const onDisk = await differingFiles();
      return {
        connected: host.connected,
        error: host.lastError,
        mismatch: staleWorker ?? (onDisk !== null ? workerMismatch(onDisk) : host.mismatch),
        // The host may still answer its hello: Start waits until it does.
        waiting: host.waiting ? HOST_NOT_ANSWERED : null,
        recording: recorder.recording,
        // Which recording it is: the popup keeps a title typed for it to it.
        recordings: [...recorder.sessions.values()].map((session) => session.id).sort(),
        tabs: await recordedTabs(),
        notice: recorder.notice,
        lastReport,
        reportFailed,
      };
    }
    case 'start':
      try {
        // Off only when the popup says so in as many words.
        // New tabs are followed unless the popup says otherwise in as many words.
        await startRecording(await chrome.tabs.get(message.tabId), null, {
          video: message.video === true,
          redact: message.redact !== false,
          follow: message.follow !== false,
        });
        return { ok: true };
      } catch (error) {
        return { ok: false, error: messages.errorText(error) };
      }
    case 'add':
      // The person adds the popup's tab to the recording going on.
      try {
        const mismatch = await whyNotRecord(false);
        if (mismatch) throw new Error(mismatch);
        // The tab is recorded as the recording it joins is: the popup says so when that shows secrets.
        const { redact } = await recorder.addTab(message.tabId);
        return { ok: true, redact };
      } catch (error) {
        return { ok: false, error: messages.errorText(error) };
      }
    case 'stop':
      // The popup's optional title and description.
      await stop(undefined, { title: message.title, description: message.description });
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
          // Why a video asked for could not start (the popup says so).
          videoFailure: recorder.videoFailure(tab.id),
          debugger: !recorder.isDebuggerFree(tab.id),
          redact: recorder.isRedacted(tab.id),
          // Its number in its recording, and whether the recording follows new tabs.
          number: recorder.tabOf(tab.id)?.number ?? 1,
          follow: recorder.tabOf(tab.id)?.follow === true,
          // Tabs it opened that its recording could not take (past its tab limit, or gone first).
          skipped: recorder.tabOf(tab.id)?.skipped ?? 0,
        }),
        () => null,
      ),
    ),
  );
  return tabs.filter(Boolean);
}

/**
 * Whether `message` comes from a page script or the offscreen document,
 * which carry their protocol. Any type counts, even one this worker does
 * not know: newer page scripts may send one.
 */
function fromPart(message, sender) {
  if (typeof message?.stepcast !== 'string') return false;
  return Boolean(sender.tab) || sender.url === chrome.runtime.getURL(OFFSCREEN_URL);
}

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  // Page scripts and the offscreen document are read from disk, and may be
  // newer than this worker; one that is is not listened to.
  if (fromPart(message, sender) && !sameProtocol(message)) {
    // A page script that is told the tab is not recorded stops; the offscreen document needs an answer to go on.
    reply(sender.tab ? { recording: false, replay: false } : { ok: true });
    return false;
  }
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
  // An image, font or stylesheet the page showed, which content/replay-assets.js asks for the replay.
  if (message?.stepcast === 'replay-asset') {
    const tabId = sender.tab?.id;
    if (tabId === undefined) return false;
    recorder.replayAsset(tabId, sender.frameId, message).then(reply, () => reply(null));
    return true;
  }
  // content/settle.js watches the top document only; a report from a frame inside it is not about the page.
  if (message?.stepcast === 'settle') {
    if (sender.tab?.id !== undefined && sender.frameId === 0) recorder.onPageSettle(sender.tab.id, message.watch, message.state);
    return false;
  }
  // Page changes of the tab: content/steps.js reports them from the top document only.
  if (message?.stepcast === 'page') {
    const tabId = sender.tab?.id;
    if (tabId === undefined) return false;
    if (sender.frameId === 0) recorder.onPage(tabId, message);
    reply({ recording: recorder.sessions.has(tabId) });
    return false;
  }
  if (message?.stepcast === 'step' || message?.stepcast === 'frame' || message?.stepcast === 'custom' || message?.stepcast === 'posts') {
    const tabId = sender.tab?.id;
    if (tabId === undefined) return false;
    if (message.stepcast === 'step') recorder.onStep(tabId, message);
    else if (message.stepcast === 'custom') recorder.onCustom(tabId, message, { frameId: sender.frameId, origin: sender.origin ?? '' });
    // content/custom-log.js asks, in a new document, only for the answer below.
    else if (message.stepcast === 'frame') recorder.onFrameLoaded(tabId);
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
