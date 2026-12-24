//! `stepcast install` and `stepcast uninstall`: register or remove the native
//! messaging host with every Chrome-family browser found, so the extension
//! can start the binary. One manifest per browser covers all of its profiles.
//!
//! Manifest format and locations:
//! <https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging>

use crate::paths::{EXTENSION_ID, HOST_NAME};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::ffi::{OsStr, OsString};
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
        self.hosts_dir(root).join(manifest_name())
    }

    fn is_installed(&self, root: &Path) -> bool {
        root.join(self.data_dir).is_dir()
    }
}

// Folder names, from each browser's source or documentation: Chromium's
// chrome/common/chrome_paths{,_mac.mm,_linux.cc} (Chrome for Testing included),
// Brave's build/config.gni and common/brave_channel_info_posix.cc (Linux
// channel suffixes -Beta, -Dev and -Nightly), and Microsoft's Edge native
// messaging page, which lists the macOS channels but only the stable channel
// on Linux, so Edge Beta and Dev on Linux are left out.
#[cfg(target_os = "macos")]
const BROWSERS: &[Browser] = &[
    Browser::new("Google Chrome", "Google/Chrome"),
    Browser::new("Google Chrome Beta", "Google/Chrome Beta"),
    Browser::new("Google Chrome Dev", "Google/Chrome Dev"),
    Browser::new("Google Chrome Canary", "Google/Chrome Canary"),
    Browser::new("Google Chrome for Testing", "Google/Chrome for Testing"),
    Browser::new("Chromium", "Chromium"),
    Browser::new("Microsoft Edge", "Microsoft Edge"),
    Browser::new("Microsoft Edge Beta", "Microsoft Edge Beta"),
    Browser::new("Microsoft Edge Dev", "Microsoft Edge Dev"),
    Browser::new("Microsoft Edge Canary", "Microsoft Edge Canary"),
    Browser::new("Brave", "BraveSoftware/Brave-Browser"),
    Browser::new("Brave Beta", "BraveSoftware/Brave-Browser-Beta"),
    Browser::new("Brave Nightly", "BraveSoftware/Brave-Browser-Nightly"),
];

#[cfg(not(target_os = "macos"))]
const BROWSERS: &[Browser] = &[
    Browser::new("Google Chrome", "google-chrome"),
    Browser::new("Google Chrome Beta", "google-chrome-beta"),
    Browser::new("Google Chrome Dev", "google-chrome-unstable"),
    Browser::new("Google Chrome Canary", "google-chrome-canary"),
    Browser::new("Google Chrome for Testing", "google-chrome-for-testing"),
    Browser::new("Chromium", "chromium"),
    Browser::new("Microsoft Edge", "microsoft-edge"),
    Browser::new("Brave", "BraveSoftware/Brave-Browser"),
    Browser::new("Brave Beta", "BraveSoftware/Brave-Browser-Beta"),
    Browser::new("Brave Dev", "BraveSoftware/Brave-Browser-Dev"),
    Browser::new("Brave Nightly", "BraveSoftware/Brave-Browser-Nightly"),
];

/// The folder that holds the browsers' user data folders:
/// `~/Library/Application Support` on macOS; on Linux `$XDG_CONFIG_HOME`,
/// which Chrome also honours, or `~/.config` when it is unset or not absolute.
/// Chrome and Chromium also honour `$CHROME_CONFIG_HOME` before it; that is
/// not followed here (the README says to use `--user-data-dir` then).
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

/// How this process was started, for [`host_path`].
pub struct Invocation<'a> {
    /// `argv[0]`, the name the binary was run by.
    pub argv0: Option<&'a OsStr>,
    /// `std::env::current_exe()`. On Linux it reads `/proc/self/exe`, which
    /// has every symlink resolved.
    pub current_exe: &'a Path,
    /// The current folder, for a relative `argv[0]` or `PATH` entry.
    pub cwd: &'a Path,
    /// `$PATH`, searched for a bare `argv[0]` such as `stepcast`.
    pub path_var: Option<&'a OsStr>,
}

