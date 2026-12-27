//! A small append-only log for the host. Its stdout belongs to the browser,
//! so diagnostics go to `~/.stepcast/host.log` instead.
//!
//! Each line starts with the time in seconds and the host's process ID: every
//! Chrome profile runs its own host, and they share the log. When the log
//! passes [`MAX_LOG_BYTES`] it is moved to `host.log.1`, replacing the one
//! before, so it never grows without bound.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Size at which the log is moved aside and a new one started.
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// The most characters of untrusted text [`quote`] keeps.
const MAX_QUOTED_CHARS: usize = 64;

static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();

pub fn init(path: PathBuf) {
    let _ = LOG_FILE.set(path);
}

pub fn info(message: &str) {
    if let Some(path) = LOG_FILE.get() {
        append(path, message, MAX_LOG_BYTES);
    }
}

fn append(path: &Path, message: &str, max_bytes: u64) {
    if fs::metadata(path).is_ok_and(|meta| meta.len() >= max_bytes) {
        let _ = fs::rename(path, path.with_extension("log.1"));
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // One write per line: `writeln!` on a file writes each piece on its own,
    // and the threads of a host (and the hosts of other profiles) log at once.
    let line = format!("{secs} [{}] {message}\n", std::process::id());
    // Private: the data folder may be one others can read (`STEPCAST_HOME`).
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Quotes text the extension sent for a log line: escaped, so it stays on
/// one line, and cut short, so it cannot flood the log.
pub fn quote(text: &str) -> String {
    match text.char_indices().nth(MAX_QUOTED_CHARS) {
        Some((end, _)) => format!("{:?}...", &text[..end]),
        None => format!("{text:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_keeps_text_on_one_short_line() {
        assert_eq!(quote("1.0"), "\"1.0\"");
        assert_eq!(quote("a\nb"), "\"a\\nb\"");
        let long = quote(&"é".repeat(1000));
        assert!(long.chars().count() < 80, "{long}");
        assert!(long.ends_with("..."));
    }

    #[test]
    fn lines_logged_at_once_from_many_threads_stay_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("host.log");
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    for line in 0..50 {
                        append(path, &format!("thread {thread} line {line}"), MAX_LOG_BYTES);
                    }
                });
            }
        });
        let log = fs::read_to_string(&path).unwrap();
        let pid = std::process::id();
        assert_eq!(log.lines().count(), 400);
        for line in log.lines() {
            let (_secs, rest) = line.split_once(' ').unwrap();
            let words: Vec<&str> = rest.split(' ').collect();
            assert!(
                matches!(words.as_slice(), [p, "thread", _, "line", _] if *p == format!("[{pid}]")),
                "{line}"
            );
        }
    }

    #[test]
    fn the_log_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("host.log");
        append(&path, "line", MAX_LOG_BYTES);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_full_log_is_moved_aside() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("host.log");
        append(&path, "first", 10);
        append(&path, "second", 10);
        let old = fs::read_to_string(tmp.path().join("host.log.1")).unwrap();
        let new = fs::read_to_string(&path).unwrap();
        assert!(old.ends_with("first\n"), "{old}");
        assert!(new.ends_with("second\n") && !new.contains("first"), "{new}");
    }
}
