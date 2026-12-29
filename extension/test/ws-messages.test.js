// A WebSocket's Messages tab (templates/panels.js): its messages and frame
// errors in time order, and the filters by text and direction.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../../templates/panels.js', import.meta.url), 'utf8');
const part = source.slice(source.indexOf('// <ws-messages>'), source.indexOf('// </ws-messages>'));
const context = {};
vm.runInNewContext(`${part}; this.socketMessages = socketMessages; this.filterMessages = filterMessages; this.WS_DIRECTIONS = WS_DIRECTIONS; this.preciseClock = preciseClock; this.socketIoParts = socketIoParts; this.requestAddress = requestAddress;`, context);
const plain = (value) => JSON.parse(JSON.stringify(value));
const socketMessages = (...args) => plain(context.socketMessages(...args));
const filterMessages = (...args) => plain(context.filterMessages(...args));
const WS_DIRECTIONS = plain(context.WS_DIRECTIONS);

const t0 = 1_798_200_000_000;
const har = [
  { type: 'send', time: (t0 + 1200) / 1000, opcode: 1, data: '{"type":"subscribe","topic":"prices"}', _size: 37 },
  { type: 'receive', time: (t0 + 1500) / 1000, opcode: 1, data: '{"price":12.5}', _size: 14 },
  { type: 'receive', time: (t0 + 1600) / 1000, opcode: 2, data: '', _size: 512 },
  { type: 'receive', time: (t0 + 1700) / 1000, opcode: 1, data: 'x'.repeat(400), _size: 90000, _cut: true },
  { type: 'send', time: (t0 + 1800) / 1000, opcode: 1, data: '', _omitted: true },
];
const ws = { t0, errors: [{ at: 1550, text: 'Invalid frame header' }], note: null };

test('messages and errors are listed in time order, with what each holds', () => {
  const messages = socketMessages(har, ws);
  assert.deepEqual(messages.map((m) => [m.kind, m.at, m.size]), [
    ['send', 1200, 37], ['receive', 1500, 14], ['error', 1550, null], ['receive', 1600, 512], ['receive', 1700, 90000], ['send', 1800, null],
  ]);
  assert.equal(messages[3].data, null, 'a binary message has no data');
  assert.equal(messages[3].preview, 'Binary message');
  assert.equal(messages[4].cut, true);
  assert.equal(messages[4].preview.length, 301, 'a long message previews its start');
  assert.equal(messages[5].data, null);
  assert.equal(messages[5].preview, 'Text not kept');
  assert.deepEqual(socketMessages(undefined, { t0, errors: [] }), []);
});

test('the direction filter keeps errors, the text filter reads the data', () => {
  const messages = socketMessages(har, ws);
  assert.deepEqual(WS_DIRECTIONS.map(([key]) => key), ['all', 'send', 'receive']);
  assert.deepEqual(filterMessages(messages, '', 'send').map((m) => m.kind), ['send', 'error', 'send']);
  assert.deepEqual(filterMessages(messages, '', 'receive').map((m) => m.at), [1500, 1550, 1600, 1700]);
  assert.deepEqual(filterMessages(messages, '  PRICE ', 'all').map((m) => m.at), [1200, 1500]);
  assert.deepEqual(filterMessages(messages, 'price', 'receive').map((m) => m.at), [1500]);
  assert.deepEqual(filterMessages(messages, 'binary', 'all').map((m) => m.at), [1600]);
  assert.equal(filterMessages(messages, '', 'all').length, messages.length);
});

test('message times have milliseconds, and Socket.IO heads come off for the tree', () => {
  assert.equal(context.preciseClock(1234), '1.234s');
  assert.equal(context.preciseClock(1235.6), '1.236s');
  assert.equal(context.preciseClock(65_300), '1:05.300');
  assert.equal(context.preciseClock(3_725_007), '1:02:05.007');
  assert.deepEqual(plain(context.socketIoParts('42["login",{"a":1}]')), ['42', '["login",{"a":1}]']);
  assert.deepEqual(plain(context.socketIoParts('40/chat,{"token":"x"}')), ['40/chat,', '{"token":"x"}']);
  assert.equal(context.socketIoParts('{"type":"ping"}'), null);
  assert.equal(context.socketIoParts('hello'), null);
});

test('a socket open before the recording is listed with no address, so no placeholder domain shows', () => {
  const entry = { request: { url: 'wss://opened-before-recording.invalid/' } };
  assert.equal(context.requestAddress(entry, { ws: { before: true } }), '');
  assert.equal(context.requestAddress({ request: { url: 'wss://rt.app.test/live' } }, { ws: { before: false } }), 'wss://rt.app.test/live');
  assert.equal(context.requestAddress({ request: { url: 'https://app.test/api' } }, {}), 'https://app.test/api');
});

test('the list and the pane read a request\'s URL only through requestAddress', () => {
  // A socket open before the recording has a placeholder URL in its HAR
  // entry: any other read of it would show or search that placeholder.
  const reads = source.split('\n').filter((line) => /\.request\.url\b/.test(line));
  assert.deepEqual(reads.map((line) => line.trim()), ["return row.ws?.before ? '' : entry.request.url;"]);
  // cURL takes the whole request, and is only offered with an address.
  assert.match(source, /!r\.address \? null : el\('button', \{ type: 'button', class: 'button sm dt-curl'/);
});
