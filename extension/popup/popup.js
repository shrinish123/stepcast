// The toolbar popup: shows whether stepcast can record, and starts or stops
// recording the current tab. State lives in the service worker; the popup
// asks for it on open and every second while open, because it changes
// without the popup: Chrome reports a missing app only after the port opens,
// the app can exit mid-recording, and the CLI can start or stop a recording.
//
// The popup starts one recording at a time: Start stays disabled while
// anything records. With "Follow new tabs" on, the tabs the recorded tab
// opens join it; while it records, another tab can join it with "Add this
// tab". `stepcast start` can record further tabs apart.
//
// While recording, a title and a description of what went wrong can be
// given for the report, both optional: Stop alone still stops. What is typed
// is kept for the browser session (chrome.storage.session), as the popup
// closes when it loses focus, and forgotten once a stop takes it.

const REFRESH_MS = 1000;
/** How long the result of a button stays in the status line. */
const RESULT_MS = 4000;

const statusEl = document.getElementById('status');
const reportEl = document.getElementById('report');
const startButton = document.getElementById('start');
const stopButton = document.getElementById('stop');
const videoToggle = document.getElementById('video');
const redactToggle = document.getElementById('redact');
const followToggle = document.getElementById('follow');
const addButton = document.getElementById('add');
const detailsBox = document.getElementById('details');
const titleInput = document.getElementById('title');
const descriptionInput = document.getElementById('description');

/** chrome.storage.session key of the title and description typed, until a stop takes them. */
const DETAILS_DRAFT = 'stopDetails';

chrome.storage.session
  ?.get(DETAILS_DRAFT)
  .then((stored) => {
    const draft = stored?.[DETAILS_DRAFT];
    // Not over what was typed meanwhile.
    if (typeof draft?.title === 'string' && !titleInput.value) titleInput.value = draft.title;
    if (typeof draft?.description === 'string' && !descriptionInput.value) descriptionInput.value = draft.description;
  })
  .catch(() => {});

function saveDraft() {
  chrome.storage.session?.set({ [DETAILS_DRAFT]: { title: titleInput.value, description: descriptionInput.value } }).catch(() => {});
}
titleInput.addEventListener('input', saveDraft);
descriptionInput.addEventListener('input', saveDraft);
// Enter in the title stops, as does Ctrl or Cmd+Enter in the description, which takes Enter for its lines.
titleInput.addEventListener('keydown', (event) => {
  if (event.key === 'Enter' && !event.isComposing) {
    event.preventDefault();
    if (!stopButton.disabled && !stopButton.hidden) stopButton.click();
  }
});
descriptionInput.addEventListener('keydown', (event) => {
  if (event.key === 'Enter' && (event.ctrlKey || event.metaKey) && !event.isComposing) {
    event.preventDefault();
    if (!stopButton.disabled && !stopButton.hidden) stopButton.click();
  }
});

/** chrome.storage.local key of the video toggle, kept between popups. */
const VIDEO_SETTING = 'recordVideo';
/** And of "Follow new tabs", on unless turned off. */
const FOLLOW_SETTING = 'followTabs';

/**
 * Whether the video toggle shows the saved setting yet. Until then it is
 * off and the start button waits, so a quick click never films a person who
 * turned video off.
 */
let settingsLoaded = false;

// Video is on unless turned off: a person recording from here usually wants
// to see what happened. The toggle's tooltip says the video isn't redacted.
// Secrets are hidden unless turned off, for a test account, in this popup:
// that choice is never stored, so every recording hides them unless the
// person turns it off for that one.
chrome.storage.local
  .get([VIDEO_SETTING, FOLLOW_SETTING])
  .catch(() => ({}))
  .then((stored) => {
    videoToggle.checked = stored[VIDEO_SETTING] !== false;
    followToggle.checked = stored[FOLLOW_SETTING] !== false;
    settingsLoaded = true;
    refresh();
  });
