//! stepcast: record a browser session as a local, redacted, step-by-step report.

use std::process::ExitCode;

fn main() -> ExitCode {
    let result = if launched_by_browser() {
        stepcast::paths::Paths::from_env().and_then(stepcast::host::run)
    } else {
        stepcast::cli::run()
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("stepcast: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// The browser starts a native messaging host with the caller's origin as the first argument.
fn launched_by_browser() -> bool {
    std::env::args()
        .nth(1)
        .is_some_and(|arg| arg.starts_with("chrome-extension://"))
}
