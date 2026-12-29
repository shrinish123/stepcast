// Records a page with stepcast (real extension, real host) in headless Chrome
// for Testing, renders the report's replay at its end, and compares it with a
// screenshot of the live page taken just before the recording stopped.
//   node bench/replay-fidelity/run.js --ext DIR --host BIN --url URL --out DIR [--limited] [--fixture]
import { execFile } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync, cpSync } from 'node:fs';
import { join } from 'node:path';

const arg = (name, fallback) => {
  const i = process.argv.indexOf(`--${name}`);
  return i < 0 ? fallback : process.argv[i + 1];
};
const flag = (name) => process.argv.includes(`--${name}`);

const HOST = arg('host');
const URL_ = arg('url');
const OUT = arg('out');
const LIMITED = flag('limited');
const FIXTURE = flag('fixture');
const CHROME = process.env.CHROME;
const EXTENSION_ID = 'fciedhjkoaknjlnkbhkmlcjimflhdleh';
const { launch } = await import('../cdp.js');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
mkdirSync(OUT, { recursive: true });
const tmp = mkdtempSync('/tmp/rs-');
const home = join(tmp, 'h');
mkdirSync(home);
const profile = join(tmp, 'p');
mkdirSync(join(profile, 'NativeMessagingHosts'), { recursive: true });

// The extension, as given, or without the debugger (Chrome refuses it, as when DevTools is open).
let ext = arg('ext');
if (LIMITED) {
  const copy = join(tmp, 'ext');
  cpSync(ext, copy, { recursive: true });
  const bg = join(copy, 'src/background.js');
  writeFileSync(bg, `chrome.debugger.attach = async () => { throw new Error('Another debugger is already attached to the tab with id: 1.'); };\n${readFileSync(bg, 'utf8')}`);
  ext = copy;
}
writeFileSync(join(profile, 'NativeMessagingHosts', 'dev.stepcast.host.json'), JSON.stringify({ name: 'dev.stepcast.host', description: 'test', path: HOST, type: 'stdio', allowed_origins: [`chrome-extension://${EXTENSION_ID}/`] }));

