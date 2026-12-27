//! Canary tests: realistic DevTools Protocol events, modelled on what Chrome
//! sends, and rrweb replay events, modelled on what rrweb 2.x records (a full
//! snapshot, mutations, typing, stylesheet changes, and event types stepcast
//! does not record), with `SECRET_` planted in every credential-bearing field
//! and `KEEP_` in ordinary fields. After redaction no `SECRET_` may remain and
//! every `KEEP_` must survive, so a forgotten field or an over-broad rule
//! fails here.

use serde_json::Value;
use stepcast::redact::{Redactor, ReplayPage, Verdict};

/// The `KEEP_…` markers in a fixture.
fn keep_markers(fixture: &str) -> Vec<String> {
    fixture
        .match_indices("KEEP_")
        .map(|(i, _)| {
            fixture[i..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect()
        })
        .collect()
}

/// The `SECRET_…` markers left in `output`, cut short.
fn leaked(output: &str) -> Vec<&str> {
    output
        .match_indices("SECRET")
        .map(|(i, _)| &output[i..(i + 20).min(output.len())])
        .collect()
}

#[test]
fn no_planted_secret_survives_and_ordinary_values_do() {
    let fixture = include_str!("fixtures/cdp_events.json");
    let events: Vec<Value> = serde_json::from_str(fixture).expect("fixture is valid JSON");
    let keep_markers = keep_markers(fixture);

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

    let leaked = leaked(&output);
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
    // Secrets that cannot carry a marker: card numbers must pass the Luhn
    // check, and a JWT encodes its marker in base64.
    for raw in [
        "4242 4242 4242 4242",
        "4111111111111111",
        "5555555555554444",
        "eyJhbGciOiJIUzI1NiJ9.eyJTRUNSRVRfNzIiOiIxIn0",
        // Secrets of a fixed shape: a PAN, an Aadhaar number, one-time codes
        // and a card security code.
        "ABCDE1234F",
        "2345 6789 0123",
        "482913",
        "737",
    ] {
        assert!(!output.contains(raw), "{raw} survived\n{output}");
    }
    for kept in [
        "Invalid password: must be 8 characters",
        "auth: login succeeded",
        "session: 3 updates, pin: [redacted] items",
        "see the manual",
        "expires 2026-12-24T10:00:00.000Z",
        "AccountName=KEEP_acct",
        r#""access-control-allow-credentials":"true""#,
        "Authorization: Basic [redacted]",
    ] {
        assert!(output.contains(kept), "{kept} must stay readable\n{output}");
    }
}

#[test]
fn no_planted_secret_survives_in_the_replay() {
    let fixture = include_str!("fixtures/rrweb_events.json");
    let events: Vec<Value> = serde_json::from_str(fixture).expect("fixture is valid JSON");
    let mut redactor = Redactor::new();
    let mut page = ReplayPage::new();
    let mut output = String::new();
    let mut kept_types = Vec::new();
    // As the host writes them: the text typed into editors once it settled,
    // before the event after it and at the end.
    let mut settled = |redactor: &mut Redactor, page: &mut ReplayPage, until: f64, output: &mut String| {
        if let Some(event) = redactor.settle_replay_edits(page, until) {
            output.push_str(&event.to_string());
            output.push('\n');
        }
    };
    for event in events {
        if let Some(t) = event["timestamp"].as_f64() {
            settled(&mut redactor, &mut page, t, &mut output);
        }
        if let Some(event) = redactor.redact_replay_event(&mut page, event) {
            kept_types.push((event["type"].as_u64().unwrap(), event["data"]["source"].as_u64()));
            output.push_str(&event.to_string());
            output.push('\n');
        }
    }
    settled(&mut redactor, &mut page, f64::INFINITY, &mut output);

    let leaked = leaked(&output);
    assert!(
        leaked.is_empty(),
        "secrets survived redaction: {leaked:?}\n{output}"
    );
    for marker in keep_markers(fixture) {
        assert!(
            output.contains(&marker),
            "ordinary value {marker} was redacted\n{output}"
        );
    }
    // Secrets that cannot carry a marker: card numbers typed or set as a
    // value, and a JWT, whose marker is base64 inside it.
    for raw in [
        "4111 1111 1111 1111",
        "4242 4242 4242 4242",
        "5555555555554444",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJTRUNSRVRfSldUIn0",
    ] {
        assert!(!output.contains(raw), "{raw} survived\n{output}");
    }
    // Canvas, font and log events, plugin and rrweb's asset events, and
    // custom events other than stepcast's assets, are not recorded and so
    // not kept; everything else is.
    for (kind, source) in [(3, Some(9)), (3, Some(10)), (3, Some(11)), (6, None), (7, None)] {
        assert!(
            !kept_types.contains(&(kind, source)),
            "{kind}/{source:?} was kept"
        );
    }
    assert!(
        !output.contains("identify"),
        "a custom event that is no asset was kept\n{output}"
    );
    // Of the assets: the stylesheet the page shows; not the SVG with text in
    // it, nor one whose address holds a secret, nor one the page only links
    // to, nor those only a masked element shows, nor one the page never
    // names, nor HTML passed off as an image.
    assert_eq!(
        kept_types.iter().filter(|kept| **kept == (5, None)).count(),
        1,
        "{kept_types:?}"
    );
    assert_eq!(kept_types.len(), 16, "{kept_types:?}");
    // An SVG with text is no plain drawing, and is dropped whole.
    assert!(!output.contains("image/svg+xml"), "{output}");
    for kept in [
        "outline: 0".to_string(),
        "--token-color: #047857".into(),
        "SCRIPT_PLACEHOLDER".into(),
        "\"isChecked\":false".into(),
        // The hidden field's CSRF token, as stars.
        format!(r#""value":"{}""#, "*".repeat("SECRET_HIDDEN_CSRF".len())),
        // An editor's text is kept, its key masked.
        "KEEP_editor_text Meeting notes api_key=".into(),
        // Text inside `data-stepcast-mask`, also when marked later, as stars.
        format!(r#""textContent":"{}""#, "*".repeat("SECRET_MASKED_TEXT".len())),
        format!(r#""value":"{} *****""#, "*".repeat("SECRET_AFTER_MASK".len())),
    ] {
        assert!(output.contains(&kept), "{kept} must be in the replay\n{output}");
    }
}
