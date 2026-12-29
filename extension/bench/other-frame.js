// End-to-end check of a recording on a page that holds another extension's
// frame now and then, as an AI agent's "working here" overlay or a password
// manager's menu does: Chrome refuses stepcast the debugger while it is
// there, and cuts it off when it comes. Runs headless Chrome for Testing
// with the unpacked extension, the native host built from this checkout,
// and a second extension (bench/fixtures/frame-extension) that puts its
// frame into the page and takes it out when the page asks. Nothing ships
// with the extension.
//
//   cargo build --release && node extension/bench/other-frame.js [--host PATH] [--out DIR]
//
// Three runs, one browser each, each recording with --video as an agent does:
// - `overlay`: the frame is in the page when the recording starts (a Limited
//   start), leaves after 2 s, then comes and goes five times between clicks.
//   The debugger must be back within REATTACH_WITHIN_MS of each leave, the
//   video must start once it is first back and run to the end, the page
//   must keep its size (the debugging banner is kept up, even through a 6 s
//   stay of the frame), and the report must say when the video starts and
//   why.
// - `stays`: the frame never leaves. The recording goes on without the
//   debugger, and the report says the video did not record, and why.
// - `plain`: no frame at all. The debugger stays throughout and the video
//   starts with the recording, as before.
// Prints one JSON line per run with what it measured, and exits non-zero
// when a check fails.

import { execFile } from 'node:child_process';
import { createServer } from 'node:http';
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { DEFAULT_CHROME, launch } from './cdp.js';

const HERE = fileURLToPath(new URL('.', import.meta.url));
const EXTENSION = resolve(HERE, '..');
const FRAME_EXTENSION = join(HERE, 'fixtures/frame-extension');
const EXTENSION_ID = 'fciedhjkoaknjlnkbhkmlcjimflhdleh';
/** How soon after the frame leaves the debugger must be back. */
const REATTACH_WITHIN_MS = 1000;
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

function parseArgs(argv) {
  const options = {
    host: resolve(HERE, '../../target/release/stepcast'),
    chrome: process.env.CHROME ?? DEFAULT_CHROME,
    out: resolve(process.env.TMPDIR ?? '/tmp', 'stepcast-other-frame'),
    runs: ['overlay', 'stays', 'plain'],
  };
  for (let i = 0; i < argv.length; i += 1) {
    const value = argv[i + 1];
    switch (argv[i]) {
      case '--host': options.host = resolve(value); i += 1; break;
      case '--chrome': options.chrome = value; i += 1; break;
      case '--out': options.out = resolve(value); i += 1; break;
      case '--runs': options.runs = value.split(','); i += 1; break;
      default: throw new Error(`unknown argument ${argv[i]}`);
    }
  }
  return options;
}

/** A page that changes, so the screencast has frames to send, with a button to click. */
const PAGE = `<!doctype html><meta charset="utf-8"><title>Agent page</title>
<style>body{font:16px sans-serif;margin:40px}#tick{font-size:48px}</style>
<h1>Checkout</h1><p id="tick">0</p><button id="go">Next</button><p id="out"></p>
<script>
let n = 0;
setInterval(() => { document.getElementById('tick').textContent = String(++n); }, 100);
document.getElementById('go').onclick = () => { document.getElementById('out').textContent = 'clicked ' + n; fetch('/api?n=' + n); };
</script>`;

function serve() {
  const server = createServer((req, res) => {
    if (req.url.startsWith('/api')) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('{"ok":true}');
      return;
    }
    res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
    res.end(PAGE);
  });
  return new Promise((done) => server.listen(0, '127.0.0.1', () => done(server)));
}

function cli(host, home, args) {
  return new Promise((done) => {
    execFile(host, args, { env: { ...process.env, STEPCAST_HOME: home }, timeout: 60000 }, (error, stdout, stderr) => {
      done({ ok: !error, stdout: stdout.trim(), stderr: stderr.trim() });
    });
  });
}

function registerHost(profile, host) {
  const dir = join(profile, 'NativeMessagingHosts');
  mkdirSync(dir, { recursive: true });
  writeFileSync(
    join(dir, 'dev.stepcast.host.json'),
    JSON.stringify({ name: 'dev.stepcast.host', description: 'stepcast (e2e)', path: host, type: 'stdio', allowed_origins: [`chrome-extension://${EXTENSION_ID}/`] }),
  );
}

