//! End-to-end: a video the extension streams in pieces is saved next to the
//! session's events, within its size limit, and the report plays it beside
//! the steps: embedded when small, from `video.webm` beside the report when
//! large, or not at all when asked to leave it out.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use stepcast::host::store::{SessionStore, read_records};
use stepcast::host::video::{REACHED_LIMIT, VIDEO_FILE};
use stepcast::protocol::{Element, FromExtension, Record, StepKind, VideoSource};
use stepcast::report::{self, VideoMode};

const SESSION: &str = "2026-12-24T10-00-00-000-t7";

/// The first bytes of a WebM file (the EBML header's ID), and some more.
const WEBM_START: &[u8] = &[0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81];

fn handle(store: &mut SessionStore, msg: FromExtension) -> Option<PathBuf> {
    store.handle(msg).expect("store accepts message")
}

fn chunk(seq: u64, bytes: &[u8]) -> FromExtension {
    FromExtension::VideoChunk {
        session: SESSION.into(),
        t: 1500.0 + seq as f64,
        seq,
        data: STANDARD.encode(bytes),
    }
}

/// Records a session with a step at 1.5 s and a note at 3 s, and a video
/// from 0.25 s made of `pieces`, ended as `video_end` says (or left to the
/// session's end).
fn record(store: &mut SessionStore, pieces: &[&[u8]], video_end: Option<&str>) -> PathBuf {
    handle(
        store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: SESSION.into(),
            t: 1000.0,
            url: "https://app.test/board".into(),
            title: "Board".into(),
            request: None,
            redact: true,
        },
    );
    handle(
        store,
        FromExtension::VideoStart {
            session: SESSION.into(),
            t: 1250.0,
            source: VideoSource::Tab,
            mime: "video/webm;codecs=vp9".into(),
        },
    );
    for (seq, piece) in pieces.iter().enumerate() {
        handle(store, chunk(seq as u64, piece));
    }
    handle(
        store,
        FromExtension::Step {
            session: SESSION.into(),
            t: 2500.0,
            kind: StepKind::Click,
            element: Element {
                role: "button".into(),
                name: "Add card".into(),
                ..Element::default()
            },
            url: "https://app.test/board".into(),
            value: None,
            navigation: None,
            source: None,
        },
    );
    handle(
        store,
        FromExtension::Mark {
            session: SESSION.into(),
            t: 4000.0,
            text: "Card added".into(),
        },
    );
    if let Some(reason) = video_end {
        handle(
            store,
            FromExtension::VideoEnd {
                session: SESSION.into(),
                t: 4900.0,
                reason: reason.into(),
            },
        );
    }
    handle(
        store,
        FromExtension::SessionEnd {
            session: SESSION.into(),
            t: 5000.0,
            reason: "stopped".into(),
        },
    )
    .expect("session ended")
}

fn build(dir: &Path, mode: VideoMode) -> String {
    fs::read_to_string(report::build_with(dir, mode).unwrap()).unwrap()
}

/// The page's Content-Security-Policy.
fn policy(html: &str) -> &str {
    let start = html.find("Content-Security-Policy\" content=\"").unwrap() + 34;
    &html[start..start + html[start..].find('"').unwrap()]
}

#[test]
fn the_video_is_saved_piece_by_piece_and_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let dir = record(
        &mut store,
        &[WEBM_START, b"cluster one", b"cluster two"],
        Some("stopped"),
    );

    let mut expected = WEBM_START.to_vec();
    expected.extend_from_slice(b"cluster onecluster two");
    assert_eq!(fs::read(dir.join(VIDEO_FILE)).unwrap(), expected);
    let records = read_records(&dir).unwrap();
    assert!(records.iter().any(|r| matches!(r,
        Record::Video { t, file, source: VideoSource::Tab, mime }
            if *t == 1250.0 && file == VIDEO_FILE && mime == "video/webm;codecs=vp9")));
    assert!(records.iter().any(|r| matches!(r,
        Record::VideoEnd { reason, bytes, .. } if reason == "stopped" && *bytes == expected.len() as u64)));
}

