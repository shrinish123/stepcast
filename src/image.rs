//! The picture formats screenshots are saved in. The extension sends WebP,
//! or JPEG where the browser cannot encode WebP; sessions recorded before
//! WebP have only JPEGs. A screenshot's file name ends in its format's
//! extension, so readers know the format without opening the file.

use std::path::Path;

/// A screenshot's format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Webp,
}

impl ImageFormat {
    /// Every format, for messages that list them.
    pub const ALL: [ImageFormat; 2] = [ImageFormat::Webp, ImageFormat::Jpeg];

    /// The format of a picture by its first bytes: a JPEG starts with an SOI
    /// marker, a WebP is a RIFF file of form `WEBP`.
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(Self::Jpeg)
        } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
            Some(Self::Webp)
        } else {
            None
        }
    }

    /// The format a screenshot file is in, by its extension.
    pub fn of_file(path: &Path) -> Option<Self> {
        let extension = path.extension()?;
        Self::ALL
            .into_iter()
            .find(|format| extension == format.extension())
    }

    /// The extension of its files, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    /// Its name in messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Webp => "WebP",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_told_by_their_first_bytes() {
        assert_eq!(
            ImageFormat::sniff(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(
            ImageFormat::sniff(b"RIFF\x24\0\0\0WEBPVP8 "),
            Some(ImageFormat::Webp)
        );
        for other in [
            &b""[..],
            b"\xFF\xD8",
            b"RIFF\x24\0\0\0WAVEfmt ",
            b"RIFF\x24\0\0\0WEB",
            b"\x89PNG\r\n\x1a\n",
            b"<html>",
        ] {
            assert_eq!(ImageFormat::sniff(other), None, "{other:?}");
        }
    }

    #[test]
    fn file_names_carry_the_format() {
        for format in ImageFormat::ALL {
            let name = format!("shots/0001.{}", format.extension());
            assert_eq!(ImageFormat::of_file(Path::new(&name)), Some(format));
        }
        assert_eq!(ImageFormat::Webp.mime_type(), "image/webp");
        assert_eq!(ImageFormat::Jpeg.mime_type(), "image/jpeg");
        for other in ["shots/0001.png", "shots/0001", "shots/0001.JPG", "shots/webp"] {
            assert_eq!(ImageFormat::of_file(Path::new(other)), None, "{other}");
        }
    }
}
