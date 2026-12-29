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
  const PROTOCOL = 11;

  // What an element is called and whether its value is secret, shared with
  // content/replay.js so the steps and the replay mask the same fields.
  // Without it (a stale or partial injection), steps are still recorded,
  // with every value [redacted] and no element named by its text.
  const FAIL_CLOSED = {
    ACTIONABLE: 'a[href],button,input,select,textarea,summary,label,[onclick],[role=button],[role=link]',
    attr: (el, name) => el.getAttribute?.(name) ?? '',
    clip: (text, max = 80) => (typeof text === 'string' ? text : '').replace(/\s+/g, ' ').trim().slice(0, max),
    inputType: (el) => (['INPUT', 'TEXTAREA', 'SELECT', 'BUTTON'].includes(el.tagName) && typeof el.type === 'string' ? el.type.toLowerCase() : ''),
    stepName: () => '',
    stepContext: () => '',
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
  // The page's own logs and events, heard by content/custom-log.js. (A page's
  // element of that name is no such thing: see __stepcast above.)
  const posts = typeof globalThis.__stepcastPosts?.arm === 'function' ? globalThis.__stepcastPosts : null;
  const { attr, clip, inputType, stepName, stepContext, editingHost, isMasked, touchesMask, isSecretEditor } = fields;

  const MAX_VALUE = 200;
  const REDACTED = '[redacted]';
  // A rich editor (contenteditable) fires no change event, so what was typed
  // is reported when the person leaves it, sends it (a chat box cleared after
  // Enter), acts elsewhere, leaves the page, or pauses this long.
  const EDIT_PAUSE_MS = 1500;
  // How long a click on blank space waits for the page to change: a render
  // that follows a request is its effect too.
  const BLANK_CLICK_MS = 5000;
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

  // A step never says what the recording hides: a password, a code, a card,
  // a token, and an email address, phone number or person's name. A page
  // copies what is typed into captions, attributes and previews, which no
  // rule about where a name comes from can tell from its own words, so such a
  // value is kept here and a step's strings are compared with it. Any other
  // value (a search, a comment) is in its own input step for all to read,
  // and is not looked for. Values are kept as they are typed (and as fields
  // come into the page), for the recording's life: the next page of the tab
  // is given them by the worker. They are never sent to the host.

  /** The shortest value looked for. */
  const MIN_TYPED = 3;
  /** A part of a hidden value this long is it; one with a digit in it, this long; a secret's digits, this long. */
  const LETTER_RUN = 6;
  const MIXED_RUN = 4;
  const SECRET_DIGIT_RUN = 3;
  /** Past values kept at most, and characters of each value. */
  const MAX_PAST_VALUES = 500;
  const MAX_TYPED_LENGTH = 20000;
  /** Values carried to the next page at most. */
  const MAX_CARRIED = 100;
  /** Inputs whose value is not typed text. */
  const NOT_TYPED = new Set([
    'button', 'submit', 'reset', 'checkbox', 'radio', 'hidden', 'image', 'range', 'color', 'file',
    'date', 'time', 'datetime-local', 'month', 'week',
  ]);
  /** Values the host redacts by their shape (src/redact/rules.rs), and ones written as a key with a secret. */
  const SECRET_SHAPE =
    /eyJ[\w-]{5,}\.[\w-]*\.[\w-]{5,}|(^|\W)((sk|pk|rk)[-_](live|test|proj|ant)[-_]|gh[pousr]_|github_pat_|xox[abpers]-|xapp-|glpat-|npm_|hf_|whsec_|AKIA|ASIA|AIza|SG\.)[\w-]{8,}|-----BEGIN |^\s*(bearer|basic|token|bot)\s+\S{8,}|^\s*[A-Z]{5}\d{4}[A-Z]\s*$|\b(password|passwd|pwd|secret|token|api[\s_-]?key|otp|pin)\s*([:=]|\sis\s)\s*\S{3,}/i;
  const EMAIL = /^\s*[^\s@]+@[^\s@]+\.[^\s@]+\s*$/;
  /** Words of a sign-in form's own, which a password often holds too. */
  const UI_WORDS = /\b(password|passcode|log ?in|sign ?(in|up)|show|hide|forgot|reset|remember|continue|account|email|e-mail|username|submit|confirm|change|verify|search|phone|card|google|apple|facebook)\b/g;
  /** A field for a person's name, by its autocomplete, name or id. */
  const NAME_AUTOCOMPLETE = /(^|\s)(name|given-name|additional-name|family-name|nickname)(\s|$)/i;
  const NAME_FIELD = /^(your[-_]?)?((full|first|last|middle|given|family|sur|display)[-_]?)?name$/i;

  /** A card number (13 to 19 digits that pass the Luhn check) or a 12-digit id. */
  function secretNumber(text) {
    if (!/^[\d\s-]+$/.test(text)) return false;
    const digits = text.replace(/\D/g, '');
    if (digits.length === 12) return true;
    if (digits.length < 13 || digits.length > 19) return false;
    let sum = 0;
    for (let i = 0; i < digits.length; i += 1) {
      const digit = Number(digits[digits.length - 1 - i]) * (i % 2 === 0 ? 1 : 2);
      sum += digit > 9 ? digit - 9 : digit;
    }
    return sum % 10 === 0;
  }

  /** Why a value is hidden by what it is, or null. */
  function shapeKind(text) {
    if (SECRET_SHAPE.test(text) || secretNumber(text)) return 'secret';
    if (EMAIL.test(text)) return 'email';
    const digits = text.replace(/\D/g, '').length;
    const phone = /^\s*\+?[\d\s().-]+$/.test(text) && !/^\s*\d{4}-\d\d-\d\d/.test(text) && digits >= 7 && digits <= 15;
    return phone ? 'phone' : null;
  }

  /** Why the field `el` hides what is typed in it, or null when its values say. */
  function fieldKind(el) {
    if (inputType(el) === 'password' || attr(el, 'maxlength') === '1' || fields.isSecretField(el)) return 'secret';
    const autocomplete = attr(el, 'autocomplete');
    if (inputType(el) === 'email' || /\bemail\b/i.test(autocomplete)) return 'email';
    if (inputType(el) === 'tel' || /\btel\b/i.test(autocomplete)) return 'phone';
    if (NAME_AUTOCOMPLETE.test(autocomplete) || NAME_FIELD.test(attr(el, 'name')) || NAME_FIELD.test(attr(el, 'id'))) return 'name';
    return null;
  }

  /** Text in one case, with its spaces as one each. */
  const flat = (text) => text.normalize('NFKC').toLowerCase().replace(/\s+/g, ' ').trim();
  /** And without the spaces and signs a page may split a secret by. */
  const squash = (text) => flat(text).replace(/[^\p{L}\p{N}]+/gu, '');

  /** The hidden values: what fields hold now, and what no field holds any more. */
  const current = new Set();
  const past = new Map();
  const fieldState = new WeakMap();
  const fieldKinds = new WeakMap();
  /** The boxes of a code typed a character each, which stand for one value. */
  let codeBoxes = [];
  const code = {};

  const compared = (text, kind) => ({ flat: flat(text), squashed: squash(text), kind });

  function keepPast(value) {
    if (!value) return;
    const key = `${value.kind} ${value.flat}`;
    past.delete(key);
    past.set(key, value);
    if (past.size > MAX_PAST_VALUES) past.delete(past.keys().next().value);
  }

  /** Keeps `text` as what `field` holds now; `kindOfField()` says why the field hides it, if it does. */
  function keepValue(field, text, kindOfField) {
    if (typeof text !== 'string') return;
    const raw = text.slice(0, MAX_TYPED_LENGTH);
    let state = fieldState.get(field);
    if (state && current.has(state) && raw === state.raw) return;
    if (!raw && !state) return;
    // Asked once, as it reads the field's labels.
    if (!fieldKinds.has(field)) fieldKinds.set(field, kindOfField());
    const kind = fieldKinds.get(field) ?? shapeKind(raw);
    if (!state) {
      if (!kind || !raw) return;
      state = { el: field === code ? null : new WeakRef(field), raw: '', value: null, deleting: false };
      fieldState.set(field, state);
      // A page that draws its fields anew, over and over, is pruned as it goes.
      if (current.size >= MAX_CARRIED) dropGone();
    }
    // Typing goes on from the last value. What a field held before it was
    // cut back, replaced or cleared is kept too.
    if (!raw.startsWith(state.raw)) {
      const deleting = state.raw.startsWith(raw);
      if (!(deleting && state.deleting)) keepPast(state.value);
      state.deleting = deleting;
    } else state.deleting = false;
    if (!kind) keepPast(state.value);
    state.raw = raw;
    state.value = raw && kind ? compared(raw, kind) : null;
    current.add(state);
  }

  /** Lets go of the fields that left the page, keeping what they held. */
  function dropGone() {
    for (const state of current) {
      const el = state.el?.deref();
      if (state.el && (!el || el.isConnected === false)) {
        keepPast(state.value);
        state.raw = '';
        state.value = null;
        current.delete(state);
      }
    }
  }

  /** Keeps what `el` holds, if it is a field or an editor. */
  function noteValue(el) {
    const host = editingHost(el);
    if (host) {
      keepValue(host, host.textContent ?? '', () => (isSecretEditor(host) ? 'secret' : null));
      return;
    }
    const tag = el?.tagName;
    if (tag !== 'TEXTAREA' && (tag !== 'INPUT' || NOT_TYPED.has(inputType(el)))) return;
    // A password field a button turned into text, or one the page marked since.
    if (fields.secretOnce?.has(el)) fieldKinds.set(el, 'secret');
    keepValue(el, el.value, () => fieldKind(el));
    if (attr(el, 'maxlength') !== '1') return;
    codeBoxes = codeBoxes.filter((box) => box.deref()?.isConnected);
    if (!codeBoxes.some((box) => box.deref() === el)) codeBoxes.push(new WeakRef(el));
    keepValue(code, codeBoxes.map((box) => box.deref().value).join(''), () => 'secret');
  }

  /** The shadow roots searched for fields. */
  let searched = new WeakSet();

  /**
   * Keeps what the fields in `node` hold, and watches the open shadow roots in
   * it: at arming for the whole document, then for what is added to it.
   */
  function noteFields(node) {
    noteValue(node);
    for (const el of node.querySelectorAll?.('input,textarea,[contenteditable]') ?? []) noteValue(el);
    for (const el of [node, ...(node.querySelectorAll?.('*') ?? [])]) {
      const root = el.shadowRoot;
      if (!root || searched.has(root)) continue;
      searched.add(root);
      watchFields(root);
      noteFields(root);
    }
  }

  /**
   * Editors typed in and not read since: an editor's text is read a moment
   * after it, not at every keystroke, and before anything the person does
   * that may clear it (Enter, a press of the mouse, leaving it).
   */
  const unread = new Set();
  const EDITOR_READ_MS = 300;
  let editorRead;

  function noteEditorSoon(host) {
    unread.add(host);
    editorRead ??= setTimeout(noteEditors, EDITOR_READ_MS);
  }

  function noteEditors() {
    clearTimeout(editorRead);
    editorRead = undefined;
    for (const host of unread) noteValue(host);
    unread.clear();
  }

  /** Every value to look for. */
  function hiddenValues() {
    noteEditors();
    // A script may have written the focused field since its last event.
    if (focused) noteValue(focused.el);
    dropGone();
    const values = [...past.values()];
    for (const { value } of current) if (value) values.push(value);
    return values.filter((value) => value.flat.length >= MIN_TYPED);
  }

  /** Tells the worker what the next page of the tab must not say either. */
  function carryHidden() {
    const values = hiddenValues().slice(-MAX_CARRIED);
    if (values.length > 0) post({ stepcast: 'typed', values: values.map(({ kind, flat: value }) => [kind, value]) });
  }

  /** Takes what the worker carried from the pages before. */
  function takeCarried(values) {
    if (!Array.isArray(values)) return;
    for (const [kind, value] of values) if (typeof value === 'string') keepPast(compared(value, kind));
  }

  const isWord = (character) => /[\p{L}\p{N}]/u.test(character ?? '');

  /** Whether `text` holds `word` with no letter or digit against it. */
  function holdsWord(text, word) {
    for (let at = text.indexOf(word); at !== -1; at = text.indexOf(word, at + 1)) {
      if (!isWord(text[at - 1]) && !isWord(text[at + word.length])) return true;
    }
    return false;
  }

  /** Whether `text` holds `value`, or enough of it, however the page split or restyled it. */
  function repeats(text, value) {
    // A name is looked for by each of its words.
    if (value.kind === 'name') {
      return holdsWord(text, value.flat) || value.flat.split(' ').some((word) => word.length >= MIN_TYPED && holdsWord(text, word));
    }
    if (value.kind === 'email') {
      const local = value.flat.split('@')[0];
      if (local.length >= MIN_TYPED && holdsWord(text, local)) return true;
    }
    // A sign-in form's own words are not the password that holds them.
    const segments = text.replace(UI_WORDS, '|').split('|').map(squash);
    const uiOnly = !squash(value.flat.replace(UI_WORDS, ''));
    const whole = !uiOnly && (text.includes(value.flat) || (value.squashed.length >= MIN_TYPED && squash(text).includes(value.squashed)));
    if (whole) return true;
    for (const part of segments) {
      for (let at = 0; at + SECRET_DIGIT_RUN <= part.length; at += 1) {
        const long = part.slice(at, at + LETTER_RUN);
        if (long.length === LETTER_RUN && value.squashed.includes(long)) return true;
        const mixed = part.slice(at, at + MIXED_RUN);
        if (mixed.length === MIXED_RUN && /\d/.test(mixed) && value.squashed.includes(mixed)) return true;
        const digits = part.slice(at, at + SECRET_DIGIT_RUN);
        if (value.kind === 'secret' && /^\d+$/.test(digits) && value.squashed.includes(digits)) return true;
      }
    }
    // Cut short, by the name's length or by the page.
    if (!/(…|\.\.\.)$/.test(text)) return false;
    const stem = squash(text);
    for (let at = 0; at + MIXED_RUN <= stem.length; at += 1) {
      if (value.squashed.startsWith(stem.slice(at))) return true;
    }
    return false;
  }

  /** `said`, or '' for each of its strings that holds a hidden value: never part of one. */
  function withoutHidden(said) {
    const out = { ...said };
    let values = null;
    for (const [key, text] of Object.entries(said)) {
      if (!text) continue;
      values ??= hiddenValues();
      // An id or test id is told by the whole of a value: parts of words are common in them.
      const held =
        key === 'testid' || key === 'id'
          ? (value) => value.squashed.length >= MIN_TYPED && squash(text).includes(value.squashed)
          : (value) => repeats(flat(text), value);
      if (values.some(held)) out[key] = '';
    }
    return out;
  }

  /**
   * What each field was called when the person got to it, before anything was
   * typed: its input step says that, whatever the page has copied since.
   */
  let calledAtFocus = new WeakMap();

  const isFieldElement = (el) => ['INPUT', 'TEXTAREA', 'SELECT'].includes(el.tagName);

  function noteName(field) {
    if (!field || calledAtFocus.has(field)) return;
    const { name, context, placeholder } = describe(field);
    calledAtFocus.set(field, { name, context, placeholder });
  }

  /** The test id attribute the page used, and its value: the step's selector names the one it has. */
  function testId(el) {
    for (const name of ['data-testid', 'data-test']) {
      const value = attr(el, name);
      if (value) return { testid: value, testidAttr: name };
    }
    return { testid: '', testidAttr: '' };
  }

  function describe(el) {
    // An element in an area the app marked gives none of its attributes
    // away: an id or test id may hold what the mark hides (an email).
    const masked = isMasked(el);
    const id = masked ? { testid: '', testidAttr: '' } : testId(el);
    let said = withoutHidden({ name: stepName(el), testid: id.testid, id: masked ? '' : attr(el, 'id'), placeholder: masked ? '' : attr(el, 'placeholder') });
    said = { ...said, ...withoutHidden({ context: said.name ? '' : stepContext(el) }) };
    return {
      tag: el.tagName.toLowerCase(),
      role: attr(el, 'role') || implicitRole(el),
      name: said.name,
      context: said.context,
      testid: said.testid,
      testidAttr: said.testid ? id.testidAttr : '',
      id: said.id,
      inputType: inputType(el),
      placeholder: said.placeholder,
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
    if (held) {
      // What a label's click made the page do is listed after it. A blank
      // click is settled by what comes next instead: it may wait seconds.
      if (held.control) {
        held.after.push(message);
        return;
      }
      flushHeld();
    }
    const armsAtSend = arms;
    try {
      const sending = runtime.sendMessage({ ...message, protocol: PROTOCOL }).then(
        (reply) => {
          takeCarried(reply?.typed);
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

  function stepOf(kind, el, value, t, url = location.href) {
    const element = { ...describe(el), ...(kind === 'input' ? calledAtFocus.get(el) : undefined), ordinal: ordinalOf(el) };
    return { stepcast: 'step', kind, element, url, t, value };
  }

  function send(kind, el, value, t, url) {
    post(marked(stepOf(kind, el, value, t, url)));
  }

  /** `step`, saying so if its page is being left. */
  function marked(step) {
    if (leaving) step.leaving = true;
    return step;
  }

  /**
   * A click held while the page's handlers run, as it may be no step:
   * - on a label, which passes the click on to its control, and that click
   *   is the step. A page that cancels it (a filter drawn as a label around
   *   a checkbox) does not get one, and then the label's click is the step,
   *   told as its control's.
   * - on blank space (html or body), a step only if the page changed with it.
   * What the page sends meanwhile (a submit its handler made, its address)
   * waits, to be listed after the click.
   */
  let held = null;

  function hold(el, wanted = () => true, { control = null, done = () => {}, wait = 0 } = {}) {
    flushEdit();
    // Described now, before the page redraws it.
    const step = stepOf('click', el, undefined, Date.now());
    held = { step, wanted, control, done, after: [], timer: setTimeout(flushHeld, wait) };
  }

  function holdBlankClick(el) {
    let changed = false;
    const url = location.href;
    const watcher =
      typeof MutationObserver === 'function'
        ? new MutationObserver(() => {
            changed = true;
            flushHeld();
          })
        : null;
    watcher?.observe(document.documentElement, { subtree: true, childList: true, attributes: true, characterData: true });
    const wanted = () => changed || location.href !== url || (watcher?.takeRecords().length ?? 0) > 0;
    hold(el, wanted, { done: () => watcher?.disconnect(), wait: BLANK_CLICK_MS });
  }

  /** Forgets the held click and hands back what waited for it. */
  function release() {
    if (!held) return [];
    const { timer, done, after } = held;
    clearTimeout(timer);
    done();
    held = null;
    return after;
  }

  /** The end of the wait for the held click: sends it, if it is a step, then what waited. */
  function flushHeld() {
    if (!held) return;
    const { step, wanted } = held;
    const send = wanted();
    const after = release();
    if (send) post(marked(step));
    after.forEach(post);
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
    if (event.key === 'Enter') noteEditors();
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
   * (a timer) is the page's, not the key's; so is focus that comes with no
   * sourceCapabilities, which Chrome gives to a script's focus() call (a
   * page's own timer or task that runs before this one's, a focus handler
   * that moves focus on). Known limit: a page that rearranges the tab order
   * during the Tab, so that the browser's own move lands in its field, is
   * not told from a keyboard-only person's password-manager fill.
   */
  let tabKey = null;

  function onPointer(event) {
    if (!event.isTrusted) return;
    noteEditors();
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
    // A field focused before the recording began is named now, still untyped.
    noteName(editingHost(el) ?? el);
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
    if (el && (el.isContentEditable || isFieldElement(el))) {
      noteName(editingHost(el) ?? el);
      noteValue(el);
    }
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
            // Reached with Tab, the person's act just before focus came in;
            // and focus the browser moved, not a script's focus() (which
            // Chrome sends with no sourceCapabilities). A browser without
            // them goes by the Tab alone.
            byKey: lastFocusKey === acts && tabKey !== null && tabKey.eventPhase === 0 && !tabKey.defaultPrevented && (!('sourceCapabilities' in event) || event.sourceCapabilities != null),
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
    flushHeld();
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
          noteFields(node);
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
    // A label passes the click on to its control, and that click is the step;
    // the label's own is one only if that never comes (see hold).
    // A click into a text field is none either way.
    if (el.tagName === 'LABEL' && el.control) {
      flushHeld();
      // A disabled control (its own, or its fieldset's) gets no click either.
      if (!el.control.matches(':disabled') && !el.control.matches(TEXT_INPUT)) hold(el.control, undefined, { control: el.control });
      return;
    }
    // The label's control got its click: that is the step.
    if (held?.control && event.composedPath().includes(held.control)) release().forEach(post);
    // Clicking into a text field is not a step; typing into it is.
    if (el.matches(TEXT_INPUT) || el.matches(TEXT_ROLE) || target.isContentEditable || el.isContentEditable) return;
    if (el === document.documentElement || el === document.body) {
      flushHeld();
      holdBlankClick(el);
      return;
    }
    report('click', el);
  }

  function onChange(event) {
    const el = eventElement(event);
    if (el) noteValue(el);
    if (!event.isTrusted || !firstSight(event)) return;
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
    // Whoever wrote it: a password manager's fill is a typed value too.
    // Read before the page's own handlers copy or change it.
    if (editingHost(el)) noteEditorSoon(editingHost(el));
    else noteValue(el);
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
    noteEditors();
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
      carryHidden();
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
    if (controller) {
      noteFields(document);
      return;
    }
    controller = new AbortController();
    watched = new WeakSet();
    handled = new WeakSet();
    typingSince = new WeakMap();
    calledAtFocus = new WeakMap();
    watchFields(document);
    searched = new WeakSet();
    noteFields(document);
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
    posts?.arm();
    if (isTop && globalThis.navigation) listen(globalThis.navigation, 'currententrychange', onEntryChange);
    reportArrival();
  }

  /** Stops listening, dropping typing not yet reported. */
  function stop() {
    clearTimeout(edit?.timer);
    edit = null;
    release();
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
    if (live() && controller) flushTyping();
    // The page's posts stop with the recording, not with stop(): back from the
    // back/forward cache they ask for themselves (content/custom-log.js).
    const posted = posts?.disarm();
    stop();
    const sending = posted ? [...unanswered, posted] : [...unanswered];
    if (sending.length === 0) return Promise.resolve();
    return new Promise((resolve) => {
      const timer = setTimeout(resolve, FLUSH_WAIT_MS);
      Promise.all(sending).then(() => {
        clearTimeout(timer);
        resolve();
      });
    });
  }

  globalThis.__stepcast = { live, arm, disarm };
  globalThis.__stepcastDisarm = disarm;
  arm();
})();
