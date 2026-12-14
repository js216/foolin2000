// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! ISO/MP4 (M4A) demuxer for the first AAC or ALAC audio track, with iTunes (ilst) metadata.
//!
//! Only non-fragmented files are supported. Gapless playback uses the iTunSMPB tag or, failing
//! that, the track's edit list.

use crate::aac::AacDecoder;
use crate::alac::AlacDecoder;
use crate::io::{BufReader, ReadBytes, Source};
use crate::tags::{offer_picture, sniff_image_mime};
use crate::{Backend, Info, Opened, Picture, Result, Tags, decode_error, is_eof, unsupported_error};

/// Upper bound on the moov atom size read into memory.
const MAX_MOOV_SIZE: u64 = 256 << 20;

/// Iterates over the child atoms in a buffer, yielding (type, content).
struct Atoms<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Atoms<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Atoms { buf, pos: 0 }
    }
}

impl<'a> Iterator for Atoms<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let rest = &self.buf[self.pos..];
        if rest.len() < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as u64;
        let typ = [rest[4], rest[5], rest[6], rest[7]];
        let (hdr, size) = match size32 {
            0 => (8, rest.len() as u64),
            1 => {
                if rest.len() < 16 {
                    return None;
                }
                let mut b = [0u8; 8];
                b.copy_from_slice(&rest[8..16]);
                (16, u64::from_be_bytes(b))
            }
            s => (8, s),
        };
        if size < hdr as u64 || size > rest.len() as u64 {
            // Truncated or corrupt: stop iterating.
            self.pos = self.buf.len();
            return None;
        }
        self.pos += size as usize;
        Some((typ, &rest[hdr..size as usize]))
    }
}

fn find<'a>(buf: &'a [u8], typ: &[u8; 4]) -> Option<&'a [u8]> {
    Atoms::new(buf).find(|(t, _)| t == typ).map(|(_, c)| c)
}

fn be_u16(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).map(|s| u16::from_be_bytes([s[0], s[1]]))
}

fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn be_u64(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 8).map(|s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_be_bytes(a)
    })
}

/// Reads the moov atom of the file into memory.
fn read_moov(src: &mut Source) -> Result<Vec<u8>> {
    let len = src.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        src.seek_to(pos)?;
        let size32 = u64::from(src.read_be_u32()?);
        let typ = src.read_quad_bytes()?;
        let (hdr, size) = match size32 {
            0 => (8, len - pos),
            1 => (16, src.read_be_u64()?),
            s => (8, s),
        };
        if size < hdr {
            return decode_error("mp4: invalid atom size");
        }
        if &typ == b"moov" {
            if size > MAX_MOOV_SIZE {
                return unsupported_error("mp4: moov atom too large");
            }
            let body = size.min(len - pos) - hdr;
            return Ok(src.read_vec_exact(body as usize)?);
        }
        if &typ == b"moof" {
            return unsupported_error("mp4: fragmented files");
        }
        pos += size;
    }
    decode_error("mp4: no moov atom")
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Codec {
    Aac,
    Alac,
}

/// The parsed audio track.
struct Track {
    codec: Codec,
    /// AudioSpecificConfig (AAC) or magic cookie (ALAC).
    config: Vec<u8>,
    /// Media timescale (mdhd).
    timescale: u32,
    /// Sample entry sample rate and channels (fallbacks).
    entry_rate: u32,
    entry_channels: u16,
    /// First non-empty edit: (media_time in media timescale, duration in movie timescale).
    edit: Option<(i64, u64)>,
    stbl: Vec<u8>,
}

struct Movie {
    timescale: u32,
    track: Track,
}

