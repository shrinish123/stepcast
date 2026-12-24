//! Size and speed guard for reports of huge sessions: the report must stay
//! small enough to open and quick to build, and building it must not hold the
//! session in memory. Run with `cargo test --release -- --ignored`.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;
use stepcast::report;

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
    let tmp = tempfile::tempdir().unwrap();
    write_huge_session(tmp.path());
    let events = std::fs::metadata(tmp.path().join("events.jsonl")).unwrap().len();

    let started = Instant::now();
    let path = report::build(tmp.path()).unwrap();
    let elapsed = started.elapsed();

    let size = std::fs::metadata(&path).unwrap().len();
    let peak = peak_memory();
    eprintln!(
        "events {} MB: report {} MB in {elapsed:?}, peak memory {} MB",
        events >> 20,
        size >> 20,
        peak >> 20
    );
    assert!(size < 25 << 20, "the report is {} MB", size >> 20);
    assert!(elapsed.as_secs_f64() < 10.0, "building took {elapsed:?}");
    assert!(peak < 150 << 20, "peak memory {} MB", peak >> 20);
}
