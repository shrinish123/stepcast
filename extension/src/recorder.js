// Records tabs through the Chrome debugger protocol and forwards events to the
// native host, which redacts and stores them. One session per recorded tab.
//
// Sessions live in memory only. An attached debugger keeps the service worker
// alive (Chrome 118+, the manifest minimum), so the worker is not suspended
// mid-recording; if it is restarted anyway (a crash), the host connection it
// recorded through is gone too, and `ready` detaches the tabs it left behind.
// It knows them from chrome.storage.session, where every tab this extension
// attaches to is noted until it detaches.
//
// Each session belongs to the host connection it began on. When that
// connection ends, the host saves what it has and forgets the session, so the
// recorder drops it too instead of sending its events to the next host.
//
// The page replay: content/replay.js records the top document of the tab
// with rrweb and sends its events here in batches, which go on to the host as
// they are. A session stops taking them once they reach REPLAY_BUDGET_UNITS,
// and its later documents are not recorded for the replay.
//
// A recording can include a video of the tab (src/video.js). Its session
// ends only once the video has: the host takes no piece of video after the
// session-end.
//
// Every start ends in exactly one answer: a session-start sent to the host,
// or an error thrown to the caller. background.js sends that error to the
// host when the start came from the host (`stepcast start` waits for one of
// the two) and shows it in the popup when the start came from there. A start
// gives up after START_TIMEOUT_MS, so the answer comes before the host stops
// waiting.

import * as messages from './messages.js';
import { RECORDED_EVENTS } from './recorded-events.js';
import { captureParams, looksUnchanged, prepareScreenshot } from './screenshots.js';
import { PAGE_STATES, Settler } from './settle.js';
import { TimeoutError, withTimeout } from './timing.js';
import { VideoCapture } from './video.js';

/** The domains to enable, and how. */
const DOMAINS = [
  // Request bodies past 64 KiB are left out (requestWillBeSent says
  // hasPostData): an upload would otherwise travel to the host in full.
  // Network.enable also takes maxTotalBufferSize and maxResourceBufferSize,
  // the memory Chrome keeps response bodies in for Network.getResponseBody.
  // stepcast never asks for a body, so small values would save memory, but
  // they are experimental and Chrome checks them against each other; they
  // are left at Chrome's defaults until that is tried in a real browser.
  ['Network', { maxPostDataSize: 64 * 1024 }],
  ['Runtime', {}],
  ['Log', {}],
  ['Page', {}],
];
const DEBUGGER_VERSION = '1.3';
const STEP_LISTENER = 'content/steps.js';
/** rrweb's recorder, then the script that runs it. */
export const REPLAY_RECORDER = Object.freeze(['vendor/rrweb/record.min.js', 'content/replay.js']);
/**
 * Replay events a session sends at most, in UTF-16 units of JSON. A backstop
 * above the host's own limit for the replay (MAX_REPLAY_BYTES, 64 MiB, in
 * src/host/replay.rs), which normally ends the replay first: past it the
 * page is no longer recorded for nothing.
 */
export const REPLAY_BUDGET_UNITS = 80 * 1024 * 1024;
/** Injected with the step listener; tells when the page settled after a step (see src/settle.js). */
const SETTLE_WATCHER = 'content/settle.js';

// Attaching and enabling the domains wait for the page, which can be stuck in
// a long script. Give up before the host stops waiting for the answer
// (START_TIMEOUT, 15 s, in src/host/control.rs).
const START_TIMEOUT_MS = 10000;
// Injecting or disarming the step listener waits for the page too.
const SCRIPT_TIMEOUT_MS = 3000;
// A frame inside the page loaded a new document. Frames such as ads navigate
// often, so one injection serves every frame that navigates in this time.
const SUBFRAME_INJECT_DELAY_MS = 500;

// Chrome does not paint hidden tabs, and captureScreenshot then waits until
// the tab is shown again. Give up rather than hold up a start or a stop.
// (When a step's screenshot is taken is up to src/settle.js.)
const SCREENSHOT_TIMEOUT_MS = 3000;

/**
 * A session ID that is also a safe folder name for the host, e.g.
 * `2026-12-24T09-30-00-123-t42`. The tab ID keeps two tabs started in the
 * same millisecond apart.
 */
export function newSessionId(tabId, now = new Date()) {
  return `${now.toISOString().replace(/[:.]/g, '-').replace('Z', '')}-t${tabId}`;
}

