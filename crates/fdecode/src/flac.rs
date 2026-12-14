// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Native FLAC: metadata blocks, frame parsing and decoding.
//!
//! Unlike Symphonia, frames are decoded directly from a window of file data: the end of a frame
//! is found by decoding it, then verified with the frame's CRC-16. On any error the decoder
//! resynchronises on the next frame header with a valid CRC-8.

use std::cmp;
use std::num::Wrapping;

use crate::bits::{BitReaderLtr, FiniteBitStream, ReadBitsLtr, sign_extend_leq32_to_i32};
use crate::crc::{Crc8Ccitt, Crc16Ansi};
use crate::io::{BufReader, ReadBytes, Source};
use crate::tags::{offer_picture, read_flac_picture, read_vorbis_comment};
use crate::{Backend, Info, Opened, Picture, Result, Tags, decode_error, unsupported_error};

/// The maximum FLAC frame size.
const FLAC_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub(crate) struct StreamInfo {
    pub block_len_min: u16,
    pub block_len_max: u16,
    pub frame_byte_len_max: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub n_samples: Option<u64>,
    pub md5: Option<[u8; 16]>,
}

impl StreamInfo {
    fn read(buf: &[u8]) -> Result<StreamInfo> {
        let mut reader = BufReader::new(buf);
        let mut info = StreamInfo {
            block_len_min: reader.read_be_u16()?,
            block_len_max: reader.read_be_u16()?,
            ..Default::default()
        };
        if info.block_len_min < 16 || info.block_len_max < 16 {
            return decode_error("flac: minimum block length is 16 samples");
        }
        if info.block_len_max < info.block_len_min {
            return decode_error("flac: maximum block length is less than the minimum");
        }
        let _frame_byte_len_min = reader.read_be_u24()?;
        info.frame_byte_len_max = reader.read_be_u24()?;

        let mut br = BitReaderLtr::new(reader.read_buf_bytes_ref(8)?);
        info.sample_rate = br.read_bits_leq32(20)?;
        if info.sample_rate < 1 || info.sample_rate > 655_350 {
            return decode_error("flac: stream sample rate out of bounds");
        }
        info.channels = br.read_bits_leq32(3)? + 1;
        info.bits_per_sample = br.read_bits_leq32(5)? + 1;
        if info.bits_per_sample < 4 {
            return decode_error("flac: stream bits per sample are out of bounds");
        }
        info.n_samples = match br.read_bits_leq64(36)? {
            0 => None,
            samples => Some(samples),
        };
        let mut md5 = [0; 16];
        reader.read_buf_exact(&mut md5)?;
        if md5 != [0; 16] {
            info.md5 = Some(md5);
        }
        Ok(info)
    }
}

/// Everything read from the metadata blocks.
struct Header {
    info: StreamInfo,
    tags: Tags,
    picture: Option<(u32, Picture)>,
    /// Seek points: (sample number, byte offset from the first frame).
    seek_points: Vec<(u64, u64)>,
    /// Byte offset of the first frame.
    audio_start: u64,
}

