// SPDX-License-Identifier: GPL-3.0-only

//! JPEG decoding (ITU T.81): baseline, extended sequential and progressive
//! Huffman coding with 8-bit samples. The inverse DCT can produce each 8x8
//! block at 8x8, 4x4, 2x2 or 1x1 pixels for 1/1 to 1/8 size output.

use crate::{Sink, dims_ok};

/// Natural (row-major) index of each zigzag position.
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Huffman table for the MSB-first entropy-coded data.
struct Huff {
    /// Indexed by the next 9 bits: `sym | len << 8`, 0 if the code is longer.
    fast: [u16; 512],
    maxcode: [i32; 17],
    mincode: [i32; 17],
    valptr: [i32; 17],
    vals: Vec<u8>,
}

impl Huff {
    fn new(counts: &[u8; 16], vals: &[u8]) -> Option<Huff> {
        let mut h = Huff {
            fast: [0; 512],
            maxcode: [-1; 17],
            mincode: [0; 17],
            valptr: [0; 17],
            vals: vals.to_vec(),
        };
        let mut code: i32 = 0;
        let mut k: i32 = 0;
        for l in 1..=16usize {
            let n = counts[l - 1] as i32;
            h.mincode[l] = code;
            h.valptr[l] = k;
            if n > 0 {
                if code + n > 1 << l {
                    return None;
                }
                if l <= 9 {
                    for i in 0..n {
                        let c = ((code + i) << (9 - l)) as usize;
                        let e = vals[(k + i) as usize] as u16 | (l as u16) << 8;
                        h.fast[c..c + (1 << (9 - l))].fill(e);
                    }
                }
                code += n;
                k += n;
                h.maxcode[l] = code - 1;
            }
            code <<= 1;
        }
        Some(h)
    }
}

/// MSB-first bit reader over entropy-coded data. Stops at markers; from
/// there on (and past the end) it yields zero bits.
struct Reader<'a> {
    d: &'a [u8],
    pos: usize,
    buf: u64,
    n: u32,
    /// A marker was reached at `pos`.
    marker: bool,
    /// Zero bytes added because of a marker or the end of data.
    pad: u32,
}

