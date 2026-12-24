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
