//! stepcast: record a browser session as a local, redacted, step-by-step report.

use std::process::ExitCode;

fn main() -> ExitCode {
    match stepcast::cli::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("stepcast: {err:#}");
            ExitCode::FAILURE
        }
    }
}