/** The origin of `url`, or null for none (about:blank, a value that is not a URL). */
function origin(url) {
  try {
    const { origin } = new URL(url);
    return origin === 'null' ? null : origin;
  } catch {
    return null;
  }
}

/** The chrome.storage.session key that notes this extension debugs a tab. */
const ATTACHED_PREFIX = 'attached-tab-';

/** Notes in chrome.storage.session that this extension debugs `tabId`, or no longer does. */
function noteAttached(tabId, attached) {
  const key = `${ATTACHED_PREFIX}${tabId}`;
  try {
    const done = attached ? chrome.storage.session.set({ [key]: true }) : chrome.storage.session.remove(key);
    done.catch(() => {});
  } catch {
    // No session storage: the tab is not released after a worker crash.
  }
}

async function detachQuietly(target) {
  // Forgotten first, so a new recording of the tab, noted after its attach,
  // is not forgotten by this detach.
  noteAttached(target.tabId, false);
  try {
    await chrome.debugger.detach(target);
  } catch {
    // Already detached, for example because the tab closed.
  }
}

/**
 * Run in every frame of a tab when its recording ends: stops the step
 * listener (see content/steps.js), the settle watcher (content/settle.js)
 * and, in the top document, the replay recorder, whose events not sent yet
 * come back as the result.
 */
function disarmPage() {
  globalThis.__stepcastDisarm?.();
  globalThis.__stepcastSettle?.unwatch();
  return globalThis.__stepcastReplayDisarm?.() ?? null;
}

/** Run in the top frame: watches the page for a step's screenshot (see content/settle.js). */
function watchSettle(watch, quietMs, forMs) {
  return globalThis.__stepcastSettle?.watch(watch, quietMs, forMs) ?? false;
}

/** Run in the top frame once the step's wait is over: stops watch `watch`, not a later one. */
function unwatchSettle(watch) {
  globalThis.__stepcastSettle?.unwatch(watch);
}

/**
 * Disarms the step listener in every frame of `tabId` and the replay
 * recorder in its top document, if the tab can still be scripted. Resolves
 * to the replay batch the top document had not sent yet, or null.
 */
async function disarmTab(tabId, ms = SCRIPT_TIMEOUT_MS) {
  const disarm = async (target) => {
    const results = await withTimeout(
      chrome.scripting.executeScript({ target, func: disarmPage }),
      ms,
      'disarming the step listener timed out',
    );
    return results?.find((result) => result.frameId === 0)?.result ?? null;
  };
  try {
    return await disarm({ tabId, allFrames: true });
  } catch (error) {
    // A busy page runs the disarm when it gets to it.
    if (error instanceof TimeoutError) return null;
    try {
      // Some frame could not be scripted; stop at least the top document's listener.
      return await disarm({ tabId });
    } catch {
      // The tab closed or cannot be scripted, so it has no listener to stop.
      return null;
    }
  }
}

const HOST_GONE = 'the stepcast app disconnected, so nothing could be saved';
const STILL_SAVING = 'this tab is still saving its last recording; try again in a moment';
const ENDED_EARLY = 'recording ended before it began: the tab closed or a stop came in';

/** Why a video stopped, from why its session ended. */
function videoEndReason(reason) {
  return reason === 'stopped' ? 'stopped' : (DETACH_REASONS[reason] ?? reason);
}

/** Why Chrome detached the debugger, as the popup says it. */
const DETACH_REASONS = {
  canceled_by_user: 'the debugging banner was cancelled',
  target_closed: 'its tab was closed',
};
const NOT_ANSWERING =
  'the tab has not answered the last start yet (a script may be keeping the page busy); try again once the page responds';

/** The millisecond of the last session ID handed out, and the IDs handed out in it. */
let issuedAt = 0;
const issued = new Set();

/**
 * A session ID unlike any other this worker has handed out: a tab recorded
 * twice in one millisecond gets a suffix, as the host refuses a folder twice.
 */
export function uniqueSessionId(tabId, now = new Date()) {
  if (now.getTime() !== issuedAt) {
    issuedAt = now.getTime();
    issued.clear();
  }
  const base = newSessionId(tabId, now);
  let id = base;
  for (let n = 2; issued.has(id); n += 1) id = `${base}-${n}`;
  issued.add(id);
  return id;
}

