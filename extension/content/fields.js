// Injected before content/steps.js (into every frame of the recorded tab)
// and before content/replay.js (into its top document): what an element is
// called, and whether what is typed into it is secret. Both scripts decide
// with these same functions, so a value the step list prints is one the
// replay may show, and a field the replay masks is one whose step says
// [redacted]. The host decides again on its own (src/redact/replay.rs keeps
// a copy of the word lists below, which its tests compare with this file).
// src/field-mask.js asks it too, for the fields a screenshot covers.
//
// For a recording made with redaction off, src/recorder.js injects
// content/show-secrets.js just before this: nothing is secret then, and
// nothing marked is masked. Each run of this file says which for every copy
// of it in the document (the copies share `mode`), so a recording with
// redaction on that follows one with it off, in the same document, is
// masked again from its first injection.
//
// A classic script, run with chrome.scripting.executeScript in the
// extension's isolated world. It defines globalThis.__stepcastFields each
// time it runs, so a copy left by an extension that was since reloaded is
// replaced. Nothing here listens or sends.
(() => {
  const MAX_NAME = 80;
  /** How much of a name secret detection reads: past any cut for showing. */
  const SECRET_NAME_MAX = 400;
  /** What an app marks an element with to keep its text out. */
  const MASK = '[data-stepcast-mask]';
  /** Node.DOCUMENT_FRAGMENT_NODE: what a shadow root is. */
  const DOCUMENT_FRAGMENT_NODE = 11;
  // An element with more text than this is not named by its text: reading
  // innerText of a large element costs a layout, and it is no name anyway.
  const MAX_OWN_TEXT = 1000;

  // Words in a field's name, id, label or placeholder that mark it as secret.
  // Matched as whole words, so "shipping" does not match "pin".
  const SECRET_WORDS = new Set([
    'password', 'passwd', 'pass', 'pwd', 'pw', 'pword', 'passcode', 'passphrase', 'passwort', 'kennwort',
    'senha', 'contrasena', 'motdepasse', 'secret', 'token', 'apikey', 'otp', 'totp', 'mfa', '2fa',
    'twofactor', 'pin', 'mnemonic', 'credential', 'credentials', 'card', 'cardnumber', 'cardno', 'cardnum', 'creditcard',
    'ccnumber', 'ccnum', 'cvv', 'cvv2', 'cvc', 'cvc2', 'ccv', 'csc', 'cvn', 'iban',
    'ssn', 'acct', 'aadhaar', 'aadhar', 'pan', 'key', 'keys', 'passkey', 'privkey', 'seed',
    'wallet',
  ]);
  // Parts of a word that mark it secret wherever they are in it (userPassword,
  // authtoken, clientsecret, cardcvc).
  const SECRET_PARTS = ['password', 'passwd', 'token', 'secret', 'cvv', 'cvc', 'creditcard', 'cardnum'];
  // Parts that mark a word secret at its start or its end only (otpcode, totp;
  // not footprint or hotpot).
  const SECRET_EDGES = ['otp'];
  const SECRET_PHRASES =
    /\bcc[\s_-]?(num|number|no)\b|api[\s_-]?key|one[\s_-]?time|(security|verification|verify|auth|recovery|backup|sms|mfa|2fa|otp)[\s_-]?code|two[\s_-]?factor|social[\s_-]?security|access[\s_-]?(key|code)|private[\s_-]?key|licen[cs]e[\s_-]?key|(recovery|seed|secret|backup)[\s_-]?(phrase|words?)/i;
  // Pairs of whole words, matched in the hints split into words.
  const SECRET_WORD_PAIRS = /\b(account|routing) (number|num|no)\b|\bsecurity (answer|question)\b/;
  // autocomplete tokens for passwords, one-time codes and card details.
  const SECRET_AUTOCOMPLETE = /\b(current-password|new-password|one-time-code|cc-number|cc-csc|cc-exp(-month|-year)?)\b/i;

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

  /**
   * Fields and editors found secret once, which stay secret: the page may
   * take an element out of the marked element it was in, or change its
   * type, after what was typed into it was masked somewhere.
   */
  const previous = globalThis.__stepcastFields;
  /**
   * Whether this recording shows secrets (redaction off), shared with the
   * copies of this file that ran before in this document, whose functions
   * the step listener and the replay recorder may still hold.
   */
  const shared = previous?.mode;
  const mode =
    shared && Object.getPrototypeOf(shared) === Object.prototype && typeof shared.showSecrets === 'boolean' ? shared : { showSecrets: false };
  // Only the script injected with this run says so (a page element with
  // that id is no `true`), and only for this run.
  mode.showSecrets = globalThis.__stepcastShowSecrets === true;
  delete globalThis.__stepcastShowSecrets;
  const secretOnce = previous?.secretOnce instanceof WeakSet ? previous.secretOnce : new WeakSet();
  /**
   * The secret fields by their name and their id (`n:name`, `i:id`): a field
   * that takes the place of one that left the page, with its name or id (a
   * show-password button that swaps the field for a text one), is secret too.
   */
  const secretNames = previous?.secretNames instanceof Map ? previous.secretNames : new Map();
  /** The secret fields known lately (weakly), to tell when one leaves the page. */
  const secretFields = Array.isArray(previous?.secretFields) ? previous.secretFields : [];
  /**
   * Where secret fields left the page lately: a field put there within
   * REPLACE_WINDOW_MS (a show-password button that swaps a field that has
   * no name or id) is secret too, as the host finds it.
   */
  const secretPlaces = Array.isArray(previous?.secretPlaces) ? previous.secretPlaces : [];
  const REPLACE_WINDOW_MS = 1000;
  const MAX_KEPT = 64;

  // A name cut short ends at a word, with an ellipsis, never mid-word.
  const clip = (text, max = MAX_NAME) => {
    const flat = (typeof text === 'string' ? text : '').replace(/\s+/g, ' ').trim();
    if (flat.length <= max) return flat;
    const cut = flat.slice(0, max - 1);
    const space = cut.lastIndexOf(' ');
    return `${(space > max / 2 ? cut.slice(0, space) : cut).trimEnd()}…`;
  };
  // Attributes, not properties: a form's `id` or `type` property can be one of
  // its controls (a field named "id"), which is not a string.
  const attr = (el, name) => el.getAttribute?.(name) ?? '';

  function inputType(el) {
    return FORM_CONTROL.has(el.tagName) && typeof el.type === 'string' ? el.type.toLowerCase() : '';
  }

  /**
   * The element's name, cut to `max` with an ellipsis at a word for showing.
   * Secret detection reads it whole (SECRET_NAME_MAX): a cut must never
   * hide a "password" near its end.
   */
  function accessibleName(el, max = MAX_NAME) {
    // A marked element's names are page text the app keeps out.
    if (isMasked(el)) return '';
    const label = attr(el, 'aria-label');
    if (label) return clip(label, max);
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
        max,
      );
      if (text) return text;
    }
    const labels = FORM_CONTROL.has(el.tagName) ? [...(el.labels ?? [])] : [];
    const labelText = clip(labels.map((l) => (touchesMask(l) ? '' : l.innerText)).join(' '), max);
    if (labelText) return labelText;
    if (el.tagName === 'INPUT' && ['button', 'submit', 'reset'].includes(inputType(el))) return clip(el.value, max);
    // Own text only for something one acts on, such as a button: innerText of
    // anything else (a form, a page-wide wrapper) can be the whole page, which
    // costs a layout and would carry the page's text out as a name. A field's
    // own text is its value (or, for a select, every option): never its name.
    const ownText = !isField(el) && el.matches(ACTIONABLE) && !isLarge(el) && !holdsMask(el) ? clip(el.innerText, max) : '';
    return ownText || clip(attr(el, 'placeholder'), max) || clip(attr(el, 'title'), max) || clip(attr(el, 'alt'), max) || clip(attr(el, 'name'), max);
  }

  // What a step calls an element. It goes further than accessibleName, which
  // secret detection reads and so stays as it was: along the accessible name
  // computation (aria-labelledby, aria-label, the field's label, a button
  // input's value, then the content, images' alt and icons' titles with it,
  // then title and placeholder), and for something still unnamed, by what is
  // around it. A field's value is never part of a name.

  /** What a name computed from content never reads into: each shows a value. */
  const HOLDS_VALUE = `textarea,select,[contenteditable]:not([contenteditable=false]),${FIELD_ROLE}`;
  /** Descendants that name an element that shows no text: pictures and icons. */
  const PICTURES = 'img,svg,[aria-label],[title]';
  /** Pictures looked at, and names joined, at most. */
  const MAX_PICTURES = 40;
  const MAX_PICTURE_NAMES = 3;
  const LANDMARKS = [
    ['search', '[role=search],search'],
    ['dialog', 'dialog,[role=dialog],[role=alertdialog]'],
    ['navigation', 'nav,[role=navigation]'],
    ['header', 'header,[role=banner]'],
    ['footer', 'footer,[role=contentinfo]'],
    ['sidebar', 'aside,[role=complementary]'],
    ['main content', 'main,[role=main]'],
  ];
  const ANY_LANDMARK = LANDMARKS.map(([, selector]) => selector).join(',');
  const TOGGLES = new Set(['checkbox', 'radio']);
  const hasWords = (text) => /\p{L}.*\p{L}/u.test(text);

  /** The text under `node`, leaving out every field and editor in it, up to about MAX_OWN_TEXT. */
  function textWithoutFields(node) {
    let text = '';
    for (const child of node.childNodes ?? []) {
      if (child.nodeType === 3) text += child.textContent;
      else if (child.nodeType === 1 && !isField(child) && !/^(script|style)$/i.test(child.tagName)) text += ` ${textWithoutFields(child)} `;
      if (text.length > MAX_OWN_TEXT) break;
    }
    return text;
  }

  /** The text an element shows, without what any field in it holds; '' for a large one. */
  function shownText(el, max) {
    if (isField(el) || holdsMask(el)) return '';
    if (!el.querySelector?.(HOLDS_VALUE)) return isLarge(el) ? '' : clip(el.innerText, max);
    // Sized without the fields: a select's options do not make its label large.
    const text = textWithoutFields(el);
    return text.length > MAX_OWN_TEXT ? '' : clip(text, max);
  }

  /** Whether `text` repeats what a field of the page holds (a preview of what is being typed). */
  function echoesField(el, text) {
    return [...(el.ownerDocument?.querySelectorAll?.('input,textarea') ?? [])].some(
      (field) =>
        !['button', 'submit', 'reset', 'hidden', 'checkbox', 'radio'].includes(inputType(field)) &&
        field.value?.length >= 3 &&
        text.includes(clip(field.value, MAX_NAME)),
    );
  }

  /** What a picture or icon says it is. */
  function pictureName(el) {
    if (isMasked(el)) return '';
    const tag = el.tagName.toLowerCase();
    const said = attr(el, 'aria-label') || (tag === 'img' ? attr(el, 'alt') : '') || attr(el, 'title');
    if (said || tag !== 'svg') return said;
    return [...(el.children ?? [])].find((child) => child.tagName.toLowerCase() === 'title')?.textContent ?? '';
  }

  /** The names of the pictures and icons inside `el` (an image link, an icon button). */
  function picturesName(el, max) {
    if (holdsMask(el)) return '';
    const names = new Set();
    const found = el.querySelectorAll?.(PICTURES) ?? [];
    for (let i = 0; i < found.length && i < MAX_PICTURES && names.size < MAX_PICTURE_NAMES; i += 1) {
      const name = isField(found[i]) ? '' : clip(pictureName(found[i]), max);
      if (name) names.add(name);
    }
    return clip([...names].join(' '), max);
  }

  /** The name an element's content gives it: its text, else its pictures'. */
  const contentName = (el, max) => shownText(el, max) || picturesName(el, max);

  /** The text of the label next to a field that none is tied to. */
  function nearbyLabel(el, max) {
    const toggle = TOGGLES.has(inputType(el)) || TOGGLES.has(attr(el, 'role'));
    // Beside a checkbox, any short text is its label; beside a typed field,
    // only a <label>, as other text there may repeat what was typed.
    const near = toggle ? [el.nextElementSibling, el.previousElementSibling] : [el.previousElementSibling];
    for (const node of near) {
      if (!node || (!toggle && node.tagName !== 'LABEL') || node.control || node.matches?.(ACTIONABLE)) continue;
      const text = isMasked(node) || node.querySelector?.('input') ? '' : shownText(node, max);
      if (hasWords(text)) return text;
    }
    return '';
  }

  /** The form a button submits, or null when it is not a submit button of one. */
  function submittedForm(el) {
    const tag = el.tagName;
    const submits = (tag === 'BUTTON' && inputType(el) === 'submit') || (tag === 'INPUT' && ['submit', 'image'].includes(inputType(el)));
    return submits ? (el.closest?.('form') ?? null) : null;
  }

  const attributeName = (el, max) => clip(attr(el, 'aria-label') || attr(el, 'title') || attr(el, 'name'), max);

  /** Whether `form` searches: by its role, its address or the field in it. */
  function searches(form) {
    if (form.closest?.('[role=search],search')) return true;
    if (/(^|\/)search(\/|\?|$)/i.test(attr(form, 'action'))) return true;
    return [...(form.querySelectorAll?.('input') ?? [])].some(
      (input) =>
        inputType(input) === 'search' ||
        /^(q|query|search)$/i.test(attr(input, 'name')) ||
        /\bsearch\b/i.test(`${attr(input, 'placeholder')} ${attr(input, 'aria-label')}`),
    );
  }

  /** Something one can act on that nothing names, told apart by where it is. */
  function contextName(el, max) {
    const form = submittedForm(el);
    if (form && searches(form)) return 'Search';
    const around = form ?? el.closest?.('form');
    const formName = around && !isMasked(around) ? attributeName(around, max) : '';
    const what = form ? 'submit button' : 'unnamed';
    if (formName) return clip(`${what} in form ${formName}`, max);
    const landmark = el.closest?.(ANY_LANDMARK);
    if (!landmark) return form ? 'submit button in a form' : '';
    const kind = LANDMARKS.find(([, selector]) => landmark.matches(selector))[0];
    const own = isMasked(landmark) ? '' : clip(attr(landmark, 'aria-label'), max);
    return clip(own ? `${what} in ${own} (${kind})` : `${what} in ${kind}`, max);
  }

  /** The name a step gives `el`, cut for showing. */
  function stepName(el, max = MAX_NAME) {
    // A marked element's names are page text the app keeps out.
    if (isMasked(el)) return '';
    const root = el.getRootNode();
    const labelledBy = clip(
      attr(el, 'aria-labelledby')
        .split(/\s+/)
        .map((id) => (id ? root.getElementById?.(id) : null))
        .map((labelling) => (labelling && !touchesMask(labelling) && !isField(labelling) ? shownText(labelling, max) : ''))
        .join(' '),
      max,
    );
    const said = labelledBy || clip(attr(el, 'aria-label'), max);
    if (said) return said;
    // A form is named by what it says it is, never by what is in it.
    if (el.tagName === 'FORM') return attributeName(el, max);
    const control = FORM_CONTROL.has(el.tagName);
    const labels = control ? [...(el.labels ?? [])] : [];
    const labelText = clip(labels.map((label) => (touchesMask(label) ? '' : contentName(label, max))).join(' '), max);
    if (labelText) return labelText;
    const type = inputType(el);
    if (el.tagName === 'INPUT' && ['button', 'submit', 'reset'].includes(type)) {
      const value = clip(el.value, max);
      if (value) return value;
    }
    const actionable = el.matches(ACTIONABLE);
    let content = '';
    if (actionable && !isField(el)) content = contentName(el, max);
    else if (!actionable) {
      // An icon clicked outside anything one acts on: its svg says what it is.
      const icon = el.closest?.('svg');
      content = icon ? clip(pictureName(icon), max) : '';
    }
    if (content) return content;
    const attributes = clip(attr(el, 'placeholder'), max) || clip(attr(el, 'title'), max) || clip(attr(el, 'alt'), max);
    if (attributes) return attributes;
    const nearby = control || TOGGLES.has(attr(el, 'role')) ? nearbyLabel(el, max) : '';
    if (nearby) return nearby;
    // A button's `name` is for the server; where it is says more.
    const button = actionable && !isField(el);
    const named = button || el.tagName === 'BUTTON' ? contextName(el, max) : '';
    if (named || clip(attr(el, 'name'), max)) return named || clip(attr(el, 'name'), max);
    if (actionable || isField(el) || (el.textContent?.length ?? 0) > max) return '';
    // Last, a small element's own short text (a div a script listens on).
    // Words only: the digits of a keypad or a code box drawn in divs spell a secret.
    const text = shownText(el, max);
    return hasWords(text) && !echoesField(el, text) ? text : '';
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

  /**
   * A field styled to show dots for what is typed, like a password field.
   * The recorder's covering for a screenshot (src/field-mask.js) leaves
   * this as the page has it: it hides text with a transparent fill, not
   * with dots, so a field is read the same during a capture as outside one.
   */
  function masksText(el) {
    try {
      return dotted(getComputedStyle(el));
    } catch {
      return false;
    }
  }

  /** Whether `style` shows a field's text as dots. */
  function dotted(style) {
    const security = style.getPropertyValue('-webkit-text-security').trim();
    return security !== '' && security !== 'none';
  }

  /**
   * Whether the app marked the element, or one it is in, to be kept out
   * (`data-stepcast-mask`), looking out of shadow roots and of frames whose
   * parent this frame can read.
   */
  function isMasked(el) {
    if (mode.showSecrets) return false;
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
    if (mode.showSecrets) return false;
    return Boolean(el.querySelector?.(MASK));
  }

  /** Whether `el` is marked, is in a marked element, or holds one. */
  function touchesMask(el) {
    return isMasked(el) || holdsMask(el);
  }

  /** Whether what is typed into the field `el` is secret; once it is, it stays so. */
  function isSecretField(el) {
    if (mode.showSecrets) return false;
    if (secretOnce.has(el)) return true;
    const secret = looksSecret(el);
    if (secret) markSecret(el);
    return secret;
  }

  /** The keys of `el` in secretNames. */
  const nameKeys = (el) => [attr(el, 'name') && `n:${attr(el, 'name')}`, attr(el, 'id') && `i:${attr(el, 'id')}`].filter(Boolean);

  /** Whether `el` took the place of a secret field that left the page: by its name or id, or where it was. */
  function replacesSecret(el) {
    const byName = nameKeys(el).some((key) => {
      const old = secretNames.get(key)?.deref();
      return Boolean(old) && old !== el && !old.isConnected;
    });
    if (byName) return true;
    const now = Date.now();
    const parent = el.parentNode;
    return secretPlaces.some(({ place, at }) => {
      const node = place.deref();
      return Boolean(node) && now - at <= REPLACE_WINDOW_MS && (parent === node || parent?.parentNode === node);
    });
  }

  /**
   * Nodes `removed` from `target` (a MutationObserver's record): notes the
   * place of each secret field they took away, as the host does.
   */
  function noteRemoved(target, removed) {
    const now = Date.now();
    for (let i = secretFields.length - 1; i >= 0; i -= 1) {
      const field = secretFields[i].deref();
      if (!field) {
        secretFields.splice(i, 1);
        continue;
      }
      if (field.isConnected) continue;
      for (const node of removed) {
        if (node === field || node.contains?.(field)) {
          secretPlaces.push({ place: new WeakRef(target), at: now });
          if (secretPlaces.length > MAX_KEPT) secretPlaces.shift();
          break;
        }
      }
    }
  }

  function looksSecret(el) {
    if (inputType(el) === 'password' || isMasked(el)) return true;
    // rrweb marks a field it saw turned from a password into text.
    if (el.hasAttribute?.('data-rr-is-password')) return true;
    if (SECRET_AUTOCOMPLETE.test(attr(el, 'autocomplete'))) return true;
    if (isCodeBox(el) || replacesSecret(el)) return true;
    if (masksText(el)) return true;
    const hints = [attr(el, 'name'), attr(el, 'id'), attr(el, 'placeholder'), attr(el, 'aria-label'), accessibleName(el, SECRET_NAME_MAX)].join(' ');
    const split = words(hints);
    // A short numeric "code" is a one-time code.
    const numeric = /^(numeric|decimal)$/i.test(attr(el, 'inputmode').trim()) || ['number', 'tel'].includes(inputType(el));
    const max = Number.parseInt(attr(el, 'maxlength').trim(), 10);
    if (numeric && max >= 1 && max <= 8 && split.includes('code')) return true;
    const named =
      SECRET_PHRASES.test(hints) ||
      SECRET_WORD_PAIRS.test(split.join(' ')) ||
      split.some(
        (word) =>
          SECRET_WORDS.has(word) ||
          SECRET_PARTS.some((part) => word.includes(part)) ||
          SECRET_EDGES.some((edge) => word.startsWith(edge) || word.endsWith(edge)),
      );
    return named;
  }

  /** Whether an editor's text is secret: the editor, or the custom field it is part of, looks secret. */
  function isSecretEditor(host) {
    // Its text is all of it, a marked paragraph inside included (while it
    // is inside: a chat box that sent its marked message is clear again).
    if (isSecretField(host) || holdsMask(host)) return true;
    const field = host.parentElement?.closest?.(FIELD_ROLE);
    return Boolean(field) && isSecretField(field);
  }

  /**
   * Whether the value of the field `el` is masked: it is secret, or it is a
   * select holding an option the app marked (its step says [redacted]).
   */
  function isSecretValue(el) {
    if (mode.showSecrets) return false;
    // A file picker's value is a path that names the file.
    return isSecretField(el) || inputType(el) === 'file' || (el.tagName === 'SELECT' && holdsMask(el));
  }

  /**
   * A node added to `target`: when it goes where a secret field left the
   * page lately (or inside such a place), every field in it is secret from
   * now on, whatever it looks like and whenever it is first asked about.
   */
  function noteAdded(target, node) {
    if (node?.nodeType !== 1) return;
    const now = Date.now();
    const inPlace = secretPlaces.some(({ place, at }) => {
      const where = place.deref();
      return Boolean(where) && now - at <= REPLACE_WINDOW_MS && (target === where || where.contains?.(target));
    });
    if (!inPlace) return;
    try {
      if (node.matches?.('input,textarea,select')) markSecret(node);
      for (const field of node.querySelectorAll?.('input,textarea,select') ?? []) markSecret(field);
    } catch {
      // A node that cannot be read is classified field by field.
    }
  }

  /** Notes `el` as secret from now on, whatever it looks like later, and the place it holds. */
  function markSecret(el) {
    if (!secretOnce.has(el)) {
      secretFields.push(new WeakRef(el));
      if (secretFields.length > MAX_KEPT) secretFields.shift();
    }
    secretOnce.add(el);
    for (const key of nameKeys(el)) secretNames.set(key, new WeakRef(el));
  }

  /**
   * Notes every password field in `root` as secret, so one shown as text
   * before anything is typed into it (a show-password button) stays masked.
   */
  function noteSecretFields(root) {
    try {
      if (root?.matches?.('input[type=password i]')) markSecret(root);
      for (const el of root?.querySelectorAll?.('input[type=password i]') ?? []) markSecret(el);
    } catch {
      // A page that cannot be read now is noted field by field instead.
    }
  }

  globalThis.__stepcastFields = Object.freeze({
    mode,
    MASK,
    ACTIONABLE,
    FORM_CONTROL,
    FIELD_ROLES,
    FIELD_ROLE,
    secretOnce,
    secretNames,
    secretFields,
    secretPlaces,
    clip,
    attr,
    inputType,
    accessibleName,
    stepName,
    isField,
    isLarge,
    editingHost,
    isMasked,
    holdsMask,
    touchesMask,
    isSecretField,
    isSecretValue,
    isSecretEditor,
    markSecret,
    noteSecretFields,
    noteRemoved,
    noteAdded,
  });
})();
