//! End-to-end: `stepcast mcp` spoken to over stdio as an MCP client would,
//! with both the 2026-07-28 revision (`server/discover`, `_meta` on every
//! request) and the earlier `initialize` handshake.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use stepcast::host::store::SessionStore;
use stepcast::protocol::{Element, FromExtension, StepKind};

const SESSION: &str = "2026-12-24T10-00-00-000-t1";
const MODERN: &str = "2026-07-28";
/// The smallest valid JPEG (1x1 pixel), base64.
const PIXEL_JPEG: &str = "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAP//////////////////////////////////////////////////////////////////////////////////////wgALCAABAAEBAREA/8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPxA=";

/// Records a small session into `home` through the host's store.
fn record(home: &std::path::Path) {
    let mut store = SessionStore::new(home.join("sessions"));
    let msgs = [
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: SESSION.into(),
            t: 1000.0,
            url: "https://app.test/".into(),
            title: "App".into(),
            request: None,
            redact: true,
        },
        FromExtension::Step {
            session: SESSION.into(),
            t: 1100.0,
            kind: StepKind::Click,
            element: Element {
                role: "button".into(),
                name: "Save".into(),
                testid: "save".into(),
                ..Element::default()
            },
            url: "https://app.test/".into(),
            value: None,
            navigation: None,
            source: None,
        },
        FromExtension::Shot {
            session: SESSION.into(),
            t: 1150.0,
            label: "after click".into(),
            data: PIXEL_JPEG.into(),
            unchanged: false,
            wait: None,
        },
        FromExtension::Mark {
            session: SESSION.into(),
            t: 1200.0,
            text: "Saved".into(),
        },
        FromExtension::SessionEnd {
            session: SESSION.into(),
            t: 2000.0,
            reason: "stopped".into(),
        },
    ];
    for msg in msgs {
        store.handle(msg).unwrap();
    }
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl Server {
    fn start(home: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_stepcast"))
            .arg("mcp")
            .env("STEPCAST_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("starting stepcast mcp");
        let stdin = child.stdin.take();
        let stdout: ChildStdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, stdin, lines }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    /// The next message on stdout, which must be one JSON-RPC 2.0 object.
    fn next(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("a reply within 10 seconds");
        let value: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
        assert_eq!(value["jsonrpc"], "2.0", "{line}");
        value
    }

    /// The next message, or `None` if nothing comes within `wait`.
    fn next_within(&self, wait: Duration) -> Option<Value> {
        let line = self.lines.recv_timeout(wait).ok()?;
        Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}")))
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let reply = self.next();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    /// Closes stdin and checks the server exits cleanly, having written nothing to stderr.
    fn finish(mut self) {
        drop(self.stdin.take());
        let output = self.child.wait_with_output().unwrap();
        assert!(output.status.success(), "{:?}", output.status);
        assert!(
            output.stderr.is_empty(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientInfo": {"name": "stepcast-test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// The JSON a tool returned, from its structured content, checked against its text.
fn tool_json(reply: &Value) -> Value {
    let result = &reply["result"];
    assert_eq!(result["isError"], false, "{reply}");
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, result["structuredContent"]);
    text
}

#[test]
fn legacy_clients_initialize_then_list_and_call_tools() {
    let home = tempfile::tempdir().unwrap();
    record(home.path());
    let mut server = Server::start(home.path());

    let init = server.request(
        1,
        "initialize",
        json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
    );
    let result = &init["result"];
    assert_eq!(result["protocolVersion"], "2025-11-25");
    assert_eq!(result["serverInfo"]["name"], "stepcast");
    assert!(result["capabilities"]["tools"].is_object());
    assert!(
        result["instructions"]
            .as_str()
            .unwrap()
            .contains("start_recording")
    );
    assert!(
        result.get("resultType").is_none(),
        "legacy results keep the legacy shape"
    );
    server.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));

    assert_eq!(server.request(2, "ping", json!({}))["result"], json!({}));

    let list = server.request(3, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "start_recording",
            "add_note",
            "stop_recording",
            "list_sessions",
            "get_summary",
            "get_steps",
            "get_network",
            "get_request",
            "get_console",
            "export_har",
            "get_screenshot",
            "get_dom_at"
        ]
    );
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));
    assert!(
        list["result"].get("ttlMs").is_none(),
        "no cache hints before 2026-07-28"
    );

    let sessions = server.request(4, "tools/call", json!({"name": "list_sessions", "arguments": {}}));
    let sessions = tool_json(&sessions);
    assert_eq!(sessions["total"], 1);
    assert_eq!(sessions["items"][0]["name"], SESSION);

    let steps = server.request(
        5,
        "tools/call",
        json!({"name": "get_steps", "arguments": {"session": SESSION}}),
    );
    let steps = tool_json(&steps);
    assert_eq!(
        steps["items"][0]["suggested_locator"],
        "page.getByTestId(\"save\")"
    );
    assert_eq!(steps["items"][1]["kind"], "note");

    // A tool error is a result the agent can read, not a protocol error.
    let missing = server.request(
        6,
        "tools/call",
        json!({"name": "get_summary", "arguments": {"session": "nope"}}),
    );
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    // An unknown tool is a protocol error.
    let unknown = server.request(7, "tools/call", json!({"name": "eval_js", "arguments": {}}));
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");

    server.finish();
}

