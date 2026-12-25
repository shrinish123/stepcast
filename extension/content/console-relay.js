// Sends the console calls and uncaught errors content/page-console.js reports
// from the page's world on to the service worker, while the tab is recorded
// without the debugger, and the response bodies content/page-network.js
// reports (`bodies`, with the console's entries). A classic script in the
// extension's isolated world, injected before those two; see
// src/page-console.js.
//
// Entries are sent in batches, at most every BATCH_MS, so a page that logs in
// a loop costs one message to the service worker per batch, not per call;
// past MAX_BATCH entries, or MAX_BATCH_UNITS of them, in one batch the rest
// are counted and the count is sent.
// Like content/steps.js, a copy whose extension was reloaded, or whose batch
// the service worker answers with `recording: false`, disarms itself.
//
// The page can dispatch the event itself, and so make up entries: they are
// no more than what it could log, and they are redacted like the rest.
(() => {
  const KEY = '__stepcastConsoleRelay';
  const previous = globalThis[KEY];
  if (previous?.live()) {
    previous.arm();
    return;
  }
  previous?.disarm();

  const EVENT = '__stepcast-console';
  /** The event content/page-network.js reports a response body with. */
  const BODY_EVENT = '__stepcast-network';
  /** Longest body entry passed on, in UTF-16 units of its JSON: a body of 1 MiB, escaped. */
  const MAX_BODY_ENTRY = 2 * 1024 * 1024;
  /** Tells content/page-console.js that nothing listens any more, so it stops too. */
  const RELAY_GONE = '__stepcast-console-disarm';
  const BATCH_MS = 250;
  const MAX_BATCH = 200;
  /**
   * Longest entry passed on, in UTF-16 units of its JSON: twenty arguments
   * of 4,000 characters and the previews of one call (PREVIEW_BUDGET in
   * page-console.js) fit.
   */
  const MAX_ENTRY = 192 * 1024;
  /** The entries of one batch, in UTF-16 units of their JSON, at most. */
  const MAX_BATCH_UNITS = 4 * 1024 * 1024;

  const runtime = chrome.runtime;
  const live = () => Boolean(runtime?.id);
  // PROTOCOL in src/messages.js, which this classic script cannot import:
  // sent with each message, so a service worker older than this file is
  // found out. test/protocol.test.js keeps the copies equal.
  const PROTOCOL = 2;

  let armed = false;
  let batch = [];
  let bodies = [];
  let batchUnits = 0;
  let dropped = 0;
  let timer = null;

  function flush() {
    timer = null;
    if (!live()) {
      disarm();
      return;
    }
    const entries = batch;
    const sentBodies = bodies;
    const lost = dropped;
    batch = [];
    bodies = [];
    batchUnits = 0;
    dropped = 0;
    if (entries.length === 0 && sentBodies.length === 0 && lost === 0) return;
    runtime.sendMessage({ stepcast: 'console', entries, bodies: sentBodies, dropped: lost, protocol: PROTOCOL }).then(
      (reply) => {
        if (reply?.recording === false) disarm();
      },
      () => {},
    );
  }

  function onEntry(event) {
    if (!armed || typeof event.detail !== 'string') return;
    if (event.detail.length > MAX_ENTRY || batch.length >= MAX_BATCH || batchUnits + event.detail.length > MAX_BATCH_UNITS) {
      dropped += 1;
    } else {
      try {
        batch.push(JSON.parse(event.detail));
        batchUnits += event.detail.length;
      } catch {
        return;
      }
    }
    timer ??= setTimeout(flush, BATCH_MS);
  }

  /** A response body: past the batch's limits it is left out, with nothing said (the request is still recorded). */
  function onBody(event) {
    if (!armed || typeof event.detail !== 'string') return;
    if (event.detail.length > MAX_BODY_ENTRY || bodies.length >= MAX_BATCH || batchUnits + event.detail.length > MAX_BATCH_UNITS) return;
    try {
      bodies.push(JSON.parse(event.detail));
      batchUnits += event.detail.length;
    } catch {
      return;
    }
    timer ??= setTimeout(flush, BATCH_MS);
  }

  function arm() {
    if (armed) return;
    armed = true;
    window.addEventListener(EVENT, onEntry, true);
    window.addEventListener(BODY_EVENT, onBody, true);
  }

  /**
   * Sends what is waiting, then stops listening, and stops the page script:
   * when the service worker or its extension let the relay go on its own,
   * nothing else would.
   */
  function disarm() {
    if (!armed) return;
    armed = false;
    window.removeEventListener(EVENT, onEntry, true);
    window.removeEventListener(BODY_EVENT, onBody, true);
    window.dispatchEvent(new CustomEvent(RELAY_GONE));
    clearTimeout(timer);
    if (live()) flush();
    else timer = null;
  }

  globalThis[KEY] = { live, arm, disarm };
  arm();
})();
