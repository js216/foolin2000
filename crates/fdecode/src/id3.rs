// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! ID3v1, ID3v2 (2.2, 2.3, 2.4) and APE (v1, v2) tag readers.
//!
//! Frames are mapped to upper-case Vorbis-comment style names. Only text, comment, lyrics and
//! picture frames are read; everything else is skipped without being read into memory.

#![allow(dead_code)]

use std::io;

use crate::io::{BufReader, ReadBytes, Source};
use crate::tags::{offer_picture, sniff_image_mime};
use crate::{Picture, Result, Tags};

/// A byte reader that can also seek to an absolute position.
pub(crate) trait SeekAbs: ReadBytes {
    fn seek_abs(&mut self, pos: u64) -> io::Result<()>;
}

impl SeekAbs for Source {
    fn seek_abs(&mut self, pos: u64) -> io::Result<()> {
        self.seek_to(pos).map(|_| ())
    }
}

impl SeekAbs for BufReader<'_> {
    fn seek_abs(&mut self, pos: u64) -> io::Result<()> {
        self.seek_to(pos as usize);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// ID3v2
// ---------------------------------------------------------------------------------------------

/// Parses a complete ID3v2 tag (`buf` starts with the 10-byte "ID3" header), adding its tags to
/// `tags`. If `picture` is given, the best picture (front cover preferred, else the first) is
/// offered to it via `crate::tags::offer_picture`.
pub fn parse_id3v2(
    buf: &[u8],
    tags: &mut Tags,
    picture: Option<&mut Option<(u32, Picture)>>,
) -> Result<()> {
    let mut r = BufReader::new(buf);
    read_id3v2(&mut r, tags, picture).map(|_| ())
}

/// Reads an ID3v2 tag at the current position of `r`. Returns the total size of the tag. Frames
/// that are not needed (including pictures, if `picture` is `None`) are skipped by seeking.
pub(crate) fn read_id3v2<R: SeekAbs>(
    r: &mut R,
    tags: &mut Tags,
    picture: Option<&mut Option<(u32, Picture)>>,
) -> Result<u64> {
    let start = r.pos();
    let mut hdr = [0u8; 10];
    r.read_buf_exact(&mut hdr)?;
    let Some(total) = crate::id3v2_size(&hdr)
    else {
        return crate::decode_error("id3v2: invalid header");
    };
    let version = hdr[3];
    let flags = hdr[5];
    let size = total - 10 - if flags & 0x10 != 0 { 10 } else { 0 };
    let end = start + 10 + size;

    if !(2..=4).contains(&version) || (version == 2 && flags & 0x40 != 0) {
        // Unsupported version or ID3v2.2 compression: skip the tag.
        r.seek_abs(start + total)?;
        return Ok(total);
    }

    if flags & 0x80 != 0 && version < 4 {
        // Tag-wide unsynchronisation: read and decode the whole body, then parse from memory.
        let mut body = r.read_vec_exact(size as usize)?;
        let len = decode_unsynchronisation(&mut body).len();
        body.truncate(len);
        let mut br = BufReader::new(&body);
        let blen = body.len() as u64;
        read_frames(&mut br, version, flags, blen, tags, picture);
    }
    else {
        read_frames(r, version, flags, end, tags, picture);
    }
    r.seek_abs(start + total)?;
    Ok(total)
}

/// Reads the frames of an ID3v2 tag body up to `end`. Errors in the frame structure end the
/// reading silently (keeping what was read so far).
fn read_frames<R: SeekAbs>(
    r: &mut R,
    version: u8,
    tag_flags: u8,
    end: u64,
    tags: &mut Tags,
    mut picture: Option<&mut Option<(u32, Picture)>>,
) {
    let _ = (|| -> Result<()> {
        // Skip the extended header.
        if version >= 3 && tag_flags & 0x40 != 0 {
            if version == 3 {
                let size = r.read_be_u32()?;
                r.ignore_bytes(u64::from(size))?;
            }
            else {
                let b = r.read_quad_bytes()?;
                let size = syncsafe(b);
                r.ignore_bytes(u64::from(size).saturating_sub(4))?;
            }
        }

        let hdr_len: u64 = if version == 2 { 6 } else { 10 };

        while r.pos() + hdr_len <= end {
            let frame_start = r.pos();
            let mut fh = [0u8; 10];
            r.read_buf_exact(&mut fh[..hdr_len as usize])?;

            let (id, size, flags) = if version == 2 {
                let id = [fh[0], fh[1], fh[2], b' '];
                (id, u32::from_be_bytes([0, fh[3], fh[4], fh[5]]), 0u16)
            }
            else {
                let id = [fh[0], fh[1], fh[2], fh[3]];
                let raw = [fh[4], fh[5], fh[6], fh[7]];
                let size = if version == 4 {
                    v24_frame_size(r, raw, frame_start + 10, end)?
                }
                else {
                    u32::from_be_bytes(raw)
                };
                (id, size, u16::from_be_bytes([fh[8], fh[9]]))
            };

            let id_len = if version == 2 { 3 } else { 4 };
            if !id[..id_len].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
                // Padding (or garbage): stop.
                break;
            }

            let body_start = r.pos();
            let body_end = body_start + u64::from(size);
            if body_end > end {
                break;
            }

            let key = if version == 2 { map_v22_id(&id[..3]) } else { Some(id) };
            let is_pic = matches!(&key, Some(k) if k == b"APIC");
            let wanted = match &key {
                Some(_) if is_pic => picture.is_some() && !matches!(picture.as_deref(), Some(Some((3, _)))),
                Some(k) => k[0] == b'T' || k == b"COMM" || k == b"USLT",
                None => false,
            };

            if wanted && size > 0 {
                if let Ok(Some(body)) = read_frame_body(r, version, flags, size) {
                    let k = key.unwrap();
                    if is_pic {
                        if let Some(p) = parse_picture(&body, version == 2) {
                            if let Some(slot) = picture.as_deref_mut() {
                                offer_picture(slot, p);
                            }
                        }
                    }
                    else {
                        parse_text_frame(&k, &body, tags);
                    }
                }
            }
            r.seek_abs(body_end)?;
        }
        Ok(())
    })();
}

