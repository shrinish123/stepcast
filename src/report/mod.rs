//! Builds `report.html` for a finished session: one self-contained file with
//! screenshots embedded, so it can be opened, shared or attached as is. The
//! tab's video, when one was recorded, is embedded too while it is small
//! enough; a longer one plays from `video.webm` beside the report (see
//! [`VideoMode`]).
//!
//! Memory does not grow with the session's size (up to 1 GiB of events):
//! records are read one line at a time, and the model keeps only what the
//! report shows, within the limits in [`model`], which also caps the requests
//! still in flight. Those limits are per value, per request and per list;
//! only response bodies have one in all. So a session made to hit every limit
//! with the longest headers and request bodies can keep hundreds of
//! megabytes, up to about what its events file holds. Screenshots are
//! read one at a time while the page is written, and past
//! [`view::MAX_SCREENSHOT_BYTES`] some are left out. The page replay is
//! packed in memory, compressed, up to [`replay::MAX_EMBEDDED_BYTES`].

mod assets;
pub mod brief;
mod console;
pub mod detail;
pub mod embed;
pub mod har;
pub mod info;
pub mod model;
mod panels;
pub mod replay;
mod text;
pub mod view;

use crate::host::files::open_regular;
use crate::host::store::SessionMeta;
use crate::protocol::{FIRST_TAB, Record};
use anyhow::{Context, Result, anyhow};
use askama::Template;
use assets::Assets;
pub use assets::{TEMPLATE_FILES, TEMPLATES_VAR};
use embed::Screenshots;
use model::{Recording, RecordingBuilder, SkippedLines};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use view::ReportPage;
pub use view::{EMBED_VIDEO_BYTES, VideoMode};

pub const REPORT_FILE: &str = "report.html";
/// The copy `stepcast report --no-video` writes for sharing, beside
/// [`REPORT_FILE`], which keeps its video.
pub const NO_VIDEO_REPORT_FILE: &str = "report-no-video.html";

const EVENTS_FILE: &str = "events.jsonl";
const META_FILE: &str = "meta.json";
/// Temporary files a build writes the report into, `.report-XXXXXX.html.partial`.
const PARTIAL_PREFIX: &str = ".report-";
const PARTIAL_SUFFIX: &str = ".html.partial";
/// A temporary report file left this long is from a build that never
/// finished (the host was killed): a running build writes to its file all
/// the time.
const STALE_PARTIAL: Duration = Duration::from_secs(60 * 60);

/// Writes `report.html` into the session folder and returns its path.
///
/// The page is streamed to a temporary file of its own and moved into place,
/// so a failed build never leaves a half-written report behind, and two
/// builds of one session never write into the same file. Temporary files
/// left by builds that were killed are removed.
///
/// Errors do not name the session folder: the caller knows it, and says it
/// once.
pub fn build(session_dir: &Path) -> Result<PathBuf> {
    build_with(session_dir, VideoMode::Auto)
}

/// [`build`], with the session's video embedded, played from beside the
/// report or left out, as `video` says. A report without the video is a
/// separate copy, [`NO_VIDEO_REPORT_FILE`], so `report.html` keeps its video.
pub fn build_with(session_dir: &Path, video: VideoMode) -> Result<PathBuf> {
    build_from(session_dir, video, None)
}

