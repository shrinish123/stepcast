// Fixture for the replay-styles test: the page on one origin (PAGE_PORT, as
// 127.0.0.1), its CSS, font and images on another (ASSET_PORT, as localhost),
// served with no CORS headers, so the page cannot read its CDN sheet's rules.
import { createServer } from 'node:http';
import { existsSync, readFileSync } from 'node:fs';
import { deflateSync } from 'node:zlib';

const PAGE_PORT = Number(process.env.PAGE_PORT ?? 8601);
const ASSET_PORT = Number(process.env.ASSET_PORT ?? 8602);
const FONT =
  process.env.FONT ??
  ['/System/Library/Fonts/Supplemental/Arial Bold.ttf', '/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf'].find((path) => existsSync(path));
const CDN = `http://localhost:${ASSET_PORT}`;
const PAGE = readFileSync(new URL('./page.html', import.meta.url), 'utf8').replaceAll('{{CDN}}', CDN);

function crc32(buf) {
  let c, crc = 0xffffffff;
  for (let n = 0; n < buf.length; n++) {
    c = (crc ^ buf[n]) & 0xff;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    crc = (crc >>> 8) ^ c;
  }
  return (crc ^ 0xffffffff) >>> 0;
}
function png(w, h, pixel) {
  const raw = Buffer.alloc((w * 3 + 1) * h);
  for (let y = 0; y < h; y++) {
    raw[y * (w * 3 + 1)] = 0;
    for (let x = 0; x < w; x++) {
      const [r, g, b] = pixel(x, y);
      const i = y * (w * 3 + 1) + 1 + x * 3;
      raw[i] = r; raw[i + 1] = g; raw[i + 2] = b;
    }
  }
  const chunk = (type, data) => {
    const len = Buffer.alloc(4); len.writeUInt32BE(data.length);
    const td = Buffer.concat([Buffer.from(type), data]);
    const crc = Buffer.alloc(4); crc.writeUInt32BE(crc32(td));
    return Buffer.concat([len, td, crc]);
  };
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0); ihdr.writeUInt32BE(h, 4); ihdr[8] = 8; ihdr[9] = 2;
  return Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]), chunk('IHDR', ihdr), chunk('IDAT', deflateSync(raw)), chunk('IEND', Buffer.alloc(0))]);
}
const PHOTO = png(240, 140, (x, y) => [Math.round((x / 240) * 255), Math.round((y / 140) * 255), 140]);
const TILE = png(24, 24, (x, y) => ((x >> 3) + (y >> 3)) % 2 ? [250, 200, 40] : [30, 30, 30]);

const CSS = `
@font-face{font-family:FixtureFont;src:url(fonts/fixture.ttf) format("truetype");font-weight:700}
body{margin:0;background:#f4f1ea;color:#222;font:16px/1.4 sans-serif}
.hero{background:#1b4fd8;color:#fff;padding:24px 32px;font:700 30px/1.2 FixtureFont,serif;letter-spacing:1px}
.grid{display:grid;grid-template-columns:repeat(3,1fr);gap:14px;padding:16px 32px}
.card{border:3px solid #333;border-radius:10px;padding:16px;background:#ffe9a8;box-shadow:4px 4px 0 #333}
.card:nth-child(2){background:#c7f0d8}
.token-bg{height:70px;margin:0 32px;border:2px dashed #555;background:url(img/tile.png?token=abcdef0123456789SECRETTOKEN) repeat}
.note::after{content:" api_key=SECRETCONTENT1 shown by CSS"}
.photo{display:block;margin:12px 32px;border:4px solid #1b4fd8}
@media (min-width:600px){.wide-only{display:block;background:#fde2e4;padding:8px 32px}}
`;

createServer((req, res) => {
  const path = new URL(req.url, 'http://x').pathname;
  if (path === '/' || path === '/index.html') {
    res.writeHead(200, { 'content-type': 'text/html; charset=utf-8', 'cache-control': 'no-store' });
    res.end(PAGE);
  } else {
    res.writeHead(404);
    res.end();
  }
}).listen(PAGE_PORT, '127.0.0.1');

createServer((req, res) => {
  const path = new URL(req.url, 'http://x').pathname;
  // No access-control headers on anything.
  // The stylesheet is never cached, so a second request for it shows in the log.
  const send = (type, body) => {
    res.writeHead(200, { 'content-type': type, 'cache-control': path.endsWith('.css') ? 'no-store' : 'max-age=600' });
    res.end(body);
  };
  console.log('asset', req.method, req.url, req.headers.cookie ? 'COOKIE' : '', req.headers.referer ?? '');
  if (path === '/cdn.css') send('text/css', CSS);
  else if (path === '/fonts/fixture.ttf') send('font/ttf', readFileSync(FONT));
  else if (path === '/img/photo.png') send('image/png', PHOTO);
  else if (path === '/img/tile.png') send('image/png', TILE);
  else {
    res.writeHead(404);
    res.end();
  }
}).listen(ASSET_PORT, 'localhost');
console.log(`page http://127.0.0.1:${PAGE_PORT}/ assets ${CDN}`);
