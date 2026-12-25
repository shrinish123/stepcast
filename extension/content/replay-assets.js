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
// - in CSS (stylesheets, `style` attributes, inserted rules) and in an SVG
//   <image>, a video poster or an image button: the images and fonts the page
//   has loaded, not every URL a stylesheet names. The browser's resource
//   timing lists what the page loaded, except what another origin's
//   stylesheet loaded (web fonts, mostly); a web font counts as loaded when
//   the page's fonts (document.fonts) have a loaded face of its family,
//   weight, style and character range.
// The service worker reads each (src/replay-assets.js: the page's own copy
// through the debugger, or its own request, which the tab's network and
// console logs do not see; a request from here would show in them as the
// page's), and this sends it as an rrweb custom event, `stepcast-asset`,
// among the page's other events. The host checks it
// (src/redact/replay/asset.rs) and the report's player puts it where the
// page used it (templates/replay.js).
//
// What it asks for, and what it never does:
// - Only what the page loaded itself, so the worker's request (when the
//   page's copy is not to be had) goes where the page's went. A same-origin
//   <img> the worker cannot read is drawn onto a canvas instead.
// - Nothing inside an element marked `data-stepcast-mask` or
//   `data-stepcast-block` is read, at any depth, shadow roots included. (A
//   class's background image in a stylesheet belongs to no element and can
//   be embedded; mark content images in a masked element as <img> or inline
//   style to keep them out.)
// - At most MAX_ASSET_BYTES an asset and DOCUMENT_BUDGET_BYTES a document;
//   the worker and the host have budgets for the session too.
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
  const STYLE_DECLARATION = 13;
  const ADOPTED_STYLE_SHEET = 15;
  const ELEMENT_NODE = 2;
  const TEXT_NODE = 3;

  /** The tag of the custom events that carry an asset. src/redact/replay_asset.rs reads it. */
  const TAG = 'stepcast-asset';
  /** The largest asset sent, in bytes. The host has the same limit (MAX_ASSET_BYTES). */
  const MAX_ASSET_BYTES = 2 * 1024 * 1024;
  /** The most bytes of assets one document sends. */
  const DOCUMENT_BUDGET_BYTES = 12 * 1024 * 1024;
  /** Assets read at once. */
  const MAX_FETCHES = 4;
  /** An image of at most this many pixels is a tracking pixel, of no use to the replay. */
  const PIXEL_AREA = 4;
  const MASKED = '[data-stepcast-mask], [data-stepcast-block]';
  /** `url(…)`, quoted or not; one of groups 1 to 3 is the URL. */
  const CSS_URL = /url\(\s*(?:"([^"]*)"|'([^']*)'|([^)"'\s]*))\s*\)/gi;
  /** `@import "…"`, which CSS_URL does not see; group 1 or 2 is the URL. */
  const CSS_IMPORT = /@import\s+(?:"([^"]*)"|'([^']*)')/gi;
  /** An `@font-face` rule; group 1 is what is in its braces. */
  const FONT_FACE = /@font-face\s*\{([^}]*)\}/gi;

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
    const text = String(range || 'U+0-10FFFF');
    const ranges = [];
    for (const part of text.split(',')) {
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

  /** The URLs in a piece of CSS, as written. */
  function cssUrls(css) {
    if (typeof css !== 'string' || !/url\(|@import/i.test(css)) return [];
    const urls = [];
    for (const match of css.matchAll(CSS_URL)) urls.push(match[1] ?? match[2] ?? match[3]);
    for (const match of css.matchAll(CSS_IMPORT)) urls.push(match[1] ?? match[2]);
    return urls.filter(Boolean);
  }

  /** `css` with its relative URLs made absolute against `base`, as rrweb does for the stylesheets it reads. */
  function absoluteCss(css, base) {
    const absolute = (url) => {
      if (/^(data:|#)/i.test(url)) return url;
      try {
        return new URL(url, base).href;
      } catch {
        return url;
      }
    };
    return css
      .replace(CSS_URL, (_whole, double, single, bare) => `url("${absolute(double ?? single ?? bare ?? '')}")`)
      .replace(CSS_IMPORT, (_whole, double, single) => `@import "${absolute(double ?? single)}"`);
  }

  /**
   * The URLs of a srcset, as written. A URL ends at whitespace; commas at its
   * end end the candidate, so a data: URL's comma does not split it.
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

  /** Whether two URLs name the same resource, as the browser resolves them. */
  function sameUrl(a, b) {
    try {
      return new URL(a, document.baseURI).href === new URL(b, document.baseURI).href;
    } catch {
      return false;
    }
  }

  /** Whether `node` is in an element marked to be masked or blocked, across shadow roots. */
  function masked(node) {
    // A DOM element's nodeType, 1, is not rrweb's ELEMENT_NODE.
    let current = node?.nodeType === 1 ? node : node?.parentElement;
    while (current) {
      if (current.closest?.(MASKED)) return true;
      const root = current.getRootNode?.();
      current = root && root !== current && root.host ? root.host : null;
    }
    return false;
  }

  /** Whether the attributes of a serialized element mark it masked or blocked. */
  function marked(attributes) {
    return Object.keys(attributes ?? {}).some((name) => /^data-stepcast-(mask|block)$/i.test(name));
  }

  /**
   * Starts collecting the assets of the document rrweb records with `mirror`,
   * reading each with `request(url, kind)` (which resolves to `{text}`,
   * `{type, data}` or null) and sending it with `emit` as an rrweb event.
   * Returns `scan(event)`, to call with each event rrweb emits, and `stop()`.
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
     * The resources the page loaded, by URL: resource timing's buffer, then
     * each one as it comes. One that failed (a 404) is left out; another
     * origin's status reads 0, and counts.
     */
    const loaded = new Set();
    const note = (entry) => {
      if (!(entry.responseStatus >= 400)) loaded.add(entry.name);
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
    const wasLoaded = (url) => {
      try {
        const href = new URL(url, document.baseURI).href;
        return loaded.has(href) || performance.getEntriesByName(href).some((entry) => !(entry.responseStatus >= 400));
      } catch {
        return false;
      }
    };

    /** Asks for `url`, once; `image` is the <img> showing it, for the canvas fallback. */
    function want(url, kind, image = null) {
      if (stopped || typeof url !== 'string' || !/^https?:\/\//i.test(url) || seen.has(url)) return;
      seen.add(url);
      queue.push({ url, kind, image });
      pump();
    }

    function pump() {
      while (!stopped && active < MAX_FETCHES && queue.length > 0) {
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
    async function read({ url, kind, image }) {
      const href = new URL(url, document.baseURI).href;
      let asset = null;
      try {
        asset = await request(href, kind);
      } catch {
        // The worker is gone, or could not read it.
      }
      if (stopped) return;
      if (kind === 'style') {
        if (typeof asset?.text !== 'string' || asset.text.length > MAX_ASSET_BYTES) return;
        const text = absoluteCss(asset.text, href);
        if (!spend(text.length)) return;
        send({ url, type: 'text/css', text });
        scanCss(text, null);
        return;
      }
      let type = typeof asset?.type === 'string' ? asset.type : '';
      let data = typeof asset?.data === 'string' && asset.data.length > 0 ? asset.data : null;
      if (!data && image && new URL(href).origin === location.origin) {
        data = drawn(image);
        type = 'image/png';
      }
      if (!data || (data.length * 3) / 4 > MAX_ASSET_BYTES || !spend((data.length * 3) / 4)) return;
      send({ url, type, data });
    }

    /** A loaded same-origin image as base64 PNG, from a canvas; null if it cannot be drawn. */
    function drawn(image) {
      try {
        const canvas = document.createElement('canvas');
        canvas.width = image.naturalWidth;
        canvas.height = image.naturalHeight;
        canvas.getContext('2d').drawImage(image, 0, 0);
        const url = canvas.toDataURL('image/png');
        const data = url.slice(url.indexOf(',') + 1);
        return (data.length * 3) / 4 <= MAX_ASSET_BYTES ? data : null;
      } catch {
        return null;
      }
    }

    function spend(bytes) {
      if (spent + bytes > DOCUMENT_BUDGET_BYTES) return false;
      spent += bytes;
      return true;
    }

    function send(payload) {
      if (!stopped) emit({ type: CUSTOM, data: { tag: TAG, payload }, timestamp: Date.now() });
    }

    /** The images and fonts the page loaded among the URLs of `css`, unless it belongs to a masked element. */
    function scanCss(css, owner) {
      const urls = cssUrls(css);
      if (urls.length === 0 || (owner && masked(owner))) return;
      for (const url of urls) if (wasLoaded(url)) want(url, 'asset');
      if (!/@font-face/i.test(css)) return;
      // A face the page uses: the first file it names, which the browser takes when it can.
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
        want(written ?? current, 'asset', element);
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

    /** One serialized element, as rrweb wrote it in a snapshot, an added node or changed attributes. */
    function scanElement(id, tagName, attributes) {
      const element = mirror.getNode(id);
      if (!element || masked(element)) return;
      const tag = String(tagName ?? element.tagName ?? '').toLowerCase();
      const get = (name) => (typeof attributes[name] === 'string' ? attributes[name] : null);
      if (tag === 'img' && (get('src') !== null || get('srcset') !== null)) {
        scanImage(element, {
          src: get('src') ?? element.getAttribute?.('src'),
          srcset: get('srcset') ?? element.getAttribute?.('srcset'),
        });
      }
      const rel = get('rel') ?? element.getAttribute?.('rel') ?? '';
      if (tag === 'link' && /(^|\s)stylesheet(\s|$)/i.test(rel) && get('href') && !('_cssText' in attributes)) {
        scanLink(element, get('href'));
      }
      for (const name of ['style', '_cssText']) scanCss(get(name), null);
      const pointed = [
        (tag === 'image' || tag === 'feimage') && (get('href') ?? get('xlink:href')),
        tag === 'video' && get('poster'),
        tag === 'input' && get('src'),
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
      } else if (node.type === TEXT_NODE && node.isStyle) {
        scanCss(node.textContent, mirror.getNode(node.id));
      }
      if (Array.isArray(node.childNodes)) for (const child of node.childNodes) scanNode(child);
    }

    function scanRules(rules) {
      if (Array.isArray(rules)) for (const rule of rules) scanCss(rule?.rule, null);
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
          const node = mirror.getNode(change?.id);
          if (node?.parentNode?.nodeName === 'STYLE') scanCss(change.value, node);
        }
      } else if (data.source === STYLE_SHEET_RULE) {
        scanRules(data.adds);
        scanCss(data.replace ?? data.replaceSync, null);
      } else if (data.source === STYLE_DECLARATION) {
        scanCss(data.set?.value, null);
      } else if (data.source === ADOPTED_STYLE_SHEET) {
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

  globalThis.__stepcastReplayAssets = create;
})();
