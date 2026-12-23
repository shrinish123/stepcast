//! Where stepcast keeps its files.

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
    /// Uses `$STEPCAST_HOME`, or `~/.stepcast` when it is not set.
    pub fn from_env() -> anyhow::Result<Self> {
        if let Some(root) = std::env::var_os("STEPCAST_HOME") {
            return Ok(Self::new(root));
        }
        let home = std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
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

    /// Holds the path of the most recent report.
    pub fn latest(&self) -> PathBuf {
        self.root.join("latest")
    }

    pub fn host_log(&self) -> PathBuf {
        self.root.join("host.log")
    }
}
