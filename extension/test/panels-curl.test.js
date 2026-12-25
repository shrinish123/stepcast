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

test('a GET without a body leaves the method out, HEAD is --head, a compressed answer --compressed', () => {
  assert.equal(curlCommand({ request: { method: 'GET', url: 'https://a.test/', headers: [] } }), "curl 'https://a.test/'");
  assert.equal(curlCommand({ request: { method: 'HEAD', url: 'https://a.test/', headers: [] } }), "curl 'https://a.test/' \\\n  --head");
  const gz = curlCommand({ request: { method: 'GET', url: 'https://a.test/', headers: [{ name: 'Accept-Encoding', value: 'gzip' }] } });
  assert.ok(gz.endsWith('--compressed'), gz);
});

test('control characters never reach the terminal raw, and run back as the same bytes', () => {
  const values = {
    ctrl: 'a\u0003b\u001b[201~c\u0015d\u0004e',
    newline: 'a\nb\r\nc',
    lineContinuation: 'foo \\\n  bar',
    separators: 'x\u2028y\u2029z\u0085w',
    quotes: "it's \\ $'\\x41' \"q\"",
    backslashEnd: 'abc\\',
  };
  for (const [name, value] of Object.entries(values)) {
    const entry = { request: { method: 'POST', url: 'https://a.test/p', headers: [{ name: 'X-V', value }], postData: { text: value } } };
    const command = curlCommand(entry);
    // Only the newlines that continue the command's lines are raw.
    const raw = command.replace(/ \\\n {2}/g, ' ');
    // eslint-disable-next-line no-control-regex -- the control characters are what is checked for
    assert.equal(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]/.test(raw), false, `${name}: ${JSON.stringify(command)}`);
    for (const shell of ['bash', 'zsh']) {
      const words = execFileSync(shell, ['-c', `curl() { printf '%s\\0' "$@"; }; ${command}`], { encoding: 'utf8' }).split('\0').slice(0, -1);
      assert.deepEqual(words, ['https://a.test/p', '-X', 'POST', '-H', `X-V: ${value}`, '--data-raw', value], `${name} in ${shell}`);
    }
  }
});
