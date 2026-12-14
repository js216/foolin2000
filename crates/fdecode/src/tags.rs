// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tag normalisation, Vorbis comments, FLAC picture blocks and base64.

use crate::io::{BufReader, ReadBytes};
use crate::{Picture, Result, Tags};

/// Maps alternative key spellings to the canonical upper-case Vorbis-comment name.
fn canonical_key(key: &str) -> String {
    let up = key.trim().to_ascii_uppercase();
    let k = match up.as_str() {
        "YEAR" => "DATE",
        "ALBUM ARTIST" | "ALBUM_ARTIST" | "ALBUMARTIST" => "ALBUMARTIST",
        "TRACK" | "TRACKNUM" => "TRACKNUMBER",
        "DISC" | "DISK" | "DISKNUMBER" => "DISCNUMBER",
        "TOTALTRACKS" | "TRACKSTOTAL" => "TRACKTOTAL",
        "TOTALDISCS" | "DISKTOTAL" | "DISCSTOTAL" => "DISCTOTAL",
        "UNSYNCEDLYRICS" | "UNSYNCED LYRICS" => "LYRICS",
        _ => return up,
    };
    k.to_string()
}

impl Tags {
    /// Adds a tag, normalising the key and splitting "n/m" track and disc numbers.
    pub(crate) fn push(&mut self, key: &str, value: &str) {
        let value = value.trim_matches(|c: char| c == '\0' || c.is_whitespace());
        if value.is_empty() || key.trim().is_empty() {
            return;
        }
        let key = canonical_key(key);
        if key == "TRACKNUMBER" || key == "DISCNUMBER" {
            if let Some((n, total)) = value.split_once('/') {
                let (n, total) = (n.trim(), total.trim());
                if !n.is_empty() {
                    self.fields.push((key.clone(), n.to_string()));
                }
                if !total.is_empty() {
                    let tk = if key == "TRACKNUMBER" { "TRACKTOTAL" } else { "DISCTOTAL" };
                    self.fields.push((tk.to_string(), total.to_string()));
                }
                return;
            }
        }
        self.fields.push((key, value.to_string()));
    }

    /// Removes exact duplicates (e.g. the same field from both ID3v2 and ID3v1), keeping order.
    pub(crate) fn finish(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.fields.retain(|f| seen.insert(f.clone()));
    }
}

/// Reads a Vorbis comment block (without framing bit), adding the comments to `tags`. If
/// `picture` is given, the first (preferably front cover) METADATA_BLOCK_PICTURE is stored there.
pub(crate) fn read_vorbis_comment(
    buf: &[u8],
    tags: &mut Tags,
    mut picture: Option<&mut Option<(u32, Picture)>>,
) -> Result<()> {
    let mut r = BufReader::new(buf);
    let vendor_len = r.read_u32()? as usize;
    r.read_buf_bytes_ref(vendor_len)?;
    let n = r.read_u32()?;
    for _ in 0..n {
        let len = r.read_u32()? as usize;
        let comment = String::from_utf8_lossy(r.read_buf_bytes_ref(len)?);
        let Some((key, value)) = comment.split_once('=')
        else {
            continue;
        };
        if key.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE") {
            if let Some(slot) = picture.as_deref_mut() {
                if let Some(data) = base64_decode(value) {
                    if let Ok(p) = read_flac_picture(&data) {
                        offer_picture(slot, p);
                    }
                }
            }
            continue;
        }
        if key.eq_ignore_ascii_case("COVERART") {
            continue;
        }
        tags.push(key, value);
    }
    Ok(())
}

/// Keeps the best picture seen so far: the front cover (type 3) wins, else the first one.
pub(crate) fn offer_picture(slot: &mut Option<(u32, Picture)>, p: (u32, Picture)) {
    match slot {
        None => *slot = Some(p),
        Some((t, _)) if *t != 3 && p.0 == 3 => *slot = Some(p),
        _ => (),
    }
}

/// Parses a FLAC METADATA_BLOCK_PICTURE. Returns the picture type and picture.
pub(crate) fn read_flac_picture(buf: &[u8]) -> Result<(u32, Picture)> {
    let mut r = BufReader::new(buf);
    let ptype = r.read_be_u32()?;
    let mime_len = r.read_be_u32()? as usize;
    let mime = String::from_utf8_lossy(r.read_buf_bytes_ref(mime_len)?).into_owned();
    let desc_len = r.read_be_u32()? as usize;
    r.read_buf_bytes_ref(desc_len)?;
    // Width, height, depth, colours.
    r.ignore_bytes(16)?;
    let data_len = r.read_be_u32()? as usize;
    let data = r.read_buf_bytes_ref(data_len)?.to_vec();
    let mime = if mime.is_empty() || mime == "image/" { sniff_image_mime(&data) } else { mime };
    Ok((ptype, Picture { mime, data }))
}

/// Guesses an image MIME type from its content.
pub(crate) fn sniff_image_mime(data: &[u8]) -> String {
    let m = if data.starts_with(&[0xff, 0xd8]) {
        "image/jpeg"
    }
    else if data.starts_with(b"\x89PNG") {
        "image/png"
    }
    else if data.starts_with(b"GIF8") {
        "image/gif"
    }
    else if data.starts_with(b"BM") {
        "image/bmp"
    }
    else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    }
    else {
        "application/octet-stream"
    };
    m.to_string()
}

/// Decodes standard base64, ignoring whitespace. Returns `None` on invalid input.
pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut nbits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise() {
        let mut t = Tags::default();
        t.push("Track", "3/12");
        t.push("year", "1999\0");
        t.push("album artist", "X");
        t.push("artist", "A");
        t.push("artist", "B");
        t.push("artist", "B");
        t.push("comment", "  ");
        t.finish();
        assert_eq!(t.get("TRACKNUMBER"), Some("3"));
        assert_eq!(t.get("TRACKTOTAL"), Some("12"));
        assert_eq!(t.get("DATE"), Some("1999"));
        assert_eq!(t.get("albumartist"), Some("X"));
        assert_eq!(t.fields.iter().filter(|f| f.0 == "ARTIST").count(), 2);
        assert_eq!(t.get("COMMENT"), None);
    }

    #[test]
    fn base64() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVsbG8hIQ==").unwrap(), b"hello!!");
        assert!(base64_decode("a*b").is_none());
    }
}
