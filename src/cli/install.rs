//! `stepcast install` and `stepcast uninstall`: register or remove the native
//! messaging host with every Chrome-family browser found, so the extension
//! can start the binary. One manifest per browser covers all of its profiles.
//!
//! Manifest format and locations:
//! <https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging>

use crate::paths::{EXTENSION_ID, HOST_NAME};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// A browser that reads native messaging host manifests from a per-user folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Browser {
    pub name: &'static str,
    /// The browser's user data folder, relative to `$HOME`. It exists once the
    /// browser has been opened; `NativeMessagingHosts` inside it is created.
    data_dir: &'static str,
}

impl Browser {
    const fn new(name: &'static str, data_dir: &'static str) -> Self {
        Self { name, data_dir }
    }

    fn hosts_dir(&self, home: &Path) -> PathBuf {
        home.join(self.data_dir).join("NativeMessagingHosts")
    }

    fn manifest_file(&self, home: &Path) -> PathBuf {
        self.hosts_dir(home).join(format!("{HOST_NAME}.json"))
    }

    fn is_installed(&self, home: &Path) -> bool {
        home.join(self.data_dir).is_dir()
    }
}

#[cfg(target_os = "macos")]
const BROWSERS: &[Browser] = &[
    Browser::new("Google Chrome", "Library/Application Support/Google/Chrome"),
    Browser::new(
        "Google Chrome Beta",
        "Library/Application Support/Google/Chrome Beta",
    ),
    Browser::new(
        "Google Chrome Dev",
        "Library/Application Support/Google/Chrome Dev",
    ),
    Browser::new(
        "Google Chrome Canary",
        "Library/Application Support/Google/Chrome Canary",
    ),
    Browser::new("Chromium", "Library/Application Support/Chromium"),
    Browser::new("Microsoft Edge", "Library/Application Support/Microsoft Edge"),
    Browser::new("Brave", "Library/Application Support/BraveSoftware/Brave-Browser"),
];

#[cfg(not(target_os = "macos"))]
const BROWSERS: &[Browser] = &[
    Browser::new("Google Chrome", ".config/google-chrome"),
    Browser::new("Google Chrome Beta", ".config/google-chrome-beta"),
    Browser::new("Google Chrome Dev", ".config/google-chrome-unstable"),
    Browser::new("Chromium", ".config/chromium"),
    Browser::new("Microsoft Edge", ".config/microsoft-edge"),
    Browser::new("Brave", ".config/BraveSoftware/Brave-Browser"),
];

/// The native messaging host manifest the browser reads.
#[derive(Debug, Serialize)]
struct HostManifest<'a> {
    name: &'a str,
    description: &'a str,
    /// Must be absolute on macOS and Linux.
    path: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    allowed_origins: [String; 1],
}

impl<'a> HostManifest<'a> {
    fn new(executable: &'a str) -> Self {
        Self {
            name: HOST_NAME,
            description: "stepcast native messaging host",
            path: executable,
            kind: "stdio",
            allowed_origins: [format!("chrome-extension://{EXTENSION_ID}/")],
        }
    }
}

/// A manifest written or removed for one browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub browser: Browser,
    pub manifest: PathBuf,
}

/// Writes the host manifest for every installed browser, replacing any earlier
/// one, and returns what was written. `executable` must be an absolute path.
pub fn install(home: &Path, executable: &Path) -> Result<Vec<Registration>> {
    ensure!(
        executable.is_absolute(),
        "the host path must be absolute, got {}",
        executable.display()
    );
    let executable = executable
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", executable.display()))?;
    let json = serde_json::to_string_pretty(&HostManifest::new(executable))? + "\n";

    let mut written = Vec::new();
    for browser in BROWSERS.iter().filter(|b| b.is_installed(home)) {
        let dir = browser.hosts_dir(home);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let manifest = browser.manifest_file(home);
        fs::write(&manifest, &json).with_context(|| format!("writing {}", manifest.display()))?;
        written.push(Registration {
            browser: *browser,
            manifest,
        });
    }
    if written.is_empty() {
        bail!(
            "no Chrome, Chromium, Edge or Brave user data folder found under {}. \
             Open the browser once so it creates one, then run `stepcast install` again",
            home.display()
        );
    }
    Ok(written)
}

