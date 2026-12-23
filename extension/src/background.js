// Service worker: wires the native host, the recorder, the page step listener
// and the popup together.

import { NativeHost } from './native-host.js';
import { Recorder } from './recorder.js';

const host = new NativeHost(onHostMessage);
const recorder = new Recorder(host);

/** Messages from the native host: commands from the CLI, and report notices. */
async function onHostMessage(message) {
  try {
    switch (message.type) {
      case 'start': {
        const tab = await findTab(message.match);
        if (!tab) throw new Error('no tab to record');
        await recorder.start(tab);
        break;
      }
      case 'stop':
        await recorder.stopAll();
        break;
      case 'mark':
        recorder.mark(message.text);
        break;
      case 'report':
        await chrome.storage.local.set({ lastReport: message.path });
        break;
      default:
        break;
    }
  } catch (error) {
    host.send({ type: 'error', error: String(error) });
  }
}

/** The first tab whose URL contains `match`, or the active tab. */
async function findTab(match) {
  if (match) {
    const tabs = await chrome.tabs.query({});
    const hit = tabs.find((tab) => tab.url?.includes(match));
    if (hit) return hit;
  }
  const [active] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
  return active;
}

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  if (message.stepcast === 'step' && sender.tab) {
    recorder.onStep(sender.tab.id, message);
    return false;
  }
  switch (message.popup) {
    case 'status':
      chrome.storage.local.get('lastReport').then(({ lastReport }) => {
        reply({ connected: host.connected, error: host.lastError, recording: recorder.recording, lastReport });
      });
      return true;
    case 'start':
      findTab()
        .then((tab) => recorder.start(tab))
        .then(() => reply({ ok: true }), (error) => reply({ ok: false, error: String(error) }));
      return true;
    case 'stop':
      recorder.stopAll().then(() => reply({ ok: true }));
      return true;
    default:
      return false;
  }
});

host.connect();
