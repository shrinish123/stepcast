//! The tools `stepcast mcp` offers: their definitions (names, descriptions
//! written for an AI agent, JSON Schemas) and what each one does.
//!
//! Recording tools talk to the running native host over its control socket,
//! like `stepcast start`, `mark` and `stop`. Reading tools work on the saved
//! sessions. No tool runs anything in a page.

use super::dom::{self, DomAt};
use super::har;
use super::session_view::{self as view, Loaded, MAX_RESULT_BYTES, UNTRUSTED_NOTE};
use crate::cli::record;
use crate::host::control;
use crate::host::store::{EVENTS_FILE, MAX_DETAILS_DESCRIPTION, MAX_DETAILS_TITLE, META_FILE};
use crate::image::ImageFormat;
use crate::paths::Paths;
use crate::protocol::FailedSession;
use crate::report::REPORT_FILE;
use crate::report::embed::Screenshots;
use crate::report::model::{DETAILED_REQUESTS, MAX_TEXT as MAX_BODY_CHARS};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// The largest screenshot returned as an image.
const MAX_SCREENSHOT_BYTES: u64 = 1024 * 1024;
/// The longest note `add_note` accepts, in characters.
const MAX_NOTE: usize = 2_000;
/// The longest `match` `start_recording` accepts, in characters.
const MAX_MATCH: usize = 2_000;
/// The longest string arguments of the reading tools, in characters.
const MAX_SESSION_NAME: usize = 200;
const MAX_URL_FILTER: usize = 2_000;
const MAX_TYPE_FILTER: usize = 100;
const MAX_METHOD_FILTER: usize = 20;
/// The most of the page's HTML one `get_dom_at` result carries, in bytes
/// of JSON, so the result stays within [`MAX_RESULT_BYTES`].
const DOM_PAGE_BYTES: usize = 40_000;
/// Problems listed in `get_summary` and `stop_recording`.
const FIRST_PROBLEMS: usize = 5;

/// What a tool call produced.
#[derive(Debug)]
pub enum Output {
    /// A JSON object, sent as structured content and as its compact text.
    Json(Value),
    /// A picture and a JSON object describing it.
    Image {
        info: Value,
        bytes: Vec<u8>,
        format: ImageFormat,
    },
}

/// A tool call's outcome: `Err` is an error the agent can act on (a bad
/// argument, no such session, the host is not running), not a protocol error.
pub type ToolResult = Result<Output, String>;

/// One tool's definition, as `tools/list` shows it.
pub struct ToolDef {
    pub name: &'static str,
    pub title: &'static str,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
    pub read_only: bool,
    /// It replaces something that was there, such as a file.
    pub destructive: bool,
    pub idempotent: bool,
}

/// The tools, bound to one stepcast folder.
pub struct Tools {
    paths: Paths,
    /// The sessions read last, so paging through one, or going back and forth
    /// between a few, does not read them again.
    cache: Mutex<VecDeque<Cached>>,
    /// The pages `get_dom_at` rebuilt last, so paging through one does not
    /// read the whole replay again for every page.
    doms: Mutex<VecDeque<CachedDom>>,
    /// The most bytes of HTML the pages in `doms` hold together.
    dom_bytes: usize,
    /// How many times `get_dom_at` read a replay, for tests.
    #[cfg(test)]
    dom_reads: std::sync::atomic::AtomicUsize,
}

/// Pages kept in memory. Each holds the page's HTML once (as large as the
/// page is), and paging goes through one at a time.
const CACHED_DOMS: usize = 4;

/// The most bytes of HTML the cached pages hold together. A replay can
/// rebuild a page of hundreds of MB; one larger than this is not kept, and
/// the oldest go to make room for a new one.
const CACHED_DOM_BYTES: usize = 64 << 20;

/// A page `get_dom_at` rebuilt: from the replay of the session in `dir`, as
/// it was (`stamp`), at `until` (its bits), with or without stylesheets.
struct CachedDom {
    key: (PathBuf, Option<Stamp>, u64, bool),
    dom: Arc<dom::Dom>,
}

/// Sessions kept in memory. A loaded session holds only what the report
/// keeps (usually a few MB), but reading one can take seconds: its events
/// file can be up to 1 GiB.
const CACHED_SESSIONS: usize = 3;

/// A session in the cache, or being read into it. Each one is read once: a
/// call that wants a session another call is reading waits for that read,
/// while calls for other sessions go ahead.
struct Cached {
    dir: PathBuf,
    stamp: Stamp,
    loaded: Arc<OnceLock<Result<Arc<Loaded>, String>>>,
}

/// Changes whenever a session's files change: the events file's size and
/// time, and whether the session has ended.
type Stamp = (u64, Option<SystemTime>, bool);

fn stamp(dir: &Path) -> Option<Stamp> {
    let meta = fs::metadata(dir.join(EVENTS_FILE)).ok()?;
    Some((meta.len(), meta.modified().ok(), dir.join(META_FILE).is_file()))
}