/// Decodes a syncsafe 28-bit integer.
fn syncsafe(b: [u8; 4]) -> u32 {
    b.iter().fold(0u32, |a, &x| (a << 7) | u32::from(x & 0x7f))
}

/// Determines the size of an ID3v2.4 frame. Some writers (notably old iTunes) wrote plain 32-bit
/// sizes instead of syncsafe ones. If the syncsafe interpretation does not land on a valid frame
/// boundary but the plain one does, the plain size is used.
fn v24_frame_size<R: SeekAbs>(r: &mut R, raw: [u8; 4], body_start: u64, end: u64) -> Result<u32> {
    let plain = u32::from_be_bytes(raw);
    if raw.iter().any(|b| b & 0x80 != 0) {
        return Ok(plain);
    }
    let ss = syncsafe(raw);
    if ss == plain || plain < 0x80 {
        return Ok(ss);
    }
    let here = r.pos();
    let valid_at = |r: &mut R, size: u32| -> bool {
        let pos = body_start + u64::from(size);
        if pos == end {
            return true;
        }
        if pos + 4 > end {
            return pos <= end;
        }
        if r.seek_abs(pos).is_err() {
            return false;
        }
        match r.read_quad_bytes() {
            Ok(id) => id == [0; 4] || id.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
            Err(_) => false,
        }
    };
    let ss_ok = valid_at(r, ss);
    let size = if !ss_ok && valid_at(r, plain) { plain } else { ss };
    r.seek_abs(here)?;
    Ok(size)
}