videoToggle.addEventListener('change', () => {
  chrome.storage.local.set({ [VIDEO_SETTING]: videoToggle.checked }).catch(() => {});
});
followToggle.addEventListener('change', () => {
  chrome.storage.local.set({ [FOLLOW_SETTING]: followToggle.checked }).catch(() => {});
});

const BUILDING = 'Building report…';

/** The result of the last button press, shown instead of the state until `until`. */
let result = { text: '', until: 0 };
/** A button's request is out; its button stays disabled until the answer. */
let pending = false;

/** Sends a request to the service worker; a failure becomes `{ok: false}`. */
async function ask(request) {
  try {
    return (await chrome.runtime.sendMessage(request)) ?? { ok: false, error: 'no reply' };
  } catch (error) {
    return { ok: false, error: error instanceof Error ? error.message : String(error) };
  }
}

/** The tab this popup belongs to, once known. */
let activeTabId = null;
chrome.tabs.query({ active: true, currentWindow: true }).then(
  ([tab]) => {
    activeTabId = tab?.id ?? null;
  },
  () => {},
);

const MAX_TITLE = 60;

/** How to name a recorded tab: "this tab", or its title. */
function tabName(tab) {
  if (tab.id === activeTabId) return 'this tab';
  const title = (tab.title || tab.url || 'a tab without a title').replace(/\s+/g, ' ').trim();
  return `“${title.length > MAX_TITLE ? `${title.slice(0, MAX_TITLE - 1)}…` : title}”`;
}

/** Tabs the recording's tabs opened that it could not take, said after the rest. */
function skippedText(tabs) {
  const skipped = Math.max(0, ...tabs.map((tab) => tab.skipped ?? 0));
  return skipped > 0 ? `; ${skipped} ${skipped === 1 ? 'tab it opened was' : 'tabs it opened were'} not recorded` : '';
}

function recordingText(tabs = []) {
  if (tabs.length === 0) return 'Recording';
  if (tabs.length === 1) {
    const [tab] = tabs;
    // Chrome refused the debugger (another extension's frame is on the page): the report says what that leaves out.
    const without = tab.debugger === false ? ', without the debugger (no request bodies)' : '';
    const shown = tab.redact === false ? ', secrets not hidden' : '';
    const video = tab.video ? ' with video' : tab.videoFailure ? `, no video (it ${tab.videoFailure})` : '';
    return `Recording ${tabName(tab)}${video}${shown}${without}${skippedText(tabs)}`;
  }
  const shown = tabs.some((tab) => tab.redact === false) ? ', secrets not hidden' : '';
  return `Recording ${tabs.length} tabs${shown}: ${tabs.map(tabName).join(', ')}${skippedText(tabs)}`;
}

function stateText(state) {
  if (!state.connected) {
    const reason = state.error ? ` (${state.error})` : '';
    return `Can't reach the stepcast app${reason}. Run \`stepcast install\`, then reload this extension.`;
  }
  // The extension and the app do not match: recording would lose most of the session.
  if (state.mismatch && !state.recording) return `Can't record: ${state.mismatch}.`;
  // A host just started may take a few seconds to answer its hello.
  if (state.waiting && !state.recording) return `${state.waiting[0].toUpperCase()}${state.waiting.slice(1)}.`;
  if (state.recording) return recordingText(state.tabs);
  // Ready says nothing the Record button does not: only a notice shows.
  return state.notice ?? '';
}

/** Sets `el`'s text only when it changes, so a screen reader hears each change once, not every refresh. */
function setText(el, text) {
  if (el.textContent !== text) el.textContent = text;
}

