#!/usr/bin/env node
// Measures what recording with stepcast costs the page, the browser and the
// extension, against no extension and against the extension loaded but not
// recording. See bench/README.md.
//
//   node bench/run.js [--scenarios static,spa,console,json] [--modes none,off,on,video]
//     [--runs 5] [--seconds 20] [--variant name=extensionDir ...] [--host path] [--out dir]
//   node bench/run.js --soak --minutes 30 [--scenarios spa] [--variant ...]
//
// Every run starts a fresh headless Chrome with a fresh profile and a fresh
// STEPCAST_HOME; runs of different modes and variants are interleaved, so a
// change in the machine's load spreads over all of them.

import { execFile } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync, appendFileSync } from 'node:fs';
import { loadavg } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';
import { DEFAULT_CHROME, launch } from './cdp.js';
import { serve } from './server.js';
import { END_MARK, START_MARK, cpuByThread, findPage, processCpu, scenarioWindow, scriptTime } from './trace.js';
import { SCENARIOS } from './scenarios.js';

const HERE = fileURLToPath(new URL('.', import.meta.url));
const EXTENSION_ID = 'fciedhjkoaknjlnkbhkmlcjimflhdleh';

function parseArgs(argv) {
  const options = {
    scenarios: ['static', 'spa', 'console', 'json'],
    modes: ['none', 'off', 'on'],
    runs: 5,
    seconds: 20,
    variants: [],
    host: resolve(HERE, '../../target/release/stepcast'),
    chrome: process.env.CHROME ?? DEFAULT_CHROME,
    out: resolve(process.env.TMPDIR ?? '/tmp', 'stepcast-bench'),
    soak: false,
    minutes: 30,
    keep: false,
    trace: true,
    profile: false,
    countEvents: false,
    chromeArgs: [],
  };
  for (let i = 0; i < argv.length; i += 1) {
    const [flag, value] = [argv[i], argv[i + 1]];
    const take = () => {
      i += 1;
      return value;
    };
    switch (flag) {
      case '--scenarios': options.scenarios = take().split(','); break;
      case '--modes': options.modes = take().split(','); options.modesGiven = true; break;
      case '--runs': options.runs = Number(take()); break;
      case '--seconds': options.seconds = Number(take()); break;
      case '--variant': {
        const spec = take();
        const at = spec.indexOf('=');
        if (at < 1) throw new Error(`--variant takes name=folder, not ${spec}`);
        options.variants.push({ name: spec.slice(0, at), dir: resolve(spec.slice(at + 1)) });
        break;
      }
      case '--host': options.host = resolve(take()); break;
      case '--chrome': options.chrome = take(); break;
      case '--out': options.out = resolve(take()); break;
      case '--soak': options.soak = true; break;
      case '--minutes': options.minutes = Number(take()); break;
      case '--keep': options.keep = true; break;
      case '--no-trace': options.trace = false; break;
      case '--profile': options.profile = true; break;
      case '--count-events': options.countEvents = true; break;
      case '--chrome-arg': options.chromeArgs.push(take()); break;
      // Tabs recorded at once: the page opens the others (window.open, as a popup or a link would).
      case '--tabs': options.tabs = Number(take()); break;
      // How the others are recorded: `follow` (one recording, --follow-tabs) or `separate` (a start each, as before it).
      case '--tab-start': options.tabStart = take(); break;
      default: throw new Error(`unknown argument ${flag}`);
    }
  }
  if (options.variants.length === 0) options.variants.push({ name: 'current', dir: resolve(HERE, '..') });
  return options;
}

/**
 * Every browser this process started and has not seen exit, killed however
 * this process ends; a browser's native host exits with it.
 */
const browsers = new Set();
const killBrowsers = () => {
  for (const child of browsers) child.kill('SIGKILL');
};
process.on('exit', killBrowsers);
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(signal, () => {
    killBrowsers();
    process.exit(1);
  });
}
for (const crash of ['uncaughtException', 'unhandledRejection']) {
  process.on(crash, (error) => {
    console.error(error);
    killBrowsers();
    process.exit(1);
  });
}

