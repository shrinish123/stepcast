// Reads a Chrome trace for the benchmark: the CPU time each process and
// thread spent running tasks, from the thread clock (`tdur`) of top-level
// tasks, which a loaded machine does not inflate as it does wall time.
//
// The trace runs longer than the scenario (starting and ending it takes
// time, more so under load), so the scenario is marked in it, and only
// what ran between the marks counts (see scenarioWindow).

const TOP_LEVEL = new Set(['ThreadControllerImpl::RunTask', 'RunTask', 'ThreadPool_RunTask', 'TaskGraphRunner::RunTask']);

/** The message of the console.timeStamp() marks bench/run.js puts around the scenario. */
export const START_MARK = 'stepcast-bench-start';
export const END_MARK = 'stepcast-bench-end';

/**
 * The trace times (µs) of the scenario's start and end marks, or null when
 * either is missing.
 * @returns {{start: number, end: number} | null}
 */
export function scenarioWindow(events) {
  let start = null;
  let end = null;
  for (const event of events) {
    if (event.name !== 'TimeStamp') continue;
    const message = event.args?.data?.message;
    if (message === START_MARK) start ??= event.ts;
    if (message === END_MARK) end = event.ts;
  }
  return start !== null && end !== null && end > start ? { start, end } : null;
}

/**
 * The share of `event`'s thread time that falls inside `window`, by the
 * share of its wall time that does (all of it without a window).
 */
function inside(event, window) {
  const tdur = event.tdur ?? event.dur ?? 0;
  if (!window) return tdur;
  const dur = event.dur ?? 0;
  const from = Math.max(event.ts, window.start);
  const to = Math.min(event.ts + dur, window.end);
  if (to <= from) return dur === 0 && event.ts >= window.start && event.ts <= window.end ? tdur : 0;
  return dur === 0 ? tdur : (tdur * (to - from)) / dur;
}

/** Sorts by start, an outer event before the ones it holds when they start together. */
const byStart = (a, b) => a.ts - b.ts || (b.dur ?? 0) - (a.dur ?? 0);

/**
 * @param {object[]} events trace events
 * @param {{start: number, end: number} | null} [window] count only what ran in it
 * @returns {{threads: Map<string, {pid: number, tid: number, name: string, cpuMs: number, wallMs: number, tasks: number}>,
 *   processes: Map<number, {name: string, labels: string}>}}
 */
export function cpuByThread(events, window = null) {
  const threadNames = new Map();
  const processes = new Map();
  /** @type {Map<string, object[]>} */
  const tasks = new Map();
  for (const event of events) {
    if (event.ph === 'M') {
      if (event.name === 'thread_name') threadNames.set(`${event.pid}:${event.tid}`, event.args?.name ?? '');
      if (event.name === 'process_name') processes.set(event.pid, { ...processes.get(event.pid), name: event.args?.name ?? '' });
      if (event.name === 'process_labels') processes.set(event.pid, { ...processes.get(event.pid), labels: event.args?.labels ?? '' });
      continue;
    }
    if (event.ph === 'X' && TOP_LEVEL.has(event.name)) {
      const key = `${event.pid}:${event.tid}`;
      if (!tasks.has(key)) tasks.set(key, []);
      tasks.get(key).push(event);
    }
  }
  const threads = new Map();
  for (const [key, list] of tasks) {
    list.sort(byStart);
    let cpu = 0;
    let wall = 0;
    let end = -Infinity;
    let count = 0;
    for (const task of list) {
      // A task run inside another (a nested loop) is counted with it.
      if (task.ts < end) continue;
      end = task.ts + (task.dur ?? 0);
      const share = inside(task, window);
      if (share === 0 && window) continue;
      wall += task.dur ?? 0;
      cpu += share;
      count += 1;
    }
    const [pid, tid] = key.split(':').map(Number);
    threads.set(key, { pid, tid, name: threadNames.get(key) ?? '', cpuMs: cpu / 1000, wallMs: wall / 1000, tasks: count });
  }
  return { threads, processes };
}

/** Sums `cpuMs` of the threads of `pid` whose name `match` accepts (all when none is given). */
export function processCpu(threads, pid, match = () => true) {
  let ms = 0;
  for (const thread of threads.values()) if (thread.pid === pid && match(thread.name)) ms += thread.cpuMs;
  return ms;
}

/**
 * The process of the page at `pageUrl` and the thread of the service worker
 * of `extensionOrigin`, told by the URLs their trace events name (a script
 * run, a request sent); null for one not seen.
 */
export function findPage(events, pageUrl, extensionOrigin) {
  const pages = new Map();
  const workers = new Map();
  for (const event of events) {
    const data = event.args?.data;
    if (!data || typeof data !== 'object') continue;
    const url = typeof data.url === 'string' ? data.url : '';
    if (url.startsWith(pageUrl)) pages.set(event.pid, (pages.get(event.pid) ?? 0) + 1);
    if (url.startsWith(extensionOrigin)) {
      const key = `${event.pid}:${event.tid}`;
      workers.set(key, (workers.get(key) ?? 0) + 1);
    }
  }
  const most = (map) => [...map.entries()].sort((a, b) => b[1] - a[1])[0]?.[0] ?? null;
  return { pagePid: most(pages), extensionThreads: [...workers.keys()] };
}

/**
 * Thread time of the scripts from `origin` on thread `pid`:`tid`: the
 * outermost script events (a call, a script run) that name a URL of it,
 * within `window` when one is given.
 */
export function scriptTime(events, pid, tid, origin, window = null) {
  const calls = events
    .filter((e) => e.pid === pid && e.tid === tid && e.ph === 'X' && (e.name === 'FunctionCall' || e.name === 'EvaluateScript'))
    .sort(byStart);
  let end = -Infinity;
  let us = 0;
  for (const call of calls) {
    if (call.ts < end) continue;
    end = call.ts + (call.dur ?? 0);
    if (String(call.args?.data?.url ?? '').startsWith(origin)) us += inside(call, window);
  }
  return us / 1000;
}
