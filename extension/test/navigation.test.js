// src/navigation.js: which page changes content/steps.js reports are steps
// of their own, and what each did.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { NAVIGATIONS, NAVIGATION_SOURCES } from '../src/messages.js';
import { CAUSE_MS, HASH_QUIET_MS, MAX_COMMITS, MAX_HISTORY, NAVIGATIONS as TRACKER_NAVIGATIONS, Navigations, RECENT_MS,
  FOLD_MS, SUBMIT_LOAD_MS, REDIRECT_MS, SOURCES, navigationSource } from '../src/navigation.js';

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

test('the host knows every source the tracker gives', () => {
  assert.deepEqual(SOURCES, NAVIGATION_SOURCES);
});

/** A top-frame commit, as chrome.webNavigation.onCommitted reports it. */
const commit = (timeStamp, url, transitionType, transitionQualifiers = []) => ({ frameId: 0, timeStamp, url, transitionType, transitionQualifiers });

test('a commit\'s transition says how the tab got to the page', () => {
  assert.equal(navigationSource('typed'), 'typed');
  assert.equal(navigationSource('generated', ['from_address_bar']), 'typed');
  assert.equal(navigationSource('link', ['from_address_bar']), 'typed');
  assert.equal(navigationSource('keyword'), 'typed');
  assert.equal(navigationSource('link'), 'link');
  assert.equal(navigationSource('form_submit'), 'form');
  // A form posted, then sent on by the server, is still the form's.
  assert.equal(navigationSource('form_submit', ['server_redirect']), 'form');
  assert.equal(navigationSource('auto_bookmark'), 'bookmark');
  assert.equal(navigationSource('link', ['client_redirect']), 'redirect');
  assert.equal(navigationSource('reload'), 'reload');
  assert.equal(navigationSource('reload', ['client_redirect']), 'reload');
  assert.equal(navigationSource('link', ['forward_back']), 'back-forward');
  assert.equal(navigationSource('typed', ['forward_back', 'from_address_bar']), 'back-forward');
  for (const nothing of ['start_page', 'auto_toplevel', 'auto_subframe', 'manual_subframe', undefined, 3]) {
    assert.equal(navigationSource(nothing), null, String(nothing));
  }
  assert.equal(navigationSource('link', 'client_redirect'), 'link', 'qualifiers that are not a list say nothing');
});

test('a new page says how it came, from the commit of its address after its navigation began', () => {
  const nav = tracker();
  nav.committed(commit(START + 150, 'https://app.test/search?q=1', 'typed', ['from_address_bar']));
  assert.deepEqual(nav.page(arrived(START + 100, 'https://app.test/search?q=1'), null), {
    t: START + 100,
    kind: 'navigate',
    page: { url: 'https://app.test/search?q=1', navigation: 'open', source: 'typed' },
  });
  // An older commit of the same address is another visit's.
  const again = nav.page(arrived(START + 10000, 'https://app.test/search?q=1'), null);
  assert.equal(again.page.source, undefined);
  assert.equal(nav.sourceFor(again), null);
  // Changes within a document have no commit.
  nav.committed(commit(START + 20050, 'https://app.test/runs', 'link'));
  const pushed = nav.page(changed(START + 20000, 'https://app.test/runs', 'push'), null);
  assert.equal(pushed.page.source, undefined);
  assert.equal(nav.sourceFor(pushed), null);
});

test('a commit that comes after its page\'s report is found when the step is sent, by the address it began at', () => {
  const nav = tracker();
  const step = nav.page(arrived(START + 100, 'https://app.test/'), null);
  assert.equal(nav.sourceFor(step), null);
  nav.committed(commit(START + 140, 'https://app.test/', 'auto_bookmark'));
  // The app sends `/` on to `/dashboard` while the step waits: the step takes its address, and keeps how it came.
  assert.equal(nav.page(arrived(START + 400, 'https://app.test/dashboard', 'replace'), step), null);
  nav.committed(commit(START + 420, 'https://app.test/dashboard', 'link', ['client_redirect']));
  assert.equal(step.page.url, 'https://app.test/dashboard');
  assert.equal(nav.sourceFor(step), 'bookmark');
  // A redirect with no step before it says so.
  nav.committed(commit(START + 30050, 'https://app.test/login', 'link', ['client_redirect']));
  const alone = nav.page(arrived(START + 30000, 'https://app.test/login'), null);
  assert.equal(nav.sourceFor(alone), 'redirect');
});

