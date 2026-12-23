//! Redaction for the Chrome DevTools Protocol events the extension records.
//! Each event type keeps its secrets in different fields; this module knows where.

use super::Redactor;
use serde_json::{Map, Value};

pub(super) fn redact(r: &mut Redactor, method: &str, params: &mut Value) {
    match method {
        "Network.requestWillBeSent" => {
            if let Some(request) = params.get_mut("request").and_then(Value::as_object_mut) {
                request_fields(r, request);
            }
            if let Some(response) = params.get_mut("redirectResponse").and_then(Value::as_object_mut) {
                response_fields(r, response);
            }
        }
        "Network.responseReceived" => {
            if let Some(response) = params.get_mut("response").and_then(Value::as_object_mut) {
                response_fields(r, response);
            }
        }
        "Page.frameNavigated" => {
            if let Some(frame) = params.get_mut("frame").and_then(Value::as_object_mut) {
                url_field(r, frame, "url");
            }
        }
        // Console arguments and exception text are free-form; walk all of it.
        "Runtime.consoleAPICalled" | "Runtime.exceptionThrown" | "Log.entryAdded" => r.json(params),
        _ => {}
    }
}

fn url_field(r: &mut Redactor, object: &mut Map<String, Value>, key: &str) {
    if let Some(Value::String(url)) = object.get_mut(key) {
        *url = r.url(url);
    }
}

fn request_fields(r: &mut Redactor, request: &mut Map<String, Value>) {
    url_field(r, request, "url");
    if let Some(headers) = request.get_mut("headers") {
        r.headers(headers);
    }
    if let Some(Value::String(body)) = request.get_mut("postData") {
        *body = r.body(body);
    }
    // Raw body chunks duplicate postData and cannot be redacted reliably.
    request.remove("postDataEntries");
}

fn response_fields(r: &mut Redactor, response: &mut Map<String, Value>) {
    url_field(r, response, "url");
    for key in ["headers", "requestHeaders"] {
        if let Some(headers) = response.get_mut(key) {
            r.headers(headers);
        }
    }
    // Raw header text and TLS details duplicate the maps above or add nothing for a report.
    for key in ["headersText", "requestHeadersText", "securityDetails"] {
        response.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MASK, Redactor};
    use serde_json::json;

    #[test]
    fn request_will_be_sent() {
        let mut r = Redactor::new();
        let mut p = json!({"request": {
            "url": "https://x.test/api?token=SECRET123&page=2",
            "headers": {"Authorization": "Bearer abc.def", "Accept": "application/json"},
            "postData": "{\"password\":\"hunter2\"}",
            "postDataEntries": [{"bytes": "eyJwYXNzd29yZCI6Imh1bnRlcjIifQ=="}]
        }});
        r.cdp_event("Network.requestWillBeSent", &mut p);
        let req = &p["request"];
        assert_eq!(req["url"], "https://x.test/api?token=[redacted]&page=2");
        assert_eq!(req["headers"]["Authorization"], MASK);
        assert_eq!(req["headers"]["Accept"], "application/json");
        assert_eq!(req["postData"], r#"{"password":"[redacted]"}"#);
        assert!(req.get("postDataEntries").is_none());
        assert_eq!(r.count(), 3);
    }

    #[test]
    fn response_received() {
        let mut r = Redactor::new();
        let mut p = json!({"response": {
            "url": "https://x.test/me",
            "status": 200,
            "headers": {"set-cookie": "sid=2", "content-type": "application/json"},
            "requestHeaders": {"cookie": "sid=1"},
            "headersText": "HTTP/1.1 200 OK\r\nset-cookie: sid=2"
        }});
        r.cdp_event("Network.responseReceived", &mut p);
        let resp = &p["response"];
        assert_eq!(resp["headers"]["set-cookie"], MASK);
        assert_eq!(resp["requestHeaders"]["cookie"], MASK);
        assert_eq!(resp["headers"]["content-type"], "application/json");
        assert!(resp.get("headersText").is_none());
    }

    #[test]
    fn console_text() {
        let mut r = Redactor::new();
        let mut p = json!({"type": "log", "args": [{"type": "string", "value": "auth Bearer abcdefghijkl"}]});
        r.cdp_event("Runtime.consoleAPICalled", &mut p);
        assert_eq!(p["args"][0]["value"], "auth [redacted]");
    }

    #[test]
    fn unknown_events_untouched() {
        let mut r = Redactor::new();
        let mut p = json!({"token": "x"});
        r.cdp_event("Page.loadEventFired", &mut p);
        assert_eq!(p, json!({"token": "x"}));
    }
}