/// Reads a frame body, handling the frame format flags. Returns `None` for frames that cannot be
/// read (compressed or encrypted).
fn read_frame_body<R: SeekAbs>(
    r: &mut R,
    version: u8,
    flags: u16,
    size: u32,
) -> Result<Option<Vec<u8>>> {
    let mut skip = 0u32;
    let mut unsync = false;
    match version {
        3 => {
            if flags & 0x0080 != 0 || flags & 0x0040 != 0 {
                return Ok(None);
            }
            if flags & 0x0020 != 0 {
                skip += 1;
            }
        }
        4 => {
            if flags & 0x0008 != 0 || flags & 0x0004 != 0 {
                return Ok(None);
            }
            if flags & 0x0040 != 0 {
                skip += 1;
            }
            if flags & 0x0001 != 0 {
                skip += 4;
            }
            unsync = flags & 0x0002 != 0;
        }
        _ => (),
    }
    if skip > size {
        return Ok(None);
    }
    r.ignore_bytes(u64::from(skip))?;
    let mut body = r.read_vec_exact((size - skip) as usize)?;
    if unsync {
        let len = decode_unsynchronisation(&mut body).len();
        body.truncate(len);
    }
    Ok(Some(body))
}

/// Reverses the ID3v2 unsynchronisation scheme (0xff 0x00 -> 0xff) in place.
pub fn decode_unsynchronisation(buf: &mut [u8]) -> &mut [u8] {
    let len = buf.len();
    if len == 0 {
        return buf;
    }
    let mut src = 0;
    let mut dst = 0;

    while src < len - 1 {
        buf[dst] = buf[src];
        dst += 1;
        src += 1;

        if buf[src - 1] == 0xff && buf[src] == 0x00 {
            src += 1;
        }
    }

    if src < len {
        buf[dst] = buf[src];
        dst += 1;
    }

    &mut buf[..dst]
}

/// Maps an ID3v2.2 3-character frame ID to the equivalent ID3v2.3 ID.
fn map_v22_id(id: &[u8]) -> Option<[u8; 4]> {
    let m: &[u8; 4] = match id {
        b"TT1" => b"TIT1",
        b"TT2" => b"TIT2",
        b"TT3" => b"TIT3",
        b"TP1" => b"TPE1",
        b"TP2" => b"TPE2",
        b"TP3" => b"TPE3",
        b"TP4" => b"TPE4",
        b"TAL" => b"TALB",
        b"TRK" => b"TRCK",
        b"TPA" => b"TPOS",
        b"TYE" => b"TYER",
        b"TCO" => b"TCON",
        b"TCM" => b"TCOM",
        b"TXT" => b"TEXT",
        b"TCR" => b"TCOP",
        b"TPB" => b"TPUB",
        b"TEN" => b"TENC",
        b"TSS" => b"TSSE",
        b"TBP" => b"TBPM",
        b"TRC" => b"TSRC",
        b"TOR" => b"TORY",
        b"TOA" => b"TOPE",
        b"TOT" => b"TOAL",
        b"TLA" => b"TLAN",
        b"TMT" => b"TMED",
        b"TCP" => b"TCMP",
        b"TS2" => b"TSO2",
        b"TSA" => b"TSOA",
        b"TSC" => b"TSOC",
        b"TSP" => b"TSOP",
        b"TST" => b"TSOT",
        b"TXX" => b"TXXX",
        b"COM" => b"COMM",
        b"ULT" => b"USLT",
        b"PIC" => b"APIC",
        _ => return None,
    };
    Some(*m)
}

/// Maps an ID3v2.3/2.4 text frame ID to a Vorbis-comment style name.
fn text_frame_key(id: &[u8; 4]) -> Option<&'static str> {
    Some(match id {
        b"TIT1" => "GROUPING",
        b"TIT2" => "TITLE",
        b"TIT3" => "SUBTITLE",
        b"TPE1" => "ARTIST",
        b"TPE2" => "ALBUMARTIST",
        b"TPE3" => "CONDUCTOR",
        b"TPE4" => "REMIXER",
        b"TALB" => "ALBUM",
        b"TRCK" => "TRACKNUMBER",
        b"TPOS" => "DISCNUMBER",
        b"TYER" | b"TDRC" => "DATE",
        b"TORY" | b"TDOR" => "ORIGINALDATE",
        b"TCON" => "GENRE",
        b"TCOM" => "COMPOSER",
        b"TEXT" => "LYRICIST",
        b"TCOP" => "COPYRIGHT",
        b"TPUB" => "LABEL",
        b"TENC" => "ENCODEDBY",
        b"TSSE" => "ENCODER",
        b"TBPM" => "BPM",
        b"TSRC" => "ISRC",
        b"TOPE" => "ORIGINALARTIST",
        b"TOAL" => "ORIGINALALBUM",
        b"TLAN" => "LANGUAGE",
        b"TMED" => "MEDIA",
        b"TMOO" => "MOOD",
        b"TKEY" => "KEY",
        b"TCMP" => "COMPILATION",
        b"TSOP" => "ARTISTSORT",
        b"TSOA" => "ALBUMSORT",
        b"TSOT" => "TITLESORT",
        b"TSO2" => "ALBUMARTISTSORT",
        b"TSOC" => "COMPOSERSORT",
        b"TSST" => "DISCSUBTITLE",
        b"TDRL" => "RELEASEDATE",
        _ => return None,
    })
}

