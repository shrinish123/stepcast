// The limits on a recording's WebSocket messages, applied before they are
// sent to the host, so a chatty socket (a price ticker, a game's state, a
// log stream) costs the page and the host no more than a few of them do.
//
// Of each socket, the first MAX_FRAMES messages sent and received are
// recorded; a text message's payload is cut at MAX_PAYLOAD UTF-16 units
// (`stepcastCut`, with `payloadLength` its whole size in UTF-8 bytes), and a
// binary one's bytes are not sent at all (the host would drop them: there
// is no telling what they hold), only their size. Text payloads of the
// whole recording take MAX_TEXT UTF-16 units at most, and MAX_SOCKETS
// sockets are recorded at once. Past any of these the message is counted,
// not sent, and the count goes to the host as
// `Network.webSocketFramesOmitted` (`{requestId, frames, bytes, pastText,
// pastSockets}`: all left out, their size, and those of them past the text
// and socket limits; the rest are past MAX_FRAMES; of the socket's life so
// far): when the socket closes, and for those still open when the
// recording stops.
//
// The other events of a socket (its creation, handshake, errors and close)
// are sent as they come.

/** Messages recorded of one socket (MAX_MESSAGES in src/report/model/socket.rs). */
export const MAX_FRAMES = 1000;
/** UTF-16 units of a text message sent (MAX_PAYLOAD in src/redact/cdp/websocket.rs). */
export const MAX_PAYLOAD = 64 * 1024;
/** UTF-16 units of text messages sent in one recording, of all its sockets. */
export const MAX_TEXT = 16 * 1024 * 1024;
/** Sockets recorded at once; the messages of more are only counted. */
export const MAX_SOCKETS = 2000;
/** Sockets followed at all, recorded or counted; past this a socket's messages are lost uncounted. */
export const MAX_FOLLOWED = 20000;

/** stepcast's own event, never Chrome's: one of that name from Chrome is dropped. */
export const FRAMES_OMITTED = 'Network.webSocketFramesOmitted';

const FRAMES = new Set(['Network.webSocketFrameSent', 'Network.webSocketFrameReceived']);

/** Bytes of `text` in UTF-8. */
export function utf8Length(text) {
  let bytes = 0;
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code < 0x80) bytes += 1;
    else if (code < 0x800) bytes += 2;
    else if (code >= 0xd800 && code < 0xdc00 && i + 1 < text.length) {
      // A surrogate pair is one character of four bytes.
      bytes += 4;
      i++;
    } else bytes += 3;
  }
  return bytes;
}

/** Bytes of the data `base64` encodes. */
function base64Length(base64) {
  const padding = base64.endsWith('==') ? 2 : base64.endsWith('=') ? 1 : 0;
  return Math.max(0, Math.floor(base64.length / 4) * 3 - padding);
}

export class WebSocketFrames {
  constructor() {
    /** By request ID: {frames, omitted, omittedBytes, pastText, pastSockets, counted}. */
    this.sockets = new Map();
    this.text = 0;
    /** Sockets in `sockets` whose messages are recorded, not only counted. */
    this.recorded = 0;
  }

  /**
   * The events to send for a WebSocket event of the debugger's, as
   * [method, params] pairs: the event itself (a frame perhaps trimmed), or
   * nothing when it is left out; a close is preceded by the count of what
   * was left out of its socket.
   */
  take(method, params) {
    if (method === FRAMES_OMITTED) return [];
    const id = params?.requestId;
    if (FRAMES.has(method)) return this.frame(method, params, id);
    if (method === 'Network.webSocketClosed') {
      const out = this.omitted(id);
      if (this.sockets.get(id)?.counted === false) this.recorded -= 1;
      this.sockets.delete(id);
      out.push([method, params]);
      return out;
    }
    return [[method, params]];
  }

  frame(method, params, id) {
    let socket = this.sockets.get(id);
    if (!socket) {
      if (typeof id !== 'string' || this.sockets.size >= MAX_FOLLOWED) return [];
      // Past MAX_SOCKETS recorded at once, a socket's messages are only counted.
      socket = { frames: 0, omitted: 0, omittedBytes: 0, pastText: 0, pastSockets: 0, counted: this.recorded >= MAX_SOCKETS };
      if (!socket.counted) this.recorded += 1;
      this.sockets.set(id, socket);
    }
    const frame = params?.response ?? {};
    const payload = typeof frame.payloadData === 'string' ? frame.payloadData : '';
    const text = frame.opcode === 1;
    const pastText = text && this.text >= MAX_TEXT;
    if (socket.counted || socket.frames >= MAX_FRAMES || pastText) {
      socket.omitted += 1;
      if (socket.counted) socket.pastSockets += 1;
      else if (socket.frames < MAX_FRAMES && pastText) socket.pastText += 1;
      // About: UTF-16 units for text, which is cheap to know.
      socket.omittedBytes += text ? payload.length : base64Length(payload);
      return [];
    }
    socket.frames += 1;
    if (!text) {
      return [[method, { ...params, response: { ...frame, payloadData: '', payloadLength: base64Length(payload) } }]];
    }
    const room = Math.min(MAX_PAYLOAD, MAX_TEXT - this.text);
    if (payload.length <= room) {
      this.text += payload.length;
      return [[method, params]];
    }
    // Not inside a surrogate pair.
    let end = room;
    const code = payload.charCodeAt(end - 1);
    if (code >= 0xd800 && code < 0xdc00) end -= 1;
    this.text += end;
    const cut = { ...frame, payloadData: payload.slice(0, end), payloadLength: utf8Length(payload), stepcastCut: true };
    return [[method, { ...params, response: cut }]];
  }

  /** The count of what was left out of socket `id`, as an event to send, if anything was. */
  omitted(id) {
    const socket = this.sockets.get(id);
    if (!socket?.omitted) return [];
    return [[FRAMES_OMITTED, { requestId: id, frames: socket.omitted, bytes: socket.omittedBytes, pastText: socket.pastText, pastSockets: socket.pastSockets }]];
  }

  /** The counts of what was left out of the sockets still open, to send as the recording stops. */
  leftOut() {
    return [...this.sockets.keys()].flatMap((id) => this.omitted(id));
  }
}
