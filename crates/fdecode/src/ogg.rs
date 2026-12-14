// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Ogg demuxer, reduced to the first Vorbis logical stream.
//!
//! Timestamps: the raw timeline (see `crate::Backend`) starts at the first frame output by the
//! decoder for the first audio page, and `raw = granule - start_gp`, where `start_gp` is the
//! granule position of the first audio page minus the frames decoded from it. A negative
//! `start_gp` is encoder delay; frames beyond the last granule position are padding.

use std::collections::VecDeque;

use crate::crc::Crc32;
use crate::io::{ReadBytes, Source};
use crate::tags::read_vorbis_comment;
use crate::vorbis::{VorbisDecoder, read_ident_header};
use crate::{Backend, Info, Opened, Picture, Result, Tags, decode_error, unsupported_error};

const PAGE_HEADER_SIZE: usize = 27;
const PAGE_MAX_SIZE: u64 = (PAGE_HEADER_SIZE + 255 + 255 * 255) as u64;
/// Maximum size of a packet assembled from several pages.
const MAX_PACKET_LEN: usize = 16 * 1024 * 1024;
/// Granule position of a page on which no packet ends.
const NO_GP: u64 = u64::MAX;

#[derive(Default)]
struct Page {
    /// File position of the page's capture pattern.
    pos: u64,
    absgp: u64,
    serial: u32,
    sequence: u32,
    is_continuation: bool,
    is_first: bool,
    is_last: bool,
    /// Lengths of the packets (or packet ends) completed on this page.
    packet_lens: Vec<usize>,
    body: Vec<u8>,
}

impl Page {
    /// Iterates over the completed packet pieces, then returns the trailing partial piece.
    fn pieces(&self) -> (Vec<&[u8]>, &[u8]) {
        let mut v = Vec::with_capacity(self.packet_lens.len());
        let mut off = 0;
        for &len in &self.packet_lens {
            v.push(&self.body[off..off + len]);
            off += len;
        }
        (v, &self.body[off..])
    }
}

/// Reads the next valid page at or after the current position, resynchronising past corrupt
/// data. Returns false at end of file.
fn read_page(src: &mut Source, page: &mut Page) -> Result<bool> {
    loop {
        // Synchronise to the capture pattern.
        let mut marker = 0u32;
        let mut n = 0;
        while n < 4 || marker != u32::from_be_bytes(*b"OggS") {
            match src.read_byte() {
                Ok(b) => marker = (marker << 8) | u32::from(b),
                Err(_) => return Ok(false),
            }
            n += 1;
        }
        let sync_pos = src.pos();
        match try_read_page_body(src, page) {
            Ok(true) => {
                page.pos = sync_pos - 4;
                return Ok(true);
            }
            Ok(false) => {
                // Corrupt page: resynchronise just after the capture pattern.
                warn!("ogg: corrupt page at {}", sync_pos - 4);
                src.seek_to(sync_pos)?;
            }
            Err(e) if crate::is_eof(&e) => return Ok(false),
            Err(e) => return Err(e),
        }
    }
}

/// Reads the rest of a page after its capture pattern. Returns false if the page is invalid.
fn try_read_page_body(src: &mut Source, page: &mut Page) -> Result<bool> {
    let mut hdr = [0u8; PAGE_HEADER_SIZE];
    hdr[..4].copy_from_slice(b"OggS");
    src.read_buf_exact(&mut hdr[4..])?;
    let version = hdr[4];
    let flags = hdr[5];
    if version != 0 || flags & 0xf8 != 0 {
        return Ok(false);
    }
    let n_segments = usize::from(hdr[26]);
    let mut segs = [0u8; 255];
    src.read_buf_exact(&mut segs[..n_segments])?;

    page.packet_lens.clear();
    let mut body_len = 0;
    let mut packet_len = 0;
    for &seg in &segs[..n_segments] {
        body_len += usize::from(seg);
        packet_len += usize::from(seg);
        if seg < 255 {
            page.packet_lens.push(packet_len);
            packet_len = 0;
        }
    }
    page.body.resize(body_len, 0);
    src.read_buf_exact(&mut page.body)?;

    let crc = u32::from_le_bytes([hdr[22], hdr[23], hdr[24], hdr[25]]);
    hdr[22..26].fill(0);
    let mut crc32 = Crc32::new(0);
    crc32.process_buf_bytes(&hdr);
    crc32.process_buf_bytes(&segs[..n_segments]);
    crc32.process_buf_bytes(&page.body);
    if crc32.crc() != crc {
        page.packet_lens.clear();
        return Ok(false);
    }

    page.absgp = u64::from_le_bytes(hdr[6..14].try_into().unwrap());
    page.serial = u32::from_le_bytes(hdr[14..18].try_into().unwrap());
    page.sequence = u32::from_le_bytes(hdr[18..22].try_into().unwrap());
    page.is_continuation = flags & 0x01 != 0;
    page.is_first = flags & 0x02 != 0;
    page.is_last = flags & 0x04 != 0;
    Ok(true)
}