#[test]
fn a_session_that_ends_first_closes_its_video() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let dir = record(&mut store, &[WEBM_START], None);
    let records = read_records(&dir).unwrap();
    let ends: Vec<_> = records
        .iter()
        .filter_map(|r| match r {
            Record::VideoEnd { t, reason, .. } => Some((*t, reason.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(ends, [(5000.0, "the recording ended".to_string())]);
    // A video end that comes after the session's is ignored with it.
    assert!(matches!(records.last(), Some(Record::SessionEnd { .. })));
}

#[test]
fn the_video_stops_at_its_size_limit_and_the_session_goes_on() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path()).with_video_limit(16);
    handle(
        &mut store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: SESSION.into(),
            t: 1000.0,
            url: "https://app.test/".into(),
            title: String::new(),
            request: None,
            redact: true,
        },
    );
    handle(
        &mut store,
        FromExtension::VideoStart {
            session: SESSION.into(),
            t: 1000.0,
            source: VideoSource::Screencast,
            mime: "video/webm".into(),
        },
    );
    assert_eq!(
        store
            .add_video(SESSION, 1100.0, 0, &STANDARD.encode(WEBM_START))
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .add_video(SESSION, 2000.0, 1, &STANDARD.encode([0; 9]))
            .unwrap(),
        Some(REACHED_LIMIT)
    );
    // Pieces already on their way are dropped quietly.
    assert_eq!(
        store
            .add_video(SESSION, 2100.0, 2, &STANDARD.encode([0; 1]))
            .unwrap(),
        None
    );
    handle(
        &mut store,
        FromExtension::Mark {
            session: SESSION.into(),
            t: 3000.0,
            text: "still recording".into(),
        },
    );
    let dir = handle(
        &mut store,
        FromExtension::SessionEnd {
            session: SESSION.into(),
            t: 9000.0,
            reason: "stopped".into(),
        },
    )
    .unwrap();
    assert_eq!(fs::read(dir.join(VIDEO_FILE)).unwrap(), WEBM_START);
    let records = read_records(&dir).unwrap();
    assert!(records.iter().any(|r| matches!(r,
        Record::VideoEnd { t, reason, bytes } if *t == 2000.0 && reason == REACHED_LIMIT && *bytes == 8)));
    assert!(
        records
            .iter()
            .any(|r| matches!(r, Record::Mark { text, .. } if text == "still recording"))
    );

    let html = build(&dir, VideoMode::Auto);
    assert!(
        html.contains(
            "The video stops at 1.0s, before the recording ended: the video reached its size limit."
        ),
        "{html}"
    );
    assert!(
        html.contains("Recorded, 1.0s by screencast"),
        "the Info pane: {html}"
    );
}

#[test]
fn a_small_video_is_embedded_and_synced_with_the_steps() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let dir = record(&mut store, &[WEBM_START], Some("stopped"));
    let html = build(&dir, VideoMode::Auto);

    let data_url = format!("data:video/webm;base64,{}", STANDARD.encode(WEBM_START));
    assert_eq!(html.matches(&data_url).count(), 1, "{html}");
    assert!(html.contains("data-offset=\"250\""), "{html}");
    assert!(html.contains("data-at=\"1500\""));
    assert!(html.contains("data-at=\"3000\""));
    assert!(html.contains("aria-label=\"Show the video at 1.5s\""));
    // The footer says the video isn't redacted, and links to the Info
    // pane's Redaction group; the player needs no caption (its length is on
    // its own controls) and no note of its own.
    assert!(html.contains(
        "Known secrets in text were redacted. Screenshots, the video and page images are not redacted."
    ));
    assert!(html.contains(r##"<a href="#info-redaction">About redaction</a>"##));
    assert!(!html.contains("3.7s, by tab capture"), "no caption on the player");
    assert!(!html.contains("video-note"));
    assert!(policy(&html).contains("media-src data:;"), "{}", policy(&html));
    assert!(!policy(&html).contains("'self'"));
    // Played from inside the page, so there is nothing to miss beside it.
    assert!(!html.contains("class=\"video-missing\""));
}

#[test]
fn a_large_video_plays_from_beside_the_report_unless_embedding_is_asked_for() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let dir = record(&mut store, &[WEBM_START], Some("stopped"));
    // As large as a long session's video, without writing it: only its size is read.
    File::options()
        .write(true)
        .open(dir.join(VIDEO_FILE))
        .unwrap()
        .set_len(report::EMBED_VIDEO_BYTES + 1)
        .unwrap();

    let html = build(&dir, VideoMode::Auto);
    assert!(html.contains("src=\"video.webm\""), "{html}");
    assert!(!html.contains("data:video/webm"));
    assert!(policy(&html).contains("media-src 'self' file:;"));
    assert!(html.contains("class=\"video-missing\" role=\"alert\" hidden"));

    // `stepcast report --embed-video`: one file, whatever the size.
    let html = build(&dir, VideoMode::Embed);
    assert!(html.contains("src=\"data:video/webm;base64,GkXfo5"));
    assert!(policy(&html).contains("media-src data:;"));
}