/// The path to put in the manifest for this binary.
///
/// It is the path the binary was run by (`argv[0]`, made absolute, or found
/// on `PATH` when it is a bare name), as long as it leads to the same file as
/// `current_exe`; otherwise `current_exe`. So a symlink that a package
/// manager repoints on upgrade (`~/.nix-profile/bin`, `/usr/local/bin`) is
/// kept, rather than the versioned file behind it, which the upgrade or a
/// garbage collection deletes.
///
/// A Homebrew keg path (`<prefix>/Cellar/<formula>/<version>/...`, which an
/// upgrade deletes) is then swapped for the formula's stable
/// `<prefix>/opt/<formula>/...` link when that link leads to the same file.
pub fn host_path(run: &Invocation) -> Result<PathBuf> {
    let current_exe = absolute(run.cwd, run.current_exe)?;
    let executable = run
        .argv0
        .and_then(|argv0| invoked_path(argv0, run.cwd, run.path_var))
        .filter(|invoked| same_file(invoked, &current_exe))
        .unwrap_or(current_exe);
    Ok(homebrew_opt_path(&executable)
        .filter(|opt| same_file(opt, &executable))
        .unwrap_or(executable))
}

fn absolute(cwd: &Path, path: &Path) -> Result<PathBuf> {
    std::path::absolute(cwd.join(path)).with_context(|| format!("making {} absolute", path.display()))
}

/// Where `argv0` points: a path when it has a `/`, else the first match on `PATH`,
/// as a shell finds it.
fn invoked_path(argv0: &OsStr, cwd: &Path, path_var: Option<&OsStr>) -> Option<PathBuf> {
    if argv0.is_empty() {
        return None;
    }
    let found = if argv0.as_encoded_bytes().contains(&b'/') {
        cwd.join(argv0)
    } else {
        std::env::split_paths(path_var?)
            .map(|dir| cwd.join(dir).join(argv0))
            .find(|candidate| is_executable(candidate))?
    };
    without_parent_dirs(&absolute(cwd, &found).ok()?)
}