/** `text` quoted for sh, whatever it holds. */
const shellQuote = (text) => `'${String(text).replaceAll("'", `'\\''`)}'`;

/** Runs the stepcast CLI against the run's STEPCAST_HOME. */
function cli(host, home, args) {
  return new Promise((done) => {
    execFile(host, args, { env: { ...process.env, STEPCAST_HOME: home }, timeout: 40000 }, (error, stdout, stderr) => {
      done({ ok: !error, out: `${stdout}${stderr}`.trim() });
    });
  });
}

/**
 * Registers the native host in the profile, as `stepcast install
 * --user-data-dir` would, but through bench/host-tap.js, which counts what
 * the extension sends it.
 */
function registerHost(profile, host, statsFile) {
  const dir = join(profile, 'NativeMessagingHosts');
  mkdirSync(dir, { recursive: true });
  const wrapper = join(profile, 'stepcast-host.sh');
  writeFileSync(
    wrapper,
    `#!/bin/sh\nexec ${[process.execPath, join(HERE, 'host-tap.js'), host, statsFile].map(shellQuote).join(' ')} "$@"\n`,
  );
  chmodSync(wrapper, 0o755);
  writeFileSync(
    join(dir, 'dev.stepcast.host.json'),
    JSON.stringify({
      name: 'dev.stepcast.host',
      description: 'stepcast native messaging host (benchmark tap)',
      path: wrapper,
      type: 'stdio',
      allowed_origins: [`chrome-extension://${EXTENSION_ID}/`],
    }),
  );
}

/** Records, in the page's own world, how long input waits and how long its handlers take. */
const PAGE_PROBE = `(() => {
  const fresh = () => ({ inputs: [], longTasks: 0, longTaskMs: 0, loafBlockingMs: 0 });
  let bench = (window.__bench = fresh());
  // Starts counting afresh, and hands back what was counted until now.
  window.__benchReset = () => {
    const was = bench;
    bench = window.__bench = fresh();
    return was;
  };
  for (const type of ['click', 'keydown', 'input']) {
    let started = 0;
    window.addEventListener(type, (event) => { started = performance.now(); }, true);
    window.addEventListener(type, (event) => {
      const end = performance.now();
      const entry = { type, delay: started - event.timeStamp, processing: end - started };
      requestAnimationFrame(() => { entry.nextFrame = performance.now() - event.timeStamp; });
      bench.inputs.push(entry);
    }, false);
  }
  try {
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) { bench.longTasks += 1; bench.longTaskMs += entry.duration; }
    }).observe({ type: 'longtask', buffered: true });
  } catch {}
  try {
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) bench.loafBlockingMs += entry.blockingDuration ?? 0;
    }).observe({ type: 'long-animation-frame', buffered: true });
  } catch {}
})();`;

const TRACE_CATEGORIES = ['toplevel', 'devtools.timeline', '__metadata'];

async function startTrace(cdp) {
  await cdp.send('Tracing.start', {
    traceConfig: { includedCategories: TRACE_CATEGORIES, excludedCategories: ['*'], enableSampling: false },
    transferMode: 'ReturnAsStream',
  });
}

async function endTrace(cdp) {
  const done = cdp.waitFor((m) => m.method === 'Tracing.tracingComplete', 60000, 'the trace');
  await cdp.send('Tracing.end');
  const { params } = await done;
  let text = '';
  for (;;) {
    const chunk = await cdp.send('IO.read', { handle: params.stream, size: 1 << 20 });
    text += chunk.base64Encoded ? Buffer.from(chunk.data, 'base64').toString('utf8') : chunk.data;
    if (chunk.eof) break;
  }
  await cdp.send('IO.close', { handle: params.stream });
  const parsed = JSON.parse(text);
  return Array.isArray(parsed) ? parsed : parsed.traceEvents;
}

function readStats(file) {
  try {
    return JSON.parse(readFileSync(file, 'utf8'));
  } catch {
    return null;
  }
}

