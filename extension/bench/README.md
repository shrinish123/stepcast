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

- `node bench/replay-fidelity/run.js --ext DIR --host BIN --url URL --out DIR
  [--limited] [--fixture]` records one page with the extension in `DIR` and
  the host `BIN`, renders the report's replay at its end, and compares it
  with a screenshot of the live page taken just before the recording
  stopped: `result.json` (the share of pixels that differ, the assets the
  replay carries and their size, the report's size), `live.png` and
  `replay.png`. `--limited` records without the debugger (the copy of the
  extension it runs is refused it). `node bench/replay-fidelity/server.js`
  serves its fixture, a page on 127.0.0.1:8601 whose stylesheet, web font
  and images come from localhost:8602 with no CORS headers, with CSS-in-JS
  rules, adopted stylesheets and a shadow-DOM component, some of them
  changed while it records (`--fixture` calls its `lateChanges()`); `FONT`
  names a TrueType file for its web font.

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
  in between, and loses the bodies of those still under way (long polls,
  streamed answers, slow uploads); not done. A smaller body buffer made
  no measurable difference to the footprint: on a page making 5 requests
  a second for 240 s (no video, 3 runs each), the page renderer's peak
  footprint was 107 MB [109, 106, 107] with the 64 MiB buffer and 108 MB
  [109, 108, 105] with 2 MiB, 101 and 103 MB at the end. Both level off at
  about 100 MB from 30 s because of the MutationObserver in the
  extension's isolated world (see below), which outweighs the records;
  the records' own growth is in the Blink heap rows above. Turning off the Runtime, Log or Page domain, rrweb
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
within the budgets of `src/child-limits.js`), against `main`, which
recorded none of them. 27 Dec 2026, an Embody Linux machine (4 cores,
Chrome for Testing 159), 3 runs of 15 s each, medians [min–max], machine
otherwise idle. The extension process's own CPU (OS) column is not
measured on Linux, so the worker's (from the trace) stands in. On `frames`
main records Chrome's text copy of the dedicated worker's console in the
page's Log (in these runs, before #94 masked such copies, with 38
`console.log('password', pw)` values in it) and nothing else of the frame
or the workers. The service and shared workers are said not recorded.

| scenario | variant | worker CPU ms/s | browser CPU (OS) ms/s | all CPU (OS) ms/s | host msgs/s | host KB/s | worker heap MB |
| --- | --- | --- | --- | --- | --- | --- | --- |
| frames | main | 1.93 [1.89–1.94] | 36.7 [35.3–37.3] | 70.0 [66.7–70.7] | 7.8 | 4.3 | 0.79 |
| frames | children | 15.7 [15.6–16.1] | 60.0 [59.3–60.7] | 90.0 [88.7–91.3] | 98.5 | 79.8 | 1.02 |
| static | main | 4.51 [4.45–4.60] | 36.0 [35.3–36.7] | 91.3 [91.3–92.0] | 2.2 | 43.5 | 1.29 |
| static | children | 4.67 [4.58–4.70] | 36.7 [36.0–37.3] | 92.0 [90.7–94.7] | 2.2 | 43.5 | 1.32 |

- On `frames` the extension records about 90 more events a second (the
  frame's, its worker's and the page's worker's requests, bodies and
  console calls, within their budgets): about 14 ms/s more in the worker
  and 23 ms/s more in the browser, which sends the debugger events.
- On `static`, which has no frame on another site and no worker, nothing
  differs.
- Each child has budgets of its own for console messages (10 a second,
  64 KiB), requests (4 a second) and their bodies (one read at a time,
  8 MiB in all), and its fair share of the children active in the last
  5 s (30 messages, 12 requests, 256 KiB a second). Errors, failed
  assertions, exceptions and failed requests are kept beyond those, 10 a
  second each. A worker's lines its budget left out keep their copies in
  the page's Log, all of them for the page's own worker. One far
  over its console budget has its console turned off at the source; one
  over its request budget for 3 s running is let go of, but never the
  page's own worker.
  The recorder follows 48 frames and 16 workers at most, and the host saves
  128 MiB of their events at most.

### What a video costs in memory

