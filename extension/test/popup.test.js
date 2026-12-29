// extension/popup/popup.js in a node:vm context with a small fake DOM and a
// fake service worker: the one button that applies shows, and keyboard focus
// stays on a button through Record and Stop.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../popup/popup.js', import.meta.url), 'utf8');

/** Runs the popup; `state` is what the worker says, and a start or a stop flips it. */
function popup({ draft, recording = false, status } = {}) {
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
        (listeners[type] ??= []).push(fn);
      },
      focus() {
        if (!node.hidden && !node.disabled) document.activeElement = node;
      },
      click: () => listeners.click?.forEach((fn) => fn()),
      key: (event) => listeners.keydown?.forEach((fn) => fn({ isComposing: false, preventDefault() {}, ...event })),
      type: (text) => {
        node.value = text;
        listeners.input?.forEach((fn) => fn());
      },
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
  const nodes = Object.fromEntries(['status', 'report', 'start', 'stop', 'add', 'video', 'redact', 'follow', 'details', 'title', 'description', 'details-cut'].map((id) => [id, element(id)]));
  document.getElementById = (id) => nodes[id];
  const state = { connected: true, recording, recordings: recording ? ['s1'] : [], tabs: [], ...status };
  /** Each start is a new recording, with a session id of its own. */
  let starts = recording ? 1 : 0;
  const sent = [];
  const session = new Map(draft ? [['stopDetails', draft]] : []);
  const sendMessage = async (request) => {
    sent.push(request);
    if (request.popup === 'start') {
      state.recording = true;
      starts += 1;
      state.recordings = [`s${starts}`];
      state.tabs = [{ id: 1, title: 'A' }];
      return { ok: true };
    }
    if (request.popup === 'stop') {
      state.recording = false;
      state.recordings = [];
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
  /** The popup's own refresh, which runs on a timer in Chrome. */
  let refresh = () => {};
  const setInterval = (fn) => {
    refresh = fn;
    return 0;
  };
  vm.runInNewContext(SOURCE, { document, chrome, setInterval, Date, Promise, Error, String, Boolean });
  return { document, nodes, sent, session, state, refresh: () => refresh() };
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
  const { nodes, sent, session } = popup({ draft: { title: 'Board is empty', description: '', recording: ['s1'] }, recording: true });
  await settle();
  // The draft kept from a popup closed before, for this recording.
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

test('a draft left by a recording stopped elsewhere is not shown for the next one', async () => {
  // Stopped from the CLI with the popup closed; a new recording (s2) started since.
  const { nodes, session, state } = popup({ draft: { title: 'Old title', description: 'Old', recording: ['s1'] }, recording: true });
  state.recordings = ['s2'];
  await settle();
  assert.equal(nodes.title.value, '');
  assert.equal(nodes.description.value, '');
  assert.equal(session.has('stopDetails'), false);
});

test('what was typed is dropped once the recording ends anywhere but the popup', async () => {
  const { nodes, session, state } = popup({ recording: true });
  await settle();
  nodes.title.value = 'Typed';
  await settle();
  // A stop from the CLI: the next status says nothing is recorded.
  state.recording = false;
  state.recordings = [];
  nodes.start.click();
  await settle();
  assert.equal(nodes.title.value, '');
  assert.equal(session.has('stopDetails'), false);
});

test('the title and description fields cut nothing themselves: a paste is cut between words by details(), then redacted before the host cuts it', () => {
  const html = readFileSync(new URL('../popup/popup.html', import.meta.url), 'utf8');
  assert.doesNotMatch(html, /<input id="title"[^>]* maxlength=/);
  assert.doesNotMatch(html, /<textarea id="description"[^>]* maxlength=/);
});

test('the draft stays while the recording gains or loses a tab, and goes with it', async () => {
  const { nodes, session, state, refresh } = popup({ draft: { title: 'Board is empty', description: '', recording: ['s1'] }, recording: true });
  await settle();
  assert.equal(nodes.title.value, 'Board is empty');
  // `stepcast start` records another tab: s1 and s2.
  state.recordings = ['s1', 's2'];
  refresh();
  await settle();
  assert.equal(nodes.title.value, 'Board is empty');
  // The first tab closes: s2 alone, still the same recording.
  state.recordings = ['s2'];
  refresh();
  await settle();
  assert.equal(nodes.title.value, 'Board is empty');
  assert.deepEqual([...session.get('stopDetails').recording], ['s2']);
  // Stopped elsewhere, and a new recording (s3) started: the draft is gone.
  state.recordings = ['s3'];
  refresh();
  await settle();
  assert.equal(nodes.title.value, '');
  assert.equal(session.has('stopDetails'), false);
});

test('past what the report keeps, the popup says what it will cut', async () => {
  const { nodes } = popup({ recording: true });
  await settle();
  nodes.title.type('x'.repeat(200));
  assert.equal(nodes['details-cut'].hidden, true);
  nodes.title.type('x'.repeat(201));
  assert.equal(nodes['details-cut'].hidden, false);
  assert.equal(nodes['details-cut'].textContent, 'The report cuts the title to 200 characters.');
  nodes.description.type('y'.repeat(4001));
  assert.equal(nodes['details-cut'].textContent, 'The report cuts the title to 200 and the description to 4,000 characters.');
  nodes.title.type('short');
  nodes.description.type('');
  assert.equal(nodes['details-cut'].hidden, true);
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
