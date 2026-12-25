// The rrweb files the extension and the report ship are the pinned
// packages' own builds, as scripts/vendor-rrweb.js copies them.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { vendoredFiles } from '../scripts/vendor-rrweb.js';

const manifest = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));

test('rrweb is pinned to one exact version', () => {
  const pins = ['@rrweb/record', '@rrweb/replay'].map((name) => manifest.devDependencies[name]);
  assert.match(pins[0], /^\d+\.\d+\.\d+$/, 'an exact version, no range');
  assert.equal(pins[1], pins[0], 'the recorder and the replayer come from one release');
});

test('the vendored files are what the pinned packages build', () => {
  for (const [url, expected] of vendoredFiles()) {
    const file = fileURLToPath(url);
    assert.equal(readFileSync(url, 'utf8'), expected, `${file} differs; run npm run vendor:rrweb`);
  }
});
