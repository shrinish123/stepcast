// The network table's headers (templates/panels.js): every header with a
// sort button has something to sort by, so a click on any header never
// breaks the list; the headers without text have names.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <columns>'), source.indexOf('// </columns>'));
const context = {};
vm.runInNewContext(`${part}; this.COLUMNS = COLUMNS; this.SORT_VALUES = SORT_VALUES; this.COLUMN_NAMES = COLUMN_NAMES;`, context);
const { COLUMNS, SORT_VALUES, COLUMN_NAMES } = context;

const request = {
  index: 0, name: 'pay', url: new URL('https://shop.test/api/pay'), status: 402, size: 169, duration: 3,
  row: { at: 4100, state: 'ok' }, entry: { request: { method: 'POST' }, _resourceType: 'Fetch' },
};

test('a click on any header sorts by a value, or the header has no button', () => {
  // The headers a click can reach are the ones with a sort value; the
  // kind icon's header is not one of them.
  const sortable = COLUMNS.map(([key]) => key).filter((key) => SORT_VALUES[key]);
  assert.ok(!sortable.includes('kind'));
  for (const key of sortable) {
    assert.equal(typeof SORT_VALUES[key], 'function', key);
    assert.doesNotThrow(() => SORT_VALUES[key](request), key);
  }
  for (const key of Object.keys(SORT_VALUES)) assert.ok(COLUMNS.some(([k]) => k === key), `${key} is a column`);
});

test('the headers with no text have names', () => {
  for (const [key, label] of COLUMNS) {
    if (!label) assert.ok(COLUMN_NAMES[key], key);
  }
});
