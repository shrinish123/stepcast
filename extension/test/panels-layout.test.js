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

test('the open details pane covers a narrow panel and leaves the number and name beside it otherwise', () => {
  // Narrow: as wide as the panel, with a back arrow at its top left.
  assert.match(topLevelRules('.dt-split.open .dt-pane'), /width:\s*100%/);
  const [, from, min, room, max] = css.replace(/\/\*[\s\S]*?\*\//g, '')
    .match(/@container dt-root \(min-width: (\d+)px\) \{\s*\.dt-split\.open \.dt-pane \{ width: clamp\((\d+)px, calc\(100% - (\d+)px\), (\d+)px\); \}/).map(Number);
  // From a panel as narrow as the one at a 1100 px window (439 px) up, the
  // pane is at least 280 px, so its buttons and tabs fit, and the table
  // keeps # (56 px), the kind icon (28 px) and the start of the name.
  assert.ok(from <= 439 && from >= 400, `side by side from ${from} px`);
  for (let w = from; w <= 1600; w += 1) {
    const pane = Math.min(max, Math.max(min, w - room));
    assert.ok(pane >= 280, `pane ${pane} at ${w}`);
    assert.ok(w - pane >= 56 + 28 + 50, `table ${w - pane} at ${w}`);
  }
  // The close button turns into a back arrow at the top left only while the details cover the list.
  assert.match(css, /@container dt-root \(max-width: (\d+)px\) \{\s*\.dt-pane-head \{[^}]*\}\s*\.dt-pane-back \{ display: inline-flex; \}\s*\.dt-pane-close \{ display: none; \}/);
  // The back arrow is first in the head, so first in the tab order too, not moved there by `order`.
  assert.match(js, /el\('div', \{ class: 'dt-pane-head' \},\n\s*back,/);
  assert.doesNotMatch(css, /\.dt-pane-back \{ order/);
  assert.equal(Number(css.match(/@container dt-root \(max-width: (\d+)px\)/)[1]) + 1, from);
  // There, the head wraps: the back arrow and the name, then the copy buttons under them.
  const narrow = css.replace(/\/\*[\s\S]*?\*\//g, '').match(/@container dt-root \(max-width: \d+px\) \{([^@]*?)\n {2}\}/)[1];
  assert.match(narrow, /\.dt-pane-head \{ flex-wrap: wrap;/);
  assert.match(narrow, /\.dt-pane-head > \.dt-actions \{ flex-basis: 100%;/);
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

test('no console chip is ever cut off: names, else icons, else more lines', () => {
  assert.doesNotMatch(topLevelRules('.dt-chip-row'), /overflow-x/);
  assert.match(css, /\.dt-chip-row\.icons \.dt-chip-label \{ position: absolute; width: 1px;/);
  assert.match(css, /\.dt-chip-row\.wrap, \.dt-chip-row\.wrap > \.dt-chips \{ flex-wrap: wrap;/);
  assert.match(css, /\.dt-chip-row\.compact \{/);
  // Measured a frame later, never inside the observer's own callback.
  assert.match(js, /chipFrame = requestAnimationFrame\(\(\) => \{\n\s*chipFrame = 0;\n\s*chipWidth = root\.clientWidth;\n\s*fitChips\(chipRow\);/);
});

test('a narrow console puts the source and Show request under the message', () => {
  assert.match(css, /@container dt-root \(max-width: 419px\) \{\s*\.dt-entry \{ grid-template-columns: 56px 16px minmax\(0, 1fr\); \}\s*\.dt-entry > \.dt-entry-side \{ grid-column: 3;/);
});

test('below 1100 px both lists get a box as high as the window', () => {
  assert.match(css, /\.panel:has\(> \.dt-root\[data-stepcast-panel\]\) \{ max-height:/);
  const resizes = js.match(/else if \(bound > 0\) root\.style\.setProperty\('--dt-view-h'/g) ?? [];
  assert.equal(resizes.length, 2, 'Network and Console both size their details from the box');
});

test('Esc closes the request details from anywhere in the pane, after a search box clears itself', () => {
  const handler = js.slice(js.indexOf("paneBox.addEventListener('keydown'"), js.indexOf('function section('));
  assert.ok(handler.length > 0, 'listens on the whole pane');
  assert.match(handler, /input\[type="search"\]'\) && event\.target\.value !== ''\) return;/);
  assert.match(handler, /closeDetails\(\);/);
});

test('details the reader opens get a history entry, so Back closes them', () => {
  const select = js.slice(js.indexOf('function select(r, { byAddress = false } = {})'), js.indexOf('/** How the details were opened'));
  // A stale request in the address goes before the entry is pushed, so Back never reveals it.
  // #network too: report.js would show the Network pane again on Back, swallowing the next tab click.
  const drop = select.indexOf("if (r && !byAddress && /^#(network|(request|console)-\\d+)$/.test(location.hash)) setParams({}, true);");
  const push = select.indexOf('history.pushState({ ...history.state, details: r.row.id }');
  assert.ok(drop > 0 && push > drop, 'the stale hash is dropped before the push');
  assert.ok(select.indexOf("history.scrollRestoration = 'manual'") < push, 'Back keeps the page where it is');
  // Only the details' own entry closes them; a link's details close when Back leaves its address.
  assert.match(js, /if \(pushed && !history\.state\?\.details\) \{\n\s*pushed = false;/);
  assert.match(js, /if \(openedBy === 'address' && state\.selected && location\.hash !== `#\$\{state\.selected\.row\.id\}`\) closeDetails\(false\);/);
  // Leaving the entry itself puts the page back where it was (a page opened at #network is otherwise scrolled to its top),
  // and restoration stays manual: the browser restores after popstate with the mode then set.
  assert.match(js, /ownPop = \{ x: window\.scrollX, y: window\.scrollY \};\n\s*history\.back\(\);/);
  assert.match(js, /const \{ x, y \} = ownPop;\n\s*ownPop = false;\n\s*window\.scrollTo\(x, y\);/);
  assert.doesNotMatch(js, /scrollRestoration = 'auto'/);
  // Another pane shown: the entry goes, so Back there does something.
  assert.match(js, /if \(paneBox\.hidden\) leaveEntry\(\);/);
  // A reload on the entry shows the details again.
  assert.match(js, /requests\.find\(\(x\) => x\.row\.id === history\.state\.details\)/);
  // Covering the list, they take the focus from the row hidden under them: when opened, on arrow keys, and when the divider makes them cover it.
  assert.match(js, /if \(opening && covers\(\)\) focusBack\(\);/);
  assert.match(js, /if \(covers\(\)\) focusBack\(\);\n\s*else rows\.nodeOf/);
  assert.match(js, /if \(now && !covered && state\.selected && list\.contains\(document\.activeElement\)\) focusBack\(\);/);
});

test('Enter or Space on a request row opens its details', () => {
  assert.match(js, /if \(\(event\.key === 'Enter' \|\| event\.key === ' '\) && event\.target\.matches\('\[role="row"\]'\) && event\.target\.item\) \{\n\s*event\.preventDefault\(\);\n\s*if \(event\.target\.item !== state\.selected\) select\(event\.target\.item\);/);
});

test('the console count shows at every width and stays announced', () => {
  assert.doesNotMatch(css, /\.dt-band \.dt-shown[^{]*\{[^}]*display: none/);
  assert.match(css, /\.dt-root\[data-stepcast-panel="console"\] \.dt-band \.dt-shown \{ position: static;/);
  assert.match(js, /const shown = el\('span', \{ class: 'dt-shown num', 'aria-live': 'polite' \}\);[\s\S]*const shown = el\('span', \{ class: 'dt-shown num', 'aria-live': 'polite' \}\);/);
});

test('printing draws every row in the page flow', () => {
  assert.match(css, /\.dt-vspace\.printing > \.dt-row, \.dt-vspace\.printing > \.dt-entry \{ position: static; transform: none !important; \}/);
  assert.match(js, /window\.addEventListener\('beforeprint', \(\) => printAll\(true\)\);/);
});

test('printing lays the player and the panel out as blocks, and prints every WebSocket message too', () => {
  const report = readFileSync(new URL('../../templates/report.css', import.meta.url), 'utf8');
  // A grid split across pages dropped the last rows of a long list (Letter: 119 of 121).
  assert.match(report, /@media print \{\s*\.with-media, \.devtools \{ display: block; \}\s*\}/);
  assert.match(css, /\.dt-ws-list\.printing > \.dt-ws-space > \.dt-ws-row \{ position: static; transform: none !important; \}/);
  assert.match(js, /if \(on\) space\.replaceChildren\(\.\.\.view\.map\(\(m, i\) => rowNode\(m, i\)\)\);/);
});

test('the narrow-screen box is for screens only, not print', () => {
  assert.match(css, /@media screen and \(max-width: 1099px\) \{\s*:root\.scripted \.devtools > \.panel:has/);
});
