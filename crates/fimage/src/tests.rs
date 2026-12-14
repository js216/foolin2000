// SPDX-License-Identifier: GPL-3.0-only

use crate::{Rgba, decode, inflate, thumbnail};

// ---------------------------------------------------------------------------
// Helpers

/// xorshift64* pseudo-random numbers.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    b << 16 | a
}

/// zlib stream made of stored (uncompressed) deflate blocks.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut z = vec![0x78, 0x01];
    let mut chunks = data.chunks(65535).peekable();
    if chunks.peek().is_none() {
        z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    while let Some(c) = chunks.next() {
        z.push(chunks.peek().is_none() as u8);
        let n = c.len() as u16;
        z.extend_from_slice(&n.to_le_bytes());
        z.extend_from_slice(&(!n).to_le_bytes());
        z.extend_from_slice(c);
    }
    z.extend_from_slice(&adler32(data).to_be_bytes());
    z
}

fn chunk(out: &mut Vec<u8>, typ: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(typ);
    out.extend_from_slice(body);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Applies PNG filter `ft` to `raw` given the previous raw row.
fn filter_row(ft: u8, raw: &[u8], prev: &[u8], bpp: usize, out: &mut Vec<u8>) {
    out.push(ft);
    for i in 0..raw.len() {
        let a = if i >= bpp { raw[i - bpp] } else { 0 };
        let b = prev[i];
        let c = if i >= bpp { prev[i - bpp] } else { 0 };
        let pred = match ft {
            0 => 0,
            1 => a,
            2 => b,
            3 => ((a as u16 + b as u16) / 2) as u8,
            _ => {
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
        };
        out.push(raw[i].wrapping_sub(pred));
    }
}

/// Encodes a PNG. `rows(pass, y, w)` gives the unfiltered bytes of a row
/// (pass 0 for non-interlaced).
#[allow(clippy::too_many_arguments)]
fn png_encode(
    w: u32,
    h: u32,
    depth: u8,
    color: u8,
    interlace: bool,
    plte: &[u8],
    trns: &[u8],
    rows: &mut dyn FnMut(usize, u32, u32) -> Vec<u8>,
) -> Vec<u8> {
    let ch = [1, 0, 3, 1, 2, 0, 4][color as usize];
    let bpp = (ch * depth as usize / 8).max(1);
    let mut raw = Vec::new();
    let passes: Vec<(u32, u32, u32, u32)> = if interlace {
        vec![
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ]
    } else {
        vec![(0, 0, 1, 1)]
    };
    for (p, &(x0, y0, dx, dy)) in passes.iter().enumerate() {
        let pw = if w > x0 { (w - x0).div_ceil(dx) } else { 0 };
        let ph = if h > y0 { (h - y0).div_ceil(dy) } else { 0 };
        if pw == 0 || ph == 0 {
            continue;
        }
        let rb = (pw as usize * ch * depth as usize).div_ceil(8);
        let mut prev = vec![0u8; rb];
        for j in 0..ph {
            let r = rows(p, j, pw);
            assert_eq!(r.len(), rb);
            filter_row((j % 5) as u8, &r, &prev, bpp, &mut raw);
            prev = r;
        }
    }
    let mut out = crate::png::SIGNATURE.to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[depth, color, 0, 0, interlace as u8]);
    chunk(&mut out, b"IHDR", &ihdr);
    if !plte.is_empty() {
        chunk(&mut out, b"PLTE", plte);
    }
    if !trns.is_empty() {
        chunk(&mut out, b"tRNS", trns);
    }
    let z = zlib_stored(&raw);
    // Split the data over two IDAT chunks.
    let mid = z.len() / 2;
    chunk(&mut out, b"IDAT", &z[..mid]);
    chunk(&mut out, b"IDAT", &z[mid..]);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Writes an image as an 8-bit RGBA PNG (for viewing test output).
pub(crate) fn write_png(path: &str, img: &Rgba) {
    let png = png_encode(
        img.width,
        img.height,
        8,
        6,
        false,
        &[],
        &[],
        &mut |_, y, w| {
            let mut r = Vec::new();
            for &p in &img.pixels[(y * w) as usize..((y + 1) * w) as usize] {
                r.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]);
            }
            r
        },
    );
    std::fs::write(path, png).unwrap();
}

