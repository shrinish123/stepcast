//! A synthetic recorded session, as the extension sends it to the host:
//! native messaging frames (a 32-bit little-endian length, then JSON).
//!
//! The shape follows a heavy real session (requests with full header sets
//! and JSON bodies, console calls with previews and stack traces, an rrweb
//! stream of large snapshots and many mutations, screenshots and a video),
//! scaled up: the content is made up, from a seeded generator, so every run
//! of a given scale and [`VERSION`] writes the same bytes.

use base64::Engine;
use serde_json::{Map, Value, json};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Bumped whenever the generator changes what it writes, so a cached
/// frames file of another version is not reused.
pub const VERSION: u32 = 1;

/// What a scale of 1 holds; a scale of N holds N times as much of each,
/// in one session.
pub struct Plan {
    pub requests: usize,
    pub console: usize,
    pub exceptions: usize,
    pub log_entries: usize,
    pub navigations: usize,
    pub replay_events_per_page: usize,
    pub snapshot_nodes: usize,
    pub steps: usize,
    pub shots: usize,
    pub video_chunks: usize,
    /// WebSocket messages, over [`SOCKETS`] sockets a round; none unless
    /// `STEPCAST_BENCH_WS=1` ([`websockets`]).
    pub ws_frames: usize,
}

/// Sockets open in each round of a session with WebSocket messages.
const SOCKETS: usize = 3;

/// Whether the session has WebSocket messages (`STEPCAST_BENCH_WS=1`):
/// 1,500 a scale, JSON (GraphQL subscriptions, auth messages with
/// tokens), Socket.IO events, STOMP frames, and binary ones.
fn websockets() -> bool {
    std::env::var_os("STEPCAST_BENCH_WS").is_some_and(|v| v == "1")
}

impl Plan {
    pub fn scaled(scale: usize) -> Self {
        Self {
            requests: 600 * scale,
            console: 1500 * scale,
            exceptions: 60 * scale,
            log_entries: 120 * scale,
            navigations: 2 * scale,
            replay_events_per_page: 600,
            snapshot_nodes: 3000,
            steps: 30 * scale,
            shots: 30 * scale,
            video_chunks: 120 * scale,
            ws_frames: if websockets() { 1500 * scale } else { 0 },
        }
    }
}

/// What a generated frames file holds, for throughput figures.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    pub frames: usize,
    pub bytes: u64,
    pub cdp: usize,
    pub response_bodies: usize,
    pub response_body_bytes: u64,
    pub replay_batches: usize,
    pub replay_events: usize,
    pub shots: usize,
    pub video_chunks: usize,
}

/// SplitMix64: small, fast and the same everywhere.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    pub fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }

    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }

    /// `len` characters of [A-Za-z0-9], as opaque tokens are.
    pub fn token(&mut self, len: usize) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        (0..len).map(|_| self.pick(ALPHABET) as char).collect()
    }

    pub fn hex(&mut self, len: usize) -> String {
        (0..len)
            .map(|_| char::from_digit(self.below(16) as u32, 16).unwrap())
            .collect()
    }

    pub fn uuid(&mut self) -> String {
        format!(
            "{}-{}-{}-{}-{}",
            self.hex(8),
            self.hex(4),
            self.hex(4),
            self.hex(4),
            self.hex(12)
        )
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            out.extend_from_slice(&self.next().to_le_bytes());
        }
        out.truncate(len);
        out
    }
}

const WORDS: &[&str] = &[
    "project",
    "build",
    "status",
    "review",
    "pending",
    "approved",
    "screenshot",
    "baseline",
    "compare",
    "the",
    "a",
    "of",
    "and",
    "to",
    "in",
    "for",
    "with",
    "user",
    "team",
    "update",
    "dashboard",
    "settings",
    "report",
    "item",
    "list",
    "view",
    "change",
    "result",
    "page",
    "browser",
    "device",
    "region",
    "label",
    "created",
    "by",
    "on",
    "is",
    "was",
    "new",
    "old",
];

const NAMES: &[&str] = &[
    "Sam Patel",
    "Ana Ruiz",
    "Lee Chen",
    "Kim Osei",
    "Ravi Iyer",
    "Mia Novak",
    "Tom Berg",
];

fn sentence(rng: &mut Rng, words: usize) -> String {
    let mut out = String::new();
    for i in 0..words {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(rng.pick(WORDS));
    }
    out
}

fn sentence_between(rng: &mut Rng, lo: usize, hi: usize) -> String {
    let words = rng.range(lo, hi);
    sentence(rng, words)
}

/// A record an API returns: ids, names, emails, dates, flags, nested objects.
fn api_record(rng: &mut Rng, i: usize) -> Value {
    let name = rng.pick(NAMES);
    json!({
        "id": 100_000 + i,
        "uuid": rng.uuid(),
        "name": format!("{} {}", sentence(rng, 2), i),
        "status": rng.pick(&["pending", "approved", "rejected", "running"]),
        "created_at": format!("2026-12-{:02}T{:02}:{:02}:{:02}.{:03}Z", rng.range(1, 28), rng.below(24), rng.below(60), rng.below(60), rng.below(1000)),
        "owner": {"name": name, "email": format!("{}@example.test", name.split(' ').next().unwrap().to_lowercase()), "role": "member"},
        "counts": {"total": rng.below(5000), "changed": rng.below(300), "failed": rng.below(20)},
        "tags": [sentence(rng, 1), sentence(rng, 1)],
        "browser": {"name": rng.pick(&["chrome", "firefox", "safari", "edge"]), "version": format!("{}.0.{}", rng.range(100, 131), rng.below(9000))},
        "viewport": [rng.pick(&[1280, 1440, 1920]), rng.pick(&[720, 900, 1080])],
        "url": format!("https://app.example.test/projects/{}/builds/{}?tab=changes&page={}", rng.below(900), rng.uuid(), rng.below(9)),
        "description": sentence_between(rng, 5, 30),
        "active": rng.chance(70),
        "score": (rng.below(10_000) as f64) / 100.0,
    })
}