/// Text encodings of ID3v2 frames.
#[derive(Clone, Copy, PartialEq)]
enum Enc {
    Latin1,
    Utf16,
    Utf16Be,
    Utf8,
}

impl Enc {
    fn from_byte(b: u8) -> Option<Enc> {
        Some(match b {
            0 => Enc::Latin1,
            1 => Enc::Utf16,
            2 => Enc::Utf16Be,
            3 => Enc::Utf8,
            _ => return None,
        })
    }

    fn unit(self) -> usize {
        match self {
            Enc::Utf16 | Enc::Utf16Be => 2,
            _ => 1,
        }
    }
}

/// Splits off one NUL-terminated string from `buf`, returning it and the remainder.
fn split_terminated(buf: &[u8], enc: Enc) -> (&[u8], &[u8]) {
    let u = enc.unit();
    let mut i = 0;
    while i + u <= buf.len() {
        if buf[i..i + u].iter().all(|&b| b == 0) {
            return (&buf[..i], &buf[i + u..]);
        }
        i += u;
    }
    (buf, &[])
}

/// Decodes a string in the given encoding. UTF-16 uses the BOM if present (little-endian if
/// absent, as written by most broken taggers).
fn decode_str(buf: &[u8], enc: Enc) -> String {
    match enc {
        Enc::Latin1 => buf.iter().map(|&b| char::from(b)).collect(),
        Enc::Utf8 => String::from_utf8_lossy(buf).into_owned(),
        Enc::Utf16 | Enc::Utf16Be => {
            let (be, body) = match buf {
                [0xfe, 0xff, rest @ ..] => (true, rest),
                [0xff, 0xfe, rest @ ..] => (false, rest),
                _ => (enc == Enc::Utf16Be, buf),
            };
            let units = body.chunks_exact(2).map(|c| {
                if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) }
            });
            char::decode_utf16(units).map(|c| c.unwrap_or('\u{fffd}')).collect()
        }
    }
}

/// Decodes all NUL-separated strings of a text field.
fn decode_strings(mut buf: &[u8], enc: Enc) -> Vec<String> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let (s, rest) = split_terminated(buf, enc);
        out.push(decode_str(s, enc));
        buf = rest;
    }
    out
}

fn parse_text_frame(id: &[u8; 4], body: &[u8], tags: &mut Tags) {
    let Some((&enc, body)) = body.split_first()
    else {
        return;
    };
    let Some(enc) = Enc::from_byte(enc)
    else {
        return;
    };
    match id {
        b"TXXX" => {
            let (desc, rest) = split_terminated(body, enc);
            let desc = decode_str(desc, enc);
            for v in decode_strings(rest, enc) {
                tags.push(&desc, &v);
            }
        }
        b"COMM" | b"USLT" => {
            if body.len() < 3 {
                return;
            }
            let (desc, rest) = split_terminated(&body[3..], enc);
            let desc = decode_str(desc, enc);
            let desc = desc.trim_matches(|c: char| c == '\0' || c.is_whitespace());
            if !desc.is_empty() {
                // Comments with a description are mostly machine data (iTunNORM, iTunSMPB...).
                return;
            }
            let text = decode_str(rest, enc);
            tags.push(if id == b"COMM" { "COMMENT" } else { "LYRICS" }, &text);
        }
        b"TCON" => {
            for v in decode_strings(body, enc) {
                for g in parse_genre(&v) {
                    tags.push("GENRE", &g);
                }
            }
        }
        _ => {
            let key = match text_frame_key(id) {
                Some(k) => k.to_string(),
                None => String::from_utf8_lossy(id).into_owned(),
            };
            for v in decode_strings(body, enc) {
                tags.push(&key, &v);
            }
        }
    }
}