Where the memory of a recording with `--video` goes, and what VP8 instead
of VP9 saves. 28 Dec 2026, Apple Silicon, Chrome for Testing 160, headless,
the machine heavily loaded (load average 40–160). The page adds 40 nodes
and drops as many every 100 ms, fetches every 200 ms (2 KB answers) and
logs every 300 ms, for 40 s; the CLI starts and stops the recording, as an
agent would. Footprint is the per-process `MEM` column of `top` (physical
footprint), sampled every 2 s, at its peak. Resident size moved by up to
230 MB between runs of the same thing with the system's memory
compression, so it is only listed. Allocators are a memory-infra dump at
the end of the run, after a GC.

Each process, with one part of the recording off at a time (MB, the
range over the runs):

| process | no extension | recording, no video | video, VP9 (main) | video, VP8 |
| --- | --- | --- | --- | --- |
| extension (worker, offscreen document), malloc | – | 13–14 | 114–115 | 60–62 |
| extension, peak footprint | – | 39–59 | 142–147 | 112–121 |
| GPU: gpu + IOSurface + IOAccelerator | 71–76 | 72–77 | 96–113 | 97–113 |
| page renderer: malloc + Blink + V8 + PartitionAlloc | 29–31 | 46–48 | 42–48 | 46–48 |
| page renderer, peak footprint | 50–61 | 106–109 | 108–109 | 105–109 |

- The video encoder is most of it: Chrome's VP9 encoder holds about
  100 MB in the extension's process for a 1280 × 600 video, VP8's about
  47 MB. It does not depend on what the page does: encoding the same frame
  over and over held as much. With a 960-pixel-wide video the whole
  extension process held 84 MB with VP9 (about 114 MB at 1280), so it grows
  with the size; the size is left as it is.
- The GPU process holds 25–40 MB more while the screencast runs, the same
  whatever the document does with the frames (decoded with `ImageDecoder`
  instead of `createImageBitmap`, or not encoded at all).
- The page's renderer holds about 15 MB more after a GC, but its footprint
  grows by about 1.6 MB a second while recording, to about 108 MB after
  40 s, where without the extension the page's garbage is given back as it
  goes (50–61 MB). Turning off the Network domain, the Runtime and Log
  domains, the step listener, the response bodies or the screenshots, one
  at a time, changed nothing. Turning off rrweb seemed to take about 17 MB
  off that peak, but that was the 40 s window (no full GC had run yet): in
  120 s runs the page's footprint settles at about 105 MB with rrweb and
  about 97 MB with only the step listener's field watcher, against about
  50 MB with neither. Any MutationObserver over the document in the
  extension's isolated world keeps Blink's heap at 40–58 MB (an empty
  callback does as much), where the page's own observer lets Chrome give
  the memory back after its first full GC: Chrome's behaviour, which
  stepcast cannot avoid while rrweb records. In a 300 s recording the
  footprint levels off at 99–110 MB from about 45 s: not a leak.

Before and after, three runs each (main and VP8 interleaved), medians [runs]:

| | no extension | main (VP9) | VP8 |
| --- | --- | --- | --- |
| all processes, peak footprint, MB | 405 [399, 405, 410] | 630 [625, 630, 632] | 605 [599, 605, 607] |
| extension process, peak footprint, MB | – | 145 [142, 145, 146] | 114 [112, 114, 121] |
| extension process, malloc at the end, MB | – | 114.6 [113.7, 114.6, 114.9] | 61.9 [61.5, 61.9, 62.2] |
| all processes, peak resident size, MB | 810 [701, 810, 929] | 936 [931, 936, 940] | 992 [876, 992, 1045] |
| CPU of all processes, s | 2.7 [2.54, 2.7, 3.2] | 8.8 [8.67, 8.8, 8.93] | 8.92 [8.87, 8.92, 9.01] |
| video, KB | – | 946 [872, 946, 1,070] | 1,123 [1,123, 1,123, 1,126] |

Every recording of both recorded the same: all 211 requests with their
bodies, all 142 console lines, the 4 steps, 6 screenshots and the video
(215–225 frames, 1280 × 600).
