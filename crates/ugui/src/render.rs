// SPDX-License-Identifier: GPL-3.0-only
//! Software rendering into a 0x00RRGGBB framebuffer: rectangles, simple
//! shapes, images and text.

use crate::font::{Font, GlyphBitmap};
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, p: (f32, f32)) -> bool {
        p.0 >= self.x && p.0 < self.right() && p.1 >= self.y && p.1 < self.bottom()
    }
    pub fn shrink(&self, d: f32) -> Rect {
        Rect::new(self.x + d, self.y + d, (self.w - 2.0 * d).max(0.0), (self.h - 2.0 * d).max(0.0))
    }
    pub fn shrink_xy(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, (self.w - 2.0 * dx).max(0.0), (self.h - 2.0 * dy).max(0.0))
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0))
    }
    /// Cuts `h` off the top; returns (top, rest).
    pub fn split_top(&self, h: f32) -> (Rect, Rect) {
        let h = h.min(self.h);
        (Rect::new(self.x, self.y, self.w, h), Rect::new(self.x, self.y + h, self.w, self.h - h))
    }
    pub fn split_bottom(&self, h: f32) -> (Rect, Rect) {
        let h = h.min(self.h);
        (Rect::new(self.x, self.bottom() - h, self.w, h), Rect::new(self.x, self.y, self.w, self.h - h))
    }
    pub fn split_left(&self, w: f32) -> (Rect, Rect) {
        let w = w.min(self.w);
        (Rect::new(self.x, self.y, w, self.h), Rect::new(self.x + w, self.y, self.w - w, self.h))
    }
    pub fn split_right(&self, w: f32) -> (Rect, Rect) {
        let w = w.min(self.w);
        (Rect::new(self.right() - w, self.y, w, self.h), Rect::new(self.x, self.y, self.w - w, self.h))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color(pub u32);

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
        Color(0xff00_0000 | (r as u32) << 16 | (g as u32) << 8 | b as u32)
    }
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
        Color((a as u32) << 24 | (r as u32) << 16 | (g as u32) << 8 | b as u32)
    }
    pub fn alpha(&self) -> u8 {
        (self.0 >> 24) as u8
    }
    pub fn with_alpha(&self, a: u8) -> Color {
        Color(self.0 & 0xffffff | (a as u32) << 24)
    }
    pub fn mix(&self, o: Color, t: f32) -> Color {
        let f = |s: u32| -> u8 {
            let a = ((self.0 >> s) & 0xff) as f32;
            let b = ((o.0 >> s) & 0xff) as f32;
            (a + (b - a) * t).round() as u8
        };
        Color::rgba(f(16), f(8), f(0), f(24))
    }
}

#[inline]
fn blend(dst: u32, src: u32, a: u32) -> u32 {
    // a in 0..=256
    let inv = 256 - a;
    let rb = ((src & 0xff00ff) * a + (dst & 0xff00ff) * inv) >> 8 & 0xff00ff;
    let g = ((src & 0x00ff00) * a + (dst & 0x00ff00) * inv) >> 8 & 0x00ff00;
    rb | g
}

/// An RGBA image (straight alpha, 0xAARRGGBB).
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// Fonts plus a glyph cache.
pub struct Text {
    regular: Vec<Rc<Font>>,
    bold: Vec<Rc<Font>>,
    cache: HashMap<(bool, u8, u32, u32, u8), Rc<GlyphBitmap>>,
    // (font index, glyph) for each char, per weight
    lookup: HashMap<(bool, char), (u8, u16)>,
    gamma: [u8; 256],
}

fn load_fonts(primary: &[&str]) -> Vec<Rc<Font>> {
    let mut v = Vec::new();
    if let Some(p) = crate::font::find_font_file(primary)
        && let Some(f) = Font::load_path(&p) {
            v.push(Rc::new(f));
        }
    v
}

