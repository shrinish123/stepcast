// Injected into the top document of the recorded tab, after
// vendor/rrweb/record.min.js. Records the page with rrweb for the report's
// replay and sends its events to the service worker in batches; the host
// redacts them before anything is written.
//
// Each document is recorded as its own segment, which starts with a full
// snapshot of the page and numbers its batches, so the host can tell when one
// went missing. src/recorder.js injects this when the recording starts and
// whenever the tab shows a new document, a page restored from the
// back/forward cache included; running it again in a document that records
// already does nothing. The recording of a document stops when the tab's
// recording ends (src/recorder.js calls globalThis.__stepcastReplayDisarm(),
// which hands back the events not sent yet), when the page goes into the
// back/forward cache, when the service worker answers that the tab is not
// recorded or the replay is full, and when one event is too large to send.
//
// Privacy, in the page, before the host redacts again: what is typed or
// picked in a form field (<input>, <textarea>, <select>) that looks secret
// (a password, a card number, a one-time code: content/fields.js decides, as
// it does for the steps) is masked, and so is every field when fields.js is
// not there; what is typed into other fields is kept, as its step shows it
// (whether a checkbox or radio button is checked is kept). The text of
// elements marked `data-stepcast-mask` is masked, an element marked
// `data-stepcast-block` is recorded as an empty box of its size, and scripts
// and comments are left out. The text of rich text editors (contenteditable)
// is recorded as the page shows it, as other page text is, so a document app
// replays readably, unless the editor looks secret (its step is [redacted]);
// an app masks an editor by marking it `data-stepcast-mask`.
//
// This runs in the extension's isolated world, so the page can neither see
// nor feed the recorder, and the recorder changes nothing the page sees. The
// cost: rrweb cannot see what page scripts change in stylesheets through
// the CSSOM (insertRule, as CSS-in-JS libraries do in production, and
// adoptedStyleSheets), since its hooks live in this world. The style watcher
// below finds such changes, in the document and its open shadow roots, and
// adds them to the replay itself, as far as a change in a stylesheet's
// top-level rules shows them.
//
// The images, fonts and stylesheets the page shows from elsewhere are added
// to the replay as data by content/replay-assets.js, injected before this.
(() => {
  if (window.top !== window) return;
  const previous = globalThis.__stepcastReplay;
  if (previous?.live()) {
    previous.arm();
    return;
  }
  previous?.disarm();

  // Kept from when this copy ran, as in content/steps.js.
  const runtime = chrome.runtime;
  const live = () => Boolean(runtime?.id);
  // PROTOCOL in src/messages.js, which this classic script cannot import:
  // sent with each message, so a service worker older than this file is
  // found out. test/protocol.test.js keeps the copies equal.
  const PROTOCOL = 10;
  // vendor/rrweb/record.min.js defines rrwebRecord, whose record() starts recording.
  const record = globalThis.rrwebRecord?.record;
  // content/replay-assets.js defines what collects the page's assets.
  const collectAssets = globalThis.__stepcastReplayAssets;

  // `customElements` is null in an isolated world, and rrweb calls
  // customElements.get() for every element it serializes, in a try: each
  // call threw a TypeError, which made serializing the page about five
  // times slower, on the page's main thread (a 600-node dialog opening held
  // its click for 35 ms). A registry that knows no element records the
  // same: rrweb could never see the page's custom elements from here, and
  // it watches define() only on a registry that has a define().
  if (globalThis.customElements == null) {
    Object.defineProperty(globalThis, 'customElements', {
      value: Object.freeze({ get: () => undefined }),
      configurable: true,
    });
  }

  // rrweb's numbers for the events this script makes or looks at.
  const FULL_SNAPSHOT = 2;
  const INCREMENTAL_SNAPSHOT = 3;
  const CUSTOM = 5;
  const MUTATION = 0;
  const STYLE_SHEET_RULE = 8;
  const STYLE_DECLARATION = 13;
  const ADOPTED_STYLE_SHEET = 15;
  const ELEMENT_NODE = 2;

  /** Events are sent at least this often while the page changes. */
  const FLUSH_MS = 1000;
  /** A batch is sent at once when it holds this many UTF-16 units of JSON. */
  const BATCH_UNITS = 512 * 1024;
  /**
   * An event larger than this (a full snapshot of a huge page) ends the
   * document's recording: it would make a message too large to pass on.
   */
  const MAX_EVENT_UNITS = 8 * 1024 * 1024;
  /** The tag of the custom event that stands for a page too large to record. src/redact/replay.rs keeps it. */
  const TOO_LARGE_TAG = 'stepcast-too-large';
  /** How often the style watcher looks at the page's stylesheets. */
  const STYLE_CHECK_MS = 2000;
  /** Shadow roots the style watcher looks in, at most. */
  const MAX_STYLE_ROOTS = 500;
  /**
   * The first number the style watcher gives a constructed stylesheet it
   * adopts again: far above rrweb's own, which count from 1 in a document.
   */
  const FIRST_STYLE_ID = 1_000_000;

  const OPTIONS = {
    maskAllInputs: true,
    maskTextSelector: '[data-stepcast-mask]',
    blockSelector: '[data-stepcast-block]',
    slimDOMOptions: {
      script: true,
      comment: true,
      headFavicon: true,
      headWhitespace: true,
      headMetaSocial: true,
      headMetaRobots: true,
      headMetaHttpEquiv: true,
      headMetaVerification: true,
      headMetaAuthorship: true,
      headMetaDescKeywords: true,
    },
    // Same-origin stylesheets travel with the snapshot, so the replay works
    // offline; the report loads nothing from the network. Images, fonts and
    // other origins' stylesheets come from content/replay-assets.js, not
    // rrweb's inlineImages, which sets crossorigin on the page's own images
    // (the page would load them again) and inlines a snapshot's images only.
    inlineStylesheet: true,
    inlineImages: false,
    recordCanvas: false,
    collectFonts: false,
    recordCrossOriginIframes: false,
    sampling: { mousemove: 50, scroll: 150, media: 800, input: 'last' },
  };

  /**
   * Which fields and editors are masked: rrweb hands every field's value
   * (maskAllInputs) and the text of every editor and marked element
   * (maskTextSelector) to these, which mask what content/fields.js finds
   * secret, so the replay agrees with the steps. Without fields.js
   * everything is masked.
   */
  const fields = globalThis.__stepcastFields;
  const stars = (text) => text.replace(/[\S]/g, '*');
  /**
   * Whether each editor's text is secret, as last found, and when: rrweb
   * asks for every text node in it, and an editor with a marked part inside
   * looks for it through all of its text, so the answer is kept a moment.
   */
  const editors = new WeakMap();
  const EDITOR_CHECK_MS = 1000;
  function secretEditor(host) {
    const now = Date.now();
    const known = editors.get(host);
    if (known && now - known.at < EDITOR_CHECK_MS) return known.secret;
    const secret = fields.isSecretEditor(host);
    editors.set(host, { secret, at: now });
    return secret;
  }
  const MASKING = {
    maskTextSelector: '[data-stepcast-mask],[contenteditable]:not([contenteditable=false])',
    maskInputFn: (text, element) => {
      try {
        return fields && element && !fields.isSecretValue(element) ? text : '*'.repeat(text.length);
      } catch {
        return '*'.repeat(text.length);
      }
    },
    maskTextFn: (text, element) => {
      try {
        if (!fields || !element || fields.isMasked(element)) return stars(text);
        const host = fields.editingHost(element);
        // Text inside an editor's non-editable part is page text.
        return host && secretEditor(host) ? stars(text) : text;
      } catch {
        return stars(text);
      }
    },
  };

  /** Counts arm() calls: an answer that comes after a newer arm does not stop it. */
  let arms = 0;
  /** rrweb's stop function while recording. */
  let stopRecording = null;
  /** Whether record() is running, and whether a stop came meanwhile (from its first events). */
  let starting = false;
  let stoppedWhileStarting = false;
  let segment = '';
  let seq = 0;
  let queue = [];
  let queuedUnits = 0;
  let flushTimer = null;
  let styleTimer = null;
  /** Aborts the page listeners while recording. */
  let controller = null;
  /** Collects the page's assets while recording. */
  let assets = null;

  /** A name for one recording of one document, unlike any other. */
  function newSegment() {
    const random = crypto.getRandomValues(new Uint32Array(2));
    return `${Date.now().toString(36)}-${[...random].map((n) => n.toString(36)).join('')}`;
  }

  /**
   * CSS that page scripts inserted names URLs as written, relative to the
   * page; the report has no page to resolve them against, so they are made
   * absolute here, as rrweb does for the stylesheets it reads.
   */
  const absoluteCss = (css, base = document.baseURI) => (collectAssets?.absoluteCss ? collectAssets.absoluteCss(css, base) : css);

  function absoluteRules(rules) {
    if (!Array.isArray(rules)) return;
    for (const rule of rules) if (typeof rule?.rule === 'string') rule.rule = absoluteCss(rule.rule);
  }

  /**
   * Takes out of a mutation the attribute src/field-mask.js sets on the
   * fields it leaves uncovered during a screenshot (data-stepcast-uncover-…).
   * Returns whether anything is left of it.
   */
  function withoutUncover(data) {
    if (!Array.isArray(data.attributes)) return true;
    data.attributes = data.attributes.filter((change) => {
      if (change?.attributes && typeof change.attributes === 'object') {
        for (const name of Object.keys(change.attributes)) if (name.startsWith('data-stepcast-uncover-')) delete change.attributes[name];
      }
      return !change?.attributes || Object.keys(change.attributes).length > 0;
    });
    return ['adds', 'removes', 'texts', 'attributes'].some((field) => (data[field]?.length ?? 0) > 0);
  }

  function onEvent(event) {
    if (event?.type === INCREMENTAL_SNAPSHOT && event.data?.source === MUTATION && !withoutUncover(event.data)) return;
    if (event?.type === INCREMENTAL_SNAPSHOT) {
      const data = event.data;
      if (data?.source === STYLE_SHEET_RULE) {
        absoluteRules(data.adds);
        for (const field of ['replace', 'replaceSync']) if (typeof data[field] === 'string') data[field] = absoluteCss(data[field]);
      } else if (data?.source === STYLE_DECLARATION && typeof data.set?.value === 'string') {
        data.set.value = absoluteCss(data.set.value);
      } else if (data?.source === ADOPTED_STYLE_SHEET) {
        for (const style of data.styles ?? []) absoluteRules(style?.rules);
      }
    }
    let units;
    try {
      units = JSON.stringify(event).length;
    } catch {
      return;
    }
    if (units > MAX_EVENT_UNITS) {
      // A page too large to record says so in its place, so the replay does
      // not go on showing the page before as if it were this one.
      if (event?.type === FULL_SNAPSHOT) {
        queue.push({ type: CUSTOM, data: { tag: TOO_LARGE_TAG, payload: { units } }, timestamp: event.timestamp ?? Date.now() });
        flush();
      }
      stop();
      return;
    }
    queue.push(event);
    queuedUnits += units;
    if (event.type === FULL_SNAPSHOT) {
      styles.reset();
      styles.noteSnapshot(event.data?.node);
    } else if (event.type === INCREMENTAL_SNAPSHOT && event.data?.source === MUTATION) {
      styles.noteAdded(event.data.adds);
    }
    try {
      assets?.scan(event);
    } catch {
      // A page this script did not foresee; the replay goes on without its assets.
    }
    // An asset goes at once: the worker holds its bytes until the event that
    // names it arrives.
    if (queuedUnits >= BATCH_UNITS || event.type === CUSTOM) flush();
    else flushTimer ??= setTimeout(flush, FLUSH_MS);
  }

  /** The events not sent yet as the next batch, or null when there are none. */
  function take() {
    clearTimeout(flushTimer);
    flushTimer = null;
    if (queue.length === 0) return null;
    const batch = { segment, seq, events: queue, units: queuedUnits };
    seq += 1;
    queue = [];
    queuedUnits = 0;
    return batch;
  }

  function flush() {
    const batch = take();
    if (batch) post(batch);
  }

  /**
   * Asks the service worker for an asset of the page, for
   * content/replay-assets.js; resolves to what it read, or null.
   */
  function requestAsset(url, kind) {
    try {
      return runtime.sendMessage({ stepcast: 'replay-asset', url, kind, protocol: PROTOCOL });
    } catch {
      // The extension was reloaded.
      return Promise.resolve(null);
    }
  }

  /** Sends a batch; an answer that the tab or its replay is not recorded stops the recording. */
  function post(batch) {
    const armsAtSend = arms;
    try {
      runtime.sendMessage({ stepcast: 'replay', ...batch, protocol: PROTOCOL }).then(
        (reply) => {
          if (arms === armsAtSend && (reply?.recording === false || reply?.replay === false)) stop();
        },
        () => {},
      );
    } catch {
      // The extension was reloaded; this copy can never send again.
      stop();
    }
  }

  /**
   * Finds what page scripts changed in the page's stylesheets through the
   * CSSOM, which rrweb in this world does not see, and adds it to the replay
   * as rrweb's own events: rules inserted into or deleted from a stylesheet
   * (CSS-in-JS libraries insert theirs into an empty <style>), in the
   * document and in the open shadow roots rrweb records, and the
   * constructed stylesheets a document or shadow root adopts
   * (adoptedStyleSheets), adopted later or changed in place.
   *
   * Each stylesheet's rules are noted as rrweb records them: all of them
   * when it takes a full snapshot, and a `<style>` or `<link>` element's or a
   * shadow root's when a mutation adds it (rrweb hands its events over as it
   * makes them, so the rules are the ones it wrote down). A stylesheet whose
   * number of rules, or first or last rule, then changes is told apart from
   * its note by the rules the two share at the start and the end. A
   * stylesheet first seen otherwise (its element's text changed) is noted
   * as it is then. Stylesheets of other origins cannot be read, and a rule
   * changed inside an @media block is not seen.
   *
   * rrweb names the constructed stylesheets it saw by numbers this world
   * cannot read, so one that changes, and each adopted later, is adopted
   * again under a number of this script's (from FIRST_STYLE_ID), with its
   * rules, and changes from then on by that number.
   */
  const styles = {
    /** @type {WeakMap<CSSStyleSheet, string[]>} */
    noted: new WeakMap(),
    /** The roots recorded: the document and open shadow roots, with rrweb's id of the document or the host. */
    roots: new Map(),
    /** The stylesheets each root adopted, as last seen. */
    adopted: new WeakMap(),
    /** The constructed stylesheets adopted again under this script's numbers. */
    ours: new WeakMap(),
    nextStyleId: FIRST_STYLE_ID,

    reset() {
      this.noted = new WeakMap();
      this.roots = new Map();
      this.adopted = new WeakMap();
      this.ours = new WeakMap();
      this.addRoot(document, record.mirror.getId(document));
    },

    /** A root rrweb recorded: its stylesheets and adopted ones, as they are now. */
    addRoot(root, id) {
      if (!root || (id < 0 && root !== document) || this.roots.has(root) || this.roots.size >= MAX_STYLE_ROOTS) return;
      this.roots.set(root, id);
      for (const sheet of root.styleSheets ?? []) this.note(sheet);
      const adopted = adoptedOf(root);
      this.adopted.set(root, adopted);
      for (const sheet of adopted) this.note(sheet);
    },

    /** The rules of `sheet` as text, or null when they cannot be read. */
    rules(sheet) {
      try {
        return Array.from(sheet.cssRules, (rule) => rule.cssText);
      } catch {
        return null;
      }
    },

    note(sheet) {
      const rules = this.rules(sheet);
      if (rules) this.noted.set(sheet, rules);
    },

    /** Whether `sheet` holds rules other than `before`, by their number and its first and last. */
    changed(sheet, before) {
      try {
        const rules = sheet.cssRules;
        if (rules.length !== before.length) return true;
        return rules.length > 0 && (rules[0].cssText !== before[0] || rules[rules.length - 1].cssText !== before.at(-1));
      } catch {
        return false;
      }
    },

    /** Notes the stylesheets of the elements a mutation added, at any depth, and the shadow roots among them. */
    noteAdded(adds) {
      const pending = Array.isArray(adds) ? adds.map((add) => add?.node) : [];
      while (pending.length > 0) {
        const node = pending.pop();
        if (node?.type !== ELEMENT_NODE) continue;
        if (node.tagName === 'style' || node.tagName === 'link') {
          const sheet = record.mirror.getNode(node.id)?.sheet;
          if (sheet) this.note(sheet);
        }
        if (node.isShadowHost) this.addRoot(record.mirror.getNode(node.id)?.shadowRoot, node.id);
        if (Array.isArray(node.childNodes)) pending.push(...node.childNodes);
      }
    },

    /** Notes the shadow roots of a full snapshot. */
    noteSnapshot(node) {
      const pending = [node];
      while (pending.length > 0) {
        const each = pending.pop();
        if (each?.type === ELEMENT_NODE && each.isShadowHost) this.addRoot(record.mirror.getNode(each.id)?.shadowRoot, each.id);
        if (Array.isArray(each?.childNodes)) pending.push(...each.childNodes);
      }
    },

    check() {
      for (const [root, id] of this.roots) {
        // A component taken out of the page; one put back is noted again when rrweb adds it.
        if (root !== document && !root.host?.isConnected) {
          this.roots.delete(root);
          continue;
        }
        for (const sheet of root.styleSheets ?? []) this.checkSheet(sheet);
        if (id >= 0) this.checkAdopted(root, id);
      }
    },

    /** A stylesheet of an element: the rules inserted and deleted since its note. */
    checkSheet(sheet) {
      const before = this.noted.get(sheet);
      if (!before) {
        this.note(sheet);
        return;
      }
      if (!this.changed(sheet, before)) return;
      const after = this.rules(sheet);
      const id = sheet.ownerNode ? record.mirror.getId(sheet.ownerNode) : -1;
      if (!after || id < 0) return;
      this.noted.set(sheet, after);
      // A rule's URLs are relative to its stylesheet.
      this.emitChanges({ id }, before, after, sheet.href || document.baseURI);
    },

    /**
     * The constructed stylesheets `root` adopts (rrweb's `id` for it): all
     * of them adopted again when the list changed, or one of them that is
     * not this script's changed; the rules inserted and deleted in one that is.
     */
    checkAdopted(root, id) {
      const before = this.adopted.get(root) ?? [];
      const now = adoptedOf(root);
      let again = now.length !== before.length || now.some((sheet, i) => sheet !== before[i]);
      const changes = [];
      for (const sheet of now) {
        const noted = this.noted.get(sheet);
        if (!noted || !this.changed(sheet, noted)) continue;
        const after = this.rules(sheet);
        if (!after) continue;
        this.noted.set(sheet, after);
        const ours = this.ours.get(sheet);
        if (ours === undefined) again = true;
        else changes.push([ours, noted, after]);
      }
      if (again) {
        this.adopted.set(root, now);
        const styleIds = [];
        const added = [];
        for (const sheet of now) {
          let styleId = this.ours.get(sheet);
          if (styleId === undefined) {
            const rules = this.noted.get(sheet) ?? this.rules(sheet);
            if (!rules) continue;
            this.noted.set(sheet, rules);
            styleId = this.nextStyleId;
            this.nextStyleId += 1;
            this.ours.set(sheet, styleId);
            added.push({ styleId, rules: rules.map((rule, index) => ({ rule: absoluteCss(rule), index })) });
          }
          styleIds.push(styleId);
        }
        const data = { source: ADOPTED_STYLE_SHEET, id, styleIds };
        if (added.length > 0) data.styles = added;
        onEvent({ type: INCREMENTAL_SNAPSHOT, data, timestamp: Date.now() });
      }
      for (const [styleId, noted, after] of changes) this.emitChanges({ styleId }, noted, after, document.baseURI);
    },

    emitChanges(target, before, after, base) {
      const timestamp = Date.now();
      for (const data of ruleChanges(target, before, after)) {
        for (const add of data.adds ?? []) add.rule = absoluteCss(add.rule, base);
        onEvent({ type: INCREMENTAL_SNAPSHOT, data, timestamp });
      }
    },
  };

  /** The stylesheets `root` adopts, as a plain array, or none. */
  function adoptedOf(root) {
    try {
      return Array.from(root.adoptedStyleSheets ?? []);
    } catch {
      return [];
    }
  }

  /**
   * The rules deleted from and inserted into a stylesheet (`target` names
   * it: rrweb's `id` of its element, or a constructed one's `styleId`) that
   * held `before` and now holds `after`: everything between the rules the
   * two share at the start and at the end, as rrweb stylesheet rule events.
   * rrweb's replayer applies an event's insertions before its deletions, so
   * the deletions come in an event of their own, first; they run from the
   * last, so each index still points at the rule meant.
   */
  function ruleChanges(target, before, after) {
    let start = 0;
    while (start < before.length && start < after.length && before[start] === after[start]) start += 1;
    let end = 0;
    while (
      end < before.length - start &&
      end < after.length - start &&
      before[before.length - 1 - end] === after[after.length - 1 - end]
    ) {
      end += 1;
    }
    const removes = [];
    for (let index = before.length - end - 1; index >= start; index -= 1) removes.push({ index });
    const adds = [];
    for (let index = start; index < after.length - end; index += 1) adds.push({ rule: after[index], index });
    const changes = [];
    if (removes.length > 0) changes.push({ source: STYLE_SHEET_RULE, ...target, removes });
    if (adds.length > 0) changes.push({ source: STYLE_SHEET_RULE, ...target, adds });
    return changes;
  }

  // A page going into the back/forward cache stops; if it is restored and
  // still recorded, the recorder injects this again, which starts a new segment.
  function onPageHide(event) {
    flush();
    if (event.persisted) stop();
  }

  function arm() {
    arms += 1;
    if (stopRecording || typeof record !== 'function') return;
    segment = newSegment();
    seq = 0;
    // A password field shown as text before anything is typed stays masked.
    fields?.noteSecretFields?.(document);
    controller = new AbortController();
    window.addEventListener('pagehide', onPageHide, { capture: true, signal: controller.signal });
    starting = true;
    stoppedWhileStarting = false;
    try {
      assets = collectAssets?.({ mirror: record.mirror, emit: onEvent, request: requestAsset }) ?? null;
    } catch {
      assets = null;
    }
    try {
      stopRecording = record({ ...OPTIONS, ...MASKING, emit: onEvent }) ?? null;
    } catch {
      stopRecording = null;
    }
    starting = false;
    // record() emits the first snapshot before it returns; one too large to
    // send stopped the recording before rrweb's stop function was known.
    if (!stopRecording || stoppedWhileStarting) {
      stop();
      return;
    }
    styleTimer = setInterval(() => {
      if (!live()) stop();
      else if (document.visibilityState === 'visible') styles.check();
    }, STYLE_CHECK_MS);
  }

  /** Stops recording, dropping the events not sent yet. */
  function stop() {
    if (starting) stoppedWhileStarting = true;
    try {
      stopRecording?.();
    } catch {
      // rrweb could not remove every listener; the page goes on.
    }
    stopRecording = null;
    // rrweb's stop leaves its map of the page's nodes as it is (record()
    // clears it when it starts again), which kept every node of the page
    // alive, and the page's heap a few MB larger, after the recording
    // ended, nodes the page took out since included.
    if (!starting) record?.mirror?.reset?.();
    clearInterval(styleTimer);
    styleTimer = null;
    clearTimeout(flushTimer);
    flushTimer = null;
    queue = [];
    queuedUnits = 0;
    controller?.abort();
    controller = null;
    assets?.stop();
    assets = null;
  }

  /** Stops recording and hands back the events not sent yet, for the recorder to send. */
  function disarm() {
    const recording = stopRecording !== null;
    try {
      stopRecording?.();
    } catch {
      // As in stop().
    }
    stopRecording = null;
    const batch = recording && live() ? take() : null;
    stop();
    return batch;
  }

  globalThis.__stepcastReplay = { live, arm, disarm };
  globalThis.__stepcastReplayDisarm = disarm;
  arm();
})();