/// Resolves ID3 genre references: "17", "(17)", "(17)Rock", "(17)(18)", "((text".
fn parse_genre(v: &str) -> Vec<String> {
    let v = v.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    let mut out = Vec::new();
    if let Ok(n) = v.parse::<u8>() {
        if let Some(g) = genre_name(n) {
            out.push(g.to_string());
            return out;
        }
    }
    let mut rest = v;
    while let Some(r) = rest.strip_prefix('(') {
        if r.starts_with('(') {
            // "((" escapes a literal parenthesis.
            break;
        }
        let Some(close) = r.find(')')
        else {
            break;
        };
        let inner = &r[..close];
        match inner {
            "RX" => out.push("Remix".to_string()),
            "CR" => out.push("Cover".to_string()),
            _ => match inner.parse::<u8>().ok().and_then(genre_name) {
                Some(g) => out.push(g.to_string()),
                None => break,
            },
        }
        rest = &r[close + 1..];
    }
    let rest = rest.strip_prefix('(').filter(|r| r.starts_with('(')).unwrap_or(rest);
    if !rest.is_empty() && !out.iter().any(|g| g.eq_ignore_ascii_case(rest)) {
        // A refinement replaces the numeric genre(s) it follows.
        out.clear();
        out.push(rest.to_string());
    }
    out
}

/// Parses an APIC (or ID3v2.2 PIC) frame body.
fn parse_picture(body: &[u8], v22: bool) -> Option<(u32, Picture)> {
    let (&enc, body) = body.split_first()?;
    let enc = Enc::from_byte(enc)?;
    let (mime, body) = if v22 {
        if body.len() < 3 {
            return None;
        }
        let fmt = String::from_utf8_lossy(&body[..3]).to_ascii_lowercase();
        let mime = match fmt.as_str() {
            "jpg" => "image/jpeg".to_string(),
            "png" => "image/png".to_string(),
            _ => String::new(),
        };
        (mime, &body[3..])
    }
    else {
        let (m, rest) = split_terminated(body, Enc::Latin1);
        (decode_str(m, Enc::Latin1), rest)
    };
    let (&ptype, body) = body.split_first()?;
    let (_desc, data) = split_terminated(body, enc);
    if data.is_empty() {
        return None;
    }
    let mime = normalise_mime(&mime, data);
    Some((u32::from(ptype), Picture { mime, data: data.to_vec() }))
}

fn normalise_mime(mime: &str, data: &[u8]) -> String {
    let m = mime.trim().to_ascii_lowercase();
    match m.as_str() {
        "image/jpg" | "jpg" | "jpeg" => "image/jpeg".to_string(),
        "png" => "image/png".to_string(),
        _ if m.starts_with("image/") && m.len() > 6 => m,
        _ => sniff_image_mime(data),
    }
}

// ---------------------------------------------------------------------------------------------
// ID3v1
// ---------------------------------------------------------------------------------------------

/// Parses a 128-byte ID3v1 tag (starting with "TAG").
pub(crate) fn parse_id3v1(buf: &[u8], tags: &mut Tags) {
    if buf.len() < 128 || &buf[..3] != b"TAG" {
        return;
    }
    let buf = &buf[3..];
    let text = |b: &[u8]| -> String {
        b.iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect()
    };
    tags.push("TITLE", &text(&buf[0..30]));
    tags.push("ARTIST", &text(&buf[30..60]));
    tags.push("ALBUM", &text(&buf[60..90]));
    tags.push("DATE", &text(&buf[90..94]));
    if buf[122] == 0 && buf[123] != 0 {
        tags.push("TRACKNUMBER", &buf[123].to_string());
        tags.push("COMMENT", &text(&buf[94..122]));
    }
    else {
        tags.push("COMMENT", &text(&buf[94..124]));
    }
    if let Some(g) = genre_name(buf[124]) {
        tags.push("GENRE", g);
    }
}

