// Injected into every frame of the recorded tab. Reports clicks, inputs and
// submits as steps, with what the page says about the element (role,
// accessible name, test id), so a step reads as "Clicked button “Create
// project”". Values typed into fields that look secret, or into anything the
// app marked `data-stepcast-mask`, are never sent, and an element in a marked
// one is not named; the host redacts the rest again before anything is stored.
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
// Fields inside open shadow roots (web components) are recorded too: change
// and submit do not leave a shadow root, so the root gets its own listeners
// the first time focus or a click goes into it. Closed shadow roots cannot be
// reached from outside; steps inside them are recorded as a click on their
// host element at best.
(() => {
  const previous = globalThis.__stepcast;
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
  const PROTOCOL = 3;

  const MAX_NAME = 80;
  const MAX_VALUE = 200;
  const REDACTED = '[redacted]';
  /** What an app marks an element with to keep its text out. */
  const MASK = '[data-stepcast-mask]';
  /** Node.DOCUMENT_FRAGMENT_NODE: what a shadow root is. */
  const DOCUMENT_FRAGMENT_NODE = 11;
  // A rich editor (contenteditable) fires no change event, so what was typed
  // is reported when the person leaves it, sends it (a chat box cleared after
  // Enter), acts elsewhere, leaves the page, or pauses this long.
  const EDIT_PAUSE_MS = 1500;
  // An element with more text than this is not named by its text: reading
  // innerText of a large element costs a layout, and it is no name anyway.
  const MAX_OWN_TEXT = 1000;

  // Words in a field's name, id, label or placeholder that mark it as secret.
  // Matched as whole words, so "shipping" does not match "pin".
  const SECRET_WORDS = new Set([
    'password', 'passwd', 'pass', 'pwd', 'passcode', 'passphrase',
    'secret', 'token', 'apikey', 'otp', 'totp', 'mfa', '2fa', 'pin',
    'card', 'cardnumber', 'cardno', 'cardnum', 'creditcard', 'ccnumber', 'ccnum',
    'cvv', 'cvv2', 'cvc', 'cvc2', 'csc', 'cvn', 'iban', 'ssn', 'acct', 'aadhaar', 'aadhar', 'pan',
  ]);
  const SECRET_PHRASES =
    /\bcc[\s_-]?(num|number|no)\b|api[\s_-]?key|one[\s_-]?time|(security|verification|auth|recovery)[\s_-]?code|social[\s_-]?security|access[\s_-]?key|private[\s_-]?key|seed[\s_-]?phrase/i;
  // Pairs of whole words, matched in the hints split into words.
  const SECRET_WORD_PAIRS = /\b(account|routing) (number|num|no)\b|\bsecurity (answer|question)\b/;
  // autocomplete tokens for passwords, one-time codes and card details.
  const SECRET_AUTOCOMPLETE = /\b(current-password|new-password|one-time-code|cc-number|cc-csc|cc-exp(-month|-year)?)\b/;

  const TEXT_INPUT =
    'input:not([type]),input[type=text],input[type=email],input[type=password],input[type=search],' +
    'input[type=tel],input[type=url],input[type=number],textarea';
  const INTERACTIVE_ROLES = [
    'button', 'link', 'checkbox', 'radio', 'switch', 'tab', 'menuitem', 'menuitemcheckbox',
    'menuitemradio', 'option', 'combobox', 'treeitem', 'slider', 'textbox', 'searchbox',
  ];
  const ACTIONABLE = ['a[href]', 'button', 'input', 'select', 'textarea', 'summary', 'label', '[onclick]']
    .concat(INTERACTIVE_ROLES.map((role) => `[role=${role}]`))
    .join(',');
  const FORM_CONTROL = new Set(['INPUT', 'TEXTAREA', 'SELECT', 'BUTTON']);
  // Roles of custom fields: what they show is what was typed or picked.
  const FIELD_ROLES = new Set(['textbox', 'searchbox', 'combobox']);
  const FIELD_ROLE = [...FIELD_ROLES].map((role) => `[role=${role}]`).join(',');
  // Clicking into these is not a step; typing into them is.
  const TEXT_ROLE = '[role=textbox],[role=searchbox]';

  const clip = (text, max = MAX_NAME) => (typeof text === 'string' ? text : '').replace(/\s+/g, ' ').trim().slice(0, max);
  // Attributes, not properties: a form's `id` or `type` property can be one of
  // its controls (a field named "id"), which is not a string.
  const attr = (el, name) => el.getAttribute?.(name) ?? '';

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

  function inputType(el) {
    return FORM_CONTROL.has(el.tagName) && typeof el.type === 'string' ? el.type.toLowerCase() : '';
  }

  function accessibleName(el) {
    // A marked element's names are page text the app keeps out.
    if (isMasked(el)) return '';
    const label = attr(el, 'aria-label');
    if (label) return clip(label);
    const labelledBy = attr(el, 'aria-labelledby');
    if (labelledBy) {
      // The labelling elements share the element's document or shadow root.
      const root = el.getRootNode();
      const text = clip(
        labelledBy
          .split(/\s+/)
          .map((id) => root.getElementById?.(id))
          .map((labelling) => (labelling && !touchesMask(labelling) ? labelling.innerText : ''))
          .join(' '),
      );
      if (text) return text;
    }
    const labels = FORM_CONTROL.has(el.tagName) ? [...(el.labels ?? [])] : [];
    const labelText = clip(labels.map((l) => (touchesMask(l) ? '' : l.innerText)).join(' '));
    if (labelText) return labelText;
    if (el.tagName === 'INPUT' && ['button', 'submit', 'reset'].includes(inputType(el))) return clip(el.value);
    // Own text only for something one acts on, such as a button: innerText of
    // anything else (a form, a page-wide wrapper) can be the whole page, which
    // costs a layout and would carry the page's text out as a name. A field's
    // own text is its value (or, for a select, every option): never its name.
    const ownText = !isField(el) && el.matches(ACTIONABLE) && !isLarge(el) && !holdsMask(el) ? clip(el.innerText) : '';
    return ownText || clip(attr(el, 'placeholder')) || clip(attr(el, 'title')) || clip(attr(el, 'alt')) || clip(attr(el, 'name'));
  }

  /** Whether the element holds what the person typed or picked. */
  function isField(el) {
    return (FORM_CONTROL.has(el.tagName) && el.tagName !== 'BUTTON') || el.isContentEditable || FIELD_ROLES.has(attr(el, 'role'));
  }

  /** Whether the element has too much text to be named by it (textContent costs no layout). */
  function isLarge(el) {
    return (el.textContent?.length ?? 0) > MAX_OWN_TEXT;
  }

  /** The outermost contenteditable element `el` is in, or null. */
  function editingHost(el) {
    if (!el?.isContentEditable) return null;
    let host = el;
    while (host.parentElement?.isContentEditable) host = host.parentElement;
    return host;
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

  function words(text) {
    return text
      .replace(/([a-z])([A-Z])/g, '$1 $2')
      .toLowerCase()
      .split(/[^a-z0-9]+/)
      .filter(Boolean);
  }

  /** One box of a one-time code split into a box per digit. */
  function isCodeBox(el) {
    if (!/^\s*[01]\s*$/.test(attr(el, 'maxlength'))) return false;
    return /^(numeric|decimal)$/i.test(attr(el, 'inputmode').trim()) || ['number', 'tel'].includes(inputType(el));
  }

  /** A field styled to show dots for what is typed, like a password field. */
  function masksText(el) {
    try {
      const security = getComputedStyle(el).getPropertyValue('-webkit-text-security').trim();
      return security !== '' && security !== 'none';
    } catch {
      return false;
    }
  }

  /**
   * Whether the app marked the element, or one it is in, to be kept out
   * (`data-stepcast-mask`), looking out of shadow roots and of frames whose
   * parent this frame can read.
   */
  function isMasked(el) {
    let node = el;
    for (let hops = 0; node; hops += 1) {
      // A chain this long is no page's: count it as marked.
      if (hops === 64) return true;
      if (node.closest?.(MASK)) return true;
      // A shadow root, told by its node type, which works for the parent
      // frame's nodes too (instanceof does not) and which a document's
      // elements cannot stand in for, as they can for its `host`
      // (`<form name="host">`).
      const root = node.getRootNode?.();
      if (root?.nodeType === DOCUMENT_FRAGMENT_NODE) {
        node = root.host ?? null;
        continue;
      }
      try {
        node = node.ownerDocument?.defaultView?.frameElement ?? null;
      } catch {
        // A frame of another origin: its parent cannot be read (Chrome gives
        // null; other engines may throw).
        node = null;
      }
    }
    return false;
  }

  /** Whether a marked element is inside `el` (not looking into shadow roots). */
  function holdsMask(el) {
    return Boolean(el.querySelector?.(MASK));
  }

  /** Whether `el` is marked, is in a marked element, or holds one. */
  function touchesMask(el) {
    return isMasked(el) || holdsMask(el);
  }

  function isSecretField(el) {
    if (inputType(el) === 'password' || isMasked(el)) return true;
    if (SECRET_AUTOCOMPLETE.test(attr(el, 'autocomplete'))) return true;
    if (isCodeBox(el) || masksText(el)) return true;
    const hints = [attr(el, 'name'), attr(el, 'id'), attr(el, 'placeholder'), attr(el, 'aria-label'), accessibleName(el)].join(' ');
    const split = words(hints);
    return SECRET_PHRASES.test(hints) || SECRET_WORD_PAIRS.test(split.join(' ')) || split.some((word) => SECRET_WORDS.has(word));
  }

  /** Whether an editor's text is secret: the editor, or the custom field it is part of, looks secret. */
  function isSecretEditor(host) {
    // Its text is all of it, a marked paragraph inside included.
    if (isSecretField(host) || holdsMask(host)) return true;
    const field = host.parentElement?.closest(FIELD_ROLE);
    return Boolean(field) && isSecretField(field);
  }

  /** The value to report for a changed field, or undefined for none. */
  function changedValue(el) {
    if (isSecretField(el)) return REDACTED;
    const type = inputType(el);
    if (el.tagName === 'SELECT') {
      // An option the app marked is no value to report.
      if (holdsMask(el)) return REDACTED;
      return clip([...el.selectedOptions].map((option) => option.label).join(', '), MAX_VALUE);
    }
    // The path of a picked file names local folders; the count is enough.
    if (type === 'file') return `${el.files?.length ?? 0} file(s)`;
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

  /** Sends a message to the service worker; one that says the tab is not recorded disarms. */
  function post(message) {
    const armsAtSend = arms;
    try {
      runtime.sendMessage({ ...message, protocol: PROTOCOL }).then(
        (reply) => {
          if (reply?.recording === false && arms === armsAtSend) stop();
        },
        () => {},
      );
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

  function send(kind, el, value, t) {
    const step = { stepcast: 'step', kind, element: describe(el), url: location.href, t, value };
    if (leaving) step.leaving = true;
    post(step);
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

  function report(kind, el, value) {
    // Typing that came first is reported first.
    flushEdit();
    send(kind, el, value, Date.now());
  }

  function onEdit(host) {
    if (edit && edit.host !== host) flushEdit();
    // The first keystroke after an Enter tells whether the Enter sent the text.
    let carried = Boolean(edit?.secret);
    if (edit?.atEnter !== undefined && sentAtEnter(host.textContent ?? '')) {
      sendEdit(host, edit.atEnter, edit.t, edit.atEnterSecret);
      // That message, and its marked part, are gone from the editor.
      carried = false;
    }
    clearTimeout(edit?.timer);
    const secret = carried || touchesMask(host);
    edit = { host, t: Date.now(), timer: setTimeout(flushEdit, EDIT_PAUSE_MS), secret };
  }

  // Enter may send what was typed (a chat box), and the page clears the
  // editor before the next event: keep its text from before the page acts.
  function onKeyDown(event) {
    if (!event.isTrusted || event.key !== 'Enter' || event.shiftKey || event.isComposing || !edit) return;
    if (editingHost(eventElement(event)) !== edit.host) return;
    const text = normalized(edit.host.textContent ?? '');
    if (!text) return;
    edit.atEnter = text;
    edit.secret ||= touchesMask(edit.host);
    edit.atEnterSecret = edit.secret || isSecretEditor(edit.host);
  }

  /** The plain text field that has focus and its value then, for typing that has no change event yet. */
  let focused = null;

  function onFocusIn(event) {
    watchShadowRoots(event);
    const el = eventElement(event);
    // Whether it is marked is noted now: the page may take it out of the
    // marked element before its typing is reported.
    focused =
      el && el.matches(TEXT_INPUT) && typeof el.value === 'string' ? { el, value: el.value, masked: isMasked(el) } : null;
  }

  /** Reports the focused field's typing, which its change event would report later. */
  function flushField() {
    if (!focused || focused.el.value === focused.value) return;
    focused.value = focused.el.value;
    report('input', focused.el, focused.masked ? REDACTED : changedValue(focused.el));
  }

  /** Typing not yet reported, in an editor or a field. */
  function flushTyping() {
    flushEdit();
    flushField();
  }

  /** The shadow roots that have their own listeners while armed. */
  let watched = new WeakSet();
  /** Events already handled, as one can reach a shadow root's listener and the document's. */
  let handled = new WeakSet();

  /** Adds listeners for events that do not leave a shadow root to each open root the event passed. */
  function watchShadowRoots(event) {
    for (const node of event.composedPath()) {
      if (!(node instanceof ShadowRoot) || watched.has(node)) continue;
      watched.add(node);
      listen(node, 'change', onChange);
      listen(node, 'submit', onSubmit);
      listen(node, 'load', onLoad);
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
    // Reported now; typing after this is new.
    if (focused?.el === el) focused.value = el.value;
    // A checkbox or radio change is already its click.
    if (['checkbox', 'radio'].includes(inputType(el))) return;
    report('input', el, masked ? REDACTED : changedValue(el));
  }

  function onInput(event) {
    if (!event.isTrusted) return;
    const host = editingHost(eventElement(event));
    if (host) onEdit(host);
  }

  // Leaving the editor only reports typing that was trusted already, so a
  // script's blur() may end it too.
  function onFocusOut(event) {
    const el = eventElement(event);
    if (edit && editingHost(el) === edit.host) flushEdit();
    // Its change event, if any, came first.
    if (focused?.el === el) focused = null;
  }

  function onSubmit(event) {
    if (!event.isTrusted || !firstSight(event)) return;
    const el = eventElement(event);
    if (el) report('submit', el);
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
    // Only the top document leaving takes the page away from the step's
    // screenshot; a frame inside it that navigates does not.
    leaving = window === window.top;
    try {
      flushTyping();
    } finally {
      leaving = false;
    }
    if (event.persisted) armsAtHide = arms;
  }

  // A page back from the back/forward cache missed any disarm sent while it
  // was away; the recorder injects the listener again if it still records.
  function onPageShow(event) {
    if (event.persisted && arms === armsAtHide) stop();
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
    if (controller) return;
    controller = new AbortController();
    watched = new WeakSet();
    handled = new WeakSet();
    listen(document, 'click', onClick);
    listen(document, 'change', onChange);
    listen(document, 'input', onInput);
    listen(document, 'keydown', onKeyDown);
    listen(document, 'focusin', onFocusIn);
    listen(document, 'focusout', onFocusOut);
    listen(document, 'submit', onSubmit);
    listen(document, 'load', onLoad);
    listen(document, 'visibilitychange', onVisibilityChange);
    listen(window, 'pagehide', onPageHide);
    listen(window, 'pageshow', onPageShow);
  }

  /** Stops listening, dropping typing not yet reported. */
  function stop() {
    clearTimeout(edit?.timer);
    edit = null;
    focused = null;
    controller?.abort();
    controller = null;
  }

  /** Reports typing not yet reported, then stops listening. */
  function disarm() {
    if (live() && controller) flushTyping();
    stop();
  }

  globalThis.__stepcast = { live, arm, disarm };
  globalThis.__stepcastDisarm = disarm;
  arm();
})();
