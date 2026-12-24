//! Size and speed guard for reports of huge sessions: the report must stay
//! small enough to open and quick to build, and building it must not hold the
//! session in memory. Run with `cargo test --release -- --ignored`.
//!
//! Peak memory is the whole test process's, so the tests run one at a time
//! and each checks the same bound.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use stepcast::protocol::Record;
use stepcast::report;

/// The most memory building any of these reports may take.
const MAX_PEAK: u64 = 150 << 20;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Writes a session of about 450 MB: many requests with many headers, huge
/// and many console messages, and a stream of route changes.
fn write_huge_session(dir: &Path) {
    let mut out = BufWriter::new(File::create(dir.join("events.jsonl")).unwrap());
    let mut line = |text: String| writeln!(out, "{text}").unwrap();
    let t0 = 1_798_106_400_000.0_f64;
    line(format!(
        r#"{{"type":"session-start","t":{t0},"url":"https://app.test/","title":"Huge"}}"#
    ));
    let headers: Vec<String> = (0..20)
        .map(|i| format!(r#""X-H{i}":"{}""#, "v".repeat(40)))
        .collect();
    let headers = format!("{{{}}}", headers.join(","));
    let mut t = t0;
    for i in 0..150_000 {
        t += 1.0;
        let status = if i % 50 == 0 { 500 } else { 200 };
        let cdp = |method: &str, params: String| {
            format!(r#"{{"type":"cdp","t":{t},"method":"{method}","params":{params}}}"#)
        };
        line(cdp(
            "Network.requestWillBeSent",
            format!(
                r#"{{"requestId":"{i}","type":"XHR","request":{{"method":"GET","url":"https://api.test/item/{i}?q=abc","headers":{headers}}}}}"#
            ),
        ));
        line(cdp(
            "Network.responseReceived",
            format!(
                r#"{{"requestId":"{i}","response":{{"status":{status},"mimeType":"application/json","headers":{headers}}}}}"#
            ),
        ));
        line(cdp(
            "Network.loadingFinished",
            format!(r#"{{"requestId":"{i}"}}"#),
        ));
        if i % 5 == 0 {
            let kind = if i % 10 == 0 { "error" } else { "log" };
            line(cdp(
                "Runtime.consoleAPICalled",
                format!(r#"{{"type":"{kind}","args":[{{"type":"string","value":"message {i}"}}]}}"#),
            ));
            line(cdp(
                "Page.navigatedWithinDocument",
                format!(r#"{{"frameId":"top","url":"https://app.test/#/{i}"}}"#),
            ));
        }
    }
    let big = "x".repeat(1024 * 1024);
    for _ in 0..50 {
        t += 1.0;
        line(format!(
            r#"{{"type":"cdp","t":{t},"method":"Runtime.consoleAPICalled","params":{{"type":"error","args":[{{"type":"string","value":"{big}"}}]}}}}"#
        ));
    }
    line(format!(r#"{{"type":"session-end","t":{t},"reason":"stopped"}}"#));
    out.flush().unwrap();
}

/// Writes a session of about 640 MB of requests that never finish (beacons,
/// streams), each with a 3 KB URL.
fn write_open_forever_session(dir: &Path) {
    let mut out = BufWriter::new(File::create(dir.join("events.jsonl")).unwrap());
    let t0 = 1_798_106_400_000.0_f64;
    writeln!(
        out,
        r#"{{"type":"session-start","t":{t0},"url":"https://app.test/","title":"Open"}}"#
    )
    .unwrap();
    let query = "d".repeat(3000);
    for i in 0..200_000 {
        let t = t0 + f64::from(i);
        writeln!(
            out,
            r#"{{"type":"cdp","t":{t},"method":"Network.requestWillBeSent","params":{{"requestId":"{i}","type":"Ping","request":{{"method":"POST","url":"https://t.test/beacon?{query}{i}","headers":{{}}}}}}}}"#
        )
        .unwrap();
    }
    writeln!(
        out,
        r#"{{"type":"session-end","t":{},"reason":"stopped"}}"#,
        t0 + 3e5
    )
    .unwrap();
    out.flush().unwrap();
}

/// How long it takes just to read and parse every record of the session,
/// the least any build must spend: it says how fast this machine is now.
fn parse_time(dir: &Path) -> Duration {
    let started = Instant::now();
    let mut records = 0;
    for line in BufReader::new(File::open(dir.join("events.jsonl")).unwrap()).split(b'\n') {
        let record: Record = serde_json::from_slice(&line.unwrap()).unwrap();
        std::hint::black_box(record);
        records += 1;
    }
    assert!(records > 0);
    started.elapsed()
}

/// Builds the report of the session in `dir` and checks its size, the time
/// it took against the time to parse the session, and the memory used.
fn check_build(dir: &Path, max_size: u64) -> String {
    let events = std::fs::metadata(dir.join("events.jsonl")).unwrap().len();
    let parsing = parse_time(dir);
    let started = Instant::now();
    let path = report::build(dir).unwrap();
    let elapsed = started.elapsed();
    let size = std::fs::metadata(&path).unwrap().len();
    let peak = peak_memory();
    eprintln!(
        "events {} MB: report {} MB in {elapsed:?} (parsing alone {parsing:?}), peak memory {} MB",
        events >> 20,
        size >> 20,
        peak >> 20
    );
    assert!(size < max_size, "the report is {} MB", size >> 20);
    // Building reads and parses every record, and does a little more with
    // each: it must stay within a small multiple of parsing them, however
    // busy the machine is. The fixed part covers writing the page.
    let limit = parsing * 3 + Duration::from_secs(2);
    assert!(elapsed < limit, "building took {elapsed:?}, more than {limit:?}");
    assert!(peak < MAX_PEAK, "peak memory {} MB", peak >> 20);
    std::fs::read_to_string(path).unwrap()
}

/// The most memory this process has used so far, in bytes.
fn peak_memory() -> u64 {
    // SAFETY: `getrusage` only writes into the struct it is given.
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
    let max = u64::try_from(usage.ru_maxrss).unwrap();
    // Bytes on macOS, kilobytes elsewhere.
    if cfg!(target_os = "macos") {
        max
    } else {
        max * 1024
    }
}

#[test]
#[ignore = "size and speed test; run in release mode"]
fn huge_sessions_make_small_reports_quickly() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    write_huge_session(tmp.path());
    check_build(tmp.path(), 25 << 20);
}

#[test]
#[ignore = "size and speed test; run in release mode"]
fn requests_that_never_finish_take_bounded_memory() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    write_open_forever_session(tmp.path());
    let html = check_build(tmp.path(), 25 << 20);
    assert!(html.contains("more than 20,000 requests were in flight at once"));
}
