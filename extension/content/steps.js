// Injected into every frame of the recorded tab. Reports clicks, inputs and
// submits as steps, with what the page says about the element (role,
// accessible name, test id), so a step reads as "Clicked button “Create
// project”". Values typed into fields that look secret are never sent; the
// host redacts the rest again before anything is stored.
//
// A classic script, run with chrome.scripting.executeScript in the
// extension's isolated world; running it twice in one document is a no-op,
// unless the first copy belongs to an extension that was since reloaded and
// can no longer send anything.
(() => {
  if (globalThis.__stepcastSteps?.()) return;
  globalThis.__stepcastSteps = () => Boolean(chrome.runtime?.id);

  const MAX_NAME = 80;
  const MAX_VALUE = 200;
  const REDACTED = '[redacted]';
  // A rich editor (contenteditable) fires no change event, so what was typed
  // is reported when the person leaves it, empties it (a chat box that just
  // sent its message), acts elsewhere, or pauses this long.
  const EDIT_PAUSE_MS = 1500;

  // Words in a field's name, id, label or placeholder that mark it as secret.
  // Matched as whole words, so "shipping" does not match "pin".
  const SECRET_WORDS = new Set([
    'password', 'passwd', 'pass', 'pwd', 'passcode', 'passphrase',
    'secret', 'token', 'apikey', 'otp', 'totp', 'mfa', '2fa', 'pin',
    'card', 'cardnumber', 'ccnumber', 'ccnum', 'cvv', 'cvc', 'csc',
    'iban', 'ssn',
  ]);
  const SECRET_PHRASES =
    /\bcc[\s_-]?(num|number|no)\b|api[\s_-]?key|one[\s_-]?time|(security|verification|auth|recovery)[\s_-]?code|social[\s_-]?security|access[\s_-]?key|private[\s_-]?key|seed[\s_-]?phrase/i;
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
    const label = attr(el, 'aria-label');
    if (label) return clip(label);
    const labelledBy = attr(el, 'aria-labelledby');
    if (labelledBy) {
      // The labelling elements share the element's document or shadow root.
      const root = el.getRootNode();
      const text = clip(labelledBy.split(/\s+/).map((id) => root.getElementById?.(id)?.innerText ?? '').join(' '));
      if (text) return text;
    }
    const labels = FORM_CONTROL.has(el.tagName) ? [...(el.labels ?? [])] : [];
    const labelText = clip(labels.map((l) => l.innerText).join(' '));
    if (labelText) return labelText;
    if (el.tagName === 'INPUT' && ['button', 'submit', 'reset'].includes(inputType(el))) return clip(el.value);
    // A field's own text is its value (or, for a select, every option): never use it as its name.
    const ownText = isField(el) ? '' : clip(el.innerText);
    return ownText || clip(attr(el, 'placeholder')) || clip(attr(el, 'title')) || clip(attr(el, 'alt')) || clip(attr(el, 'name'));
  }

  /** Whether the element holds what the person typed or picked. */
  function isField(el) {
    return (FORM_CONTROL.has(el.tagName) && el.tagName !== 'BUTTON') || el.isContentEditable;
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
      placeholder: attr(el, 'placeholder'),
    };
  }

  function words(text) {
    return text
      .replace(/([a-z])([A-Z])/g, '$1 $2')
      .toLowerCase()
      .split(/[^a-z0-9]+/)
      .filter(Boolean);
  }

  function isSecretField(el) {
    if (inputType(el) === 'password') return true;
    if (SECRET_AUTOCOMPLETE.test(attr(el, 'autocomplete'))) return true;
    const hints = [attr(el, 'name'), attr(el, 'id'), attr(el, 'placeholder'), attr(el, 'aria-label'), accessibleName(el)].join(' ');
    return SECRET_PHRASES.test(hints) || words(hints).some((word) => SECRET_WORDS.has(word));
  }

  /** The value to report for a changed field, or undefined for none. */
  function changedValue(el) {
    if (isSecretField(el)) return REDACTED;
    const type = inputType(el);
    if (el.tagName === 'SELECT') {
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

  function send(kind, el, value, t) {
    try {
      chrome.runtime
        .sendMessage({ stepcast: 'step', kind, element: describe(el), url: location.href, t, value })
        .catch(() => {});
    } catch {
      // The extension was reloaded; this document's listener is stale.
    }
  }

  /** The editor being typed in and its text so far, until it is reported. */
  let edit = null;

  function flushEdit() {
    if (!edit) return;
    const { host, text, t, timer } = edit;
    clearTimeout(timer);
    edit = null;
    send('input', host, isSecretField(host) ? REDACTED : clip(text, MAX_VALUE), t);
  }

  function report(kind, el, value) {
    // Typing that came first is reported first.
    flushEdit();
    send(kind, el, value, Date.now());
  }

  function onEdit(host) {
    if (edit && edit.host !== host) flushEdit();
    // textContent, not innerText: read on every keystroke, it must not force a layout.
    const text = host.textContent ?? '';
    if (!text.trim()) {
      // Emptied: report what it held, if anything was typed.
      flushEdit();
      return;
    }
    clearTimeout(edit?.timer);
    edit = { host, text, t: Date.now(), timer: setTimeout(flushEdit, EDIT_PAUSE_MS) };
  }

  document.addEventListener(
    'click',
    (event) => {
      const target = eventElement(event);
      if (!target) return;
      const el = target.closest(ACTIONABLE) ?? target;
      // Clicking into a text field is not a step; typing into it is.
      if (el.matches(TEXT_INPUT) || target.isContentEditable || el.isContentEditable) return;
      report('click', el);
    },
    true,
  );
  document.addEventListener(
    'change',
    (event) => {
      const el = eventElement(event);
      if (!el) return;
      // A checkbox or radio change is already its click.
      if (['checkbox', 'radio'].includes(inputType(el))) return;
      report('input', el, changedValue(el));
    },
    true,
  );
  document.addEventListener(
    'input',
    (event) => {
      const host = editingHost(eventElement(event));
      if (host) onEdit(host);
    },
    true,
  );
  document.addEventListener(
    'focusout',
    (event) => {
      if (edit && editingHost(eventElement(event)) === edit.host) flushEdit();
    },
    true,
  );
  document.addEventListener(
    'submit',
    (event) => {
      const el = eventElement(event);
      if (el) report('submit', el);
    },
    true,
  );
})();