/// The test pattern the JPEG files in testdata were encoded from.
fn pattern(x: u32, y: u32, w: u32, h: u32) -> [u8; 3] {
    [
        (x * 255 / (w - 1)) as u8,
        (y * 255 / (h - 1)) as u8,
        ((x + y) * 255 / (w + h - 2)) as u8,
    ]
}

fn rgb(p: u32) -> [u8; 3] {
    [(p >> 16) as u8, (p >> 8) as u8, p as u8]
}

/// Mean and maximum absolute channel difference to the pattern.
fn pattern_error(img: &Rgba, gray: bool) -> (f64, u32) {
    let (pw, ph) = (61, 47);
    let (mut sum, mut max, mut n) = (0f64, 0u32, 0f64);
    for y in 0..img.height {
        for x in 0..img.width {
            // Average the pattern over the source area of this pixel.
            let (fx0, fx1) = (
                x as f64 * pw as f64 / img.width as f64,
                (x + 1) as f64 * pw as f64 / img.width as f64,
            );
            let (fy0, fy1) = (
                y as f64 * ph as f64 / img.height as f64,
                (y + 1) as f64 * ph as f64 / img.height as f64,
            );
            let mut acc = [0f64; 3];
            let mut cnt = 0f64;
            for sy in fy0.floor() as u32..(fy1.ceil() as u32).min(ph) {
                for sx in fx0.floor() as u32..(fx1.ceil() as u32).min(pw) {
                    let wx = (fx1.min(sx as f64 + 1.0) - fx0.max(sx as f64)).max(0.0);
                    let wy = (fy1.min(sy as f64 + 1.0) - fy0.max(sy as f64)).max(0.0);
                    let p = pattern(sx, sy, pw, ph);
                    let p = if gray {
                        let l = (0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64)
                            .round() as u8;
                        [l; 3]
                    } else {
                        p
                    };
                    for c in 0..3 {
                        acc[c] += wx * wy * p[c] as f64;
                    }
                    cnt += wx * wy;
                }
            }
            let got = rgb(img.pixels[(y * img.width + x) as usize]);
            assert_eq!(img.pixels[(y * img.width + x) as usize] >> 24, 255);
            for c in 0..3 {
                let d = (got[c] as f64 - acc[c] / cnt).abs();
                sum += d;
                n += 1.0;
                max = max.max(d.round() as u32);
            }
        }
    }
    (sum / n, max)
}

const JPEGS: &[(&str, &[u8])] = &[
    ("base444", include_bytes!("../testdata/base444.jpg")),
    ("base420", include_bytes!("../testdata/base420.jpg")),
    ("base422", include_bytes!("../testdata/base422.jpg")),
    ("base440", include_bytes!("../testdata/base440.jpg")),
    ("base411", include_bytes!("../testdata/base411.jpg")),
    ("rst420", include_bytes!("../testdata/rst420.jpg")),
    ("prog420", include_bytes!("../testdata/prog420.jpg")),
    ("prog420rst", include_bytes!("../testdata/prog420rst.jpg")),
    ("prog444rst", include_bytes!("../testdata/prog444rst.jpg")),
    ("rgb", include_bytes!("../testdata/rgb.jpg")),
    ("gray", include_bytes!("../testdata/gray.jpg")),
    ("grayprog", include_bytes!("../testdata/grayprog.jpg")),
];

// ---------------------------------------------------------------------------
// Inflate

fn sample_text() -> Vec<u8> {
    (0..2000u32)
        .map(|i| format!("{} {} ", i, i * i % 97))
        .collect::<String>()
        .into_bytes()
}

#[test]
fn inflate_dynamic_and_fixed() {
    let text = sample_text();
    for z in [
        &include_bytes!("../testdata/text_dynamic.zz")[..],
        &include_bytes!("../testdata/text_fixed.zz")[..],
    ] {
        let (out, ok) = inflate::zlib(z, usize::MAX);
        assert!(ok);
        assert_eq!(out, text);
        // Output limit.
        let (out, _) = inflate::zlib(z, 1000);
        assert_eq!(out, text[..1000]);
    }
}

