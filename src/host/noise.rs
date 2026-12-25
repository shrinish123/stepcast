//! Network requests that are noise rather than something the page asked a
//! server for, left out of a session: `data:` and `blob:` URLs, whose address
//! is the whole content (a 200 KB image was once recorded whole, twice), and
//! `chrome-extension://` URLs and requests made by an extension's frame.
//!
//! The extension leaves these out already (extension/src/network-log.js);
//! the host does too, in case an older or a changed extension does not. The
//! extension keeps its own extension's requests, which it never makes in a
//! page; the host does not know which extension is its own and drops them all.

use serde_json::Value;
use std::collections::HashSet;

/// Requests left out whose later events (`responseReceived`,
/// `loadingFinished`, ...) are still to come, remembered to leave those out
/// too. Past this, later events of new ones are kept: without their start,
/// the report and the MCP tools ignore them.
const MAX_REMEMBERED: usize = 10_000;

/// The scheme of `url`, `data` of `data:...`, or "" without one.
fn scheme_of(url: &str) -> &str {
    url.split_once(':').map_or("", |(scheme, _)| scheme)
}

/// Whether `url` is a `data:`, `blob:` or `chrome-extension:` address.
pub fn is_noise_url(url: &str) -> bool {
    let scheme = scheme_of(url);
    ["data", "blob", "chrome-extension"]
        .iter()
        .any(|noise| scheme.eq_ignore_ascii_case(noise))
}

/// Leaves noise out of one session's network events.
#[derive(Debug, Default)]
pub struct NoiseFilter {
    left_out: HashSet<String>,
}

impl NoiseFilter {
    /// Whether the event `method` with `params` is to be kept.
    pub fn keep(&mut self, method: &str, params: &Value) -> bool {
        if !method.starts_with("Network.") {
            return true;
        }
        let Some(id) = params["requestId"].as_str() else {
            return true;
        };
        match method {
            "Network.requestWillBeSent" => {
                let from = [&params["documentURL"], &params["initiator"]["url"]];
                let noise = params["request"]["url"].as_str().is_some_and(is_noise_url)
                    || from.iter().any(|url| {
                        url.as_str()
                            .is_some_and(|url| scheme_of(url).eq_ignore_ascii_case("chrome-extension"))
                    });
                if noise && self.left_out.len() < MAX_REMEMBERED {
                    self.left_out.insert(id.to_string());
                }
                !noise && !self.left_out.contains(id)
            }
            "Network.loadingFinished" | "Network.loadingFailed" => !self.left_out.remove(id),
            _ => !self.left_out.contains(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sent(id: &str, url: &str) -> Value {
        json!({"requestId": id, "request": {"method": "GET", "url": url}})
    }

    #[test]
    fn noise_urls() {
        for url in [
            "data:image/png;base64,AAAA",
            "DATA:text/plain,x",
            "blob:https://a.test/1",
            "chrome-extension://abc/frame.html",
        ] {
            assert!(is_noise_url(url), "{url}");
        }
        for url in [
            "https://a.test/data:x",
            "http://blob.test/",
            "about:blank",
            "",
            "databases",
        ] {
            assert!(!is_noise_url(url), "{url}");
        }
    }

    #[test]
    fn a_noise_request_is_left_out_with_its_later_events() {
        let mut filter = NoiseFilter::default();
        assert!(!filter.keep(
            "Network.requestWillBeSent",
            &sent("1", "data:image/png;base64,AAAA")
        ));
        assert!(!filter.keep(
            "Network.responseReceived",
            &json!({"requestId": "1", "response": {"status": 200}})
        ));
        assert!(!filter.keep("Network.loadingFinished", &json!({"requestId": "1"})));
        // Forgotten once it finished.
        assert!(filter.left_out.is_empty());
        assert!(filter.keep("Network.requestWillBeSent", &sent("2", "https://a.test/api")));
        assert!(filter.keep("Network.loadingFinished", &json!({"requestId": "2"})));
        assert!(filter.keep("Runtime.consoleAPICalled", &json!({"type": "log"})));
    }

    #[test]
    fn requests_an_extension_frame_makes_are_left_out() {
        let mut filter = NoiseFilter::default();
        let from_frame = json!({"requestId": "3", "documentURL": "Chrome-Extension://abc/frame.html",
            "request": {"url": "https://vault.test/sync"}});
        assert!(!filter.keep("Network.requestWillBeSent", &from_frame));
        let by_script = json!({"requestId": "4", "initiator": {"type": "script", "url": "chrome-extension://abc/inject.js"},
            "request": {"url": "https://vault.test/icon"}});
        assert!(!filter.keep("Network.requestWillBeSent", &by_script));
        assert!(!filter.keep("Network.loadingFailed", &json!({"requestId": "4"})));
    }

    #[test]
    fn a_redirect_to_noise_leaves_out_the_rest_of_the_request() {
        let mut filter = NoiseFilter::default();
        assert!(filter.keep("Network.requestWillBeSent", &sent("5", "https://a.test/img")));
        assert!(!filter.keep(
            "Network.requestWillBeSent",
            &sent("5", "data:image/gif;base64,R0")
        ));
        assert!(!filter.keep("Network.loadingFinished", &json!({"requestId": "5"})));
    }
}
