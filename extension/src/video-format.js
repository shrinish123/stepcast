// How the video of a recorded tab is encoded and passed around, shared by
// the service worker (src/video.js) and the offscreen document that encodes
// it (offscreen/video.js).
//
// The numbers were measured with headless Chrome on a page that types,
// scrolls and rests in turn: VP8 at these settings takes about 3.2 MB a
// minute, VP9 about 2.5 MB. Only what changes on screen costs bytes, so a
// quieter page takes less; BITS_PER_SECOND caps a busy one at 7.5 MB a minute.

/** The `target` of messages from the worker to the offscreen document. */
export const VIDEO_TARGET = 'stepcast-video';

/** The offscreen document, relative to the extension's root. */
export const OFFSCREEN_URL = 'offscreen/video.html';

/** The video is scaled down to fit in this box, keeping its shape. */
export const MAX_WIDTH = 1280;
export const MAX_HEIGHT = 800;
/** Tab capture's frame rate cap; a page that does not change sends fewer. */
export const MAX_FRAME_RATE = 15;
/** Screencast frames are taken at most this often (see src/video.js). */
export const SCREENCAST_FPS = 5;
/** JPEG quality of screencast frames, before they are encoded again. */
export const SCREENCAST_QUALITY = 70;
/** The encoder's average bit rate cap. */
export const BITS_PER_SECOND = 1_000_000;
/**
 * A key frame this often, so the report can seek without decoding from the
 * start; Chrome's MediaRecorder otherwise writes almost none.
 */
export const KEY_FRAME_INTERVAL_MS = 5000;
/** MediaRecorder hands over what it encoded this often. */
export const TIMESLICE_MS = 1000;
/**
 * The most video bytes in one message to the worker and on to the host. A
 * piece of a second is usually far smaller; a key frame of a busy page can
 * be larger, and is split.
 */
export const CHUNK_BYTES = 512 * 1024;
/**
 * The screencast sends a frame only when the page changes. The last one is
 * encoded again this often meanwhile, so the video runs on at the pace of
 * the clock, and ends when the recording does, not at the last change.
 */
export const REPEAT_FRAME_MS = 1000;

/**
 * The codecs to try, best first. VP8 before VP9 for the memory: Chrome's VP9
 * encoder holds about 100 MB in the extension's process for a video 1280
 * pixels wide, VP8's about 47 MB, whatever the page does (memory-infra,
 * Chrome for Testing 160; see extension/bench/README.md), for files a fifth
 * to a third larger at the same CPU.
 */
const MIME_TYPES = ['video/webm;codecs=vp8', 'video/webm;codecs=vp9', 'video/webm'];

/**
 * The first WebM type `isTypeSupported` accepts, or null.
 * @param {(type: string) => boolean} isTypeSupported MediaRecorder.isTypeSupported
 */
export function pickMimeType(isTypeSupported) {
  return MIME_TYPES.find((type) => isTypeSupported(type)) ?? null;
}

/**
 * The size to capture a `width` × `height` tab at: scaled down to fit in
 * MAX_WIDTH × MAX_HEIGHT, never up, in even pixels as the encoders want.
 * Tab capture letterboxes a tab into whatever size it is given, so it is
 * given the tab's own shape. An unknown size gets the whole box.
 */
export function captureSize(width, height) {
  if (!(width > 0) || !(height > 0)) return { width: MAX_WIDTH, height: MAX_HEIGHT };
  const scale = Math.min(1, MAX_WIDTH / width, MAX_HEIGHT / height);
  const even = (n) => Math.max(2, Math.round((n * scale) / 2) * 2);
  return { width: even(width), height: even(height) };
}

/** `bytes` cut into pieces of at most `size` bytes, in order. */
export function splitBytes(bytes, size = CHUNK_BYTES) {
  const pieces = [];
  for (let start = 0; start < bytes.length; start += size) pieces.push(bytes.subarray(start, start + size));
  return pieces;
}