fn parse_audio_entry(typ: &[u8; 4], e: &[u8]) -> Option<(Codec, Vec<u8>, u32, u16)> {
    // SampleEntry: 6 reserved + 2 data ref index; AudioSampleEntry: version, revision, vendor,
    // channels, sample size, compression id, packet size, sample rate (16.16).
    let version = be_u16(e, 8)?;
    let channels = be_u16(e, 16)?;
    let rate = be_u32(e, 24)? >> 16;
    let mut child_off = 28;
    let mut rate = rate;
    let mut channels = channels;
    match version {
        1 => child_off += 16,
        2 => {
            let r = f64::from_bits(be_u64(e, 32)?);
            rate = r as u32;
            channels = be_u32(e, 40)? as u16;
            child_off += 36;
        }
        _ => (),
    }
    let children = e.get(child_off..)?;
    // QuickTime files may wrap the codec atoms in a 'wave' atom.
    let lookup = |name: &[u8; 4]| find(children, name).or_else(|| find(children, b"wave").and_then(|w| find(w, name)));
    match typ {
        b"mp4a" => {
            let esds = lookup(b"esds")?;
            let (oti, asc) = parse_esds(esds.get(4..)?)?;
            if !matches!(oti, 0x40 | 0x66 | 0x67 | 0x68) {
                return None;
            }
            Some((Codec::Aac, asc, rate, channels))
        }
        b"alac" => {
            let alac = lookup(b"alac")?;
            Some((Codec::Alac, alac.get(4..)?.to_vec(), rate, channels))
        }
        _ => None,
    }
}

/// Parses an ES descriptor, returning the object type indication and decoder specific info.
fn parse_esds(buf: &[u8]) -> Option<(u8, Vec<u8>)> {
    fn desc(r: &mut BufReader<'_>) -> Option<(u8, usize)> {
        let tag = r.read_u8().ok()?;
        let mut len = 0usize;
        for _ in 0..4 {
            let b = r.read_u8().ok()?;
            len = (len << 7) | usize::from(b & 0x7f);
            if b & 0x80 == 0 {
                break;
            }
        }
        Some((tag, len))
    }
    let mut r = BufReader::new(buf);
    let (tag, _) = desc(&mut r)?;
    if tag != 0x03 {
        return None;
    }
    r.read_be_u16().ok()?;
    let flags = r.read_u8().ok()?;
    if flags & 0x80 != 0 {
        r.ignore_bytes(2).ok()?;
    }
    if flags & 0x40 != 0 {
        let n = r.read_u8().ok()?;
        r.ignore_bytes(u64::from(n)).ok()?;
    }
    if flags & 0x20 != 0 {
        r.ignore_bytes(2).ok()?;
    }
    let (tag, len) = desc(&mut r)?;
    if tag != 0x04 {
        return None;
    }
    let dc = r.read_buf_bytes_ref(len.min(r.bytes_available() as usize)).ok()?;
    let mut r = BufReader::new(dc);
    let oti = r.read_u8().ok()?;
    r.ignore_bytes(12).ok()?;
    let mut asc = Vec::new();
    while r.bytes_available() > 0 {
        let (tag, len) = desc(&mut r)?;
        let data = r.read_buf_bytes_ref(len.min(r.bytes_available() as usize)).ok()?;
        if tag == 0x05 {
            asc = data.to_vec();
            break;
        }
    }
    Some((oti, asc))
}

fn parse_trak(trak: &[u8]) -> Option<Track> {
    let mdia = find(trak, b"mdia")?;
    let hdlr = find(mdia, b"hdlr")?;
    if hdlr.get(8..12)? != b"soun" {
        return None;
    }
    let mdhd = find(mdia, b"mdhd")?;
    let timescale = if mdhd.first()? == &1 { be_u32(mdhd, 20)? } else { be_u32(mdhd, 12)? };
    let stbl = find(find(mdia, b"minf")?, b"stbl")?;
    let stsd = find(stbl, b"stsd")?;
    // Full box header + entry count, then the first sample entry.
    let (typ, entry) = Atoms::new(stsd.get(8..)?).next()?;
    let (codec, config, entry_rate, entry_channels) = parse_audio_entry(&typ, entry)?;

    let mut edit = None;
    if let Some(elst) = find(trak, b"edts").and_then(|e| find(e, b"elst")) {
        let v1 = elst.first() == Some(&1);
        let n = be_u32(elst, 4)? as usize;
        let esz = if v1 { 20 } else { 12 };
        for i in 0..n {
            let at = 8 + i * esz;
            let (dur, mt) = if v1 {
                (be_u64(elst, at)?, be_u64(elst, at + 8)? as i64)
            }
            else {
                (u64::from(be_u32(elst, at)?), i64::from(be_u32(elst, at + 4)? as i32))
            };
            if mt >= 0 {
                edit = Some((mt, dur));
                break;
            }
        }
    }

    Some(Track {
        codec,
        config,
        timescale,
        entry_rate,
        entry_channels,
        edit,
        stbl: stbl.to_vec(),
    })
}

