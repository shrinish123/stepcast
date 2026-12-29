//! Images in the replay with only what draws them: what a camera, an editor
//! or a page script wrote into the file besides the picture (EXIF with
//! places and serial numbers, XMP, comments, text chunks, thumbnails) is
//! left out, and so is anything after the end of the image. Each format is
//! read by its own structure, and only the parts listed are kept; a file
//! that does not read as one is dropped.
//!
//! - PNG keeps its header, palette, transparency, image data and end, its
//!   colour chunks (`gAMA`, `cHRM`, `sRGB`, `sBIT`) and its animation chunks
//!   (`acTL`, `fcTL`, `fdAT`).
//! - JPEG keeps its frame, Huffman, quantization, restart, arithmetic-coding
//!   and scan segments, a JFIF `APP0` without a thumbnail and the `APP14`
//!   Adobe colour segment.
//! - GIF keeps its frames, their graphic control and the `NETSCAPE2.0` or
//!   `ANIMEXTS1.0` loop count.
//! - WebP keeps `VP8X`, `VP8 `, `VP8L`, `ALPH`, `ANIM` and `ANMF`, a frame
//!   with only its header and image chunks.
//! - AVIF (a still image) is kept only if every box in it is one that draws
//!   it: at the top `ftyp`, `meta` and `mdat` (`free` and `skip` are kept
//!   zeroed); in `meta` only `hdlr` (a `pict` handler, its name zeroed),
//!   `pitm`, `iloc`, `iinf`, `iref`, `iprp` and `idat`; items only of types
//!   `av01`, `grid`, `iden` and `iovl` (their names zeroed); properties only
//!   `ispe`, `pixi`, `av1C`, `colr` as `nclx`, `pasp`, `clap`, `irot`,
//!   `imir`, an alpha `auxC`, `a1op`, `lsel`, `a1lx`, `clli` and `mdcv`.
//!   Bytes are zeroed in place, as the item locations are offsets into the
//!   file. Anything else, or one that does not read as such, is dropped.
//!
//! No colour profile is kept (ICC profiles hold text of their own): a
//! wide-gamut image may show its colours a little off, as sRGB.
//!
//! A JPEG's or PNG's EXIF orientation, when it turns the picture, is written
//! back alone, so the image is drawn the way up it was.

/// `bytes` of an image of `mime` with only what draws it; `None` when they
/// do not read as one, or are of another format.
pub(super) fn without_metadata(bytes: &[u8], mime: &str) -> Option<Vec<u8>> {
    match mime {
        "image/png" => png(bytes),
        "image/jpeg" => jpeg(bytes),
        "image/gif" => gif(bytes),
        "image/webp" => webp(bytes),
        "image/avif" => avif(bytes),
        _ => None,
    }
}

/// The PNG chunks kept.
const PNG_KEPT: [&[u8; 4]; 12] = [
    b"IHDR", b"PLTE", b"tRNS", b"IDAT", b"IEND", b"gAMA", b"cHRM", b"sRGB", b"sBIT", b"acTL", b"fcTL",
    b"fdAT",
];

fn png(bytes: &[u8]) -> Option<Vec<u8>> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) {
        return None;
    }
    let mut out = SIGNATURE.to_vec();
    let mut at = SIGNATURE.len();
    let mut orientation = None;
    let mut written = false;
    // Chunks of a set size are kept once each (fcTL once per frame), so
    // repeats of them carry nothing.
    let mut seen: Vec<[u8; 4]> = Vec::new();
    let mut frame_since_control = true;
    let (mut colour_type, mut palette) = (None, 0);
    loop {
        let header = bytes.get(at..at + 8)?;
        let length = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let kind: &[u8; 4] = header[4..8].try_into().ok()?;
        let end = at.checked_add(12)?.checked_add(length)?;
        let chunk = bytes.get(at..end)?;
        if kind == b"eXIf" {
            orientation = orientation.or_else(|| exif_orientation(&chunk[8..8 + length]));
        }
        // eXIf comes before the image data.
        if kind == b"IDAT" && !written {
            written = true;
            if let Some(orientation) = orientation {
                out.extend(png_chunk(b"eXIf", &orientation_exif(orientation)));
            }
        }
        let once = matches!(
            kind,
            b"IHDR" | b"PLTE" | b"tRNS" | b"gAMA" | b"cHRM" | b"sRGB" | b"sBIT" | b"acTL"
        );
        let repeated = once && seen.contains(kind);
        let extra_control = kind == b"fcTL" && !frame_since_control;
        // Transparency of the length the colour type gives it.
        let transparency_fits = match colour_type {
            Some(0) => length == 2,
            Some(2) => length == 6,
            Some(3) => (1..=palette).contains(&length),
            _ => false,
        };
        if PNG_KEPT.contains(&kind) && !repeated && !extra_control && (kind != b"tRNS" || transparency_fits) {
            if once {
                seen.push(*kind);
            }
            match kind {
                b"IHDR" if length == 13 => colour_type = Some(chunk[17]),
                b"PLTE" => palette = length / 3,
                b"fcTL" => frame_since_control = false,
                b"IDAT" | b"fdAT" => frame_since_control = true,
                _ => {}
            }
            // Chunks of a set size hold nothing more.
            let fits = match kind {
                b"IHDR" => length == 13,
                b"gAMA" => length == 4,
                b"cHRM" => length == 32,
                b"sRGB" => length == 1,
                b"acTL" => length == 8,
                b"fcTL" => length == 26,
                b"sBIT" => (1..=4).contains(&length),
                b"PLTE" => length.is_multiple_of(3) && length <= 768,
                b"tRNS" => length <= 256,
                b"IEND" => length == 0,
                _ => true,
            };
            if !fits {
                return None;
            }
            out.extend_from_slice(chunk);
        }
        at = end;
        if kind == b"IEND" {
            return Some(out);
        }
    }
}

/// A PNG chunk of `kind` holding `data`, with its CRC.
fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(data.len()).unwrap_or(0).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[4..]);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

