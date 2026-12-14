// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! MPEG audio layer III (MP3) elementary stream demuxer and decoder, with ID3v2, APE and ID3v1
//! tags, Xing/Info/LAME and VBRI headers, gapless trimming and sample-accurate seeking.
//!
//! Layers I and II are not supported.

mod common;
mod header;
mod layer3;
mod synthesis;

use crate::id3;
use crate::io::{BufReader, ReadBytes, Source};
use crate::tags::offer_picture;
use crate::{Backend, Info, Opened, Picture, Result, Tags, decode_error, is_eof, unsupported_error};

use common::{FrameHeader, MpegLayer};
use header::MPEG_HEADER_LEN;

/// Returns true if `hdr` (big-endian) is a plausible MPEG audio frame header.
pub fn is_frame_header(hdr: u32) -> bool {
    header::is_frame_header_word_synced(hdr) && header::check_header(hdr)
}

/// Everything learnt from the headers of a file.
struct Probe {
    info: Info,
    /// Encoder + decoder delay to trim at the start (0 without a LAME tag, as in Symphonia).
    delay: u64,
    /// True if `info.frames` is exact (from a Xing/Info or VBRI header), not an estimate.
    exact: bool,
    /// Position of the first audio frame (after any Xing/Info/VBRI frame).
    first_pos: u64,
    /// End of the audio data (start of trailing APE/ID3v1 tags).
    audio_end: u64,
    /// Samples per frame (per channel).
    spf: u64,
}

/// Skips (and optionally parses) the ID3v2 tags at the start of the file. Returns the position
/// after them.
fn read_leading_tags(
    src: &mut Source,
    mut tags: Option<&mut Tags>,
    mut picture: Option<&mut Option<(u32, Picture)>>,
) -> Result<u64> {
    let mut pos = 0;
    loop {
        src.seek_to(pos)?;
        let mut hdr = [0u8; 10];
        if src.read_buf(&mut hdr)? < 10 {
            break;
        }
        let Some(size) = crate::id3v2_size(&hdr)
        else {
            break;
        };
        if let Some(t) = tags.as_deref_mut() {
            src.seek_to(pos)?;
            // A broken tag is not fatal: the audio after it may still be fine.
            // Of several stacked tags the first wins; later ones only add
            // fields it lacks (else values would show twice).
            let mut one = Tags::default();
            let _ = id3::read_id3v2(src, &mut one, picture.as_deref_mut());
            t.fill_missing(one);
        }
        else if let Some(p) = picture.as_deref_mut() {
            src.seek_to(pos)?;
            let _ = id3::read_id3v2(src, &mut Tags::default(), Some(p));
        }
        pos += size;
    }
    Ok(pos)
}

/// Locates trailing tags. Returns the end of the audio data, and optionally parses the APE and
/// ID3v1 tags.
fn read_trailing_tags(
    src: &mut Source,
    ape_tags: Option<&mut Tags>,
    v1_tags: Option<&mut Tags>,
    picture: Option<&mut Option<(u32, Picture)>>,
) -> Result<u64> {
    let mut end = src.len();
    if end >= 128 {
        src.seek_to(end - 128)?;
        let mut buf = [0u8; 128];
        src.read_buf_exact(&mut buf)?;
        if &buf[..3] == b"TAG" {
            if let Some(t) = v1_tags {
                id3::parse_id3v1(&buf, t);
            }
            end -= 128;
        }
    }
    if let Some(ape) = id3::find_ape(src, end)? {
        if ape_tags.is_some() || picture.is_some() {
            let mut scratch = Tags::default();
            let t = match ape_tags {
                Some(t) => t,
                None => &mut scratch,
            };
            let _ = id3::read_ape(src, &ape, t, picture);
        }
        end = ape.start;
    }
    Ok(end)
}

