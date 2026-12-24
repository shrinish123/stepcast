//! Messages exchanged between the extension, the native host and the CLI,
//! and the records stored for each session.
//!
//! Every message is a JSON object with a `type` field.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Reads a missing or `null` value as the type's default. Page scripts often
/// send `null` for text they could not find.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Milliseconds since the Unix epoch, as reported by the browser.
pub type Millis = f64;

/// Sent by the extension to the native host.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum FromExtension {
    Hello {
        version: String,
    },
    Error {
        error: String,
    },
    SessionStart {
        session: String,
        t: Millis,
        url: String,
        #[serde(default, deserialize_with = "null_as_default")]
        title: String,
    },
    /// A Chrome DevTools Protocol event from the recorded tab.
    Cdp {
        session: String,
        t: Millis,
        method: String,
        params: Value,
    },
    /// A click, input or submit seen in the page.
    Step {
        session: String,
        t: Millis,
        kind: StepKind,
        #[serde(default, deserialize_with = "null_as_default")]
        element: Element,
        url: String,
        #[serde(default)]
        value: Option<String>,
    },
    /// A note added by a person or an agent with `stepcast mark`.
    Mark {
        session: String,
        t: Millis,
        text: String,
    },
    /// A JPEG screenshot, base64-encoded.
    Shot {
        session: String,
        t: Millis,
        label: String,
        data: String,
    },
    SessionEnd {
        session: String,
        t: Millis,
        #[serde(default, deserialize_with = "null_as_default")]
        reason: String,
    },
}

/// Sent by the native host to the extension.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ToExtension {
    /// Record the first tab whose URL contains `url_match`, or the active tab.
    Start {
        #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
        url_match: Option<String>,
    },
    Stop,
    Mark {
        text: String,
    },
    /// A report was written for a finished session.
    Report {
        session: String,
        path: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Click,
    Input,
    Submit,
}

/// What the page told us about the element a step acted on.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Element {
    #[serde(deserialize_with = "null_as_default")]
    pub tag: String,
    #[serde(deserialize_with = "null_as_default")]
    pub role: String,
    /// Accessible name: aria-label, label text, button text or placeholder.
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub testid: String,
    #[serde(deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(deserialize_with = "null_as_default")]
    pub input_type: String,
    #[serde(deserialize_with = "null_as_default")]
    pub placeholder: String,
}

/// One line of a session's `events.jsonl`, written after redaction.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Record {
    SessionStart {
        t: Millis,
        url: String,
        title: String,
    },
    Cdp {
        t: Millis,
        method: String,
        params: Value,
    },
    Step {
        t: Millis,
        kind: StepKind,
        element: Element,
        url: String,
        value: Option<String>,
    },
    Mark {
        t: Millis,
        text: String,
    },
    /// A screenshot saved next to the events file.
    Shot {
        t: Millis,
        label: String,
        file: String,
    },
    SessionEnd {
        t: Millis,
        reason: String,
    },
}

/// A request from the CLI to the native host, one JSON line per connection.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ControlRequest {
    Start {
        #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
        url_match: Option<String>,
    },
    Mark {
        text: String,
    },
    /// Stop recording; the reply comes once the report is written.
    Stop,
}

/// The native host's one-line reply to a [`ControlRequest`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ControlResponse {
    Ok,
    /// The reports a `stop` produced. `stop` ends every recorded tab, and
    /// each tab is its own session with its own report.
    Report {
        /// The report of the last session to end.
        path: String,
        /// The reports of the other sessions, in the order they ended; empty
        /// when one tab was recorded.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        others: Vec<String>,
        /// Why the other sessions that ended meanwhile were not saved, one
        /// line each ("saving session X: ..."); empty when every one was.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        failed: Vec<String>,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extension_messages_parse() {
        let msg: FromExtension = serde_json::from_value(json!({
            "type": "step", "session": "s1", "t": 1.0, "kind": "click",
            "element": {"tag": "button", "role": "button", "name": "Create", "inputType": ""},
            "url": "https://x.test"
        }))
        .unwrap();
        let FromExtension::Step {
            kind, element, value, ..
        } = msg
        else {
            panic!("not a step")
        };
        assert_eq!(kind, StepKind::Click);
        assert_eq!(element.name, "Create");
        assert_eq!(value, None);
    }

    #[test]
    fn start_command_uses_match_key() {
        let json = serde_json::to_value(ToExtension::Start {
            url_match: Some("smartui".into()),
        })
        .unwrap();
        assert_eq!(json, json!({"type": "start", "match": "smartui"}));
        let json = serde_json::to_value(ToExtension::Stop).unwrap();
        assert_eq!(json, json!({"type": "stop"}));
    }

    #[test]
    fn a_report_for_one_tab_has_no_others() {
        let one = ControlResponse::Report {
            path: "/r/a".into(),
            others: Vec::new(),
            failed: Vec::new(),
        };
        let json = serde_json::to_value(&one).unwrap();
        assert_eq!(json, json!({"type": "report", "path": "/r/a"}));
        assert_eq!(serde_json::from_value::<ControlResponse>(json).unwrap(), one);

        let two: ControlResponse =
            serde_json::from_value(json!({"type": "report", "path": "/r/b", "others": ["/r/a"]})).unwrap();
        assert!(
            matches!(two, ControlResponse::Report { others, failed, .. } if others == ["/r/a"] && failed.is_empty())
        );
    }

    #[test]
    fn null_text_from_the_page_reads_as_empty() {
        let msg: FromExtension = serde_json::from_value(json!({
            "type": "step", "session": "s1", "t": 1.0, "kind": "click",
            "element": {"tag": "a", "name": null, "testid": null, "inputType": null},
            "url": "https://x.test", "value": null
        }))
        .unwrap();
        let FromExtension::Step { element, value, .. } = msg else {
            panic!("not a step")
        };
        assert_eq!(element.tag, "a");
        assert_eq!(element.name, "");
        assert_eq!(value, None);

        let msg: FromExtension = serde_json::from_value(json!({
            "type": "step", "session": "s1", "t": 1.0, "kind": "click", "element": null, "url": "u"
        }))
        .unwrap();
        assert!(matches!(msg, FromExtension::Step { element, .. } if element == Element::default()));

        let msg: FromExtension = serde_json::from_value(json!({
            "type": "session-start", "session": "s1", "t": 1.0, "url": "u", "title": null
        }))
        .unwrap();
        assert!(matches!(msg, FromExtension::SessionStart { title, .. } if title.is_empty()));

        let msg: FromExtension =
            serde_json::from_value(json!({"type": "session-end", "session": "s1", "t": 1.0, "reason": null}))
                .unwrap();
        assert!(matches!(msg, FromExtension::SessionEnd { reason, .. } if reason.is_empty()));
    }
}