fn genre_name(n: u8) -> Option<&'static str> {
    GENRES.get(usize::from(n)).copied()
}

const GENRES: &[&str] = &[
    "Blues", "Classic rock", "Country", "Dance", "Disco", "Funk", "Grunge", "Hip-Hop", "Jazz",
    "Metal", "New Age", "Oldies", "Other", "Pop", "Rhythm and Blues", "Rap", "Reggae", "Rock",
    "Techno", "Industrial", "Alternative", "Ska", "Death metal", "Pranks", "Soundtrack",
    "Euro-Techno", "Ambient", "Trip-Hop", "Vocal", "Jazz & Funk", "Fusion", "Trance", "Classical",
    "Instrumental", "Acid", "House", "Game", "Sound clip", "Gospel", "Noise", "Alternative Rock",
    "Bass", "Soul", "Punk", "Space", "Meditative", "Instrumental Pop", "Instrumental Rock",
    "Ethnic", "Gothic", "Darkwave", "Techno-Industrial", "Electronic", "Pop-Folk", "Eurodance",
    "Dream", "Southern Rock", "Comedy", "Cult", "Gangsta", "Top 40", "Christian Rap", "Pop/Funk",
    "Jungle music", "Native US", "Cabaret", "New Wave", "Psychedelic", "Rave", "Showtunes",
    "Trailer", "Lo-Fi", "Tribal", "Acid Punk", "Acid Jazz", "Polka", "Retro", "Musical",
    "Rock ’n’ Roll", "Hard rock", "Folk", "Folk-Rock", "National Folk", "Swing", "Fast Fusion",
    "Bebop", "Latin", "Revival", "Celtic", "Bluegrass", "Avantgarde", "Gothic Rock",
    "Progressive Rock", "Psychedelic Rock", "Symphonic Rock", "Slow rock", "Big Band", "Chorus",
    "Easy Listening", "Acoustic", "Humour", "Speech", "Chanson", "Opera", "Chamber music",
    "Sonata", "Symphony", "Booty bass", "Primus", "Porn groove", "Satire", "Slow jam", "Club",
    "Tango", "Samba", "Folklore", "Ballad", "Power ballad", "Rhythmic Soul", "Freestyle", "Duet",
    "Punk Rock", "Drum solo", "A cappella", "Euro-House", "Dance Hall", "Goa music", "Drum & Bass",
    "Club-House", "Hardcore Techno", "Terror", "Indie", "BritPop", "Negerpunk", "Polsk Punk",
    "Beat", "Christian Gangsta Rap", "Heavy Metal", "Black Metal", "Crossover",
    "Contemporary Christian", "Christian rock", "Merengue", "Salsa", "Thrash Metal", "Anime",
    "Jpop", "Synthpop", "Abstract", "Art Rock", "Baroque", "Bhangra", "Big beat", "Breakbeat",
    "Chillout", "Downtempo", "Dub", "EBM", "Eclectic", "Electro", "Electroclash", "Emo",
    "Experimental", "Garage", "Global", "IDM", "Illbient", "Industro-Goth", "Jam Band",
    "Krautrock", "Leftfield", "Lounge", "Math Rock", "New Romantic", "Nu-Breakz", "Post-Punk",
    "Post-Rock", "Psytrance", "Shoegaze", "Space Rock", "Trop Rock", "World Music", "Neoclassical",
    "Audiobook", "Audio theatre", "Neue Deutsche Welle", "Podcast", "Indie-Rock", "G-Funk",
    "Dubstep", "Garage Rock", "Psybient",
];

// ---------------------------------------------------------------------------------------------
// APE
// ---------------------------------------------------------------------------------------------

/// Information about an APE tag found before `end`.
pub(crate) struct ApeTag {
    /// Position of the start of the tag (header if present, else first item).
    pub start: u64,
    items_start: u64,
    items_len: u64,
    count: u32,
}

