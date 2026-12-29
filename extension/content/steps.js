// Injected into every frame of the recorded tab. Reports clicks, inputs and
// submits as steps, with what the page says about the element (role,
// accessible name, test id), so a step reads as "Clicked button “Create
// project”". Values typed into fields that look secret, or into anything the
// app marked `data-stepcast-mask`, are never sent, and an element in a marked
// one is not named; the host redacts the rest again before anything is stored.
// Whether a field is secret is decided by content/fields.js, injected first,
// which content/replay.js asks too: the replay masks what a step redacts.
//
// An input step is timed at its first keystroke, though it is sent only once
// the typing is done (the field's change event, or a pause in an editor):
// typing that searched as it went is listed before the pages it opened.
//
// A classic script, run with chrome.scripting.executeScript in the
// extension's isolated world. The listeners are armed only while the tab is
// recorded: src/recorder.js calls globalThis.__stepcastDisarm() in every
// frame when the recording ends, so nothing leaves the page afterwards and a
// click no longer wakes the service worker. Running the script again in a
// document re-arms the copy already there, unless that copy belongs to an
// extension that was since reloaded and can no longer send anything; it is
// then disarmed and replaced. A stale copy also disarms itself at its next
// event, and so does a copy whose step the service worker answers with
// `recording: false` (a disarm that never reached it), or one in a page
// restored from the back/forward cache that is not armed again.
//
// In the top document it also reports each change of the tab's page as a
// `page` message, which src/navigation.js makes a step of, or not: the
// document itself once it arrives (when its navigation began, and how: a
// new page, a reload, back or forward, or back from the back/forward
// cache), and each change of the address within it (history.pushState and
// replaceState, a new #hash, back and forward in a single-page app), from
// the Navigation API's currententrychange, with the keys and indexes of the
// history entries, which tell back from forward. A document that replaced
// the one before it (location.replace(): a script sending the page on) says
// so, as its `how` is then 'replace'. A change within the document made
// while typing is not reported yet (search as you type) says so with
// `typing`: the typing is the step, reported once it is done. Only the
// browser's own events count: a page script cannot make up a page change,
// nor stop the listener with a made-up pagehide and pageshow.
//
// Fields inside open shadow roots (web components) are recorded too: change
// and submit do not leave a shadow root, so the root gets its own listeners
// the first time focus or a click goes into it. Closed shadow roots cannot be
// reached from outside; steps inside them are recorded as a click on their
// host element at best.
(() => {
  // A page's element with that id is no copy of this script (named access
  // on window reaches into the isolated world's globals too).
  const previous = typeof globalThis.__stepcast?.live === 'function' ? globalThis.__stepcast : null;
  if (previous?.live()) {
    previous.arm();
    return;
  }
  previous?.disarm();

  // Kept from when this copy ran: after a reload of the extension this
  // copy's runtime has no id, even if a new copy sees a working one.
  const runtime = chrome.runtime;
  const live = () => Boolean(runtime?.id);
  // PROTOCOL in src/messages.js, which this classic script cannot import:
  // sent with each message, so a service worker older than this file is
  // found out. test/protocol.test.js keeps the copies equal.
  const PROTOCOL = 9;

  // What an element is called and whether its value is secret, shared with
  // content/replay.js so the steps and the replay mask the same fields.
  // Without it (a stale or partial injection), steps are still recorded,
  // with every value [redacted] and no element named by its text.
  const FAIL_CLOSED = {
    ACTIONABLE: 'a[href],button,input,select,textarea,summary,label,[onclick],[role=button],[role=link]',
    attr: (el, name) => el.getAttribute?.(name) ?? '',
    clip: (text, max = 80) => (typeof text === 'string' ? text : '').replace(/\s+/g, ' ').trim().slice(0, max),
    inputType: (el) => (['INPUT', 'TEXTAREA', 'SELECT', 'BUTTON'].includes(el.tagName) && typeof el.type === 'string' ? el.type.toLowerCase() : ''),
    accessibleName: () => '',
    editingHost(el) {
      if (!el?.isContentEditable) return null;
      let host = el;
      while (host.parentElement?.isContentEditable) host = host.parentElement;
      return host;
    },
    isMasked: () => true,
    touchesMask: () => true,
    isSecretEditor: () => true,
    isSecretField: () => true,
    isSecretValue: () => true,
    markSecret: () => {},
    noteSecretFields: () => {},
    noteRemoved: () => {},
    noteAdded: () => {},
  };
  const fields = globalThis.__stepcastFields ?? FAIL_CLOSED;
  const { attr, clip, inputType, accessibleName, editingHost, isMasked, touchesMask, isSecretEditor } = fields;

  const MAX_VALUE = 200;
  const REDACTED = '[redacted]';
  // A rich editor (contenteditable) fires no change event, so what was typed
  // is reported when the person leaves it, sends it (a chat box cleared after
  // Enter), acts elsewhere, leaves the page, or pauses this long.
  const EDIT_PAUSE_MS = 1500;
  // How long a disarm waits for the worker to answer what was sent before it.
  const FLUSH_WAIT_MS = 1000;

  const TEXT_INPUT =
    'input:not([type]),input[type=text],input[type=email],input[type=password],input[type=search],' +
    'input[type=tel],input[type=url],input[type=number],textarea';
  const { ACTIONABLE } = fields;
  // Clicking into these is not a step; typing into them is.
  const TEXT_ROLE = '[role=textbox],[role=searchbox]';

  function implicitRole(el) {
    if (el.isContentEditable) return 'textbox';
    const tag = el.tagName.toLowerCase();
    if (tag === 'a' && el.hasAttribute('href')) return 'link';
    if (tag === 'button' || tag === 'summary') return 'button';
    if (tag === 'select') return 'combobox';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'form') return 'form';
    if (/^h[1-6]$/.test(tag)) return 'heading';
    if (tag === 'input') {
      const type = inputType(el) || 'text';
      if (['button', 'submit', 'reset', 'image'].includes(type)) return 'button';
      if (type === 'checkbox' || type === 'radio') return type;
      return 'textbox';
    }
    return '';
  }

  function describe(el) {
    return {
      tag: el.tagName.toLowerCase(),
      role: attr(el, 'role') || implicitRole(el),
      name: accessibleName(el),
      testid: attr(el, 'data-testid') || attr(el, 'data-test'),
      id: attr(el, 'id'),
      inputType: inputType(el),
      placeholder: isMasked(el) ? '' : attr(el, 'placeholder'),
    };
  }

  /** The value to report for a changed field, or undefined for none. */
  function changedValue(el) {
    // The path of a picked file names local folders; the count is enough
    // (the replay masks the path).
    if (inputType(el) === 'file') return `${el.files?.length ?? 0} file(s)`;
    // A select holding an option the app marked is secret too.
    if (fields.isSecretValue(el)) return REDACTED;
    if (el.tagName === 'SELECT') {
      return clip([...el.selectedOptions].map((option) => option.label).join(', '), MAX_VALUE);
    }
    if (typeof el.value === 'string') return clip(el.value, MAX_VALUE);
    return undefined;
  }

  /** The element an event happened on, looking inside open shadow roots. */
  function eventElement(event) {
    const [first] = event.composedPath();
    return first instanceof Element ? first : null;
  }

  /** Counts arm() calls: an answer or a page restore that comes after one does not disarm. */
  let arms = 0;

  // Only the tab's own page changes are steps; a frame's are not.
  const isTop = window === window.top;

  /**
   * How this document arrived and when its navigation began, from its
   * navigation timing; a page restored from the back/forward cache arrived
   * again when it was shown. One that was prerendered arrived when it was
   * shown too.
   */
  const NAVIGATION_TYPES = { navigate: 'navigate', reload: 'reload', back_forward: 'back_forward', prerender: 'navigate' };
  let arrival = (() => {
    const timing = globalThis.performance;
    const entry = timing?.getEntriesByType?.('navigation')?.[0];
    const activated = Number.isFinite(entry?.activationStart) ? entry.activationStart : 0;
    let how = NAVIGATION_TYPES[entry?.type] ?? 'navigate';
    // Chrome 123 and later say how the document was activated: a new one
    // that took the place of the last (location.replace) is a redirect.
    if (how === 'navigate' && globalThis.navigation?.activation?.navigationType === 'replace') how = 'replace';
    return { t: (timing?.timeOrigin ?? NaN) + activated, how };
  })();

  /** The history entry the tab is at, as the Navigation API names it. */
  function entry() {
    const current = globalThis.navigation?.currentEntry;
    return { key: typeof current?.key === 'string' ? current.key : undefined, index: Number.isInteger(current?.index) ? current.index : undefined };
  }

  /** Reports this document's arrival; the service worker tells the page the recording began on. */
  function reportArrival() {
    const { t, how } = arrival;
    if (!isTop || !Number.isFinite(t)) return;
    // After the injection that armed this copy, so the settle watcher
    // injected with it is in the page before a step can watch it.
    setTimeout(() => post({ stepcast: 'page', document: true, t, how, url: location.href, ...entry() }), 0);
  }

  /** A change of the address within this document. */
  function onEntryChange(event) {
    const how = event.navigationType;
    if (!event.isTrusted || typeof how !== 'string') return;
    const from = event.from?.index;
    const report = { stepcast: 'page', document: false, t: Date.now(), how, url: location.href, ...entry(), from: Number.isInteger(from) ? from : undefined };
    if (typingPending()) report.typing = true;
    post(report);
  }

  /**
   * Sends not answered yet. The worker answers each once it has taken it,
   * so a disarm that waits for them knows its last steps have arrived.
   */
  const unanswered = new Set();

  /** Sends a message to the service worker; one that says the tab is not recorded disarms. */
  function post(message) {
    const armsAtSend = arms;
    try {
      const sending = runtime.sendMessage({ ...message, protocol: PROTOCOL }).then(
        (reply) => {
          if (reply?.recording === false && arms === armsAtSend) stop();
        },
        () => {},
      );
      unanswered.add(sending);
      sending.finally(() => unanswered.delete(sending));
    } catch {
      // The extension was reloaded; this copy can never send again.
      disarm();
    }
  }

  /**
   * Whether the page is being left (pagehide): typing reported now is sent
   * with `leaving`, as the next page has replaced this one, or is about to,
   * and a screenshot of the step would show that page (src/recorder.js).
   */
  let leaving = false;

  // A number for each element a step acted on, so the report folds repeats
  // of one only: three "Delete" buttons read the same. The document's random
  // part keeps two frames' first elements apart.
  const documentNumber = (1 + Math.floor(Math.random() * 2 ** 20)) * 2 ** 32;
  const ordinals = new WeakMap();
  let lastOrdinal = 0;

  function ordinalOf(el) {
    if (!ordinals.has(el)) ordinals.set(el, documentNumber + (lastOrdinal += 1));
    return ordinals.get(el);
  }

  function send(kind, el, value, t, url = location.href) {
    const step = { stepcast: 'step', kind, element: { ...describe(el), ordinal: ordinalOf(el) }, url, t, value };
    if (leaving) step.leaving = true;
    post(step);
  }

  // The page's own logs and events (README, "Custom logs"): messages it posts
  // to its own window. postMessage copies what is posted as it posts it,
  // whether or not anything listens, and the copy is read here in a later
  // task: the page's code runs the same, and posting takes as long, while the
  // tab is recorded as while it is not. (A page's CustomEvent will not do:
  // reading its detail from this world runs the page's getters.)
  /** Entries sent from one document while armed: the worker keeps 1,000, and says when there were more. */
  const MAX_CUSTOM = 1001;
  /**
   * A longer message or name, or data, is left out whole: nothing is cut
   * before the host has redacted it (the report shows 500 characters).
   */
  const MAX_CUSTOM_TEXT = 16000;
  const MAX_CUSTOM_DATA = 3000;
  let customSent = 0;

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

  /** Messages heard and not read yet, with when each was heard. */
  let heard = [];

  function onMessage(event) {
    // Only what the browser delivered from this window's own postMessage: the
    // data of a MessageEvent the page made up is the page's own object, and
    // reading it would run its getters.
    if (!event.isTrusted || event.source !== window || customSent >= MAX_CUSTOM) return;
    // Read in a task of its own: reading copies the data, and a listener of
    // the page's that comes after this one would hear it that much later.
    if (heard.push([event, Date.now()]) === 1) setTimeout(readMessages, 0);
  }

  function readMessages() {
    const waiting = heard;
    heard = [];
    for (const [event, t] of waiting) readMessage(event, t);
  }

  function readMessage(event, t) {
    if (customSent >= MAX_CUSTOM) return;
    const message = event.data;
    const custom = message?.stepcast;
    if (custom !== 'log' && custom !== 'event') return;
    const given = custom === 'event' ? message.name : message.message;
    let text = stringOf(given)?.toWellFormed() ?? (given === undefined || given === null ? '' : '[message is not a string]');
    if (text.length > MAX_CUSTOM_TEXT) text = `[message over ${MAX_CUSTOM_TEXT} characters left out]`;
    const data = customData(message.data);
    // An event needs a name; a log needs something to show.
    if (!text && (custom === 'event' || data === null)) return;
    customSent += 1;
    post({ stepcast: 'custom', custom, text, data, t });
  }

  /**
   * The editor being typed in, until it is reported. Its text is read when
   * it is reported, not at every keystroke, and at Enter (`atEnter`), which
   * may send it. Whether it is marked `data-stepcast-mask` is noted as
   * `secret` at each keystroke and at Enter, and as `atEnterSecret` for the
   * text at Enter: by the time the text is sent, the page may have cleared
   * the editor of its marked part or taken it out of the marked element it
   * was in. A message sent with Enter takes its mark with it.
   */
  let edit = null;

  const normalized = (text) => text.replace(/\s+/g, ' ').trim();

  function sendEdit(host, text, t, secret) {
    send('input', host, secret || isSecretEditor(host) ? REDACTED : clip(text, MAX_VALUE), t);
  }

  /**
   * Whether the text at the last Enter was sent: the editor no longer starts
   * with it (a chat box cleared it), rather than going on after it (a new line).
   */
  function sentAtEnter(text) {
    return edit.atEnter !== undefined && !normalized(text).startsWith(edit.atEnter);
  }

  function flushEdit() {
    if (!edit) return;
    const { host, t, timer, secret, atEnterSecret } = edit;
    clearTimeout(timer);
    // textContent, not innerText: it costs no layout.
    const text = host.textContent ?? '';
    if (sentAtEnter(text)) sendEdit(host, edit.atEnter, t, atEnterSecret);
    edit = null;
    if (normalized(text)) sendEdit(host, text, t, secret);
  }

  /**
   * Sends a step, timed `t`: now, or, for typing, its first keystroke.
   * Typing that came first is reported first.
   */
  function report(kind, el, value, t = Date.now(), url = location.href) {
    flushEdit();
    send(kind, el, value, t, url);
  }

  /**
   * When typing into each plain field began, from its first keystroke on:
   * an input step is timed then, not when its change event comes (when the
   * person leaves the field), so it is listed before what the typing did,
   * such as a search that changed the address as it was typed.
   */
  let typingSince = new WeakMap();

  /** When the typing into `el` that is reported now began; the next typing starts afresh. */
  function typingStart(el) {
    const t = typingSince.get(el) ?? Date.now();
    typingSince.delete(el);
    return t;
  }

  function onEdit(host) {
    if (edit && edit.host !== host) flushEdit();
    // The first keystroke after an Enter tells whether the Enter sent the text.
    let carried = Boolean(edit?.secret);
    let sent = false;
    if (edit?.atEnter !== undefined && sentAtEnter(host.textContent ?? '')) {
      sendEdit(host, edit.atEnter, edit.t, edit.atEnterSecret);
      // That message, and its marked part, are gone from the editor.
      carried = false;
      sent = true;
    }
    clearTimeout(edit?.timer);
    const secret = carried || touchesMask(host);
    // The replay masks a marked editor's text from now on too.
    if (isMasked(host)) fields.markSecret(host);
    // Timed at its first keystroke: an edit goes on until it is reported.
    const t = edit && !sent ? edit.t : Date.now();
    edit = { host, t, timer: setTimeout(flushEdit, EDIT_PAUSE_MS), secret };
  }

  // Enter may send what was typed (a chat box), and the page clears the
  // editor before the next event: keep its text from before the page acts.
  function onKeyDown(event) {
    if (!event.isTrusted) return;
    const isField = focused !== null && eventElement(event) === focused.el;
    if (writingKey(event)) lastWritingKey = { el: eventElement(event), act: ++acts };
    // Tab moves focus: the field it goes into was reached by the person.
    if (event.key === 'Tab') {
      lastFocusKey = ++acts;
      const key = event;
      tabKey = key;
      setTimeout(() => {
        if (tabKey === key) tabKey = null;
      }, 0);
    }
    if (isField) {
      focused.keyed = true;
      // The value a key itself wrote (an input mask that cancels the key
      // and writes the value), known once its handlers have run. A mask
      // that writes later (the next frame, the key's release, a timer of
      // its own) is not told from a page's script, and is missed.
      if (writingKey(event)) {
        const field = focused;
        const before = field.el.value;
        setTimeout(() => {
          if (focused === field && field.el.value !== before) field.keyWritten = field.el.value;
        }, 0);
      }
    }
    if (event.key !== 'Enter' || event.shiftKey || event.isComposing) return;
    // Enter in a one-line field may make the page act (a search outside a
    // form, a login a password manager filled): what the field holds is
    // reported first, so the page's change is its. Enter in a text area
    // makes a new line.
    if (isField) {
      if (focused.el.tagName !== 'TEXTAREA') flushField({ entered: true });
      return;
    }
    if (!edit) return;
    if (editingHost(eventElement(event)) !== edit.host) return;
    const text = normalized(edit.host.textContent ?? '');
    if (!text) return;
    edit.atEnter = text;
    edit.secret ||= touchesMask(edit.host);
    edit.atEnterSecret = edit.secret || isSecretEditor(edit.host);
  }

  /**
   * The plain text field that has focus and its value then, for typing that
   * has no change event yet. `typed` once the person typed in it (a trusted
   * beforeinput, then its input: a value a script wrote, even with
   * execCommand, is no typing), and `url` the page's address then; `keyed`
   * once a key was pressed in it, `keyWritten` the value a key press itself
   * left in it (an input mask's) until a value is reported, `filled` once
   * something said it changed (any input or change event: a password
   * manager's fill), and `reported` once its value was reported, until
   * typing in it begins again.
   */
  let focused = null;

  /** Whether a key press writes into a field: a character, or a deletion. */
  function writingKey(event) {
    return typeof event.key === 'string' && (event.key.length === 1 || event.key === 'Backspace' || event.key === 'Delete');
  }

  /**
   * The field a trusted mouse press, release or click is being dispatched
   * to, until that dispatch is over: the cancel button of a search field
   * empties it, with no beforeinput.
   */
  let pointerInto = null;

  /**
   * Counts the person's acts this listener orders: focus going into a
   * field, and presses and clicks of the mouse.
   */
  let acts = 0;
  /** Where the person last pressed or clicked the mouse in this document, and when (in acts). */
  let lastPointer = null;
  /** The element the person's last key that writes went to (any element), and when (in acts), or null. */
  let lastWritingKey = null;
  /** When (in acts) the person last pressed Tab. */
  let lastFocusKey = -1;
  /**
   * The person's Tab key press whose default action (moving focus) may be
   * running now, or null. Focus moved while it is still dispatched (a page's
   * Tab handler calling focus()), after it was cancelled, or once it is over
   * (a timer) is the page's, not the key's. Known limit: a page that sets
   * its own tab order so that a plain Tab lands in its field is not told
   * from a keyboard-only person's password-manager fill.
   */
  let tabKey = null;

  function onPointer(event) {
    if (!event.isTrusted) return;
    const el = eventElement(event);
    if (event.type !== 'mouseup') lastPointer = { el, act: ++acts };
    pointerInto = el;
    setTimeout(() => {
      if (pointerInto === el) pointerInto = null;
    }, 0);
  }

  /** The field or editor the last trusted beforeinput was for: the input that follows it is typing. */
  let typingInto = null;

  /**
   * The field or editor a trusted paste, drop or key press is being
   * dispatched to, until that dispatch is over: a page that inserts the
   * pasted text itself (execCommand('insertText') in its paste handler)
   * makes an input with no beforeinput, but the person did paste it.
   */
  let gestureInto = null;

  function onGesture(event) {
    // A key that writes nothing (Shift, Tab, an arrow) gives nothing to insert.
    if (!event.isTrusted || (event.type === 'keydown' && !writingKey(event))) return;
    const el = eventElement(event);
    const into = editingHost(el) ?? el;
    gestureInto = into;
    // Over once the event's handlers have run.
    setTimeout(() => {
      if (gestureInto === into) gestureInto = null;
    }, 0);
  }

  function onBeforeInput(event) {
    if (!event.isTrusted) return;
    const el = eventElement(event);
    typingInto = editingHost(el) ?? el;
    if (focused?.el === el && focused.reported) {
      // Typing again after a report (a chat box the page cleared): the same
      // text sent twice is two steps.
      focused.value = el.value;
      focused.reported = false;
    }
  }

  function onFocusIn(event) {
    if (!event.isTrusted) return;
    watchShadowRoots(event);
    const el = eventElement(event);
    // Whether it is marked is noted now: the page may take it out of the
    // marked element before its typing is reported.
    focused =
      el && el.matches(TEXT_INPUT) && typeof el.value === 'string'
        ? {
            el,
            value: el.value,
            masked: isMasked(el),
            typed: false,
            url: null,
            keyed: false,
            filled: false,
            reported: false,
            // Reached with Tab, the person's act just before focus came in.
            byKey: lastFocusKey === acts && tabKey !== null && tabKey.eventPhase === 0 && !tabKey.defaultPrevented,
            act: ++acts,
          }
        : null;
    // So the replay masks it as its step will, wherever the page moves it.
    if (focused?.masked) fields.markSecret(el);
    // Classified now, before a show-password button can make it look plain.
    if (el && typeof el.value === 'string') {
      fields.isSecretField(el);
      // Typing that started before, never reported, is not this typing's.
      typingSince.delete(el);
    }
  }

  /**
   * Reports the focused field's typing, which its change event would report
   * later. Only typing, unless:
   * - the person pressed Enter in it (`entered`): then also a value filled
   *   in (a password manager's) or the one their key presses wrote (an
   *   input mask's), as that is what they sent;
   * - the page goes away (`leaving`): then also the value their key presses
   *   wrote, as a page may send a complete masked field on by itself;
   * - its form `form` is submitted (`submitting`): then also the value
   *   their key presses wrote, or one a key being pressed in it writes now
   *   (a code box that submits itself at its last digit), or a fill they
   *   made happen: their activation is live; since focus went into the
   *   field, their mouse, if they used it in this document, last went into
   *   the form, or else they reached the field with Tab; and no key of
   *   theirs since then wrote into another element (a password manager that
   *   fills and submits; not a page that fills the field on a timer after a
   *   click or key elsewhere). A page that puts a button of its own in the
   *   form for the person to click, then fills and submits, is not told
   *   from a password manager.
   * A value a script wrote otherwise stays unreported, whatever key was
   * pressed before (Shift, Tab) and whenever the page writes it.
   */
  function flushField({ entered = false, leaving: away = false, submitting = false, form = null } = {}) {
    if (!focused || focused.el.value === focused.value) return;
    const keyWrote = focused.keyWritten !== undefined && focused.el.value === focused.keyWritten;
    const allowed =
      focused.typed ||
      (entered && (focused.filled || keyWrote)) ||
      (away && keyWrote) ||
      (submitting && (keyWrote || gestureInto === focused.el || (focused.filled && fillMadeByPerson(form))));
    if (!allowed) return;
    const { url } = focused;
    focused.keyWritten = undefined;
    focused.value = focused.el.value;
    focused.flushed = focused.value;
    focused.reported = true;
    focused.typed = false;
    focused.url = null;
    // On the page it was typed on, which a click on a suggestion may have changed since.
    report('input', focused.el, focused.masked ? REDACTED : changedValue(focused.el), typingStart(focused.el), url ?? location.href);
  }

  /** Whether the person made the focused field's fill happen, for a submit of `form` (see flushField). */
  function fillMadeByPerson(form) {
    if (globalThis.navigator?.userActivation?.isActive !== true || gestureInto !== null) return false;
    const after = (act) => act !== undefined && act > focused.act;
    // Since focus came into the field: their mouse, if they used it, went
    // into the form; else they reached the field with Tab.
    const pointer = lastPointer !== null && after(lastPointer.act) ? lastPointer : null;
    const reached = pointer ? form?.contains?.(pointer.el) === true : focused.byKey;
    // And no key of theirs since wrote somewhere else.
    const typedElsewhere = lastWritingKey !== null && after(lastWritingKey.act) && lastWritingKey.el !== focused.el;
    return reached && !typedElsewhere;
  }

  /** Whether the browser's autofill filled `el` in. */
  function autofilled(el) {
    try {
      return el.matches(':autofill');
    } catch {
      // A browser without the selector.
      return false;
    }
  }

  /** Whether there is typing not yet reported, in an editor or a field. */
  function typingPending() {
    return edit !== null || (focused?.typed === true && focused.el.value !== focused.value);
  }

  /** Typing not yet reported, in an editor or a field. */
  function flushTyping({ leaving: away = false } = {}) {
    flushEdit();
    flushField({ leaving: away });
  }

  /** The shadow roots that have their own listeners while armed. */
  let watched = new WeakSet();
  /** Events already handled, as one can reach a shadow root's listener and the document's. */
  let handled = new WeakSet();

  /** Adds listeners for events that do not leave a shadow root to each open root the event passed. */
  function watchShadowRoots(event) {
    for (const node of event.composedPath()) {
      if (!(node instanceof ShadowRoot)) continue;
      // A password field in it shown as text before anything is typed stays masked.
      fields.noteSecretFields(node);
      if (watched.has(node)) continue;
      watched.add(node);
      listen(node, 'change', onChange);
      listen(node, 'submit', onSubmit);
      listen(node, 'load', onLoad);
      watchFields(node);
    }
  }

  /**
   * Watches `root` (the document, or a shadow root) for password fields: one
   * added, one whose type changes from password (a show-password button),
   * and one removed (a button that swaps it for a text field), so the field
   * stays masked in its step and in the replay whatever happens before it is
   * typed into.
   */
  let fieldWatcher = null;
  function watchFields(root) {
    if (typeof MutationObserver !== 'function') return;
    fieldWatcher ??= new MutationObserver((records) => {
      for (const record of records) {
        if (record.type === 'attributes') {
          if (/^password$/i.test(record.oldValue ?? '')) fields.markSecret(record.target);
          continue;
        }
        if (record.removedNodes.length > 0) fields.noteRemoved(record.target, record.removedNodes);
        for (const node of record.addedNodes) {
          if (node.nodeType !== 1) continue;
          fields.noteSecretFields(node);
          // Every field in a node put where a secret field just left.
          fields.noteAdded(record.target, node);
        }
      }
    });
    try {
      fieldWatcher.observe(root, { subtree: true, childList: true, attributes: true, attributeFilter: ['type'], attributeOldValue: true });
    } catch {
      // A root that cannot be watched is classified field by field.
    }
  }

  /** Whether `event` is seen for the first time. */
  function firstSight(event) {
    if (handled.has(event)) return false;
    handled.add(event);
    return true;
  }

  function onClick(event) {
    if (!event.isTrusted) return;
    // A submit that follows the click happens inside the root the click went into.
    watchShadowRoots(event);
    const target = eventElement(event);
    if (!target) return;
    // The path goes through open shadow roots, where closest() stops.
    const el = event.composedPath().find((node) => node instanceof Element && node.matches(ACTIONABLE)) ?? target;
    // A label passes the click on to its control, and that click is the step.
    if (el.tagName === 'LABEL' && el.control) return;
    // Clicking into a text field is not a step; typing into it is.
    if (el.matches(TEXT_INPUT) || el.matches(TEXT_ROLE) || target.isContentEditable || el.isContentEditable) return;
    report('click', el);
  }

  function onChange(event) {
    if (!event.isTrusted || !firstSight(event)) return;
    const el = eventElement(event);
    if (!el) return;
    // Marked when it got focus, even if the page took the mark away since.
    const masked = focused?.el === el && focused.masked;
    // Already reported, at Enter (which fires change in Chrome) or as the
    // page acted: not a second time.
    if (focused?.el === el && focused.flushed === el.value) return;
    // The focused field's change is a step when the person typed or pressed
    // keys in it, or the browser filled it in (autofill presses keys too);
    // not when a script wrote the value (even with execCommand) and the
    // field merely lost focus.
    if (focused?.el === el && !focused.typed && !focused.keyed && !autofilled(el)) return;
    // Reported now; typing after this is new.
    const url = focused?.el === el ? focused.url : null;
    if (focused?.el === el) Object.assign(focused, { value: el.value, typed: false, url: null, reported: true, keyWritten: undefined });
    // A checkbox or radio change is already its click.
    if (['checkbox', 'radio'].includes(inputType(el))) return;
    report('input', el, masked ? REDACTED : changedValue(el), typingStart(el), url ?? location.href);
  }

  function onInput(event) {
    const el = eventElement(event);
    // Anything that says the field changed, trusted or not: a password manager's fill.
    if (focused && el === focused.el) focused.filled = true;
    if (!event.isTrusted) return;
    const host = editingHost(el);
    // Typing comes with a beforeinput; document.execCommand('insertText'),
    // which a script can call, makes a trusted input without one, which is
    // typing only while the person's paste, drop or key press is dispatched
    // to the same field. The cancel button of a search field empties it
    // with neither.
    const into = host ?? el;
    const typing =
      (typingInto !== null && typingInto === into) ||
      (gestureInto !== null && gestureInto === into) ||
      (!host && inputType(el) === 'search' && el.value === '' && pointerInto === el);
    typingInto = null;
    if (!typing) return;
    if (host) {
      onEdit(host);
      return;
    }
    // The first keystroke times the field's step (a checkbox's click is its step).
    if (el && typeof el.value === 'string' && !['checkbox', 'radio'].includes(inputType(el)) && !typingSince.has(el)) {
      typingSince.set(el, Date.now());
    }
    if (focused && el === focused.el) {
      focused.typed = true;
      focused.url ??= location.href;
      // A value typed since the last one reported, however it is reported
      // (a click away, a blur), is a step even if it says the same.
      if (el.value !== focused.flushed) focused.flushed = undefined;
    }
  }

  // Leaving the editor only reports typing that was trusted already, so a
  // script's blur() may end it too.
  function onFocusOut(event) {
    const el = eventElement(event);
    if (edit && editingHost(el) === edit.host) flushEdit();
    // Its change event, if any, came first.
    if (focused?.el === el) focused = null;
    if (el) typingSince.delete(el);
  }

  function onSubmit(event) {
    if (!event.isTrusted || !firstSight(event)) return;
    const el = eventElement(event);
    if (!el) return;
    // What the person put in the form's focused field is sent with it
    // first; a submit can come with no act of theirs (form.requestSubmit()
    // after a script filled the field), which sends no value.
    if (focused && el.contains?.(focused.el)) flushField({ submitting: true, form: el });
    report('submit', el);
  }

  // A frame added after the recording began, maybe from another site, has
  // no listener yet: ask the service worker to inject one.
  function onLoad(event) {
    const tag = event.target?.tagName;
    if (!event.isTrusted || (tag !== 'IFRAME' && tag !== 'FRAME') || !firstSight(event)) return;
    post({ stepcast: 'frame' });
  }

  // The page is going out of sight: what was typed in an editor is not coming back.
  function onVisibilityChange() {
    if (document.visibilityState === 'hidden') flushEdit();
  }

  /** arm() calls when the page last went into the back/forward cache. */
  let armsAtHide = -1;

  function onPageHide(event) {
    if (!event.isTrusted) return;
    // Only the top document leaving takes the page away from the step's
    // screenshot; a frame inside it that navigates does not.
    leaving = window === window.top;
    try {
      flushTyping({ leaving: true });
    } finally {
      leaving = false;
    }
    if (event.persisted) armsAtHide = arms;
  }

  // A page back from the back/forward cache missed any disarm sent while it
  // was away; the recorder injects the listener again if it still records.
  function onPageShow(event) {
    if (!event.isTrusted || !event.persisted) return;
    arrival = { t: Date.now(), how: 'back_forward' };
    if (arms === armsAtHide) stop();
    // Armed again while away: the page is reported now, not at its next arming.
    else reportArrival();
  }

  /** Aborts the listeners while armed. */
  let controller = null;

  function listen(target, type, handler) {
    const listener = (event) => {
      if (!live()) {
        disarm();
        return;
      }
      handler(event);
    };
    target.addEventListener(type, listener, { capture: true, signal: controller.signal });
  }

  function arm() {
    arms += 1;
    // A password field shown as text before anything is typed stays masked;
    // each injection (a new page, a reattach) looks again.
    fields.noteSecretFields(document);
    if (controller) return;
    controller = new AbortController();
    watched = new WeakSet();
    handled = new WeakSet();
    typingSince = new WeakMap();
    watchFields(document);
    listen(document, 'click', onClick);
    listen(document, 'change', onChange);
    listen(document, 'beforeinput', onBeforeInput);
    listen(document, 'input', onInput);
    listen(document, 'keydown', onGesture);
    listen(document, 'pointerdown', onPointer);
    listen(document, 'mousedown', onPointer);
    listen(document, 'mouseup', onPointer);
    listen(document, 'click', onPointer);
    listen(document, 'paste', onGesture);
    listen(document, 'drop', onGesture);
    listen(document, 'keydown', onKeyDown);
    listen(document, 'focusin', onFocusIn);
    listen(document, 'focusout', onFocusOut);
    listen(document, 'submit', onSubmit);
    listen(document, 'load', onLoad);
    listen(document, 'visibilitychange', onVisibilityChange);
    listen(window, 'pagehide', onPageHide);
    listen(window, 'pageshow', onPageShow);
    // Heard at capture, so a page listener that stops the event there cannot keep it from this one.
    customSent = 0;
    listen(window, 'message', onMessage);
    if (isTop && globalThis.navigation) listen(globalThis.navigation, 'currententrychange', onEntryChange);
    reportArrival();
  }

  /** Stops listening, dropping typing not yet reported. */
  function stop() {
    heard = [];
    clearTimeout(edit?.timer);
    edit = null;
    focused = null;
    controller?.abort();
    controller = null;
    fieldWatcher?.disconnect();
    fieldWatcher = null;
  }

  /**
   * Reports typing not yet reported, then stops listening. Resolves once the
   * worker has answered every message sent so far, these last ones too, or
   * after FLUSH_WAIT_MS: src/recorder.js ends the session after that.
   */
  function disarm() {
    if (live() && controller) {
      flushTyping();
      readMessages();
    }
    stop();
    if (unanswered.size === 0) return Promise.resolve();
    return new Promise((resolve) => {
      const timer = setTimeout(resolve, FLUSH_WAIT_MS);
      Promise.all(unanswered).then(() => {
        clearTimeout(timer);
        resolve();
      });
    });
  }

  globalThis.__stepcast = { live, arm, disarm };
  globalThis.__stepcastDisarm = disarm;
  arm();
})();