/// A JSON API body of about `size` bytes; now and then with a secret in it,
/// as login and token endpoints return.
pub fn json_body(rng: &mut Rng, size: usize) -> String {
    let mut items = Vec::new();
    let mut len = 0;
    let mut i = 0;
    while len < size {
        let record = api_record(rng, i);
        len += record.to_string().len() + 1;
        items.push(record);
        i += 1;
    }
    let mut body = Map::new();
    body.insert("data".into(), Value::Array(items));
    body.insert("page".into(), json!({"number": 1, "size": i, "total": i * 7}));
    if rng.chance(5) {
        body.insert("access_token".into(), Value::String(rng.token(40)));
        body.insert("refresh_token".into(), Value::String(rng.token(48)));
    }
    Value::Object(body).to_string()
}

/// Script text of about `size` bytes: minified-looking code with string
/// literals and URLs.
fn script_body(rng: &mut Rng, size: usize) -> String {
    let mut out = String::with_capacity(size + 200);
    let mut n = 0;
    while out.len() < size {
        n += 1;
        out.push_str(&format!(
            "function f{n}(a,b){{var c=a.{}||\"{}\";if(b>{})return fetch(\"/api/v2/{}/\"+c);return c.split(\",\").map(function(x){{return x.trim()}})}}",
            rng.pick(WORDS),
            sentence(rng, 3),
            rng.below(100),
            rng.pick(WORDS)
        ));
    }
    out
}

fn css_body(rng: &mut Rng, size: usize) -> String {
    let mut out = String::with_capacity(size + 120);
    let mut n = 0;
    while out.len() < size {
        n += 1;
        out.push_str(&format!(
            ".c{n}-{}{{color:#{};margin:{}px {}px;background:url(/img/{}.png?v={})}}\n",
            rng.pick(WORDS),
            rng.hex(6),
            rng.below(24),
            rng.below(24),
            rng.below(500),
            rng.below(9)
        ));
    }
    out
}

fn html_body(rng: &mut Rng, size: usize) -> String {
    let mut out = String::from("<!doctype html><html><head><title>App</title></head><body>");
    while out.len() < size {
        out.push_str(&format!(
            "<div class=\"row\"><a href=\"/items/{}\">{}</a><span>{}</span></div>",
            rng.below(10_000),
            sentence(rng, 4),
            sentence(rng, 8)
        ));
    }
    out.push_str("</body></html>");
    out
}

/// A body size: mostly small, some tens of KB, a few up to 1 MB.
fn body_size(rng: &mut Rng) -> usize {
    match rng.below(100) {
        0 => rng.range(800_000, 1_000_000),
        1..=4 => rng.range(64_000, 256_000),
        5..=29 => rng.range(8_000, 64_000),
        _ => rng.range(500, 8_000),
    }
}

fn jwt(rng: &mut Rng) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = b64.encode(br#"{"alg":"RS256","typ":"JWT","kid":"k1"}"#);
    let claims = b64.encode(
        format!(
            r#"{{"sub":"{}","iat":1798200000,"exp":1798203600,"scope":"read write","org":{}}}"#,
            rng.uuid(),
            rng.below(9999)
        )
        .as_bytes(),
    );
    format!("{header}.{claims}.{}", rng.token(86))
}

struct Session {
    rng: Rng,
    t: f64,
    out: BufWriter<File>,
    stats: Stats,
    id: String,
    /// The session's current credentials: a login gets new ones now and then.
    jwt: String,
    sid: String,
    csrf: String,
}

impl Session {
    fn frame(&mut self, msg: &Value) {
        let body = serde_json::to_vec(msg).unwrap();
        self.out.write_all(&(body.len() as u32).to_le_bytes()).unwrap();
        self.out.write_all(&body).unwrap();
        self.stats.frames += 1;
        self.stats.bytes += 4 + body.len() as u64;
    }

    fn tick(&mut self, ms: usize) -> f64 {
        self.t += ms as f64 + (self.rng.below(1000) as f64) / 1000.0;
        self.t
    }

    fn cdp(&mut self, method: &str, params: Value) {
        let t = self.tick(3);
        let msg = json!({"type": "cdp", "session": self.id, "t": t, "method": method, "params": params});
        self.frame(&msg);
        self.stats.cdp += 1;
    }

    fn socket_id(round: usize, i: usize) -> String {
        format!("ws{round}.{i}")
    }

    fn open_sockets(&mut self, round: usize) {
        for i in 0..SOCKETS {
            let id = Self::socket_id(round, i);
            let url = [
                "wss://api.example.test/graphql",
                "wss://rt.example.test/socket.io/?EIO=4&transport=websocket",
                "wss://mq.example.test/stomp",
            ][i];
            let initiator = self.initiator();
            self.cdp(
                "Network.webSocketCreated",
                json!({"requestId": id, "url": url, "initiator": initiator}),
            );
            let headers = self.request_headers(url, true);
            self.cdp(
                "Network.webSocketWillSendHandshakeRequest",
                json!({"requestId": id, "timestamp": self.t / 1000.0, "wallTime": self.t / 1000.0, "request": {"headers": headers}}),
            );
            let key = self.rng.token(28);
            self.cdp(
                "Network.webSocketHandshakeResponseReceived",
                json!({"requestId": id, "timestamp": self.t / 1000.0, "response": {"status": 101, "statusText": "Switching Protocols",
                    "headers": {"Upgrade": "websocket", "Connection": "Upgrade", "Sec-WebSocket-Accept": key, "Set-Cookie": format!("sid={}; Path=/; HttpOnly", self.sid)}}}),
            );
        }
    }

