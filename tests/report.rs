//! End-to-end: a session written by the store becomes a self-contained
//! report.html with steps, screenshots, failed requests and console errors,
//! and page text is escaped. Sessions cut short, even mid-line, still get a
//! report.

use serde_json::json;
use std::path::Path;
use stepcast::host::store::SessionStore;
use stepcast::protocol::{Element, FromExtension, StepKind};
use stepcast::report;

/// The smallest valid WebP (1x1 pixel, lossless), base64.
const PIXEL_WEBP: &str = "UklGRhoAAABXRUJQVlA4TA0AAAAvAAAAEAcQERGIiP4HAA==";

/// The smallest valid JPEG (1x1 pixel), base64.
const PIXEL_JPEG: &str = "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAP//////////////////////////////////////////////////////////////////////////////////////wgALCAABAAEBAREA/8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPxA=";

fn session(store: &mut SessionStore, msg: FromExtension) {
    store.handle(msg).expect("store accepts message");
}

fn write_events(dir: &Path, events: &[serde_json::Value]) {
    let lines: Vec<String> = events.iter().map(|e| format!("{e}\n")).collect();
    std::fs::write(dir.join("events.jsonl"), lines.concat()).unwrap();
}

/// Files a build left in the session folder besides what was there before and the report.
fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("partial") || name.starts_with(".report-"))
        .collect()
}

#[test]
fn builds_a_self_contained_report() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let id = "2026-12-24T10-00-00-000";
    session(
        &mut store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1000.0,
            url: "https://app.test/projects".into(),
            title: "Projects".into(),
            request: None,
            redact: true,
        },
    );
    session(
        &mut store,
        FromExtension::Step {
            session: id.into(),
            t: 1100.0,
            kind: StepKind::Click,
            element: Element {
                role: "button".into(),
                name: "New <script>alert(1)</script>".into(),
                ..Element::default()
            },
            url: "https://app.test/projects".into(),
            value: None,
            navigation: None,
            source: None,
        },
    );
    session(
        &mut store,
        FromExtension::Shot {
            session: id.into(),
            t: 1500.0,
            label: "after click".into(),
            data: PIXEL_JPEG.into(),
            unchanged: false,
            wait: None,
        },
    );
    session(
        &mut store,
        FromExtension::Cdp {
            session: id.into(),
            t: 1600.0,
            method: "Network.requestWillBeSent".into(),
            params: json!({"requestId": "9", "type": "Fetch", "request": {"method": "POST",
                "url": "https://api.test/projects", "headers": {"Authorization": "Bearer abcdefghijk"}}}),
        },
    );
    session(
        &mut store,
        FromExtension::Cdp {
            session: id.into(),
            t: 1700.0,
            method: "Network.responseReceived".into(),
            params: json!({"requestId": "9", "response": {"status": 403, "headers": {}}}),
        },
    );
    session(
        &mut store,
        FromExtension::Cdp {
            session: id.into(),
            t: 1800.0,
            method: "Runtime.exceptionThrown".into(),
            params: json!({"exceptionDetails": {"text": "Uncaught", "exception": {"description": "TypeError: x is undefined"}}}),
        },
    );
    let dir = store
        .handle(FromExtension::SessionEnd {
            session: id.into(),
            t: 2500.0,
            reason: "stopped".into(),
        })
        .unwrap()
        .expect("session ended");

    let path = report::build(&dir).unwrap();
    assert_eq!(path, dir.join("report.html"));
    let html = std::fs::read_to_string(&path).unwrap();

    assert!(html.contains("<title>stepcast: Projects</title>"));
    assert!(
        html.contains("Clicked button “New &#60;script&#62;alert(1)&#60;/script&#62;”"),
        "step text must be escaped:\n{html}"
    );
    assert!(
        !html.contains("<script>alert(1)"),
        "page text must not become markup"
    );
    let data_url = format!("data:image/jpeg;base64,{PIXEL_JPEG}");
    assert_eq!(
        html.matches(&data_url).count(),
        1,
        "each screenshot is embedded once, whole"
    );
    // Problems are the Network and Console panes', not steps (with no
    // replay there is no position bar to mark them on).
    assert!(!html.contains("Request failed: 403"));
    // Requests and console messages are packed: read them as the page does.
    let data = format!(
        "{}{}",
        unpacked(&html, "network-data"),
        unpacked(&html, "console-data")
    );
    assert!(data.contains("Bearer [redacted]"));
    assert!(data.contains("TypeError: x is undefined"));
    assert!(!html.contains("abcdefghijk") && !data.contains("abcdefghijk"));
    assert!(
        leftovers(&dir).is_empty(),
        "the temporary file is moved into place"
    );
}

