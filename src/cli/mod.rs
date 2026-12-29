//! Command-line interface. `start`, `mark` and `stop` talk to the native host
//! the browser is running, over its control socket; the other commands work on
//! the files in the stepcast folder and the browsers' manifest folders.

mod install;
pub(crate) mod record;
pub(crate) mod sessions;

use crate::host::control;
use crate::paths::Paths;
use crate::report;
use anyhow::{Context, Result, anyhow, bail};
use clap::builder::NonEmptyStringValueParser;
use clap::{Parser, Subcommand};
use sessions::Session;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How long `open` watches the desktop's opener for a failure before leaving
/// it running. macOS's `open` always exits, so the wait is long there: an
/// opener slow to fail on a busy machine is still heard. With no desktop
/// helper `xdg-open` runs the browser itself and stays as long as it does,
/// so elsewhere one still running after a moment has succeeded.
const OPENER_GRACE: Duration = Duration::from_secs(if cfg!(target_os = "macos") { 8 } else { 2 });

/// Most of the opener's first line of errors that is passed on, in bytes.
const MAX_OPENER_ERROR: u64 = 500;

#[derive(Parser)]
#[command(
    name = "stepcast",
    version,
    about = "Record a browser session as a local, redacted, step-by-step report",
    after_help = "Run `stepcast install` once, load the extension, then record from the \
                  extension's popup or with `stepcast start` and `stepcast stop`.\n\n\
                  Recording and session commands print only their results (report paths, \
                  session names) to stdout; messages and errors go \
                  to stderr, and a failed command exits non-zero (1, or 2 for a usage error)."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Register the native messaging host with Chrome, Chromium, Edge and Brave.
    Install {
        /// Register only with a browser started with `--user-data-dir DIR`
        /// (Playwright MCP, Puppeteer, a custom profile), which looks for
        /// native hosts in DIR/NativeMessagingHosts. DIR must exist.
        #[arg(long, value_name = "DIR")]
        user_data_dir: Option<PathBuf>,
    },
    /// Remove the native messaging host registration from every browser.
    Uninstall {
        /// Remove only the registration that `stepcast install --user-data-dir DIR` wrote.
        #[arg(long, value_name = "DIR")]
        user_data_dir: Option<PathBuf>,
    },
    /// Start recording a tab and wait until the extension has begun.
    ///
    /// Needs the browser open with the stepcast extension.
    Start {
        /// Record the first tab whose URL contains this text (default: the active tab).
        #[arg(long = "match", value_name = "TEXT", value_parser = NonEmptyStringValueParser::new())]
        url_match: Option<String>,
        /// Record a video of the tab too. The video is not redacted: it shows
        /// everything on screen. Off by default for recordings started here.
        #[arg(long)]
        video: bool,
        /// Record with redaction off: passwords, tokens, cookies, typed
        /// values and screenshots are saved as the page had them, and the
        /// report says so. For test accounts, when whoever reads the report
        /// may see everything.
        #[arg(long)]
        no_redact: bool,
        /// Also record the tabs the recorded tab opens (popups such as a
        /// sign-in or a payment, links opened in a new tab) in the same
        /// recording, each as a tab of its own.
        #[arg(long)]
        follow_tabs: bool,
    },
    /// Add a note to the step list of the current recording.
    Mark {
        /// The note, for example "Submitted the signup form".
        #[arg(
            required = true,
            value_name = "TEXT",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        words: Vec<String>,
    },
    /// Stop recording every recorded tab and print the report paths.
    ///
    /// One path per line, one per recorded tab, with the newest report last.
    /// It waits for the reports to be built, which can take up to about 150 s
    /// for a long recording. A session without a report (it could not be
    /// built, the browser closed first, or the session could not be saved) is
    /// named on stderr instead, one line each with its folder and the
    /// `stepcast report` command that builds it, and the exit status is 1.
    /// So is a tab that did not finish in time, when others did.
    ///
    /// With nothing recorded, it still waits 3 s before it says so: the
    /// extension may be starting a tab, which it then stops too.
    Stop {
        /// A title for the report, in place of the page's: what went wrong,
        /// in a line. Redacted as the recording is.
        #[arg(long, value_name = "TEXT")]
        title: Option<String>,
        /// A description for the report, shown under its title as plain
        /// text. Redacted as the recording is.
        #[arg(long, value_name = "TEXT")]
        description: Option<String>,
    },
    /// Open a report in the default app for .html files, and print its path.
    Open {
        /// Session name, as shown by `stepcast list`; the latest report when left out.
        session: Option<String>,
        /// Only print the report's path; do not open it.
        #[arg(long)]
        print: bool,
    },
    /// List saved sessions, oldest first.
    List {
        /// Print a JSON array of {"name", "report", "complete"} objects:
        /// "report" is the report's path, or null when it has not been built
        /// (`stepcast report NAME` builds it); "complete" is false while the
        /// session is being recorded, or when its host was killed or crashed
        /// before saving it (`stepcast report --force NAME` builds it; the
        /// report is then listed, and "complete" stays false). A session cut
        /// short by the browser closing is complete, with no report.
        #[arg(long)]
        json: bool,
    },
    /// Run an MCP server on stdin and stdout, for coding agents.
    ///
    /// Claude Code, Cursor, Codex and other MCP clients start it themselves,
    /// for example with `claude mcp add stepcast -- stepcast mcp`. Its tools
    /// start, mark and stop recordings and read saved sessions: steps,
    /// network requests, console messages, screenshots and a HAR export.
    Mcp,
    /// Build or rebuild a session's report: one the browser closed before it
    /// was built, or after upgrading stepcast.
    Report {
        /// Session name, as shown by `stepcast list`.
        session: String,
        /// Build a report for a session that has not ended (its host was
        /// killed or crashed mid-recording). Do not use it on a session still
        /// being recorded.
        #[arg(long)]
        force: bool,
        /// Put the session's video inside the report, whatever its size, so
        /// the report is one file. By default a video over 32 MiB plays from
        /// video.webm beside the report instead.
        #[arg(long, conflicts_with = "no_video")]
        embed_video: bool,
        /// Write a copy of the report without the session's video, for
        /// sharing (the video is not redacted): report-no-video.html, beside
        /// report.html, which keeps its video. A session with no report.html
        /// yet gets that too.
        #[arg(long)]
        no_video: bool,
        /// Development: build again whenever a file in $STEPCAST_TEMPLATES
        /// changes, until interrupted.
        #[arg(long, hide = true)]
        watch: bool,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Install { user_data_dir } => install(user_data_dir.as_deref()),
        Command::Uninstall { user_data_dir } => uninstall(user_data_dir.as_deref()),
        Command::Start {
            url_match,
            video,
            no_redact,
            follow_tabs,
        } => {
            let started = to_host(|socket| record::start(socket, url_match, video, !no_redact, follow_tabs))?;
            eprintln!("Recording started. Run `stepcast stop` to finish and build the report.");
            if !started.redacted {
                eprintln!("Redaction is off: secrets are not hidden in this recording.");
            } else if no_redact {
                eprintln!(
                    "Redaction is on: the stepcast app or extension is older than --no-redact. Run `stepcast install` and reload the extension to record with it off."
                );
            }
            let limits = started.limits;
            // What Chrome will not let the recording capture, said before
            // the work begins rather than found in the report afterwards.
            // Printable characters only, whatever the host sent.
            for limit in &limits {
                let line = printable(limit);
                eprintln!("Limited: {line}");
            }
            Ok(())
        }
        Command::Mark { words } => to_host(|socket| record::mark(socket, &words)),
        Command::Stop { title, description } => {
            // One report path per line on stdout, newest last; sessions saved
            // without a report go to stderr and make the exit status 1.
            let stopped = to_host(|socket| {
                record::stop(
                    socket,
                    title.as_deref().unwrap_or_default(),
                    description.as_deref().unwrap_or_default(),
                )
            })?;
            for path in &stopped.reports {
                println!("{path}");
            }
            if stopped.details_dropped {
                eprintln!("stepcast: {}", record::DETAILS_DROPPED);
            }
            if stopped.failed.is_empty() {
                Ok(())
            } else {
                // `main` prefixes the first line; this prefixes the others.
                bail!("{}", stopped.failure_lines().join("\nstepcast: "))
            }
        }
        Command::Open { session, print } => open(&Paths::from_env()?, session.as_deref(), print),
        Command::List { json } => list(&Paths::from_env()?, json),
        Command::Mcp => crate::mcp::run(Paths::from_env()?),
        Command::Report {
            session,
            force,
            embed_video,
            no_video,
            watch,
        } => {
            // Development: the page's scripts and styles from a checkout.
            let templates = std::env::var_os(report::TEMPLATES_VAR)
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from);
            if watch && templates.is_none() {
                bail!(
                    "--watch needs {}: the templates folder to watch",
                    report::TEMPLATES_VAR
                );
            }
            let dir = sessions::dir_to_build(&Paths::from_env()?, &session, force)?;
            if let Some(templates) = &templates {
                eprintln!("stepcast: reading templates from {}", templates.display());
            }
            // The builder's errors say what failed, not where.
            let build = |video| {
                report::build_from(&dir, video, templates.as_deref())
                    .with_context(|| format!("building the report of {}", dir.display()))
            };
            // A copy to share is beside the session's report, not instead of
            // it: `open` and `list` look for that one.
            if no_video && !dir.join(report::REPORT_FILE).is_file() {
                let full = build(report::VideoMode::Auto)?;
                eprintln!("Built {} too: the session had no report yet.", full.display());
            }
            let again = || -> Result<()> {
                let report = build(video_mode(embed_video, no_video))?;
                println!("{}", report.display());
                Ok(())
            };
            match &templates {
                Some(templates) if watch => watch_templates(templates, again),
                _ => again(),
            }
        }
    }
}

