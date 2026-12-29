// The page's own logs and events (README, "Custom logs"): messages it posts to
// its own window, which this reads and sends to the service worker
// (src/custom-log.js).
//
// While anything is recorded, Chrome runs this in every new document before
// any of the page's scripts (registered by src/post-listener.js): what the
// page posts as it loads is not lost, and, listeners being called in the order
// they were added, a page listener cannot keep a message from this one with
// stopImmediatePropagation(). Chrome runs it in the tabs that are not recorded
// too, where it keeps what it hears, unread, only until the worker has said
// so. In a tab already open when its recording starts, it is injected with the
// step listener, and hears after the page's earlier listeners.
//
// postMessage copies what is posted as it posts it, whether or not anything
// listens, and the copy is read here about a second later: the page's code
// runs the same, and posting takes as long, while the tab is recorded as while
// it is not. (A page's CustomEvent will not do: reading its detail from this
// world runs the page's getters.)
//
// Why a second: a ReadableStream or TransformStream transferred with a message
// can be received only once, by whoever reads the message first. Which
// messages carry one cannot be told without reading them, so the page's
// listeners get that long to read theirs.
//
// A classic script in the extension's isolated world. content/steps.js arms
// and disarms it with its own listeners.
(() => {
  // A page's element with that id is no copy of this script.
  const previous = typeof globalThis.__stepcastPosts?.arm === 'function' ? globalThis.__stepcastPosts : null;
  if (previous?.live()) return;
  previous?.disarm();

  const runtime = chrome.runtime;
  const live = () => Boolean(runtime?.id);
  // PROTOCOL in src/messages.js, which this classic script cannot import.
  const PROTOCOL = 11;

  /** Entries sent from one document while armed: the worker keeps 1,000, and says when there were more. */
  const MAX_CUSTOM = 1001;
  /**
   * A longer message or name, or data, is left out whole: nothing is cut
   * before the host has redacted it (the report shows 500 characters).
   */
  const MAX_CUSTOM_TEXT = 16000;
  const MAX_CUSTOM_DATA = 3000;
  /** How long after a message is heard it is read (see above). */
  const READ_AFTER_MS = 1000;
  /** Messages kept unread at most: past it, a recorded tab reads the oldest at once. */
  const MAX_UNREAD = 5000;

  /** 'asking' until the worker says whether the tab is recorded, then 'on' or 'off'. */
  let state = 'asking';
  let sent = 0;
  /** Messages heard and not read yet, with when each was heard. */
  let heard = [];
  /** Sends not answered yet (see content/steps.js). */
  const unanswered = new Set();

  /**
   * Half of a surrogate pair on its own, as JSON.stringify writes it, in a
   * key or a value: the host cannot read it, and so could not redact by key.
   */
  const LONE_SURROGATE = /(?<!\\)((?:\\\\)*)\\ud[89a-f][0-9a-f]{2}/g;

  /** The text of a string or a String object, else undefined. */
  const stringOf = (value) => (Object.prototype.toString.call(value) === '[object String]' ? String(value) : undefined);

  /**
   * A string as it is, as console.log takes it: written as JSON it would be a
   * string inside a string, where the host does not look for secrets' keys.
   * Anything else as JSON.
   */
  function customData(data) {
    try {
      const text = stringOf(data)?.toWellFormed() ?? JSON.stringify(data)?.replace(LONE_SURROGATE, '$1\\ufffd');
      if (text === undefined) return null;
      return text.length > MAX_CUSTOM_DATA ? `[data over ${MAX_CUSTOM_DATA} characters left out]` : text;
    } catch {
      return '[data that could not be read]';
    }
  }

  /** Sends `message`; answers with what the worker says of the tab, or nothing. */
  function post(message) {
    try {
      const sending = runtime.sendMessage({ ...message, protocol: PROTOCOL }).then(
        (reply) => reply,
        () => undefined,
      );
      unanswered.add(sending);
      sending.finally(() => unanswered.delete(sending));
      return sending;
    } catch {
      // The extension was reloaded; this copy can never send again.
      stop();
      return Promise.resolve(undefined);
    }
  }

  function read(event, t) {
    if (sent >= MAX_CUSTOM) return;
    const message = event.data;
    const custom = message?.stepcast;
    if (custom !== 'log' && custom !== 'event') return;
    const given = custom === 'event' ? message.name : message.message;
    let text = stringOf(given)?.toWellFormed() ?? (given === undefined || given === null ? '' : '[message is not a string]');
    if (text.length > MAX_CUSTOM_TEXT) text = `[message over ${MAX_CUSTOM_TEXT} characters left out]`;
    const data = customData(message.data);
    // An event needs a name; a log needs something to show.
    if (!text && (custom === 'event' || data === null)) return;
    sent += 1;
    post({ stepcast: 'custom', custom, text, data, t }).then((reply) => {
      if (reply?.recording === false) stop();
    });
  }

  /**
   * When `entry`'s second is up, reads it and all heard before it that still
   * wait. Timers set a millisecond apart can fire out of order, so none of
   * them waits for its entry's turn.
   */
  function readLater(entry) {
    const wait = Math.min(READ_AFTER_MS, Math.max(0, entry[1] + READ_AFTER_MS - Date.now()));
    setTimeout(() => {
      if (state !== 'on') return;
      // Gone already when a later timer read it.
      for (const due of heard.splice(0, heard.indexOf(entry) + 1)) read(...due);
    }, wait);
  }

  /** Reads all that waits, without waiting: the page is being left, or the recording ends. */
  function readHeard() {
    if (state !== 'on') return;
    const waiting = heard;
    heard = [];
    for (const [event, t] of waiting) read(event, t);
  }

  function onMessage(event) {
    // Only what the browser delivered from this window's own postMessage: the
    // data of a MessageEvent the page made up is the page's own object, and
    // reading it would run its getters.
    if (state === 'off' || !event.isTrusted || event.source !== window) return;
    if (sent >= MAX_CUSTOM || !live()) return;
    if (heard.length >= MAX_UNREAD) {
      if (state !== 'on') return;
      read(...heard.shift());
    }
    // Read later, never here: reading copies the data, and a listener of the
    // page's that comes after this one would hear it that much later.
    const entry = [event, Date.now()];
    heard.push(entry);
    if (state === 'on') readLater(entry);
  }

  function stop() {
    state = 'off';
    heard = [];
    sent = 0;
  }

  function arm() {
    if (state === 'on') return;
    state = 'on';
    heard.forEach(readLater);
  }

  /** Sends what was heard, then stops reading. What is not answered yet, to wait for, or null. */
  function disarm() {
    if (live()) readHeard();
    stop();
    return unanswered.size > 0 ? Promise.all(unanswered) : null;
  }

  /** Asks the worker whether this tab is recorded; what was heard meanwhile is read if so. */
  let asked = 0;

  function ask() {
    state = 'asking';
    const mine = (asked += 1);
    post({ stepcast: 'posts' }).then((reply) => {
      // content/steps.js may have armed or disarmed it meanwhile, or it asked again.
      if (state !== 'asking' || mine !== asked) return;
      if (reply?.recording === true) arm();
      else stop();
    });
  }

  window.addEventListener('message', onMessage, true);
  // Posted just before the page is left: the task that would read it may never run.
  window.addEventListener('pagehide', () => live() && readHeard(), true);
  // Back from the back/forward cache: the recording may have started or ended since.
  window.addEventListener('pageshow', (event) => event.persisted && live() && ask(), true);
  globalThis.__stepcastPosts = { live, arm, disarm };
  // A prerendered page is no tab's until it is shown.
  if (document.prerendering) document.addEventListener('prerenderingchange', ask, { once: true });
  else ask();
})();