#[test]
fn inflate_stored() {
    let mut r = Rng(7);
    let data: Vec<u8> = (0..150_000).map(|_| r.next() as u8).collect();
    let (out, ok) = inflate::zlib(&zlib_stored(&data), usize::MAX);
    assert!(ok);
    assert_eq!(out, data);
    let (out, ok) = inflate::zlib(&zlib_stored(&[]), usize::MAX);
    assert!(ok && out.is_empty());
}

#[test]
fn inflate_garbage_never_panics() {
    let mut r = Rng(99);
    for i in 0..3000 {
        let n = r.below(400);
        let mut d: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
        if i % 2 == 0 && d.len() >= 2 {
            d[0] = 0x78;
            d[1] = 0x9C;
        }
        let _ = inflate::zlib(&d, 100_000);
        let _ = inflate::inflate(&d, 100_000);
    }
    let z = include_bytes!("../testdata/text_dynamic.zz");
    for i in 0..2000 {
        let mut d = z.to_vec();
        for _ in 0..1 + i % 4 {
            let k = r.below(d.len());
            d[k] ^= 1 << r.below(8);
        }
        let _ = inflate::zlib(&d, 1 << 20);
        let _ = inflate::zlib(&z[..r.below(z.len())], 1 << 20);
    }
}

// ---------------------------------------------------------------------------
// PNG

/// Builds a random PNG of the given format and the pixels it should decode to.
fn random_png(
    r: &mut Rng,
    w: u32,
    h: u32,
    color: u8,
    depth: u8,
    interlace: bool,
) -> (Vec<u8>, Vec<u32>) {
    let ch = [1, 0, 3, 1, 2, 0, 4][color as usize];
    let maxv = ((1u32 << depth) - 1) as u16;
    let n = w as usize * h as usize;
    // Samples per pixel.
    let mut samples: Vec<[u16; 4]> = (0..n)
        .map(|_| {
            let mut s = [0u16; 4];
            for v in s.iter_mut().take(ch) {
                *v = (r.next() as u16) & maxv;
            }
            s
        })
        .collect();
    let mut plte = Vec::new();
    let mut trns = Vec::new();
    let mut pal = Vec::new();
    match color {
        3 => {
            let entries = 1usize << depth;
            for i in 0..entries {
                let c = [r.next() as u8, r.next() as u8, r.next() as u8];
                plte.extend_from_slice(&c);
                let a = if i < entries / 2 { r.next() as u8 } else { 255 };
                if i < entries / 2 {
                    trns.push(a);
                }
                pal.push((a as u32) << 24 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32);
            }
        }
        0 => {
            // Make some pixels exactly the transparent value.
            let t = (r.next() as u16) & maxv;
            trns.extend_from_slice(&t.to_be_bytes());
            for s in samples.iter_mut().step_by(3) {
                s[0] = t;
            }
        }
        2 => {
            let t = [
                (r.next() as u16) & maxv,
                (r.next() as u16) & maxv,
                (r.next() as u16) & maxv,
            ];
            for v in t {
                trns.extend_from_slice(&v.to_be_bytes());
            }
            for s in samples.iter_mut().step_by(4) {
                s[..3].copy_from_slice(&t);
            }
        }
        _ => {}
    }
    let to8 = |v: u16| -> u32 {
        if depth == 16 {
            (v >> 8) as u32
        } else {
            v as u32 * 255 / maxv as u32
        }
    };
    let expected: Vec<u32> = samples
        .iter()
        .map(|s| match color {
            0 => {
                let a = if trns.len() == 2 && u16::from_be_bytes([trns[0], trns[1]]) == s[0] {
                    0
                } else {
                    255
                };
                (a << 24) | (to8(s[0]) * 0x010101)
            }
            2 => {
                let t = [
                    u16::from_be_bytes([trns[0], trns[1]]),
                    u16::from_be_bytes([trns[2], trns[3]]),
                    u16::from_be_bytes([trns[4], trns[5]]),
                ];
                let a = if s[..3] == t { 0 } else { 255 };
                a << 24 | to8(s[0]) << 16 | to8(s[1]) << 8 | to8(s[2])
            }
            3 => pal[s[0] as usize],
            4 => (to8(s[1]) << 24) | (to8(s[0]) * 0x010101),
            _ => to8(s[3]) << 24 | to8(s[0]) << 16 | to8(s[1]) << 8 | to8(s[2]),
        })
        .collect();
    const ADAM7: [(u32, u32, u32, u32); 7] = [
        (0, 0, 8, 8),
        (4, 0, 8, 8),
        (0, 4, 4, 8),
        (2, 0, 4, 4),
        (0, 2, 2, 4),
        (1, 0, 2, 2),
        (0, 1, 1, 2),
    ];
    let data = png_encode(
        w,
        h,
        depth,
        color,
        interlace,
        &plte,
        &trns,
        &mut |p, j, pw| {
            let (x0, y0, dx, dy) = if interlace { ADAM7[p] } else { (0, 0, 1, 1) };
            let y = y0 + j * dy;
            let mut bits: Vec<(u16, u8)> = Vec::new();
            for i in 0..pw {
                let x = x0 + i * dx;
                let s = samples[(y * w + x) as usize];
                for &v in &s[..ch] {
                    bits.push((v, depth));
                }
            }
            let mut out = Vec::new();
            let (mut acc, mut nb) = (0u32, 0u32);
            for (v, d) in bits {
                if d == 16 {
                    out.extend_from_slice(&v.to_be_bytes());
                    continue;
                }
                acc = acc << d | v as u32;
                nb += d as u32;
                while nb >= 8 {
                    out.push((acc >> (nb - 8)) as u8);
                    nb -= 8;
                }
            }
            if nb > 0 {
                out.push((acc << (8 - nb)) as u8);
            }
            out
        },
    );
    (data, expected)
}

