//! Command-line interface. `start`, `mark` and `stop` talk to the native host
//! the browser is running, over its control socket; the other commands work on
//! the files in the stepcast folder and the browsers' manifest folders.

mod install;
mod record;
mod sessions;

use crate::paths::Paths;
use crate::report;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::Command as Process;

#[derive(Parser)]
#[command(
    name = "stepcast",
    version,
    about = "Record a browser session as a local, redacted, step-by-step report",
    after_help = "Run `stepcast install` once, load the extension, then record from the \
                  extension's popup or with `stepcast start` and `stepcast stop`."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Register the native messaging host with Chrome, Chromium, Edge and Brave.
    Install,
    /// Remove the native messaging host registration from every browser.
    Uninstall,
    /// Start recording a tab. Needs the browser open with the stepcast extension.
    Start {
        /// Record the first tab whose URL contains this text (default: the active tab).
        #[arg(long = "match", value_name = "TEXT")]
        url_match: Option<String>,
    },
    /// Add a note to the step list of the current recording.
    Mark {
        /// The note, for example "Submitted the signup form".
        #[arg(required = true, value_name = "TEXT")]
        words: Vec<String>,
    },
    /// Stop recording and print the path of the report.
    Stop,
    /// Open a report in the default browser.
    Open {
        /// Session name, as shown by `stepcast list`; the latest report when left out.
        session: Option<String>,
    },
    /// List saved sessions, oldest first.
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
    let socket = paths.control_socket();
    match cli.command {
        Command::Install => install(),
        Command::Uninstall => uninstall(),
        Command::Start { url_match } => {
            record::start(&socket, url_match)?;
            println!("Start sent to the browser. Run `stepcast stop` when done.");
            Ok(())
        }
        Command::Mark { words } => record::mark(&socket, &words),
        Command::Stop => {
            println!("{}", record::stop(&socket)?);
            Ok(())
        }
        Command::Open { session } => open(&paths, session.as_deref()),
        Command::List => list(&paths),
        Command::Report { session } => {
            let report = report::build(&sessions::dir(&paths, &session)?)?;
            println!("{}", report.display());
            Ok(())
        }
    }
}

fn open(paths: &Paths, session: Option<&str>) -> Result<()> {
    let report = match session {
        Some(name) => sessions::report(paths, name)?,
        None => sessions::latest_report(paths)?,
    };
    open_in_browser(&report)?;
    println!("{}", report.display());
    Ok(())
}

fn list(paths: &Paths) -> Result<()> {
    let sessions = sessions::list(paths)?;
    if sessions.is_empty() {
        println!("No sessions yet.");
    }
    for session in sessions {
        let note = if session.has_report { "" } else { "  (no report)" };
        println!("{}{note}", session.name);
    }
    Ok(())
}

fn install() -> Result<()> {
    let executable = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .context("finding the stepcast executable")?;
    let registrations = install::install(&home()?, &executable)?;
    for registration in &registrations {
        println!(
            "Registered with {}: {}",
            registration.browser.name,
            registration.manifest.display()
        );
    }
    println!("The browser will start {}", executable.display());
    if install::is_build_output(&executable) {
        eprintln!(
            "warning: this binary is in a Cargo build folder, which `cargo clean` or the next build replaces. \
             Run `cargo install --path .` and then `stepcast install` from the installed binary."
        );
    }
    println!(
        "Next: open chrome://extensions, turn on Developer mode, click \"Load unpacked\" and pick \
         the extension/ folder of stepcast. If it was already loaded, reload it."
    );
    Ok(())
}

fn uninstall() -> Result<()> {
    let removed = install::uninstall(&home()?)?;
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

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

/// Opens `file` with the desktop's default handler.
fn open_in_browser(file: &Path) -> Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let status = Process::new(opener)
        .arg(file)
        .status()
        .with_context(|| format!("running {opener} to open {}", file.display()))?;
    if !status.success() {
        bail!("{opener} could not open {} ({status})", file.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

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
        assert!(matches!(cli.command, Command::Start { url_match: Some(m) } if m == "localhost:3000"));
        let cli = Cli::try_parse_from(["stepcast", "start"]).unwrap();
        assert!(matches!(cli.command, Command::Start { url_match: None }));
    }
}
