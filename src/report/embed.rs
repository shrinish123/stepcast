//! Screenshots and the video embedded in the report as `data:` URLs.
//!
//! A long session can hold hundreds of screenshots, so they are not loaded up
//! front: each one is read and base64-encoded only while the page is written,
//! straight into the output file. The video is read the same way, once.

use crate::host::files::open_regular;
use crate::host::video::VIDEO_FILE;
use crate::image::ImageFormat;
use askama::filters::HtmlSafe;
use base64::display::Base64Display;
use base64::engine::general_purpose::STANDARD;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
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

    /// The screenshot a record names, if it is a WebP or a JPEG (by its
    /// extension) directly inside `shots/` and still on disk. Anything else
    /// in a record is ignored, so a tampered events file cannot pull other
    /// files into a shared report.
    pub fn get(&self, file: &str) -> Option<Image> {
        let relative = Path::new(file);
        let mut components = relative.components();
        let inside_shots = matches!(components.next(), Some(Component::Normal(dir)) if dir == SHOTS_DIR)
            && matches!(components.next(), Some(Component::Normal(_)))
            && components.next().is_none();
        // Nor through a link put in place of `shots/` itself.
        let shots = fs::symlink_metadata(self.session_dir.join(SHOTS_DIR));
        if !inside_shots || !shots.is_ok_and(|meta| meta.is_dir()) {
            return None;
        }
        let format = ImageFormat::of_file(relative)?;
        let path = self.session_dir.join(relative);
        // Only regular files: a link could point anywhere. One that cannot
        // be opened is as good as missing.
        let meta = fs::symlink_metadata(&path).ok()?;
        (meta.file_type().is_file() && open_regular(&path).is_ok()).then_some(Image {
            path,
            format,
            size: meta.len(),
        })
    }
}

/// Stands in for a screenshot that could not be read.
const MISSING_PICTURE: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='320' height='200'>\
    <rect width='320' height='200' fill='#e9e7e2'/>\
    <text x='160' y='105' fill='#4d4d4d' font-family='sans-serif' font-size='16' text-anchor='middle'>\
    Screenshot missing</text></svg>";

/// The bytes of `path`, only if it is still a regular file: it was checked
/// when it was found, and may have been swapped for a link since.
fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A screenshot on disk that displays as its `data:` URL.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    path: PathBuf,
    format: ImageFormat,
    size: u64,
}

impl Image {
    /// Bytes on disk, before base64 makes them a third larger.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Where the screenshot is on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the file, refusing a link put in its place since it was found.
    pub fn open(&self) -> io::Result<File> {
        open_regular(&self.path)
    }

    /// Its format, as its file name says.
    pub fn format(&self) -> ImageFormat {
        self.format
    }
}

