import assert from 'node:assert/strict';
import { test } from 'node:test';
import { END_MARK, START_MARK, cpuByThread, findPage, processCpu, scenarioWindow, scriptTime } from '../bench/trace.js';

const task = (pid, tid, ts, dur, tdur, name = 'ThreadControllerImpl::RunTask') => ({ ph: 'X', name, pid, tid, ts, dur, tdur });

test('thread time sums top-level tasks once, a nested task inside its outer one', () => {
  const { threads } = cpuByThread([
    { ph: 'M', name: 'thread_name', pid: 1, tid: 10, args: { name: 'CrRendererMain' } },
    task(1, 10, 0, 1000, 800),
    task(1, 10, 100, 200, 150), // nested: already in the first
    task(1, 10, 2000, 500, 400),
    task(1, 11, 0, 1000, 1000),
  ]);
  const main = threads.get('1:10');
  assert.equal(main.name, 'CrRendererMain');
  assert.equal(main.cpuMs, 1.2);
  assert.equal(main.tasks, 2);
  assert.equal(processCpu(threads, 1), 2.2);
  assert.equal(processCpu(threads, 1, (name) => name === 'CrRendererMain'), 1.2);
});

test('the page and the worker are told by the URLs their events name', () => {
  const events = [
    { ph: 'X', name: 'ResourceSendRequest', pid: 5, tid: 50, args: { data: { url: 'http://127.0.0.1:1/api' } } },
    { ph: 'X', name: 'FunctionCall', pid: 5, tid: 50, args: { data: { url: 'http://127.0.0.1:1/spa.html' } } },
    { ph: 'X', name: 'FunctionCall', pid: 7, tid: 70, args: { data: { url: 'chrome-extension://abc/src/background.js' } } },
  ];
  assert.deepEqual(findPage(events, 'http://127.0.0.1:1/', 'chrome-extension://abc/'), { pagePid: 5, extensionThreads: ['7:70'] });
});

test('script time counts the outermost calls of the given origin', () => {
  const call = (ts, dur, url) => ({ ph: 'X', name: 'FunctionCall', pid: 1, tid: 2, ts, dur, tdur: dur, args: { data: { url } } });
  const events = [call(0, 1000, 'chrome-extension://abc/a.js'), call(100, 100, 'chrome-extension://abc/b.js'), call(2000, 500, 'http://page/x.js')];
  assert.equal(scriptTime(events, 1, 2, 'chrome-extension://abc/'), 1);
});

test('only what ran between the scenario marks counts, a task across a mark by its share', () => {
  const mark = (ts, message) => ({ ph: 'I', name: 'TimeStamp', pid: 1, tid: 10, ts, args: { data: { message } } });
  const events = [
    mark(1000, START_MARK),
    mark(3000, END_MARK),
    task(1, 10, 0, 500, 500), // before the start
    task(1, 10, 800, 400, 400), // half inside
    task(1, 10, 1500, 1000, 600), // inside
    task(1, 10, 2900, 200, 200), // half inside
    task(1, 10, 3500, 100, 100), // after the end
    task(1, 11, 2000, 1000, 900),
    task(1, 11, 2000, 10, 10), // starts with the one above, inside it
  ];
  const window = scenarioWindow(events);
  assert.deepEqual(window, { start: 1000, end: 3000 });
  const { threads } = cpuByThread(events, window);
  assert.equal(threads.get('1:10').cpuMs, 0.9); // 200 + 600 + 100 µs
  assert.equal(threads.get('1:10').tasks, 3);
  assert.equal(threads.get('1:11').cpuMs, 0.9);
  assert.equal(scenarioWindow([mark(5, START_MARK)]), null);
});
