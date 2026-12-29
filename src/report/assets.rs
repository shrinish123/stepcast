//! What a report writes into its page besides its data: scripts, styles and
//! the icon font. They are built into the binary; while working on them,
//! `stepcast report` reads them from a checkout's `templates` folder instead
//! (see [`TEMPLATES_VAR`]), so a change shows without a rebuild. The markup,
//! `report.html`, is compiled in by askama either way.

use super::view;
use anyhow::{Context, Result};
use std::borrow::Cow;
use std::path::Path;

/// Names the `templates` folder `stepcast report` reads the page's files from.
pub const TEMPLATES_VAR: &str = "STEPCAST_TEMPLATES";

const SCRIPT: &str = "report.js";
const THEME_SCRIPT: &str = "theme.js";
const PANELS_SCRIPT: &str = "panels.js";
const PANELS_STYLE: &str = "panels.css";
const REPORT_STYLE: &str = "report.css";
const PLAYER_SCRIPT: &str = "replay.js";
const AGENT_SCRIPT: &str = "agent.js";
const RRWEB_REPLAY: &str = "vendor/rrweb/replay.min.js";
const RRWEB_STYLE: &str = "vendor/rrweb/replay.min.css";
const ICONS: &str = "vendor/fonts/icons.woff2";

/// The files read from the folder, relative to it: what `--watch` watches.
pub const TEMPLATE_FILES: [&str; 10] = [
    SCRIPT,
    THEME_SCRIPT,
    PANELS_SCRIPT,
    PANELS_STYLE,
    REPORT_STYLE,
    PLAYER_SCRIPT,
    AGENT_SCRIPT,
    RRWEB_REPLAY,
    RRWEB_STYLE,
    ICONS,
];

pub(super) struct Assets {
    pub script: Cow<'static, str>,
    pub theme_script: Cow<'static, str>,
    pub panels_script: Cow<'static, str>,
    pub panels_style: Cow<'static, str>,
    pub report_style: Cow<'static, str>,
    pub player_script: Cow<'static, str>,
    pub agent_script: Cow<'static, str>,
    pub rrweb_replay: Cow<'static, str>,
    pub rrweb_style: Cow<'static, str>,
    /// The `@font-face` rules of the icon font.
    pub font_faces: Cow<'static, str>,
}

/// The ones built into the binary.
impl Default for Assets {
    fn default() -> Self {
        Self {
            script: view::SCRIPT.into(),
            theme_script: view::THEME_SCRIPT.into(),
            panels_script: view::PANELS_SCRIPT.into(),
            panels_style: view::PANELS_STYLE.into(),
            report_style: view::REPORT_STYLE.into(),
            player_script: view::PLAYER_SCRIPT.into(),
            agent_script: view::AGENT_SCRIPT.into(),
            rrweb_replay: view::RRWEB_REPLAY.into(),
            rrweb_style: view::RRWEB_STYLE.into(),
            font_faces: view::FONT_FACES.as_str().into(),
        }
    }
}

impl Assets {
    /// Reads every file from `dir`; one that is missing is an error, not a
    /// silent fall back to the built-in one.
    pub fn read(dir: &Path) -> Result<Self> {
        let bytes = |name: &str| {
            let path = dir.join(name);
            std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
        };
        let text = |name: &str| -> Result<Cow<'static, str>> {
            let text = String::from_utf8(bytes(name)?)
                .with_context(|| format!("{} is not UTF-8", dir.join(name).display()))?;
            Ok(text.into())
        };
        Ok(Self {
            script: text(SCRIPT)?,
            theme_script: text(THEME_SCRIPT)?,
            panels_script: text(PANELS_SCRIPT)?,
            panels_style: text(PANELS_STYLE)?,
            report_style: text(REPORT_STYLE)?,
            player_script: text(PLAYER_SCRIPT)?,
            agent_script: text(AGENT_SCRIPT)?,
            rrweb_replay: text(RRWEB_REPLAY)?,
            rrweb_style: text(RRWEB_STYLE)?,
            font_faces: view::font_face_rules(&bytes(ICONS)?).into(),
        })
    }
}
