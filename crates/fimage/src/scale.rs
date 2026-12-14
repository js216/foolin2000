// SPDX-License-Identifier: GPL-3.0-only

//! Streaming area-averaging (box filter) downscaling.

use crate::Rgba;

/// How one source column or row maps onto destination ones. In units where
/// an original image pixel is `dst` long and a destination pixel `full`
/// long, a source pixel (covering `k` original pixels, the last one maybe
/// fewer) overlaps destination pixel `d` by `w0` and pixel `d + 1` by `w1`.
#[derive(Clone, Copy)]
struct Span {
    d: u32,
    w0: u32,
    w1: u32,
}

/// Spans of `src` source pixels of `k` original pixels each, the image
/// being `full` original pixels long, onto `dst` destination pixels.
/// A source pixel must be no longer than a destination one (`k * dst <= full`);
/// otherwise the part reaching a third destination pixel is ignored.
fn spans(src: u32, k: u32, full: u32, dst: u32) -> Vec<Span> {
    let (k, full, dst) = (k as u64, full as u64, dst as u64);
    (0..src as u64)
        .map(|i| {
            let start = (i * k * dst).min(full * dst);
            let end = ((i + 1) * k).min(full) * dst;
            let d = (start / full).min(dst - 1);
            let bound = (d + 1) * full;
            if end <= bound {
                Span {
                    d: d as u32,
                    w0: (end - start) as u32,
                    w1: 0,
                }
            } else {
                let w1 = (end - bound).min(full);
                Span {
                    d: d as u32,
                    w0: (bound - start) as u32,
                    w1: w1 as u32,
                }
            }
        })
        .collect()
}

/// Scales an image of `sw` x `sh` pixels, fed row by row, down to `dw` x `dh`
/// (each no larger than the source). The source may be a version of a
/// `full_w` x `full_h` image reduced by `k` (rounding its size up, so its
/// last column and row stand for fewer original pixels). Each destination
/// pixel is the average of the image area it covers, colors weighted by
/// alpha.
pub(crate) struct BoxScaler {
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
    /// Total weight of one destination pixel.
    total: u64,
    xs: Vec<Span>,
    ys: Vec<Span>,
    /// One source row summed horizontally: per destination column, the
    /// weighted sums of a, a*r, a*g, a*b.
    tmp: Vec<[u64; 4]>,
    /// Accumulators of the current destination row and the next one.
    acc: [Vec<[u64; 4]>; 2],
    /// Source rows received.
    y: u32,
    out: Vec<u32>,
}

impl BoxScaler {
    pub(crate) fn new(
        sw: u32,
        sh: u32,
        dw: u32,
        dh: u32,
        k: u32,
        full_w: u32,
        full_h: u32,
    ) -> BoxScaler {
        let dw = dw.clamp(1, sw.max(1));
        let dh = dh.clamp(1, sh.max(1));
        // Without a consistent reduction, treat the source as the full image.
        let (k, full_w, full_h) = if k >= 1 && sw == full_w.div_ceil(k) && sh == full_h.div_ceil(k)
        {
            (k, full_w, full_h)
        } else {
            (1, sw, sh)
        };
        let row = vec![[0u64; 4]; dw as usize + 1];
        BoxScaler {
            sw,
            sh,
            dw,
            dh,
            total: full_w as u64 * full_h as u64,
            xs: spans(sw, k, full_w, dw),
            ys: spans(sh, k, full_h, dh),
            tmp: row.clone(),
            acc: [row.clone(), row],
            y: 0,
            out: Vec::with_capacity(dw as usize * dh as usize),
        }
    }

    pub(crate) fn push_row(&mut self, row: &[u32]) {
        if self.y >= self.sh || row.len() != self.sw as usize {
            return;
        }
        if self.sw == self.dw && self.sh == self.dh {
            self.out.extend_from_slice(row);
            self.y += 1;
            return;
        }
        self.tmp.fill([0; 4]);
        for (&p, s) in row.iter().zip(&self.xs) {
            let a = (p >> 24) as u64;
            let v = [
                a,
                a * ((p >> 16) & 0xFF) as u64,
                a * ((p >> 8) & 0xFF) as u64,
                a * (p & 0xFF) as u64,
            ];
            let t = &mut self.tmp[s.d as usize];
            for c in 0..4 {
                t[c] += v[c] * s.w0 as u64;
            }
            if s.w1 > 0 {
                let t = &mut self.tmp[s.d as usize + 1];
                for c in 0..4 {
                    t[c] += v[c] * s.w1 as u64;
                }
            }
        }
        let s = self.ys[self.y as usize];
        let [acc0, acc1] = &mut self.acc;
        for ((a0, a1), t) in acc0.iter_mut().zip(acc1.iter_mut()).zip(&self.tmp) {
            for c in 0..4 {
                a0[c] += t[c] * s.w0 as u64;
                a1[c] += t[c] * s.w1 as u64;
            }
        }
        self.y += 1;
        // The destination row is complete once a source row reaches its end.
        let next_d = if self.y == self.sh {
            u32::MAX
        } else {
            self.ys[self.y as usize].d
        };
        if next_d != s.d {
            let total = self.total;
            for acc in &self.acc[0][..self.dw as usize] {
                let px = if acc[0] == 0 {
                    0
                } else {
                    let a = ((acc[0] + total / 2) / total).min(255);
                    let h = acc[0] / 2;
                    let r = (acc[1] + h) / acc[0];
                    let g = (acc[2] + h) / acc[0];
                    let b = (acc[3] + h) / acc[0];
                    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | b as u32
                };
                self.out.push(px);
            }
            self.acc.swap(0, 1);
            self.acc[1].fill([0; 4]);
        }
    }

    /// The scaled image, if all source rows were received.
    pub(crate) fn finish(self) -> Option<Rgba> {
        if self.y != self.sh || self.out.len() != self.dw as usize * self.dh as usize {
            return None;
        }
        Some(Rgba {
            width: self.dw,
            height: self.dh,
            pixels: self.out,
        })
    }
}
