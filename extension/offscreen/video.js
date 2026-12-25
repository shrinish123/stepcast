// The offscreen document src/video.js opens while a tab's video is being
// recorded. It wires offscreen/encoder.js to the real browser APIs and to
// the service worker. Only chrome.runtime is available here.

import { PROTOCOL } from '../src/messages.js';
import { MAX_HEIGHT, MAX_WIDTH, VIDEO_TARGET } from '../src/video-format.js';
import { Encoder } from './encoder.js';

const encoder = new Encoder({
  MediaRecorder,
  getUserMedia: (constraints) => navigator.mediaDevices.getUserMedia(constraints),
  createFrameTrack() {
    if (typeof MediaStreamTrackGenerator !== 'function') {
      throw new Error('this Chrome cannot make a video from screencast frames');
    }
    const track = new MediaStreamTrackGenerator({ kind: 'video' });
    const writer = track.writable.getWriter();
    return {
      track,
      // The writer takes the frame and closes it once encoded.
      write: (bitmap, timestamp) => writer.write(new VideoFrame(bitmap, { timestamp })),
    };
  },
  // Screencast frames fit MAX_WIDTH × MAX_HEIGHT already; those the worker
  // captures from a hidden tab come at its full size and are scaled to fit.
  async decodeJpeg(jpeg) {
    const bitmap = await createImageBitmap(new Blob([jpeg], { type: 'image/jpeg' }));
    const scale = Math.min(1, MAX_WIDTH / bitmap.width, MAX_HEIGHT / bitmap.height);
    if (!(scale < 1)) return bitmap;
    try {
      const resizeWidth = Math.max(1, Math.round(bitmap.width * scale));
      const resizeHeight = Math.max(1, Math.round(bitmap.height * scale));
      return await createImageBitmap(bitmap, { resizeWidth, resizeHeight, resizeQuality: 'medium' });
    } finally {
      bitmap.close();
    }
  },
  createStream: (tracks) => new MediaStream(tracks),
  // Read from disk when it opens, so it may be newer than the service worker: its protocol says so.
  send: (message) => chrome.runtime.sendMessage({ ...message, protocol: PROTOCOL }),
  now: () => Date.now(),
  monotonic: () => performance.now(),
});

chrome.runtime.onMessage.addListener((message, _sender, reply) => {
  if (message?.target !== VIDEO_TARGET) return false;
  encoder.onMessage(message).then(reply, (error) => reply({ ok: false, error: String(error) }));
  return true;
});