impl<'a> Reader<'a> {
    fn new(d: &'a [u8], pos: usize) -> Reader<'a> {
        Reader {
            d,
            pos,
            buf: 0,
            n: 0,
            marker: false,
            pad: 0,
        }
    }

    fn fill(&mut self) {
        // Fast path: the next 8 bytes hold no 0xFF (no stuffing or marker).
        if !self.marker
            && let Some(b) = self.d.get(self.pos..self.pos + 8)
        {
            let mut a = [0u8; 8];
            a.copy_from_slice(b);
            let v = u64::from_be_bytes(a);
            // High bit of each byte of `t` is set where `v` has 0xFF.
            let x = !v;
            let t = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
            let take = (63 - self.n) / 8;
            if t == 0 && take > 0 {
                // Keep the top `n + take * 8` (at most 63) bits.
                let n2 = self.n + take * 8;
                self.buf |= (v >> self.n) & !(u64::MAX >> n2);
                self.pos += take as usize;
                self.n = n2;
                return;
            }
        }
        while self.n <= 56 {
            let mut b = 0u8;
            if !self.marker && self.pos < self.d.len() {
                b = self.d[self.pos];
                if b == 0xFF {
                    match self.d.get(self.pos + 1) {
                        Some(0) => self.pos += 2,
                        Some(0xFF) => {
                            // Fill byte before a marker.
                            self.pos += 1;
                            continue;
                        }
                        Some(_) => {
                            self.marker = true;
                            b = 0;
                            self.pad += 1;
                        }
                        None => {
                            self.pos += 1;
                            b = 0;
                            self.pad += 1;
                        }
                    }
                } else {
                    self.pos += 1;
                }
            } else {
                self.pad += 1;
            }
            self.buf |= (b as u64) << (56 - self.n);
            self.n += 8;
        }
    }

    /// Whether bits beyond the end of the segment were consumed.
    fn overrun(&self) -> bool {
        self.pad * 8 > self.n
    }

    #[inline]
    fn huff(&mut self, h: &Huff) -> Option<u8> {
        if self.n < 16 {
            self.fill();
        }
        let e = h.fast[(self.buf >> 55) as usize];
        if e != 0 {
            let l = (e >> 8) as u32;
            self.buf <<= l;
            self.n -= l;
            return Some(e as u8);
        }
        for l in 10..=16usize {
            let code = (self.buf >> (64 - l)) as i32;
            if code <= h.maxcode[l] {
                self.buf <<= l;
                self.n -= l as u32;
                return h
                    .vals
                    .get((h.valptr[l] + code - h.mincode[l]) as usize)
                    .copied();
            }
        }
        None
    }

    #[inline]
    fn bits(&mut self, s: u32) -> u32 {
        if s == 0 {
            return 0;
        }
        if self.n < s {
            self.fill();
        }
        let v = (self.buf >> (64 - s)) as u32;
        self.buf <<= s;
        self.n -= s;
        v
    }

    /// Reads an `s`-bit magnitude and sign-extends it (F.2.2.1).
    #[inline]
    fn extend(&mut self, s: u32) -> i32 {
        if s == 0 {
            return 0;
        }
        let s = s.min(16);
        let v = self.bits(s) as i32;
        if v < 1 << (s - 1) {
            v - (1 << s) + 1
        } else {
            v
        }
    }

    /// Skips to just past the next RSTn marker and resets the bit buffer.
    /// Returns false if another marker or the end of data came first.
    fn restart(&mut self) -> bool {
        self.buf = 0;
        self.n = 0;
        self.pad = 0;
        self.marker = false;
        while self.pos + 1 < self.d.len() {
            if self.d[self.pos] == 0xFF {
                match self.d[self.pos + 1] {
                    0xD0..=0xD7 => {
                        self.pos += 2;
                        return true;
                    }
                    0 | 0xFF => self.pos += 1,
                    _ => return false,
                }
            } else {
                self.pos += 1;
            }
        }
        false
    }
}

fn clamp16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[derive(Clone, Copy, PartialEq)]
enum Color {
    Gray,
    YCbCr,
    Rgb,
    Cmyk,
    Ycck,
}

struct Comp {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
    /// Blocks per row and column, padded to whole MCUs.
    bw: usize,
    bh: usize,
    /// Blocks per row and column actually covering the image.
    cbw: usize,
    cbh: usize,
    /// Quantization table, latched at the component's first scan.
    q: Option<[u16; 64]>,
    pred: i32,
    /// Quantized coefficients of all blocks (buffered mode only).
    coefs: Vec<i16>,
}

struct Frame {
    progressive: bool,
    comps: Vec<Comp>,
    vmax: usize,
    mcux: usize,
    mcuy: usize,
    buffered: bool,
    out: Out,
}

struct Scan {
    comps: Vec<(usize, usize, usize)>, // component index, DC table, AC table
    ss: usize,
    se: usize,
    ah: u32,
    al: u32,
}

/// Inverse DCT tables and output of one MCU row at a time.
struct Out {
    /// Pixels per block side: 8, 4, 2 or 1.
    n: usize,
    /// `tab[x * n + u]` = C(u)/2 * cos((2x+1) u pi / 2n).
    tab: [f32; 64],
    h: usize,
    color: Color,
    /// One MCU row of samples per component.
    planes: Vec<Vec<u8>>,
    pw: Vec<usize>,
    /// Plane column of each output column, per component.
    xmap: Vec<Vec<u32>>,
    line: Vec<u32>,
    y: usize,
}

impl Out {
    /// Inverse DCT of one block of quantized coefficients (natural order)
    /// into `n` x `n` samples at `out[off..]` with row stride `stride`.
    fn idct(&self, blk: &[i16], q: &[u16; 64], out: &mut [u8], off: usize, stride: usize) {
        let n = self.n;
        if n == 1 {
            let v = blk[0] as f32 * q[0] as f32 * 0.125 + 128.5;
            out[off] = v as u8;
            return;
        }
        let t = &self.tab;
        // Horizontal pass: tmp[v * n + x].
        let mut tmp = [0f32; 64];
        let mut rows = 0u8;
        for v in 0..n {
            let c = &blk[v * 8..v * 8 + n];
            if c.iter().all(|&x| x == 0) {
                continue;
            }
            rows |= 1 << v;
            let mut f = [0f32; 8];
            for u in 0..n {
                f[u] = c[u] as f32 * q[v * 8 + u] as f32;
            }
            for x in 0..n {
                let tr = &t[x * n..x * n + n];
                let mut s = 0.0;
                for u in 0..n {
                    s += f[u] * tr[u];
                }
                tmp[v * n + x] = s;
            }
        }
        // Vertical pass.
        for y in 0..n {
            let tr = &t[y * n..y * n + n];
            let o = &mut out[off + y * stride..off + y * stride + n];
            let mut acc = [128.5f32; 8];
            for v in 0..n {
                if rows & (1 << v) == 0 {
                    continue;
                }
                let k = tr[v];
                let tv = &tmp[v * n..v * n + n];
                for x in 0..n {
                    acc[x] += k * tv[x];
                }
            }
            for x in 0..n {
                o[x] = acc[x] as u8;
            }
        }
    }