class Session {
  constructor(tabId, generation) {
    this.id = uniqueSessionId(tabId);
    this.target = { tabId };
    /** The host connection this session was started on. */
    this.generation = generation;
    /** Whether the host has been sent this session's session-start. */
    this.announced = false;
    /** The start gave up (timed out, or a stop came in) before it was known. */
    this.abandoned = false;
    this.stopping = false;
    /** Whether the step listener was told to stop. */
    this.disarmed = false;
    this.pendingInject = null;
    /** Replay events sent, in UTF-16 units of JSON. */
    this.replayUnits = 0;
    /** Whether the replay reached REPLAY_BUDGET_UNITS. */
    this.replayFull = false;
    /** Whether the page disarm has run; a replay recorder that answers after it stops. */
    this.pageDisarmed = false;
    /** Times each step's screenshot; set by the recorder. */
    this.settler = null;
    /**
     * The ID of the tab's top frame and the origin of its document, once
     * known, to tell its new documents from those of frames inside it, and
     * frames of the page's own origin from others (see src/settle.js).
     */
    this.topFrame = null;
    this.topOrigin = null;
    /** Counts the top-level documents the tab loaded while recorded. */
    this.document = 0;
    /**
     * The fingerprint of the last screenshot sent, and the document it shows;
     * a step's screenshot that looks the same is sent as unchanged.
     */
    this.lastShot = null;
    /** Settles once the screenshots taken so far are sent, in the order they were taken. */
    this.shotsSent = Promise.resolve();
  }
}

export class Recorder {
  /**
   * @param {import('./native-host.js').NativeHost} host
   * @param {{startTimeoutMs?: number, scriptTimeoutMs?: number, shotTimeoutMs?: number, settle?: object}} [timeouts]
   *   for tests; `settle` is the Settler's options (src/settle.js)
   * @param {VideoCapture} [video] films the tabs whose recordings ask for it
   */
  constructor(host, timeouts = {}, video = new VideoCapture()) {
    this.host = host;
    this.video = video;
    this.timeouts = {
      start: timeouts.startTimeoutMs ?? START_TIMEOUT_MS,
      script: timeouts.scriptTimeoutMs ?? SCRIPT_TIMEOUT_MS,
      shot: timeouts.shotTimeoutMs ?? SCREENSHOT_TIMEOUT_MS,
    };
    this.settleOptions = timeouts.settle ?? {};
    /** @type {Map<number, Session>} */
    this.sessions = new Map();
    /**
     * Starts that have not answered yet, from the check that the tab is free
     * to the session-start or the error.
     * @type {Map<number, {session: Session, promise: Promise<void>}>}
     */
    this.starting = new Map();
    /**
     * Attaches in progress. One whose start gave up keeps its tab here until
     * it settles (and detaches), and the tab is not started again meanwhile,
     * so the late detach cannot end a newer recording of the tab.
     * @type {Map<number, Promise<void>>}
     */
    this.lingering = new Map();
    /**
     * Tabs whose stopped session is ending: waiting for the last piece of its
     * video, then detaching. The tab is not started again until then, as
     * its debugger is still attached.
     * @type {Map<number, Promise<void>>}
     */
    this.closing = new Map();
    /** Why the last recording ended without a stop, for the popup. */
    this.notice = null;
    /** Counts stopAll calls, so a start that waited through one gives up. */
    this.stops = 0;
    chrome.debugger.onEvent.addListener((source, method, params) => this.onDebuggerEvent(source, method, params));
    chrome.debugger.onDetach.addListener((source, reason) => this.onDetach(source, reason));
    this.ready = Promise.all([Recorder.releaseOrphanedTabs(), video.closeOrphans()]);
  }

  /**
   * Detaches from tabs this extension still debugs although no session knows
   * them, which happens only if the service worker was restarted, and stops
   * their step listeners. The tabs are the ones noted in
   * chrome.storage.session (see noteAttached), so a tab that only DevTools or
   * another extension debugs is left alone; chrome.debugger.getTargets cannot
   * tell who is attached. Detaching a tab this extension no longer debugs
   * fails harmlessly, and chrome.storage.session is cleared with the browser
   * and with the extension, as the attachments are.
   */
  static async releaseOrphanedTabs() {
    try {
      const noted = Object.keys(await chrome.storage.session.get(null)).filter((key) => key.startsWith(ATTACHED_PREFIX));
      const tabIds = noted.map((key) => Number(key.slice(ATTACHED_PREFIX.length))).filter(Number.isInteger);
      await Promise.allSettled(
        tabIds.map((tabId) => Promise.allSettled([chrome.debugger.detach({ tabId }), disarmTab(tabId)])),
      );
      await chrome.storage.session.remove(noted);
    } catch {
      // Nothing to release.
    }
  }

