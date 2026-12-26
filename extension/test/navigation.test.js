// src/navigation.js: which page changes content/steps.js reports are steps
// of their own, and what each did.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { NAVIGATIONS } from '../src/messages.js';
import { CAUSE_MS, NAVIGATIONS as TRACKER_NAVIGATIONS, Navigations, RECENT_MS } from '../src/navigation.js';

const START = 1_000_000;

/** A document that arrived at `t`. */
const arrived = (t, url, how = 'navigate', key = `k${t}`) => ({ t, url, how, document: true, key });
/** A change of the address within the document at `t`. */
const changed = (t, url, how, { key = `k${t}`, index, from } = {}) => ({ t, url, how, document: false, key, index, from });

/** A tracker that has seen the page recording began on, at key `k0`. */
function tracker() {
  const navigations = new Navigations(START);
  assert.equal(navigations.page(arrived(START - 5000, 'https://app.test/', 'navigate', 'k0'), null), null);
  return navigations;
}

test('the host knows every navigation the tracker makes', () => {
  assert.deepEqual(TRACKER_NAVIGATIONS, NAVIGATIONS);
});

test('a typed address, a reload and a page the app opened by itself are steps', () => {
  const nav = tracker();
  assert.deepEqual(nav.page(arrived(START + 100, 'https://app.test/projects/123'), null), {
    t: START + 100,
    kind: 'navigate',
    page: { url: 'https://app.test/projects/123', navigation: 'open' },
  });
  assert.deepEqual(nav.page(arrived(START + 9000, 'https://app.test/projects/123', 'reload', `k${START + 100}`), null).page, {
    url: 'https://app.test/projects/123',
    navigation: 'reload',
  });
  assert.equal(nav.page(changed(START + 20000, 'https://app.test/runs', 'push'), null).page.navigation, 'open');
});

test('the page recording began on, and a document reported again at its next arming, are not steps', () => {
  const nav = tracker();
  const page = arrived(START + 100, 'https://app.test/next');
  assert.ok(nav.page(page, null));
  assert.equal(nav.page({ ...page }, null), null);
});

test('a page change a click caused is that click’s, while its screenshot waits or just after it', () => {
  const nav = tracker();
  const click = { t: START + 1000, kind: 'click' };
  nav.userStep(click);
  // An app that fetched the next page's data first.
  assert.equal(nav.page(changed(START + 1000 + CAUSE_MS - 1, 'https://app.test/a', 'push'), click), null);
  // A link: the new document's navigation began at once.
  assert.equal(nav.page(arrived(START + 1010, 'https://app.test/b'), null), null);
  // Long after the click, with its screenshot taken.
  assert.ok(nav.page(changed(START + 1000 + RECENT_MS + 1, 'https://app.test/c', 'push'), null));
  // Still waiting, but too long after it.
  assert.ok(nav.page(changed(START + 1000 + CAUSE_MS + 1, 'https://app.test/d', 'push'), click));
});

test('an in-app back button is its click; the browser’s back button is a step', () => {
  const nav = tracker();
  assert.ok(nav.page(changed(START + 100, 'https://app.test/a', 'push', { key: 'ka', index: 1, from: 0 }), null));
  const click = { t: START + 5000, kind: 'click' };
  nav.userStep(click);
  assert.equal(nav.page(changed(START + 5005, 'https://app.test/', 'traverse', { key: 'k0', index: 0, from: 1 }), click), null);
  assert.deepEqual(nav.page(changed(START + 9000, 'https://app.test/a', 'traverse', { key: 'ka', index: 1, from: 0 }), null).page, {
    url: 'https://app.test/a',
    navigation: 'forward',
  });
});

test('replaceState is no step, and a redirect while a page-change step waits is that step, which takes its address', () => {
  const nav = tracker();
  assert.equal(nav.page(changed(START + 100, 'https://app.test/?filter=open', 'replace', { key: 'k0' }), null), null);
  const step = nav.page(arrived(START + 2000, 'https://app.test/'), null);
  const waiting = { ...step, at: 0 };
  // The router sends `/` on to `/dashboard`, then a script to `/home`.
  assert.equal(nav.page(changed(START + 2300, 'https://app.test/dashboard', 'replace', { key: `k${START + 2000}` }), waiting), null);
  assert.equal(waiting.page.url, 'https://app.test/dashboard');
  assert.equal(nav.page(arrived(START + 2600, 'https://app.test/home'), waiting), null);
  assert.deepEqual(step.page, { url: 'https://app.test/home', navigation: 'open' });
  // Back while it waits is a step of its own.
  assert.equal(nav.page(arrived(START + 2900, 'https://app.test/', 'back_forward', `k${START + 2000}`), waiting).page.navigation, 'back');
});

test('back and forward across documents are told apart by the keys of the history entries', () => {
  const nav = tracker();
  nav.page(arrived(START + 100, 'https://app.test/a', 'navigate', 'ka'), null);
  nav.page(arrived(START + 5000, 'https://app.test/b', 'navigate', 'kb'), null);
  const back = (t, url, key) => nav.page(arrived(t, url, 'back_forward', key), null).page.navigation;
  assert.equal(back(START + 10000, 'https://app.test/a', 'ka'), 'back');
  assert.equal(back(START + 15000, 'https://app.test/', 'k0'), 'back');
  assert.equal(back(START + 20000, 'https://app.test/a', 'ka'), 'forward');
  assert.equal(back(START + 25000, 'https://app.test/b', 'kb'), 'forward');
  // A page from before the recording was behind the first one seen.
  assert.equal(back(START + 30000, 'https://app.test/old', 'kz'), 'back');
});

test('a new page after going back drops the pages that were ahead', () => {
  const nav = tracker();
  nav.page(changed(START + 100, 'https://app.test/a', 'push', { key: 'ka', index: 1, from: 0 }), null);
  nav.page(changed(START + 5000, 'https://app.test/', 'traverse', { key: 'k0', index: 0, from: 1 }), null);
  nav.page(changed(START + 9000, 'https://app.test/c', 'push', { key: 'kc', index: 1, from: 0 }), null);
  assert.deepEqual(nav.history.keys, ['k0', 'kc']);
  assert.equal(nav.page(arrived(START + 15000, 'https://app.test/', 'back_forward', 'k0'), null).page.navigation, 'back');
});

test('a report that is not one is ignored', () => {
  const nav = tracker();
  for (const report of [null, {}, { t: START + 1, url: 'x', how: 'teleport' }, { t: 'soon', url: 'x', how: 'push' }, { t: START + 1, how: 'push' }]) {
    assert.equal(nav.page(report, null), null);
  }
});