impl Tools {
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            cache: Mutex::new(VecDeque::new()),
            doms: Mutex::new(VecDeque::new()),
            dom_bytes: CACHED_DOM_BYTES,
            #[cfg(test)]
            dom_reads: Default::default(),
        }
    }

    /// Runs the tool called `name`, or returns `None` when there is no such tool.
    pub fn call(&self, name: &str, args: &Map<String, Value>) -> Option<ToolResult> {
        let def = definitions().into_iter().find(|d| d.name == name)?;
        let args = Args::new(args, &def.input_schema);
        Some(args.and_then(|args| self.run(name, &args)))
    }

    fn run(&self, name: &str, args: &Args<'_>) -> ToolResult {
        match name {
            "start_recording" => self.start_recording(args),
            "add_note" => self.add_note(args),
            "stop_recording" => self.stop_recording(args),
            "list_sessions" => self.list_sessions(args),
            "get_summary" => self.get_summary(args),
            "get_steps" => self.get_steps(args),
            "get_network" => self.get_network(args),
            "get_request" => self.get_request(args),
            "get_console" => self.get_console(args),
            "export_har" => self.export_har(args),
            "get_screenshot" => self.get_screenshot(args),
            "get_dom_at" => self.get_dom_at(args),
            _ => Err(format!("tool {name} is not implemented")),
        }
    }

    fn socket(&self) -> PathBuf {
        self.paths.control_socket()
    }

    fn session_names(&self) -> Result<BTreeSet<String>, String> {
        Ok(view::list(&self.paths)
            .map_err(|e| format!("{e:#}"))?
            .into_iter()
            .map(|s| s.name)
            .collect())
    }

    fn start_recording(&self, args: &Args<'_>) -> ToolResult {
        let url_match = args.text("match", MAX_MATCH)?;
        let video = args.flag("video")?.unwrap_or(false);
        let redact = args.flag("redact")?.unwrap_or(true);
        let before = self.session_names()?;
        // The host answers once the extension has started recording (or
        // failed to), within about 15 seconds.
        let started = record::start(&self.socket(), url_match.clone(), video, redact).map_err(host_error)?;
        // The session folder is created before the host answers.
        let sessions: Vec<String> = self.session_names()?.difference(&before).cloned().collect();
        Ok(Output::Json(json!({
            "recording": true,
            "match": url_match,
            "video": video,
            "redact": started.redacted,
            "sessions": sessions,
            "limits": started.limits,
            "next": "Do the work in the browser, call add_note at key moments, then stop_recording.",
        })))
    }

    fn add_note(&self, args: &Args<'_>) -> ToolResult {
        let text = args
            .text("text", MAX_NOTE)?
            .ok_or("text is required: the note to add, for example \"Submitted the signup form\"")?;
        record::mark(&self.socket(), std::slice::from_ref(&text)).map_err(host_error)?;
        Ok(Output::Json(json!({"added": true, "text": text})))
    }

    fn stop_recording(&self, args: &Args<'_>) -> ToolResult {
        let title = args.text("title", MAX_DETAILS_TITLE)?.unwrap_or_default();
        let description = args
            .text("description", MAX_DETAILS_DESCRIPTION)?
            .unwrap_or_default();
        // Every recorded tab stops; the host answers once each one is saved
        // and its report built, or after about 165 seconds. Its reply names
        // every session that ended while it waited: each tab is its own
        // session, with a report or in `failed` without one.
        let mut stopped = record::stop(&self.socket(), &title, &description).map_err(host_error)?;
        for failed in &mut stopped.failed {
            failed.reason = for_agents(&failed.reason);
        }
        let mut names: BTreeSet<String> = stopped.failed.iter().map(|f| f.session.clone()).collect();
        for path in &stopped.reports {
            if let Some(name) = Path::new(path)
                .parent()
                .and_then(Path::file_name)
                .and_then(|n| n.to_str())
            {
                names.insert(name.to_owned());
            }
        }
        let sessions: Vec<Value> = names
            .iter()
            .map(|name| {
                // Names from the host are plain folder names; `resolve` makes
                // sure, so a name can never point outside the sessions folder.
                let dir = match view::resolve(&self.paths, Some(name)) {
                    Ok((_, dir)) => dir,
                    Err(err) => return json!({"session": name, "report": null, "error": format!("{err:#}")}),
                };
                let report = dir.join(REPORT_FILE);
                let mut item = json!({
                    "session": name,
                    "report": report.is_file().then(|| report.display().to_string()),
                });
                // Through the cache: the reading tools are called next.
                match self.session(Some(name)) {
                    Ok(loaded) => {
                        let rec = &loaded.recording;
                        item["complete"] = json!(view::is_complete(&loaded));
                        item["end_reason"] = json!(rec.end_reason);
                        item["steps"] = json!(rec.action_steps());
                        item["notes"] = json!(rec.totals.notes);
                        item["failed_requests"] = json!(rec.failed_requests());
                        item["console_errors"] = json!(rec.console_errors());
                        item["dropped_events"] = json!(rec.dropped);
                        item["video"] = json!(rec.video.is_some());
                    }
                    Err(err) => item["error"] = json!(err),
                }
                item
            })
            .collect();
        let mut out = json!({
            // False when a tab did not stop in time and records on.
            "stopped": !stopped.failed.iter().any(FailedSession::is_still_recording),
            "report": stopped.reports.last(),
            "reports": stopped.reports,
            "failed": stopped.failed,
            "sessions": sessions,
            "next": "Call get_summary with each session name, then get_network with failed_only or get_console with level \"error\" to see what went wrong.",
        });
        // As `stepcast stop` warns: an older host dropped the title and description.
        if stopped.details_dropped {
            out["warning"] = json!(record::DETAILS_DROPPED);
        }
        Ok(Output::Json(out))
    }

    fn list_sessions(&self, args: &Args<'_>) -> ToolResult {
        let (offset, limit) = args.page(20, 100)?;
        let all = view::list(&self.paths).map_err(|e| format!("{e:#}"))?;
        let total = all.len();
        let items = all.into_iter().skip(offset).take(limit).map(|entry| {
            let head = view::head(&entry.dir);
            json!({
                "name": entry.name,
                "started": head.as_ref().map(|(t, _, _)| view::iso8601(*t)),
                "url": head.as_ref().map(|(_, url, _)| view::clip(url, view::MAX_URL)),
                "title": head.as_ref().map(|(_, _, title)| view::clip(title, view::MAX_TEXT)),
                "complete": entry.complete,
                "report": entry.report.map(|p| p.display().to_string()),
            })
        });
        let mut result = paged(items, total, offset);
        result["note"] = json!(UNTRUSTED_NOTE);
        Ok(Output::Json(result))
    }

    /// Loads the session named in the arguments, or the newest.
    fn load(&self, args: &Args<'_>) -> Result<Arc<Loaded>, String> {
        self.session(args.text("session", MAX_SESSION_NAME)?.as_deref())
    }

    /// The session called `name`, or the newest, from the cache if it has
    /// not changed since it was read.
    pub(super) fn session(&self, name: Option<&str>) -> Result<Arc<Loaded>, String> {
        let (name, dir) = view::resolve(&self.paths, name).map_err(|e| e.to_string())?;
        let stamp = stamp(&dir).ok_or_else(|| format!("session {name:?} has no events.jsonl"))?;
        let slot = self.slot(&dir, stamp);
        // Read outside the cache's lock, so a large session does not hold up
        // calls about other sessions.
        let loaded = slot
            .get_or_init(|| {
                view::load(&name, &dir)
                    .map(Arc::new)
                    .map_err(|e| format!("{e:#}"))
            })
            .clone();
        if loaded.is_err() {
            // Not kept: the next call tries again.
            self.lock_cache()
                .retain(|cached| !Arc::ptr_eq(&cached.loaded, &slot));
        }
        loaded
    }

    /// The cache entry for this version of the session in `dir`, newly made
    /// if there is none, and marked as the most recently used.
    fn slot(&self, dir: &Path, stamp: Stamp) -> Arc<OnceLock<Result<Arc<Loaded>, String>>> {
        let mut cache = self.lock_cache();
        let found = cache.iter().position(|c| c.dir == dir && c.stamp == stamp);
        let cached = match found.and_then(|i| cache.remove(i)) {
            Some(cached) => cached,
            None => {
                // An older version of the same session is out of date.
                cache.retain(|c| c.dir != dir);
                Cached {
                    dir: dir.to_path_buf(),
                    stamp,
                    loaded: Arc::new(OnceLock::new()),
                }
            }
        };
        let slot = cached.loaded.clone();
        cache.push_back(cached);
        while cache.len() > CACHED_SESSIONS {
            cache.pop_front();
        }
        slot
    }

    /// The folders of the sessions held in memory, for tests.
    #[cfg(test)]
    pub(super) fn cached(&self) -> Vec<PathBuf> {
        self.lock_cache().iter().map(|c| c.dir.clone()).collect()
    }

    /// The page at `until` in the session's replay, from the pages rebuilt
    /// last if the replay did not change since.
    fn dom_at(&self, loaded: &Loaded, until: f64, styles: bool) -> Result<DomAt<Arc<dom::Dom>>, String> {
        let replay = loaded.dir.join(crate::host::replay::REPLAY_FILE);
        let stamp = fs::metadata(&replay).ok().map(|meta| {
            (
                meta.len(),
                meta.modified().ok(),
                loaded.dir.join(META_FILE).is_file(),
            )
        });
        let key = (loaded.dir.clone(), stamp, until.to_bits(), styles);
        let lock = || self.doms.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        {
            let mut doms = lock();
            if let Some(i) = doms.iter().position(|c| c.key == key) {
                let cached = doms.remove(i).expect("found");
                let dom = cached.dom.clone();
                doms.push_back(cached);
                return Ok(DomAt::Dom(dom));
            }
        }
        #[cfg(test)]
        self.dom_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Read outside the lock, as sessions are.
        let found = dom::dom_at(&loaded.dir, until, styles)
            .map_err(|e| format!("reading the replay of session {:?}: {e}", loaded.name))?;
        Ok(match found {
            DomAt::Dom(dom) => {
                let dom = Arc::new(dom);
                // Kept only if the replay is as it was when it was stamped,
                // and the page is not too large to keep.
                if stamp.is_some() && dom.html.len() <= self.dom_bytes {
                    let mut doms = lock();
                    doms.retain(|c| c.key != key);
                    doms.push_back(CachedDom {
                        key,
                        dom: dom.clone(),
                    });
                    let mut bytes: usize = doms.iter().map(|c| c.dom.html.len()).sum();
                    while doms.len() > CACHED_DOMS || bytes > self.dom_bytes {
                        let Some(oldest) = doms.pop_front() else { break };
                        bytes -= oldest.dom.html.len();
                    }
                }
                DomAt::Dom(dom)
            }
            DomAt::NoReplay => DomAt::NoReplay,
            DomAt::NotYet { first } => DomAt::NotYet { first },
        })
    }

    /// How many times `get_dom_at` read a replay, for tests.
    #[cfg(test)]
    pub(super) fn dom_reads(&self) -> usize {
        self.dom_reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the most bytes of HTML the cached pages hold, for tests.
    #[cfg(test)]
    pub(super) fn set_dom_bytes(&mut self, bytes: usize) {
        self.dom_bytes = bytes;
    }

    /// How many pages `get_dom_at` keeps, for tests.
    #[cfg(test)]
    pub(super) fn doms_cached(&self) -> usize {
        self.doms.lock().map_or(0, |doms| doms.len())
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, VecDeque<Cached>> {
        self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get_summary(&self, args: &Args<'_>) -> ToolResult {
        let loaded = self.load(args)?;
        let report = loaded.dir.join(REPORT_FILE);
        let report = report.is_file().then_some(report);
        Ok(Output::Json(view::summary(
            &loaded,
            report.as_deref(),
            FIRST_PROBLEMS,
        )))
    }

    fn get_steps(&self, args: &Args<'_>) -> ToolResult {
        let (mut offset, limit) = args.page(50, 200)?;
        let step = args.number("step", usize::MAX)?;
        if step.is_some() && args.get("offset").is_some() {
            return Err("give offset or step, not both".into());
        }
        let loaded = self.load(args)?;
        let items = view::steps(&loaded);
        if let Some(step) = step {
            offset = view::step_item(&items, step, loaded.recording.totals.timeline_omitted)?;
        }
        let total = items.len();
        let mut result = paged(items.into_iter().skip(offset).take(limit), total, offset);
        result["session"] = json!(loaded.name);
        result["note"] = json!(format!(
            "suggested_locator is a Playwright locator guessed from the recorded element; check it \
             against the page before relying on it. {UNTRUSTED_NOTE}"
        ));
        Ok(Output::Json(result))
    }

    fn get_network(&self, args: &Args<'_>) -> ToolResult {
        let (offset, limit) = args.page(50, 200)?;
        let failed_only = args.flag("failed_only")?.unwrap_or(false);
        let url_contains = args
            .text("url_contains", MAX_URL_FILTER)?
            .map(|s| s.to_lowercase());
        let resource_type = args.text("resource_type", MAX_TYPE_FILTER)?;
        let method = args.text("method", MAX_METHOD_FILTER)?;
        let loaded = self.load(args)?;
        let matching: Vec<(usize, &crate::report::model::Request)> = loaded
            .recording
            .requests
            .iter()
            .enumerate()
            .filter(|(_, r)| !failed_only || r.failed())
            .filter(|(_, r)| {
                url_contains
                    .as_ref()
                    .is_none_or(|needle| r.url.to_lowercase().contains(needle))
            })
            .filter(|(_, r)| {
                resource_type
                    .as_ref()
                    .is_none_or(|t| r.resource_type.eq_ignore_ascii_case(t))
            })
            .filter(|(_, r)| method.as_ref().is_none_or(|m| r.method.eq_ignore_ascii_case(m)))
            .collect();
        let total = matching.len();
        let rows = matching
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(i, r)| view::request_row(&loaded, i, r));
        let mut result = paged(rows, total, offset);
        result["session"] = json!(loaded.name);
        let rec = &loaded.recording;
        result["requests_in_session"] = json!(rec.totals.requests);
        result["requests_omitted"] = json!(rec.requests_omitted());
        result["note"] = json!(if rec.requests_omitted() > 0 {
            format!(
                "{} requests of this session were counted but not kept, because of the size \
                 limits, and are not listed. {UNTRUSTED_NOTE}",
                rec.requests_omitted()
            )
        } else {
            UNTRUSTED_NOTE.to_owned()
        });
        Ok(Output::Json(result))
    }

    fn get_request(&self, args: &Args<'_>) -> ToolResult {
        let index = args
            .number("index", usize::MAX)?
            .ok_or("index is required: a request's index from get_network")?;
        let loaded = self.load(args)?;
        let request = loaded.recording.requests.get(index).ok_or_else(|| {
            format!(
                "no request {index} in session {:?}, which has {} (indexes start at 0)",
                loaded.name,
                loaded.recording.requests.len()
            )
        })?;
        Ok(Output::Json(view::request_detail(&loaded, index, request)))
    }

    fn get_console(&self, args: &Args<'_>) -> ToolResult {
        let (offset, limit) = args.page(50, 200)?;
        let level = match args.text("level", 20)? {
            None => 0,
            Some(level) => view::LEVELS
                .iter()
                .position(|l| *l == level)
                .ok_or_else(|| format!("level must be one of {}", view::LEVELS.join(", ")))?,
        };
        let loaded = self.load(args)?;
        let matching: Vec<_> = loaded
            .recording
            .console
            .iter()
            .enumerate()
            .filter(|(_, m)| view::severity(m.level) >= level)
            .collect();
        let total = matching.len();
        let rows = matching
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(i, m)| view::console_row(&loaded, i, m));
        let mut result = paged(rows, total, offset);
        result["session"] = json!(loaded.name);
        let omitted = loaded.recording.console_omitted();
        result["console_omitted"] = json!(omitted);
        result["note"] = json!(if omitted > 0 {
            format!(
                "{omitted} console messages of this session were counted but not kept, because \
                 of the size limits, and are not listed. {UNTRUSTED_NOTE}"
            )
        } else {
            UNTRUSTED_NOTE.to_owned()
        });
        Ok(Output::Json(result))
    }

    fn export_har(&self, args: &Args<'_>) -> ToolResult {
        let loaded = self.load(args)?;
        let path = har::write(&loaded).map_err(|e| format!("{e:#}"))?;
        Ok(Output::Json(json!({
            "session": loaded.name,
            "path": path.display().to_string(),
            "entries": loaded.recording.requests.len(),
            "requests_omitted": loaded.recording.requests_omitted(),
            "note": "HAR 1.2 of the redacted requests. Request headers and bodies are included where \
                     kept; response bodies are not recorded. Entries whose comment starts with \
                     \"stepcast:\" say what was left out.",
        })))
    }

    fn get_screenshot(&self, args: &Args<'_>) -> ToolResult {
        let index = args.number("index", usize::MAX)?;
        let step = args.number("step", usize::MAX)?;
        let loaded = self.load(args)?;
        let count = loaded.screenshots.len();
        if count == 0 {
            return Err(format!("session {:?} has no screenshots", loaded.name));
        }
        let index = match (index, step) {
            (Some(_), Some(_)) => return Err("give index or step, not both".into()),
            (Some(index), None) => index,
            (None, Some(step)) => {
                let items = view::steps(&loaded);
                let omitted = loaded.recording.totals.timeline_omitted;
                let item = &items[view::step_item(&items, step, omitted)?];
                let shot = item["screenshot"]
                    .as_u64()
                    .ok_or_else(|| format!("no screenshot was taken after step {step}"))?;
                shot as usize
            }
            (None, None) => count - 1,
        };
        let shot = loaded
            .screenshots
            .get(index)
            .ok_or_else(|| format!("no screenshot {index}: the session has {count} (indexes start at 0)"))?;
        let file = &shot.file;
        let shots = Screenshots::new(&loaded.dir);
        let image = shots
            .get(file)
            .ok_or_else(|| format!("screenshot {index} ({file}) is missing from the session folder"))?;
        // Sized and read through one handle, which is never a link's.
        let failed = |e: std::io::Error| format!("reading {file}: {e}");
        let mut shot_file = image.open().map_err(failed)?;
        let size = shot_file.metadata().map_err(failed)?.len();
        if size > MAX_SCREENSHOT_BYTES {
            let path = std::path::absolute(image.path()).unwrap_or_else(|_| image.path().to_path_buf());
            return Err(format!(
                "screenshot {index} is {size} bytes, more than the {MAX_SCREENSHOT_BYTES} this tool returns; \
                 the {} is {}, or open the report",
                image.format().name(),
                path.display()
            ));
        }
        let mut bytes = Vec::new();
        shot_file.read_to_end(&mut bytes).map_err(failed)?;
        // By its bytes: they are what the agent's client decodes.
        let format =
            ImageFormat::sniff(&bytes).ok_or_else(|| format!("{file} is neither a WebP nor a JPEG"))?;
        let mut info = json!({
            "session": loaded.name,
            "index": index,
            "screenshots": count,
            "t_ms": (shot.at - loaded.recording.started_at).round() as i64,
            "label": view::clip(&shot.label, view::MAX_TEXT),
            "bytes": bytes.len(),
            "unchanged": shot.unchanged,
            "note": UNTRUSTED_NOTE,
        });
        if let Some(wait) = &shot.wait {
            info["wait"] = view::wait_json(&loaded, wait);
        }
        Ok(Output::Image { info, bytes, format })
    }

    fn get_dom_at(&self, args: &Args<'_>) -> ToolResult {
        let t_ms = args.number("t_ms", usize::MAX)?;
        let step = args.number("step", usize::MAX)?;
        let offset = args.number("offset", usize::MAX)?.unwrap_or(0);
        let styles = args.flag("styles")?.unwrap_or(false);
        let loaded = self.load(args)?;
        let start = loaded.recording.started_at;
        let until = match (t_ms, step) {
            (Some(_), Some(_)) => return Err("give t_ms or step, not both".into()),
            (Some(ms), None) => start + ms as f64,
            // The page as the step's screenshot shows it, once it settled;
            // as the step found it when none was taken.
            (None, Some(step)) => {
                let items = view::steps(&loaded);
                let item = &items[view::step_item(&items, step, loaded.recording.totals.timeline_omitted)?];
                let shot = item["screenshot"]
                    .as_u64()
                    .and_then(|i| loaded.screenshots.get(i as usize));
                match shot {
                    Some(shot) => shot.at,
                    None => start + item["t_ms"].as_f64().unwrap_or_default(),
                }
            }
            (None, None) => f64::INFINITY,
        };
        let dom = match self.dom_at(&loaded, until, styles)? {
            DomAt::Dom(dom) => dom,
            DomAt::NoReplay => {
                return Err(format!(
                    "session {:?} has no page replay (an older session, or a page that could not be scripted)",
                    loaded.name
                ));
            }
            DomAt::NotYet { first } => {
                let first = first.map_or(String::new(), |at| {
                    format!("; its first page is at t_ms {}", offset_ms(start, at))
                });
                return Err(format!("the replay has no page by then{first}"));
            }
        };
        let dom = dom.as_ref();
        let html = &dom.html;
        if offset > html.len() || !html.is_char_boundary(offset) {
            return Err(format!(
                "offset {offset} is not a place in the page's HTML ({} bytes); pass next_offset",
                html.len()
            ));
        }
        let end = page_end(html, offset, DOM_PAGE_BYTES);
        let stopped = loaded
            .recording
            .replay
            .as_ref()
            .and_then(|r| r.stopped_at)
            .filter(|&at| at <= until);
        let mut out = json!({
            "session": loaded.name,
            "t_ms": offset_ms(start, dom.last_at),
            "snapshot_t_ms": offset_ms(start, dom.snapshot_at),
            "changes_applied": dom.changes,
            "url": dom.url.as_deref().map(|u| view::clip(u, view::MAX_URL)),
            "html": &html[offset..end],
            "offset": offset,
            "total_bytes": html.len(),
            "next_offset": (end < html.len()).then_some(end),
            "note": format!(
                "Rebuilt from the session's replay, which was redacted when it was saved: masked text \
                 and typed values show as stars. {}",
                UNTRUSTED_NOTE
            ),
        });
        if let Some(at) = stopped {
            out["replay_stopped_at_ms"] = json!(offset_ms(start, at));
        }
        if loaded.recording.unredacted {
            out["redaction_notice"] = json!(view::SECRETS_SHOWN);
        }
        Ok(Output::Json(out))
    }
}

