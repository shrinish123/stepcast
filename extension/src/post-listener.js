// Keeps content/custom-log.js registered to run at document_start while
// anything is recorded, so it listens before any script of a new document.

const SCRIPT = {
  id: 'stepcast-posts',
  js: ['content/custom-log.js'],
  matches: ['<all_urls>'],
  allFrames: true,
  // srcdoc, about:blank, data: and blob: frames too, by the origin that made them (Chrome 119).
  matchOriginAsFallback: true,
  runAt: 'document_start',
  persistAcrossSessions: false,
};

export class PostListener {
  /** The changes asked for, made one after another. */
  queue = Promise.resolve();

  /** `failed(error, wanted)` is told of a change Chrome refused. */
  constructor(failed) {
    this.failed = failed;
  }

  /** Registers the script when `wanted`, else takes it away; never rejects. */
  set(wanted) {
    this.queue = this.queue.then(async () => {
      try {
        const registered = await chrome.scripting.getRegisteredContentScripts({ ids: [SCRIPT.id] });
        if (wanted && registered.length === 0) await chrome.scripting.registerContentScripts([SCRIPT]);
        else if (!wanted && registered.length > 0) await chrome.scripting.unregisterContentScripts({ ids: [SCRIPT.id] });
      } catch (error) {
        // Without it, a new document is heard only once the step listener is in it.
        this.failed(error, wanted);
      }
    });
    return this.queue;
  }
}
