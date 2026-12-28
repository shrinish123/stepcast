// Encodes the videos of recorded tabs, in the offscreen document (a service
// worker has no MediaRecorder). The service worker (src/video.js) starts and
// stops them by message; each one hands its WebM back in numbered pieces, in
// order, then says it has ended.
//
// A video comes from one of two sources:
// - 'tab': a chrome.tabCapture stream ID, opened with getUserMedia. Chrome
//   keeps capturing the tab across navigations, and ends the stream when
//   the tab closes.
// - 'screencast': JPEG frames the worker forwards from the DevTools
//   Protocol's Page.startScreencast, written into a MediaStreamTrackGenerator.
//   Chrome sends a frame only when the page changes, so the last one is
//   written again every REPEAT_FRAME_MS to keep the video on the clock.
//
// MediaRecorder starts (its start event) at the first frame, and the video's
// time 0 is that frame, so a video's start time is when its first frame was
// written, or when the recorder started for a tab capture, whose frames
// flow from the start. For a screencast the worker starts the frames
// flowing while it waits for the answer to its start.
//
// The browser APIs come in through `platform`, so the tests can stand in for
// them; offscreen/video.js passes the real ones.

import {
  BITS_PER_SECOND,
  KEY_FRAME_INTERVAL_MS,
  MAX_FRAME_RATE,
  REPEAT_FRAME_MS,
  TIMESLICE_MS,
  pickMimeType,
  splitBytes,
} from '../src/video-format.js';
import { base64ToBytes, bytesToBase64 } from '../src/screenshots.js';

/**
 * How long a stop waits for the stop event of a recorder an error already
 * stopped, whose last piece comes before it, before ending the video anyway.
 */
export const ENDED_FALLBACK_MS = 2000;

/**
 * How long a stop waits for the last frame to be written again before it
 * stops the recorder anyway: a track that never takes it must not keep the
 * video from ending.
 */
export const LAST_FRAME_WAIT_MS = 500;

/**
 * @typedef {object} Platform
 * @property {typeof MediaRecorder} MediaRecorder
 * @property {(constraints: object) => Promise<MediaStream>} getUserMedia
 * @property {() => {track: MediaStreamTrack, write: (bitmap: ImageBitmap, timestampUs: number) => Promise<void>}} createFrameTrack
 *   a video track fed by hand, or throws when this Chrome has none
 * @property {(jpeg: Uint8Array) => Promise<ImageBitmap>} decodeJpeg
 * @property {(tracks: MediaStreamTrack[]) => MediaStream} createStream
 * @property {(message: object) => Promise<unknown>} send to the service worker
 * @property {() => number} now wall-clock milliseconds
 * @property {() => number} monotonic milliseconds that never go back, for frame timestamps
 */

/** One tab's video being encoded. */
class Video {
  constructor(session, source) {
    this.session = session;
    this.source = source;
    /** @type {MediaRecorder | null} */
    this.recorder = null;
    /** @type {MediaStream | null} */
    this.stream = null;
    this.seq = 0;
    this.stopReason = null;
    /** Screencast only: writes a frame into the track, the last frame, and the timer that writes it again. */
    this.frames = null;
    this.lastFrame = null;
    this.repeatTimer = null;
    /** Screencast frames received, and the number of the last one written: see frame. */
    this.framesIn = 0;
    this.framesOut = 0;
    /** Wall-clock time the first screencast frame was written. */
    this.firstFrameAt = null;
    /** Whether the recorder has started (its start event). */
    this.started = false;
    /** Ends the video should a recorder already stopped by an error never fire its stop. */
    this.endTimer = null;
  }
}

export class Encoder {
  /** @param {Platform} platform */
  constructor(platform) {
    this.platform = platform;
    /** @type {Map<string, Video>} */
    this.videos = new Map();
    /**
     * Pieces and ends go to the worker one after another, in the order they
     * were produced: reading a piece's bytes is asynchronous, and an end
     * must never overtake the last piece.
     */
    this.outbox = Promise.resolve();
  }

  /** Runs `step` after everything queued before it; a failed step does not stop the queue. */
  queue(step) {
    this.outbox = this.outbox.then(step).catch(() => {});
    return this.outbox;
  }

  /**
   * A message from the worker. Resolves to the reply for 'start' (`{ok, t,
   * mime}` or `{ok: false, error}`); the other messages have none.
   */
  async onMessage(message) {
    switch (message.type) {
      case 'start':
        return this.start(message);
      case 'frame':
        this.frame(message.session, message.data);
        return undefined;
      case 'stop':
        this.stop(message.session, message.reason || 'stopped');
        return undefined;
      default:
        return undefined;
    }
  }

  async start({ session, source, streamId, size }) {
    if (this.videos.has(session)) return { ok: false, error: 'this session already has a video' };
    const mime = pickMimeType((type) => this.platform.MediaRecorder.isTypeSupported(type));
    if (!mime) return { ok: false, error: 'this Chrome cannot encode WebM video' };
    const video = new Video(session, source);
    this.videos.set(session, video);
    try {
      video.stream = source === 'tab' ? await this.openTab(streamId, size) : this.openScreencast(video);
      if (video.stopReason) throw new Error('the recording stopped before the video began');
      const t = await this.record(video, mime);
      return { ok: true, t, mime };
    } catch (error) {
      this.release(video);
      this.videos.delete(session);
      return { ok: false, error: error instanceof Error ? error.message : String(error) };
    }
  }

  /** The tab's stream, at `size`: Chrome letterboxes the tab into it. */
  openTab(streamId, size) {
    return this.platform.getUserMedia({
      audio: false,
      video: {
        mandatory: {
          chromeMediaSource: 'tab',
          chromeMediaSourceId: streamId,
          minWidth: size.width,
          maxWidth: size.width,
          minHeight: size.height,
          maxHeight: size.height,
          maxFrameRate: MAX_FRAME_RATE,
        },
      },
    });
  }

