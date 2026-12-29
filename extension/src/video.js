// Records a video of a recorded tab, when one is asked for: on by default
// for recordings a person starts from the popup, off for those an agent
// starts (`stepcast start --video` and the MCP `video` argument turn it on).
// The video is not redacted, which the popup and the report say.
//
// A service worker cannot encode video, so the encoding happens in an
// offscreen document (offscreen/encoder.js), opened while any video is
// being recorded and closed after the last one. This file decides how each
// tab is filmed, relays what the document encodes to the host, and makes
// sure a video has ended, its last piece sent, before its session does.
//
// How a tab is filmed:
// - Tab capture (chrome.tabCapture.getMediaStreamId), the tab as Chrome
//   renders it, up to MAX_FRAME_RATE. Chrome allows it only on a tab the
//   person invoked the extension on, as opening the popup does, until that
//   tab moves to another site; the capture itself then lasts across
//   navigations.
// - Otherwise, as for a recording an agent starts through the CLI or MCP,
//   the DevTools Protocol's Page.startScreencast on the debugger session
//   the recording already holds: JPEG frames when the page changes, at
//   most SCREENCAST_FPS a second, which the document encodes. Chrome sends
//   no screencast frames for a tab that is not the one showing in its
//   window, which is where an agent's tab usually is: measured in Chrome
//   for Testing 160, one frame in 3 s from a hidden tab changing ten times
//   a second, with or without Emulation.setFocusEmulationEnabled or
//   Page.setWebLifecycleState 'active'. While the tab is hidden, the
//   worker asks for frames itself (see pollWhileHidden): a
//   Page.captureScreenshot, which Chrome answers with a screencast frame
//   too, already at the screencast's size, and that frame is the one kept.
//   Only one frame of each moment reaches the document, and a frame like
//   the last one does not: a hidden tab that Chrome does not render again
//   (headless Chrome returns its last picture over and over) is asked less
//   often, down to once every POLL_MAX_INTERVAL_MS, except for ACTIVITY_MS
//   after a step or a new page (VideoCapture.activity). A tab
//   recorded without the debugger (src/recorder.js) has neither: a video
//   filmed that way pauses when the debugger goes (another extension's
//   frame, a password manager's, came into the page), holding its last
//   picture, and goes on when the recorder gets the debugger back; one not
//   back within RESUME_WINDOW_MS stops, with the reason. One that would
//   start that way starts when the recorder gets the debugger back (its
//   `later` option), and the host hears of it only then. One whose debugger
//   is cut off while it starts waits for it as well: until its first frame,
//   within the start's time, or, once that came, paused as above; one
//   whose start then fails is started again later as a new one in the
//   document (Recording.docId), never told to the host twice.
//
// What survives what: the document keeps encoding if the worker is
// suspended, but the worker cannot be suspended while it records (the host
// port and the debugger keep it alive), and if it is restarted anyway (a
// crash) its host connection is gone and the host has saved the session,
// with every piece of video it was sent; video.webm is then playable up to
// there. A restarted worker closes the document it finds (closeOrphans), so
// no capture outlives its recording.

import * as messages from './messages.js';
import { withTimeout } from './timing.js';
import {
  MAX_HEIGHT,
  MAX_WIDTH,
  OFFSCREEN_URL,
  SCREENCAST_FPS,
  SCREENCAST_QUALITY,
  VIDEO_TARGET,
  captureSize,
} from './video-format.js';

/**
 * How long a screencast whose debugger went waits for it to come back
 * (src/recorder.js asks for it again) before the video stops.
 */
export const RESUME_WINDOW_MS = 60_000;

/** Cancels the screencast acknowledgements of `recording` still waiting. */
function clearAcks(recording) {
  for (const timer of recording.ackTimers) clearTimeout(timer);
  recording.ackTimers.clear();
}

/** How long the document may take to start a video (getUserMedia waits on the capture). */
const START_TIMEOUT_MS = 5000;
/** How long a stop waits for the last piece before the session ends without it. */
const STOP_TIMEOUT_MS = 3000;
const FRAME_INTERVAL_MS = 1000 / SCREENCAST_FPS;