/// Reads the next MPEG audio frame starting the search at the current position. Returns the
/// header, the position of the frame and the whole frame (including its header) if `with_body`.
/// Frames that would extend past `end` are not returned (end of stream).
fn read_frame(
    src: &mut Source,
    end: u64,
    with_body: bool,
) -> Result<(FrameHeader, u64, Vec<u8>)> {
    let eof = || std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "end of mpeg stream");
    loop {
        if src.pos() + MPEG_HEADER_LEN as u64 > end {
            return Err(eof().into());
        }
        let word = header::sync_frame(src)?;
        let pos = src.pos() - MPEG_HEADER_LEN as u64;
        let Ok(hdr) = header::parse_frame_header(word)
        else {
            // Resume the search at the byte after the sync word start.
            src.seek_to(pos + 1)?;
            continue;
        };
        if pos + (MPEG_HEADER_LEN + hdr.frame_size) as u64 > end {
            return Err(eof().into());
        }
        let data = if with_body {
            let mut data = vec![0u8; MPEG_HEADER_LEN + hdr.frame_size];
            data[..MPEG_HEADER_LEN].copy_from_slice(&word.to_be_bytes());
            src.read_buf_exact(&mut data[MPEG_HEADER_LEN..])?;
            data
        }
        else {
            src.seek_to(pos + (MPEG_HEADER_LEN + hdr.frame_size) as u64)?;
            Vec::new()
        };
        return Ok((hdr, pos, data));
    }
}

/// Like `read_frame`, but also checks that a similar frame header follows the frame, to reject
/// false syncs in junk data. Used to find the first frame.
fn read_frame_strict(src: &mut Source, end: u64) -> Result<(FrameHeader, u64, Vec<u8>)> {
    loop {
        let (hdr, pos, data) = read_frame(src, end, true)?;
        let next = src.pos();
        if next + 4 <= end {
            let word = src.read_be_u32()?;
            let similar = header::is_frame_header_word_synced(word)
                && header::parse_frame_header(word).is_ok_and(|c| {
                    c.version == hdr.version
                        && c.layer == hdr.layer
                        && c.sample_rate == hdr.sample_rate
                        && c.n_channels() == hdr.n_channels()
                });
            if !similar {
                src.seek_to(pos + 1)?;
                continue;
            }
        }
        src.seek_to(next)?;
        return Ok((hdr, pos, data));
    }
}

fn probe(src: &mut Source, audio_start: u64, audio_end: u64) -> Result<Probe> {
    src.seek_to(audio_start)?;
    let (hdr, pos, data) = match read_frame_strict(src, audio_end) {
        Ok(f) => f,
        Err(e) if is_eof(&e) => return decode_error("mp3: no mpeg audio frames found"),
        Err(e) => return Err(e),
    };
    if hdr.layer != MpegLayer::Layer3 {
        return unsupported_error("mpeg audio layer 1 and 2 are not supported");
    }
    let spf = u64::from(hdr.num_frames());
    let sample_rate = hdr.sample_rate;
    let mut delay = 0u64;
    let mut first_pos = pos;
    let mut frames = None;
    let mut num_bytes = None;
    let mut exact = false;

    if let Some(xing) = try_read_info_tag(&data, &hdr) {
        first_pos = pos + data.len() as u64;
        let mut padding = 0;
        if let Some(lame) = &xing.lame {
            delay = u64::from(lame.enc_delay);
            padding = u64::from(lame.enc_padding);
        }
        if let Some(n) = xing.num_frames {
            frames = Some((u64::from(n) * spf).saturating_sub(delay + padding));
            exact = true;
        }
        num_bytes = xing.num_bytes.map(u64::from);
    }
    else if let Some(vbri) = try_read_vbri_tag(&data, &hdr) {
        first_pos = pos + data.len() as u64;
        frames = Some(u64::from(vbri.num_mpeg_frames) * spf);
        num_bytes = Some(u64::from(vbri.num_bytes));
        exact = true;
    }

    let audio_bytes = audio_end.saturating_sub(first_pos);

    if frames.is_none() {
        // Estimate the number of MPEG frames from the average size of the first frames.
        src.seek_to(first_pos)?;
        let mut total_len = 0u64;
        let mut n = 0u64;
        while n < 16 && total_len < 16 * 1024 {
            match read_frame(src, audio_end, false) {
                Ok((h, _, _)) => {
                    total_len += (MPEG_HEADER_LEN + h.frame_size) as u64;
                    n += 1;
                }
                Err(e) if is_eof(&e) => break,
                Err(e) => return Err(e),
            }
        }
        if n > 0 {
            let avg = total_len as f64 / n as f64;
            frames = Some((audio_bytes as f64 / avg).round() as u64 * spf);
        }
    }

    let bitrate = match (frames, num_bytes) {
        (Some(f), Some(b)) if f > 0 => {
            Some((b as f64 * 8.0 * f64::from(sample_rate) / (f + delay) as f64) as u32)
        }
        (Some(f), None) if f > 0 && audio_bytes > 0 => {
            Some((audio_bytes as f64 * 8.0 * f64::from(sample_rate) / f as f64) as u32)
        }
        _ => Some(hdr.bitrate),
    };

    let info = Info {
        sample_rate,
        channels: hdr.n_channels() as u8,
        frames,
        bits_per_sample: None,
        codec: "MP3",
        bitrate,
    };
    Ok(Probe { info, delay, exact, first_pos, audio_end, spf })
}

