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

  // What a step calls an element: its name, and, for one with none, where it
  // is (stepContext). accessibleName above is what secret detection reads,
  // and stays as it was.
  //
  // A name ends up in reports, so it is never taken from text that may repeat
  // what was typed. An element one can act on is named by what it says, as in
  // accessibleName; anything else only by its attributes and its icon's
  // title. A page can copy what is typed into any of these, so
  // content/steps.js has the last word: it blanks what repeats a typed value.

  /** What shows a value that was typed or picked: a toggle and a button input show none. */
  const HOLDS_VALUE = `input${['checkbox', 'radio', 'submit', 'button', 'reset', 'image', 'hidden'].map((type) => `:not([type=${type}])`).join('')},textarea,select,[contenteditable]:not([contenteditable=false]),${FIELD_ROLE}`;
  /** What makes an element with more text than a name holds a container, not to be named from what is in it. */
  const NESTED = 'a[href],button,summary,[onclick],[role=button],[role=link]';
  const HEADINGS = 'h1,h2,h3,h4,h5,h6,[role=heading]';
  /** Icons: what names an element that shows no text. */
  const ICONS = 'svg,[role=img]';
  /** Alt text and labels that say nothing about what they are on. */
  const NO_NAME = /^\s*(true|false|null|undefined|image|img|photo|picture|icon|logo|thumbnail|placeholder|loading|(image|photo) (un|not )available|no image)?\s*$/i;
  /** An image's alt with these words is not copied into a name. */
  const SECRET_ALT = /\b(password|passcode|secret|token|recovery|seed|otp|cvv|api[\s_-]?key|private key)\b/i;
  /** Elements looked at for a picture's name, at most. */
  const MAX_PICTURES = 40;
  const LANDMARKS = [
    ['search form', '[role=search],search'],
    ['dialog', 'dialog,[role=dialog],[role=alertdialog]'],
    ['navigation', 'nav,[role=navigation]'],
    ['header', 'header,[role=banner]'],
    ['footer', 'footer,[role=contentinfo]'],
    ['sidebar', 'aside,[role=complementary]'],
    ['main content', 'main,[role=main]'],
  ];
  const ANY_LANDMARK = LANDMARKS.map(([, selector]) => selector).join(',');

  const meaningful = (text, max) => (NO_NAME.test(text ?? '') ? '' : clip(text, max));
  /** A video's length, as a badge over its thumbnail shows or says it. */
  const DURATION = /^\s*(\d{1,2}(:\d{2}){1,2}|(\d+ (hours?|minutes?|seconds?)(, )?)+)(\s+(now playing|watch later|add to queue|keep hovering to play|live|new))*\s*$/i;

  /** Whether `el` is a link that goes to a page, such as a product's. */
  function leadsToPage(el) {
    const href = el.tagName === 'A' ? attr(el, 'href').trim() : '';
    return href !== '' && href !== '#' && !/^(javascript|data|blob):/i.test(href);
  }

  /**
   * The text an element shows; '' for a large one. One that holds a field
   * gives only its caption: its own words, else what its first element shows
   * ahead of the field. What comes with or after a field may repeat what was
   * typed into it (the mirror a textarea grows by, an editor's preview).
   */
  function shownText(el, max) {
    // Sized before anything searches it. A label is let through: its
    // select's options do not make its caption large.
    if (isField(el) || (el.tagName !== 'LABEL' && isLarge(el)) || holdsMask(el)) return '';
    if (!el.querySelector?.(HOLDS_VALUE)) return isLarge(el) ? '' : clip(el.innerText, max);
    const own = clip([...(el.childNodes ?? [])].filter((node) => node.nodeType === 3).map((node) => node.textContent).join(' '), max);
    if (own) return own;
    const first = el.children?.[0];
    if (!first || isField(first) || first.matches(HOLDS_VALUE) || first.querySelector?.(HOLDS_VALUE) || isLarge(first) || !isShown(first)) return '';
    return clip(first.innerText, max);
  }

  /** Whether `el` is drawn: not left out of the page, nor invisible. */
  function isShown(el) {
    return el.checkVisibility?.({ checkOpacity: true, checkVisibilityCSS: true }) !== false;
  }

  /** What an icon says it is: its aria-label, or an svg's title. */
  function iconName(el, max) {
    if (isMasked(el)) return '';
    const title = el.tagName.toLowerCase() === 'svg' ? [...(el.children ?? [])].find((child) => child.tagName.toLowerCase() === 'title') : null;
    const said = meaningful(attr(el, 'aria-label') || title?.textContent, max);
    return DURATION.test(said) ? '' : said;
  }

  /**
   * The first name among the pictures in `el`, never several joined: an
   * image's alt on a link to a page (a product's picture), else an icon's.
   * An alt elsewhere, or one of a single word, may be a value the page holds.
   */
  function pictureName(el, max) {
    if (holdsMask(el)) return '';
    const images = leadsToPage(el) ? [...(el.querySelectorAll?.('img') ?? [])].slice(0, MAX_PICTURES) : [];
    for (const image of images) {
      const alt = isMasked(image) ? '' : meaningful(attr(image, 'alt'), max);
      if (/\S\s+\S/.test(alt) && !SECRET_ALT.test(alt)) return alt;
    }
    for (const icon of [...(el.querySelectorAll?.(ICONS) ?? [])].slice(0, MAX_PICTURES)) {
      const name = iconName(icon, max);
      if (name) return name;
    }
    return '';
  }

  /** The name the content of something one can act on gives it. */
  function contentName(el, max) {
    const long = (el.textContent?.length ?? 0) > max;
    const link = leadsToPage(el);
    // A card (a link with more text than a name holds) is named by its heading.
    if (long && link && !holdsMask(el)) {
      const heading = el.querySelector?.(HEADINGS);
      const text = heading ? shownText(heading, max) : '';
      if (text) return text;
    }
    // A label is its control's caption, links in it and all.
    const caption = el.tagName === 'LABEL';
    if (!link && !caption && isLarge(el)) return '';
    const container = !link && !caption && Boolean(el.querySelector?.(NESTED));
    if (container && long) return '';
    const text = shownText(el, max);
    // A thumbnail's badge says how long the video is, not which it is.
    if (text && !(DURATION.test(text) && el.querySelector?.('img'))) return text;
    return container ? '' : pictureName(el, max);
  }

  /** The name a step gives `el`, cut for showing: only what the element is itself called. */
  function stepName(el, max = MAX_NAME) {
    // A marked element's names are page text the app keeps out.
    if (isMasked(el)) return '';
    const label = clip(attr(el, 'aria-label'), max);
    if (label) return label;
    const root = el.getRootNode();
    const labelledBy = clip(
      attr(el, 'aria-labelledby')
        .split(/\s+/)
        .map((id) => (id ? root.getElementById?.(id) : null))
        .map((labelling) => (labelling && !touchesMask(labelling) ? shownText(labelling, max) : ''))
        .join(' '),
      max,
    );
    if (labelledBy) return labelledBy;
    // A form is named by what it says it is, never by what is in it.
    if (el.tagName === 'FORM') return clip(attr(el, 'title'), max);
    const labels = FORM_CONTROL.has(el.tagName) ? [...(el.labels ?? [])] : [];
    const labelText = clip(labels.map((label) => (touchesMask(label) ? '' : contentName(label, max))).join(' '), max);
    if (labelText) return labelText;
    if (el.tagName === 'INPUT' && ['button', 'submit', 'reset'].includes(inputType(el))) {
      const value = clip(el.value, max);
      if (value) return value;
    }
    let content = '';
    if (el.matches(ACTIONABLE)) content = isField(el) ? '' : contentName(el, max);
    else {
      // An icon clicked outside anything one acts on.
      const icon = el.closest?.('svg');
      content = icon ? iconName(icon, max) : '';
    }
    const attributes = content || meaningful(attr(el, 'placeholder'), max) || meaningful(attr(el, 'title'), max) || meaningful(attr(el, 'alt'), max);
    // A form field's `name` is the developer's word for it, never typed.
    return attributes || (FORM_CONTROL.has(el.tagName) && el.tagName !== 'BUTTON' ? clip(attr(el, 'name'), max) : '');
  }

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

  /**
   * Where an element with no name is ("in Main navigation"), from what the
   * page calls its form or landmark, never from their content or from ids and
   * `name` attributes, which are a framework's as often as words.
   */
  function stepContext(el, max = MAX_NAME) {
    if (isMasked(el) || ['FORM', 'BODY', 'HTML'].includes(el.tagName)) return '';
    const form = el.closest?.('form');
    const tag = el.tagName;
    const submits = (tag === 'BUTTON' && inputType(el) === 'submit') || (tag === 'INPUT' && ['submit', 'image'].includes(inputType(el)));
    if (form && submits && searches(form)) return 'in search form';
    const called = (node) => (isMasked(node) ? '' : clip(attr(node, 'aria-label') || attr(node, 'title'), max));
    // "in Main navigation": the name is cut, never the kind, and a name that
    // ends with the kind does not say it twice.
    const within = (name, kind) => {
      if (!name) return `in ${kind}`;
      if (name.toLowerCase().endsWith(kind.split(' ').at(-1))) return `in ${name}`;
      return `in ${clip(name, max - kind.length - 4)} ${kind}`;
    };
    const formName = form ? called(form) : '';
    if (formName) return within(formName, 'form');
    const landmark = el.closest?.(ANY_LANDMARK);
    if (!landmark) return '';
    const kind = LANDMARKS.find(([, selector]) => landmark.matches(selector))[0];
    return within(called(landmark), kind);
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
    stepContext,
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