#[test]
fn a_report_can_leave_the_video_out() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let dir = record(&mut store, &[WEBM_START], Some("stopped"));
    let html = build(&dir, VideoMode::Omit);
    assert!(!html.contains("<video"));
    assert!(!html.contains("data-at="));
    assert!(!policy(&html).contains("media-src"));
    assert!(
        html.contains("This copy was made without the video of the recording."),
        "{html}"
    );
    // Whoever is sent the copy has no session folder to look in.
    assert!(!html.contains("in the session folder as"));
    assert!(
        dir.join(VIDEO_FILE).exists(),
        "the video stays in the session folder"
    );
}

#[test]
fn the_report_without_video_is_a_copy_beside_the_report() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let dir = record(&mut store, &[WEBM_START], Some("stopped"));
    let with_video = build(&dir, VideoMode::Auto);

    let copy = report::build_with(&dir, VideoMode::Omit).unwrap();
    assert_eq!(copy, dir.join(report::NO_VIDEO_REPORT_FILE));
    assert!(!fs::read_to_string(&copy).unwrap().contains("<video"));
    assert_eq!(
        fs::read_to_string(dir.join(report::REPORT_FILE)).unwrap(),
        with_video,
        "report.html keeps its video"
    );
}

#[test]
fn a_report_without_video_is_as_before() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let events = [
        r#"{"type":"session-start","t":1000.0,"url":"https://app.test/","title":"App"}"#,
        r#"{"type":"mark","t":1200.0,"text":"a note"}"#,
        r#"{"type":"session-end","t":2000.0,"reason":"stopped"}"#,
    ];
    fs::write(dir.join("events.jsonl"), events.join("\n")).unwrap();
    let html = build(dir, VideoMode::Auto);
    assert!(!html.contains("<video"));
    assert!(!html.contains("class=\"with-media\""));
    assert!(!html.contains("data-at="));
    assert!(html.contains("<span class=\"time\">0.2s</span>"));
    assert!(!policy(&html).contains("media-src"));
    assert!(html.contains("Screenshots and page images are not redacted."));
}

#[test]
fn a_video_that_could_not_start_or_went_missing_is_explained() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let events = [
        r#"{"type":"session-start","t":1000.0,"url":"https://app.test/","title":"App"}"#,
        r#"{"type":"video-end","t":1100.0,"reason":"Chrome refused to capture the tab","bytes":0}"#,
        r#"{"type":"session-end","t":2000.0,"reason":"stopped"}"#,
    ];
    fs::write(dir.join("events.jsonl"), events.join("\n")).unwrap();
    let html = build(dir, VideoMode::Auto);
    assert!(
        html.contains("A video was asked for, but it did not record: Chrome refused to capture the tab.")
    );
    assert!(!html.contains("<video"));

    let events = [
        r#"{"type":"session-start","t":1000.0,"url":"https://app.test/","title":"App"}"#,
        r#"{"type":"video","t":1100.0,"file":"video.webm","source":"tab","mime":"video/webm"}"#,
        r#"{"type":"session-end","t":2000.0,"reason":"stopped"}"#,
    ];
    fs::write(dir.join("events.jsonl"), events.join("\n")).unwrap();
    let html = build(dir, VideoMode::Auto);
    assert!(html.contains("A video was recorded, but video.webm in the session folder is missing"));
    assert!(!html.contains("<video"));

    // A tampered record cannot pull another file into the report.
    fs::write(dir.join("secret.webm"), WEBM_START).unwrap();
    let events = [
        r#"{"type":"session-start","t":1000.0,"url":"https://app.test/","title":"App"}"#,
        r#"{"type":"video","t":1100.0,"file":"secret.webm","source":"tab","mime":"video/webm"}"#,
    ];
    fs::write(dir.join("events.jsonl"), events.join("\n")).unwrap();
    let html = build(dir, VideoMode::Embed);
    assert!(!html.contains("data:video/webm"));
}

