# Benchmarks

What recording with stepcast costs the page, the browser and the machine,
measured in a real Chrome with the unpacked extension and the real native
host. Nothing here ships with the extension.

## Running

You need Chrome for Testing (the one Playwright downloads is found by
default; set `CHROME` to another), and the host built from this checkout:

```sh
cargo build --release          # in the repository root
cd extension
npm run bench -- --runs 5      # every scenario, without the extension, loaded but idle, recording
npm run bench:summary -- "$TMPDIR"/stepcast-bench/results-<time>.jsonl
```

Each invocation writes its results to a file of its own,
`results-<time>.jsonl` under `--out`, and prints its path.

Each run starts a fresh headless Chrome with a fresh profile and a fresh
`STEPCAST_HOME` (under `--out`, by default `$TMPDIR/stepcast-bench`). The
native host is registered in that profile only, through `bench/host-tap.js`,
which passes every byte through to `target/release/stepcast` and counts the
messages and bytes the extension sends it. Nothing is installed for your own
Chrome, and `~/.stepcast` is not touched. A run's profile and
`STEPCAST_HOME` are removed when it ends, unless `--keep`. The benchmark
talks to Chrome over `--remote-debugging-pipe`, so a browser (and with it
its host) exits with the benchmark however that ends, `kill -9` included.
Recording starts and stops with the CLI (`stepcast start --match`,
`stepcast stop`), as an agent would. The benchmark exits non-zero when a
run fails, and the summary lists the failed runs.

Options:

- `--scenarios static,spa,console,json` and `--modes none,off,on,video`:
  `none` is Chrome without the extension, `off` the extension loaded and
  connected but not recording, `on` recording, `video` recording with
  `--video` (a screencast).
- `--variant name=folder`, more than once, compares extension folders: the
  folder that holds `manifest.json`. For a copy of `main`,
  `mkdir /tmp/base && git archive origin/main extension | tar -x -C /tmp/base`
  makes `/tmp/base/extension`, so pass `--variant main=/tmp/base/extension
  --variant mine=.` from `extension/`. Without `--variant`, this checkout's
  extension is measured, named `current`. Runs of every variant and mode are
  interleaved: each round rotates the order of the modes, and runs the
  variants of a mode back to back, in turn first and last (A B, then B A).
- `--runs`, `--seconds`: how many runs of each, and how long each records.
- `--profile` saves a sampled CPU profile of the page and the worker next to
  each run (read it with `node bench/profile-summary.js <file>`);
  `--count-events` counts the debugger events and page messages that reach
  the worker; `--keep` keeps the profile, the trace and the saved sessions.
- `--soak --minutes 30` records one page for that long and samples memory
  once a minute, to find leaks.
- `node bench/shots.js` times one step screenshot stage by stage: Chrome's
  capture, then each stage of `src/screenshots.js`, in a worker, as wall
  time and as the CPU time of the processes doing it.

## Scenarios

Pages in `bench/pages/`, served from 127.0.0.1 with their API by
`bench/server.js`, driven by `bench/scenarios.js`: one action a second
(clicks, typing, scrolls, mouse moves), the same in every run.

- `static`: an article of about 4,000 nodes; clicks, a search, scrolls.
- `spa`: a page that never stops changing: 50 cells ten times a second, 30
  rows in and out every half second, a request every 300 ms, toasts,
  CSS-in-JS rules, a 600-node dialog that clicks open and close, route
  changes.
- `console`: 200 console calls a second of every kind, errors with stacks,
  uncaught errors and rejections.
- `json`: a 2 MB JSON answer every 2 s and a 200 KB one every 500 ms.

## What is measured

The machine these numbers come from is shared and often heavily loaded, so
the CPU measures are CPU time, not wall time, and each run records the load
average.

