// offscreen/encoder.js against a fake MediaRecorder: it picks a codec,
// opens the tab capture at the tab's size or feeds screencast frames, and
// hands the worker numbered pieces in order, then the end.

import assert from 'node:assert/strict';
import { mock, test } from 'node:test';
import { ENDED_FALLBACK_MS, Encoder, LAST_FRAME_WAIT_MS } from '../offscreen/encoder.js';
import { CHUNK_BYTES, captureSize, pickMimeType, splitBytes } from '../src/video-format.js';

const tick = () => new Promise((resolve) => setImmediate(resolve));

/** A Blob as MediaRecorder hands it over. */
const blob = (bytes) => ({ size: bytes.length, arrayBuffer: async () => Uint8Array.from(bytes).buffer });

function fakeTrack(fed = false) {
  return {
    /** Fed frame by frame: the recorder starts at the first one, as Chrome's does. */
    fed,
    onFirstFrame: null,
    stopped: false,
    onended: null,
    stop() {
      this.stopped = true;
    },
  };
}

function fakeStream(track = fakeTrack()) {
  return { track, getVideoTracks: () => [track], getTracks: () => [track] };
}

/** A platform whose MediaRecorder supports `supported` types. */
function fakePlatform({ supported = ['video/webm;codecs=vp9', 'video/webm;codecs=vp8'], now = () => 1000 } = {}) {
  const platform = {
    sent: [],
    recorders: [],
    constraints: [],
    written: [],
    MediaRecorder: class {
      static isTypeSupported(type) {
        return supported.includes(type);
      }

      constructor(stream, options) {
        this.stream = stream;
        this.options = options;
        this.state = 'inactive';
        platform.recorders.push(this);
      }

      start(timeslice) {
        this.timeslice = timeslice;
        this.state = 'recording';
        const { track } = this.stream;
        if (track.fed) track.onFirstFrame = () => this.onstart();
        else queueMicrotask(() => this.onstart());
      }

      stop() {
        this.state = 'inactive';
        // The last piece, then the stop, as Chrome does.
        this.ondataavailable({ data: blob([9, 9]) });
        queueMicrotask(() => this.onstop());
      }

      emit(bytes) {
        this.ondataavailable({ data: blob(bytes) });
      }
    },
    async getUserMedia(constraints) {
      platform.constraints.push(constraints);
      if (platform.captureError) throw platform.captureError;
      return fakeStream();
    },
    createFrameTrack() {
      const track = fakeTrack(true);
      return {
        track,
        write: async (bitmap, timestamp) => {
          platform.written.push([bitmap.name, timestamp]);
          track.onFirstFrame?.();
          track.onFirstFrame = null;
        },
      };
    },
    decodeJpeg: async (jpeg) => ({ name: `frame${jpeg[0]}`, close() {} }),
    createStream: (tracks) => fakeStream(tracks[0]),
    monotonic: () => now() - 1000,
    send: async (message) => {
      if (platform.sendError) {
        platform.sendError = null;
        throw new Error('the worker was restarting');
      }
      platform.sent.push(message);
    },
    now,
  };
  return platform;
}

const startTab = (encoder) =>
  encoder.onMessage({ type: 'start', session: 's1', source: 'tab', streamId: 'stream-1', size: { width: 1280, height: 800 } });

test('codecs: VP8, then VP9, then plain WebM', () => {
  // VP8 first: VP9's encoder holds about twice the memory (see MIME_TYPES).
  assert.equal(pickMimeType(() => true), 'video/webm;codecs=vp8');
  assert.equal(pickMimeType((type) => type !== 'video/webm;codecs=vp8'), 'video/webm;codecs=vp9');
  assert.equal(pickMimeType((type) => type === 'video/webm'), 'video/webm');
  assert.equal(pickMimeType(() => false), null);
});

test('a tab is captured at its own shape, scaled into the box', () => {
  assert.deepEqual(captureSize(1600, 1000), { width: 1280, height: 800 });
  assert.deepEqual(captureSize(1280, 661), { width: 1280, height: 662 });
  assert.deepEqual(captureSize(800, 1600), { width: 400, height: 800 });
  assert.deepEqual(captureSize(1001, 601), { width: 1002, height: 602 }, 'never scaled up, in even pixels');
  assert.deepEqual(captureSize(undefined, 0), { width: 1280, height: 800 });
});

test('bytes are split into pieces of at most CHUNK_BYTES', () => {
  const bytes = new Uint8Array(CHUNK_BYTES * 2 + 5);
  assert.deepEqual(
    splitBytes(bytes).map((piece) => piece.length),
    [CHUNK_BYTES, CHUNK_BYTES, 5],
  );
  assert.deepEqual(splitBytes(new Uint8Array(0)), []);
});