    fn ws_frame(&mut self, round: usize) {
        // Mostly plain JSON (GraphQL subscriptions), as most sockets are;
        // Socket.IO and STOMP, read by their shape too, now and then.
        let i = match self.rng.below(100) {
            0..70 => 0,
            70..85 => 1,
            _ => 2,
        };
        let id = Self::socket_id(round, i);
        let sent = self.rng.chance(30);
        let ts = self.t / 1000.0;
        let (opcode, payload) = if self.rng.chance(10) {
            let len = self.rng.range(256, 8192);
            (
                2,
                base64::engine::general_purpose::STANDARD.encode(self.rng.bytes(len)),
            )
        } else {
            let size = self.rng.range(80, 4000);
            let body = json_body(&mut self.rng, size);
            let text = match (i, sent, self.rng.chance(5)) {
                (0, true, true) => format!(
                    r#"{{"type":"connection_init","payload":{{"Authorization":"Bearer {}"}}}}"#,
                    self.jwt
                ),
                (0, _, _) => format!(
                    r#"{{"id":"{}","type":"next","payload":{{"data":{body}}}}}"#,
                    self.rng.below(50)
                ),
                (1, true, true) => format!(r#"40{{"token":"{}"}}"#, self.sid),
                (1, _, _) => format!(r#"42["update",{body}]"#),
                (_, true, true) => format!(
                    "CONNECT\naccept-version:1.2\nlogin:sam\npasscode:{}\n\n\0",
                    self.rng.token(16)
                ),
                _ => format!(
                    "MESSAGE\ndestination:/topic/builds\ncontent-type:application/json\nmessage-id:{}\n\n{body}\0",
                    self.rng.below(100_000)
                ),
            };
            (1, text)
        };
        let method = if sent {
            "Network.webSocketFrameSent"
        } else {
            "Network.webSocketFrameReceived"
        };
        let mut frame = json!({"opcode": opcode, "mask": sent, "payloadData": payload});
        if opcode == 2 {
            // As the extension sends them: the size, not the bytes.
            frame["payloadLength"] = json!(frame["payloadData"].as_str().unwrap().len() / 4 * 3);
            frame["payloadData"] = json!("");
        }
        self.cdp(
            method,
            json!({"requestId": id, "timestamp": ts, "response": frame}),
        );
    }

    fn close_sockets(&mut self, round: usize) {
        for i in 0..SOCKETS {
            let id = Self::socket_id(round, i);
            self.cdp(
                "Network.webSocketClosed",
                json!({"requestId": id, "timestamp": self.t / 1000.0}),
            );
        }
    }

    fn rotate_credentials(&mut self) {
        self.jwt = jwt(&mut self.rng);
        self.sid = self.rng.token(32);
        self.csrf = self.rng.hex(40);
    }

    fn request_headers(&mut self, url: &str, api: bool) -> Value {
        let rng = &mut self.rng;
        let mut h = Map::new();
        h.insert(
            "Accept".into(),
            json!(if api {
                "application/json, text/plain, */*"
            } else {
                "*/*"
            }),
        );
        h.insert("Accept-Language".into(), json!("en-GB,en;q=0.9"));
        h.insert(
            "Referer".into(),
            json!("https://app.example.test/projects/42/builds?tab=changes"),
        );
        h.insert("User-Agent".into(), json!("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"));
        h.insert(
            "sec-ch-ua".into(),
            json!("\"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\""),
        );
        h.insert("sec-ch-ua-mobile".into(), json!("?0"));
        h.insert("sec-ch-ua-platform".into(), json!("\"macOS\""));
        if api {
            h.insert("Authorization".into(), json!(format!("Bearer {}", self.jwt)));
            h.insert("X-CSRF-Token".into(), json!(self.csrf));
            h.insert("X-Request-Id".into(), json!(rng.uuid()));
            h.insert(
                "Cookie".into(),
                json!(format!(
                    "sid={}; _ga=GA1.1.{}.{}; theme=dark; locale=en; _dd_s=rum=0&id={}&expire={}",
                    self.sid,
                    rng.below(1 << 30),
                    rng.below(1 << 30),
                    rng.uuid(),
                    rng.below(1 << 30)
                )),
            );
        }
        if url.contains("/api/") {
            h.insert("Content-Type".into(), json!("application/json"));
        }
        Value::Object(h)
    }

    fn response_headers(&mut self, mime: &str, len: usize) -> Value {
        let rng = &mut self.rng;
        let mut h = Map::new();
        h.insert("content-type".into(), json!(mime));
        h.insert("content-length".into(), json!(len.to_string()));
        h.insert("date".into(), json!("Fri, 25 Dec 2026 13:29:01 GMT"));
        h.insert(
            "cache-control".into(),
            json!("no-cache, no-store, must-revalidate"),
        );
        h.insert("server".into(), json!("envoy"));
        h.insert(
            "x-envoy-upstream-service-time".into(),
            json!(rng.below(400).to_string()),
        );
        h.insert(
            "strict-transport-security".into(),
            json!("max-age=31536000; includeSubDomains"),
        );
        h.insert(
            "access-control-allow-origin".into(),
            json!("https://app.example.test"),
        );
        h.insert("access-control-allow-credentials".into(), json!("true"));
        h.insert("vary".into(), json!("Origin, Accept-Encoding"));
        h.insert("x-trace-id".into(), json!(rng.hex(32)));
        if rng.chance(3) {
            h.insert(
                "set-cookie".into(),
                json!(format!(
                    "sid={}; Path=/; HttpOnly; Secure; SameSite=Lax",
                    self.sid
                )),
            );
        }
        Value::Object(h)
    }

    fn initiator(&mut self) -> Value {
        let frames: Vec<Value> = (0..self.rng.range(2, 8)).map(|i| self.call_frame(i)).collect();
        json!({"type": "script", "stack": {"callFrames": frames}})
    }

    fn call_frame(&mut self, i: usize) -> Value {
        let rng = &mut self.rng;
        json!({
            "functionName": format!("{}{}", rng.pick(&["fetchData", "render", "useQuery", "dispatch", "onClick", ""]), i),
            "scriptId": rng.below(900).to_string(),
            "url": format!("https://cdn.example.test/static/js/{}.{}.chunk.js", rng.pick(WORDS), rng.hex(8)),
            "lineNumber": rng.below(4000),
            "columnNumber": rng.below(90_000),
        })
    }

    fn request(&mut self, n: usize) {
        if n.is_multiple_of(150) {
            self.rotate_credentials();
        }
        let rng = &mut self.rng;
        let (kind, mime) = rng.pick(&[
            ("api", "application/json"),
            ("api", "application/json"),
            ("api", "application/json"),
            ("api", "application/json"),
            ("api", "application/json"),
            ("script", "application/javascript"),
            ("script", "application/javascript"),
            ("css", "text/css"),
            ("html", "text/html; charset=utf-8"),
            ("image", "image/png"),
            ("font", "font/woff2"),
        ]);
        let id = format!("{}.{n}", rng.range(1000, 99_999));
        let url = match kind {
            "api" => format!(
                "https://api.example.test/api/v2/projects/{}/{}?page={}&limit=50&sort=-created_at",
                rng.below(900),
                rng.pick(&["builds", "screenshots", "comparisons", "regions", "users"]),
                rng.below(20)
            ),
            "script" => format!(
                "https://cdn.example.test/static/js/{}.{}.chunk.js",
                rng.pick(WORDS),
                rng.hex(8)
            ),
            "css" => format!(
                "https://cdn.example.test/static/css/{}.{}.css",
                rng.pick(WORDS),
                rng.hex(8)
            ),
            "image" => format!(
                "https://cdn.example.test/img/{}.png?w=320&sig={}",
                rng.below(5000),
                rng.hex(24)
            ),
            "font" => "https://cdn.example.test/fonts/inter.woff2".to_string(),
            _ => format!("https://app.example.test/projects/{}", rng.below(900)),
        };
        let post = kind == "api" && rng.chance(30);
        let api = kind == "api";
        let mut request = json!({
            "url": url,
            "method": if post { "POST" } else { "GET" },
            "headers": self.request_headers(&url, api),
            "mixedContentType": "none",
            "initialPriority": "High",
            "referrerPolicy": "strict-origin-when-cross-origin",
            "isSameSite": true,
        });
        if post {
            let size = self.rng.range(200, 20_000);
            let mut body = json_body(&mut self.rng, size);
            if self.rng.chance(4) {
                body = format!(
                    "{{\"email\":\"sam@example.test\",\"password\":\"{}\",\"remember\":true}}",
                    self.rng.token(14)
                );
            }
            request["postData"] = json!(body);
            request["hasPostData"] = json!(true);
        }
        let initiator = self.initiator();
        let loader = self.rng.hex(32).to_uppercase();
        let wall = 1_798_200_000.0 + self.t / 1000.0;
        self.cdp(
            "Network.requestWillBeSent",
            json!({
                "requestId": id,
                "loaderId": loader,
                "documentURL": "https://app.example.test/projects/42/builds",
                "request": request,
                "timestamp": self.t / 1000.0,
                "wallTime": wall,
                "initiator": initiator,
                "redirectHasExtraInfo": false,
                "type": match kind { "api" => "XHR", "script" => "Script", "css" => "Stylesheet", "image" => "Image", "font" => "Font", _ => "Document" },
                "frameId": "F1A2B3C4D5E6F7A8B9C0D1E2F3A4B5C6",
                "hasUserGesture": false,
            }),
        );
        let failed = self.rng.chance(2);
        if failed {
            self.cdp(
                "Network.loadingFailed",
                json!({"requestId": id, "timestamp": self.t / 1000.0, "type": "XHR", "errorText": "net::ERR_CONNECTION_RESET", "canceled": false}),
            );
            return;
        }
        let size = body_size(&mut self.rng);
        let status = if self.rng.chance(4) {
            500
        } else if self.rng.chance(3) {
            404
        } else {
            200
        };
        let headers = self.response_headers(mime, size);
        let connection = self.rng.below(900);
        self.cdp(
            "Network.responseReceived",
            json!({
                "requestId": id,
                "loaderId": "8E2C0A6F0B1D4E5F9A7B3C2D1E0F9A8B",
                "timestamp": self.t / 1000.0,
                "type": "XHR",
                "response": {
                    "url": url,
                    "status": status,
                    "statusText": if status == 200 { "OK" } else { "Error" },
                    "headers": headers,
                    "mimeType": mime.split(';').next().unwrap(),
                    "charset": "utf-8",
                    "connectionReused": true,
                    "connectionId": connection,
                    "remoteIPAddress": "203.0.113.10",
                    "remotePort": 443,
                    "fromDiskCache": false,
                    "fromServiceWorker": false,
                    "encodedDataLength": size / 3,
                    "timing": {"requestTime": self.t / 1000.0, "dnsStart": -1, "dnsEnd": -1, "connectStart": -1, "sendStart": 0.2, "sendEnd": 0.3, "receiveHeadersEnd": 48.5},
                    "responseTime": wall * 1000.0,
                    "protocol": "h2",
                    "securityState": "secure",
                },
                "hasExtraInfo": false,
                "frameId": "F1A2B3C4D5E6F7A8B9C0D1E2F3A4B5C6",
            }),
        );
        self.cdp(
            "Network.loadingFinished",
            json!({"requestId": id, "timestamp": self.t / 1000.0, "encodedDataLength": size / 3 + 400}),
        );
        // The panels branch adds response bodies, sent after the request finished.
        if self.rng.chance(70) {
            let (body, base64) = match kind {
                "api" => (json_body(&mut self.rng, size), false),
                "script" => (script_body(&mut self.rng, size), false),
                "css" => (css_body(&mut self.rng, size.min(200_000)), false),
                "html" => (html_body(&mut self.rng, size.min(200_000)), false),
                _ => {
                    let mut bytes = self.rng.bytes(size.min(120_000));
                    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
                    (base64::engine::general_purpose::STANDARD.encode(bytes), true)
                }
            };
            self.stats.response_bodies += 1;
            self.stats.response_body_bytes += body.len() as u64;
            self.cdp(
                "Network.responseBody",
                json!({"requestId": id, "mimeType": mime, "base64Encoded": base64, "body": body, "size": size}),
            );
        }
    }

    fn console(&mut self) {
        let rng = &mut self.rng;
        let level = rng.pick(&["log", "log", "log", "info", "debug", "warning", "error"]);
        let mut args = vec![
            json!({"type": "string", "value": format!("[{}] {}", rng.pick(&["api", "store", "router", "ui"]), sentence_between(rng, 3, 14))}),
        ];
        if rng.chance(60) {
            let props: Vec<Value> = (0..rng.range(3, 8))
                .map(|i| {
                    let (name, value) = match i {
                        0 => ("id".to_string(), rng.below(100_000).to_string()),
                        1 => (
                            "status".to_string(),
                            rng.pick(&["pending", "ok", "failed"]).to_string(),
                        ),
                        2 if rng.chance(10) => ("token".to_string(), rng.token(32)),
                        _ => (rng.pick(WORDS).to_string(), sentence(rng, 3)),
                    };
                    json!({"name": name, "type": "string", "value": value})
                })
                .collect();
            args.push(json!({
                "type": "object",
                "className": "Object",
                "description": "Object",
                "objectId": format!("{}.{}.{}", rng.below(1 << 30), rng.below(10), rng.below(1000)),
                "preview": {"type": "object", "description": "Object", "overflow": false, "properties": props},
            }));
        }
        if rng.chance(30) {
            args.push(json!({"type": "number", "value": rng.below(10_000), "description": rng.below(10_000).to_string()}));
        }
        if level == "error" {
            let stack: String = (0..8)
                .map(|i| {
                    format!(
                        "\n    at {}{i} (https://cdn.example.test/static/js/main.{}.js:{}:{})",
                        rng.pick(WORDS),
                        rng.hex(8),
                        rng.below(4000),
                        rng.below(90_000)
                    )
                })
                .collect();
            args.push(json!({"type": "object", "subtype": "error", "className": "TypeError", "description": format!("TypeError: Cannot read properties of undefined (reading '{}'){stack}", rng.pick(WORDS))}));
        }
        let frames: Vec<Value> = (0..self.rng.range(3, 12)).map(|i| self.call_frame(i)).collect();
        self.cdp(
            "Runtime.consoleAPICalled",
            json!({
                "type": level,
                "args": args,
                "executionContextId": 1,
                "timestamp": 1_798_200_000_000.0 + self.t,
                "stackTrace": {"callFrames": frames},
            }),
        );
    }

    fn exception(&mut self) {
        let frames: Vec<Value> = (0..self.rng.range(4, 14)).map(|i| self.call_frame(i)).collect();
        let rng = &mut self.rng;
        let stack: String = (0..10)
            .map(|i| {
                format!(
                    "\n    at {}{i} (https://cdn.example.test/static/js/main.{}.js:{}:{})",
                    rng.pick(WORDS),
                    rng.hex(8),
                    rng.below(4000),
                    rng.below(90_000)
                )
            })
            .collect();
        let params = json!({
            "timestamp": 1_798_200_000_000.0 + self.t,
            "exceptionDetails": {
                "exceptionId": rng.below(1000),
                "text": "Uncaught",
                "lineNumber": rng.below(4000),
                "columnNumber": rng.below(90_000),
                "scriptId": rng.below(900).to_string(),
                "url": "https://cdn.example.test/static/js/main.js",
                "stackTrace": {"callFrames": frames},
                "exception": {"type": "object", "subtype": "error", "className": "Error", "description": format!("Error: request failed with status 500{stack}")},
                "executionContextId": 1,
            },
        });
        self.cdp("Runtime.exceptionThrown", params);
    }

    fn log_entry(&mut self) {
        let rng = &mut self.rng;
        let url = format!(
            "https://api.example.test/api/v2/projects/{}/builds",
            rng.below(900)
        );
        let request = format!("{}.{}", rng.below(99_999), rng.below(9999));
        self.cdp(
            "Log.entryAdded",
            json!({"entry": {
                "source": "network",
                "level": "error",
                "text": "Failed to load resource: the server responded with a status of 500 ()",
                "timestamp": 1_798_200_000_000.0 + self.t,
                "url": url,
                "networkRequestId": request,
            }}),
        );
    }

    fn navigate(&mut self, n: usize) {
        let url = format!(
            "https://app.example.test/projects/{}/builds/{n}",
            self.rng.below(900)
        );
        let loader = self.rng.hex(32);
        self.cdp(
            "Page.frameNavigated",
            json!({"frame": {"id": "F1A2B3C4D5E6F7A8B9C0D1E2F3A4B5C6", "loaderId": loader, "url": url, "domainAndRegistry": "example.test", "securityOrigin": "https://app.example.test", "mimeType": "text/html", "adFrameStatus": {"adFrameType": "none"}, "secureContextType": "Secure", "crossOriginIsolatedContextType": "NotIsolated", "gatedAPIFeatures": []}, "type": "Navigation"}),
        );
        self.cdp("Page.loadEventFired", json!({"timestamp": self.t / 1000.0}));
    }

    fn step(&mut self, n: usize) {
        let t = self.tick(400);
        let input = n % 3 == 1;
        let rng = &mut self.rng;
        let msg = json!({
            "type": "step", "session": self.id, "t": t,
            "kind": if input { "input" } else { "click" },
            "element": {"tag": if input { "input" } else { "button" }, "role": if input { "textbox" } else { "button" }, "name": sentence(rng, 2), "testid": format!("btn-{}", rng.pick(WORDS)), "id": "", "inputType": if input { "text" } else { "" }, "placeholder": ""},
            "url": "https://app.example.test/projects/42/builds?tab=changes",
            "value": if input { json!(sentence(rng, 2)) } else { Value::Null },
        });
        self.frame(&msg);
    }

    fn shot(&mut self, n: usize, last: &mut Option<String>) {
        let t = self.tick(50);
        let unchanged = last.is_some() && self.rng.chance(20);
        let data = if unchanged {
            String::new()
        } else {
            let len = self.rng.range(20_000, 45_000);
            let mut bytes = self.rng.bytes(len);
            bytes[..4].copy_from_slice(b"RIFF");
            bytes[4..8].copy_from_slice(&((len - 8) as u32).to_le_bytes());
            bytes[8..16].copy_from_slice(b"WEBPVP8 ");
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            *last = Some(String::new());
            data
        };
        let msg = json!({
            "type": "shot", "session": self.id, "t": t, "label": format!("after step {n}"),
            "data": data, "unchanged": unchanged,
            "wait": {"step": t - 300.0, "ms": 300, "outcome": "settled"},
        });
        self.frame(&msg);
        self.stats.shots += 1;
    }

    fn video_chunk(&mut self, seq: usize) {
        let t = self.tick(5);
        let mut bytes = self.rng.bytes(32 * 1024);
        if seq == 0 {
            bytes[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
        }
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        let msg = json!({"type": "video-chunk", "session": self.id, "t": t, "seq": seq, "data": data});
        self.frame(&msg);
        self.stats.video_chunks += 1;
    }

    fn replay_batch(&mut self, segment: &str, seq: &mut u64, events: Vec<Value>) {
        self.stats.replay_batches += 1;
        self.stats.replay_events += events.len();
        let msg =
            json!({"type": "replay", "session": self.id, "segment": segment, "seq": *seq, "events": events});
        *seq += 1;
        self.frame(&msg);
    }
}

/// An rrweb DOM tree of about `nodes` nodes: nested sections, tables of
/// rows with links, text and inputs, and a stylesheet.
struct Dom<'a> {
    rng: &'a mut Rng,
    next_id: u64,
}

impl Dom<'_> {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn text(&mut self) -> Value {
        let words = self.rng.range(1, 12);
        json!({"type": 3, "id": self.id(), "textContent": sentence(self.rng, words)})
    }