function render(state) {
  // A stop forgets the last report, so one known now is this stop's answer:
  // "Building report…" no longer holds, even if it came before the reply.
  const answered = result.text === BUILDING && Boolean(state.lastReport || state.reportFailed);
  setText(statusEl, Date.now() < result.until && !answered ? result.text : stateText(state));
  // One button, the one that applies, in one place: Stop while recording.
  // Focus on the button that goes moves to the one that takes its place.
  const focused = document.activeElement === startButton || document.activeElement === stopButton;
  startButton.hidden = state.recording;
  stopButton.hidden = !state.recording;
  detailsBox.hidden = !state.recording;
  if (focused) (state.recording ? stopButton : startButton).focus();
  startButton.disabled = pending || !state.connected || Boolean(state.mismatch) || Boolean(state.waiting) || state.recording || !settingsLoaded;
  // They apply to the next recording, which cannot start until this one
  // stops: out of sight meanwhile, as the status says whether this one has
  // video or shows secrets, but keeping their place so the button below
  // does not move.
  // A tab not recorded can join the recording going on.
  const recordedHere = (state.tabs ?? []).some((tab) => tab.id === activeTabId);
  addButton.hidden = !state.recording || recordedHere || activeTabId === null;
  addButton.disabled = pending || !state.connected || Boolean(state.mismatch);
  for (const toggle of [videoToggle, redactToggle, followToggle]) {
    toggle.closest('label').classList.toggle('kept-out', state.recording);
    toggle.disabled = state.recording || !settingsLoaded;
  }
  stopButton.disabled = pending || !state.recording;
  if (state.lastReport) setText(reportEl, `Last report: ${state.lastReport}`);
  else if (state.reportFailed) setText(reportEl, `No report: ${state.reportFailed}`);
  else setText(reportEl, '');
}

async function refresh() {
  render(await ask({ popup: 'status' }));
}

/** Sends a button's request, then shows `describe(reply)`, if anything, with the new state. */
async function press(request, describe) {
  // A disabled button loses focus to the page: note it now, give it back
  // (to whichever button then shows) once the new state is drawn.
  const hadFocus = document.activeElement === startButton || document.activeElement === stopButton;
  pending = true;
  startButton.disabled = true;
  stopButton.disabled = true;
  const reply = await request();
  pending = false;
  const text = describe(reply);
  result = { text: text ?? '', until: text ? Date.now() + RESULT_MS : 0 };
  await refresh();
  if (hadFocus) (startButton.hidden ? stopButton : startButton).focus();
}

startButton.addEventListener('click', () =>
  press(
    async () => {
      const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
      if (!tab) return { ok: false, error: 'no active tab' };
      const reply = await ask({
        popup: 'start',
        tabId: tab.id,
        video: videoToggle.checked,
        redact: redactToggle.checked,
        follow: followToggle.checked,
      });
      // Off was for this recording: the next one hides secrets unless turned off again.
      if (reply.ok) redactToggle.checked = true;
      return reply;
    },
    (reply) => (reply.ok ? null : `Could not start: ${reply.error}`),
  ),
);

addButton.addEventListener('click', () =>
  press(
    async () => (activeTabId === null ? { ok: false, error: 'no active tab' } : ask({ popup: 'add', tabId: activeTabId })),
    (reply) =>
      reply.ok
        ? `Added this tab${reply.redact === false ? ', with secrets not hidden, as in the rest of this recording' : ''}`
        : `Could not add this tab: ${reply.error}`,
  ),
);

stopButton.addEventListener('click', () =>
  press(
    async () => {
      const reply = await ask({ popup: 'stop', title: titleInput.value, description: descriptionInput.value });
      // Taken by this stop: the next recording starts with empty fields.
      if (reply.ok) {
        titleInput.value = '';
        descriptionInput.value = '';
        chrome.storage.session?.remove(DETAILS_DRAFT).catch(() => {});
      }
      return reply;
    },
    // The report line updates when the host reports the saved file, or
    // why it could not build it.
    (reply) => (reply.ok ? BUILDING : `Could not stop: ${reply.error}`),
  ),
);

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && (changes.lastReport || changes.reportFailed)) refresh();
});

refresh();
setInterval(refresh, REFRESH_MS);
