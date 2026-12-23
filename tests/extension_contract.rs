//! The extension forwards a fixed list of DevTools Protocol events, and the
//! host stores only events with a redaction rule. If the two lists drift, the
//! host silently drops data, so this test keeps them in step.

use serde_json::json;
use stepcast::redact::{Redactor, Verdict};

fn recorded_events() -> Vec<String> {
    let source = include_str!("../extension/src/recorder.js");
    let start = source
        .find("const RECORDED_EVENTS = new Set([")
        .expect("RECORDED_EVENTS in recorder.js");
    let end = start + source[start..].find("]);").expect("end of RECORDED_EVENTS");
    source[start..end]
        .split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

#[test]
fn every_recorded_event_has_a_redaction_rule() {
    let events = recorded_events();
    assert!(events.len() >= 5, "parsed too few events: {events:?}");
    let mut redactor = Redactor::new();
    for method in &events {
        let verdict = redactor.redact_cdp_event(method, &mut json!({}));
        assert_eq!(
            verdict,
            Verdict::Keep,
            "{method} is recorded but has no redaction rule"
        );
    }
}