    /// Converts the current MCU row planes to pixels and sends them on.
    fn emit(&mut self, comps: &[Comp], vmax: usize, sink: &mut dyn Sink) {
        for ly in 0..vmax * self.n {
            if self.y >= self.h {
                return;
            }
            let row = |c: usize| {
                let r = ly * comps[c].v / vmax;
                &self.planes[c][r * self.pw[c]..(r + 1) * self.pw[c]]
            };
            let line = &mut self.line;
            match self.color {
                Color::Gray => {
                    let p0 = row(0);
                    for (o, &x) in line.iter_mut().zip(&self.xmap[0]) {
                        let g = p0[x as usize] as u32;
                        *o = 0xFF00_0000 | g << 16 | g << 8 | g;
                    }
                }
                Color::Rgb => {
                    let (p0, p1, p2) = (row(0), row(1), row(2));
                    for (i, o) in line.iter_mut().enumerate() {
                        let r = p0[self.xmap[0][i] as usize] as u32;
                        let g = p1[self.xmap[1][i] as usize] as u32;
                        let b = p2[self.xmap[2][i] as usize] as u32;
                        *o = 0xFF00_0000 | r << 16 | g << 8 | b;
                    }
                }
                Color::YCbCr => {
                    let (p0, p1, p2) = (row(0), row(1), row(2));
                    let (x0, x1, x2) = (&self.xmap[0], &self.xmap[1], &self.xmap[2]);
                    for (i, o) in line.iter_mut().enumerate() {
                        let (r, g, b) =
                            ycc(p0[x0[i] as usize], p1[x1[i] as usize], p2[x2[i] as usize]);
                        *o = 0xFF00_0000 | r << 16 | g << 8 | b;
                    }
                }
                Color::Cmyk | Color::Ycck => {
                    let (p0, p1, p2, p3) = (row(0), row(1), row(2), row(3));
                    let ycck = self.color == Color::Ycck;
                    for (i, o) in line.iter_mut().enumerate() {
                        let (a, b, c) = (
                            p0[self.xmap[0][i] as usize],
                            p1[self.xmap[1][i] as usize],
                            p2[self.xmap[2][i] as usize],
                        );
                        let k = p3[self.xmap[3][i] as usize] as u32;
                        // Adobe stores CMYK inverted: 255 means no ink.
                        let (c, m, y) = if ycck {
                            let (r, g, b) = ycc(a, b, c);
                            (255 - r, 255 - g, 255 - b)
                        } else {
                            (a as u32, b as u32, c as u32)
                        };
                        let f = |v: u32| (v * k + 127) / 255;
                        *o = 0xFF00_0000 | f(c) << 16 | f(m) << 8 | f(y);
                    }
                }
            }
            sink.row(&self.line);
            self.y += 1;
        }
    }
}

#[inline]
fn ycc(y: u8, cb: u8, cr: u8) -> (u32, u32, u32) {
    let y = (y as i32) << 16;
    let cb = cb as i32 - 128;
    let cr = cr as i32 - 128;
    let r = (y + 91881 * cr + 32768) >> 16;
    let g = (y - 22554 * cb - 46802 * cr + 32768) >> 16;
    let b = (y + 116130 * cb + 32768) >> 16;
    (
        r.clamp(0, 255) as u32,
        g.clamp(0, 255) as u32,
        b.clamp(0, 255) as u32,
    )
}

struct Decoder<'a> {
    d: &'a [u8],
    q: [[u16; 64]; 4],
    dc: [Option<Huff>; 4],
    ac: [Option<Huff>; 4],
    restart: usize,
    adobe: Option<u8>,
    frame: Option<Frame>,
    eobrun: u32,
    scans: usize,
}