pub fn read_meta(src: &mut Source) -> Result<(Info, Tags)> {
    let mut v2 = Tags::default();
    let mut ape = Tags::default();
    let mut v1 = Tags::default();
    let audio_start = read_leading_tags(src, Some(&mut v2), None)?;
    let audio_end = read_trailing_tags(src, Some(&mut ape), Some(&mut v1), None)?;
    let probe = probe(src, audio_start, audio_end)?;

    // ID3v2 wins; APE adds fields ID3v2 lacks (e.g. MP3Gain's replay gain); ID3v1 only if
    // nothing else was found.
    let mut tags = v2;
    for (k, v) in ape.fields {
        if tags.get(&k).is_none() || tags.fields.iter().any(|f| f.0 == k && f.1 == v) {
            tags.fields.push((k, v));
        }
    }
    if tags.fields.is_empty() {
        tags = v1;
    }
    Ok((probe.info, tags))
}

pub fn read_picture(src: &mut Source) -> Result<Option<Picture>> {
    let mut pic = None;
    read_leading_tags(src, None, Some(&mut pic))?;
    if !matches!(pic, Some((3, _))) {
        let mut ape_pic = None;
        read_trailing_tags(src, None, None, Some(&mut ape_pic))?;
        if let Some(p) = ape_pic {
            offer_picture(&mut pic, p);
        }
    }
    Ok(pic.map(|(_, p)| p))
}

pub fn open(mut src: Source) -> Result<Opened> {
    let audio_start = read_leading_tags(&mut src, None, None)?;
    let audio_end = read_trailing_tags(&mut src, None, None, None)?;
    let p = probe(&mut src, audio_start, audio_end)?;
    src.seek_to(p.first_pos)?;
    let backend = Mp3Backend {
        src,
        audio_end: p.audio_end,
        spf: p.spf,
        channels: usize::from(p.info.channels),
        sample_rate: p.info.sample_rate,
        exact: p.exact,
        layer: Box::new(layer3::Layer3::new()),
        pcm: Box::new([[0.0; 1152]; 2]),
        cur_frame: 0,
        index: Vec::new(),
        index_end: p.first_pos,
    };
    Ok(Opened { info: p.info, delay: p.delay, backend: Box::new(backend) })
}

