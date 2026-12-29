// The page's own logs and events in a real browser, with the real host:
// nothing posted while a page loads is lost after a navigation, a reload or
// back, and a page cannot tell from a post whether it is being recorded.
//
//   cargo build && CHROME=/path/to/chrome-for-testing node bench/custom-posts.js
//
// Headless, on a page served here; `CHROME_ARGS=--no-sandbox` where needed.

import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { DEFAULT_CHROME, launch } from './cdp.js';

const EXTENSION_ID = 'fciedhjkoaknjlnkbhkmlcjimflhdleh';
const HERE = dirname(fileURLToPath(import.meta.url));
const host = join(HERE, '../../target/debug/stepcast');
const work = mkdtempSync(join(tmpdir(), 'sc-posts-'));
const profile = join(work, 'profile');
const env = { ...process.env, STEPCAST_HOME: join(work, 'h') };
mkdirSync(join(profile, 'NativeMessagingHosts'), { recursive: true });
writeFileSync(
  join(profile, 'NativeMessagingHosts', 'dev.stepcast.host.json'),
  JSON.stringify({ name: 'dev.stepcast.host', description: 'stepcast', path: host, type: 'stdio', allowed_origins: [`chrome-extension://${EXTENSION_ID}/`] }),
);
const cli = (...args) => execFileSync(host, args, { env, encoding: 'utf8', timeout: 60000 });

// Every page posts as it is parsed, at DOMContentLoaded, at load and when
// shown; its own listeners, added as early as a page can, stop the event.
const PAGE = `<!doctype html><title>Posts</title><script>
addEventListener('message', (e) => e.stopImmediatePropagation(), true);
const at = (moment) => postMessage({ stepcast: 'log', message: location.pathname.slice(1) + ':' + moment }, '*');
at('parse');
addEventListener('DOMContentLoaded', () => at('dcl'));
addEventListener('load', () => at('load'));
addEventListener('pageshow', (e) => e.persisted && at('restored'));
</script>
<iframe srcdoc="<script>postMessage({stepcast:'log',message:'srcdoc:parse'},'*')</script>"></iframe>
<script>
// An about:blank frame, given its script by the page.
const blank = document.body.appendChild(document.createElement('iframe')).contentDocument;
const posting = blank.createElement('script');
posting.textContent = "postMessage({stepcast:'log',message:'blank:parse'},'*')";
blank.body.append(posting);
</script>`;

// What a page can observe of its own post: how often its getter runs, the
// order its listeners and tasks run in, and how long the call takes.
const PROBE = `<!doctype html><title>Probe</title><script>
// A transferred stream read by the page a moment after it arrives.
window.stream = () => new Promise((done) => {
  addEventListener('message', (e) => setTimeout(async () => done(e.data ? (await e.data.s.getReader().read()).value : null), 300), { once: true });
  const s = new ReadableStream({ start(c) { c.enqueue('chunk'); c.close(); } });
  postMessage({ s }, '*', [s]);
});
window.probe = async () => {
  let getter = 0;
  const order = [];
  const data = { big: Array.from({ length: 3e5 }, (_, i) => 'abcdefgh' + i) };
  Object.defineProperty(data, 'x', { enumerable: true, get() { getter += 1; return 1; } });
  await new Promise((done) => {
    addEventListener('message', () => {
      order.push('capture');
      setTimeout(() => order.push('timeout-from-capture'));
      queueMicrotask(() => order.push('micro'));
    }, { capture: true, once: true });
    addEventListener('message', () => { order.push('bubble'); setTimeout(done, 50); }, { once: true });
    setTimeout(() => order.push('timeout-before'));
    postMessage({ stepcast: 'log', message: 'probe', data }, '*');
    order.push('posted');
  });
  // The median of several more: the first call's time varies on its own.
  const times = [];
  for (let i = 0; i < 7; i += 1) {
    await new Promise((done) => setTimeout(done, 700));
    const start = performance.now();
    postMessage({ stepcast: 'log', message: 'probe', data: { big: data.big } }, '*');
    times.push(Math.round(performance.now() - start));
  }
  return { getter, order: order.join(), postMs: times.sort((a, b) => a - b)[3] };
};
</script>`;

