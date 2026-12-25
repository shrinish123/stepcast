// Stands between Chrome and the stepcast native host during a benchmark:
// passes every byte through, and counts the messages the extension sends
// (by type, and by DevTools Protocol method for `cdp`) and their bytes.
// Chrome starts it through the wrapper bench/run.js writes, which names the
// real host and the file the counts go to.
//
// Usage: node host-tap.js <stepcast binary> <stats file> [the host's own arguments]

import { spawn } from 'node:child_process';
import { writeFileSync } from 'node:fs';

const [real, statsFile, ...hostArgs] = process.argv.slice(2);
const host = spawn(real, hostArgs, { stdio: ['pipe', 'inherit', 'inherit'] });

const stats = { hostPid: host.pid, messages: 0, bytes: 0, maxBytes: 0, byType: {}, byMethod: {}, first: null, last: null };
const TYPE = Buffer.from('"type":"');
const METHOD = Buffer.from('"method":"');

/** The string value that follows `key` at `at` in `body`. */
function valueAt(body, at, key) {
  const start = at + key.length;
  const end = body.indexOf(34, start); // the closing quote
  return end === -1 ? '?' : body.toString('utf8', start, Math.min(end, start + 80));
}

function count(table, key, bytes) {
  const entry = (table[key] ??= { messages: 0, bytes: 0, maxBytes: 0 });
  entry.messages += 1;
  entry.bytes += bytes;
  entry.maxBytes = Math.max(entry.maxBytes, bytes);
}

function counted(body) {
  const bytes = body.length + 4;
  const now = Date.now();
  stats.first ??= now;
  stats.last = now;
  stats.messages += 1;
  stats.bytes += bytes;
  stats.maxBytes = Math.max(stats.maxBytes, bytes);
  // The extension's messages start with their type (messages.js builds
  // them so, and Chrome keeps the order); a message that does not is
  // looked into from the end, where sorted keys would put it.
  const typeAt = body.indexOf(TYPE) === 1 ? 1 : body.lastIndexOf(TYPE);
  const type = typeAt === -1 ? '?' : valueAt(body, typeAt, TYPE);
  count(stats.byType, type, bytes);
  if (type === 'cdp') {
    const methodAt = body.indexOf(METHOD);
    count(stats.byMethod, methodAt === -1 ? '?' : valueAt(body, methodAt, METHOD), bytes);
  }
}

let pending = Buffer.alloc(0);
process.stdin.on('data', (chunk) => {
  host.stdin.write(chunk);
  pending = pending.length === 0 ? chunk : Buffer.concat([pending, chunk]);
  while (pending.length >= 4) {
    const length = pending.readUInt32LE(0);
    if (pending.length < 4 + length) break;
    counted(pending.subarray(4, 4 + length));
    pending = pending.subarray(4 + length);
  }
});

function save() {
  try {
    writeFileSync(statsFile, JSON.stringify(stats, null, 1));
  } catch {
    // The run's folder is gone.
  }
}
const saver = setInterval(save, 1000);
process.stdin.on('end', () => {
  save();
  host.stdin.end();
});
host.on('exit', (code) => {
  clearInterval(saver);
  save();
  process.exit(code ?? 0);
});
process.on('SIGTERM', () => {
  save();
  host.kill('SIGTERM');
});