test('a page typed, bookmarked, or reloaded or gone back to a while after a click is no result of it', () => {
  for (const [type, qualifiers, how, at] of [
    ['typed', [], 'navigate', 200],
    ['auto_bookmark', [], 'navigate', 200],
    ['reload', [], 'reload', RECENT_MS + 200],
    ['link', ['forward_back'], 'back_forward', RECENT_MS + 200],
  ]) {
    const nav = tracker();
    const click = { t: START + 1000, kind: 'click' };
    nav.userStep(click);
    nav.committed(commit(START + 1000 + at + 10, 'https://app.test/next', type, qualifiers));
    const step = nav.page(arrived(START + 1000 + at, 'https://app.test/next', how), click);
    assert.ok(step, type);
  }
  // A click whose script goes back or reloads (history.back(), location.reload()) makes one step, the click.
  for (const [type, qualifiers, how] of [['reload', [], 'reload'], ['link', ['forward_back'], 'back_forward']]) {
    const nav = tracker();
    const click = { t: START + 1000, kind: 'click' };
    nav.userStep(click);
    nav.committed(commit(START + 1210, 'https://app.test/next', type, qualifiers));
    assert.equal(nav.page(arrived(START + 1200, 'https://app.test/next', how), click), null, type);
  }
  // A link the click followed, or a form it posted, stays the click's.
  for (const type of ['link', 'form_submit']) {
    const nav = tracker();
    const click = { t: START + 1000, kind: 'click' };
    nav.userStep(click);
    nav.committed(commit(START + 1210, 'https://app.test/next', type));
    assert.equal(nav.page(arrived(START + 1200, 'https://app.test/next'), click), null, type);
  }
});

test('commits kept are the latest few, whatever the session\'s length', () => {
  const nav = tracker();
  for (let i = 0; i < MAX_COMMITS * 3; i += 1) nav.committed(commit(START + i, `https://app.test/${i}`, 'link'));
  assert.equal(nav.commits.length, MAX_COMMITS);
  assert.equal(nav.commits.at(-1).url, `https://app.test/${MAX_COMMITS * 3 - 1}`);
  // A commit without a time or an address is not one.
  nav.committed({ url: 'https://app.test/x' });
  nav.committed({ timeStamp: START, url: null });
  nav.committed();
  assert.equal(nav.commits.length, MAX_COMMITS);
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
    source: 'reload',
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
  // A slow single-page app: a while after the click, still the click's.
  assert.equal(nav.page(changed(START + 1000 + RECENT_MS + 1, 'https://app.test/c', 'push'), null), null);
  assert.equal(nav.page(changed(START + 1000 + CAUSE_MS + 1, 'https://app.test/d', 'push'), click), null);
  assert.equal(nav.page(changed(START + 1000 + FOLD_MS - 1, 'https://app.test/d2', 'push'), null), null);
  // A new page loaded long after it, with no step (an address typed): a step.
  assert.ok(nav.page(arrived(START + 30000, 'https://app.test/e'), null));
});

test('a page change long after a click is a step of its own (a session that expired, a timer)', () => {
  const nav = tracker();
  nav.userStep({ t: START + 1000, kind: 'click' });
  assert.ok(nav.page(changed(START + 1000 + 8000, 'https://app.test/login?session=expired', 'push'), null));
});

test('a new page ends the last click\'s reach: what that page does by itself later is its own', () => {
  const nav = tracker();
  nav.userStep({ t: START + 1000, kind: 'click' });
  // The link's page loads, its navigation begun at once: the click's.
  assert.equal(nav.page(arrived(START + 1050, 'https://app.test/next'), null), null);
  // That page's own push, seconds later and still within the click's reach: its own.
  assert.ok(nav.page(changed(START + 1050 + RECENT_MS + 500, 'https://app.test/next?auto=1', 'push'), null));
});

test('a route change from a keyboard shortcut, with no click near it, is a step', () => {
  const nav = tracker();
  nav.userStep({ t: START + 1000, kind: 'click' });
  // Escape pressed well after the last click: no step of the person's caused it.
  assert.ok(nav.page(changed(START + 1000 + FOLD_MS + 1, 'https://app.test/fold?shortcut=1', 'push'), null));
});

