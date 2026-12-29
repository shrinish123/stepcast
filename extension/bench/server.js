// The benchmark's pages and their API, served on 127.0.0.1 so nothing comes
// from the network: bench/pages/*.html, /api/items (a small JSON answer),
// /api/big?kb=N (a JSON answer of about N KB), /api/token (a JSON answer
// with a secret in it, for the frames page), and the extension's own
// modules under /ext/ for the screenshot benchmark. A second server, the
// peer, serves the same on another port as `localhost`, which Chrome takes
// for another site than 127.0.0.1, so a frame from it runs in a process of
// its own, as a payment form or an embedded login does; /api/peer says
// where it is.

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

/** Starts a server for `name` (127.0.0.1 or localhost) on a free port; resolves to {url, close}. */
function listen(name, peer) {
  let host = '';
  const server = createServer((req, res) => {
    // Only for pages of this server: a page elsewhere cannot reach it through a name that points here.
    if (req.headers.host !== host) {
      res.writeHead(403).end();
      return;
    }
    const url = new URL(req.url, 'http://localhost');
    if (url.pathname === '/api/peer') {
      res.writeHead(200, { 'content-type': 'application/json', 'cache-control': 'no-store' });
      res.end(JSON.stringify({ origin: peer?.url ?? null }));
      return;
    }
    if (url.pathname === '/api/token') {
      const who = (url.searchParams.get('who') ?? 'PAGE').replace(/[^A-Z]/g, '');
      res.writeHead(200, { 'content-type': 'application/json', 'cache-control': 'no-store' });
      res.end(JSON.stringify({ access_token: `SECRET_${who}_RESPBODY_7f3a9c21`, expires_in: 3600 }));
      return;
    }
    // A redirect to a page of this server, as a sign-in hands back to its callback.
    if (url.pathname === '/go') {
      const to = url.searchParams.get('to') ?? '/';
      res.writeHead(302, { location: to.startsWith('/') && !to.startsWith('//') ? to : '/' }).end();
      return;
    }
    // A chain of slow redirects, `n` hops of `d` ms each, then a page.
    if (url.pathname === '/chain') {
      const hop = Number(url.searchParams.get('hop')) || 0;
      const n = Math.min(Number(url.searchParams.get('n')) || 0, 10);
      const d = Math.min(Number(url.searchParams.get('d')) || 0, 5000);
      setTimeout(() => {
        if (hop < n) {
          res.writeHead(302, { location: `/chain?hop=${hop + 1}&n=${n}&d=${d}`, 'cache-control': 'no-store' }).end();
        } else {
          res.writeHead(200, { 'content-type': 'text/html; charset=utf-8', 'cache-control': 'no-store' });
          res.end('<!doctype html><title>Chained</title><h1>Chained</h1>');
        }
      }, d);
      return;
    }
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
      host = `${name}:${port}`;
      resolve({ url: `http://${name}:${port}`, close: () => server.close() });
    });
  });
}

/** Starts the server and its peer (see above) on free ports; resolves to {url, peer, close}. */
export async function serve() {
  const peer = await listen('localhost', null);
  const main = await listen('127.0.0.1', peer);
  return {
    url: main.url,
    peer: peer.url,
    close: () => {
      main.close();
      peer.close();
    },
  };
}