/// The MP3 backend.
///
/// Timestamps: the raw timestamp of a frame is its index among the audio frames (counted from
/// the first frame after any Xing/Info/VBRI frame) times the samples per frame. Frame positions
/// are recorded in `index` as frames are read, so a seek walks the frame headers (without reading
/// the frame bodies) only over the part of the file not yet indexed, and always lands exactly.
struct Mp3Backend {
    src: Source,
    audio_end: u64,
    spf: u64,
    channels: usize,
    sample_rate: u32,
    exact: bool,
    layer: Box<layer3::Layer3>,
    pcm: Box<[[f32; 1152]; 2]>,
    /// Index of the next frame to be read.
    cur_frame: u64,
    /// Positions of the frames indexed so far.
    index: Vec<u64>,
    /// Position after the last indexed frame.
    index_end: u64,
}

impl Mp3Backend {
    /// Reads the next frame (with body) and records it in the index.
    fn next_frame(&mut self) -> Result<Option<(FrameHeader, Vec<u8>)>> {
        match read_frame(&mut self.src, self.audio_end, true) {
            Ok((hdr, pos, data)) => {
                if self.cur_frame == self.index.len() as u64 {
                    self.index.push(pos);
                    self.index_end = self.src.pos();
                }
                self.cur_frame += 1;
                Ok(Some((hdr, data)))
            }
            Err(e) if is_eof(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Decodes a frame into `pcm`. Frames that fail to decode, or that do not match the stream's
    /// format, produce silence so that the timeline stays intact.
    fn decode(&mut self, hdr: &FrameHeader, data: &[u8]) {
        let ok = hdr.layer == MpegLayer::Layer3
            && hdr.n_channels() == self.channels
            && hdr.sample_rate == self.sample_rate
            && u64::from(hdr.num_frames()) == self.spf
            && self.layer.decode(&data[MPEG_HEADER_LEN..], hdr, &mut self.pcm).is_ok();
        if !ok {
            for ch in self.pcm.iter_mut() {
                ch.fill(0.0);
            }
        }
    }

    /// Extends the frame index to include frame `frame`, or to the end of the stream.
    fn extend_index(&mut self, frame: u64) -> Result<()> {
        if (self.index.len() as u64) > frame {
            return Ok(());
        }
        self.src.seek_to(self.index_end)?;
        while (self.index.len() as u64) <= frame {
            match read_frame(&mut self.src, self.audio_end, false) {
                Ok((_, pos, _)) => {
                    self.index.push(pos);
                    self.index_end = self.src.pos();
                }
                Err(e) if is_eof(&e) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Reads main_data_begin of the indexed frame `i`.
    fn main_data_begin(&mut self, i: usize) -> Result<u64> {
        self.src.seek_to(self.index[i])?;
        let word = self.src.read_be_u32()?;
        let Ok(hdr) = header::parse_frame_header(word)
        else {
            return Ok(0);
        };
        let mut b = [0u8; 4];
        self.src.read_buf_exact(&mut b)?;
        let b = if hdr.has_crc { &b[2..] } else { &b[..2] };
        Ok(if hdr.is_mpeg1() {
            u64::from(u16::from_be_bytes([b[0], b[1]]) >> 7)
        }
        else {
            u64::from(b[0])
        })
    }

    /// Returns the earliest frame whose data the bit reservoir of frame `i` may reference.
    fn reservoir_start(&mut self, i: usize) -> Result<usize> {
        let mdb = self.main_data_begin(i)?;
        let mut j = i;
        while j > 0 && self.index[i] - self.index[j] < mdb {
            j -= 1;
        }
        Ok(j)
    }
}

impl Backend for Mp3Backend {
    fn byte_pos(&self) -> u64 {
        self.src.pos()
    }

    fn next(&mut self, out: &mut Vec<f32>) -> Result<Option<u64>> {
        let ts = self.cur_frame * self.spf;
        let Some((hdr, data)) = self.next_frame()?
        else {
            return Ok(None);
        };
        self.decode(&hdr, &data);
        let n = self.spf as usize;
        out.reserve(n * self.channels);
        if self.channels == 1 {
            out.extend_from_slice(&self.pcm[0][..n]);
        }
        else {
            for i in 0..n {
                out.push(self.pcm[0][i]);
                out.push(self.pcm[1][i]);
            }
        }
        Ok(Some(ts))
    }

    fn seek(&mut self, ts: u64) -> Result<u64> {
        let target = ts / self.spf;
        self.extend_index(target)?;
        let n = self.index.len() as u64;
        self.layer = Box::new(layer3::Layer3::new());
        if target >= n {
            // Past the end.
            self.src.seek_to(self.index_end)?;
            self.cur_frame = n;
            return Ok(n * self.spf);
        }
        let f = target as usize;
        // Frame f's output depends on its own main data, and on the previous frame (IMDCT
        // overlap and synthesis filter state), which in turn needs its own main data. Start
        // decoding early enough to fill the bit reservoir for both, plus one extra frame since
        // the byte distance between headers overestimates the main data they carry.
        let mut start = self.reservoir_start(f)?;
        if f > 0 {
            start = start.min(self.reservoir_start(f - 1)?.saturating_sub(1));
        }
        let start = start.saturating_sub(1);
        self.src.seek_to(self.index[start])?;
        self.cur_frame = start as u64;
        while self.cur_frame < target {
            match self.next_frame()? {
                Some((hdr, data)) => self.decode(&hdr, &data),
                None => break,
            }
        }
        Ok(self.cur_frame * self.spf)
    }

    fn exact_length(&self) -> bool {
        self.exact
    }
}

const XING_TAG_ID: [u8; 4] = *b"Xing";
const INFO_TAG_ID: [u8; 4] = *b"Info";

/// The LAME tag is an extension to the Xing/Info tag.
struct LameTag {
    enc_delay: u32,
    enc_padding: u32,
}

/// The Xing/Info tag.
struct XingInfoTag {
    num_frames: Option<u32>,
    num_bytes: Option<u32>,
    lame: Option<LameTag>,
}

/// CRC-16 (reflected, polynomial 0xa001), as used by the LAME tag.
fn crc16_lame(buf: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in buf {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xa001 } else { crc >> 1 };
        }
    }
    crc
}

/// Try to read a Xing/Info tag from the provided MPEG frame.
fn try_read_info_tag(buf: &[u8], header: &FrameHeader) -> Option<XingInfoTag> {
    try_read_info_tag_inner(buf, header).ok().flatten()
}

fn try_read_info_tag_inner(buf: &[u8], header: &FrameHeader) -> Result<Option<XingInfoTag>> {
    if !is_maybe_info_tag(buf, header) {
        return Ok(None);
    }

    // The position of the Xing/Info tag relative to the end of the header. This is equal to the
    // side information length for the frame. The CRC is not included in this offset calculation.
    let offset = MPEG_HEADER_LEN + header.side_info_len();

    let mut reader = BufReader::new(&buf[offset..]);

    let id = reader.read_quad_bytes()?;

    if id != XING_TAG_ID && id != INFO_TAG_ID {
        return Ok(None);
    }

    let flags = reader.read_be_u32()?;

    let num_frames = if flags & 0x1 != 0 { Some(reader.read_be_u32()?) } else { None };
    let num_bytes = if flags & 0x2 != 0 { Some(reader.read_be_u32()?) } else { None };

    if flags & 0x4 != 0 {
        // The TOC is not used: seeking walks the frame headers for exact positions.
        reader.ignore_bytes(100)?;
    }

    if flags & 0x8 != 0 {
        let _quality = reader.read_be_u32()?;
    }

    /// The full LAME extension size.
    const LAME_EXT_LEN: u64 = 36;
    /// The minimal LAME extension size up-to the encode delay & padding fields.
    const MIN_LAME_EXT_LEN: u64 = 24;

    // The LAME extension may not always be present, or complete. The important fields in the
    // extension are within the first 24 bytes. Therefore, try to read those if they're available.
    let lame = if reader.bytes_available() >= MIN_LAME_EXT_LEN {
        let mut encoder = [0; 9];
        reader.read_buf_exact(&mut encoder)?;

        // Revision, lowpass, replay gain peak, radio and audiophile replay gain, encoding flags
        // and ABR bitrate.
        reader.ignore_bytes(1 + 1 + 4 + 2 + 2 + 1 + 1)?;

        let (enc_delay, enc_padding) = {
            let trim = reader.read_be_u24()?;

            if encoder[..4] == *b"LAME" || encoder[..4] == *b"Lavf" || encoder[..4] == *b"Lavc" {
                let delay = 528 + 1 + (trim >> 12);
                let padding = trim & ((1 << 12) - 1);

                (delay, padding.saturating_sub(528 + 1))
            }
            else {
                (0, 0)
            }
        };

        // If possible, check the tag CRC.
        let crc = if reader.bytes_available() >= LAME_EXT_LEN - MIN_LAME_EXT_LEN {
            // Misc, MP3 gain, preset and surround info, music length, music CRC.
            reader.ignore_bytes(1 + 1 + 2 + 4 + 2)?;

            // The tag CRC. LAME always includes this CRC regardless of the protection bit, but
            // other encoders may only do so if the protection bit is set.
            if header.has_crc || encoder[..4] == *b"LAME" {
                let crc_pos = offset + reader.pos() as usize;
                let crc = reader.read_be_u16()?;
                Some((crc, crc16_lame(&buf[..crc_pos])))
            }
            else {
                None
            }
        }
        else {
            None
        };

        // If there was no CRC written, then assume the tag is correct. Accept a written CRC of 0
        // which defacto means to ignore the CRC.
        let is_tag_ok = crc.is_none_or(|(crc, computed)| crc == 0 || crc == computed);

        if is_tag_ok { Some(LameTag { enc_delay, enc_padding }) } else { None }
    }
    else {
        None
    };

    Ok(Some(XingInfoTag { num_frames, num_bytes, lame }))
}

/// Perform a fast check to see if the packet contains a Xing/Info tag.
fn is_maybe_info_tag(buf: &[u8], header: &FrameHeader) -> bool {
    const MIN_XING_TAG_LEN: usize = 8;

    if header.layer != MpegLayer::Layer3 {
        return false;
    }

    let offset = MPEG_HEADER_LEN + header.side_info_len();

    if buf.len() < offset + MIN_XING_TAG_LEN {
        return false;
    }

    let id = &buf[offset..offset + 4];

    if id != XING_TAG_ID && id != INFO_TAG_ID {
        return false;
    }

    // The side information, which follows the header and optional CRC, should be zeroed.
    !buf[header.header_size()..offset].iter().any(|&b| b != 0)
}

const VBRI_TAG_ID: [u8; 4] = *b"VBRI";

/// The contents of a VBRI tag.
struct VbriTag {
    num_bytes: u32,
    num_mpeg_frames: u32,
}

/// Try to read a VBRI tag from the provided MPEG frame.
fn try_read_vbri_tag(buf: &[u8], header: &FrameHeader) -> Option<VbriTag> {
    try_read_vbri_tag_inner(buf, header).ok().flatten()
}

fn try_read_vbri_tag_inner(buf: &[u8], header: &FrameHeader) -> Result<Option<VbriTag>> {
    if !is_maybe_vbri_tag(buf, header) {
        return Ok(None);
    }

    let mut reader = BufReader::new(buf);

    // The VBRI tag is always 32 bytes after the header.
    reader.ignore_bytes(MPEG_HEADER_LEN as u64 + 32)?;

    let id = reader.read_quad_bytes()?;

    if id != VBRI_TAG_ID {
        return Ok(None);
    }

    let version = reader.read_be_u16()?;

    if version != 1 {
        return Ok(None);
    }

    let _delay = reader.read_be_u16()?;
    let _quality = reader.read_be_u16()?;

    let num_bytes = reader.read_be_u32()?;
    let num_mpeg_frames = reader.read_be_u32()?;

    Ok(Some(VbriTag { num_bytes, num_mpeg_frames }))
}

/// Perform a fast check to see if the packet contains a VBRI tag.
fn is_maybe_vbri_tag(buf: &[u8], header: &FrameHeader) -> bool {
    const MIN_VBRI_TAG_LEN: usize = 26;
    const VBRI_TAG_OFFSET: usize = MPEG_HEADER_LEN + 32;

    if header.layer != MpegLayer::Layer3 {
        return false;
    }

    if buf.len() < VBRI_TAG_OFFSET + MIN_VBRI_TAG_LEN {
        return false;
    }

    let id = &buf[VBRI_TAG_OFFSET..VBRI_TAG_OFFSET + 4];

    if id != VBRI_TAG_ID {
        return false;
    }

    // The bytes preceeding the VBRI tag (mostly the side information) should be all 0.
    !buf[header.header_size()..VBRI_TAG_OFFSET].iter().any(|&b| b != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp3::common::{ChannelMode, Emphasis, MpegVersion};

    fn test_header(has_crc: bool) -> FrameHeader {
        FrameHeader {
            version: MpegVersion::Mpeg1,
            layer: MpegLayer::Layer3,
            bitrate: 128000,
            sample_rate: 44100,
            sample_rate_idx: 0,
            channel_mode: ChannelMode::Stereo,
            emphasis: Emphasis::None,
            is_copyrighted: false,
            is_original: false,
            has_padding: false,
            has_crc,
            frame_size: 417,
        }
    }

    #[test]
    fn test_is_maybe_info_tag_with_crc() {
        let header = test_header(true);
        let mut buf = vec![0u8; 100];
        buf[0..4].copy_from_slice(&[0xff, 0xfa, 0x90, 0x44]);
        buf[4] = 0x12;
        buf[5] = 0x34;
        buf[36..40].copy_from_slice(b"Xing");
        assert!(is_maybe_info_tag(&buf, &header));
    }

    #[test]
    fn test_is_maybe_vbri_tag_with_crc() {
        let header = test_header(true);
        let mut buf = vec![0u8; 100];
        buf[0..4].copy_from_slice(&[0xff, 0xfa, 0x90, 0x44]);
        buf[4] = 0x12;
        buf[5] = 0x34;
        buf[36..40].copy_from_slice(b"VBRI");
        assert!(is_maybe_vbri_tag(&buf, &header));
    }

    #[test]
    fn lame_crc() {
        // CRC-16/ARC check value.
        assert_eq!(crc16_lame(b"123456789"), 0xbb3d);
    }

    #[test]
    fn frame_header_sniff() {
        assert!(is_frame_header(0xfffb_9064));
        assert!(!is_frame_header(0x4944_3303));
    }

    /// Decodes the MP3 files listed (one per line) in the file named by $FDECODE_MP3_LIST and
    /// prints info, tags and decoded frame counts.
    #[test]
    #[ignore]
    fn real_files() {
        let Ok(list) = std::env::var("FDECODE_MP3_LIST")
        else {
            return;
        };
        let list = std::fs::read(list).unwrap();
        for line in list.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            use std::os::unix::ffi::OsStrExt;
            let path = std::path::Path::new(std::ffi::OsStr::from_bytes(line));
            match crate::read_meta(path) {
                Ok((info, tags)) => println!("{info:?} {:?}", tags.fields),
                Err(e) => println!("ERR {e}"),
            }
            if let Ok(mut d) = crate::Decoder::open(path) {
                let mut buf = Vec::new();
                let mut n = 0u64;
                loop {
                    buf.clear();
                    match d.read(&mut buf) {
                        Ok(0) => break,
                        Ok(k) => n += k as u64,
                        Err(e) => {
                            println!("read error {e}");
                            break;
                        }
                    }
                }
                println!("decoded {n} frames, info {:?}", d.info().frames);
            }
        }
    }
}
