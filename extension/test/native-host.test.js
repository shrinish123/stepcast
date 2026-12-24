import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_MESSAGE_UNITS, fitsHost } from '../src/native-host.js';

test('messages too large for the host are refused', () => {
  assert.equal(fitsHost({ type: 'shot', data: 'x'.repeat(100) }), true);
  assert.equal(fitsHost({ type: 'shot', data: 'x'.repeat(100) }, 50), false);
  const cycle = { type: 'cdp' };
  cycle.params = cycle;
  assert.equal(fitsHost(cycle), false);
  // Every byte of UTF-8 the host would read, at three bytes per unit, stays under 64 MiB.
  assert.ok(MAX_MESSAGE_UNITS * 3 < 64 * 1024 * 1024);
});
