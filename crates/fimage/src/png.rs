// SPDX-License-Identifier: GPL-3.0-only

//! PNG decoding (all color types and bit depths, tRNS, Adam7).

use crate::{Sink, dims_ok, inflate};

pub(crate) const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Adam7 passes: x0, y0, dx, dy.
const ADAM7: [(u32, u32, u32, u32); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

struct Header {
    w: u32,
    h: u32,
    depth: u8,
    color: u8,
    interlaced: bool,
    channels: usize,
    /// Palette as 0xAARRGGBB, alpha from tRNS.
    palette: Vec<u32>,
    /// Transparent color for gray (one sample) or RGB (three samples).
    trns: Option<[u16; 3]>,
}

impl Header {
    fn row_bytes(&self, w: u32) -> usize {
        (w as usize * self.channels * self.depth as usize).div_ceil(8)
    }

    /// Bytes per complete pixel, at least 1 (the filter offset).
    fn bpp(&self) -> usize {
        (self.channels * self.depth as usize / 8).max(1)
    }

    /// Converts one unfiltered row of `w` pixels.
    fn convert(&self, raw: &[u8], out: &mut [u32]) {
        let d = self.depth as usize;
        let sample = |i: usize| -> u16 {
            match d {
                16 => u16::from_be_bytes([raw[2 * i], raw[2 * i + 1]]),
                8 => raw[i] as u16,
                _ => {
                    let bit = i * d;
                    ((raw[bit / 8] >> (8 - d - bit % 8)) & ((1 << d) - 1) as u8) as u16
                }
            }
        };
        let to8 = |v: u16| -> u32 {
            match d {
                16 => (v >> 8) as u32,
                8 => v as u32,
                1 => v as u32 * 255,
                2 => v as u32 * 85,
                _ => v as u32 * 17,
            }
        };
        match self.color {
            0 => {
                for (x, o) in out.iter_mut().enumerate() {
                    let v = sample(x);
                    let a = if self.trns.is_some_and(|t| t[0] == v) {
                        0
                    } else {
                        0xFF00_0000
                    };
                    let g = to8(v);
                    *o = a | g << 16 | g << 8 | g;
                }
            }
            2 => {
                for (x, o) in out.iter_mut().enumerate() {
                    let s = [sample(3 * x), sample(3 * x + 1), sample(3 * x + 2)];
                    let a = if self.trns == Some(s) { 0 } else { 0xFF00_0000 };
                    *o = a | to8(s[0]) << 16 | to8(s[1]) << 8 | to8(s[2]);
                }
            }
            3 => {
                for (x, o) in out.iter_mut().enumerate() {
                    *o = self
                        .palette
                        .get(sample(x) as usize)
                        .copied()
                        .unwrap_or(0xFF00_0000);
                }
            }
            4 => {
                for (x, o) in out.iter_mut().enumerate() {
                    let g = to8(sample(2 * x));
                    *o = to8(sample(2 * x + 1)) << 24 | g << 16 | g << 8 | g;
                }
            }
            _ => {
                for (x, o) in out.iter_mut().enumerate() {
                    let i = 4 * x;
                    *o = to8(sample(i + 3)) << 24
                        | to8(sample(i)) << 16
                        | to8(sample(i + 1)) << 8
                        | to8(sample(i + 2));
                }
            }
        }
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let (pa, pb, pc) = (
        (p - a as i16).abs(),
        (p - b as i16).abs(),
        (p - c as i16).abs(),
    );
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Reverses the filter of one row in place. `prev` is the previous
/// unfiltered row of the same pass (all zeros for the first).
fn unfilter(ft: u8, cur: &mut [u8], prev: &[u8], bpp: usize) {
    match ft {
        1 => {
            for i in bpp..cur.len() {
                cur[i] = cur[i].wrapping_add(cur[i - bpp]);
            }
        }
        2 => {
            for (c, &p) in cur.iter_mut().zip(prev) {
                *c = c.wrapping_add(p);
            }
        }
        3 => {
            for i in 0..cur.len() {
                let left = if i >= bpp { cur[i - bpp] } else { 0 };
                cur[i] = cur[i].wrapping_add(((left as u16 + prev[i] as u16) / 2) as u8);
            }
        }
        4 => {
            for i in 0..cur.len() {
                let (a, c) = if i >= bpp {
                    (cur[i - bpp], prev[i - bpp])
                } else {
                    (0, 0)
                };
                cur[i] = cur[i].wrapping_add(paeth(a, prev[i], c));
            }
        }
        // 0, or an invalid filter type: leave the bytes as they are.
        _ => {}
    }
}

fn parse_ihdr(c: &[u8]) -> Option<Header> {
    if c.len() < 13 {
        return None;
    }
    let (w, h, depth, color) = (be32(c), be32(&c[4..]), c[8], c[9]);
    let channels = match (color, depth) {
        (0, 1 | 2 | 4 | 8 | 16) => 1,
        (2, 8 | 16) => 3,
        (3, 1 | 2 | 4 | 8) => 1,
        (4, 8 | 16) => 2,
        (6, 8 | 16) => 4,
        _ => return None,
    };
    if c[10] != 0 || c[11] != 0 || c[12] > 1 || !dims_ok(w, h) {
        return None;
    }
    Some(Header {
        w,
        h,
        depth,
        color,
        interlaced: c[12] == 1,
        channels,
        palette: Vec::new(),
        trns: None,
    })
}

pub(crate) fn decode(data: &[u8], sink: &mut dyn Sink) -> bool {
    decode_inner(data, sink).is_some()
}

fn decode_inner(data: &[u8], sink: &mut dyn Sink) -> Option<()> {
    let mut pos = 8;
    let mut hdr: Option<Header> = None;
    let mut idat = Vec::new();
    let mut seen_idat = false;
    while pos + 8 <= data.len() {
        let len = be32(&data[pos..]) as usize;
        let typ = &data[pos + 4..pos + 8];
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(len);
        let truncated = body_end > data.len();
        let body = &data[body_start..body_end.min(data.len())];
        match typ {
            b"IHDR" => {
                if hdr.is_some() {
                    return None;
                }
                hdr = Some(parse_ihdr(body)?);
            }
            b"PLTE" => {
                let h = hdr.as_mut()?;
                h.palette = body
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .take(256)
                    .map(|p| 0xFF00_0000 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32)
                    .collect();
            }
            b"tRNS" => {
                let h = hdr.as_mut()?;
                match h.color {
                    3 => {
                        for (p, &a) in h.palette.iter_mut().zip(body) {
                            *p = (*p & 0xFF_FFFF) | (a as u32) << 24;
                        }
                    }
                    0 if body.len() >= 2 => {
                        let v = u16::from_be_bytes([body[0], body[1]]);
                        h.trns = Some([v, 0, 0]);
                    }
                    2 if body.len() >= 6 => {
                        let s = |i: usize| u16::from_be_bytes([body[i], body[i + 1]]);
                        h.trns = Some([s(0), s(2), s(4)]);
                    }
                    _ => {}
                }
            }
            b"IDAT" => {
                hdr.as_ref()?;
                seen_idat = true;
                idat.extend_from_slice(body);
            }
            b"IEND" => break,
            _ => {
                hdr.as_ref()?;
            }
        }
        if truncated {
            break;
        }
        // Length, type, data, CRC (not checked).
        pos = body_end.saturating_add(4);
    }
    let hdr = hdr?;
    if !seen_idat || (hdr.color == 3 && hdr.palette.is_empty()) {
        return None;
    }

    let passes: Vec<(u32, u32, u32, u32, u32, u32)> = if hdr.interlaced {
        ADAM7
            .iter()
            .map(|&(x0, y0, dx, dy)| {
                let pw = if hdr.w > x0 {
                    (hdr.w - x0).div_ceil(dx)
                } else {
                    0
                };
                let ph = if hdr.h > y0 {
                    (hdr.h - y0).div_ceil(dy)
                } else {
                    0
                };
                (x0, y0, dx, dy, pw, ph)
            })
            .filter(|p| p.4 > 0 && p.5 > 0)
            .collect()
    } else {
        vec![(0, 0, 1, 1, hdr.w, hdr.h)]
    };
    let total: u64 = passes
        .iter()
        .map(|p| p.5 as u64 * (1 + hdr.row_bytes(p.4) as u64))
        .sum();
    let total = usize::try_from(total).ok()?;
    let (mut raw, _ok) = inflate::zlib(&idat, total);
    drop(idat);
    if raw.is_empty() {
        return None;
    }
    // A truncated or damaged stream leaves the rest of the image blank.
    if hdr.interlaced {
        raw.resize(total, 0);
    }

    sink.begin(hdr.w, hdr.h);
    sink.start(hdr.w, hdr.h);
    let bpp = hdr.bpp();
    let mut line = vec![0u32; hdr.w as usize];
    if !hdr.interlaced {
        let rb = hdr.row_bytes(hdr.w);
        let mut prev = vec![0u8; rb];
        let mut rows = raw.chunks_exact_mut(rb + 1);
        let mut blank = vec![0u8; rb + 1];
        for _ in 0..hdr.h {
            let row = rows.next().unwrap_or(&mut blank[..]);
            let (ft, cur) = row.split_first_mut()?;
            unfilter(*ft, cur, &prev, bpp);
            hdr.convert(cur, &mut line);
            sink.row(&line);
            prev.copy_from_slice(cur);
        }
        return Some(());
    }
    let mut img = vec![0u32; hdr.w as usize * hdr.h as usize];
    let mut off = 0;
    for &(x0, y0, dx, dy, pw, ph) in &passes {
        let rb = hdr.row_bytes(pw);
        let mut prev = vec![0u8; rb];
        let mut pline = vec![0u32; pw as usize];
        for j in 0..ph {
            let row = &mut raw[off..off + rb + 1];
            off += rb + 1;
            let (ft, cur) = row.split_first_mut()?;
            unfilter(*ft, cur, &prev, bpp);
            hdr.convert(cur, &mut pline);
            prev.copy_from_slice(cur);
            let y = (y0 + j * dy) as usize;
            for (i, &p) in pline.iter().enumerate() {
                let x = x0 as usize + i * dx as usize;
                img[y * hdr.w as usize + x] = p;
            }
        }
    }
    for row in img.chunks_exact(hdr.w as usize) {
        sink.row(row);
    }
    Some(())
}
