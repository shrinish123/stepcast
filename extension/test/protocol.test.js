// The protocol copies: messages.PROTOCOL, the copy each page script keeps
// (a classic script cannot import it), and the one the offscreen document
// imports. tests/extension_contract.rs checks messages.js against the host.

import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { test } from 'node:test';
import { PROTOCOL } from '../src/messages.js';

const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), 'utf8');

/** The page scripts that send the service worker messages. */
const senders = readdirSync(new URL('../content/', import.meta.url))
  .filter((name) => name.endsWith('.js'))
  .map((name) => `content/${name}`)
  .filter((path) => read(path).includes('runtime.sendMessage('));

test('PROTOCOL is a whole number above 1, the protocol of extensions without one', () => {
  assert.ok(Number.isSafeInteger(PROTOCOL) && PROTOCOL > 1, String(PROTOCOL));
});

test('every page script that messages the service worker keeps the same PROTOCOL and sends it', () => {
  assert.deepEqual(senders.sort(), ['content/console-relay.js', 'content/custom-log.js', 'content/replay.js', 'content/settle.js', 'content/steps.js']);
  for (const path of senders) {
    const code = read(path);
    const copies = [...code.matchAll(/const PROTOCOL = (\d+);/g)].map((match) => Number(match[1]));
    assert.deepEqual(copies, [PROTOCOL], `${path}: const PROTOCOL = ${PROTOCOL}; once`);
    // Each send carries it: a sendMessage call per protocol field.
    const sends = code.match(/runtime\.sendMessage\(/g).length;
    const carried = code.match(/protocol: PROTOCOL/g)?.length ?? 0;
    assert.equal(carried, sends, `${path}: every runtime.sendMessage carries protocol: PROTOCOL`);
  }
});

test('the offscreen document sends the PROTOCOL it imports with every message', () => {
  const code = read('offscreen/video.js');
  assert.match(code, /import \{ PROTOCOL \} from '\.\.\/src\/messages\.js';/);
  assert.match(code, /send: \(message\) => chrome\.runtime\.sendMessage\(\{ \.\.\.message, protocol: PROTOCOL \}\)/);
});
