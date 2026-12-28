// The console's chip row (templates/panels.js, fitChips): the chips' names
// when they fit on one line, their icons when only those do, more lines when
// not even those do, so no chip is ever out of sight.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <fit-chips>'), source.indexOf('// </fit-chips>'));
const context = {};
vm.runInNewContext(`${part}; this.fitChips = fitChips;`, context);
const { fitChips } = context;

/** A row `width` wide whose chips need `names` px with names, `icons` px as icons, one line. */
function row(width, names, icons) {
  const classes = new Set(['icons', 'wrap']);
  return {
    classes,
    classList: { add: (...c) => c.forEach((x) => classes.add(x)), remove: (...c) => c.forEach((x) => classes.delete(x)) },
    clientWidth: width,
    get scrollWidth() {
      if (classes.has('wrap')) return width;
      return classes.has('icons') ? icons : names;
    },
  };
}

test('names when they fit, whatever the row showed before', () => {
  const r = row(600, 575, 330);
  assert.equal(fitChips(r), 'names');
  assert.deepEqual([...r.classes], []);
});

test('icons when the names do not fit but the icons do', () => {
  const r = row(500, 860, 330);
  assert.equal(fitChips(r), 'icons');
  assert.deepEqual([...r.classes], ['icons']);
});

test('more lines when not even the icons fit', () => {
  const r = row(286, 860, 330);
  assert.equal(fitChips(r), 'wrap');
  assert.deepEqual([...r.classes].sort(), ['icons', 'wrap']);
});
