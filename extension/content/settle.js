// Injected with content/steps.js. While the recorder waits for the page to
// settle after a step (src/settle.js), tells it when the top document has
// stopped changing: no DOM change for a while, no finite animation running
// (infinite ones, such as spinners, never finish and are left out), and a
// frame painted since. Only changes a screenshot could show count: to an
// element with a box in the viewport. Pages often keep changing what is out
// of sight (an editor or a sandbox loading below the fold, tags added to the
// head), and waiting for those would only delay the screenshot.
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

  /** The watch in progress, or null. */
  let current = null;

  function post(watch, state) {
    try {
      runtime.sendMessage({ stepcast: 'settle', watch, state }).catch(() => {});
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

  /** Animations that will finish and have not: running or about to, with an end. */
  function finiteAnimations() {
    if (typeof document.getAnimations !== 'function') return [];
    return document.getAnimations().filter((animation) => {
      if (animation.playState !== 'running' && !animation.pending) return false;
      const end = animation.effect?.getComputedTiming?.().endTime;
      return Number.isFinite(end);
    });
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
    for (let running = finiteAnimations(); running.length > 0; running = finiteAnimations()) {
      report(watch, 'animation');
      await Promise.all(running.map((animation) => animation.finished.catch(() => {})));
      if (stale()) return;
    }
    await painted();
    if (!stale()) report(watch, 'quiet');
  }

  /** Whether a DOM change could show in a screenshot: its element has a box in the viewport. */
  function inView(record) {
    const node = record.target;
    const el = node?.nodeType === 1 ? node : node?.parentElement;
    if (!el?.isConnected) return false;
    const box = el.getBoundingClientRect();
    if (box.width === 0 && box.height === 0) return false;
    return box.bottom > 0 && box.right > 0 && box.top < innerHeight && box.left < innerWidth;
  }

  function onMutation(watch, records) {
    // One element read is enough: the first change in view decides.
    if (current !== watch || !records.some(inView)) return;
    report(watch, 'dom');
    schedule(watch);
  }

  /**
   * Watches the document for the recorder's watch number `id`: quiet once
   * nothing changed for `quietMs`, for at most `forMs`. Replaces any watch
   * in progress. Returns true, so the recorder knows it is watching.
   */
  function watch(id, quietMs, forMs) {
    unwatch();
    const next = { id, quietMs, state: 'dom', round: 0, timer: null, end: null, observer: null };
    current = next;
    next.observer = new MutationObserver((records) => onMutation(next, records));
    next.observer.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
    next.end = setTimeout(() => {
      if (current === next) unwatch();
    }, forMs);
    schedule(next);
    return true;
  }

  function unwatch() {
    if (!current) return;
    current.observer.disconnect();
    clearTimeout(current.timer);
    clearTimeout(current.end);
    current = null;
  }

  globalThis.__stepcastSettle = { live, watch, unwatch };
})();