- CPU per process, as the system counts it ("(OS)" columns): the CPU time
  of the page's renderer, the extension's process (its worker, the offscreen
  document, and the threads that encode screenshots and video), the browser
  and the GPU process, from `SystemInfo.getProcessInfo` at the start and the
  end of the scenario, per second between the two. This is the measure to
  read for what recording costs: it counts every thread.
- CPU per thread, from a Chrome trace: thread time (`tdur`) of each
  thread's top-level tasks, counted between `console.timeStamp` marks the
  page puts at the scenario's start and end (a task across a mark by its
  share), per second of the marked span. It tells which thread does the
  work, but it misses some: a worker's own JavaScript, and what it waits on
  in the same task (encoding a canvas), do not all show as tasks in the
  trace, so the worker and the extension process come out several times too
  low there (on `static`, 9 ms/s against 62 ms/s counted by the system).
  "Extension scripts in page" is the thread time of the outermost script
  calls on the page's main thread that run the extension's own scripts
  (rrweb, the step listener, the settle watcher); the page's main thread
  does show them.
- Input, from a probe in the page: how long a click or key waits before its
  first listener runs (input delay), and how long all its listeners take
  ("handler max", which includes the rrweb work a click's DOM changes cause:
  the closest thing to INP the page itself can see), and long animation
  frames' blocking time during the scenario. These are wall-clock times, so
  load moves them too: compare variants run side by side, not numbers from
  different days.
- What starting costs the page, apart: long tasks and long-frame blocking
  from just before `stepcast start` until the scenario begins (the first
  snapshot, the scripts going in), over the same wait in the modes that do
  not record.
- Memory after a forced GC: the page's and the worker's JS heaps; and the
  resident size of the page's renderer, the extension's process, the browser
  process and the native host.
- What reaches the host: messages and bytes a second, by type, and the size
  of the saved session.