impl Text {
    pub fn new() -> Text {
        let mut regular = load_fonts(&["DejaVuSans.ttf", "LiberationSans-Regular.ttf", "NotoSans-Regular.ttf"]);
        let mut bold = load_fonts(&["DejaVuSans-Bold.ttf", "LiberationSans-Bold.ttf", "NotoSans-Bold.ttf"]);
        // fallbacks for scripts the primary font lacks
        let fallbacks = [
            "DroidSansFallbackFull.ttf",
            "DroidSansFallback.ttf",
            "NotoSansCJK-Regular.ttc",
            "NotoSansJP-Regular.ttf",
            "NotoSansSC-Regular.ttf",
            "NotoSansKR-Regular.ttf",
            "NotoSansHebrew-Regular.ttf",
            "NotoSansArabic-Regular.ttf",
            "NotoSansThai-Regular.ttf",
            "NotoSansDevanagari-Regular.ttf",
            "DejaVuSansMono.ttf",
        ];
        for name in fallbacks {
            if let Some(f) = load_fonts(&[name]).pop() {
                regular.push(f.clone());
                bold.push(f);
            }
        }
        if bold.is_empty() {
            bold = regular.clone();
        }
        if regular.is_empty() {
            eprintln!("ugui: no usable TrueType font found under /usr/share/fonts");
        }
        let mut gamma = [0u8; 256];
        for (i, g) in gamma.iter_mut().enumerate() {
            *g = ((i as f32 / 255.0).powf(0.8) * 255.0).round() as u8;
        }
        Text { regular, bold, cache: HashMap::new(), lookup: HashMap::new(), gamma }
    }

    fn fonts(&self, bold: bool) -> &[Rc<Font>] {
        if bold { &self.bold } else { &self.regular }
    }

    fn glyph_for(&mut self, c: char, bold: bool) -> Option<(u8, u16)> {
        if let Some(&g) = self.lookup.get(&(bold, c)) {
            return if g.0 == u8::MAX { None } else { Some(g) };
        }
        let mut found = (u8::MAX, 0u16);
        for (i, f) in self.fonts(bold).iter().enumerate() {
            let g = f.glyph_index(c);
            if g != 0 {
                found = (i as u8, g);
                break;
            }
        }
        if found.0 == u8::MAX && !self.fonts(bold).is_empty() {
            found = (0, 0); // .notdef box from primary font
        }
        self.lookup.insert((bold, c), found);
        if found.0 == u8::MAX { None } else { Some(found) }
    }

    pub fn ascent(&self, px: f32) -> f32 {
        self.regular.first().map(|f| f.ascent(px)).unwrap_or(px * 0.8)
    }

    pub fn line_height(&self, px: f32) -> f32 {
        self.regular.first().map(|f| f.ascent(px) - f.descent(px)).unwrap_or(px * 1.2)
    }

    pub fn measure(&mut self, s: &str, px: f32, bold: bool) -> f32 {
        let mut w = 0.0;
        let mut prev: Option<(u8, u16)> = None;
        for c in s.chars() {
            if let Some((fi, g)) = self.glyph_for(c, bold) {
                let f = &self.fonts(bold)[fi as usize];
                if let Some((pf, pg)) = prev
                    && pf == fi {
                        w += f.kern(pg, g, px);
                    }
                w += f.advance(g, px);
                prev = Some((fi, g));
            }
        }
        w
    }

    /// Byte offsets of each char boundary with its x position, for cursors.
    pub fn char_positions(&mut self, s: &str, px: f32, bold: bool) -> Vec<(usize, f32)> {
        let mut out = Vec::with_capacity(s.len() + 1);
        let mut w = 0.0;
        for (i, c) in s.char_indices() {
            out.push((i, w));
            if let Some((fi, g)) = self.glyph_for(c, bold) {
                w += self.fonts(bold)[fi as usize].advance(g, px);
            }
        }
        out.push((s.len(), w));
        out
    }