/// Reads the stream marker and metadata blocks. Picture blocks are only read when `pictures` is
/// set; otherwise they are skipped without reading.
fn read_header(src: &mut Source, pictures: bool) -> Result<Header> {
    // Skip (but parse) any ID3v2 tags prepended to the file.
    let mut id3_tags = Tags::default();
    let mut picture = None;
    let mut pos = 0;
    loop {
        src.seek_to(pos)?;
        let mut hdr = [0u8; 10];
        let n = src.read_buf(&mut hdr)?;
        match crate::id3v2_size(&hdr[..n]) {
            Some(size) => {
                src.seek_to(pos)?;
                let buf = src.read_vec_exact(size as usize)?;
                let pic = if pictures { Some(&mut picture) } else { None };
                let _ = crate::id3::parse_id3v2(&buf, &mut id3_tags, pic);
                pos += size;
            }
            None => break,
        }
    }
    src.seek_to(pos)?;

    let mut marker = [0u8; 4];
    src.read_buf_exact(&mut marker)?;
    if &marker != b"fLaC" {
        return unsupported_error("flac: missing flac stream marker");
    }

    let mut info = None;
    let mut tags = Tags::default();
    let mut has_comment = false;
    let mut seek_points = Vec::new();

    loop {
        let hdr = src.read_u8()?;
        let is_last = hdr & 0x80 != 0;
        let block_type = hdr & 0x7f;
        let len = src.read_be_u24()? as usize;
        match block_type {
            0 => {
                if len != 34 {
                    return decode_error("flac: invalid stream info block size");
                }
                info = Some(StreamInfo::read(&src.read_vec_exact(len)?)?);
            }
            3 => {
                let buf = src.read_vec_exact(len)?;
                let mut r = BufReader::new(&buf);
                for _ in 0..len / 18 {
                    let sample = r.read_be_u64()?;
                    let offset = r.read_be_u64()?;
                    let _frames = r.read_be_u16()?;
                    // Skip placeholder points.
                    if sample != u64::MAX {
                        seek_points.push((sample, offset));
                    }
                }
            }
            4 => {
                let buf = src.read_vec_exact(len)?;
                // A malformed comment block is not fatal.
                let _ = read_vorbis_comment(&buf, &mut tags, None);
                has_comment = true;
            }
            6 if pictures => {
                let buf = src.read_vec_exact(len)?;
                if let Ok(p) = read_flac_picture(&buf) {
                    offer_picture(&mut picture, p);
                }
            }
            _ => src.ignore_bytes(len as u64)?,
        }
        if is_last {
            break;
        }
    }

    let info = match info {
        Some(info) => info,
        None => return decode_error("flac: missing stream info block"),
    };
    seek_points.sort_unstable();
    let tags = if has_comment || id3_tags.fields.is_empty() { tags } else { id3_tags };
    Ok(Header { info, tags, picture, seek_points, audio_start: src.pos() })
}

fn make_info(si: &StreamInfo, src: &Source, audio_start: u64) -> Result<Info> {
    if si.channels > 8 || si.bits_per_sample > 32 {
        return unsupported_error("flac: unsupported channel count or bit depth");
    }
    let bitrate = si.n_samples.filter(|&n| n > 0).map(|n| {
        let bytes = src.len().saturating_sub(audio_start);
        (bytes as f64 * 8.0 * f64::from(si.sample_rate) / n as f64) as u32
    });
    Ok(Info {
        sample_rate: si.sample_rate,
        channels: si.channels as u8,
        frames: si.n_samples,
        bits_per_sample: Some(si.bits_per_sample),
        codec: "FLAC",
        bitrate,
    })
}

pub fn read_meta(src: &mut Source) -> Result<(Info, Tags)> {
    let h = read_header(src, false)?;
    let info = make_info(&h.info, src, h.audio_start)?;
    Ok((info, h.tags))
}

pub fn read_picture(src: &mut Source) -> Result<Option<Picture>> {
    let h = read_header(src, true)?;
    Ok(h.picture.map(|p| p.1))
}

/// The MD5 of the decoded audio stored in STREAMINFO (for tests).
#[cfg(test)]
pub fn stream_md5(path: &std::path::Path) -> Option<[u8; 16]> {
    let mut src = Source::open(path).ok()?;
    read_header(&mut src, false).ok()?.info.md5
}

pub fn open(mut src: Source) -> Result<Opened> {
    let h = read_header(&mut src, false)?;
    let info = make_info(&h.info, &src, h.audio_start)?;
    let fixed_block_len =
        if h.info.block_len_min == h.info.block_len_max { Some(h.info.block_len_max) } else { None };
    let backend = FlacBackend {
        win_pos: h.audio_start,
        src,
        si: h.info,
        fixed_block_len,
        seek_points: h.seek_points,
        audio_start: h.audio_start,
        win: Vec::new(),
        off: 0,
        eof: false,
        planes: Vec::new(),
    };
    Ok(Opened { info, delay: 0, backend: Box::new(backend) })
}

// Frame header

#[derive(Debug)]
enum BlockSequence {
    BySample(u64),
    ByFrame(u32),
}

#[derive(Debug)]
enum ChannelAssignment {
    Independant(u32),
    LeftSide,
    MidSide,
    RightSide,
}

struct FrameHeader {
    block_sequence: BlockSequence,
    block_num_samples: u16,
    channel_assignment: ChannelAssignment,
    bits_per_sample: Option<u32>,
    sample_rate: Option<u32>,
}

