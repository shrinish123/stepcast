// The toolbar popup: shows whether stepcast can record, and starts or stops
// recording the current tab. State lives in the service worker; the popup
// asks for it on open and whenever a new report is saved.

const statusEl = document.getElementById('status');
const reportEl = document.getElementById('report');
const startButton = document.getElementById('start');
const stopButton = document.getElementById('stop');

/** Sends a request to the service worker; a failure becomes `{ok: false}`. */
async function ask(request) {
  try {
    return (await chrome.runtime.sendMessage(request)) ?? { ok: false, error: 'no reply' };
  } catch (error) {
    return { ok: false, error: error instanceof Error ? error.message : String(error) };
  }
}

function render(state) {
  if (!state.connected) {
    const reason = state.error ? ` (${state.error})` : '';
    statusEl.textContent = `Can't reach the stepcast app${reason}. Run \`stepcast install\`, then reload this extension.`;
  } else {
    statusEl.textContent = state.recording ? 'Recording' : 'Ready';
  }
  startButton.disabled = !state.connected || state.recording;
  stopButton.disabled = !state.recording;
  reportEl.textContent = state.lastReport ? `Last report: ${state.lastReport}` : '';
}

async function refresh() {
  render(await ask({ popup: 'status' }));
}

startButton.addEventListener('click', async () => {
  startButton.disabled = true;
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const result = tab ? await ask({ popup: 'start', tabId: tab.id }) : { ok: false, error: 'no active tab' };
  await refresh();
  if (!result.ok) statusEl.textContent = `Could not start: ${result.error}`;
});

stopButton.addEventListener('click', async () => {
  stopButton.disabled = true;
  const result = await ask({ popup: 'stop' });
  await refresh();
  // The report line updates when the host reports the saved file.
  statusEl.textContent = result.ok ? 'Building report…' : `Could not stop: ${result.error}`;
});

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && changes.lastReport) refresh();
});

refresh();
