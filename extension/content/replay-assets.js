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
//   family, weight, style and character range. An image in a stylesheet
//   rule counts only if an element outside masked parts of the page matches
//   the rule.
// The service worker reads each from the page's own copy through the
// debugger (src/replay-assets.js); nothing is ever fetched, from here or from
// the worker, so stepcast makes no request the page did not. Without the
// debugger the worker answers that it cannot read, and this stops asking.
// Each asset goes out as an rrweb custom event, `stepcast-asset`, among the
// page's other events. The host checks it (src/redact/replay/asset.rs) and
// the report's player puts it where the page used it (templates/replay.js).
//
// - Nothing inside an element marked `data-stepcast-mask` or
//   `data-stepcast-block` is read, at any depth: shadow roots and same-origin
//   frames inside such an element included.
// - At most MAX_ASSET_BYTES an asset and DOCUMENT_BUDGET_BYTES a document;
//   the worker and the host have budgets for the session too.
// - Work on stylesheets waits for the page to be idle, so recording does not
//   hold up the page's own scripts.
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
  const MAX_ASSET_BYTES = 2 * 1024 * 1024;
  /** The most bytes of assets one document sends. */
  const DOCUMENT_BUDGET_BYTES = 12 * 1024 * 1024;
  /** Assets read at once. */
  const MAX_READS = 4;
  /** An image of at most this many pixels is a tracking pixel, of no use to the replay. */
  const PIXEL_AREA = 4;
  /** Stylesheet rules one stylesheet has matched against the page at most. */
  const MAX_RULES_MATCHED = 500;
  /** The kinds of resource-timing entry that can be the page showing something. */
  const SHOWN_INITIATORS = new Set(['img', 'css', 'link', 'other', 'image', 'input', 'video']);
  const MASKED = '[data-stepcast-mask], [data-stepcast-block]';
  /** `url(…)`, quoted or not, escapes included; one of groups 1 to 3 is the URL. */
  const CSS_URL = /url\(\s*(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)'|((?:[^)"'\s\\]|\\.)*))\s*\)/gi;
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
  const unescape = (text) => text.replace(/\\(.)/g, '$1');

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

  /** Runs `job` when the page is idle, or soon. */
  const whenIdle = (job) =>
    typeof requestIdleCallback === 'function' ? requestIdleCallback(job, { timeout: 2000 }) : setTimeout(job, 0);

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

    /** Whether an element outside masked parts of the page matches `selector`. */
    const shown = (selector) => {
      const plain = String(selector).replace(DYNAMIC_SELECTOR, '').trim();
      if (!plain) return false;
      try {
        let checked = 0;
        for (const element of document.querySelectorAll(plain)) {
          if (!masked(element)) return true;
          if ((checked += 1) >= 50) return false;
        }
      } catch {
        // A selector this browser cannot match outside a stylesheet.
      }
      return false;
    };

    /** Asks for `url`, once. */
    function want(url, kind) {
      if (stopped || typeof url !== 'string' || !/^https?:\/\//i.test(url) || seen.has(url)) return;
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
      if (asset?.off) {
        // Nothing can be read without the debugger: no more asking.
        stop();
        return;
      }
      if (kind === 'style') {
        if (typeof asset?.text !== 'string' || asset.text.length > MAX_ASSET_BYTES) return;
        const text = absoluteCss(asset.text, href);
        if (!spend(text.length)) return;
        send({ url, type: 'text/css', text });
        scanStylesheet(text);
        return;
      }
      const data = typeof asset?.data === 'string' && asset.data.length > 0 ? asset.data : null;
      const size = data ? Math.floor((data.length * 3) / 4) : 0;
      if (!data || size > MAX_ASSET_BYTES || !spend(size)) return;
      send({ url, type: '', data });
    }

    function spend(bytes) {
      if (spent + bytes > DOCUMENT_BUDGET_BYTES) return false;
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
     * A stylesheet's text, when the page is idle: the images of the rules an
     * element outside masked parts of the page matches, and the fonts the
     * page uses.
     */
    function scanStylesheet(css) {
      if (!loadsSomething(css)) return;
      whenIdle(() => {
        if (!stopped) readStylesheet(css);
      });
    }

    function readStylesheet(css) {
      // A face the page uses: the first file it names, which the browser takes when it can.
      if (/@font-face/i.test(css)) {
        const faces = loadedFaces();
        for (const [, block] of css.matchAll(FONT_FACE)) {
          const key = faceKey(
            descriptor(block, 'font-family'),
            descriptor(block, 'font-weight'),
            descriptor(block, 'font-style'),
            descriptor(block, 'unicode-range'),
          );
          const [first] = cssUrls(descriptor(block, 'src'));
          if (first && faces.has(key)) want(first, 'asset');
        }
      }
      // Quick: nothing the page loaded, or all of it asked for already.
      const pending = new Set(cssUrls(css).filter((url) => !seen.has(url) && wasLoaded(url)));
      if (pending.size === 0) return;
      let sheet;
      try {
        sheet = new CSSStyleSheet();
        sheet.replaceSync(css);
      } catch {
        return;
      }
      let matched = 0;
      const walk = (rules) => {
        for (const rule of rules ?? []) {
          // Done once every image the stylesheet names is asked for.
          if (stopped || matched >= MAX_RULES_MATCHED || pending.size === 0) return;
          if (rule.selectorText !== undefined && rule.style) {
            const urls = cssUrls(rule.style.cssText).filter((url) => pending.has(url));
            if (urls.length > 0) {
              matched += 1;
              if (shown(rule.selectorText)) {
                for (const url of urls) {
                  pending.delete(url);
                  want(url, 'asset');
                }
              }
            }
          }
          // @media, @supports, @layer and nested rules.
          if (rule.cssRules) walk(rule.cssRules);
        }
      };
      walk(sheet.cssRules);
    }

    /** An <img>: the image it shows, once it has loaded. */
    function scanImage(element, attributes) {
      const consider = () => {
        // An SVG without a size of its own has no natural size either.
        const area = element.naturalWidth * element.naturalHeight;
        if (stopped || masked(element) || (area > 0 && area <= PIXEL_AREA)) return;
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
      scanStylesheet(get('_cssText'));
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
        if (!masked(mirror.getNode(node.id))) scanStylesheet(node.textContent);
      }
      if (Array.isArray(node.childNodes)) for (const child of node.childNodes) scanNode(child);
    }

    function scanRules(rules) {
      if (!Array.isArray(rules)) return;
      const css = rules.map((rule) => rule?.rule).filter(loadsSomething);
      if (css.length > 0) scanStylesheet(css.join('\n'));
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
          if (node?.parentNode?.nodeName === 'STYLE' && !masked(node)) scanStylesheet(change.value);
        }
      } else if (data.source === STYLE_SHEET_RULE) {
        scanRules(data.adds);
        scanStylesheet(data.replace ?? data.replaceSync);
      } else if (data.source === ADOPTED_STYLE_SHEET) {
        // A declaration set in a rule (STYLE_DECLARATION) names no selector
        // to match, so its images are not asked for.
        for (const style of data.styles ?? []) scanRules(style?.rules);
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
