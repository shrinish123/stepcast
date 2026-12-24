//! The video of a session's tab, saved as `video.webm` in its folder.
//!
//! The extension records the tab with `MediaRecorder` and sends the WebM a
//! piece at a time, as it is encoded; each piece is appended here as it
//! comes, so a host that is killed keeps everything up to the last piece.
//! Pieces are numbered: one that went missing would corrupt the rest of the
//! file, so the video stops there instead. A video has its own size limit,
//! apart from the session's: when it is reached the video stops, and the
//! rest of the session is still recorded.
//!
//! Pixels cannot be redacted. What the video shows is what was on screen;
//! the report and the popup say so.

use super::log;
use anyhow::{Context, Result, bail};
use base64::Engine;
use std::fs::File;
use std::io::Write;
use std::path::Path;

/// The video file, inside the session folder.
pub const VIDEO_FILE: &str = "video.webm";

/// The most a session's video may take on disk. The extension encodes at
/// most about 1 Mbit/s (7.5 MB a minute) and usually far less, as only
/// what changes on screen costs bytes: this holds at least half an hour,
/// and usually well over an hour.
pub const MAX_VIDEO_BYTES: u64 = 256 * 1024 * 1024;

/// Every WebM file starts with the EBML header's ID.
const WEBM_MAGIC: &[u8] = &[0x1A, 0x45, 0xDF, 0xA3];

/// The longest MIME type kept, e.g. `video/webm;codecs=vp9`.
const MAX_MIME: usize = 100;

/// Why the host stopped a video, as it is recorded and shown.
pub const REACHED_LIMIT: &str = "the video reached its size limit";
pub const PIECE_LOST: &str = "a piece of the video was lost";
/// The session ended while its video was still being recorded.
pub const SESSION_ENDED: &str = "the recording ended";

/// A video being written.
pub struct Video {
    file: File,
    bytes: u64,
    next_seq: u64,
    max_bytes: u64,
}

/// What became of a piece of video.
#[derive(Debug, PartialEq, Eq)]
pub enum Appended {
    Saved,
    /// The video stops here, for this reason: the piece was not saved, nor
    /// will any later one be.
    Stopped(&'static str),
}

impl Video {
    /// Creates `video.webm` in `dir`. It must not exist yet: a session has
    /// one video at most.
    pub fn create(dir: &Path, max_bytes: u64) -> Result<Self> {
        let path = dir.join(VIDEO_FILE);
        let file = File::create_new(&path).with_context(|| format!("creating {VIDEO_FILE}"))?;
        Ok(Self {
            file,
            bytes: 0,
            next_seq: 0,
            max_bytes,
        })
    }

    /// Bytes saved so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Appends piece `seq`, base64 `data`. A piece that cannot be decoded,
    /// or a first piece that is not WebM, is an error and saves nothing;
    /// the video goes on, as the next piece may still fit.
    pub fn append(&mut self, seq: u64, data: &str) -> Result<Appended> {
        if seq != self.next_seq {
            return Ok(Appended::Stopped(PIECE_LOST));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .context("decoding a piece of video")?;
        if self.bytes == 0 && !bytes.starts_with(WEBM_MAGIC) {
            bail!("the video is not WebM");
        }
        if self.bytes.saturating_add(bytes.len() as u64) > self.max_bytes {
            return Ok(Appended::Stopped(REACHED_LIMIT));
        }
        self.file
            .write_all(&bytes)
            .with_context(|| format!("writing {VIDEO_FILE}"))?;
        self.next_seq += 1;
        self.bytes += bytes.len() as u64;
        Ok(Appended::Saved)
    }

    /// Writes the file to disk and returns the bytes it holds. A failure is
    /// logged, not returned: what was written is still worth keeping.
    pub fn finish(self) -> u64 {
        if let Err(err) = self.file.sync_all() {
            log::info(&format!("error writing {VIDEO_FILE}: {err}"));
        }
        self.bytes
    }
}

/// A MIME type from the extension, if it is a WebM video type of a sane
/// length made of the characters such types use; `video/webm` otherwise.
pub fn checked_mime(mime: &str) -> String {
    let plain = mime.len() <= MAX_MIME
        && mime.starts_with("video/webm")
        && mime
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | ';' | '=' | ',' | '.' | '-' | ' ' | '"'));
    if plain {
        mime.to_string()
    } else {
        "video/webm".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// The start of a WebM file, then some more bytes.
    fn first_piece() -> String {
        b64(&[0x1A, 0x45, 0xDF, 0xA3, 1, 2, 3, 4])
    }

    #[test]
    fn pieces_are_appended_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let mut video = Video::create(tmp.path(), MAX_VIDEO_BYTES).unwrap();
        assert_eq!(video.append(0, &first_piece()).unwrap(), Appended::Saved);
        assert_eq!(video.append(1, &b64(b"more")).unwrap(), Appended::Saved);
        assert_eq!(video.finish(), 12);
        let saved = fs::read(tmp.path().join(VIDEO_FILE)).unwrap();
        assert_eq!(&saved[..4], WEBM_MAGIC);
        assert_eq!(&saved[8..], b"more");
    }

    #[test]
    fn a_missing_piece_stops_the_video() {
        let tmp = tempfile::tempdir().unwrap();
        let mut video = Video::create(tmp.path(), MAX_VIDEO_BYTES).unwrap();
        video.append(0, &first_piece()).unwrap();
        assert_eq!(
            video.append(2, &b64(b"skipped one")).unwrap(),
            Appended::Stopped(PIECE_LOST)
        );
        assert_eq!(video.bytes(), 8);
    }

    #[test]
    fn the_size_limit_keeps_whole_pieces() {
        let tmp = tempfile::tempdir().unwrap();
        let mut video = Video::create(tmp.path(), 10).unwrap();
        video.append(0, &first_piece()).unwrap();
        assert_eq!(
            video.append(1, &b64(b"abc")).unwrap(),
            Appended::Stopped(REACHED_LIMIT)
        );
        assert_eq!(video.finish(), 8);
        assert_eq!(fs::read(tmp.path().join(VIDEO_FILE)).unwrap().len(), 8);
    }

    #[test]
    fn a_video_that_is_not_webm_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut video = Video::create(tmp.path(), MAX_VIDEO_BYTES).unwrap();
        assert!(video.append(0, &b64(b"<html>")).is_err());
        assert!(video.append(0, "not base64!").is_err());
        // Nothing was saved, so the first piece is still awaited.
        assert_eq!(video.append(0, &first_piece()).unwrap(), Appended::Saved);
    }

    #[test]
    fn a_session_has_one_video_file() {
        let tmp = tempfile::tempdir().unwrap();
        Video::create(tmp.path(), MAX_VIDEO_BYTES).unwrap();
        assert!(Video::create(tmp.path(), MAX_VIDEO_BYTES).is_err());
    }

    #[test]
    fn odd_mime_types_become_plain_webm() {
        assert_eq!(checked_mime("video/webm;codecs=vp9"), "video/webm;codecs=vp9");
        assert_eq!(
            checked_mime("video/webm; codecs=\"vp8\""),
            "video/webm; codecs=\"vp8\""
        );
        for odd in [
            "text/html",
            "video/webm<script>",
            "",
            &format!("video/webm;{}", "x".repeat(200)),
        ] {
            assert_eq!(checked_mime(odd), "video/webm", "{odd:?}");
        }
    }
}
