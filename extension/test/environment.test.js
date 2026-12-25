// src/environment.js against a fake chrome and navigator: what is read of
// the browser and the page, and what is left out when a part cannot be read.

import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { browserBrand, readEnvironment } from '../src/environment.js';
import * as messages from '../src/messages.js';

const realNavigator = Object.getOwnPropertyDescriptor(globalThis, 'navigator');

afterEach(() => {
  delete globalThis.chrome;
  Object.defineProperty(globalThis, 'navigator', realNavigator);
});

function fakeNavigator(asked) {
  Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: {
      language: 'en-IN',
      connection: { effectiveType: '4g', downlink: 9.5, rtt: 50, saveData: false, type: 'wifi' },
      userAgentData: {
        platform: 'macOS',
        brands: [{ brand: 'Not_A Brand', version: '99' }, { brand: 'Chromium', version: '143' }, { brand: 'Google Chrome', version: '143' }],
        async getHighEntropyValues(hints) {
          asked.push(...hints);
          return {
            platformVersion: '15.6.1',
            fullVersionList: [
              { brand: 'Not_A Brand', version: '99.0.0.0' },
              { brand: 'Chromium', version: '143.0.7499.40' },
              { brand: 'Google Chrome', version: '143.0.7499.40' },
            ],
          };
        },
      },
    },
  });
}

function fakeChrome({ scriptable = true } = {}) {
  globalThis.chrome = {
    runtime: { getManifest: () => ({ version: '0.1.2' }) },
    tabs: {
      get: async (id) => ({ id, url: 'https://app.test/board?q=1', title: 'Board' }),
      getZoom: async () => 1.25,
    },
    scripting: {
      async executeScript() {
        if (!scriptable) throw new Error('Cannot access a chrome:// URL');
        return [{ result: { viewport: { width: 1280, height: 720 }, screen: { width: 1512, height: 982 }, devicePixelRatio: 2 } }];
      },
    },
  };
}

test('the browser is named by its first real brand, with its full version', () => {
  assert.deepEqual(
    browserBrand([{ brand: 'Not A(Brand', version: '8' }, { brand: 'Chromium', version: '143.0.1' }, { brand: 'Microsoft Edge', version: '143.0.2' }]),
    { name: 'Microsoft Edge', version: '143.0.2' },
  );
  assert.deepEqual(browserBrand([{ brand: 'Chromium', version: '143.0.1' }, { brand: 'Not=A?Brand', version: '24' }]), {
    name: 'Chromium',
    version: '143.0.1',
  });
  assert.equal(browserBrand(undefined), null);
});

test('everything the Info pane shows is read, and nothing more is asked for', async () => {
  const asked = [];
  fakeNavigator(asked);
  fakeChrome();
  const info = await readEnvironment(7, 1000);
  assert.deepEqual(asked, ['fullVersionList', 'platformVersion'], 'no architecture, model or bitness');
  const message = messages.environment('s1', 5, 'start', info);
  assert.deepEqual(message.info.browser, { name: 'Google Chrome', version: '143.0.7499.40' });
  assert.deepEqual(message.info.os, { name: 'macOS', version: '15.6.1' });
  assert.deepEqual(message.info.viewport, { width: 1280, height: 720 });
  assert.deepEqual(message.info.screen, { width: 1512, height: 982 });
  assert.equal(message.info.devicePixelRatio, 2);
  assert.equal(message.info.zoom, 1.25);
  assert.equal(message.info.language, 'en-IN');
  assert.equal(typeof message.info.timezone, 'string');
  assert.equal(message.info.utcOffsetMinutes, -new Date().getTimezoneOffset());
  // The estimate only: not the connection's type or the data saver.
  assert.deepEqual(message.info.connection, { effectiveType: '4g', downlink: 9.5, rtt: 50 });
  assert.equal(message.info.url, 'https://app.test/board?q=1');
  assert.equal(message.info.title, 'Board');
  assert.equal(message.info.extensionVersion, '0.1.2');
});

test('a page that cannot be scripted still says what the browser knows', async () => {
  fakeNavigator([]);
  fakeChrome({ scriptable: false });
  const { info } = messages.environment('s1', 5, 'end', await readEnvironment(7, 1000));
  assert.equal(info.viewport, undefined);
  assert.equal(info.screen, undefined);
  assert.equal(info.zoom, 1.25);
  assert.equal(info.url, 'https://app.test/board?q=1');
});

test('the message keeps only fields of the types the host reads', () => {
  const message = messages.environment('s1', 5, 'later', {
    browser: { name: 'Chrome', version: 143 },
    viewport: { width: 1280.4, height: 'tall' },
    screen: { width: 1512, height: 982, colorDepth: 30 },
    devicePixelRatio: Number.NaN,
    zoom: 1,
    utcOffsetMinutes: 5000,
    connection: { effectiveType: '4g', type: 'wifi' },
    url: '',
    userAgent: 'Mozilla/5.0',
  });
  assert.deepEqual(message, {
    type: 'environment',
    session: 's1',
    t: 5,
    phase: 'change',
    info: { browser: { name: 'Chrome', version: '' }, screen: { width: 1512, height: 982 }, zoom: 1, connection: { effectiveType: '4g' } },
  });
  assert.deepEqual(messages.environment('s1', 5, 'start', null).info, {});
});

test('a failed read of the full versions is tried again at the next reading', async () => {
  const { readEnvironment: fresh } = await import('../src/environment.js?retry');
  let fail = true;
  Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: {
      language: 'en',
      userAgentData: {
        platform: 'Windows',
        brands: [{ brand: 'Google Chrome', version: '143' }],
        async getHighEntropyValues() {
          if (fail) throw new Error('not now');
          return { platformVersion: '15.0.0', fullVersionList: [{ brand: 'Google Chrome', version: '143.0.7499.40' }] };
        },
      },
    },
  });
  fakeChrome();
  assert.deepEqual((await fresh(7, 1000)).browser, { name: 'Google Chrome', version: '143' });
  fail = false;
  const second = await fresh(7, 1000);
  assert.deepEqual(second.browser, { name: 'Google Chrome', version: '143.0.7499.40' });
  assert.deepEqual(second.os, { name: 'Windows', version: '15.0.0' });
});
