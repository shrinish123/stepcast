//! `stepcast install`: registers the native messaging host with every
//! Chrome-family browser found, so the extension can start the binary.
//! One manifest per browser covers all of its profiles.

use crate::paths::{EXTENSION_ID, HOST_NAME};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

/// The native messaging host manifest Chrome reads.
#[derive(Debug, Serialize)]
struct HostManifest<'a> {
    name: &'a str,
    description: &'a str,
    path: &'a Path,
    #[serde(rename = "type")]
    kind: &'a str,
    allowed_origins: Vec<String>,
}

/// Where each browser looks for native messaging host manifests, relative to `$HOME`.
/// The browser's own folder must exist; the `NativeMessagingHosts` folder inside is created.
#[cfg(target_os = "macos")]
const BROWSER_DIRS: &[&str] = &[
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Google/Chrome Beta",
    "Library/Application Support/Google/Chrome Canary",
    "Library/Application Support/Chromium",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/BraveSoftware/Brave-Browser",
];

#[cfg(not(target_os = "macos"))]
const BROWSER_DIRS: &[&str] = &[
    ".config/google-chrome",
    ".config/google-chrome-beta",
    ".config/chromium",
    ".config/microsoft-edge",
    ".config/BraveSoftware/Brave-Browser",
];

/// Writes the host manifest for every installed browser and returns the files written.
pub fn install(home: &Path, executable: &Path) -> Result<Vec<PathBuf>> {
    let manifest = HostManifest {
        name: HOST_NAME,
        description: "stepcast native messaging host",
        path: executable,
        kind: "stdio",
        allowed_origins: vec![format!("chrome-extension://{EXTENSION_ID}/")],
    };
    let json = serde_json::to_string_pretty(&manifest)?;
    let mut written = Vec::new();
    for browser in BROWSER_DIRS
        .iter()
        .map(|dir| home.join(dir))
        .filter(|dir| dir.is_dir())
    {
        let hosts = browser.join("NativeMessagingHosts");
        fs::create_dir_all(&hosts).with_context(|| format!("creating {}", hosts.display()))?;
        let file = hosts.join(format!("{HOST_NAME}.json"));
        fs::write(&file, &json).with_context(|| format!("writing {}", file.display()))?;
        written.push(file);
    }
    if written.is_empty() {
        bail!(
            "no Chrome, Chromium, Edge or Brave profile folder found under {}",
            home.display()
        );
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn writes_a_manifest_for_installed_browsers_only() {
        let home = tempfile::tempdir().unwrap();
        let chrome = home.path().join(BROWSER_DIRS[0]);
        fs::create_dir_all(&chrome).unwrap();

        let written = install(home.path(), Path::new("/opt/stepcast/bin/stepcast")).unwrap();
        assert_eq!(
            written,
            vec![chrome.join("NativeMessagingHosts/dev.stepcast.host.json")]
        );

        let manifest: Value = serde_json::from_slice(&fs::read(&written[0]).unwrap()).unwrap();
        assert_eq!(manifest["name"], HOST_NAME);
        assert_eq!(manifest["type"], "stdio");
        assert_eq!(manifest["path"], "/opt/stepcast/bin/stepcast");
        assert_eq!(
            manifest["allowed_origins"][0],
            format!("chrome-extension://{EXTENSION_ID}/")
        );
    }

    #[test]
    fn fails_when_no_browser_is_installed() {
        let home = tempfile::tempdir().unwrap();
        assert!(install(home.path(), Path::new("/bin/stepcast")).is_err());
    }
}