impl fmt::Display for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Screenshots::get` opened the file. Should it be gone, unreadable or a
        // link by now, the picture says so: one screenshot must not fail the report.
        let (mime, bytes) = match read_regular(&self.path) {
            Ok(bytes) => (self.format.mime_type(), bytes),
            Err(_) => ("image/svg+xml", MISSING_PICTURE.as_bytes().to_vec()),
        };
        write!(f, "data:{mime};base64,{}", Base64Display::new(&bytes, &STANDARD))
    }
}

/// The output is a fixed prefix and the base64 alphabet (`A-Za-z0-9+/=`),
/// none of which HTML escapes, so askama can skip escaping it.
impl HtmlSafe for Image {}

/// The video a record names, if it is [`VIDEO_FILE`] directly inside the
/// session folder, a regular file and not empty. Any other name in a record
/// is ignored, so a tampered events file cannot pull another file into a
/// shared report.
pub fn video(session_dir: &Path, file: &str) -> Option<Webm> {
    if file != VIDEO_FILE {
        return None;
    }
    let path = session_dir.join(VIDEO_FILE);
    let meta = fs::symlink_metadata(&path).ok()?;
    (meta.file_type().is_file() && meta.len() > 0 && open_regular(&path).is_ok()).then_some(Webm {
        path,
        size: meta.len(),
    })
}

/// A WebM video on disk that displays as its `data:` URL.
#[derive(Debug, Clone, PartialEq)]
pub struct Webm {
    path: PathBuf,
    size: u64,
}

impl Webm {
    /// Bytes on disk, before base64 makes them a third larger.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The file's name, for a report that plays it from beside itself.
    pub fn file_name(&self) -> &'static str {
        VIDEO_FILE
    }
}

impl fmt::Display for Webm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Streamed: a video can be up to 256 MiB, too much to hold at once.
        let file = open_regular(&self.path).map_err(|_| fmt::Error)?;
        f.write_str("data:video/webm;base64,")?;
        write_base64(f, file, VIDEO_CHUNK)
    }
}

/// How much of the video is read and encoded at a time: a multiple of 3
/// bytes, so that each piece encodes to base64 without padding and the
/// pieces join into the encoding of the whole.
const VIDEO_CHUNK: usize = 3 * 64 * 1024;

/// Writes `reader`'s bytes to `f` as base64, `chunk` bytes (a multiple of
/// 3) at a time. Each piece is filled before it is encoded, short reads and
/// all, so only the last can be shorter and carry padding.
fn write_base64(f: &mut impl fmt::Write, mut reader: impl Read, chunk: usize) -> fmt::Result {
    debug_assert!(chunk > 0 && chunk.is_multiple_of(3));
    let mut buf = vec![0; chunk];
    loop {
        let mut filled = 0;
        while filled < chunk {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(fmt::Error),
            }
        }
        if filled > 0 {
            write!(f, "{}", Base64Display::new(&buf[..filled], &STANDARD))?;
        }
        if filled < chunk {
            return Ok(());
        }
    }
}

/// As for [`Image`]: a fixed prefix and the base64 alphabet.
impl HtmlSafe for Webm {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeds_only_regular_screenshots_inside_shots() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir_all(dir.join("shots/nested")).unwrap();
        fs::write(dir.join("shots/0001.jpg"), [0xff, 0xd8, 0xff]).unwrap();
        fs::write(dir.join("shots/0002.webp"), b"RIFF\x04\0\0\0WEBP").unwrap();
        fs::write(dir.join("shots/0003.png"), b"\x89PNG").unwrap();
        fs::write(dir.join("shots/nested/0002.jpg"), [0xff]).unwrap();
        fs::write(dir.join("shots/notes.txt"), "x").unwrap();
        fs::write(dir.join("secret.jpg"), "x").unwrap();
        std::os::unix::fs::symlink(dir.join("secret.jpg"), dir.join("shots/link.jpg")).unwrap();

        let shots = Screenshots::new(dir);
        let jpeg = shots.get("shots/0001.jpg").expect("a saved screenshot");
        assert_eq!(jpeg.to_string(), "data:image/jpeg;base64,/9j/");
        assert_eq!(jpeg.size(), 3);
        assert_eq!(jpeg.format(), ImageFormat::Jpeg);
        let webp = shots.get("shots/0002.webp").expect("a saved WebP");
        assert_eq!(webp.to_string(), "data:image/webp;base64,UklGRgQAAABXRUJQ");
        assert_eq!(webp.format(), ImageFormat::Webp);
        for bad in [
            "shots/0003.png",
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
    fn embeds_only_the_session_video() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(video(dir, VIDEO_FILE).is_none(), "not recorded");
        fs::write(dir.join(VIDEO_FILE), []).unwrap();
        assert!(video(dir, VIDEO_FILE).is_none(), "empty");
        fs::write(dir.join(VIDEO_FILE), [0x1a, 0x45, 0xdf]).unwrap();
        let webm = video(dir, VIDEO_FILE).expect("a saved video");
        assert_eq!(webm.to_string(), "data:video/webm;base64,GkXf");
        assert_eq!(webm.size(), 3);
        fs::write(dir.join("secret.webm"), "x").unwrap();
        for bad in ["secret.webm", "../video.webm", "/etc/hosts", "shots/0001.jpg", ""] {
            assert!(video(dir, bad).is_none(), "{bad:?}");
        }
        fs::remove_file(dir.join(VIDEO_FILE)).unwrap();
        std::os::unix::fs::symlink(dir.join("secret.webm"), dir.join(VIDEO_FILE)).unwrap();
        assert!(video(dir, VIDEO_FILE).is_none(), "a link");
    }

    /// Hands out at most `step` bytes a read, as a pipe or a slow disk might.
    struct Trickle<'a> {
        bytes: &'a [u8],
        step: usize,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.step.min(buf.len()).min(self.bytes.len());
            buf[..n].copy_from_slice(&self.bytes[..n]);
            self.bytes = &self.bytes[n..];
            Ok(n)
        }
    }

    #[test]
    fn a_video_encoded_in_pieces_is_the_encoding_of_the_whole() {
        let bytes: Vec<u8> = (0..1000u32).map(|i| (i * 7 % 251) as u8).collect();
        for len in [0, 1, 2, 3, 4, 299, 300, 1000] {
            let bytes = &bytes[..len];
            let whole = Base64Display::new(bytes, &STANDARD).to_string();
            for (chunk, step) in [(3, 1), (3, 2), (6, 4), (30, 7), (300, 1000)] {
                let mut out = String::new();
                write_base64(&mut out, Trickle { bytes, step }, chunk).unwrap();
                assert_eq!(out, whole, "{len} bytes, pieces of {chunk}, reads of {step}");
            }
        }
        // And through the file, larger than one piece.
        let tmp = tempfile::tempdir().unwrap();
        let big: Vec<u8> = bytes.iter().copied().cycle().take(VIDEO_CHUNK * 2 + 1).collect();
        fs::write(tmp.path().join(VIDEO_FILE), &big).unwrap();
        let webm = video(tmp.path(), VIDEO_FILE).unwrap();
        let url = webm.to_string();
        assert_eq!(
            url.strip_prefix("data:video/webm;base64,").unwrap(),
            Base64Display::new(&big, &STANDARD).to_string()
        );
    }

    #[test]
    fn a_file_swapped_for_a_link_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir_all(dir.join("shots")).unwrap();
        fs::write(dir.join("shots/0001.jpg"), [0xff]).unwrap();
        fs::write(dir.join(VIDEO_FILE), [0x1a]).unwrap();
        fs::write(dir.join("secret"), "secret").unwrap();
        let jpeg = Screenshots::new(dir).get("shots/0001.jpg").unwrap();
        let webm = video(dir, VIDEO_FILE).unwrap();
        for file in ["shots/0001.jpg", VIDEO_FILE] {
            fs::remove_file(dir.join(file)).unwrap();
            std::os::unix::fs::symlink(dir.join("secret"), dir.join(file)).unwrap();
        }
        assert!(jpeg.open().is_err());
        // The link is not followed: the picture says it is missing.
        assert!(jpeg.to_string().starts_with("data:image/svg+xml;base64,"));
        assert!(fmt::write(&mut String::new(), format_args!("{webm}")).is_err());
    }

    #[test]
    fn a_vanished_file_renders_as_missing() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("shots")).unwrap();
        fs::write(tmp.path().join("shots/0001.jpg"), [0xff]).unwrap();
        let jpeg = Screenshots::new(tmp.path()).get("shots/0001.jpg").unwrap();
        fs::remove_file(tmp.path().join("shots/0001.jpg")).unwrap();
        let url = jpeg.to_string();
        let data = url
            .strip_prefix("data:image/svg+xml;base64,")
            .expect("a placeholder");
        let svg = base64::Engine::decode(&STANDARD, data).unwrap();
        assert!(String::from_utf8(svg).unwrap().contains("Screenshot missing"));
    }
}