#[test]
fn modern_clients_discover_then_call_tools_with_meta() {
    let home = tempfile::tempdir().unwrap();
    record(home.path());
    let mut server = Server::start(home.path());

    let discover = server.request(1, "server/discover", json!({"_meta": meta()}));
    let result = &discover["result"];
    assert_eq!(result["resultType"], "complete");
    let versions = result["supportedVersions"].as_array().unwrap();
    assert!(versions.contains(&json!(MODERN)) && versions.contains(&json!("2025-11-25")));
    assert!(result["capabilities"]["tools"].is_object());
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "stepcast"
    );
    assert!(result["ttlMs"].is_u64() && result["cacheScope"].is_string());

    let list = server.request(2, "tools/list", json!({"_meta": meta()}));
    assert_eq!(list["result"]["resultType"], "complete");
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 12);
    // The list only changes with the binary, so clients may keep it.
    assert_eq!(list["result"]["ttlMs"], 3_600_000);
    assert_eq!(list["result"]["cacheScope"], "private");

    let steps = server.request(
        3,
        "tools/call",
        json!({"name": "get_steps", "arguments": {"limit": 1}, "_meta": meta()}),
    );
    assert_eq!(steps["result"]["resultType"], "complete");
    let steps = tool_json(&steps);
    assert_eq!(steps["session"], SESSION);
    assert_eq!(steps["next_offset"], 1);

    let summary = server.request(
        4,
        "tools/call",
        json!({"name": "get_summary", "arguments": {}, "_meta": meta()}),
    );
    assert_eq!(tool_json(&summary)["counts"]["steps"], 1);

    // Requests must say their version, and only supported versions are served.
    let bare = server.request(5, "tools/list", json!({}));
    assert_eq!(bare["error"]["code"], -32602, "{bare}");
    let mut old = meta();
    old["io.modelcontextprotocol/protocolVersion"] = json!("1900-01-01");
    let unsupported = server.request(6, "tools/list", json!({"_meta": old}));
    assert_eq!(unsupported["error"]["code"], -32022, "{unsupported}");
    assert_eq!(unsupported["error"]["data"]["requested"], "1900-01-01");

    server.finish();
}

#[test]
fn a_client_that_leaves_before_any_request_is_not_an_error() {
    let home = tempfile::tempdir().unwrap();
    Server::start(home.path()).finish();
}

/// A host that takes requests on the control socket and never answers, as
/// one does while it waits for a large report to be built.
fn silent_host(home: &std::path::Path) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(home.join("host.sock")).unwrap();
    thread::spawn(move || {
        let mut held = Vec::new();
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            // Held open, unanswered, until the test ends.
            held.push(conn);
        }
    })
}

/// A modern `tools/call` request.
fn call(id: u64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": name, "arguments": arguments, "_meta": meta()}})
}

