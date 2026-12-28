//! Performance guards for the by-value pass. A long session remembers many
//! secrets; redacting a large body afterwards must stay fast. Run with
//! `cargo test --release -- --ignored`.
//!
//! The limits leave about five times the time these take on a loaded
//! machine, so they fail on a lost optimisation (an automaton rebuilt per
//! lookup, matches collected without bound), not on a busy CI runner.

use serde_json::{Value, json};
use std::time::Instant;
use stepcast::redact::Redactor;

#[test]
#[ignore = "timing test; run in release mode"]
fn large_body_after_many_remembered_secrets() {
    let mut redactor = Redactor::new();
    for i in 0..3000 {
        let mut headers = json!({"Cookie": format!("session_id=sess-{i:08}-abcdef; _dd_s=rum=0&expire={i}")});
        redactor.redact_headers(&mut headers);
    }
    let leaves: serde_json::Map<String, Value> = (0..40_000)
        .map(|i| (format!("field{i}"), json!(format!("ordinary value number {i}"))))
        .collect();
    let body = Value::Object(leaves).to_string();

    let started = Instant::now();
    let _ = redactor.redact_body(&body, Some("application/json"));
    let elapsed = started.elapsed();
    assert!(
        elapsed.as_secs_f64() < 1.0,
        "redacting a 40k-field body took {elapsed:?}"
    );
}

#[test]
#[ignore = "timing test; run in release mode"]
fn new_secrets_on_every_event_past_the_cap() {
    // A long session that meets a new token on every request: the memory fills,
    // forgets its oldest values, and must not rebuild its whole automaton each time.
    let mut redactor = Redactor::new();
    let started = Instant::now();
    for i in 0..5000 {
        let mut headers = json!({"Authorization": format!("Bearer tok-{i:08}-abcdefXYZ")});
        redactor.redact_headers(&mut headers);
        let _ = redactor.redact_url(&format!(
            "https://bucket.test/img{i}.png?X-Amz-Signature=deadbeef{i:08}cafebabe"
        ));
        let _ = redactor.redact_text("fetch finished, rendering the dashboard for user 42");
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed.as_secs_f64() < 1.0,
        "5000 events with a new secret each took {elapsed:?}"
    );
    let reused = redactor.redact_text("retry with tok-00004999-abcdefXYZ");
    assert_eq!(reused, "retry with [redacted]");
}

#[test]
#[ignore = "timing test; run in release mode"]
fn long_tokens_and_large_secret_values() {
    // Long opaque tokens (1.5 KB) on every request, and huge values under
    // sensitive keys: neither may make the memory's automatons costly.
    let mut redactor = Redactor::new();
    let started = Instant::now();
    for i in 0..3000 {
        let token = format!("{i:08}{}", "Ab1".repeat(500));
        let mut headers = json!({"Authorization": format!("Bearer {token}")});
        redactor.redact_headers(&mut headers);
        let mut body = json!({"credential": format!("{i:08}{}", "x".repeat(60_000))});
        redactor.redact_json(&mut body);
        let _ = redactor.redact_text("fetch finished, rendering the dashboard for user 42");
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed.as_secs_f64() < 2.0,
        "3000 events with long secrets took {elapsed:?}"
    );
}

#[test]
#[ignore = "timing test; run in release mode"]
fn remembered_values_in_long_runs_of_one_character() {
    // Remembered values made of one repeated character, and megabytes of that
    // character: every position ends a candidate match, so the by-value pass
    // must reject them cheaply and bound its work rather than collect them all.
    for values in [1, 32] {
        let mut redactor = Redactor::new();
        for k in 0..values {
            let mut v = json!({"token": "0".repeat(12 + k)});
            redactor.redact_json(&mut v);
        }
        let text = format!("{} then retry {}", "0".repeat(5_000_000), "0".repeat(12));
        let started = Instant::now();
        let out = redactor.redact_text(&text);
        let elapsed = started.elapsed();
        assert!(out.ends_with(" then retry [redacted]"), "{values} values");
        // Before the budget, 32 values took over 8 s and 2.6 GB here.
        assert!(
            elapsed.as_secs_f64() < 2.0,
            "{values} values and 5 MB of zeros took {elapsed:?}"
        );
    }
}

/// Times one redaction of `text` and checks it stays under `limit` seconds.
fn assert_fast(label: &str, limit: f64, redact: impl FnOnce() -> String) {
    let started = Instant::now();
    let _ = redact();
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs_f64() < limit, "{label} took {elapsed:?}");
}

