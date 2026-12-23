// Injected into the recorded page. Reports clicks, inputs and submits as steps,
// with what the page says about the element (role, accessible name, test id),
// so a step reads as "Clicked button “Create project”". Values typed into
// password-like fields are never sent.
(() => {
  if (window.__stepcastSteps) return;
  window.__stepcastSteps = true;

  const SECRET_FIELD = /pass|token|secret|otp|card|cvv|cvc|ssn|pin/i;
  const TEXT_INPUT = 'input:not([type]),input[type=text],input[type=email],input[type=password],input[type=search],input[type=tel],input[type=url],input[type=number],textarea';
  const ACTIONABLE = 'a,button,input,select,textarea,summary,label,[role],[onclick]';

  const clip = (text, max = 80) => (text || '').replace(/\s+/g, ' ').trim().slice(0, max);

  function implicitRole(el) {
    const tag = el.tagName.toLowerCase();
    if (tag === 'a' && el.hasAttribute('href')) return 'link';
    if (tag === 'button' || tag === 'summary') return 'button';
    if (tag === 'select') return 'combobox';
    if (tag === 'textarea') return 'textbox';
    if (/^h[1-6]$/.test(tag)) return 'heading';
    if (tag === 'input') {
      const type = (el.type || 'text').toLowerCase();
      if (['button', 'submit', 'reset', 'image'].includes(type)) return 'button';
      if (type === 'checkbox' || type === 'radio') return type;
      return 'textbox';
    }
    return '';
  }

  function accessibleName(el) {
    const label = el.getAttribute('aria-label');
    if (label) return clip(label);
    const labelledBy = el.getAttribute('aria-labelledby');
    if (labelledBy) {
      const text = labelledBy
        .split(/\s+/)
        .map((id) => document.getElementById(id)?.innerText ?? '')
        .join(' ');
      if (clip(text)) return clip(text);
    }
    if (el.id) {
      const forLabel = document.querySelector(`label[for="${CSS.escape(el.id)}"]`);
      if (forLabel) return clip(forLabel.innerText);
    }
    if (el.tagName === 'INPUT' && ['button', 'submit', 'reset'].includes(el.type)) return clip(el.value);
    return (
      clip(el.innerText) || clip(el.getAttribute('placeholder')) || clip(el.getAttribute('title')) || clip(el.getAttribute('alt'))
    );
  }

  function describe(el) {
    if (!el || el.nodeType !== Node.ELEMENT_NODE) return {};
    return {
      tag: el.tagName.toLowerCase(),
      role: el.getAttribute('role') || implicitRole(el),
      name: accessibleName(el),
      testid: el.getAttribute('data-testid') || el.getAttribute('data-test') || '',
      id: el.id || '',
      inputType: el.type || '',
      placeholder: el.getAttribute('placeholder') || '',
    };
  }

  function isSecretField(el) {
    return el.type === 'password' || SECRET_FIELD.test(`${el.name || ''} ${el.id || ''} ${el.autocomplete || ''}`);
  }

  function report(kind, el, value) {
    try {
      chrome.runtime.sendMessage({ stepcast: 'step', kind, element: describe(el), url: location.href, t: Date.now(), value });
    } catch {
      // The extension was reloaded; this page's listener is stale.
    }
  }

  document.addEventListener(
    'click',
    (event) => {
      const el = event.target.closest?.(ACTIONABLE) ?? event.target;
      // Clicking into a text field is not a step; typing into it is.
      if (el.matches?.(TEXT_INPUT)) return;
      report('click', el);
    },
    true,
  );
  document.addEventListener(
    'change',
    (event) => {
      const el = event.target;
      const value = isSecretField(el) ? '[redacted]' : clip(String(el.value ?? ''), 200);
      report('input', el, value);
    },
    true,
  );
  document.addEventListener('submit', (event) => report('submit', event.target), true);
})();
