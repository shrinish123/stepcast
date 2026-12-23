//! Performance guard for the by-value pass. A long session remembers many
//! secrets; redacting a large body afterwards must stay fast. Run with
//! `cargo test --release -- --ignored`.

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
