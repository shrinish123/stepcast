const statusEl = document.getElementById('status');
const reportEl = document.getElementById('report');
const startButton = document.getElementById('start');
const stopButton = document.getElementById('stop');

async function refresh() {
  const state = await chrome.runtime.sendMessage({ popup: 'status' });
  if (!state.connected) {
    statusEl.textContent = 'The stepcast app is not installed. Run `stepcast install`, then reload this extension.';
  } else {
    statusEl.textContent = state.recording ? 'Recording' : 'Ready';
  }
  startButton.disabled = !state.connected || state.recording;
  stopButton.disabled = !state.recording;
  reportEl.textContent = state.lastReport ? `Last report: ${state.lastReport}` : '';
}

startButton.addEventListener('click', async () => {
  const result = await chrome.runtime.sendMessage({ popup: 'start' });
  if (!result.ok) statusEl.textContent = `Could not start: ${result.error}`;
  else refresh();
});

stopButton.addEventListener('click', async () => {
  await chrome.runtime.sendMessage({ popup: 'stop' });
  statusEl.textContent = 'Building report…';
  // The host sends the report path once it is written.
  setTimeout(refresh, 1500);
});

refresh();
