// "+N more" under a step (templates/report.js): shows and hides the identical
// steps that follow it.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/report.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <step-fold>'), source.indexOf('// </step-fold>'));

function row(repeat) {
  const classes = new Set(repeat ? ['step', 'repeat'] : ['step']);
  return {
    nextElementSibling: null,
    classList: { contains: (name) => classes.has(name), toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)) },
  };
}

test('the button opens the folded rows of its step only, and closes them again', () => {
  const rows = [row(false), row(true), row(true), row(false), row(true)];
  rows.forEach((r, i) => {
    r.nextElementSibling = rows[i + 1] ?? null;
  });
  const attributes = { 'aria-expanded': 'false' };
  const button = {
    dataset: { more: '+2 more' },
    textContent: '+2 more',
    getAttribute: (name) => attributes[name],
    setAttribute: (name, value) => {
      attributes[name] = value;
    },
    closest: (selector) => (selector === 'li' ? rows[0] : button),
  };
  let click;
  vm.runInNewContext(part, { document: { addEventListener: (type, listener) => (click = listener) } });
  const open = () => rows.map((r) => r.classList.contains('open'));

  click({ target: button });
  assert.deepEqual(open(), [false, true, true, false, false]);
  assert.equal(button.textContent, 'Show less');
  assert.equal(attributes['aria-expanded'], 'true');

  click({ target: button });
  assert.deepEqual(open(), [false, false, false, false, false]);
  assert.equal(button.textContent, '+2 more');

  click({ target: { closest: () => null } });
});
