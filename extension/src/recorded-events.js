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
export const RECORDED_EVENTS = new Set([
  'Network.requestWillBeSent',
  'Network.responseReceived',
  'Network.loadingFinished',
  'Network.loadingFailed',
  'Network.requestServedFromCache',
  'Network.responseBody',
  'Network.requestWillBeSentExtraInfo',
  'Network.responseReceivedExtraInfo',
  'Runtime.consoleAPICalled',
  'Runtime.exceptionThrown',
  'Log.entryAdded',
  'Page.frameNavigated',
  'Page.navigatedWithinDocument',
  'Page.loadEventFired',
  'Target.notRecorded',
]);
