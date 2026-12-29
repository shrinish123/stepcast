// Keeps Chrome's debugging banner ("stepcast started debugging this
// browser") up while a recording goes without the debugger, so the page
// does not change size each time the debugger is attached again.
//
// The banner belongs to the extension, not to a tab: Chrome shows it while
// any of the extension's debugger sessions is attached, and for 5 s after
// the last one goes. Each time it comes back it pushes every page down (by
// 57 px in Chrome for Testing 159 and 160). Another extension's frame in a
// recorded page cuts off the tab's session (see src/recorder.js), so the
// banner would come and go with the frame. The keeper is one more session,
// on this extension's own offscreen document, which no page's frame can
// cut off: while it is attached the banner stays, and attaching to the tab
// again never moves the page. Measured in Chrome for Testing 159: attaching
// to the offscreen document's target is allowed, it is not cut off when a
// frame of another extension comes into the recorded tab, and the banner
// stays through the tab's cut-off and goes 5 s after the keeper detaches.
//
// It is held from the first time a recording goes without the debugger (a
// recording that keeps it costs nothing) until that recording ends. The
// document is the video's (src/video.js), held open meanwhile.

import { OFFSCREEN_URL } from './video-format.js';

const DEBUGGER_VERSION = '1.3';

export class BannerKeeper {
  /**
   * @param {{holdDocument(): Promise<void>, releaseDocument(): void}} document the offscreen document's owner
   * @param {() => void} [detached] told when it detaches (the banner goes 5 s later)
   */
  constructor(document, detached = () => {}) {
    this.document = document;
    this.detached = detached;
    /** The recordings it is held for, by session ID. */
    this.holders = new Set();
    /** The debuggee it is attached to, once it is. */
    this.target = null;
    /** Getting it under way, if any. */
    this.pending = null;
  }

  /** Whether it is attached, so the banner is up. */
  get held() {
    return this.target !== null;
  }

  /** Holds it for `id`; resolves to whether it is attached. Never rejects. */
  hold(id) {
    this.holders.add(id);
    if (this.target) return Promise.resolve(true);
    this.pending ??= this.attach().finally(() => {
      this.pending = null;
    });
    return this.pending;
  }

  async attach() {
    let holding = false;
    try {
      const opening = this.document.holdDocument();
      holding = true;
      await opening;
      const url = chrome.runtime.getURL(OFFSCREEN_URL);
      const found = (await chrome.debugger.getTargets()).find((target) => target.url === url);
      if (!found) throw new Error('no offscreen document');
      const target = { targetId: found.id };
      await chrome.debugger.attach(target, DEBUGGER_VERSION);
      this.target = target;
    } catch {
      // Without it, the recorder attaches again only where the banner would not come back often (see mayReattach).
      if (holding) this.document.releaseDocument();
      return false;
    }
    // Every recording it was for ended meanwhile.
    if (this.holders.size === 0) this.letGo();
    return this.target !== null;
  }

  /** Lets it go for `id`; the last one detaches it. */
  release(id) {
    if (!this.holders.delete(id) || this.holders.size > 0) return;
    if (this.target) this.letGo();
  }

  letGo() {
    const target = this.target;
    this.target = null;
    this.detached();
    chrome.debugger.detach(target).catch(() => {});
    this.document.releaseDocument();
  }

  /** Chrome detached a debuggee; returns whether it was the keeper's (its document closed). */
  onDetach(source) {
    if (!this.target || source?.targetId !== this.target.targetId) return false;
    this.target = null;
    this.document.releaseDocument();
    return true;
  }
}
