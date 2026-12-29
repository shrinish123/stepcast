# Benchmarks

`benches/engine` measures the Rust engine on a synthetic recorded session:
what the host does with each message the extension sends (parse, redact,
store), the report build, the read path the MCP tools use, and the real host
binary fed through its stdin as Chrome feeds it.

```sh
cargo bench --bench engine                                   # 1x and 10x, 3 rounds
cargo bench --bench engine -- --scales 1,10,100 --repeat 5   # 100x writes ~2.7 GB of frames
cargo bench --bench engine -- --phases ingest,report --json results.jsonl
cargo bench --bench engine -- compare a.jsonl b.jsonl        # medians of b against a
benches/ab.sh origin/main 5 --scales 1,10                    # A/B against another commit
STEPCAST_BENCH_NO_REDACT=1 cargo bench --bench engine         # the session recorded with redaction off
STEPCAST_BENCH_WS=1 cargo bench --bench engine               # with 1,500 WebSocket messages a scale
```

`--work DIR` sets where the generated frames and sessions go (by default the
system's temporary folder; the frames of each scale are generated once and
reused). macOS only for now: the phases read their instruction counts from
`proc_pid_rusage` and their peak RSS from `/usr/bin/time -l`.

## The workload

`benches/engine/synth.rs` writes the native messaging frames of one session
from a seeded generator, so a scale always gives the same bytes. Its shape
follows a heavy real session (header sets, JSON bodies, console calls with
previews and stack traces, an rrweb stream of large snapshots and many
mutations), with made-up content. A scale of 1 is:

| what | 1x |
|---|---|
| requests | 600: `requestWillBeSent` with 7–13 headers (a bearer JWT, a cookie, a CSRF token on API calls), an initiator stack, a JSON `postData` on 30% of API calls; then `responseReceived` with 11–12 headers, `loadingFinished` (2% fail) |
| response bodies | 425 `Network.responseBody` events, 10 MB: JSON, scripts, CSS, HTML, base64 images; 70% under 8 KB, 1% up to 1 MB (the panels branch adds these; on main they are dropped unread) |
| console | 1,500 `Runtime.consoleAPICalled` with object previews and 3–12 call frames, 60 `Runtime.exceptionThrown`, 120 `Log.entryAdded` |
| replay | 2 pages: a full snapshot of ~3,000 nodes with a 60 KB stylesheet, then 600 incremental events each (mouse moves, mutations adding subtrees, scrolls, inputs, stylesheet rules), in batches of 10 |
| steps and screenshots | 30 steps, 30 screenshots of 20–45 KB (a fifth `unchanged`) |
| video | 120 pieces of 32 KB |
| total | 4,203 frames, 26.6 MB |

A scale of N is N times as much of each, in one session; credentials change
every 150 requests, so the redactor's memory of secrets grows as in a long
session. At 100x the session passes the host's 1 GiB cap and later events
are dropped, as they would be.

## The phases

Each phase runs in a child process of its own, so its peak RSS is its own.

| phase | what it times |
|---|---|
| parse | reading the frames and parsing each message (`stepcast::json::from_slice::<FromExtension>`) |
| ingest | parse, then `SessionStore::handle` (redact and write), flushing whenever the input buffer is drained, as the host does; per-message latency by kind |
| bodies | `Redactor::redact_body` on every text response body, one redactor for the session |
| report | `report::build` of the ingested session |
| load | `report::read_recording`, the read path of the MCP tools |
| host | the release `stepcast` binary as a native host, the frames on its stdin: ingest and the report it builds at `session-end`, end to end |

## Reading the numbers

The machine these run on is often busy, so wall-clock times are noisy. Each
phase also reports measures that do not depend on the load:

- **Ginstr**: instructions retired by the process during the phase (for
  `host`, the whole process), from the CPU's counters. They include the
  kernel's work for the process, so they still rise a few percent on a very
  busy machine.
- **allocs / MB allocated**: every allocation and the bytes asked for, from a
  counting global allocator in the bench. A `realloc` counts as one
  allocation of its new size (and frees the old one), so a vector grown by
  doubling counts once per growth, and its bytes once per copy.
- **peak heap MB**: the most live heap at once during the phase.
- **peak RSS MB**: `/usr/bin/time -l`'s maximum resident set size of the
  child process.

Compare instructions, allocations and peaks first; compare wall times only
in an interleaved A/B (`benches/ab.sh`), with the load average beside them.

Each result also has a SHA-256 of what the phase wrote (`events.jsonl`,
`replay.jsonl` and `meta.json` for `ingest` and `host`, the redacted bodies,
the report). `compare` shows whether A and B wrote the same bytes: a change
meant only to be faster must keep them the same.

