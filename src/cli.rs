//! Command-line interface.

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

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
        text: Vec<String>,
    },
    /// Stop recording and print the report path.
    Stop,
    /// Open a report in the default browser.
    Open {
        /// Session name; the latest report when left out.
        session: Option<String>,
    },
    /// List recorded sessions.
    List,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Install
        | Command::Start { .. }
        | Command::Mark { .. }
        | Command::Stop
        | Command::Open { .. }
        | Command::List => bail!("not implemented yet"),
    }
}