const PNG_FORMATS: &[(u8, u8)] = &[
    (0, 1),
    (0, 2),
    (0, 4),
    (0, 8),
    (0, 16),
    (2, 8),
    (2, 16),
    (3, 1),
    (3, 2),
    (3, 4),
    (3, 8),
    (4, 8),
    (4, 16),
    (6, 8),
    (6, 16),
];

#[test]
fn png_all_formats() {
    let mut r = Rng(1234);
    for &(color, depth) in PNG_FORMATS {
        for interlace in [false, true] {
            for (w, h) in [(1, 1), (3, 2), (13, 11), (37, 5), (64, 33)] {
                let (data, expected) = random_png(&mut r, w, h, color, depth, interlace);
                let img =
                    decode(&data).unwrap_or_else(|| panic!("{color}/{depth}/{interlace} {w}x{h}"));
                assert_eq!((img.width, img.height), (w, h));
                assert!(
                    img.pixels == expected,
                    "pixels differ: color {color} depth {depth} interlace {interlace} {w}x{h}"
                );
                // Thumbnails never upscale and keep the aspect ratio.
                let t = thumbnail(&data, 16).unwrap();
                assert_eq!(t.width.max(t.height), w.max(h).min(16));
            }
        }
    }
}

#[test]
fn png_thumbnail_box_filter() {
    // Opaque 4x2 image scaled to 2x1: each output pixel averages a 2x2 box.
    let mut r = Rng(5);
    let (data, px) = random_png(&mut r, 4, 2, 2, 8, false);
    let t = thumbnail(&data, 2).unwrap();
    assert_eq!((t.width, t.height), (2, 1));
    for ox in 0..2usize {
        let idx = [2 * ox, 2 * ox + 1, 4 + 2 * ox, 5 + 2 * ox];
        for sh in [0, 8, 16] {
            let mut s = 0u32;
            let mut sa = 0u32;
            for &i in &idx {
                let a = px[i] >> 24;
                s += a * ((px[i] >> sh) & 255);
                sa += a;
            }
            let want = (s + sa / 2).checked_div(sa).unwrap_or(0);
            assert_eq!((t.pixels[ox] >> sh) & 255, want);
        }
    }
}

// ---------------------------------------------------------------------------
// JPEG

