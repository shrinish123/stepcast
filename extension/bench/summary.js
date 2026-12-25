#!/usr/bin/env node
// Turns bench/run.js results into a Markdown table: the median of each
// measure over the runs of a scenario, variant and mode, with the lowest and
// highest in brackets. CPU is in milliseconds of thread time per second of
// the scenario (between the marks bench/run.js puts in the trace).
//
//   node bench/summary.js <results.jsonl> [--columns a,b,c]

import { readFileSync } from 'node:fs';

const COLUMNS = {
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
  'worker heap MB': (r) => r.memory?.swHeapMb,
  'page RSS MB': (r) => r.memory?.pageRssMb,
  'extension RSS MB': (r) => r.memory?.extensionRssMb,
  'browser RSS MB': (r) => r.memory?.browserRssMb,
  'host RSS MB': (r) => r.memory?.hostRssMb,
  // While the scenario ran; older results only have the whole session's.
  'host msgs/s': (r) => ((r.window ?? r.host) ? (r.window ?? r.host).messages / (r.wallMs / 1000) : null),
  'host KB/s': (r) => ((r.window ?? r.host) ? (r.window ?? r.host).bytes / 1024 / (r.wallMs / 1000) : null),
  'saved MB': (r) => (r.savedBytes ?? 0) / 1024 / 1024,
  'stop ms': (r) => r.stop?.ms,
  load: (r) => r.load,
};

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
const results = readFileSync(file, 'utf8')
  .split('\n')
  .filter(Boolean)
  .map((line) => JSON.parse(line))
  .filter((r) => !r.error);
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
