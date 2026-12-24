//! End-to-end: `stepcast mcp` spoken to over stdio as an MCP client would,
//! with both the 2026-07-28 revision (`server/discover`, `_meta` on every
//! request) and the earlier `initialize` handshake.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use stepcast::host::store::SessionStore;
use stepcast::protocol::{Element, FromExtension, StepKind};

const SESSION: &str = "2026-12-24T10-00-00-000-t1";
const MODERN: &str = "2026-07-28";

/// Records a small session into `home` through the host's store.
fn record(home: &std::path::Path) {
    let mut store = SessionStore::new(home.join("sessions"));
    let msgs = [
        FromExtension::SessionStart {
            session: SESSION.into(),
            t: 1000.0,
            url: "https://app.test/".into(),
            title: "App".into(),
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
            "get_screenshot"
        ]
    );
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));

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
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 11);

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