/// Reassembles packets of one logical stream from its pages.
#[derive(Default)]
struct Assembler {
    part: Vec<u8>,
    prev_seq: Option<u32>,
}

impl Assembler {
    fn reset(&mut self) {
        self.part.clear();
        self.prev_seq = None;
    }

    /// Returns the packets completed on `page`, saving any trailing partial packet.
    fn packets(&mut self, page: &Page) -> Vec<Vec<u8>> {
        // On a discontinuity, any partial packet is lost.
        if let Some(prev) = self.prev_seq {
            if page.sequence != prev.wrapping_add(1) {
                self.part.clear();
            }
        }
        self.prev_seq = Some(page.sequence);
        if !page.is_continuation {
            self.part.clear();
        }

        let (pieces, partial) = page.pieces();
        let mut out = Vec::with_capacity(pieces.len());
        let mut skip_first = page.is_continuation && self.part.is_empty();
        for piece in pieces {
            if skip_first {
                // The start of this packet was lost.
                skip_first = false;
                continue;
            }
            let mut pkt = std::mem::take(&mut self.part);
            pkt.extend_from_slice(piece);
            out.push(pkt);
        }
        if skip_first {
            // A continuation page without packet start: ignore it entirely.
            return out;
        }
        if !partial.is_empty() {
            if self.part.len() + partial.len() > MAX_PACKET_LEN {
                self.part.clear();
            }
            else {
                self.part.extend_from_slice(partial);
            }
        }
        out
    }
}

/// The headers of the first Vorbis logical stream.
struct Headers {
    serial: u32,
    ident: Vec<u8>,
    comment: Vec<u8>,
    setup: Vec<u8>,
    /// File position of the first audio page.
    data_start: u64,
}

fn read_headers(src: &mut Source) -> Result<Headers> {
    let mut page = Page::default();
    let mut serial = None;
    let mut asm = Assembler::default();
    let mut hdrs: Vec<Vec<u8>> = Vec::new();
    loop {
        if !read_page(src, &mut page)? {
            return decode_error("ogg: missing vorbis headers");
        }
        match serial {
            None => {
                if !page.is_first {
                    continue;
                }
                let (pieces, _) = page.pieces();
                if pieces.first().is_some_and(|p| p.len() >= 7 && &p[..7] == b"\x01vorbis") {
                    serial = Some(page.serial);
                }
                else if pieces.first().is_some_and(|p| p.len() >= 8 && &p[..8] == b"OpusHead") {
                    return unsupported_error("ogg: opus");
                }
                else if pieces.first().is_some_and(|p| p.starts_with(b"\x7fFLAC")) {
                    return unsupported_error("ogg: flac");
                }
                else {
                    continue;
                }
            }
            Some(s) if s != page.serial => continue,
            _ => (),
        }
        for pkt in asm.packets(&page) {
            if hdrs.len() < 3 {
                hdrs.push(pkt);
            }
        }
        if hdrs.len() >= 3 {
            break;
        }
        if page.is_last {
            return decode_error("ogg: missing vorbis headers");
        }
    }
    let serial = serial.unwrap();
    let mut it = hdrs.into_iter();
    let (ident, comment, setup) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
    if !comment.starts_with(b"\x03vorbis") || !setup.starts_with(b"\x05vorbis") {
        return decode_error("ogg: invalid vorbis header packets");
    }
    Ok(Headers { serial, ident, comment, setup, data_start: src.pos() })
}