/// Milliseconds from `start` to `at`, rounded.
fn offset_ms(start: f64, at: f64) -> i64 {
    (at - start).round() as i64
}

/// Where a page of `text` from `offset` ends: as far as fits in `budget`
/// bytes as sent, at a character's boundary. A tool's JSON goes out as it
/// is and again as an escaped string (see [`view::wire_size`]): a quote or
/// a backslash is two bytes, then four more; a newline, a tab or a return
/// two, then three more; another control character six, then seven more.
fn page_end(text: &str, offset: usize, budget: usize) -> usize {
    let mut used = 0;
    for (i, c) in text[offset..].char_indices() {
        used += match c {
            '"' | '\\' => 6,
            '\n' | '\t' | '\r' | '\u{8}' | '\u{c}' => 5,
            c if (c as u32) < 0x20 => 13,
            c => 2 * c.len_utf8(),
        };
        if used > budget {
            return offset + i;
        }
    }
    text.len()
}

/// A recording request's error, as the agent sees it. The host words its
/// errors for the CLI; an agent stops through `stop_recording`, which ends
/// every recording, as `stepcast stop` does.
fn host_error(err: anyhow::Error) -> String {
    let message = format!("{err:#}");
    if message == control::NOT_RUNNING {
        // The CLI shows it as "stepcast: not running: ...".
        format!("the stepcast host is {message}")
    } else {
        for_agents(&message)
    }
}

