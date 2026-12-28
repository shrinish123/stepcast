// What the benchmark does in each page: a fixed script of clicks, typing,
// mouse moves and scrolls, one action a second, the same in every run.
// The pages (bench/pages/) also change by themselves.

import { setTimeout as sleep } from 'node:timers/promises';

/** The centre of the first element matching `selector`, in CSS pixels, or null. */
async function centre(page, selector) {
  return page.evaluate(`(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return null;
    el.scrollIntoView({ block: 'center', behavior: 'instant' });
    const box = el.getBoundingClientRect();
    return { x: box.left + box.width / 2, y: box.top + box.height / 2 };
  })()`);
}

/** Where the mouse is in each page, which starts at (100, 100). */
const mice = new WeakMap();

/** Moves the mouse to (x, y) in `steps` moves, as a hand does. */
async function moveTo(page, x, y, steps = 8) {
  const mouse = mice.get(page) ?? { x: 100, y: 100 };
  for (let i = 1; i <= steps; i += 1) {
    const at = { x: mouse.x + ((x - mouse.x) * i) / steps, y: mouse.y + ((y - mouse.y) * i) / steps };
    await page.send('Input.dispatchMouseEvent', { type: 'mouseMoved', ...at });
    await sleep(16);
  }
  mice.set(page, { x, y });
}

async function click(page, selector) {
  const at = await centre(page, selector);
  if (!at) return;
  await moveTo(page, at.x, at.y);
  await page.send('Input.dispatchMouseEvent', { type: 'mousePressed', ...at, button: 'left', clickCount: 1 });
  await page.send('Input.dispatchMouseEvent', { type: 'mouseReleased', ...at, button: 'left', clickCount: 1 });
}

async function type(page, selector, text) {
  await click(page, selector);
  for (const char of text) {
    await page.send('Input.dispatchKeyEvent', { type: 'keyDown', text: char, key: char, unmodifiedText: char });
    await page.send('Input.dispatchKeyEvent', { type: 'keyUp', key: char });
    await sleep(30);
  }
}

async function clear(page, selector) {
  await page.evaluate(`(() => { const el = document.querySelector(${JSON.stringify(selector)}); if (el) { el.value = ''; el.dispatchEvent(new Event('input', { bubbles: true })); } })()`);
}

async function scroll(page, deltaY) {
  await page.send('Input.dispatchMouseEvent', { type: 'mouseWheel', x: 700, y: 450, deltaX: 0, deltaY });
}

/** Runs `actions` in turn, one a second, for `ms`. */
async function loop(page, ms, actions) {
  const until = Date.now() + ms;
  for (let i = 0; Date.now() < until; i += 1) {
    const started = Date.now();
    await actions[i % actions.length](page);
    const left = Math.min(1000 - (Date.now() - started), until - Date.now());
    if (left > 0) await sleep(left);
  }
}

export const SCENARIOS = {
  static: {
    drive: (page, ms) =>
      loop(page, ms, [
        (p) => click(p, '#toggle'),
        (p) => click(p, '#like-3'),
        (p) => type(p, '#q', 'hello'),
        (p) => click(p, '#go'),
        (p) => scroll(p, 900),
        (p) => click(p, '#like-12'),
        (p) => scroll(p, -900),
        (p) => clear(p, '#q'),
      ]),
  },
  spa: {
    drive: (page, ms) =>
      loop(page, ms, [
        (p) => click(p, '#route-grid'),
        (p) => click(p, '#open-modal'),
        (p) => click(p, '#open-modal'),
        (p) => type(p, '#filter', 'Row 3'),
        (p) => clear(p, '#filter'),
        (p) => click(p, '#route-list'),
        (p) => scroll(p, 800),
        (p) => scroll(p, -800),
      ]),
  },
  console: {
    drive: (page, ms) =>
      loop(page, ms, [
        (p) => click(p, '#burst'),
        (p) => type(p, '#note', 'note'),
        (p) => clear(p, '#note'),
        (p) => moveTo(p, 600, 400),
      ]),
  },
  frames: {
    drive: (page, ms) =>
      loop(page, ms, [
        (p) => click(p, '#poke'),
        (p) => type(p, '#note', 'note'),
        (p) => clear(p, '#note'),
        (p) => moveTo(p, 500, 300),
      ]),
  },
  json: {
    drive: (page, ms) =>
      loop(page, ms, [
        (p) => click(p, '#load'),
        (p) => type(p, '#search', 'row'),
        (p) => clear(p, '#search'),
        (p) => moveTo(p, 500, 300),
      ]),
  },
};