pub(crate) fn decode(data: &[u8], sink: &mut dyn Sink) -> bool {
    let mut d = Decoder {
        d: data,
        q: [[1; 64]; 4],
        dc: [None, None, None, None],
        ac: [None, None, None, None],
        restart: 0,
        adobe: None,
        frame: None,
        eobrun: 0,
        scans: 0,
    };
    d.run(sink).is_some()
}

/// Finds the next marker at or after `*pos`, leaving `*pos` after it.
fn next_marker(d: &[u8], pos: &mut usize) -> Option<u8> {
    while *pos + 1 < d.len() {
        if d[*pos] == 0xFF && d[*pos + 1] != 0 && d[*pos + 1] != 0xFF {
            let m = d[*pos + 1];
            *pos += 2;
            return Some(m);
        }
        *pos += 1;
    }
    None
}

impl Decoder<'_> {
    fn run(&mut self, sink: &mut dyn Sink) -> Option<()> {
        let d = self.d;
        let mut pos = 2;
        while let Some(m) = next_marker(d, &mut pos) {
            match m {
                0xD9 => break,
                0xD0..=0xD8 | 0x01 => continue,
                _ => {}
            }
            let len = u16::from_be_bytes([*d.get(pos)?, *d.get(pos + 1)?]) as usize;
            if len < 2 {
                return None;
            }
            let Some(seg) = d.get(pos + 2..pos + len) else {
                break;
            };
            pos += len;
            match m {
                0xC0..=0xC2 => self.sof(seg, m == 0xC2, sink)?,
                // Lossless, hierarchical and arithmetic-coded frames.
                0xC3 | 0xC5..=0xC7 | 0xC8..=0xCB | 0xCD..=0xCF => return None,
                0xC4 => self.dht(seg)?,
                0xDB => self.dqt(seg)?,
                0xDD => {
                    if seg.len() < 2 {
                        return None;
                    }
                    self.restart = u16::from_be_bytes([seg[0], seg[1]]) as usize;
                }
                0xEE => {
                    if seg.len() >= 12 && seg.starts_with(b"Adobe") {
                        self.adobe = Some(seg[11]);
                    }
                }
                0xDA => {
                    let scan = self.sos(seg)?;
                    let mut r = Reader::new(d, pos);
                    let done = self.scan(&scan, &mut r, sink)?;
                    self.scans += 1;
                    if done {
                        return Some(());
                    }
                    pos = r.pos;
                }
                _ => {}
            }
        }
        // End of image (or of the data): output buffered coefficients.
        let f = self.frame.as_mut()?;
        if !f.buffered || self.scans == 0 {
            return None;
        }
        for mcy in 0..f.mcuy {
            for (ci, c) in f.comps.iter().enumerate() {
                let q = c.q.unwrap_or([0; 64]);
                for byl in 0..c.v {
                    let by = mcy * c.v + byl;
                    for bx in 0..c.bw {
                        let i = (by * c.bw + bx) * 64;
                        let n = f.out.n;
                        let mut plane = std::mem::take(&mut f.out.planes[ci]);
                        f.out.idct(
                            &c.coefs[i..i + 64],
                            &q,
                            &mut plane,
                            byl * n * f.out.pw[ci] + bx * n,
                            f.out.pw[ci],
                        );
                        f.out.planes[ci] = plane;
                    }
                }
            }
            f.out.emit(&f.comps, f.vmax, sink);
        }
        Some(())
    }

    fn dqt(&mut self, mut s: &[u8]) -> Option<()> {
        while !s.is_empty() {
            let (pq, tq) = (s[0] >> 4, (s[0] & 15) as usize);
            if tq > 3 || pq > 1 {
                return None;
            }
            let size = if pq == 0 { 64 } else { 128 };
            let v = s.get(1..1 + size)?;
            for k in 0..64 {
                let q = if pq == 0 {
                    v[k] as u16
                } else {
                    u16::from_be_bytes([v[2 * k], v[2 * k + 1]])
                };
                self.q[tq][ZIGZAG[k] as usize] = q;
            }
            s = &s[1 + size..];
        }
        Some(())
    }

    fn dht(&mut self, mut s: &[u8]) -> Option<()> {
        while !s.is_empty() {
            let (tc, th) = (s[0] >> 4, (s[0] & 15) as usize);
            if tc > 1 || th > 3 {
                return None;
            }
            let counts: [u8; 16] = s.get(1..17)?.try_into().ok()?;
            let total: usize = counts.iter().map(|&c| c as usize).sum();
            if total > 256 {
                return None;
            }
            let vals = s.get(17..17 + total)?;
            let h = Huff::new(&counts, vals)?;
            if tc == 0 {
                self.dc[th] = Some(h);
            } else {
                self.ac[th] = Some(h);
            }
            s = &s[17 + total..];
        }
        Some(())
    }

    fn sof(&mut self, s: &[u8], progressive: bool, sink: &mut dyn Sink) -> Option<()> {
        if self.frame.is_some() || s.len() < 6 || s[0] != 8 {
            return None;
        }
        let h = u16::from_be_bytes([s[1], s[2]]) as usize;
        let w = u16::from_be_bytes([s[3], s[4]]) as usize;
        let nc = s[5] as usize;
        if !dims_ok(w as u32, h as u32) || !matches!(nc, 1 | 3 | 4) || s.len() < 6 + 3 * nc {
            return None;
        }
        let mut comps = Vec::new();
        for i in 0..nc {
            let c = &s[6 + 3 * i..9 + 3 * i];
            let (hf, vf, tq) = ((c[1] >> 4) as usize, (c[1] & 15) as usize, c[2] as usize);
            if !(1..=4).contains(&hf) || !(1..=4).contains(&vf) || tq > 3 {
                return None;
            }
            comps.push(Comp {
                id: c[0],
                h: hf,
                v: vf,
                tq,
                bw: 0,
                bh: 0,
                cbw: 0,
                cbh: 0,
                q: None,
                pred: 0,
                coefs: Vec::new(),
            });
        }
        if nc == 1 {
            // A single-component scan has one block per MCU whatever the factors.
            comps[0].h = 1;
            comps[0].v = 1;
        }
        let hmax = comps.iter().map(|c| c.h).max()?;
        let vmax = comps.iter().map(|c| c.v).max()?;
        let mcux = w.div_ceil(8 * hmax);
        let mcuy = h.div_ceil(8 * vmax);
        for c in &mut comps {
            c.bw = mcux * c.h;
            c.bh = mcuy * c.v;
            c.cbw = (w * c.h).div_ceil(hmax).div_ceil(8);
            c.cbh = (h * c.v).div_ceil(vmax).div_ceil(8);
        }
        let color = match nc {
            1 => Color::Gray,
            3 => {
                let rgb_ids = comps[0].id == b'R' && comps[1].id == b'G' && comps[2].id == b'B';
                if self.adobe == Some(0) || (self.adobe.is_none() && rgb_ids) {
                    Color::Rgb
                } else {
                    Color::YCbCr
                }
            }
            _ => {
                if self.adobe == Some(2) {
                    Color::Ycck
                } else {
                    Color::Cmyk
                }
            }
        };
        let denom = sink.begin(w as u32, h as u32);
        let denom = if matches!(denom, 1 | 2 | 4 | 8) {
            denom as usize
        } else {
            1
        };
        let n = 8 / denom;
        let (ow, oh) = (w.div_ceil(denom), h.div_ceil(denom));
        let mut tab = [0f32; 64];
        for x in 0..n {
            for u in 0..n {
                let cu = if u == 0 {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    1.0
                };
                let a = (2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / (2 * n) as f64;
                tab[x * n + u] = (0.5 * cu * a.cos()) as f32;
            }
        }
        let pw: Vec<usize> = comps.iter().map(|c| c.bw * n).collect();
        let planes = comps
            .iter()
            .zip(&pw)
            .map(|(c, &pw)| vec![128u8; pw * c.v * n])
            .collect();
        let xmap = comps
            .iter()
            .map(|c| (0..ow).map(|x| (x * c.h / hmax) as u32).collect())
            .collect();
        sink.start(ow as u32, oh as u32);
        self.frame = Some(Frame {
            progressive,
            comps,
            vmax,
            mcux,
            mcuy,
            buffered: false,
            out: Out {
                n,
                tab,
                h: oh,
                color,
                planes,
                pw,
                xmap,
                line: vec![0; ow],
                y: 0,
            },
        });
        Some(())
    }

    fn sos(&mut self, s: &[u8]) -> Option<Scan> {
        let f = self.frame.as_mut()?;
        let ns = *s.first()? as usize;
        if !(1..=4).contains(&ns) || s.len() < 4 + 2 * ns {
            return None;
        }
        let mut comps = Vec::new();
        for i in 0..ns {
            let (id, t) = (s[1 + 2 * i], s[2 + 2 * i]);
            let ci = f.comps.iter().position(|c| c.id == id)?;
            if comps.iter().any(|&(c, _, _)| c == ci) || t >> 4 > 3 || t & 15 > 3 {
                return None;
            }
            comps.push((ci, (t >> 4) as usize, (t & 15) as usize));
        }
        let p = &s[1 + 2 * ns..];
        let (ss, se, ah, al) = (
            p[0] as usize,
            p[1] as usize,
            (p[2] >> 4) as u32,
            (p[2] & 15) as u32,
        );
        if f.progressive
            && (ss > se
                || se > 63
                || (ss == 0 && se != 0)
                || (ss > 0 && ns != 1)
                || al > 13
                || ah > 13)
        {
            return None;
        }
        let scan = Scan {
            comps,
            ss,
            se,
            ah,
            al,
        };
        // Check the tables the scan needs.
        for &(ci, td, ta) in &scan.comps {
            let need_dc = !f.progressive || (scan.ss == 0 && scan.ah == 0);
            let need_ac = !f.progressive || scan.ss > 0;
            if (need_dc && self.dc[td].is_none()) || (need_ac && self.ac[ta].is_none()) {
                return None;
            }
            let c = &mut f.comps[ci];
            if c.q.is_none() {
                c.q = Some(self.q[c.tq]);
            }
        }
        if !f.buffered && (f.progressive || ns != f.comps.len() || self.scans > 0) {
            f.buffered = true;
            for c in &mut f.comps {
                c.coefs = vec![0; c.bw * c.bh * 64];
            }
        }
        Some(scan)
    }

    /// Decodes one scan. Returns true when the image has been output
    /// (single-scan sequential images are output while decoding).
    fn scan(&mut self, scan: &Scan, r: &mut Reader, sink: &mut dyn Sink) -> Option<bool> {
        let f = self.frame.as_mut()?;
        for c in &mut f.comps {
            c.pred = 0;
        }
        self.eobrun = 0;
        let single = scan.comps.len() == 1;
        let (mw, mh) = if single {
            let c = &f.comps[scan.comps[0].0];
            (c.cbw, c.cbh)
        } else {
            (f.mcux, f.mcuy)
        };
        let streaming = !f.buffered;
        let ri = self.restart;
        let mut left = ri;
        let mut broken = false;
        for my in 0..mh {
            for mx in 0..mw {
                if ri > 0 {
                    if left == 0 {
                        if !broken && !r.restart() {
                            broken = true;
                        }
                        for c in &mut f.comps {
                            c.pred = 0;
                        }
                        self.eobrun = 0;
                        left = ri;
                    }
                    left -= 1;
                }
                for &(ci, td, ta) in &scan.comps {
                    let (hn, vn) = if single {
                        (1, 1)
                    } else {
                        (f.comps[ci].h, f.comps[ci].v)
                    };
                    for v in 0..vn {
                        for h in 0..hn {
                            let (bx, by) = if single {
                                (mx, my)
                            } else {
                                (mx * hn + h, my * vn + v)
                            };
                            let c = &mut f.comps[ci];
                            if streaming {
                                let mut blk = [0i16; 64];
                                if !broken {
                                    let dc = self.dc[td].as_ref()?;
                                    let ac = self.ac[ta].as_ref()?;
                                    broken = !decode_block(r, dc, ac, &mut c.pred, &mut blk, 63);
                                }
                                let n = f.out.n;
                                let byl = by - my * vn;
                                let q = c.q.as_ref()?;
                                let pw = f.out.pw[ci];
                                let mut plane = std::mem::take(&mut f.out.planes[ci]);
                                f.out.idct(&blk, q, &mut plane, byl * n * pw + bx * n, pw);
                                f.out.planes[ci] = plane;
                            } else if !broken {
                                let i = (by * c.bw + bx) * 64;
                                let Some(b) = c.coefs.get_mut(i..i + 64) else {
                                    continue;
                                };
                                let ok = if !f.progressive {
                                    let dc = self.dc[td].as_ref()?;
                                    let ac = self.ac[ta].as_ref()?;
                                    decode_block(r, dc, ac, &mut c.pred, b, 63)
                                } else if scan.ss == 0 {
                                    if scan.ah == 0 {
                                        let dc = self.dc[td].as_ref()?;
                                        match r.huff(dc) {
                                            Some(t) if t <= 16 => {
                                                c.pred = (c.pred + r.extend(t as u32))
                                                    .clamp(-(1 << 16), 1 << 16);
                                                b[0] = clamp16(c.pred << scan.al);
                                                true
                                            }
                                            _ => false,
                                        }
                                    } else {
                                        if r.bits(1) != 0 {
                                            b[0] |= 1 << scan.al;
                                        }
                                        true
                                    }
                                } else {
                                    let ac = self.ac[ta].as_ref()?;
                                    if scan.ah == 0 {
                                        ac_first(r, ac, b, scan, &mut self.eobrun)
                                    } else {
                                        ac_refine(r, ac, b, scan, &mut self.eobrun)
                                    }
                                };
                                broken = !ok;
                            }
                        }
                    }
                }
                if !broken && r.overrun() {
                    broken = true;
                }
            }
            if streaming {
                f.out.emit(&f.comps, f.vmax, sink);
            }
        }
        Some(streaming)
    }
}