## Baseline

Commit `9237bc3` (main, 25 Dec 2026), M3 Pro, macOS 26.6, load average
85–115 while running (other builds and agents), medians of 5 interleaved rounds:

| scale | phase | wall ms, median (min–max) | load | Ginstr | allocs | MB allocated | peak heap MB | peak RSS MB | input MB/s | items/s | output MB |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1x | parse | 367 (233–1269) | 87 | 1.46 | 923560 | 198.9 | 3.8 | 10 | 72.5 | 11438 | 0.0 |
| 1x | ingest | 2451 (1644–6620) | 87 | 5.31 | 4215176 | 356.1 | 5.1 | 16 | 10.9 | 1715 | 12.8 |
| 1x | bodies | 1123 (728–3577) | 87 | 2.81 | 2596818 | 127.9 | 3.8 | 24 | 7.5 | 323 | 8.4 |
| 1x | report | 243 (175–1390) | 87 | 1.25 | 572602 | 82.9 | 8.1 | 14 | 52.9 | 4 | 8.9 |
| 1x | load | 118 (47–380) | 85 | 0.62 | 525936 | 74.3 | 2.8 | 7 | 49.9 | 3249 | 0.0 |
| 1x | host | 5396 (3004–6043) | 85 | 6.49 | – | – | – | 24 | 4.9 | 779 | 21.8 |
| 10x | parse | 3320 (2414–8816) | 91 | 14.27 | 9248788 | 1945.9 | 3.1 | 13 | 78.8 | 12617 | 0.0 |
| 10x | ingest | 15497 (12372–22854) | 108 | 52.87 | 40510782 | 3433.1 | 5.3 | 20 | 16.9 | 2703 | 127.0 |
| 10x | bodies | 8843 (8503–14873) | 112 | 32.55 | 28768146 | 1150.9 | 8.0 | 108 | 9.0 | 384 | 79.2 |
| 10x | report | 3074 (2813–5964) | 114 | 10.88 | 5461962 | 763.8 | 27.3 | 31 | 41.3 | 0 | 26.8 |
| 10x | load | 1300 (1003–2305) | 110 | 5.83 | 5235194 | 726.9 | 13.5 | 19 | 42.8 | 2403 | 0.0 |
| 10x | host | 22255 (17470–30119) | 110 | 63.10 | – | – | – | 36 | 11.7 | 1882 | 153.8 |

100x, one round (load average 65–108): the session reaches its caps (the
replay stops at 64 MiB, the video at 256 MiB; 952 MB written in all).

| scale | phase | wall ms | load | Ginstr | allocs | MB allocated | peak heap MB | peak RSS MB | input MB/s | output MB |
|---|---|---|---|---|---|---|---|---|---|---|
| 100x | ingest | 265724 | 65 | 443.71 | 331749068 | 31380.9 | 6.1 | 21 | 10.0 | 952.4 |
| 100x | report | 33342 | 97 | 70.33 | 52844793 | 7277.7 | 50.9 | 56 | 28.6 | 47.1 |
| 100x | load | 14125 | 108 | 58.41 | 52362567 | 7210.3 | 24.2 | 29 | 39.5 | 0.0 |
| 100x | host | 217441 | 108 | 507.38 | – | – | – | 56 | 12.2 | 999.5 |

The `bodies` phase's RSS is mostly the bench holding every body in memory
before it starts; its peak heap is the redactor's.

Per-message latency in the ingest phase, µs (p50 / p99 / max, medians over rounds):

| scale | kind | p50 | p99 | max |
|---|---|---|---|---|
| 1x | cdp body | 0 | 50 | 843 |
| 1x | cdp console | 70 | 15207 | 139287 |
| 1x | cdp network | 46 | 9643 | 100712 |
| 1x | replay | 343 | 42542 | 51995 |
| 1x | shot | 5526 | 36591 | 36591 |
| 1x | video | 42 | 2274 | 9821 |
| 1x | session-end | 37724 | 37724 | 37724 |
| 10x | cdp body | 0 | 43 | 2096 |
| 10x | cdp console | 70 | 1138 | 148272 |
| 10x | cdp network | 45 | 1625 | 188762 |
| 10x | replay | 375 | 49937 | 182553 |
| 10x | shot | 3488 | 27076 | 67915 |
| 10x | video | 38 | 669 | 18891 |
| 10x | session-end | 22504 | 22504 | 22504 |

Tails above a millisecond are mostly the machine's load (the process waiting
for a CPU); p50s and instruction counts are the figures to compare.