/// Runs `build`, then again each time a template file's time or size
/// changes, looking once a second. A build that fails (a file caught half
/// saved) says so and waits for the next change.
fn watch_templates(templates: &Path, build: impl Fn() -> Result<()>) -> Result<()> {
    let stamps = || {
        report::TEMPLATE_FILES.map(|file| {
            let meta = std::fs::metadata(templates.join(file)).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        })
    };
    eprintln!(
        "Watching {} (Ctrl-C to stop). report.html's markup is compiled in: rebuild for that.",
        templates.display()
    );
    let mut built = None;
    loop {
        // Read before the build, so a change made during it is seen next.
        let now = stamps();
        if built != Some(now) {
            built = Some(now);
            if let Err(err) = build() {
                eprintln!("stepcast: {err:#}");
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// What `stepcast report` does with the video, from its flags (which clap
/// keeps from both being set).
fn video_mode(embed_video: bool, no_video: bool) -> report::VideoMode {
    match (embed_video, no_video) {
        (true, _) => report::VideoMode::Embed,
        (_, true) => report::VideoMode::Omit,
        _ => report::VideoMode::Auto,
    }
}

/// Runs `request` against the host's control socket. When no host is
/// listening there and `STEPCAST_HOME` is set, says that the host may not
/// see it. A reply from the host gets no hint, even if the host has removed
/// its socket since (it does on its way out).
fn to_host<T>(request: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let paths = Paths::from_env()?;
    request(&paths.control_socket()).map_err(|err| {
        let custom_home = std::env::var_os("STEPCAST_HOME").is_some_and(|home| !home.is_empty());
        if custom_home && is_not_running(&err) {
            anyhow!("{err:#}\n{}", stepcast_home_hint(paths.root()))
        } else {
            err
        }
    })
}

/// Whether `err` says no host listens on the socket.
fn is_not_running(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.to_string() == control::NOT_RUNNING)
}

fn stepcast_home_hint(root: &Path) -> String {
    format!(
        "note: STEPCAST_HOME is set, so this looked for the host in {root}. The host the browser \
         starts sees STEPCAST_HOME only if the browser itself was started with it (on macOS, \
         `launchctl setenv STEPCAST_HOME {root}` and then restart the browser); otherwise it uses \
         ~/.stepcast.",
        root = root.display()
    )
}

fn open(paths: &Paths, session: Option<&str>, print_only: bool) -> Result<()> {
    let report = match session {
        Some(name) => sessions::report(paths, name)?,
        None => sessions::latest_report(paths)?,
    };
    if !print_only {
        open_in_browser(&report)?;
    }
    println!("{}", report.display());
    Ok(())
}

fn list(paths: &Paths, json: bool) -> Result<()> {
    let sessions = sessions::list(paths)?;
    if sessions.is_empty() && !json {
        eprintln!("No sessions yet.");
    }
    write_list(&mut io::stdout().lock(), &sessions, json)
}

/// One session name per line, marked when it has not ended or has no
/// report, or a JSON array.
fn write_list(out: &mut impl Write, sessions: &[Session], json: bool) -> Result<()> {
    if json {
        serde_json::to_writer_pretty(&mut *out, sessions)?;
        writeln!(out)?;
        return Ok(());
    }
    for session in sessions {
        let name = &session.name;
        if !session.complete && session.report.is_some() {
            // Only `report --force` builds one for a session that never ended.
            writeln!(out, "{name}  (interrupted, report built)")?;
        } else if !session.complete {
            writeln!(out, "{name}  (recording or interrupted)")?;
        } else if session.report.is_none() {
            writeln!(out, "{name}  (no report: run `stepcast report {name}`)")?;
        } else {
            writeln!(out, "{name}")?;
        }
    }
    Ok(())
}

fn install(user_data_dir: Option<&Path>) -> Result<()> {
    let current_exe = std::env::current_exe().context("finding the stepcast executable")?;
    // Needed only for a relative argv[0] or PATH entry: in a deleted folder
    // those lead nowhere, and the executable's own path is registered.
    let cwd = std::env::current_dir().unwrap_or_default();
    let argv0 = std::env::args_os().next();
    let path_var = std::env::var_os("PATH");
    let executable = install::host_path(&install::Invocation {
        argv0: argv0.as_deref(),
        current_exe: &current_exe,
        cwd: &cwd,
        path_var: path_var.as_deref(),
    })?;
    let user_data_dir = user_data_dir.map(absolute).transpose()?;
    match &user_data_dir {
        Some(dir) => {
            let manifest = install::install_in(dir, &executable)?;
            println!("Registered: {}", manifest.display());
            if !install::looks_like_user_data_dir(dir) {
                eprintln!(
                    "warning: {} has no \"Local State\" file, so it may not be the folder the browser \
                     is started with --user-data-dir (it writes that file there when it starts). If it \
                     is a profile folder inside it, such as .../Default, register its parent folder.",
                    dir.display()
                );
            }
        }
        None => {
            for registration in install::install(&browsers_root()?, &executable)? {
                println!(
                    "Registered with {}: {}",
                    registration.browser.name,
                    registration.manifest.display()
                );
            }
        }
    }
    println!("The browser will start {}", executable.display());
    if install::is_build_output(&executable.canonicalize().unwrap_or_else(|_| executable.clone())) {
        let flag = user_data_dir.as_ref().map_or_else(String::new, |dir| {
            format!(" --user-data-dir \"{}\"", dir.display())
        });
        eprintln!(
            "warning: this binary is in a Cargo build folder, which `cargo clean` or the next build replaces. \
             Run `cargo install --path .` and then `stepcast install{flag}` from the installed binary."
        );
    }
    println!(
        "Next: open chrome://extensions, turn on Developer mode, click \"Load unpacked\" and pick \
         the extension/ folder of stepcast. If it was already loaded, reload it."
    );
    Ok(())
}

fn uninstall(user_data_dir: Option<&Path>) -> Result<()> {
    if let Some(dir) = user_data_dir {
        let dir = absolute(dir)?;
        match install::uninstall_from(&dir)? {
            Some(manifest) => println!("Removed: {}", manifest.display()),
            None => println!("stepcast was not registered in {}.", dir.display()),
        }
        return Ok(());
    }
    let removed = install::uninstall(&browsers_root()?)?;
    if removed.is_empty() {
        println!("stepcast was not registered with any browser.");
    }
    for registration in &removed {
        println!(
            "Removed from {}: {}",
            registration.browser.name,
            registration.manifest.display()
        );
    }
    Ok(())
}

fn absolute(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path).with_context(|| format!("making {} absolute", path.display()))
}

fn browsers_root() -> Result<PathBuf> {
    install::browsers_root(std::env::var_os("HOME"), std::env::var_os("XDG_CONFIG_HOME"))
}

/// Opens `file` with the desktop's default handler.
fn open_in_browser(file: &Path) -> Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut command = Process::new(opener);
    // Its stdout goes nowhere: ours carries only the report's path.
    command.arg(file).stdin(Stdio::null()).stdout(Stdio::null());
    // Nor may it hold a piped stderr of ours, when left running: whoever
    // reads ours would see no end of it until the browser closed. It writes
    // to a pipe of its own instead, read here for as long as we watch it, so
    // that what it says can be passed on if it fails (see [`OpenerErrors`]).
    // With no terminal to run a text browser in, it also gets its own process
    // group, so that a Ctrl-C meant for us does not close the browser with it.
    let mut errors = None;
    if !io::stderr().is_terminal() {
        command.process_group(0);
        // Without a pipe for them, the errors are only lost.
        match io::pipe() {
            Ok((reader, writer)) => {
                command.stderr(writer);
                errors = Some(reader);
            }
            Err(_) => {
                command.stderr(Stdio::null());
            }
        }
    }
    let spawned = command.spawn();
    // Our copy of the pipe's writing end went with `command`: dropped, so
    // that the pipe ends once the opener and whatever it started close it.
    drop(command);
    let errors = errors.map(OpenerErrors::read);
    let status = spawned
        .and_then(|mut child| exit_within(&mut child, OPENER_GRACE))
        .with_context(|| format!("running {opener} to open {}", file.display()))?;
    let failed = status.filter(|status| !status.success());
    let said = errors.and_then(|errors| errors.finish(failed.is_some()));
    if let Some(status) = failed {
        let said = said.map_or_else(String::new, |line| format!(": {line}"));
        bail!("{opener} could not open {} ({status}){said}", file.display());
    }
    Ok(())
}

/// How long a failed opener's last words are waited for in its pipe.
const OPENER_LAST_WORDS: Duration = Duration::from_millis(500);

/// The opener's stderr, read in a thread of its own as it runs: the first
/// [`MAX_OPENER_ERROR`] bytes are kept, the rest read and dropped, so a
/// chatty browser is never held up on a full pipe nor kept in memory.
struct OpenerErrors {
    said: Arc<Mutex<Vec<u8>>>,
    /// Says when the pipe has ended: everyone writing to it closed it.
    ended: Receiver<()>,
    /// Another descriptor for the pipe, to hand on to a drain (see [`Self::finish`]).
    pipe: Option<io::PipeReader>,
}

impl OpenerErrors {
    fn read(pipe: io::PipeReader) -> Self {
        let said = Arc::new(Mutex::new(Vec::new()));
        let (end, ended) = mpsc::channel();
        let spare = pipe.try_clone().ok();
        let kept = said.clone();
        thread::spawn(move || {
            let mut pipe = pipe;
            let mut chunk = [0; 4096];
            while let Ok(read @ 1..) = pipe.read(&mut chunk) {
                let mut said = kept.lock().unwrap_or_else(PoisonError::into_inner);
                let room = (MAX_OPENER_ERROR as usize).saturating_sub(said.len());
                said.extend_from_slice(&chunk[..read.min(room)]);
            }
            let _ = end.send(());
        });
        Self {
            said,
            ended,
            pipe: spare,
        }
    }

    /// The first line the opener wrote that says anything; waited for a
    /// moment when it `failed`. A pipe something still writes to (a browser
    /// the opener runs, or started) is handed to `cat`, which reads it to its
    /// end once we have exited: with no reader at all, the browser's next
    /// write would end it with SIGPIPE, and a file to write to instead would
    /// grow for as long as the browser runs.
    fn finish(self, failed: bool) -> Option<String> {
        let open = match self
            .ended
            .recv_timeout(if failed { OPENER_LAST_WORDS } else { Duration::ZERO })
        {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => false,
            Err(RecvTimeoutError::Timeout) => true,
        };
        if open && let Some(pipe) = self.pipe {
            let mut drain = Process::new("cat");
            drain
                .stdin(pipe)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            // Not waited for: it ends with the browser, after we have.
            let _ = drain.spawn();
        }
        let said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        first_line(&said)
    }
}

/// The first line of `said` that says anything, printable.
fn first_line(said: &[u8]) -> Option<String> {
    let said = String::from_utf8_lossy(said);
    let line = said.lines().map(str::trim).find(|line| !line.is_empty())?;
    // It goes to a log or an agent: no escape sequences.
    Some(printable(line))
}

/// `text` without terminal escape sequences (colours, titles, cursor moves)
/// or other control characters: whole sequences go, not only their escape
/// character, which would leave `[31m` behind.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters and intermediates, up to a final byte.
                Some('[') => skip_csi(&mut chars),
                // OSC, DCS, SOS, PM, APC: a string up to BEL or ST (ESC \\).
                Some(']' | 'P' | 'X' | '^' | '_') => skip_string(&mut chars),
                // Intermediates, then a final byte: `ESC ( B` picks a character set.
                Some('\u{20}'..='\u{2f}') => skip_escape(&mut chars),
                // A two-character sequence; or a lone ESC at the end.
                _ => {}
            },
            '\u{9b}' => skip_csi(&mut chars),
            '\u{9d}' | '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for c in chars.by_ref() {
        if ('\u{40}'..='\u{7e}').contains(&c) {
            return;
        }
        // Not a parameter or intermediate byte: the sequence is broken.
        if !('\u{20}'..='\u{3f}').contains(&c) {
            return;
        }
    }
}

