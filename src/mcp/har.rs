//! HAR 1.2 export of a session's requests, built from the report's parsed
//! requests. Everything in it was redacted when the session was recorded.
//! Response bodies are not recorded, so entries carry only the request body.
//! It holds what the report keeps: the listed requests, with headers and
//! bodies for the first of them, and values cut at the report's limits;
//! entries and the log say in a `comment` what was left out.
//!
//! Format: <http://www.softwareishard.com/blog/har-12-spec/>

use super::session_view::{Loaded, iso8601};
use crate::report::model::{Headers, Request};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;

pub const HAR_FILE: &str = "session.har";

const PAGE_ID: &str = "page_1";

/// The HAR document for a session.
pub fn build(loaded: &Loaded) -> Value {
    let rec = &loaded.recording;
    let entries: Vec<Value> = rec.requests.iter().map(entry).collect();
    let mut comment = "Recorded and redacted by stepcast. Response bodies are not recorded.".to_owned();
    let omitted = rec.requests_omitted();
    if omitted > 0 {
        comment.push_str(&format!(
            " {omitted} more requests were counted but not kept, because of the size limits."
        ));
    }
    json!({
        "log": {
            "version": "1.2",
            "creator": {"name": "stepcast", "version": env!("CARGO_PKG_VERSION")},
            "pages": [{
                "startedDateTime": iso8601(rec.started_at),
                "id": PAGE_ID,
                "title": if rec.title.is_empty() { &rec.url } else { &rec.title },
                "pageTimings": {"onContentLoad": -1, "onLoad": -1},
            }],
            "entries": entries,
            "comment": comment,
        }
    })
}

/// Writes `session.har` into the session folder and returns its path. The
/// file is written next to it first, as a new file (never through a link
/// left there), and moved into place.
pub fn write(loaded: &Loaded) -> Result<PathBuf> {
    let path = loaded.dir.join(HAR_FILE);
    let partial = loaded.dir.join(format!("{HAR_FILE}.partial"));
    let bytes = serde_json::to_vec_pretty(&build(loaded))?;
    // Left over from an export that was cut short.
    let _ = fs::remove_file(&partial);
    let written = File::create_new(&partial)
        .and_then(|mut file| file.write_all(&bytes))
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

fn entry(request: &Request) -> Value {
    // HAR's `time` is the sum of the timings. Chrome's finer timing is not
    // recorded, so the time to the response is `wait` and the rest is
    // `receive`. A request that ended without a response (it failed or was
    // cancelled) spent all its time waiting for one.
    let since_start = |at: f64| (at - request.started_at).max(0.0);
    let (wait, receive) = match (request.responded_at, request.finished_at) {
        (Some(responded), Some(finished)) => (since_start(responded), (finished - responded).max(0.0)),
        (Some(responded), None) => (since_start(responded), 0.0),
        (None, Some(finished)) => (since_start(finished), 0.0),
        (None, None) => (0.0, 0.0),
    };
    let time = wait + receive;
    let detail = request.detail.as_ref();
    let no_headers = Headers::default();
    let request_headers = detail.map_or(&no_headers, |d| &d.request_headers);
    let response_headers = detail.map_or(&no_headers, |d| &d.response_headers);
    let body = detail.and_then(|d| d.body.as_ref());
    let body_cut = detail.is_some_and(|d| d.body_cut);
    let mut entry = json!({
        "pageref": PAGE_ID,
        "startedDateTime": iso8601(request.started_at),
        "time": time,
        "request": {
            "method": request.method,
            "url": request.url,
            "httpVersion": "",
            "cookies": [],
            "headers": headers(request_headers),
            "queryString": query_string(&request.url),
            "headersSize": -1,
            // The size is unknown once the body was cut, or when it was not kept.
            "bodySize": match (detail, body) {
                (None, _) => -1,
                (Some(_), Some(_)) if body_cut => -1,
                (Some(_), Some(body)) => body.len() as i64,
                (Some(_), None) => 0,
            },
        },
        "response": {
            "status": request.status.unwrap_or(0),
            "statusText": "",
            "httpVersion": "",
            "cookies": [],
            "headers": headers(response_headers),
            // Response bodies are not recorded, so the HAR holds no content:
            // `size` is what `content` carries here, not the body's real size.
            "content": {"size": 0, "mimeType": request.mime_type},
            "redirectURL": header(response_headers, "location").unwrap_or_default(),
            "headersSize": -1,
            "bodySize": -1,
        },
        "cache": {},
        "timings": {"send": 0, "wait": wait, "receive": receive},
        "_resourceType": request.resource_type,
    });
    if let Some(body) = body {
        let mime = header(request_headers, "content-type").unwrap_or_default();
        entry["request"]["postData"] = json!({"mimeType": mime, "text": body});
    }
    let mut left_out = Vec::new();
    if detail.is_none() {
        left_out.push("headers and body were not kept, because of the size limits".to_owned());
    }
    if request.url_cut {
        left_out.push("the URL was cut short".to_owned());
    }
    if body_cut {
        left_out.push("the request body was cut short".to_owned());
    }
    let headers_omitted = request_headers.omitted + response_headers.omitted;
    if headers_omitted > 0 {
        left_out.push(format!("{headers_omitted} headers were left out"));
    }
    if !left_out.is_empty() {
        entry["comment"] = json!(format!("stepcast: {}.", left_out.join("; ")));
    }
    if let Some(failure) = &request.failure {
        entry["response"]["_error"] = json!(failure);
    }
    if request.canceled {
        entry["_canceled"] = json!(true);
    }
    entry
}

fn headers(headers: &Headers) -> Vec<Value> {
    headers
        .list
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect()
}

fn header(headers: &Headers, name: &str) -> Option<String> {
    headers
        .list
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

/// The URL's query parameters, as written (not percent-decoded).
fn query_string(url: &str) -> Vec<Value> {
    let without_fragment = url.split('#').next().unwrap_or_default();
    let Some((_, query)) = without_fragment.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            json!({"name": name, "value": value})
        })
        .collect()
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