#[test]
fn rebuilds_a_session_cut_short() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("shots")).unwrap();
    // No session end, no meta.json, and a screenshot that was never written.
    write_events(
        dir,
        &[
            json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": ""}),
            json!({"type": "mark", "t": 1200.0, "text": "before crash"}),
            json!({"type": "shot", "t": 1300.0, "label": "lost", "file": "shots/0001.jpg"}),
            json!({"type": "shot", "t": 1400.0, "label": "outside", "file": "../secret.jpg"}),
        ],
    );
    // The host stopped halfway through writing the last line, inside a character.
    let torn = r#"{"type": "mark", "t": 1500.0, "text": "न"#.as_bytes();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("events.jsonl"))
        .unwrap();
    std::io::Write::write_all(&mut file, &torn[..torn.len() - 1]).unwrap();

    let html = std::fs::read_to_string(report::build(dir).unwrap()).unwrap();
    assert!(html.contains("<title>stepcast: https://app.test/</title>"));
    assert!(html.contains("before crash"));
    // Both screenshots are missing: nothing to show in the player's place.
    assert!(!html.contains("<img"));
    assert!(!html.contains(r#"id="shots""#));
    // Info says how long it ran, and that the count of redacted values is
    // unknown without meta.json.
    assert!(html.contains("<dt>Duration</dt><dd>0.4s</dd>"), "{html}");
    assert!(
        html.contains("<dt>Values redacted</dt><dd>not recorded</dd>"),
        "{html}"
    );
    assert!(html.contains("The recording did not finish normally"));
}

#[test]
fn a_failed_build_leaves_no_report() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("events.jsonl"), "{not json\n").unwrap();
    assert!(report::build(tmp.path()).is_err());
    assert!(!tmp.path().join("report.html").exists());
    assert!(leftovers(tmp.path()).is_empty());
}

#[test]
fn a_build_that_cannot_finish_leaves_no_partial_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_events(
        dir,
        &[json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": ""})],
    );
    // The page is written, and cannot be moved into place.
    std::fs::create_dir_all(dir.join("report.html/taken")).unwrap();
    assert!(report::build(dir).is_err());
    assert!(leftovers(dir).is_empty(), "{:?}", leftovers(dir));
}

#[test]
fn an_unreadable_screenshot_is_missing_and_the_rest_are_shown() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("shots")).unwrap();
    let shot = dir.join("shots/0001.jpg");
    std::fs::write(&shot, [0xff, 0xd8, 0xff]).unwrap();
    std::fs::write(dir.join("shots/0002.jpg"), [0xff, 0xd8, 0xff]).unwrap();
    write_events(
        dir,
        &[
            json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": ""}),
            json!({"type": "shot", "t": 1300.0, "label": "unreadable", "file": "shots/0001.jpg"}),
            json!({"type": "shot", "t": 1400.0, "label": "fine", "file": "shots/0002.jpg"}),
        ],
    );
    std::fs::set_permissions(&shot, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&shot).is_ok() {
        return; // Running as root: permissions do not stop reads.
    }
    let html = std::fs::read_to_string(report::build(dir).unwrap()).unwrap();
    // The unreadable one is left out, the other shown in the player's place.
    assert_eq!(html.matches("data:image/jpeg;base64,").count(), 1, "{html}");
    assert!(html.contains(r#"alt="Screenshot: Fine""#), "{html}");
}

#[test]
fn a_bad_line_in_the_middle_is_left_out_with_a_notice() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_events(
        dir,
        &[
            json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": ""}),
            json!({"type": "from-a-newer-stepcast", "t": 1100.0, "secret": "token-abc123"}),
            json!({"type": "mark", "t": 1200.0, "text": "after the bad line"}),
        ],
    );
    let html = std::fs::read_to_string(report::build(dir).unwrap()).unwrap();
    assert!(
        html.contains("1 line of events.jsonl could not be read and is left out"),
        "{html}"
    );
    assert!(html.contains("(line 2 is not a stepcast record"));
    assert!(html.contains("after the bad line"));
    assert!(!html.contains("token-abc123"));
}

