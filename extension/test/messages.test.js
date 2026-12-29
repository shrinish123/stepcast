// The extension's side of the host contract. The fixture is shared with
// tests/extension_contract.rs, which checks the host's side.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import * as messages from '../src/messages.js';

const fixture = JSON.parse(readFileSync(new URL('../../tests/fixtures/extension-protocol.json', import.meta.url)));

/** Builds each fixture message the way the extension does. */
const builders = {
  hello: (m) => messages.hello(m.version),
  error: (m) => messages.error(new Error(m.error), m.request),
  'session-start': (m) => messages.sessionStart(m.session, m.t, { url: m.url, title: m.title, id: 42 }, m.request, m.limits, m.redact),
  cdp: (m) => messages.cdp(m.session, m.t, m.method, m.params),
  // content/steps.js sends no value for a click.
  step: (m) =>
    messages.step(m.session, { kind: m.kind, element: m.element, url: m.url, t: m.t, value: m.value ?? undefined, navigation: m.navigation, source: m.source }),
  mark: (m) => messages.mark(m.session, m.t, m.text),
  classify: (m) => messages.classify(m.session, m.request, m.values),
  details: (m) => messages.details(m.session, m.t, { title: m.title, description: m.description }),
  shot: (m) =>
    m.unchanged ? messages.unchangedShot(m.session, m.t, m.label, m.wait) : messages.shot(m.session, m.t, m.label, m.data, m.wait),
  // content/replay.js sends its batch with how large it is, which stays here.
  replay: (m) => messages.replay(m.session, { segment: m.segment, seq: m.seq, events: m.events, units: 100 }),
  'session-end': (m) => messages.sessionEnd(m.session, m.t, m.reason),
  'video-start': (m) => messages.videoStart(m.session, m.t, m.source, m.mime),
  'video-chunk': (m) => messages.videoChunk(m.session, m.t, m.seq, m.data),
  'video-end': (m) => messages.videoEnd(m.session, m.t, m.reason),
  'shot-skipped': (m) => messages.shotSkipped(m.session, m.t, m.label, m.reason),
  'capture-mode': (m) => messages.captureMode(m.session, m.t, m.mode, m.reason),
  environment: (m) => messages.environment(m.session, m.t, m.phase, m.info),
  'tab-open': (m) => messages.tabOpen(m.session, m.t, m.tab, { url: m.url, title: m.title, id: 77 }, m.opener, m.missed),
  'tab-close': (m) => messages.tabClose(m.session, m.t, m.tab, m.reason, m.title),
  'tab-skipped': (m) => messages.tabSkipped(m.session, m.t, m.url, m.reason),
};

test('every message type the extension sends is in the fixture', () => {
  assert.deepEqual(new Set(fixture.fromExtension.map((m) => m.type)), new Set(Object.keys(builders)));
});

/** The functions messages.js exports that build no message. */
const NOT_BUILDERS = new Set(['errorText', 'parseHostMessage', 'scopedSession']);