fn parse_movie(moov: &[u8]) -> Result<Movie> {
    let mvhd = find(moov, b"mvhd");
    let timescale = match mvhd {
        Some(m) if m.first() == Some(&1) => be_u32(m, 20),
        Some(m) => be_u32(m, 12),
        None => None,
    }
    .unwrap_or(0);
    let track = Atoms::new(moov).filter(|(t, _)| t == b"trak").find_map(|(_, c)| parse_trak(c));
    match track {
        Some(track) => Ok(Movie { timescale, track }),
        None => unsupported_error("mp4: no AAC or ALAC audio track"),
    }
}

/// Compact sample tables.
struct SampleTables<'a> {
    stts: &'a [u8],
    stsc: &'a [u8],
    sizes: Sizes<'a>,
    chunks: Chunks<'a>,
}

enum Sizes<'a> {
    Fixed(u32, u32),
    Table(&'a [u8]),
    Compact(u8, &'a [u8], u32),
}

enum Chunks<'a> {
    Co32(&'a [u8]),
    Co64(&'a [u8]),
}

impl<'a> SampleTables<'a> {
    fn new(stbl: &'a [u8]) -> Result<Self> {
        let bad = || crate::Error::Malformed("mp4: missing sample table".into());
        let stts = find(stbl, b"stts").and_then(|b| b.get(8..)).ok_or_else(bad)?;
        let stsc = find(stbl, b"stsc").and_then(|b| b.get(8..)).ok_or_else(bad)?;
        let sizes = if let Some(stsz) = find(stbl, b"stsz") {
            let fixed = be_u32(stsz, 4).ok_or_else(bad)?;
            let count = be_u32(stsz, 8).ok_or_else(bad)?;
            if fixed != 0 { Sizes::Fixed(fixed, count) } else { Sizes::Table(stsz.get(12..).ok_or_else(bad)?) }
        }
        else if let Some(stz2) = find(stbl, b"stz2") {
            let field = *stz2.get(7).ok_or_else(bad)?;
            let count = be_u32(stz2, 8).ok_or_else(bad)?;
            Sizes::Compact(field, stz2.get(12..).ok_or_else(bad)?, count)
        }
        else {
            return Err(bad());
        };
        let chunks = if let Some(stco) = find(stbl, b"stco") {
            Chunks::Co32(stco.get(8..).ok_or_else(bad)?)
        }
        else if let Some(co64) = find(stbl, b"co64") {
            Chunks::Co64(co64.get(8..).ok_or_else(bad)?)
        }
        else {
            return Err(bad());
        };
        Ok(SampleTables { stts, stsc, sizes, chunks })
    }

    fn sample_count(&self) -> usize {
        match self.sizes {
            Sizes::Fixed(_, n) | Sizes::Compact(_, _, n) => n as usize,
            Sizes::Table(t) => t.len() / 4,
        }
    }

    fn size(&self, i: usize) -> Option<u32> {
        match self.sizes {
            Sizes::Fixed(s, _) => Some(s),
            Sizes::Table(t) => be_u32(t, i * 4),
            Sizes::Compact(4, t, _) => t.get(i / 2).map(|b| if i % 2 == 0 { u32::from(b >> 4) } else { u32::from(b & 15) }),
            Sizes::Compact(8, t, _) => t.get(i).map(|&b| u32::from(b)),
            Sizes::Compact(_, t, _) => be_u16(t, i * 2).map(u32::from),
        }
    }

    fn chunk_count(&self) -> usize {
        match self.chunks {
            Chunks::Co32(t) => t.len() / 4,
            Chunks::Co64(t) => t.len() / 8,
        }
    }

    fn chunk_offset(&self, i: usize) -> Option<u64> {
        match self.chunks {
            Chunks::Co32(t) => be_u32(t, i * 4).map(u64::from),
            Chunks::Co64(t) => be_u64(t, i * 8),
        }
    }

    /// Total duration in media timescale units.
    fn total_duration(&self) -> u64 {
        self.stts
            .chunks_exact(8)
            .map(|e| u64::from(be_u32(e, 0).unwrap_or(0)) * u64::from(be_u32(e, 4).unwrap_or(0)))
            .sum()
    }

    fn total_bytes(&self) -> u64 {
        match self.sizes {
            Sizes::Fixed(s, n) => u64::from(s) * u64::from(n),
            _ => (0..self.sample_count()).map(|i| u64::from(self.size(i).unwrap_or(0))).sum(),
        }
    }

    /// Builds the per-sample (offset, size, timestamp in media timescale) table.
    fn build(&self) -> Vec<Sample> {
        let n = self.sample_count();
        let mut out = Vec::with_capacity(n);
        // Offsets via stsc.
        let nchunks = self.chunk_count();
        let stsc: Vec<(usize, u32)> = self
            .stsc
            .chunks_exact(12)
            .map(|e| (be_u32(e, 0).unwrap_or(1).max(1) as usize - 1, be_u32(e, 4).unwrap_or(0)))
            .collect();
        let mut sample = 0usize;
        'outer: for (k, &(first, per_chunk)) in stsc.iter().enumerate() {
            let last = stsc.get(k + 1).map_or(nchunks, |e| e.0.min(nchunks));
            for chunk in first..last {
                let Some(mut off) = self.chunk_offset(chunk)
                else {
                    break 'outer;
                };
                for _ in 0..per_chunk {
                    if sample >= n {
                        break 'outer;
                    }
                    let size = self.size(sample).unwrap_or(0);
                    out.push(Sample { offset: off, size, ts: 0 });
                    off += u64::from(size);
                    sample += 1;
                }
            }
        }
        // Timestamps via stts.
        let mut ts = 0u64;
        let mut i = 0;
        for e in self.stts.chunks_exact(8) {
            let count = be_u32(e, 0).unwrap_or(0);
            let delta = u64::from(be_u32(e, 4).unwrap_or(0));
            for _ in 0..count {
                if i >= out.len() {
                    break;
                }
                out[i].ts = ts;
                ts += delta;
                i += 1;
            }
        }
        // Samples beyond the time table keep advancing by the last delta.
        let last = self.stts.chunks_exact(8).last().map_or(0, |e| u64::from(be_u32(e, 4).unwrap_or(0)));
        for s in out[i..].iter_mut() {
            s.ts = ts;
            ts += last;
        }
        out
    }
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    offset: u64,
    size: u32,
    /// Timestamp in media timescale.
    ts: u64,
}

/// Parses the iTunSMPB value: (encoder delay, padding, original sample count).
fn parse_itunsmpb(s: &str) -> Option<(u64, u64, u64)> {
    let f: Vec<&str> = s.split_whitespace().collect();
    if f.len() < 4 {
        return None;
    }
    let d = u64::from_str_radix(f[1], 16).ok()?;
    let p = u64::from_str_radix(f[2], 16).ok()?;
    let n = u64::from_str_radix(f[3], 16).ok()?;
    Some((d, p, n))
}

/// ID3v1 genre names (for the iTunes 'gnre' atom).
#[rustfmt::skip]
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
    "Rock 'n' Roll", "Hard rock", "Folk", "Folk-Rock", "National Folk", "Swing", "Fast Fusion",
    "Bebop", "Latin", "Revival", "Celtic", "Bluegrass", "Avantgarde", "Gothic Rock",
    "Progressive Rock", "Psychedelic Rock", "Symphonic Rock", "Slow rock", "Big Band", "Chorus",
    "Easy Listening", "Acoustic", "Humour", "Speech", "Chanson", "Opera", "Chamber music",
    "Sonata", "Symphony", "Booty bass", "Primus", "Porn groove", "Satire", "Slow jam", "Club",
    "Tango", "Samba", "Folklore", "Ballad", "Power ballad", "Rhythmic Soul", "Freestyle", "Duet",
    "Punk Rock", "Drum solo", "A cappella", "Euro-House", "Dancehall", "Goa music", "Drum & Bass",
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

/// Maps an iTunes metadata atom type to a Vorbis-comment style key.
fn ilst_key(t: &[u8; 4]) -> Option<&'static str> {
    Some(match t {
        b"\xa9nam" => "TITLE",
        b"\xa9ART" => "ARTIST",
        b"\xa9alb" => "ALBUM",
        b"aART" => "ALBUMARTIST",
        b"\xa9day" => "DATE",
        b"\xa9gen" => "GENRE",
        b"\xa9wrt" => "COMPOSER",
        b"\xa9cmt" => "COMMENT",
        b"\xa9lyr" => "LYRICS",
        b"\xa9grp" => "GROUPING",
        b"\xa9too" => "ENCODER",
        b"\xa9enc" => "ENCODEDBY",
        b"\xa9con" => "CONDUCTOR",
        b"\xa9wrk" => "WORK",
        b"\xa9mvn" => "MOVEMENTNAME",
        b"cprt" | b"\xa9cpy" => "COPYRIGHT",
        b"desc" => "DESCRIPTION",
        b"ldes" => "LONGDESCRIPTION",
        b"soar" => "ARTISTSORT",
        b"soal" => "ALBUMSORT",
        b"soaa" => "ALBUMARTISTSORT",
        b"sonm" => "TITLESORT",
        b"soco" => "COMPOSERSORT",
        b"\xa9pub" => "LABEL",
        b"\xa9st3" => "SUBTITLE",
        _ => return None,
    })
}

