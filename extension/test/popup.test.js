// extension/popup/popup.js in a node:vm context with a small fake DOM and a
// fake service worker: the one button that applies shows, and keyboard focus
// stays on a button through Record and Stop.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../popup/popup.js', import.meta.url), 'utf8');

/** Runs the popup; `state` is what the worker says, and a start or a stop flips it. */
function popup({ draft, status } = {}) {
  const document = { activeElement: null };
  const element = (id) => {
    const listeners = {};
    const node = {
      id,
      textContent: '',
      value: '',
      hidden: false,
      checked: false,
      classList: { toggle() {} },
      closest: () => ({ classList: { toggle() {} } }),
      addEventListener: (type, fn) => {
        listeners[type] = fn;
      },
      focus() {
        if (!node.hidden && !node.disabled) document.activeElement = node;
      },
      click: () => listeners.click?.(),
      key: (event) => listeners.keydown?.({ isComposing: false, preventDefault() {}, ...event }),
    };
    // A button that is disabled or hidden loses focus to the page, as in Chrome.
    for (const key of ['disabled', 'hidden']) {
      let value = false;
      Object.defineProperty(node, key, {
        get: () => value,
        set: (next) => {
          value = next;
          if (next && document.activeElement === node) document.activeElement = null;
        },
      });
    }
    return node;
  };
  const nodes = Object.fromEntries(['status', 'report', 'start', 'stop', 'add', 'video', 'redact', 'follow', 'details', 'title', 'description'].map((id) => [id, element(id)]));
  document.getElementById = (id) => nodes[id];
  const state = { connected: true, recording: false, tabs: [], ...status };
  const sent = [];
  const session = new Map(draft ? [['stopDetails', draft]] : []);
  const sendMessage = async (request) => {
    sent.push(request);
    if (request.popup === 'start') {
      state.recording = true;
      state.tabs = [{ id: 1, title: 'A' }];
      return { ok: true };
    }
    if (request.popup === 'stop') {
      state.recording = false;
      return { ok: true };
    }
    return { ...state };
  };
  const chrome = {
    storage: {
      local: { get: async () => ({}), set: async () => {} },
      session: {
        get: async (key) => (session.has(key) ? { [key]: session.get(key) } : {}),
        set: async (items) => {
          for (const [key, value] of Object.entries(items)) session.set(key, value);
        },
        remove: async (key) => {
          session.delete(key);
        },
      },
      onChanged: { addListener() {} },
    },
    runtime: { sendMessage },
    tabs: { query: async () => [{ id: 1 }] },
  };
  vm.runInNewContext(SOURCE, { document, chrome, setInterval: () => 0, Date, Promise, Error, String, Boolean });
  return { document, nodes, sent, session };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 20));

test('focus moves to Stop after Record, and back to Record after Stop', async () => {
  const { document, nodes } = popup();
  await settle();
  assert.equal(nodes.start.hidden, false);
  assert.equal(nodes.stop.hidden, true);
  nodes.start.focus();
  assert.equal(document.activeElement, nodes.start);

  nodes.start.click();
  await settle();
  assert.equal(nodes.start.hidden, true, 'only the button that applies');
  assert.equal(document.activeElement, nodes.stop, 'focus is not lost to the page');

  nodes.stop.click();
  await settle();
  assert.equal(nodes.stop.hidden, true);
  assert.equal(document.activeElement, nodes.start);
});

test('a press without focus on a button does not take focus', async () => {
  const { document, nodes } = popup();
  await settle();
  nodes.start.click();
  await settle();
  assert.equal(document.activeElement, null);
});

test('the title and description show only while recording, and Stop alone still stops', async () => {
  const { nodes, sent } = popup();
  await settle();
  assert.equal(nodes.details.hidden, true);
  nodes.start.click();
  await settle();
  assert.equal(nodes.details.hidden, false);
  nodes.stop.click();
  await settle();
  assert.deepEqual({ ...sent.find((r) => r.popup === 'stop') }, { popup: 'stop', title: '', description: '' });
  assert.equal(nodes.details.hidden, true);
});

test('Stop sends what was typed and forgets it; Enter in the title stops', async () => {
  const { nodes, sent, session } = popup({ draft: { title: 'Board is empty', description: '' } });
  await settle();
  nodes.start.click();
  await settle();
  // The draft kept from a popup closed before.
  assert.equal(nodes.title.value, 'Board is empty');
  nodes.description.value = 'Opened the board.\nNo runs.';
  // Enter in the description is a new line; Ctrl+Enter stops.
  nodes.description.key({ key: 'Enter' });
  await settle();
  assert.equal(sent.some((r) => r.popup === 'stop'), false);
  nodes.title.key({ key: 'Enter' });
  await settle();
  assert.deepEqual({ ...sent.find((r) => r.popup === 'stop') }, { popup: 'stop', title: 'Board is empty', description: 'Opened the board.\nNo runs.' });
  assert.equal(nodes.title.value, '');
  assert.equal(nodes.description.value, '');
  assert.equal(session.has('stopDetails'), false);
});

test('while the app has not answered yet, the popup says so and Record waits', async () => {
  const { nodes } = popup({ status: { waiting: 'the stepcast app has not answered yet', mismatch: null } });
  await settle();
  assert.equal(nodes.status.textContent, 'The stepcast app has not answered yet.');
  assert.equal(nodes.start.disabled, true);
});

test('a recording whose video could not start says so', async () => {
  const { nodes } = popup({ status: { recording: true, tabs: [{ id: 1, title: 'A', video: false, videoFailure: 'could not start: no frame came' }] } });
  await settle();
  assert.match(nodes.status.textContent, /^Recording .*, no video \(it could not start: no frame came\)$/);
});
