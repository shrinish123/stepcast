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

/// Identifies a `start` the host sent to the extension, so that the
/// extension's answer reaches the CLI request that asked for it.
pub type RequestId = u64;

/// Sent by the extension to the native host.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum FromExtension {
    Hello {
        version: String,
    },
    /// Something the extension could not do. An error that answers a
    /// [`ToExtension::Start`] echoes its `request`.
    Error {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// A tab started recording. `request` echoes the [`ToExtension::Start`]
    /// that asked for it; a recording started another way (the popup) has none.
    SessionStart {
        session: String,
        t: Millis,
        url: String,
        #[serde(default, deserialize_with = "null_as_default")]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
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
    ///
    /// The extension echoes `request` in the `session-start` or `error` that
    /// answers it. An extension that echoes nothing still works: the host
    /// then takes any `session-start` or `error` as the answer to every
    /// `start` waiting. Once it has seen one echo, it takes a `session-start`
    /// or `error` without `request` as answering no `start`.
    Start {
        #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
        url_match: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    Stop,
    Mark {
        text: String,
    },
    /// A report was built for a finished session.
    Report {
        session: String,
        path: String,
    },
    /// A finished session was saved without a report: building it failed,
    /// or the host was stopped first. `reason` is one line for people, like
    /// the `failed` lines of [`ControlResponse::Report`].
    ReportFailed {
        session: String,
        reason: String,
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
    /// Stop recording; the reply comes once the reports are built.
    Stop,
}

/// The native host's one-line reply to a [`ControlRequest`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ControlResponse {
    Ok,
    /// What a `stop` saved. `stop` ends every tab being recorded when it is
    /// asked, and each tab is its own session with its own report; it lists
    /// the sessions that ended while it waited.
    ///
    /// When no session that ended has a report, the reply is an
    /// [`ControlResponse::Error`] whose message is the `failed` lines joined
    /// with "; " instead, or "nothing is being recorded" when none ended.
    Report {
        /// The report file of the last session to end that has one.
        path: String,
        /// The report files of the other sessions, in the order they ended;
        /// empty when one tab was recorded.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        others: Vec<String>,
        /// The sessions that ended without a report, one line each, naming
        /// the session and saying why:
        /// - "session X was saved in DIR, but its report could not be built:
        ///   ...; rebuild it with `stepcast report X`";
        /// - "session X was saved in DIR, but the host exited before building
        ///   its report (...); build it with `stepcast report X`", when the
        ///   browser closed the connection or the host was stopped;
        /// - "saving session X: ...", when the session could not be saved;
        /// - "session X: the host hit an internal error while saving it ...".
        ///
        /// Empty when every session has its report.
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
            request: None,
        })
        .unwrap();
        assert_eq!(json, json!({"type": "start", "match": "smartui"}));
        let json = serde_json::to_value(ToExtension::Start {
            url_match: None,
            request: Some(7),
        })
        .unwrap();
        assert_eq!(json, json!({"type": "start", "request": 7}));
        let json = serde_json::to_value(ToExtension::Stop).unwrap();
        assert_eq!(json, json!({"type": "stop"}));
        let json = serde_json::to_value(ToExtension::ReportFailed {
            session: "s1".into(),
            reason: "disk full".into(),
        })
        .unwrap();
        assert_eq!(
            json,
            json!({"type": "report-failed", "session": "s1", "reason": "disk full"})
        );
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
    fn request_ids_are_optional_both_ways() {
        let old: FromExtension =
            serde_json::from_value(json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u"}))
                .unwrap();
        assert!(matches!(old, FromExtension::SessionStart { request: None, .. }));
        let echoed: FromExtension = serde_json::from_value(
            json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u", "request": 3}),
        )
        .unwrap();
        assert!(matches!(
            echoed,
            FromExtension::SessionStart { request: Some(3), .. }
        ));
        let error: FromExtension =
            serde_json::from_value(json!({"type": "error", "error": "no tab", "request": 4})).unwrap();
        assert!(matches!(error, FromExtension::Error { request: Some(4), .. }));
        let error = FromExtension::Error {
            error: "no tab".into(),
            request: None,
        };
        assert_eq!(
            serde_json::to_value(error).unwrap(),
            json!({"type": "error", "error": "no tab"})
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