#[test]
#[ignore = "timing test; run in release mode"]
fn long_runs_of_rejected_token_starts() {
    // A token shape that matches inside a longer word was rejected and the
    // search restarted one character later, rescanning the run each time:
    // 250 KB of `eyJ` took 78 s.
    let jwt_run = format!("a{}.aaaaa.aaaaa", "eyJ".repeat(333_334));
    assert_fast("1 MB of eyJ after a letter", 1.0, || {
        Redactor::new().redact_text(&jwt_run)
    });
    let dashed = format!("{}.aaaaa.aaaaa", "-xeyJAAAA".repeat(110_000));
    assert_fast("1 MB of -xeyJAAAA", 1.0, || Redactor::new().redact_text(&dashed));
    let ask = "ask-".repeat(250_000);
    assert_fast("1 MB of ask-", 1.0, || Redactor::new().redact_text(&ask));
    let eaa = format!("a{}", "EAA".repeat(333_334));
    assert_fast("1 MB of EAA", 1.0, || Redactor::new().redact_text(&eaa));
}

#[test]
#[ignore = "timing test; run in release mode"]
fn base64_of_sparse_binary_data() {
    use base64::Engine;
    // A mostly zero buffer (silence, a mask, a cleared texture) encodes to
    // long runs of `AAAA` with an `EAA` now and then: 350 KB took 7 s.
    let mut bytes = vec![0u8; 1 << 20];
    for i in (3..bytes.len()).step_by(96) {
        bytes[i] = 0x10;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let message = format!("upload chunk {encoded}");
    assert_fast("1.4 MB of sparse base64 in text", 1.0, || {
        Redactor::new().redact_text(&message)
    });
    assert_fast("1.4 MB of sparse base64 as a body", 1.0, || {
        Redactor::new().redact_body(&encoded, Some("application/grpc-web-text"))
    });
}

#[test]
#[ignore = "timing test; run in release mode"]
fn unterminated_xml_and_many_at_signs() {
    let cdata = format!("{}</x>", "<password><![CDATA[".repeat(50_000));
    assert_fast("1 MB of unterminated CDATA", 1.0, || {
        Redactor::new().redact_text(&cdata)
    });
    let at_signs = format!("http://[::1]:1/{}", "x@".repeat(500_000));
    assert_fast("1 MB URL of @ after an IPv6 host", 1.0, || {
        Redactor::new().redact_url(&at_signs)
    });
    let passwords = format!("https://{}h/", "a:b/x@".repeat(160_000));
    assert_fast("1 MB URL of user:password@ parts", 1.0, || {
        Redactor::new().redact_url(&passwords)
    });
}

#[test]
#[ignore = "timing test; run in release mode"]
fn deeply_nested_multipart() {
    // Each level was redacted as a body of its own, one stack frame and one
    // scan of the rest per level: 16,000 levels aborted the host.
    let mut open = String::new();
    let mut close = String::new();
    for k in 0..16_000 {
        open.push_str(&format!(
            "--x{k}y\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\n"
        ));
        close = format!("\r\n--x{k}y--{close}");
    }
    let body = format!("{open}password=hunter22{close}");
    assert_fast("16,000 levels of multipart", 1.0, || {
        Redactor::new().redact_body(&body, Some("multipart/form-data; boundary=x0y"))
    });
}

#[test]
#[ignore = "timing test; run in release mode"]
fn many_keys_that_redact_to_the_same_key() {
    // Keys that hold secrets become equal once redacted and are numbered
    // `#2`, `#3`, …; each was numbered by trying every number from 2: 800 KB
    // of `/api/x?token=…` keys took 55 s, 629 KB of `password=…` keys 152 s.
    // The `password=` keys are fewer because each one also adds a new value
    // to the memory, which costs more than the numbering.
    for (key, redacted_key, count, size) in [
        ("/api/x?token=abc", "/api/x?token=[redacted]", 40_000, 1_000_000),
        ("password=a", "password=[redacted]", 28_000, 600_000),
    ] {
        let fields: serde_json::Map<String, Value> =
            (0..count).map(|i| (format!("{key}{i:08}"), json!(1))).collect();
        let body = Value::Object(fields).to_string();
        assert!(body.len() > size, "{}", body.len());
        let mut redacted = String::new();
        // Generous, to hold under load: the quadratic numbering took 55 s and
        // 152 s here; 0.7-1.1 s now. The end filter that made the `password=`
        // keys cheaper is checked by count in `redact::memory`.
        assert_fast(&format!("{} KB of {key}… keys", body.len() / 1000), 3.0, || {
            redacted = Redactor::new().redact_body(&body, Some("application/json"));
            String::new()
        });
        let out: serde_json::Map<String, Value> = serde_json::from_str(&redacted).unwrap();
        assert_eq!(out.len(), count, "no key was lost");
        assert!(out.contains_key(redacted_key));
        assert!(out.contains_key(&format!("{redacted_key} #2")));
        assert!(out.contains_key(&format!("{redacted_key} #{count}")));
    }
}

#[test]
#[ignore = "timing test; run in release mode"]
fn card_keys_in_a_long_run_without_spaces() {
    // A bare value in text runs to the next space or comma, and each card or
    // PAN key once scanned the rest of the run for `|`-separated pieces:
    // 1 MB of `cc=1;` took 7 s.
    for unit in ["cc=1;", "x=1;pan=2;", "number:1;", "card=a/", "cc=", "number="] {
        let text = unit.repeat(1_000_000 / unit.len());
        assert_fast(&format!("1 MB of {unit}"), 1.0, || {
            Redactor::new().redact_text(&text)
        });
    }
}

/// A full rrweb snapshot of a large page: `rows` table rows of four cells,
/// each with classes, a test id, a link and text, and a 2 MB stylesheet.
fn large_snapshot(rows: usize) -> Value {
    let mut id = 10;
    let mut next = || {
        id += 1;
        id
    };
    let body: Vec<Value> = (0..rows)
        .map(|row| {
            let cells: Vec<Value> = (0..4)
                .map(|cell| {
                    json!({"type": 2, "id": next(), "tagName": "td",
                        "attributes": {"class": "cell cell--compact text-sm", "data-testid": format!("cell-{row}-{cell}")},
                        "childNodes": [
                            {"type": 2, "id": next(), "tagName": "a",
                                "attributes": {"href": format!("https://app.test/items/{row}?view=full&ref=list"), "class": "link"},
                                "childNodes": [{"type": 3, "id": next(), "textContent": format!("Item {row} of the project, updated by Sam")}]}
                        ]})
                })
                .collect();
            json!({"type": 2, "id": next(), "tagName": "tr", "attributes": {"class": "row"}, "childNodes": cells})
        })
        .collect();
    let css: String = (0..20_000)
        .map(|i| format!(".c{i}{{color:#047857;background:url(/img/{i}.png?v=3);margin:0 4px}}\n"))
        .collect();
    json!({"type": 2, "timestamp": 1, "data": {"initialOffset": {"top": 0, "left": 0}, "node": {"type": 0, "id": 1, "childNodes": [
        {"type": 2, "id": 2, "tagName": "html", "attributes": {}, "childNodes": [
            {"type": 2, "id": 3, "tagName": "head", "attributes": {}, "childNodes": [
                {"type": 2, "id": 4, "tagName": "style", "attributes": {"_cssText": css}, "childNodes": []}
            ]},
            {"type": 2, "id": 5, "tagName": "table", "attributes": {}, "childNodes": body}
        ]}
    ]}}})
}

#[test]
#[ignore = "timing test; run in release mode"]
fn large_replay_snapshot() {
    // 10,000 rows (about 130,000 nodes, 16 MB of JSON) and a 2 MB stylesheet:
    // every text node and attribute goes through the rules, after a long
    // session has remembered many secrets. About 1.8 s on an M-series Mac;
    // a real page's snapshot is a tenth of this.
    let mut redactor = Redactor::new();
    for i in 0..3000 {
        let mut headers = json!({"Authorization": format!("Bearer tok-{i:08}-abcdefXYZ")});
        redactor.redact_headers(&mut headers);
    }
    let snapshot = large_snapshot(10_000);
    let size = snapshot.to_string().len();
    let mut page = stepcast::redact::ReplayPage::new();
    let started = Instant::now();
    let out = redactor.redact_replay_event(&mut page, snapshot).expect("kept");
    let elapsed = started.elapsed();
    assert!(out.to_string().len() > size / 2);
    assert!(
        elapsed.as_secs_f64() < 9.0,
        "redacting a {size}-byte snapshot took {elapsed:?}"
    );
}

#[test]
#[ignore = "timing test; run in release mode"]
fn many_small_replay_mutations() {
    // A busy page: 20,000 mutations, each adding a row and changing a text,
    // against a page that keeps every node it was told of. About 0.85 s.
    let mut redactor = Redactor::new();
    let mut page = stepcast::redact::ReplayPage::new();
    let _ = redactor.redact_replay_event(&mut page, large_snapshot(100));
    let started = Instant::now();
    for i in 0..20_000u64 {
        let id = 1_000_000 + i * 2;
        let mutation = json!({"type": 3, "timestamp": i, "data": {"source": 0,
            "adds": [{"parentId": 5, "nextId": null, "node": {"type": 2, "id": id, "tagName": "tr", "attributes": {"class": "row"},
                "childNodes": [{"type": 3, "id": id + 1, "textContent": format!("Row {i} updated just now")}]}}],
            "texts": [{"id": id + 1, "value": format!("Row {i} saved")}],
            "attributes": [{"id": id, "attributes": {"class": "row row--new"}}],
            "removes": []}});
        let _ = redactor.redact_replay_event(&mut page, mutation);
    }
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs_f64() < 4.0, "20,000 mutations took {elapsed:?}");
}

