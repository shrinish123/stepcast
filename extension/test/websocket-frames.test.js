// The limits on a recording's WebSocket messages (src/websocket-frames.js).

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { FRAMES_OMITTED, MAX_FOLLOWED, MAX_FRAMES, MAX_PAYLOAD, MAX_SOCKETS, MAX_TEXT, WebSocketFrames, utf8Length } from '../src/websocket-frames.js';

const frame = (id, payloadData, opcode = 1) => ['Network.webSocketFrameSent', { requestId: id, timestamp: 1, response: { opcode, mask: true, payloadData } }];

test('events other than frames go as they came', () => {
  const sockets = new WebSocketFrames();
  for (const method of ['Network.webSocketCreated', 'Network.webSocketWillSendHandshakeRequest', 'Network.webSocketHandshakeResponseReceived', 'Network.webSocketFrameError']) {
    const params = { requestId: 'a', x: 1 };
    assert.deepEqual(sockets.take(method, params), [[method, params]]);
  }
  // stepcast's own event, never Chrome's.
  assert.deepEqual(sockets.take(FRAMES_OMITTED, { requestId: 'a', frames: 5 }), []);
});

test('a text frame goes whole up to MAX_PAYLOAD characters, and is cut past them', () => {
  const sockets = new WebSocketFrames();
  const small = frame('a', '{"type":"ping"}');
  assert.deepEqual(sockets.take(...small), [small]);
  const long = 'é'.repeat(MAX_PAYLOAD + 10);
  const [[, params]] = sockets.take(...frame('a', long));
  assert.equal(params.response.payloadData.length, MAX_PAYLOAD);
  assert.equal(params.response.stepcastCut, true);
  assert.equal(params.response.payloadLength, (MAX_PAYLOAD + 10) * 2);
  // A cut never splits a surrogate pair.
  const emoji = `${'a'.repeat(MAX_PAYLOAD - 1)}😀tail`;
  const [[, cut]] = sockets.take(...frame('a', emoji));
  assert.equal(cut.response.payloadData, 'a'.repeat(MAX_PAYLOAD - 1));
});

test('a binary frame sends its size, not its bytes', () => {
  const sockets = new WebSocketFrames();
  const [[, params]] = sockets.take(...frame('a', 'cGFzc3dvcmQ9aHVudGVyMg==', 2));
  assert.equal(params.response.payloadData, '');
  assert.equal(params.response.payloadLength, 16);
  assert.equal(params.response.opcode, 2);
});

test('past MAX_FRAMES a socket\'s frames are counted, and the count goes before its close', () => {
  const sockets = new WebSocketFrames();
  let sent = 0;
  for (let i = 0; i < MAX_FRAMES + 5; i++) sent += sockets.take(...frame('a', 'abcd')).length;
  sent += sockets.take(...frame('b', 'other socket')).length;
  assert.equal(sent, MAX_FRAMES + 1);
  assert.deepEqual(sockets.leftOut(), [[FRAMES_OMITTED, { requestId: 'a', frames: 5, bytes: 20, pastText: 0, pastSockets: 0 }]]);
  const closed = { requestId: 'a', timestamp: 2 };
  assert.deepEqual(sockets.take('Network.webSocketClosed', closed), [
    [FRAMES_OMITTED, { requestId: 'a', frames: 5, bytes: 20, pastText: 0, pastSockets: 0 }],
    ['Network.webSocketClosed', closed],
  ]);
  // Forgotten once closed; a socket with nothing left out sends no count.
  assert.deepEqual(sockets.leftOut(), []);
  assert.deepEqual(sockets.take('Network.webSocketClosed', { requestId: 'b' }), [['Network.webSocketClosed', { requestId: 'b' }]]);
});

test('text of a whole recording stops at MAX_TEXT, binary frames still go', () => {
  const sockets = new WebSocketFrames();
  const chunk = 'x'.repeat(MAX_PAYLOAD);
  let socket = 0;
  let sent = 0;
  while (sent * MAX_PAYLOAD < MAX_TEXT) {
    // Spread over sockets, as MAX_FRAMES would stop one.
    if (sent % 500 === 0) socket += 1;
    assert.equal(sockets.take(...frame(`s${socket}`, chunk)).length, 1);
    sent += 1;
  }
  assert.equal(sockets.take(...frame('late', 'more text')).length, 0);
  assert.equal(sockets.take(...frame('late', 'AAAA', 2)).length, 1);
  assert.deepEqual(sockets.leftOut(), [[FRAMES_OMITTED, { requestId: 'late', frames: 1, bytes: 9, pastText: 1, pastSockets: 0 }]]);
});

test('past MAX_SOCKETS recorded at once, a socket\'s messages are counted, up to MAX_FOLLOWED sockets', () => {
  const sockets = new WebSocketFrames();
  for (let i = 0; i < MAX_SOCKETS; i++) sockets.take(...frame(`s${i}`, 'hi'));
  assert.deepEqual(sockets.take(...frame('one more', 'hello')), []);
  assert.deepEqual(sockets.take(...frame('one more', 'hi')), []);
  assert.deepEqual(sockets.omitted('one more'), [[FRAMES_OMITTED, { requestId: 'one more', frames: 2, bytes: 7, pastText: 0, pastSockets: 2 }]]);
  // A recorded socket that closes makes room for the next new one.
  sockets.take('Network.webSocketClosed', { requestId: 's0' });
  assert.equal(sockets.take(...frame('newer', 'hi')).length, 1);
  // Past MAX_FOLLOWED, nothing more is followed.
  for (let i = 0; sockets.sockets.size < MAX_FOLLOWED; i++) sockets.take(...frame(`c${i}`, 'x'));
  assert.deepEqual(sockets.take(...frame('lost', 'x')), []);
  assert.equal(sockets.sockets.has('lost'), false);
});

test('utf8Length counts as TextEncoder does', () => {
  for (const text of ['', 'abc', 'é', '日本語', '😀', 'a😀b', '\ud800', 'x\udc00y']) {
    assert.equal(utf8Length(text), new TextEncoder().encode(text).length, JSON.stringify(text));
  }
});