const SCREENCAST = { format: 'jpeg', quality: SCREENCAST_QUALITY, maxWidth: MAX_WIDTH, maxHeight: MAX_HEIGHT };
/**
 * Frames a second asked for while the tab is hidden and changing. Fewer
 * than a screencast's: a hidden tab is an agent's, whose steps are seconds
 * apart.
 */
export const POLL_FPS = 2;
export const POLL_INTERVAL_MS = 1000 / POLL_FPS;
/**
 * The longest wait between two frames asked for, reached by doubling while
 * they come back the same: what a change nothing told of (a timer, a push
 * from the server) may lag by. A capture that comes back the same costs
 * Chrome one JPEG and the worker one string compare, nothing in the
 * document.
 */
export const POLL_MAX_INTERVAL_MS = 2000;
/**
 * After activity in the tab (a step, a new page, a tab switched to or
 * away from), frames are asked for POLL_FPS a second for this long, the
 * same or not, so what the step led to is filmed, short-lived states too;
 * the first comes ACTIVITY_DELAY_MS after it, when the page has had a
 * moment to react.
 */
export const ACTIVITY_MS = 3000;
export const ACTIVITY_DELAY_MS = 150;
/** How long after a capture its screencast frame may come; without one, the capture's own picture is the frame. */
const SCREENCAST_ANSWER_MS = 300;
// No clip: a clip goes through device emulation, and the screencast then
// sends frames of the clip's size (a 1 × 1 clip gives a 1 × 1 frame).
const POLLED = { format: 'jpeg', quality: SCREENCAST_QUALITY };
const STOPPED_FIRST = 'the recording stopped before the video began';
const NO_DOCUMENT = 'Chrome did not open the page of this extension that encodes the video';
const CUT_OFF_AT_START = 'Chrome cut off the debugger, which films the video, as the video started';