/// Decodes one sequential block (F.2.2) into `blk` (natural order).
fn decode_block(
    r: &mut Reader,
    dc: &Huff,
    ac: &Huff,
    pred: &mut i32,
    blk: &mut [i16],
    se: usize,
) -> bool {
    let Some(t) = r.huff(dc) else { return false };
    if t > 16 {
        return false;
    }
    *pred = (*pred + r.extend(t as u32)).clamp(-(1 << 16), 1 << 16);
    blk[0] = clamp16(*pred);
    let mut k = 1;
    while k <= se {
        let Some(rs) = r.huff(ac) else { return false };
        let (run, s) = ((rs >> 4) as usize, (rs & 15) as u32);
        if s == 0 {
            if run == 15 {
                k += 16;
                continue;
            }
            break;
        }
        k += run;
        if k > 63 {
            return false;
        }
        blk[ZIGZAG[k] as usize] = clamp16(r.extend(s));
        k += 1;
    }
    true
}

/// First AC scan of a progressive block (G.1.2.2).
fn ac_first(r: &mut Reader, ac: &Huff, blk: &mut [i16], scan: &Scan, eobrun: &mut u32) -> bool {
    if *eobrun > 0 {
        *eobrun -= 1;
        return true;
    }
    let mut k = scan.ss;
    while k <= scan.se {
        let Some(rs) = r.huff(ac) else { return false };
        let (run, s) = ((rs >> 4) as u32, (rs & 15) as u32);
        if s == 0 {
            if run < 15 {
                *eobrun = (1 << run) - 1 + r.bits(run);
                break;
            }
            k += 16;
            continue;
        }
        k += run as usize;
        if k > 63 {
            return false;
        }
        blk[ZIGZAG[k] as usize] = clamp16(r.extend(s) * (1 << scan.al));
        k += 1;
    }
    true
}

