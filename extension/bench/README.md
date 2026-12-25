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
`STEPCAST_HOME` are removed when it ends, unless `--keep`; the browsers (and
with them their hosts) are killed however the benchmark ends. Recording starts and stops with
the CLI (`stepcast start --match`, `stepcast stop`), as an agent would.

Options:

- `--scenarios static,spa,console,json` and `--modes none,off,on,video`:
  `none` is Chrome without the extension, `off` the extension loaded and
  connected but not recording, `on` recording, `video` recording with
  `--video` (a screencast).
- `--variant name=dir`, more than once, compares extension folders, e.g. a
  copy of `main` (`git archive origin/main extension | tar -x -C /tmp/base`)
  against this checkout. Runs of every variant and mode are interleaved, and
  each round of runs rotates their order.
- `--runs`, `--seconds`: how many runs of each, and how long each records.
- `--profile` saves a sampled CPU profile of the page and the worker next to
  each run (read it with `node bench/profile-summary.js <file>`);
  `--count-events` counts the debugger events and page messages that reach
  the worker; `--keep` keeps the profile, the trace and the saved sessions.
- `--soak --minutes 30` records one page for that long and samples memory
  once a minute, to find leaks.
- `node bench/shots.js` times one step screenshot stage by stage: Chrome's
  capture, then each stage of `src/screenshots.js`, in a worker.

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
the CPU measures are ones load inflates the least, and each run records the
load average. The scenario is marked in the trace (`console.timeStamp` in
the page when it starts and ends); only what ran between the marks counts,
a task across a mark by its share, and rates are per second of the marked
span.

- CPU as thread time (`tdur` of each thread's top-level tasks in a Chrome
  trace), per second of the scenario: the page's main thread, its whole
  renderer, the extension's service worker, the offscreen document (the
  extension process's main thread), the browser process and the GPU process.
  "Extension scripts in page" is the thread time of the outermost script
  calls on the page's main thread that run the extension's own scripts
  (rrweb, the step listener, the settle watcher).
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

Other wall-clock times (the screenshot stages, `stop ms`) are medians, and
move with the load.

## Baseline

`main` at 9237bc3 (extension 0.1.1), 25 Dec 2026: Chrome for Testing 160,
Apple Silicon, 3 runs of 15 s each, median [lowest–highest]. The machine's
load average was 75–380 throughout (other work), which is why the CPU
measures are thread time; the page's own main-thread time still moves with
load, as a loaded renderer draws fewer frames, so read "extension scripts in
page" for what the extension adds there.

CPU, ms of thread time per second, and input:

| scenario | mode | page main | extension scripts in page | worker | browser | all processes | handler max ms | LoAF blocking ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| static | none | 9.1 | 0 | – | 8.5 | 39 | 0.1 | 0 |
| static | off | 9.5 | 0 | 0.2 | 12.6 | 45 | 0.2 | 0 |
| static | on | 12.5 | 1.2 | 2.9 | 28.2 | 83 | 6.1 | 83 |
| spa | none | 51.9 | 0 | – | 15.2 | 113 | 0.8 | 0 |
| spa | off | 65.0 | 0 | 0.3 | 16.4 | 148 | 1.2 | 0 |
| spa | on | 76.2 | 27.7 | 5.4 | 29.6 | 161 | 36.6 | 21.7 |
| console | none | 9.3 | 0 | – | 13.0 | 33 | 3.4 | 0 |
| console | off | 8.5 | 0 | 0.1 | 12.2 | 33 | 2.5 | 0 |
| console | on | 13.4 | 0.7 | 15.4 | 54.7 | 101 | 12.2 | 0 |
| json | none | 11.0 | 0 | – | 7.9 | 40 | 0.3 | 0 |
| json | off | 9.8 | 0 | 0.1 | 6.8 | 32 | 0.3 | 0 |
| json | on | 11.7 | 1.1 | 3.0 | 17.1 | 58 | 0.7 | 0 |

Memory after a GC, and what reaches the host:

| scenario | mode | page heap MB | worker heap MB | page RSS MB | extension RSS MB | host msgs/s | host KB/s | saved MB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| static | none | 0.79 | – | 108 | – | – | – | – |
| static | off | 0.79 | 0.50 | 104 | 69 | 0.07 | 0 | – |
| static | on | 3.29 | 0.68 | 113 | 81 | 2.2 | 44 | 2.0 |
| spa | none | 0.68 | – | 119 | – | – | – | – |
| spa | off | 0.69 | 0.50 | 130 | 70 | 0.07 | 0 | – |
| spa | on | 3.42 | 0.68 | 158 | 80 | 12.1 | 169 | 5.3 |
| console | none | 0.72 | – | 101 | – | – | – | – |
| console | off | 0.72 | 0.50 | 100 | 73 | 0.07 | 0 | – |
| console | on | 2.49 | 0.67 | 107 | 80 | 333 | 225 | 7.9 |
| json | none | 0.62 | – | 100 | – | – | – | – |
| json | off | 0.62 | 0.50 | 102 | 73 | 0.07 | 0 | – |
| json | on | 2.03 | 0.67 | 122 | 92 | 9.7 | 9.6 | 0.6 |

Host traffic is counted while the scenario runs (a second set of 3 runs;
the session's saved size covers it from start to stop).

With video (`--video`, filmed with the debugger's screencast, as for a
recording an agent starts), against recording without it, ms of thread time
per second:

| scenario | mode | worker | extension process | browser | GPU | all processes | extension RSS MB | host KB/s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| static | on | 2.6 | 10.4 | 26.1 | 17.2 | 78 | 88 | 44 |
| static | video | 4.6 | 80.4 | 76.9 | 25.0 | 201 | 140 | 104 |
| spa | on | 5.0 | 11.2 | 30.0 | 24.0 | 159 | 85 | 169 |
| spa | video | 8.4 | 102 | 90.5 | 34.2 | 318 | 136 | 212 |
| json | on | 2.9 | 5.4 | 16.3 | 7.2 | 51 | 93 | 9.6 |
| json | video | 4.8 | 46.8 | 56.5 | 11.3 | 139 | 121 | 13.6 |

"Extension process" is the worker, the offscreen document and the threads
that encode the video (VP9, in software); in the browser, most of the video's
share is encoding each screencast frame as a JPEG.

What stands out:

- Loaded but idle (`off`) costs the page nothing measurable. It does keep
  the extension's process alive (about 70 MB resident), as the open
  connection to the host keeps the service worker from being suspended.
- On a busy page, rrweb in the page is most of what recording costs there
  (`spa`: 27.7 ms/s of the extension's scripts on the page's main thread),
  and the DOM changes a click causes are recorded inside that click: the
  dialog opening held its click for 36.6 ms against 0.8 ms without the
  extension. `static`'s 83 ms of long-frame blocking is the first snapshot of
  its 4,000 nodes.
- Elsewhere the step screenshots dominate: the browser encodes a full-size
  Retina JPEG for each, and the worker decodes it, reads its pixels and
  encodes a WebP (`npm run bench:shots`: about 20 ms to read the pixels and
  60 ms to encode the WebP, per screenshot).
- A page that logs 200 times a second sends the host one message per call
  (333 a second); the browser's share of that is mostly the debugger events
  themselves, not the native messages.
- A video more than doubles what recording costs the machine: about 70 ms/s
  more in the extension's process (VP9) and 50 ms/s more in the browser
  (a JPEG per screencast frame), even on a page that barely changes.