    fn element(&mut self, budget: usize, depth: usize) -> Value {
        let id = self.id();
        let tag = self.rng.pick(&[
            "div", "div", "div", "span", "a", "li", "td", "button", "input", "img", "p",
        ]);
        let mut attributes = Map::new();
        attributes.insert(
            "class".into(),
            json!(format!(
                "{} {}-{} css-{}",
                self.rng.pick(WORDS),
                self.rng.pick(WORDS),
                self.rng.below(9),
                self.rng.hex(6)
            )),
        );
        match tag {
            "a" => {
                attributes.insert(
                    "href".into(),
                    json!(format!(
                        "https://app.example.test/projects/{}/builds/{}?tab=changes",
                        self.rng.below(900),
                        self.rng.below(90_000)
                    )),
                );
            }
            "input" => {
                attributes.insert(
                    "type".into(),
                    json!(self.rng.pick(&["text", "email", "search", "password"])),
                );
                attributes.insert("value".into(), json!(sentence(self.rng, 2)));
                attributes.insert("placeholder".into(), json!("Search builds"));
            }
            "img" => {
                attributes.insert(
                    "src".into(),
                    json!(format!(
                        "https://cdn.example.test/img/{}.png?sig={}",
                        self.rng.below(5000),
                        self.rng.hex(24)
                    )),
                );
                attributes.insert("alt".into(), json!(sentence(self.rng, 3)));
            }
            _ => {}
        }
        if self.rng.chance(30) {
            attributes.insert(
                "data-testid".into(),
                json!(format!("{}-{}", self.rng.pick(WORDS), self.rng.below(999))),
            );
        }
        let mut children = Vec::new();
        if !matches!(tag, "input" | "img") && depth < 40 {
            let mut left = budget.saturating_sub(1);
            while left > 0 {
                if left < 3 || self.rng.chance(35) {
                    children.push(self.text());
                    left -= 1;
                } else {
                    let share = self.rng.range(1, left.min(400));
                    children.push(self.element(share, depth + 1));
                    left -= share;
                }
            }
        }
        json!({"type": 2, "id": id, "tagName": tag, "attributes": attributes, "childNodes": children})
    }

