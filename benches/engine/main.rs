//! Benchmarks of stepcast's engine: what the host does with each message
//! (parse, redact, store), the report build, the MCP read path, and the
//! real host binary fed through its stdin. See BENCHMARKS.md.
//!
//! `cargo bench --bench engine -- [--scales 1,10] [--repeat 5] [--phases ...]
//! [--work DIR] [--json FILE]`, and `-- compare A.json B.json` for an A/B.
//!
//! Each phase runs in a child process of its own, under `/usr/bin/time -l`,
//! so its peak RSS is its own. Timings on a busy machine are noisy: the
//! phases also count instructions retired, allocations and the peak of live
//! heap, which do not depend on the load.

mod synth;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;
use stepcast::host::framing::{self, Framed};
use stepcast::host::store::SessionStore;
use stepcast::protocol::FromExtension;

/// Counts every allocation, the bytes asked for, and the peak of live heap.
struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            grew(layout.size() as u64);
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            grew(layout.size() as u64);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        LIVE.fetch_sub(layout.size() as u64, Relaxed);
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, new_size) };
        if !q.is_null() {
            LIVE.fetch_sub(layout.size() as u64, Relaxed);
            grew(new_size as u64);
        }
        q
    }
}

fn grew(size: u64) {
    ALLOCS.fetch_add(1, Relaxed);
    ALLOCATED.fetch_add(size, Relaxed);
    let live = LIVE.fetch_add(size, Relaxed) + size;
    PEAK.fetch_max(live, Relaxed);
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Instructions retired by this process so far (Apple's rusage v4).
/// Fails rather than report a count of 0 that would read as a result.
fn instructions() -> u64 {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: proc_pid_rusage fills at most the struct it is given.
        let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V4,
                (&raw mut info).cast::<libc::rusage_info_t>(),
            )
        };
        assert_eq!(
            ok,
            0,
            "proc_pid_rusage failed: {}",
            std::io::Error::last_os_error()
        );
        info.ri_instructions
    }
    #[cfg(not(target_os = "macos"))]
    panic!("the engine benchmarks count instructions with proc_pid_rusage, which only macOS has")
}

/// What one run of one phase measured.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Measure {
    phase: String,
    scale: usize,
    wall_ms: f64,
    instructions: u64,
    allocs: u64,
    allocated: u64,
    peak_heap: u64,
    /// From `/usr/bin/time -l`, for the whole child process.
    max_rss: u64,
    /// Bytes read, for throughput.
    input_bytes: u64,
    /// Messages or records handled.
    items: u64,
    /// What the phase wrote: events.jsonl + replay.jsonl, or the report.
    output_bytes: u64,
    /// Per-message latency by message kind, in microseconds: p50, p99, max.
    #[serde(default)]
    latency: BTreeMap<String, [f64; 3]>,
    load_average: f64,
    /// SHA-256 of what the phase wrote (the session's events, replay and
    /// meta, the redacted bodies, the report), so an A/B shows whether a
    /// change kept the output byte for byte.
    #[serde(default)]
    digest: String,
}

/// Counters at the start of a phase.
struct Start {
    at: Instant,
    instructions: u64,
    allocs: u64,
    allocated: u64,
    live: u64,
}

impl Start {
    fn now() -> Self {
        PEAK.store(LIVE.load(Relaxed), Relaxed);
        Self {
            at: Instant::now(),
            instructions: instructions(),
            allocs: ALLOCS.load(Relaxed),
            allocated: ALLOCATED.load(Relaxed),
            live: LIVE.load(Relaxed),
        }
    }

    fn finish(self, phase: &str, scale: usize) -> Measure {
        Measure {
            phase: phase.into(),
            scale,
            wall_ms: self.at.elapsed().as_secs_f64() * 1000.0,
            instructions: instructions().saturating_sub(self.instructions),
            allocs: ALLOCS.load(Relaxed) - self.allocs,
            allocated: ALLOCATED.load(Relaxed) - self.allocated,
            peak_heap: PEAK.load(Relaxed).saturating_sub(self.live),
            load_average: load_average(),
            ..Measure::default()
        }
    }
}

fn load_average() -> f64 {
    let mut avg = [0f64; 3];
    // SAFETY: getloadavg writes at most the 3 values asked for.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) };
    if n >= 1 { avg[0] } else { 0.0 }
}