/// The host's advice to run `stepcast stop`, as an agent follows it.
fn for_agents(message: &str) -> String {
    message.replace(
        "run `stepcast stop`",
        "call stop_recording (it ends every recording)",
    )
}

/// Room left in a page for what tools add around the items: the session
/// name, counts and a note.
const PAGE_EXTRA: usize = 5_000;

/// A page of `items`, cut short once it would pass [`MAX_RESULT_BYTES`]. The
/// first item always goes in; no single item comes near the limit.
fn paged(items: impl Iterator<Item = Value>, total: usize, offset: usize) -> Value {
    // An offset past the end, however large, reads as the end.
    let offset = offset.min(total);
    let mut out = Vec::new();
    let mut bytes = 0;
    let mut cut = false;
    for item in items {
        let size = view::wire_size(&item) + 2;
        if !out.is_empty() && bytes + size > MAX_RESULT_BYTES - PAGE_EXTRA {
            cut = true;
            break;
        }
        bytes += size;
        out.push(item);
    }
    let end = offset + out.len();
    json!({
        "total": total,
        "offset": offset,
        "returned": out.len(),
        "next_offset": (end < total).then_some(end),
        "truncated_by_size": cut,
        "items": out,
    })
}

/// A tool's arguments, checked against the names in its input schema.
struct Args<'a> {
    map: &'a Map<String, Value>,
}

