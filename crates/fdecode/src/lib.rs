// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Minimal, dependency-free audio decoding for foolin2000.
//!
//! Supports FLAC, MP3 (MPEG-1/2/2.5 layer III), MP4/M4A (AAC-LC and ALAC), Ogg Vorbis and RIFF
//! WAVE (PCM).
//! Derived from Symphonia 0.6.1.

#![forbid(unsafe_code)]

// No-op logging macros replacing the `log` crate. The arguments are type-checked but never
// evaluated. Being textually scoped, they are visible in all modules declared below.
#[allow(unused_macros)]
macro_rules! debug { ($($t:tt)*) => { if false { let _ = format_args!($($t)*); } } }
#[allow(unused_macros)]
macro_rules! warn { ($($t:tt)*) => { if false { let _ = format_args!($($t)*); } } }
#[allow(unused_macros)]
macro_rules! info { ($($t:tt)*) => { if false { let _ = format_args!($($t)*); } } }
#[allow(unused_macros)]
macro_rules! trace { ($($t:tt)*) => { if false { let _ = format_args!($($t)*); } } }

mod aac;
mod alac;
mod bits;
mod crc;
mod dsp;
mod flac;
mod id3;
mod io;
mod mp3;
mod mp4;
mod ogg;
mod tags;
mod vorbis;
mod wav;

#[cfg(test)]
mod md5;
#[cfg(test)]
mod tests;

use std::fmt;
use std::path::Path;

use crate::io::{ReadBytes, Source};

/// Stream information.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub sample_rate: u32,
    pub channels: u8,
    /// Total number of frames (samples per channel) after gapless trimming, if known.
    pub frames: Option<u64>,
    pub bits_per_sample: Option<u32>,
    /// "FLAC", "MP3", "AAC", "ALAC", "VORBIS" or "PCM".
    pub codec: &'static str,
    /// Average bitrate in bits per second.
    pub bitrate: Option<u32>,
}

/// Tags, with keys normalised to upper-case Vorbis-comment style names.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tags {
    pub fields: Vec<(String, String)>,
}

impl Tags {
    /// Returns the first value of the given key (case-insensitive).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    /// Adds the fields of `other` whose keys this has none of (for a
    /// second tag in a file: the first one wins).
    pub fn fill_missing(&mut self, other: Tags) {
        let have: Vec<String> = self.fields.iter().map(|(k, _)| k.to_ascii_uppercase()).collect();
        self.fields.extend(other.fields.into_iter().filter(|(k, _)| !have.contains(&k.to_ascii_uppercase())));
    }
}

/// An embedded picture.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub mime: String,
    pub data: Vec<u8>,
}

