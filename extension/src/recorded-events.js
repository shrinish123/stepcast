// The DevTools Protocol events the extension forwards to the host. Each one
// must have a redaction rule in src/redact/cdp.rs, or the host drops it;
// tests/extension_contract.rs checks that. Keep one quoted name per line.
export const RECORDED_EVENTS = new Set([
  'Network.requestWillBeSent',
  'Network.responseReceived',
  'Network.loadingFinished',
  'Network.loadingFailed',
  'Runtime.consoleAPICalled',
  'Runtime.exceptionThrown',
  'Log.entryAdded',
  'Page.frameNavigated',
  'Page.navigatedWithinDocument',
  'Page.loadEventFired',
]);