What the baseline says:

- Memory is bounded: the peak of live heap during ingest stays at about 5 MB
  from 1x to 10x, and the host's RSS at 24–36 MB.
- Parsing costs about 55 instructions per input byte and one allocation per
  30 bytes: messages are read into `serde_json::Value`s, through serde's
  buffering of internally tagged enums.
- Redaction is most of the rest. Short strings are the costly case: every
  string in an event goes through the whole text pipeline (about 5,000
  instructions for `"123"`, 50,000 for a URL in text), so a console call
  with call frames costs ~780,000 instructions and a response's header map
  ~180,000.
- Response bodies, once the panels branch stores them, cost ~270
  instructions per byte to redact, the most per byte of anything here.
- Each screenshot is written and `fsync`ed on the main loop (3.5–5.5 ms p50).
- Reading a session back (report, MCP) parses every record whole, about
  100 instructions per byte of `events.jsonl`, though the model keeps little
  of most records.

## After the first optimizations

The stack of PRs on top of the benchmarks (text pipeline, direct parsing,
copy-free URLs and headers, write buffers, query keys and header names)
against the baseline above, medians of 3 interleaved rounds, load average
57–146. Every output is byte-identical to the baseline's.

| scale | phase | Ginstr | allocs | MB allocated | peak heap MB |
|---|---|---|---|---|---|
| 1x | parse | 1.48 → 1.30 (−12%) | 924 k → 773 k (−16%) | 199 → 129 (−35%) | 3.8 → 4.5 |
| 1x | ingest | 5.35 → 3.09 (−42%) | 4.22 M → 1.54 M (−63%) | 356 → 228 (−36%) | 5.1 → 6.8 |
| 1x | bodies | 3.10 → 1.75 (−44%) | 2.60 M → 0.74 M (−72%) | 128 → 69 (−46%) | 3.8 → 3.2 |
| 1x | report | 1.26 → 1.17 (−7%) | 573 k → 504 k (−12%) | 83 → 59 (−29%) | 8.1 → 8.1 |
| 1x | load | 0.62 → 0.54 (−13%) | 526 k → 458 k (−13%) | 74 → 50 (−32%) | 2.8 → 2.8 |
| 1x | host | 6.51 → 4.22 (−35%) | | | |
| 10x | parse | 14.42 → 12.72 (−12%) | 9.25 M → 7.73 M (−16%) | 1,946 → 1,222 (−37%) | 3.1 → 3.8 |
| 10x | ingest | 53.36 → 31.61 (−41%) | 40.5 M → 14.6 M (−64%) | 3,433 → 2,124 (−38%) | 5.3 → 7.3 |
| 10x | bodies | 35.23 → 19.84 (−44%) | 28.8 M → 7.83 M (−73%) | 1,151 → 597 (−48%) | 8.0 → 8.5 |
| 10x | report | 11.00 → 10.14 (−8%) | 5.46 M → 4.78 M (−12%) | 764 → 522 (−32%) | 27.3 → 27.3 |
| 10x | load | 5.89 → 5.08 (−14%) | 5.24 M → 4.55 M (−13%) | 727 → 485 (−33%) | 13.5 → 13.5 |
| 10x | host | 63.69 → 41.60 (−35%) | | | |

Wall time in the same rounds (noisy at this load): the host at 1x 7.7 s →
3.0 s, at 10x 55.5 s → 41.7 s. The peak heap during ingest grows by about
2 MB: the frame and line buffers kept between messages and the caches of
what the rules say about keys and header names (bounded at 4,096 each).

Per call on a fresh redactor, in instructions:

| input | before | after |
|---|---|---|
| `redact_text("123")` | 5,342 | 970 |
| `redact_text("fetchData3")` | 8,462 | 1,360 |
| `redact_text` of a user agent | 17,128 | 6,303 |
| `redact_url` of a script URL | 20,422 | 6,075 |
| `redact_url` with three query parameters | 56,739 | 15,675 |
| `redact_json` of one stack frame | 58,627 | 16,723 |
| `redact_headers` of 11 response headers | 181,132 | 55,252 |

Where the time goes now, at 1x: parsing ~1.3 G instructions (the replay
batches 0.3 G, the response bodies' long strings 0.3 G, console calls
0.2 G, video pieces 0.1 G); redaction
~1.6 G: the replay 0.59 G, console calls with their stack frames 0.43 G,
`requestWillBeSent` 0.39 G, `responseReceived` 0.10 G; serializing the
records 0.15 G. Reading a session back costs ~0.5 G, mostly parsing
records whole, and the report gzips its replay with miniz_oxide at level 6.
