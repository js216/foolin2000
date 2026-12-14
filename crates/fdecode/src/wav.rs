// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! RIFF WAVE with PCM (8-bit unsigned, 16/24/32-bit signed) or IEEE float (32/64-bit) samples,
//! plain or WAVE_FORMAT_EXTENSIBLE. Tags from LIST/INFO and "id3 " chunks.

use crate::io::{BufReader, ReadBytes, Source};
use crate::{Backend, Info, Opened, Picture, Result, Tags, decode_error, unsupported_error};

const WAVE_FORMAT_PCM: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;

/// The GUID tail shared by the KSDATAFORMAT_SUBTYPE_* GUIDs (after the 2-byte format tag).
const KSDATAFORMAT_TAIL: [u8; 14] =
    [0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71];

#[derive(Clone, Copy, Debug, PartialEq)]
enum SampleFormat {
    U8,
    S16,
    S24,
    S32,
    F32,
    F64,
}

#[derive(Clone, Copy, Debug)]
struct Format {
    sample_format: SampleFormat,
    channels: u16,
    sample_rate: u32,
    /// Bytes per frame.
    block_align: u16,
    /// Valid bits per sample.
    bits_per_sample: u32,
}

fn read_fmt(buf: &[u8]) -> Result<Format> {
    let mut r = BufReader::new(buf);
    let mut format = r.read_u16()?;
    let channels = r.read_u16()?;
    let sample_rate = r.read_u32()?;
    let _avg_bytes_per_sec = r.read_u32()?;
    let block_align = r.read_u16()?;
    let bits = r.read_u16()?;
    let mut valid_bits = u32::from(bits);

    if format == WAVE_FORMAT_EXTENSIBLE {
        if buf.len() < 40 {
            return decode_error("wav: malformed fmt_ext chunk");
        }
        let _extra_size = r.read_u16()?;
        let v = r.read_u16()?;
        if v > 0 && v <= bits {
            valid_bits = u32::from(v);
        }
        let _channel_mask = r.read_u32()?;
        let mut guid = [0u8; 16];
        r.read_buf_exact(&mut guid)?;
        if guid[2..] != KSDATAFORMAT_TAIL {
            return unsupported_error("wav: unsupported extensible sub-format");
        }
        format = u16::from_le_bytes([guid[0], guid[1]]);
    }

    let sample_format = match (format, bits) {
        (WAVE_FORMAT_PCM, 8) => SampleFormat::U8,
        (WAVE_FORMAT_PCM, 16) => SampleFormat::S16,
        (WAVE_FORMAT_PCM, 24) => SampleFormat::S24,
        (WAVE_FORMAT_PCM, 32) => SampleFormat::S32,
        (WAVE_FORMAT_IEEE_FLOAT, 32) => SampleFormat::F32,
        (WAVE_FORMAT_IEEE_FLOAT, 64) => SampleFormat::F64,
        _ => return unsupported_error("wav: unsupported sample format"),
    };
    if channels == 0 || channels > 255 || sample_rate == 0 {
        return decode_error("wav: invalid channel count or sample rate");
    }
    let expected_align = channels * (bits / 8);
    if block_align != expected_align {
        info!("wav: expected block align of {expected_align}, got {block_align}");
    }
    Ok(Format { sample_format, channels, sample_rate, block_align: expected_align, bits_per_sample: valid_bits })
}

fn info_key(id: &[u8; 4]) -> Option<&'static str> {
    let mut l = *id;
    l.make_ascii_lowercase();
    Some(match &l {
        b"inam" | b"titl" => "TITLE",
        b"iart" => "ARTIST",
        b"iprd" => "ALBUM",
        b"icmt" | b"cmnt" | b"comm" => "COMMENT",
        b"icrd" | b"idit" => "DATE",
        b"year" => "DATE",
        b"ignr" | b"genr" | b"isgn" => "GENRE",
        b"itrk" | b"iprt" | b"trck" => "TRACKNUMBER",
        b"ifrm" => "TRACKTOTAL",
        b"imus" => "COMPOSER",
        b"iwri" => "WRITER",
        b"icop" => "COPYRIGHT",
        b"ienc" | b"itch" => "ENCODEDBY",
        b"ieng" => "ENGINEER",
        b"isft" => "ENCODER",
        b"ilng" | b"lang" => "LANGUAGE",
        b"ipro" => "PRODUCER",
        b"icnt" => "RELEASECOUNTRY",
        b"torg" => "LABEL",
        b"tver" => "VERSION",
        b"prt1" => "DISCNUMBER",
        b"prt2" => "DISCTOTAL",
        _ => return None,
    })
}

