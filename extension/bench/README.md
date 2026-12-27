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
`STEPCAST_HOME` are removed when the run ends, unless `--keep`; a benchmark
stopped by a signal or killed leaves the folders of the run it was in under
`--out`. The benchmark talks to Chrome over `--remote-debugging-pipe`, so a
browser (and with it its host) exits with the benchmark however that ends,
`kill -9` included.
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
- `frames` (not in the default list; name it in `--scenarios`): a page
  whose requests and console messages come from a frame on another site
  (served by a second server, as `localhost`, so it runs in a process of
  its own) with a worker of its own, a dedicated worker, a shared worker and
  a service worker (the last two are said not recorded). Each
  makes three requests and three console calls every 500 ms, with secrets
  in their URLs, headers, bodies, responses, console messages and errors
  (`SECRET_<context>_<where>_7f3a9c21`), so a kept session (`--keep`) can
  be searched for any that got through.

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
  low there (on `static` in the baseline below, 7.7 ms/s against 51.4 ms/s
  counted by the system).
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
- Memory after a forced GC: the page's and the worker's JS heaps; the page
  renderer by allocator (Blink's heap, PartitionAlloc), from a memory-infra
  dump; and the resident size of the page's renderer, the extension's
  process, the browser process and the native host (on macOS, memory
  compression makes resident size an unreliable measure of growth).
- What reaches the host: messages and bytes a second, by type, and the size
  of the saved session.

Other wall-clock times (`stop ms`, the screenshot stages' wall column) are
medians, and move with the load.

## Baseline

`main` at 6a64c74 (extension 0.1.3, protocol 4), 25 Dec 2026, before the
response-body cap below: Chrome for Testing 160, Apple Silicon, 3 runs of
15 s each (2 for `json on`, one run lost to a cleanup error since fixed),
medians. Load average 37–220 (other work on the machine).

CPU in ms per second, per process as the system counts it, and the
extension's scripts on the page's main thread from the trace:

| scenario | mode | page | ext scripts in page | ext process | browser | GPU | all | handler max ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| static | none | 18.0 | 0 | – | 12.6 | 19.8 | 52 | 0.4 |
| static | off | 19.2 | 0 | 0.4 | 13.6 | 20.8 | 61 | 0.4 |
| static | on | 23.2 | 1.0 | 51.4 | 33.7 | 25.4 | 138 | 0.7 |
| static | video | 24.8 | 1.2 | 111 | 83.5 | 39.3 | 262 | 1.6 |
| spa | none | 64.0 | 0 | – | 25.0 | 35.0 | 138 | 1.4 |
| spa | off | 57.4 | 0 | 0.6 | 25.7 | 33.2 | 123 | 6.2 |
| spa | on | 81.3 | 13.1 | 56.6 | 43.1 | 36.7 | 223 | 14.6 |
| spa | video | 84.5 | 14.1 | 136 | 99.5 | 52.8 | 385 | 14.3 |
| console | none | 11.8 | 0 | – | 15.7 | 8.8 | 40 | 2.4 |
| console | off | 11.1 | 0 | 0.3 | 17.2 | 11.7 | 55 | 2.0 |
| console | on | 22.5 | 1.0 | 41.5 | 73.1 | 13.2 | 153 | 10.0 |
| console | video | 19.1 | 0.7 | 66.3 | 102 | 18.6 | 221 | 8.5 |
| json | none | 17.1 | 0 | – | 11.3 | 14.3 | 61 | 0.2 |
| json | off | 16.4 | 0 | 0.3 | 11.1 | 13.8 | 59 | 0.2 |
| json | on | 20.5 | 1.1 | 15.0 | 20.0 | 15.5 | 88 | 0.6 |
| json | video | 20.4 | 1.1 | 44.2 | 60.9 | 19.2 | 152 | 0.5 |

"All" includes the trace the benchmark itself records, the same in every
mode. "Ext process" is the extension's worker, offscreen document and the
threads that encode screenshots and video; the trace showed only 7.7 of
its 51.4 ms/s on `static`.

Memory after a GC, the host, and what reaches it:

| scenario | mode | page heap MB | worker heap MB | ext RSS MB | host RSS MB | host CPU ms/s | host msgs/s | host KB/s | saved MB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| static | off | 0.79 | 0.51 | 69 | 0.7 | 0 | 0 | 0 | – |
| static | on | 3.34 | 1.20 | 97 | 3.4 | 0.7 | 2.2 | 43 | 2.1 |
| static | video | 3.34 | 1.36 | 145 | 5.3 | 0.7 | 3.1 | 100 | 3.7 |
| spa | off | 0.68 | 0.51 | 63 | 0.6 | 0 | 0 | 0 | – |
| spa | on | 3.50 | 1.35 | 104 | 7.2 | 6.0 | 12.3 | 168 | 4.7 |
| spa | video | 3.44 | 1.11 | 162 | 9.6 | 6.6 | 13.1 | 214 | 6.6 |
| console | off | 0.71 | 0.51 | 76 | 1.8 | 0 | 0 | 0 | – |
| console | on | 2.41 | 0.75 | 85 | 4.8 | 10.6 | 334 | 226 | 7.2 |
| console | video | 2.24 | 0.81 | 131 | 5.2 | 10.0 | 336 | 229 | 5.6 |
| json | off | 0.62 | 0.51 | 77 | 1.8 | 0 | 0 | 0 | – |
| json | on | 1.86 | 0.74 | 90 | 4.6 | 0.7 | 9.7 | 9.5 | 0.6 |
| json | video | 1.87 | 0.82 | 127 | 5.2 | 0.7 | 10.6 | 13.1 | 0.7 |

Without the extension the page heaps are those of `off`. Host CPU is from
ps, to 10 ms.

### The page's memory over a long recording

memory-infra dumps of the page's renderer one minute into a recording and
4–8 minutes later, one recording each (the "page Blink heap" and "page
PartitionAlloc" columns of a run, or of each minute of a `--soak`, read the
same dump):

| page, minutes | without the extension | recording, main | recording, bodies capped at 64 MiB / 1 MiB | Network domain off | Network domain reset each minute |
| --- | --- | --- | --- | --- | --- |
| json, PartitionAlloc, 1 → 5 | 1.5 → 1.8 MB | 116 → 213 MB | 47 → 78 MB | – | – |
| spa, Blink heap growth in 8 | +13 MB | +25 to +33 MB | +29 MB (16 MiB / 2 MiB) | +18 MB | +16 MB |
| spa, PartitionAlloc growth in 8 | −0.5 MB | +4.6 to +6.2 MB | +4.9 MB (16 MiB / 2 MiB) | +0.4 MB | +0.3 MB |

- With the Network domain on, the page's renderer kept the body of every
  response, up to Chrome's default buffer of hundreds of MB: 213 MB after
  5 minutes of a page fetching 2 MB of JSON every 2 s. The recorder now caps
  it at 64 MiB in all and 1 MiB a body (78 MB on that page, where the 2 MB
  answers are no longer kept); 64 MiB holds a burst of large bodies until
  they are read, where 16 MiB lost some (the spa rows were measured at
  16 MiB / 2 MiB, which the Blink heap growth does not depend on).
- The Network domain also keeps a record of every request until the page
  navigates: about 1.5 MB a minute more of Blink's heap on a page that
  makes three requests a second and never navigates. Only switching the
  domain off and on again clears it, which can lose a request that starts
  in between; not done. Turning off the Runtime, Log or Page domain, rrweb
  or the step listener changed nothing measurable.
- Resident size on macOS hides all of this under memory compression; read
  the allocators.

### What stands out

- Loaded but idle (`off`) costs nothing measurable. It does keep the
  extension's process alive (about 70 MB resident), as the open connection
  to the host keeps the service worker from being suspended.
- Recording roughly doubles what the machine spends on a page (`static`: 52
  → 138 ms/s in all). The extension's own process is most of it, then the
  browser.
- On a busy page, rrweb on the page's main thread is what recording costs
  the page itself (`spa`: 13 ms/s).
- The step screenshots are most of the extension process's CPU. Per
  screenshot sent (`npm run bench:shots`, CPU time): Chrome's capture about
  28 ms (browser, GPU), decoding and reading the capture about 30 ms, and
  the WebP encode 44–51 ms; a JPEG at the same quality would take 3–4 ms,
  at 2–2.4 times the size (58 KB against 103 KB on `static`). A screenshot
  that shows nothing new is not encoded.
- A page that logs 200 times a second sends the host one message per call
  (334 a second); the browser's share of that is mostly the debugger events
  themselves, not the native messages.
- A video more than doubles the cost again: about 60–80 ms/s more in the
  extension's process (decoding each screencast frame, encoding VP9) and
  30–55 ms/s more in the browser (a JPEG per screencast frame).

### Frames on other sites and workers

What recording a page's frames on other sites and its dedicated workers
costs (issue #7: the recorder follows them as child sessions of the tab's,
within the limits of `src/child-limits.js`), against `main` (1e956f6),
which recorded none of them. 27 Dec 2026, Chrome for Testing 160, 3 runs
of 15 s each, medians [min–max], load average 58–100. On `frames` main
records about 110 console messages in all (Chrome's copy of the dedicated
worker's console in the page's Log, with 40–48 `console.log('password',
pw)` values unmasked in it, issue #86) and nothing else of the frame or
the workers. The service and shared workers are said not recorded.

| scenario | variant | ext process CPU (OS) ms/s | worker CPU ms/s | browser CPU (OS) ms/s | all CPU (OS) ms/s | host CPU ms/s | host msgs/s | host KB/s | worker heap MB | ext RSS MB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| frames | main | 16.1 [15.7–16.8] | 1.13 | 30.9 [30.6–33.7] | 110 [101–111] | 0.66 | 7.8 | 4.3 | 0.81 | 120 |
| frames | children | 33.2 [26.8–33.4] | 8.21 | 54.6 [51.6–57.3] | 151 [149–154] | 5.98 | 65.9 | 54.9 | 1.05 | 109 |
| static | main | 52.8 [50.7–69.8] | 2.20 | 33.2 [32.0–37.1] | 151 [138–189] | 0 | 2.2 | 43 | 1.26 | 114 |
| static | children | 55.4 [51.0–61.6] | 2.22 | 32.0 [24.8–34.5] | 144 [134–178] | 0.66 | 2.2 | 43 | 1.30 | 108 |

- On `frames` the extension records about 58 more events a second (the
  frame's, its worker's and the page's worker's requests, bodies and
  console calls, within their limits), for about 17 ms/s more in the
  extension's process and 24 ms/s more in the browser.
- On `static`, which has no frame on another site and no worker, what
  reaches the host is the same, and the CPU ranges overlap.
- An ad-heavy page (six ad frames each with an ad frame inside, a chatty
  service worker controlling the page, a worker; 3 minutes) went from
  29.6 host messages a second and 1.27 MB of events a minute on main to
  234 and 15 MB with children recorded in full, which held up the stop
  past the CLI's 30 s and left out all but one of the page's own bodies.
  With the limits it is about 73 messages a second and 3.6 MB a minute,
  the stop takes 0.9–2.5 s, and the page's bodies (1141 of 1141) and
  screenshots are as on main.
- Each child session has its own buffer of response bodies in Chrome,
  capped as the tab's (64 MiB in all, 1 MiB a body); the recorder follows
  48 frames and 16 workers at most, and the host saves 128 MiB of their
  events at most.