/// Reads a frame header from the start of `buf` (including the sync code), verifying its CRC-8.
/// Returns the header and its length in bytes.
fn read_frame_header(buf: &[u8]) -> Result<(FrameHeader, usize)> {
    let mut reader = BufReader::new(buf);
    let sync = reader.read_be_u16()?;
    if sync & 0xfffe != 0xfff8 {
        return decode_error("flac: no frame sync");
    }
    let variable = sync & 0x1 != 0;

    let desc = reader.read_be_u16()?;
    let block_size_enc = u32::from((desc & 0xf000) >> 12);
    let sample_rate_enc = u32::from((desc & 0x0f00) >> 8);
    let channels_enc = u32::from((desc & 0x00f0) >> 4);
    let bits_per_sample_enc = u32::from((desc & 0x000e) >> 1);

    if (desc & 0x0001) == 1 {
        return decode_error("flac: frame header reserved bit is not set to mandatory value");
    }

    let block_sequence = if !variable {
        match utf8_decode_be_u64(&mut reader)? {
            Some(frame) if frame <= 0x7fff_ffff => BlockSequence::ByFrame(frame as u32),
            _ => return decode_error("flac: frame sequence number is not valid"),
        }
    }
    else {
        match utf8_decode_be_u64(&mut reader)? {
            Some(sample) if sample <= 0x000f_ffff_ffff => BlockSequence::BySample(sample),
            _ => return decode_error("flac: sample sequence number is not valid"),
        }
    };

    let block_num_samples = match block_size_enc {
        0x1 => 192,
        0x2..=0x5 => 576 * (1 << (block_size_enc - 2)),
        0x6 => u16::from(reader.read_u8()?) + 1,
        0x7 => {
            let block_size = reader.read_be_u16()?;
            if block_size == 0xffff {
                return decode_error("flac: block size not allowed to be greater than 65535");
            }
            block_size + 1
        }
        0x8..=0xf => 256 * (1 << (block_size_enc - 8)),
        _ => return decode_error("flac: block size set to reserved value"),
    };

    let sample_rate = match sample_rate_enc {
        0x0 => None,
        0x1 => Some(88_200),
        0x2 => Some(176_400),
        0x3 => Some(192_000),
        0x4 => Some(8_000),
        0x5 => Some(16_000),
        0x6 => Some(22_050),
        0x7 => Some(24_000),
        0x8 => Some(32_000),
        0x9 => Some(44_100),
        0xa => Some(48_000),
        0xb => Some(96_000),
        0xc => Some(u32::from(reader.read_u8()?) * 1000),
        0xd => Some(u32::from(reader.read_be_u16()?)),
        0xe => Some(u32::from(reader.read_be_u16()?) * 10),
        _ => return decode_error("flac: sample rate set to reserved value"),
    };

    let bits_per_sample = match bits_per_sample_enc {
        0x0 => None,
        0x1 => Some(8),
        0x2 => Some(12),
        0x4 => Some(16),
        0x5 => Some(20),
        0x6 => Some(24),
        0x7 => Some(32),
        _ => return decode_error("flac: bits per sample set to reserved value"),
    };

    let channel_assignment = match channels_enc {
        0x0..=0x7 => ChannelAssignment::Independant(channels_enc + 1),
        0x8 => ChannelAssignment::LeftSide,
        0x9 => ChannelAssignment::RightSide,
        0xa => ChannelAssignment::MidSide,
        _ => return decode_error("flac: channel assignment set to reserved value"),
    };

    let len = reader.pos() as usize;
    let mut crc8 = Crc8Ccitt::new(0);
    crc8.process_buf_bytes(&buf[..len]);
    if reader.read_u8()? != crc8.crc() {
        return decode_error("flac: computed frame header CRC does not match expected CRC");
    }

    let header =
        FrameHeader { block_sequence, block_num_samples, channel_assignment, bits_per_sample, sample_rate };
    Ok((header, len + 1))
}

/// Decodes a big-endian unsigned integer encoded via extended UTF8 (up to 7 bytes, 36 bits).
fn utf8_decode_be_u64<B: ReadBytes>(src: &mut B) -> Result<Option<u64>> {
    let mut state = u64::from(src.read_u8()?);
    let mask: u8 = match state {
        0x00..=0x7f => return Ok(Some(state)),
        0xc0..=0xdf => 0x1f,
        0xe0..=0xef => 0x0f,
        0xf0..=0xf7 => 0x07,
        0xf8..=0xfb => 0x03,
        0xfc..=0xfd => 0x01,
        0xfe => 0x00,
        _ => return Ok(None),
    };
    state &= u64::from(mask);
    for _i in 2..mask.leading_zeros() {
        state = (state << 6) | u64::from(src.read_u8()? & 0x3f);
    }
    Ok(Some(state))
}