/// Errors.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Unsupported(String),
    Malformed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "i/o error: {e}"),
            Error::Unsupported(s) => write!(f, "unsupported: {s}"),
            Error::Malformed(s) => write!(f, "malformed: {s}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

pub(crate) fn decode_error<T>(desc: &str) -> Result<T> {
    Err(Error::Malformed(desc.to_string()))
}

pub(crate) fn unsupported_error<T>(desc: &str) -> Result<T> {
    Err(Error::Unsupported(desc.to_string()))
}

/// Returns true if the error is an unexpected end of file.
pub(crate) fn is_eof(e: &Error) -> bool {
    matches!(e, Error::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
}

/// A format backend: a demuxer and decoder pair producing interleaved f32 samples.
///
/// Timestamps are in frames on the "raw" timeline of decoder output, i.e. before gapless
/// trimming (encoder delay and padding are still included).
pub(crate) trait Backend: Send {
    /// Decodes the next packet and appends its interleaved samples to `out` (which is empty on
    /// entry). Returns the raw timestamp of the first appended frame, or `None` at end of stream.
    /// Corrupt packets are skipped by the backend; only I/O errors are returned.
    fn next(&mut self, out: &mut Vec<f32>) -> Result<Option<u64>>;

    /// Repositions the stream so that the next packet returned by `next` starts at or before raw
    /// timestamp `ts` (as close as possible), with decoder state valid for output (any preroll
    /// required by the codec is decoded and discarded internally). Returns the raw timestamp of
    /// the next packet.
    fn seek(&mut self, ts: u64) -> Result<u64>;

    /// How far into the file reading has come, in bytes.
    fn byte_pos(&self) -> u64;

    /// Whether `Info::frames` is exact. If not (e.g. estimated from the bitrate), the output is
    /// not cut at `delay + frames`.
    fn exact_length(&self) -> bool {
        true
    }
}

/// What a format module returns when opened for decoding.
pub(crate) struct Opened {
    pub info: Info,
    /// Raw frames to drop at the start (encoder delay + decoder delay).
    pub delay: u64,
    pub backend: Box<dyn Backend>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Flac,
    Mp3,
    Mp4,
    Ogg,
    Wav,
}

/// Reads the size of an ID3v2 tag (including header and footer) starting at the given header.
pub(crate) fn id3v2_size(hdr: &[u8]) -> Option<u64> {
    if hdr.len() >= 10 && &hdr[0..3] == b"ID3" && hdr[3] < 0xff && hdr[6..10].iter().all(|b| b & 0x80 == 0)
    {
        let size = hdr[6..10].iter().fold(0u64, |a, &b| (a << 7) | u64::from(b));
        let footer = if hdr[5] & 0x10 != 0 { 10 } else { 0 };
        Some(10 + size + footer)
    }
    else {
        None
    }
}

fn sniff(src: &mut Source, path: &Path) -> Result<Kind> {
    let mut start = 0u64;
    // Skip any ID3v2 tags (MP3, but also seen prepended to FLAC files).
    let mut hdr = [0u8; 16];
    loop {
        src.seek_to(start)?;
        let n = src.read_buf(&mut hdr)?;
        let hdr = &hdr[..n];
        match id3v2_size(hdr) {
            Some(size) => start += size,
            None => break,
        }
    }
    src.seek_to(start)?;
    let mut hdr = [0u8; 16];
    let n = src.read_buf(&mut hdr)?;
    let hdr = &hdr[..n];
    src.seek_to(0)?;

    if hdr.starts_with(b"fLaC") {
        return Ok(Kind::Flac);
    }
    if hdr.len() >= 12 && &hdr[0..4] == b"RIFF" && &hdr[8..12] == b"WAVE" {
        return Ok(Kind::Wav);
    }
    if hdr.len() >= 8 && &hdr[4..8] == b"ftyp" {
        return Ok(Kind::Mp4);
    }
    if hdr.starts_with(b"OggS") {
        return Ok(Kind::Ogg);
    }
    if hdr.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return unsupported_error("matroska container");
    }
    if hdr.len() >= 4 && mp3::is_frame_header(u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]])) {
        return Ok(Kind::Mp3);
    }
    // Fall back to the extension as a hint.
    let ext = path.extension().map(|e| e.to_ascii_lowercase());
    match ext.as_ref().and_then(|e| e.to_str()) {
        Some("mp3") | Some("mp2") | Some("mpga") => Ok(Kind::Mp3),
        Some("flac") => Ok(Kind::Flac),
        Some("m4a") | Some("mp4") | Some("m4b") => Ok(Kind::Mp4),
        Some("wav") => Ok(Kind::Wav),
        Some("ogg") | Some("oga") => Ok(Kind::Ogg),
        _ => unsupported_error("unrecognised file format"),
    }
}

fn open_source(path: &Path) -> Result<(Source, Kind)> {
    let mut src = Source::open(path)?;
    let kind = sniff(&mut src, path)?;
    Ok((src, kind))
}

