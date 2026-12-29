// The DevTools Protocol events the extension forwards to the host. Each one
// must have a redaction rule in src/redact/cdp.rs, or the host drops it;
// tests/extension_contract.rs checks that. Keep one quoted name per line.
//
// Network.responseBody is not Chrome's: stepcast makes it up from
// Network.getResponseBody's answer (src/response-bodies.js), and the recorder
// drops an event of that name should the debugger ever send one. The two
// ExtraInfo events carry the headers as they went over the wire (Cookie,
// Set-Cookie included), which the others leave out.
//
// Target.notRecorded is stepcast's too: a frame on another site or a worker
// of the tab whose requests and console messages could not be recorded, and
// why (see notRecorded in src/recorder.js). Events of such frames and workers
// that were recorded are the ones above, with a `stepcastTarget` added.
//
// A WebSocket's events go through src/websocket-frames.js, which keeps its
// messages within limits; Network.webSocketFramesOmitted is stepcast's, the
// count of those it left out (one of that name from Chrome is dropped).
// Chrome sends them only to the debugger: a tab recorded without it has its
// sockets' handshakes (chrome.webRequest sees them), not their messages.
export const RECORDED_EVENTS = new Set([
  'Network.requestWillBeSent',
  'Network.responseReceived',
  'Network.loadingFinished',
  'Network.loadingFailed',
  'Network.requestServedFromCache',
  'Network.responseBody',
  'Network.requestWillBeSentExtraInfo',
  'Network.responseReceivedExtraInfo',
  'Network.webSocketCreated',
  'Network.webSocketWillSendHandshakeRequest',
  'Network.webSocketHandshakeResponseReceived',
  'Network.webSocketFrameSent',
  'Network.webSocketFrameReceived',
  'Network.webSocketFrameError',
  'Network.webSocketClosed',
  'Network.webSocketFramesOmitted',
  'Runtime.consoleAPICalled',
  'Runtime.exceptionThrown',
  'Log.entryAdded',
  'Page.frameNavigated',
  'Page.navigatedWithinDocument',
  'Page.loadEventFired',
  'Target.notRecorded',
]);