    fn snapshot(&mut self, nodes: usize) -> Value {
        let css = css_body(self.rng, 60_000);
        let style = json!({"type": 2, "id": self.id(), "tagName": "style", "attributes": {"_cssText": css}, "childNodes": []});
        let body = self.element(nodes, 0);
        json!({"type": 0, "id": 1, "childNodes": [
            {"type": 1, "id": self.id(), "name": "html", "publicId": "", "systemId": ""},
            {"type": 2, "id": self.id(), "tagName": "html", "attributes": {"lang": "en"}, "childNodes": [
                {"type": 2, "id": self.id(), "tagName": "head", "attributes": {}, "childNodes": [style]},
                {"type": 2, "id": self.id(), "tagName": "body", "attributes": {}, "childNodes": [body]},
            ]},
        ]})
    }
}

fn replay_page(s: &mut Session, segment: &str, plan: &Plan) {
    let mut seq = 0u64;
    let t = s.tick(10) as u64;
    let mut dom = Dom {
        rng: &mut s.rng,
        next_id: 1,
    };
    let snapshot = dom.snapshot(plan.snapshot_nodes);
    let mut max_id = dom.next_id;
    let first = vec![
        json!({"type": 4, "timestamp": t, "data": {"href": "https://app.example.test/projects/42/builds", "width": 1440, "height": 900}}),
        json!({"type": 2, "timestamp": t, "data": {"node": snapshot, "initialOffset": {"top": 0, "left": 0}}}),
    ];
    s.replay_batch(segment, &mut seq, first);
    let mut batch = Vec::new();
    for _ in 0..plan.replay_events_per_page {
        let t = s.tick(20) as u64;
        let rng = &mut s.rng;
        let target = rng.range(2, max_id as usize) as u64;
        let data = match rng.below(100) {
            0..=39 => {
                let positions: Vec<Value> = (0..rng.range(1, 10))
                    .map(|i| json!({"x": rng.below(1440), "y": rng.below(900), "id": target, "timeOffset": -(i as i64) * 16}))
                    .collect();
                json!({"source": 1, "positions": positions})
            }
            40..=64 => {
                let mut dom = Dom { rng, next_id: max_id };
                let parent = target;
                let adds: Vec<Value> = (0..dom.rng.range(1, 6))
                    .map(|_| {
                        let budget = dom.rng.range(1, 60);
                        json!({"parentId": parent, "nextId": Value::Null, "node": dom.element(budget, 30)})
                    })
                    .collect();
                max_id = dom.next_id;
                let rng = dom.rng;
                let texts: Vec<Value> = (0..rng.range(0, 4))
                    .map(|_| json!({"id": rng.range(2, max_id as usize), "value": sentence_between(rng, 1, 8)}))
                    .collect();
                let attributes: Vec<Value> = (0..rng.range(0, 4))
                    .map(|_| json!({"id": rng.range(2, max_id as usize), "attributes": {"class": format!("{} is-{}", rng.pick(WORDS), rng.pick(WORDS)), "aria-expanded": "true"}}))
                    .collect();
                let removes: Vec<Value> = (0..rng.range(0, 3))
                    .map(|_| json!({"parentId": parent, "id": rng.range(2, max_id as usize)}))
                    .collect();
                json!({"source": 0, "texts": texts, "attributes": attributes, "removes": removes, "adds": adds})
            }
            65..=74 => {
                json!({"source": 2, "type": rng.pick(&[0, 1, 2, 5, 6]), "id": target, "x": rng.below(1440), "y": rng.below(900), "pointerType": 0})
            }
            75..=84 => json!({"source": 3, "id": 1, "x": 0, "y": rng.below(9000)}),
            85..=89 => {
                json!({"source": 5, "id": target, "text": sentence(rng, 2), "isChecked": false, "userTriggered": true})
            }
            90..=93 => {
                let size = rng.range(2_000, 50_000);
                let rules: Vec<Value> = css_body(rng, size)
                    .lines()
                    .map(|rule| json!({"rule": rule, "index": 0}))
                    .collect();
                json!({"source": 8, "id": target, "adds": rules})
            }
            _ => json!({"source": 4, "width": 1440, "height": rng.pick(&[900, 820])}),
        };
        batch.push(json!({"type": 3, "timestamp": t, "data": data}));
        if batch.len() >= 10 {
            s.replay_batch(segment, &mut seq, std::mem::take(&mut batch));
        }
    }
    if !batch.is_empty() {
        s.replay_batch(segment, &mut seq, batch);
    }
}