/// The values of the 'data' children of an ilst item: (type, payload).
fn data_atoms(item: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    Atoms::new(item)
        .filter(|(t, _)| t == b"data")
        .filter_map(|(_, d)| Some((be_u32(d, 0)? & 0x00ff_ffff, d.get(8..)?)))
}

fn text(ty: u32, d: &[u8]) -> Option<String> {
    match ty {
        1 | 0 => Some(String::from_utf8_lossy(d).into_owned()),
        2 => {
            let u: Vec<u16> = d.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
            Some(String::from_utf16_lossy(&u))
        }
        _ => None,
    }
}

fn int_value(d: &[u8]) -> Option<i64> {
    Some(match d.len() {
        1 => i64::from(d[0] as i8),
        2 => i64::from(i16::from_be_bytes([d[0], d[1]])),
        4 => i64::from(be_u32(d, 0)? as i32),
        8 => be_u64(d, 0)? as i64,
        _ => return None,
    })
}

/// Finds the ilst atom of the movie (moov/udta/meta/ilst or moov/meta/ilst).
fn find_ilst(moov: &[u8]) -> Option<&[u8]> {
    let meta = find(moov, b"udta").and_then(|u| find(u, b"meta")).or_else(|| find(moov, b"meta"))?;
    // 'meta' is a full box in MP4, but not in QuickTime.
    let children = if meta.get(4..8) == Some(b"hdlr") { meta } else { meta.get(4..)? };
    find(children, b"ilst")
}

