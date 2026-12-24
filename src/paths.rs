//! Where stepcast keeps its files.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Name of the native messaging host, as registered with the browser.
pub const HOST_NAME: &str = "dev.stepcast.host";

/// Extension ID, fixed by the public `key` in `extension/manifest.json`.
pub const EXTENSION_ID: &str = "fciedhjkoaknjlnkbhkmlcjimflhdleh";

/// The stepcast data folder and the files inside it.
#[derive(Debug, Clone)]
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    /// Uses `$STEPCAST_HOME`, or `~/.stepcast` when it is not set. A relative
    /// `$STEPCAST_HOME` is made absolute, so the paths the host writes (such as
    /// `latest`) mean the same from any folder.
    ///
    /// The browser starts the native host with its own environment, not the
    /// shell's: on macOS a `STEPCAST_HOME` set in a shell profile reaches the
    /// CLI but not the host. Set it only where both see it, or for tests.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_vars(std::env::var_os("STEPCAST_HOME"), std::env::var_os("HOME"))
    }

    fn from_vars(stepcast_home: Option<OsString>, home: Option<OsString>) -> anyhow::Result<Self> {
        if let Some(root) = stepcast_home.filter(|root| !root.is_empty()) {
            let root = std::path::absolute(&root)
                .map_err(|err| anyhow::anyhow!("STEPCAST_HOME {root:?} is not usable: {err}"))?;
            return Ok(Self::new(root));
        }
        let home = home.ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
        Ok(Self::new(Path::new(&home).join(".stepcast")))
    }

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// One folder per recording.
    pub fn sessions(&self) -> PathBuf {
        self.root.join("sessions")
    }

    pub fn session(&self, id: &str) -> PathBuf {
        self.sessions().join(id)
    }

    /// The socket the CLI uses to reach the running native host.
    pub fn control_socket(&self) -> PathBuf {
        self.root.join("host.sock")
    }

    /// Holds the folder of the most recent session to end. Its report is
    /// `report.html` in that folder once it is built.
    pub fn latest(&self) -> PathBuf {
        self.root.join("latest")
    }

    pub fn host_log(&self) -> PathBuf {
        self.root.join("host.log")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_a_folder_in_home() {
        let paths = Paths::from_vars(None, Some("/home/me".into())).unwrap();
        assert_eq!(paths.root(), Path::new("/home/me/.stepcast"));
        let paths = Paths::from_vars(Some("".into()), Some("/home/me".into())).unwrap();
        assert_eq!(paths.root(), Path::new("/home/me/.stepcast"));
    }

    #[test]
    fn a_relative_stepcast_home_is_made_absolute() {
        let paths = Paths::from_vars(Some("data/stepcast".into()), None).unwrap();
        assert!(paths.root().is_absolute());
        assert!(paths.root().ends_with("data/stepcast"));
        assert!(paths.latest().is_absolute());
    }

    #[test]
    fn needs_home_without_stepcast_home() {
        assert!(Paths::from_vars(None, None).is_err());
    }
}