/// Refining AC scan of a progressive block (G.1.2.3).
fn ac_refine(r: &mut Reader, ac: &Huff, blk: &mut [i16], scan: &Scan, eobrun: &mut u32) -> bool {
    let p1: i16 = 1 << scan.al;
    let m1: i16 = -p1;
    let refine = |r: &mut Reader, c: &mut i16| {
        if r.bits(1) != 0 && *c & p1 == 0 {
            *c = if *c >= 0 {
                c.saturating_add(p1)
            } else {
                c.saturating_add(m1)
            };
        }
    };
    let mut k = scan.ss;
    if *eobrun == 0 {
        'outer: while k <= scan.se {
            let Some(rs) = r.huff(ac) else { return false };
            let (mut run, s) = ((rs >> 4) as u32, rs & 15);
            let mut val: i16 = 0;
            if s != 0 {
                val = if r.bits(1) != 0 { p1 } else { m1 };
            } else if run != 15 {
                *eobrun = (1 << run) + r.bits(run);
                break;
            }
            while k <= scan.se {
                let c = &mut blk[ZIGZAG[k] as usize];
                if *c != 0 {
                    refine(r, c);
                } else {
                    if run == 0 {
                        if val != 0 {
                            *c = val;
                        }
                        k += 1;
                        continue 'outer;
                    }
                    run -= 1;
                }
                k += 1;
            }
        }
    }
    if *eobrun > 0 {
        while k <= scan.se {
            let c = &mut blk[ZIGZAG[k] as usize];
            if *c != 0 {
                refine(r, c);
            }
            k += 1;
        }
        *eobrun -= 1;
    }
    true
}