  /** Whether `tabId` is recorded, or a start for it has not answered yet. */
  busy(tabId) {
    return this.sessions.has(tabId) || this.starting.has(tabId);
  }

  get recording() {
    return this.sessions.size > 0;
  }

  /** The tabs being recorded, as the host knows them. */
  get recordedTabIds() {
    return [...this.sessions.values()].filter((session) => session.announced).map((session) => session.target.tabId);
  }

  /**
   * Starts recording `tab`. Resolves once the host has been sent the
   * session-start (and the first screenshot was tried); rejects, having sent
   * the host nothing, when the tab cannot be recorded.
   * @param {chrome.tabs.Tab} tab
   * @param {number | null} [request] the host's start this answers, echoed in
   *   the session-start; none for a start from the popup
   * @param {{video?: boolean}} [options] `video` films the tab too, once the
   *   session has started; a video that cannot start does not fail the start
   */
  async start(tab, request = null, { video = false } = {}) {
    // A stop that comes while this start waits below ends it too.
    const stops = this.stops;
    await this.ready;
    // A second start for a tab that is starting waits for the first, so the
    // host hears the first one's session-start before this one's error.
    while (this.starting.has(tab.id)) await this.starting.get(tab.id).promise.catch(() => {});
    if (this.stops !== stops) throw new Error(ENDED_EARLY);
    const current = this.sessions.get(tab.id);
    if (current?.stopping || this.closing.has(tab.id)) throw new Error(STILL_SAVING);
    if (current) throw new Error('already recording this tab');
    if (this.lingering.has(tab.id)) throw new Error(NOT_ANSWERING);
    if (!this.host.connected) throw new Error('the stepcast app is not connected, so nothing could be saved');
    const session = new Session(tab.id, this.host.generation);
    session.settler = this.newSettler(session);
    const promise = this.begin(session, tab, request);
    this.starting.set(tab.id, { session, promise });
    try {
      await promise;
    } finally {
      this.starting.delete(tab.id);
    }
    // The host has its answer; nothing from here on throws.
    await this.injectStepListener(session);
    await this.findTopFrame(session);
    // Waited for, as before the merge: the recorder's start resolves with
    // the page recorded for the replay. (`stepcast start` is answered at the
    // session-start, before this.) On a page slow to snapshot, this holds
    // the start screenshot and the video back by up to the script timeout.
    await this.injectReplayRecorder(session);
    await this.screenshot(session, 'start');
    if (video && this.isCurrent(session) && !session.stopping) {
      await this.video.start(session, (message) => this.post(session, message));
    }
  }

  /** Times the screenshots of `session`'s steps. */
  newSettler(session) {
    return new Settler(
      {
        shoot: (step, wait) => this.screenshot(session, `after ${step.kind}`, { mayBeUnchanged: true, wait }),
        watchPage: (watch, { quietMs, forMs }) => this.watchPage(session, watch, quietMs, forMs),
        unwatchPage: (watch) => this.unwatchPage(session, watch),
      },
      this.settleOptions,
    );
  }

  /**
   * Learns the ID of the tab's top frame, so a request for a new top-level
   * document is told from one for a frame inside it. Without it, a click on
   * a link is waited for like any other request, without the longer cap.
   */
  async findTopFrame(session) {
    try {
      const { frameTree } = await withTimeout(
        chrome.debugger.sendCommand(session.target, 'Page.getFrameTree'),
        this.timeouts.script,
        'reading the frame tree timed out',
      );
      // A new top document that came meanwhile has told it already.
      if (session.topFrame === null && frameTree?.frame) {
        session.topFrame = frameTree.frame.id ?? null;
        session.topOrigin = origin(frameTree.frame.url);
      }
    } catch {
      // Learnt from the next top-level navigation instead.
    }
  }

  /** Attaches and enables the domains, within the start timeout, then sends the session-start. */
  async begin(session, tab, request) {
    try {
      await withTimeout(
        this.attachAndEnable(session),
        this.timeouts.start,
        `the tab did not answer within ${Math.round(this.timeouts.start / 1000)} s; a script may be keeping the page busy`,
      );
    } catch (error) {
      this.giveUp(session);
      throw error;
    }
    if (!this.hostKnows(session)) {
      this.abort(session, 'the stepcast app disconnected');
      throw new Error(HOST_GONE);
    }
    session.announced = true;
    this.notice = null;
    this.host.send(messages.sessionStart(session.id, Date.now(), tab, request));
  }