#[test]
fn an_unreadable_meta_json_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_events(
        dir,
        &[
            json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": ""}),
            json!({"type": "session-end", "t": 2000.0, "reason": "target_closed"}),
        ],
    );
    std::fs::write(dir.join("meta.json"), "{\"redactions\": 3").unwrap();
    let html = std::fs::read_to_string(report::build(dir).unwrap()).unwrap();
    assert!(
        html.contains("meta.json in the session folder ends too early (column 16)"),
        "{html}"
    );
    assert!(html.contains("Ended early: the tab was closed"));
}

#[test]
fn a_recorded_replay_plays_in_the_report_without_its_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let id = "2026-12-24T10-00-00-000";
    session(
        &mut store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1000.0,
            url: "https://app.test/".into(),
            title: "App".into(),
            request: None,
            redact: true,
        },
    );
    let events = vec![
        json!({"type": 4, "timestamp": 1100, "data": {"href": "https://app.test/", "width": 1280, "height": 720}}),
        json!({"type": 2, "timestamp": 1100, "data": {"initialOffset": {"top": 0, "left": 0}, "node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "html", "attributes": {}, "childNodes": [
                {"type": 2, "id": 3, "tagName": "body", "attributes": {"data-api-key": "key-9f8e7d6c5b4a3f2e1d0c"}, "childNodes": [
                    {"type": 3, "id": 4, "textContent": "Token: Bearer abcdefghij0123456789"}
                ]}
            ]}
        ]}}}),
    ];
    session(
        &mut store,
        FromExtension::Replay {
            session: id.into(),
            segment: "seg-1".into(),
            seq: 0,
            events,
        },
    );
    let dir = store
        .handle(FromExtension::SessionEnd {
            session: id.into(),
            t: 2000.0,
            reason: "stopped".into(),
        })
        .unwrap()
        .unwrap();
    let html = std::fs::read_to_string(report::build(&dir).unwrap()).unwrap();
    assert!(html.contains(r#"<section class="panel replay" id="replay""#));
    let (_, rest) = html.split_once(r#"id="replay-events">"#).unwrap();
    let (packed, _) = rest.split_once("</script>").unwrap();
    use base64::Engine;
    let gzip = base64::engine::general_purpose::STANDARD.decode(packed).unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(gzip.as_slice()), &mut text).unwrap();
    let events: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
    assert_eq!(events.len(), 2);
    assert!(!text.contains("abcdefghij0123456789"), "{text}");
    assert!(!text.contains("key-9f8e7d6c5b4a3f2e1d0c"), "{text}");
    assert!(!html.contains("abcdefghij0123456789"));
}

/// A WebP, a JPEG (from a browser that cannot encode WebP) and unchanged
/// screenshots in one session, each embedded with its own type, once.
#[test]
fn a_session_with_webp_jpeg_and_unchanged_screenshots_embeds_each_picture_once() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let id = "2026-12-25T10-00-00-000";
    let shot = |t: f64, label: &str, data: &str| FromExtension::Shot {
        session: id.into(),
        t,
        label: label.into(),
        data: data.into(),
        unchanged: data.is_empty(),
        wait: None,
    };
    session(
        &mut store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1000.0,
            url: "https://app.test/".into(),
            title: "App".into(),
            request: None,
            redact: true,
        },
    );
    for msg in [
        shot(1100.0, "start", PIXEL_WEBP),
        shot(2000.0, "after click", ""),
        shot(3000.0, "after input", PIXEL_JPEG),
        shot(4000.0, "after submit", ""),
        shot(5000.0, "end", PIXEL_WEBP),
    ] {
        session(&mut store, msg);
    }
    let dir = store
        .handle(FromExtension::SessionEnd {
            session: id.into(),
            t: 6000.0,
            reason: "stopped".into(),
        })
        .unwrap()
        .unwrap();
    let mut files: Vec<_> = std::fs::read_dir(dir.join("shots"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(files, ["0001.webp", "0002.jpg", "0003.webp"]);

    let html = std::fs::read_to_string(report::build(&dir).unwrap()).unwrap();
    let webp = format!("data:image/webp;base64,{PIXEL_WEBP}");
    let jpeg = format!("data:image/jpeg;base64,{PIXEL_JPEG}");
    assert_eq!(html.matches(&webp).count(), 2, "the start and the end");
    assert_eq!(html.matches(&jpeg).count(), 1);
    // An unchanged one adds its moment to the picture it repeats.
    assert_eq!(html.matches("data-times=\"").count(), 3, "{html}");
}

/// A session recorded before WebP: its records have no `unchanged`, and
/// its pictures are all JPEGs.
#[test]
fn a_session_recorded_before_webp_still_builds() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("shots")).unwrap();
    std::fs::write(
        dir.join("shots/0001.jpg"),
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PIXEL_JPEG).unwrap(),
    )
    .unwrap();
    write_events(
        dir,
        &[
            json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": "Old"}),
            json!({"type": "shot", "t": 1100.0, "label": "start", "file": "shots/0001.jpg"}),
            json!({"type": "session-end", "t": 2000.0, "reason": "stopped"}),
        ],
    );
    std::fs::write(dir.join("meta.json"), r#"{"redactions":0,"screenshots":1}"#).unwrap();
    let html = std::fs::read_to_string(report::build(dir).unwrap()).unwrap();
    assert!(html.contains(&format!("data:image/jpeg;base64,{PIXEL_JPEG}")));
    assert!(!html.contains("Screenshot unchanged"));
}

