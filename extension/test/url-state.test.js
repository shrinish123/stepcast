// The report keeps its pane, its player and the panels' filters in the
// address's query (templates/report.js and templates/panels.js, the same
// setParams in each), so a view survives a reload and can be shared.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const part = (file) => {
  const source = readFileSync(new URL(`../../templates/${file}`, import.meta.url), 'utf8');
  return source.slice(source.indexOf('// <url-state>'), source.indexOf('// </url-state>'));
};

/** setParams from `file`, on a page at `href`, with a history that records each replaceState. */
function page(file, href, { refuse = false } = {}) {
  const location = new URL(href);
  const calls = [];
  const history = {
    state: { kept: true },
    replaceState(state, _title, url) {
      if (refuse) throw new Error('SecurityError');
      calls.push({ state, url });
      const next = new URL(url, location.href);
      location.search = next.search;
      location.hash = next.hash;
    },
  };
  const context = { location, history, URLSearchParams };
  vm.runInNewContext(`${part(file)}; this.setParams = setParams;`, context);
  return { setParams: context.setParams, location, calls };
}

for (const file of ['report.js', 'panels.js']) {
  test(`${file}: a filter goes into the query, and the hash and the history state stay`, () => {
    const p = page(file, 'file:///s/report.html#request-3');
    p.setParams({ type: 'fetch', status: '4xx,5xx' });
    assert.equal(p.calls.length, 1);
    assert.equal(p.calls[0].url, '/s/report.html?type=fetch&status=4xx%2C5xx#request-3');
    assert.deepEqual(p.calls[0].state, { kept: true });
  });

  test(`${file}: an empty value takes its key out, and others stay`, () => {
    const p = page(file, 'file:///s/report.html?pane=network&type=fetch&requests=cart');
    p.setParams({ type: '', requests: '' });
    assert.equal(p.location.search, '?pane=network');
    p.setParams({ pane: '' });
    assert.equal(p.calls.at(-1).url, '/s/report.html');
  });

  test(`${file}: nothing changed, nothing written`, () => {
    const p = page(file, 'file:///s/report.html?level=error');
    p.setParams({ level: 'error', messages: '' });
    assert.equal(p.calls.length, 0);
  });

  test(`${file}: a choice the reader made drops the hash, so a reload keeps that choice`, () => {
    const p = page(file, 'file:///s/report.html?pane=network#request-6');
    p.setParams({ pane: 'info' }, true);
    assert.equal(p.calls.at(-1).url, '/s/report.html?pane=info');
    assert.equal(p.location.hash, '');
    // Only the hash to drop: still written.
    const q = page(file, 'file:///s/report.html?level=error#console-2');
    q.setParams({ level: 'error' }, true);
    assert.equal(q.calls.length, 1);
    assert.equal(q.calls[0].url, '/s/report.html?level=error');
  });

  test(`${file}: a view written back after Back keeps the hash it went to`, () => {
    const p = page(file, 'file:///s/report.html#request-2');
    p.setParams({ pane: 'network' });
    assert.equal(p.calls.at(-1).url, '/s/report.html?pane=network#request-2');
  });

  test(`${file}: a page that may not change its address keeps working`, () => {
    const p = page(file, 'file:///s/report.html', { refuse: true });
    assert.doesNotThrow(() => p.setParams({ pane: 'console' }));
  });
}

test('the two copies of setParams are the same code', () => {
  const normalize = (text) => text.replace(/\/\/.*$/gm, '').replace(/\s+/g, '').replace(/\{|\}/g, '');
  assert.equal(normalize(part('report.js')), normalize(part('panels.js')));
});