  async attachAndEnable(session) {
    const { tabId } = session.target;
    const attaching = (async () => {
      await chrome.debugger.attach(session.target, DEBUGGER_VERSION);
      noteAttached(tabId, true);
      // The start gave up while attaching: undo the attach, as nothing else will.
      if (session.abandoned) {
        await detachQuietly(session.target);
        throw new Error(ENDED_EARLY);
      }
    })();
    this.lingering.set(tabId, attaching);
    try {
      await attaching;
    } finally {
      if (this.lingering.get(tabId) === attaching) this.lingering.delete(tabId);
    }
    // The host may have exited, or been started again, while we attached.
    if (!this.hostKnows(session)) {
      await detachQuietly(session.target);
      throw new Error(HOST_GONE);
    }
    // Known from here, so a stop or a closed tab ends it, but announced to
    // the host only once it is recording, so a failure is one error.
    this.sessions.set(tabId, session);
    try {
      for (const [domain, params] of DOMAINS) {
        await chrome.debugger.sendCommand(session.target, `${domain}.enable`, params);
        if (!this.isCurrent(session)) break;
      }
    } catch (error) {
      if (!this.isCurrent(session)) throw new Error(this.endedEarly(session));
      this.sessions.delete(tabId);
      await detachQuietly(session.target);
      throw error;
    }
    if (!this.isCurrent(session)) throw new Error(this.endedEarly(session));
  }

  /** Why a start that was ended by something else failed: the host left, or a stop or the tab did it. */
  endedEarly(session) {
    return this.hostKnows(session) ? ENDED_EARLY : HOST_GONE;
  }

  /** Undoes a start that will not answer with a session-start. */
  giveUp(session) {
    session.abandoned = true;
    if (!this.isCurrent(session)) return;
    this.sessions.delete(session.target.tabId);
    detachQuietly(session.target);
  }

  /** Stops every recording, and every start that has not answered yet. */
  async stopAll(reason = 'stopped') {
    this.stops += 1;
    const starts = [...this.starting.values()];
    for (const { session } of starts) session.abandoned = true;
    await Promise.all([...this.sessions.values()].map((session) => this.finish(session, reason)));
    await Promise.allSettled(starts.map(({ promise }) => promise));
  }

  /** Takes the last screenshot, ends the session with the host and detaches. */
  async finish(session, reason) {
    if (session.stopping || !this.isCurrent(session)) return;
    session.stopping = true;
    this.cancelTimers(session);
    if (session.announced) {
      // Typing and replay events not reported yet are reported now, while
      // the session takes them.
      await this.disarmPage(session);
      await this.screenshot(session, 'end');
    }
    // The tab may have closed meanwhile, which ended the session already;
    // the tab may even be recorded again by now, so leave its debugger be.
    if (!this.isCurrent(session)) return;
    // The screencast needs the debugger until the video has ended.
    const { tabId } = session.target;
    const closing = this.end(session, reason).then(() => detachQuietly(session.target));
    this.closing.set(tabId, closing);
    try {
      await closing;
    } finally {
      if (this.closing.get(tabId) === closing) this.closing.delete(tabId);
    }
  }

  /**
   * Drops every session without telling the host, because the host is gone:
   * it has saved what it had, and whatever is recorded now could not be saved.
   */
  abortAll(reason) {
    for (const session of [...this.sessions.values()]) this.abort(session, reason);
  }

  abort(session, reason) {
    if (!this.isCurrent(session)) return;
    this.cancelTimers(session);
    this.sessions.delete(session.target.tabId);
    // A start that never began is answered with an error instead.
    if (session.announced) this.notice = `The last recording ended because ${reason}.`;
    this.video.discard(session.id);
    this.disarmPage(session);
    detachQuietly(session.target);
  }

  mark(text) {
    for (const session of this.sessions.values()) {
      if (session.stopping) continue;
      this.post(session, messages.mark(session.id, Date.now(), text));
      this.screenshot(session, 'note');
    }
  }