/// Writes the frames of a session of `scale` to `path`, interleaving
/// requests, console calls, replay, steps, screenshots and video as a real
/// recording does, and returns what it holds.
pub fn write(path: &Path, scale: usize, session: &str) -> Stats {
    let plan = Plan::scaled(scale);
    let mut s = Session {
        rng: Rng::new(0x5EED_0000 + scale as u64),
        t: 1_798_200_000_000.0,
        out: BufWriter::with_capacity(1 << 20, File::create(path).expect("creating the frames file")),
        stats: Stats::default(),
        id: session.to_string(),
        jwt: String::new(),
        sid: String::new(),
        csrf: String::new(),
    };
    s.rotate_credentials();
    s.frame(&json!({"type": "hello", "version": "bench", "protocol": stepcast::protocol::PROTOCOL, "requests": true}));
    let t = s.tick(0);
    let mut start = json!({"type": "session-start", "session": session, "t": t, "url": "https://app.example.test/projects/42/builds?tab=changes", "title": "Builds"});
    if redaction_off() {
        start["redact"] = json!(false);
    }
    s.frame(&start);
    let t = s.tick(5);
    s.frame(&json!({"type": "video-start", "session": session, "t": t, "source": "tab", "mime": "video/webm;codecs=vp9"}));

    // Everything is spread over `rounds`, one navigation each.
    let rounds = plan.navigations;
    let per = |total: usize, round: usize| total * (round + 1) / rounds - total * round / rounds;
    let (mut request, mut step, mut chunk) = (0, 0, 0);
    let mut last_shot = None;
    for round in 0..rounds {
        s.navigate(round);
        replay_page(&mut s, &format!("seg-{round}"), &plan);
        let requests = per(plan.requests, round);
        let console = per(plan.console, round);
        let steps = per(plan.steps, round);
        let chunks = per(plan.video_chunks, round);
        let exceptions = per(plan.exceptions, round);
        let logs = per(plan.log_entries, round);
        let frames = per(plan.ws_frames, round);
        if frames > 0 {
            s.open_sockets(round);
        }
        // Interleave by a common clock: each kind spread over the round.
        let total = requests + console + steps + chunks + exceptions + logs + frames;
        let (mut r, mut c, mut st, mut ch, mut ex, mut lg, mut wf) = (0, 0, 0, 0, 0, 0, 0);
        for i in 0..total {
            let due = |done: usize, of: usize| done * total < of * (i + 1);
            if wf < frames && due(wf, frames) {
                s.ws_frame(round);
                wf += 1;
            }
            if r < requests && due(r, requests) {
                s.request(request);
                request += 1;
                r += 1;
            }
            if c < console && due(c, console) {
                s.console();
                c += 1;
            }
            if ex < exceptions && due(ex, exceptions) {
                s.exception();
                ex += 1;
            }
            if lg < logs && due(lg, logs) {
                s.log_entry();
                lg += 1;
            }
            if st < steps && due(st, steps) {
                s.step(step);
                if step < plan.shots {
                    s.shot(step, &mut last_shot);
                }
                step += 1;
                st += 1;
            }
            if ch < chunks && due(ch, chunks) {
                s.video_chunk(chunk);
                chunk += 1;
                ch += 1;
            }
        }
        if frames > 0 {
            s.close_sockets(round);
        }
        if round == 0 {
            let t = s.tick(10);
            let id = s.id.clone();
            s.frame(
                &json!({"type": "mark", "session": id, "t": t, "text": "agent: checking the failed build"}),
            );
        }
    }
    let t = s.tick(10);
    s.frame(&json!({"type": "video-end", "session": session, "t": t, "reason": "the recording ended"}));
    let t = s.tick(10);
    s.frame(&json!({"type": "session-end", "session": session, "t": t, "reason": "stopped"}));
    s.out.flush().unwrap();
    s.stats
}

