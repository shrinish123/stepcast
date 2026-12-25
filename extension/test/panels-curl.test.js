// Copy as cURL in the report (templates/panels.js): whatever the page put in
// a request's method, URL, headers or body, the command runs curl with
// exactly those words and nothing else.

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <curl>'), source.indexOf('// </curl>'));
const context = {};
vm.runInNewContext(`${part}; this.curlCommand = curlCommand;`, context);
const { curlCommand } = context;

test('every part of a cURL command is quoted for the shell', () => {
  const dir = mkdtempSync(join(tmpdir(), 'stepcast-curl-'));
  const marker = join(dir, 'ran');
  const evil = [`$(touch ${marker})`, `\`touch ${marker}\``, `| touch ${marker}`, `'; touch ${marker}; '`, `& touch ${marker} &`, `"$HOME"`].join(' ');
  const entry = {
    request: {
      method: `GET\`touch ${marker}\`|X'Y&$Z`,
      url: `https://a.test/p?q=${evil}`,
      headers: [{ name: 'X-Evil', value: evil }, { name: ':authority', value: 'a.test' }, { name: 'Content-Length', value: '3' }],
      postData: { text: `body ${evil}\nsecond line` },
    },
  };
  const command = curlCommand(entry);
  // Run it with curl swapped for printf, which prints each word it gets on a line of its own.
  const words = execFileSync('sh', ['-c', command.replace(/^curl /, `printf '%s\\0' `)], { encoding: 'utf8' }).split('\0').slice(0, -1);
  assert.equal(existsSync(marker), false, 'nothing in the request ran');
  assert.deepEqual(words, [
    entry.request.url,
    '-X', entry.request.method,
    '-H', `X-Evil: ${evil}`,
    '--data-raw', entry.request.postData.text,
  ]);
});

test('a GET without a body leaves the method out', () => {
  assert.equal(curlCommand({ request: { method: 'GET', url: 'https://a.test/', headers: [] } }), "curl 'https://a.test/'");
});
