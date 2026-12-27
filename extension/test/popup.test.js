// extension/popup/popup.js in a node:vm context with a small fake DOM and a
// fake service worker: the one button that applies shows, and keyboard focus
// stays on a button through Record and Stop.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../popup/popup.js', import.meta.url), 'utf8');

/** Runs the popup; `state` is what the worker says, and a start or a stop flips it. */
function popup() {
  const document = { activeElement: null };
  const element = (id) => {
    const listeners = {};
    const node = {
      id,
      textContent: '',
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
  const nodes = Object.fromEntries(['status', 'report', 'start', 'stop', 'video', 'redact'].map((id) => [id, element(id)]));
  document.getElementById = (id) => nodes[id];
  const state = { connected: true, recording: false, tabs: [] };
  const sendMessage = async (request) => {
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
    storage: { local: { get: async () => ({}), set: async () => {} }, onChanged: { addListener() {} } },
    runtime: { sendMessage },
    tabs: { query: async () => [{ id: 1 }] },
  };
  vm.runInNewContext(SOURCE, { document, chrome, setInterval: () => 0, Date, Promise, Error, String, Boolean });
  return { document, nodes };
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