    fn bitmap(&mut self, bold: bool, fi: u8, g: u16, px: f32, sub: u8) -> Rc<GlyphBitmap> {
        let key = (bold, fi, g as u32, px.to_bits(), sub);
        if let Some(b) = self.cache.get(&key) {
            return b.clone();
        }
        if self.cache.len() > 20000 {
            self.cache.clear();
        }
        let f = self.fonts(bold)[fi as usize].clone();
        let mut bm = f.rasterize(g, px, sub as f32 / 4.0);
        for c in bm.coverage.iter_mut() {
            *c = self.gamma[*c as usize];
        }
        let b = Rc::new(bm);
        self.cache.insert(key, b.clone());
        b
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Canvas<'a> {
    pub width: i32,
    pub height: i32,
    px: &'a mut [u32],
    clip: Rect,
    clip_stack: Vec<Rect>,
}

impl<'a> Canvas<'a> {
    pub fn new(px: &'a mut [u32], width: i32, height: i32) -> Canvas<'a> {
        let clip = Rect::new(0.0, 0.0, width as f32, height as f32);
        Canvas { width, height, px, clip, clip_stack: Vec::new() }
    }

    pub fn push_clip(&mut self, r: Rect) {
        self.clip_stack.push(self.clip);
        self.clip = self.clip.intersect(&r);
    }

    pub fn pop_clip(&mut self) {
        if let Some(c) = self.clip_stack.pop() {
            self.clip = c;
        }
    }

    pub fn clip(&self) -> Rect {
        self.clip
    }

    fn clip_i(&self, r: Rect) -> (i32, i32, i32, i32) {
        let c = r.intersect(&self.clip);
        let x0 = c.x.round() as i32;
        let y0 = c.y.round() as i32;
        let x1 = c.right().round() as i32;
        let y1 = c.bottom().round() as i32;
        (x0.max(0), y0.max(0), x1.min(self.width), y1.min(self.height))
    }

    /// The pixels inside `r` (clipped to the canvas), to put back later
    /// with `paste`.
    pub(crate) fn copy_out(&self, r: Rect) -> (i32, i32, i32, i32, Vec<u32>) {
        let c = r.intersect(&Rect::new(0.0, 0.0, self.width as f32, self.height as f32));
        let (x0, y0, x1, y1) = (c.x.round() as i32, c.y.round() as i32, c.right().round() as i32, c.bottom().round() as i32);
        let mut v = Vec::with_capacity(((x1 - x0).max(0) * (y1 - y0).max(0)) as usize);
        for y in y0..y1 {
            let row = y as usize * self.width as usize;
            v.extend_from_slice(&self.px[row + x0 as usize..row + x1 as usize]);
        }
        (x0, y0, x1, y1, v)
    }

    /// A copy of everything drawn so far, to put back with `restore`.
    pub fn snapshot(&self) -> (i32, i32, Vec<u32>) {
        (self.width, self.height, self.px.to_vec())
    }

    /// Puts back a snapshot; false (and nothing drawn) when the size
    /// changed since.
    pub fn restore(&mut self, snap: &(i32, i32, Vec<u32>)) -> bool {
        if snap.0 != self.width || snap.1 != self.height || snap.2.len() != self.px.len() {
            return false;
        }
        self.px.copy_from_slice(&snap.2);
        true
    }

    pub(crate) fn paste(&mut self, area: &(i32, i32, i32, i32, Vec<u32>)) {
        let (x0, y0, x1, y1, v) = area;
        let n = (x1 - x0) as usize;
        for (i, y) in (*y0..*y1).enumerate() {
            let row = y as usize * self.width as usize;
            self.px[row + *x0 as usize..row + *x0 as usize + n].copy_from_slice(&v[i * n..(i + 1) * n]);
        }
    }

    /// Copies the opaque pixels of columns `sx..sx + w` of `img`, unscaled,
    /// with their top-left corner at (`dx`, `dy`).
    pub fn blit(&mut self, img: &Image, sx: u32, w: u32, dx: i32, dy: i32) {
        let r = Rect::new(dx as f32, dy as f32, w.min(img.width.saturating_sub(sx)) as f32, img.height as f32);
        let (x0, y0, x1, y1) = self.clip_i(r);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cw = self.width as usize;
        let iw = img.width as usize;
        for y in y0..y1 {
            let srow = (y - dy) as usize * iw + sx as usize + (x0 - dx) as usize;
            let drow = y as usize * cw;
            let n = (x1 - x0) as usize;
            self.px[drow + x0 as usize..drow + x0 as usize + n].copy_from_slice(&img.pixels[srow..srow + n]);
        }
    }

    pub fn fill(&mut self, r: Rect, c: Color) {
        let (x0, y0, x1, y1) = self.clip_i(r);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let a = c.alpha() as u32;
        let w = self.width as usize;
        let src = c.0 & 0xffffff;
        for y in y0..y1 {
            let row = &mut self.px[y as usize * w + x0 as usize..y as usize * w + x1 as usize];
            if a == 255 {
                row.fill(src);
            } else {
                for p in row {
                    *p = blend(*p, src, a + (a >> 7));
                }
            }
        }
    }

    /// One pixel wide outline.
    pub fn stroke(&mut self, r: Rect, c: Color) {
        self.fill(Rect::new(r.x, r.y, r.w, 1.0), c);
        self.fill(Rect::new(r.x, r.bottom() - 1.0, r.w, 1.0), c);
        self.fill(Rect::new(r.x, r.y + 1.0, 1.0, r.h - 2.0), c);
        self.fill(Rect::new(r.right() - 1.0, r.y + 1.0, 1.0, r.h - 2.0), c);
    }

    /// Fills a convex polygon with anti-aliasing (4x4 supersampling).
    pub fn fill_polygon(&mut self, pts: &[(f32, f32)], c: Color) {
        if pts.len() < 3 {
            return;
        }
        let (mut minx, mut miny, mut maxx, mut maxy) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in pts {
            minx = minx.min(x);
            miny = miny.min(y);
            maxx = maxx.max(x);
            maxy = maxy.max(y);
        }
        let (x0, y0, x1, y1) = self.clip_i(Rect::new(minx.floor(), miny.floor(), maxx.ceil() - minx.floor() + 1.0, maxy.ceil() - miny.floor() + 1.0));
        let inside = |x: f32, y: f32| -> bool {
            let mut sign = 0i32;
            for i in 0..pts.len() {
                let (ax, ay) = pts[i];
                let (bx, by) = pts[(i + 1) % pts.len()];
                let cr = (bx - ax) * (y - ay) - (by - ay) * (x - ax);
                let s = if cr > 0.0 { 1 } else if cr < 0.0 { -1 } else { 0 };
                if s != 0 {
                    if sign == 0 {
                        sign = s;
                    } else if s != sign {
                        return false;
                    }
                }
            }
            true
        };
        let w = self.width as usize;
        let src = c.0 & 0xffffff;
        let ca = c.alpha() as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let mut n = 0u32;
                for sy in 0..4 {
                    for sx in 0..4 {
                        if inside(x as f32 + (sx as f32 + 0.5) / 4.0, y as f32 + (sy as f32 + 0.5) / 4.0) {
                            n += 1;
                        }
                    }
                }
                if n > 0 {
                    let a = n * 16 * ca / 255;
                    let p = &mut self.px[y as usize * w + x as usize];
                    *p = blend(*p, src, a.min(256));
                }
            }
        }
    }