/// Finds the granule position of the last page of the stream by scanning the end of the file.
fn find_last_gp(src: &mut Source, serial: u32, data_start: u64) -> Result<Option<u64>> {
    let len = src.len();
    let mut scan_start = len.saturating_sub(PAGE_MAX_SIZE).max(data_start);
    let mut page = Page::default();
    loop {
        src.seek_to(scan_start)?;
        let mut last = None;
        while read_page(src, &mut page)? {
            if page.serial == serial && page.absgp != NO_GP {
                last = Some(page.absgp);
            }
        }
        if last.is_some() || scan_start == data_start {
            return Ok(last);
        }
        // Possibly a chained stream: look further back (bounded).
        if len - scan_start >= 16 * PAGE_MAX_SIZE {
            return Ok(None);
        }
        scan_start = scan_start.saturating_sub(4 * PAGE_MAX_SIZE).max(data_start);
    }
}

/// The Ogg Vorbis backend.
pub struct OggVorbis {
    src: Source,
    serial: u32,
    dec: VorbisDecoder,
    channels: usize,
    data_start: u64,
    /// Granule position of the raw timeline's origin.
    start_gp: i64,
    page: Page,
    asm: Assembler,
    /// Decoded packets: raw timestamp and interleaved samples.
    queue: VecDeque<(i64, Vec<f32>)>,
    /// Raw end timestamp of the last decoded page.
    prev_end: Option<i64>,
    ended: bool,
}

impl OggVorbis {
    /// Positions the reader at `pos` (a page start) with fresh decoder state.
    fn reposition(&mut self, pos: u64) -> Result<()> {
        self.src.seek_to(pos)?;
        self.dec.reset();
        self.asm.reset();
        self.queue.clear();
        self.prev_end = None;
        self.ended = false;
        Ok(())
    }

    /// Reads and decodes the next page of the stream. Returns false at end of stream.
    fn decode_page(&mut self) -> Result<bool> {
        loop {
            if !read_page(&mut self.src, &mut self.page)? {
                return Ok(false);
            }
            if self.page.serial != self.serial {
                continue;
            }
            // Whether this page directly follows the previously read one.
            let contiguous = self.asm.prev_seq == Some(self.page.sequence.wrapping_sub(1));
            let packets = self.asm.packets(&self.page);
            let mut decoded = Vec::with_capacity(packets.len());
            let mut total = 0i64;
            for pkt in packets {
                if pkt.first().is_none_or(|b| b & 1 == 1) {
                    // Header (or empty) packet.
                    continue;
                }
                let mut buf = Vec::new();
                match self.dec.decode(&pkt, &mut buf) {
                    Ok(n) => total += n as i64,
                    Err(e) => {
                        // Skip corrupt packets.
                        debug!("ogg: skipping corrupt packet: {e}");
                        buf.clear();
                    }
                }
                decoded.push(buf);
            }
            let is_last = self.page.is_last;
            if !decoded.is_empty() {
                let start = if self.page.pos == self.data_start {
                    0
                }
                else if self.page.absgp == NO_GP || (is_last && contiguous && self.prev_end.is_some())
                {
                    // The last page may be padded: continue from the previous page instead of
                    // counting back from its granule position.
                    match self.prev_end {
                        Some(end) => end,
                        None => continue,
                    }
                }
                else {
                    self.page.absgp as i64 - self.start_gp - total
                };
                let mut ts = start;
                for buf in decoded {
                    let n = (buf.len() / self.channels) as i64;
                    self.queue.push_back((ts, buf));
                    ts += n;
                }
                self.prev_end = Some(ts);
            }
            if is_last {
                self.ended = true;
            }
            return Ok(true);
        }
    }

    /// Bisects the file for the start of the last page whose granule position is below
    /// `target_gp`. Returns `None` if there is no such page.
    fn find_page_before(&mut self, target_gp: i64) -> Result<Option<u64>> {
        let below = |gp: u64| (gp as i64) < target_gp;
        let mut lo = self.data_start;
        let mut hi = self.src.len();
        let mut page = Page::default();
        while hi - lo > 2 * PAGE_MAX_SIZE {
            let mid = lo + (hi - lo) / 2;
            self.src.seek_to(mid)?;
            let mut found = None;
            while read_page(&mut self.src, &mut page)? && page.pos < hi {
                if page.serial == self.serial && page.absgp != NO_GP {
                    found = Some((page.pos, page.absgp));
                    break;
                }
            }
            match found {
                Some((pos, gp)) if below(gp) => lo = pos,
                _ => hi = mid,
            }
        }
        // Linear scan.
        self.src.seek_to(lo)?;
        let mut best = None;
        while read_page(&mut self.src, &mut page)? {
            if page.serial != self.serial || page.absgp == NO_GP {
                continue;
            }
            if !below(page.absgp) {
                break;
            }
            best = Some(page.pos);
        }
        Ok(best)
    }
}

