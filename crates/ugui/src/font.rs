// SPDX-License-Identifier: GPL-3.0-only
//! TrueType font parsing and anti-aliased glyph rasterization.
//!
//! Supports TrueType outlines (`glyf`/`loca`, simple and composite
//! glyphs), character maps of format 4 and 12, horizontal metrics from
//! `hhea`/`hmtx` and pair kerning from the legacy `kern` table
//! (format 0). Fonts with CFF outlines are rejected. No hinting is
//! applied: outlines are scaled, flattened into line segments and
//! rendered with an exact-area coverage accumulator (nonzero winding).
//!
//! Every read is bounds checked, so malformed fonts yield `None`,
//! glyph index 0 or empty bitmaps rather than panics.

use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------
// Big-endian reading helpers. All return None when out of range.

fn rd_u8(d: &[u8], o: usize) -> Option<u8> {
    d.get(o).copied()
}

fn rd_u16(d: &[u8], o: usize) -> Option<u16> {
    let b = d.get(o..o.checked_add(2)?)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

fn rd_i16(d: &[u8], o: usize) -> Option<i16> {
    rd_u16(d, o).map(|v| v as i16)
}

fn rd_u32(d: &[u8], o: usize) -> Option<u32> {
    let b = d.get(o..o.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// A 2.14 fixed point number as used in composite glyph transforms.
fn f2dot14(v: i16) -> f32 {
    v as f32 / 16384.0
}

/// Byte range of a table within the font data.
#[derive(Clone, Copy, Debug, Default)]
struct Span {
    start: usize,
    end: usize,
}

/// Upper bound on outline points (and composite components) processed
/// for one glyph, to bound work on malicious composite nesting.
const POINT_BUDGET: usize = 1 << 17;
/// Maximum nesting depth of composite glyphs.
const MAX_DEPTH: u32 = 8;
/// Maximum flattening error, in pixels.
const FLATTEN_TOLERANCE: f32 = 0.05;
/// Largest bitmap side length produced by the rasterizer.
const MAX_BITMAP_SIDE: usize = 4096;

/// A parsed TrueType font. Owns the font file's bytes.
pub struct Font {
    data: Vec<u8>,
    glyf: Span,
    loca: Span,
    hmtx: Span,
    /// The chosen cmap subtable: its start (the end is the cmap table's
    /// end) and its format (4 or 12).
    cmap: Option<(Span, u16)>,
    /// Format 0 kern subtables: start of the pair array and pair count.
    kern: Vec<(usize, usize)>,
    num_glyphs: u16,
    units_per_em: u16,
    loca_long: bool,
    ascender: i16,
    descender: i16,
    line_gap: i16,
    num_hmetrics: u16,
}

/// An anti-aliased glyph image.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GlyphBitmap {
    pub width: u32,
    pub height: u32,
    /// Horizontal offset of the bitmap's left column from the pen position.
    pub left: i32,
    /// Number of pixels the bitmap's first row lies above the baseline.
    pub top: i32,
    /// Row-major coverage, `width * height` values, 0 (empty) to 255 (full).
    pub coverage: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
struct Pt {
    x: f32,
    y: f32,
    on: bool,
}

/// A glyph outline in font units: points plus the exclusive end index
/// of each contour.
#[derive(Default)]
struct Outline {
    pts: Vec<Pt>,
    ends: Vec<usize>,
}

impl Font {
    /// Parses a TrueType font (`00 01 00 00` or `true`) or the first font
    /// of a TrueType collection. Returns `None` for CFF-flavoured
    /// OpenType fonts and for data that is not a usable font.
    pub fn from_bytes(data: Vec<u8>) -> Option<Font> {
        let d = &data[..];
        let mut base = 0usize;
        if d.get(0..4)? == b"ttcf" {
            if rd_u32(d, 8)? == 0 {
                return None;
            }
            base = rd_u32(d, 12)? as usize;
        }
        let tag = d.get(base..base.checked_add(4)?)?;
        if tag != [0, 1, 0, 0] && tag != b"true" {
            return None;
        }
        let num_tables = rd_u16(d, base + 4)? as usize;
        let find = |want: &[u8; 4]| -> Option<Span> {
            for i in 0..num_tables {
                let rec = base + 12 + 16 * i;
                if d.get(rec..rec + 4)? == want {
                    let start = rd_u32(d, rec + 8)? as usize;
                    let len = rd_u32(d, rec + 12)? as usize;
                    let end = start.checked_add(len)?;
                    if end > d.len() {
                        return None;
                    }
                    return Some(Span { start, end });
                }
            }
            None
        };
        let head = find(b"head")?;
        let hhea = find(b"hhea")?;
        let maxp = find(b"maxp")?;
        let hmtx = find(b"hmtx")?;
        let loca = find(b"loca")?;
        let glyf = find(b"glyf")?;
        let cmap_t = find(b"cmap");
        let kern_t = find(b"kern");

        let head_d = &d[head.start..head.end];
        let units_per_em = rd_u16(head_d, 18)?;
        if units_per_em == 0 {
            return None;
        }
        let loca_long = rd_i16(head_d, 50)? != 0;
        let num_glyphs = rd_u16(&d[maxp.start..maxp.end], 4)?;
        let hhea_d = &d[hhea.start..hhea.end];
        let ascender = rd_i16(hhea_d, 4)?;
        let descender = rd_i16(hhea_d, 6)?;
        let line_gap = rd_i16(hhea_d, 8)?;
        let num_hmetrics = rd_u16(hhea_d, 34)?;

        let cmap = cmap_t.and_then(|t| {
            choose_cmap(&d[t.start..t.end]).map(|(off, fmt)| {
                (
                    Span {
                        start: t.start + off,
                        end: t.end,
                    },
                    fmt,
                )
            })
        });
        let kern = kern_t.map(|t| parse_kern(d, t)).unwrap_or_default();

        Some(Font {
            glyf,
            loca,
            hmtx,
            cmap,
            kern,
            num_glyphs,
            units_per_em,
            loca_long,
            ascender,
            descender,
            line_gap,
            num_hmetrics,
            data,
        })
    }

    /// Reads and parses a font file.
    pub fn load_path(path: &Path) -> Option<Font> {
        Font::from_bytes(std::fs::read(path).ok()?)
    }

    fn table(&self, s: Span) -> &[u8] {
        self.data.get(s.start..s.end).unwrap_or(&[])
    }

    /// Number of glyphs in the font.
    pub fn num_glyphs(&self) -> u16 {
        self.num_glyphs
    }

    /// Glyph index for a character, or 0 (the missing glyph) if the font
    /// does not map it.
    pub fn glyph_index(&self, c: char) -> u16 {
        let Some((span, fmt)) = self.cmap else {
            return 0;
        };
        let s = self.table(span);
        let g = match fmt {
            4 => cmap4_lookup(s, c as u32),
            12 => cmap12_lookup(s, c as u32),
            _ => None,
        }
        .unwrap_or(0);
        if g < self.num_glyphs { g } else { 0 }
    }

    /// True if the font maps `c` to a glyph other than the missing glyph.
    pub fn has_glyph(&self, c: char) -> bool {
        self.glyph_index(c) != 0
    }

    pub fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    fn scale(&self, px: f32) -> f32 {
        px / self.units_per_em as f32
    }

    /// Distance from the baseline to the top of the line, in pixels.
    pub fn ascent(&self, px: f32) -> f32 {
        self.ascender as f32 * self.scale(px)
    }

    /// Distance from the baseline to the bottom of the line, in pixels
    /// (normally negative).
    pub fn descent(&self, px: f32) -> f32 {
        self.descender as f32 * self.scale(px)
    }

    /// Extra spacing between lines, in pixels.
    pub fn line_gap(&self, px: f32) -> f32 {
        self.line_gap as f32 * self.scale(px)
    }

    /// Baseline-to-baseline distance: ascent - descent + line gap.
    pub fn line_height(&self, px: f32) -> f32 {
        self.ascent(px) - self.descent(px) + self.line_gap(px)
    }

    /// Horizontal advance of a glyph, in pixels.
    pub fn advance(&self, glyph: u16, px: f32) -> f32 {
        if self.num_hmetrics == 0 {
            return 0.0;
        }
        let i = glyph.min(self.num_hmetrics - 1) as usize;
        let units = rd_u16(self.table(self.hmtx), 4 * i).unwrap_or(0);
        units as f32 * self.scale(px)
    }

    /// Kerning adjustment between two glyphs, in pixels, from the legacy
    /// `kern` table (format 0 subtables only).
    pub fn kern(&self, left: u16, right: u16, px: f32) -> f32 {
        if self.kern.is_empty() {
            return 0.0;
        }
        let key = (left as u32) << 16 | right as u32;
        let mut total = 0i32;
        for &(pairs, n) in &self.kern {
            let (mut lo, mut hi) = (0usize, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                let p = pairs + 6 * mid;
                let Some(k) = rd_u32(&self.data, p) else {
                    break;
                };
                if k < key {
                    lo = mid + 1;
                } else if k > key {
                    hi = mid;
                } else {
                    total += rd_i16(&self.data, p + 4).unwrap_or(0) as i32;
                    break;
                }
            }
        }
        total as f32 * self.scale(px)
    }

    /// Byte range of a glyph's data in the font, or None for an empty
    /// or invalid glyph.
    fn glyph_span(&self, g: u16) -> Option<Span> {
        if g >= self.num_glyphs {
            return None;
        }
        let loca = self.table(self.loca);
        let g = g as usize;
        let (s, e) = if self.loca_long {
            (
                rd_u32(loca, 4 * g)? as usize,
                rd_u32(loca, 4 * g + 4)? as usize,
            )
        } else {
            (
                2 * rd_u16(loca, 2 * g)? as usize,
                2 * rd_u16(loca, 2 * g + 2)? as usize,
            )
        };
        if s >= e || e > self.glyf.end - self.glyf.start {
            return None;
        }
        Some(Span {
            start: self.glyf.start + s,
            end: self.glyf.start + e,
        })
    }

    /// Appends the outline of glyph `g` to `out`. Returns None for
    /// malformed data. An empty glyph adds nothing.
    fn load_glyph(&self, g: u16, depth: u32, out: &mut Outline, budget: &mut usize) -> Option<()> {
        let Some(span) = self.glyph_span(g) else {
            return Some(());
        };
        let d = self.table(span);
        let nc = rd_i16(d, 0)?;
        if nc >= 0 {
            load_simple(d, nc as usize, out, budget)
        } else {
            self.load_composite(d, depth, out, budget)
        }
    }

    fn load_composite(
        &self,
        d: &[u8],
        depth: u32,
        out: &mut Outline,
        budget: &mut usize,
    ) -> Option<()> {
        const ARG_WORDS: u16 = 0x1;
        const ARGS_XY: u16 = 0x2;
        const HAVE_SCALE: u16 = 0x8;
        const MORE: u16 = 0x20;
        const XY_SCALE: u16 = 0x40;
        const TWO_BY_TWO: u16 = 0x80;
        const SCALED_OFFSET: u16 = 0x800;
        const UNSCALED_OFFSET: u16 = 0x1000;

        if depth >= MAX_DEPTH {
            return None;
        }
        let glyph_base = out.pts.len();
        let mut p = 10;
        loop {
            *budget = budget.checked_sub(1)?;
            let flags = rd_u16(d, p)?;
            let gi = rd_u16(d, p + 2)?;
            p += 4;
            let (a1, a2): (i32, i32) = match (flags & ARG_WORDS != 0, flags & ARGS_XY != 0) {
                (true, true) => (rd_i16(d, p)? as i32, rd_i16(d, p + 2)? as i32),
                (true, false) => (rd_u16(d, p)? as i32, rd_u16(d, p + 2)? as i32),
                (false, true) => (rd_u8(d, p)? as i8 as i32, rd_u8(d, p + 1)? as i8 as i32),
                (false, false) => (rd_u8(d, p)? as i32, rd_u8(d, p + 1)? as i32),
            };
            p += if flags & ARG_WORDS != 0 { 4 } else { 2 };
            // Transform: x' = a*x + c*y, y' = b*x + d*y.
            let (mut a, mut b, mut c, mut dd) = (1.0f32, 0.0f32, 0.0f32, 1.0f32);
            if flags & HAVE_SCALE != 0 {
                a = f2dot14(rd_i16(d, p)?);
                dd = a;
                p += 2;
            } else if flags & XY_SCALE != 0 {
                a = f2dot14(rd_i16(d, p)?);
                dd = f2dot14(rd_i16(d, p + 2)?);
                p += 4;
            } else if flags & TWO_BY_TWO != 0 {
                a = f2dot14(rd_i16(d, p)?);
                b = f2dot14(rd_i16(d, p + 2)?);
                c = f2dot14(rd_i16(d, p + 4)?);
                dd = f2dot14(rd_i16(d, p + 6)?);
                p += 8;
            }

            let mut comp = Outline::default();
            self.load_glyph(gi, depth + 1, &mut comp, budget)?;
            for q in &mut comp.pts {
                let (x, y) = (q.x, q.y);
                q.x = a * x + c * y;
                q.y = b * x + dd * y;
            }
            let (ox, oy) = if flags & ARGS_XY != 0 {
                let (e, f) = (a1 as f32, a2 as f32);
                if flags & SCALED_OFFSET != 0 && flags & UNSCALED_OFFSET == 0 {
                    (a * e + c * f, b * e + dd * f)
                } else {
                    (e, f)
                }
            } else {
                // Point matching: align a point of the component with a
                // point of the glyph assembled so far.
                let parent = out.pts.get(glyph_base + a1 as usize);
                let child = comp.pts.get(a2 as usize);
                match (parent, child) {
                    (Some(pp), Some(cp)) => (pp.x - cp.x, pp.y - cp.y),
                    _ => (0.0, 0.0),
                }
            };
            let shift = out.pts.len();
            out.pts.extend(comp.pts.iter().map(|q| Pt {
                x: q.x + ox,
                y: q.y + oy,
                on: q.on,
            }));
            out.ends.extend(comp.ends.iter().map(|e| e + shift));
            if flags & MORE == 0 {
                return Some(());
            }
        }
    }

    /// Renders a glyph at `px` pixels per em. `subpixel_x` (0..1) shifts
    /// the outline right by that fraction of a pixel before rendering.
    /// Returns an empty bitmap for glyphs without an outline.
    pub fn rasterize(&self, glyph: u16, px: f32, subpixel_x: f32) -> GlyphBitmap {
        let mut bm = GlyphBitmap::default();
        if !(px > 0.0 && px <= MAX_BITMAP_SIDE as f32) {
            return bm;
        }
        let sx = if subpixel_x.is_finite() {
            subpixel_x.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut ol = Outline::default();
        let mut budget = POINT_BUDGET;
        if self.load_glyph(glyph, 0, &mut ol, &mut budget).is_none() || ol.pts.is_empty() {
            return bm;
        }
        let scale = self.scale(px);
        let mut fl = Flattener {
            lines: Vec::with_capacity(ol.pts.len() * 2),
            tmp: Vec::new(),
        };
        let mut start = 0;
        for &end in &ol.ends {
            if end <= start || end > ol.pts.len() {
                start = end.max(start);
                continue;
            }
            fl.tmp.clear();
            fl.tmp.extend(ol.pts[start..end].iter().map(|q| Pt {
                x: q.x * scale + sx,
                y: -q.y * scale,
                on: q.on,
            }));
            fl.contour();
            start = end;
        }
        if fl.lines.is_empty() {
            return bm;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for l in &fl.lines {
            x0 = x0.min(l[0]).min(l[2]);
            x1 = x1.max(l[0]).max(l[2]);
            y0 = y0.min(l[1]).min(l[3]);
            y1 = y1.max(l[1]).max(l[3]);
        }
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
            return bm;
        }
        let (left, top_y) = (x0.floor(), y0.floor());
        let w = (x1.ceil() - left) as usize;
        let h = (y1.ceil() - top_y) as usize;
        if w == 0 || h == 0 || w > MAX_BITMAP_SIDE || h > MAX_BITMAP_SIDE {
            return bm;
        }
        bm.left = left as i32;
        bm.top = -(top_y as i32);
        bm.width = w as u32;
        bm.height = h as u32;
        bm.coverage = render_lines(&fl.lines, left, top_y, w, h);
        bm
    }
}

/// Picks the best cmap subtable: returns its offset within the cmap
/// table and its format.
fn choose_cmap(t: &[u8]) -> Option<(usize, u16)> {
    let n = rd_u16(t, 2)? as usize;
    let mut best: Option<(u32, usize, u16)> = None;
    for i in 0..n {
        let rec = 4 + 8 * i;
        let (Some(pid), Some(eid), Some(off)) =
            (rd_u16(t, rec), rd_u16(t, rec + 2), rd_u32(t, rec + 4))
        else {
            break;
        };
        let off = off as usize;
        let Some(fmt) = rd_u16(t, off) else { continue };
        let score = match (pid, eid, fmt) {
            (3, 10, 12) => 50,
            (3, 1, 4) | (3, 1, 12) => 40,
            (0, _, 12) => 30,
            (0, _, 4) => 20,
            (3, 0, 4) => 10,
            _ => continue,
        };
        if best.is_none_or(|b| score > b.0) {
            best = Some((score, off, fmt));
        }
    }
    best.map(|(_, off, fmt)| (off, fmt))
}

fn cmap4_lookup(s: &[u8], c: u32) -> Option<u16> {
    if c > 0xFFFF {
        return None;
    }
    let seg_x2 = rd_u16(s, 6)? as usize;
    let segs = seg_x2 / 2;
    let ends = 14;
    let starts = ends + seg_x2 + 2;
    let deltas = starts + seg_x2;
    let ranges = deltas + seg_x2;
    let (mut lo, mut hi) = (0usize, segs);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if (rd_u16(s, ends + 2 * mid)? as u32) < c {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo == segs {
        return None;
    }
    let i = lo;
    let start = rd_u16(s, starts + 2 * i)? as u32;
    if c < start {
        return None;
    }
    let delta = rd_u16(s, deltas + 2 * i)?;
    let ro = rd_u16(s, ranges + 2 * i)? as usize;
    if ro == 0 {
        return Some((c as u16).wrapping_add(delta));
    }
    let addr = ranges + 2 * i + ro + 2 * (c - start) as usize;
    let g = rd_u16(s, addr)?;
    if g == 0 {
        return None;
    }
    Some(g.wrapping_add(delta))
}

fn cmap12_lookup(s: &[u8], c: u32) -> Option<u16> {
    let n = rd_u32(s, 12)? as usize;
    let n = n.min(s.len().saturating_sub(16) / 12);
    let (mut lo, mut hi) = (0usize, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let g = 16 + 12 * mid;
        let start = rd_u32(s, g)?;
        let end = rd_u32(s, g + 4)?;
        if c < start {
            hi = mid;
        } else if c > end {
            lo = mid + 1;
        } else {
            let gid = rd_u32(s, g + 8)?.checked_add(c - start)?;
            return u16::try_from(gid).ok();
        }
    }
    None
}

/// Collects horizontal format 0 subtables of a Microsoft-style `kern`
/// table (version 0). Apple's version 1 tables are ignored.
fn parse_kern(d: &[u8], t: Span) -> Vec<(usize, usize)> {
    let mut v = Vec::new();
    let k = &d[t.start..t.end];
    if rd_u16(k, 0) != Some(0) {
        return v;
    }
    let n = rd_u16(k, 2).unwrap_or(0);
    let mut off = 4usize;
    for _ in 0..n {
        let (Some(len), Some(cov)) = (rd_u16(k, off + 2), rd_u16(k, off + 4)) else {
            break;
        };
        // Format 0, horizontal, not minimum, not cross-stream, not override.
        if cov >> 8 == 0
            && cov & 0x0F == 0x01
            && let Some(np) = rd_u16(k, off + 6)
        {
            let pairs = off + 14;
            let avail = k.len().saturating_sub(pairs) / 6;
            v.push((t.start + pairs, (np as usize).min(avail)));
        }
        if len < 6 {
            break;
        }
        off += len as usize;
    }
    v
}

fn load_simple(d: &[u8], nc: usize, out: &mut Outline, budget: &mut usize) -> Option<()> {
    const ON: u8 = 0x01;
    const X_SHORT: u8 = 0x02;
    const Y_SHORT: u8 = 0x04;
    const REPEAT: u8 = 0x08;
    const X_SAME: u8 = 0x10;
    const Y_SAME: u8 = 0x20;

    if nc == 0 {
        return Some(());
    }
    let mut p = 10;
    let base = out.pts.len();
    let mut ends = Vec::with_capacity(nc);
    let mut prev: i32 = -1;
    for _ in 0..nc {
        let e = rd_u16(d, p)? as i32;
        if e < prev {
            return None;
        }
        prev = e;
        ends.push(e as usize + 1);
        p += 2;
    }
    let npts = prev as usize + 1;
    *budget = budget.checked_sub(npts)?;
    let il = rd_u16(d, p)? as usize;
    p += 2 + il;

    let mut flags = Vec::with_capacity(npts);
    while flags.len() < npts {
        let f = rd_u8(d, p)?;
        p += 1;
        flags.push(f);
        if f & REPEAT != 0 {
            let r = rd_u8(d, p)? as usize;
            p += 1;
            let r = r.min(npts - flags.len());
            flags.extend(std::iter::repeat_n(f, r));
        }
    }

    out.pts.reserve(npts);
    let mut x = 0i32;
    for &f in &flags {
        if f & X_SHORT != 0 {
            let v = rd_u8(d, p)? as i32;
            p += 1;
            x = x.wrapping_add(if f & X_SAME != 0 { v } else { -v });
        } else if f & X_SAME == 0 {
            x = x.wrapping_add(rd_i16(d, p)? as i32);
            p += 2;
        }
        out.pts.push(Pt {
            x: x as f32,
            y: 0.0,
            on: f & ON != 0,
        });
    }
    let mut y = 0i32;
    for (i, &f) in flags.iter().enumerate() {
        if f & Y_SHORT != 0 {
            let v = rd_u8(d, p)? as i32;
            p += 1;
            y = y.wrapping_add(if f & Y_SAME != 0 { v } else { -v });
        } else if f & Y_SAME == 0 {
            y = y.wrapping_add(rd_i16(d, p)? as i32);
            p += 2;
        }
        out.pts[base + i].y = y as f32;
    }
    out.ends.extend(ends.iter().map(|e| e + base));
    Some(())
}

/// Turns contours of quadratic B-splines (in pixel space) into line
/// segments `[x0, y0, x1, y1]`.
struct Flattener {
    lines: Vec<[f32; 4]>,
    tmp: Vec<Pt>,
}

impl Flattener {
    fn line(&mut self, a: (f32, f32), b: (f32, f32)) {
        if a.1 != b.1 || a.0 != b.0 {
            self.lines.push([a.0, a.1, b.0, b.1]);
        }
    }

    fn quad(&mut self, a: (f32, f32), c: (f32, f32), b: (f32, f32)) {
        // The deviation of a chord spanning parameter step 1/n from the
        // curve is at most |a - 2c + b| / (4 n^2).
        let ddx = a.0 - 2.0 * c.0 + b.0;
        let ddy = a.1 - 2.0 * c.1 + b.1;
        let dd = (ddx * ddx + ddy * ddy).sqrt();
        let n = (dd / (4.0 * FLATTEN_TOLERANCE)).sqrt().ceil();
        let n = if n.is_finite() {
            (n as usize).clamp(1, 64)
        } else {
            1
        };
        if n == 1 {
            self.line(a, b);
            return;
        }
        let step = 1.0 / n as f32;
        let mut prev = a;
        for i in 1..n {
            let t = i as f32 * step;
            let u = 1.0 - t;
            let p = (
                u * u * a.0 + 2.0 * u * t * c.0 + t * t * b.0,
                u * u * a.1 + 2.0 * u * t * c.1 + t * t * b.1,
            );
            self.line(prev, p);
            prev = p;
        }
        self.line(prev, b);
    }

    /// Flattens the closed contour held in `self.tmp`.
    fn contour(&mut self) {
        let pts = std::mem::take(&mut self.tmp);
        let n = pts.len();
        if n >= 2 {
            let mid = |p: Pt, q: Pt| ((p.x + q.x) * 0.5, (p.y + q.y) * 0.5);
            // Start at an on-curve point; with none, at the implied
            // on-curve point between the first two control points.
            let (start_idx, start) = match pts.iter().position(|p| p.on) {
                Some(i) => (i, (pts[i].x, pts[i].y)),
                None => (0, mid(pts[0], pts[1])),
            };
            let mut cur = start;
            let mut ctrl: Option<Pt> = None;
            for k in 1..=n {
                let p = pts[(start_idx + k) % n];
                if p.on {
                    match ctrl {
                        Some(c) => self.quad(cur, (c.x, c.y), (p.x, p.y)),
                        None => self.line(cur, (p.x, p.y)),
                    }
                    cur = (p.x, p.y);
                    ctrl = None;
                } else {
                    if let Some(c) = ctrl {
                        let m = mid(c, p);
                        self.quad(cur, (c.x, c.y), m);
                        cur = m;
                    }
                    ctrl = Some(p);
                }
            }
            match ctrl {
                Some(c) => self.quad(cur, (c.x, c.y), start),
                None => self.line(cur, start),
            }
        }
        self.tmp = pts;
    }
}

/// Renders line segments (pixel coordinates, y down) into a coverage
/// bitmap whose top-left pixel corner is at (`ox`, `oy`).
///
/// Each segment deposits, per pixel row it crosses, its signed height
/// into the cells it passes through, split by how much of each cell
/// lies to the right of the segment; everything further right receives
/// the full height through a running sum along the row. The absolute
/// value of that sum, clamped to 1, is the pixel's coverage.
fn render_lines(lines: &[[f32; 4]], ox: f32, oy: f32, w: usize, h: usize) -> Vec<u8> {
    let stride = w + 2;
    let mut acc = vec![0f32; stride * h];
    let (wf, hf) = (w as f32, h as f32);
    for l in lines {
        let (mut x0, mut y0, mut x1, mut y1) = (l[0] - ox, l[1] - oy, l[2] - ox, l[3] - oy);
        if y0 == y1 {
            continue;
        }
        let dir = if y0 < y1 {
            1.0
        } else {
            std::mem::swap(&mut x0, &mut x1);
            std::mem::swap(&mut y0, &mut y1);
            -1.0
        };
        let dxdy = (x1 - x0) / (y1 - y0);
        let ys = y0.max(0.0);
        let ye = y1.min(hf);
        if ys >= ye || ys.is_nan() {
            continue;
        }
        let mut row = ys as usize;
        while row < h && (row as f32) < ye {
            let ra = (row as f32).max(ys);
            let rb = ((row + 1) as f32).min(ye);
            if rb > ra {
                let dy = (rb - ra) * dir;
                let xa = (x0 + (ra - y0) * dxdy).clamp(0.0, wf);
                let xb = (x0 + (rb - y0) * dxdy).clamp(0.0, wf);
                accumulate(&mut acc[row * stride..(row + 1) * stride], xa, xb, dy);
            }
            row += 1;
        }
    }
    let mut cov = Vec::with_capacity(w * h);
    for r in 0..h {
        let mut sum = 0f32;
        for &a in &acc[r * stride..r * stride + w] {
            sum += a;
            let v = sum.abs().min(1.0);
            cov.push((v * 255.0 + 0.5) as u8);
        }
    }
    cov
}

/// Deposits a segment crossing one pixel row, from x `xa` to `xb`
/// (both within 0..=width), with signed height `dy`.
fn accumulate(row: &mut [f32], xa: f32, xb: f32, dy: f32) {
    let (xl, xr) = if xa < xb { (xa, xb) } else { (xb, xa) };
    let last = row.len() - 2;
    let c0 = (xl as usize).min(last);
    let c1 = (xr as usize).min(last);
    if c0 == c1 || xr - xl < 1e-6 {
        let m = ((xl + xr) * 0.5 - c0 as f32).clamp(0.0, 1.0);
        row[c0] += dy * (1.0 - m);
        row[c0 + 1] += dy * m;
        return;
    }
    let k = dy / (xr - xl);
    let mut x = xl;
    for c in c0..=c1 {
        let nx = ((c + 1) as f32).min(xr);
        if nx > x {
            let hgt = (nx - x) * k;
            let m = (x + nx) * 0.5 - c as f32;
            row[c] += hgt * (1.0 - m);
            row[c + 1] += hgt * m;
        }
        x = nx;
    }
}

/// Finds a font file by file name (e.g. "DejaVuSans.ttf") in
/// `~/.local/share/fonts` and `/usr/share/fonts`, searched recursively
/// for `*.ttf` and `*.ttc` files. Names are tried in the order given;
/// for each, an exact match is preferred over a case-insensitive one.
/// Returns the first match.
pub fn find_font_file(file_names: &[&str]) -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".local/share/fonts"));
    }
    roots.push(PathBuf::from("/usr/share/fonts"));
    let mut found = Vec::new();
    for r in &roots {
        scan_fonts(r, 0, &mut found);
    }
    for name in file_names {
        let exact = found
            .iter()
            .find(|p| p.file_name().is_some_and(|f| f == *name));
        let fold = || {
            found.iter().find(|p| {
                p.file_name()
                    .and_then(|f| f.to_str())
                    .is_some_and(|f| f.eq_ignore_ascii_case(name))
            })
        };
        if let Some(p) = exact.or_else(fold) {
            return Some(p.clone());
        }
    }
    None
}

fn scan_fonts(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    if depth > 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            scan_fonts(&p, depth + 1, out);
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("ttc"))
        {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEJAVU: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
    const DEJAVU_BOLD: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf";
    const NOTO: &str = "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf";
    const SHORT_LOCA: &str = "/usr/share/fonts/truetype/noto/NotoMono-Regular.ttf";

    fn load(p: &str) -> Option<Font> {
        let f = Font::load_path(Path::new(p));
        if f.is_none() {
            eprintln!("skipping: {p} not available");
        }
        f
    }

    #[test]
    fn dejavu_metrics() {
        let Some(f) = load(DEJAVU) else { return };
        assert_eq!(f.units_per_em(), 2048);
        assert_eq!(f.ascent(2048.0), 1901.0);
        assert_eq!(f.descent(2048.0), -483.0);
        assert_eq!(f.line_gap(2048.0), 0.0);
        let a = f.glyph_index('A');
        assert!(a != 0);
        assert_eq!(f.advance(a, 2048.0), 1401.0);
        let sp = f.glyph_index(' ');
        assert_eq!(f.advance(sp, 2048.0), 651.0);
        // Pairs such as "AV" and "To" kern inwards.
        let v = f.glyph_index('V');
        assert!(f.kern(a, v, 14.0) < 0.0);
        assert_eq!(f.kern(sp, sp, 14.0), 0.0);
    }

    #[test]
    fn cmap_lookups() {
        let Some(f) = load(DEJAVU) else { return };
        for c in ['A', 'g', '@', 'é', 'Ö', 'ß', 'Ж', '€', '→'] {
            assert!(f.has_glyph(c), "{c}");
        }
        assert_ne!(f.glyph_index('a'), f.glyph_index('b'));
        assert_eq!(f.glyph_index('\u{E000}'), 0);
        assert_eq!(f.glyph_index('\u{10FFFD}'), 0);
        assert!(!f.has_glyph('\u{1F600}') || f.glyph_index('\u{1F600}') != 0);
        let Some(n) = load(NOTO) else { return };
        assert!(n.has_glyph('A') && n.has_glyph('é'));
        assert!(!n.has_glyph('\u{4E2D}'));
    }

    fn ink(b: &GlyphBitmap) -> f32 {
        b.coverage.iter().map(|&c| c as f32 / 255.0).sum()
    }

    #[test]
    fn plausible_bitmaps() {
        let Some(f) = load(DEJAVU) else { return };
        let px = 14.0;
        let asc = f.ascent(px);
        for c in ['A', 'g', '@', 'é'] {
            let b = f.rasterize(f.glyph_index(c), px, 0.0);
            assert_eq!(b.coverage.len(), (b.width * b.height) as usize);
            assert!(b.width >= 5 && b.width <= 14, "{c}: {b:?}");
            assert!(b.height >= 7 && b.height <= 16, "{c}");
            assert!(b.top as f32 <= asc.ceil() + 1.0);
            let area = ink(&b) / (b.width * b.height) as f32;
            assert!(area > 0.15 && area < 0.75, "{c}: {area}");
            assert!(b.coverage.iter().any(|&v| v >= 200), "{c}");
            assert!(
                b.coverage.iter().any(|&v| v > 0 && v < 255),
                "{c} not antialiased"
            );
        }
        let a = f.rasterize(f.glyph_index('A'), px, 0.0);
        assert_eq!(a.top, 11); // cap height 1493/2048*14 = 10.2
        assert!(a.left >= 0 && a.left <= 1);
        // 'g' descends below the baseline, 'é' rises above the x-height.
        let g = f.rasterize(f.glyph_index('g'), px, 0.0);
        assert!(g.top - g.height as i32 <= -3);
        let e = f.rasterize(f.glyph_index('é'), px, 0.0);
        let plain = f.rasterize(f.glyph_index('e'), px, 0.0);
        assert!(e.top >= plain.top + 2);
        assert!(ink(&e) > ink(&plain));
        // A space has no outline.
        let s = f.rasterize(f.glyph_index(' '), px, 0.0);
        assert_eq!((s.width, s.height, s.coverage.len()), (0, 0, 0));
    }

    #[test]
    fn coverage_is_exact_for_a_box() {
        // The ink of any glyph should equal its outline area; check with
        // 'l' / 'I' style stems by comparing subpixel shifts.
        let Some(f) = load(DEJAVU) else { return };
        let g = f.glyph_index('I');
        let a = f.rasterize(g, 20.0, 0.0);
        let b = f.rasterize(g, 20.0, 0.37);
        assert!((ink(&a) - ink(&b)).abs() < 0.5, "{} {}", ink(&a), ink(&b));
        // DejaVu 'I' is a 201 x 1493 unit rectangle.
        let s = 20.0 / 2048.0;
        let expect = 201.0 * s * 1493.0 * s;
        assert!((ink(&a) - expect).abs() < 0.3, "{} vs {expect}", ink(&a));
    }

    #[test]
    fn bold_is_heavier() {
        let (Some(r), Some(b)) = (load(DEJAVU), load(DEJAVU_BOLD)) else {
            return;
        };
        let ir = ink(&r.rasterize(r.glyph_index('H'), 14.0, 0.0));
        let ib = ink(&b.rasterize(b.glyph_index('H'), 14.0, 0.0));
        assert!(ib > ir * 1.2);
    }

    #[test]
    fn noto_renders() {
        let Some(f) = load(NOTO) else { return };
        assert!(f.units_per_em() > 0);
        assert!(f.ascent(14.0) > 0.0 && f.descent(14.0) < 0.0);
        for c in ['A', 'g', '@', 'é'] {
            let b = f.rasterize(f.glyph_index(c), 14.0, 0.5);
            assert!(b.width > 2 && b.height > 5 && ink(&b) > 5.0, "{c}");
        }
    }

    #[test]
    fn short_loca_font() {
        // NotoMono-Regular uses the short loca format.
        let Some(f) = load(SHORT_LOCA) else { return };
        assert!(!f.loca_long);
        for c in ['A', 'g', '@', 'é'] {
            let b = f.rasterize(f.glyph_index(c), 14.0, 0.0);
            assert!(b.width > 2 && b.height > 5 && ink(&b) > 5.0, "{c}");
        }
    }

    #[test]
    fn every_glyph_renders() {
        for path in [DEJAVU, SHORT_LOCA] {
            let Some(f) = load(path) else { continue };
            let mut nonempty = 0;
            for g in 0..f.num_glyphs() {
                let b = f.rasterize(g, 14.0, 0.5);
                assert_eq!(b.coverage.len(), (b.width * b.height) as usize);
                if b.width > 0 {
                    nonempty += 1;
                }
            }
            assert!(
                nonempty * 10 > f.num_glyphs() as usize * 8,
                "{path}: {nonempty}"
            );
        }
    }

    #[test]
    fn rejects_cff_and_garbage() {
        let mut otf = vec![0u8; 64];
        otf[..4].copy_from_slice(b"OTTO");
        assert!(Font::from_bytes(otf).is_none());
        assert!(Font::from_bytes(Vec::new()).is_none());
        assert!(Font::from_bytes(vec![0, 1, 0, 0, 0xFF, 0xFF]).is_none());
        if let Some(p) = find_cff_font() {
            assert!(Font::load_path(&p).is_none(), "{p:?}");
        }
    }

    fn find_cff_font() -> Option<PathBuf> {
        let mut dirs = vec![PathBuf::from("/usr/share/fonts")];
        if let Some(h) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(h).join(".local/share/fonts"));
        }
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).ok()?.flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "otf") {
                    let mut tag = [0u8; 4];
                    use std::io::Read;
                    if std::fs::File::open(&p)
                        .and_then(|mut f| f.read_exact(&mut tag))
                        .is_ok()
                        && &tag == b"OTTO"
                    {
                        return Some(p);
                    }
                }
            }
        }
        None
    }

    /// Wraps a single font in a one-font TrueType collection.
    fn make_ttc(font: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"ttcf");
        v.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(&16u32.to_be_bytes());
        let mut f = font.to_vec();
        let n = rd_u16(&f, 4).unwrap() as usize;
        for i in 0..n {
            let o = 12 + 16 * i + 8;
            let off = rd_u32(&f, o).unwrap() + 16;
            f[o..o + 4].copy_from_slice(&off.to_be_bytes());
        }
        v.extend_from_slice(&f);
        v
    }

    #[test]
    fn collection() {
        let Ok(data) = std::fs::read(DEJAVU) else {
            return;
        };
        let plain = Font::from_bytes(data.clone()).unwrap();
        let ttc = Font::from_bytes(make_ttc(&data)).expect("ttc");
        let g = ttc.glyph_index('@');
        assert_eq!(g, plain.glyph_index('@'));
        assert_eq!(ttc.rasterize(g, 13.0, 0.25), plain.rasterize(g, 13.0, 0.25));
    }

    #[test]
    fn malformed_never_panics() {
        let Ok(data) = std::fs::read(DEJAVU) else {
            return;
        };
        let glyphs: Vec<u16> = {
            let f = Font::from_bytes(data.clone()).unwrap();
            "Ag@é%&WÖ".chars().map(|c| f.glyph_index(c)).collect()
        };
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // Truncations.
        for cut in [0, 3, 11, 12, 100, 300, 1000, data.len() / 2, data.len() - 1] {
            if let Some(f) = Font::from_bytes(data[..cut].to_vec()) {
                for &g in &glyphs {
                    f.rasterize(g, 14.0, 0.0);
                }
            }
        }
        // Random corruption.
        for _ in 0..300 {
            let mut d = data.clone();
            for _ in 0..(rnd() % 64 + 1) {
                let i = (rnd() as usize) % d.len();
                d[i] = rnd() as u8;
            }
            // Bias some corruption towards the table directory and glyphs.
            let i = (rnd() as usize) % 400;
            d[i] = rnd() as u8;
            if let Some(f) = Font::from_bytes(d) {
                for c in ['A', 'é', '\u{10FFFF}'] {
                    f.glyph_index(c);
                }
                for &g in &glyphs {
                    let b = f.rasterize(g, 14.0, 0.5);
                    assert_eq!(b.coverage.len(), (b.width * b.height) as usize);
                    f.advance(g, 14.0);
                    f.kern(g, g, 14.0);
                }
                for _ in 0..20 {
                    f.rasterize(rnd() as u16, 14.0, 0.0);
                }
            }
        }
        // Silly sizes.
        let f = Font::from_bytes(data).unwrap();
        for px in [0.0, -1.0, f32::NAN, f32::INFINITY, 1e9, 0.01] {
            let b = f.rasterize(glyphs[0], px, f32::NAN);
            assert_eq!(b.coverage.len(), (b.width * b.height) as usize);
        }
    }

    #[test]
    fn finds_font_files() {
        if !Path::new(DEJAVU).exists() {
            return;
        }
        let p = find_font_file(&["NoSuchFont.ttf", "DejaVuSans.ttf"]).unwrap();
        assert_eq!(p.file_name().unwrap(), "DejaVuSans.ttf");
        assert!(find_font_file(&["NoSuchFont.ttf"]).is_none());
    }

    /// Renders a string into a grey image: (width, height, pixels).
    pub(super) fn render_text(f: &Font, s: &str, px: f32) -> (usize, usize, Vec<u8>) {
        let asc = f.ascent(px).ceil() as i32;
        let h = (f.ascent(px) - f.descent(px)).ceil() as usize + 1;
        let mut pen = 1.0f32;
        let mut prev = None;
        let mut placed = Vec::new();
        for c in s.chars() {
            let g = f.glyph_index(c);
            if let Some(p) = prev {
                pen += f.kern(p, g, px);
            }
            let fx = pen.floor();
            placed.push((fx as i32, f.rasterize(g, px, pen - fx)));
            pen += f.advance(g, px);
            prev = Some(g);
        }
        let w = pen.ceil() as usize + 2;
        let mut img = vec![0u8; w * h];
        for (x, b) in placed {
            for r in 0..b.height as i32 {
                for c in 0..b.width as i32 {
                    let (ix, iy) = (x + b.left + c, asc - b.top + r);
                    if ix >= 0 && iy >= 0 && (ix as usize) < w && (iy as usize) < h {
                        let v = b.coverage[(r as u32 * b.width + c as u32) as usize];
                        let o = &mut img[iy as usize * w + ix as usize];
                        *o = o.saturating_add(v);
                    }
                }
            }
        }
        (w, h, img)
    }

    #[test]
    fn dump_hello_world() {
        let font = std::env::var("FONT_DUMP_FONT").unwrap_or(DEJAVU.into());
        let Some(f) = load(&font) else { return };
        let (w, h, img) = render_text(&f, "Hello, Wörld 123", 14.0);
        let shades = [' ', '.', ':', '-', '=', '+', '*', '#', '%', '@'];
        let mut art = String::new();
        for r in 0..h {
            for c in 0..w {
                art.push(shades[img[r * w + c] as usize * 9 / 255]);
            }
            art.push('\n');
        }
        let dir = std::env::var_os("FONT_DUMP_DIR");
        if let Some(dir) = dir {
            let dir = PathBuf::from(dir);
            let mut pgm = format!("P5\n{w} {h}\n255\n").into_bytes();
            pgm.extend_from_slice(&img);
            std::fs::write(dir.join("hello.pgm"), pgm).unwrap();
            std::fs::write(dir.join("hello.txt"), &art).unwrap();
        }
        assert!(img.iter().filter(|&&v| v > 128).count() > 100);
    }
}
