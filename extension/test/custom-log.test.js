// The page's own logs and events (README, "Custom logs"): what
// content/steps.js hears and sends is in steps.test.js; here, what the worker
// makes of it.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_CUSTOM, customEvent, customLimitEvent } from '../src/custom-log.js';

test('a report becomes a console call marked as the page’s own entry', () => {
  assert.deepEqual(customEvent({ custom: 'event', text: 'checkout', data: '{"plan":"pro"}', t: 5 }), [
    'Runtime.consoleAPICalled',
    { type: 'log', args: [{ type: 'string', value: 'checkout' }, { type: 'string', value: '{"plan":"pro"}' }], stepcast: { custom: 'event' } },
    5,
  ]);
  assert.deepEqual(customEvent({ custom: 'log', text: 'saved', data: null }), [
    'Runtime.consoleAPICalled',
    { type: 'log', args: [{ type: 'string', value: 'saved' }], stepcast: { custom: 'log' } },
    undefined,
  ]);
});

test('a malformed report is nothing, and an oversized one is cut', () => {
  for (const report of [undefined, {}, { custom: 'other', text: 'x' }, { custom: 'log', text: 4 }]) assert.equal(customEvent(report), null);
  const [, params] = customEvent({ custom: 'log', text: 'a'.repeat(9000), data: 'b'.repeat(9000) });
  assert.ok(params.args[0].value.length <= 500);
  assert.ok(params.args[1].value.length <= 3100);
});

test('the warning past the limit says how many were kept', () => {
  assert.equal(MAX_CUSTOM, 1000);
  assert.match(customLimitEvent()[1].args[0].value, /past the first 1,000 were left out/);
});