/** Messages and bytes in `after` that were not in `before`, in all and by type. */
function statsDelta(before, after) {
  const byType = {};
  for (const [type, entry] of Object.entries(after.byType)) {
    const was = before.byType[type] ?? { messages: 0, bytes: 0 };
    if (entry.messages > was.messages) byType[type] = { messages: entry.messages - was.messages, bytes: entry.bytes - was.bytes };
  }
  const ms = Number.isFinite(after.savedAt) && Number.isFinite(before.savedAt) ? after.savedAt - before.savedAt : null;
  return { messages: after.messages - before.messages, bytes: after.bytes - before.bytes, byType, ms };
}

/**
 * The CPU time each of Chrome's processes has used so far, in ms, by pid,
 * as the system counts it (SystemInfo.getProcessInfo), with when it was read.
 */
async function processCpuTimes(cdp) {
  const { processInfo } = await cdp.send('SystemInfo.getProcessInfo');
  return { at: Date.now(), ms: new Map(processInfo.map((p) => [p.id, { type: p.type, ms: p.cpuTime * 1000 }])) };
}

/** CPU time `pid` has used, in ms, from ps (to 10 ms); null when it cannot be read. */
function cpuMsOf(pid) {
  return new Promise((done) => {
    if (!pid) return done(null);
    execFile('ps', ['-o', 'time=', '-p', String(pid)], (error, stdout) => {
      const match = /(?:(\d+):)?(\d+):(\d+(?:\.\d+)?)/.exec(stdout ?? '');
      if (error || !match) return done(null);
      done(((Number(match[1] ?? 0) * 60 + Number(match[2])) * 60 + Number(match[3])) * 1000);
    });
  });
}

/** Resident memory of `pid` in MB, from ps. */
function rssMb(pid) {
  return new Promise((done) => {
    if (!pid) return done(null);
    execFile('ps', ['-o', 'rss=', '-p', String(pid)], (error, stdout) => done(error ? null : Number(stdout.trim()) / 1024));
  });
}

function folderBytes(dir) {
  if (!existsSync(dir)) return 0;
  let total = 0;
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    const stat = statSync(path);
    total += stat.isDirectory() ? folderBytes(path) : stat.size;
  }
  return total;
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

async function heapOf(session) {
  if (!session) return null;
  try {
    await session.send('HeapProfiler.collectGarbage');
    const { usedSize } = await session.send('Runtime.getHeapUsage');
    return usedSize / 1024 / 1024;
  } catch {
    return null;
  }
}

/** Opens Chrome for one run and the workload page in it; recording starts if the mode records. */
/** The run's STEPCAST_HOME: short, as the host's control socket in it must fit the system's 103 bytes. */
const homeOf = (options, index) => join(options.out, 'h', String(index));

