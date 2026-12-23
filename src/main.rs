//! stepcast: record a browser session as a local, redacted, step-by-step report.

mod cli;

use std::process::ExitCode;

fn main() -> ExitCode {
    match cli::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("stepcast: {err:#}");
            ExitCode::FAILURE
        }
    }
}