test('every builder messages.js exports is checked against the fixture', () => {
  const exported = Object.entries(messages)
    .filter(([name, value]) => typeof value === 'function' && !NOT_BUILDERS.has(name))
    .map(([name]) => name);
  // Each builder in the table above calls the exports it names.
  const checked = Object.values(builders).flatMap((build) =>
    [...String(build).matchAll(/messages\.(\w+)\(/g)].map((match) => match[1]),
  );
  assert.deepEqual(new Set(exported), new Set(checked));
});

test('built messages match the fixture exactly', () => {
  for (const expected of fixture.fromExtension) {
    assert.deepEqual(builders[expected.type](expected), expected, expected.type);
  }
});

test('a followed tab sends under its scoped session name, the first tab under the session', () => {
  assert.equal(messages.scopedSession('s', messages.FIRST_TAB), 's');
  assert.equal(messages.scopedSession('s', 3), 's:3');
  assert.deepEqual(messages.parseHostMessage({ type: 'start', follow: true }), { type: 'start', match: null, request: null, video: false, redact: true, follow: true });
  assert.equal(messages.parseHostMessage({ type: 'start', follow: 'yes' }), null);
  assert.equal('opener' in messages.tabOpen('s', 1, 2, { url: 'https://a.test' }, null), false);
});

test('every host message in the fixture is understood', () => {
  for (const message of fixture.toExtension) {
    const parsed = messages.parseHostMessage(message);
    assert.ok(parsed, JSON.stringify(message));
    assert.equal(parsed.type, message.type);
  }
  assert.deepEqual(messages.parseHostMessage({ type: 'start' }), { type: 'start', match: null, request: null, video: false, redact: true, follow: false });
  assert.deepEqual(messages.parseHostMessage({ type: 'start', match: 'app' }), { type: 'start', match: 'app', request: null, video: false, redact: true, follow: false });
  assert.deepEqual(messages.parseHostMessage({ type: 'start', request: 0 }), { type: 'start', match: null, request: 0, video: false, redact: true, follow: false });
  assert.deepEqual(messages.parseHostMessage({ type: 'start', video: true }), { type: 'start', match: null, request: null, video: true, redact: true, follow: false });
  assert.deepEqual(messages.parseHostMessage({ type: 'start', redact: false }), { type: 'start', match: null, request: null, video: false, redact: false, follow: false });
  assert.deepEqual(messages.parseHostMessage({ type: 'start', redact: true }), { type: 'start', match: null, request: null, video: false, redact: true, follow: false });
  assert.equal(messages.parseHostMessage({ type: 'start', redact: 'no' }), null);
  assert.equal(messages.parseHostMessage({ type: 'start', redact: 0 }), null);
  // Kept, so background.js can refuse it rather than record the active tab.
  assert.deepEqual(messages.parseHostMessage({ type: 'start', match: '' }), { type: 'start', match: '', request: null, video: false, redact: true, follow: false });
  assert.deepEqual(messages.parseHostMessage({ type: 'stop' }), { type: 'stop', title: '', description: '' });
  assert.deepEqual(messages.parseHostMessage({ type: 'stop', title: 'Board is empty', description: 'No runs' }), {
    type: 'stop',
    title: 'Board is empty',
    description: 'No runs',
  });
  // A title of another type is none: the stop still stops.
  assert.deepEqual(messages.parseHostMessage({ type: 'stop', title: 3, description: null }), { type: 'stop', title: '', description: '' });
  assert.deepEqual(messages.parseHostMessage({ type: 'video-stop', session: 's', reason: 'the video reached its size limit' }), {
    type: 'video-stop',
    session: 's',
    reason: 'the video reached its size limit',
  });
  assert.deepEqual(messages.parseHostMessage({ type: 'report-failed', session: 's', reason: 'disk full' }), {
    type: 'report-failed',
    session: 's',
    reason: 'disk full',
  });
});

test('a page-change step carries a source only when it is one the host knows', () => {
  const navigate = (source) => messages.step('s', { kind: 'navigate', url: 'https://app.test/', t: 1, navigation: 'open', source });
  assert.equal(navigate('typed').source, 'typed');
  assert.equal(navigate('back-forward').source, 'back-forward');
  for (const source of [undefined, null, '', 'auto_bookmark', 'TYPED', 3]) assert.equal('source' in navigate(source), false, String(source));
  // A click says what it did itself.
  assert.equal('source' in messages.step('s', { kind: 'click', url: 'https://app.test/', t: 1, source: 'link' }), false);
});

test('details at a stop are one line of title and a description, cut to the host\'s size, or nothing', () => {
  assert.equal(messages.details('s', 1, {}), null);
  assert.equal(messages.details('s', 1, { title: '  ', description: '\n\t' }), null);
  assert.equal(messages.details('s', 1, { title: 5, description: {} }), null);
  assert.deepEqual(messages.details('s', 1, { title: '  Board\n  is empty ', description: '' }), { type: 'details', session: 's', t: 1, title: 'Board is empty' });
  assert.deepEqual(messages.details('s', 1, { description: ' Line one\nLine two ' }), { type: 'details', session: 's', t: 1, description: 'Line one\nLine two' });
  const long = messages.details('s', 1, { title: '😀 '.repeat(300), description: 'word '.repeat(2000) });
  // Twice what the host keeps: it redacts before it cuts, so a token at the cut is masked whole.
  assert.equal(messages.MAX_DETAILS_TITLE, 400);
  assert.equal(messages.MAX_DETAILS_DESCRIPTION, 8000);
  // Cut by code points: no half of an emoji, which the host's JSON would refuse.
  assert.equal(long.title, '😀 '.repeat(200).trimEnd());
  assert.equal(long.description, 'word '.repeat(1600).trimEnd());
  // A word the cut goes through goes too: half a token is redacted as nothing.
  const token = 'ghp_abcdefghijklmnopqrstuvwxyz0123456789';
  const cut = messages.details('s', 1, { description: `${'a '.repeat(3990)}${token}` });
  assert.equal(cut.description, 'a '.repeat(3990).trimEnd());
  // With no space before the cut, a hard cut at the limit, not nothing.
  const cjk = messages.details('s', 1, { title: '日'.repeat(500) });
  assert.equal(cjk.title, '日'.repeat(messages.MAX_DETAILS_TITLE));
  // One early space, then none: still a hard cut, not nearly nothing.
  assert.equal(Array.from(messages.details('s', 1, { title: `a ${'b'.repeat(600)}` }).title).length, messages.MAX_DETAILS_TITLE);
  // A long address: cut where the token the cut goes through starts.
  const url = `https://x.test/${'p'.repeat(350)}/ghp_abcdefghijklmnopqrstuvwxyz0123456789`;
  assert.equal(messages.details('s', 1, { title: url }).title, `https://x.test/${'p'.repeat(350)}/`);
});

test('an answer to a start echoes its request; any other message has none', () => {
  const tab = { url: 'https://app.test', title: 'App' };
  assert.equal(messages.sessionStart('s', 1, tab, 8).request, 8);
  assert.equal(messages.error('no tab', 8).request, 8);
  // A start from the popup, or a request the host could not have sent.
  for (const request of [undefined, null, -1, 1.5, '8', Number.MAX_SAFE_INTEGER + 1]) {
    assert.equal('request' in messages.sessionStart('s', 1, tab, request), false, String(request));
    assert.equal('request' in messages.error('no tab', request), false, String(request));
  }
});

test('malformed host messages are refused', () => {
  for (const message of [null, 'stop', {}, { type: 'mark' }, { type: 'start', match: 3 }, { type: 'start', request: -1 }, { type: 'start', request: '1' }, { type: 'start', request: 1.5 }, { type: 'report', path: 1 }, { type: 'report-failed', session: 's' }, { type: 'report-failed', reason: 'x' }, { type: 'start', video: 'yes' }, { type: 'video-stop', session: 's' }, { type: 'hello' }, { type: 'hello', protocol: '2' }, { type: 'hello', protocol: 1.5 }, { type: 'drive' }]) {
    assert.equal(messages.parseHostMessage(message), null, JSON.stringify(message));
  }
});

test('step fields of the wrong type become strings, so the host can parse them', () => {
  // A form's `id` property is its control named "id" when it has one.
  const clobbered = { tag: 'form', role: 'form', name: 'Sign in', id: { nodeType: 1 }, inputType: undefined, testid: null };
  const built = messages.step('s', { kind: 'submit', element: clobbered, url: 'https://app.test', t: 1 });
  assert.deepEqual(built.element, { tag: 'form', role: 'form', name: 'Sign in', testid: '', testidAttr: '', id: '', inputType: '', placeholder: '' });
  assert.equal(built.value, null);
  assert.deepEqual(messages.step('s', { kind: 'submit', element: 'nope', url: 1 }).element.tag, '');
});

test('steps of an unknown kind are dropped', () => {
  assert.equal(messages.step('s', { kind: 'hover', element: {}, url: '' }), null);
  assert.equal(messages.step('s', {}), null);
});

test('video messages keep the types the host reads', () => {
  assert.equal(messages.videoStart('s', 1, 'desktop', 'video/webm').source, 'screencast');
  assert.equal(messages.videoStart('s', 1, 'tab', undefined).mime, '');
  // A piece number the host never expects stops the video there.
  for (const seq of [-1, 1.5, '3', undefined]) {
    assert.equal(messages.videoChunk('s', 1, seq, 'AA==').seq, Number.MAX_SAFE_INTEGER, String(seq));
  }
  assert.equal(messages.videoChunk('s', 1, 0, null).data, '');
});

test('an event without params still carries an object', () => {
  assert.deepEqual(messages.cdp('s', 1, 'Page.loadEventFired', undefined).params, {});
});

test('a missing time becomes now', () => {
  const before = Date.now();
  assert.ok(messages.mark('s', undefined, 'x').t >= before);
});

test('session IDs are folder names the host accepts', async () => {
  const { newSessionId } = await import('../src/recorder.js');
  const id = newSessionId(1234567, new Date('2026-12-24T09:30:00.123Z'));
  assert.equal(id, '2026-12-24T09-30-00-123-t1234567');
  // The rule in SessionStore::session_dir (src/host/store.rs).
  assert.match(id, /^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$/);
});

test('a tab recorded twice in one millisecond gets two session IDs', async () => {
  const { uniqueSessionId } = await import('../src/recorder.js');
  const now = new Date('2026-12-24T09:30:00.123Z');
  assert.equal(uniqueSessionId(5, now), '2026-12-24T09-30-00-123-t5');
  assert.equal(uniqueSessionId(5, now), '2026-12-24T09-30-00-123-t5-2');
  assert.equal(uniqueSessionId(6, now), '2026-12-24T09-30-00-123-t6');
  assert.equal(uniqueSessionId(5, new Date('2026-12-24T09:30:00.124Z')), '2026-12-24T09-30-00-124-t5');
});

test('long step fields are cut short, and a data: URL keeps only its type', () => {
  const long = 'x'.repeat(5000);
  const built = messages.step('s', {
    kind: 'click',
    element: { tag: 'div', id: long, testid: long, placeholder: long, name: 'Save' },
    url: `https://app.test/?q=${long}`,
    value: long,
  });
  assert.equal(built.element.id.length, 200);
  assert.equal(built.element.testid.length, 200);
  assert.equal(built.element.placeholder.length, 200);
  assert.equal(built.element.name, 'Save');
  assert.equal(built.url.length, 2000);
  assert.equal(built.value.length, 1000);
  assert.equal(messages.step('s', { kind: 'click', url: `data:text/html;base64,${long}` }).url, 'data:text/html;base64,…');
  assert.equal(messages.step('s', { kind: 'click', url: `data:${long}` }).url, 'data:,…');
});

test("a step screenshot's wait is sent only when it is one, with whole milliseconds and known reasons", () => {
  const wait = { step: 5, ms: 1234.6, outcome: 'timeout', busy: ['dom', 'sleep', 'network'] };
  assert.deepEqual(messages.shot('s', 1, 'after click', 'UklGR', wait).wait, {
    step: 5,
    ms: 1235,
    outcome: 'timeout',
    busy: ['network', 'dom'],
  });
  assert.deepEqual(messages.unchangedShot('s', 1, 'after click', { step: 5, ms: -2, outcome: 'settled', busy: [] }).wait, {
    step: 5,
    ms: 0,
    outcome: 'settled',
  });
  for (const bad of [null, undefined, {}, { step: 5, ms: 1, outcome: 'done' }, { step: '5', ms: 1, outcome: 'settled' }, { step: 5, ms: NaN, outcome: 'settled' }]) {
    assert.equal('wait' in messages.shot('s', 1, 'start', 'UklGR', bad), false, JSON.stringify(bad));
  }
});

test('a classify request asks about text values only, within the host\'s caps; its answer is one flag a value', () => {
  assert.deepEqual(messages.classify('s', 1, ['a', 'b']), { type: 'classify', session: 's', request: 1, values: ['a', 'b'] });
  assert.equal(messages.classify('s', 1, Array(messages.MAX_CLASSIFY_VALUES + 1).fill('a')), null);
  assert.equal(messages.classify('s', 1, ['x'.repeat(messages.MAX_CLASSIFY_CHARS + 1)]), null);
  assert.equal(messages.classify('s', 1, [5]), null);
  assert.equal(messages.classify('s', -1, ['a']), null);
  assert.deepEqual(messages.parseHostMessage({ type: 'classified', request: 1, masked: [true, false] }), { type: 'classified', request: 1, masked: [true, false] });
  assert.equal(messages.parseHostMessage({ type: 'classified', request: 1, masked: [1] }), null);
  assert.equal(messages.parseHostMessage({ type: 'classified', masked: [] }), null);
});

test('details take U+0085 and U+FEFF for spaces, as the host does', () => {
  assert.equal(messages.details('s', 1, { title: '\ufeff Board\u0085is\ufeffempty \u0085' }).title, 'Board is empty');
  const cut = messages.details('s', 1, { description: `${'a\u0085'.repeat(4000)}${'b'.repeat(40)}` });
  assert.ok(!cut.description.includes('b'), 'cut where U+0085 is, between words');
});