test('the page a submitted form loads within a few seconds is that submit', () => {
  const nav = tracker();
  nav.userStep({ t: START + 1000, kind: 'submit' });
  assert.equal(nav.page(arrived(START + 1000 + 1200, 'https://app.test/done'), null), null);
  const late = tracker();
  late.userStep({ t: START + 1000, kind: 'submit' });
  assert.ok(late.page(arrived(START + 1000 + SUBMIT_LOAD_MS + 1, 'https://app.test/done'), null));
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

test('a change the page made while typing was not reported yet is the typing’s', () => {
  const nav = tracker();
  assert.equal(nav.page({ ...changed(START + 100, 'https://app.test/search?q=s', 'push'), typing: true }, null), null);
  // Typing does not hide back, nor a new document.
  assert.equal(nav.page({ ...changed(START + 5000, 'https://app.test/', 'traverse', { key: 'k0', index: 0, from: 1 }), typing: true }, null).page.navigation, 'back');
});

test('two pages opened one after the other are two steps, even while the first one waits', () => {
  const nav = tracker();
  const first = nav.page(arrived(START + 1000, 'https://app.test/poll'), null);
  const waiting = { ...first, at: 0 };
  const second = nav.page(arrived(START + 1000 + REDIRECT_MS + 500, 'https://app.test/next'), waiting);
  assert.equal(first.page.url, 'https://app.test/poll');
  assert.deepEqual(second.page, { url: 'https://app.test/next', navigation: 'open' });
});

test('a page a script put in place of a waiting one is its redirect, whenever it came; alone it is a step', () => {
  const nav = tracker();
  const first = nav.page(arrived(START + 1000, 'https://app.test/r3'), null);
  const waiting = { ...first, at: 0 };
  assert.equal(nav.page(arrived(START + 4000, 'https://app.test/landing', 'replace'), waiting), null);
  assert.equal(first.page.url, 'https://app.test/landing');
  assert.deepEqual(nav.page(arrived(START + 20000, 'https://app.test/login', 'replace'), null).page, {
    url: 'https://app.test/login',
    navigation: 'open',
  });
});

test('a #hash that keeps changing is one step until it rests', () => {
  const nav = tracker();
  const steps = [];
  for (let i = 0; i < 30; i += 1) {
    const step = nav.page(changed(START + 1000 + i * 500, `https://app.test/#s${i}`, 'push'), null);
    if (step) steps.push(step.page.url);
  }
  assert.deepEqual(steps, ['https://app.test/#s0']);
  assert.equal(nav.page(changed(START + 1000 + 29 * 500 + HASH_QUIET_MS, 'https://app.test/#top', 'push'), null).page.url, 'https://app.test/#top');
  // A new path is no #hash change.
  assert.ok(nav.page(changed(START + 1000 + 29 * 500 + HASH_QUIET_MS + 10, 'https://app.test/other#top', 'push'), null));
});

test('the history keeps the entries around the tab only, and a push costs the same however long the session', () => {
  const nav = tracker();
  const started = performance.now();
  for (let i = 1; i <= 50_000; i += 1) {
    nav.page(changed(START + i * 10_000, `https://app.test/p/${i}`, 'push', { key: `k${i}`, index: i, from: i - 1 }), null);
  }
  assert.ok(performance.now() - started < 1500, 'well under the seconds a copy per push took');
  assert.equal(nav.history.keys.length, MAX_HISTORY);
  assert.equal(nav.history.keys.at(-1), 'k50000');
  // Back across documents to a page still kept.
  assert.equal(nav.page(arrived(START + 600_000_000, 'https://app.test/p/49990', 'back_forward', 'k49990'), null).page.navigation, 'back');
});

test('the step kept is the latest by time: typing reported late does not stand for a later click', () => {
  const nav = tracker();
  nav.userStep({ t: START + 5000, kind: 'click' });
  nav.userStep({ t: START + 1000, kind: 'input' });
  assert.equal(nav.page(changed(START + 5500, 'https://app.test/a', 'push'), null), null);
});

test('a hash router’s pages are steps however soon they follow one another', () => {
  const nav = tracker();
  const urls = [];
  for (const [i, hash] of ['#/typed1', '#/typed2', '#!/app1', '#!/app2'].entries()) {
    const step = nav.page(changed(START + 1000 + i * 1200, `https://app.test/hash${hash}`, 'push'), null);
    if (step) urls.push(step.page.url);
  }
  assert.equal(urls.length, 4);
  // Anchors still rest first.
  assert.ok(nav.page(changed(START + 10_000, 'https://app.test/hash#intro', 'push'), null));
  assert.equal(nav.page(changed(START + 10_500, 'https://app.test/hash#usage', 'push'), null), null);
});

test('a page back from the back/forward cache with no commit of its own still says it came back', () => {
  const nav = tracker();
  const step = nav.page(arrived(START + 5000, 'https://app.test/before', 'back_forward'), null);
  assert.equal(step.page.source, 'back-forward');
  assert.equal(nav.sourceFor(step), 'back-forward');
  const reloaded = nav.page(arrived(START + 9000, 'https://app.test/before', 'reload'), null);
  assert.equal(reloaded.page.source, 'reload');
});

test('the browser\'s Back from a page a click just opened is a step, though the click\'s screenshot still waits', () => {
  const nav = new Navigations(0);
  nav.page({ t: 100, url: 'https://a.test/list', how: 'navigate', document: true, key: 'k0' }, null);
  nav.startedAt = 50;
  const click = { t: 1000, kind: 'click' };
  nav.userStep(click);
  nav.committed({ timeStamp: 1050, url: 'https://a.test/item', transitionType: 'link' });
  assert.equal(nav.page({ t: 1040, url: 'https://a.test/item', how: 'navigate', document: true, key: 'k1' }, click), null, 'the link is the click\'s');
  nav.committed({ timeStamp: 1700, url: 'https://a.test/list', transitionType: 'link', transitionQualifiers: ['forward_back'] });
  const back = nav.page({ t: 1690, url: 'https://a.test/list', how: 'back_forward', document: true, key: 'k0' }, click);
  assert.equal(back?.page.source, 'back-forward');
  assert.equal(back?.page.navigation, 'back');
});