/// Reads iTunes metadata. Returns the iTunSMPB gapless info if present.
fn read_ilst(
    ilst: &[u8],
    mut tags: Option<&mut Tags>,
    mut picture: Option<&mut Option<(u32, Picture)>>,
) -> Option<(u64, u64, u64)> {
    let mut smpb = None;
    for (t, item) in Atoms::new(ilst) {
        match &t {
            b"covr" => {
                if let Some(slot) = picture.as_deref_mut() {
                    for (ty, d) in data_atoms(item) {
                        let mime = match ty {
                            13 => "image/jpeg".to_string(),
                            14 => "image/png".to_string(),
                            27 => "image/bmp".to_string(),
                            _ => sniff_image_mime(d),
                        };
                        // Front cover is type 3; iTunes cover art is the front cover.
                        offer_picture(slot, (3, Picture { mime, data: d.to_vec() }));
                    }
                }
            }
            b"----" => {
                let name = find(item, b"name").and_then(|n| n.get(4..));
                let Some(name) = name.map(|n| String::from_utf8_lossy(n).into_owned())
                else {
                    continue;
                };
                for (ty, d) in data_atoms(item) {
                    let Some(v) = text(ty, d)
                    else {
                        continue;
                    };
                    if name == "iTunSMPB" {
                        smpb = parse_itunsmpb(&v);
                    }
                    else if !name.starts_with("iTun") {
                        if let Some(tags) = tags.as_deref_mut() {
                            tags.push(&name, &v);
                        }
                    }
                }
            }
            _ => {
                let Some(tags) = tags.as_deref_mut()
                else {
                    continue;
                };
                for (ty, d) in data_atoms(item) {
                    match &t {
                        b"trkn" | b"disk" => {
                            let (n, total) = (be_u16(d, 2).unwrap_or(0), be_u16(d, 4).unwrap_or(0));
                            let (kn, kt) = if &t == b"trkn" {
                                ("TRACKNUMBER", "TRACKTOTAL")
                            }
                            else {
                                ("DISCNUMBER", "DISCTOTAL")
                            };
                            if n > 0 {
                                tags.push(kn, &n.to_string());
                            }
                            if total > 0 {
                                tags.push(kt, &total.to_string());
                            }
                        }
                        b"gnre" => {
                            if let Some(g) = be_u16(d, 0).and_then(|g| GENRES.get(usize::from(g).wrapping_sub(1))) {
                                tags.push("GENRE", g);
                            }
                        }
                        b"cpil" | b"pgap" | b"pcst" => {
                            if &t == b"cpil" && d.first().is_some_and(|&b| b != 0) {
                                tags.push("COMPILATION", "1");
                            }
                        }
                        b"tmpo" => {
                            if let Some(v) = int_value(d).filter(|&v| v > 0) {
                                tags.push("BPM", &v.to_string());
                            }
                        }
                        _ => {
                            if let (Some(key), Some(v)) = (ilst_key(&t), text(ty, d)) {
                                tags.push(key, &v);
                            }
                        }
                    }
                }
            }
        }
    }
    smpb
}