/// How long `run` takes, the shortest of three runs: the least disturbed
/// by other work on the machine.
fn shortest(mut run: impl FnMut()) -> f64 {
    (0..3)
        .map(|_| {
            let started = Instant::now();
            run();
            started.elapsed().as_secs_f64()
        })
        .fold(f64::INFINITY, f64::min)
}

#[test]
#[ignore = "timing test; run in release mode"]
fn distinct_json_web_tokens_in_one_body() {
    // Issue #14 measured 40-60 µs per distinct JWT-like value in JSON; each
    // is remembered as it is masked. Once the memory was full, every batch
    // of new values rebuilt the settled automaton. Timed against the same
    // body with one JWT repeated, which reads as many JWTs and remembers
    // one: about 4x that now, 11x before, measured on one Linux box. The
    // rebuilds themselves are counted, whatever the load, in
    // `new_values_past_the_cap_rarely_rebuild_the_settled_automaton`.
    let body = |jwt: &dyn Fn(usize) -> String| {
        Value::Object((0..10_000).map(|i| (format!("t{i}"), json!(jwt(i)))).collect())
    };
    let distinct = body(&|i| {
        format!("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyLXtpfSIsIm4iOj{i:08}.c2lnLXtpfS1hYmNkZWZn{i:08}")
    });
    let repeated = body(&|_| {
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyLXtpfSIsIm4iOj00000001.c2lnLXtpfS1hYmNkZWZn00000001".to_string()
    });
    let time = |body: &Value| {
        shortest(|| {
            let mut body = body.clone();
            Redactor::new().redact_json(&mut body);
            assert!(
                body.as_object()
                    .is_some_and(|map| map.values().all(|v| v == "[redacted]"))
            );
        })
    };
    let (distinct, repeated) = (time(&distinct), time(&repeated));
    eprintln!("10,000 JWTs in one body: {distinct:.3} s distinct, {repeated:.3} s one repeated");
    assert!(
        distinct < 7.0 * repeated,
        "10,000 distinct JWTs took {distinct:.3} s, {:.1}x one JWT repeated",
        distinct / repeated
    );
}

