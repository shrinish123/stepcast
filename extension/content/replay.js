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
// cost: rrweb cannot see stylesheet rules that page scripts insert through
// the CSSOM (insertRule, as CSS-in-JS libraries do in production), since
// its hooks live in this world. The style watcher below finds such changes in
// the page's stylesheets and adds them to the replay itself, as far as a
// change in a stylesheet's number of top-level rules shows them.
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
  /** How often the style watcher looks at the page's stylesheets. */
  const STYLE_CHECK_MS = 2000;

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
  /**
   * Content a shadow root shows in a marked <slot> (or a slot in a marked
   * element) is the page's own, outside the marked element: rrweb and the
   * host see no mark on it. While recording, each element assigned to such
   * a slot is marked `data-stepcast-mask` here, so both mask it as any
   * marked element, and marked again when the slot's content changes. A
   * text node cannot carry a mark: a shadow host whose default slot is
   * marked gets SLOT_HOST, so rrweb hands its own text to maskTextFn, which
   * stars it. The marks this adds are taken away when the recording stops,
   * but not a mark the page set on the same element since.
   *
   * Shadow roots are found when the recording starts, as nodes are added,
   * and when the light content of a host changes. A root attached later
   * without a change around it, as a late customElements.define() does, is
   * found within two seconds on an element that was not defined yet when it
   * was found, and by a walk of the whole page otherwise. A walk starts every
   * 30 seconds and runs in idle turns; on a page that is never idle it takes
   * WALK_SLICE_BUSY elements each second, about 12 seconds for 60,000.
   * Neither runs while the tab is hidden.
   * Same-origin frames, which rrweb records too, are looked through the same
   * way, frames that load later included. Closed shadow roots cannot be seen.
   */
  const SLOT_HOST = 'data-stepcast-slot-host';
  const MASK_NAME = 'data-stepcast-mask';
  const DEFINED = ':defined';
  const UNDEFINED = ':not(:defined)';
  /** The two-second ticks between walks of the whole page (30 seconds). */
  const FULL_WALK_TICKS = 15;
  /** The elements a walk looks at in one turn when the turn has no deadline. */
  const WALK_SLICE = 1000;
  /** The elements a walk looks at in a turn that came after a second with no idle time. */
  const WALK_SLICE_BUSY = 5000;
  /** The elements looked at between two reads of the idle time left. */
  const WALK_CHUNK = 100;
  /** The value of the marks this sets, so a mark the page sets since is told apart. */
  const OUR_MARK = 'stepcast';
  /** Runs `job` when the page is idle, or within a second; it gets the idle deadline. */
  const whenIdle = (job) => (typeof requestIdleCallback === 'function' ? requestIdleCallback(job, { timeout: 1000 }) : setTimeout(job, 0));
  const slots = (() => {
    let roots = new Set();
    /** Roots and frames given a listener, so one found again gets no second one. */
    let listened = new WeakSet();
    /** Documents watched. */
    let documents = new WeakSet();
    let added = [];
    /** Elements this marked `data-stepcast-mask`, and those marked in this pass. */
    let ours = new WeakSet();
    let fresh = [];
    let observer = null;
    let signal = null;
    /** Elements not defined yet (custom elements before define()), looked at for a root every tick. */
    let waiting = new Set();
    let ticks = 0;
    /** The walk of the whole page under way, or null. */
    let walk = null;
    /**
     * The marks this set, by element: the names, so `added` holds each once,
     * and the tick each was last set again after the page took it away. A
     * page that takes a mark away at once (its own MutationObserver) gets it
     * back once a tick, not in a loop of microtasks; the host keeps the text
     * masked meanwhile, as it keeps a mark taken away.
     */
    let setBy = new WeakMap();
    /** Marks the page took away again within a tick, set again at the next. */
    let owed = [];

    const OBSERVE_ROOT = { subtree: true, childList: true, attributes: true, attributeFilter: [MASK_NAME, 'name', 'slot'] };
    const OBSERVE_DOCUMENT = { subtree: true, childList: true, attributes: true, attributeFilter: [MASK_NAME, 'slot'] };

    const mark = (el, name) => {
      if (el.hasAttribute(name)) return;
      let set = setBy.get(el);
      if (!set) {
        set = { names: new Set(), tick: new Map(), owed: new Map() };
        setBy.set(el, set);
      }
      if (set.names.has(name)) {
        // Set before and taken away by the page: again once a tick.
        if (set.tick.get(name) === ticks) {
          if (set.owed.get(name) !== ticks) {
            set.owed.set(name, ticks);
            owed.push({ ref: new WeakRef(el), name });
          }
          return;
        }
        set.tick.set(name, ticks);
      } else {
        set.names.add(name);
        added.push({ ref: new WeakRef(el), name });
      }
      el.setAttribute(name, OUR_MARK);
      if (name === MASK_NAME) {
        ours.add(el);
        fresh.push(el);
      }
    };

    /** Whether the default slot of the shadow host `host` is masked. */
    function defaultSlotMasked(host) {
      const slot = host.shadowRoot?.querySelector('slot:not([name])');
      return Boolean(slot) && fields.isMasked(slot);
    }

    /** Marks what each masked slot of `root` shows. */
    function markRoot(root) {
      for (const slot of root.querySelectorAll('slot')) {
        if (!fields.isMasked(slot)) continue;
        for (const el of slot.assignedElements({ flatten: true })) mark(el, MASK_NAME);
        if (!slot.hasAttribute('name') && root.host) mark(root.host, SLOT_HOST);
      }
    }

    /**
     * A mark this just set masks the slots of the roots under it too: they
     * are marked again now, before rrweb writes their content down.
     */
    function settle() {
      for (let el = fresh.pop(); el; el = fresh.pop()) {
        const under = new Set();
        find(el, under);
        // Roots inside those roots are under the mark as well.
        for (const root of under) {
          markRoot(root);
          find(root, under);
        }
      }
    }

    function watch(root) {
      if (roots.has(root)) return;
      roots.add(root);
      if (!listened.has(root)) {
        listened.add(root);
        root.addEventListener('slotchange', () => {
          markRoot(root);
          settle();
        }, { signal });
      }
      try {
        observer?.observe(root, OBSERVE_ROOT);
      } catch {
        // A root that cannot be watched is marked as found.
      }
      find(root);
      markRoot(root);
    }

    function frameDocument(frame) {
      try {
        return frame.contentDocument ?? null;
      } catch {
        return null;
      }
    }

    /** Watches a same-origin frame's document, and the next one it loads. */
    function watchFrame(frame, touched) {
      if (!listened.has(frame)) {
        listened.add(frame);
        frame.addEventListener?.('load', () => {
          watchDocument(frameDocument(frame));
          settle();
        }, { signal });
      }
      watchDocument(frameDocument(frame), touched);
    }

    function watchDocument(doc, touched) {
      if (!doc) return;
      if (!documents.has(doc)) {
        documents.add(doc);
        try {
          observer?.observe(doc, OBSERVE_DOCUMENT);
        } catch {
          // Found as it is now only.
        }
      }
      find(doc, touched);
    }

    /**
     * Watches every open shadow root and same-origin frame in `node`; the
     * roots already watched that it holds go into `touched`, to be marked again.
     */
    function find(node, touched) {
      if (node.nodeType === 1) look(node, touched);
      for (const el of node.querySelectorAll?.('*') ?? []) look(el, touched);
      track(node);
    }

    function look(el, touched) {
      if (el.shadowRoot) {
        if (roots.has(el.shadowRoot)) touched?.add(el.shadowRoot);
        else watch(el.shadowRoot);
      }
      if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') watchFrame(el, touched);
    }

    /** Notes the elements in `node`, itself included, that are not defined yet and have no root. */
    function track(node) {
      if (node.nodeType === 1 && !node.shadowRoot && node.matches(UNDEFINED)) waiting.add(node);
      for (const el of node.querySelectorAll?.(UNDEFINED) ?? []) if (!el.shadowRoot) waiting.add(el);
    }

    function onRecords(records) {
      let all = false;
      const touched = new Set();
      for (const record of records) {
        const target = record.target;
        if (record.type === 'attributes' && record.attributeName === MASK_NAME) {
          // A mark that came or went may mask a slot anywhere below it, out
          // of roots and frames: every root is marked again (a mark is never
          // taken back here). The marks this sets itself are handled as set,
          // and one of them the page took away is set again on its own
          // (once a tick, see `mark`).
          if (ours.has(target) && !target.hasAttribute(MASK_NAME)) mark(target, MASK_NAME);
          else if (!(ours.has(target) && target.getAttribute(MASK_NAME) === OUR_MARK)) all = true;
          continue;
        }
        if (record.type === 'childList') for (const node of record.addedNodes ?? []) if (node.nodeType === 1) find(node, touched);
        // The light content of a host changed (a child added, or its slot
        // attribute): its root, which may have been attached since it was
        // last looked at, assigns it.
        const host = record.type === 'childList' ? target : target.parentNode;
        if (host?.shadowRoot) {
          if (roots.has(host.shadowRoot)) touched.add(host.shadowRoot);
          else watch(host.shadowRoot);
        }
        // A slot added, renamed or moved inside a root.
        const root = target.getRootNode?.();
        if (roots.has(root)) touched.add(root);
      }
      for (const root of all ? roots : touched) markRoot(root);
      settle();
    }

    function start(abortSignal) {
      if (!fields || fields.mode?.showSecrets) return;
      signal = abortSignal;
      if (typeof MutationObserver === 'function') observer = new MutationObserver(onRecords);
      try {
        watchDocument(document);
        settle();
      } catch {
        // A page that cannot be read is masked as rrweb finds it.
      }
    }

    /**
     * Run every two seconds: finds the roots attached since to the elements
     * that were not defined yet, which costs as many elements as wait, not
     * the page. Every FULL_WALK_TICKS it starts a walk of the whole page.
     */
    function rescan() {
      if (!signal || signal.aborted || document.visibilityState === 'hidden') return;
      try {
        for (const el of waiting) {
          if (el.shadowRoot) watch(el.shadowRoot);
          if (!el.isConnected || el.matches(DEFINED)) waiting.delete(el);
        }
        settle();
      } catch {
        // As in start().
      }
      ticks += 1;
      // The marks the page took away more than once in the tick that ended.
      const due = owed;
      owed = [];
      try {
        for (const { ref, name } of due) {
          const el = ref.deref();
          if (el?.isConnected) mark(el, name);
        }
        settle();
      } catch {
        // As in start().
      }
      if (ticks % FULL_WALK_TICKS === 0 && !walk) startWalk();
    }

    /**
     * Walks the page and the roots watched when the page is idle, for roots
     * attached without a change around them to elements already defined.
     * A turn lasts as long as the idle time left, WALK_SLICE_BUSY elements
     * when the page had none for a second, and WALK_SLICE without
     * requestIdleCallback. At the end it lets go of the roots whose host
     * left the page.
     */
    function startWalk() {
      const state = { queue: [document, ...roots], list: null, at: 0 };
      walk = state;
      const step = (deadline) => {
        if (walk !== state || !signal || signal.aborted) return;
        let limit = WALK_SLICE;
        if (deadline?.didTimeout) limit = WALK_SLICE_BUSY;
        else if (typeof deadline?.timeRemaining === 'function') limit = Infinity;
        try {
          for (let n = 0; n < limit; n += 1) {
            if (limit === Infinity && n > 0 && n % WALK_CHUNK === 0 && deadline.timeRemaining() <= 0) break;
            if (state.list && state.at < state.list.length) {
              look(state.list[state.at]);
              state.at += 1;
              continue;
            }
            const node = state.queue.pop();
            if (!node) {
              endWalk();
              return;
            }
            track(node);
            state.list = node.querySelectorAll?.('*') ?? [];
            state.at = 0;
          }
          settle();
        } catch {
          // As in start().
          walk = null;
          return;
        }
        whenIdle(step);
      };
      whenIdle(step);
    }

    function endWalk() {
      for (const root of roots) {
        const host = root.host;
        if (!host?.isConnected || host.ownerDocument?.defaultView === null) roots.delete(root);
      }
      settle();
      walk = null;
    }

    function stop() {
      observer?.disconnect();
      observer = null;
      signal = null;
      // A mark whose value is no longer ours was set by the page: it stays.
      for (const { ref, name } of added) {
        const el = ref.deref();
        if (el?.getAttribute(name) === OUR_MARK) el.removeAttribute(name);
      }
      added = [];
      setBy = new WeakMap();
      owed = [];
      fresh = [];
      roots = new Set();
      listened = new WeakSet();
      documents = new WeakSet();
      ours = new WeakSet();
      waiting = new Set();
      ticks = 0;
      walk = null;
    }

    return { start, stop, rescan, defaultSlotMasked };
  })();

  const MASKING = {
    // `[slot]`: content a shadow root shows in a named <slot>, which a
    // marked slot masks (fields.isMasked follows it there).
    maskTextSelector: `[data-stepcast-mask],[contenteditable]:not([contenteditable=false]),[slot],[${SLOT_HOST}]`,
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
        // Text right in a shadow host is shown in its default slot.
        if (element.hasAttribute(SLOT_HOST) && slots.defaultSlotMasked(element)) return stars(text);
        const host = fields.editingHost(element);
        // Text inside an editor's non-editable part is page text.
        return host && secretEditor(host) ? stars(text) : text;
      } catch {
        return stars(text);
      }
    },
  };

  /**
   * Counts the recordings arm() started: an answer that comes after a newer
   * one started does not stop it. An injection into a document that records
   * already starts none, so it does not count: two injections that land
   * late, after the recording ended, leave the answer that stops the
   * recording they started in force.
   */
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
      stop();
      return;
    }
    queue.push(event);
    queuedUnits += units;
    if (event.type === FULL_SNAPSHOT) styles.reset();
    else if (event.type === INCREMENTAL_SNAPSHOT && event.data?.source === MUTATION) styles.noteAdded(event.data.adds);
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

  /**
   * Sends a batch; an answer that the tab or its replay is not recorded
   * stops the recording. When the tab is not recorded, the events queued
   * since go first: the recorder answers so as soon as it starts to disarm
   * the page, and still takes them until the session ends, so a recording
   * that armed late (its injection still on its way when the disarm ran)
   * loses nothing.
   */
  function post(batch) {
    const armsAtSend = arms;
    try {
      runtime.sendMessage({ stepcast: 'replay', ...batch, protocol: PROTOCOL }).then(
        (reply) => {
          if (arms === armsAtSend && stopRecording && (reply?.recording === false || reply?.replay === false)) {
            if (reply.recording === false) flush();
            stop();
          }
        },
        () => {},
      );
    } catch {
      // The extension was reloaded; this copy can never send again.
      stop();
    }
  }

  /**
   * Finds rules that page scripts inserted into or deleted from the page's
   * stylesheets, which rrweb in this world does not see, and adds them to
   * the replay as rrweb's own stylesheet rule events. Each stylesheet's
   * rules are noted as rrweb records them: all of them when it takes a full
   * snapshot, and a `<style>` or `<link>` element's when a mutation adds it
   * (rrweb hands its events over as it makes them, so the rules are the
   * ones it wrote down). A stylesheet whose number of rules then changes is
   * told apart from its note by the rules the two share at the start and
   * the end. A stylesheet first seen otherwise (its element's text changed)
   * is noted as it is then. Stylesheets of other origins cannot be read,
   * and constructed ones (adoptedStyleSheets) have no node to name.
   */
  const styles = {
    /** @type {WeakMap<CSSStyleSheet, string[]>} */
    noted: new WeakMap(),

    reset() {
      this.noted = new WeakMap();
      for (const sheet of document.styleSheets) this.note(sheet);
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

    /** Notes the stylesheets of the elements a mutation added, at any depth. */
    noteAdded(adds) {
      const pending = Array.isArray(adds) ? adds.map((add) => add?.node) : [];
      while (pending.length > 0) {
        const node = pending.pop();
        if (node?.type !== ELEMENT_NODE) continue;
        if (node.tagName === 'style' || node.tagName === 'link') {
          const sheet = record.mirror.getNode(node.id)?.sheet;
          if (sheet) this.note(sheet);
        }
        if (Array.isArray(node.childNodes)) pending.push(...node.childNodes);
      }
    },

    check() {
      for (const sheet of document.styleSheets) {
        const before = this.noted.get(sheet);
        if (!before) {
          this.note(sheet);
          continue;
        }
        if (before.length === safeLength(sheet)) continue;
        const after = this.rules(sheet);
        const id = sheet.ownerNode ? record.mirror.getId(sheet.ownerNode) : -1;
        if (!after || id < 0) continue;
        this.noted.set(sheet, after);
        const timestamp = Date.now();
        for (const data of ruleChanges(id, before, after)) {
          // A rule's URLs are relative to its stylesheet.
          for (const add of data.adds ?? []) add.rule = absoluteCss(add.rule, sheet.href || document.baseURI);
          onEvent({ type: INCREMENTAL_SNAPSHOT, data, timestamp });
        }
      }
    },
  };

  function safeLength(sheet) {
    try {
      return sheet.cssRules.length;
    } catch {
      return -1;
    }
  }

  /**
   * The rules deleted from and inserted into a stylesheet that held `before`
   * and now holds `after`: everything between the rules the two share at
   * the start and at the end, as rrweb stylesheet rule events. rrweb's
   * replayer applies an event's insertions before its deletions, so the
   * deletions come in an event of their own, first; they run from the last,
   * so each index still points at the rule meant.
   */
  function ruleChanges(id, before, after) {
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
    if (removes.length > 0) changes.push({ source: STYLE_SHEET_RULE, id, removes });
    if (adds.length > 0) changes.push({ source: STYLE_SHEET_RULE, id, adds });
    return changes;
  }

  // A page going into the back/forward cache stops; if it is restored and
  // still recorded, the recorder injects this again, which starts a new segment.
  function onPageHide(event) {
    flush();
    if (event.persisted) stop();
  }

  function arm() {
    if (stopRecording || typeof record !== 'function') return;
    arms += 1;
    segment = newSegment();
    seq = 0;
    // A password field shown as text before anything is typed stays masked.
    fields?.noteSecretFields?.(document);
    controller = new AbortController();
    window.addEventListener('pagehide', onPageHide, { capture: true, signal: controller.signal });
    starting = true;
    stoppedWhileStarting = false;
    // Before the first snapshot, so it carries the marks.
    slots.start(controller.signal);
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
      if (!live()) {
        stop();
        return;
      }
      slots.rescan();
      if (document.visibilityState === 'visible') styles.check();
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
    slots.stop();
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