/// The frames file of `scale` in `dir`, written first unless a file of this
/// [`VERSION`] is there already.
/// Whether the session is recorded with redaction off
/// (`STEPCAST_BENCH_NO_REDACT=1`), to time a recording that skips it.
fn redaction_off() -> bool {
    std::env::var_os("STEPCAST_BENCH_NO_REDACT").is_some_and(|v| v == "1")
}

pub fn cached(dir: &Path, scale: usize, session: &str) -> (PathBuf, Stats) {
    fs::create_dir_all(dir).unwrap();
    // The protocol is in the name too: the `hello` says it, and a host of
    // another protocol notes the mismatch in the session it writes.
    let protocol = stepcast::protocol::PROTOCOL;
    let off = if redaction_off() { "-off" } else { "" };
    let ws = if websockets() { "-ws" } else { "" };
    let path = dir.join(format!("frames-{scale}x-v{VERSION}-p{protocol}{off}{ws}.bin"));
    let stats_path = path.with_extension("json");
    if let (true, Ok(text)) = (path.is_file(), fs::read_to_string(&stats_path))
        && let Ok(stats) = serde_json::from_str(&text)
    {
        return (path, stats);
    }
    let stats = write(&path, scale, session);
    fs::write(&stats_path, serde_json::to_string(&stats).unwrap()).unwrap();
    (path, stats)
}

/// Every response body the frames file of `scale` holds, with its type,
/// for timing body redaction on its own.
pub fn response_bodies(frames: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut input = std::io::BufReader::new(File::open(frames).unwrap());
    while let Some(stepcast::host::framing::Frame::Body(body)) =
        stepcast::host::framing::read_frame(&mut input).unwrap()
    {
        if !body.windows(20).any(|w| w == b"Network.responseBody") {
            continue;
        }
        let msg: Value = stepcast::json::from_slice(&body).unwrap();
        if msg["method"] == "Network.responseBody" && msg["params"]["base64Encoded"] == false {
            let mime = msg["params"]["mimeType"].as_str().unwrap_or_default().to_string();
            let body = msg["params"]["body"].as_str().unwrap_or_default().to_string();
            out.push((mime, body));
        }
    }
    out
}
