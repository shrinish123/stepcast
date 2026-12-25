//! Images in the replay without their metadata: what a camera, an editor or
//! a page script wrote into the file besides the picture (EXIF with places
//! and serial numbers, XMP, comments, text chunks) is left out, and so is
//! anything after the end of the image. Each format is read by its own
//! structure; a file that does not read as one is dropped.
//!
//! - PNG keeps its header, palette, transparency, image data and end, its
//!   colour chunks (`gAMA`, `cHRM`, `sRGB`, `iCCP`, `sBIT`) and its animation
//!   chunks (`acTL`, `fcTL`, `fdAT`).
//! - JPEG loses its `APP1` (EXIF, XMP) and `APP13` (IPTC) segments and its
//!   comments.
//! - GIF loses its comment and plain-text extensions and its application
//!   extensions but the `NETSCAPE2.0` loop count.
//! - WebP loses its `EXIF` and `XMP ` chunks, and says so in its header.

/// `bytes` of an image of `mime` without its metadata; `None` when they do
/// not read as one. Formats other than these four come back as they are.
pub(super) fn without_metadata(bytes: &[u8], mime: &str) -> Option<Vec<u8>> {
    match mime {
        "image/png" => png(bytes),
        "image/jpeg" => jpeg(bytes),
        "image/gif" => gif(bytes),
        "image/webp" => webp(bytes),
        _ => Some(bytes.to_vec()),
    }
}

/// The PNG chunks kept.
const PNG_KEPT: [&[u8; 4]; 13] = [
    b"IHDR", b"PLTE", b"tRNS", b"IDAT", b"IEND", b"gAMA", b"cHRM", b"sRGB", b"iCCP", b"sBIT", b"acTL",
    b"fcTL", b"fdAT",
];

fn png(bytes: &[u8]) -> Option<Vec<u8>> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) {
        return None;
    }
    let mut out = SIGNATURE.to_vec();
    let mut at = SIGNATURE.len();
    loop {
        let header = bytes.get(at..at + 8)?;
        let length = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let kind: &[u8; 4] = header[4..8].try_into().ok()?;
        let end = at.checked_add(12)?.checked_add(length)?;
        let chunk = bytes.get(at..end)?;
        if PNG_KEPT.contains(&kind) {
            out.extend_from_slice(chunk);
        }
        at = end;
        if kind == b"IEND" {
            return Some(out);
        }
    }
}

fn jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut out = vec![0xff, 0xd8];
    let mut at = 2;
    loop {
        // Fill bytes before a marker.
        while bytes.get(at) == Some(&0xff) && bytes.get(at + 1) == Some(&0xff) {
            at += 1;
        }
        if bytes.get(at) != Some(&0xff) {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        match marker {
            0xd9 => {
                out.extend_from_slice(&[0xff, 0xd9]);
                return Some(out);
            }
            // Markers without a length.
            0x01 | 0xd0..=0xd7 => {
                out.extend_from_slice(&bytes[at..at + 2]);
                at += 2;
                continue;
            }
            _ => {}
        }
        let length = u16::from_be_bytes(bytes.get(at + 2..at + 4)?.try_into().ok()?) as usize;
        if length < 2 {
            return None;
        }
        let end = at + 2 + length;
        let segment = bytes.get(at..end)?;
        if !matches!(marker, 0xe1 | 0xed | 0xfe) {
            out.extend_from_slice(segment);
        }
        at = end;
        if marker == 0xda {
            // Entropy-coded data, up to the next marker that is not a
            // stuffed byte or a restart.
            let start = at;
            loop {
                let next = at + bytes.get(at..)?.iter().position(|b| *b == 0xff)?;
                match *bytes.get(next + 1)? {
                    0x00 | 0xd0..=0xd7 => at = next + 2,
                    _ => {
                        at = next;
                        break;
                    }
                }
            }
            out.extend_from_slice(&bytes[start..at]);
        }
    }
}

fn gif(bytes: &[u8]) -> Option<Vec<u8>> {
    if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    let flags = *bytes.get(10)?;
    let mut at = 13;
    if flags & 0x80 != 0 {
        at += 3 << ((flags & 0x07) + 1);
    }
    let mut out = bytes.get(..at)?.to_vec();
    // A run of sub-blocks, from `at`; returns where it ends.
    let blocks = |mut at: usize| -> Option<usize> {
        loop {
            let size = *bytes.get(at)? as usize;
            at += 1 + size;
            if size == 0 {
                return Some(at);
            }
        }
    };
    loop {
        match *bytes.get(at)? {
            0x3b => {
                out.push(0x3b);
                return Some(out);
            }
            0x21 => {
                let label = *bytes.get(at + 1)?;
                let end = blocks(at + 2)?;
                let keep = match label {
                    0xf9 => true,
                    0xff => bytes.get(at + 2..at + 14) == Some(b"\x0bNETSCAPE2.0"),
                    _ => false,
                };
                if keep {
                    out.extend_from_slice(bytes.get(at..end)?);
                }
                at = end;
            }
            0x2c => {
                let descriptor_end = at + 10;
                let local = *bytes.get(at + 9)?;
                let mut end = descriptor_end;
                if local & 0x80 != 0 {
                    end += 3 << ((local & 0x07) + 1);
                }
                // The LZW code size, then the data.
                let end = blocks(end + 1)?;
                out.extend_from_slice(bytes.get(at..end)?);
                at = end;
            }
            _ => return None,
        }
    }
}