/// The rest of an escape sequence with intermediate bytes: more of them,
/// then one final byte.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.next_if(|c| ('\u{20}'..='\u{2f}').contains(c)).is_some() {}
    chars.next_if(|c| ('\u{30}'..='\u{7e}').contains(c));
}

fn skip_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{7}' | '\u{9c}' => return,
            '\u{1b}' if chars.peek() == Some(&'\\') => {
                chars.next();
                return;
            }
            _ => {}
        }
    }
}

/// The exit status of `child`, or `None` when it is still running after `grace`.
fn exit_within(child: &mut std::process::Child, grace: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait()? {
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            status => return Ok(status),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn printable_drops_whole_escape_sequences() {
        assert_eq!(printable("\u{1b}[31mno handler\u{1b}[0m"), "no handler");
        assert_eq!(printable("\u{1b}]0;title\u{7}after"), "after");
        assert_eq!(printable("\u{1b}]8;;https://x.test\u{1b}\\link"), "link");
        assert_eq!(printable("a\u{1b}=b\u{9b}2Kc\td"), "abcd");
        assert_eq!(printable("ends in \u{1b}"), "ends in ");
        assert_eq!(printable("caf\u{e9} \u{1b}[1;"), "caf\u{e9} ");
        assert_eq!(printable("\u{1b}(Bplain\u{1b}(0x\u{1b}%Gy"), "plainxy");
        assert_eq!(printable("\u{1b} \u{1b}("), "");
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn mark_takes_the_rest_of_the_line() {
        let cli = Cli::try_parse_from(["stepcast", "mark", "Submitted", "the", "form"]).unwrap();
        assert!(matches!(cli.command, Command::Mark { words } if words.join(" ") == "Submitted the form"));
    }

    #[test]
    fn start_takes_an_optional_match() {
        let cli = Cli::try_parse_from(["stepcast", "start", "--match", "localhost:3000"]).unwrap();
        assert!(
            matches!(cli.command, Command::Start { url_match: Some(m), video: false, no_redact: false, follow_tabs: false } if m == "localhost:3000")
        );
        let cli = Cli::try_parse_from(["stepcast", "start"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Start {
                url_match: None,
                video: false,
                no_redact: false,
                follow_tabs: false
            }
        ));
    }

    #[test]
    fn start_turns_redaction_off_only_when_asked() {
        let cli = Cli::try_parse_from(["stepcast", "start", "--no-redact"]).unwrap();
        assert!(matches!(cli.command, Command::Start { no_redact: true, .. }));
    }

    #[test]
    fn start_follows_new_tabs_only_when_asked() {
        let cli = Cli::try_parse_from(["stepcast", "start", "--follow-tabs"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Start {
                follow_tabs: true,
                ..
            }
        ));
    }

    #[test]
    fn start_records_video_only_when_asked() {
        let cli = Cli::try_parse_from(["stepcast", "start", "--video"]).unwrap();
        assert!(matches!(cli.command, Command::Start { video: true, .. }));
    }

    #[test]
    fn report_embeds_or_leaves_out_the_video() {
        let mode = |args: &[&str]| match Cli::try_parse_from(args).map(|cli| cli.command) {
            Ok(Command::Report {
                embed_video,
                no_video,
                ..
            }) => Ok(video_mode(embed_video, no_video)),
            Ok(_) => panic!("not a report command"),
            Err(err) => Err(err.kind()),
        };
        assert_eq!(mode(&["stepcast", "report", "s"]), Ok(report::VideoMode::Auto));
        assert_eq!(
            mode(&["stepcast", "report", "--embed-video", "s"]),
            Ok(report::VideoMode::Embed)
        );
        assert_eq!(
            mode(&["stepcast", "report", "--no-video", "s"]),
            Ok(report::VideoMode::Omit)
        );
        assert_eq!(
            mode(&["stepcast", "report", "--embed-video", "--no-video", "s"]),
            Err(clap::error::ErrorKind::ArgumentConflict)
        );
    }

    #[test]
    fn mcp_takes_no_arguments() {
        let cli = Cli::try_parse_from(["stepcast", "mcp"]).unwrap();
        assert!(matches!(cli.command, Command::Mcp));
        assert!(Cli::try_parse_from(["stepcast", "mcp", "--stdio"]).is_err());
    }

    #[test]
    fn mark_accepts_words_that_start_with_a_hyphen() {
        let cli = Cli::try_parse_from(["stepcast", "mark", "-5", "items", "--in", "cart"]).unwrap();
        assert!(matches!(cli.command, Command::Mark { words } if words.join(" ") == "-5 items --in cart"));
        let err = Cli::try_parse_from(["stepcast", "mark", "--help"])
            .map(drop)
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn start_refuses_an_empty_match() {
        let err = Cli::try_parse_from(["stepcast", "start", "--match", ""])
            .map(drop)
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn install_and_uninstall_take_a_user_data_dir() {
        let cli = Cli::try_parse_from(["stepcast", "install", "--user-data-dir", "/p"]).unwrap();
        assert!(matches!(cli.command, Command::Install { user_data_dir: Some(d) } if d == Path::new("/p")));
        let cli = Cli::try_parse_from(["stepcast", "uninstall", "--user-data-dir", "/p"]).unwrap();
        assert!(matches!(cli.command, Command::Uninstall { user_data_dir: Some(d) } if d == Path::new("/p")));
        let cli = Cli::try_parse_from(["stepcast", "install"]).unwrap();
        assert!(matches!(cli.command, Command::Install { user_data_dir: None }));
    }

    #[test]
    fn report_takes_force() {
        let cli = Cli::try_parse_from(["stepcast", "report", "--force", "s1"]).unwrap();
        assert!(matches!(cli.command, Command::Report { session, force: true, .. } if session == "s1"));
        let cli = Cli::try_parse_from(["stepcast", "report", "s1"]).unwrap();
        assert!(matches!(cli.command, Command::Report { force: false, .. }));
    }

    #[test]
    fn open_takes_print() {
        let cli = Cli::try_parse_from(["stepcast", "open", "--print"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Open {
                session: None,
                print: true
            }
        ));
        let cli = Cli::try_parse_from(["stepcast", "open", "s1"]).unwrap();
        assert!(matches!(cli.command, Command::Open { session: Some(s), print: false } if s == "s1"));
    }

    #[test]
    fn stop_takes_an_optional_title_and_description() {
        let cli = Cli::try_parse_from(["stepcast", "stop"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Stop {
                title: None,
                description: None
            }
        ));
        let cli = Cli::try_parse_from([
            "stepcast",
            "stop",
            "--title",
            "Board is empty",
            "--description",
            "No runs.\nNone at all.",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Stop { title: Some(t), description: Some(d) }
                if t == "Board is empty" && d == "No runs.\nNone at all."
        ));
    }

    #[test]
    fn only_a_missing_host_counts_as_not_running() {
        let missing = control::request(
            Path::new("/nonexistent/host.sock"),
            &crate::protocol::ControlRequest::stop(),
        )
        .unwrap_err();
        assert!(is_not_running(&missing), "{missing:#}");
        assert!(is_not_running(&missing.context("stopping")));
        assert!(!is_not_running(&anyhow!("the extension disconnected: gone")));
    }

    #[test]
    fn the_stepcast_home_hint_names_the_folder() {
        let hint = stepcast_home_hint(Path::new("/data/stepcast"));
        assert!(
            hint.contains("launchctl setenv STEPCAST_HOME /data/stepcast"),
            "{hint}"
        );
    }

    fn sessions() -> Vec<Session> {
        vec![
            Session {
                name: "2026-12-22T08-00-00-000-t0".into(),
                report: None,
                complete: true,
            },
            Session {
                name: "2026-12-23T09-00-00-000-t1".into(),
                report: Some("/data/sessions/2026-12-23T09-00-00-000-t1/report.html".into()),
                complete: true,
            },
            Session {
                name: "2026-12-24T10-00-00-000-t2".into(),
                report: None,
                complete: false,
            },
        ]
    }

    fn listed(sessions: &[Session], json: bool) -> String {
        let mut out = Vec::new();
        write_list(&mut out, sessions, json).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn list_prints_one_name_per_line() {
        assert_eq!(
            listed(&sessions(), false),
            "2026-12-22T08-00-00-000-t0  (no report: run `stepcast report 2026-12-22T08-00-00-000-t0`)\n\
             2026-12-23T09-00-00-000-t1\n\
             2026-12-24T10-00-00-000-t2  (recording or interrupted)\n"
        );
        assert_eq!(listed(&[], false), "");
    }

    #[test]
    fn list_says_when_an_interrupted_session_has_a_report() {
        let forced = Session {
            name: "s1".into(),
            report: Some("/data/sessions/s1/report.html".into()),
            complete: false,
        };
        assert_eq!(listed(&[forced], false), "s1  (interrupted, report built)\n");
    }

    #[test]
    fn list_json_gives_names_and_report_paths() {
        let value: serde_json::Value = serde_json::from_str(&listed(&sessions(), true)).unwrap();
        assert_eq!(
            value,
            serde_json::json!([
                { "name": "2026-12-22T08-00-00-000-t0", "report": null, "complete": true },
                {
                    "name": "2026-12-23T09-00-00-000-t1",
                    "report": "/data/sessions/2026-12-23T09-00-00-000-t1/report.html",
                    "complete": true
                },
                { "name": "2026-12-24T10-00-00-000-t2", "report": null, "complete": false },
            ])
        );
        assert_eq!(listed(&[], true).trim(), "[]");
    }

    #[test]
    fn stop_help_says_it_waits_with_nothing_recorded() {
        let mut command = <Cli as clap::CommandFactory>::command();
        let help = command
            .find_subcommand_mut("stop")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(help.contains("waits 3 s"), "{help}");
    }
}
