#!/usr/bin/env node
// The functions that took the most time in a .cpuprofile that bench/run.js
// --profile saved, by self time and by total time, for the extension's own
// scripts (or every script with --all).
//
//   node bench/profile-summary.js <page.cpuprofile> [--all] [--top 25]

import { readFileSync } from 'node:fs';

const args = process.argv.slice(2);
const file = args[0];
const all = args.includes('--all');
const top = Number(args[args.indexOf('--top') + 1]) || 25;
const profile = JSON.parse(readFileSync(file, 'utf8'));

const nodes = new Map(profile.nodes.map((node) => [node.id, node]));
const parent = new Map();
for (const node of profile.nodes) for (const child of node.children ?? []) parent.set(child, node.id);
const selfUs = new Map();
for (let i = 0; i < profile.samples.length; i += 1) {
  const id = profile.samples[i];
  selfUs.set(id, (selfUs.get(id) ?? 0) + (profile.timeDeltas[i + 1] ?? profile.timeDeltas[i] ?? 0));
}
const label = (node) => {
  const { functionName, url, lineNumber } = node.callFrame;
  return `${functionName || '(anonymous)'} ${url.replace(/^.*\//, '')}:${lineNumber + 1}`;
};
const ours = (node) => all || /^chrome-extension:/.test(node.callFrame.url);
const self = new Map();
const total = new Map();
let sampled = 0;
let extensionSelf = 0;
for (const [id, us] of selfUs) {
  const node = nodes.get(id);
  if (node.callFrame.functionName === '(idle)') continue;
  sampled += us;
  // A builtin (JSON.stringify, a DOM call) is charged to the script that called it.
  let owner = node;
  while (owner && !owner.callFrame.url && parent.has(owner.id)) owner = nodes.get(parent.get(owner.id));
  if (owner && ours(owner)) {
    const key = node.callFrame.url ? label(node) : `${label(node)} ← ${label(owner)}`;
    self.set(key, (self.get(key) ?? 0) + us);
    if (/^chrome-extension:/.test(owner.callFrame.url)) extensionSelf += us;
  }
  const seen = new Set();
  for (let at = node; at; at = parent.has(at.id) ? nodes.get(parent.get(at.id)) : null) {
    if (!at.callFrame.url || !ours(at)) continue;
    const key = label(at);
    if (seen.has(key)) continue;
    seen.add(key);
    total.set(key, (total.get(key) ?? 0) + us);
  }
}
const ms = (us) => (us / 1000).toFixed(1).padStart(8);
console.log(`busy ${ms(sampled)} ms, of it in the extension's scripts ${ms(extensionSelf)} ms`);
console.log('\nself time');
for (const [key, us] of [...self].sort((a, b) => b[1] - a[1]).slice(0, top)) console.log(`${ms(us)} ms  ${key}`);
console.log('\ntotal time');
for (const [key, us] of [...total].sort((a, b) => b[1] - a[1]).slice(0, top)) console.log(`${ms(us)} ms  ${key}`);