/// Fast: reads headers and tags only (no full decode).
pub fn read_meta(path: &Path) -> Result<(Info, Tags)> {
    let (mut src, kind) = open_source(path)?;
    let (info, mut tags) = match kind {
        Kind::Flac => flac::read_meta(&mut src)?,
        Kind::Mp3 => mp3::read_meta(&mut src)?,
        Kind::Mp4 => mp4::read_meta(&mut src)?,
        Kind::Ogg => ogg::read_meta(&mut src)?,
        Kind::Wav => wav::read_meta(&mut src)?,
    };
    tags.finish();
    Ok((info, tags))
}

/// Front cover (or first picture) embedded in the file, if any.
pub fn read_picture(path: &Path) -> Result<Option<Picture>> {
    let (mut src, kind) = open_source(path)?;
    match kind {
        Kind::Flac => flac::read_picture(&mut src),
        Kind::Mp3 => mp3::read_picture(&mut src),
        Kind::Mp4 => mp4::read_picture(&mut src),
        Kind::Ogg => ogg::read_picture(&mut src),
        Kind::Wav => wav::read_picture(&mut src),
    }
}

/// A decoder producing interleaved f32 samples.
pub struct Decoder {
    info: Info,
    backend: Box<dyn Backend>,
    /// Raw frames to drop at the start.
    delay: u64,
    /// Raw timestamp at which output ends (exclusive), if known.
    end: Option<u64>,
    /// Raw timestamp before which output is discarded (after a seek).
    skip_until: u64,
    buf: Vec<f32>,
}

impl Decoder {
    pub fn open(path: &Path) -> Result<Decoder> {
        let (src, kind) = open_source(path)?;
        let opened = match kind {
            Kind::Flac => flac::open(src)?,
            Kind::Mp3 => mp3::open(src)?,
            Kind::Mp4 => mp4::open(src)?,
            Kind::Ogg => ogg::open(src)?,
            Kind::Wav => wav::open(src)?,
        };
        if opened.info.channels == 0 {
            return decode_error("zero channels");
        }
        let end = match opened.backend.exact_length() {
            true => opened.info.frames.map(|f| f + opened.delay),
            false => None,
        };
        Ok(Decoder {
            info: opened.info,
            backend: opened.backend,
            delay: opened.delay,
            end,
            skip_until: opened.delay,
            buf: Vec::new(),
        })
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    /// How far into the file decoding has read, in bytes. The difference
    /// between two calls, over the audio decoded in between, is the
    /// current bitrate.
    pub fn byte_pos(&self) -> u64 {
        self.backend.byte_pos()
    }

    /// Decodes the next chunk and appends interleaved f32 samples (-1..1) to `out`. Returns
    /// frames appended; Ok(0) = end of stream.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<usize> {
        let ch = usize::from(self.info.channels);
        loop {
            self.buf.clear();
            let ts = match self.backend.next(&mut self.buf)? {
                Some(ts) => ts,
                None => return Ok(0),
            };
            let n = (self.buf.len() / ch) as u64;
            let mut lo = ts;
            let mut hi = ts + n;
            if let Some(end) = self.end {
                if lo >= end {
                    return Ok(0);
                }
                hi = hi.min(end);
            }
            lo = lo.max(self.skip_until);
            if lo >= hi {
                continue;
            }
            let a = ((lo - ts) as usize) * ch;
            let b = ((hi - ts) as usize) * ch;
            out.extend_from_slice(&self.buf[a..b]);
            return Ok((hi - lo) as usize);
        }
    }

    /// Seeks to the given frame. Returns the frame actually positioned at.
    pub fn seek(&mut self, frame: u64) -> Result<u64> {
        let frame = match self.end {
            Some(end) => frame.min(end - self.delay),
            None => frame,
        };
        let target = frame + self.delay;
        let landed = self.backend.seek(target)?;
        if landed <= target {
            self.skip_until = target;
            Ok(frame)
        }
        else {
            self.skip_until = landed;
            Ok(landed - self.delay)
        }
    }
}
