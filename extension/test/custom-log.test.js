// The page's own logs and events (README, "Custom logs"): what
// content/steps.js hears and sends is in steps.test.js; here, what the worker
// makes of it.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { CustomBudget, MAX_CUSTOM, MAX_CUSTOM_FRAME, MAX_CUSTOM_FRAMES, customEvent } from '../src/custom-log.js';

const values = (event) => event[1].args.map((arg) => arg.value);

test('a report becomes a console call marked as the page’s own entry', () => {
  assert.deepEqual(customEvent({ custom: 'event', text: 'checkout', data: '{"plan":"pro"}', t: 5 }), [
    'Runtime.consoleAPICalled',
    { type: 'log', args: [{ type: 'string', value: 'checkout' }, { type: 'string', value: '{"plan":"pro"}' }], stepcast: { custom: 'event' } },
    5,
  ]);
  assert.deepEqual(customEvent({ custom: 'log', text: 'saved', data: null }, 'https://ads.test')[1], {
    type: 'log',
    args: [{ type: 'string', value: 'saved' }],
    stepcast: { custom: 'log' },
    stepcastTarget: { type: 'iframe', origin: 'https://ads.test' },
  });
});

test('nothing is cut: a text is sent whole or left out whole', () => {
  for (const report of [undefined, {}, { custom: 'other', text: 'x' }, { custom: 'log', text: 4 }]) assert.equal(customEvent(report), null);
  const long = 'a'.repeat(9000);
  assert.deepEqual(values(customEvent({ custom: 'log', text: long, data: null })), [long]);
  assert.deepEqual(values(customEvent({ custom: 'log', text: 'b'.repeat(16001), data: 'c'.repeat(3001) })), [
    '[message over 16000 characters left out]',
    '[data over 3000 characters left out]',
  ]);
  assert.ok(values(customEvent({ custom: 'log', text: 'x\ud800', data: null }))[0].isWellFormed());
});

test('frames inside the page get a smaller share, and each limit is said once', () => {
  const budget = new CustomBudget();
  const kept = (frameId, times) => Array.from({ length: times }, () => budget.admit(frameId));
  const one = kept(3, 150);
  assert.equal(one.filter((entry) => entry === true).length, MAX_CUSTOM_FRAME);
  assert.match(one[MAX_CUSTOM_FRAME][1].args[0].value, /frames inside the page/);
  assert.equal(one.at(-1), false);
  const others = [4, 5, 6].flatMap((frameId) => kept(frameId, 150));
  assert.equal(others.filter((entry) => entry === true).length, MAX_CUSTOM_FRAMES - MAX_CUSTOM_FRAME);
  const page = kept(0, MAX_CUSTOM);
  assert.equal(page.filter((entry) => entry === true).length, MAX_CUSTOM - MAX_CUSTOM_FRAMES);
  assert.match(page[MAX_CUSTOM - MAX_CUSTOM_FRAMES][1].args[0].value, /past the first 1,000 were left out/);
});
