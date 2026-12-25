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

/** The same answer each time for the same size, built once. */
const bigBodies = new Map();
function bigBody(kb) {
  if (!bigBodies.has(kb)) {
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

/** Starts the server on a free port; resolves to {url, close}. */
export function serve() {
  const server = createServer((req, res) => {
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
    const path = url.pathname.startsWith('/ext/')
      ? inside(EXTENSION, url.pathname.slice('/ext/'.length))
      : inside(join(HERE, 'pages'), url.pathname === '/' ? 'static.html' : url.pathname.slice(1));
    if (!path) res.writeHead(403).end();
    else file(res, path);
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      resolve({ url: `http://127.0.0.1:${port}`, close: () => server.close() });
    });
  });
}