// Backend

struct FlacBackend {
    src: Source,
    si: StreamInfo,
    fixed_block_len: Option<u16>,
    seek_points: Vec<(u64, u64)>,
    audio_start: u64,
    /// Window of file data starting at file position `win_pos`.
    win: Vec<u8>,
    win_pos: u64,
    /// Read offset in `win`.
    off: usize,
    /// The window reaches the end of the file.
    eof: bool,
    /// Planar decode buffers.
    planes: Vec<Vec<i32>>,
}

/// Why decoding a frame from the window failed.
enum FrameError {
    /// Not enough data in the window.
    NeedMore,
    /// The frame is corrupt (or this is not a frame).
    Corrupt,
}

impl FlacBackend {
    /// Ensures at least `want` unread bytes in the window, unless at end of file.
    fn fill(&mut self, want: usize) -> Result<()> {
        if self.win.len() - self.off >= want || self.eof {
            return Ok(());
        }
        // Drop consumed data.
        self.win.drain(..self.off);
        self.win_pos += self.off as u64;
        self.off = 0;
        self.src.seek_to(self.win_pos + self.win.len() as u64)?;
        let mut chunk = vec![0u8; cmp::max(want - self.win.len(), 64 * 1024)];
        while self.win.len() < want {
            let n = self.src.read_buf(&mut chunk)?;
            if n == 0 {
                self.eof = true;
                break;
            }
            self.win.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }

    /// Repositions the window at an absolute file position.
    fn reset_to(&mut self, pos: u64) {
        self.win.clear();
        self.off = 0;
        self.win_pos = pos;
        self.eof = false;
    }

    /// Frame timestamp from its header.
    fn frame_ts(&self, h: &FrameHeader) -> u64 {
        match h.block_sequence {
            BlockSequence::BySample(s) => s,
            BlockSequence::ByFrame(f) => {
                u64::from(f) * u64::from(self.fixed_block_len.unwrap_or(h.block_num_samples))
            }
        }
    }

    /// Checks if a header is consistent with the stream.
    fn plausible(&self, h: &FrameHeader) -> bool {
        h.sample_rate.is_none_or(|r| r == self.si.sample_rate)
            && h.bits_per_sample.is_none_or(|b| b == self.si.bits_per_sample)
            && h.block_num_samples <= self.si.block_len_max.max(16)
            && match h.channel_assignment {
                ChannelAssignment::Independant(n) => n == self.si.channels,
                _ => self.si.channels == 2,
            }
    }

    /// Tries to decode a frame at the start of `buf`. On success, returns the header and the
    /// frame length in bytes; samples are left in `self.planes`.
    fn decode_frame(&mut self, buf: &[u8], at_eof: bool) -> std::result::Result<(FrameHeader, usize), FrameError> {
        let (header, hlen) = match read_frame_header(buf) {
            Ok(h) => h,
            Err(_) if buf.len() < 16 && !at_eof => return Err(FrameError::NeedMore),
            Err(_) => return Err(FrameError::Corrupt),
        };
        if !self.plausible(&header) {
            return Err(FrameError::Corrupt);
        }
        let bps = header.bits_per_sample.unwrap_or(self.si.bits_per_sample);
        let n = usize::from(header.block_num_samples);
        let channels = self.si.channels as usize;
        self.planes.resize_with(channels, Vec::new);
        for p in self.planes.iter_mut() {
            p.clear();
            p.resize(n, 0);
        }

        let mut bs = BitReaderLtr::new(&buf[hlen..]);
        let res = decode_subframes(&mut bs, &header.channel_assignment, bps, &mut self.planes);
        let bits_used = (buf.len() - hlen) as u64 * 8 - bs.bits_left();
        let frame_len = hlen + bits_used.div_ceil(8) as usize + 2;
        // Running out of data looks like a decoding error: tell the two apart by whether the
        // reader reached the end of the window.
        let exhausted = bs.bits_left() < 64;
        if (res.is_err() && exhausted) || frame_len > buf.len() {
            return Err(if at_eof { FrameError::Corrupt } else { FrameError::NeedMore });
        }
        if res.is_err() {
            return Err(FrameError::Corrupt);
        }
        let mut crc = Crc16Ansi::new(0);
        crc.process_buf_bytes(&buf[..frame_len - 2]);
        if crc.crc() != u16::from_be_bytes([buf[frame_len - 2], buf[frame_len - 1]]) {
            return Err(FrameError::Corrupt);
        }
        Ok((header, frame_len))
    }

    /// Finds the first plausible frame header at or after absolute file position `pos`, reading
    /// at most `limit` bytes. Returns its position and timestamp.
    fn probe(&mut self, pos: u64, limit: usize) -> Result<Option<(u64, u64)>> {
        self.reset_to(pos);
        self.fill(limit)?;
        let win = std::mem::take(&mut self.win);
        let mut found = None;
        let mut i = 0;
        while i + 1 < win.len() {
            if win[i] == 0xff && win[i + 1] & 0xfe == 0xf8 {
                if let Ok((h, _)) = read_frame_header(&win[i..]) {
                    if self.plausible(&h) {
                        found = Some((pos + i as u64, self.frame_ts(&h)));
                        break;
                    }
                }
            }
            i += 1;
        }
        self.win = win;
        Ok(found)
    }
}

impl Backend for FlacBackend {
    fn byte_pos(&self) -> u64 {
        self.src.pos()
    }

