// The benchmark's pages and their API, served on 127.0.0.1 so nothing comes
// from the network: bench/pages/*.html, /api/items (a small JSON answer),
// /api/big?kb=N (a JSON answer of about N KB), and the extension's own
// modules under /ext/ for the screenshot benchmark.

import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { extname, join, normalize } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = fileURLToPath(new URL('.', import.meta.url));
const EXTENSION = join(HERE, '..');
const TYPES = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.json': 'application/json' };

/** The same answer each time for the same size, built once; a few sizes are kept. */
const bigBodies = new Map();
const KEPT_BODIES = 8;
function bigBody(kb) {
  if (!bigBodies.has(kb)) {
    if (bigBodies.size >= KEPT_BODIES) bigBodies.delete(bigBodies.keys().next().value);
    const rows = [];
    let size = 0;
    for (let i = 0; size < kb * 1024; i += 1) {
      const row = { id: i, name: `row-${i}`, email: `user${i}@example.com`, score: (i * 7919) % 1000, tags: ['alpha', 'beta', 'gamma'], note: 'x'.repeat(64) };
      size += JSON.stringify(row).length + 1;
      rows.push(row);
    }
    bigBodies.set(kb, JSON.stringify({ rows }));
  }
  return bigBodies.get(kb);
}

function items(n, i) {
  return JSON.stringify({ i, items: Array.from({ length: n }, (_, k) => ({ id: k, name: `item-${i}-${k}`, price: k * 3, inStock: k % 3 !== 0 })) });
}

async function file(res, path) {
  try {
    const body = await readFile(path);
    res.writeHead(200, { 'content-type': TYPES[extname(path)] ?? 'application/octet-stream', 'cache-control': 'no-store' });
    res.end(body);
  } catch {
    res.writeHead(404).end();
  }
}

/** What /ext/ serves of the extension: its modules, not node_modules, tests or the benchmark. */
const EXTENSION_FOLDERS = ['src/', 'vendor/'];

/** Starts the server on a free port; resolves to {url, close}. */
export function serve() {
  let host = '';
  const server = createServer((req, res) => {
    // Only for pages of this server: a page elsewhere cannot reach it through a name that points here.
    if (req.headers.host !== host) {
      res.writeHead(403).end();
      return;
    }
    const url = new URL(req.url, 'http://localhost');
    if (url.pathname === '/api/items') {
      res.writeHead(200, { 'content-type': 'application/json', 'cache-control': 'no-store' });
      res.end(items(Number(url.searchParams.get('n')) || 20, url.searchParams.get('i') ?? '0'));
      return;
    }
    if (url.pathname === '/api/big') {
      const kb = Math.min(Number(url.searchParams.get('kb')) || 100, 16 * 1024);
      res.writeHead(200, { 'content-type': 'application/json', 'cache-control': 'no-store' });
      res.end(bigBody(kb));
      return;
    }
    const inside = (root, rel) => {
      const path = normalize(join(root, rel));
      return path.startsWith(root) ? path : null;
    };
    const extensionPath = url.pathname.slice('/ext/'.length);
    const path = url.pathname.startsWith('/ext/')
      ? EXTENSION_FOLDERS.some((folder) => extensionPath.startsWith(folder))
        ? inside(EXTENSION, extensionPath)
        : null
      : inside(join(HERE, 'pages'), url.pathname === '/' ? 'static.html' : url.pathname.slice(1));
    if (!path) res.writeHead(403).end();
    else file(res, path);
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      host = `127.0.0.1:${port}`;
      resolve({ url: `http://127.0.0.1:${port}`, close: () => server.close() });
    });
  });
}
