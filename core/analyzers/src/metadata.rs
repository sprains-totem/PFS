//! Pure-Rust binary header metadata parsers for JPEG (+EXIF), PNG, GIF, WebP, PDF, MP4/MOV, WAV.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaMetadata {
    pub mime_type: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub captured_at: Option<String>,
}

pub fn extract_media_metadata(file_name: &str, bytes: &[u8]) -> Option<MediaMetadata> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(parse_png(bytes));
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return Some(parse_jpeg(bytes));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(parse_gif(bytes));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(parse_webp(bytes));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some(parse_wav(bytes));
    }
    if bytes.starts_with(b"%PDF-") {
        return Some(MediaMetadata {
            mime_type: "application/pdf".into(),
            ..Default::default()
        });
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return Some(parse_mp4(bytes));
    }
    let ext = file_name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        _ => return None,
    };
    Some(MediaMetadata {
        mime_type: mime.into(),
        ..Default::default()
    })
}

fn parse_png(bytes: &[u8]) -> MediaMetadata {
    let (width, height) = if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
        (
            Some(u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]])),
            Some(u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]])),
        )
    } else {
        (None, None)
    };
    MediaMetadata {
        mime_type: "image/png".into(),
        width,
        height,
        ..Default::default()
    }
}

fn parse_gif(bytes: &[u8]) -> MediaMetadata {
    let (width, height) = if bytes.len() >= 10 {
        (
            Some(u16::from_le_bytes([bytes[6], bytes[7]]) as u32),
            Some(u16::from_le_bytes([bytes[8], bytes[9]]) as u32),
        )
    } else {
        (None, None)
    };
    MediaMetadata {
        mime_type: "image/gif".into(),
        width,
        height,
        ..Default::default()
    }
}

fn parse_webp(bytes: &[u8]) -> MediaMetadata {
    let mut meta = MediaMetadata {
        mime_type: "image/webp".into(),
        ..Default::default()
    };
    if bytes.len() >= 30 && &bytes[12..16] == b"VP8X" {
        let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
        let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
        meta.width = Some(w);
        meta.height = Some(h);
    } else if bytes.len() >= 30 && &bytes[12..16] == b"VP8 " {
        meta.width = Some((u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32);
        meta.height = Some((u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32);
    } else if bytes.len() >= 25 && &bytes[12..16] == b"VP8L" && bytes[20] == 0x2F {
        let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
        meta.width = Some((bits & 0x3FFF) + 1);
        meta.height = Some(((bits >> 14) & 0x3FFF) + 1);
    }
    meta
}

fn parse_wav(bytes: &[u8]) -> MediaMetadata {
    let mut meta = MediaMetadata {
        mime_type: "audio/wav".into(),
        ..Default::default()
    };
    let mut i = 12usize;
    let mut byte_rate = 0u32;
    let mut data_len = 0u32;
    while i + 8 <= bytes.len() {
        let id = &bytes[i..i + 4];
        let sz = u32::from_le_bytes([bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7]]) as usize;
        if id == b"fmt " && i + 20 <= bytes.len() {
            byte_rate = u32::from_le_bytes([bytes[i + 16], bytes[i + 17], bytes[i + 18], bytes[i + 19]]);
        } else if id == b"data" {
            data_len = sz as u32;
        }
        i = i.saturating_add(8).saturating_add(sz + (sz & 1));
    }
    if byte_rate > 0 && data_len > 0 {
        meta.duration_ms = Some((data_len as u64).saturating_mul(1000) / byte_rate as u64);
    }
    meta
}

fn parse_mp4(bytes: &[u8]) -> MediaMetadata {
    let mut meta = MediaMetadata {
        mime_type: "video/mp4".into(),
        ..Default::default()
    };
    // Scan top-level boxes for moov -> mvhd duration.
    let mut i = 0usize;
    while i + 8 <= bytes.len() {
        let sz = u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
        if sz < 8 {
            break;
        }
        let kind = &bytes[i + 4..i + 8];
        if kind == b"moov" {
            let end = (i + sz).min(bytes.len());
            let mut j = i + 8;
            while j + 8 <= end {
                let csz = u32::from_be_bytes([bytes[j], bytes[j + 1], bytes[j + 2], bytes[j + 3]]) as usize;
                if csz < 8 {
                    break;
                }
                if &bytes[j + 4..j + 8] == b"mvhd" && j + 28 <= end {
                    let version = bytes[j + 8];
                    if version == 0 {
                        let ts = u32::from_be_bytes([bytes[j + 20], bytes[j + 21], bytes[j + 22], bytes[j + 23]]) as u64;
                        let dur = u32::from_be_bytes([bytes[j + 24], bytes[j + 25], bytes[j + 26], bytes[j + 27]]) as u64;
                        if let Some(d) = dur.saturating_mul(1000).checked_div(ts) {
                            meta.duration_ms = Some(d);
                        }
                    } else if version == 1 && j + 40 <= end {
                        let ts = u32::from_be_bytes([bytes[j + 28], bytes[j + 29], bytes[j + 30], bytes[j + 31]]) as u64;
                        let dur = u64::from_be_bytes([
                            bytes[j + 32], bytes[j + 33], bytes[j + 34], bytes[j + 35],
                            bytes[j + 36], bytes[j + 37], bytes[j + 38], bytes[j + 39],
                        ]);
                        if let Some(d) = dur.saturating_mul(1000).checked_div(ts) {
                            meta.duration_ms = Some(d);
                        }
                    }
                    break;
                }
                j = j.saturating_add(csz);
            }
            break;
        }
        i = i.saturating_add(sz);
    }
    meta
}

fn parse_jpeg(bytes: &[u8]) -> MediaMetadata {
    let mut meta = MediaMetadata {
        mime_type: "image/jpeg".into(),
        ..Default::default()
    };
    let mut i = 2usize;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            break;
        }
        let marker = bytes[i + 1];
        i += 2;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x00 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        let seg = &bytes[i + 2..i + seg_len];
        if matches!(marker, 0xC0..=0xC2) && seg.len() >= 5 {
            meta.height = Some(u16::from_be_bytes([seg[1], seg[2]]) as u32);
            meta.width = Some(u16::from_be_bytes([seg[3], seg[4]]) as u32);
        } else if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            parse_exif_tiff(&seg[6..], &mut meta);
        }
        i += seg_len;
    }
    meta
}

