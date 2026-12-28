// Real-world long strings in the report's panels (templates/panels.js): a
// hashed chunk's name is cut from the front so its file:line shows, and
// nothing is cut inside a character (emoji, RTL text).

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <tail>'), source.indexOf('// </tail>'));
const context = {};
vm.runInNewContext(`${part}; this.tail = tail;`, context);
const { tail } = context;

test('a hashed chunk name keeps its end', () => {
  const name = '179935843cc22102f824f8bbe007cfe17997c36a-chunk-AYG3QWERTYUIOPASDFGHJKL.js:1';
  const cut = tail(name);
  assert.equal(Array.from(cut).length, 32);
  assert.ok(cut.startsWith('…'));
  assert.ok(cut.endsWith('ASDFGHJKL.js:1'));
});

test('a short name is left whole', () => {
  assert.equal(tail('app.js:12'), 'app.js:12');
});

test('emoji and RTL text are cut between characters, never inside one', () => {
  const text = `${'😀'.repeat(40)}مرحبا.js:3`;
  const cut = tail(text);
  assert.equal(Array.from(cut).length, 32);
  assert.ok(!cut.includes('\uFFFD'));
  assert.ok(cut.endsWith('مرحبا.js:3'));
});
