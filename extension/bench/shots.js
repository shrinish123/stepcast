#!/usr/bin/env node
// Times one step screenshot, stage by stage: the capture Chrome makes
// (Page.captureScreenshot, as src/recorder.js asks for it), then each stage
// of src/screenshots.js prepareScreenshot (decode, scale, fingerprint,
// encode, base64), run in a worker as the service worker runs it. A
// 1440×900 window at device scale 2, as on a Retina screen.
//
//   node bench/shots.js [--pages static,spa] [--count 15]

import { mkdtempSync, rmSync } from 'node:fs';
import { loadavg, tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { CAPTURE_QUALITY } from '../src/screenshots.js';
import { DEFAULT_CHROME, launch } from './cdp.js';
import { serve } from './server.js';

const args = process.argv.slice(2);
const option = (name, fallback) => (args.includes(name) ? args[args.indexOf(name) + 1] : fallback);
const pages = option('--pages', 'static,spa').split(',');
const count = Number(option('--count', '15'));
const chrome = process.env.CHROME ?? DEFAULT_CHROME;

/** Runs in a worker: prepareScreenshot's stages, timed, for each capture it is sent. */
const WORKER = `
import * as shots from 'ORIGIN/ext/src/screenshots.js';
onmessage = async ({ data: base64 }) => {
  const t = [performance.now()];
  const mark = () => t.push(performance.now());
  const bytes = shots.base64ToBytes(base64); mark();
  const bitmap = await createImageBitmap(new Blob([bytes], { type: 'image/jpeg' })); mark();
  const { width, height } = shots.scaledSize(bitmap.width, bitmap.height) ?? bitmap;
  const canvas = new OffscreenCanvas(width, height);
  const context = canvas.getContext('2d', { willReadFrequently: true });
  context.imageSmoothingQuality = 'high';
  context.drawImage(bitmap, 0, 0, width, height); mark();
  const pixels = context.getImageData(0, 0, width, height).data; mark();
  const fingerprint = shots.fingerprintFromPixels(pixels, width, height); mark();
  const same = shots.looksUnchanged(fingerprint, fingerprint); mark();
  const webp = await canvas.convertToBlob({ type: 'image/webp', quality: shots.SHOT_QUALITY }); mark();
  const out = shots.bytesToBase64(new Uint8Array(await webp.arrayBuffer())); mark();
  const jpeg = await canvas.convertToBlob({ type: 'image/jpeg', quality: shots.SHOT_QUALITY }); mark();
  bitmap.close();
  const stages = ['base64 decode', 'image decode', 'scale', 'getImageData', 'fingerprint', 'compare', 'WebP encode', 'base64 encode', '(JPEG encode instead)'];
  postMessage({
    ms: Object.fromEntries(stages.map((name, i) => [name, t[i + 1] - t[i]])),
    size: { width, height, capturedKB: base64.length * 0.75 / 1024, webpKB: webp.size / 1024, jpegKB: jpeg.size / 1024, fingerprintMB: fingerprint.rgb.length / 1048576, same, sent: out.length },
  });
};`;

function median(values) {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[sorted.length >> 1];
}

const server = await serve();
const profile = mkdtempSync(join(tmpdir(), 'stepcast-shots-'));
const { cdp, child } = await launch({ chrome, profile, args: ['--window-size=1440,900', '--force-device-scale-factor=2'] });
try {
  for (const name of pages) {
    const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
    const page = await cdp.attach(targetId);
    await page.send('Page.enable');
    const loaded = cdp.waitFor((m) => m.sessionId === page.id && m.method === 'Page.loadEventFired');
    await page.send('Page.navigate', { url: `${server.url}/${name}.html` });
    await loaded;
    await sleep(1000);
    await page.evaluate(`(() => {
      const url = URL.createObjectURL(new Blob([${JSON.stringify(WORKER.replace('ORIGIN', server.url))}], { type: 'text/javascript' }));
      window.__shots = new Worker(url, { type: 'module' });
      return true;
    })()`);
    const captures = [];
    const stages = [];
    let size = null;
    for (let i = 0; i < count; i += 1) {
      const t0 = performance.now();
      // As captureParams() asks for it in the worker, where the capture is encoded again.
      const { data } = await page.send('Page.captureScreenshot', { format: 'jpeg', quality: CAPTURE_QUALITY });
      captures.push(performance.now() - t0);
      const result = await page.evaluate(`new Promise((resolve) => {
        window.__shots.onmessage = ({ data }) => resolve(data);
        window.__shots.postMessage(${JSON.stringify(data)});
      })`);
      stages.push(result.ms);
      size = result.size;
      await sleep(200);
    }
    console.log(`\n${name}: ${size.width}×${size.height} sent, capture ${size.capturedKB.toFixed(0)} KB JPEG, WebP ${size.webpKB.toFixed(0)} KB, JPEG ${size.jpegKB.toFixed(0)} KB, fingerprint ${size.fingerprintMB.toFixed(1)} MB; load ${loadavg()[0].toFixed(0)}`);
    console.log(`  capture (Page.captureScreenshot)  ${median(captures).toFixed(1)} ms`);
    for (const stage of Object.keys(stages[0])) console.log(`  ${stage.padEnd(32)} ${median(stages.map((s) => s[stage])).toFixed(1)} ms`);
    await cdp.send('Target.closeTarget', { targetId });
  }
} finally {
  // The profile is removed only once Chrome has let go of it.
  const exited = new Promise((done) => (child.exitCode !== null ? done() : child.once('exit', done)));
  await cdp.send('Browser.close').catch(() => child.kill());
  await Promise.race([exited, sleep(5000).then(() => child.kill('SIGKILL'))]);
  server.close();
  rmSync(profile, { recursive: true, force: true });
}
