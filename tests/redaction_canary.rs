//! Canary test: realistic DevTools Protocol events, modelled on what Chrome
//! sends, with `SECRET_` planted in every credential-bearing field and `KEEP_`
//! in ordinary fields. After redaction no `SECRET_` may remain and every
//! `KEEP_` must survive, so a forgotten field or an over-broad rule fails here.

use serde_json::Value;
use stepcast::redact::{Redactor, Verdict};

#[test]
fn no_planted_secret_survives_and_ordinary_values_do() {
    let fixture = include_str!("fixtures/cdp_events.json");
    let events: Vec<Value> = serde_json::from_str(fixture).expect("fixture is valid JSON");
    let keep_markers: Vec<String> = fixture
        .match_indices("KEEP_")
        .map(|(i, _)| {
            fixture[i..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect()
        })
        .collect();

    let mut redactor = Redactor::new();
    let mut output = String::new();
    for event in events {
        let method = event["method"].as_str().expect("method").to_string();
        let mut params = event["params"].clone();
        let verdict = redactor.redact_cdp_event(&method, &mut params);
        assert_eq!(verdict, Verdict::Keep, "{method} should be a known event");
        output.push_str(&params.to_string());
        output.push('\n');
    }

    let leaked: Vec<&str> = output
        .match_indices("SECRET_")
        .map(|(i, _)| &output[i..(i + 9).min(output.len())])
        .collect();
    assert!(
        leaked.is_empty(),
        "secrets survived redaction: {leaked:?}\n{output}"
    );
    for marker in &keep_markers {
        assert!(
            output.contains(marker.as_str()),
            "ordinary value {marker} was redacted\n{output}"
        );
    }
    assert!(
        output.contains("Basic authentication required. Invalid token provided."),
        "prose must stay readable"
    );
    assert!(
        output.contains(r#"\"max_tokens\":1024"#),
        "counters must stay readable (the body is a JSON string, so its quotes are escaped)"
    );
    for kept in [
        "Invalid password: must be 8 characters",
        r#""access-control-allow-credentials":"true""#,
        "Authorization: Basic [redacted]",
    ] {
        assert!(output.contains(kept), "{kept} must stay readable\n{output}");
    }
}
