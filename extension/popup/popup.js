// The toolbar popup: shows whether stepcast can record, and starts or stops
// recording the current tab. State lives in the service worker; the popup
// asks for it on open and every second while open, because it changes
// without the popup: Chrome reports a missing app only after the port opens,
// the app can exit mid-recording, and the CLI can start or stop a recording.

const REFRESH_MS = 1000;
/** How long the result of a button stays in the status line. */
const RESULT_MS = 4000;

const statusEl = document.getElementById('status');
const reportEl = document.getElementById('report');
const startButton = document.getElementById('start');
const stopButton = document.getElementById('stop');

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

function stateText(state) {
  if (!state.connected) {
    const reason = state.error ? ` (${state.error})` : '';
    return `Can't reach the stepcast app${reason}. Run \`stepcast install\`, then reload this extension.`;
  }
  if (state.recording) return 'Recording';
  return state.notice ? `Ready. ${state.notice}` : 'Ready';
}

function render(state) {
  statusEl.textContent = Date.now() < result.until ? result.text : stateText(state);
  startButton.disabled = pending || !state.connected || state.recording;
  stopButton.disabled = pending || !state.recording;
  reportEl.textContent = state.lastReport ? `Last report: ${state.lastReport}` : '';
}

async function refresh() {
  render(await ask({ popup: 'status' }));
}

/** Sends a button's request, then shows `describe(reply)`, if anything, with the new state. */
async function press(request, describe) {
  pending = true;
  startButton.disabled = true;
  stopButton.disabled = true;
  const reply = await request();
  pending = false;
  const text = describe(reply);
  result = { text: text ?? '', until: text ? Date.now() + RESULT_MS : 0 };
  await refresh();
}

startButton.addEventListener('click', () =>
  press(
    async () => {
      const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
      return tab ? ask({ popup: 'start', tabId: tab.id }) : { ok: false, error: 'no active tab' };
    },
    (reply) => (reply.ok ? null : `Could not start: ${reply.error}`),
  ),
);

stopButton.addEventListener('click', () =>
  press(
    () => ask({ popup: 'stop' }),
    // The report line updates when the host reports the saved file.
    (reply) => (reply.ok ? 'Building report…' : `Could not stop: ${reply.error}`),
  ),
);

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && changes.lastReport) refresh();
});

refresh();
setInterval(refresh, REFRESH_MS);