/// Everything derived from the moov atom.
struct Parsed {
    info: Info,
    delay: u64,
    track: Track,
    tags: Tags,
}

fn parse(moov: &[u8], want_tags: bool) -> Result<Parsed> {
    let movie = parse_movie(moov)?;
    let track = movie.track;
    let mut tags = Tags::default();
    let smpb = find_ilst(moov).and_then(|ilst| read_ilst(ilst, want_tags.then_some(&mut tags), None));

    let (codec, sample_rate, channels, bits) = match track.codec {
        Codec::Aac => {
            let asc = crate::aac::AudioSpecificConfig::read(&track.config)
                .map_err(|_| crate::Error::Malformed("mp4: invalid AAC config".into()))?;
            ("AAC", asc.sample_rate, asc.channels as u8, None)
        }
        Codec::Alac => {
            let c = crate::alac::MagicCookie::read(&track.config)?;
            ("ALAC", c.sample_rate, c.num_channels, Some(u32::from(c.bit_depth)))
        }
    };
    let sample_rate = if sample_rate > 0 { sample_rate } else { track.entry_rate };
    let channels = if channels > 0 { channels } else { track.entry_channels as u8 };
    if sample_rate == 0 || track.timescale == 0 {
        return decode_error("mp4: invalid sample rate or timescale");
    }

    let tables = SampleTables::new(&track.stbl)?;
    let media_dur = tables.total_duration();
    // Convert media timescale units to output frames.
    let to_frames = |t: u64| (u128::from(t) * u128::from(sample_rate) / u128::from(track.timescale)) as u64;
    let raw = to_frames(media_dur);

    let (delay, frames) = if let Some((d, p, n)) = smpb {
        let d = to_frames(d);
        let frames = if n > 0 { to_frames(n) } else { raw.saturating_sub(d + to_frames(p)) };
        (d, frames)
    }
    else if let Some((mt, dur)) = track.edit {
        let d = to_frames(mt as u64);
        let frames = if movie.timescale > 0 && dur > 0 {
            (u128::from(dur) * u128::from(sample_rate) / u128::from(movie.timescale)) as u64
        }
        else {
            raw.saturating_sub(d)
        };
        (d, frames)
    }
    else {
        (0, raw)
    };
    let delay = delay.min(raw);
    let frames = frames.min(raw - delay);

    let bitrate = if media_dur > 0 {
        let secs = media_dur as f64 / f64::from(track.timescale);
        Some((tables.total_bytes() as f64 * 8.0 / secs).round() as u32)
    }
    else {
        None
    };

    let info = Info {
        sample_rate,
        channels,
        frames: Some(frames),
        bits_per_sample: bits,
        codec,
        bitrate,
    };
    Ok(Parsed { info, delay, track, tags })
}

pub fn read_meta(src: &mut Source) -> Result<(Info, Tags)> {
    let moov = read_moov(src)?;
    let p = parse(&moov, true)?;
    Ok((p.info, p.tags))
}

pub fn read_picture(src: &mut Source) -> Result<Option<Picture>> {
    let moov = read_moov(src)?;
    let mut pic = None;
    if let Some(ilst) = find_ilst(&moov) {
        read_ilst(ilst, None, Some(&mut pic));
    }
    Ok(pic.map(|(_, p)| p))
}

enum Dec {
    Aac(Box<AacDecoder>),
    Alac(Box<AlacDecoder>),
}

