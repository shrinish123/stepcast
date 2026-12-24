//! `stepcast install` and `stepcast uninstall`: register or remove the native
//! messaging host with every Chrome-family browser found, so the extension
//! can start the binary. One manifest per browser covers all of its profiles.
//!
//! Manifest format and locations:
//! <https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging>

use crate::paths::{EXTENSION_ID, HOST_NAME};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// A browser that reads native messaging host manifests from a per-user folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Browser {
    pub name: &'static str,
    /// The browser's user data folder, relative to [`browsers_root`]. It exists
    /// once the browser has been opened; `NativeMessagingHosts` inside it is created.
    data_dir: &'static str,
}

impl Browser {
    const fn new(name: &'static str, data_dir: &'static str) -> Self {
        Self { name, data_dir }
    }

    fn hosts_dir(&self, root: &Path) -> PathBuf {
        root.join(self.data_dir).join("NativeMessagingHosts")
    }

    fn manifest_file(&self, root: &Path) -> PathBuf {
        self.hosts_dir(root).join(format!("{HOST_NAME}.json"))
    }

    fn is_installed(&self, root: &Path) -> bool {
        root.join(self.data_dir).is_dir()
    }
}

#[cfg(target_os = "macos")]
const BROWSERS: &[Browser] = &[
    Browser::new("Google Chrome", "Google/Chrome"),
    Browser::new("Google Chrome Beta", "Google/Chrome Beta"),
    Browser::new("Google Chrome Dev", "Google/Chrome Dev"),
    Browser::new("Google Chrome Canary", "Google/Chrome Canary"),
    Browser::new("Chromium", "Chromium"),
    Browser::new("Microsoft Edge", "Microsoft Edge"),
    Browser::new("Brave", "BraveSoftware/Brave-Browser"),
];

#[cfg(not(target_os = "macos"))]
const BROWSERS: &[Browser] = &[
    Browser::new("Google Chrome", "google-chrome"),
    Browser::new("Google Chrome Beta", "google-chrome-beta"),
    Browser::new("Google Chrome Dev", "google-chrome-unstable"),
    Browser::new("Google Chrome Canary", "google-chrome-canary"),
    Browser::new("Chromium", "chromium"),
    Browser::new("Microsoft Edge", "microsoft-edge"),
    Browser::new("Brave", "BraveSoftware/Brave-Browser"),
];

/// The folder that holds the browsers' user data folders:
/// `~/Library/Application Support` on macOS; on Linux `$XDG_CONFIG_HOME`,
/// which Chrome also honours, or `~/.config` when it is unset or not absolute.
pub fn browsers_root(home: Option<OsString>, xdg_config_home: Option<OsString>) -> Result<PathBuf> {
    let home = || home.map(PathBuf::from).context("HOME is not set");
    if cfg!(target_os = "macos") {
        return Ok(home()?.join("Library/Application Support"));
    }
    match xdg_config_home.map(PathBuf::from) {
        Some(config) if config.is_absolute() => Ok(config),
        _ => Ok(home()?.join(".config")),
    }
}

/// The path to put in the manifest for the binary at `executable`, as
/// `std::env::current_exe` gives it. Symlinks are kept, so a link that a
/// package manager repoints on upgrade keeps working. A Homebrew keg path
/// (`<prefix>/Cellar/<formula>/<version>/...`, which an upgrade deletes) is
/// swapped for the formula's stable `<prefix>/opt/<formula>/...` link when that
/// link leads to the same file.
pub fn host_path(executable: &Path) -> Result<PathBuf> {
    let executable = std::path::absolute(executable)
        .with_context(|| format!("making {} absolute", executable.display()))?;
    Ok(homebrew_opt_path(&executable)
        .filter(|opt| same_file(opt, &executable))
        .unwrap_or(executable))
}