fn read_info_list(buf: &[u8], tags: &mut Tags) -> Result<()> {
    let mut r = BufReader::new(buf);
    while r.bytes_available() >= 8 {
        let id = r.read_quad_bytes()?;
        let len = r.read_u32()? as usize;
        let data = r.read_buf_bytes_ref(len.min(r.bytes_available() as usize))?;
        if len % 2 == 1 {
            let _ = r.read_u8();
        }
        if let Some(key) = info_key(&id) {
            // Values are NUL-terminated; the encoding is unspecified, assume UTF-8 with a
            // Latin-1 fallback.
            let data = data.split(|&b| b == 0).next().unwrap_or(&[]);
            let value = match std::str::from_utf8(data) {
                Ok(s) => s.to_string(),
                Err(_) => data.iter().map(|&b| char::from(b)).collect(),
            };
            tags.push(key, &value);
        }
    }
    Ok(())
}

struct Parsed {
    format: Format,
    data_start: u64,
    data_len: u64,
    tags: Tags,
    picture: Option<(u32, Picture)>,
}

/// Walks the RIFF chunks. Tag chunks are read only when `want_tags`; pictures only when
/// `want_picture`. Stops at the data chunk unless tags may follow it.
fn parse(src: &mut Source, want_tags: bool, want_picture: bool) -> Result<Parsed> {
    let mut hdr = [0u8; 12];
    src.read_buf_exact(&mut hdr)?;
    if &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
        return unsupported_error("wav: not a riff wave file");
    }
    let file_len = src.len();
    let mut format = None;
    let mut data = None;
    let mut info_tags = Tags::default();
    let mut id3_tags = Tags::default();
    let mut picture = None;

    let mut pos = 12u64;
    while pos + 8 <= file_len {
        src.seek_to(pos)?;
        let id = src.read_quad_bytes()?;
        let len = u64::from(src.read_u32()?);
        let body = pos + 8;
        match &id {
            b"fmt " => {
                let buf = src.read_vec_exact(len.min(1024) as usize)?;
                format = Some(read_fmt(&buf)?);
            }
            b"data" => {
                // A zero or overlong length (streamed or truncated file) means "to the end".
                let avail = file_len - body;
                let len = if len == 0 || len > avail { avail } else { len };
                data = Some((body, len));
                if !(want_tags || want_picture) {
                    break;
                }
            }
            b"LIST" if want_tags && len >= 4 => {
                let buf = src.read_vec_exact(len.min(1 << 20) as usize)?;
                if &buf[0..4] == b"INFO" {
                    let _ = read_info_list(&buf[4..], &mut info_tags);
                }
            }
            b"id3 " | b"ID3 " if want_tags || want_picture => {
                let buf = src.read_vec_exact(len.min(64 << 20) as usize)?;
                let pic = if want_picture { Some(&mut picture) } else { None };
                // a second ID3 chunk only adds what the first lacks
                let mut one = Tags::default();
                let _ = crate::id3::parse_id3v2(&buf, &mut one, pic);
                id3_tags.fill_missing(one);
            }
            _ => (),
        }
        let len = if &id == b"data" { data.map(|d| d.1).unwrap_or(len) } else { len };
        pos = body + len + (len & 1);
    }

    let (Some(format), Some((data_start, data_len))) = (format, data)
    else {
        return decode_error("wav: missing fmt or data chunk");
    };
    // Prefer ID3 tags, which are richer, falling back to INFO.
    let tags = if id3_tags.fields.is_empty() { info_tags } else { id3_tags };
    Ok(Parsed { format, data_start, data_len, tags, picture })
}

fn make_info(f: &Format, data_len: u64) -> Info {
    let frames = data_len / u64::from(f.block_align);
    Info {
        sample_rate: f.sample_rate,
        channels: f.channels as u8,
        frames: Some(frames),
        bits_per_sample: Some(f.bits_per_sample),
        codec: "PCM",
        bitrate: Some(f.sample_rate * u32::from(f.block_align) * 8),
    }
}

pub fn read_meta(src: &mut Source) -> Result<(Info, Tags)> {
    let p = parse(src, true, false)?;
    Ok((make_info(&p.format, p.data_len), p.tags))
}

pub fn read_picture(src: &mut Source) -> Result<Option<Picture>> {
    let p = parse(src, false, true)?;
    Ok(p.picture.map(|p| p.1))
}