/// The JSON a report packed into its `<script id="{id}">`: gzip in base64.
fn unpacked(html: &str, id: &str) -> String {
    use base64::Engine;
    use std::io::Read;
    let start = format!(r#"id="{id}">"#);
    let from = html.find(&start).expect("packed data") + start.len();
    let to = from + html[from..].find("</script>").expect("end of packed data");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(html[from..to].trim())
        .expect("base64");
    let mut text = String::new();
    flate2::read::GzDecoder::new(&bytes[..])
        .read_to_string(&mut text)
        .expect("gzip");
    text
}

/// The page's own logs and events go through the console's redaction, show in
/// the console and, when named, among the steps; identical steps in a row are
/// folded in the report and counted in the brief.
#[test]
fn custom_entries_are_redacted_and_repeated_steps_folded() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let id = "2026-12-24T10-00-00-000";
    session(
        &mut store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1000.0,
            url: "https://app.test/cart".into(),
            title: "Cart".into(),
            request: None,
            redact: true,
        },
    );
    let click = |t: f64| FromExtension::Step {
        session: id.into(),
        t,
        kind: StepKind::Click,
        element: Element {
            role: "button".into(),
            name: "Add to cart".into(),
            ordinal: 4294967297,
            ..Element::default()
        },
        url: "https://app.test/cart".into(),
        value: None,
        navigation: None,
        source: None,
    };
    for t in [1100.0, 1200.0, 1300.0, 1400.0, 1500.0] {
        session(&mut store, click(t));
    }
    let custom = |t: f64, custom: &str, text: &str, data: &str| FromExtension::Cdp {
        session: id.into(),
        t,
        method: "Runtime.consoleAPICalled".into(),
        params: json!({"type": "log", "stepcast": {"custom": custom},
            "args": [{"type": "string", "value": text}, {"type": "string", "value": data}]}),
    };
    session(
        &mut store,
        custom(
            1600.0,
            "event",
            "checkout 100%s",
            r#"{"plan":"pro","password":"hunter2-in-data"}"#,
        ),
    );
    session(
        &mut store,
        custom(1700.0, "log", "auth token:", "tok_secret-after-name-93141"),
    );
    session(&mut store, click(1800.0));
    // Secrets that lie across the 500th character, which the report cuts at:
    // the whole text is redacted first.
    let padded = |n: usize, secret: &str| format!("{} {secret}", "x".repeat(n));
    for (t, text) in [
        (1900.0, padded(470, "https://bob:PlantedUrlPw99@db.example.com/x")),
        (1910.0, padded(490, "4111 1111 1111 1111")),
        (1920.0, padded(480, "AKIAIOSFODNN7EXAMPLE")),
        (1930.0, padded(485, "password=PlantedAcross55z")),
        (
            1940.0,
            padded(
                480,
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJQbGFudGVkSnd0In0.c2lnbmF0dXJlLWJ5dGVz",
            ),
        ),
    ] {
        session(&mut store, custom(t, "event", &text, "{}"));
    }
    // A % in the message does not stop its last words labelling the data.
    session(
        &mut store,
        custom(1950.0, "log", "50%s off, password:", "PlantedPercent42w"),
    );
    let dir = store
        .handle(FromExtension::SessionEnd {
            session: id.into(),
            t: 2500.0,
            reason: "stopped".into(),
        })
        .unwrap()
        .expect("session ended");

    let html = std::fs::read_to_string(report::build(&dir).unwrap()).unwrap();
    let stored = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
    for secret in [
        "hunter2-in-data",
        "tok_secret-after-name-93141",
        "PlantedUrlPw",
        "4111 1111",
        "AKIAIOSF",
        "PlantedAcross",
        "eyJhbGciOiJIUzI1NiJ9",
        "PlantedPercent42w",
    ] {
        assert!(!stored.contains(secret), "{stored}");
        assert!(!html.contains(secret));
    }
    let console: serde_json::Value = serde_json::from_str(&unpacked(&html, "console-data")).unwrap();
    let rows = console["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 8);
    let cut = rows[2]["text"].as_str().unwrap();
    assert!(cut.len() < 520 && cut.starts_with("xxxx"), "{cut}");
    assert_eq!(rows[0]["source"], "custom");
    assert_eq!(rows[0]["kind"], "Custom");
    let text = rows[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(r#"checkout 100%s {"plan":"pro","password":"#),
        "{text}"
    );

    // Among the steps: the event, unnumbered, and the clicks folded up to it.
    assert!(html.contains(r#"<li class="event""#));
    assert_eq!(html.matches(r#"<li class="step repeat""#).count(), 4);
    assert_eq!(html.matches(r#"data-more="4" data-folds="steps 2–5""#).count(), 1);
}

/// String `data` reaches the host as the string it is: the page's own entry
/// is redacted no less than the same two strings given to `console.log`.
#[test]
fn string_data_of_an_entry_is_redacted_as_console_log_redacts_it() {
    let shapes = [
        r#"{"password":{"value":"PlantedShape1a"}}"#,
        r#"{"secrets":["PlantedShape2b"]}"#,
        r#"{"name":"password","value":"PlantedShape3c"}"#,
        "Host: api.test\nAuthorization: Bearer PlantedHeader4d9x8y7z\nCookie: session=PlantedCookie5e",
        "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqPlantedPem6f\n-----END PRIVATE KEY-----",
        r#"curl -H "Authorization: Bearer PlantedCurl7g9x8y7z" -d '{"password":"PlantedCurl8h"}' https://api.test"#,
        "DB_PASSWORD=PlantedEnv9i\nAPI_KEY=\"PlantedEnv10j\"",
    ];
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let id = "2026-12-24T10-00-00-000";
    session(
        &mut store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1000.0,
            url: "https://app.test/".into(),
            title: "App".into(),
            request: None,
            redact: true,
        },
    );
    let mut t = 1000.0;
    for data in shapes {
        for custom in [false, true] {
            t += 10.0;
            let mut params = json!({"type": "log", "args": [
                {"type": "string", "value": "response"}, {"type": "string", "value": data}]});
            if custom {
                params["stepcast"] = json!({"custom": "log"});
            }
            session(
                &mut store,
                FromExtension::Cdp {
                    session: id.into(),
                    t,
                    method: "Runtime.consoleAPICalled".into(),
                    params,
                },
            );
        }
    }
    let dir = store
        .handle(FromExtension::SessionEnd {
            session: id.into(),
            t: t + 100.0,
            reason: "stopped".into(),
        })
        .unwrap()
        .expect("session ended");
    let stored = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
    assert!(!stored.contains("Planted"), "{stored}");
    let args: Vec<serde_json::Value> = stored
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|record| record["method"] == "Runtime.consoleAPICalled")
        .map(|record| record["params"]["args"].clone())
        .collect();
    assert_eq!(args.len(), 2 * shapes.len());
    for pair in args.chunks(2) {
        assert_eq!(pair[0], pair[1]);
    }
}

/// The packed data of the `<script>` with id `id` in `html`, unpacked.
fn unpack_block(html: &str, id: &str) -> serde_json::Value {
    use base64::Engine;
    let (_, rest) = html.split_once(&format!(r#"id="{id}""#)).unwrap();
    let (_, rest) = rest.split_once('>').unwrap();
    let (packed, _) = rest.split_once("</script>").unwrap();
    let gzip = base64::engine::general_purpose::STANDARD
        .decode(packed.trim())
        .unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(gzip.as_slice()), &mut text).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// A page's first replay batch: its size, then its snapshot with `text`.
fn page_snapshot(t: u64, text: &str) -> Vec<serde_json::Value> {
    vec![
        json!({"type": 4, "timestamp": t, "data": {"href": "https://app.test/", "width": 800, "height": 600}}),
        json!({"type": 2, "timestamp": t, "data": {"initialOffset": {"top": 0, "left": 0}, "node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "html", "attributes": {}, "childNodes": [
                {"type": 2, "id": 3, "tagName": "body", "attributes": {}, "childNodes": [{"type": 3, "id": 4, "textContent": text}]}
            ]}
        ]}}}),
    ]
}

/// Records a session in two tabs through the store, as the extension sends
/// it: the first tab's messages under the session, the second's under
/// `<session>:2` once it joined. Returns the session folder.
fn two_tab_session(store: &mut SessionStore, id: &str) -> std::path::PathBuf {
    let tab2 = format!("{id}:2");
    let start = FromExtension::SessionStart {
        limits: Vec::new(),
        session: id.into(),
        t: 1000.0,
        url: "https://app.test/".into(),
        title: "App".into(),
        request: None,
        redact: true,
    };
    let step = |session: &str, t: f64, kind: StepKind, name: &str, url: &str| FromExtension::Step {
        session: session.into(),
        t,
        kind,
        element: Element {
            role: if kind == StepKind::Click {
                "button".into()
            } else {
                String::new()
            },
            name: name.into(),
            ..Element::default()
        },
        url: url.into(),
        value: None,
        navigation: None,
        source: None,
    };
    let request = |session: &str, t: f64, url: &str| {
        vec![
            FromExtension::Cdp {
                session: session.into(),
                t,
                method: "Network.requestWillBeSent".into(),
                // The same Chrome request ID in both tabs.
                params: json!({"requestId": "7.1", "type": "Fetch", "request": {"method": "GET", "url": url, "headers": {}}}),
            },
            FromExtension::Cdp {
                session: session.into(),
                t: t + 5.0,
                method: "Network.loadingFailed".into(),
                params: json!({"requestId": "7.1", "errorText": "net::ERR_FAILED"}),
            },
        ]
    };
    let shot = |session: &str, t: f64| FromExtension::Shot {
        session: session.into(),
        t,
        label: "after click".into(),
        data: PIXEL_WEBP.into(),
        unchanged: false,
        wait: None,
    };
    let mut messages = vec![
        start,
        FromExtension::Replay {
            session: id.into(),
            segment: "seg-1".into(),
            seq: 0,
            events: page_snapshot(1001, "first tab"),
        },
        step(id, 1100.0, StepKind::Click, "Sign in", "https://app.test/"),
        shot(id, 1150.0),
    ];
    messages.extend(request(id, 1120.0, "https://app.test/api/one"));
    messages.push(FromExtension::TabOpen {
        session: id.into(),
        t: 1200.0,
        tab: 2,
        url: "https://auth.test/authorize".into(),
        title: "Sign in with Auth".into(),
        opener: Some(1),
        missed: 0,
    });
    messages.push(step(
        &tab2,
        1210.0,
        StepKind::Switch,
        "Sign in with Auth",
        "https://auth.test/authorize",
    ));
    messages.push(FromExtension::Replay {
        session: tab2.clone(),
        segment: "seg-2".into(),
        seq: 0,
        events: page_snapshot(1205, "second tab"),
    });
    messages.push(step(
        &tab2,
        1300.0,
        StepKind::Click,
        "Allow",
        "https://auth.test/authorize",
    ));
    messages.push(shot(&tab2, 1350.0));
    messages.extend(request(&tab2, 1320.0, "https://auth.test/token"));
    messages.push(FromExtension::Cdp {
        session: tab2.clone(),
        t: 1330.0,
        method: "Runtime.consoleAPICalled".into(),
        params: json!({"type": "error", "args": [{"type": "string", "value": "token refused"}], "timestamp": 1330.0}),
    });
    messages.push(FromExtension::Cdp {
        session: tab2.clone(),
        t: 1331.0,
        method: "Log.entryAdded".into(),
        params: json!({"entry": {"source": "network", "level": "error", "text": "Failed to load resource",
            "url": "https://auth.test/token", "networkRequestId": "7.1", "timestamp": 1331.0}}),
    });
    messages.push(FromExtension::TabClose {
        session: id.into(),
        t: 1400.0,
        tab: 2,
        reason: "target_closed".into(),
        title: String::new(),
    });
    messages.push(step(id, 1410.0, StepKind::Switch, "App", "https://app.test/"));
    for message in messages {
        session(store, message);
    }
    store
        .handle(FromExtension::SessionEnd {
            session: id.into(),
            t: 2000.0,
            reason: "stopped".into(),
        })
        .unwrap()
        .unwrap()
}

#[test]
fn a_session_that_followed_tabs_marks_each_row_with_its_tab_and_plays_each_tab() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let dir = two_tab_session(&mut store, "2026-12-24T10-00-00-000");
    let html = std::fs::read_to_string(report::build(&dir).unwrap()).unwrap();
    // The steps: each with its tab, a switch named by the tab.
    assert!(html.contains("Switched to Tab 2: Sign in with Auth"), "{html}");
    assert!(html.contains("Switched to Tab 1: App"));
    assert_eq!(
        html.matches(r#" data-tab="2""#).count(),
        2 + 1,
        "two steps and a screenshot of tab 2"
    );
    // The tabs' data, the second tab's replay and the script that uses them.
    let (_, data) = html
        .split_once(r#"<script type="application/json" id="tabs-data">"#)
        .unwrap();
    let (data, _) = data.split_once("</script>").unwrap();
    let data: serde_json::Value = serde_json::from_str(data).unwrap();
    assert_eq!(
        data["tabs"][1],
        json!({"n": 2, "label": "Tab 2: Sign in with Auth"})
    );
    assert_eq!(
        data["spans"],
        json!([{"at": 0, "tab": 1}, {"at": 210, "tab": 2}, {"at": 410, "tab": 1}])
    );
    let second = unpack_block(&html, "replay-events-tab2");
    assert!(second.to_string().contains("second tab"));
    assert!(
        !unpack_block(&html, "replay-events")
            .to_string()
            .contains("second tab")
    );
    assert!(html.contains("window.stepcastTabs"), "the tabs' script runs");
    // Requests and console messages carry their tab; a console message's
    // request link keeps to its own tab although both tabs used one ID.
    let network = unpack_block(&html, "network-data");
    let tabs: Vec<u64> = network["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["tab"].as_u64().unwrap())
        .collect();
    assert_eq!(tabs, [1, 2]);
    assert_eq!(network["tabs"].as_array().unwrap().len(), 2);
    let console = unpack_block(&html, "console-data");
    assert_eq!(console["rows"][0]["tab"], 2);
    let failed_load = console["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["request"].is_string())
        .expect("the failed load names its request");
    assert_eq!(
        failed_load["request"], "request-2",
        "the second tab's request, not the first's"
    );
    // The Info pane lists the tabs, which tab opened the second and that it closed, with no times.
    assert!(html.contains("Opened by tab 1, closed"), "{html}");
    assert!(!html.contains("Opened at"));
}

#[test]
fn a_session_of_one_tab_has_no_tab_filter_or_tab_marks() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let id = "2026-12-24T10-00-00-000";
    session(
        &mut store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1000.0,
            url: "https://app.test/".into(),
            title: "App".into(),
            request: None,
            redact: true,
        },
    );
    session(
        &mut store,
        FromExtension::Replay {
            session: id.into(),
            segment: "seg-1".into(),
            seq: 0,
            events: page_snapshot(1001, "only tab"),
        },
    );
    let dir = store
        .handle(FromExtension::SessionEnd {
            session: id.into(),
            t: 2000.0,
            reason: "stopped".into(),
        })
        .unwrap()
        .unwrap();
    let html = std::fs::read_to_string(report::build(&dir).unwrap()).unwrap();
    // (panels.js names its own detail tabs `'data-tab'`: the attribute in the page is what counts.)
    for absent in [" data-tab=\"", "tabs-data", "replay-events-tab", "stepcastTabs"] {
        assert!(!html.contains(absent), "{absent}");
    }
    assert!(unpack_block(&html, "network-data").get("tabs").is_none());
}