  /**
   * A click, input or submit reported by content/steps.js. Taken while the
   * session stops too, for the typing its listener reports when disarmed.
   */
  onStep(tabId, step) {
    const session = this.sessions.get(tabId);
    if (!session) return;
    const message = messages.step(session.id, step);
    if (!message || !this.post(session, message)) return;
    // The end screenshot is the last one.
    if (session.stopping) return;
    session.settler.step({ t: message.t, kind: message.kind });
  }

  /** What content/settle.js in the top frame of `tabId` said about the page, for watch `watch`. */
  onPageSettle(tabId, watch, state) {
    const session = this.sessions.get(tabId);
    if (!session || session.stopping || !PAGE_STATES.has(state)) return;
    session.settler.pageState(watch, state);
  }

  onDebuggerEvent(source, method, params) {
    const session = this.sessions.get(source.tabId);
    if (!session) return;
    if (method === 'Page.screencastFrame') {
      this.video.onScreencastFrame(session.id, params);
      return;
    }
    const newDocument = method === 'Page.frameNavigated' && !params?.frame?.parentId;
    this.trackForSettling(session, method, params, newDocument);
    if (newDocument) session.document += 1;
    if (newDocument) {
      // A new top document replaced the step listener and the replay
      // recorder. Injection waits for the document to be idle, so
      // frameNavigated is early enough; the step's screenshot can watch the
      // document from then on, unless a later document replaced it
      // meanwhile (a redirect), which is watched once its own injection is
      // done.
      const injectedInto = session.document;
      this.injectStepListener(session).then(() => {
        if (session.document === injectedInto) session.settler.documentReady();
      });
      this.injectReplayRecorder(session);
    } else if (method === 'Page.loadEventFired') {
      this.injectStepListener(session);
      this.injectReplayRecorder(session);
    } else if (method === 'Page.frameNavigated') {
      this.injectSoon(session);
    }
    if (RECORDED_EVENTS.has(method)) {
      this.post(session, messages.cdp(session.id, Date.now(), method, params));
    }
  }

  /** Tells the session's Settler of the requests and top-level documents it waits for. */
  trackForSettling(session, method, params, newDocument) {
    const { settler } = session;
    switch (method) {
      case 'Network.requestWillBeSent': {
        const top = params?.frameId != null && params.frameId === session.topFrame;
        // A frame's requests are for its document, documentURL, and so is a
        // frame's own document request. A frame with no origin of its own
        // (about:blank, srcdoc: an editor's frame) shares the page's.
        const frameOrigin = origin(params?.documentURL);
        const foreign = !top && session.topOrigin !== null && frameOrigin !== null && frameOrigin !== session.topOrigin;
        settler.requestStarted(params?.requestId, { type: params?.type, document: top && params.type === 'Document', foreign });
        break;
      }
      case 'Network.loadingFinished':
      case 'Network.loadingFailed':
        settler.requestEnded(params?.requestId);
        break;
      case 'Page.frameNavigated':
        if (newDocument) {
          session.topFrame = params.frame?.id ?? session.topFrame;
          session.topOrigin = origin(params.frame?.url);
          settler.documentChanged();
        }
        break;
    }
  }

  onDetach(source, reason) {
    // The user cancelled the debugging banner, or the tab closed.
    noteAttached(source.tabId, false);
    const session = this.sessions.get(source.tabId);
    if (!session) return;
    if (session.announced && !session.stopping) {
      const why = DETACH_REASONS[reason] ?? `Chrome stopped debugging the tab (${reason})`;
      this.notice = `The last recording ended because ${why}.`;
    }
    this.end(session, reason);
  }

  /**
   * A batch of replay events from content/replay.js in `tabId`'s frame
   * `frameId`. Returns whether the tab is recorded and whether its replay
   * still is, for the page's answer.
   * @param {{segment?: unknown, seq?: unknown, events?: unknown, units?: unknown}} batch
   */
  onReplay(tabId, frameId, batch) {
    const session = this.sessions.get(tabId);
    if (!session) return { recording: false, replay: false };
    if (frameId !== 0 || session.replayFull) return { recording: true, replay: false };
    const message = messages.replay(session.id, batch);
    if (message) {
      const units = Number.isSafeInteger(batch.units) && batch.units > 0 ? batch.units : 0;
      session.replayUnits += units;
      if (session.replayUnits > REPLAY_BUDGET_UNITS) session.replayFull = true;
      else this.post(session, message);
    }
    return { recording: this.isCurrent(session) && !session.pageDisarmed, replay: !session.replayFull };
  }