pub fn open(mut src: Source) -> Result<Opened> {
    let p = parse(&mut src, false, false)?;
    let info = make_info(&p.format, p.data_len);
    let frames = info.frames.unwrap_or(0);
    src.seek_to(p.data_start)?;
    let backend = WavBackend { src, format: p.format, data_start: p.data_start, frames, pos: 0, buf: Vec::new() };
    Ok(Opened { info, delay: 0, backend: Box::new(backend) })
}

struct WavBackend {
    src: Source,
    format: Format,
    data_start: u64,
    frames: u64,
    /// Next frame to read.
    pos: u64,
    buf: Vec<u8>,
}

/// Frames per chunk returned by `next`.
const CHUNK_FRAMES: u64 = 4096;

impl Backend for WavBackend {
    fn byte_pos(&self) -> u64 {
        self.src.pos()
    }

    fn next(&mut self, out: &mut Vec<f32>) -> Result<Option<u64>> {
        let n = CHUNK_FRAMES.min(self.frames - self.pos.min(self.frames));
        if n == 0 {
            return Ok(None);
        }
        let len = n as usize * usize::from(self.format.block_align);
        self.buf.resize(len, 0);
        let mut got = 0;
        while got < len {
            let k = self.src.read_buf(&mut self.buf[got..])?;
            if k == 0 {
                break;
            }
            got += k;
        }
        let frames = got / usize::from(self.format.block_align);
        if frames == 0 {
            self.frames = self.pos;
            return Ok(None);
        }
        let data = &self.buf[..frames * usize::from(self.format.block_align)];
        match self.format.sample_format {
            SampleFormat::U8 => out.extend(data.iter().map(|&b| (f32::from(b) - 128.0) / 128.0)),
            SampleFormat::S16 => out.extend(
                data.chunks_exact(2).map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0),
            ),
            SampleFormat::S24 => out.extend(data.chunks_exact(3).map(|b| {
                (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0
            })),
            SampleFormat::S32 => out.extend(
                data.chunks_exact(4)
                    .map(|b| (f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) / 2_147_483_648.0) as f32),
            ),
            SampleFormat::F32 => {
                out.extend(data.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])))
            }
            SampleFormat::F64 => out.extend(data.chunks_exact(8).map(|b| {
                f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32
            })),
        }
        let ts = self.pos;
        self.pos += frames as u64;
        Ok(Some(ts))
    }

    fn seek(&mut self, ts: u64) -> Result<u64> {
        let ts = ts.min(self.frames);
        self.src.seek_to(self.data_start + ts * u64::from(self.format.block_align))?;
        self.pos = ts;
        Ok(ts)
    }
}

#[cfg(test)]
mod tests {

    fn wav_bytes(fmt: u16, bits: u16, channels: u16, samples: &[u8], extra: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF\0\0\0\0WAVE");
        v.extend_from_slice(b"fmt \x10\0\0\0");
        v.extend_from_slice(&fmt.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&44100u32.to_le_bytes());
        v.extend_from_slice(&(44100u32 * u32::from(channels * bits / 8)).to_le_bytes());
        v.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(extra);
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        v.extend_from_slice(samples);
        v
    }

    #[test]
    fn decode_s16_and_info_tags() {
        let samples: Vec<u8> = [0i16, 16384, -32768, 32767].iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut info = Vec::new();
        info.extend_from_slice(b"LIST\x1c\0\0\0INFOINAM\x05\0\0\0Song\0\0IART\x02\0\0\0A\0");
        let data = wav_bytes(1, 16, 2, &samples, &info);
        let dir = std::env::temp_dir().join(format!("fdecode-wav-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        std::fs::write(&path, &data).unwrap();

        let (info, tags) = crate::read_meta(&path).unwrap();
        assert_eq!(info.codec, "PCM");
        assert_eq!(info.frames, Some(2));
        assert_eq!(info.channels, 2);
        assert_eq!(tags.get("TITLE"), Some("Song"));
        assert_eq!(tags.get("ARTIST"), Some("A"));

        let mut dec = crate::Decoder::open(&path).unwrap();
        let mut out = Vec::new();
        assert_eq!(dec.read(&mut out).unwrap(), 2);
        assert_eq!(out, vec![0.0, 0.5, -1.0, 32767.0 / 32768.0]);
        assert_eq!(dec.read(&mut out).unwrap(), 0);
        assert_eq!(dec.seek(1).unwrap(), 1);
        out.clear();
        assert_eq!(dec.read(&mut out).unwrap(), 1);
        assert_eq!(out, vec![-1.0, 32767.0 / 32768.0]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