impl<'a> Args<'a> {
    fn new(map: &'a Map<String, Value>, schema: &Value) -> Result<Self, String> {
        let known = schema["properties"].as_object().cloned().unwrap_or_default();
        if let Some(unknown) = map.keys().find(|key| !known.contains_key(*key)) {
            let names: Vec<&str> = known.keys().map(String::as_str).collect();
            return Err(if names.is_empty() {
                format!("unknown argument {unknown:?}: this tool takes no arguments")
            } else {
                format!(
                    "unknown argument {unknown:?}; this tool takes: {}",
                    names.join(", ")
                )
            });
        }
        Ok(Self { map })
    }

    /// The value at `key`; `null` counts as not given.
    fn get(&self, key: &str) -> Option<&'a Value> {
        self.map.get(key).filter(|v| !v.is_null())
    }

    /// A string argument, trimmed; an empty one counts as not given.
    fn text(&self, key: &str, max: usize) -> Result<Option<String>, String> {
        let Some(value) = self.get(key) else {
            return Ok(None);
        };
        let text = value
            .as_str()
            .ok_or_else(|| format!("{key} must be a string"))?
            .trim();
        // Characters, as `maxLength` counts them.
        let chars = text.chars().count();
        if chars > max {
            return Err(format!("{key} is too long ({chars} characters, at most {max})"));
        }
        Ok((!text.is_empty()).then(|| text.to_owned()))
    }

    fn number(&self, key: &str, max: usize) -> Result<Option<usize>, String> {
        let Some(value) = self.get(key) else {
            return Ok(None);
        };
        let n = value
            .as_u64()
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|f| f.fract() == 0.0 && *f >= 0.0)
                    .map(|f| f as u64)
            })
            .ok_or_else(|| format!("{key} must be a whole number of 0 or more"))?;
        let n = usize::try_from(n).unwrap_or(usize::MAX);
        if n > max {
            return Err(format!("{key} must be at most {max}"));
        }
        Ok(Some(n))
    }

    fn flag(&self, key: &str) -> Result<Option<bool>, String> {
        self.get(key)
            .map(|v| v.as_bool().ok_or_else(|| format!("{key} must be true or false")))
            .transpose()
    }

    /// `offset` (default 0) and `limit` (default `default`, 1 to `max`).
    fn page(&self, default: usize, max: usize) -> Result<(usize, usize), String> {
        let offset = self.number("offset", usize::MAX)?.unwrap_or(0);
        let limit = self.number("limit", max)?.unwrap_or(default);
        if limit == 0 {
            return Err("limit must be at least 1".into());
        }
        Ok((offset, limit))
    }
}

// --- Definitions -----------------------------------------------------------

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// An output schema: the top-level fields every result has.
fn output(properties: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": properties, "required": required})
}

fn session_arg() -> Value {
    json!({
        "type": "string",
        "maxLength": MAX_SESSION_NAME,
        "description": "Session name, as list_sessions shows it. Default: the most recently started session.",
    })
}

fn limit_arg(default: usize, max: usize) -> Value {
    json!({
        "type": "integer", "minimum": 1, "maximum": max, "default": default,
        "description": format!("Most items to return (default {default}, at most {max}).")
    })
}

fn offset_arg() -> Value {
    json!({
        "type": "integer", "minimum": 0, "default": 0,
        "description": "Items to skip; pass next_offset from the previous page."
    })
}

/// The fields of a paged result.
fn page_output(item: Value) -> Value {
    output(
        json!({
            "total": {"type": "integer", "description": "Items matching, across all pages."},
            "offset": {"type": "integer"},
            "returned": {"type": "integer"},
            "next_offset": {"type": ["integer", "null"], "description": "Offset of the next page; null on the last page."},
            "truncated_by_size": {"type": "boolean", "description": "The page was cut short to keep the result small."},
            "items": {"type": "array", "items": item},
            "session": {"type": "string"},
            "note": {"type": "string"},
        }),
        &[
            "total",
            "offset",
            "returned",
            "next_offset",
            "truncated_by_size",
            "items",
        ],
    )
}

const PAGED: &str = "Results are paged: pass next_offset as offset to get the next page.";