const cli = (args) => new Promise((done) => execFile(HOST, args, { env: { ...process.env, STEPCAST_HOME: home }, timeout: 60000 }, (e, so, se) => done({ ok: !e, out: `${so}${se}`.trim() })));
const W = 1280, H = 900;
const { cdp, child } = await launch({ chrome: CHROME, profile, args: [`--window-size=${W},${H}`, '--force-device-scale-factor=1', '--hide-scrollbars', '--no-sandbox', `--disable-extensions-except=${ext}`, `--load-extension=${ext}`], env: { ...process.env, STEPCAST_HOME: home } });
const result = { url: URL_, limited: LIMITED };
const t0 = Date.now();
const log = (...a) => console.log(`[${((Date.now() - t0) / 1000).toFixed(1)}s]`, ...a);
try {
  for (let i = 0; i < 300 && !existsSync(join(home, 'host.sock')); i += 1) await sleep(100);
  if (!existsSync(join(home, 'host.sock'))) throw new Error('host did not start');
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
  const page = await cdp.attach(targetId);
  await page.send('Page.enable');
  const loaded = cdp.waitFor((m) => m.sessionId === page.id && m.method === 'Page.loadEventFired', 60000, 'load');
  await page.send('Page.navigate', { url: URL_ });
  await loaded.catch((e) => log('load wait:', e.message));
  await sleep(FIXTURE ? 1000 : 4000);
  const match = new URL(URL_).host;
  const started = await cli(['start', '--match', match]);
  log('start', started.ok, started.out.slice(0, 300));
  await sleep(3000);
  if (FIXTURE) {
    await page.evaluate('window.lateChanges()');
  } else {
    await page.evaluate('window.scrollTo(0, 700)');
    await sleep(2500);
    await page.evaluate('window.scrollTo(0, 0)');
  }
  await sleep(6000);
  const live = await page.send('Page.captureScreenshot', { format: 'png' });
  writeFileSync(join(OUT, 'live.png'), Buffer.from(live.data, 'base64'));
  const stopped = await cli(['stop']);
  log('stop', stopped.ok, stopped.out.slice(0, 300));
  const opened = await cli(['open', '--print']);
  const report = opened.out.split('\n').find((l) => l.endsWith('.html'));
  result.report = report;
  result.reportBytes = statSync(report).size;
  cpSync(report, join(OUT, 'report.html'));
  const sessionDir = join(report, '..');
  const replayFile = readdirSync(sessionDir).find((f) => f.startsWith('replay'));
  if (replayFile) {
    const text = readFileSync(join(sessionDir, replayFile), 'utf8');
    result.replayBytes = text.length;
    const assets = { css: [0, 0], font: [0, 0], image: [0, 0] };
    for (const line of text.split('\n')) {
      if (!line.includes('stepcast-asset')) continue;
      const e = JSON.parse(line);
      const p = e.data.payload;
      const k = p.type === 'text/css' ? 'css' : /font|woff|ttf|otf/.test(p.type) ? 'font' : 'image';
      assets[k][0] += 1;
      assets[k][1] += (p.text ?? p.data ?? '').length;
    }
    result.assets = assets;
    result.leaks = ['SECRETTOKEN', 'SECRETCONTENT1'].filter((s) => text.includes(s));
  }
  // The report, large enough for the replay at its own size.
  const r = await cdp.send('Target.createTarget', { url: 'about:blank' });
  const rp = await cdp.attach(r.targetId);
  await rp.send('Page.enable');
  await rp.send('Runtime.enable');
  const problems = [];
  cdp.on((m) => {
    if (m.sessionId !== rp.id) return;
    if (m.method === 'Runtime.exceptionThrown') problems.push(m.params.exceptionDetails.exception?.description?.slice(0, 200));
    if (m.method === 'Runtime.consoleAPICalled' && m.params.type === 'error') problems.push(JSON.stringify(m.params.args.map((a) => a.value ?? a.description)).slice(0, 200));
  });
  await rp.send('Emulation.setDeviceMetricsOverride', { width: 2400, height: 1800, deviceScaleFactor: 1, mobile: false });
  await rp.send('Page.navigate', { url: `file://${report}` });
  await sleep(5000);
  const rect = await rp.evaluate(`(async () => {
    const seek = document.querySelector('#replay .replay-seek');
    if (!seek) return null;
    seek.value = seek.max; seek.dispatchEvent(new Event('input', { bubbles: true }));
    await new Promise((r) => setTimeout(r, 2500));
    const wrapper = document.querySelector('#replay .replayer-wrapper');
    // !important: the player fits the page to the panel again on any resize.
    wrapper.style.setProperty('transform', 'none', 'important');
    wrapper.scrollIntoView();
    await new Promise((r) => setTimeout(r, 500));
    const box = wrapper.querySelector('iframe').getBoundingClientRect();
    return { x: box.x, y: box.y, width: box.width, height: box.height };
  })()`);
  if (!rect) throw new Error('no replay in the report');
  const shot = await rp.send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: false, clip: { ...rect, scale: 1 } });
  writeFileSync(join(OUT, 'replay.png'), Buffer.from(shot.data, 'base64'));
  result.problems = problems;
  // Pixel diff, in the browser: the share of pixels whose colour differs by more than 48 in a channel.
  const diff = await rp.evaluate(`(async () => {
    const load = (src) => new Promise((ok, no) => { const i = new Image(); i.onload = () => ok(i); i.onerror = no; i.src = src; });
    const [a, b] = await Promise.all([load('data:image/png;base64,${live.data}'), load('data:image/png;base64,${shot.data}')]);
    const w = Math.min(a.width, b.width), h = Math.min(a.height, b.height);
    const px = (img) => { const c = new OffscreenCanvas(w, h); const g = c.getContext('2d'); g.drawImage(img, 0, 0); return g.getImageData(0, 0, w, h).data; };
    const pa = px(a), pb = px(b);
    let off = 0;
    for (let i = 0; i < pa.length; i += 4) if (Math.abs(pa[i] - pb[i]) > 48 || Math.abs(pa[i + 1] - pb[i + 1]) > 48 || Math.abs(pa[i + 2] - pb[i + 2]) > 48) off += 1;
    return { w, h, live: [a.width, a.height], replay: [b.width, b.height], differing: +(off / (w * h)).toFixed(4) };
  })()`);
  result.diff = diff;
} catch (error) {
  result.error = String(error.stack ?? error);
} finally {
  await cdp.send('Browser.close').catch(() => {});
  child.kill('SIGKILL');
  writeFileSync(join(OUT, 'result.json'), JSON.stringify(result, null, 1));
  console.log(JSON.stringify(result));
  rmSync(tmp, { recursive: true, force: true, maxRetries: 5 });
  process.exit(0);
}
