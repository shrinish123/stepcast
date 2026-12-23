//! The native messaging host. The browser starts this process when the
//! extension connects; it records sessions to disk and serves the control
//! socket the CLI uses.

pub mod control;
pub mod framing;
mod log;
pub mod store;

use crate::paths::Paths;
use crate::protocol::{ControlResponse, FromExtension, ToExtension};
use anyhow::{Context, Result};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use store::SessionStore;

/// Where messages to the extension go: stdout when running under the browser.
pub type Outbox = Arc<Mutex<dyn Write + Send>>;

/// Shared state of a running host.
pub struct Host {
    paths: Paths,
    store: SessionStore,
    /// CLI requests waiting for the next finished session.
    waiting_for_report: Vec<Sender<ControlResponse>>,
}

impl Host {
    pub fn new(paths: Paths) -> Self {
        Self {
            store: SessionStore::new(paths.sessions()),
            paths,
            waiting_for_report: Vec::new(),
        }
    }

    pub fn is_recording(&self) -> bool {
        self.store.is_recording()
    }

    /// Registers a CLI request to be answered when the current session ends.
    pub fn wait_for_report(&mut self, reply: Sender<ControlResponse>) {
        self.waiting_for_report.push(reply);
    }

    /// Handles one message from the extension.
    pub fn on_extension_message(&mut self, msg: FromExtension, outbox: &Outbox) -> Result<()> {
        match &msg {
            FromExtension::Hello { version } => log::info(&format!("extension {version} connected")),
            FromExtension::Error { error } => log::info(&format!("extension error: {error}")),
            _ => {}
        }
        let finished = match self.store.handle(msg) {
            Ok(finished) => finished,
            Err(err) => {
                self.answer_waiting(ControlResponse::Error {
                    message: format!("{err:#}"),
                });
                return Err(err);
            }
        };
        if let Some(dir) = finished {
            let report = self.complete(&dir)?;
            let path = report.display().to_string();
            log::info(&format!("session saved: {path}"));
            self.answer_waiting(ControlResponse::Report { path: path.clone() });
            let session = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            send(outbox, &ToExtension::Report { session, path })?;
        }
        Ok(())
    }

    /// Turns a finished session folder into the file people open.
    fn complete(&self, dir: &Path) -> Result<PathBuf> {
        let output = dir.to_path_buf();
        fs::write(self.paths.latest(), output.display().to_string()).context("writing latest")?;
        Ok(output)
    }

    fn answer_waiting(&mut self, response: ControlResponse) {
        for reply in self.waiting_for_report.drain(..) {
            let _ = reply.send(response.clone());
        }
    }
}

/// Sends one message to the extension.
pub fn send(outbox: &Outbox, msg: &ToExtension) -> Result<()> {
    let mut out = outbox
        .lock()
        .map_err(|_| anyhow::anyhow!("outbox lock poisoned"))?;
    framing::write(&mut *out, msg)
}

/// Runs the host until the browser closes the connection.
pub fn run(paths: Paths) -> Result<()> {
    fs::create_dir_all(paths.sessions()).context("creating the sessions folder")?;
    log::init(paths.host_log());
    log::info("host started");

    let outbox: Outbox = Arc::new(Mutex::new(io::stdout()));
    let host = Arc::new(Mutex::new(Host::new(paths.clone())));
    // Without the socket the extension still records; only the CLI cannot reach it.
    let _control = control::serve(&paths.control_socket(), host.clone(), outbox.clone())
        .inspect_err(|err| log::info(&format!("control socket unavailable: {err:#}")))
        .ok();

    let mut stdin = io::stdin().lock();
    while let Some(msg) = framing::read::<FromExtension>(&mut stdin)? {
        let mut host = host.lock().map_err(|_| anyhow::anyhow!("host lock poisoned"))?;
        if let Err(err) = host.on_extension_message(msg, &outbox) {
            log::info(&format!("error: {err:#}"));
        }
    }
    log::info("extension disconnected, host exiting");
    Ok(())
}