/// A session with a page replay as well as a video: the report shows both
/// beside the steps, one at a time with a switch, a step seeks both, and
/// the policy allows exactly the replay's scripts and the video's source.
#[test]
fn a_report_with_a_replay_and_a_video_plays_both_beside_the_steps() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    handle(
        &mut store,
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: SESSION.into(),
            t: 1000.0,
            url: "https://app.test/board".into(),
            title: "Board".into(),
            request: None,
            redact: true,
        },
    );
    handle(
        &mut store,
        FromExtension::VideoStart {
            session: SESSION.into(),
            t: 1250.0,
            source: VideoSource::Tab,
            mime: "video/webm".into(),
        },
    );
    handle(&mut store, chunk(0, WEBM_START));
    handle(
        &mut store,
        FromExtension::Replay {
            session: SESSION.into(),
            segment: "seg-1".into(),
            seq: 0,
            events: vec![
                serde_json::json!({"type": 4, "timestamp": 1100, "data": {"href": "https://app.test/board", "width": 800, "height": 600}}),
                serde_json::json!({"type": 2, "timestamp": 1100, "data": {"initialOffset": {"top": 0, "left": 0}, "node": {"type": 0, "id": 1, "childNodes": [
                    {"type": 3, "id": 2, "textContent": "Token: Bearer abcdefghij0123456789"}
                ]}}}),
            ],
        },
    );
    handle(
        &mut store,
        FromExtension::Step {
            session: SESSION.into(),
            t: 2500.0,
            kind: StepKind::Click,
            element: Element {
                role: "button".into(),
                name: "Add card".into(),
                ..Element::default()
            },
            url: "https://app.test/board".into(),
            value: None,
            navigation: None,
            source: None,
        },
    );
    handle(
        &mut store,
        FromExtension::VideoEnd {
            session: SESSION.into(),
            t: 4900.0,
            reason: "stopped".into(),
        },
    );
    let dir = handle(
        &mut store,
        FromExtension::SessionEnd {
            session: SESSION.into(),
            t: 5000.0,
            reason: "stopped".into(),
        },
    )
    .unwrap();

    let html = build(&dir, VideoMode::Auto);
    // One column beside the steps holds both, with a switch between them.
    assert_eq!(html.matches(r#"<div class="with-media">"#).count(), 1);
    assert!(html.contains(r#"<main class="has-media">"#));
    assert!(html.contains(r#"<section class="media" id="media" aria-label="Video and replay">"#));
    assert!(html.contains(r#"<div class="media-switch" role="tablist""#));
    // Video first: its tab comes first and is the one selected; the replay is a click away.
    let video_tab = html
        .find(r#"id="media-tab-video" aria-controls="video" aria-selected="true">"#)
        .expect("the video's tab, selected");
    let replay_tab = html
        .find(r#"id="media-tab-replay" aria-controls="replay" aria-selected="false" tabindex="-1">"#)
        .expect("the replay's tab, not selected");
    assert!(video_tab < replay_tab, "the video's tab first");
    let replay = html.find(r#"<section class="panel replay" id="replay""#).unwrap();
    let video = html
        .find(r#"<section class="panel video-panel" id="video""#)
        .unwrap();
    let steps = html.find(r#"id="steps""#).unwrap();
    assert!(
        replay < video && video < steps,
        "the replay, the video, then the steps"
    );
    // Each step seeks both, timed from the recording's start.
    assert!(html.contains(r#"data-start="1000""#));
    assert!(html.contains("data-offset=\"250\""));
    assert!(html.contains(r#"data-at="1500""#));
    assert!(html.contains(r#"aria-label="Show the video and the replay at 1.5s""#));
    assert!(
        html.contains("What was typed into secret fields"),
        "the Info pane's Replay row"
    );
    assert!(html.contains("Screenshots, the video and page images are not redacted."));
    assert!(!html.contains("abcdefghij0123456789"));

    // The policy: every script that runs, by its hash, and the video's source.
    let policy = policy(&html);
    assert!(policy.contains("img-src data: blob:;"), "{policy}");
    assert!(policy.contains("media-src data:;"), "{policy}");
    let hashes = policy.matches("'sha256-").count();
    let mut scripts = 0;
    for chunk in html.split("<script").skip(1) {
        let (attributes, rest) = chunk.split_once('>').unwrap();
        let (body, _) = rest.split_once("</script>").unwrap();
        if attributes.is_empty() {
            scripts += 1;
            let hash = format!(
                "'sha256-{}'",
                STANDARD.encode(<sha2::Sha256 as sha2::Digest>::digest(body.as_bytes()))
            );
            assert!(
                policy.contains(&hash),
                "a script runs that the policy does not name"
            );
        }
    }
    assert_eq!(
        (scripts, hashes),
        (7, 7),
        "the theme's, the panels', the report's, Copy for agent's, rrweb's replayer, the player and the inspector"
    );

    // A video too large to embed plays from beside the report, with the replay.
    File::options()
        .write(true)
        .open(dir.join(VIDEO_FILE))
        .unwrap()
        .set_len(report::EMBED_VIDEO_BYTES + 1)
        .unwrap();
    let html = build(&dir, VideoMode::Auto);
    assert!(html.contains("src=\"video.webm\""));
    let beside = self::policy(&html);
    assert!(beside.contains("media-src 'self' file:;"), "{beside}");
    assert_eq!(beside.matches("'sha256-").count(), 6);

    // Without the video, the replay stays, alone, and no media may load.
    let html = build(&dir, VideoMode::Omit);
    assert!(html.contains(r#"id="replay""#));
    assert!(!html.contains("<video"));
    assert!(!html.contains(r#"class="media-switch""#));
    assert!(html.contains(r#"aria-label="Show the replay at 1.5s""#));
    let without = self::policy(&html);
    assert!(!without.contains("media-src"), "{without}");
    assert_eq!(without.matches("'sha256-").count(), 6);
}

/// A video without a replay: one panel, no switch, and only the report's own script.
#[test]
fn a_report_with_only_a_video_has_no_replay_scripts() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let dir = record(&mut store, &[WEBM_START], Some("stopped"));
    let html = build(&dir, VideoMode::Auto);
    assert!(html.contains(r#"<div class="with-media">"#));
    assert!(html.contains(r#"<section class="media" id="media" aria-label="Video">"#));
    assert!(!html.contains(r#"class="media-switch""#));
    assert!(!html.contains(r#"id="replay""#));
    assert!(!html.contains("data-start="));
    // The theme's, the panels', the page's own and Copy for agent's; the
    // panels' data and the agent brief do not run.
    assert_eq!(html.matches("<script>").count(), 4);
    assert_eq!(policy(&html).matches("'sha256-").count(), 4);
}

/// A video without a replay still marks its problems: under the video, a
/// bar with the marks, the step buttons, the caption and a link to the
/// moment; the problems it marks are listed once, for whichever player.
#[test]
fn a_video_has_its_problems_marked_and_the_player_controls() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = SessionStore::new(tmp.path());
    let start = FromExtension::SessionStart {
        limits: Vec::new(),
        session: SESSION.into(),
        t: 1000.0,
        url: "https://app.test/board".into(),
        title: "Board".into(),
        request: None,
        redact: true,
    };
    handle(&mut store, start);
    handle(
        &mut store,
        FromExtension::VideoStart {
            session: SESSION.into(),
            t: 1250.0,
            source: VideoSource::Tab,
            mime: "video/webm".into(),
        },
    );
    handle(&mut store, chunk(0, WEBM_START));
    handle(
        &mut store,
        FromExtension::Cdp {
            session: SESSION.into(),
            t: 1800.0,
            method: "Runtime.exceptionThrown".into(),
            params: serde_json::json!({"exceptionDetails": {"text": "Uncaught", "exception": {"description": "TypeError: x is undefined"}}}),
        },
    );
    let end = FromExtension::SessionEnd {
        session: SESSION.into(),
        t: 5000.0,
        reason: "stopped".into(),
    };
    let dir = handle(&mut store, end).unwrap();
    let html = build(&dir, VideoMode::Auto);
    let video = html
        .find(r#"<section class="panel video-panel" id="video""#)
        .unwrap();
    let problems = html
        .find(r#"<ul class="media-problems" hidden>"#)
        .expect("problems listed");
    assert!(problems < video, "listed once, before the players");
    assert_eq!(html.matches(r#"class="media-problems""#).count(), 1);
    assert!(
        html.contains(r#"data-time="0.8s" data-target="console-1">Console error: Uncaught TypeError: x is undefined</li>"#),
        "{html}"
    );
    let panel = &html[video..];
    for part in [
        r#"<div class="video-controls" hidden>"#,
        r#"<div class="player-marks">"#,
        r#"class="button ghost sm icon-only player-prev" aria-label="Previous step (←)""#,
        r#"class="button ghost sm icon-only player-next" aria-label="Next step (→)""#,
        r#"<span class="player-caption" aria-live="off">"#,
        r#"Copy link at <span class="player-link-time num">0:00</span>"#,
    ] {
        assert!(panel.contains(part), "{part}: {panel}");
    }
    // The video's own controls go full screen; only the replay brings a button.
    assert!(!html.contains("icon-only player-fullscreen"));
}