/// The CRC-32 PNG chunks carry.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The orientation (2 to 8: turned or mirrored) a TIFF-structured EXIF block
/// gives its image; `None` for upright (1), none given, or no EXIF.
fn exif_orientation(tiff: &[u8]) -> Option<u16> {
    let big = match tiff.get(..4)? {
        b"MM\0\x2a" => true,
        b"II\x2a\0" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let b: [u8; 2] = tiff.get(at..at + 2)?.try_into().ok()?;
        Some(if big {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let b: [u8; 4] = tiff.get(at..at + 4)?.try_into().ok()?;
        Some(if big {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        })
    };
    let ifd = u32_at(4)? as usize;
    let count = u16_at(ifd)? as usize;
    (0..count.min(512)).find_map(|i| {
        let entry = ifd + 2 + i * 12;
        // Orientation, a SHORT, one of them.
        (u16_at(entry)? == 0x0112 && u16_at(entry + 2)? == 3 && u32_at(entry + 4)? == 1)
            .then(|| u16_at(entry + 8))
            .flatten()
            .filter(|o| (2..=8).contains(o))
    })
}

/// An EXIF block (TIFF structure, big-endian) holding only `orientation`.
fn orientation_exif(orientation: u16) -> Vec<u8> {
    let mut out = b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec();
    out.extend_from_slice(&orientation.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    out
}

fn jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut out = vec![0xff, 0xd8];
    let mut at = 2;
    let mut orientation = None;
    // The frame, JFIF and Adobe segments are kept once each.
    let (mut frame, mut jfif, mut adobe) = (false, false, false);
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
            0xd0..=0xd7 => {
                out.extend_from_slice(&bytes[at..at + 2]);
                at += 2;
                continue;
            }
            // TEM, which has no length: left out.
            0x01 => {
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
        let data = &segment[4..];
        if !jpeg_segment_fits(marker, data) {
            return None;
        }
        match marker {
            // SOFn, DHT, DAC, DQT, DNL, DRI, SOS.
            0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) && std::mem::replace(&mut frame, true) => {}
            0xc0..=0xcf | 0xda..=0xdd if marker != 0xc8 => {
                if marker == 0xda {
                    // The orientation goes before the image data.
                    if let Some(orientation) = orientation.take() {
                        let mut exif = b"Exif\0\0".to_vec();
                        exif.extend(orientation_exif(orientation));
                        out.extend_from_slice(&[0xff, 0xe1]);
                        out.extend_from_slice(&u16::try_from(exif.len() + 2).ok()?.to_be_bytes());
                        out.extend(exif);
                    }
                }
                out.extend_from_slice(segment);
            }
            // JFIF, without a thumbnail: as written, cut to its fields.
            0xe0 if data.len() >= 14
                && data.starts_with(b"JFIF\0")
                && data[12] == 0
                && data[13] == 0
                && !std::mem::replace(&mut jfif, true) =>
            {
                out.extend_from_slice(&[0xff, 0xe0, 0, 16]);
                out.extend_from_slice(&data[..14]);
            }
            0xe1 if data.starts_with(b"Exif\0\0") => {
                orientation = orientation.or_else(|| exif_orientation(&data[6..]));
            }
            // Adobe's colour transform: its 12 bytes.
            0xee if data.len() >= 12
                && data.starts_with(b"Adobe")
                && !std::mem::replace(&mut adobe, true) =>
            {
                out.extend_from_slice(&[0xff, 0xee, 0, 14]);
                out.extend_from_slice(&data[..12]);
            }
            _ => {}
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

/// Whether a JPEG segment that draws the image is as long as what it
/// holds, with nothing after it.
fn jpeg_segment_fits(marker: u8, data: &[u8]) -> bool {
    match marker {
        // Quantization tables: a byte, then 64 values of 1 or 2 bytes.
        0xdb => {
            let mut rest = data;
            while let Some(&first) = rest.first() {
                let size = if first >> 4 == 0 { 64 } else { 128 };
                let Some(after) = rest.get(1 + size..) else {
                    return false;
                };
                rest = after;
            }
            !data.is_empty()
        }
        // Huffman tables: a byte, 16 counts, then that many symbols.
        0xc4 => {
            let mut rest = data;
            while !rest.is_empty() {
                let Some(counts) = rest.get(1..17) else {
                    return false;
                };
                let symbols: usize = counts.iter().map(|c| usize::from(*c)).sum();
                let Some(after) = rest.get(17 + symbols..) else {
                    return false;
                };
                rest = after;
            }
            !data.is_empty()
        }
        // Frame: 6 bytes, then 3 for each component.
        0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
            data.len() >= 6 && data.len() == 6 + 3 * usize::from(data[5])
        }
        // Scan: its components, then 3 bytes.
        0xda => !data.is_empty() && data.len() == 1 + 2 * usize::from(data[0]) + 3,
        0xdc | 0xdd => data.len() == 2,
        0xcc => data.len().is_multiple_of(2),
        _ => true,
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
    // One graphic control per frame, and one loop count.
    let (mut control, mut looping) = (false, false);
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
                // Only the fields of what is kept: its first sub-block.
                let kept = match label {
                    // Graphic control: delay, disposal, transparency.
                    0xf9 if bytes.get(at + 2) == Some(&4) && !std::mem::replace(&mut control, true) => {
                        Some(7)
                    }
                    // The loop count.
                    0xff if matches!(
                        bytes.get(at + 2..at + 14),
                        Some(b"\x0bNETSCAPE2.0" | b"\x0bANIMEXTS1.0")
                    ) && bytes.get(at + 14) == Some(&3)
                        && !std::mem::replace(&mut looping, true) =>
                    {
                        Some(18)
                    }
                    _ => None,
                };
                if let Some(length) = kept {
                    out.extend_from_slice(bytes.get(at..at + length)?);
                    out.push(0);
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
                control = false;
                at = end;
            }
            _ => return None,
        }
    }
}

/// The WebP chunks kept.
const WEBP_KEPT: [&[u8; 4]; 6] = [b"VP8X", b"VP8 ", b"VP8L", b"ALPH", b"ANIM", b"ANMF"];

/// The chunks a WebP animation frame (`ANMF`) keeps after its header.
const WEBP_FRAME_KEPT: [&[u8; 4]; 3] = [b"ALPH", b"VP8 ", b"VP8L"];

/// An `ANMF` chunk's data rebuilt: its 16-byte header and its image chunks.
fn webp_frame(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = data.get(..16)?.to_vec();
    let mut at = 16;
    while at + 8 <= data.len() {
        let kind: [u8; 4] = data[at..at + 4].try_into().ok()?;
        let length = u32::from_le_bytes(data[at + 4..at + 8].try_into().ok()?) as usize;
        let end = at.checked_add(8)?.checked_add(length + (length & 1))?;
        let chunk = data.get(at..end)?;
        if WEBP_FRAME_KEPT.contains(&&kind) {
            out.extend_from_slice(chunk);
        }
        at = end;
    }
    (at == data.len()).then_some(out)
}

fn webp(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let size = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let end = 8usize.checked_add(size)?.min(bytes.len());
    let mut chunks = Vec::new();
    let mut at = 12;
    // VP8X and ANIM are kept once each.
    let (mut extended, mut animation) = (false, false);
    while at + 8 <= end {
        let kind: [u8; 4] = bytes[at..at + 4].try_into().ok()?;
        let length = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().ok()?) as usize;
        let padded = length + (length & 1);
        let chunk_end = at.checked_add(8)?.checked_add(padded)?;
        let chunk = bytes.get(at..chunk_end.min(end))?;
        let repeated = match &kind {
            b"VP8X" => std::mem::replace(&mut extended, true),
            b"ANIM" => std::mem::replace(&mut animation, true),
            _ => false,
        };
        if WEBP_KEPT.contains(&&kind) && !repeated {
            if (&kind == b"VP8X" && length != 10) || (&kind == b"ANIM" && length != 6) {
                return None;
            }
            let mut chunk = chunk.to_vec();
            // VP8X says which chunks follow: no ICC profile, EXIF or XMP now.
            if &kind == b"VP8X" && chunk.len() > 8 {
                chunk[8] &= !0x2c;
            }
            if &kind == b"ANMF" {
                let frame = webp_frame(chunk.get(8..8 + length)?)?;
                chunk = b"ANMF".to_vec();
                chunk.extend_from_slice(&u32::try_from(frame.len()).ok()?.to_le_bytes());
                chunk.extend_from_slice(&frame);
                if frame.len() % 2 == 1 {
                    chunk.push(0);
                }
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

/// A box of an ISO base media file (AVIF): its type, and where its body is.
struct IsoBox {
    kind: [u8; 4],
    body: std::ops::Range<usize>,
}

/// The boxes in `range` of `bytes`, or `None` when they do not read as
/// boxes to its end.
fn boxes_in(bytes: &[u8], range: std::ops::Range<usize>) -> Option<Vec<IsoBox>> {
    if range.start > range.end || range.end > bytes.len() {
        return None;
    }
    let mut out = Vec::new();
    let mut i = range.start;
    while i < range.end {
        let size = u64::from(u32::from_be_bytes(bytes.get(i..i + 4)?.try_into().ok()?));
        let kind: [u8; 4] = bytes.get(i + 4..i + 8)?.try_into().ok()?;
        let (header, size) = match size {
            0 => (8, (range.end - i) as u64),
            1 => (16, u64::from_be_bytes(bytes.get(i + 8..i + 16)?.try_into().ok()?)),
            size => (8, size),
        };
        let end = i.checked_add(usize::try_from(size).ok()?)?;
        if size < header as u64 || end > range.end {
            return None;
        }
        out.push(IsoBox {
            kind,
            body: i + header..end,
        });
        i = end;
    }
    Some(out)
}

/// The properties an AVIF may hold, all of them numbers that draw it, and
/// the size of each body: `None` for `pixi`, whose size its channels give
/// (`colr` and `auxC` are checked apart).
const AVIF_PROPERTIES: [(&[u8; 4], Option<usize>); 11] = [
    (b"ispe", Some(12)),
    (b"pixi", None),
    (b"av1C", Some(4)),
    (b"pasp", Some(8)),
    (b"clap", Some(32)),
    (b"irot", Some(1)),
    (b"imir", Some(1)),
    (b"a1op", Some(1)),
    (b"lsel", Some(2)),
    (b"clli", Some(4)),
    (b"mdcv", Some(24)),
];

/// The auxiliary images an AVIF may name (`auxC`): its alpha plane.
const AVIF_ALPHA: [&[u8]; 2] = [
    b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
    b"urn:mpeg:hevc:2015:auxid:1",
];

/// The references between items an AVIF may hold: an alpha plane, the
/// tiles of a grid, a premultiplied image.
const AVIF_REFERENCES: [&[u8; 4]; 3] = [b"auxl", b"dimg", b"prem"];

/// A big-endian number of `size` bytes (0, 2, 4 or 8) at `at`.
fn number_at(bytes: &[u8], at: usize, size: usize) -> Option<u64> {
    let field = bytes.get(at..at.checked_add(size)?)?;
    Some(field.iter().fold(0u64, |n, &b| (n << 8) | u64::from(b)))
}

/// Where an AVIF's items are (`iloc`): `(item, construction method, offset,
/// length)` of each extent, offsets as the file (method 0) or `idat`
/// (method 1) counts them. `None` when it does not read as such to its end,
/// or names another file or an extent to the end of one.
fn avif_extents(bytes: &[u8], body: std::ops::Range<usize>) -> Option<Vec<(u64, u16, u64, u64)>> {
    let b = &bytes[body];
    let version = *b.first()?;
    if version > 2 {
        return None;
    }
    let sizes = *b.get(4)?;
    let (offset_size, length_size) = (usize::from(sizes >> 4), usize::from(sizes & 15));
    let more = *b.get(5)?;
    let (base_size, index_size) = (
        usize::from(more >> 4),
        if version == 0 { 0 } else { usize::from(more & 15) },
    );
    if [offset_size, length_size, base_size, index_size]
        .iter()
        .any(|s| !matches!(s, 0 | 4 | 8))
    {
        return None;
    }
    let id_size = if version == 2 { 4 } else { 2 };
    let mut at = 6;
    let items = number_at(b, at, id_size)?;
    at += id_size;
    let mut extents = Vec::new();
    for _ in 0..items {
        let item = number_at(b, at, id_size)?;
        at += id_size;
        let method = if version == 0 {
            0
        } else {
            let method = number_at(b, at, 2)? as u16 & 15;
            at += 2;
            method
        };
        if method > 1 || number_at(b, at, 2)? != 0 {
            return None;
        }
        at += 2;
        let base = number_at(b, at, base_size)?;
        at += base_size;
        let count = number_at(b, at, 2)?;
        at += 2;
        for _ in 0..count {
            at += index_size;
            let offset = number_at(b, at, offset_size)?;
            at += offset_size;
            let length = number_at(b, at, length_size)?;
            at += length_size;
            if length == 0 {
                return None;
            }
            extents.push((item, method, base.checked_add(offset)?, length));
        }
    }
    (at == b.len()).then_some(extents)
}

/// `out[range]` zeroed but where `kept` (ranges of the file) covers it.
fn zero_outside(out: &mut [u8], range: std::ops::Range<usize>, kept: &[std::ops::Range<usize>]) {
    for i in range {
        if !kept.iter().any(|k| k.contains(&i)) {
            out[i] = 0;
        }
    }
}

/// `bytes` of a still AVIF image with what is not the picture zeroed, if
/// every box in it is one that draws it; `None` otherwise (see the module
/// docs).
fn avif(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    let top = boxes_in(bytes, 0..bytes.len())?;
    let ftyp = top.first()?;
    if &ftyp.kind != b"ftyp" || !bytes[ftyp.body.clone()].chunks(4).any(|brand| brand == b"avif") {
        return None;
    }
    let mut meta = None;
    let mut mdats = Vec::new();
    for each in &top[1..] {
        match &each.kind {
            b"mdat" => mdats.push(each.body.clone()),
            b"free" | b"skip" => out[each.body.clone()].fill(0),
            b"meta" if meta.is_none() => meta = Some(avif_meta(bytes, &mut out, each.body.clone())?),
            _ => return None,
        }
    }
    let (extents, idat) = meta?;
    // What the items' extents do not cover is zeroed: in `mdat`, by the
    // file's offsets; in `idat`, by its own.
    let mut in_file = Vec::new();
    let mut in_idat = Vec::new();
    for (_, method, offset, length) in extents {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(usize::try_from(length).ok()?)?;
        match (method, &idat) {
            (0, _) if mdats.iter().any(|m| m.start <= start && end <= m.end) => in_file.push(start..end),
            (1, Some(idat)) if end <= idat.len() => in_idat.push(idat.start + start..idat.start + end),
            _ => return None,
        }
    }
    for mdat in mdats {
        zero_outside(&mut out, mdat, &in_file);
    }
    if let Some(idat) = idat {
        zero_outside(&mut out, idat, &in_idat);
    }
    Some(out)
}

/// The `meta` box of an AVIF, whose body is `body`, checked, its names
/// zeroed in `out`: the extents of its items, and where its `idat` is.
#[allow(clippy::type_complexity)]
fn avif_meta(
    bytes: &[u8],
    out: &mut [u8],
    body: std::ops::Range<usize>,
) -> Option<(Vec<(u64, u16, u64, u64)>, Option<std::ops::Range<usize>>)> {
    let mut extents = None;
    let mut idat = None;
    // The items `iinf` names: an extent of any other is not the picture's.
    let mut items = Vec::new();
    // A full box: its version and flags first.
    for child in boxes_in(bytes, body.start.checked_add(4)?..body.end)? {
        let b = child.body.clone();
        let len = b.len();
        match &child.kind {
            b"pitm" => {
                if len != if *bytes.get(b.start)? == 0 { 6 } else { 8 } {
                    return None;
                }
            }
            b"iloc" if extents.is_none() => extents = Some(avif_extents(bytes, b)?),
            b"idat" if idat.is_none() => idat = Some(b),
            b"iref" => {
                // Version and flags, then references from one item to others.
                let id_size = if *bytes.get(b.start)? == 0 { 2 } else { 4 };
                for reference in boxes_in(bytes, b.start + 4..b.end)? {
                    let r = reference.body.clone();
                    let count = usize::try_from(number_at(bytes, r.start + id_size, 2)?).ok()?;
                    if !AVIF_REFERENCES.contains(&&reference.kind) || r.len() != id_size + 2 + count * id_size
                    {
                        return None;
                    }
                }
            }
            b"hdlr" => {
                // Version and flags, pre_defined, handler_type, three reserved words, then a name.
                if bytes.get(b.start + 8..b.start + 12)? != b"pict" || len < 24 {
                    return None;
                }
                out[b.start + 24..b.end].fill(0);
            }
            b"iinf" => {
                let skip = if *bytes.get(b.start)? == 0 { 6 } else { 8 };
                for entry in boxes_in(bytes, b.start + skip..b.end)? {
                    let e = entry.body.clone();
                    let version = *bytes.get(e.start)?;
                    if &entry.kind != b"infe" || !(2..=3).contains(&version) {
                        return None;
                    }
                    // Version and flags, the item's id (2 or 4 bytes), protection, type, then a name.
                    let id_size = if version == 2 { 2 } else { 4 };
                    items.push(number_at(bytes, e.start + 4, id_size)?);
                    let at = e.start + 4 + id_size + 2;
                    if !matches!(bytes.get(at..at + 4)?, b"av01" | b"grid" | b"iden" | b"iovl") {
                        return None;
                    }
                    out[at + 4..e.end].fill(0);
                }
            }
            b"iprp" => {
                for part in boxes_in(bytes, b)? {
                    match &part.kind {
                        b"ipma" => avif_associations(bytes, part.body.clone())?,
                        b"ipco" => {
                            for property in boxes_in(bytes, part.body.clone())? {
                                avif_property(bytes, out, &property)?;
                            }
                        }
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    let extents = extents?;
    if !extents.iter().all(|(item, ..)| items.contains(item)) {
        return None;
    }
    Some((extents, idat))
}

/// An item property of an AVIF (in `ipco`), checked by its kind and size;
/// an `auxC`'s subtype zeroed in `out`.
fn avif_property(bytes: &[u8], out: &mut [u8], property: &IsoBox) -> Option<()> {
    let p = property.body.clone();
    let len = p.len();
    match &property.kind {
        b"pixi" => (len == 5 + usize::from(*bytes.get(p.start + 4)?)).then_some(()),
        b"a1lx" => {
            // One flags byte, then three sizes of 2 or 4 bytes.
            let wide = bytes.get(p.start)? & 1 == 1;
            (len == if wide { 13 } else { 7 }).then_some(())
        }
        b"colr" => (len == 11 && bytes[p].starts_with(b"nclx")).then_some(()),
        b"auxC" => {
            // Version and flags, then the type and its NUL.
            let rest = bytes.get(p.start + 4..p.end)?;
            let end = rest.iter().position(|&c| c == 0)?;
            if !AVIF_ALPHA.contains(&&rest[..end]) {
                return None;
            }
            out[p.start + 4 + end..p.end].fill(0);
            Some(())
        }
        kind => AVIF_PROPERTIES
            .iter()
            .find(|(known, _)| *known == kind)
            .and_then(|(_, size)| (Some(len) == *size).then_some(())),
    }
}

/// The associations of items with properties (`ipma`), read to their end.
fn avif_associations(bytes: &[u8], body: std::ops::Range<usize>) -> Option<()> {
    let b = &bytes[body];
    let version = *b.first()?;
    let wide = b.get(3)? & 1 == 1;
    let id_size = if version == 0 { 2 } else { 4 };
    let mut at = 8;
    for _ in 0..number_at(b, 4, 4)? {
        at += id_size;
        let count = usize::from(*b.get(at)?);
        at += 1 + count * if wide { 2 } else { 1 };
    }
    (at == b.len()).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        jpeg.extend(segment(0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0SECRETJPG5"));
        jpeg.extend(segment(0xe3, b"SECRETJPG6"));
        jpeg.extend(segment(0xef, b"SECRETJPG7"));
        jpeg.extend(segment(0xe2, b"XMPSECRETJPG8"));
        jpeg.extend(segment(0xe2, b"ICC_PROFILE\0\x01\x01profile"));
        jpeg.extend(segment(0xee, b"Adobe\0\x64\0\0\0\0\x01SECRETJPG9"));
        jpeg.extend(segment(0xe1, b"Exif\0\0SECRETJPG1"));
        jpeg.extend(segment(0xed, b"Photoshop 3.0\0SECRETJPG2"));
        jpeg.extend(segment(0xfe, b"SECRETJPG3"));
        jpeg.extend(segment(0xdb, &[&[0u8][..], b"quant", &[1; 59]].concat()));
        jpeg.extend(segment(0xda, b"\x01\x01\0\0\x3f\0"));
        jpeg.extend_from_slice(b"entropy\xff\x00data\xff\xd0more");
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        jpeg.extend_from_slice(b"SECRETJPG4");
        let out = without_metadata(&jpeg, "image/jpeg").unwrap();
        let text = String::from_utf8_lossy(&out);
        for secret in (1..=9).map(|n| format!("SECRETJPG{n}")) {
            assert!(!text.contains(&secret), "{text}");
        }
        assert!(
            !text.contains("ICC_PROFILE") && !text.contains("profile"),
            "no colour profile"
        );
        for kept in ["JFIF", "Adobe", "quant", "entropy", "more"] {
            assert!(text.contains(kept), "{kept}");
        }
        assert!(!text.contains("Exif"), "no orientation to keep");
        assert!(out.ends_with(&[0xff, 0xd9]));
        // A JFIF with a thumbnail goes.
        let mut thumb = vec![0xff, 0xd8];
        thumb.extend(segment(0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\x01\x01SEC"));
        thumb.extend(segment(0xda, b"\x01\x01\0\0\x3f\0"));
        thumb.extend_from_slice(&[0xff, 0xd9]);
        assert!(!String::from_utf8_lossy(&without_metadata(&thumb, "image/jpeg").unwrap()).contains("JFIF"));
    }

    /// A TIFF block, as `endian`, with `entries` (tag, type, count, value).
    fn tiff(big: bool, entries: &[(u16, u16, u32, u32)]) -> Vec<u8> {
        let u16b = |v: u16| if big { v.to_be_bytes() } else { v.to_le_bytes() };
        let u32b = |v: u32| if big { v.to_be_bytes() } else { v.to_le_bytes() };
        let mut out = if big {
            b"MM\0\x2a".to_vec()
        } else {
            b"II\x2a\0".to_vec()
        };
        out.extend(u32b(8));
        out.extend(u16b(entries.len() as u16));
        for (tag, kind, count, value) in entries {
            out.extend(u16b(*tag));
            out.extend(u16b(*kind));
            out.extend(u32b(*count));
            if *kind == 3 {
                out.extend(u16b(*value as u16));
                out.extend([0, 0]);
            } else {
                out.extend(u32b(*value));
            }
        }
        out.extend([0, 0, 0, 0]);
        out.extend_from_slice(b"SECRETEXIF GPS and serial");
        out
    }

    #[test]
    fn an_orientation_that_turns_the_picture_is_kept_alone() {
        for big in [true, false] {
            let exif = tiff(big, &[(0x010f, 2, 4, 0), (0x0112, 3, 1, 6), (0x8825, 4, 1, 40)]);
            assert_eq!(exif_orientation(&exif), Some(6));
            let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1];
            jpeg.extend_from_slice(&((exif.len() + 8) as u16).to_be_bytes());
            jpeg.extend_from_slice(b"Exif\0\0");
            jpeg.extend(&exif);
            jpeg.extend_from_slice(&[0xff, 0xdb, 0, 67, 0]);
            jpeg.extend_from_slice(&[1; 64]);
            jpeg.extend_from_slice(&[0xff, 0xda, 0, 8, 1, 1, 0, 0, 0x3f, 0, 1, 2, 0xff, 0xd9]);
            let out = without_metadata(&jpeg, "image/jpeg").unwrap();
            assert!(!String::from_utf8_lossy(&out).contains("SECRETEXIF"));
            let at = out
                .windows(6)
                .position(|w| w == b"Exif\0\0")
                .expect("orientation written back");
            assert_eq!(exif_orientation(&out[at + 6..]), Some(6));
            assert!(
                at < out.windows(2).position(|w| w == [0xff, 0xda]).unwrap(),
                "before the scan"
            );

            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            png.extend(png_chunk(b"IHDR", b"0123456789ABC"));
            png.extend(png_chunk(b"eXIf", &exif));
            png.extend(png_chunk(b"IDAT", b"pixels"));
            png.extend(png_chunk(b"IEND", b""));
            let out = without_metadata(&png, "image/png").unwrap();
            assert!(!String::from_utf8_lossy(&out).contains("SECRETEXIF"));
            let at = out
                .windows(4)
                .position(|w| w == b"eXIf")
                .expect("orientation written back");
            let length = u32::from_be_bytes(out[at - 4..at].try_into().unwrap()) as usize;
            assert_eq!(exif_orientation(&out[at + 4..at + 4 + length]), Some(6));
            assert_eq!(
                u32::from_be_bytes(out[at + 4 + length..at + 8 + length].try_into().unwrap()),
                super::crc32(&out[at..at + 4 + length]),
                "its CRC"
            );
        }
        // Upright, or none: nothing written.
        assert_eq!(exif_orientation(&tiff(true, &[(0x0112, 3, 1, 1)])), None);
        assert_eq!(exif_orientation(&tiff(true, &[(0x010f, 2, 4, 0)])), None);
        assert_eq!(exif_orientation(b"MM\0\x2a\xff\xff\xff\xff"), None);
        // The CRC-32 of "IEND".
        assert_eq!(super::crc32(b"IEND"), 0xae42_6082);
    }

    #[test]
    fn parts_of_a_set_size_hold_nothing_more() {
        let png = |extra: &[u8]| {
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            png.extend(png_chunk(b"IHDR", b"0123456789ABC"));
            png.extend(png_chunk(b"fcTL", &[&[0u8; 26][..], extra].concat()));
            png.extend(png_chunk(b"IDAT", b"pixels"));
            png.extend(png_chunk(b"IEND", b""));
            without_metadata(&png, "image/png")
        };
        assert!(png(b"").is_some());
        assert_eq!(png(b"SECRET"), None);
        // No colour profile is kept.
        let mut iccp = b"\x89PNG\r\n\x1a\n".to_vec();
        iccp.extend(png_chunk(b"IHDR", b"0123456789ABC"));
        iccp.extend(png_chunk(b"iCCP", b"SECRET name\0\0profile"));
        iccp.extend(png_chunk(b"IEND", b""));
        let out = String::from_utf8_lossy(&without_metadata(&iccp, "image/png").unwrap()).into_owned();
        assert!(
            !out.contains("SECRET") && !out.contains("iCCP") && !out.contains("profile"),
            "{out}"
        );
        // A quantization table with text after it.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 73, 0];
        jpeg.extend_from_slice(&[1; 64]);
        jpeg.extend_from_slice(b"SECRET");
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        assert_eq!(without_metadata(&jpeg, "image/jpeg"), None);
    }

    #[test]
    fn parts_of_a_set_size_are_kept_once() {
        let crc_chunk = |kind: &[u8; 4], data: &[u8]| png_chunk(kind, data);
        // PNG: a second header, colour chunk or loop count is left out, an
        // fcTL is kept once per frame, and transparency only as long as
        // the colour type gives it.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(crc_chunk(b"IHDR", b"\0\0\0\x01\0\0\0\x01\x08\x03\0\0\0"));
        png.extend(crc_chunk(b"IHDR", b"\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0"));
        png.extend(crc_chunk(b"PLTE", b"\x01\x02\x03\x04\x05\x06"));
        png.extend(crc_chunk(b"tRNS", b"\x10\x11\x12"));
        png.extend(crc_chunk(b"tRNS", b"\x13"));
        for n in 0..3u8 {
            png.extend(crc_chunk(b"cHRM", &[n; 32]));
        }
        png.extend(crc_chunk(b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0]));
        png.extend(crc_chunk(b"acTL", &[9; 8]));
        png.extend(crc_chunk(b"fcTL", &[1; 26]));
        png.extend(crc_chunk(b"fcTL", &[2; 26]));
        png.extend(crc_chunk(b"IDAT", b"pixels"));
        png.extend(crc_chunk(b"fcTL", &[3; 26]));
        png.extend(crc_chunk(b"fdAT", b"\0\0\0\x01more"));
        png.extend(crc_chunk(b"IEND", b""));
        let out = without_metadata(&png, "image/png").unwrap();
        let count = |kind: &[u8]| out.windows(4).filter(|w| *w == kind).count();
        assert_eq!(
            [
                count(b"IHDR"),
                count(b"cHRM"),
                count(b"acTL"),
                count(b"fcTL"),
                count(b"tRNS")
            ],
            [1, 1, 1, 2, 1],
            "a 3-byte tRNS is longer than a 2-colour palette; the 1-byte one fits"
        );
        assert!(!out.windows(3).any(|w| w == b"\x10\x11\x12"));
        assert!(out.windows(26).any(|w| w == [1; 26]) && out.windows(26).any(|w| w == [3; 26]));
        assert!(!out.windows(26).any(|w| w == [2; 26]) && !out.windows(8).any(|w| w == [9; 8]));
        // GIF: one graphic control per frame.
        let mut gif = b"GIF89a\x01\0\x01\0\0\0\0".to_vec();
        for n in 1..=3u8 {
            gif.extend_from_slice(&[0x21, 0xf9, 4, n, 0, 0, 0, 0]);
        }
        gif.extend_from_slice(b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0");
        gif.extend_from_slice(&[0x21, 0xf9, 4, 4, 0, 0, 0, 0]);
        gif.extend_from_slice(b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x3b");
        let out = without_metadata(&gif, "image/gif").unwrap();
        let controls: Vec<u8> = out
            .windows(4)
            .filter(|w| w[..3] == [0x21, 0xf9, 4])
            .map(|w| w[3])
            .collect();
        assert_eq!(controls, [1, 4]);
        // JPEG: one JFIF and one Adobe segment.
        let segment = |marker: u8, data: &[u8]| {
            let mut out = vec![0xff, marker];
            out.extend_from_slice(&((data.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(data);
            out
        };
        let mut jpeg = vec![0xff, 0xd8];
        jpeg.extend(segment(0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
        jpeg.extend(segment(0xe0, b"JFIF\0\x02\x02\0\0\x01\0\x01\0\0"));
        jpeg.extend(segment(0xee, b"Adobe\0\x64\0\0\0\0\x01"));
        jpeg.extend(segment(0xee, b"Adobe\0\x65\0\0\0\0\x02"));
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        let out = without_metadata(&jpeg, "image/jpeg").unwrap();
        assert_eq!(out.windows(4).filter(|w| *w == b"JFIF").count(), 1);
        assert_eq!(out.windows(5).filter(|w| *w == b"Adobe").count(), 1);
        assert!(out.windows(2).any(|w| w == [1, 1]) && !out.windows(2).any(|w| w == [2, 2]));
        // WebP: one VP8X and one ANIM.
        let chunk = |kind: &[u8; 4], data: &[u8]| {
            let mut out = kind.to_vec();
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            out
        };
        let mut body = b"WEBP".to_vec();
        body.extend(chunk(b"VP8X", &[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        body.extend(chunk(b"VP8X", &[0x02, 0, 0, 0, 7, 7, 7, 7, 7, 7]));
        body.extend(chunk(b"ANIM", &[0, 0, 0, 0, 0, 0]));
        body.extend(chunk(b"ANIM", &[8, 8, 8, 8, 8, 8]));
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&(body.len() as u32).to_le_bytes());
        webp.extend(body);
        let out = without_metadata(&webp, "image/webp").unwrap();
        assert_eq!(out.windows(4).filter(|w| *w == b"VP8X").count(), 1);
        assert_eq!(out.windows(4).filter(|w| *w == b"ANIM").count(), 1);
        assert!(!out.windows(6).any(|w| w == [7; 6] || w == [8; 6]));
    }

    /// An ISO base media box of `kind` holding `body`.
    fn iso_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    /// A still AVIF with items of `types` (each named `name`), the
    /// properties `properties`, and the boxes `in_meta` and `at_top` too.
    const PICTURE: &[u8] = b"\x12\0\x0a\x0aPICTURE";

    fn avif_with(
        types: &[&[u8; 4]],
        name: &[u8],
        properties: &[Vec<u8>],
        in_meta: &[Vec<u8>],
        at_top: &[Vec<u8>],
    ) -> Vec<u8> {
        // Built once to find where `mdat`'s picture lands, then with it.
        let first = avif_at(0, types, name, properties, in_meta, at_top);
        let offset = first.len() - PICTURE.len();
        avif_at(offset as u32, types, name, properties, in_meta, at_top)
    }

    fn avif_at(
        mdat_offset: u32,
        types: &[&[u8; 4]],
        name: &[u8],
        properties: &[Vec<u8>],
        in_meta: &[Vec<u8>],
        at_top: &[Vec<u8>],
    ) -> Vec<u8> {
        let mut infes = Vec::new();
        for (id, kind) in types.iter().enumerate() {
            let mut body = vec![2, 0, 0, 0];
            body.extend_from_slice(&(id as u16 + 1).to_be_bytes());
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(*kind);
            body.extend_from_slice(name);
            body.push(0);
            infes.extend(iso_box(b"infe", &body));
        }
        let mut iinf = vec![0, 0, 0, 0];
        iinf.extend_from_slice(&(types.len() as u16).to_be_bytes());
        iinf.extend(infes);
        let mut hdlr = vec![0; 8];
        hdlr.extend_from_slice(b"pict");
        hdlr.extend_from_slice(&[0; 12]);
        hdlr.extend_from_slice(name);
        hdlr.push(0);
        let mut meta = vec![0, 0, 0, 0];
        meta.extend(iso_box(b"hdlr", &hdlr));
        meta.extend(iso_box(b"pitm", &[0, 0, 0, 0, 0, 1]));
        // One extent of 4-byte offset and length: the picture in `mdat`, set below.
        let mut iloc = vec![0, 0, 0, 0, 0x44, 0x00, 0, 1, 0, 1, 0, 0, 0, 1];
        iloc.extend_from_slice(&mdat_offset.to_be_bytes());
        iloc.extend_from_slice(&(PICTURE.len() as u32).to_be_bytes());
        meta.extend(iso_box(b"iloc", &iloc));
        meta.extend(iso_box(b"iinf", &iinf));
        let mut ipco = Vec::new();
        for property in properties {
            ipco.extend_from_slice(property);
        }
        let mut iprp = iso_box(b"ipco", &ipco);
        iprp.extend(iso_box(b"ipma", &[0, 0, 0, 0, 0, 0, 0, 0]));
        meta.extend(iso_box(b"iprp", &iprp));
        for extra in in_meta {
            meta.extend_from_slice(extra);
        }
        let mut file = iso_box(b"ftyp", b"avif\0\0\0\0avifmif1miaf");
        file.extend(iso_box(b"meta", &meta));
        for extra in at_top {
            file.extend_from_slice(extra);
        }
        file.extend(iso_box(b"mdat", PICTURE));
        file
    }

    fn avif_file(types: &[&[u8; 4]], colr: Option<&[u8]>) -> Vec<u8> {
        let properties: Vec<Vec<u8>> = colr.map(|colr| iso_box(b"colr", colr)).into_iter().collect();
        avif_with(types, b"", &properties, &[], &[])
    }

    #[test]
    fn a_still_avif_with_only_its_picture_is_kept_and_any_other_is_not() {
        let nclx = iso_box(b"colr", b"nclx\0\x01\0\x0d\0\x06\x80");
        let alpha = iso_box(b"auxC", b"\0\0\0\0urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0");
        let properties = [
            iso_box(b"ispe", &[0; 12]),
            iso_box(b"pixi", &[0, 0, 0, 0, 3, 8, 8, 8]),
            iso_box(b"av1C", &[0x81, 0, 0, 0]),
            nclx.clone(),
            alpha,
        ];
        let plain = avif_with(
            &[b"av01", b"av01", b"grid"],
            b"",
            &properties,
            &[iso_box(b"idat", &[0, 0, 0, 0])],
            &[],
        );
        assert_eq!(
            without_metadata(&plain, "image/avif").as_deref(),
            Some(&plain[..])
        );
        // What no item's extent covers, in `idat` or an `mdat`, is zeroed.
        let spare = avif_with(
            &[b"av01"],
            b"",
            &[],
            &[iso_box(b"idat", b"SECRETIDAT1")],
            &[iso_box(b"mdat", b"SECRETMDAT1")],
        );
        let out = without_metadata(&spare, "image/avif").unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("SECRET") && text.contains("PICTURE"), "{text}");
        // Names, and free space, are kept zeroed, in place.
        let named = avif_with(
            &[b"av01"],
            b"SECRETNAME1",
            std::slice::from_ref(&nclx),
            &[],
            &[iso_box(b"free", b"SECRETFREE1"), iso_box(b"skip", b"SECRETSKIP1")],
        );
        let out = without_metadata(&named, "image/avif").unwrap();
        assert_eq!(out.len(), named.len());
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("SECRET"), "{text}");
        // Anything else is dropped, a box at a time.
        let drop =
            |name: &str, file: Vec<u8>| assert_eq!(without_metadata(&file, "image/avif"), None, "{name}");
        drop("EXIF item", avif_file(&[b"av01", b"Exif"], None));
        drop("XMP item", avif_file(&[b"av01", b"mime"], None));
        drop("uri item", avif_file(&[b"av01", b"uri "], None));
        drop("JPEG thumbnail item", avif_file(&[b"av01", b"jpeg"], None));
        drop("ICC profile", avif_file(&[b"av01"], Some(b"profSECRETICC")));
        drop("ICC profile, rICC", avif_file(&[b"av01"], Some(b"rICCSECRETICC")));
        for (name, kind) in [
            ("xml", b"xml "),
            ("bxml", b"bxml"),
            ("dinf", b"dinf"),
            ("uuid in meta", b"uuid"),
        ] {
            drop(
                name,
                avif_with(
                    &[b"av01"],
                    b"",
                    &[],
                    &[iso_box(kind, b"\0\0\0\0<x:xmpmeta>SECRET")],
                    &[],
                ),
            );
        }
        for (name, kind) in [
            ("udta", b"udta"),
            ("uuid", b"uuid"),
            ("idat at the top", b"idat"),
            ("moov", b"moov"),
        ] {
            drop(
                name,
                avif_with(&[b"av01"], b"", &[], &[], &[iso_box(kind, b"SECRET")]),
            );
        }
        for (name, kind) in [("udes", b"udes"), ("uuid property", b"uuid")] {
            drop(
                name,
                avif_with(&[b"av01"], b"", &[iso_box(kind, b"\0\0\0\0SECRET\0")], &[], &[]),
            );
        }
        drop(
            "another auxiliary image",
            avif_with(
                &[b"av01"],
                b"",
                &[iso_box(b"auxC", b"\0\0\0\0urn:secret:depth\0")],
                &[],
                &[],
            ),
        );
        // A box or property of a size other than its own, or a reference
        // of another kind (a thumbnail, a description).
        drop(
            "ispe too long",
            avif_with(&[b"av01"], b"", &[iso_box(b"ispe", &[0; 13])], &[], &[]),
        );
        drop(
            "av1C with OBUs",
            avif_with(
                &[b"av01"],
                b"",
                &[iso_box(b"av1C", b"\x81\0\0\0SECRET")],
                &[],
                &[],
            ),
        );
        drop(
            "colr too long",
            avif_with(
                &[b"av01"],
                b"",
                &[iso_box(b"colr", b"nclx\0\x01\0\x0d\0\x06\x80SECRET")],
                &[],
                &[],
            ),
        );
        drop(
            "pitm too long",
            avif_with(
                &[b"av01"],
                b"",
                &[],
                &[iso_box(b"pitm", b"\0\0\0\0\0\x01SECRET")],
                &[],
            ),
        );
        for kind in [b"thmb", b"cdsc"] {
            let mut iref = vec![0, 0, 0, 0];
            iref.extend(iso_box(kind, &[0, 2, 0, 1, 0, 1]));
            drop(
                "reference",
                avif_with(&[b"av01"], b"", &[], &[iso_box(b"iref", &iref)], &[]),
            );
        }
        let mut iref = vec![0, 0, 0, 0];
        iref.extend(iso_box(b"auxl", &[0, 2, 0, 1, 0, 1, b'S', b'E']));
        drop(
            "reference too long",
            avif_with(&[b"av01"], b"", &[], &[iso_box(b"iref", &iref)], &[]),
        );
        let mut iref = vec![0, 0, 0, 0];
        iref.extend(iso_box(b"auxl", &[0, 2, 0, 1, 0, 1]));
        assert!(
            without_metadata(
                &avif_with(&[b"av01", b"av01"], b"", &[], &[iso_box(b"iref", &iref)], &[]),
                "image/avif"
            )
            .is_some()
        );
        // An extent of an item `iinf` does not name keeps nothing.
        drop("an unnamed item's extent", avif_with(&[], b"", &[], &[], &[]));
        // Something after the image, or a box cut short.
        let mut trailing = plain.clone();
        trailing.extend(iso_box(b"uuid", b"SECRET"));
        drop("trailing uuid", trailing);
        drop("cut short", plain[..plain.len() - 3].to_vec());
        drop("only a header", b"\0\0\0\x20ftypavif".to_vec());
    }

    #[test]
    fn ico_is_not_kept() {
        assert_eq!(without_metadata(b"\0\0\x01\0\x01\0", "image/x-icon"), None);
    }

    #[test]
    fn gif_loses_comments_and_application_data_but_its_loop_count() {
        let mut gif = b"GIF89a\x01\0\x01\0\0\0\0".to_vec();
        gif.extend_from_slice(b"\x21\xfe\x0aSECRETGIF1\0");
        gif.extend_from_slice(b"\x21\xff\x0bXMP DataXMP\x0aSECRETGIF2\0");
        gif.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\0\0\x0aSECRETGIF4\0");
        gif.extend_from_slice(b"\x21\xff\x0bANIMEXTS1.0\x03\x01\0\0\0");
        gif.extend_from_slice(b"\x21\xff\x0bICCRGBG1012\x0aSECRETGIF5\0");
        gif.extend_from_slice(b"\x21\xf9\x04\0\0\0\0\x0aSECRETGIF6\0");
        gif.extend_from_slice(b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0");
        gif.extend_from_slice(b"\x3bSECRETGIF3");
        let out = without_metadata(&gif, "image/gif").unwrap();
        let text = String::from_utf8_lossy(&out);
        for secret in (1..=6).map(|n| format!("SECRETGIF{n}")) {
            assert!(!text.contains(&secret), "{text}");
        }
        // One loop count is kept: the first.
        assert!(
            text.contains("NETSCAPE2.0") && !text.contains("ANIMEXTS1.0"),
            "{text}"
        );
        assert!(
            out.windows(8).any(|w| w == b"\x21\xf9\x04\0\0\0\0\0"),
            "graphic control"
        );
        assert!(out.ends_with(b"\x3b"));
    }

    #[test]
    fn webp_loses_exif_xmp_and_colour_profile() {
        let chunk = |kind: &[u8; 4], data: &[u8]| {
            let mut out = kind.to_vec();
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            if data.len() % 2 == 1 {
                out.push(0);
            }
            out
        };
        let mut body = chunk(b"VP8X", &[0x2e, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        body.extend(chunk(b"VP8 ", b"frame"));
        body.extend(chunk(b"EXIF", b"SECRETWEBP1"));
        body.extend(chunk(b"XMP ", b"SECRETWEBP2"));
        body.extend(chunk(b"prVt", b"SECRETWEBP3"));
        body.extend(chunk(b"ICCP", b"SECRETWEBP4 profile"));
        // An animation frame: its header, then its image, and more.
        let mut frame = b"0123456789ABCDEF".to_vec();
        frame.extend(chunk(b"ALPH", b"alpha"));
        frame.extend(chunk(b"VP8L", b"lossless"));
        frame.extend(chunk(b"prVt", b"SECRETWEBP5"));
        body.extend(chunk(b"ANMF", &frame));
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend(body);
        let out = without_metadata(&webp, "image/webp").unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(
            !text.contains("SECRETWEBP")
                && !text.contains("profile")
                && ["frame", "0123456789ABCDEF", "alpha", "lossless"]
                    .iter()
                    .all(|kept| text.contains(kept)),
            "{text}"
        );
        assert_eq!(
            out[20] & 0x2c,
            0,
            "VP8X no longer says an ICC profile, EXIF or XMP follow"
        );
        assert_eq!(out[20] & 0x02, 0x02, "the animation flag stays");
        let anmf = out.windows(4).position(|w| w == b"ANMF").unwrap();
        let length = u32::from_le_bytes(out[anmf + 4..anmf + 8].try_into().unwrap()) as usize;
        assert_eq!(length, 16 + 8 + 6 + 8 + 8, "header, ALPH and VP8L");
        assert_eq!(
            u32::from_le_bytes(out[4..8].try_into().unwrap()) as usize,
            out.len() - 8
        );
    }
}
