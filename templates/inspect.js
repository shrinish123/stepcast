(() => {
  // The replay's element inspector. Inspect (under the replay, or the I key)
  // lays a glass over the replay: the element under the pointer is outlined
  // with its box model (content, padding, border, margin) and labelled with
  // its tag and size. A click pins it, pauses the replay and opens the
  // Inspect pane beside it: the node in its tree, its attributes, text,
  // computed styles, the CSS rules that match it, its box, what assistive
  // technology reads, and selectors to copy. While it is off nothing of it
  // runs: no listener, no layer, no watcher on the replay.
  //
  // The replay lays the page out at the size it was recorded at, in a frame
  // scaled down with a transform only (replay.js), so media queries, vw and
  // % resolve as they did, and every number here is in the page's own CSS
  // pixels. What it shows comes from the page as recorded and redacted:
  // what was masked stays masked, and no selector is built from a masked
  // value.

  // <inspect-helpers> (extension/test/inspect.test.js)
  /** The properties shown first, and recorded with each step's element (content/steps.js). */
  const KEY_PROPERTIES = [
    'display', 'position', 'width', 'height', 'margin', 'padding', 'font-family', 'font-size',
    'font-weight', 'line-height', 'color', 'background-color', 'background-image', 'z-index',
    'visibility', 'opacity', 'overflow',
  ];
  const MASK = '[redacted]';
  /** Text the recording masked: the host's mark, or rrweb's stars (one per character). */
  function isMasked(text) {
    const value = String(text ?? '');
    return value.includes(MASK) || /\*{2,}/.test(value) || /^\s*\*\s*$/.test(value);
  }

  /** Inside an element the page marked `data-stepcast-mask`: its attributes give nothing away. */
  function inMaskedArea(el) {
    for (let node = el; node && node.nodeType === 1; node = node.parentElement) {
      if (node.hasAttribute?.('data-stepcast-mask')) {
        return true;
      }
    }
    return false;
  }

  /** `text` as a CSS identifier: CSS.escape, or the same rules where there is none. */
  function cssIdent(text) {
    if (typeof CSS !== 'undefined' && CSS.escape) {
      return CSS.escape(text);
    }
    const value = String(text);
    let out = '';
    for (let i = 0; i < value.length; i += 1) {
      const c = value[i];
      const code = value.charCodeAt(i);
      if (code === 0) {
        out += '\uFFFD';
      } else if ((code >= 1 && code <= 31) || code === 127 || (i === 0 && /\d/.test(c)) || (i === 1 && /\d/.test(c) && value[0] === '-')) {
        out += `\\${code.toString(16)} `;
      } else if (i === 0 && c === '-' && value.length === 1) {
        out += '\\-';
      } else if (/[\w-]/.test(c) || code >= 128) {
        out += c;
      } else {
        out += `\\${c}`;
      }
    }
    return out;
  }
  /** `text` as a CSS string, double-quoted. */
  function cssString(text) {
    return `"${String(text).replace(/["\\]/g, '\\$&').replace(/\n/g, '\\a ')}"`;
  }

  /** An attribute's value as the page had it: the classes rrweb adds while replaying (`:hover`, `rrweb-paused`) taken out. */
  function pageValue(name, value) {
    return name === 'class' ? String(value ?? '').split(/\s+/).filter((c) => c && !c.startsWith(':') && !c.startsWith('rrweb-')).join(' ') : value;
  }

  const TEST_ID_ATTRIBUTES = ['data-testid', 'data-test', 'data-test-id', 'data-qa', 'data-cy'];
  /** Attributes a selector may name an element by, after its id and test ids. */
  const NAMING_ATTRIBUTES = ['name', 'aria-label', 'placeholder', 'type', 'role', 'title', 'alt', 'href'];
  /** Class names a build tool made up (CSS modules, styled-components, Tailwind's arbitrary values): they change with each build. */
  const MADE_UP_CLASS = /^(css|sc|jsx|emotion|styled)-|^[a-z]{1,3}[A-Z0-9][a-zA-Z0-9]{4,}$|__[a-zA-Z0-9]{5,}$|[-_](?=[a-zA-Z0-9]*[A-Z])(?=[a-zA-Z0-9]*[a-z0-9])[a-zA-Z0-9]{5,6}$|[[\]:/@.!#%]|^\d/;

  /** A value fit to name an element by: present, short, and not masked. */
  function usable(value) {
    return typeof value === 'string' && value.trim() !== '' && value.length <= 120 && !isMasked(value) && !/[\n\r]/.test(value);
  }

  /** The element's own position among its siblings of its tag, from 1. */
  function nthOfType(el) {
    let n = 1;
    for (let sib = el.previousElementSibling; sib; sib = sib.previousElementSibling) {
      if (sib.tagName === el.tagName) {
        n += 1;
      }
    }
    return n;
  }
  function onlyOfType(el) {
    const parent = el.parentElement;
    if (!parent) {
      return true;
    }
    let count = 0;
    for (const child of parent.children) {
      count += child.tagName === el.tagName ? 1 : 0;
    }
    return count === 1;
  }

  const tagOf = (el) => String(el.localName ?? el.tagName ?? '').toLowerCase();

  /**
   * The ways to name `el` alone, best first, without its ancestors: its id,
   * a test id, a naming attribute, its classes. None for an element in a
   * masked area, and never a masked value.
   */
  function ownSelectors(el) {
    if (inMaskedArea(el)) {
      return [];
    }
    const tag = tagOf(el);
    const out = [];
    const id = el.getAttribute('id');
    if (usable(id) && !/^\d|\d{4,}|[:]/.test(id)) {
      out.push(`#${cssIdent(id)}`);
    }
    for (const name of TEST_ID_ATTRIBUTES) {
      const value = el.getAttribute(name);
      if (usable(value)) {
        out.push(`[${name}=${cssString(value)}]`);
      }
    }
    for (const name of NAMING_ATTRIBUTES) {
      const value = el.getAttribute(name);
      if (usable(value) && !(name === 'href' && value.length > 80)) {
        out.push(`${tag}[${name}=${cssString(value)}]`);
      }
    }
    const classes = pageValue('class', el.getAttribute('class'))
      .split(/\s+/)
      .filter((name) => name && usable(name) && !MADE_UP_CLASS.test(name));
    if (classes.length > 0) {
      out.push(`${tag}.${classes.slice(0, 2).map(cssIdent).join('.')}`);
      if (classes.length > 2) {
        out.push(`${tag}.${classes.slice(0, 3).map(cssIdent).join('.')}`);
      }
    }
    return out;
  }

  /** One step of a path: the element by its tag, and its place among its kind. */
  function structural(el) {
    const tag = tagOf(el);
    return onlyOfType(el) ? tag : `${tag}:nth-of-type(${nthOfType(el)})`;
  }

  /**
   * A short CSS selector that matches `el` alone in its document, as
   * `count(selector)` counts matches: its own name if that is unique,
   * else a path up to the nearest ancestor that has a unique name (or the
   * root), each step its tag and place. Never a masked value, and nothing
   * from inside a masked area.
   */
  function selectorFor(el, count) {
    const own = ownSelectors(el);
    for (const selector of own) {
      if (count(selector) === 1) {
        return selector;
      }
    }
    let path = structural(el);
    // The element's best own name narrows the path's last step, when it has one.
    const last = own.find((s) => !s.startsWith('#'));
    let node = el.parentElement;
    let tail = last && !last.startsWith('[') ? `${last}` : null;
    for (let depth = 0; node && depth < 32; depth += 1, node = node.parentElement) {
      if (tail && count(tail) === 1) {
        return tail;
      }
      const tag = tagOf(node);
      if (tag === 'html') {
        break;
      }
      const anchor = ownSelectors(node).find((s) => count(s) === 1);
      if (anchor) {
        const candidate = `${anchor} > ${path}`;
        if (count(candidate) === 1) {
          return candidate;
        }
        const loose = `${anchor} ${structural(el)}`;
        if (count(loose) === 1) {
          return loose;
        }
      }
      path = `${structural(node)} > ${path}`;
      tail = tail ? `${structural(node)} > ${tail}` : null;
      if (count(path) === 1) {
        return path;
      }
    }
    return path;
  }

  /** An XPath from the root, each step the tag and its place: never a value. */
  function xpathFor(el) {
    const steps = [];
    for (let node = el; node && node.nodeType === 1; node = node.parentElement) {
      const tag = tagOf(node);
      const named = /^[a-z][a-z0-9-]*$/.test(tag) ? tag : '*';
      steps.unshift(onlyOfType(node) ? named : `${named}[${nthOfType(node)}]`);
    }
    return `/${steps.join('/')}`;
  }

  /** The role ARIA gives an element by its tag and attributes. */
  function implicitRole(el) {
    const tag = tagOf(el);
    const type = String(el.getAttribute('type') ?? 'text').toLowerCase();
    const has = (name) => el.hasAttribute(name);
    switch (tag) {
      case 'a': case 'area': return has('href') ? 'link' : '';
      case 'button': return 'button';
      case 'input':
        if (['button', 'submit', 'reset', 'image'].includes(type)) return 'button';
        if (type === 'checkbox' || type === 'radio') return type;
        if (type === 'range') return 'slider';
        if (type === 'number') return 'spinbutton';
        if (type === 'search') return has('list') ? 'combobox' : 'searchbox';
        if (type === 'hidden' || type === 'file' || type === 'color' || type === 'date') return '';
        return has('list') ? 'combobox' : 'textbox';
      case 'select': return has('multiple') || Number(el.getAttribute('size')) > 1 ? 'listbox' : 'combobox';
      case 'textarea': return 'textbox';
      case 'img': return el.getAttribute('alt') === '' ? 'presentation' : 'img';
      case 'h1': case 'h2': case 'h3': case 'h4': case 'h5': case 'h6': return 'heading';
      case 'nav': return 'navigation';
      case 'main': return 'main';
      case 'header': return 'banner';
      case 'footer': return 'contentinfo';
      case 'aside': return 'complementary';
      case 'form': return 'form';
      case 'ul': case 'ol': case 'menu': return 'list';
      case 'li': return 'listitem';
      case 'table': return 'table';
      case 'tr': return 'row';
      case 'td': return 'cell';
      case 'th': return 'columnheader';
      case 'dialog': return 'dialog';
      case 'option': return 'option';
      case 'progress': return 'progressbar';
      case 'hr': return 'separator';
      case 'article': return 'article';
      case 'summary': return 'button';
      case 'section': return has('aria-label') || has('aria-labelledby') ? 'region' : '';
      default: return '';
    }
  }
  const roleOf = (el) => String(el.getAttribute('role') ?? '').trim().split(/\s+/)[0] || implicitRole(el);

  /** Roles whose name comes from their content. */
  const NAME_FROM_CONTENT = new Set(['button', 'link', 'heading', 'option', 'tab', 'menuitem', 'cell', 'columnheader', 'listitem', 'checkbox', 'radio', 'switch', 'treeitem', 'tooltip']);
  const squash = (text) => String(text ?? '').replace(/\s+/g, ' ').trim();

  /** The accessible name, as browsers compute it for the common cases. */
  function accessibleName(el) {
    const doc = el.ownerDocument;
    const labelledby = el.getAttribute('aria-labelledby');
    if (labelledby && doc) {
      const text = labelledby.split(/\s+/).map((id) => squash(doc.getElementById(id)?.textContent)).filter(Boolean).join(' ');
      if (text) return text;
    }
    const label = squash(el.getAttribute('aria-label'));
    if (label) return label;
    const tag = tagOf(el);
    if (tag === 'img' || (tag === 'input' && el.getAttribute('type') === 'image')) {
      const alt = squash(el.getAttribute('alt'));
      if (alt) return alt;
    }
    if (['input', 'select', 'textarea'].includes(tag)) {
      const id = el.getAttribute('id');
      const forLabel = id && doc ? Array.from(doc.querySelectorAll('label')).find((l) => l.getAttribute('for') === id) : null;
      const wrapping = el.closest?.('label');
      const text = squash((forLabel ?? wrapping)?.textContent);
      if (text) return text;
      const type = String(el.getAttribute('type') ?? '').toLowerCase();
      if (['button', 'submit', 'reset'].includes(type)) {
        const value = squash(el.getAttribute('value'));
        if (value) return value;
      }
    }
    if (NAME_FROM_CONTENT.has(roleOf(el))) {
      const text = squash(el.textContent);
      if (text) return text.slice(0, 200);
    }
    return squash(el.getAttribute('title') || el.getAttribute('placeholder'));
  }

  const FOCUSABLE_TAGS = new Set(['button', 'input', 'select', 'textarea', 'summary', 'iframe']);
  /** Whether it can take the focus, and whether it is disabled. */
  function focusState(el) {
    const tag = tagOf(el);
    const formControl = ['button', 'input', 'select', 'textarea', 'option', 'optgroup', 'fieldset'].includes(tag);
    const disabled = (formControl && (el.hasAttribute('disabled') || Boolean(el.closest?.('fieldset[disabled]'))))
      || el.getAttribute('aria-disabled') === 'true';
    const tabindex = el.getAttribute('tabindex');
    const editable = el.hasAttribute('contenteditable') && el.getAttribute('contenteditable') !== 'false';
    const native = FOCUSABLE_TAGS.has(tag) && !(tag === 'input' && el.getAttribute('type') === 'hidden');
    const focusable = !disabled && (tabindex !== null ? Number.isFinite(Number(tabindex)) : native || editable || ((tag === 'a' || tag === 'area') && el.hasAttribute('href')));
    return { focusable, disabled };
  }

  const quoteJs = (text) => `'${String(text).replace(/[\\']/g, '\\$&').replace(/\n/g, '\\n')}'`;

  /**
   * A Playwright locator for `el`: getByTestId, getByRole with its name, or
   * getByText, when that finds it alone (`sameName(role, name)` and
   * `sameText(text)` count the page's elements that would match), else its
   * CSS selector. Never from a masked value.
   */
  function locatorFor(el, css, { sameName, sameText }) {
    if (!inMaskedArea(el)) {
      const testid = el.getAttribute('data-testid');
      if (usable(testid) && sameName.testid(testid) === 1) {
        return `page.getByTestId(${quoteJs(testid)})`;
      }
      const role = roleOf(el);
      const name = accessibleName(el);
      if (role && role !== 'presentation' && usable(name) && name.length <= 80 && sameName(role, name) === 1) {
        return `page.getByRole(${quoteJs(role)}, { name: ${quoteJs(name)}, exact: true })`;
      }
      const text = squash(el.textContent);
      if (usable(text) && text.length <= 80 && el.children.length === 0 && sameText(text) === 1) {
        return `page.getByText(${quoteJs(text)}, { exact: true })`;
      }
    }
    return `page.locator(${quoteJs(css)})`;
  }

  /** `text` cut to `max` characters, saying so. */
  function clip(text, max) {
    const value = String(text ?? '');
    return value.length > max ? `${value.slice(0, max)}… (${value.length - max} more characters)` : value;
  }

  /** The page's addresses in the replay's HTML: an image's blob: URL is the player's own, and its page address follows it. */
  function cleanHtml(html) {
    return String(html).replace(/blob:[^"'\s#)]*#/g, '').replace(/blob:[^"'\s)]+/g, 'blob:');
  }

  /**
   * Where the replay finds the node pinned (by rrweb's id) at the moment it
   * shows now: the node, or null when it is not on the page then.
   */
  function refind(mirror, id) {
    const node = id ? mirror.getNode(id) : null;
    return node && node.isConnected !== false && node.nodeType === 1 ? node : null;
  }

  /**
   * Two computed values that say the same: `rgb(0, 0, 0)` and `rgb(0,0,0)`,
   * or lengths within half a pixel (`31px` and `31.5px`: the live page and
   * the replay round sub-pixel layout differently).
   */
  const sameValue = (a, b) => {
    const [x, y] = [String(a ?? '').replace(/\s+/g, ''), String(b ?? '').replace(/\s+/g, '')];
    if (x === y) return true;
    const px = /^(-?[\d.]+)px$/;
    return px.test(x) && px.test(y) && Math.abs(Number(px.exec(x)[1]) - Number(px.exec(y)[1])) <= 0.5;
  };

  /**
   * The step whose element `id` was, recorded closest to `at` and within
   * `window` ms of it, from `styles` (the steps' recorded styles); or null.
   */
  function recordedStep(styles, id, at, window = 2000) {
    let best = null;
    for (const entry of styles) {
      if (entry.replayId === id && Math.abs(entry.at - at) <= window && (!best || Math.abs(entry.at - at) < Math.abs(best.at - at))) {
        best = entry;
      }
    }
    return best;
  }

  /** The recorded values next to the replay's, each marked when they differ. */
  function compareStyles(recorded, computed) {
    const given = Object.keys(recorded ?? {});
    const order = [...KEY_PROPERTIES.filter((p) => given.includes(p)), ...given.filter((p) => !KEY_PROPERTIES.includes(p))];
    return order.map((property) => [property, recorded[property]]).map(([property, value]) => ({
      property,
      recorded: value,
      replay: computed(property),
      differs: !sameValue(value, computed(property)),
    }));
  }

  /** The families in a computed `font-family`, unquoted. */
  function families(fontFamily) {
    return String(fontFamily ?? '')
      .split(',')
      .map((name) => name.trim().replace(/^["']|["']$/g, ''))
      .filter(Boolean);
  }

  /**
   * What the replay is missing that could style this element: the
   * stylesheets that did not come with it whose media match the recorded
   * page (`matches(media)`), and the web fonts its text asks for that did
   * not come, with the family the text falls back to.
   */
  function missingFor(missing, fontFamily, matches) {
    const sheets = (missing?.sheets ?? []).filter((sheet) => !sheet.media || matches(sheet.media));
    const lost = new Set((missing?.fonts ?? []).map((f) => f.toLowerCase()));
    const wanted = families(fontFamily);
    const fonts = wanted.filter((f) => lost.has(f.toLowerCase()));
    // The text shows in the first family before the lost ones that is not lost.
    const fallback = wanted.find((f) => !lost.has(f.toLowerCase())) ?? '';
    return { sheets, fonts: fonts.length > 0 && lost.has(wanted[0]?.toLowerCase()) ? fonts : [], fallback };
  }
  // </inspect-helpers>

  const panel = document.getElementById('replay');
  const pane = document.getElementById('inspect');
  const toggle = panel?.querySelector('.replay-inspect');
  const root = pane?.querySelector('.inspect-root');
  if (!panel || !pane || !toggle || !root) {
    return;
  }
  const emptyState = root.innerHTML;
  let stepStyles = [];
  try {
    stepStyles = JSON.parse(document.getElementById('step-styles')?.textContent || '[]');
  } catch {
    stepStyles = [];
  }

  /** An element, from a tag and its properties and children. */
  const h = (tag, props = {}, ...children) => {
    const el = document.createElement(tag);
    for (const [key, value] of Object.entries(props)) {
      if (value === undefined || value === null || value === false) {
        continue;
      }
      if (key === 'class') {
        el.className = value;
      } else if (key === 'text') {
        el.textContent = value;
      } else if (key.startsWith('on')) {
        el.addEventListener(key.slice(2), value);
      } else {
        el.setAttribute(key, value === true ? '' : value);
      }
    }
    el.append(...children.flat().filter((c) => c !== null && c !== undefined && c !== false));
    return el;
  };

  const copy = async (text, button) => {
    let ok = false;
    try {
      await navigator.clipboard.writeText(text);
      ok = true;
    } catch {
      const area = h('textarea', { class: 'visually-hidden' });
      area.value = text;
      document.body.append(area);
      area.select();
      try {
        ok = document.execCommand('copy');
      } catch {
        ok = false;
      }
      area.remove();
    }
    if (button) {
      // The icon turns to a tick for a moment; screen readers hear it.
      const icon = button.querySelector('.icon');
      button.querySelector('.inspect-copy-label').textContent = ok ? 'Copied' : 'Could not copy';
      icon.className = `icon ${ok ? 'i-check' : 'i-close'}`;
      setTimeout(() => {
        icon.className = 'icon i-copy';
        button.querySelector('.inspect-copy-label').textContent = '';
      }, 1500);
    }
  };

  panel.addEventListener('stepcast:player', (event) => {
    const player = event.detail;
    if (!player?.replayer) {
      return;
    }
    setUp(player);
  }, { once: true });

  function setUp(player) {
    const { replayer, stage } = player;
    const mirror = replayer.getMirror();
    const frame = () => replayer.iframe;
    const doc = () => frame()?.contentDocument ?? null;
    const win = () => frame()?.contentWindow ?? null;

    let on = false;
    /** Everything the inspector listens to while on; aborted when it goes off. */
    let listening = null;
    let layer = null;
    let hoverBox = null;
    let pinBox = null;
    let hovered = null;
    let pinnedId = 0;
    let pinnedNode = null;
    let pointer = null;
    let hoverFrame = 0;
    let unwatch = null;
    let refreshFrame = 0;
    let lastShown = null;
    let resizing = null;

    /** The frame's place in the stage, and its scale. */
    const geometry = () => {
      const iframe = frame();
      if (!iframe) {
        return null;
      }
      const box = iframe.getBoundingClientRect();
      const stageBox = stage.getBoundingClientRect();
      const scale = iframe.offsetWidth ? box.width / iframe.offsetWidth : 1;
      return { left: box.left - stageBox.left, top: box.top - stageBox.top, scale, frameLeft: box.left, frameTop: box.top };
    };

    /** The box model of `el`, in the page's CSS pixels: its border box and each edge's widths. */
    const boxModel = (el) => {
      const rect = el.getBoundingClientRect();
      const cs = win().getComputedStyle(el);
      const sides = (prefix, suffix = '') => ['top', 'right', 'bottom', 'left'].map((side) => Number.parseFloat(cs.getPropertyValue(`${prefix}-${side}${suffix}`)) || 0);
      return { rect, margin: sides('margin'), border: sides('border', '-width'), padding: sides('padding'), cs };
    };

    const makeBox = () => {
      const box = h('div', { class: 'inspect-box', hidden: true },
        h('div', { class: 'inspect-margin' }), h('div', { class: 'inspect-border' }),
        h('div', { class: 'inspect-padding' }), h('div', { class: 'inspect-content' }),
        h('div', { class: 'inspect-label' }));
      layer.append(box);
      return box;
    };

    const ring = (el, x, y, w, hgt, widths) => {
      el.style.transform = `translate(${x}px, ${y}px)`;
      el.style.width = `${Math.max(0, w)}px`;
      el.style.height = `${Math.max(0, hgt)}px`;
      el.style.borderWidth = widths.map((n) => `${Math.max(0, n)}px`).join(' ');
    };

    /** A short name for an element: `div#main.card.wide`. */
    const shortName = (el) => {
      const masked = inMaskedArea(el);
      const id = !masked && usable(el.getAttribute('id')) ? `#${el.getAttribute('id')}` : '';
      // Not rrweb's own `:hover`, which it sets to replay the pointer's hover.
      const classes = masked ? [] : pageValue('class', el.getAttribute('class')).split(/\s+/).filter((c) => c && !isMasked(c)).slice(0, 2);
      return `${tagOf(el)}${id}${classes.map((c) => `.${c}`).join('')}`;
    };

    /** Draws `box` around `el`: its margin, border, padding and content, and its label. */
    const draw = (box, el) => {
      if (!el || !el.isConnected || !win()) {
        box.hidden = true;
        return;
      }
      const g = geometry();
      const { rect, margin, border, padding } = boxModel(el);
      const s = g.scale;
      const x = g.left + rect.left * s;
      const y = g.top + rect.top * s;
      const [mt, mr, mb, ml] = margin.map((n) => n * s);
      const [bt, br, bb, bl] = border.map((n) => n * s);
      const [pt, pr, pb, pl] = padding.map((n) => n * s);
      const w = rect.width * s;
      const hh = rect.height * s;
      const [mEl, bEl, pEl, cEl, label] = box.children;
      ring(mEl, x - ml, y - mt, w + ml + mr, hh + mt + mb, [mt, mr, mb, ml]);
      ring(bEl, x, y, w, hh, [bt, br, bb, bl]);
      ring(pEl, x + bl, y + bt, w - bl - br, hh - bt - bb, [pt, pr, pb, pl]);
      ring(cEl, x + bl + pl, y + bt + pt, w - bl - br - pl - pr, hh - bt - bb - pt - pb, [0, 0, 0, 0]);
      label.textContent = `${shortName(el)}  ${Math.round(rect.width * 100) / 100} × ${Math.round(rect.height * 100) / 100}`;
      const above = y - mt - 24;
      label.style.transform = `translate(${Math.max(0, Math.round(x))}px, ${Math.round(above >= 0 ? above : y + hh + mb + 4)}px)`;
      box.hidden = false;
    };

    /** The element of the replayed page under the pointer at (clientX, clientY), or null. */
    const elementAt = (clientX, clientY) => {
      const g = geometry();
      const d = doc();
      if (!g || !d) {
        return null;
      }
      const el = d.elementFromPoint((clientX - g.frameLeft) / g.scale, (clientY - g.frameTop) / g.scale);
      return el && el.nodeType === 1 ? el : null;
    };

    const hover = () => {
      hoverFrame = 0;
      if (!pointer) {
        hoverBox.hidden = true;
        hovered = null;
        return;
      }
      const el = elementAt(pointer.x, pointer.y);
      if (el !== hovered || player.playing()) {
        hovered = el;
        draw(hoverBox, el);
      }
    };

    const onMove = (event) => {
      pointer = { x: event.clientX, y: event.clientY };
      if (!hoverFrame) {
        hoverFrame = requestAnimationFrame(hover);
      }
    };
    const onLeave = () => {
      pointer = null;
      if (!hoverFrame) {
        hoverFrame = requestAnimationFrame(hover);
      }
    };
    const onClick = (event) => {
      const el = elementAt(event.clientX, event.clientY);
      if (el) {
        pin(el, true);
      }
      event.preventDefault();
    };

    const openPane = () => {
      const tab = document.getElementById('devtools-tab-inspect');
      if (tab && tab.getAttribute('aria-selected') !== 'true') {
        tab.click();
      }
    };

    /** Pins `el`: the replay pauses, the pane shows it. */
    const pin = (el, fromReplay) => {
      const id = mirror.getId(el);
      pinnedId = id > 0 ? id : 0;
      pinnedNode = el;
      if (player.playing()) {
        player.pause();
      }
      // The pointer's outline steps aside until the pointer moves again.
      if (hoverBox) {
        hoverBox.hidden = true;
        hovered = null;
      }
      draw(pinBox, el);
      render(el);
      if (fromReplay) {
        openPane();
      }
    };

    const unpin = () => {
      pinnedId = 0;
      pinnedNode = null;
      if (pinBox) {
        pinBox.hidden = true;
      }
      root.innerHTML = emptyState;
    };

    /** The replay showed another moment: the pinned node, found again, or a note that it is gone. */
    const refresh = () => {
      refreshFrame = 0;
      if (!pinnedId) {
        if (hovered && hoverBox) draw(hoverBox, hovered.isConnected ? hovered : null);
        return;
      }
      const node = refind(mirror, pinnedId);
      if (!node) {
        pinBox.hidden = true;
        pinnedNode = null;
        gone();
        return;
      }
      draw(pinBox, node);
      // While playing, only the outline follows; the pane, once it stops.
      if (!player.playing() && (node !== pinnedNode || lastShown !== player.now())) {
        pinnedNode = node;
        render(node);
      }
    };

    const turnOn = () => {
      if (on) return;
      on = true;
      toggle.setAttribute('aria-pressed', 'true');
      listening = new AbortController();
      const { signal } = listening;
      layer = h('div', { class: 'inspect-layer' });
      stage.append(layer);
      hoverBox = makeBox();
      pinBox = makeBox();
      pinBox.classList.add('pinned');
      layer.addEventListener('pointermove', onMove, { signal });
      layer.addEventListener('pointerleave', onLeave, { signal });
      layer.addEventListener('click', onClick, { signal });
      document.addEventListener('keydown', (event) => {
        if (event.key === 'Escape' && !event.defaultPrevented) {
          if (pinnedId || pinnedNode) {
            unpin();
          } else {
            turnOff();
          }
          event.preventDefault();
        }
      }, { signal });
      unwatch = player.watch(() => {
        if (!refreshFrame) refreshFrame = requestAnimationFrame(refresh);
      });
      resizing = new ResizeObserver(() => {
        if (!refreshFrame) refreshFrame = requestAnimationFrame(refresh);
      });
      resizing.observe(stage);
    };

    const turnOff = () => {
      if (!on) return;
      on = false;
      toggle.setAttribute('aria-pressed', 'false');
      listening.abort();
      listening = null;
      unwatch?.();
      unwatch = null;
      resizing?.disconnect();
      resizing = null;
      cancelAnimationFrame(hoverFrame);
      cancelAnimationFrame(refreshFrame);
      hoverFrame = 0;
      refreshFrame = 0;
      layer.remove();
      layer = null;
      hoverBox = null;
      hovered = null;
      pointer = null;
      unpin();
      pinBox = null;
    };

    toggle.addEventListener('click', () => (on ? turnOff() : turnOn()));
    player.inspect = () => (on ? turnOff() : turnOn());

    // ── The pane ──

    /** Counts what `selector` matches in the replayed page; unmatched or invalid is 0. */
    const count = (selector) => {
      try {
        return doc().querySelectorAll(selector).length;
      } catch {
        return 0;
      }
    };

    /** How many elements of the page share a role and name, and a test id; for the locator. */
    const sameName = (role, name) => {
      let n = 0;
      const all = doc().querySelectorAll('*');
      if (all.length > 20000) return 0;
      for (const el of all) {
        if (roleOf(el) === role && accessibleName(el) === name && (n += 1) > 1) break;
      }
      return n;
    };
    sameName.testid = (value) => count(`[data-testid=${cssString(value)}]`);
    const sameText = (text) => {
      let n = 0;
      const all = doc().querySelectorAll('body *');
      if (all.length > 20000) return 0;
      for (const el of all) {
        if (el.children.length === 0 && squash(el.textContent) === text && (n += 1) > 1) break;
      }
      return n;
    };

    const section = (title, open, ...body) => h('details', { class: 'dt-section inspect-section', open }, h('summary', { text: title }), ...body);

    /** An icon button that copies `value`; it says Copied for a moment. */
    const copyButton = (label, value) => h('button', {
      type: 'button',
      class: 'dt-icon-button inspect-copy',
      title: label,
      'aria-label': label,
      onclick: (event) => copy(value, event.currentTarget),
    }, h('span', { class: 'icon i-copy', 'aria-hidden': 'true' }), h('span', { class: 'inspect-copy-label visually-hidden', role: 'status', text: '' }));

    /** One line of the tree for `node`: its start tag, or its text. */
    const treeLine = (node, current) => {
      if (node.nodeType === 3) {
        const text = squash(node.textContent);
        return text ? h('div', { class: 'dt-leaf inspect-text', text: short(text, 80) }) : null;
      }
      if (node.nodeType !== 1) {
        return null;
      }
      const masked = inMaskedArea(node);
      const every = Array.from(node.attributes ?? [])
        .map((a) => ({ name: a.name, value: pageValue(a.name, a.value) }))
        .filter((a) => a.name !== '_csstext' && !(a.name === 'class' && !a.value));
      const attrs = every.slice(0, 4);
      const start = h('span', { class: 'inspect-tag' }, `<${tagOf(node)}`,
        ...attrs.map((a) => h('span', {}, ' ', h('span', { class: 'dt-key', text: a.name }), '=', h('span', { class: 'dt-string', text: `"${short(masked && a.name !== 'class' ? '…' : a.value, 40)}"` }))),
        every.length > attrs.length ? ' …' : '', '>');
      const kids = Array.from(node.childNodes).filter((c) => c.nodeType === 1 || (c.nodeType === 3 && squash(c.textContent)));
      const row = h('div', { class: `dt-node inspect-node${node === current ? ' current' : ''}` });
      const lineEl = h('div', { class: 'inspect-line', tabindex: '0', role: 'treeitem', 'aria-selected': String(node === current) }, start);
      lineEl.addEventListener('click', () => pin(node, false));
      lineEl.addEventListener('keydown', (event) => {
        if (event.key === 'Enter') pin(node, false);
      });
      lineEl.addEventListener('pointerenter', () => hoverBox && draw(hoverBox, node));
      lineEl.addEventListener('pointerleave', () => hoverBox && (hoverBox.hidden = true));
      if (kids.length > 0) {
        const twisty = h('button', { type: 'button', class: 'dt-twisty', 'aria-expanded': 'false', 'aria-label': `Children of ${tagOf(node)}` });
        const holder = h('div', { class: 'dt-children', role: 'group', hidden: true });
        let filled = false;
        const expand = (yes) => {
          twisty.setAttribute('aria-expanded', String(yes));
          holder.hidden = !yes;
          if (yes && !filled) {
            filled = true;
            holder.append(...children(node, current));
          }
        };
        twisty.addEventListener('click', (event) => {
          event.stopPropagation();
          expand(twisty.getAttribute('aria-expanded') !== 'true');
        });
        lineEl.prepend(twisty);
        row.append(lineEl, holder);
        row.expand = expand;
      } else {
        row.append(lineEl);
      }
      return row;
    };

    /** `text` cut to `max` characters with an ellipsis, for a line of the tree. */
    const short = (text, max) => (text.length > max ? `${text.slice(0, max - 1)}…` : text);

    const MAX_CHILDREN = 60;
    /** The lines of `node`'s children, up to a limit; never the whole document. */
    const children = (node, current) => {
      const kids = Array.from(node.childNodes).filter((c) => c.nodeType === 1 || (c.nodeType === 3 && squash(c.textContent)));
      const lines = kids.slice(0, MAX_CHILDREN).map((kid) => treeLine(kid, current)).filter(Boolean);
      if (kids.length > MAX_CHILDREN) {
        lines.push(h('div', { class: 'dt-leaf dt-muted', text: `${kids.length - MAX_CHILDREN} more` }));
      }
      return lines;
    };

    /** The tree around `el`: its parent open on its siblings, and it open on its children. */
    const tree = (el) => {
      const parent = el.parentElement;
      const box = h('div', { class: 'dt-tree inspect-tree', role: 'tree', 'aria-label': 'Elements' });
      if (!parent) {
        const only = treeLine(el, el);
        only.expand?.(true);
        box.append(only);
        return box;
      }
      const top = treeLine(parent, el);
      top.expand(true);
      const mine = top.querySelector('.inspect-node.current');
      mine?.expand?.(true);
      box.append(top);
      return box;
    };

    const breadcrumb = (el) => {
      const chain = [];
      for (let node = el; node && node.nodeType === 1; node = node.parentElement) {
        chain.unshift(node);
      }
      const shown = chain.length > 6 ? [chain[0], null, ...chain.slice(-5)] : chain;
      return h('nav', { class: 'inspect-crumbs', 'aria-label': 'Ancestors' }, ...shown.map((node, i) => [
        i > 0 ? h('span', { class: 'dt-muted', 'aria-hidden': 'true', text: ' › ' }) : null,
        node ? h('button', { type: 'button', class: `inspect-crumb${node === el ? ' current' : ''}`, text: shortName(node), onclick: () => pin(node, false) }) : h('span', { class: 'dt-muted', text: '…' }),
      ]));
    };

    const kv = (rows) => h('dl', { class: 'dt-general inspect-kv' }, ...rows.flatMap(([k, v, cls]) => [h('dt', { text: k }), h('dd', { class: cls, text: v })]));

    /** The box model drawn as nested boxes, with each edge's width. */
    const boxDiagram = ({ rect, margin, border, padding }) => {
      const n = (v) => String(Math.round(v * 100) / 100);
      const layerBox = (name, sides, inner) => h('div', { class: `inspect-bm inspect-bm-${name}` },
        h('span', { class: 'inspect-bm-name', text: name }),
        h('span', { class: 'inspect-bm-top', text: n(sides[0]) }), h('span', { class: 'inspect-bm-right', text: n(sides[1]) }),
        h('span', { class: 'inspect-bm-bottom', text: n(sides[2]) }), h('span', { class: 'inspect-bm-left', text: n(sides[3]) }), inner);
      const cw = rect.width - border[1] - border[3] - padding[1] - padding[3];
      const ch = rect.height - border[0] - border[2] - padding[0] - padding[2];
      return h('div', { class: 'inspect-boxmodel', 'aria-label': 'Box model' },
        layerBox('margin', margin, layerBox('border', border, layerBox('padding', padding,
          h('div', { class: 'inspect-bm-content num', text: `${n(cw)} × ${n(ch)}` })))),
        h('p', { class: 'dt-muted inspect-at', text: `At ${n(rect.left)}, ${n(rect.top)} in the page's viewport, in CSS pixels.` }));
    };

    /** The CSS rules of the replayed page that match `el`, newest first, with their sheets. */
    const RULES_LIMIT = 40000;
    const matchedRules = (el) => {
      const w = win();
      const found = [];
      let visited = 0;
      const sourceOf = (sheet) => {
        const owner = sheet.ownerNode;
        if (!owner) return 'constructed sheet';
        const href = player.sheetSources?.get(mirror.getId(owner));
        if (href) return href;
        return tagOf(owner) === 'style' ? 'inline <style>' : `<${tagOf(owner)}>`;
      };
      const walk = (rules, source) => {
        for (const rule of rules) {
          if ((visited += 1) > RULES_LIMIT) return;
          if (rule.selectorText !== undefined) {
            try {
              if (el.matches(rule.selectorText)) {
                found.push({ selector: rule.selectorText, source, text: rule.style.cssText });
              }
            } catch {
              // A selector this browser does not know.
            }
          } else if (rule.cssRules && (rule.media === undefined || !rule.conditionText || w.matchMedia(rule.conditionText).matches)) {
            walk(rule.cssRules, source);
          }
        }
      };
      const d = doc();
      const sheets = [...Array.from(d.styleSheets), ...Array.from(d.adoptedStyleSheets ?? [])];
      for (const sheet of sheets) {
        if (visited > RULES_LIMIT) break;
        try {
          if (sheet.media?.mediaText && !w.matchMedia(sheet.media.mediaText).matches) continue;
          walk(sheet.cssRules, sourceOf(sheet));
        } catch {
          // A sheet it cannot read.
        }
      }
      return { rules: found.reverse(), complete: visited <= RULES_LIMIT };
    };

    const styleTable = (rows, filterText) => {
      const table = h('table', { class: 'dt-kv inspect-styles' });
      const body = h('tbody');
      for (const row of rows) {
        if (filterText && !row.property.includes(filterText) && !String(row.value).toLowerCase().includes(filterText)) continue;
        body.append(h('tr', { class: row.differs ? 'differs' : undefined },
          h('th', { scope: 'row', text: row.property }),
          h('td', {}, row.value, row.recorded !== undefined && row.differs ? h('div', { class: 'inspect-recorded', text: `Recorded: ${row.recorded}` }) : null)));
      }
      table.append(body);
      return table;
    };

    const gone = () => {
      root.replaceChildren(h('p', { class: 'empty', text: 'Not on the page at this moment.' }));
    };

    const MAX_TEXT = 300;
    const MAX_HTML = 4000;

    /** Shows `el` in the pane. */
    const render = (el) => {
      lastShown = player.now();
      const w = win();
      const { rect, margin, border, padding, cs } = boxModel(el);
      const masked = inMaskedArea(el);
      const css = selectorFor(el, count);
      const xpath = xpathFor(el);
      const locator = locatorFor(el, css, { sameName, sameText });
      const attrs = Array.from(el.attributes)
        .map((a) => ({ name: a.name, value: pageValue(a.name, a.value) }))
        .filter((a) => a.name !== '_csstext' && !(a.name === 'class' && !a.value));
      const recorded = recordedStep(stepStyles, pinnedId, player.now());
      const value = (property) => cs.getPropertyValue(property);
      const missing = missingFor(player.missing, value('font-family'), (media) => {
        try {
          return w.matchMedia(media).matches;
        } catch {
          return true;
        }
      });

      const notices = [];
      if (missing.sheets.length > 0) {
        notices.push(h('details', { class: 'inspect-notice' },
          h('summary', { text: `Styles may differ from the live page: ${missing.sheets.length === 1 ? 'a stylesheet' : `${missing.sheets.length} stylesheets`} did not come with the replay.` }),
          h('ul', {}, ...missing.sheets.slice(0, 20).map((sheet) => h('li', {}, h('code', { text: clip(sheet.url, 160) }), sheet.media ? ` (${sheet.media})` : '')))));
      }
      if (missing.fonts.length > 0) {
        notices.push(h('p', { class: 'inspect-notice', text: `The web font ${missing.fonts.map((f) => `“${f}”`).join(', ')} did not come with the replay, so this text shows in ${missing.fallback ? `“${missing.fallback}”` : 'a fallback font'}, and its size may differ.` }));
      }

      const keyRows = (recorded ? compareStyles(recorded.style, value) : KEY_PROPERTIES.map((property) => ({ property, value: value(property) })))
        .map((row) => ({ property: row.property, value: row.replay ?? row.value, recorded: row.recorded, differs: row.differs }));
      const allRows = Array.from(cs).sort().map((property) => ({ property, value: value(property) }));
      const allHolder = h('div', { class: 'inspect-all' });
      const filter = h('input', { type: 'search', class: 'dt-input inspect-filter', placeholder: 'Filter styles', 'aria-label': 'Filter the computed styles' });
      const drawAll = () => allHolder.replaceChildren(styleTable(allRows, filter.value.trim().toLowerCase()));
      filter.addEventListener('input', drawAll);
      const allSection = section(`All computed styles (${allRows.length})`, false, filter, allHolder);
      allSection.addEventListener('toggle', () => {
        if (allSection.open && !allHolder.firstChild) drawAll();
      });

      const rulesHolder = h('div', { class: 'inspect-rules' }, h('p', { class: 'dt-muted', text: 'Matching…' }));
      const rulesSection = section('Matched CSS rules', true, rulesHolder);

      const { focusable, disabled } = focusState(el);
      const aria = attrs.filter((a) => a.name.startsWith('aria-')).map((a) => [a.name, a.value]);
      // As the page shows it (innerText: one layout, once, on pinning).
      const text = squash(el.innerText ?? el.textContent);
      const recordedRect = recorded?.rect;
      const differsRect = recordedRect && ['x', 'y', 'width', 'height'].some((k, i) => Math.abs(recordedRect[i] - [rect.left, rect.top, rect.width, rect.height][i]) > 1);

      root.replaceChildren(
        h('div', { class: 'dt-toolbar inspect-toolbar' },
          h('span', { class: 'inspect-title' }, h('code', { text: shortName(el) }), h('span', { class: 'dt-muted num', text: ` ${Math.round(rect.width)} × ${Math.round(rect.height)}` })),
          h('span', { class: 'dt-spacer' }),
          h('button', { type: 'button', class: 'dt-icon-button', 'aria-label': 'Unpin (Esc)', title: 'Unpin (Esc)', onclick: unpin }, h('span', { class: 'icon i-close', 'aria-hidden': 'true' }))),
        h('div', { class: 'inspect-body' },
          ...notices,
          recorded ? h('p', { class: 'inspect-recorded-note', text: `Step ${recorded.step} acted on this element: the key styles below are as recorded in the live page${keyRows.some((r) => r.differs) || differsRect ? ', and marked where the replay differs' : ', and the replay matches them'}.` }) : null,
          breadcrumb(el),
          tree(el),
          section('Selectors', true, h('dl', { class: 'dt-general inspect-kv inspect-selectors' },
            ...[['CSS', css], ['XPath', xpath], ['Playwright', locator]].flatMap(([name, value]) => [
              h('dt', { text: name }),
              h('dd', { class: 'mono' }, h('span', { text: value }), copyButton(`Copy ${name === 'CSS' ? 'selector' : name}`, value)),
            ]),
            h('dt', { text: 'HTML' }),
            h('dd', {}, copyButton('Copy HTML', clip(cleanHtml(el.outerHTML), MAX_HTML))))),
          section(`Attributes (${attrs.length})`, true, attrs.length > 0
            ? h('table', { class: 'dt-kv' }, h('tbody', {}, ...attrs.map((a) => h('tr', {}, h('th', { scope: 'row', text: a.name }), h('td', { text: clip(cleanHtml(a.value), MAX_TEXT) })))))
            : h('p', { class: 'dt-muted', text: 'None' })),
          text ? section('Text', true, h('p', { class: 'inspect-textcontent', text: clip(text, MAX_TEXT) })) : null,
          section('Styles', true, styleTable(keyRows, '')),
          allSection,
          rulesSection,
          section('Box model', true, boxDiagram({ rect, margin, border, padding }),
            recordedRect ? h('p', { class: differsRect ? 'inspect-recorded' : 'dt-muted', text: `Recorded at step ${recorded.step}: ${recordedRect.map((n) => Math.round(n * 100) / 100).join(', ')} (x, y, width, height)` }) : null),
          section('Accessibility', true, kv([
            ['Role', roleOf(el) || 'none'],
            ['Name', masked ? MASK : accessibleName(el) || 'none'],
            ['Focusable', focusable ? 'yes' : 'no'],
            ['Disabled', disabled ? 'yes' : 'no'],
            ...aria,
          ]))),
      );
      // The rules after the first paint: on a page with a large stylesheet
      // they take longer than the rest.
      setTimeout(() => {
        if (pinnedNode !== el || !rulesHolder.isConnected) return;
        const { rules, complete } = matchedRules(el);
        rulesHolder.replaceChildren(
          ...(rules.length === 0 ? [h('p', { class: 'dt-muted', text: 'None' })] : rules.slice(0, 60).map((rule) => h('div', { class: 'inspect-rule' },
            h('div', { class: 'inspect-rule-head' }, h('code', { class: 'inspect-selector', text: clip(rule.selector, 200) }), h('span', { class: 'dt-muted inspect-source', text: clip(rule.source, 80) })),
            h('pre', { class: 'dt-pre', text: clip(rule.text.replace(/;\s*/g, ';\n'), 600) })))),
          rules.length > 60 ? h('p', { class: 'dt-muted', text: `${rules.length - 60} more` }) : null,
          complete ? null : h('p', { class: 'dt-muted', text: `Checked the first ${RULES_LIMIT.toLocaleString('en-US')} rules.` }),
        );
      }, 0);
    };
  }
})();