/// Removes the host manifest from every browser that has one and returns what
/// was removed. Running it again removes nothing and is not an error.
pub fn uninstall(home: &Path) -> Result<Vec<Registration>> {
    let mut removed = Vec::new();
    for browser in BROWSERS {
        let manifest = browser.manifest_file(home);
        match fs::remove_file(&manifest) {
            Ok(()) => removed.push(Registration {
                browser: *browser,
                manifest,
            }),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("removing {}", manifest.display())),
        }
    }
    Ok(removed)
}

/// True when `executable` sits in a Cargo build folder (`target/debug` or
/// `target/release`), which `cargo clean` or the next build replaces.
pub fn is_build_output(executable: &Path) -> bool {
    let names: Vec<_> = executable
        .components()
        .filter_map(|c| match c {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    names
        .windows(2)
        .any(|pair| pair[0] == "target" && matches!(pair[1], "debug" | "release"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const EXE: &str = "/opt/stepcast/bin/stepcast";

    fn home_with(browsers: &[Browser]) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        for browser in browsers {
            fs::create_dir_all(home.path().join(browser.data_dir)).unwrap();
        }
        home
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn writes_the_manifest_chrome_expects() {
        let chrome = BROWSERS[0];
        let home = home_with(&[chrome]);

        let written = install(home.path(), Path::new(EXE)).unwrap();

        let expected = home
            .path()
            .join(chrome.data_dir)
            .join("NativeMessagingHosts/dev.stepcast.host.json");
        assert_eq!(
            written,
            vec![Registration {
                browser: chrome,
                manifest: expected.clone()
            }]
        );
        assert_eq!(
            read_json(&expected),
            json!({
                "name": "dev.stepcast.host",
                "description": "stepcast native messaging host",
                "path": EXE,
                "type": "stdio",
                "allowed_origins": [format!("chrome-extension://{EXTENSION_ID}/")],
            })
        );
    }

    #[test]
    fn skips_browsers_that_were_never_opened() {
        let installed = [BROWSERS[0], BROWSERS[BROWSERS.len() - 1]];
        let home = home_with(&installed);

        let written = install(home.path(), Path::new(EXE)).unwrap();

        let browsers: Vec<_> = written.iter().map(|r| r.browser).collect();
        assert_eq!(browsers, installed);
        for browser in &BROWSERS[1..BROWSERS.len() - 1] {
            assert!(!home.path().join(browser.data_dir).exists(), "{}", browser.name);
        }
    }

    #[test]
    fn running_install_again_replaces_the_manifest() {
        let home = home_with(&[BROWSERS[0]]);
        install(home.path(), Path::new("/old/stepcast")).unwrap();

        let written = install(home.path(), Path::new(EXE)).unwrap();

        assert_eq!(written.len(), 1);
        assert_eq!(read_json(&written[0].manifest)["path"], EXE);
    }

    #[test]
    fn fails_with_a_hint_when_no_browser_was_opened() {
        let home = tempfile::tempdir().unwrap();
        let err = install(home.path(), Path::new(EXE)).unwrap_err();
        assert!(err.to_string().contains("Open the browser once"), "{err}");
    }

    #[test]
    fn refuses_a_relative_host_path() {
        let home = home_with(&[BROWSERS[0]]);
        assert!(install(home.path(), Path::new("target/debug/stepcast")).is_err());
    }

    #[test]
    fn uninstall_removes_manifests_and_can_run_twice() {
        let home = home_with(&[BROWSERS[0], BROWSERS[1]]);
        let written = install(home.path(), Path::new(EXE)).unwrap();

        let removed = uninstall(home.path()).unwrap();

        assert_eq!(removed, written);
        assert!(removed.iter().all(|r| !r.manifest.exists()));
        assert!(
            home.path().join(BROWSERS[0].data_dir).is_dir(),
            "browser folder kept"
        );
        assert_eq!(uninstall(home.path()).unwrap(), vec![]);
    }

    #[test]
    fn recognises_cargo_build_output() {
        assert!(is_build_output(Path::new("/src/stepcast/target/debug/stepcast")));
        assert!(is_build_output(Path::new(
            "/src/stepcast/target/release/stepcast"
        )));
        assert!(!is_build_output(Path::new("/home/me/.cargo/bin/stepcast")));
        assert!(!is_build_output(Path::new("/opt/target/bin/stepcast")));
    }
}
