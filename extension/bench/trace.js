// Reads a Chrome trace for the benchmark: the CPU time each process and
// thread spent running tasks, from the thread clock (`tdur`) of top-level
// tasks, which a loaded machine does not inflate as it does wall time.

const TOP_LEVEL = new Set(['ThreadControllerImpl::RunTask', 'RunTask', 'ThreadPool_RunTask']);

/**
 * @param {object[]} events trace events
 * @returns {{threads: Map<string, {pid: number, tid: number, name: string, cpuMs: number, wallMs: number, tasks: number}>,
 *   processes: Map<number, {name: string, labels: string}>, frames: {pid: number, url: string}[]}}
 */
export function cpuByThread(events) {
  const threadNames = new Map();
  const processes = new Map();
  const frames = [];
  /** @type {Map<string, object[]>} */
  const tasks = new Map();
  for (const event of events) {
    if (event.ph === 'M') {
      if (event.name === 'thread_name') threadNames.set(`${event.pid}:${event.tid}`, event.args?.name ?? '');
      if (event.name === 'process_name') processes.set(event.pid, { ...processes.get(event.pid), name: event.args?.name ?? '' });
      if (event.name === 'process_labels') processes.set(event.pid, { ...processes.get(event.pid), labels: event.args?.labels ?? '' });
      continue;
    }
    if (event.name === 'TracingStartedInBrowser') {
      for (const frame of event.args?.data?.frames ?? []) frames.push({ pid: frame.processId, url: frame.url ?? '' });
    }
    if ((event.name === 'FrameCommittedInBrowser' || event.name === 'CommitLoad') && event.args?.data?.url) {
      frames.push({ pid: event.args.data.processId ?? event.pid, url: event.args.data.url });
    }
    if (event.ph === 'X' && TOP_LEVEL.has(event.name)) {
      const key = `${event.pid}:${event.tid}`;
      if (!tasks.has(key)) tasks.set(key, []);
      tasks.get(key).push(event);
    }
  }
  const threads = new Map();
  for (const [key, list] of tasks) {
    list.sort((a, b) => a.ts - b.ts);
    let cpu = 0;
    let wall = 0;
    let end = -Infinity;
    let count = 0;
    for (const task of list) {
      // A task run inside another (a nested loop) is counted with it.
      if (task.ts < end) continue;
      end = task.ts + (task.dur ?? 0);
      wall += task.dur ?? 0;
      cpu += task.tdur ?? task.dur ?? 0;
      count += 1;
    }
    const [pid, tid] = key.split(':').map(Number);
    threads.set(key, { pid, tid, name: threadNames.get(key) ?? '', cpuMs: cpu / 1000, wallMs: wall / 1000, tasks: count });
  }
  return { threads, processes, frames };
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
 * outermost script events (a call, a script run) that name a URL of it.
 */
export function scriptTime(events, pid, tid, origin) {
  const calls = events
    .filter((e) => e.pid === pid && e.tid === tid && e.ph === 'X' && (e.name === 'FunctionCall' || e.name === 'EvaluateScript'))
    .sort((a, b) => a.ts - b.ts);
  let end = -Infinity;
  let us = 0;
  for (const call of calls) {
    if (call.ts < end) continue;
    end = call.ts + (call.dur ?? 0);
    if (String(call.args?.data?.url ?? '').startsWith(origin)) us += call.tdur ?? call.dur ?? 0;
  }
  return us / 1000;
}