  /** A frame in `tabId` loaded a document (see content/steps.js); arm the listener in it. */
  onFrameLoaded(tabId) {
    const session = this.sessions.get(tabId);
    if (session?.announced && !session.stopping) this.injectSoon(session);
  }

  /**
   * Forgets `session` and tells the host it ended, after its video has, so
   * the last piece of video is saved. Resolves once the host has been told.
   */
  end(session, reason) {
    if (!this.isCurrent(session)) return Promise.resolve();
    const t = Date.now();
    this.cancelTimers(session);
    this.sessions.delete(session.target.tabId);
    this.disarmPage(session);
    const tellHost = () => {
      if (session.announced && this.hostKnows(session)) {
        this.host.send(messages.sessionEnd(session.id, t, reason));
      }
    };
    if (!this.video.has(session.id)) {
      tellHost();
      return Promise.resolve();
    }
    return this.video.stop(session.id, videoEndReason(reason)).then(tellHost);
  }

  /** Whether the recording of `tabId` includes a video. */
  hasVideo(tabId) {
    const session = this.sessions.get(tabId);
    return session !== undefined && this.video.has(session.id);
  }

  /** The host saves no more of a session's video (its size limit, a lost piece): stop encoding it. */
  stopVideo(sessionId, reason) {
    return this.video.stop(sessionId, reason);
  }

  /** A piece of video, or the end of one, from the offscreen document. */
  onVideoMessage(message) {
    this.video.onDocumentMessage(message);
  }

  cancelTimers(session) {
    session.settler.cancel();
    clearTimeout(session.pendingInject);
    session.pendingInject = null;
  }

  isCurrent(session) {
    return this.sessions.get(session.target.tabId) === session;
  }

  /** Whether the host this session started on is still the one connected. */
  hostKnows(session) {
    return this.host.connected && this.host.generation === session.generation;
  }

  /**
   * Sends a message about `session` to the host. A session whose host has
   * gone is dropped instead.
   * @returns {boolean} whether the message was sent
   */
  post(session, message) {
    // Events from enabling the domains come before the session-start.
    if (!session.announced) return false;
    if (!this.hostKnows(session)) {
      this.abort(session, 'the stepcast app disconnected');
      return false;
    }
    return this.host.send(message);
  }

  /**
   * Injects the step listener into every frame of the tab, which arms it; a
   * frame that has it already only re-arms it.
   */
  async injectStepListener(session) {
    if (!this.isCurrent(session) || !session.announced || session.stopping) return;
    const { tabId } = session.target;
    const inject = (target) =>
      withTimeout(
        chrome.scripting.executeScript({ target, files: [STEP_LISTENER, SETTLE_WATCHER] }),
        this.timeouts.script,
        'injecting the step listener timed out',
      );
    try {
      await inject({ tabId, allFrames: true });
    } catch (error) {
      // A busy page runs the injection when it gets to it. And once the
      // recording ended, its disarm may already have run: a late injection
      // would arm the page again, with nothing to disarm it.
      if (error instanceof TimeoutError || !this.isCurrent(session) || session.stopping) return;
      try {
        // Some frame could not be scripted; record at least the top document.
        await inject({ tabId });
      } catch {
        // Pages such as chrome:// and the Web Store cannot be scripted; steps are skipped there.
      }
    }
  }

  /** Injects the step listener once a burst of frame navigations is over. */
  injectSoon(session) {
    if (session.pendingInject !== null) return;
    session.pendingInject = setTimeout(() => {
      session.pendingInject = null;
      this.injectStepListener(session);
    }, SUBFRAME_INJECT_DELAY_MS);
  }

  /**
   * Injects the replay recorder into the top document of the tab; a
   * document that records already goes on as it is. Not once the session's
   * replay is full.
   */
  async injectReplayRecorder(session) {
    if (!this.isCurrent(session) || !session.announced || session.stopping || session.replayFull) return;
    try {
      await withTimeout(
        chrome.scripting.executeScript({ target: { tabId: session.target.tabId }, files: REPLAY_RECORDER }),
        this.timeouts.script,
        'injecting the replay recorder timed out',
      );
    } catch {
      // A busy page runs it when it gets to it; a page that cannot be
      // scripted has no replay.
    }
  }

