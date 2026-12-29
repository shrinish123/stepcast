#!/usr/bin/env node
// End to end: one recording that follows a sign-in popup and a link opened
// in a new tab, in a headless Chrome for Testing with the unpacked extension
// and the real native host. Checks that the steps, requests, console
// messages and screenshots of each tab land on that tab, that nothing typed
// in a password field is saved, and that the report has its tab filter.
//
//   node bench/tabs-e2e.js --host ../target/release/stepcast [--chrome path] [--out dir] [--keep] [--overlay]
//
// --overlay loads bench/overlay-extension too, which puts a frame of its
// own into every page, as a password manager or an agent's "working here"
// overlay does: Chrome then refuses stepcast's debugger, and every tab is
// recorded without it (webRequest, the page console script, captureVisibleTab).
//
// Exits non-zero when a check fails. Nothing is installed for your own
// Chrome, and ~/.stepcast is not touched: the profile and STEPCAST_HOME are
// fresh folders under --out.

import { execFile } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';
import { DEFAULT_CHROME, Session, launch } from './cdp.js';
import { serve } from './server.js';

const HERE = fileURLToPath(new URL('.', import.meta.url));
const EXTENSION_ID = 'fciedhjkoaknjlnkbhkmlcjimflhdleh';
const PASSWORD = 'hunter2-e2e-SECRET';

const args = process.argv.slice(2);
const flag = (name, fallback) => {
  const at = args.indexOf(name);
  return at === -1 ? fallback : args[at + 1];
};
const host = resolve(flag('--host', join(HERE, '../../target/release/stepcast')));
const chrome = flag('--chrome', process.env.CHROME ?? DEFAULT_CHROME);
const out = resolve(flag('--out', join(tmpdir(), 'stepcast-tabs-e2e')));
const keep = args.includes('--keep');
const overlay = args.includes('--overlay');