/// `path` with its `..` components resolved: the part up to the last `..` is
/// canonicalized, and the rest kept as it is, so the symlinks after it (such
/// as `~/.nix-profile` or the binary's own link) are not resolved.
fn without_parent_dirs(path: &Path) -> Option<PathBuf> {
    let components: Vec<_> = path.components().collect();
    let Some(last) = components.iter().rposition(|c| *c == Component::ParentDir) else {
        return Some(path.to_path_buf());
    };
    let mut resolved = components[..=last]
        .iter()
        .collect::<PathBuf>()
        .canonicalize()
        .ok()?;
    resolved.extend(&components[last + 1..]);
    Some(resolved)
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn homebrew_opt_path(executable: &Path) -> Option<PathBuf> {
    let components: Vec<_> = executable.components().collect();
    // The last `Cellar`, in case the prefix itself has a folder of that name.
    let cellar = components.iter().rposition(|c| c.as_os_str() == "Cellar")?;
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
    let json = manifest_json(executable)?;
    let mut written = Vec::new();
    for browser in BROWSERS.iter().filter(|b| b.is_installed(root)) {
        written.push(Registration {
            browser: *browser,
            manifest: write_manifest(&browser.hosts_dir(root), &json)?,
        });
    }
    if written.is_empty() {
        bail!(
            "no Chrome, Chromium, Edge or Brave user data folder found in {}. \
             Open the browser once so it creates one, then run `stepcast install` again. \
             For a browser started with --user-data-dir, run `stepcast install --user-data-dir <DIR>`",
            root.display()
        );
    }
    Ok(written)
}

/// Writes the host manifest into `user_data_dir`, the folder a browser was
/// started with `--user-data-dir` (Playwright, Puppeteer, a custom profile):
/// such a browser reads user-level hosts from `<DIR>/NativeMessagingHosts`
/// rather than from its usual folder. Returns the manifest's path.
pub fn install_in(user_data_dir: &Path, executable: &Path) -> Result<PathBuf> {
    let json = manifest_json(executable)?;
    write_manifest(&user_data_hosts_dir(user_data_dir)?, &json)
}

/// Removes the host manifest from every browser that has one and returns what
/// was removed. Running it again removes nothing and is not an error.
pub fn uninstall(root: &Path) -> Result<Vec<Registration>> {
    let mut removed = Vec::new();
    for browser in BROWSERS {
        let manifest = browser.manifest_file(root);
        if remove_manifest(&manifest)? {
            removed.push(Registration {
                browser: *browser,
                manifest,
            });
        }
    }
    Ok(removed)
}

/// Removes the host manifest that [`install_in`] wrote into `user_data_dir`;
/// returns its path, or `None` when there was none (also when the folder
/// itself is gone).
pub fn uninstall_from(user_data_dir: &Path) -> Result<Option<PathBuf>> {
    let manifest = user_data_dir.join("NativeMessagingHosts").join(manifest_name());
    Ok(remove_manifest(&manifest)?.then_some(manifest))
}

/// Whether `dir` looks like a browser's user data folder: the browser writes
/// `Local State` there when it starts. A profile folder inside it (such as
/// `Default`) has none, and a browser never reads native hosts from one.
pub fn looks_like_user_data_dir(dir: &Path) -> bool {
    dir.join("Local State").is_file()
}

fn manifest_name() -> String {
    format!("{HOST_NAME}.json")
}

/// The `NativeMessagingHosts` folder of a `--user-data-dir` folder, which must exist.
fn user_data_hosts_dir(user_data_dir: &Path) -> Result<PathBuf> {
    ensure!(
        user_data_dir.is_dir(),
        "{} is not a folder: give the folder the browser is started with --user-data-dir",
        user_data_dir.display()
    );
    Ok(user_data_dir.join("NativeMessagingHosts"))
}

/// The manifest for the host at `executable`, which must be absolute.
fn manifest_json(executable: &Path) -> Result<String> {
    ensure!(
        executable.is_absolute(),
        "the host path must be absolute, got {}",
        executable.display()
    );
    let executable = executable
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", executable.display()))?;
    Ok(serde_json::to_string_pretty(&HostManifest::new(executable))? + "\n")
}

/// Writes `json` as the host manifest in `hosts_dir`, creating the folder.
fn write_manifest(hosts_dir: &Path, json: &str) -> Result<PathBuf> {
    fs::create_dir_all(hosts_dir).with_context(|| format!("creating {}", hosts_dir.display()))?;
    let manifest = hosts_dir.join(manifest_name());
    fs::write(&manifest, json).with_context(|| format!("writing {}", manifest.display()))?;
    Ok(manifest)
}

/// Removes `manifest`; false when it, or its folder, was not there.
fn remove_manifest(manifest: &Path) -> Result<bool> {
    match fs::remove_file(manifest) {
        Ok(()) => Ok(true),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(false),
        Err(err) => Err(err).with_context(|| format!("removing {}", manifest.display())),
    }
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

    /// An executable file at `path`, with its parent folders.
    fn touch(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn symlink(target: &Path, link: &Path) {
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    fn host_path_for(argv0: Option<&str>, current_exe: &Path, cwd: &Path, path_var: Option<&str>) -> PathBuf {
        host_path(&Invocation {
            argv0: argv0.map(OsStr::new),
            current_exe,
            cwd,
            path_var: path_var.map(OsStr::new),
        })
        .unwrap()
    }

    /// A package manager's layout: `profile/bin/stepcast` links to a
    /// versioned file in `store/`, which is what `current_exe` gives on Linux.
    fn linked_install() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("store/abc123-stepcast-0.1.0/bin/stepcast");
        touch(&real);
        let link = tmp.path().join("profile/bin/stepcast");
        symlink(&real, &link);
        (tmp, real, link)
    }

    #[test]
    fn host_path_keeps_the_symlink_it_was_run_by() {
        let (tmp, real, link) = linked_install();
        let cwd = tmp.path();
        assert_eq!(
            host_path_for(Some(link.to_str().unwrap()), &real, cwd, None),
            link
        );
        // Relative to the current folder, with `.` dropped.
        assert_eq!(
            host_path_for(Some("profile/bin/stepcast"), &real, cwd, None),
            link
        );
        assert_eq!(
            host_path_for(Some("./profile/bin/stepcast"), &real, cwd, None),
            link
        );
    }

    #[test]
    fn host_path_resolves_parent_dirs_but_keeps_the_symlink() {
        let (tmp, real, _link) = linked_install();
        fs::create_dir_all(tmp.path().join("sub")).unwrap();
        let cwd = tmp.path();
        // The temporary folder may itself be under a symlink (macOS), which
        // canonicalizing the part before `..` resolves.
        let link = tmp.path().canonicalize().unwrap().join("profile/bin/stepcast");
        assert_eq!(
            host_path_for(Some("sub/../profile/bin/stepcast"), &real, cwd, None),
            link
        );
        assert_eq!(
            host_path_for(Some("stepcast"), &real, cwd, Some("sub/../profile/bin")),
            link
        );
        // A `..` that leads nowhere falls back to `current_exe`.
        assert_eq!(
            host_path_for(Some("missing/../profile/bin/stepcast"), &real, cwd, None),
            real
        );
    }

    #[test]
    fn recognises_a_user_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!looks_like_user_data_dir(dir.path()));
        fs::write(dir.path().join("Local State"), "{}").unwrap();
        assert!(looks_like_user_data_dir(dir.path()));
    }

    #[test]
    fn host_path_finds_a_bare_name_on_path() {
        let (tmp, real, link) = linked_install();
        let cwd = tmp.path();
        let path_var = format!(
            "{}:/nonexistent:{}",
            tmp.path().join("empty").display(),
            "profile/bin"
        );
        assert_eq!(host_path_for(Some("stepcast"), &real, cwd, Some(&path_var)), link);
        // The first match on PATH wins, as in a shell.
        let path_var = format!("{}:profile/bin", real.parent().unwrap().display());
        assert_eq!(host_path_for(Some("stepcast"), &real, cwd, Some(&path_var)), real);
    }

    #[test]
    fn host_path_falls_back_to_current_exe() {
        let (tmp, real, _link) = linked_install();
        let cwd = tmp.path();
        let other = tmp.path().join("other/stepcast");
        touch(&other);
        for argv0 in [
            None,
            Some(""),
            Some("stepcast"),
            Some("missing/stepcast"),
            Some(other.to_str().unwrap()),
        ] {
            assert_eq!(
                host_path_for(argv0, &real, cwd, Some("/nonexistent")),
                real,
                "{argv0:?}"
            );
        }
        // Not on PATH at all, or no PATH.
        assert_eq!(host_path_for(Some("stepcast"), &real, cwd, None), real);
    }

    #[test]
    fn host_path_is_absolute() {
        let tmp = tempfile::tempdir().unwrap();
        touch(&tmp.path().join("bin/stepcast"));
        let path = host_path_for(None, Path::new("bin/stepcast"), tmp.path(), None);
        assert_eq!(path, tmp.path().join("bin/stepcast"));
    }

    #[test]
    fn host_path_prefers_the_homebrew_opt_link() {
        let prefix = tempfile::tempdir().unwrap();
        let keg = prefix.path().join("Cellar/stepcast/0.1.0");
        let exe = keg.join("bin/stepcast");
        touch(&exe);
        // Without the opt link, the keg path is all there is.
        assert_eq!(host_path_for(None, &exe, prefix.path(), None), exe);

        symlink(&keg, &prefix.path().join("opt/stepcast"));
        assert_eq!(
            host_path_for(None, &exe, prefix.path(), None),
            prefix.path().join("opt/stepcast/bin/stepcast")
        );
        // Run through Homebrew's own `bin` link, that link is kept.
        let bin_link = prefix.path().join("bin/stepcast");
        symlink(&exe, &bin_link);
        assert_eq!(
            host_path_for(Some("stepcast"), &exe, prefix.path(), Some("bin")),
            bin_link
        );
    }

    #[test]
    fn host_path_ignores_an_opt_link_to_another_file() {
        let prefix = tempfile::tempdir().unwrap();
        let exe = prefix.path().join("Cellar/stepcast/0.1.0/bin/stepcast");
        touch(&exe);
        touch(&prefix.path().join("Cellar/stepcast/0.2.0/bin/stepcast"));
        symlink(
            &prefix.path().join("Cellar/stepcast/0.2.0"),
            &prefix.path().join("opt/stepcast"),
        );
        assert_eq!(host_path_for(None, &exe, prefix.path(), None), exe);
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
        // A prefix that has a `Cellar` folder of its own.
        assert_eq!(
            homebrew_opt_path(Path::new(
                "/Users/me/Cellar/brew/Cellar/stepcast/0.1/bin/stepcast"
            )),
            Some(PathBuf::from("/Users/me/Cellar/brew/opt/stepcast/bin/stepcast"))
        );
    }

    #[test]
    fn installs_into_a_user_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = install_in(dir.path(), Path::new(EXE)).unwrap();
        assert_eq!(
            manifest,
            dir.path().join("NativeMessagingHosts/dev.stepcast.host.json")
        );
        assert_eq!(read_json(&manifest)["path"], EXE);
        // Again replaces it.
        install_in(dir.path(), Path::new("/new/stepcast")).unwrap();
        assert_eq!(read_json(&manifest)["path"], "/new/stepcast");

        assert_eq!(uninstall_from(dir.path()).unwrap(), Some(manifest.clone()));
        assert!(!manifest.exists());
        assert!(dir.path().join("NativeMessagingHosts").is_dir(), "folder kept");
        assert_eq!(uninstall_from(dir.path()).unwrap(), None);
    }

    #[test]
    fn a_user_data_dir_must_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("profile");
        let err = install_in(&missing, Path::new(EXE)).unwrap_err();
        assert!(err.to_string().contains("is not a folder"), "{err}");
        assert!(!missing.exists(), "not created");
        assert_eq!(uninstall_from(&missing).unwrap(), None, "nothing to remove");
        assert!(!missing.exists(), "not created");
        assert!(install_in(tmp.path(), Path::new("relative/stepcast")).is_err());
    }
}