/** A promise with its resolve function. */
function deferred() {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * Whether `tabId` gets no screencast frames from Chrome: it is not the tab
 * its window shows, or its window is minimised.
 */
async function hiddenTab(tabId) {
  try {
    const tab = await chrome.tabs.get(tabId);
    if (tab.active === false) return true;
    const window = await chrome.windows?.get(tab.windowId);
    return window?.state === 'minimized';
  } catch {
    return false;
  }
}

/** One tab's video, from its start until the document says it ended. */
class Recording {
  constructor(id, target, post, docId = id) {
    this.id = id;
    /**
     * Its name in the offscreen document: the session's ID for its first
     * start, with the attempt after it for the next ones, so what the
     * document still does with a start given up on (its end) is not taken
     * for the next one's.
     */
    this.docId = docId;
    this.target = target;
    /** Sends a message about this session to the host (Recorder.post). */
    this.post = post;
    /** 'tab' or 'screencast', once chosen. */
    this.source = null;
    /** Whether the host has been sent the video-start. */
    this.announced = false;
    /** Whether the offscreen document was asked to start it. */
    this.toldDocument = false;
    /** Why the debugger went while it started, until it is back (see debuggerLost). */
    this.lost = null;
    /** Why it was stopped, said for people. */
    this.stopReason = null;
    /** Pieces that came before the video-start was sent. */
    this.early = [];
    this.stopping = false;
    this.done = deferred();
    /**
     * When the next screencast frame may be acknowledged, and the
     * acknowledgements waiting until then: each frame gets its own.
     */
    this.nextAckAt = 0;
    this.ackTimers = new Set();
    /** The next frame to ask for while the tab is hidden (see pollWhileHidden), and when. */
    this.pollTimer = null;
    this.pollDueAt = 0;
    /** The poll itself, once started, and whether it is running (a capture under way). */
    this.pollTick = null;
    this.ticking = false;
    /** Asked at POLL_INTERVAL_MS until then, after activity in the tab (see VideoCapture.activity). */
    this.busyUntil = 0;
    /**
     * Whether the last capture was answered by a screencast frame; when not,
     * the next one does not wait for one. And when a capture's own picture
     * was sent, so a screencast frame that answers it late is not sent too.
     */
    this.screencastAnswers = true;
    this.ownPictureAt = -Infinity;
    /** The last frame sent to the document, base64, so the same one is not sent again. */
    this.lastSent = null;
    /** Screencast frames that came, and resolves the wait for the next one. */
    this.screencastFrames = 0;
    this.nextScreencast = null;
    /** Whether the screencast waits for its debugger to come back (see VideoCapture.debuggerLost), and its time limit. */
    this.paused = false;
    this.resumeTimer = null;
  }
}

export class VideoCapture {
  /** @param {{startTimeoutMs?: number, stopTimeoutMs?: number, resumeWindowMs?: number}} [timeouts] for tests */
  constructor(timeouts = {}) {
    this.timeouts = {
      start: timeouts.startTimeoutMs ?? START_TIMEOUT_MS,
      stop: timeouts.stopTimeoutMs ?? STOP_TIMEOUT_MS,
      resume: timeouts.resumeWindowMs ?? RESUME_WINDOW_MS,
    };
    /** @type {Map<string, Recording>} by session ID */
    this.recordings = new Map();
    /** Opening and closing the document, one after another. */
    this.documentQueue = Promise.resolve();
    /** Why a session's video could not start, by session ID, until takeFailure reads it. */
    this.failures = new Map();
    /** Starts made of each session's video, by session ID (see Recording.docId). */
    this.attempts = new Map();
    /** What keeps the document open besides the videos (the debugging banner's keeper, src/banner-keeper.js). */
    this.holds = 0;
  }

  /** Why the video of `sessionId` could not start, once, or null. For the popup (see Recorder.videoFailure). */
  takeFailure(sessionId) {
    const reason = this.failures.get(sessionId) ?? null;
    this.failures.delete(sessionId);
    return reason;
  }

  /** Forgets a session whose video waited for the debugger in vain. */
  forget(sessionId) {
    if (!this.recordings.has(sessionId)) this.attempts.delete(sessionId);
  }

  /** Whether `sessionId` has a video being recorded. */
  has(sessionId) {
    return this.recordings.has(sessionId);
  }

  /**
   * Starts filming the tab of a session, by tab capture if Chrome allows it
   * and by screencast otherwise. Never throws: a video that cannot start is
   * told to the host as a video-end without a video-start, with the reason,
   * and the recording goes on without it.
   * @param {{id: string, target: {tabId: number}}} session
   * @param {(message: object) => boolean} post sends a message to the host
   * @param {{noScreencast?: string | null, later?: () => boolean}} [options]
   *   `noScreencast` says why the screencast cannot film the tab (it is
   *   recorded without the debugger): without tab capture, there is then
   *   no video. `later` says, when the start fails, whether the recorder
   *   will start it again once the debugger is back: the host is then told
   *   nothing yet
   * @returns {Promise<'tab' | 'screencast' | 'later' | null>} how it is
   *   filmed, 'later' when it waits for the debugger, or null
   */
  async start(session, post, { noScreencast = null, later = null } = {}) {
    if (this.recordings.has(session.id)) return this.recordings.get(session.id).source;
    const attempt = (this.attempts.get(session.id) ?? 0) + 1;
    this.attempts.set(session.id, attempt);
    const recording = new Recording(session.id, session.target, post, attempt === 1 ? session.id : `${session.id}#${attempt}`);
    this.recordings.set(session.id, recording);
    try {
      // Chrome's own errors are not said to people as they are.
      await this.openDocument().catch(() => {
        throw new Error(NO_DOCUMENT);
      });
      const { streamId, size } = await this.tabCapture(session.target.tabId);
      if (!streamId && noScreencast) throw new Error(noScreencast);
      recording.source = streamId ? 'tab' : 'screencast';
      if (recording.stopping) throw new Error(STOPPED_FIRST);
      recording.toldDocument = true;
      const started = withTimeout(
        chrome.runtime
          .sendMessage({ target: VIDEO_TARGET, type: 'start', session: recording.docId, source: recording.source, streamId, size })
          .catch(() => {
            throw new Error(NO_DOCUMENT);
          }),
        this.timeouts.start,
        recording.source === 'tab'
          ? 'the tab capture did not start in time'
          : 'no frame came from the tab in time (Chrome paints no frames for a hidden tab)',
      );
      started.catch(() => {});
      // The recorder starts at the first frame, so the frames start flowing now.
      if (recording.source === 'screencast') {
        try {
          await chrome.debugger.sendCommand(session.target, 'Page.startScreencast', SCREENCAST);
          this.pollWhileHidden(recording);
        } catch {
          // Cut off as it started: it waits for the debugger (see
          // debuggerBack), within the time the start has for its first frame.
          recording.lost ??= CUT_OFF_AT_START;
        }
      }
      const reply = await started;
      if (!reply?.ok) throw new Error(recording.lost ? CUT_OFF_AT_START : (reply?.error ?? 'the video recorder did not answer'));
      if (this.recordings.get(session.id) !== recording) {
        // Its stop gave up waiting meanwhile, and its session may have ended:
        // the host hears no more of it.
        this.tell(recording, 'stop', { reason: STOPPED_FIRST });
        return null;
      }
      recording.announced = true;
      post(messages.videoStart(session.id, reply.t, recording.source, reply.mime));
      for (const message of recording.early.splice(0)) post(message);
      // A stop that came while it started finds the document recording now.
      if (recording.stopping) this.tell(recording, 'stop', { reason: recording.stopReason ?? 'stopped' });
      // The debugger went after the first frame: it waits for it, as one that had started does.
      else if (recording.lost) this.pause(recording, recording.lost);
      return recording.source;
    } catch (error) {
      // The host never heard of it: it starts again once the debugger is
      // back, as a new start in the document (see Recording.docId).
      if (!recording.stopping && this.recordings.get(session.id) === recording && later?.()) {
        this.dropUntold(recording);
        return 'later';
      }
      this.failed(recording, error);
      return null;
    }
  }

  /** Forgets a start the host did not hear of, and undoes it in the document: it starts again later. */
  dropUntold(recording) {
    if (recording.toldDocument) this.halt(recording, STOPPED_FIRST);
    else clearTimeout(recording.pollTimer);
    clearAcks(recording);
    clearTimeout(recording.resumeTimer);
    recording.early.length = 0;
    this.recordings.delete(recording.id);
    recording.done.resolve();
    if (this.recordings.size === 0) this.closeDocument();
  }

  /**
   * A stream ID for tab capture, and the size to capture at, or no stream
   * ID when Chrome refuses: the person did not invoke the extension on
   * the tab, which is how a recording an agent starts goes.
   */
  async tabCapture(tabId) {
    let streamId = null;
    try {
      streamId = await chrome.tabCapture.getMediaStreamId({ targetTabId: tabId });
    } catch {
      // Not invoked on this tab: the screencast films it instead.
    }
    // The tab as it is now: the debugging banner shrank it after it was found.
    const tab = await chrome.tabs.get(tabId).catch(() => ({}));
    return { streamId, size: captureSize(tab.width, tab.height) };
  }

  /**
   * Asks for a frame of the screencast's tab while it is hidden (see
   * askForFrame), POLL_FPS times a second while frames change or after
   * activity, less often while they stay the same, until the video stops.
   * A shown tab gets the screencast's own frames.
   */
  pollWhileHidden(recording) {
    const live = () => this.recordings.get(recording.id) === recording && !recording.stopping && !recording.paused;
    let interval = POLL_INTERVAL_MS;
    const tick = async () => {
      recording.pollTimer = null;
      if (!live()) return;
      recording.ticking = true;
      try {
        if (await hiddenTab(recording.target.tabId)) {
          // One capture at a time: the next tick is set only once this one has answered.
          const changed = await this.askForFrame(recording, live);
          // A tab whose picture stays the same is asked less often, until it changes or is acted on.
          interval = changed ? POLL_INTERVAL_MS : Math.min(interval * 2, POLL_MAX_INTERVAL_MS);
        } else {
          interval = POLL_INTERVAL_MS;
        }
      } finally {
        recording.ticking = false;
      }
      if (Date.now() < recording.busyUntil) interval = POLL_INTERVAL_MS;
      if (live()) this.schedulePoll(recording, interval);
    };
    recording.pollTick = tick;
    tick();
  }

  schedulePoll(recording, ms) {
    clearTimeout(recording.pollTimer);
    recording.pollDueAt = Date.now() + ms;
    recording.pollTimer = setTimeout(recording.pollTick, ms);
  }

  /**
   * Something happened in a session's tab (a step, a new page, a tab
   * switched to or away from): a hidden tab is asked for frames again at
   * POLL_FPS a second for ACTIVITY_MS, the first one ACTIVITY_DELAY_MS
   * from now, whatever the back-off had reached. A capture under way sets
   * the next one itself.
   */
  activity(sessionId) {
    const recording = this.recordings.get(sessionId);
    if (!recording?.pollTick || recording.stopping || recording.paused) return;
    recording.busyUntil = Date.now() + ACTIVITY_MS;
    if (recording.ticking || recording.pollTimer === null) return;
    if (recording.pollDueAt > Date.now() + ACTIVITY_DELAY_MS) this.schedulePoll(recording, ACTIVITY_DELAY_MS);
  }

  /**
   * Asks Chrome for a frame of the hidden tab: a capture, whose screencast
   * frame is kept if one comes, as it is already at the screencast's size;
   * otherwise the capture's own picture (which the document scales down).
   * Resolves to whether a frame unlike the last one went to the document.
   */
  async askForFrame(recording, live) {
    // The video may have stopped while the tab was looked up.
    if (!live()) return false;
    const before = recording.screencastFrames;
    const sentBefore = recording.lastSent;
    let data;
    try {
      ({ data } = await chrome.debugger.sendCommand(recording.target, 'Page.captureScreenshot', POLLED));
    } catch {
      // The debugger went (the video stops with it), or the tab is closing.
      return false;
    }
    if (!live()) return false;
    // Waited for only while captures get answered: a tab whose last capture
    // got no screencast frame gets its own picture at once, on time.
    if (recording.screencastFrames === before && recording.screencastAnswers) {
      recording.nextScreencast ??= deferred();
      await Promise.race([recording.nextScreencast.promise, sleep(SCREENCAST_ANSWER_MS)]);
      if (!live()) return false;
    }
    recording.screencastAnswers = recording.screencastFrames !== before;
    if (!recording.screencastAnswers && typeof data === 'string') {
      this.sendFrame(recording, data);
      recording.ownPictureAt = Date.now();
    }
    return recording.lastSent !== sentBefore;
  }

  /** Sends a frame to the document, unless it is the one sent last. */
  sendFrame(recording, data) {
    if (typeof data !== 'string' || data === recording.lastSent) return;
    recording.lastSent = data;
    this.tell(recording, 'frame', { data });
  }

  /** A video that could not start: says why to the host, and undoes what it began. */
  failed(recording, error) {
    if (this.recordings.get(recording.id) !== recording) {
      // Given up on already (its stop timed out): only the document may still have it.
      this.halt(recording, STOPPED_FIRST);
      return;
    }
    const reason = recording.stopping ? STOPPED_FIRST : `could not start: ${messages.errorText(error)}`;
    if (!recording.stopping) this.failures.set(recording.id, reason);
    if (recording.announced) {
      // Recording in the document already: its end comes from there.
      this.stop(recording.id, reason);
      return;
    }
    this.halt(recording, reason);
    this.finished(recording, Date.now(), reason);
  }

  /** Stops the frames, if any, and the document's video, if it has one. */
  halt(recording, reason) {
    clearTimeout(recording.pollTimer);
    if (recording.source === 'screencast') {
      chrome.debugger.sendCommand(recording.target, 'Page.stopScreencast').catch(() => {});
    }
    this.tell(recording, 'stop', { reason });
  }

  /**
   * Stops a session's video. Resolves once its last piece and its end have
   * gone to the host, or after the stop timeout.
   */
  stop(sessionId, reason = 'stopped') {
    // A failure nobody read is not kept past its session's video.
    if (reason !== this.failures.get(sessionId)) this.failures.delete(sessionId);
    const recording = this.recordings.get(sessionId);
    if (!recording) return Promise.resolve();
    if (!recording.stopping) {
      recording.stopping = true;
      recording.stopReason = reason;
      clearAcks(recording);
      clearTimeout(recording.pollTimer);
      clearTimeout(recording.resumeTimer);
      if (recording.source === 'screencast') {
        chrome.debugger.sendCommand(recording.target, 'Page.stopScreencast').catch(() => {});
      }
      // Before the document started it, `start` sees `stopping` and gives up.
      if (recording.announced) this.tell(recording, 'stop', { reason });
    }
    return withTimeout(recording.done.promise, this.timeouts.stop, 'the video did not end in time').catch(() =>
      this.finished(
        recording,
        Date.now(),
        // Still starting (a screencast waits for its first frame): it never began.
        recording.announced ? 'the last second of video did not arrive in time' : STOPPED_FIRST,
      ),
    );
  }

  /**
   * The debugger of a session's tab is gone: a screencast, which comes
   * through it, pauses, the document repeating its last picture, until
   * debuggerBack, or stops with `reason` after RESUME_WINDOW_MS (at once
   * when it had not started yet, or is stopping). Tab capture goes on
   * without it.
   */
  debuggerLost(sessionId, reason) {
    const recording = this.recordings.get(sessionId);
    if (recording?.source !== 'screencast') return Promise.resolve();
    if (recording.stopping) return this.stop(sessionId, reason);
    if (!recording.announced) {
      // Still starting: it waits for the debugger, within its start's time.
      recording.lost = reason;
      clearTimeout(recording.pollTimer);
      recording.pollTimer = null;
      return Promise.resolve();
    }
    if (!recording.paused) this.pause(recording, reason);
    return Promise.resolve();
  }

  /** Pauses a screencast until debuggerBack, or stops it with `reason` after RESUME_WINDOW_MS. */
  pause(recording, reason) {
    recording.paused = true;
    clearTimeout(recording.pollTimer);
    recording.pollTimer = null;
    clearAcks(recording);
    recording.nextScreencast?.resolve();
    recording.nextScreencast = null;
    clearTimeout(recording.resumeTimer);
    recording.resumeTimer = setTimeout(() => this.stop(recording.id, reason), this.timeouts.resume);
  }

  /**
   * The recorder has the debugger of a session's tab again: a screencast
   * paused by debuggerLost starts again on it, and so does the asking for
   * frames while the tab is hidden. One that cannot start (the debugger was
   * cut off again meanwhile) pauses again, until the debugger is back once
   * more or RESUME_WINDOW_MS has passed, and then stops with `reason`.
   */
  async debuggerBack(sessionId, reason = 'the screencast could not start again on the debugger') {
    const recording = this.recordings.get(sessionId);
    if (recording && !recording.announced && recording.lost && !recording.stopping) {
      // One still starting asks for its frames again; a cut-off meanwhile marks it lost again.
      recording.lost = null;
      try {
        await chrome.debugger.sendCommand(recording.target, 'Page.startScreencast', SCREENCAST);
      } catch {
        recording.lost ??= CUT_OFF_AT_START;
        return;
      }
      if (this.recordings.get(sessionId) === recording && !recording.stopping && !recording.lost) this.pollWhileHidden(recording);
      return;
    }
    if (!recording?.paused || recording.stopping) return;
    clearTimeout(recording.resumeTimer);
    recording.resumeTimer = null;
    recording.paused = false;
    // The next screencast frame is sent and acknowledged as a first one.
    recording.nextAckAt = 0;
    recording.screencastAnswers = true;
    try {
      await chrome.debugger.sendCommand(recording.target, 'Page.startScreencast', SCREENCAST);
    } catch (error) {
      // A detach while it started has paused it again already (debuggerLost).
      if (this.recordings.get(sessionId) === recording && !recording.stopping && !recording.paused) {
        this.pause(recording, `${reason}: ${messages.errorText(error)}`);
      }
      return;
    }
    if (this.recordings.get(sessionId) !== recording || recording.stopping || recording.paused) return;
    this.pollWhileHidden(recording);
  }

  /** Drops a session's video without telling the host, which is gone. */
  discard(sessionId) {
    const recording = this.recordings.get(sessionId);
    if (!recording) return;
    recording.post = () => false;
    this.stop(sessionId, 'the stepcast app disconnected');
  }

  /** A message from the offscreen document: a piece of video, or its end. */
  onDocumentMessage(message) {
    const recording = [...this.recordings.values()].find((known) => known.docId === message.session);
    if (!recording) {
      // A video this worker does not know (the host is gone, or a start given up on): stop it.
      if (message.type === 'chunk') this.tell({ docId: message.session }, 'stop', { reason: 'unknown recording' });
      return;
    }
    if (message.type === 'chunk') {
      const chunk = messages.videoChunk(recording.id, message.t, message.seq, message.data);
      if (recording.announced) recording.post(chunk);
      else recording.early.push(chunk);
    } else if (message.type === 'ended') {
      this.finished(recording, message.t, message.reason);
    }
  }

  /**
   * A screencast frame for the session `sessionId`: passed to the document,
   * and acknowledged, as Chrome sends no next frame until then. Every frame
   * is acknowledged, each FRAME_INTERVAL_MS after the one before: Chrome
   * keeps two frames in flight, and cancelling an acknowledgement still
   * waiting when the next frame came would lose one of them for good.
   */
  onScreencastFrame(sessionId, params) {
    const recording = this.recordings.get(sessionId);
    if (!recording || recording.source !== 'screencast' || recording.stopping || recording.paused) return;
    // A late answer to a capture whose own picture was sent is that moment
    // again, at another size: only acknowledged. It says captures are
    // answered, so the next one waits for its answer.
    if (Date.now() - recording.ownPictureAt < SCREENCAST_ANSWER_MS) recording.screencastAnswers = true;
    else this.sendFrame(recording, params?.data);
    recording.screencastFrames += 1;
    recording.nextScreencast?.resolve();
    recording.nextScreencast = null;
    const now = Date.now();
    const at = Math.max(now, recording.nextAckAt);
    recording.nextAckAt = at + FRAME_INTERVAL_MS;
    const timer = setTimeout(() => {
      recording.ackTimers.delete(timer);
      chrome.debugger
        .sendCommand(recording.target, 'Page.screencastFrameAck', { sessionId: params?.sessionId })
        .catch(() => {});
    }, at - now);
    recording.ackTimers.add(timer);
  }

  /** The video has ended: tells the host, and closes the document after the last one. */
  finished(recording, t, reason) {
    if (this.recordings.get(recording.id) !== recording) return;
    this.recordings.delete(recording.id);
    this.attempts.delete(recording.id);
    clearAcks(recording);
    clearTimeout(recording.pollTimer);
    clearTimeout(recording.resumeTimer);
    for (const message of recording.early.splice(0)) recording.post(message);
    recording.post(messages.videoEnd(recording.id, t, reason));
    recording.done.resolve();
    if (this.recordings.size === 0) this.closeDocument();
  }

  /** Sends `type` about `recording` to the offscreen document; nobody listening is fine. */
  tell(recording, type, fields = {}) {
    try {
      chrome.runtime.sendMessage({ target: VIDEO_TARGET, type, session: recording.docId, ...fields }).catch(() => {});
    } catch {
      // No document.
    }
  }

  /** Runs `step` on the document after the steps before it. */
  onDocument(step) {
    const run = this.documentQueue.then(step);
    this.documentQueue = run.catch(() => {});
    return run;
  }

  async documentOpen() {
    const contexts = await chrome.runtime.getContexts({
      contextTypes: ['OFFSCREEN_DOCUMENT'],
      documentUrls: [chrome.runtime.getURL(OFFSCREEN_URL)],
    });
    return contexts.length > 0;
  }

  openDocument() {
    return this.onDocument(async () => {
      if (await this.documentOpen()) return;
      await chrome.offscreen.createDocument({
        url: OFFSCREEN_URL,
        reasons: ['USER_MEDIA'],
        justification: 'Encodes the video of the tab being recorded, which the person or agent asked for.',
      });
    });
  }

  closeDocument() {
    return this.onDocument(async () => {
      // A video that started meanwhile, or a hold, keeps it open.
      if (this.recordings.size === 0 && this.holds === 0 && (await this.documentOpen())) await chrome.offscreen.closeDocument();
    }).catch(() => {});
  }

  /** Keeps the document open, opening it if need be, until releaseDocument. */
  holdDocument() {
    this.holds += 1;
    return this.openDocument();
  }

  releaseDocument() {
    this.holds = Math.max(0, this.holds - 1);
    if (this.recordings.size === 0) this.closeDocument();
  }

  /** Closes a document a previous worker left recording; see the top of this file. */
  closeOrphans() {
    return this.closeDocument();
  }
}