fn webp(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let size = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let end = 8usize.checked_add(size)?.min(bytes.len());
    let mut chunks = Vec::new();
    let mut at = 12;
    while at + 8 <= end {
        let kind: [u8; 4] = bytes[at..at + 4].try_into().ok()?;
        let length = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().ok()?) as usize;
        let padded = length + (length & 1);
        let chunk_end = at.checked_add(8)?.checked_add(padded)?;
        let chunk = bytes.get(at..chunk_end.min(end))?;
        if &kind != b"EXIF" && &kind != b"XMP " {
            let mut chunk = chunk.to_vec();
            // VP8X says which chunks follow: no EXIF, no XMP now.
            if &kind == b"VP8X" && chunk.len() > 8 {
                chunk[8] &= !0x0c;
            }
            chunks.extend_from_slice(&chunk);
        }
        at = chunk_end;
    }
    let mut out = Vec::with_capacity(12 + chunks.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&u32::try_from(4 + chunks.len()).ok()?.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&chunks);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out
    }

    #[test]
    fn png_loses_its_text_and_what_follows_its_end() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, data) in [
            (b"IHDR", &b"0123456789ABC"[..]),
            (b"tEXt", b"Comment\0api_key=SECRETPNG1"),
            (b"iTXt", b"XML:com.adobe.xmp\0\0\0\0\0SECRETPNG2"),
            (b"eXIf", b"MM\0*SECRETPNG3"),
            (b"gAMA", b"\0\0\xb1\x8f"),
            (b"IDAT", b"pixels"),
            (b"IEND", b""),
        ] {
            png.extend(png_chunk(kind, data));
        }
        png.extend_from_slice(b"SECRETPNG4 after the end");
        let out = without_metadata(&png, "image/png").unwrap();
        let text = String::from_utf8_lossy(&out);
        for secret in ["SECRETPNG1", "SECRETPNG2", "SECRETPNG3", "SECRETPNG4"] {
            assert!(!text.contains(secret), "{text}");
        }
        for kept in ["IHDR", "gAMA", "IDAT", "IEND", "pixels"] {
            assert!(text.contains(kept), "{kept}");
        }
        assert_eq!(
            without_metadata(b"\x89PNG\r\n\x1a\n\0\0\0\x05IHDR", "image/png"),
            None,
            "cut short"
        );
    }

    #[test]
    fn jpeg_loses_exif_iptc_comments_and_what_follows_its_end() {
        let segment = |marker: u8, data: &[u8]| {
            let mut out = vec![0xff, marker];
            out.extend_from_slice(&((data.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(data);
            out
        };
        let mut jpeg = vec![0xff, 0xd8];
        jpeg.extend(segment(0xe0, b"JFIF\0\x01\x01"));
        jpeg.extend(segment(0xe1, b"Exif\0\0SECRETJPG1"));
        jpeg.extend(segment(0xed, b"Photoshop 3.0\0SECRETJPG2"));
        jpeg.extend(segment(0xfe, b"SECRETJPG3"));
        jpeg.extend(segment(0xdb, b"quant"));
        jpeg.extend(segment(0xda, b"\x01\x01\0"));
        jpeg.extend_from_slice(b"entropy\xff\x00data\xff\xd0more");
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        jpeg.extend_from_slice(b"SECRETJPG4");
        let out = without_metadata(&jpeg, "image/jpeg").unwrap();
        let text = String::from_utf8_lossy(&out);
        for secret in ["SECRETJPG1", "SECRETJPG2", "SECRETJPG3", "SECRETJPG4"] {
            assert!(!text.contains(secret), "{text}");
        }
        for kept in ["JFIF", "quant", "entropy", "more"] {
            assert!(text.contains(kept), "{kept}");
        }
        assert!(out.ends_with(&[0xff, 0xd9]));
    }

    #[test]
    fn gif_loses_comments_and_application_data_but_its_loop_count() {
        let mut gif = b"GIF89a\x01\0\x01\0\0\0\0".to_vec();
        gif.extend_from_slice(b"\x21\xfe\x0aSECRETGIF1\0");
        gif.extend_from_slice(b"\x21\xff\x0bXMP DataXMP\x0aSECRETGIF2\0");
        gif.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\0\0\0");
        gif.extend_from_slice(b"\x21\xf9\x04\0\0\0\0\0");
        gif.extend_from_slice(b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0");
        gif.extend_from_slice(b"\x3bSECRETGIF3");
        let out = without_metadata(&gif, "image/gif").unwrap();
        let text = String::from_utf8_lossy(&out);
        for secret in ["SECRETGIF1", "SECRETGIF2", "SECRETGIF3"] {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(text.contains("NETSCAPE2.0"));
        assert!(out.ends_with(b"\x3b"));
    }

    #[test]
    fn webp_loses_exif_and_xmp() {
        let chunk = |kind: &[u8; 4], data: &[u8]| {
            let mut out = kind.to_vec();
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            if data.len() % 2 == 1 {
                out.push(0);
            }
            out
        };
        let mut body = chunk(b"VP8X", &[0x0c, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        body.extend(chunk(b"VP8 ", b"frame"));
        body.extend(chunk(b"EXIF", b"SECRETWEBP1"));
        body.extend(chunk(b"XMP ", b"SECRETWEBP2"));
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend(body);
        let out = without_metadata(&webp, "image/webp").unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("SECRETWEBP") && text.contains("frame"), "{text}");
        assert_eq!(out[20] & 0x0c, 0, "VP8X no longer says EXIF or XMP follow");
        assert_eq!(
            u32::from_le_bytes(out[4..8].try_into().unwrap()) as usize,
            out.len() - 8
        );
    }
}
