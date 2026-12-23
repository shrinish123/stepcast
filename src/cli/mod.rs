//! Command-line interface. Recording commands talk to the running native
//! host over its control socket; the rest work on the files in `~/.stepcast`.

mod install;

use crate::host::control;
use crate::paths::Paths;
use crate::protocol::{ControlRequest, ControlResponse};
use crate::report::{self, REPORT_FILE};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

#[derive(Parser)]
#[command(
    name = "stepcast",
    version,
    about = "Record a browser session as a local, redacted, step-by-step report"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Register the native messaging host with Chrome-family browsers.
    Install,
    /// Start recording a tab.
    Start {
        /// Record the first tab whose URL contains this text (default: the active tab).
        #[arg(long = "match", value_name = "TEXT")]
        url_match: Option<String>,
    },
    /// Add a note to the step list of the current recording.
    Mark {
        /// The note, for example "Submitted the signup form".
        #[arg(required = true)]
        text: Vec<String>,
    },
    /// Stop recording and print the report path.
    Stop,
    /// Open a report in the default browser.
    Open {
        /// Session name; the latest report when left out.
        session: Option<String>,
    },
    /// List recorded sessions, oldest first.
    List,
    /// Rebuild a session's report, for example after upgrading stepcast.
    Report {
        /// Session name, as shown by `stepcast list`.
        session: String,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::from_env()?;
    match cli.command {
        Command::Install => install(),
        Command::Start { url_match } => {
            expect_ok(&paths, ControlRequest::Start { url_match })?;
            println!("Recording. Run `stepcast stop` when done.");
            Ok(())
        }
        Command::Mark { text } => expect_ok(&paths, ControlRequest::Mark { text: text.join(" ") }),
        Command::Stop => match control::request(&paths.control_socket(), &ControlRequest::Stop)? {
            ControlResponse::Report { path } => {
                println!("{path}");
                Ok(())
            }
            ControlResponse::Error { message } => bail!(message),
            ControlResponse::Ok => bail!("the host stopped without a report"),
        },
        Command::Open { session } => open(&report_path(&paths, session.as_deref())?),
        Command::List => list(&paths),
        Command::Report { session } => {
            let path = report::build(&session_dir(&paths, &session)?)?;
            println!("{}", path.display());
            Ok(())
        }
    }
}

fn install() -> Result<()> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let executable = std::env::current_exe()?.canonicalize()?;
    for file in install::install(Path::new(&home), &executable)? {
        println!("Registered {}", file.display());
    }
    println!(
        "Next: open chrome://extensions, turn on Developer mode, click \"Load unpacked\" and pick the \
         extension/ folder of stepcast. If it was already loaded, reload it."
    );
    Ok(())
}

fn expect_ok(paths: &Paths, request: ControlRequest) -> Result<()> {
    match control::request(&paths.control_socket(), &request)? {
        ControlResponse::Ok => Ok(()),
        ControlResponse::Error { message } => bail!(message),
        ControlResponse::Report { .. } => Ok(()),
    }
}

/// A session folder by name, refusing names that would leave the sessions folder.
fn session_dir(paths: &Paths, session: &str) -> Result<PathBuf> {
    let dir = paths.session(session);
    let inside = !session.is_empty() && !session.contains(['/', '\\']) && session != "." && session != "..";
    if !inside || !dir.is_dir() {
        bail!("no session named {session:?}; see `stepcast list`");
    }
    Ok(dir)
}

fn report_path(paths: &Paths, session: Option<&str>) -> Result<PathBuf> {
    match session {
        Some(session) => Ok(session_dir(paths, session)?.join(REPORT_FILE)),
        None => {
            let latest =
                fs::read_to_string(paths.latest()).context("no report yet: record a session first")?;
            Ok(PathBuf::from(latest.trim()))
        }
    }
}

fn open(report: &Path) -> Result<()> {
    if !report.is_file() {
        bail!("{} does not exist", report.display());
    }
    println!("file://{}", report.display());
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let status = Process::new(opener)
        .arg(report)
        .status()
        .with_context(|| format!("running {opener}"))?;
    if !status.success() {
        bail!("{opener} failed with {status}");
    }
    Ok(())
}

fn list(paths: &Paths) -> Result<()> {
    let Ok(entries) = fs::read_dir(paths.sessions()) else {
        println!("No sessions yet.");
        return Ok(());
    };
    let mut sessions: Vec<(String, bool)> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| {
            let has_report = entry.path().join(REPORT_FILE).is_file();
            (entry.file_name().to_string_lossy().into_owned(), has_report)
        })
        .collect();
    sessions.sort();
    for (name, has_report) in sessions {
        println!("{name}{}", if has_report { "" } else { "  (no report)" });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_names_cannot_escape_the_sessions_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        fs::create_dir_all(paths.session("s1")).unwrap();
        assert!(session_dir(&paths, "s1").is_ok());
        for bad in ["..", "../s1", "", "missing"] {
            assert!(session_dir(&paths, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
