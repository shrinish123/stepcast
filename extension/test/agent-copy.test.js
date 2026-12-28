// "Copy for agent" in the report (templates/agent.js): the button shows
// once the script runs, and a click puts the report's brief on the
// clipboard exactly as the report wrote it, with or without the clipboard
// API.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/agent.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <agent-copy>'), source.indexOf('// </agent-copy>'));
const context = {};
vm.runInNewContext(`${part}; this.copyText = copyText;`, context);
const { copyText } = context;

/** Just enough of a document for agent.js: the button, the brief, a body and textareas. */
function fakeDocument({ brief, execCommand = () => true } = {}) {
  const listeners = {};
  const button = {
    hidden: true,
    addEventListener: (type, fn) => { listeners[type] = fn; },
    click: () => listeners.click(),
  };
  const body = { children: [], append(node) { this.children.push(node); node.isConnected = true; } };
  const doc = {
    body,
    copied: [],
    querySelector: (selector) => (selector === '.agent-copy' ? button : null),
    getElementById: (id) => (id === 'agent-brief' && brief !== undefined ? { textContent: brief } : null),
    createElement: (tag) => ({
      tag,
      value: '',
      isConnected: false,
      classList: { add() {}, remove() {} },
      setAttribute() {},
      select() { doc.selected = this.value; },
      remove() { this.isConnected = false; },
    }),
    execCommand(command) {
      doc.copied.push([command, doc.selected]);
      return execCommand(command);
    },
  };
  return { doc, button };
}

function clipboard({ refuse = false } = {}) {
  const written = [];
  return {
    written,
    clipboard: {
      writeText: async (text) => {
        if (refuse) throw new Error('NotAllowedError');
        written.push(text);
      },
    },
  };
}

/** Runs the whole of agent.js on `doc`, and waits for what a click started. */
function run(doc, nav) {
  const timers = [];
  vm.runInNewContext(source, {
    document: doc,
    navigator: nav,
    setTimeout: (fn) => timers.push(fn),
    clearTimeout: () => {},
  });
}
const settle = () => new Promise((resolve) => setImmediate(resolve));

test('copyText uses the clipboard API when the page has it', async () => {
  const { doc } = fakeDocument();
  const nav = clipboard();
  assert.equal(await copyText('# Brief', doc, nav), true);
  assert.deepEqual(nav.written, ['# Brief']);
  assert.deepEqual(doc.copied, []);
});

test('without the clipboard API, copyText copies from a selected textarea and removes it', async () => {
  const { doc } = fakeDocument();
  assert.equal(await copyText('# Brief', doc, clipboard({ refuse: true })), true);
  assert.deepEqual(doc.copied, [['copy', '# Brief']]);
  assert.equal(doc.body.children.length, 1);
  assert.equal(doc.body.children[0].isConnected, false, 'the textarea is gone again');
});

test('copyText says when the browser refused both ways', async () => {
  const { doc } = fakeDocument({ execCommand: () => false });
  assert.equal(await copyText('x', doc, clipboard({ refuse: true })), false);
  const { doc: throwing } = fakeDocument({ execCommand: () => { throw new Error('no'); } });
  assert.equal(await copyText('x', throwing, clipboard({ refuse: true })), false);
});

test('the button shows once the script runs, and a click copies the brief as the report wrote it', async () => {
  const brief = '# Cart\n\n- Page: https://a.test/?q=<b>&x\n\n1. Clicked button “Pay” (`[data-testid=pay]`)\n';
  // As the report writes it into the page: no <, > or & to end the element.
  const written = JSON.stringify(brief).replace(/</g, '\\u003c').replace(/>/g, '\\u003e').replace(/&/g, '\\u0026');
  assert.ok(!/[<>&]/.test(written));
  const { doc, button } = fakeDocument({ brief: written });
  const nav = clipboard();
  run(doc, nav);
  assert.equal(button.hidden, false);
  button.click();
  await settle();
  assert.deepEqual(nav.written, [brief]);
  const toast = doc.body.children.find((node) => node.tag === 'div');
  assert.equal(toast.textContent, 'Copied a summary of this session for an agent.');
});

test('without a brief the button stays hidden', () => {
  for (const brief of [undefined, '', '"', '""', '42']) {
    const { doc, button } = fakeDocument({ brief });
    run(doc, clipboard());
    assert.equal(button.hidden, true, `brief ${JSON.stringify(brief)}`);
  }
});