impl Dec {
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<usize> {
        match self {
            Dec::Aac(d) => d.decode(data, out),
            Dec::Alac(d) => d.decode(data, out),
        }
    }
}

struct Mp4Backend {
    src: Source,
    samples: Vec<Sample>,
    /// Media timescale and output sample rate, to convert timestamps.
    timescale: u32,
    sample_rate: u32,
    next: usize,
    dec: Dec,
    buf: Vec<u8>,
}

impl Mp4Backend {
    fn ts(&self, i: usize) -> u64 {
        let t = self.samples.get(i).map_or_else(
            || self.samples.last().map_or(0, |s| s.ts),
            |s| s.ts,
        );
        (u128::from(t) * u128::from(self.sample_rate) / u128::from(self.timescale)) as u64
    }

    /// Reads sample `i` into `self.buf`. Returns false at the end of (a truncated) file.
    fn read_sample(&mut self, i: usize) -> Result<bool> {
        let s = self.samples[i];
        if s.offset + u64::from(s.size) > self.src.len() {
            return Ok(false);
        }
        self.buf.resize(s.size as usize, 0);
        self.src.seek_to(s.offset)?;
        match self.src.read_buf_exact(&mut self.buf) {
            Ok(()) => Ok(true),
            Err(e) => {
                let e = crate::Error::from(e);
                if is_eof(&e) { Ok(false) } else { Err(e) }
            }
        }
    }
}

impl Backend for Mp4Backend {
    fn byte_pos(&self) -> u64 {
        self.src.pos()
    }

    fn next(&mut self, out: &mut Vec<f32>) -> Result<Option<u64>> {
        while self.next < self.samples.len() {
            let i = self.next;
            self.next += 1;
            if !self.read_sample(i)? {
                return Ok(None);
            }
            let start = out.len();
            match self.dec.decode(&self.buf, out) {
                Ok(n) if n > 0 => return Ok(Some(self.ts(i))),
                // Corrupt packet: skip it.
                _ => out.truncate(start),
            }
        }
        Ok(None)
    }

    fn seek(&mut self, ts: u64) -> Result<u64> {
        // The last sample starting at or before ts.
        let i = self.samples.partition_point(|s| {
            (u128::from(s.ts) * u128::from(self.sample_rate) / u128::from(self.timescale)) as u64 <= ts
        });
        let i = i.saturating_sub(1);
        if let Dec::Aac(d) = &mut self.dec {
            d.reset();
            // One packet of preroll to fill the overlap buffer.
            if i > 0 && self.read_sample(i - 1)? {
                let mut scratch = Vec::new();
                let _ = self.dec.decode(&self.buf, &mut scratch);
            }
        }
        self.next = i;
        Ok(self.ts(i))
    }
}

