//! HAR 1.2 export of a session's requests, written next to its events for
//! MCP's `export_har`. The document is built by [`crate::report::har`], the
//! same one a report's "Download HAR" saves.

use super::session_view::Loaded;
use anyhow::{Context, Result};
#[cfg(test)]
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

#[cfg(test)]
use crate::report::har::{PAGE_ID, query_string};
#[cfg(test)]
use serde_json::json;

pub const HAR_FILE: &str = "session.har";

/// The HAR document for a session.
#[cfg(test)]
pub fn build(loaded: &Loaded) -> Value {
    crate::report::har::build(&loaded.recording)
}

/// Writes `session.har` into the session folder and returns its path. The
/// file is written next to it first, as a new file (never through a link
/// left there), and moved into place.
pub fn write(loaded: &Loaded) -> Result<PathBuf> {
    let path = loaded.dir.join(HAR_FILE);
    let partial = loaded.dir.join(format!("{HAR_FILE}.partial"));
    // Left over from an export that was cut short.
    let _ = fs::remove_file(&partial);
    // Written as it is serialized: a large session is never held whole.
    let written = File::create_new(&partial)
        .map_err(anyhow::Error::from)
        .and_then(|file| {
            let mut out = BufWriter::new(file);
            serde_json::to_writer_pretty(&mut out, &crate::report::har::Har(&loaded.recording))?;
            out.flush()?;
            Ok(())
        })
        .with_context(|| format!("writing {}", partial.display()))
        .and_then(|()| {
            fs::rename(&partial, &path).with_context(|| format!("moving it to {}", path.display()))
        });
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    written?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::session_view::load;
    use crate::mcp::session_view::tests::{SESSION, sample_paths};

    #[test]
    fn har_has_the_1_2_shape() {
        let (_tmp, paths) = sample_paths();
        let loaded = load(SESSION, &paths.session(SESSION)).unwrap();
        let har = build(&loaded);
        let log = &har["log"];
        assert_eq!(log["version"], "1.2");
        assert_eq!(log["creator"]["name"], "stepcast");
        assert_eq!(log["pages"][0]["id"], PAGE_ID);
        assert_eq!(log["pages"][0]["startedDateTime"], "2025-12-24T10:00:00.000Z");
        let entries = log["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);

        // Every field HAR 1.2 requires, on every entry.
        for entry in entries {
            for key in [
                "pageref",
                "startedDateTime",
                "time",
                "request",
                "response",
                "cache",
                "timings",
            ] {
                assert!(entry.get(key).is_some(), "{key} missing: {entry}");
            }
            for key in [
                "method",
                "url",
                "httpVersion",
                "cookies",
                "headers",
                "queryString",
                "headersSize",
                "bodySize",
            ] {
                assert!(entry["request"].get(key).is_some(), "request.{key} missing");
            }
            for key in [
                "status",
                "statusText",
                "httpVersion",
                "cookies",
                "headers",
                "content",
                "redirectURL",
                "headersSize",
                "bodySize",
            ] {
                assert!(entry["response"].get(key).is_some(), "response.{key} missing");
            }
            assert!(entry["response"]["content"]["size"].is_number());
            assert!(entry["response"]["content"]["mimeType"].is_string());
            let mut sum = 0.0;
            for key in ["send", "wait", "receive"] {
                let timing = entry["timings"][key].as_f64().unwrap();
                assert!(timing >= 0.0);
                sum += timing;
            }
            assert_eq!(
                entry["time"].as_f64().unwrap(),
                sum,
                "time is the sum of the timings"
            );
            assert_eq!(entry["response"]["content"]["size"], 0);
        }

        let post = &entries[0];
        assert_eq!(post["request"]["method"], "POST");
        assert_eq!(post["response"]["status"], 500);
        assert_eq!(post["time"], 100.0);
        assert_eq!(post["timings"]["wait"], 60.0);
        assert_eq!(
            post["request"]["postData"],
            json!({"mimeType": "application/json", "text": "{\"user\":\"ana\"}"})
        );
        assert!(!har.to_string().contains("secret-token-123"));
        assert_eq!(
            entries[1]["request"]["queryString"],
            json!([{"name": "q", "value": "1"}])
        );
    }

    #[test]
    fn entries_say_what_was_not_kept() {
        let (_tmp, paths) = sample_paths();
        let mut loaded = load(SESSION, &paths.session(SESSION)).unwrap();
        assert!(build(&loaded)["log"]["entries"][0].get("comment").is_none());
        loaded.recording.requests[0].detail = None;
        loaded.recording.requests[0].url_cut = true;
        let entry = &build(&loaded)["log"]["entries"][0];
        assert_eq!(entry["request"]["headers"], json!([]));
        assert_eq!(entry["request"]["bodySize"], -1);
        assert!(entry["request"].get("postData").is_none());
        assert_eq!(
            entry["comment"],
            "stepcast: headers and body were not kept, because of the size limits; the URL was cut short."
        );
    }

    #[test]
    fn a_request_that_failed_before_a_response_spent_its_time_waiting() {
        let (_tmp, paths) = sample_paths();
        let mut loaded = load(SESSION, &paths.session(SESSION)).unwrap();
        let request = &mut loaded.recording.requests[0];
        request.responded_at = None;
        request.status = None;
        request.failure = Some("net::ERR_CONNECTION_REFUSED".into());
        let entry = &build(&loaded)["log"]["entries"][0];
        assert_eq!(entry["time"], 100.0);
        assert_eq!(
            entry["timings"],
            json!({"send": 0, "wait": 100.0, "receive": 0.0})
        );
        assert_eq!(entry["response"]["status"], 0);
        assert_eq!(entry["response"]["_error"], "net::ERR_CONNECTION_REFUSED");
    }

    #[test]
    fn write_puts_the_file_in_the_session_folder() {
        let (_tmp, paths) = sample_paths();
        let loaded = load(SESSION, &paths.session(SESSION)).unwrap();
        let path = write(&loaded).unwrap();
        assert_eq!(path, paths.session(SESSION).join(HAR_FILE));
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["log"]["entries"].as_array().unwrap().len(), 2);
        assert!(!paths.session(SESSION).join("session.har.partial").exists());
    }

    #[test]
    fn query_strings_ignore_fragments_and_keep_values_as_written() {
        assert_eq!(
            query_string("https://a.test/p?x=1&y=a%20b&flag#frag?z=2"),
            vec![
                json!({"name": "x", "value": "1"}),
                json!({"name": "y", "value": "a%20b"}),
                json!({"name": "flag", "value": ""}),
            ]
        );
        assert!(query_string("https://a.test/").is_empty());
    }
}
