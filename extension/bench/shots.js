#!/usr/bin/env node
// Times one step screenshot, stage by stage: the capture Chrome makes
// (Page.captureScreenshot, as src/recorder.js asks for it), then each stage
// of what src/screenshots.js does with it (readScreenshot: decode, scale,
// read the pixels, fingerprint; compare; encode as WebP, or as JPEG for
// comparison), run in a worker as the service worker runs it. A 1440×900
// window at device scale 2, as on a Retina screen.
//
// Each stage is reported twice: as wall time, which a loaded machine
// inflates (a stage waits for a free thread), and as CPU time, what the
// stage cost: the CPU the renderer and GPU processes used while it ran
// (SystemInfo.getProcessInfo before and after; the stages run one at a
// time, on pages that keep still). The capture's CPU time counts the
// browser process too, which does most of it. Read CPU time for what a
// screenshot costs.
//
//   node bench/shots.js [--pages static,json] [--count 15]

import { mkdtempSync, rmSync } from 'node:fs';
import { loadavg, tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { CAPTURE_QUALITY } from '../src/screenshots.js';
import { DEFAULT_CHROME, launch } from './cdp.js';
import { serve } from './server.js';

const args = process.argv.slice(2);
const option = (name, fallback) => (args.includes(name) ? args[args.indexOf(name) + 1] : fallback);
// Pages that keep still by themselves, so their own work does not count as the stages'.
const pages = option('--pages', 'static,json').split(',');
const count = Number(option('--count', '15'));
const chrome = process.env.CHROME ?? DEFAULT_CHROME;

/** Runs in a worker: one stage per message, on the capture it was last given. */
const WORKER = `
import * as screenshots from 'ORIGIN/ext/src/screenshots.js';
let state = {};
const stages = {
  'base64 decode': (base64) => { state = { base64, bytes: screenshots.base64ToBytes(base64) }; },
  'image decode': async () => { state.bitmap = await createImageBitmap(new Blob([state.bytes], { type: 'image/jpeg' })); },
  scale: () => {
    const { width, height } = screenshots.scaledSize(state.bitmap.width, state.bitmap.height) ?? state.bitmap;
    state.canvas = new OffscreenCanvas(width, height);
    state.context = state.canvas.getContext('2d', { willReadFrequently: true });
    state.context.imageSmoothingQuality = 'high';
    state.context.drawImage(state.bitmap, 0, 0, width, height);
    state.bitmap.close();
  },
  'read pixels': () => { state.pixels = state.context.getImageData(0, 0, state.canvas.width, state.canvas.height).data; },
  fingerprint: () => { state.fingerprint = screenshots.fingerprintFromPixels(state.pixels, state.canvas.width, state.canvas.height); },
  compare: () => { state.same = screenshots.looksUnchanged(state.fingerprint, state.fingerprint); },
  'WebP encode': async () => { state.webp = await state.canvas.convertToBlob({ type: 'image/webp', quality: screenshots.SHOT_QUALITY }); },
  'base64 encode': async () => { state.out = screenshots.bytesToBase64(new Uint8Array(await state.webp.arrayBuffer())); },
  'JPEG encode (instead)': async () => { state.jpeg = await state.canvas.convertToBlob({ type: 'image/jpeg', quality: screenshots.SHOT_QUALITY }); },
  size: () => ({ width: state.canvas.width, height: state.canvas.height, capturedKB: state.base64.length * 0.75 / 1024,
    webpKB: state.webp.size / 1024, jpegKB: state.jpeg.size / 1024, fingerprintMB: state.fingerprint.rgb.length / 1048576 }),
};
onmessage = async ({ data: { stage, base64 } }) => {
  const t0 = performance.now();
  const value = await stages[stage](base64);
  postMessage({ wall: performance.now() - t0, value });
};`;

const STAGES = ['base64 decode', 'image decode', 'scale', 'read pixels', 'fingerprint', 'compare', 'WebP encode', 'base64 encode', 'JPEG encode (instead)'];

function median(values) {
  const sorted = values.filter(Number.isFinite).sort((a, b) => a - b);
  return sorted.length === 0 ? NaN : sorted[sorted.length >> 1];
}

/** CPU time, ms, the processes of the `types` have used so far. */
async function cpuMs(cdp, types) {
  const { processInfo } = await cdp.send('SystemInfo.getProcessInfo');
  return processInfo.filter((p) => types.includes(p.type)).reduce((sum, p) => sum + p.cpuTime * 1000, 0);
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
      window.__stage = (stage, base64) => new Promise((resolve) => {
        window.__shots.onmessage = ({ data }) => resolve(data);
        window.__shots.postMessage({ stage, base64 });
      });
      return true;
    })()`);
    const wall = new Map();
    const cpu = new Map();
    const note = (stage, w, c) => {
      if (!wall.has(stage)) wall.set(stage, []), cpu.set(stage, []);
      wall.get(stage).push(w);
      cpu.get(stage).push(c);
    };
    let size;
    for (let run = 0; run < count; run += 1) {
      let before = await cpuMs(cdp, ['browser', 'renderer', 'GPU']);
      const t0 = performance.now();
      // As captureParams() asks for it in the worker, where the capture is encoded again.
      const { data } = await page.send('Page.captureScreenshot', { format: 'jpeg', quality: CAPTURE_QUALITY });
      note('capture (Page.captureScreenshot)', performance.now() - t0, (await cpuMs(cdp, ['browser', 'renderer', 'GPU'])) - before);
      for (const stage of STAGES) {
        before = await cpuMs(cdp, ['renderer', 'GPU']);
        const done = await page.evaluate(`window.__stage(${JSON.stringify(stage)}${stage === 'base64 decode' ? `, ${JSON.stringify(data)}` : ''})`);
        note(stage, done.wall, (await cpuMs(cdp, ['renderer', 'GPU'])) - before);
      }
      size = (await page.evaluate(`window.__stage('size')`)).value;
      await sleep(200);
    }
    console.log(
      `\n${name}: ${size.width}×${size.height} sent, capture ${size.capturedKB.toFixed(0)} KB JPEG, WebP ${size.webpKB.toFixed(0)} KB, ` +
        `JPEG ${size.jpegKB.toFixed(0)} KB, fingerprint ${size.fingerprintMB.toFixed(1)} MB; load ${loadavg()[0].toFixed(0)}; medians of ${count}`,
    );
    console.log(`  ${'stage'.padEnd(34)} ${'wall ms'.padStart(8)} ${'CPU ms'.padStart(8)}`);
    for (const [stage, walls] of wall) {
      console.log(`  ${stage.padEnd(34)} ${median(walls).toFixed(1).padStart(8)} ${median(cpu.get(stage)).toFixed(1).padStart(8)}`);
    }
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
