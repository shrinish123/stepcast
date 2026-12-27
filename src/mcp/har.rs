//! HAR 1.2 export of a session's requests, written next to its events for
//! MCP's `export_har`. The document is built by [`crate::report::har`], the
//! same one a report's "Download HAR" saves.

use super::session_view::Loaded;
use crate::report::remove_stale_partials;
use anyhow::{Context, Result};
#[cfg(test)]
use serde_json::Value;
#[cfg(test)]
use std::fs;
use std::io::BufWriter;
use std::path::PathBuf;
use std::time::SystemTime;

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

/// Temporary files an export is written into, `.session-XXXXXX.har.partial`.
const PARTIAL_PREFIX: &str = ".session-";
const PARTIAL_SUFFIX: &str = ".har.partial";
/// The temporary file every export shared before each had its own.
const OLD_PARTIAL: &str = "session.har.partial";

/// Writes `session.har` into the session folder and returns its path. It is
/// written to a temporary file of its own first (never through a link left
/// there) and moved into place, so two exports at once do not touch each
/// other's. Temporary files left by exports that were killed are removed.
pub fn write(loaded: &Loaded) -> Result<PathBuf> {
    let path = loaded.dir.join(HAR_FILE);
    let now = SystemTime::now();
    remove_stale_partials(&loaded.dir, PARTIAL_PREFIX, PARTIAL_SUFFIX, now);
    remove_stale_partials(&loaded.dir, OLD_PARTIAL, OLD_PARTIAL, now);
    let partial = tempfile::Builder::new()
        .prefix(PARTIAL_PREFIX)
        .suffix(PARTIAL_SUFFIX)
        .tempfile_in(&loaded.dir)
        .context("creating a temporary file for the HAR")?;
    // Written as it is serialized: a large session is never held whole.
    // Dropping `partial` on an error removes it.
    let mut out = BufWriter::new(partial);
    serde_json::to_writer_pretty(&mut out, &crate::report::har::Har(&loaded.recording))
        .context("writing the HAR")?;
    let partial = out
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)
        .context("writing the HAR")?;
    partial
        .persist(&path)
        .map_err(|err| err.error)
        .with_context(|| format!("moving the HAR to {}", path.display()))?;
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
        assert!(partials(&paths.session(SESSION)).is_empty());
    }

    fn partials(dir: &std::path::Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".partial"))
            .collect()
    }

    #[test]
    fn exports_at_once_do_not_delete_each_others_file() {
        let (_tmp, paths) = sample_paths();
        let dir = paths.session(SESSION);
        // What an export in progress has, under the name every export once shared.
        fs::write(dir.join("session.har.partial"), "half").unwrap();
        let loaded = load(SESSION, &dir).unwrap();
        write(&loaded).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("session.har.partial")).unwrap(),
            "half"
        );
        fs::remove_file(dir.join("session.har.partial")).unwrap();

        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..25 {
                        write(&loaded).unwrap();
                    }
                });
            }
        });
        assert!(partials(&dir).is_empty());
    }

    #[test]
    fn the_partial_file_older_versions_left_is_removed() {
        let (_tmp, paths) = sample_paths();
        let dir = paths.session(SESSION);
        let old = dir.join("session.har.partial");
        fs::write(&old, "half").unwrap();
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        write(&load(SESSION, &dir).unwrap()).unwrap();
        assert!(!old.exists());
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
