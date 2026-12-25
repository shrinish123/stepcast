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
  const typeAt = body.subarray(1, 1 + TYPE.length).equals(TYPE) ? 1 : body.lastIndexOf(TYPE);
  const type = typeAt === -1 ? '?' : valueAt(body, typeAt, TYPE);
  count(stats.byType, type, bytes);
  if (type === 'cdp') {
    const methodAt = body.indexOf(METHOD);
    count(stats.byMethod, methodAt === -1 ? '?' : valueAt(body, methodAt, METHOD), bytes);
  }
}

/** Bytes read and not yet counted, as the chunks they came in, and how many. */
let chunks = [];
let buffered = 0;
/** The length of the message being read, once its prefix is in. */
let expected = null;

/** Joins the first `n` buffered bytes into one buffer (n ≤ buffered) and drops them from the chunks. */
function takeBytes(n) {
  const joined = chunks.length === 1 ? chunks[0] : Buffer.concat(chunks, buffered);
  chunks = joined.length > n ? [joined.subarray(n)] : [];
  buffered -= n;
  return joined.subarray(0, n);
}

process.stdin.on('data', (chunk) => {
  // Chrome waits while the host is behind, rather than this process holding everything it sends.
  if (!host.stdin.write(chunk)) {
    process.stdin.pause();
    host.stdin.once('drain', () => process.stdin.resume());
  }
  chunks.push(chunk);
  buffered += chunk.length;
  // Each message is joined once, when all of it is in, however many chunks it came in.
  for (;;) {
    if (expected === null) {
      if (buffered < 4) break;
      expected = takeBytes(4).readUInt32LE(0);
    }
    if (buffered < expected) break;
    counted(takeBytes(expected));
    expected = null;
  }
});

function save() {
  try {
    stats.savedAt = Date.now();
    writeFileSync(statsFile, JSON.stringify(stats, null, 1));
  } catch {
    // The run's folder is gone.
  }
}
const saver = setInterval(() => {
  save();
  // Chrome was killed without closing the pipe (or this tap's input is paused for backpressure):
  // the tap and its host go with it rather than outlive the benchmark.
  if (process.ppid === 1) {
    host.kill('SIGTERM');
    process.exit(0);
  }
}, 250);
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
