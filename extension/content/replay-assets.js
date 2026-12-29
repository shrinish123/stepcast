// Injected into the top document of the recorded tab before content/replay.js,
// which runs what this defines. It makes the replay look like the page did
// when the report is opened offline: the report loads nothing from the
// network, so the images, fonts and stylesheets the page showed travel in the
// replay as data.
//
// For each rrweb event, it finds what the page displays from elsewhere:
// - an <img> that has loaded: the image it shows (currentSrc, from src or
//   srcset), unless it is a tracking pixel of a few pixels;
// - a stylesheet <link> rrweb could not read (another origin's, as web font
//   stylesheets are): its text, with its URLs made absolute;
// - in CSS and in an SVG <image>, a video poster or an image button: the
//   images and fonts the page loaded, not every URL a stylesheet names. The
//   browser's resource timing lists what the page loaded, except what another
//   origin's stylesheet loaded (web fonts, mostly); a web font counts as
//   loaded when the page's fonts (document.fonts) have a loaded face of its
//   family, weight, style and character range; faces are looked at again
//   each time the page's fonts finish loading. An image a stylesheet rule
//   names counts only if an element outside masked parts of the page shows
//   it: matches the rule, and its computed style uses the image.
// The service worker reads each from the response the page received while
// the debugger was attached (src/replay-assets.js). Nothing is fetched from
// here; the worker fetches again, without cookies, only a stylesheet the
// debugger has no response for (without the debugger, or loaded before it
// was attached). Without the debugger, or once images and fonts have spent
// their part of the session's budget, the worker says so, and this stops
// asking for them; once the whole budget is spent, for anything.
// Each asset goes out as an rrweb custom event, `stepcast-asset`, among the
// page's other events. The host checks it (src/redact/replay/asset.rs) and
// the report's player puts it where the page used it (templates/replay.js).
//
// - Nothing inside an element marked `data-stepcast-mask` or
//   `data-stepcast-block` is read, at any depth: shadow roots and same-origin
//   frames inside such an element included, and stylesheets such an element
//   holds or adopts.
// - At most MAX_ASSET_BYTES an asset and DOCUMENT_BUDGET_BYTES a document;
//   the worker and the host have budgets for the session too.
// - Work on stylesheets waits for the page to be idle and yields as soon as
//   the idle time is used up, so recording does not hold up the page.
//
// It runs in the extension's isolated world, as content/replay.js does: it
// adds `load` listeners to images, which change nothing the page sees.
(() => {
  if (globalThis.__stepcastReplayAssets) return;

  /** rrweb's numbers for the events and nodes this script looks at. */
  const FULL_SNAPSHOT = 2;
  const INCREMENTAL_SNAPSHOT = 3;
  const CUSTOM = 5;
  const MUTATION = 0;
  const STYLE_SHEET_RULE = 8;
  const ADOPTED_STYLE_SHEET = 15;
  const ELEMENT_NODE = 2;
  const TEXT_NODE = 3;

  /** The tag of the custom events that carry an asset. src/redact/replay/asset.rs reads it. */
  const TAG = 'stepcast-asset';
  /** The largest asset sent, in bytes. The host has the same limit (MAX_ASSET_BYTES). */
  const MAX_ASSET_BYTES = 1024 * 1024;
  /** The most bytes of assets one document sends. */
  const DOCUMENT_BUDGET_BYTES = 6 * 1024 * 1024;
  /** The part of it images and fonts leave to stylesheets, as the worker's STYLE_RESERVE_UNITS. */
  const STYLE_RESERVE_BYTES = 2 * 1024 * 1024;
  /** Assets asked for at once; the worker reads one at a time. */
  const MAX_READS = 2;
  /** An image of at most this many pixels is a tracking pixel, of no use to the replay. */
  const PIXEL_AREA = 4;
  /** Rules of one stylesheet that name an image the page loaded, looked at at most. */
  const MAX_RULES_MATCHED = 2000;
  /** Elements a rule matches that are looked at, at most, for whether they show its image. */
  const MAX_ELEMENTS_MATCHED = 20;
  /** Where an element's computed style can show an image. */
  const IMAGE_PROPERTIES = [
    'background-image',
    'border-image-source',
    'list-style-image',
    'mask-image',
    '-webkit-mask-image',
    'content',
    'cursor',
  ];
  /** A pseudo-element a rule can style, whose computed style getComputedStyle reads. */
  const PSEUDO_ELEMENT = /::?(before|after|marker|first-line|first-letter|placeholder|backdrop|file-selector-button)\b/i;
  /** The kinds of resource-timing entry that can be the page showing something. */
  const SHOWN_INITIATORS = new Set(['img', 'css', 'link', 'other', 'image', 'input', 'video']);
  const MASKED = '[data-stepcast-mask], [data-stepcast-block]';
  /** `url(…)`, quoted or not, escapes included; one of groups 1 to 3 is the URL. */
  const CSS_URL = /url\(\s*(?:"((?:[^"\\\n]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*)"|'((?:[^'\\\n]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*)'|((?:[^)"'\s\\]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*))\s*\)/gi;
  /** `@import "…"`, which CSS_URL does not see; group 1 or 2 is the URL. */
  const CSS_IMPORT = /@import\s+(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)')/gi;
  /** `image-set(…)`, whose images can be plain strings; group 1 is what is in it. */
  const IMAGE_SET = /(?:-webkit-)?image-set\(((?:[^()]|\([^()]*\))*)\)/gi;
  const CSS_STRING = /"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)'/g;
  /** An `@font-face` rule; group 1 is what is in its braces. */
  const FONT_FACE = /@font-face\s*\{([^}]*)\}/gi;
  /** Pseudo-elements and states no element matches when nobody hovers or types. */
  const DYNAMIC_SELECTOR = /::?(?:before|after|first-line|first-letter|marker|placeholder|selection|backdrop|file-selector-button|-webkit-[\w-]+|-moz-[\w-]+)|:(?:hover|focus|focus-visible|focus-within|active|visited|target)\b/gi;

  /** A CSS string or URL token's text, its escapes undone (`a\).png` is `a).png`). */
  /** A CSS escape: a hex code point and the space that may end it, or another character. */
  const CSS_ESCAPE = /\\(?:([0-9A-Fa-f]{1,6})[ \t\r\n\f]?|([^\n0-9A-Fa-f]))/g;
  const decodeEscape = (_, hex, c) => {
    if (!hex) return c;
    const code = Number.parseInt(hex, 16);
    return String.fromCodePoint(code === 0 || code > 0x10ffff ? 0xfffd : code);
  };
  const unescape = (text) => text.replace(CSS_ESCAPE, decodeEscape);

  /** The URLs in a piece of CSS, as the browser reads them. */
  function cssUrls(css) {
    if (typeof css !== 'string' || !/url\(|@import|image-set\(/i.test(css)) return [];
    const urls = [];
    for (const match of css.matchAll(CSS_URL)) urls.push(match[1] ?? match[2] ?? match[3]);
    for (const match of css.matchAll(CSS_IMPORT)) urls.push(match[1] ?? match[2]);
    for (const [, inside] of css.matchAll(IMAGE_SET)) {
      for (const match of inside.replace(CSS_URL, '').matchAll(CSS_STRING)) urls.push(match[1] ?? match[2]);
    }
    return urls.filter(Boolean).map(unescape);
  }

  /** `css` with its relative URLs made absolute against `base`, as rrweb does for the stylesheets it reads. */
  function absoluteCss(css, base) {
    if (typeof css !== 'string' || !/url\(|@import|image-set\(/i.test(css)) return css;
    const absolute = (url) => {
      const text = unescape(url);
      if (/^(data:|#|[a-z][a-z0-9+.-]*:)/i.test(text)) return url;
      try {
        return new URL(text, base).href.replace(/["\\\n]/g, (c) => `\\${c}`);
      } catch {
        return url;
      }
    };
    return css
      .replace(CSS_URL, (whole, double, single, bare) => {
        const url = double ?? single ?? bare ?? '';
        const made = absolute(url);
        return made === url ? whole : `url("${made}")`;
      })
      .replace(CSS_IMPORT, (whole, double, single) => {
        const url = double ?? single;
        const made = absolute(url);
        return made === url ? whole : `@import "${made}"`;
      })
      .replace(IMAGE_SET, (whole, inside) =>
        whole.replace(
          inside,
          inside.replace(CSS_STRING, (string, double, single) => {
            const url = double ?? single;
            const made = absolute(url);
            return made === url ? string : `"${made}"`;
          }),
        ),
      );
  }

  /**
   * The URLs of a srcset, as written. A URL ends at whitespace; commas at its
   * end end the candidate, so a data: URL's comma does not split it.
   * templates/replay.js reads srcsets the same way.
   */
  function srcsetUrls(srcset) {
    const urls = [];
    if (typeof srcset !== 'string') return urls;
    let i = 0;
    while (i < srcset.length) {
      while (i < srcset.length && /[\s,]/.test(srcset[i])) i += 1;
      let end = i;
      while (end < srcset.length && !/\s/.test(srcset[end])) end += 1;
      let url = srcset.slice(i, end);
      i = end;
      if (url.endsWith(',')) {
        url = url.replace(/,+$/, '');
      } else {
        let depth = 0;
        while (i < srcset.length && !(srcset[i] === ',' && depth === 0)) {
          if (srcset[i] === '(') depth += 1;
          else if (srcset[i] === ')') depth -= 1;
          i += 1;
        }
      }
      if (url) urls.push(url);
    }
    return urls;
  }

  /** A font face's family, weight, style and character range, as one string to compare. */
  function faceKey(family, weight, style, range) {
    const unquoted = String(family ?? '').replace(/["']/g, '').trim().toLowerCase();
    const weights = { normal: '400', bold: '700' };
    const weightText = String(weight || 'normal').trim().toLowerCase();
    const styleText = String(style || 'normal').trim().toLowerCase().split(/\s+/)[0];
    return `${unquoted}|${weights[weightText] ?? weightText}|${styleText}|${unicodeRanges(range)}`;
  }

  /** A unicode-range as its ranges in numbers (`U+0-FF, U+131` and `U+0000-00FF,U+0131` agree). */
  function unicodeRanges(range) {
    const ranges = [];
    for (const part of String(range || 'U+0-10FFFF').split(',')) {
      const match = /u\+([0-9a-f?]+)(?:-([0-9a-f]+))?/i.exec(part.trim());
      if (!match) continue;
      const start = parseInt(match[1].replace(/\?/g, '0'), 16);
      const end = match[2] ? parseInt(match[2], 16) : parseInt(match[1].replace(/\?/g, 'f'), 16);
      ranges.push(`${start}-${end}`);
    }
    return ranges.join(',');
  }

  /** The value of `property` in the declarations of an @font-face rule. */
  function descriptor(block, property) {
    return new RegExp(`(?:^|;|\\s)${property}\\s*:\\s*([^;]*)`, 'i').exec(block)?.[1]?.trim() ?? '';
  }

  /** Whether two URLs name the same resource, as the browser resolves them. */
  function sameUrl(a, b) {
    try {
      return new URL(a, document.baseURI).href === new URL(b, document.baseURI).href;
    } catch {
      return false;
    }
  }

  /**
   * Whether `node` is in an element marked to be masked or blocked, across
   * shadow roots and the frames of this origin it is in.
   */
  function masked(node) {
    // A DOM element's nodeType, 1, is not rrweb's ELEMENT_NODE.
    let current = node?.nodeType === 1 ? node : node?.parentElement;
    for (let depth = 0; current && depth < 64; depth += 1) {
      if (current.closest?.(MASKED)) return true;
      const root = current.getRootNode?.();
      if (root && root !== current && root.host) {
        current = root.host;
        continue;
      }
      try {
        current = (root ?? current.ownerDocument)?.defaultView?.frameElement ?? null;
      } catch {
        current = null;
      }
    }
    return false;
  }

  /** Whether the attributes of a serialized element mark it masked or blocked. */
  function marked(attributes) {
    for (const name in attributes) if (/^data-stepcast-(mask|block)$/i.test(name)) return true;
    return false;
  }

  /** Whether CSS text names anything to load. */
  const loadsSomething = (css) => typeof css === 'string' && /url\(|@import|image-set\(/i.test(css);

  /** Runs `job(deadline)` when the page is idle, or soon (then with no deadline). */
  const whenIdle = (job) =>
    typeof requestIdleCallback === 'function' ? requestIdleCallback(job, { timeout: 2000 }) : setTimeout(() => job(null), 0);

  /** The selectors of a selector list, split at its top-level commas. */
  function selectors(list) {
    const parts = [];
    let depth = 0;
    let from = 0;
    for (let i = 0; i < list.length; i += 1) {
      const c = list[i];
      if (c === '(' || c === '[') depth += 1;
      else if (c === ')' || c === ']') depth -= 1;
      else if (c === ',' && depth === 0) {
        parts.push(list.slice(from, i));
        from = i + 1;
      }
    }
    parts.push(list.slice(from));
    return parts.map((part) => part.trim()).filter(Boolean);
  }

  /**
   * The rules of `css` that name any of `urls` (outside @font-face), as
   * `{selector, urls}`, found around each URL without parsing the whole
   * stylesheet: a rule's selector is what comes between the end of the
   * rule or block before it and its `{`.
   */
  function rulesNaming(css, urls) {
    const bySelector = new Map();
    CSS_URL.lastIndex = 0;
    for (const match of css.matchAll(CSS_URL)) {
      const url = unescape(match[1] ?? match[2] ?? match[3] ?? '');
      if (!urls.has(url)) continue;
      const open = css.lastIndexOf('{', match.index);
      if (open < 0 || css.lastIndexOf('}', match.index) > open) continue;
      const start = Math.max(css.lastIndexOf('}', open), css.lastIndexOf('{', open - 1), css.lastIndexOf(';', open)) + 1;
      const selector = css.slice(start, open).replace(/\/\*[\s\S]*?\*\//g, '').trim();
      if (!selector || selector.startsWith('@')) continue;
      if (!bySelector.has(selector)) bySelector.set(selector, new Set());
      bySelector.get(selector).add(url);
    }
    return [...bySelector].map(([selector, named]) => ({ selector, urls: [...named] }));
  }

  /**
   * Starts collecting the assets of the document rrweb records with `mirror`,
   * reading each with `request(url, kind)` (which resolves to `{text}`,
   * `{data}`, `{off: true}` when nothing can be read, or null) and sending it
   * with `emit` as an rrweb event. Returns `scan(event)`, to call with each
   * event rrweb emits, and `stop()`.
   */
  function create({ mirror, emit, request }) {
    const controller = new AbortController();
    /** URLs asked for already, sent or not. */
    const seen = new Set();
    const queue = [];
    let active = 0;
    let spent = 0;
    let stopped = false;
    /** Whether images and fonts are no longer asked for (stylesheets still are). */
    let assetsOff = false;
    /** The <link> elements whose stylesheets are asked for, by URL. */
    const links = new Map();

    /**
     * The resources the page showed, by URL: resource timing's buffer, then
     * each one as it comes. One that failed (a 404) is left out; another
     * origin's status reads 0, and counts. Fetches and scripts are not
     * something the page shows.
     */
    const loaded = new Set();
    const counts = (entry) => SHOWN_INITIATORS.has(entry.initiatorType) && !(entry.responseStatus >= 400);
    const note = (entry) => {
      if (counts(entry)) loaded.add(entry.name);
    };
    let observer = null;
    try {
      for (const entry of performance.getEntriesByType('resource')) note(entry);
      observer = new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) note(entry);
      });
      observer.observe({ type: 'resource', buffered: true });
    } catch {
      // No resource timing: only <img> and stylesheet links are read.
    }
    const wasLoaded = (url) => {
      try {
        const href = new URL(url, document.baseURI).href;
        return loaded.has(href) || performance.getEntriesByName(href, 'resource').some(counts);
      } catch {
        return false;
      }
    };

    /** The faces of the page's fonts that loaded, by faceKey, as they are now. */
    const loadedFaces = () => {
      const keys = new Set();
      try {
        document.fonts.forEach((face) => {
          if (face.status === 'loaded') keys.add(faceKey(face.family, face.weight, face.style, face.unicodeRange));
        });
      } catch {
        // No FontFaceSet.
      }
      return keys;
    };

    /**
     * Which of `urls`, named in a rule for `selector`, an element of `root`
     * outside masked parts of the page shows: it matches the rule (with no
     * one hovering or typing), and its computed style, or its pseudo-element's,
     * uses the image. A rule the cascade overrides shows nothing.
     */
    const shownBy = (selector, urls, root) => {
      const shown = new Set();
      const hrefs = new Map(urls.map((url) => [url, new URL(url, document.baseURI).href]));
      for (const part of selectors(selector)) {
        const pseudo = PSEUDO_ELEMENT.exec(part)?.[1];
        const plain = part.replace(DYNAMIC_SELECTOR, '').trim();
        if (!plain) continue;
        let elements;
        try {
          elements = root.querySelectorAll(plain);
        } catch {
          // A selector this browser cannot match outside a stylesheet.
          continue;
        }
        let checked = 0;
        for (const element of elements) {
          if ((checked += 1) > MAX_ELEMENTS_MATCHED) break;
          if (masked(element)) continue;
          let style;
          try {
            style = getComputedStyle(element, pseudo ? `::${pseudo}` : null);
          } catch {
            continue;
          }
          const used = IMAGE_PROPERTIES.map((property) => style.getPropertyValue(property)).join(' ');
          for (const [url, href] of hrefs) if (used.includes(href)) shown.add(url);
          if (shown.size === urls.length) return shown;
        }
      }
      return shown;
    };

    /** The @font-face rules seen, by their first file, and the face each is. */
    const faces = new Map();
    /** Asks for the file of each face seen that the page's fonts have loaded. */
    const checkFaces = () => {
      if (stopped || faces.size === 0) return;
      const loadedNow = loadedFaces();
      for (const [url, key] of faces) if (!seen.has(url) && loadedNow.has(key)) want(url, 'asset');
    };
    try {
      document.fonts.addEventListener('loadingdone', checkFaces, { signal: controller.signal });
    } catch {
      // No FontFaceSet: faces are looked at when their stylesheet is.
    }

    /** The stylesheets rrweb's constructed sheets (styleId) belong to: their root and owner. */
    const constructed = new Map();

    /** Asks for `url`, once. */
    function want(url, kind) {
      if (stopped || (assetsOff && kind !== 'style') || typeof url !== 'string' || !/^https?:\/\//i.test(url) || seen.has(url)) return;
      seen.add(url);
      queue.push({ url, kind });
      pump();
    }

    function pump() {
      while (!stopped && active < MAX_READS && queue.length > 0) {
        const job = queue.shift();
        active += 1;
        read(job)
          .catch(() => {})
          .finally(() => {
            active -= 1;
            pump();
          });
      }
    }

    /** Reads an asset and sends it, if it fits. */
    async function read({ url, kind }) {
      const href = new URL(url, document.baseURI).href;
      let asset = null;
      try {
        asset = await request(href, kind);
      } catch {
        // The worker is gone, or could not read it.
      }
      if (stopped) return;
      if (asset?.full) {
        // Past the budget: no more asking.
        stop();
        return;
      }
      if (asset?.off) {
        // No image or font can be read without the debugger, or past their part of the budget.
        assetsOff = true;
        for (let i = queue.length - 1; i >= 0; i -= 1) if (queue[i].kind !== 'style') queue.splice(i, 1);
        return;
      }
      // The worker keeps what it read, and the event names it by a token.
      if (kind === 'style') {
        if (typeof asset?.text !== 'string' || asset.text.length > MAX_ASSET_BYTES) return;
        // Made absolute by the worker.
        const text = asset.text;
        // One the host has already is only read for what it names.
        if (!asset.again) {
          if (asset.token === undefined || !spend(text.length, kind)) return;
          send({ url, type: 'text/css', token: asset.token });
        }
        const link = links.get(url);
        scanStylesheet(text, link?.getRootNode?.() ?? document, link ?? null);
        return;
      }
      const size = Number(asset?.size);
      if (asset?.token === undefined || !(size > 0) || size > MAX_ASSET_BYTES || !spend(size, kind)) return;
      send({ url, type: '', token: asset.token });
    }

    function spend(bytes, kind) {
      const budget = kind === 'style' ? DOCUMENT_BUDGET_BYTES : DOCUMENT_BUDGET_BYTES - STYLE_RESERVE_BYTES;
      if (spent + bytes > budget) return false;
      spent += bytes;
      return true;
    }

    function send(payload) {
      if (!stopped) emit({ type: CUSTOM, data: { tag: TAG, payload }, timestamp: Date.now() });
    }

    /** The images the page loaded among the URLs of an element's own CSS (its `style`). */
    function scanOwnCss(css) {
      for (const url of cssUrls(css)) if (wasLoaded(url)) want(url, 'asset');
    }

    /**
     * A stylesheet's text, of `root` (a document or shadow root), held or
     * adopted by `owner`: the fonts the page uses now, and, when the page is
     * idle, the images of its rules that an element outside masked parts of
     * the page shows. Nothing, if `owner` is masked.
     */
    function scanStylesheet(css, root = document, owner = null) {
      if (!loadsSomething(css) || (owner && masked(owner))) return;
      if (/@font-face/i.test(css)) {
        for (const [, block] of css.matchAll(FONT_FACE)) {
          const [first] = cssUrls(descriptor(block, 'src'));
          if (first && !faces.has(first)) {
            const key = faceKey(
              descriptor(block, 'font-family'),
              descriptor(block, 'font-weight'),
              descriptor(block, 'font-style'),
              descriptor(block, 'unicode-range'),
            );
            faces.set(first, key);
          }
        }
        checkFaces();
      }
      // Quick: nothing the page loaded, or all of it asked for already.
      const pending = new Set(cssUrls(css).filter((url) => !seen.has(url) && !faces.has(url) && wasLoaded(url)));
      if (pending.size === 0) return;
      const rules = rulesNaming(css, pending).slice(0, MAX_RULES_MATCHED);
      let next = 0;
      const work = (deadline) => {
        if (stopped) return;
        // Without a deadline (no requestIdleCallback), a few rules a turn.
        const until = deadline ? () => deadline.timeRemaining() > 1 : ((n) => () => (n -= 1) > 0)(25);
        while (next < rules.length && until()) {
          const { selector, urls } = rules[next];
          next += 1;
          const open = urls.filter((url) => !seen.has(url));
          if (open.length > 0) for (const url of shownBy(selector, open, root)) want(url, 'asset');
        }
        if (next < rules.length) whenIdle(work);
      };
      whenIdle(work);
    }

    /** An <img>: the image it shows, once it has loaded. */
    function scanImage(element, attributes) {
      const consider = () => {
        // An SVG without a size of its own has no natural size either.
        // A broken image has no natural size; an SVG without a size of its own has 300 by 150.
        const area = element.naturalWidth * element.naturalHeight;
        if (stopped || masked(element) || area <= PIXEL_AREA) return;
        const current = element.currentSrc;
        if (!current) return;
        // As rrweb wrote it, so the URL the host redacts is the replay's.
        const written = [attributes.src, ...srcsetUrls(attributes.srcset)].find(
          (url) => typeof url === 'string' && sameUrl(url, current),
        );
        want(written ?? current, 'asset');
      };
      if (element.complete) consider();
      else element.addEventListener?.('load', consider, { once: true, signal: controller.signal });
    }

    /** A stylesheet <link>: its text, when rrweb could not read it. */
    function scanLink(element, href) {
      const consider = () => {
        if (stopped || masked(element)) return;
        try {
          if (!element.sheet) return;
          void element.sheet.cssRules;
        } catch {
          links.set(href, element);
          want(href, 'style');
        }
      };
      if (element.sheet) consider();
      else element.addEventListener?.('load', consider, { once: true, signal: controller.signal });
    }

    /** Whether a serialized element can show something from elsewhere, before any lookup in the page. */
    function mayShow(tag, attributes) {
      if (tag === 'img') return typeof attributes.src === 'string' || typeof attributes.srcset === 'string';
      if (tag === 'link') return typeof attributes.href === 'string' || loadsSomething(attributes._cssText);
      if (loadsSomething(attributes.style) || loadsSomething(attributes._cssText)) return true;
      if (tag === 'image' || tag === 'feimage') return 'href' in attributes || 'xlink:href' in attributes;
      return (tag === 'video' && 'poster' in attributes) || (tag === 'input' && 'src' in attributes) || 'background' in attributes;
    }

    /** One serialized element, as rrweb wrote it in a snapshot, an added node or changed attributes. */
    function scanElement(id, tagName, attributes) {
      const tag = typeof tagName === 'string' ? tagName.toLowerCase() : '';
      if (tag && !mayShow(tag, attributes)) return;
      const element = mirror.getNode(id);
      if (!element) return;
      const name = tag || String(element.tagName ?? '').toLowerCase();
      if (!tag && !mayShow(name, attributes)) return;
      if (masked(element)) return;
      const get = (key) => (typeof attributes[key] === 'string' ? attributes[key] : null);
      if (name === 'img' && (get('src') !== null || get('srcset') !== null)) {
        scanImage(element, {
          src: get('src') ?? element.getAttribute?.('src'),
          srcset: get('srcset') ?? element.getAttribute?.('srcset'),
        });
      }
      const rel = get('rel') ?? element.getAttribute?.('rel') ?? '';
      if (name === 'link' && /(^|\s)stylesheet(\s|$)/i.test(rel) && get('href') && !('_cssText' in attributes)) {
        scanLink(element, get('href'));
      }
      scanOwnCss(get('style'));
      scanStylesheet(get('_cssText'), element.getRootNode?.() ?? document, element);
      const pointed = [
        (name === 'image' || name === 'feimage') && (get('href') ?? get('xlink:href')),
        name === 'video' && get('poster'),
        name === 'input' && get('src'),
        get('background'),
      ];
      for (const url of pointed) if (url && wasLoaded(url)) want(url, 'asset');
    }

    /** A serialized node and the nodes in it, skipping what is masked. */
    function scanNode(node) {
      if (!node || typeof node !== 'object') return;
      if (node.type === ELEMENT_NODE) {
        if (marked(node.attributes)) return;
        scanElement(node.id, node.tagName, node.attributes ?? {});
      } else if (node.type === TEXT_NODE && node.isStyle && loadsSomething(node.textContent)) {
        const owner = mirror.getNode(node.id)?.parentNode ?? null;
        if (owner) scanStylesheet(node.textContent, owner.getRootNode?.() ?? document, owner);
      }
      if (Array.isArray(node.childNodes)) for (const child of node.childNodes) scanNode(child);
    }

    /** Rules inserted into or adopted with a stylesheet of `root`, held by `owner`. */
    function scanRules(rules, root, owner) {
      if (!Array.isArray(rules) || !root) return;
      const css = rules.map((rule) => rule?.rule).filter(loadsSomething);
      if (css.length > 0) scanStylesheet(css.join('\n'), root, owner);
    }

    /**
     * The root and owner of the node rrweb names `id` holding stylesheets:
     * a document, a shadow root, its host, or a <style> or <link>.
     */
    function ownerOf(id) {
      const node = mirror.getNode(id);
      if (!node) return null;
      if (node.nodeType === 9) return { root: node, owner: null };
      if (node.nodeType === 11) return { root: node, owner: node.host ?? null };
      if (node.shadowRoot) return { root: node.shadowRoot, owner: node };
      return { root: node.getRootNode?.() ?? document, owner: node };
    }

    function scan(event) {
      if (stopped || !event || typeof event !== 'object') return;
      const data = event.data ?? {};
      if (event.type === FULL_SNAPSHOT) {
        scanNode(data.node);
        return;
      }
      if (event.type !== INCREMENTAL_SNAPSHOT) return;
      if (data.source === MUTATION) {
        for (const add of data.adds ?? []) scanNode(add?.node);
        for (const change of data.attributes ?? []) {
          if (change?.attributes) scanElement(change.id, null, change.attributes);
        }
        for (const change of data.texts ?? []) {
          if (!loadsSomething(change?.value)) continue;
          const node = mirror.getNode(change.id);
          const owner = node?.parentNode;
          if (owner?.nodeName === 'STYLE') scanStylesheet(change.value, owner.getRootNode?.() ?? document, owner);
        }
      } else if (data.source === STYLE_SHEET_RULE) {
        // A constructed stylesheet's rules belong where it was adopted; one
        // not known to be adopted anywhere is left alone.
        const where = data.styleId !== undefined ? constructed.get(data.styleId) : ownerOf(data.id);
        if (!where) return;
        scanRules(data.adds, where.root, where.owner);
        const replaced = data.replace ?? data.replaceSync;
        if (replaced) scanStylesheet(replaced, where.root, where.owner);
      } else if (data.source === ADOPTED_STYLE_SHEET) {
        // A declaration set in a rule (STYLE_DECLARATION) names no selector
        // to match, so its images are not asked for.
        const where = ownerOf(data.id);
        if (!where) return;
        for (const id of data.styleIds ?? []) constructed.set(id, where);
        for (const style of data.styles ?? []) scanRules(style?.rules, where.root, where.owner);
      }
    }

    function stop() {
      stopped = true;
      queue.length = 0;
      controller.abort();
      observer?.disconnect();
    }

    return { scan, stop };
  }

  create.absoluteCss = absoluteCss;
  create.srcsetUrls = srcsetUrls;
  globalThis.__stepcastReplayAssets = create;
})();