test('a tab capture is recorded and handed over in numbered pieces, then ends', async () => {
  const platform = fakePlatform();
  const encoder = new Encoder(platform);
  assert.deepEqual(await startTab(encoder), { ok: true, t: 1000, mime: 'video/webm;codecs=vp8' });
  const { mandatory } = platform.constraints[0].video;
  assert.equal(platform.constraints[0].audio, false, 'no sound is recorded');
  assert.deepEqual(
    [mandatory.chromeMediaSource, mandatory.chromeMediaSourceId, mandatory.minWidth, mandatory.maxHeight],
    ['tab', 'stream-1', 1280, 800],
  );
  const [recorder] = platform.recorders;
  assert.equal(recorder.timeslice, 1000);
  assert.equal(recorder.options.videoBitsPerSecond, 1_000_000);
  assert.equal(recorder.options.videoKeyFrameIntervalDuration, 5000);

  recorder.emit([0x1a, 0x45, 0xdf, 0xa3]);
  recorder.emit([1, 2, 3]);
  await encoder.onMessage({ type: 'stop', session: 's1', reason: 'stopped' });
  await tick();
  await encoder.outbox;
  assert.deepEqual(
    platform.sent.map((m) => [m.type, m.seq, m.data ?? m.reason]),
    [
      ['chunk', 0, 'GkXfow=='],
      ['chunk', 1, 'AQID'],
      ['chunk', 2, 'CQk='],
      ['ended', undefined, 'stopped'],
    ],
  );
  assert.equal(recorder.stream.track.stopped, true, 'the capture is released');
});

test('a piece larger than a message is split, and a lost send keeps its number', async () => {
  const platform = fakePlatform();
  const encoder = new Encoder(platform);
  await startTab(encoder);
  platform.sendError = true;
  platform.recorders[0].emit(new Uint8Array(CHUNK_BYTES + 1));
  await encoder.outbox;
  // The first piece did not get through; the host sees piece 1 without 0.
  assert.deepEqual(
    platform.sent.map((m) => m.seq),
    [1],
  );
});

test('a tab that closes ends its video', async () => {
  const platform = fakePlatform();
  const encoder = new Encoder(platform);
  await startTab(encoder);
  platform.recorders[0].stream.track.onended();
  await tick();
  await encoder.outbox;
  assert.deepEqual(platform.sent.at(-1).reason, 'the tab capture ended');
  assert.equal(encoder.videos.size, 0);
});

test('VP9 is used when this Chrome has no VP8, and no WebM at all is an error', async () => {
  const vp9 = fakePlatform({ supported: ['video/webm;codecs=vp9'] });
  assert.equal((await startTab(new Encoder(vp9))).mime, 'video/webm;codecs=vp9');
  const none = fakePlatform({ supported: [] });
  assert.deepEqual(await startTab(new Encoder(none)), { ok: false, error: 'this Chrome cannot encode WebM video' });
});

test('a capture Chrome refuses is an error, and nothing is left recording', async () => {
  const platform = fakePlatform();
  platform.captureError = new Error('Error starting tab capture');
  const encoder = new Encoder(platform);
  assert.deepEqual(await startTab(encoder), { ok: false, error: 'Error starting tab capture' });
  assert.equal(encoder.videos.size, 0);
  assert.deepEqual(await startTab(encoder), { ok: false, error: 'Error starting tab capture' }, 'and it can be tried again');
});

test('a second start for a session is refused', async () => {
  const encoder = new Encoder(fakePlatform());
  await startTab(encoder);
  assert.deepEqual(await startTab(encoder), { ok: false, error: 'this session already has a video' });
});

test('screencast frames are written as they come, and the last one again while the page is still', async () => {
  mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 1000 });
  try {
    const platform = fakePlatform({ now: () => Date.now() });
    const encoder = new Encoder(platform);
    const starting = encoder.onMessage({ type: 'start', session: 's1', source: 'screencast' });
    // The first frame, 100 ms in, starts the recorder, and the video.
    mock.timers.tick(100);
    encoder.onMessage({ type: 'frame', session: 's1', data: 'AQ==' });
    assert.deepEqual(await starting, { ok: true, t: 1100, mime: 'video/webm;codecs=vp8' });
    assert.deepEqual(platform.written, [['frame1', 100_000]]);
    mock.timers.tick(1000);
    assert.deepEqual(platform.written.at(-1), ['frame1', 1_100_000]);
    mock.timers.tick(1000);
    assert.deepEqual(platform.written.at(-1), ['frame1', 2_100_000]);
    // A new frame puts the repeat off again.
    mock.timers.tick(500);
    encoder.onMessage({ type: 'frame', session: 's1', data: 'Ag==' });
    await tick();
    mock.timers.tick(900);
    assert.deepEqual(platform.written.slice(-2), [['frame1', 2_100_000], ['frame2', 2_600_000]]);
    // The stop writes the last frame once more, so the video lasts until then.
    encoder.onMessage({ type: 'stop', session: 's1', reason: 'stopped' });
    assert.deepEqual(platform.written.at(-1), ['frame2', 3_500_000]);
    const count = platform.written.length;
    mock.timers.tick(5000);
    assert.equal(platform.written.length, count, 'nothing after the stop');
  } finally {
    mock.timers.reset();
  }
});