#[test]
#[ignore = "timing test; run in release mode"]
fn new_secrets_between_long_texts() {
    // A new secret, then a text too long to search value by value: the
    // recent tier's automaton is used after every insert, and was rebuilt
    // for it. Values added since it was built are searched beside it now.
    // Timed against the same events with one secret, which search as many
    // texts and remember one: about 0.6x that now, 1.1x before (the one
    // secret is found in every text), on one Linux box. The rebuilds are counted in
    // `new_values_past_the_cap_rarely_rebuild_the_settled_automaton`.
    let filler = "rendering the dashboard for user 42, ".repeat(100);
    let time = |token: &dyn Fn(usize) -> String| {
        shortest(|| {
            let mut redactor = Redactor::new();
            for i in 0..20_000 {
                let mut headers = json!({"Authorization": format!("Bearer {}", token(i))});
                redactor.redact_headers(&mut headers);
                let _ = redactor.redact_text(&format!("{filler} retry {}", token(i / 2)));
            }
        })
    };
    let new = time(&|i| format!("tok-{i:08}-abcdefXYZ"));
    let one = time(&|_| "tok-00000000-abcdefXYZ".to_string());
    eprintln!("20,000 events between 3.7 KB texts: {new:.3} s with new secrets, {one:.3} s with one");
    assert!(
        new < 0.85 * one,
        "20,000 new secrets between long texts took {new:.3} s, {:.1}x one secret",
        new / one
    );
}