#[test]
fn get_dom_at_returns_the_page_from_the_replay() {
    let home = tempfile::tempdir().unwrap();
    record(home.path());
    // The replay as the host saved it.
    let replay = [
        json!({"type": 4, "timestamp": 1010, "data": {"href": "https://app.test/", "width": 800, "height": 600}}),
        json!({"type": 2, "timestamp": 1010, "data": {"initialOffset": {"top": 0, "left": 0}, "node":
            {"type": 0, "id": 1, "childNodes": [{"type": 2, "id": 2, "tagName": "button", "attributes": {"data-testid": "save"},
                "childNodes": [{"type": 3, "id": 3, "textContent": "Save"}]}]}}}),
        json!({"type": 3, "timestamp": 1300, "data": {"source": 0, "adds": [], "removes": [], "attributes": [],
            "texts": [{"id": 3, "value": "Saved"}]}}),
    ];
    let lines: String = replay.iter().map(|e| format!("{e}\n")).collect();
    std::fs::write(
        home.path().join("sessions").join(SESSION).join("replay.jsonl"),
        lines,
    )
    .unwrap();
    let mut server = Server::start(home.path());
    server.send(&call(1, "get_dom_at", json!({"step": 1})));
    let at_step = tool_json(&server.next());
    assert_eq!(at_step["html"], "<button data-testid=\"save\">Save</button>");
    assert_eq!(at_step["snapshot_t_ms"], 10);
    server.send(&call(2, "get_dom_at", json!({})));
    let end = tool_json(&server.next());
    assert_eq!(end["html"], "<button data-testid=\"save\">Saved</button>");
    assert_eq!(end["t_ms"], 300);
    server.finish();
}

#[test]
fn get_screenshot_returns_an_image() {
    let home = tempfile::tempdir().unwrap();
    record(home.path());
    let mut server = Server::start(home.path());
    server.send(&call(1, "get_screenshot", json!({"step": 1})));
    let reply = server.next();
    let content = reply["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{reply}");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/jpeg");
    assert_eq!(content[1]["data"], PIXEL_JPEG);
    assert_eq!(reply["result"]["structuredContent"]["label"], "after click");
    server.finish();
}

#[test]
fn a_cancelled_call_gets_no_reply_and_the_server_goes_on() {
    let home = tempfile::tempdir().unwrap();
    record(home.path());
    let _host = silent_host(home.path());
    let mut server = Server::start(home.path());
    server.send(&call(1, "stop_recording", json!({})));
    thread::sleep(Duration::from_millis(300));
    server.send(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 1, "reason": "user", "_meta": meta()}}));
    assert_eq!(server.next_within(Duration::from_secs(1)), None);
    server.send(&call(2, "list_sessions", json!({})));
    let reply = server.next();
    assert_eq!(reply["id"], 2);
    assert_eq!(tool_json(&reply)["total"], 1);
    server.finish();
}

#[test]
fn calls_run_at_the_same_time() {
    let home = tempfile::tempdir().unwrap();
    record(home.path());
    let _host = silent_host(home.path());
    let mut server = Server::start(home.path());
    // A stop waiting on the host does not hold up the calls after it.
    server.send(&call(1, "stop_recording", json!({})));
    server.send(&call(2, "get_summary", json!({})));
    server.send(&call(3, "list_sessions", json!({})));
    let mut ids: Vec<u64> = (0..2).map(|_| server.next()["id"].as_u64().unwrap()).collect();
    ids.sort_unstable();
    assert_eq!(ids, [2, 3]);
    server.finish();
}

#[test]
fn closing_stdin_during_a_call_ends_the_server_promptly() {
    let home = tempfile::tempdir().unwrap();
    record(home.path());
    let _host = silent_host(home.path());
    let mut server = Server::start(home.path());
    server.send(&call(1, "stop_recording", json!({})));
    thread::sleep(Duration::from_millis(300));
    let closed = Instant::now();
    server.finish();
    let took = closed.elapsed();
    assert!(took < Duration::from_secs(2), "took {took:?}");
}

#[test]
fn a_call_answered_right_after_stdin_closes_still_gets_its_reply() {
    let home = tempfile::tempdir().unwrap();
    record(home.path());
    let mut server = Server::start(home.path());
    server.send(&call(1, "list_sessions", json!({})));
    drop(server.stdin.take());
    let reply = server.next();
    assert_eq!(reply["id"], 1);
    assert_eq!(tool_json(&reply)["total"], 1);
    server.finish();
}