impl Backend for OggVorbis {
    fn byte_pos(&self) -> u64 {
        self.src.pos()
    }

    fn next(&mut self, out: &mut Vec<f32>) -> Result<Option<u64>> {
        loop {
            if let Some((ts, mut buf)) = self.queue.pop_front() {
                // Drop any frames before the start of the raw timeline.
                let mut ts = ts;
                if ts < 0 {
                    let drop = ((-ts) as usize * self.channels).min(buf.len());
                    buf.drain(..drop);
                    ts = 0;
                }
                if buf.is_empty() {
                    continue;
                }
                out.extend_from_slice(&buf);
                return Ok(Some(ts as u64));
            }
            if self.ended || !self.decode_page()? {
                self.ended = true;
                if self.queue.is_empty() {
                    return Ok(None);
                }
            }
        }
    }

    fn seek(&mut self, ts: u64) -> Result<u64> {
        let target_gp = ts as i64 + self.start_gp;
        let pos = self.find_page_before(target_gp)?;
        match pos {
            Some(pos) if pos > self.data_start => self.reposition(pos)?,
            _ => {
                self.reposition(self.data_start)?;
                return Ok(0);
            }
        }
        // Decode up to the first packet with output (the preroll is discarded by the decoder).
        loop {
            while let Some((t, buf)) = self.queue.front() {
                if buf.is_empty() {
                    self.queue.pop_front();
                }
                else {
                    return Ok((*t).max(0) as u64);
                }
            }
            if self.ended || !self.decode_page()? {
                self.ended = true;
                return Ok(ts);
            }
        }
    }
}

/// Everything learned from the headers and the ends of the stream.
struct Parsed {
    serial: u32,
    dec: VorbisDecoder,
    data_start: u64,
    start_gp: i64,
    info: Info,
    delay: u64,
    tags: Tags,
    picture: Option<(u32, Picture)>,
}

fn parse(src: &mut Source, want_picture: bool) -> Result<Parsed> {
    let hdrs = read_headers(src)?;
    let ident = read_ident_header(&mut crate::io::BufReader::new(&hdrs.ident))?;
    let dec = VorbisDecoder::new(&hdrs.ident, &hdrs.setup)?;

    let mut tags = Tags::default();
    let mut picture = None;
    let comment = &hdrs.comment[7..];
    let slot = if want_picture { Some(&mut picture) } else { None };
    let _ = read_vorbis_comment(comment, &mut tags, slot);

    // Determine the start granule position from the first audio page(s).
    let mut page = Page::default();
    let mut asm = Assembler::default();
    let mut prev = None;
    let mut frames_before = 0i64;
    let mut start_gp = 0i64;
    while read_page(src, &mut page)? {
        if page.serial != hdrs.serial {
            continue;
        }
        for pkt in asm.packets(&page) {
            if pkt.first().is_some_and(|b| b & 1 == 0) {
                frames_before += dec.packet_frames(&pkt, &mut prev) as i64;
            }
        }
        if page.absgp != NO_GP {
            start_gp = page.absgp as i64 - frames_before;
            if page.is_last && page.pos == hdrs.data_start {
                // Single page stream: assume it starts at 0; the excess is padding.
                start_gp = start_gp.max(0);
            }
            break;
        }
        if page.is_last {
            break;
        }
    }

    let last_gp = find_last_gp(src, hdrs.serial, hdrs.data_start)?;
    let frames = last_gp.map(|gp| (gp as i64 - start_gp.max(0)).max(0) as u64);
    let delay = (-start_gp).max(0) as u64;

    let rate = ident.sample_rate;
    let bitrate = match frames {
        Some(f) if f > 0 => {
            let bytes = src.len().saturating_sub(hdrs.data_start);
            Some((bytes as f64 * 8.0 * f64::from(rate) / f as f64).round() as u32)
        }
        _ => (ident.bitrate_nom > 0 && ident.bitrate_nom < i32::MAX as u32)
            .then_some(ident.bitrate_nom),
    };
    let info = Info {
        sample_rate: rate,
        channels: ident.n_channels,
        frames,
        bits_per_sample: None,
        codec: "VORBIS",
        bitrate,
    };
    Ok(Parsed {
        serial: hdrs.serial,
        dec,
        data_start: hdrs.data_start,
        start_gp,
        info,
        delay,
        tags,
        picture,
    })
}

