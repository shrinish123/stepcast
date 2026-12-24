//! HAR 1.2 export of a session's requests, built from the report's parsed
//! requests. Everything in it was redacted when the session was recorded.
//! Response bodies are not recorded, so entries carry only the request body.
//!
//! Format: <http://www.softwareishard.com/blog/har-12-spec/>

use super::session_view::{Loaded, iso8601};
use crate::report::model::Request;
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
            "comment": "Recorded and redacted by stepcast. Response bodies are not recorded.",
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
    let wait = request
        .responded_at
        .map_or(0.0, |at| (at - request.started_at).max(0.0));
    let receive = match (request.responded_at, request.finished_at) {
        (Some(responded), Some(finished)) => (finished - responded).max(0.0),
        _ => 0.0,
    };
    let time = request.duration().unwrap_or(wait + receive);
    let mut entry = json!({
        "pageref": PAGE_ID,
        "startedDateTime": iso8601(request.started_at),
        "time": time,
        "request": {
            "method": request.method,
            "url": request.url,
            "httpVersion": "",
            "cookies": [],
            "headers": headers(&request.request_headers),
            "queryString": query_string(&request.url),
            "headersSize": -1,
            "bodySize": request.body.as_ref().map_or(0, |b| b.len() as i64),
        },
        "response": {
            "status": request.status.unwrap_or(0),
            "statusText": "",
            "httpVersion": "",
            "cookies": [],
            "headers": headers(&request.response_headers),
            "content": {"size": -1, "mimeType": request.mime_type},
            "redirectURL": header(&request.response_headers, "location").unwrap_or_default(),
            "headersSize": -1,
            "bodySize": -1,
        },
        "cache": {},
        "timings": {"send": 0, "wait": wait, "receive": receive},
        "_resourceType": request.resource_type,
    });
    if let Some(body) = &request.body {
        let mime = header(&request.request_headers, "content-type").unwrap_or_default();
        entry["request"]["postData"] = json!({"mimeType": mime, "text": body});
    }
    if let Some(failure) = &request.failure {
        entry["response"]["_error"] = json!(failure);
    }
    if request.canceled {
        entry["_canceled"] = json!(true);
    }
    entry
}

fn headers(list: &[(String, String)]) -> Vec<Value> {
    list.iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect()
}

fn header(list: &[(String, String)], name: &str) -> Option<String> {
    list.iter()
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
            for key in ["send", "wait", "receive"] {
                assert!(entry["timings"][key].as_f64().unwrap() >= 0.0);
            }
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