fn parse_exif_tiff(tiff: &[u8], meta: &mut MediaMetadata) {
    if tiff.len() < 8 {
        return;
    }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return,
    };
    let r16 = |off: usize| -> Option<u16> {
        let s = tiff.get(off..off + 2)?;
        Some(if le {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let r32 = |off: usize| -> Option<u32> {
        let s = tiff.get(off..off + 4)?;
        Some(if le {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    let read_ascii = |count: usize, val_off: usize| -> Option<String> {
        let end = val_off.checked_add(count)?;
        let slice = tiff.get(val_off..end)?;
        let trimmed = slice.split(|&b| b == 0).next().unwrap_or(slice);
        let s = String::from_utf8_lossy(trimmed).trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let parse_ifd = |ifd_off: usize, meta: &mut MediaMetadata| -> Option<u32> {
        let count = r16(ifd_off)? as usize;
        let mut exif_sub = None;
        for idx in 0..count {
            let entry = ifd_off + 2 + idx * 12;
            let tag = r16(entry)?;
            let typ = r16(entry + 2)?;
            let cnt = r32(entry + 4)? as usize;
            let raw_val = r32(entry + 8)?;
            let off = if typ == 2 && cnt <= 4 {
                entry + 8
            } else {
                raw_val as usize
            };
            match tag {
                0x010F if typ == 2 => meta.camera_make = read_ascii(cnt, off),
                0x0110 if typ == 2 => meta.camera_model = read_ascii(cnt, off),
                0x9003 | 0x0132 if typ == 2 && meta.captured_at.is_none() => {
                    meta.captured_at = read_ascii(cnt, off);
                }
                0x8769 => exif_sub = Some(raw_val),
                _ => {}
            }
        }
        exif_sub
    };
    let ifd0 = match r32(4) {
        Some(v) => v as usize,
        None => return,
    };
    if let Some(sub) = parse_ifd(ifd0, meta) {
        let _ = parse_ifd(sub as usize, meta);
    }
}