    fn next(&mut self, out: &mut Vec<f32>) -> Result<Option<u64>> {
        let mut want = cmp::max(self.si.frame_byte_len_max as usize + 32, 64 * 1024);
        loop {
            self.fill(want)?;
            if self.off >= self.win.len() {
                return Ok(None);
            }
            let win = std::mem::take(&mut self.win);
            let res = self.decode_frame(&win[self.off..], self.eof);
            self.win = win;
            match res {
                Ok((header, len)) => {
                    self.off += len;
                    let ts = self.frame_ts(&header);
                    let bps = header.bits_per_sample.unwrap_or(self.si.bits_per_sample);
                    let scale = 1.0 / (1u64 << (bps - 1)) as f32;
                    let n = usize::from(header.block_num_samples);
                    out.reserve(n * self.planes.len());
                    for i in 0..n {
                        for p in &self.planes {
                            out.push(p[i] as f32 * scale);
                        }
                    }
                    return Ok(Some(ts));
                }
                Err(FrameError::NeedMore) if want < FLAC_MAX_FRAME_SIZE && !self.eof => {
                    want *= 2;
                }
                Err(_) => {
                    // Corrupt frame: resynchronise on the next sync code.
                    debug!("flac: skipping corrupt frame at {}", self.win_pos + self.off as u64);
                    self.off += 1;
                    while self.off + 1 < self.win.len()
                        && !(self.win[self.off] == 0xff && self.win[self.off + 1] & 0xfe == 0xf8)
                    {
                        self.off += 1;
                    }
                    if self.off + 1 >= self.win.len() && self.eof {
                        self.off = self.win.len();
                    }
                }
            }
        }
    }

