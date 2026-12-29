// "+2 more (steps 2–3)" under a step (templates/report.js): made for a step
// with folded repeats, and shows and hides them.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/report.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <step-fold>'), source.indexOf('// </step-fold>'));

function element(classes = []) {
  const names = new Set(classes);
  const attributes = {};
  const made = {
    nextElementSibling: null,
    dataset: {},
    children: [],
    classList: { contains: (name) => names.has(name), toggle: (name, on) => (on ? names.add(name) : names.delete(name)) },
    getAttribute: (name) => attributes[name],
    setAttribute: (name, value) => {
      attributes[name] = value;
    },
    addEventListener: (type, listener) => {
      made[type] = listener;
    },
    append: (child) => made.children.push(child),
  };
  made.lastElementChild = made;
  return made;
}

test('the button names the folded steps, controls their rows, and opens them only', () => {
  const rows = [element(), element(['repeat']), element(['repeat']), element(), element(['repeat'])];
  rows.forEach((row, i) => {
    row.nextElementSibling = rows[i + 1] ?? null;
  });
  rows[0].dataset = { more: '2', folds: 'steps 2–3' };
  const document = { querySelectorAll: () => [rows[0]], createElement: () => element() };
  vm.runInNewContext(part, { document });
  const [button] = rows[0].children;
  const open = () => rows.map((row) => row.classList.contains('open'));

  assert.equal(button.textContent, '+2 more (steps 2–3)');
  assert.equal(button.getAttribute('aria-controls'), `${rows[1].id} ${rows[2].id}`);
  button.click();
  assert.deepEqual(open(), [false, true, true, false, false]);
  assert.equal(button.textContent, 'Show less');
  assert.equal(button.getAttribute('aria-expanded'), 'true');
  button.click();
  assert.deepEqual(open(), [false, false, false, false, false]);
  assert.equal(button.textContent, '+2 more (steps 2–3)');
});
