// Copy as cURL in the report (templates/panels.js): whatever the page put in
// a request's method, URL, headers or body, the command runs curl with
// exactly those words and nothing else.

import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <curl>'), source.indexOf('// </curl>'));
const context = {};
vm.runInNewContext(`${part}; this.curlCommand = curlCommand;`, context);
const { curlCommand } = context;

// The shells these tests run commands in; CI installs zsh on Linux. A
// missing one fails the test by name rather than leaving it untested.
const installed = (command) => spawnSync(command, ['--version']).status === 0;
function need(...commands) {
  for (const command of commands) assert.ok(installed(command), `${command} is not installed: install it to run this test`);
}

/** Runs `script` in `shell` and returns the NUL-terminated words it printed. */
const wordsFrom = (shell, script) => execFileSync(shell, ['-c', script], { encoding: 'utf8' }).split('\0').slice(0, -1);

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
  // Run it with curl swapped for printf, which prints each word it gets, NUL after each.
  const script = command.replace(/^curl /, `printf '%s\\0' `);
  need('bash', 'zsh');
  for (const shell of ['bash', 'zsh']) {
    assert.deepEqual(wordsFrom(shell, script), [
      entry.request.url,
      '-X', entry.request.method,
      '-H', `X-Evil: ${evil}`,
      '--data-raw', entry.request.postData.text,
    ], shell);
  }
  // A plain sh may not know $'…' (dash, Ubuntu's sh, does not) and then gets
  // other words, but it must run nothing from the request either.
  execFileSync('sh', ['-c', script]);
  assert.equal(existsSync(marker), false, 'nothing in the request ran');
});

test('a GET without a body leaves the method out, HEAD is --head, a compressed answer --compressed', () => {
  assert.equal(curlCommand({ request: { method: 'GET', url: 'https://a.test/', headers: [] } }), "curl 'https://a.test/'");
  assert.equal(curlCommand({ request: { method: 'HEAD', url: 'https://a.test/', headers: [] } }), "curl 'https://a.test/' \\\n  --head");
  const gz = curlCommand({ request: { method: 'GET', url: 'https://a.test/', headers: [{ name: 'Accept-Encoding', value: 'gzip' }] } });
  assert.ok(gz.endsWith('--compressed'), gz);
});

test('control characters never reach the terminal raw, and run back as the same bytes', () => {
  need('bash', 'zsh');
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
      const words = wordsFrom(shell, `curl() { printf '%s\\0' "$@"; }; ${command}`);
      assert.deepEqual(words, ['https://a.test/p', '-X', 'POST', '-H', `X-V: ${value}`, '--data-raw', value], `${name} in ${shell}`);
    }
  }
});

test('half a surrogate pair is written as U+FFFD', () => {
  for (const value of ['a\ud800b', 'a\udfffb', 'x\ude00']) {
    const entry = { request: { method: 'GET', url: 'https://a.test/p', headers: [{ name: 'X-V', value }] } };
    const command = curlCommand(entry);
    assert.match(command, /\\xef\\xbf\\xbd/, command);
    assert.doesNotMatch(command, /\\xed\\x[ab]/, command);
    const words = wordsFrom('bash', `curl() { printf '%s\\0' "$@"; }; ${command}`);
    assert.deepEqual(words, ['https://a.test/p', '-H', `X-V: ${value.replace(/[\ud800-\udfff]/gu, '\ufffd')}`]);
  }
  // A whole pair is one character, written as its four bytes.
  assert.match(curlCommand({ request: { method: 'GET', url: 'https://a.test/p', headers: [{ name: 'X-E', value: "\u{1f600}'" }] } }), /\\xf0\\x9f\\x98\\x80/);
});

// What a person does with a copied command: paste it into an interactive
// shell. Interactive bash does history expansion (!), also inside $'…', and
// a raw control character acts before the line is read.
// paste.py starts these two paths, so on macOS it is the system's bash 3.2.
const shells = ['/bin/bash', '/bin/zsh'];
// Bracketed paste came with bash 4.4 (readline 7).
const bashBrackets = existsSync('/bin/bash') && Number(spawnSync('/bin/bash', ['-c', 'echo ${BASH_VERSINFO[0]}${BASH_VERSINFO[1]}'], { encoding: 'utf8' }).stdout.trim()) >= 44;
test('pasted into interactive bash and zsh, a command runs curl and nothing else', () => {
  need('python3', ...shells);
  const dir = mkdtempSync(join(tmpdir(), 'stepcast-paste-'));
  const pwned = (name) => join(dir, `PWNED-${name}`);
  const values = {
    histbang: `\u0001'!#;touch ${pwned('histbang')} #`,
    histbangHeader: `\t'!#;touch ${pwned('histbangHeader')} #`,
    histplain: `it's !# ok; touch ${pwned('histplain')}`,
    zshBang: `\u0001'!!:s/x/';touch ${pwned('zshBang')};'/`,
    ctrl: `a\u0003touch ${pwned('ctrl')}\nb\u001b[201~\u0003touch ${pwned('ctrl2')}\n`,
    newline: `a\n touch ${pwned('newline')}\r\nc`,
  };
  const helper = new URL('./fixtures/paste.py', import.meta.url).pathname;
  for (const [name, value] of Object.entries(values)) {
    const file = join(dir, `${name}.sh`);
    writeFileSync(file, curlCommand({ request: { method: 'POST', url: 'https://a.test/p', headers: [{ name: 'X-V', value }], postData: { text: value } } }));
    for (const shell of shells) {
      for (const bracket of ['on', 'off']) {
        const result = JSON.parse(execFileSync('python3', [helper, file, shell.endsWith('bash') ? 'bash' : 'zsh', bracket, dir], { encoding: 'utf8' }));
        assert.deepEqual(result.pwned, [], `${name} in ${shell}, bracketed paste ${bracket}`);
        // bash 3.2 (macOS) knows no bracketed paste: the markers garble any pasted line, a plain one too.
        const garbled = shell.endsWith('bash') && bracket === 'on' && !bashBrackets;
        if (!garbled) assert.equal(result.ran, true, `${name} in ${shell}, bracketed paste ${bracket}: curl ran`);
      }
    }
  }
});