/// [`build_with`], for working on the report's look: with `templates`, a
/// checkout's `templates` folder, the page's scripts, styles and font are
/// read from it instead of the ones built into the binary.
pub fn build_from(session_dir: &Path, video: VideoMode, templates: Option<&Path>) -> Result<PathBuf> {
    let assets = match templates {
        Some(dir) => Assets::read(dir)?,
        None => Assets::default(),
    };
    let recording = read_recording(session_dir).context("reading the session")?;
    let shots = Screenshots::new(session_dir);
    let found = recording
        .video
        .as_ref()
        .and_then(|v| embed::video(session_dir, &v.file));
    let session = session_dir.file_name().unwrap_or_default().to_string_lossy();
    let first_replay = replay::load(session_dir);
    let tab_replays = tab_replays(session_dir, &recording, &first_replay);
    let page = ReportPage::new(&recording, &|file| shots.get(file))
        .with_assets(assets)
        .with_replay(&recording, first_replay)
        .with_tab_replays(&recording, tab_replays)
        .with_video(&recording, found, video)
        .with_session(&session)
        .with_size_notice(&session);

    remove_stale_partials(session_dir, PARTIAL_PREFIX, PARTIAL_SUFFIX, SystemTime::now());
    let file = match video {
        VideoMode::Omit => NO_VIDEO_REPORT_FILE,
        VideoMode::Auto | VideoMode::Embed => REPORT_FILE,
    };
    let path = session_dir.join(file);
    let partial = tempfile::Builder::new()
        .prefix(PARTIAL_PREFIX)
        .suffix(PARTIAL_SUFFIX)
        .tempfile_in(session_dir)
        .context("creating a temporary file for the report")?;
    // Dropping `partial` on an error removes it.
    let mut out = BufWriter::new(partial);
    page.write_into(&mut out).context("writing the report")?;
    let partial = out
        .into_inner()
        .map_err(io::IntoInnerError::into_error)
        .context("writing the report")?;
    partial.as_file().sync_all().context("writing the report")?;
    partial
        .persist(&path)
        .map_err(|err| err.error)
        .with_context(|| format!("moving the report into place as {file}"))?;
    // The move is only lasting once the folder is written too. The report
    // is in place either way, so a failure here is not the build's.
    let _ = File::open(session_dir).and_then(|dir| dir.sync_all());
    Ok(path)
}

/// The replays of the tabs after the first of a session that followed tabs,
/// packed within what the first tab's (`first`) left of
/// [`replay::MAX_EMBEDDED_BYTES`], one after another: a tab that does not
/// fit is left out, and the report says so.
fn tab_replays(session_dir: &Path, rec: &Recording, first: &replay::Replay) -> Vec<(u32, replay::Replay)> {
    let mut room = replay::MAX_EMBEDDED_BYTES.saturating_sub(match first {
        replay::Replay::Packed(packed) => packed.size(),
        _ => 0,
    });
    rec.tabs
        .iter()
        .filter(|tab| tab.number != FIRST_TAB)
        .map(|tab| {
            let file = crate::host::replay::tab_replay_file(tab.number);
            let loaded = replay::load_file(session_dir, &file, room);
            if let replay::Replay::Packed(packed) = &loaded {
                room = room.saturating_sub(packed.size());
            }
            (tab.number, loaded)
        })
        .collect()
}

/// Removes temporary files named `prefix...suffix` older than
/// [`STALE_PARTIAL`]: a build or export that was killed leaves its file
/// behind. One that cannot be removed now is left for the next one.
pub(crate) fn remove_stale_partials(session_dir: &Path, prefix: &str, suffix: &str, now: SystemTime) {
    let Ok(entries) = fs::read_dir(session_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with(prefix) && name.ends_with(suffix)) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let age = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok());
        if meta.is_file() && age.is_some_and(|age| age >= STALE_PARTIAL) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Reads `events.jsonl` one line at a time: a session can be up to 1 GiB, far
/// more than its records would take in memory all at once. `stepcast mcp`
/// reads sessions through this too.
pub fn read_recording(session_dir: &Path) -> Result<Recording> {
    let file = open_regular(&session_dir.join(EVENTS_FILE)).context("opening events.jsonl")?;
    // Each record is folded in and dropped before the next line is read.
    // The records of each tab a session followed go to a builder of their
    // own (see model::merge_tabs), which reads them as a session of one tab.
    let mut builder = RecordingBuilder::default();
    let mut tabs: BTreeMap<u32, RecordingBuilder> = BTreeMap::new();
    let mut current = FIRST_TAB;
    let skipped = for_each_record(BufReader::new(file), |record| match &record {
        Record::InTab { tab } => current = *tab,
        Record::TabOpen {
            t, tab, url, title, ..
        } => {
            builder.add(&record);
            if *tab != FIRST_TAB && tabs.len() < model::MAX_TABS {
                tabs.entry(*tab).or_default().add(&Record::SessionStart {
                    t: *t,
                    url: url.clone(),
                    title: title.clone(),
                    redacted: true,
                });
            }
        }
        Record::TabClose { t, tab, reason, .. } => {
            builder.add(&record);
            if let Some(of_tab) = tabs.get_mut(tab) {
                of_tab.add(&Record::SessionEnd {
                    t: *t,
                    reason: reason.clone(),
                });
            }
        }
        _ => match tabs.get_mut(&current) {
            Some(of_tab) if current != FIRST_TAB => of_tab.add(&record),
            // The first tab's, or of a tab that never joined (the host writes none).
            _ => builder.add(&record),
        },
    })?;
    let meta = read_meta(session_dir);
    let meta_ok = meta.as_ref().ok().and_then(Option::as_ref);
    let lead = builder.finish(meta_ok);
    let tabs = tabs
        .into_iter()
        .map(|(number, of_tab)| {
            let mut rec = of_tab.finish(None);
            rec.replay = meta_ok.and_then(|m| m.tab_replays.get(&number).cloned());
            (number, rec)
        })
        .collect::<Vec<_>>();
    let mut recording = model::merge_tabs(lead, tabs);
    // Shown as a notice in the report.
    recording.meta_problem = meta.err();
    recording.skipped_lines = skipped;
    Ok(recording)
}

