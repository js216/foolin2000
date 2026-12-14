// SPDX-License-Identifier: GPL-3.0-only

//! Dependency-free decoding of album cover images (JPEG and PNG) into
//! small thumbnails.
//!
//! JPEG: baseline and progressive Huffman coding, 8-bit samples,
//! grayscale, YCbCr, RGB and Adobe CMYK/YCCK, any chroma subsampling,
//! restart markers. Large images are decoded at 1/2, 1/4 or 1/8 size
//! with a reduced inverse DCT when only a thumbnail is wanted.
//!
//! PNG: all color types and bit depths, palette transparency (tRNS),
//! Adam7 interlacing, with a built-in inflate.

#![forbid(unsafe_code)]

mod inflate;
mod jpeg;
mod png;
mod scale;
#[cfg(test)]
mod tests;

/// A decoded image: `pixels` holds `width * height` pixels row by row,
/// each `0xAARRGGBB` with straight (not premultiplied) alpha.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

/// Largest accepted width or height.
pub(crate) const MAX_SIDE: u32 = 16384;
/// Largest accepted pixel count.
pub(crate) const MAX_PIXELS: u64 = 100_000_000;

pub(crate) fn dims_ok(w: u32, h: u32) -> bool {
    w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE && (w as u64) * (h as u64) <= MAX_PIXELS
}

/// Receiver of decoded rows.
pub(crate) trait Sink {
    /// Called once with the full image size. Returns the largest size
    /// reduction (1, 2, 4 or 8) the decoder may apply.
    fn begin(&mut self, w: u32, h: u32) -> u32;
    /// Called once with the size of the rows that follow (after any
    /// reduction the decoder chose).
    fn start(&mut self, w: u32, h: u32);
    /// One row of `w` pixels, rows top to bottom.
    fn row(&mut self, row: &[u32]);
}

/// Collects the rows into a full-size image.
struct Collect {
    w: u32,
    h: u32,
    pixels: Vec<u32>,
}

impl Sink for Collect {
    fn begin(&mut self, _w: u32, _h: u32) -> u32 {
        1
    }
    fn start(&mut self, w: u32, h: u32) {
        self.w = w;
        self.h = h;
        self.pixels = Vec::with_capacity(w as usize * h as usize);
    }
    fn row(&mut self, row: &[u32]) {
        if self.pixels.len() + row.len() <= self.w as usize * self.h as usize {
            self.pixels.extend_from_slice(row);
        }
    }
}

/// Box-filters the rows down to a thumbnail.
struct Thumb {
    max_side: u32,
    w: u32,
    h: u32,
    denom: u32,
    tw: u32,
    th: u32,
    scaler: Option<scale::BoxScaler>,
}

/// Size of the image `w` x `h` scaled so its larger side is at most `max_side`.
fn fit(w: u32, h: u32, max_side: u32) -> (u32, u32) {
    let m = w.max(h);
    if m <= max_side {
        return (w, h);
    }
    let s = |v: u32| (((v as u64 * max_side as u64 + m as u64 / 2) / m as u64) as u32).max(1);
    (s(w), s(h))
}

impl Sink for Thumb {
    fn begin(&mut self, w: u32, h: u32) -> u32 {
        let (tw, th) = fit(w, h, self.max_side);
        self.tw = tw;
        self.th = th;
        self.w = w;
        self.h = h;
        // Reduce only while a reduced pixel still fits in a thumbnail pixel.
        self.denom = [8u32, 4, 2]
            .into_iter()
            .find(|&d| w / d >= tw && h / d >= th)
            .unwrap_or(1);
        self.denom
    }
    fn start(&mut self, w: u32, h: u32) {
        let k = if (w, h) == (self.w, self.h) {
            1
        } else {
            self.denom
        };
        self.scaler = Some(scale::BoxScaler::new(
            w,
            h,
            self.tw.min(w),
            self.th.min(h),
            k,
            self.w,
            self.h,
        ));
    }
    fn row(&mut self, row: &[u32]) {
        if let Some(s) = &mut self.scaler {
            s.push_row(row);
        }
    }
}

fn run(data: &[u8], sink: &mut dyn Sink) -> bool {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        jpeg::decode(data, sink)
    } else if data.starts_with(&png::SIGNATURE) {
        png::decode(data, sink)
    } else {
        false
    }
}

/// Decodes a JPEG or PNG image (recognized by its magic bytes) at full size.
///
/// Returns `None` if the data is not a supported, valid image, or is larger
/// than 16384 pixels on a side or 100 megapixels in all.
pub fn decode(data: &[u8]) -> Option<Rgba> {
    let mut c = Collect {
        w: 0,
        h: 0,
        pixels: Vec::new(),
    };
    if !run(data, &mut c) || c.w == 0 || c.pixels.len() != c.w as usize * c.h as usize {
        return None;
    }
    Some(Rgba {
        width: c.w,
        height: c.h,
        pixels: c.pixels,
    })
}

/// Decodes a JPEG or PNG image (recognized by its magic bytes) and returns
/// it scaled down so that its larger side is at most `max_side` pixels,
/// keeping the aspect ratio. Smaller images are returned at full size.
///
/// Returns `None` if the data is not a supported, valid image, if it is
/// larger than 16384 pixels on a side or 100 megapixels in all, or if
/// `max_side` is 0.
pub fn thumbnail(data: &[u8], max_side: u32) -> Option<Rgba> {
    if max_side == 0 {
        return None;
    }
    let mut t = Thumb {
        max_side,
        w: 0,
        h: 0,
        denom: 1,
        tw: 0,
        th: 0,
        scaler: None,
    };
    if !run(data, &mut t) {
        return None;
    }
    t.scaler?.finish()
}
