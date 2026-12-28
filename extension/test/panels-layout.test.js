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
  // At least # and about 100 px of Name beside it (56 + 28 + 100), and
  // 220 px of table when there is room.
  assert.match(rules, /width:\s*clamp\(min\(280px, calc\(100% - 184px\)\), calc\(100% - 220px\), 560px\)/);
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

test('the console chip row is one line, scrolling sideways when it must', () => {
  const rules = topLevelRules('.dt-chip-row');
  assert.match(rules, /overflow-x:\s*auto/);
  assert.doesNotMatch(rules, /flex-wrap:\s*wrap/);
  // Narrow, the chips are icons, their names kept for screen readers.
  assert.match(css, /\.dt-chip-row \.dt-chip-label \{ display: inline; position: absolute; width: 1px;/);
});

test('below 1100 px both lists get a box as high as the window', () => {
  assert.match(css, /\.panel:has\(> \.dt-root\[data-stepcast-panel\]\) \{ max-height:/);
  const resizes = js.match(/else if \(bound > 0\) root\.style\.setProperty\('--dt-view-h'/g) ?? [];
  assert.equal(resizes.length, 2, 'Network and Console both size their details from the box');
});

test('Esc closes the request details from the list too', () => {
  assert.match(js, /split\.addEventListener\('keydown', \(event\) => \{\n\s*if \(event\.key === 'Escape' && state\.selected\)/);
});
