// The Network and Console panes' layout rules (templates/panels.css and
// panels.js): the request details leave the number and name in sight at
// every width, the filters stay put when the table scrolls sideways, and
// the console's filters are the network's band and chip row.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const css = readFileSync(new URL('../../templates/panels.css', import.meta.url), 'utf8');
const js = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');

/** The stylesheet without comments and without its @container and @media blocks. */
function topLevel(text) {
  const plain = text.replace(/\/\*[\s\S]*?\*\//g, '');
  let out = '';
  for (let i = 0; i < plain.length; i += 1) {
    if (plain[i] === '@') {
      let depth = 0;
      for (i = plain.indexOf('{', i); i < plain.length; i += 1) {
        if (plain[i] === '{') depth += 1;
        else if (plain[i] === '}' && --depth === 0) break;
      }
    } else {
      out += plain[i];
    }
  }
  return out;
}
const outer = topLevel(css);

/** The declarations of the rules outside any @container or @media whose selector is `selector`. */
function topLevelRules(selector) {
  return [...outer.matchAll(/([^{}]+)\{([^}]*)\}/g)]
    .filter(([, sel]) => sel.split(',').map((s) => s.trim()).includes(selector))
    .map(([, , body]) => body).join(';');
}

test('the open details pane leaves room for the number and name at every width', () => {
  const rules = topLevelRules('.dt-split.open .dt-pane');
  assert.match(rules, /width:\s*clamp\(min\(100%, \d+px\), calc\(100% - 220px\), 560px\)/);
});

test('the network filters stay put when the table scrolls sideways', () => {
  assert.match(js, /el\('div', \{ class: 'dt-toolbar-box' \}, toolbar\)/);
  assert.match(topLevelRules('.dt-toolbar-box > .dt-toolbar'), /left:\s*0;.*width:\s*100cqw/s);
  assert.match(topLevelRules('.dt-toolbar-box'), /position:\s*sticky/);
});

test('the console filters are a band with a bare search, then a row of chips', () => {
  const panel = js.slice(js.indexOf('function consolePanel'), js.indexOf('// ── Mounting ──'));
  assert.match(panel, /class: 'dt-input dt-input-bare', placeholder: 'Filter'/);
  assert.match(panel, /class: 'dt-toolbar dt-toolbar-stack'/);
  assert.match(panel, /class: 'dt-chip-row'/);
  for (const kind of ['page', 'failed', 'activity']) {
    assert.match(css, new RegExp(`\\.dt-chip\\[data-context="${kind}"\\]\\[aria-pressed="true"\\]`), kind);
  }
});
