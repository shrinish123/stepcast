// content/custom-log.js is registered for new documents while anything is
// recorded (src/post-listener.js), and only then.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { PostListener } from '../src/post-listener.js';

test('registered once, at document_start in every frame, and taken away', async () => {
  const registered = new Map();
  const calls = [];
  globalThis.chrome = {
    scripting: {
      getRegisteredContentScripts: async () => [...registered.values()],
      registerContentScripts: async ([script]) => {
        calls.push('register');
        registered.set(script.id, script);
      },
      unregisterContentScripts: async () => {
        calls.push('unregister');
        registered.clear();
      },
    },
  };
  const posts = new PostListener(() => assert.fail('nothing failed'));
  posts.set(true);
  await posts.set(true);
  const [script] = registered.values();
  assert.deepEqual([script.js, script.runAt, script.allFrames, script.persistAcrossSessions], [['content/custom-log.js'], 'document_start', true, false]);
  // Frames without an address of their own (srcdoc, about:blank) too.
  assert.equal(script.matchOriginAsFallback, true);
  posts.set(false);
  await posts.set(false);
  assert.deepEqual(calls, ['register', 'unregister']);
});

test('a change Chrome refuses is told, and the next one still made', async () => {
  globalThis.chrome = {
    scripting: {
      getRegisteredContentScripts: async () => [],
      registerContentScripts: async () => {
        throw new Error('refused');
      },
    },
  };
  const told = [];
  const posts = new PostListener((error, wanted) => told.push([error.message, wanted]));
  posts.set(true);
  await posts.set(true);
  assert.deepEqual(told, [['refused', true], ['refused', true]]);
});
