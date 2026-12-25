#!/usr/bin/env node
// Turns bench/run.js results into a Markdown table: the median of each
// measure over the runs of a scenario, variant and mode, with the lowest and
// highest in brackets. CPU is in milliseconds of thread time per second of
// the scenario (between the marks bench/run.js puts in the trace).
//
//   node bench/summary.js <results.jsonl> [--columns a,b,c]

import { readFileSync } from 'node:fs';

const COLUMNS = {
  // Per process, as the system counts it: every thread (see run.js).
  'page process CPU (OS) ms/s': (r) => osRate(r, 'page'),
  'extension process CPU (OS) ms/s': (r) => osRate(r, 'extension'),
  'browser CPU (OS) ms/s': (r) => osRate(r, 'browser'),
  'GPU CPU (OS) ms/s': (r) => osRate(r, 'gpu'),
  'all CPU (OS) ms/s': (r) => osRate(r, 'all'),
  // Chrome processes that ended during the scenario, whose CPU after the first reading "all" misses.
  'processes ended': (r) => r.osCpu?.exited,
  // From the trace's task events.
  'page main CPU ms/s': (r) => r.cpu?.pageMain / (r.wallMs / 1000),
  'extension scripts in page ms/s': (r) => r.cpu?.pageExtensionScripts / (r.wallMs / 1000),
  'page process CPU ms/s': (r) => r.cpu?.pageProcess / (r.wallMs / 1000),
  'worker CPU ms/s': (r) => r.cpu?.serviceWorker / (r.wallMs / 1000),
  'offscreen CPU ms/s': (r) => r.cpu?.offscreen / (r.wallMs / 1000),
  // The worker, the offscreen document and the threads that encode its video.
  'extension process CPU ms/s': (r) => r.cpu?.extensionProcess / (r.wallMs / 1000),
  'browser CPU ms/s': (r) => r.cpu?.browser / (r.wallMs / 1000),
  'GPU CPU ms/s': (r) => r.cpu?.gpu / (r.wallMs / 1000),
  'host CPU ms/s': (r) => (r.hostCpuMs ?? NaN) / (r.wallMs / 1000),
  'all CPU ms/s': (r) => r.cpu?.all / (r.wallMs / 1000),
  'page script ms/s': (r) => r.page?.scriptMs / (r.wallMs / 1000),
  'input delay p50 ms': (r) => r.page?.inputDelayP50,
  'handler max ms': (r) => r.page?.processingMax,
  'next frame p75 ms': (r) => r.page?.nextFrameP75,
  'LoAF blocking ms': (r) => r.page?.loafBlockingMs,
  // From just before the recording starts until the scenario: the first snapshot, the scripts going in.
  'start LoAF blocking ms': (r) => r.start?.loafBlockingMs,
  'start long task ms': (r) => r.start?.longTaskMs,
  'page heap MB': (r) => r.memory?.pageHeapMb,
  // The page renderer by allocator (memory-infra), which resident size on macOS does not show reliably.
  'page Blink heap MB': (r) => r.memory?.pageAllocatorsMb?.blinkGc,
  'page PartitionAlloc MB': (r) => r.memory?.pageAllocatorsMb?.partitionAlloc,
  'worker heap MB': (r) => r.memory?.swHeapMb,
  'page RSS MB': (r) => r.memory?.pageRssMb,
  'extension RSS MB': (r) => r.memory?.extensionRssMb,
  'browser RSS MB': (r) => r.memory?.browserRssMb,
  'host RSS MB': (r) => r.memory?.hostRssMb,
  // While the scenario ran; older results only have the whole session's.
  // Over the span the tap's counts cover, inside the scenario's marks.
  'host msgs/s': (r) => (r.window ? r.window.messages / (hostSpanMs(r) / 1000) : null),
  'host KB/s': (r) => (r.window ? r.window.bytes / 1024 / (hostSpanMs(r) / 1000) : null),
  'saved MB': (r) => (r.savedBytes ?? 0) / 1024 / 1024,
  'stop ms': (r) => r.stop?.ms,
  load: (r) => r.load,
};

/** CPU ms per second of process `name` of `r`, as the system counts it. */
function osRate(r, name) {
  const ms = r.osCpu?.[name];
  return Number.isFinite(ms) && r.osCpu.spanMs > 0 ? ms / (r.osCpu.spanMs / 1000) : null;
}

/** The span the host counts of `r` cover, in ms: the tap's save times, or the scenario's for older results. */
function hostSpanMs(r) {
  return r.window?.ms > 0 ? r.window.ms : r.wallMs;
}

function median(values) {
  const sorted = values.filter(Number.isFinite).sort((a, b) => a - b);
  if (sorted.length === 0) return null;
  const mid = sorted.length >> 1;
  return { median: sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2, min: sorted[0], max: sorted.at(-1), n: sorted.length };
}

function format(stat) {
  if (!stat) return '–';
  const digits = Math.abs(stat.median) >= 100 ? 0 : Math.abs(stat.median) >= 10 ? 1 : 2;
  const f = (v) => v.toFixed(digits);
  return stat.n > 1 ? `${f(stat.median)} [${f(stat.min)}–${f(stat.max)}]` : f(stat.median);
}

const [file, ...rest] = process.argv.slice(2);
const columnsArg = rest[0] === '--columns' ? rest[1].split(',') : null;
const all = readFileSync(file, 'utf8')
  .split('\n')
  .filter(Boolean)
  .map((line) => JSON.parse(line));
const results = all.filter((r) => !r.error);
const failures = all.filter((r) => r.error);
const groups = new Map();
for (const r of results) {
  const key = `${r.scenario}|${r.variant}|${r.mode}`;
  if (!groups.has(key)) groups.set(key, []);
  groups.get(key).push(r);
}
const names = columnsArg ?? Object.keys(COLUMNS);
console.log(`| scenario | variant | mode | runs | ${names.join(' | ')} |`);
console.log(`|${' --- |'.repeat(names.length + 4)}`);
for (const [key, runs] of groups) {
  const [scenario, variant, mode] = key.split('|');
  const cells = names.map((name) => format(median(runs.map(COLUMNS[name]))));
  console.log(`| ${scenario} | ${variant} | ${mode} | ${runs.length} | ${cells.join(' | ')} |`);
}
if (failures.length > 0) {
  // Left out of the table above, which a failed run would otherwise thin out unseen.
  console.log(`\n${failures.length} of ${all.length} runs failed:`);
  const counts = new Map();
  for (const r of failures) {
    const key = `${r.scenario} ${r.variant} ${r.mode}: ${r.error}`;
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  for (const [key, count] of counts) console.log(`- ${count} × ${key}`);
}