pub fn open(mut src: Source) -> Result<Opened> {
    let moov = read_moov(&mut src)?;
    let p = parse(&moov, false)?;
    let samples = SampleTables::new(&p.track.stbl)?.build();
    let dec = match p.track.codec {
        Codec::Aac => Dec::Aac(Box::new(AacDecoder::try_new(&p.track.config)?)),
        Codec::Alac => Dec::Alac(Box::new(AlacDecoder::try_new(&p.track.config)?)),
    };
    let backend = Mp4Backend {
        src,
        samples,
        timescale: p.track.timescale,
        sample_rate: p.info.sample_rate,
        next: 0,
        dec,
        buf: Vec::new(),
    };
    Ok(Opened { info: p.info, delay: p.delay, backend: Box::new(backend) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn itunsmpb() {
        let s = " 00000000 00000840 000001CC 0000000000A3D8F4 00000000 00000000";
        assert_eq!(parse_itunsmpb(s), Some((0x840, 0x1cc, 0xa3d8f4)));
    }

    #[test]
    fn atoms_iter() {
        let mut b = Vec::new();
        b.extend_from_slice(&12u32.to_be_bytes());
        b.extend_from_slice(b"abcd");
        b.extend_from_slice(&[1, 2, 3, 4]);
        b.extend_from_slice(&8u32.to_be_bytes());
        b.extend_from_slice(b"efgh");
        b.extend_from_slice(&100u32.to_be_bytes()); // truncated
        b.extend_from_slice(b"ijkl");
        let v: Vec<_> = Atoms::new(&b).collect();
        assert_eq!(v.len(), 2);
        assert_eq!(&v[0].0, b"abcd");
        assert_eq!(v[0].1, &[1, 2, 3, 4]);
        assert!(v[1].1.is_empty());
    }

    #[test]
    fn esds() {
        // ES_Descriptor with DecoderConfig (OTI 0x40) and AudioSpecificConfig 0x12 0x10.
        let buf = [
            0x03, 0x19, 0x00, 0x00, 0x00, 0x04, 0x11, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x01,
            0xf4, 0x00, 0x00, 0x01, 0xf4, 0x00, 0x05, 0x02, 0x12, 0x10, 0x06, 0x01, 0x02,
        ];
        let (oti, asc) = parse_esds(&buf).unwrap();
        assert_eq!(oti, 0x40);
        assert_eq!(asc, vec![0x12, 0x10]);
        let asc = crate::aac::AudioSpecificConfig::read(&asc).unwrap();
        assert_eq!(asc.sample_rate, 44100);
        assert_eq!(asc.channels, 2);
    }

    /// Checks real files listed (one path per line) in the file named by FDECODE_MP4_LIST:
    /// metadata, full decode length vs Info.frames, and seeking. If FDECODE_DUMP_DIR is set, the
    /// decoded samples of file N are written there as N.f32 (raw f32le) for external comparison.
    #[test]
    #[ignore]
    fn real_files() {
        use std::os::unix::ffi::OsStrExt;
        let Some(list) = std::env::var_os("FDECODE_MP4_LIST") else { return };
        let list = std::fs::read(list).unwrap();
        let dump = std::env::var_os("FDECODE_DUMP_DIR");
        for (n, line) in list.split(|&b| b == b'\n').filter(|l| !l.is_empty()).enumerate() {
            let path = std::path::Path::new(std::ffi::OsStr::from_bytes(line));
            let t = std::time::Instant::now();
            let meta = crate::read_meta(path);
            let meta_t = t.elapsed();
            let (info, tags) = match meta {
                Ok(m) => m,
                Err(e) => {
                    println!("{n} ERR meta {e}");
                    continue;
                }
            };
            let pic = crate::read_picture(path).ok().flatten();
            let mut dec = match crate::Decoder::open(path) {
                Ok(d) => d,
                Err(e) => {
                    println!("{n} ERR open {e} {info:?}");
                    continue;
                }
            };
            let mut out = Vec::new();
            let mut total = 0u64;
            let mut all = Vec::new();
            loop {
                out.clear();
                let k = dec.read(&mut out).unwrap();
                if k == 0 {
                    break;
                }
                total += k as u64;
                if dump.is_some() {
                    all.extend_from_slice(&out);
                }
            }
            if let Some(d) = &dump {
                let bytes: Vec<u8> = all.iter().flat_map(|v| v.to_le_bytes()).collect();
                std::fs::write(std::path::Path::new(d).join(format!("{n}.f32")), bytes).unwrap();
            }
            // Seek check: seek to 40% and compare the next samples against a full decode.
            let frames = info.frames.unwrap_or(0);
            let target = frames * 2 / 5 + 123;
            let mut seek_ok = "n/a".to_string();
            if dump.is_some() && target < frames {
                let pos = dec.seek(target).unwrap();
                out.clear();
                dec.read(&mut out).unwrap();
                let ch = usize::from(info.channels);
                let a = &all[pos as usize * ch..(pos as usize * ch + out.len()).min(all.len())];
                let maxd = a.iter().zip(&out).map(|(x, y)| (x - y).abs()).fold(0f32, f32::max);
                seek_ok = format!("pos={pos} target={target} maxdiff={maxd:e}");
            }
            println!(
                "{n} {} {}Hz {}ch frames={:?} decoded={} bps={:?} br={:?} meta={:?} pic={:?} seek[{}] title={:?} artist={:?} album={:?} track={:?}/{:?} disc={:?} date={:?} genre={:?} ntags={}",
                info.codec, info.sample_rate, info.channels, info.frames, total, info.bits_per_sample, info.bitrate, meta_t,
                pic.map(|p| (p.mime, p.data.len())), seek_ok,
                tags.get("TITLE"), tags.get("ARTIST"), tags.get("ALBUM"), tags.get("TRACKNUMBER"), tags.get("TRACKTOTAL"),
                tags.get("DISCNUMBER"), tags.get("DATE"), tags.get("GENRE"), tags.fields.len()
            );
        }
    }
}