    fn seek(&mut self, ts: u64) -> Result<u64> {
        let file_len = self.src.len();
        // Initial bracket from the seek table.
        let mut lo = (self.audio_start, 0u64);
        let mut hi = file_len;
        for &(sample, offset) in &self.seek_points {
            let pos = self.audio_start + offset;
            if pos >= file_len {
                break;
            }
            if sample <= ts {
                lo = (pos, sample);
            }
            else {
                hi = pos;
                break;
            }
        }

        // Bisection on byte position: `lo` is always a frame starting at or before `ts`.
        let probe_len = cmp::max(self.si.frame_byte_len_max as usize * 2, 64 * 1024);
        while hi > lo.0 + probe_len as u64 {
            let mid = lo.0 + (hi - lo.0) / 2;
            match self.probe(mid, probe_len)? {
                Some((pos, t)) if pos < hi && t <= ts && t >= lo.1 => lo = (pos, t),
                _ => hi = mid,
            }
        }

        self.reset_to(lo.0);
        Ok(lo.1)
    }
}

// Subframe decoding.

fn decode_subframes(
    bs: &mut BitReaderLtr<'_>,
    assignment: &ChannelAssignment,
    bps: u32,
    planes: &mut [Vec<i32>],
) -> Result<()> {
    let side_ok = bps < 32;
    match *assignment {
        ChannelAssignment::Independant(channels) => {
            for plane in planes.iter_mut().take(channels as usize) {
                read_subframe(bs, bps, plane)?;
            }
        }
        ChannelAssignment::LeftSide if side_ok => {
            let (left, side) = planes.split_at_mut(1);
            read_subframe(bs, bps, &mut left[0])?;
            read_subframe(bs, bps + 1, &mut side[0])?;
            decorrelate_left_side(&left[0], &mut side[0]);
        }
        ChannelAssignment::MidSide if side_ok => {
            let (mid, side) = planes.split_at_mut(1);
            read_subframe(bs, bps, &mut mid[0])?;
            read_subframe(bs, bps + 1, &mut side[0])?;
            decorrelate_mid_side(&mut mid[0], &mut side[0]);
        }
        ChannelAssignment::RightSide if side_ok => {
            let (side, right) = planes.split_at_mut(1);
            read_subframe(bs, bps + 1, &mut side[0])?;
            read_subframe(bs, bps, &mut right[0])?;
            decorrelate_right_side(&right[0], &mut side[0]);
        }
        _ => return unsupported_error("flac: 33-bit side channel"),
    }
    Ok(())
}

fn decorrelate_left_side(left: &[i32], side: &mut [i32]) {
    for (s, l) in side.iter_mut().zip(left) {
        *s = l.wrapping_sub(*s);
    }
}

fn decorrelate_mid_side(mid: &mut [i32], side: &mut [i32]) {
    for (m, s) in mid.iter_mut().zip(side) {
        // M = L/2 + R/2 and S = L - R; therefore L = (2M + (S&1) + S) / 2 and
        // R = (2M + (S&1) - S) / 2.
        let mid = (m.wrapping_shl(1)) | (*s & 1);
        let side = *s;
        *m = mid.wrapping_add(side) >> 1;
        *s = mid.wrapping_sub(side) >> 1;
    }
}

fn decorrelate_right_side(right: &[i32], side: &mut [i32]) {
    for (s, r) in side.iter_mut().zip(right) {
        *s = s.wrapping_add(*r);
    }
}

#[derive(Debug)]
enum SubFrameType {
    Constant,
    Verbatim,
    FixedLinear(u32),
    Linear(u32),
}

fn read_subframe<B: ReadBitsLtr>(bs: &mut B, frame_bps: u32, buf: &mut [i32]) -> Result<()> {
    // First sub-frame bit must always 0.
    if bs.read_bool()? {
        return decode_error("flac: subframe padding is not 0");
    }

    let subframe_type_enc = bs.read_bits_leq32(6)?;
    let subframe_type = match subframe_type_enc {
        0x00 => SubFrameType::Constant,
        0x01 => SubFrameType::Verbatim,
        0x08..=0x0f => {
            let order = subframe_type_enc & 0x07;
            if order > 4 {
                return decode_error("flac: fixed predictor orders of greater than 4 are invalid");
            }
            SubFrameType::FixedLinear(order)
        }
        0x20..=0x3f => SubFrameType::Linear((subframe_type_enc & 0x1f) + 1),
        _ => return decode_error("flac: subframe type set to reserved value"),
    };

    // Wasted bits per sample.
    let dropped_bps = if bs.read_bool()? { bs.read_unary_zeros()? + 1 } else { 0 };
    if dropped_bps > frame_bps {
        return decode_error("flac: dropped bits per sample is greater than the frame bits per sample");
    }
    let bps = frame_bps - dropped_bps;

    match subframe_type {
        SubFrameType::Constant => decode_constant(bs, bps, buf)?,
        SubFrameType::Verbatim => decode_verbatim(bs, bps, buf)?,
        SubFrameType::FixedLinear(order) => decode_fixed_linear(bs, bps, order, buf)?,
        SubFrameType::Linear(order) => decode_linear(bs, bps, order, buf)?,
    };

    if dropped_bps > 0 {
        for sample in buf.iter_mut() {
            *sample = sample.wrapping_shl(dropped_bps);
        }
    }
    Ok(())
}

fn decode_constant<B: ReadBitsLtr>(bs: &mut B, bps: u32, buf: &mut [i32]) -> Result<()> {
    let const_sample = sign_extend_leq32_to_i32(bs.read_bits_leq32(bps)?, bps);
    buf.fill(const_sample);
    Ok(())
}

fn decode_verbatim<B: ReadBitsLtr>(bs: &mut B, bps: u32, buf: &mut [i32]) -> Result<()> {
    for sample in buf.iter_mut() {
        *sample = sign_extend_leq32_to_i32(bs.read_bits_leq32(bps)?, bps);
    }
    Ok(())
}

fn decode_fixed_linear<B: ReadBitsLtr>(bs: &mut B, bps: u32, order: u32, buf: &mut [i32]) -> Result<()> {
    if order as usize > buf.len() {
        return decode_error("flac: fixed predictor order is greater than the block size");
    }
    decode_verbatim(bs, bps, &mut buf[..order as usize])?;
    decode_residual(bs, order, buf)?;
    fixed_predict(order, buf);
    Ok(())
}

fn decode_linear<B: ReadBitsLtr>(bs: &mut B, bps: u32, order: u32, buf: &mut [i32]) -> Result<()> {
    if order as usize > buf.len() {
        return decode_error("flac: predictor order is greater than the block size");
    }
    decode_verbatim(bs, bps, &mut buf[0..order as usize])?;

    // Quantized linear predictor (QLP) coefficients precision in bits (1-16).
    let qlp_precision = bs.read_bits_leq32(4)? + 1;
    if qlp_precision > 15 {
        return decode_error("flac: qlp precision set to reserved value");
    }

    // QLP coefficients bit shift [-16, 15].
    let qlp_coeff_shift = sign_extend_leq32_to_i32(bs.read_bits_leq32(5)?, 5);
    if qlp_coeff_shift < 0 {
        return unsupported_error("flac: lpc shifts less than 0 are not supported");
    }

    let mut qlp_coeffs = [0i32; 32];
    for c in qlp_coeffs.iter_mut().rev().take(order as usize) {
        *c = sign_extend_leq32_to_i32(bs.read_bits_leq32(qlp_precision)?, qlp_precision);
    }

    decode_residual(bs, order, buf)?;

    #[inline(always)]
    fn lpc<const N: usize>(order: u32, coeffs: &[i32; 32], coeff_shift: i32, buf: &mut [i32]) {
        let coeffs_n = (&coeffs[32 - N..32]).try_into().expect("slice has exactly N elements");
        lpc_predict::<N>(order as usize, coeffs_n, coeff_shift as u32, buf);
    }

    match order {
        0..=4 => lpc::<4>(order, &qlp_coeffs, qlp_coeff_shift, buf),
        5..=6 => lpc::<6>(order, &qlp_coeffs, qlp_coeff_shift, buf),
        7..=8 => lpc::<8>(order, &qlp_coeffs, qlp_coeff_shift, buf),
        9..=10 => lpc::<10>(order, &qlp_coeffs, qlp_coeff_shift, buf),
        11..=12 => lpc::<12>(order, &qlp_coeffs, qlp_coeff_shift, buf),
        _ => lpc::<32>(order, &qlp_coeffs, qlp_coeff_shift, buf),
    };
    Ok(())
}

fn decode_residual<B: ReadBitsLtr>(bs: &mut B, n_prelude_samples: u32, buf: &mut [i32]) -> Result<()> {
    let param_bit_width = match bs.read_bits_leq32(2)? {
        0x0 => 4,
        0x1 => 5,
        _ => return decode_error("flac: residual method set to reserved value"),
    };

    let order = bs.read_bits_leq32(4)?;
    let n_partitions = 1usize << order;
    let n_partition_samples = buf.len() >> order;

    if n_prelude_samples as usize > n_partition_samples {
        return decode_error("flac: residual partition too small for given predictor order");
    }
    if n_partitions * n_partition_samples != buf.len() {
        return decode_error("flac: block size is not same as encoded residual");
    }

    decode_rice_partition(bs, param_bit_width, &mut buf[n_prelude_samples as usize..n_partition_samples])?;
    for buf_chunk in buf[n_partition_samples..].chunks_mut(n_partition_samples) {
        decode_rice_partition(bs, param_bit_width, buf_chunk)?;
    }
    Ok(())
}

fn decode_rice_partition<B: ReadBitsLtr>(bs: &mut B, param_bit_width: u32, buf: &mut [i32]) -> Result<()> {
    let rice_param = bs.read_bits_leq32(param_bit_width)?;

    if rice_param < (1 << param_bit_width) - 1 {
        for sample in buf.iter_mut() {
            let q = bs.read_unary_zeros()?;
            let r = bs.read_bits_leq32(rice_param)?;
            *sample = rice_signed_to_i32(q.wrapping_shl(rice_param) | r);
        }
    }
    else {
        // Escaped partition: binary encoded residuals.
        let residual_bits = bs.read_bits_leq32(5)?;
        for sample in buf.iter_mut() {
            *sample = sign_extend_leq32_to_i32(bs.read_bits_leq32(residual_bits)?, residual_bits);
        }
    }
    Ok(())
}

#[inline(always)]
fn rice_signed_to_i32(word: u32) -> i32 {
    // 0 1 2 3 4 ... => 0 -1 1 -2 2 ...
    let div2 = (word >> 1) as i32;
    let sign = -((word & 0x1) as i32);
    div2 ^ sign
}

fn fixed_predict(order: u32, buf: &mut [i32]) {
    debug_assert!(order <= 4);
    match order {
        0 => (),
        1 => {
            for i in 1..buf.len() {
                buf[i] = buf[i].wrapping_add(buf[i - 1]);
            }
        }
        2 => {
            for i in 2..buf.len() {
                let a = Wrapping(-1) * Wrapping(i64::from(buf[i - 2]));
                let b = Wrapping(2) * Wrapping(i64::from(buf[i - 1]));
                buf[i] = buf[i].wrapping_add((a + b).0 as i32);
            }
        }
        3 => {
            for i in 3..buf.len() {
                let a = Wrapping(1) * Wrapping(i64::from(buf[i - 3]));
                let b = Wrapping(-3) * Wrapping(i64::from(buf[i - 2]));
                let c = Wrapping(3) * Wrapping(i64::from(buf[i - 1]));
                buf[i] = buf[i].wrapping_add((a + b + c).0 as i32);
            }
        }
        4 => {
            for i in 4..buf.len() {
                let a = Wrapping(-1) * Wrapping(i64::from(buf[i - 4]));
                let b = Wrapping(4) * Wrapping(i64::from(buf[i - 3]));
                let c = Wrapping(-6) * Wrapping(i64::from(buf[i - 2]));
                let d = Wrapping(4) * Wrapping(i64::from(buf[i - 1]));
                buf[i] = buf[i].wrapping_add((a + b + c + d).0 as i32);
            }
        }
        _ => unreachable!(),
    };
}

/// Generalized LPC decoder. Coefficients are stored in reverse order in `coeffs` with the first
/// coefficient at the end; the first `order` samples in `buf` are warm-up samples.
fn lpc_predict<const N: usize>(order: usize, coeffs: &[i32; N], coeff_shift: u32, buf: &mut [i32]) {
    debug_assert!(order <= coeffs.len());
    debug_assert!(order <= buf.len());

    let n_prefill = cmp::min(N, buf.len()) - order;
    for i in order..order + n_prefill {
        let predicted = coeffs[N - order..N]
            .iter()
            .zip(&buf[i - order..i])
            .map(|(&c, &sample)| c as i64 * sample as i64)
            .fold(0i64, i64::wrapping_add);
        buf[i] = buf[i].wrapping_add((predicted >> coeff_shift) as i32);
    }

    if buf.len() <= N {
        return;
    }

    for i in N..buf.len() {
        let predicted = coeffs
            .iter()
            .zip(&buf[i - N..i])
            .map(|(&c, &s)| i64::from(c) * i64::from(s))
            .fold(0i64, i64::wrapping_add);
        buf[i] = buf[i].wrapping_add((predicted >> coeff_shift) as i32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_rice_signed_to_i32() {
        assert_eq!(rice_signed_to_i32(0), 0);
        assert_eq!(rice_signed_to_i32(1), -1);
        assert_eq!(rice_signed_to_i32(2), 1);
        assert_eq!(rice_signed_to_i32(9), -5);
        assert_eq!(rice_signed_to_i32(10), 5);
        assert_eq!(rice_signed_to_i32(u32::MAX), -2_147_483_648);
    }

    #[test]
    fn verify_utf8_decode_be_u64() {
        let data = [
            0x24, 0xc2, 0xa2, 0xe0, 0xa4, 0xb9, 0xe2, 0x82, //
            0xac, 0xf0, 0x90, 0x8d, 0x88, 0xff, 0x80, 0xbf, //
        ];
        let mut stream = BufReader::new(&data);
        assert_eq!(utf8_decode_be_u64(&mut stream).unwrap(), Some(36));
        assert_eq!(utf8_decode_be_u64(&mut stream).unwrap(), Some(162));
        assert_eq!(utf8_decode_be_u64(&mut stream).unwrap(), Some(2361));
        assert_eq!(utf8_decode_be_u64(&mut stream).unwrap(), Some(8364));
        assert_eq!(utf8_decode_be_u64(&mut stream).unwrap(), Some(66376));
        assert_eq!(utf8_decode_be_u64(&mut stream).unwrap(), None);
    }
}
