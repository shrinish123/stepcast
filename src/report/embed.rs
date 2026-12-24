//! Screenshots embedded in the report as `data:` URLs.
//!
//! A long session can hold hundreds of screenshots, so they are not loaded up
//! front: each one is read and base64-encoded only while the page is written,
//! straight into the output file.

use askama::filters::HtmlSafe;
use base64::display::Base64Display;
use base64::engine::general_purpose::STANDARD;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// The folder screenshots are saved in, inside the session folder.
const SHOTS_DIR: &str = "shots";

/// Finds the screenshots of one session folder.
pub struct Screenshots<'a> {
    session_dir: &'a Path,
}

impl<'a> Screenshots<'a> {
    pub fn new(session_dir: &'a Path) -> Self {
        Self { session_dir }
    }

    /// The screenshot a record names, if it is a JPEG directly inside
    /// `shots/` and still on disk. Anything else in a record is ignored, so a
    /// tampered events file cannot pull other files into a shared report.
    pub fn get(&self, file: &str) -> Option<Jpeg> {
        let relative = Path::new(file);
        let mut components = relative.components();
        let inside_shots = matches!(components.next(), Some(Component::Normal(dir)) if dir == SHOTS_DIR)
            && matches!(components.next(), Some(Component::Normal(_)))
            && components.next().is_none()
            && relative.extension().is_some_and(|ext| ext == "jpg");
        if !inside_shots {
            return None;
        }
        let path = self.session_dir.join(relative);
        // Only regular files: a link could point anywhere.
        let meta = fs::symlink_metadata(&path).ok()?;
        meta.file_type().is_file().then_some(Jpeg {
            path,
            size: meta.len(),
        })
    }
}

/// A JPEG on disk that displays as its `data:` URL.
#[derive(Debug, Clone, PartialEq)]
pub struct Jpeg {
    path: PathBuf,
    size: u64,
}

impl Jpeg {
    /// Bytes on disk, before base64 makes them a third larger.
    pub fn size(&self) -> u64 {
        self.size
    }
}

impl Jpeg {
    /// Where the screenshot is on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl fmt::Display for Jpeg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Screenshots::get` saw the file; if it vanished since, rendering fails
        // rather than writing a broken image.
        let bytes = fs::read(&self.path).map_err(|_| fmt::Error)?;
        write!(
            f,
            "data:image/jpeg;base64,{}",
            Base64Display::new(&bytes, &STANDARD)
        )
    }
}

/// The output is a fixed prefix and the base64 alphabet (`A-Za-z0-9+/=`),
/// none of which HTML escapes, so askama can skip escaping it.
impl HtmlSafe for Jpeg {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeds_only_regular_jpegs_inside_shots() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir_all(dir.join("shots/nested")).unwrap();
        fs::write(dir.join("shots/0001.jpg"), [0xff, 0xd8, 0xff]).unwrap();
        fs::write(dir.join("shots/nested/0002.jpg"), [0xff]).unwrap();
        fs::write(dir.join("shots/notes.txt"), "x").unwrap();
        fs::write(dir.join("secret.jpg"), "x").unwrap();
        std::os::unix::fs::symlink(dir.join("secret.jpg"), dir.join("shots/link.jpg")).unwrap();

        let shots = Screenshots::new(dir);
        let jpeg = shots.get("shots/0001.jpg").expect("a saved screenshot");
        assert_eq!(jpeg.to_string(), "data:image/jpeg;base64,/9j/");
        assert_eq!(jpeg.size(), 3);
        for bad in [
            "shots/missing.jpg",
            "shots/nested/0002.jpg",
            "shots/notes.txt",
            "shots/../secret.jpg",
            "secret.jpg",
            "/etc/hosts",
            "shots/link.jpg",
            "shots",
            "",
        ] {
            assert!(shots.get(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_vanished_file_fails_to_render() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("shots")).unwrap();
        fs::write(tmp.path().join("shots/0001.jpg"), [0xff]).unwrap();
        let jpeg = Screenshots::new(tmp.path()).get("shots/0001.jpg").unwrap();
        fs::remove_file(tmp.path().join("shots/0001.jpg")).unwrap();
        assert!(fmt::write(&mut String::new(), format_args!("{jpeg}")).is_err());
    }
}