pub fn read_meta(src: &mut Source) -> Result<(Info, Tags)> {
    let p = parse(src, false)?;
    Ok((p.info, p.tags))
}

pub fn read_picture(src: &mut Source) -> Result<Option<Picture>> {
    let p = parse(src, true)?;
    Ok(p.picture.map(|(_, p)| p))
}

pub fn open(mut src: Source) -> Result<Opened> {
    let p = parse(&mut src, false)?;
    let mut backend = OggVorbis {
        src,
        serial: p.serial,
        channels: usize::from(p.info.channels),
        dec: p.dec,
        data_start: p.data_start,
        start_gp: p.start_gp,
        page: Page::default(),
        asm: Assembler::default(),
        queue: VecDeque::new(),
        prev_end: None,
        ended: false,
    };
    backend.reposition(p.data_start)?;
    Ok(Opened { info: p.info, delay: p.delay, backend: Box::new(backend) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an Ogg page with the given flags, granule position, sequence and segment payloads.
    fn make_page(flags: u8, gp: u64, seq: u32, segs: &[&[u8]]) -> Vec<u8> {
        let mut p = b"OggS".to_vec();
        p.push(0);
        p.push(flags);
        p.extend_from_slice(&gp.to_le_bytes());
        p.extend_from_slice(&7u32.to_le_bytes());
        p.extend_from_slice(&seq.to_le_bytes());
        p.extend_from_slice(&[0; 4]);
        p.push(segs.len() as u8);
        for s in segs {
            p.push(s.len() as u8);
        }
        for s in segs {
            p.extend_from_slice(s);
        }
        let mut crc = Crc32::new(0);
        crc.process_buf_bytes(&p);
        p[22..26].copy_from_slice(&crc.crc().to_le_bytes());
        p
    }

    fn temp_file(name: &str, data: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("fdecode-ogg-{}-{name}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        path
    }

    #[test]
    fn pages_resync_and_reassemble() {
        let full = [0xaau8; 255];
        let mut data = b"garbage".to_vec();
        data.extend(make_page(0x02, 0, 0, &[b"abc", &full]));
        // A corrupt page (bad CRC) is skipped.
        let mut bad = make_page(0x00, 5, 1, &[b"zz"]);
        bad[29] ^= 1;
        data.extend(bad);
        data.extend(make_page(0x01, 9, 1, &[b"de"]));
        let path = temp_file("pages", &data);
        let mut src = Source::open(&path).unwrap();
        let mut page = Page::default();
        let mut asm = Assembler::default();

        assert!(read_page(&mut src, &mut page).unwrap());
        assert_eq!(page.pos, 7);
        assert!(page.is_first);
        let pkts = asm.packets(&page);
        assert_eq!(pkts, vec![b"abc".to_vec()]);

        assert!(read_page(&mut src, &mut page).unwrap());
        assert_eq!(page.absgp, 9);
        let pkts = asm.packets(&page);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].len(), 257);
        assert_eq!(&pkts[0][255..], b"de");

        assert!(!read_page(&mut src, &mut page).unwrap());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn lost_continuation_is_dropped() {
        let mut asm = Assembler::default();
        let mut page = Page::default();
        page.is_continuation = true;
        page.sequence = 4;
        page.packet_lens = vec![2, 1];
        page.body = b"xyz".to_vec();
        assert_eq!(asm.packets(&page), vec![b"z".to_vec()]);
    }

    /// Checks a real file given in FDECODE_OGG: frame count and seeking.
    #[test]
    #[ignore]
    fn real_file() {
        let Some(path) = std::env::var_os("FDECODE_OGG") else { return };
        let path = std::path::Path::new(&path);
        let (info, _) = crate::read_meta(path).unwrap();
        let mut d = crate::Decoder::open(path).unwrap();
        let mut all = Vec::new();
        while d.read(&mut all).unwrap() > 0 {}
        let ch = usize::from(info.channels);
        assert_eq!(Some((all.len() / ch) as u64), info.frames);
        let total = all.len() / ch;
        for target in [0, 1, 4321, total / 2, total - 1] {
            assert_eq!(d.seek(target as u64).unwrap(), target as u64);
            let mut buf = Vec::new();
            d.read(&mut buf).unwrap();
            assert_eq!(&buf[..], &all[target * ch..target * ch + buf.len()]);
        }
    }
}