fn homebrew_opt_path(executable: &Path) -> Option<PathBuf> {
    let components: Vec<_> = executable.components().collect();
    let cellar = components.iter().position(|c| c.as_os_str() == "Cellar")?;
    let [formula, _version, rest @ ..] = &components[cellar + 1..] else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    let mut opt: PathBuf = components[..cellar].iter().collect();
    opt.push("opt");
    opt.push(formula);
    opt.extend(rest);
    Some(opt)
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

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

/// Writes the host manifest for every browser installed under `root` (see
/// [`browsers_root`]), replacing any earlier one, and returns what was
/// written. `executable` must be an absolute path.
pub fn install(root: &Path, executable: &Path) -> Result<Vec<Registration>> {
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
    for browser in BROWSERS.iter().filter(|b| b.is_installed(root)) {
        let dir = browser.hosts_dir(root);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let manifest = browser.manifest_file(root);
        fs::write(&manifest, &json).with_context(|| format!("writing {}", manifest.display()))?;
        written.push(Registration {
            browser: *browser,
            manifest,
        });
    }
    if written.is_empty() {
        bail!(
            "no Chrome, Chromium, Edge or Brave user data folder found in {}. \
             Open the browser once so it creates one, then run `stepcast install` again",
            root.display()
        );
    }
    Ok(written)
}

/// Removes the host manifest from every browser that has one and returns what
/// was removed. Running it again removes nothing and is not an error.
pub fn uninstall(root: &Path) -> Result<Vec<Registration>> {
    let mut removed = Vec::new();
    for browser in BROWSERS {
        let manifest = browser.manifest_file(root);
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

    fn root_with(browsers: &[Browser]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for browser in browsers {
            fs::create_dir_all(root.path().join(browser.data_dir)).unwrap();
        }
        root
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn writes_the_manifest_chrome_expects() {
        let chrome = BROWSERS[0];
        let root = root_with(&[chrome]);

        let written = install(root.path(), Path::new(EXE)).unwrap();

        let expected = root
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
        let root = root_with(&installed);

        let written = install(root.path(), Path::new(EXE)).unwrap();

        let browsers: Vec<_> = written.iter().map(|r| r.browser).collect();
        assert_eq!(browsers, installed);
        for browser in &BROWSERS[1..BROWSERS.len() - 1] {
            assert!(!root.path().join(browser.data_dir).exists(), "{}", browser.name);
        }
    }

    #[test]
    fn running_install_again_replaces_the_manifest() {
        let root = root_with(&[BROWSERS[0]]);
        install(root.path(), Path::new("/old/stepcast")).unwrap();

        let written = install(root.path(), Path::new(EXE)).unwrap();

        assert_eq!(written.len(), 1);
        assert_eq!(read_json(&written[0].manifest)["path"], EXE);
    }

    #[test]
    fn fails_with_a_hint_when_no_browser_was_opened() {
        let root = tempfile::tempdir().unwrap();
        let err = install(root.path(), Path::new(EXE)).unwrap_err();
        assert!(err.to_string().contains("Open the browser once"), "{err}");
    }

    #[test]
    fn refuses_a_relative_host_path() {
        let root = root_with(&[BROWSERS[0]]);
        assert!(install(root.path(), Path::new("target/debug/stepcast")).is_err());
    }

    #[test]
    fn uninstall_removes_manifests_and_can_run_twice() {
        let root = root_with(&[BROWSERS[0], BROWSERS[1]]);
        let written = install(root.path(), Path::new(EXE)).unwrap();

        let removed = uninstall(root.path()).unwrap();

        assert_eq!(removed, written);
        assert!(removed.iter().all(|r| !r.manifest.exists()));
        assert!(
            root.path().join(BROWSERS[0].data_dir).is_dir(),
            "browser folder kept"
        );
        assert_eq!(uninstall(root.path()).unwrap(), vec![]);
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

    #[test]
    fn browsers_root_follows_the_platform() {
        let home = || Some(OsString::from("/home/me"));
        if cfg!(target_os = "macos") {
            assert_eq!(
                browsers_root(home(), Some("/xdg".into())).unwrap(),
                Path::new("/home/me/Library/Application Support")
            );
        } else {
            assert_eq!(
                browsers_root(home(), None).unwrap(),
                Path::new("/home/me/.config")
            );
            assert_eq!(
                browsers_root(home(), Some("/xdg".into())).unwrap(),
                Path::new("/xdg")
            );
            for ignored in ["", "relative/config"] {
                assert_eq!(
                    browsers_root(home(), Some(ignored.into())).unwrap(),
                    Path::new("/home/me/.config"),
                    "{ignored:?}"
                );
            }
        }
        assert!(browsers_root(None, None).is_err());
    }

    #[test]
    fn host_path_keeps_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real-stepcast");
        fs::write(&real, "").unwrap();
        let link = tmp.path().join("stepcast");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(host_path(&link).unwrap(), link);
    }

    #[test]
    fn host_path_is_absolute() {
        let path = host_path(Path::new("bin/stepcast")).unwrap();
        assert!(path.is_absolute(), "{}", path.display());
        assert!(path.ends_with("bin/stepcast"));
    }

    #[test]
    fn host_path_prefers_the_homebrew_opt_link() {
        let prefix = tempfile::tempdir().unwrap();
        let keg = prefix.path().join("Cellar/stepcast/0.1.0");
        let exe = keg.join("bin/stepcast");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "").unwrap();
        // Without the opt link, the keg path is all there is.
        assert_eq!(host_path(&exe).unwrap(), exe);

        fs::create_dir_all(prefix.path().join("opt")).unwrap();
        std::os::unix::fs::symlink(&keg, prefix.path().join("opt/stepcast")).unwrap();
        assert_eq!(
            host_path(&exe).unwrap(),
            prefix.path().join("opt/stepcast/bin/stepcast")
        );
    }

    #[test]
    fn host_path_ignores_an_opt_link_to_another_file() {
        let prefix = tempfile::tempdir().unwrap();
        let exe = prefix.path().join("Cellar/stepcast/0.1.0/bin/stepcast");
        let other = prefix.path().join("Cellar/stepcast/0.2.0/bin/stepcast");
        for file in [&exe, &other] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        fs::create_dir_all(prefix.path().join("opt")).unwrap();
        std::os::unix::fs::symlink(
            prefix.path().join("Cellar/stepcast/0.2.0"),
            prefix.path().join("opt/stepcast"),
        )
        .unwrap();
        assert_eq!(host_path(&exe).unwrap(), exe);
    }

    #[test]
    fn homebrew_opt_path_needs_a_full_keg_path() {
        assert_eq!(homebrew_opt_path(Path::new("/opt/homebrew/bin/stepcast")), None);
        assert_eq!(
            homebrew_opt_path(Path::new("/opt/homebrew/Cellar/stepcast/0.1")),
            None
        );
        assert_eq!(
            homebrew_opt_path(Path::new(
                "/home/linuxbrew/.linuxbrew/Cellar/stepcast/0.1/bin/stepcast"
            )),
            Some(PathBuf::from(
                "/home/linuxbrew/.linuxbrew/opt/stepcast/bin/stepcast"
            ))
        );
    }
}