#[test]
fn jpeg_matches_pattern() {
    for &(name, data) in JPEGS {
        let gray = name.starts_with("gray");
        let img = decode(data).unwrap_or_else(|| panic!("{name} failed"));
        assert_eq!((img.width, img.height), (61, 47), "{name}");
        let (mean, max) = pattern_error(&img, gray);
        // Chroma subsampling of the steep test gradients costs some accuracy.
        let sub = !(name.contains("444") || gray || name == "rgb");
        let (mlim, xlim) = if sub { (2.5, 24) } else { (1.0, 4) };
        assert!(
            mean < mlim && max <= xlim,
            "{name}: mean {mean:.2} max {max}"
        );
        // Reduced-size decoding (1/2, 1/4, 1/8) then box filtering.
        for side in [30, 15, 7, 3, 1] {
            let t = thumbnail(data, side).unwrap();
            assert_eq!(t.width, side, "{name}");
            assert_eq!(t.height, ((47 * side + 30) / 61).max(1), "{name}");
            let (mean, max) = pattern_error(&t, gray);
            // Subsampled chroma is replicated, not interpolated: at 1/8 size
            // one chroma sample covers 2x2 pixels of steep test gradients.
            // With 4:1:1 one chroma sample then covers 4 pixels of a row.
            let (mlim, xlim) = if name == "base411" {
                (12.0, 40)
            } else if sub {
                (5.0, 28)
            } else {
                (2.0, 6)
            };
            assert!(
                mean < mlim && max <= xlim,
                "{name} side {side}: mean {mean:.2} max {max}"
            );
        }
    }
}

#[test]
fn jpeg_cmyk() {
    // ImageMagick's naive CMYK of the pattern; converting back is exact up
    // to compression error.
    let img = decode(include_bytes!("../testdata/cmyk.jpg")).unwrap();
    let (mean, max) = pattern_error(&img, false);
    assert!(mean < 2.0 && max <= 12, "mean {mean:.2} max {max}");
}

#[test]
fn jpeg_unsupported() {
    assert!(decode(include_bytes!("../testdata/arith.jpg")).is_none());
    assert!(thumbnail(include_bytes!("../testdata/arith.jpg"), 8).is_none());
}

#[test]
fn rejects_oversized() {
    // JPEG claiming 17000 x 8.
    let mut j = include_bytes!("../testdata/base420.jpg").to_vec();
    let sof = j.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
    j[sof + 7..sof + 9].copy_from_slice(&17000u16.to_be_bytes());
    assert!(decode(&j).is_none());
    // JPEG claiming 12000 x 12000 (over 100 Mpixel).
    j[sof + 5..sof + 7].copy_from_slice(&12000u16.to_be_bytes());
    j[sof + 7..sof + 9].copy_from_slice(&12000u16.to_be_bytes());
    assert!(thumbnail(&j, 100).is_none());
    // PNG claiming 20000 x 1.
    let mut r = Rng(3);
    let (mut p, _) = random_png(&mut r, 4, 1, 6, 8, false);
    p[16..20].copy_from_slice(&20000u32.to_be_bytes());
    assert!(decode(&p).is_none());
    assert!(decode(b"GIF89a").is_none());
    assert!(decode(&[]).is_none());
    assert!(thumbnail(JPEGS[0].1, 0).is_none());
}

// ---------------------------------------------------------------------------
// Robustness

fn mutate(r: &mut Rng, src: &[u8]) -> Vec<u8> {
    let mut d = src.to_vec();
    for _ in 0..1 + r.below(4) {
        if d.is_empty() {
            break;
        }
        match r.below(6) {
            0 | 1 => {
                let k = r.below(d.len());
                d[k] ^= 1 << r.below(8);
            }
            2 => {
                let k = r.below(d.len());
                d[k] = r.next() as u8;
            }
            3 => d.truncate(r.below(d.len())),
            4 => {
                let k = r.below(d.len());
                let n = r.below(16).min(d.len() - k);
                d.drain(k..k + n);
            }
            _ => {
                let k = r.below(d.len());
                let v = [0xFF, 0x00, r.next() as u8][r.below(3)];
                d.insert(k, v);
            }
        }
    }
    d
}

fn fuzz_inputs() -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = JPEGS.iter().map(|j| j.1.to_vec()).collect();
    v.push(include_bytes!("../testdata/cmyk.jpg").to_vec());
    let mut r = Rng(77);
    for &(color, depth) in PNG_FORMATS {
        v.push(random_png(&mut r, 19, 7, color, depth, color % 2 == 0).0);
    }
    v
}