async function open({ options, scenario, mode, variant, dir, server, index, running = [] }) {
  const profile = join(dir, 'profile');
  const home = homeOf(options, index);
  rmSync(home, { recursive: true, force: true });
  const statsFile = join(dir, 'host-stats.json');
  mkdirSync(home, { recursive: true });
  const withExtension = mode !== 'none';
  if (withExtension) registerHost(profile, options.host, statsFile);
  const args = ['--window-size=1440,900', '--force-device-scale-factor=2', ...options.chromeArgs];
  if (withExtension) args.push(`--disable-extensions-except=${variant.dir}`, `--load-extension=${variant.dir}`);
  const { cdp, child } = await launch({ chrome: options.chrome, profile, args, env: { ...process.env, STEPCAST_HOME: home } });
  running.push(child);
  browsers.add(child);
  child.once('exit', () => browsers.delete(child));
  let sw = null;
  if (withExtension) {
    const target = await findTarget(cdp, (t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${EXTENSION_ID}/`));
    if (!target) throw new Error('the extension service worker did not start');
    sw = await cdp.attach(target.targetId);
    await sw.send('Runtime.enable').catch(() => {});
    for (let i = 0; i < 600 && !existsSync(join(home, 'host.sock')); i += 1) await sleep(100);
    if (!existsSync(join(home, 'host.sock'))) throw new Error('the native host did not start');
  }
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
  const page = await cdp.attach(targetId);
  await page.send('Page.enable');
  await page.send('Performance.enable', { timeDomain: 'threadTicks' });
  await page.send('Page.addScriptToEvaluateOnNewDocument', { source: PAGE_PROBE });
  const loaded = cdp.waitFor((m) => m.sessionId === page.id && m.method === 'Page.loadEventFired', 30000, 'the page load');
  const url = `${server.url}/${scenario}.html`;
  await page.send('Page.navigate', { url });
  await loaded;
  await sleep(1500);
  // What the start costs the page (the first snapshot, injecting the scripts) is counted on its own.
  await page.evaluate('window.__benchReset()');
  let started = null;
  const recording = mode === 'on' || mode === 'video';
  const follow = recording && (options.tabs ?? 1) > 1 && options.tabStart !== 'separate';
  if (recording) {
    const matched = `${server.url.replace('http://', '')}/${scenario}.html`;
    started = await cli(options.host, home, ['start', '--match', matched, ...(mode === 'video' ? ['--video'] : []), ...(follow ? ['--follow-tabs'] : [])]);
    if (!started.ok) throw new Error(`stepcast start failed: ${started.out}`);
  }
  // The other tabs, opened by the page, so a recording that follows tabs records them.
  for (let n = 2; n <= (options.tabs ?? 1); n += 1) {
    const opened = findTarget(cdp, (t) => t.type === 'page' && t.url.includes(`?tab=${n}`));
    await page.send('Runtime.evaluate', { expression: `window.open(location.pathname + '?tab=${n}', '_blank')`, userGesture: true });
    if (!(await opened)) throw new Error(`tab ${n} did not open`);
    if (recording && !follow) {
      const each = await cli(options.host, home, ['start', '--match', `?tab=${n}`]);
      if (!each.ok) throw new Error(`stepcast start of tab ${n} failed: ${each.out}`);
    }
    await sleep(500);
  }
  // The scenario drives the first tab, in front again.
  if ((options.tabs ?? 1) > 1) await cdp.send('Target.activateTarget', { targetId });
  await sleep(1500);
  return { cdp, child, page, sw, home, statsFile, url, targetId };
}

/** Sums the page's Performance metrics named in `names`. */
async function metrics(page) {
  const { metrics: list } = await page.send('Performance.getMetrics');
  return Object.fromEntries(list.map((m) => [m.name, m.value]));
}

/** One measured run: the scenario's script for `seconds`, with a trace around it. */
async function measure(context, { options, scenario }) {
  const { cdp, page, sw } = context;
  if (options.trace) {
    await startTrace(cdp);
    // A request of the worker's own, so the trace names its thread even when it does nothing else.
    await sw?.evaluate(`fetch(chrome.runtime.getURL('manifest.json')).then((r) => r.ok)`).catch(() => {});
  }
  if (options.profile) {
    // A sampled CPU profile of the page and the worker, saved next to the run.
    for (const target of [page, sw].filter(Boolean)) {
      await target.send('Profiler.enable');
      await target.send('Profiler.setSamplingInterval', { interval: 200 });
      await target.send('Profiler.start');
    }
  }
  if (options.countEvents && sw) {
    // What reaches the worker: debugger events by method, page messages by kind.
    await sw.evaluate(`(() => {
      const counts = (globalThis.__benchCounts = { debugger: {}, runtime: {} });
      const add = (table, key) => { table[key] = (table[key] ?? 0) + 1; };
      chrome.debugger.onEvent.addListener((_source, method) => add(counts.debugger, method));
      chrome.runtime.onMessage.addListener((message) => { add(counts.runtime, message?.stepcast ?? message?.popup ?? '?'); return false; });
      return true;
    })()`);
  }
  const atStart = await page.evaluate('window.__benchReset()');
  const before = await metrics(page);
  const load = loadavg()[0];
  // The trace counts only what ran between these marks, and CPU rates divide by the time between them.
  await page.evaluate(`console.timeStamp(${JSON.stringify(START_MARK)})`);
  const t0 = Date.now();
  // The host's counts and CPU, read just inside the marks; the tap's own
  // save times say what span its counts cover.
  const hostBefore = readStats(context.statsFile);
  const hostCpuBefore = await cpuMsOf(hostBefore?.hostPid);
  const processesBefore = await processCpuTimes(cdp);
  await SCENARIOS[scenario].drive(page, options.seconds * 1000);
  const processesAfter = await processCpuTimes(cdp);
  const hostAfter = readStats(context.statsFile);
  const hostCpuAfter = await cpuMsOf(hostAfter?.hostPid);
  await page.evaluate(`console.timeStamp(${JSON.stringify(END_MARK)})`);
  let wallMs = Date.now() - t0;
  const after = await metrics(page);
  if (options.profile) {
    for (const [name, target] of [['page', page], ['worker', sw]]) {
      if (!target) continue;
      const { profile } = await target.send('Profiler.stop');
      writeFileSync(join(context.dir, `${name}.cpuprofile`), JSON.stringify(profile));
    }
  }
  let cpu = null;
  if (!options.trace) {
    // A second of trace, only to learn which processes are the page's and the extension's.
    await startTrace(cdp);
    await sw?.evaluate(`fetch(chrome.runtime.getURL('manifest.json')).then((r) => r.ok)`).catch(() => {});
    await page.evaluate(`fetch(location.href).then((r) => r.ok)`).catch(() => {});
    await sleep(1000);
    const events = await endTrace(cdp);
    const { threads, processes } = cpuByThread(events);
    const { pagePid, extensionThreads } = findPage(events, context.url.replace(/[^/]*$/, ''), `chrome-extension://${EXTENSION_ID}/`);
    const workerKey = extensionThreads.find((key) => threads.get(key)?.pid !== pagePid);
    context.pids = {
      page: pagePid,
      extension: workerKey ? threads.get(workerKey).pid : null,
      browser: [...processes.entries()].find(([, p]) => p.name === 'Browser')?.[0],
      gpu: [...processes.entries()].find(([, p]) => /GPU/.test(p.name ?? ''))?.[0],
    };
  }
  if (options.trace) {
    const events = await endTrace(cdp);
    if (options.keep) writeFileSync(join(context.dir, 'trace.json'), JSON.stringify(events));
    const window = scenarioWindow(events);
    if (!window) throw new Error('the trace has no scenario marks');
    // Rates are per second of the marked span, which the CPU was counted over.
    wallMs = (window.end - window.start) / 1000;
    const { threads, processes } = cpuByThread(events, window);
    const { pagePid, extensionThreads } = findPage(events, context.url.replace(/[^/]*$/, ''), `chrome-extension://${EXTENSION_ID}/`);
    // The worker's thread: the one outside the page that ran the extension's scripts.
    const workerKey = extensionThreads.find((key) => threads.get(key)?.pid !== pagePid && /ServiceWorker/.test(threads.get(key)?.name));
    const worker = workerKey ? threads.get(workerKey) : null;
    const extPid = worker?.pid;
    const browserPid = [...processes.entries()].find(([, p]) => p.name === 'Browser')?.[0];
    const gpuPid = [...processes.entries()].find(([, p]) => /GPU/.test(p.name ?? ''))?.[0];
    const pageMain = [...threads.values()].find((t) => t.pid === pagePid && t.name === 'CrRendererMain');
    const extensionScriptMs = pageMain ? scriptTime(events, pageMain.pid, pageMain.tid, `chrome-extension://${EXTENSION_ID}/`, window) : 0;
    let all = 0;
    for (const t of threads.values()) all += t.cpuMs;
    cpu = {
      pageMain: processCpu(threads, pagePid, (n) => n === 'CrRendererMain'),
      // The extension's own scripts in the page (rrweb, the step listener, the settle watcher).
      pageExtensionScripts: extensionScriptMs,
      pageProcess: processCpu(threads, pagePid),
      serviceWorker: worker?.cpuMs ?? 0,
      // The offscreen document, which encodes the video, is the main thread of the worker's process.
      offscreen: extPid ? processCpu(threads, extPid, (n) => n === 'CrRendererMain') : 0,
      extensionProcess: extPid ? processCpu(threads, extPid) : 0,
      browser: processCpu(threads, browserPid),
      gpu: gpuPid ? processCpu(threads, gpuPid) : 0,
      all,
    };
    context.pids = { page: pagePid, extension: extPid, browser: browserPid, gpu: gpuPid };
  }
  // The same processes, as the system counts their CPU: every thread, which
  // the trace's task events do not all show (a worker's own JavaScript and
  // what it waits on synchronously, such as encoding a canvas, are missing
  // from them). Per second of the time between the two readings.
  const pids = context.pids ?? {};
  const spent = (pid) => {
    const was = processesBefore.ms.get(pid);
    const now = processesAfter.ms.get(pid);
    return was && now ? now.ms - was.ms : null;
  };
  // A process that started meanwhile counts all its CPU; one that ended
  // meanwhile is counted, as what it used after the first reading is lost,
  // so `all` is short by that much when `exited` is not 0.
  let allOs = 0;
  for (const [pid, now] of processesAfter.ms) allOs += now.ms - (processesBefore.ms.get(pid)?.ms ?? 0);
  const exited = [...processesBefore.ms.keys()].filter((pid) => !processesAfter.ms.has(pid)).length;
  const osCpu = {
    spanMs: processesAfter.at - processesBefore.at,
    exited,
    page: spent(pids.page),
    extension: spent(pids.extension),
    browser: spent(pids.browser),
    gpu: spent(pids.gpu),
    all: allOs,
  };
  const counted = options.countEvents && sw ? await sw.evaluate('globalThis.__benchCounts') : undefined;
  const probe = await page.evaluate('window.__bench');
  const inputs = probe?.inputs ?? [];
  const pick = (key) => inputs.map((i) => i[key]).filter(Number.isFinite);
  return {
    load,
    wallMs,
    cpu,
    osCpu,
    counted,
    // What the host was sent while the scenario ran (the tap saves its counts every 250 ms).
    window: hostBefore && hostAfter ? statsDelta(hostBefore, hostAfter) : null,
    // The native host's own CPU time meanwhile (user and system, from ps).
    hostCpuMs: hostCpuBefore !== null && hostCpuAfter !== null ? hostCpuAfter - hostCpuBefore : null,
    page: {
      scriptMs: (after.ScriptDuration - before.ScriptDuration) * 1000,
      taskMs: (after.TaskDuration - before.TaskDuration) * 1000,
      layoutMs: (after.LayoutDuration - before.LayoutDuration) * 1000,
      styleMs: (after.RecalcStyleDuration - before.RecalcStyleDuration) * 1000,
      inputs: inputs.length,
      inputDelayP50: quantile(pick('delay'), 0.5),
      inputDelayMax: Math.max(0, ...pick('delay')),
      processingP50: quantile(pick('processing'), 0.5),
      processingMax: Math.max(0, ...pick('processing')),
      nextFrameP75: quantile(pick('nextFrame'), 0.75),
      longTasks: probe?.longTasks ?? 0,
      longTaskMs: probe?.longTaskMs ?? 0,
      loafBlockingMs: probe?.loafBlockingMs ?? 0,
    },
    // From just before `stepcast start` to the scenario (the same wait without recording).
    start: { longTasks: atStart?.longTasks ?? 0, longTaskMs: atStart?.longTaskMs ?? 0, loafBlockingMs: atStart?.loafBlockingMs ?? 0 },
  };
}

export function quantile(values, q) {
  if (values.length === 0) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const at = (sorted.length - 1) * q;
  const low = Math.floor(at);
  return sorted[low] + (sorted[Math.ceil(at)] - sorted[low]) * (at - low);
}

/**
 * The page renderer's memory by allocator, in MB, from a memory-infra dump
 * (after a GC): Blink's heap, PartitionAlloc, malloc, V8. Resident size on
 * macOS moves with the system's memory compression; these do not.
 */
async function rendererAllocators(cdp, pid) {
  if (!pid) return null;
  await cdp.send('Tracing.start', {
    traceConfig: { includedCategories: ['disabled-by-default-memory-infra', '__metadata'], excludedCategories: ['*'], memoryDumpConfig: { triggers: [] } },
    transferMode: 'ReturnAsStream',
  });
  await cdp.send('Tracing.requestMemoryDump', { deterministic: true, levelOfDetail: 'detailed' });
  const events = await endTrace(cdp);
  const dump = events.find((e) => e.ph === 'v' && e.pid === pid && e.args?.dumps?.allocators);
  if (!dump) return null;
  const size = (name) => {
    const value = dump.args.dumps.allocators[name]?.attrs?.size?.value;
    return value ? parseInt(value, 16) / 1048576 : 0;
  };
  return { blinkGc: size('blink_gc'), partitionAlloc: size('partition_alloc'), malloc: size('malloc'), v8: size('v8') };
}

/** Memory after the run, with a GC first. */
async function memory(context) {
  const { page, sw, pids = {} } = context;
  return {
    pageHeapMb: await heapOf(page),
    // After the GC just above.
    pageAllocatorsMb: await rendererAllocators(context.cdp, pids.page).catch(() => null),
    swHeapMb: await heapOf(sw),
    pageRssMb: await rssMb(pids.page),
    extensionRssMb: await rssMb(pids.extension),
    browserRssMb: await rssMb(pids.browser),
    hostRssMb: await rssMb(readStats(context.statsFile)?.hostPid),
  };
}

async function close(context, { options, mode }) {
  let stop = null;
  if (mode === 'on' || mode === 'video') {
    const t0 = Date.now();
    stop = await cli(options.host, context.home, ['stop']);
    stop.ms = Date.now() - t0;
    await sleep(1500);
  }
  const host = readStats(context.statsFile);
  const saved = folderBytes(join(context.home, 'sessions'));
  try {
    await context.cdp.send('Browser.close');
  } catch {
    // Gone already.
  }
  context.cdp.close();
  await new Promise((done) => {
    if (context.child.exitCode !== null) {
      done();
      return;
    }
    const timer = setTimeout(() => {
      context.child.kill('SIGKILL');
      done();
    }, 5000);
    context.child.once('exit', () => {
      clearTimeout(timer);
      done();
    });
  });
  return { stop, host, savedBytes: saved };
}

async function oneRun(options, server, plan, index) {
  const { scenario, mode, variant, run } = plan;
  const dir = join(options.out, 'runs', `${String(index).padStart(3, '0')}-${scenario}-${variant.name}-${mode}-${run}`);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  const running = [];
  try {
    const context = await open({ options, scenario, mode, variant, dir, server, index, running });
    context.dir = dir;
    const measured = await measure(context, { options, scenario });
    const mem = await memory(context);
    const closed = await close(context, { options, mode });
    return { scenario, variant: variant.name, mode, run, ...measured, memory: mem, ...closed };
  } finally {
    // A run that failed half-way leaves no browser behind (and with it, its host).
    for (const child of running) if (child.exitCode === null) child.kill('SIGKILL');
    if (!options.keep) {
      // Chrome's helpers may still be writing the profile for a moment; a
      // folder that cannot be removed is left, and never fails the run.
      for (const folder of [join(dir, 'profile'), homeOf(options, index)]) {
        try {
          rmSync(folder, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
        } catch (error) {
          console.warn(`left ${folder}: ${error.message}`);
        }
      }
    }
  }
}

/** A long recording: memory of the page, the worker and the processes, once a minute. */
async function soak(options, server) {
  const variant = options.variants[0];
  const scenario = options.scenarios[0];
  const label = `${scenario}-${options.modesGiven ? options.modes[0] : 'on'}-${variant.name}`;
  const dir = join(options.out, `soak-${label}`);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  // The first of --modes, when it is given: `none` or `off` measure the page alone, for comparison.
  const mode = options.modesGiven ? options.modes[0] : 'on';
  const running = [];
  const file = join(options.out, `soak-${label}.jsonl`);
  rmSync(file, { force: true });
  try {
    const context = await open({ options, scenario, mode, variant, dir, server, index: `soak-${mode}`, running });
    context.dir = dir;
    // A short trace to learn the processes.
    await measure(context, { options: { ...options, seconds: 3 }, scenario });
    const t0 = Date.now();
    for (let minute = 0; minute <= options.minutes; minute += 1) {
      const sample = { minute, load: loadavg()[0], ...(await memory(context)) };
      const stats = readStats(context.statsFile);
      sample.hostMessages = stats?.messages ?? 0;
      sample.hostMb = (stats?.bytes ?? 0) / 1024 / 1024;
      appendFileSync(file, `${JSON.stringify(sample)}\n`);
      console.log(JSON.stringify(sample));
      if (minute === options.minutes) break;
      const until = t0 + (minute + 1) * 60000;
      await SCENARIOS[scenario].drive(context.page, until - Date.now());
    }
    const closed = await close(context, { options, mode });
    appendFileSync(file, `${JSON.stringify({ end: true, savedBytes: closed.savedBytes, stop: closed.stop })}\n`);
  } finally {
    for (const child of running) if (child.exitCode === null) child.kill('SIGKILL');
  }
  console.log(`samples in ${file}`);
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  mkdirSync(options.out, { recursive: true });
  if (!existsSync(options.chrome)) throw new Error(`no Chrome at ${options.chrome}; set CHROME`);
  if (!existsSync(options.host)) throw new Error(`no stepcast binary at ${options.host}; run cargo build --release`);
  const server = await serve();
  try {
    if (options.soak) {
      await soak(options, server);
      return;
    }
    // Interleaved: run 1 of every combination, then run 2, and so on.
    // Within a scenario, each run rotates the order of the modes, and the
    // variants of a mode run back to back in alternating order (A B, then
    // B A: ABBA), so a variant compared with another never always goes
    // first, or always follows the same mode.
    const plans = [];
    for (let run = 1; run <= options.runs; run += 1) {
      for (const scenario of options.scenarios) {
        const shift = (run - 1) % options.modes.length;
        const modes = [...options.modes.slice(shift), ...options.modes.slice(0, shift)];
        for (const mode of modes) {
          const variants = mode === 'none' ? [{ name: '-', dir: '' }] : options.variants;
          const ordered = run % 2 === 1 ? variants : [...variants].reverse();
          for (const variant of ordered) plans.push({ scenario, mode, variant, run });
        }
      }
    }
    // A file of this invocation's own, so runs of another one never mix in.
    const stamp = new Date().toISOString().replace(/[:.]/g, '-');
    const results = join(options.out, `results-${stamp}.jsonl`);
    console.log(`results go to ${results}`);
    let failed = 0;
    for (const [index, plan] of plans.entries()) {
      try {
        const result = await oneRun(options, server, plan, index);
        appendFileSync(results, `${JSON.stringify(result)}\n`);
        console.log(
          `${plan.scenario} ${result.variant} ${plan.mode} #${plan.run}: page main ${result.cpu?.pageMain.toFixed(0)} ms, ` +
            `sw ${result.cpu?.serviceWorker.toFixed(0)} ms, browser ${result.cpu?.browser.toFixed(0)} ms, ` +
            `host ${result.host?.messages ?? 0} msgs ${((result.host?.bytes ?? 0) / 1e6).toFixed(2)} MB, load ${result.load.toFixed(0)}`,
        );
      } catch (error) {
        failed += 1;
        console.error(`${plan.scenario} ${plan.variant.name} ${plan.mode} #${plan.run} failed: ${error.stack}`);
        appendFileSync(results, `${JSON.stringify({ ...plan, variant: plan.variant.name, error: String(error) })}\n`);
      }
    }
    console.log(`results in ${results}`);
    if (failed > 0) {
      console.error(`${failed} of ${plans.length} runs failed`);
      process.exitCode = 1;
    }
  } finally {
    server.close();
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