const SESSION: &str = "bench-session";

fn kind_of(msg: &FromExtension) -> &'static str {
    match msg {
        FromExtension::Cdp { method, .. } => match method.as_str() {
            "Network.responseBody" => "cdp body",
            m if m.starts_with("Network.") => "cdp network",
            m if m.starts_with("Runtime.") || m.starts_with("Log.") => "cdp console",
            _ => "cdp other",
        },
        FromExtension::Replay { .. } => "replay",
        FromExtension::Shot { .. } => "shot",
        FromExtension::VideoChunk { .. } => "video",
        FromExtension::SessionEnd { .. } => "session-end",
        _ => "other",
    }
}

fn percentiles(mut v: Vec<f64>) -> [f64; 3] {
    v.sort_by(f64::total_cmp);
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    [at(0.5), at(0.99), *v.last().unwrap()]
}

/// Reads every frame of `frames` as the host does, handing each message to `each`.
fn for_each_message(frames: &Path, mut each: impl FnMut(FromExtension, bool)) -> u64 {
    let mut input = BufReader::with_capacity(64 * 1024, File::open(frames).unwrap());
    let mut body = Vec::new();
    let mut n = 0;
    while let Some(framed) = framing::read_frame_into(&mut input, &mut body).unwrap() {
        assert_eq!(framed, Framed::Body, "a frame too large");
        let msg = FromExtension::from_json(&body).expect("a message that parses");
        each(msg, input.buffer().is_empty());
        n += 1;
    }
    n
}

fn dir_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| match e.metadata() {
                    Ok(m) if m.is_dir() => dir_bytes(&e.path()),
                    Ok(m) => m.len(),
                    Err(_) => 0,
                })
                .sum()
        })
        .unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of the files, in order; a missing file counts as empty.
fn digest<P: AsRef<Path>>(files: impl IntoIterator<Item = P>) -> String {
    let mut hash = Sha256::new();
    for file in files {
        hash.update(fs::read(file).unwrap_or_default());
        hash.update([0]);
    }
    hex(&hash.finalize())
}

/// Runs one phase in this process and returns what it measured.
fn run_phase(phase: &str, scale: usize, work: &Path) -> Measure {
    let (frames, stats) = synth::cached(&work.join("frames"), scale, SESSION);
    let sessions = work.join(format!("sessions-{scale}x"));
    let session_dir = sessions.join(SESSION);
    match phase {
        "parse" => {
            let start = Start::now();
            let n = for_each_message(&frames, |msg, _| drop(msg));
            let mut m = start.finish(phase, scale);
            m.input_bytes = stats.bytes;
            m.items = n;
            m
        }
        "ingest" => {
            let _ = fs::remove_dir_all(&sessions);
            fs::create_dir_all(&sessions).unwrap();
            let mut latencies: BTreeMap<&'static str, Vec<f64>> = BTreeMap::new();
            for kind in [
                "cdp body",
                "cdp network",
                "cdp console",
                "cdp other",
                "replay",
                "shot",
                "video",
                "session-end",
                "other",
            ] {
                latencies.insert(kind, Vec::with_capacity(stats.frames));
            }
            let mut store = SessionStore::new(&sessions);
            let start = Start::now();
            let n = for_each_message(&frames, |msg, caught_up| {
                let kind = kind_of(&msg);
                let at = Instant::now();
                store.handle(msg).expect("handling a message");
                if caught_up {
                    store.flush().unwrap();
                } else {
                    store.flush_due(Instant::now()).unwrap();
                }
                latencies
                    .get_mut(kind)
                    .unwrap()
                    .push(at.elapsed().as_secs_f64() * 1e6);
            });
            let mut m = start.finish(phase, scale);
            m.input_bytes = stats.bytes;
            m.items = n;
            m.output_bytes = dir_bytes(&session_dir);
            m.digest = digest(["events.jsonl", "replay.jsonl", "meta.json"].map(|f| session_dir.join(f)));
            m.latency = latencies
                .into_iter()
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, v)| (k.to_string(), percentiles(v)))
                .collect();
            m
        }
        "bodies" => {
            let bodies = synth::response_bodies(&frames);
            let mut redactor = stepcast::redact::Redactor::new();
            let start = Start::now();
            let mut out = 0u64;
            let mut hash = Sha256::new();
            for (mime, body) in &bodies {
                let redacted = redactor.redact_body(body, Some(mime));
                out += redacted.len() as u64;
                hash.update(redacted.as_bytes());
                hash.update([0]);
            }
            let mut m = start.finish(phase, scale);
            m.input_bytes = bodies.iter().map(|(_, b)| b.len() as u64).sum();
            m.items = bodies.len() as u64;
            m.output_bytes = out;
            m.digest = hex(&hash.finalize());
            m
        }
        "report" => {
            assert!(session_dir.is_dir(), "run the ingest phase first");
            let start = Start::now();
            let path = stepcast::report::build(&session_dir).expect("building the report");
            let mut m = start.finish(phase, scale);
            m.input_bytes = dir_bytes(&session_dir) - fs::metadata(&path).unwrap().len();
            m.output_bytes = fs::metadata(&path).unwrap().len();
            m.digest = digest([path]);
            m.items = 1;
            m
        }
        "load" => {
            assert!(session_dir.is_dir(), "run the ingest phase first");
            let start = Start::now();
            let recording = stepcast::report::read_recording(&session_dir).expect("reading the session");
            let items = recording.timeline.len() as u64;
            drop(recording);
            let mut m = start.finish(phase, scale);
            m.input_bytes = fs::metadata(session_dir.join("events.jsonl")).unwrap().len();
            m.items = items;
            m
        }
        other => panic!("unknown phase {other}"),
    }
}