/// Every tool, in the order `tools/list` shows them.
pub fn definitions() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "start_recording",
            title: "Start recording a browser tab",
            description: "Starts recording a Chrome tab with the stepcast extension: the user's clicks and \
                typing as steps, network requests, console messages and screenshots, all redacted \
                locally. Records the first tab whose URL contains `match`, or the active tab. Waits up \
                to about 15 seconds for the extension to start. Needs Chrome open with the stepcast \
                extension (set up once with `stepcast install`). It only records: drive the page with \
                your own browser tool, then call stop_recording. With `video: true` it also records a \
                video of the tab, which the report plays beside the steps; leave it off unless a video \
                helps, as it is not redacted. The result's `limits` lists what the recording will lack (on a page \
                where Chrome refuses the debugger, screenshots of a tab not showing in its window, and video): \
                pass it on to the user."
                .into(),
            input_schema: object(
                json!({
                    "match": {"type": "string", "maxLength": MAX_MATCH, "description": "Record the first tab whose URL contains this text, for example \"localhost:3000\". Default: the active tab."},
                    "redact": {"type": "boolean", "description": "Redact the recording (default true). false records it with redaction off: passwords, tokens, cookies, typed values and screenshots are saved as the page had them, and the report and get_summary say so. Only when the user asks for it, for test accounts."},
                    "video": {"type": "boolean", "description": "Also record a video of the tab (default false). Not redacted: it shows everything on screen. For a recording started by an agent it is made from Chrome's screencast frames, about 5 a second and only while the page changes, or, while the tab is not the one showing in its window, from frames captured 2 a second. On a page where Chrome refuses the debugger (a password manager's frame) there is no video; `limits` says so."},
                }),
                &[],
            ),
            output_schema: output(
                json!({
                    "recording": {"type": "boolean"},
                    "match": {"type": ["string", "null"]},
                    "video": {"type": "boolean", "description": "Whether a video was asked for; get_summary says whether one was recorded."},
                    "redact": {"type": "boolean", "description": "false: the recording has redaction off. true after asking for false means the stepcast app or extension is too old to turn it off."},
                    "sessions": {"type": "array", "items": {"type": "string"}, "description": "Names of the sessions this started."},
                    "limits": {"type": "array", "items": {"type": "string"}, "description": "What this recording will lack and why, such as screenshots or a video Chrome does not allow for this tab. Empty when nothing. Tell the user before relying on screenshots."},
                    "next": {"type": "string"},
                }),
                &["recording", "sessions"],
            ),
            read_only: false,
            destructive: false,
            idempotent: false,
        },
        ToolDef {
            name: "add_note",
            title: "Add a note to the recording",
            description: "Adds a note to the step list of the recording in progress, such as \"Submitted \
                the signup form\" or \"Expected a confirmation here\". Notes show in get_steps and the \
                report, in time order with the steps, so a reader can tell what each part was meant \
                to do."
                .into(),
            input_schema: object(
                json!({"text": {"type": "string", "description": "The note, in plain words.", "maxLength": MAX_NOTE}}),
                &["text"],
            ),
            output_schema: output(
                json!({"added": {"type": "boolean"}, "text": {"type": "string"}}),
                &["added", "text"],
            ),
            read_only: false,
            destructive: false,
            idempotent: false,
        },
        ToolDef {
            name: "stop_recording",
            title: "Stop recording and build the report",
            description: "Stops recording every recorded tab (each tab is its own session), waits for \
                the reports to be built (seconds usually, up to about 3 minutes for a very large \
                session) and returns the report paths, the sessions without a report (`failed`: \
                the session name, its folder and why; what was recorded is still there and the reading \
                tools work on it) and, per session, whether it ended normally, the number of steps, notes, \
                failed requests and console errors, and events dropped at the size limit. Fails with \
                \"nothing is being recorded\" when no tab is. Then read each session by its name with \
                get_summary, get_network and get_console. Give a `title` (what went wrong, in a line) \
                and a `description` when the report is for someone else: the report shows them at \
                its top, redacted as the recording is."
                .into(),
            input_schema: object(
                json!({
                    "title": {"type": "string", "description": "The report's title, in place of the page's: what went wrong, in a line.", "maxLength": MAX_DETAILS_TITLE},
                    "description": {"type": "string", "description": "Shown under the title as plain text: what was expected and what happened.", "maxLength": MAX_DETAILS_DESCRIPTION},
                }),
                &[],
            ),
            output_schema: output(
                json!({
                    "stopped": {"type": "boolean", "description": "False when a tab listed in `failed` is still being recorded."},
                    "warning": {"type": "string", "description": "Present when the title or description was not saved: the running host is older than this stepcast."},
                    "report": {"type": ["string", "null"], "description": "Path of the newest report built, null when none was."},
                    "reports": {"type": "array", "items": {"type": "string"}, "description": "Every report built, oldest first."},
                    "failed": {
                        "type": "array",
                        "description": "Sessions without a report: saved without one, or (after a timeout) still being recorded or built.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "session": {"type": "string", "description": "The session name, for get_summary and the other reading tools."},
                                "dir": {"type": "string", "description": "The session folder."},
                                "reason": {"type": "string", "description": "Why it has no report, and what to do."},
                            },
                            "required": ["session", "dir", "reason"],
                        },
                    },
                    "sessions": {"type": "array", "items": {"type": "object"}, "description": "Every session named in the reply: the ones with a report and the ones in `failed`."},
                    "next": {"type": "string"},
                }),
                &["stopped", "report", "reports", "failed", "sessions"],
            ),
            read_only: false,
            destructive: false,
            idempotent: false,
        },
        ToolDef {
            name: "list_sessions",
            title: "List recorded sessions",
            description: format!(
                "Lists saved sessions, newest first: name, start time, URL and title of the page, \
                 `complete` (false while it is being recorded, or if it was interrupted) and the \
                 report path if one was built. Use a name as `session` in the other tools. {PAGED} \
                 {UNTRUSTED_NOTE}"
            ),
            input_schema: object(json!({"limit": limit_arg(20, 100), "offset": offset_arg()}), &[]),
            output_schema: page_output(json!({"type": "object"})),
            read_only: true,
            destructive: false,
            idempotent: true,
        },
        ToolDef {
            name: "get_summary",
            title: "Summarise a session",
            description: format!(
                "Summarises a session: page title and URL, the title and description given at the stop (`report_title`, `description`), start time, duration, counts (steps, notes, \
                 navigations, screenshots, requests, failed requests, requests that never finished, \
                 console messages and errors), \
                 whether it is complete (false while it is being recorded, or if it was interrupted) \
                 and why it ended, how many values were redacted, events dropped at the session's \
                 size limit, what was counted but not kept (`omitted`: requests, request headers and \
                 bodies, console messages, timeline items, page changes past the listed rows, and \
                 `requests_closed_early`: requests listed as unfinished because too many were in flight \
                 at once), the report path, whether the report has a page replay (`replay`: \
                 events saved, `stopped_at_ms` when it reached its size limit, pages with gaps; \
                 null when none was recorded; it plays in the report, for people), the video \
                 (`video`: its file, how it was recorded, when it starts and how long it runs, or \
                 why a video that was asked for did not record; null without one), the stretches \
                 recorded without Chrome's debugger (`debugger_free`: from_ms, to_ms or null, and why; \
                 Chrome refuses the debugger on pages that hold another extension's frame, such as a \
                 password manager's; meanwhile requests have no bodies, console messages come from a \
                 script in the page and screenshots only of the tab on screen), frames on other \
                 origins and workers whose requests and console messages were not recorded \
                 (`not_recorded`: t_ms, target {{type, origin}} or null for all of them, reason and \
                 count; `not_recorded_omitted` counts those past the list), screenshots that were \
                 not taken and why (`screenshots_skipped`), and the first \
                 {FIRST_PROBLEMS} failed requests and console errors (get_console has their whole \
                 text). Start here. {UNTRUSTED_NOTE}"
            ),
            input_schema: object(json!({"session": session_arg()}), &[]),
            output_schema: output(
                json!({
                    "session": {"type": "string"},
                    "title": {"type": "string"},
                    "report_title": {"type": "string", "description": "The title given at the stop (the popup or stop_recording), which the report shows in place of the page's; left out without one."},
                    "description": {"type": "string", "description": "The description given at the stop; left out without one."},
                    "url": {"type": "string"},
                    "started": {"type": "string"},
                    "duration_ms": {"type": "integer"},
                    "complete": {"type": "boolean"},
                    "end_reason": {"type": ["string", "null"]},
                    "counts": {"type": "object"},
                    "omitted": {"type": "object"},
                    "redactions": {"type": ["integer", "null"]},
                    "redacted": {"type": "boolean", "description": "false: the session was recorded with redaction off, and nothing in it is masked."},
                    "redaction_notice": {"type": ["string", "null"]},
                    "dropped_events": {"type": "integer"},
                    "dropped_child_events": {"type": "integer", "description": "Events of frames on other sites and workers not saved past their share of the session."},
                    "meta_problem": {"type": ["string", "null"]},
                    "skipped_lines": {"type": "integer", "description": "Lines of events.jsonl that could not be read and are left out."},
                    "report": {"type": ["string", "null"]},
                    "replay": {"type": ["object", "null"], "properties": {
                        "events": {"type": "integer"},
                        "stopped_at_ms": {"type": ["integer", "null"], "description": "Milliseconds from the session start where the replay reached its size limit and stopped."},
                        "broken_segments": {"type": "integer", "description": "Pages some of whose changes were lost, so their replay has gaps."}
                    }},
                    "video": {"type": ["object", "null"]},
                    "debugger_free": {"type": "array"},
                    "not_recorded": {"type": "array", "description": "Frames on other sites and workers whose requests and console messages were not recorded: t_ms, target ({type, origin}, or null for all of them), reason, count."},
                    "not_recorded_omitted": {"type": "integer"},
                    "screenshots_skipped": {"type": "array"},
                    "first_failed_requests": {"type": "array"},
                    "first_console_errors": {"type": "array"},
                    "note": {"type": "string"},
                }),
                &[
                    "session",
                    "title",
                    "url",
                    "started",
                    "duration_ms",
                    "complete",
                    "counts",
                ],
            ),
            read_only: true,
            destructive: false,
            idempotent: true,
        },
        ToolDef {
            name: "get_steps",
            title: "Get the steps of a session",
            description: format!(
                "Returns what happened, in order: clicks, inputs and submits (with the element's role, \
                 accessible name, test id, id, tag and placeholder, and the value typed, already \
                 redacted), page changes that were steps of their own, notes and other page \
                 navigations. A page change no click, input or submit caused (an address typed, back \
                 or forward, a reload, a page the app opened by itself) is a step of kind `navigate`, \
                 with `url` (where it went, after any redirect while its screenshot waited) and \
                 `navigation`: open, back, forward or reload, and `source` when Chrome said how the \
                 tab got to a new page (typed, link, form, bookmark, redirect, reload or \
                 back-forward); it has no element, and `via` lists \
                 the addresses it passed on its way, when a redirect took it on. Other page changes of \
                 the tab in a row (redirects, route changes a click made) share one navigation item: \
                 `url` is the last page and, when it stands for more than one, `count` says how many \
                 and `first_url` is the first page. t_ms is the time since the session started. \
                 A step (not a note or a `navigation` item) has `step`, its number in the report, from \
                 1: what a user means by \"step 3\". It differs from `index`, the item's position in \
                 this list, from 0. Pass `step` to start the list at that step, or to get_screenshot \
                 for the screenshot taken after it. \
                 A step may carry `screenshot` (an index for get_screenshot) with `screenshot_wait` (how \
                 long it waited for the page to settle; see get_screenshot), `problems_after` (indexes \
                 of failed requests and console errors that came before the next item; see get_request \
                 and get_console) and `suggested_locator`, a Playwright locator guessed from the \
                 element (getByTestId, then getByRole with the name, then getByPlaceholder, then \
                 getByText): a suggestion to check, not a guarantee. {PAGED} {UNTRUSTED_NOTE}"
            ),
            input_schema: object(
                json!({
                    "session": session_arg(),
                    "limit": limit_arg(50, 200),
                    "offset": offset_arg(),
                    "step": {"type": "integer", "minimum": 1, "description": "Start at this step, by its number in the report (an item's `step`); instead of offset."},
                }),
                &[],
            ),
            output_schema: page_output(json!({"type": "object"})),
            read_only: true,
            destructive: false,
            idempotent: true,
        },
        ToolDef {
            name: "get_network",
            title: "List a session's network requests",
            description: format!(
                "Lists the session's network requests in the order they started: index (for \
                 get_request), method, URL, status, failure (Chrome's error, such as \
                 net::ERR_FAILED with the CORS reason), whether it failed (an error or a status of 400 \
                 or more, not counting cancelled requests), served_from (service worker, memory cache, disk cache, \
                 prefetch cache or early hints, when not the network), resource type, start time, \
                 duration and target: null for a request of the tab's own page, else the frame on \
                 another site or the worker that made it, {{type, origin}}, type being iframe, \
                 worker, service_worker or shared_worker. A very large session lists its first requests and counts the rest \
                 (requests_omitted). \
                 Filter with failed_only, url_contains (any case), resource_type (Document, XHR, \
                 Fetch, Script, Image, ...) and method. {PAGED} {UNTRUSTED_NOTE}"
            ),
            input_schema: object(
                json!({
                    "session": session_arg(),
                    "failed_only": {"type": "boolean", "default": false, "description": "Only requests that failed."},
                    "url_contains": {"type": "string", "maxLength": MAX_URL_FILTER, "description": "Only requests whose URL contains this text, in any case."},
                    "resource_type": {"type": "string", "maxLength": MAX_TYPE_FILTER, "description": "Only this resource type, such as Fetch, XHR or Document."},
                    "method": {"type": "string", "maxLength": MAX_METHOD_FILTER, "description": "Only this HTTP method, such as POST."},
                    "limit": limit_arg(50, 200),
                    "offset": offset_arg(),
                }),
                &[],
            ),
            output_schema: page_output(json!({"type": "object"})),
            read_only: true,
            destructive: false,
            idempotent: true,
        },
        ToolDef {
            name: "get_request",
            title: "Get one network request in full",
            description: format!(
                "Returns everything recorded for one request: full URL, request and response headers \
                 (secrets such as Authorization and cookies are already redacted), the request body \
                 (its first {} characters), status or failure, timing, served_from and target (the \
                 frame on another site or the worker that made it, as get_network says). Headers and \
                 body are kept for a session's first {DETAILED_REQUESTS} failed and first \
                 {DETAILED_REQUESTS} other requests; details_kept is false for the rest. To keep \
                 the result small, header values are cut at 1,000 bytes, and headers that do not \
                 fit are left out and counted in request_headers_cut and response_headers_cut; \
                 export_har has them all. Response bodies are not recorded. {UNTRUSTED_NOTE}",
                MAX_BODY_CHARS
            ),
            input_schema: object(
                json!({
                    "session": session_arg(),
                    "index": {"type": "integer", "minimum": 0, "description": "The request's index from get_network."},
                }),
                &["index"],
            ),
            output_schema: output(
                json!({
                    "session": {"type": "string"},
                    "index": {"type": "integer"},
                    "method": {"type": "string"},
                    "url": {"type": "string"},
                    "status": {"type": ["integer", "null"]},
                    "failure": {"type": ["string", "null"]},
                    "details_kept": {"type": "boolean"},
                    "request_headers": {"type": "array"},
                    "request_headers_cut": {"type": "integer", "description": "Request headers left out of this result to keep it small; export_har has them."},
                    "response_headers": {"type": "array"},
                    "response_headers_cut": {"type": "integer", "description": "Response headers left out of this result to keep it small; export_har has them."},
                    "header_values_cut": {"type": "integer", "description": "Header values cut short in this result; export_har has them in full."},
                    "request_body": {"type": ["string", "null"]},
                    "note": {"type": "string"},
                }),
                &[
                    "session",
                    "index",
                    "method",
                    "url",
                    "details_kept",
                    "request_headers",
                    "response_headers",
                ],
            ),
            read_only: true,
            destructive: false,
            idempotent: true,
        },
        ToolDef {
            name: "get_console",
            title: "Get a session's console messages",
            description: format!(
                "Lists console messages in time order: index, time, level (debug, log, info, warning, \
                 error), source (page for console.* calls, exception for uncaught errors, browser, or \
                 network for failed loads already listed by get_network), text and target: null for \
                 the tab's own page, else the frame on another site or the worker that logged it, \
                 {{type, origin}}, type being iframe, worker, service_worker or shared_worker. `level` keeps that \
                 level and the more severe ones: \"error\" gives only errors. {PAGED} {UNTRUSTED_NOTE}"
            ),
            input_schema: object(
                json!({
                    "session": session_arg(),
                    "level": {"type": "string", "enum": view::LEVELS, "description": "Lowest level to include. Default: all."},
                    "limit": limit_arg(50, 200),
                    "offset": offset_arg(),
                }),
                &[],
            ),
            output_schema: page_output(json!({"type": "object"})),
            read_only: true,
            destructive: false,
            idempotent: true,
        },
        ToolDef {
            name: "export_har",
            title: "Export a session's requests as HAR",
            description: "Writes the session's requests as a HAR 1.2 file, session.har in the session \
                folder (replacing an earlier export), and returns its path. Headers and bodies are \
                already redacted; request bodies are included where recorded, response bodies are \
                not recorded. Useful to replay requests or share them with HAR tools."
                .into(),
            input_schema: object(json!({"session": session_arg()}), &[]),
            output_schema: output(
                json!({
                    "session": {"type": "string"},
                    "path": {"type": "string"},
                    "entries": {"type": "integer"},
                    "note": {"type": "string"},
                }),
                &["session", "path", "entries"],
            ),
            read_only: false,
            destructive: true,
            idempotent: true,
        },
        ToolDef {
            name: "get_screenshot",
            title: "Get a screenshot from a session",
            description: format!(
                "Returns one screenshot of the recorded tab as an image (WebP; JPEG in older sessions), \
                 with its label and time. Choose it by `index` (the screenshot's own number, 0 is the \
                 first, as an item's `screenshot` in get_steps), or by `step` (a step's number in the \
                 report, from 1, as an item's `step` in get_steps, for the screenshot taken after it); \
                 with neither, the last screenshot. `unchanged` means the page looked the same as in the screenshot before, \
                 and that screenshot's image is returned. A step's screenshot is taken once the page \
                 has settled after the step; its `wait` says how long it waited (`waited_ms`) and how \
                 the wait ended: `settled` (no request in flight and no DOM change or animation), \
                 `timeout` (the page was still busy, with what kept it busy in `busy`: navigation, \
                 network, dom, animation) or `next-step` (the next step came first, so it shows the \
                 page as this step left it then). Images over {} KiB are refused; open the report \
                 for those. {UNTRUSTED_NOTE}",
                MAX_SCREENSHOT_BYTES / 1024
            ),
            input_schema: object(
                json!({
                    "session": session_arg(),
                    "index": {"type": "integer", "minimum": 0, "description": "Screenshot number, from 0."},
                    "step": {"type": "integer", "minimum": 1, "description": "A step's number in the report (`step` in get_steps, not `index`): the screenshot taken after that step."},
                }),
                &[],
            ),
            output_schema: output(
                json!({
                    "session": {"type": "string"},
                    "index": {"type": "integer"},
                    "screenshots": {"type": "integer"},
                    "t_ms": {"type": "integer"},
                    "label": {"type": "string"},
                    "bytes": {"type": "integer"},
                    "unchanged": {"type": "boolean"},
                    "wait": {
                        "type": "object",
                        "properties": {
                            "step_t_ms": {"type": "integer"},
                            "waited_ms": {"type": "integer"},
                            "outcome": {"type": "string", "enum": ["settled", "timeout", "next-step"]},
                            "busy": {"type": "array", "items": {"type": "string", "enum": ["navigation", "network", "dom", "animation"]}},
                        },
                        "required": ["step_t_ms", "waited_ms", "outcome"],
                    },
                    "note": {"type": "string"},
                }),
                &[
                    "session",
                    "index",
                    "screenshots",
                    "t_ms",
                    "label",
                    "bytes",
                    "unchanged",
                ],
            ),
            read_only: true,
            destructive: false,
            idempotent: true,
        },
        ToolDef {
            name: "get_dom_at",
            title: "Get the page's DOM at a moment",
            description: format!(
                "Returns the recorded page's DOM as HTML at a moment of the session, rebuilt from its \
                 page replay: the last full snapshot of the page before that moment, with the changes \
                 made up to it. Choose the moment by `step` (a step's number in the report, as `step` \
                 in get_steps: the page when the screenshot after it was taken, or at the step when \
                 none was) or by `t_ms` (milliseconds since the session started, as t_ms elsewhere); \
                 with neither, the page as the replay ends. Text the replay masks, and typed values, \
                 show as stars. Stylesheet text is left out unless `styles` is true. Scripts were \
                 never recorded. The HTML comes in pages of about {} KB: pass next_offset as \
                 `offset` for the next one. A session recorded before replays existed, or of a page \
                 that could not be scripted, has none. {UNTRUSTED_NOTE}",
                DOM_PAGE_BYTES / 2000
            ),
            input_schema: object(
                json!({
                    "session": session_arg(),
                    "step": {"type": "integer", "minimum": 1, "description": "A step's number in the report (`step` in get_steps): the page when its screenshot was taken."},
                    "t_ms": {"type": "integer", "minimum": 0, "description": "Milliseconds since the session started."},
                    "styles": {"type": "boolean", "default": false, "description": "Keep the text of stylesheets."},
                    "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Byte offset in the HTML; pass next_offset from the previous page."},
                }),
                &[],
            ),
            output_schema: output(
                json!({
                    "session": {"type": "string"},
                    "t_ms": {"type": "integer", "description": "Time of the last change applied, since the session started."},
                    "snapshot_t_ms": {"type": "integer", "description": "Time of the full snapshot the page was rebuilt from."},
                    "changes_applied": {"type": "integer"},
                    "url": {"type": ["string", "null"]},
                    "html": {"type": "string"},
                    "offset": {"type": "integer"},
                    "total_bytes": {"type": "integer"},
                    "next_offset": {"type": ["integer", "null"]},
                    "replay_stopped_at_ms": {"type": "integer", "description": "The replay reached its size limit here, before the moment asked for: later changes are not in it."},
                    "redaction_notice": {"type": "string"},
                    "note": {"type": "string"},
                }),
                &["session", "t_ms", "snapshot_t_ms", "changes_applied", "html", "offset", "total_bytes", "next_offset"],
            ),
            read_only: true,
            destructive: false,
            idempotent: true,
        },
    ]
}

#[cfg(test)]
mod host_error_tests {
    use super::*;

    #[test]
    fn host_errors_tell_an_agent_to_call_stop_recording() {
        let late = host_error(anyhow::anyhow!(
            "the extension did not start recording in time; if it starts late it may keep \
             recording: run `stepcast stop`"
        ));
        assert!(
            late.ends_with("call stop_recording (it ends every recording)"),
            "{late}"
        );
        assert!(!late.contains("stepcast stop"), "{late}");
        let tab = for_agents("session s1 is still recording: run `stepcast stop` again, or close the tab");
        assert!(
            tab.contains("call stop_recording (it ends every recording) again"),
            "{tab}"
        );
        let other = host_error(anyhow::anyhow!("no tab matches"));
        assert_eq!(other, "no tab matches");
    }
}
