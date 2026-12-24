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
use sessions::Session;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command as Process;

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
    Install,
    /// Remove the native messaging host registration from every browser.
    Uninstall,
    /// Start recording a tab and wait until the extension has begun.
    ///
    /// Needs the browser open with the stepcast extension.
    Start {
        /// Record the first tab whose URL contains this text (default: the active tab).
        #[arg(long = "match", value_name = "TEXT")]
        url_match: Option<String>,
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
    Stop,
    /// Open a report in the default browser.
    Open {
        /// Session name, as shown by `stepcast list`; the latest report when left out.
        session: Option<String>,
    },
    /// List saved sessions, oldest first.
    List {
        /// Print a JSON array of {"name", "report"} objects; "report" is the
        /// report's path, or null when it has not been built.
        #[arg(long)]
        json: bool,
    },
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
            eprintln!("Recording started. Run `stepcast stop` to finish and build the report.");
            Ok(())
        }
        Command::Mark { words } => record::mark(&socket, &words),
        Command::Stop => {
            // One report path per line; with several tabs the newest is last.
            for path in record::stop(&socket)? {
                println!("{path}");
            }
            Ok(())
        }
        Command::Open { session } => open(&paths, session.as_deref()),
        Command::List { json } => list(&paths, json),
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

fn list(paths: &Paths, json: bool) -> Result<()> {
    let sessions = sessions::list(paths)?;
    if sessions.is_empty() && !json {
        eprintln!("No sessions yet.");
    }
    write_list(&mut io::stdout().lock(), &sessions, json)
}

/// One session name per line, marked when it has no report, or a JSON array.
fn write_list(out: &mut impl Write, sessions: &[Session], json: bool) -> Result<()> {
    if json {
        serde_json::to_writer_pretty(&mut *out, sessions)?;
        writeln!(out)?;
        return Ok(());
    }
    for session in sessions {
        let note = if session.report.is_some() {
            ""
        } else {
            "  (no report)"
        };
        writeln!(out, "{}{note}", session.name)?;
    }
    Ok(())
}

fn install() -> Result<()> {
    let executable = std::env::current_exe().context("finding the stepcast executable")?;
    let executable = install::host_path(&executable)?;
    let registrations = install::install(&browsers_root()?, &executable)?;
    for registration in &registrations {
        println!(
            "Registered with {}: {}",
            registration.browser.name,
            registration.manifest.display()
        );
    }
    println!("The browser will start {}", executable.display());
    if install::is_build_output(&executable.canonicalize().unwrap_or_else(|_| executable.clone())) {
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

fn browsers_root() -> Result<std::path::PathBuf> {
    install::browsers_root(std::env::var_os("HOME"), std::env::var_os("XDG_CONFIG_HOME"))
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

    #[test]
    fn mark_accepts_words_that_start_with_a_hyphen() {
        let cli = Cli::try_parse_from(["stepcast", "mark", "-5", "items", "--in", "cart"]).unwrap();
        assert!(matches!(cli.command, Command::Mark { words } if words.join(" ") == "-5 items --in cart"));
        let err = Cli::try_parse_from(["stepcast", "mark", "--help"])
            .map(drop)
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    fn sessions() -> Vec<Session> {
        vec![
            Session {
                name: "2026-12-23T09-00-00-000-t1".into(),
                report: Some("/data/sessions/2026-12-23T09-00-00-000-t1/report.html".into()),
            },
            Session {
                name: "2026-12-24T10-00-00-000-t2".into(),
                report: None,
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
            "2026-12-23T09-00-00-000-t1\n2026-12-24T10-00-00-000-t2  (no report)\n"
        );
        assert_eq!(listed(&[], false), "");
    }

    #[test]
    fn list_json_gives_names_and_report_paths() {
        let value: serde_json::Value = serde_json::from_str(&listed(&sessions(), true)).unwrap();
        assert_eq!(
            value,
            serde_json::json!([
                {
                    "name": "2026-12-23T09-00-00-000-t1",
                    "report": "/data/sessions/2026-12-23T09-00-00-000-t1/report.html"
                },
                { "name": "2026-12-24T10-00-00-000-t2", "report": null },
            ])
        );
        assert_eq!(listed(&[], true).trim(), "[]");
    }
}