    /// Draws an image scaled to fit `r` (box filter when shrinking).
    pub fn image(&mut self, img: &Image, r: Rect) {
        if img.width == 0 || img.height == 0 {
            return;
        }
        let (x0, y0, x1, y1) = self.clip_i(r);
        let sx = img.width as f32 / r.w;
        let sy = img.height as f32 / r.h;
        let w = self.width as usize;
        for y in y0..y1 {
            let fy0 = (y as f32 - r.y) * sy;
            let fy1 = fy0 + sy;
            for x in x0..x1 {
                let fx0 = (x as f32 - r.x) * sx;
                let fx1 = fx0 + sx;
                let (mut rr, mut gg, mut bb, mut aa, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
                let iy0 = (fy0 as u32).min(img.height - 1);
                let iy1 = (fy1.ceil() as u32).clamp(iy0 + 1, img.height);
                let ix0 = (fx0 as u32).min(img.width - 1);
                let ix1 = (fx1.ceil() as u32).clamp(ix0 + 1, img.width);
                for iy in iy0..iy1 {
                    for ix in ix0..ix1 {
                        let p = img.pixels[(iy * img.width + ix) as usize];
                        rr += (p >> 16) & 0xff;
                        gg += (p >> 8) & 0xff;
                        bb += p & 0xff;
                        aa += p >> 24;
                        n += 1;
                    }
                }
                let src = (rr / n) << 16 | (gg / n) << 8 | (bb / n);
                let a = aa / n;
                let d = &mut self.px[y as usize * w + x as usize];
                *d = blend(*d, src, a + (a >> 7));
            }
        }
    }

    /// Draws text with its baseline at `y`. Returns the advance width.
    pub fn text(&mut self, t: &mut Text, x: f32, y: f32, s: &str, px: f32, bold: bool, c: Color) -> f32 {
        let mut pen = x;
        let mut prev: Option<(u8, u16)> = None;
        let w = self.width as usize;
        let src = c.0 & 0xffffff;
        let ca = c.alpha() as u32;
        let base = y.round() as i32;
        let clip = self.clip;
        for ch in s.chars() {
            let Some((fi, g)) = t.glyph_for(ch, bold) else { continue };
            let font = t.fonts(bold)[fi as usize].clone();
            if let Some((pf, pg)) = prev
                && pf == fi {
                    pen += font.kern(pg, g, px);
                }
            prev = Some((fi, g));
            let adv = font.advance(g, px);
            if pen > clip.right() {
                break;
            }
            if pen + adv >= clip.x && !ch.is_whitespace() {
                let ip = pen.floor();
                let sub = ((pen - ip) * 4.0) as u8 & 3;
                let bm = t.bitmap(bold, fi, g, px, sub);
                let gx = ip as i32 + bm.left;
                let gy = base - bm.top;
                let (cx0, cy0, cx1, cy1) = self.clip_i(Rect::new(gx as f32, gy as f32, bm.width as f32, bm.height as f32));
                for yy in cy0..cy1 {
                    let row = (yy - gy) as usize * bm.width as usize;
                    for xx in cx0..cx1 {
                        let cov = bm.coverage[row + (xx - gx) as usize] as u32;
                        if cov != 0 {
                            let a = cov * ca / 255;
                            let d = &mut self.px[yy as usize * w + xx as usize];
                            *d = blend(*d, src, a + (a >> 7));
                        }
                    }
                }
            }
            pen += adv;
        }
        pen - x
    }

    /// Draws text inside `r`, vertically centred, cut with an ellipsis if
    /// it doesn't fit.
    #[allow(clippy::too_many_arguments)]
    pub fn text_in(&mut self, t: &mut Text, r: Rect, s: &str, px: f32, bold: bool, c: Color, align: Align) {
        let tw = t.measure(s, px, bold);
        let base = r.y + ((r.h - t.line_height(px)) / 2.0).round() + t.ascent(px);
        self.push_clip(r);
        if tw <= r.w {
            let x = match align {
                Align::Left => r.x,
                Align::Center => r.x + ((r.w - tw) / 2.0).round(),
                Align::Right => r.right() - tw,
            };
            self.text(t, x, base, s, px, bold, c);
        } else {
            let ell = "…";
            let ew = t.measure(ell, px, bold);
            let pos = t.char_positions(s, px, bold);
            let mut cut = 0;
            for &(i, x) in &pos {
                if x + ew > r.w {
                    break;
                }
                cut = i;
            }
            let shown = format!("{}{}", s[..cut].trim_end(), ell);
            self.text(t, r.x, base, &shown, px, bold, c);
        }
        self.pop_clip();
    }
}