let failed = 0;
function check(name, ok, got) {
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${ok ? '' : `: ${JSON.stringify(got)}`}`);
  if (!ok) failed += 1;
}

const server = http.createServer((request, response) => {
  response.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
  response.end(request.url.startsWith('/probe') ? PROBE : PAGE);
});
await new Promise((done) => server.listen(0, '127.0.0.1', done));
const base = `127.0.0.1:${server.address().port}`;
const extension = join(HERE, '..');
const { cdp, child } = await launch({
  chrome: process.env.CHROME ?? DEFAULT_CHROME,
  profile,
  env,
  args: [`--disable-extensions-except=${extension}`, `--load-extension=${extension}`, ...(process.env.CHROME_ARGS ?? '').split(' ').filter(Boolean)],
});

async function open(path) {
  const { targetId } = await cdp.send('Target.createTarget', { url: `http://${base}${path}` });
  await sleep(1500);
  return cdp.attach(targetId);
}

/** Records the tab at `path` while `act` runs; the messages of its custom entries. */
async function record(path, act) {
  cli('start', '--match', `${base}${path}`);
  await sleep(1500);
  await act();
  await sleep(1500);
  const report = cli('stop').match(/\S+report\.html/)[0];
  return readFileSync(join(dirname(report), 'events.jsonl'), 'utf8')
    .split('\n')
    .filter((line) => line.includes('"custom"'))
    .map((line) => JSON.parse(line).params.args[0].value);
}

try {
  for (let i = 0; i < 100 && !existsSync(join(env.STEPCAST_HOME, 'host.sock')); i += 1) await sleep(100);
  const probe = await open('/probe');
  const off = await probe.evaluate('probe()');
  let on;
  let stream;
  await record('/probe', async () => {
    on = await probe.evaluate('probe()');
    await probe.send('Page.reload');
    await sleep(1500);
    stream = await probe.evaluate('stream()');
  });
  check('a transferred stream still reaches the page', stream === 'chunk', stream);
  console.log('probe, not recorded', off, '\nprobe, recorded', on);
  check('the getter runs as often recorded as not', on.getter === off.getter && off.getter === 1, [off.getter, on.getter]);
  check('listeners and tasks run in the same order', on.order === off.order, [off.order, on.order]);
  check('posting takes as long', on.postMs <= off.postMs * 1.5 + 5, [off.postMs, on.postMs]);

  // Posts are read by their own second, not left for the page's end: watched
  // in the service worker while the recording runs.
  const { targetInfos } = await cdp.send('Target.getTargets');
  const found = targetInfos.find((t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${EXTENSION_ID}/`));
  const worker = await cdp.attach(found.targetId);
  await worker.evaluate(`globalThis.lags = []; chrome.runtime.onMessage.addListener((m) => { if (m.stepcast === 'custom' && m.text === 'burst') lags.push(Date.now() - m.t); })`);
  let burst;
  await record('/probe', async () => {
    for (let round = 0; round < 3; round += 1) {
      await probe.evaluate(`for (let i = 0; i < 100; i += 1) postMessage({ stepcast: 'log', message: 'burst' }, '*')`);
      await sleep(2000);
    }
    burst = await worker.evaluate('({ read: lags.length, slowest: Math.max(0, ...lags) })');
  });
  console.log('bursts', burst);
  check('every post of a burst is read within about a second', burst.read === 300 && burst.slowest < 1500, burst);

  const other = await open('/other');
  const page = await open('/first');
  const seen = await record('/first', async () => {
    await page.send('Page.navigate', { url: `http://${base}/second` });
    await sleep(1500);
    await page.send('Page.reload');
    await sleep(1500);
    // Away and back to a document that began while recording. (The first one
    // was open already, and its listener comes before stepcast's there.)
    await page.send('Page.navigate', { url: `http://${base}/third` });
    await sleep(1500);
    await page.evaluate('history.back()');
    await sleep(1500);
    // Another tab, not recorded, loads while this one is.
    await other.send('Page.reload');
  });
  console.log(seen.join(' '));
  const times = (message) => seen.filter((text) => text === message).length;
  for (const moment of ['parse', 'dcl', 'load']) {
    // Twice by the navigation and the reload; back may load it a third time.
    check(`after a navigation and a reload, the post at ${moment} is kept`, times(`second:${moment}`) >= 2 && times(`third:${moment}`) === 1, seen);
  }
  for (const frame of ['srcdoc', 'blank']) {
    check(`what a ${frame === 'blank' ? 'about:blank' : frame} frame posts as it loads is kept`, times(`${frame}:parse`) >= 3, times(`${frame}:parse`));
  }
  check('after going back, the page is heard', times('second:restored') === 1 || times('second:parse') === 3, seen);
  check('a tab that is not recorded is not heard', seen.every((text) => !text.startsWith('other:')), seen);
} finally {
  child.kill();
  server.close();
  await new Promise((done) => (child.exitCode === null ? child.once('exit', done) : done()));
  try {
    rmSync(work, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  } catch {
    // Chrome's helpers can still be writing; the folder is in the temp folder.
  }
}
process.exit(failed ? 1 : 0);