  /** A stream of the frames `frame` writes. */
  openScreencast(video) {
    const { track, write } = this.platform.createFrameTrack();
    video.frames = write;
    return this.platform.createStream([track]);
  }

  /** Starts encoding `video.stream`; resolves to the wall-clock time it started. */
  record(video, mime) {
    const recorder = new this.platform.MediaRecorder(video.stream, {
      mimeType: mime,
      videoBitsPerSecond: BITS_PER_SECOND,
      videoKeyFrameIntervalDuration: KEY_FRAME_INTERVAL_MS,
    });
    video.recorder = recorder;
    recorder.ondataavailable = (event) => {
      if (event.data.size > 0) this.queue(() => this.sendPieces(video, event.data));
    };
    recorder.onerror = (event) => this.stop(video.session, `the video encoder failed: ${event.error?.message ?? 'unknown error'}`);
    recorder.onstop = () => this.ended(video);
    // A tab capture ends by itself when the tab closes or Chrome stops it.
    for (const track of video.stream.getVideoTracks()) {
      track.onended = () => this.stop(video.session, 'the tab capture ended');
    }
    return new Promise((resolve, reject) => {
      recorder.onstart = () => {
        video.started = true;
        resolve(video.firstFrameAt ?? this.platform.now());
      };
      try {
        recorder.start(TIMESLICE_MS);
      } catch (error) {
        reject(error);
      }
    });
  }

  async sendPieces(video, blob) {
    const bytes = new Uint8Array(await blob.arrayBuffer());
    const t = this.platform.now();
    for (const piece of splitBytes(bytes)) {
      // A piece that does not get through still takes its number, so the
      // host sees the gap and stops the video rather than save a broken file.
      const seq = video.seq;
      video.seq += 1;
      await this.platform
        .send({ stepcast: 'video', type: 'chunk', session: video.session, t, seq, data: bytesToBase64(piece) })
        .catch(() => {});
    }
  }

  /** A screencast frame (base64 JPEG) for `session`. */
  frame(session, data) {
    const video = this.videos.get(session);
    if (!video?.frames || video.stopReason || typeof data !== 'string') return;
    // Decodes can finish out of order (a large frame after a small one):
    // one that finishes after a later frame's is dropped, not written over it.
    video.framesIn += 1;
    const number = video.framesIn;
    this.platform.decodeJpeg(base64ToBytes(data)).then(
      (bitmap) => {
        if (video.stopReason || number < video.framesOut) {
          bitmap.close?.();
          return;
        }
        video.framesOut = number;
        video.lastFrame?.close?.();
        video.lastFrame = bitmap;
        this.writeFrame(video, bitmap);
      },
      () => {},
    );
  }

  /**
   * Writes `bitmap` as the frame at this moment, and again REPEAT_FRAME_MS
   * later if no other comes. Resolves once the track has taken it.
   */
  writeFrame(video, bitmap) {
    video.firstFrameAt ??= this.platform.now();
    // The recorder counts time from the first frame's timestamp.
    const written = video.frames(bitmap, Math.round(this.platform.monotonic() * 1000)).catch(() => {});
    clearTimeout(video.repeatTimer);
    if (!video.stopReason) {
      video.repeatTimer = setTimeout(() => this.writeFrame(video, bitmap), REPEAT_FRAME_MS);
    }
    return written;
  }

  /** Stops encoding; the last piece and then the end go to the worker. */
  stop(session, reason) {
    const video = this.videos.get(session);
    if (!video || video.stopReason) return;
    video.stopReason = reason;
    const { recorder } = video;
    if (recorder && recorder.state !== 'inactive') {
      // The last frame again, so the video lasts until about now. The
      // recorder stops only once the track has taken it: stopped at once, it
      // could stop before, and a still screencast end up to REPEAT_FRAME_MS early.
      const written = video.lastFrame ? this.writeFrame(video, video.lastFrame) : null;
      if (written) {
        let timer;
        const late = new Promise((resolve) => (timer = setTimeout(resolve, LAST_FRAME_WAIT_MS)));
        Promise.race([written, late]).then(() => {
          clearTimeout(timer);
          this.stopRecorder(recorder);
        });
      } else this.stopRecorder(recorder);
    } else if (recorder && !video.started) {
      // It never started, so no stop event will come.
      this.ended(video);
    } else if (recorder) {
      // An encoder error stopped it already: its last piece and then its
      // stop event are still to come, and the stop ends the video. Ending it
      // now would put the end ahead of that piece, which the worker drops.
      video.endTimer = setTimeout(() => this.ended(video), ENDED_FALLBACK_MS);
    }
    // Not recording yet: `start` gives up once it sees the reason.
  }

  /** Stops `recorder` unless it stopped meanwhile (an error); its stop event ends the video. */
  stopRecorder(recorder) {
    if (recorder.state === 'inactive') return;
    try {
      recorder.stop();
    } catch {
      // Already stopping.
    }
  }

  /** The recorder has handed over its last piece. */
  ended(video) {
    if (this.videos.get(video.session) !== video) return;
    this.videos.delete(video.session);
    this.release(video);
    const reason = video.stopReason ?? 'stopped';
    this.queue(() =>
      this.platform.send({ stepcast: 'video', type: 'ended', session: video.session, t: this.platform.now(), reason }),
    );
  }

  release(video) {
    clearTimeout(video.repeatTimer);
    clearTimeout(video.endTimer);
    for (const track of video.stream?.getTracks() ?? []) {
      track.onended = null;
      track.stop();
    }
    video.lastFrame?.close?.();
    video.lastFrame = null;
  }
}