/// Calls `add` with each record in a JSON Lines stream. Blank lines are
/// skipped. A last line without its newline that does not parse, or is not
/// even UTF-8, was cut off mid-write when the host stopped, and is left out.
/// Any other bad line (damaged, or a record type from a newer stepcast) is
/// skipped too, as `store::read_records` skips it, and returned to be said in
/// the report. A stream with bad lines and not one record is an error.
fn for_each_record(mut reader: impl BufRead, mut add: impl FnMut(Record)) -> Result<Option<SkippedLines>> {
    let mut line = Vec::new();
    let mut number = 0;
    let mut records = 0usize;
    let mut skipped: Option<SkippedLines> = None;
    loop {
        number += 1;
        line.clear();
        if reader
            .read_until(b'\n', &mut line)
            .context("reading events.jsonl")?
            == 0
        {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        // As deep as the host reads what it writes (see `crate::json`).
        match Record::from_json(&line) {
            Ok(record) => {
                records += 1;
                add(record);
            }
            Err(_) if line.last() != Some(&b'\n') => break,
            Err(err) => match &mut skipped {
                Some(skipped) => skipped.count += 1,
                None => {
                    skipped = Some(SkippedLines {
                        count: 1,
                        first_line: number,
                        first_problem: describe(&err),
                    });
                }
            },
        }
    }
    match skipped {
        Some(skipped) if records == 0 => Err(anyhow!(
            "{EVENTS_FILE} line {}: {}",
            skipped.first_line,
            skipped.first_problem
        )),
        skipped => Ok(skipped),
    }
}

/// What is wrong with a line, without quoting it: error messages reach logs
/// and the terminal, and the line may hold page data.
fn describe(err: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let what = match err.classify() {
        Category::Io => "could not be read",
        Category::Syntax => "is not valid JSON",
        Category::Eof => "ends too early",
        Category::Data => "is not a stepcast record",
    };
    format!("{what} (column {})", err.column())
}

/// `meta.json` is written when a session ends; a session cut short has none,
/// which is `Ok(None)`. An error says why one that is there cannot be used.
fn read_meta(session_dir: &Path) -> Result<Option<SessionMeta>, String> {
    let read = open_regular(&session_dir.join(META_FILE)).and_then(|mut file| {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map(|_| bytes)
    });
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("could not be read ({})", err.kind())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|err| describe(&err))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(text: impl AsRef<[u8]>) -> Result<Vec<Record>> {
        let mut out = Vec::new();
        for_each_record(text.as_ref(), |r| out.push(r))?;
        Ok(out)
    }

    fn skipped(text: impl AsRef<[u8]>) -> SkippedLines {
        for_each_record(text.as_ref(), |_| {})
            .unwrap()
            .expect("lines were skipped")
    }

    const MARK: &str = r#"{"type":"mark","t":1.0,"text":"a"}"#;

    #[test]
    fn reads_records_line_by_line() {
        assert_eq!(records(format!("{MARK}\n\n  \r\n{MARK}\r\n")).unwrap().len(), 2);
        assert_eq!(records(MARK).unwrap().len(), 1, "the last newline is optional");
        assert!(records("").unwrap().is_empty());
    }

    #[test]
    fn a_last_line_cut_off_mid_write_is_left_out() {
        let torn = format!("{MARK}\n{{\"type\":\"mark\",\"t\":2");
        assert_eq!(records(&torn).unwrap().len(), 1);
    }

    #[test]
    fn a_last_line_cut_inside_a_character_is_left_out() {
        let whole = r#"{"type":"mark","t":2.0,"text":"नमस्ते"}"#;
        assert_eq!(records(format!("{MARK}\n{whole}")).unwrap().len(), 2);
        // "न" is three bytes: stop after the first of them.
        let cut = whole.find('न').unwrap() + 1;
        let torn = [format!("{MARK}\n").as_bytes(), &whole.as_bytes()[..cut]].concat();
        assert!(std::str::from_utf8(&torn).is_err());
        assert_eq!(records(&torn).unwrap().len(), 1);
    }

    #[test]
    fn a_bad_line_in_the_middle_is_skipped_and_counted() {
        let newer = r#"{"type":"from-a-newer-stepcast","t":1.5}"#;
        let text = format!("{MARK}\nnot json\n{newer}\n{MARK}\n");
        assert_eq!(records(&text).unwrap().len(), 2);
        let bad = skipped(&text);
        assert_eq!(
            (bad.count, bad.first_line, bad.first_problem.as_str()),
            (2, 2, "is not valid JSON (column 2)")
        );
        let bad_utf8 = [
            format!("{MARK}\n").as_bytes(),
            b"{\"type\":\"mark\",\"t\":1,\"text\":\"\xff\"}\n",
        ]
        .concat();
        assert_eq!(records(&bad_utf8).unwrap().len(), 1);
        assert_eq!(skipped(&bad_utf8).first_line, 2);
    }

    #[test]
    fn a_stream_with_no_record_at_all_is_an_error() {
        let err = records("not json\n").unwrap_err();
        assert_eq!(
            err.to_string(),
            "events.jsonl line 1: is not valid JSON (column 2)"
        );
    }

    #[test]
    fn neither_errors_nor_skips_quote_the_line() {
        let secret = r#"{"type":"mark","t":"token-abc123","text":"x"}"#;
        let err = records(format!("{secret}\n")).unwrap_err().to_string();
        assert!(!err.contains("token-abc123"), "{err}");
        assert!(
            err.starts_with("events.jsonl line 1: is not a stepcast record (column "),
            "{err}"
        );
        let bad = skipped(format!("{MARK}\n{secret}\n"));
        assert!(
            !bad.first_problem.contains("token-abc123"),
            "{}",
            bad.first_problem
        );
    }

    #[test]
    fn stale_temporary_reports_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let old = dir.join(".report-old123.html.partial");
        let fresh = dir.join(".report-new456.html.partial");
        let other = dir.join("notes.html.partial");
        for file in [&old, &fresh, &other] {
            fs::write(file, "x").unwrap();
        }
        let later = SystemTime::now() + STALE_PARTIAL + Duration::from_secs(60);
        // As if `fresh` were still being written: touched just now.
        File::options()
            .write(true)
            .open(&fresh)
            .unwrap()
            .set_modified(later)
            .unwrap();
        remove_stale_partials(dir, PARTIAL_PREFIX, PARTIAL_SUFFIX, later);
        assert!(!old.exists(), "left by a build that was killed");
        assert!(fresh.exists(), "a build still writing it");
        assert!(other.exists(), "not a report's");
    }

    #[test]
    fn meta_json_problems_are_told_apart_from_its_absence() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_meta(tmp.path()), Ok(None));
        fs::write(tmp.path().join(META_FILE), r#"{"redactions":"secret-value"}"#).unwrap();
        let problem = read_meta(tmp.path()).unwrap_err();
        assert!(problem.starts_with("is not a stepcast record"), "{problem}");
        assert!(!problem.contains("secret-value"));
        fs::write(tmp.path().join(META_FILE), r#"{"redactions":2,"screenshots":0}"#).unwrap();
        assert_eq!(read_meta(tmp.path()).unwrap().unwrap().redactions, 2);
    }
}