/// Fields of `/usr/bin/time -l`'s report.
fn time_field(report: &str, name: &str) -> u64 {
    report
        .lines()
        .find(|line| line.trim_end().ends_with(name))
        .and_then(|line| line.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// The stepcast binary the host phase runs: `STEPCAST_BENCH_HOST`, so an
/// A/B run can use a copy built from another commit, or the one Cargo built.
fn host_binary() -> PathBuf {
    std::env::var_os("STEPCAST_BENCH_HOST")
        .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_stepcast")), PathBuf::from)
}

/// Runs the real host binary with the frames on its stdin, as Chrome does.
fn run_host(scale: usize, work: &Path) -> Measure {
    let (frames, stats) = synth::cached(&work.join("frames"), scale, SESSION);
    let home = work.join(format!("home-{scale}x"));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    let load = load_average();
    let at = Instant::now();
    let out = Command::new("/usr/bin/time")
        .arg("-l")
        .arg(host_binary())
        .arg("chrome-extension://stepcastbenchmarkextensionid/")
        .env("STEPCAST_HOME", &home)
        .stdin(File::open(&frames).unwrap())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let wall_ms = at.elapsed().as_secs_f64() * 1000.0;
    let report = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the host failed: {report}");
    let session_dir = home.join("sessions").join(SESSION);
    assert!(
        session_dir.join("report.html").is_file(),
        "the host built no report"
    );
    Measure {
        phase: "host".into(),
        scale,
        wall_ms,
        instructions: time_field(&report, "instructions retired"),
        max_rss: time_field(&report, "maximum resident set size"),
        input_bytes: stats.bytes,
        items: stats.frames as u64,
        output_bytes: dir_bytes(&session_dir),
        digest: digest(["events.jsonl", "replay.jsonl", "meta.json"].map(|f| session_dir.join(f))),
        load_average: load,
        ..Measure::default()
    }
}

/// Runs `phase` in a child process under `/usr/bin/time -l`.
fn run_child(phase: &str, scale: usize, work: &Path) -> Measure {
    if phase == "host" {
        return run_host(scale, work);
    }
    let out = Command::new("/usr/bin/time")
        .arg("-l")
        .arg(std::env::current_exe().unwrap())
        .args(["phase", phase, &scale.to_string()])
        .arg(work)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "phase {phase} failed: {report}");
    let mut m: Measure = serde_json::from_slice(&out.stdout).expect("the phase's result");
    m.max_rss = time_field(&report, "maximum resident set size");
    m
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

fn mb(bytes: f64) -> f64 {
    bytes / 1_048_576.0
}

/// The medians of runs of one phase and scale.
struct Summary {
    wall: f64,
    wall_lo: f64,
    wall_hi: f64,
    instructions: f64,
    allocs: f64,
    allocated: f64,
    peak_heap: f64,
    max_rss: f64,
    load: f64,
    first: Measure,
}

fn summarize(runs: &[&Measure]) -> Summary {
    let pick = |f: &dyn Fn(&Measure) -> f64| median(&mut runs.iter().map(|m| f(m)).collect::<Vec<_>>());
    let walls: Vec<f64> = runs.iter().map(|m| m.wall_ms).collect();
    Summary {
        wall: pick(&|m| m.wall_ms),
        wall_lo: walls.iter().copied().fold(f64::INFINITY, f64::min),
        wall_hi: walls.iter().copied().fold(0.0, f64::max),
        instructions: pick(&|m| m.instructions as f64),
        allocs: pick(&|m| m.allocs as f64),
        allocated: pick(&|m| m.allocated as f64),
        peak_heap: pick(&|m| m.peak_heap as f64),
        max_rss: pick(&|m| m.max_rss as f64),
        load: pick(&|m| m.load_average),
        first: runs[0].clone(),
    }
}

fn groups(results: &[Measure]) -> BTreeMap<(usize, usize, String), Vec<&Measure>> {
    let order = |p: &str| PHASES.iter().position(|q| *q == p).unwrap_or(99);
    let mut out: BTreeMap<(usize, usize, String), Vec<&Measure>> = BTreeMap::new();
    for m in results {
        out.entry((m.scale, order(&m.phase), m.phase.clone()))
            .or_default()
            .push(m);
    }
    out
}

fn print_table(results: &[Measure]) {
    println!(
        "| scale | phase | wall ms, median (min–max) | load | Ginstr | allocs | MB allocated | peak heap MB | peak RSS MB | input MB/s | items/s | output MB |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    for ((scale, _, phase), runs) in groups(results) {
        let s = summarize(&runs);
        let secs = s.wall / 1000.0;
        let per_sec = |n: f64| if secs > 0.0 { n / secs } else { 0.0 };
        let heap = |v: f64| {
            if phase == "host" {
                "–".to_string()
            } else {
                format!("{:.1}", mb(v))
            }
        };
        println!(
            "| {scale}x | {phase} | {:.0} ({:.0}–{:.0}) | {:.0} | {:.2} | {} | {} | {} | {:.0} | {:.1} | {:.0} | {:.1} |",
            s.wall,
            s.wall_lo,
            s.wall_hi,
            s.load,
            s.instructions / 1e9,
            if phase == "host" {
                "–".to_string()
            } else {
                format!("{:.0}", s.allocs)
            },
            heap(s.allocated),
            heap(s.peak_heap),
            mb(s.max_rss),
            per_sec(mb(s.first.input_bytes as f64)),
            per_sec(s.first.items as f64),
            mb(s.first.output_bytes as f64),
        );
    }
    let latencies: Vec<&Measure> = results.iter().filter(|m| !m.latency.is_empty()).collect();
    if latencies.is_empty() {
        return;
    }
    println!("\nPer-message latency in the ingest phase, µs (median over runs of p50 / p99 / max):\n");
    println!("| scale | kind | p50 | p99 | max |");
    println!("|---|---|---|---|---|");
    for ((scale, _, _), runs) in groups(&latencies.into_iter().cloned().collect::<Vec<_>>()) {
        for kind in runs[0].latency.keys() {
            let q = |i: usize| {
                median(
                    &mut runs
                        .iter()
                        .filter_map(|m| m.latency.get(kind))
                        .map(|l| l[i])
                        .collect::<Vec<_>>(),
                )
            };
            println!("| {scale}x | {kind} | {:.0} | {:.0} | {:.0} |", q(0), q(1), q(2));
        }
    }
}

/// Medians of two result files side by side, B against A.
fn compare(a: &Path, b: &Path) {
    let read = |p: &Path| -> Vec<Measure> {
        fs::read_to_string(p)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let (a, b) = (read(a), read(b));
    let (ga, gb) = (groups(&a), groups(&b));
    println!("| scale | phase | metric | A | B | B/A |");
    println!("|---|---|---|---|---|---|");
    for (key, runs_a) in &ga {
        let Some(runs_b) = gb.get(key) else { continue };
        let (sa, sb) = (summarize(runs_a), summarize(runs_b));
        let rows: [(&str, f64, f64, f64); 6] = [
            ("wall ms", sa.wall, sb.wall, 1.0),
            ("Ginstr", sa.instructions, sb.instructions, 1e9),
            ("allocs", sa.allocs, sb.allocs, 1.0),
            ("MB allocated", sa.allocated, sb.allocated, 1_048_576.0),
            ("peak heap MB", sa.peak_heap, sb.peak_heap, 1_048_576.0),
            ("peak RSS MB", sa.max_rss, sb.max_rss, 1_048_576.0),
        ];
        let digests = |runs: &[&Measure]| {
            let mut d: Vec<&str> = runs
                .iter()
                .map(|m| m.digest.as_str())
                .filter(|d| !d.is_empty())
                .collect();
            d.dedup();
            d.join(",")
        };
        let (da, db) = (digests(runs_a), digests(runs_b));
        if !da.is_empty() || !db.is_empty() {
            let same = if da == db { "same" } else { "DIFFERENT" };
            println!(
                "| {}x | {} | output | {:.12} | {:.12} | {same} |",
                key.0, key.2, da, db
            );
        }
        for (name, va, vb, unit) in rows {
            if va == 0.0 && vb == 0.0 {
                continue;
            }
            let ratio = if va > 0.0 {
                format!("{:.2}", vb / va)
            } else {
                "–".into()
            };
            println!(
                "| {}x | {} | {name} | {:.2} | {:.2} | {ratio} |",
                key.0,
                key.2,
                va / unit,
                vb / unit
            );
        }
    }
}

const PHASES: &[&str] = &["parse", "ingest", "bodies", "report", "load", "host"];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).filter(|a| a != "--bench").collect();
    if args.first().map(String::as_str) == Some("phase") {
        let m = run_phase(&args[1], args[2].parse().unwrap(), Path::new(&args[3]));
        println!("{}", serde_json::to_string(&m).unwrap());
        return;
    }
    if args.first().map(String::as_str) == Some("compare") {
        compare(Path::new(&args[1]), Path::new(&args[2]));
        return;
    }
    let mut scales = vec![1, 10];
    let mut repeat = 3;
    let mut phases: Vec<String> = PHASES.iter().map(|p| p.to_string()).collect();
    let mut work = std::env::temp_dir().join("stepcast-bench");
    let mut json: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().expect("a value after the flag").clone();
        match arg.as_str() {
            "--scales" => scales = value().split(',').map(|s| s.parse().unwrap()).collect(),
            "--repeat" => repeat = value().parse().unwrap(),
            "--phases" => phases = value().split(',').map(str::to_string).collect(),
            "--work" => work = PathBuf::from(value()),
            "--json" => json = Some(PathBuf::from(value())),
            other => panic!("unknown argument {other}"),
        }
    }
    fs::create_dir_all(&work).unwrap();
    let mut results = Vec::new();
    for &scale in &scales {
        let (_, stats) = synth::cached(&work.join("frames"), scale, SESSION);
        eprintln!(
            "scale {scale}x: {} frames, {:.1} MB ({} CDP events, {} response bodies of {:.1} MB, {} replay events in {} batches, {} screenshots, {} video pieces)",
            stats.frames,
            mb(stats.bytes as f64),
            stats.cdp,
            stats.response_bodies,
            mb(stats.response_body_bytes as f64),
            stats.replay_events,
            stats.replay_batches,
            stats.shots,
            stats.video_chunks
        );
        // Interleaved: each round runs every phase once, so a change in
        // the machine's load spreads over all of them.
        for round in 0..repeat {
            for phase in &phases {
                let m = run_child(phase, scale, &work);
                eprintln!(
                    "  round {round} {phase}: {:.0} ms, {:.2} Ginstr, peak RSS {:.0} MB, load {:.0}",
                    m.wall_ms,
                    m.instructions as f64 / 1e9,
                    mb(m.max_rss as f64),
                    m.load_average
                );
                if let Some(path) = &json {
                    let mut file = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .unwrap();
                    writeln!(file, "{}", serde_json::to_string(&m).unwrap()).unwrap();
                }
                results.push(m);
            }
        }
    }
    print_table(&results);
}