#[test]
fn truncated_never_panics() {
    for d in fuzz_inputs() {
        for n in 0..d.len() {
            let _ = decode(&d[..n]);
            let _ = thumbnail(&d[..n], 5);
        }
    }
}

#[test]
fn mutated_never_panics() {
    let mut r = Rng(2026);
    let inputs = fuzz_inputs();
    let mut decoded = 0;
    for i in 0..6000 {
        let d = mutate(&mut r, &inputs[i % inputs.len()]);
        if let Some(img) = decode(&d) {
            assert_eq!(img.pixels.len(), img.width as usize * img.height as usize);
            decoded += 1;
        }
        if let Some(img) = thumbnail(&d, 1 + (i % 40) as u32) {
            assert!(img.width.max(img.height) <= 1 + (i % 40) as u32);
        }
    }
    eprintln!("{decoded} of 6000 mutated inputs still decoded");
}

// ---------------------------------------------------------------------------
// Real files (run explicitly; see the crate notes)

/// Describes the frame type of a JPEG for failure reports.
fn jpeg_kind(d: &[u8]) -> String {
    let mut pos = 2;
    let mut adobe = None;
    while pos + 4 <= d.len() {
        if d[pos] != 0xFF {
            return "bad marker".into();
        }
        let m = d[pos + 1];
        let len = u16::from_be_bytes([d[pos + 2], d[pos + 3]]) as usize;
        if m == 0xEE && d.get(pos + 4..pos + 9) == Some(b"Adobe") {
            adobe = d.get(pos + 15).copied();
        }
        if (0xC0..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC {
            let s = &d[pos + 4..(pos + 2 + len).min(d.len())];
            return format!(
                "SOF{} precision {} {}x{} comps {} adobe {:?}",
                m - 0xC0,
                s.first().unwrap_or(&0),
                u16::from_be_bytes([s[3], s[4]]),
                u16::from_be_bytes([s[1], s[2]]),
                s.get(5).unwrap_or(&0),
                adobe
            );
        }
        pos += 2 + len;
    }
    "no SOF".into()
}

#[test]
#[ignore]
fn real_files() {
    let Ok(list) = std::env::var("FIMAGE_LIST") else {
        return;
    };
    let out = std::env::var("FIMAGE_OUT").ok();
    let list = std::fs::read_to_string(list).unwrap();
    let (mut ok, mut total, mut thumbs_written) = (0, 0, 0);
    let mut time = std::time::Duration::ZERO;
    for path in list.lines().filter(|l| !l.is_empty()) {
        let Ok(data) = std::fs::read(path) else {
            eprintln!("unreadable: {path}");
            continue;
        };
        total += 1;
        let t0 = std::time::Instant::now();
        let t = thumbnail(&data, 256);
        time += t0.elapsed();
        let full = decode(&data);
        match (&t, &full) {
            (Some(t), Some(f)) => {
                ok += 1;
                assert!(t.width.max(t.height) <= 256);
                assert!(t.width <= f.width && t.height <= f.height);
                if let Some(dir) = &out
                    && thumbs_written < 400
                {
                    write_png(&format!("{dir}/t{ok:03}.png"), t);
                    thumbs_written += 1;
                }
            }
            _ => {
                let kind = if data.starts_with(&[0xFF, 0xD8]) {
                    jpeg_kind(&data)
                } else {
                    format!("{:02x?}", &data[..data.len().min(16)])
                };
                eprintln!(
                    "FAIL thumb {} full {}: {path}: {kind}",
                    t.is_some(),
                    full.is_some()
                );
            }
        }
    }
    eprintln!("decoded {ok} of {total}; thumbnail(256) total {time:?}");
}

/// Compares full decodes against reference images (binary PPM or PAM,
/// e.g. from djpeg or ImageMagick), listed as "image<TAB>reference" lines.
#[test]
#[ignore]
fn compare_refs() {
    let Ok(list) = std::env::var("FIMAGE_REFS") else {
        return;
    };
    let list = std::fs::read_to_string(list).unwrap();
    for line in list.lines().filter(|l| !l.is_empty()) {
        let (src, rf) = line.split_once('\t').unwrap();
        let img = decode(&std::fs::read(src).unwrap());
        let Some(img) = img else {
            eprintln!("NODECODE {src}");
            continue;
        };
        let r = std::fs::read(rf).unwrap();
        let (w, h, ch, pix) = parse_pnm(&r);
        assert_eq!((w, h), (img.width, img.height), "{src}");
        let (mut sum, mut max, mut se) = (0u64, 0u32, 0f64);
        for i in 0..(w * h) as usize {
            let g = img.pixels[i];
            let got = [(g >> 16) as u8, (g >> 8) as u8, g as u8, (g >> 24) as u8];
            for c in 0..ch.min(4) {
                let want = pix[i * ch + c];
                let want = if ch == 1 { pix[i] } else { want };
                let d = (got[c] as i32 - want as i32).unsigned_abs();
                sum += d as u64;
                se += (d * d) as f64;
                max = max.max(d);
            }
        }
        let n = (w * h) as f64 * ch.min(4) as f64;
        let psnr = 10.0 * (255.0f64 * 255.0 / (se / n).max(1e-9)).log10();
        eprintln!(
            "{w}x{h} mean {:.3} max {max} psnr {psnr:.1} {src}",
            sum as f64 / n
        );
    }
}

fn parse_pnm(d: &[u8]) -> (u32, u32, usize, &[u8]) {
    // P6 (RGB), P5 (gray) or P7 (PAM).
    let mut fields = Vec::new();
    let mut pos = 2;
    let pam = &d[..2] == b"P7";
    let mut depth = if &d[..2] == b"P5" { 1 } else { 3 };
    let need = if pam { usize::MAX } else { 3 };
    while fields.len() < need {
        while d[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if d[pos] == b'#' {
            while d[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let start = pos;
        while !d[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let tok = std::str::from_utf8(&d[start..pos]).unwrap().to_string();
        if pam && tok == "ENDHDR" {
            break;
        }
        fields.push(tok);
    }
    pos += 1;
    if pam {
        let get = |k: &str| {
            fields
                .iter()
                .position(|f| f == k)
                .map(|i| fields[i + 1].parse::<u32>().unwrap())
                .unwrap()
        };
        depth = get("DEPTH") as usize;
        return (get("WIDTH"), get("HEIGHT"), depth, &d[pos..]);
    }
    (
        fields[0].parse().unwrap(),
        fields[1].parse().unwrap(),
        depth,
        &d[pos..],
    )
}

#[test]
#[ignore]
fn bench() {
    let Ok(path) = std::env::var("FIMAGE_BENCH") else {
        return;
    };
    for p in path.split(':') {
        let data = std::fs::read(p).unwrap();
        let mut times = Vec::new();
        let mut size = (0, 0);
        for _ in 0..15 {
            let t0 = std::time::Instant::now();
            let t = thumbnail(&data, 256).unwrap();
            times.push(t0.elapsed());
            size = (t.width, t.height);
        }
        times.sort();
        let t0 = std::time::Instant::now();
        let full = decode(&data).unwrap();
        let tf = t0.elapsed();
        eprintln!(
            "{}x{} -> {}x{}: thumbnail median {:?} min {:?}; full decode {:?}; {p}",
            full.width, full.height, size.0, size.1, times[7], times[0], tf
        );
    }
}

/// Mutates real files (paths in the file named by FIMAGE_FUZZ) and checks
/// that decoding never panics. Best run without --release, so arithmetic
/// overflow is checked too.
#[test]
#[ignore]
fn fuzz_real() {
    let Ok(list) = std::env::var("FIMAGE_FUZZ") else {
        return;
    };
    let per: usize = std::env::var("FIMAGE_FUZZ_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(100);
    let list = std::fs::read_to_string(list).unwrap();
    let mut r = Rng(42);
    let (mut runs, mut decoded) = (0, 0);
    for path in list.lines().filter(|l| !l.is_empty()) {
        let data = std::fs::read(path).unwrap();
        for _ in 0..per {
            let d = mutate(&mut r, &data);
            runs += 1;
            decoded += thumbnail(&d, 64).is_some() as usize;
        }
        // Truncations at a spread of lengths.
        for i in 1..20 {
            let _ = thumbnail(&data[..data.len() * i / 20], 64);
        }
    }
    eprintln!("{decoded} of {runs} mutated real files still decoded");
}