  /**
   * Has content/settle.js in the top frame watch the page for a step's
   * screenshot. A page that cannot be scripted, or has no watcher, is
   * taken as quiet, so only its network is waited for; one too busy to run
   * the call in time reports when it gets to it.
   */
  async watchPage(session, watch, quietMs, forMs) {
    if (!this.isCurrent(session) || session.stopping) return;
    let watching = false;
    try {
      const [frame] = await withTimeout(
        chrome.scripting.executeScript({
          target: { tabId: session.target.tabId, frameIds: [0] },
          func: watchSettle,
          args: [watch, quietMs, forMs],
        }),
        this.timeouts.script,
        'watching the page timed out',
      );
      watching = frame?.result === true;
    } catch (error) {
      if (error instanceof TimeoutError) return;
    }
    if (!watching) session.settler.pageUnwatchable(watch);
  }

  /**
   * Stops content/settle.js watching the page once watch `watch` is over.
   * It is not waited for, and should it land after the next step's watch,
   * it leaves that one be.
   */
  unwatchPage(session, watch) {
    if (!this.isCurrent(session) || session.stopping) return;
    withTimeout(
      chrome.scripting.executeScript({
        target: { tabId: session.target.tabId, frameIds: [0] },
        func: unwatchSettle,
        args: [watch],
      }),
      this.timeouts.script,
      'unwatching the page timed out',
    ).catch(() => {
      // The page went away, or runs it when it gets to it; it stops by itself anyway.
    });
  }

  /**
   * Stops the step listener in every frame and the replay recorder, once
   * per session. The replay events the page had not sent yet come back with
   * the disarm, and are sent now, before the session ends.
   */
  async disarmPage(session) {
    if (session.disarmed || !session.announced) return;
    session.disarmed = true;
    const rest = await disarmTab(session.target.tabId, this.timeouts.script);
    // A replay recorder that armed after this (its injection was still on
    // its way) is told to stop at its first batch.
    session.pageDisarmed = true;
    if (rest && this.isCurrent(session)) this.onReplay(session.target.tabId, 0, rest);
  }

  /**
   * Takes a screenshot and sends it to the host. With `mayBeUnchanged` (a
   * step's screenshot), one that looks the same as the last screenshot sent
   * of the same document is sent as unchanged, without its picture; the
   * start, end and note screenshots are always sent whole. A step's
   * screenshot carries `wait`, how its Settler timed it.
   */
  async screenshot(session, label, { mayBeUnchanged = false, wait = null } = {}) {
    // Once a stop began, only its own screenshot is taken, and it is the last.
    const wanted = () => this.isCurrent(session) && (label === 'end' || !session.stopping);
    if (!wanted()) return;
    const t = Date.now();
    const documentBefore = session.document;
    let data;
    try {
      ({ data } = await withTimeout(
        chrome.debugger.sendCommand(session.target, 'Page.captureScreenshot', captureParams()),
        this.timeouts.shot,
        'screenshot timed out',
      ));
    } catch {
      // The tab is hidden or closing; skip this screenshot.
      return;
    }
    // A new page that came during the capture may or may not be in it:
    // such a screenshot is never taken for unchanged.
    const documentNumber = session.document;
    const sameDocument = documentNumber === documentBefore;
    // A capture that cannot be prepared in time is sent as captured, so it
    // never holds up the screenshots after it, or the stop. It is then a
    // JPEG at the capture quality, larger than usual, but this is rare.
    const preparing = withTimeout(prepareScreenshot(data), this.timeouts.shot, 'preparing the screenshot timed out');
    const prepared = preparing.catch(() => ({ data, fingerprint: null }));
    // Prepared side by side, but compared and sent in the order taken, so
    // each is compared with the one sent just before it.
    const sent = session.shotsSent.then(async () => {
      // A stop does not wait for a screenshot it would not send.
      if (!wanted()) return;
      const { data: picture, fingerprint } = await prepared;
      if (!wanted()) return;
      const last = session.lastShot;
      const comparable = mayBeUnchanged && sameDocument && last?.document === documentNumber;
      if (comparable && looksUnchanged(last.fingerprint, fingerprint)) {
        this.post(session, messages.unchangedShot(session.id, t, label, wait));
      } else if (this.post(session, messages.shot(session.id, t, label, picture, wait))) {
        // One sent without a fingerprint is never repeated as unchanged.
        session.lastShot = fingerprint ? { fingerprint, document: documentNumber } : null;
      }
      // One the host was not sent leaves the last one sent as it was: an
      // unchanged one after it stands for that one, as on the host.
    });
    // One that failed must not hold up the screenshots after it.
    session.shotsSent = sent.catch(() => {});
    await session.shotsSent;
  }
}