async function findTarget(cdp, predicate, ms = 15000) {
  const until = Date.now() + ms;
  while (Date.now() < until) {
    const { targetInfos } = await cdp.send('Target.getTargets');
    const found = targetInfos.find(predicate);
    if (found) return found;
    await sleep(100);
  }
  return null;
}

/** The records of the one session saved under `home`. */
function savedSession(home) {
  const sessions = join(home, 'sessions');
  const [dir] = readdirSync(sessions).map((name) => join(sessions, name));
  const records = readFileSync(join(dir, 'events.jsonl'), 'utf8')
    .split('\n')
    .filter(Boolean)
    .map((line) => JSON.parse(line));
  const report = existsSync(join(dir, 'report.html')) ? readFileSync(join(dir, 'report.html'), 'utf8') : '';
  return { dir, records, report };
}

async function run(name, options, server) {
  const dir = join(options.out, name);
  rmSync(dir, { recursive: true, force: true });
  const profile = join(dir, 'profile');
  // Short: the host's control socket in it must fit the system's 103 bytes.
  const home = join(options.out, `h-${name}`);
  rmSync(home, { recursive: true, force: true });
  mkdirSync(home, { recursive: true });
  registerHost(profile, options.host);
  const extensions = `${EXTENSION},${FRAME_EXTENSION}`;
  const { cdp, child } = await launch({
    chrome: options.chrome,
    profile,
    args: ['--window-size=1280,800', `--disable-extensions-except=${extensions}`, `--load-extension=${extensions}`],
    env: { ...process.env, STEPCAST_HOME: home },
  });
  const failures = [];
  const check = (ok, what) => {
    if (!ok) failures.push(what);
  };
  const result = { run: name };
  try {
    if (!(await findTarget(cdp, (t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${EXTENSION_ID}/`)))) {
      throw new Error('the extension service worker did not start');
    }
    for (let i = 0; i < 300 && !existsSync(join(home, 'host.sock')); i += 1) await sleep(100);
    if (!existsSync(join(home, 'host.sock'))) throw new Error('the native host did not start');
    const url = `http://127.0.0.1:${server.address().port}/${name}.html`;
    const { targetId } = await cdp.send('Target.createTarget', { url });
    const page = await cdp.attach(targetId);
    await page.send('Runtime.enable');
    await sleep(1000);
    /** Puts the other extension's frame in, or takes it out; resolves at the moment it is done, by the clock. */
    const frame = async (what) => {
      await page.evaluate(`new Promise((done) => {
        window.addEventListener('stepcast-test-frame-done', () => done(true), { once: true });
        window.dispatchEvent(new CustomEvent('stepcast-test-frame', { detail: '${what}' }));
      })`);
      return Date.now();
    };
    const clickNext = async () => {
      const at = await page.evaluate(`(() => { const r = document.getElementById('go').getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 }; })()`);
      await page.send('Input.dispatchMouseEvent', { type: 'mousePressed', ...at, button: 'left', clickCount: 1 });
      await page.send('Input.dispatchMouseEvent', { type: 'mouseReleased', ...at, button: 'left', clickCount: 1 });
    };
    if (name !== 'plain') await frame('add');
    const startedAt = Date.now();
    const started = await cli(options.host, home, ['start', '--match', `/${name}.html`, '--video']);
    result.startCliMs = Date.now() - startedAt;
    if (!started.ok) throw new Error(`stepcast start failed: ${started.stderr}`);
    result.limited = started.stderr.split('\n').filter((line) => line.startsWith('Limited:'));
    const leaves = [];
    // The page's height after each change: the debugging banner moves it down when it comes back.
    const heights = [];
    const height = async () => heights.push(await page.evaluate('innerHeight'));
    if (name === 'overlay') {
      check(result.limited.some((line) => /video starts only once Chrome lets stepcast debug the tab/.test(line)), 'the start says the video waits for the debugger');
      await sleep(2000);
      await height();
      leaves.push(await frame('remove'));
      for (let i = 0; i < 5; i += 1) {
        await sleep(1500);
        await height();
        await clickNext();
        await frame('add');
        // Long enough for the banner to go, were it not kept (5 s after the last detach).
        await sleep(i === 2 ? 6000 : 1000);
        await height();
        leaves.push(await frame('remove'));
        await clickNext();
      }
      await sleep(1500);
      await height();
    } else {
      for (let i = 0; i < 4; i += 1) {
        await clickNext();
        await sleep(1500);
      }
    }
    const stopped = await cli(options.host, home, ['stop']);
    if (!stopped.ok) throw new Error(`stepcast stop failed: ${stopped.stderr}`);
    await sleep(500);
    const { records, report } = savedSession(home);
    const start = records.find((r) => r.type === 'session-start');
    const modes = records.filter((r) => r.type === 'capture-mode').map((r) => ({ t: r.t, mode: r.mode, reason: r.reason }));
    const video = records.find((r) => r.type === 'video');
    const videoEnd = records.find((r) => r.type === 'video-end');
    const end = records.findLast((r) => typeof r.t === 'number');
    const backs = modes.filter((m) => m.mode === 'debugger').map((m) => m.t);
    result.modes = modes.map((m) => `${m.mode}@${Math.round(m.t - start.t)}`);
    result.videoStartsAtMs = video ? Math.round(video.t - start.t) : null;
    result.videoEnd = videoEnd ? { atMs: Math.round(videoEnd.t - start.t), reason: videoEnd.reason, bytes: videoEnd.bytes } : null;
    result.sessionMs = Math.round(end.t - start.t);
    if (name === 'overlay') {
      // Each leave is answered by the debugger coming back, soon after.
      result.reattachMs = leaves.map((left) => {
        const back = backs.find((t) => t >= left - 50);
        return back === undefined ? null : Math.round(back - left);
      });
      check(result.reattachMs.every((ms) => ms !== null && ms <= REATTACH_WITHIN_MS), `the debugger is back within ${REATTACH_WITHIN_MS} ms of each leave`);
      check(backs.length >= leaves.length, 'every leave brings the debugger back');
      check(video && video.source === 'screencast' && video.t >= backs[0], 'the video starts once the debugger is back');
      check(video && video.t - backs[0] < 3000, 'the video starts soon after the debugger is back');
      check(videoEnd && videoEnd.reason === 'stopped' && videoEnd.bytes > 0, 'the video runs to the stop');
      check(/The video starts at [0-9.]+s: until then Chrome did not let stepcast debug the tab/.test(report), 'the report says when the video starts, and why');
      check(/Partly without the debugger/.test(report), 'the report says the recording was partly without the debugger');
      result.heights = heights;
      check(new Set(heights).size === 1, 'the page keeps its size throughout: the banner is kept up');
    } else if (name === 'stays') {
      check(backs.length === 0, 'the debugger never comes back');
      check(!video, 'no video starts');
      check(videoEnd && /^could not start: stepcast did not get the debugger back before the recording ended/.test(videoEnd.reason), 'the video end says why it never started');
      check(/A video was asked for, but it did not record: could not start: stepcast did not get the debugger back before the recording ended/.test(report), 'the report says why there is no video');
      check(/Without the debugger throughout/.test(report), 'the report says it was without the debugger throughout');
    } else {
      check(modes.length === 0, 'the debugger stays throughout');
      check(result.limited.length === 0, 'the start says no limits');
      check(video && video.t - start.t < 2000, 'the video starts with the recording');
      check(videoEnd?.reason === 'stopped', 'the video runs to the stop');
      check(!/The video starts at/.test(report), 'the report says nothing of a late video');
    }
  } catch (error) {
    failures.push(String(error?.stack ?? error));
  } finally {
    child.kill('SIGKILL');
  }
  result.failures = failures;
  return result;
}

const options = parseArgs(process.argv.slice(2));
if (!existsSync(options.chrome)) throw new Error(`no Chrome at ${options.chrome}; set CHROME`);
if (!existsSync(options.host)) throw new Error(`no host at ${options.host}; cargo build --release`);
mkdirSync(options.out, { recursive: true });
const server = await serve();
let failed = false;
try {
  for (const name of options.runs) {
    const result = await run(name, options, server);
    console.log(JSON.stringify(result));
    if (result.failures.length > 0) failed = true;
  }
} finally {
  server.close();
}
process.exit(failed ? 1 : 0);