Other wall-clock times (`stop ms`, the screenshot stages' wall column) are
medians, and move with the load.

## Baseline

`main` at 2f0c385 (extension 0.1.2, protocol 3, with the replay fix of #40
and the screenshot changes of #34), 25 Dec 2026: Chrome for Testing 160,
Apple Silicon, 3 runs of 15 s each, medians. Load average 27–211 (other
work on the machine). CPU is ms of thread time per second of the marked
scenario; the page's own main-thread time still moves with load, as a
loaded renderer draws fewer frames, so read "extension scripts in page" for
what the extension adds there.

| scenario | mode | page main | ext scripts in page | worker | ext process | browser | GPU | all | handler max ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| static | none | 8.0 | 0 | – | – | 10.0 | 11.1 | 34 | 0.1 |
| static | off | 7.7 | 0 | 0.01 | 0.1 | 6.2 | 11.9 | 40 | 0.1 |
| static | on | 10.8 | 0.9 | 2.1 | 8.7 | 22.4 | 15.2 | 70 | 1.1 |
| static | video | 12.2 | 1.0 | 4.5 | 73.9 | 72.5 | 23.9 | 189 | 4.9 |
| spa | none | 35.6 | 0 | – | – | 10.7 | 19.1 | 86 | 1.6 |
| spa | off | 36.9 | 0 | 0.1 | 0.2 | 12.9 | 18.5 | 90 | 1.0 |
| spa | on | 49.7 | 10.5 | 4.4 | 9.9 | 29.0 | 21.1 | 126 | 7.4 |
| spa | video | 51.7 | 10.7 | 7.4 | 91.4 | 82.2 | 31.4 | 282 | 8.0 |
| console | none | 6.8 | 0 | – | – | 8.4 | 3.6 | 23 | 2.4 |
| console | off | 6.3 | 0 | 0.01 | 0.1 | 8.9 | 3.4 | 22 | 2.6 |
| console | on | 12.6 | 0.6 | 11.1 | 14.0 | 46.5 | 5.0 | 83 | 9.5 |
| console | video | 13.1 | 0.7 | 11.7 | 38.2 | 76.5 | 7.7 | 140 | 9.0 |
| json | none | 8.7 | 0 | – | – | 5.5 | 4.9 | 25 | 0.2 |
| json | off | 9.0 | 0 | 0.01 | 0.1 | 6.7 | 4.6 | 26 | 0.3 |
| json | on | 10.3 | 1.0 | 2.4 | 4.7 | 15.3 | 7.4 | 50 | 0.7 |
| json | video | 11.3 | 1.1 | 4.1 | 33.3 | 58.5 | 9.4 | 119 | 0.7 |

"Ext process" is the worker, the offscreen document and the threads that
encode the video. Long-frame blocking was 0 during every scenario, and so
was the start's (the first snapshot of each page now fits in a frame).

Memory after a GC, the host, and what reaches it:

| scenario | mode | page heap MB | worker heap MB | page RSS MB | ext RSS MB | host RSS MB | host CPU ms/s | host msgs/s | host KB/s | saved MB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| static | none | 0.79 | – | 104 | – | – | – | – | – | – |
| static | off | 0.79 | 0.50 | 112 | 69 | 1.5 | 0 | 0 | 0 | – |
| static | on | 3.29 | 0.69 | 128 | 97 | 4.2 | 0.7 | 2.2 | 43 | 2.0 |
| static | video | 3.29 | 0.85 | 115 | 122 | 3.6 | 1.3 | 3.0 | 92 | 3.5 |
| spa | none | 0.68 | – | 152 | – | – | – | – | – | – |
| spa | off | 0.68 | 0.50 | 148 | 71 | 0.6 | 0 | 0 | 0 | – |
| spa | on | 3.46 | 0.69 | 179 | 113 | 11.3 | 7.3 | 12.2 | 165 | 4.4 |
| spa | video | 3.46 | 0.92 | 151 | 139 | 8.7 | 8.0 | 13.1 | 215 | 6.2 |
| console | none | 0.70 | – | 101 | – | – | – | – | – | – |
| console | off | 0.72 | 0.50 | 103 | 72 | 1.9 | 0 | 0 | 0 | – |
| console | on | 2.22 | 0.67 | 114 | 88 | 5.1 | 14.7 | 336 | 227 | 5.7 |
| console | video | 2.19 | 0.74 | 111 | 124 | 5.0 | 14.7 | 337 | 230 | 5.2 |
| json | none | 0.62 | – | 101 | – | – | – | – | – | – |
| json | off | 0.62 | 0.50 | 97 | 65 | 0.6 | 0 | 0 | 0 | – |
| json | on | 1.80 | 0.68 | 122 | 92 | 5.1 | 1.3 | 9.7 | 9.6 | 0.6 |
| json | video | 1.80 | 0.76 | 117 | 123 | 5.0 | 1.3 | 10.5 | 12.6 | 0.6 |

Host CPU is from ps, to 10 ms, so small values are coarse.

What stands out:

- Loaded but idle (`off`) costs the page nothing measurable. It does keep
  the extension's process alive (about 70 MB resident), as the open
  connection to the host keeps the service worker from being suspended.
- On a busy page, rrweb in the page is most of what recording costs there
  (`spa`: 10.5 ms/s of the extension's scripts on the page's main thread;
  it was 25–31 before #40).
- Elsewhere the step screenshots dominate: the browser encodes a full-size
  Retina JPEG for each, and the worker decodes it, reads its pixels and
  encodes a WebP (`npm run bench:shots`: about 20 ms to read the pixels and
  50–70 ms to encode the WebP, per screenshot).
- A page that logs 200 times a second sends the host one message per call
  (336 a second); the browser's share of that is mostly the debugger events
  themselves, not the native messages (dropping the messages instead of
  sending them saved the browser about 6 ms/s, within the noise).
- A video more than doubles what recording costs the machine: about 65–80
  ms/s more in the extension's process (decoding each screencast frame and
  encoding VP9) and 30–55 ms/s more in the browser (a JPEG per screencast
  frame), even on a page that barely changes.
