// Injected with content/steps.js. While the recorder waits for the page to
// settle after a step (src/settle.js), tells it when the top document has
// stopped changing: no DOM change for a while, no finite animation running
// (infinite ones, such as spinners, never finish and are left out), and a
// frame painted since. Only changes a screenshot could show count: to an
// element with a box in the viewport, or adding one. Pages often keep
// changing what is out of sight (an editor or a sandbox loading below the
// fold, tags added to the head), and waiting for those would only delay the
// screenshot. The changed elements are measured once a frame, not as they
// change, so the watch never forces a layout in the middle of the page's
// work. Open shadow roots are watched too: those there when the watch begins,
// those in what is added, and those attached to elements already there, found
// when the page next looks quiet. Changes inside closed ones are not seen; the
// recorder still waits for the requests that bring them.
//
// A classic script, run with chrome.scripting.executeScript in the
// extension's isolated world, like content/steps.js. It does nothing until
// the recorder calls globalThis.__stepcastSettle.watch(), and it watches only
// until unwatch(), a new watch(), or the time watch() was given runs out, so
// no MutationObserver is left running between steps. It reports changes of
// state only; the recorder takes the page as busy until it hears otherwise.
(() => {
  const previous = globalThis.__stepcastSettle;
  if (previous?.live()) return;
  // A copy from before the extension was reloaded can send nothing.
  previous?.unwatch();

  const runtime = chrome.runtime;
  const live = () => Boolean(runtime?.id);
  // PROTOCOL in src/messages.js, which this classic script cannot import:
  // sent with each message, so a service worker older than this file is
  // found out. test/protocol.test.js keeps the copies equal.
  const PROTOCOL = 6;

  /** The watch in progress, or null. */
  let current = null;

  function post(watch, state) {
    try {
      runtime.sendMessage({ stepcast: 'settle', watch, state, protocol: PROTOCOL }).catch(() => {});
    } catch {
      // The extension was reloaded; this copy can never send again.
      unwatch();
    }
  }

  /** Says `state` ('quiet', 'dom' or 'animation') for `watch`, if it is new. */
  function report(watch, state) {
    if (watch.state === state) return;
    watch.state = state;
    post(watch.id, state);
  }

  /** Whether `node`, an element or a text, has a box in the viewport. */
  function inView(node) {
    // What a shadow root holds at its top level has no parent element: its host stands for it.
    const el = node?.nodeType === 1 ? node : (node?.parentElement ?? node?.host ?? node?.parentNode?.host);
    if (!el?.isConnected) return false;
    const box = el.getBoundingClientRect();
    if (box.width === 0 && box.height === 0) return false;
    return box.bottom > 0 && box.right > 0 && box.top < innerHeight && box.left < innerWidth;
  }

  const OBSERVED = { subtree: true, childList: true, attributes: true, characterData: true };

  /**
   * Has `watch` observe the open shadow roots of `node` and of what is in it,
   * those not observed yet. Returns the hosts of the ones found.
   */
  function observeShadows(watch, node, hosts = []) {
    const elements = node.querySelectorAll?.('*') ?? [];
    for (const el of node.shadowRoot ? [node, ...elements] : elements) {
      const root = el.shadowRoot;
      if (!root || watch.roots.has(root)) continue;
      watch.roots.add(root);
      watch.observer.observe(root, OBSERVED);
      hosts.push(el);
      observeShadows(watch, root, hosts);
    }
    return hosts;
  }

  /** Animations in view that will finish and have not: running or about to, with an end. */
  function finiteAnimations(watch) {
    if (typeof document.getAnimations !== 'function') return [];
    // The document's list leaves out those inside shadow roots.
    const all = new Set(document.getAnimations());
    for (const root of watch.roots) for (const animation of root.getAnimations?.() ?? []) all.add(animation);
    return [...all].filter((animation) => {
      if (animation.playState !== 'running' && !animation.pending) return false;
      const end = animation.effect?.getComputedTiming?.().endTime;
      const target = animation.effect?.target;
      return Number.isFinite(end) && (!target || inView(target));
    });
  }

  /** Whether any node changed since the last look is in view; forgets them. */
  function changedInView(watch) {
    const changed = [...watch.changed];
    watch.changed.clear();
    // One in view is enough.
    return changed.some(inView);
  }

  /** Resolves once a frame has been painted: the second animation frame comes after the first is drawn. */
  function painted() {
    return new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  }

  /** Waits `quietMs` from now, then checks the page, unless the DOM changes first. */
  function schedule(watch) {
    watch.round += 1;
    const round = watch.round;
    clearTimeout(watch.timer);
    watch.timer = setTimeout(() => check(watch, round), watch.quietMs);
  }

  /** The DOM was quiet for `quietMs`: waits for animations and a painted frame, then says so. */
  async function check(watch, round) {
    // The DOM changed meanwhile, or the watch ended.
    const stale = () => current !== watch || watch.round !== round;
    for (let running = finiteAnimations(watch); running.length > 0; running = finiteAnimations(watch)) {
      report(watch, 'animation');
      await Promise.all(running.map((animation) => animation.finished.catch(() => {})));
      if (stale()) return;
    }
    await painted();
    if (stale()) return;
    // Changes not looked at yet, made in the frame just painted, and shadow
    // roots attached since to elements already there, which no record tells of.
    // Looked for in the roots observed too: the document's walk stops at them.
    const attached = [];
    for (const scope of [document, ...watch.roots]) observeShadows(watch, scope, attached);
    for (const host of attached) watch.changed.add(host);
    if (changedInView(watch)) {
      changedSeen(watch);
      return;
    }
    report(watch, 'quiet');
  }

  /** A change in view: busy, and quiet only `quietMs` from now. */
  function changedSeen(watch) {
    report(watch, 'dom');
    schedule(watch);
  }

  /** Looks at the nodes changed since the last frame. */
  function look(watch) {
    watch.looking = false;
    if (current === watch && changedInView(watch)) changedSeen(watch);
  }

  /** Added elements that never show: a script, a style, a tracking tag. */
  const UNSEEN = new Set(['SCRIPT', 'STYLE', 'LINK', 'META', 'NOSCRIPT', 'TEMPLATE']);

  function onMutation(watch, records) {
    if (current !== watch) return;
    for (const record of records) {
      // A field content/fields.js reads through the screenshot covering, for a moment: nothing shows.
      if (record.attributeName?.startsWith('data-stepcast-uncover')) continue;
      if (record.type !== 'childList') {
        watch.changed.add(record.target);
        continue;
      }
      // What is added shows by its own box: a script added to the body does
      // not, a toast added to a portal root of no height does. What is
      // removed shows through the container it left.
      for (const node of record.addedNodes ?? []) {
        if (UNSEEN.has(node.tagName)) continue;
        watch.changed.add(node);
        observeShadows(watch, node);
      }
      if (record.removedNodes?.length > 0) watch.changed.add(record.target);
    }
    if (watch.looking) return;
    watch.looking = true;
    requestAnimationFrame(() => look(watch));
  }

  /**
   * Watches the document for the recorder's watch number `id`: quiet once
   * nothing changed for `quietMs`, for at most `forMs`. Replaces any watch
   * in progress. Returns true, so the recorder knows it is watching.
   */
  function watch(id, quietMs, forMs) {
    unwatch();
    const next = {
      id,
      quietMs,
      state: 'dom',
      round: 0,
      timer: null,
      end: null,
      observer: null,
      /** Nodes changed since the last look, and whether a look is due at the next frame. */
      changed: new Set(),
      looking: false,
      /** The open shadow roots observed. */
      roots: new Set(),
    };
    current = next;
    next.observer = new MutationObserver((records) => onMutation(next, records));
    next.observer.observe(document, OBSERVED);
    observeShadows(next, document);
    next.end = setTimeout(() => {
      if (current === next) unwatch();
    }, forMs);
    schedule(next);
    return true;
  }

  /** Stops watch `id`, or whichever watch is in progress when none is given. */
  function unwatch(id) {
    if (!current || (id !== undefined && current.id !== id)) return;
    current.observer.disconnect();
    clearTimeout(current.timer);
    clearTimeout(current.end);
    current.changed.clear();
    current.roots.clear();
    current = null;
  }

  globalThis.__stepcastSettle = { live, watch, unwatch };
})();