test('frames for an unknown session, or that are not text, are ignored', async () => {
  const platform = fakePlatform();
  const encoder = new Encoder(platform);
  encoder.onMessage({ type: 'frame', session: 'nope', data: 'AQ==' });
  encoder.onMessage({ type: 'start', session: 's1', source: 'screencast' });
  await tick();
  encoder.onMessage({ type: 'frame', session: 's1', data: 42 });
  await tick();
  assert.deepEqual(platform.written, []);
  encoder.onMessage({ type: 'stop', session: 's1' });
});

test('an encoder error hands over the last piece before the end', async () => {
  const platform = fakePlatform();
  const encoder = new Encoder(platform);
  await startTab(encoder);
  const [recorder] = platform.recorders;
  recorder.emit([1]);
  // As Chrome does: the recorder is inactive when it fires error, and its
  // last piece and its stop come after.
  recorder.state = 'inactive';
  recorder.onerror({ error: new Error('boom') });
  await tick();
  recorder.ondataavailable({ data: blob([7]) });
  recorder.onstop();
  await tick();
  await encoder.outbox;
  assert.deepEqual(
    platform.sent.map((m) => [m.type, m.seq ?? m.reason]),
    [
      ['chunk', 0],
      ['chunk', 1],
      ['ended', 'the video encoder failed: boom'],
    ],
  );
});

test('a recorder stopped by an error that never fires its stop still ends the video', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const platform = fakePlatform();
    const encoder = new Encoder(platform);
    const starting = startTab(encoder);
    await tick();
    await tick();
    await starting;
    const [recorder] = platform.recorders;
    recorder.state = 'inactive';
    recorder.onerror({ error: new Error('boom') });
    assert.equal(encoder.videos.size, 1, 'waits for the stop event');
    mock.timers.tick(ENDED_FALLBACK_MS);
    await encoder.outbox;
    assert.equal(encoder.videos.size, 0);
    assert.equal(platform.sent.at(-1).type, 'ended');
  } finally {
    mock.timers.reset();
  }
});

test('a screencast stops its recorder only once the last frame is written again', async () => {
  const platform = fakePlatform();
  const encoder = new Encoder(platform);
  const starting = encoder.onMessage({ type: 'start', session: 's1', source: 'screencast' });
  encoder.onMessage({ type: 'frame', session: 's1', data: 'AQ==' });
  await starting;
  const [recorder] = platform.recorders;
  const write = encoder.videos.get('s1').frames;
  let taken;
  encoder.videos.get('s1').frames = (bitmap, timestamp) => {
    write(bitmap, timestamp);
    return new Promise((resolve) => (taken = resolve));
  };
  encoder.onMessage({ type: 'stop', session: 's1', reason: 'stopped' });
  await tick();
  assert.equal(recorder.state, 'recording', 'the frame is not in the track yet');
  taken();
  await tick();
  assert.equal(recorder.state, 'inactive');
  await tick();
  await encoder.outbox;
  assert.equal(platform.sent.at(-1).type, 'ended');
});

test('a screencast whose last frame is never taken still stops its recorder', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const platform = fakePlatform();
    const encoder = new Encoder(platform);
    const starting = encoder.onMessage({ type: 'start', session: 's1', source: 'screencast' });
    encoder.onMessage({ type: 'frame', session: 's1', data: 'AQ==' });
    await starting;
    const [recorder] = platform.recorders;
    encoder.videos.get('s1').frames = () => new Promise(() => {});
    encoder.onMessage({ type: 'stop', session: 's1', reason: 'stopped' });
    await tick();
    assert.equal(recorder.state, 'recording');
    mock.timers.tick(LAST_FRAME_WAIT_MS);
    await tick();
    assert.equal(recorder.state, 'inactive');
  } finally {
    mock.timers.reset();
  }
});