/// Looks for an APE tag footer ending at `end`.
pub(crate) fn find_ape(src: &mut Source, end: u64) -> Result<Option<ApeTag>> {
    if end < 32 {
        return Ok(None);
    }
    src.seek_to(end - 32)?;
    let mut f = [0u8; 32];
    src.read_buf_exact(&mut f)?;
    if &f[..8] != b"APETAGEX" {
        return Ok(None);
    }
    let size = u64::from(u32::from_le_bytes([f[12], f[13], f[14], f[15]]));
    let count = u32::from_le_bytes([f[16], f[17], f[18], f[19]]);
    let flags = u32::from_le_bytes([f[20], f[21], f[22], f[23]]);
    if size < 32 || size > end {
        return Ok(None);
    }
    let items_start = end - size;
    let has_header = flags & 0x8000_0000 != 0;
    let start = if has_header { items_start.saturating_sub(32) } else { items_start };
    Ok(Some(ApeTag { start, items_start, items_len: size - 32, count }))
}

/// Reads the items of an APE tag.
pub(crate) fn read_ape(
    src: &mut Source,
    tag: &ApeTag,
    tags: &mut Tags,
    mut picture: Option<&mut Option<(u32, Picture)>>,
) -> Result<()> {
    src.seek_to(tag.items_start)?;
    let end = tag.items_start + tag.items_len;
    for _ in 0..tag.count {
        if src.pos() + 9 > end {
            break;
        }
        let len = u64::from(src.read_u32()?);
        let flags = src.read_u32()?;
        let mut key = Vec::new();
        loop {
            let b = src.read_u8()?;
            if b == 0 {
                break;
            }
            key.push(b);
            if key.len() > 255 {
                return Ok(());
            }
        }
        let key = String::from_utf8_lossy(&key).into_owned();
        let value_start = src.pos();
        if value_start + len > end {
            break;
        }
        let kind = (flags >> 1) & 3;
        if kind == 0 {
            let v = src.read_vec_exact(len as usize)?;
            let v = String::from_utf8_lossy(&v);
            if !key.eq_ignore_ascii_case("cover art (front)") {
                for s in v.split('\0') {
                    tags.push(&key, s);
                }
            }
        }
        else if kind == 1 && key.to_ascii_lowercase().starts_with("cover art") {
            if let Some(slot) = picture.as_deref_mut() {
                let front = key.eq_ignore_ascii_case("cover art (front)");
                if slot.is_none() || (front && !matches!(slot, Some((3, _)))) {
                    let v = src.read_vec_exact(len as usize)?;
                    // The value is "filename\0" followed by the image data.
                    let data = match v.iter().position(|&b| b == 0) {
                        Some(p) => &v[p + 1..],
                        None => &v[..],
                    };
                    if !data.is_empty() {
                        let p = Picture { mime: sniff_image_mime(data), data: data.to_vec() };
                        offer_picture(slot, (if front { 3 } else { 0 }, p));
                    }
                }
            }
        }
        src.seek_to(value_start + len)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame23(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&(body.len() as u32).to_be_bytes());
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(body);
        v
    }

    fn tag(version: u8, frames: &[u8], padding: usize) -> Vec<u8> {
        let size = frames.len() + padding;
        let mut v = b"ID3".to_vec();
        v.extend_from_slice(&[version, 0, 0]);
        for s in [21, 14, 7, 0] {
            v.push(((size >> s) & 0x7f) as u8);
        }
        v.extend_from_slice(frames);
        v.extend(std::iter::repeat_n(0u8, padding));
        v
    }

    #[test]
    fn id3v23_text_and_picture() {
        let mut frames = frame23(b"TIT2", b"\x00Hello");
        frames.extend(frame23(b"TRCK", b"\x003/12"));
        frames.extend(frame23(b"TCON", b"\x00(17)"));
        // UTF-16 with BOM.
        frames.extend(frame23(b"TPE1", b"\x01\xff\xfeA\x00b\x00"));
        frames.extend(frame23(b"TXXX", b"\x00replaygain_track_gain\x00-6.5 dB"));
        frames.extend(frame23(b"COMM", b"\x00engiTunNORM\x00 0000"));
        frames.extend(frame23(b"COMM", b"\x00eng\x00nice"));
        frames.extend(frame23(b"APIC", b"\x00image/jpg\x00\x03desc\x00\xff\xd8\xff\xe0"));
        let t = tag(3, &frames, 20);
        let mut tags = Tags::default();
        let mut pic = None;
        parse_id3v2(&t, &mut tags, Some(&mut pic)).unwrap();
        assert_eq!(tags.get("TITLE"), Some("Hello"));
        assert_eq!(tags.get("TRACKNUMBER"), Some("3"));
        assert_eq!(tags.get("TRACKTOTAL"), Some("12"));
        assert_eq!(tags.get("GENRE"), Some("Rock"));
        assert_eq!(tags.get("ARTIST"), Some("Ab"));
        assert_eq!(tags.get("REPLAYGAIN_TRACK_GAIN"), Some("-6.5 dB"));
        assert_eq!(tags.get("COMMENT"), Some("nice"));
        let (ty, p) = pic.unwrap();
        assert_eq!(ty, 3);
        assert_eq!(p.mime, "image/jpeg");
        assert_eq!(p.data, b"\xff\xd8\xff\xe0");
    }

    #[test]
    fn id3v24_multi_values_and_plain_sizes() {
        // A v2.4 frame with a non-syncsafe size of 200 (0xc8 has the high bit set).
        let body: Vec<u8> = std::iter::once(3u8).chain(std::iter::repeat_n(b'x', 199)).collect();
        let mut frames = b"TALB".to_vec();
        frames.extend_from_slice(&200u32.to_be_bytes());
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(&body);
        // Multiple values.
        let mut f = b"TPE1".to_vec();
        let b = b"\x03A\x00B";
        f.extend_from_slice(&(b.len() as u32).to_be_bytes());
        f.extend_from_slice(&[0, 0]);
        f.extend_from_slice(b);
        frames.extend(f);
        let t = tag(4, &frames, 0);
        let mut tags = Tags::default();
        parse_id3v2(&t, &mut tags, None).unwrap();
        assert_eq!(tags.get("ALBUM").map(|s| s.len()), Some(199));
        let artists: Vec<_> = tags.fields.iter().filter(|f| f.0 == "ARTIST").collect();
        assert_eq!(artists.len(), 2);
    }

    #[test]
    fn id3v22() {
        let mut frames = b"TT2".to_vec();
        frames.extend_from_slice(&[0, 0, 4]);
        frames.extend_from_slice(b"\x00abc");
        frames.extend_from_slice(b"PIC");
        frames.extend_from_slice(&[0, 0, 9]);
        frames.extend_from_slice(b"\x00PNG\x03\x00\x89PN");
        let t = tag(2, &frames, 4);
        let mut tags = Tags::default();
        let mut pic = None;
        parse_id3v2(&t, &mut tags, Some(&mut pic)).unwrap();
        assert_eq!(tags.get("TITLE"), Some("abc"));
        assert_eq!(pic.unwrap().1.mime, "image/png");
    }

    #[test]
    fn genres() {
        assert_eq!(parse_genre("17"), vec!["Rock"]);
        assert_eq!(parse_genre("(17)(18)"), vec!["Rock", "Techno"]);
        assert_eq!(parse_genre("(17)Hard Stuff"), vec!["Hard Stuff"]);
        assert_eq!(parse_genre("(17)Rock"), vec!["Rock"]);
        assert_eq!(parse_genre("Synth"), vec!["Synth"]);
    }

    #[test]
    fn id3v1() {
        let mut b = vec![0u8; 128];
        b[..3].copy_from_slice(b"TAG");
        b[3..6].copy_from_slice(b"Tit");
        b[93..97].copy_from_slice(b"1987");
        b[126] = 5;
        b[127] = 9;
        let mut tags = Tags::default();
        parse_id3v1(&b, &mut tags);
        assert_eq!(tags.get("TITLE"), Some("Tit"));
        assert_eq!(tags.get("DATE"), Some("1987"));
        assert_eq!(tags.get("TRACKNUMBER"), Some("5"));
        assert_eq!(tags.get("GENRE"), Some("Metal"));
    }
}