const failures = [];
function check(ok, what) {
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${what}`);
  if (!ok) failures.push(what);
}

function cli(home, cliArgs) {
  return new Promise((done) => {
    execFile(host, cliArgs, { env: { ...process.env, STEPCAST_HOME: home }, timeout: 60000 }, (error, stdout, stderr) => {
      done({ ok: !error, out: `${stdout}${stderr}`.trim() });
    });
  });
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

/** A real click (a user gesture) on the centre of `selector` in `page`. */
async function click(page, selector) {
  const at = await page.evaluate(`(() => {
    const box = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
    return { x: box.left + box.width / 2, y: box.top + box.height / 2 };
  })()`);
  for (const type of ['mousePressed', 'mouseReleased']) {
    await page.send('Input.dispatchMouseEvent', { type, ...at, button: 'left', clickCount: 1 });
  }
}

async function typeInto(page, selector, text) {
  await click(page, selector);
  await page.send('Input.insertText', { text });
}

/** Attaches to the page target whose URL contains `part`, once it has loaded. */
async function attachTo(cdp, part) {
  const target = await findTarget(cdp, (t) => t.type === 'page' && t.url.includes(part));
  if (!target) throw new Error(`no tab of ${part} opened`);
  const page = new Session(cdp, (await cdp.send('Target.attachToTarget', { targetId: target.targetId, flatten: true })).sessionId);
  await page.send('Runtime.enable');
  for (let i = 0; i < 100 && (await page.evaluate('document.readyState')) !== 'complete'; i += 1) await sleep(100);
  return { page, targetId: target.targetId };
}

/** The records of a session, each with the tab it is of (see Record::InTab in src/protocol.rs). */
function recordsOf(dir) {
  let tab = 1;
  const records = [];
  for (const line of readFileSync(join(dir, 'events.jsonl'), 'utf8').split('\n')) {
    if (!line.trim()) continue;
    const record = JSON.parse(line);
    if (record.type === 'in-tab') tab = record.tab;
    // A tab-open or tab-close names its own tab.
    else records.push(record.type === 'tab-open' || record.type === 'tab-close' ? record : { ...record, tab });
  }
  return records;
}

async function main() {
  rmSync(out, { recursive: true, force: true });
  const profile = join(out, 'profile');
  const home = join(out, 'h');
  mkdirSync(join(profile, 'NativeMessagingHosts'), { recursive: true });
  mkdirSync(home, { recursive: true });
  const wrapper = join(profile, 'stepcast-host.sh');
  writeFileSync(wrapper, `#!/bin/sh\nexec '${host.replaceAll("'", `'\\''`)}' "$@"\n`);
  chmodSync(wrapper, 0o755);
  writeFileSync(
    join(profile, 'NativeMessagingHosts', 'dev.stepcast.host.json'),
    JSON.stringify({ name: 'dev.stepcast.host', description: 'stepcast (e2e)', path: wrapper, type: 'stdio', allowed_origins: [`chrome-extension://${EXTENSION_ID}/`] }),
  );
  const server = await serve();
  const extension = resolve(HERE, '..');
  const loaded = overlay ? `${extension},${resolve(HERE, 'overlay-extension')}` : extension;
  const { cdp, child } = await launch({
    chrome,
    profile,
    args: ['--window-size=1280,800', `--disable-extensions-except=${loaded}`, `--load-extension=${loaded}`],
    env: { ...process.env, STEPCAST_HOME: home },
  });
  try {
    if (!(await findTarget(cdp, (t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${EXTENSION_ID}/`)))) {
      throw new Error('the extension service worker did not start');
    }
    for (let i = 0; i < 300 && !existsSync(join(home, 'host.sock')); i += 1) await sleep(100);
    const { targetId: firstId } = await cdp.send('Target.createTarget', { url: `${server.url}/tabs.html` });
    const first = new Session(cdp, (await cdp.send('Target.attachToTarget', { targetId: firstId, flatten: true })).sessionId);
    await first.send('Runtime.enable');
    for (let i = 0; i < 100 && (await first.evaluate('document.readyState')) !== 'complete'; i += 1) await sleep(100);
    const started = await cli(home, ['start', '--match', 'tabs.html', '--follow-tabs']);
    if (!started.ok) throw new Error(`stepcast start failed: ${started.out}`);
    await sleep(1500);

    // A sign-in popup: typed into, then a request and a console error.
    await click(first, '#sign-in');
    const popup = await attachTo(cdp, '/popup.html');
    await sleep(2000);
    await typeInto(popup.page, '#password', PASSWORD);
    await sleep(500);
    await click(popup.page, '#go');
    await sleep(2000);
    // Back to the first tab, then a link opened in a new tab.
    await cdp.send('Target.activateTarget', { targetId: firstId });
    await sleep(1000);
    await click(first, '#help');
    const help = await attachTo(cdp, '/help.html');
    await sleep(2000);
    await click(help.page, '#ask');
    await sleep(2000);
    await cdp.send('Target.activateTarget', { targetId: firstId });
    await sleep(1000);
    // A callback popup, reached by a redirect, that posts as it loads.
    await click(first, '#oauth');
    await attachTo(cdp, '/callback.html');
    await sleep(2000);
    await cdp.send('Target.activateTarget', { targetId: firstId });
    await sleep(1000);
    // A popup whose page comes after two slow redirects: each hop once.
    await click(first, '#chain');
    await attachTo(cdp, 'hop=2');
    await sleep(1500);
    await cdp.send('Target.activateTarget', { targetId: firstId });
    await sleep(1000);
    await click(first, '#buy');
    await sleep(2000);

    const stopped = await cli(home, ['stop']);
    if (!stopped.ok) throw new Error(`stepcast stop failed: ${stopped.out}`);
    const report = stopped.out.split('\n').map((line) => line.trim()).find((line) => line.endsWith('report.html'));
    check(Boolean(report && existsSync(report)), `one report was built (${report})`);
    const dir = resolve(report, '..');
    const records = recordsOf(dir);
    const opens = records.filter((r) => r.type === 'tab-open');
    check(
      opens.length === 4 &&
        opens[0].tab === 2 &&
        opens[0].url.includes('/popup.html') &&
        opens[0].opener === 1 &&
        opens[1].tab === 3 &&
        opens[1].url.includes('/help.html'),
      `the popup joined as tab 2 and the new tab as tab 3, both opened by tab 1: ${JSON.stringify(opens.map((o) => [o.tab, o.url, o.opener]))}`,
    );
    const request = (part) => records.find((r) => r.type === 'cdp' && r.method === 'Network.requestWillBeSent' && r.params.request?.url?.includes(part));
    check(request('from-popup')?.tab === 2, "the popup's request is of tab 2");
    const popupDocument = request('/popup.html');
    check(popupDocument?.tab === 2 && popupDocument.params.type === 'Document', "the popup's own document request, made as it opened, is of tab 2");
    check(request('from-help-tab')?.tab === 3, "the new tab's request is of tab 3");
    const hops = [0, 1, 2].map((n) => records.filter((r) => r.type === 'cdp' && r.method === 'Network.requestWillBeSent' && r.params.request?.url?.includes(`/chain?hop=${n}&`)));
    check(
      hops.every((each) => each.length === 1 && each[0].tab === 5),
      `each hop of a slow redirect chain in a popup is recorded once, on tab 5 (${hops.map((each) => each.map((r) => r.tab).join('+') || 'none').join(', ')})`,
    );
    const posts = records.filter((r) => r.type === 'cdp' && r.method === 'Network.requestWillBeSent' && r.params.request?.url?.includes('callback-post'));
    check(
      posts.length === 1 && posts[0].tab === 4 && posts[0].params.request.method === 'POST',
      `the callback's POST, made as it loaded after a redirect, is recorded once, on tab 4 (${posts.map((p) => p.tab)})`,
    );
    check(request('from-first-tab')?.tab === 1, "the first tab's request is of tab 1");
    const step = (name) => records.find((r) => r.type === 'step' && r.kind === 'click' && r.element?.name === name);
    check(step('Continue')?.tab === 2, 'the click in the popup is a step of tab 2');
    check(step('Ask')?.tab === 3, 'the click in the new tab is a step of tab 3');
    check(step('Buy')?.tab === 1, 'the click in the first tab is a step of tab 1');
    const typed = records.find((r) => r.type === 'step' && r.kind === 'input');
    check(typed?.tab === 2 && typed.value !== PASSWORD, 'the password typed in the popup is a step of tab 2, masked');
    check(!readFileSync(join(dir, 'events.jsonl'), 'utf8').includes(PASSWORD), 'the password is nowhere in the events');
    const error = records.find((r) => r.type === 'cdp' && r.method === 'Runtime.consoleAPICalled' && JSON.stringify(r.params.args).includes('popup signed in'));
    check(error?.tab === 2, "the popup's console error is of tab 2");
    for (const n of [1, 2, 3, 4]) {
      const shots = records.filter((r) => r.type === 'shot' && r.tab === n);
      check(shots.length > 0 && shots.every((s) => existsSync(join(dir, s.file))), `tab ${n} has screenshots of its own (${shots.length})`);
    }
    const shotAfter = (s) => records.find((r) => r.type === 'shot' && r.wait?.step === s?.t);
    check(shotAfter(step('Continue'))?.tab === 2, "the popup click's screenshot is of tab 2");
    check(shotAfter(step('Ask'))?.tab === 3, "the new tab click's screenshot is of tab 3");
    if (overlay) {
      // Every tab without the debugger, from its start: Chrome refused it there.
      for (const n of [1, 2, 3]) {
        const mode = records.find((r) => r.type === 'capture-mode' && r.tab === n);
        check(mode?.mode === 'no-debugger', `tab ${n} was recorded without the debugger (${mode?.reason ?? 'no capture-mode'})`);
      }
    }
    const switches = records.filter((r) => r.type === 'step' && r.kind === 'switch').map((r) => r.tab);
    check(switches.includes(1) && switches.length >= 2, `switching tabs made switch steps: ${JSON.stringify(switches)}`);
    check(existsSync(join(dir, 'replay-tab2.jsonl')) || existsSync(join(dir, 'replay-tab3.jsonl')), 'a followed tab has a replay of its own');
    // The report's tab filter hides the other tabs' rows from sight.
    const { targetId: reportId } = await cdp.send('Target.createTarget', { url: `file://${report}?tab=2` });
    const view = new Session(cdp, (await cdp.send('Target.attachToTarget', { targetId: reportId, flatten: true })).sessionId);
    await view.send('Runtime.enable');
    for (let i = 0; i < 100 && (await view.evaluate('document.readyState')) !== 'complete'; i += 1) await sleep(100);
    await sleep(500);
    const shown = await view.evaluate(`(() => {
      const rows = [...document.querySelectorAll('#steps .timeline > li[data-tab]')];
      const seen = (li) => getComputedStyle(li).display !== 'none' && li.getBoundingClientRect().height > 0;
      return { other: rows.filter((li) => li.dataset.tab !== '2').map(seen), own: rows.filter((li) => li.dataset.tab === '2').map(seen),
        heading: document.querySelector('.page-header h1')?.textContent ?? '' };
    })()`);
    check(shown.own.length > 0 && shown.own.every(Boolean), `with ?tab=2 the Steps rows of tab 2 show (${shown.own.length})`);
    check(shown.other.length > 0 && !shown.other.some(Boolean), `with ?tab=2 the other tabs' Steps rows are out of sight (${shown.other.length})`);
    const html = readFileSync(report, 'utf8');
    check(html.includes('tabs-data'), 'the report has its tabs');
    check(!html.includes(PASSWORD), 'the password is nowhere in the report');
    const closes = records.filter((r) => r.type === 'tab-close');
    const end = records.findIndex((r) => r.type === 'session-end');
    check(records.slice(end + 1).length === 0, 'nothing comes after the session-end');
    console.log(`${closes.length} tab-close records; session in ${dir}`);
  } finally {
    try {
      await cdp.send('Browser.close');
    } catch {
      // Gone already.
    }
    child.kill('SIGKILL');
    server.close();
    if (!keep && failures.length === 0) rmSync(out, { recursive: true, force: true });
  }
  if (failures.length > 0) {
    console.error(`${failures.length} checks failed`);
    process.exitCode = 1;
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
