// SPDX-License-Identifier: GPL-3.0-only
//! Visualisations: the spectrum analyser and the waveform seek bar.

use crate::library::Track;
use crate::player::Scope;
use std::f32::consts::PI;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use ugui::{Canvas, Color, Image, Rect, Theme};

// ------------------------------------------------------------------ FFT

/// In-place radix-2 FFT; `re.len()` must be a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * PI / len as f32;
        let (ws, wc) = ang.sin_cos();
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let tr = re[b] * cr - im[b] * ci;
                let ti = re[b] * ci + im[b] * cr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let nr = cr * wc - ci * ws;
                ci = cr * ws + ci * wc;
                cr = nr;
            }
        }
        len <<= 1;
    }
}

// ------------------------------------------------------------- spectrum

const N: usize = 8192;
const DB_FLOOR: f32 = -84.0;
const SEGMENTS: usize = 32;

pub struct Spectrum {
    window: Vec<f32>,
    re: Vec<f32>,
    im: Vec<f32>,
    mag: Vec<f32>,
    bars: Vec<f32>,
    peaks: Vec<(f32, f32)>, // level, seconds held
    last: Instant,
}

impl Default for Spectrum {
    fn default() -> Self {
        Spectrum {
            window: (0..N).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / N as f32).cos()).collect(),
            re: vec![0.0; N],
            im: vec![0.0; N],
            mag: vec![0.0; N / 2],
            bars: Vec::new(),
            peaks: Vec::new(),
            last: Instant::now(),
        }
    }
}

impl Spectrum {
    /// True while bars are still falling (so another frame is wanted).
    pub fn active(&self) -> bool {
        self.bars.iter().any(|&b| b > 0.0) || self.peaks.iter().any(|p| p.0 > 0.0)
    }

    /// Analyses what is being heard right now and draws it into `r`.
    pub fn draw(&mut self, c: &mut Canvas, r: Rect, th: &Theme, scope: &Mutex<Scope>, scale: f32) {
        let dt = self.last.elapsed().as_secs_f32().min(0.1);
        self.last = Instant::now();
        let nbars = ((r.w / (9.0 * scale)) as usize).clamp(16, 400);
        if self.bars.len() != nbars {
            self.bars = vec![0.0; nbars];
            self.peaks = vec![(0.0, 0.0); nbars];
        }
        // the window of samples ending at what the speakers play now
        let (live, rate) = {
            let s = scope.lock().unwrap();
            let live = s.playing && s.window(&mut self.re);
            (live, s.rate.max(1) as f32)
        };
        let mut target = vec![0.0f32; nbars];
        if live {
            let wsum: f32 = self.window.iter().sum();
            for i in 0..N {
                self.re[i] *= self.window[i];
                self.im[i] = 0.0;
            }
            fft(&mut self.re, &mut self.im);
            for k in 0..N / 2 {
                self.mag[k] = (self.re[k] * self.re[k] + self.im[k] * self.im[k]).sqrt() * 2.0 / wsum;
            }
            let (lo, hi) = (20.0f32, (rate / 2.0).min(20000.0));
            let bin = rate / N as f32;
            for (b, t) in target.iter_mut().enumerate() {
                let f0 = lo * (hi / lo).powf(b as f32 / nbars as f32);
                let f1 = lo * (hi / lo).powf((b + 1) as f32 / nbars as f32);
                let (k0, k1) = (f0 / bin, f1 / bin);
                let m = if k1 - k0 < 1.0 {
                    // narrower than a bin: interpolate at the centre
                    let k = (k0 + k1) / 2.0;
                    let i = (k as usize).min(N / 2 - 2);
                    let f = k - i as f32;
                    self.mag[i] * (1.0 - f) + self.mag[i + 1] * f
                } else {
                    let (a, z) = (k0.ceil() as usize, (k1.floor() as usize).min(N / 2 - 1));
                    self.mag[a..=z.max(a)].iter().fold(0.0f32, |m, &v| m.max(v))
                };
                let db = 20.0 * m.max(1e-9).log10();
                // tilt by +3 dB per octave above 1 kHz, so music looks level
                let db = db + 3.0 * (((f0 * f1).sqrt() / 1000.0).log2());
                *t = ((db - DB_FLOOR) / -DB_FLOOR).clamp(0.0, 1.0);
            }
        }
        for b in 0..nbars {
            // rise at once, fall smoothly
            self.bars[b] = target[b].max(self.bars[b] - dt * 1.4);
            let p = &mut self.peaks[b];
            if self.bars[b] >= p.0 {
                *p = (self.bars[b], 0.0);
            } else {
                p.1 += dt;
                if p.1 > 0.5 {
                    p.0 = (p.0 - dt * (p.1 - 0.5) * 2.0).max(0.0);
                }
            }
        }

        // background and grid
        c.fill(r, th.bg.mix(Color::rgb(0, 0, 0), 0.35));
        let plot = r.shrink(8.0 * scale);
        let grid = th.border.with_alpha(110);
        for db in (12..=-(DB_FLOOR as i32)).step_by(12) {
            let y = (plot.y + plot.h * db as f32 / -DB_FLOOR).round();
            c.fill(Rect::new(plot.x, y, plot.w, 1.0), grid);
        }
        let rate_hi = scope.lock().unwrap().rate.max(1) as f32 / 2.0;
        let hi = rate_hi.min(20000.0);
        for f in [50.0f32, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0] {
            if f < hi {
                let x = (plot.x + plot.w * (f / 20.0).ln() / (hi / 20.0).ln()).round();
                c.fill(Rect::new(x, plot.y, 1.0, plot.h), grid);
            }
        }
        // bars, as lit segments
        let bw = plot.w / nbars as f32;
        let gap = (bw * 0.22).max(1.0).round();
        let sh = plot.h / SEGMENTS as f32;
        let sgap = (sh * 0.25).max(1.0).round();
        for b in 0..nbars {
            let x0 = (plot.x + b as f32 * bw).round();
            let x1 = (plot.x + (b + 1) as f32 * bw).round() - gap;
            let lit = (self.bars[b] * SEGMENTS as f32).round() as usize;
            for s in 0..lit.min(SEGMENTS) {
                let y1 = (plot.bottom() - s as f32 * sh).round();
                let y0 = (plot.bottom() - (s + 1) as f32 * sh).round() + sgap;
                c.fill(Rect::new(x0, y0, x1 - x0, y1 - y0), level_color(th, s as f32 / (SEGMENTS - 1) as f32));
            }
            let pk = self.peaks[b].0;
            if pk > 0.01 {
                let y = (plot.bottom() - pk * plot.h).round();
                c.fill(Rect::new(x0, y, x1 - x0, (2.0 * scale).round()), level_color(th, pk).mix(Color::rgb(255, 255, 255), 0.5));
            }
        }
    }
}

/// Cool at the bottom, warm at the top.
fn level_color(th: &Theme, v: f32) -> Color {
    let low = th.accent;
    let mid = Color::rgb(120, 220, 200);
    let high = Color::rgb(255, 196, 90);
    if v < 0.6 { low.mix(mid, v / 0.6) } else { mid.mix(high, (v - 0.6) / 0.4) }
}

// ---------------------------------------------------------- spectrogram

const SG_N: usize = 4096;
/// Frequency rows kept per channel (bins are combined by their maximum).
const SG_ROWS: usize = 1024;
/// Columns kept: the full width shows them all.
const SG_COLS: usize = 4096;
/// How much time the full width shows.
const SG_SECONDS: f64 = 60.0;
const SG_FLOOR: f32 = -120.0;

/// Spectrogram columns, computed continuously by a background thread so
/// that the picture keeps moving while the window is hidden.
struct Columns {
    /// ring of SG_COLS columns, each 2 * SG_ROWS levels (0..255),
    /// left channel first, lowest frequency first
    data: Vec<u8>,
    /// columns produced in total
    count: u64,
    /// the frame the last column ends at, and its stream
    last_end: u64,
    epoch: u64,
}

/// Frames of audio per data column.
fn frames_per_col(rate: u32) -> u64 {
    ((rate as f64 * SG_SECONDS / SG_COLS as f64) as u64).max(1)
}

fn analyse(scope: Arc<Mutex<Scope>>, cols: Arc<Mutex<Columns>>, stop: Arc<AtomicBool>) {
    let window: Vec<f32> = (0..SG_N).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / SG_N as f32).cos()).collect();
    let norm = 2.0 / window.iter().sum::<f32>();
    let (mut re, mut im) = (vec![0.0f32; SG_N], vec![0.0f32; SG_N]);
    let mut col = vec![0u8; 2 * SG_ROWS];
    let (mut next, mut epoch) = (0u64, u64::MAX);
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(5));
        let sc = scope.lock().unwrap();
        let fpc = frames_per_col(sc.rate);
        let now = sc.now();
        if sc.epoch != epoch || next > now + fpc || now - next.min(now) > 1 << 15 {
            // new stream, a seek, or too far behind: go on from here
            epoch = sc.epoch;
            next = now;
        }
        let mut made = Vec::new();
        while next + fpc <= now {
            next += fpc;
            for ch in 0..2 {
                if !sc.window_at(ch, next, &mut re) {
                    re.iter_mut().for_each(|x| *x = 0.0);
                }
                for i in 0..SG_N {
                    re[i] *= window[i];
                    im[i] = 0.0;
                }
                fft(&mut re, &mut im);
                let per = SG_N / 2 / SG_ROWS;
                for row in 0..SG_ROWS {
                    let mut m = 0.0f32;
                    for k in row * per..(row + 1) * per {
                        m = m.max(re[k] * re[k] + im[k] * im[k]);
                    }
                    let db = 10.0 * (m.sqrt() * norm).powi(2).max(1e-18).log10();
                    col[ch * SG_ROWS + row] = (((db - SG_FLOOR) / -SG_FLOOR).clamp(0.0, 1.0) * 255.0) as u8;
                }
            }
            made.push(col.clone());
        }
        drop(sc);
        if !made.is_empty() {
            let mut c = cols.lock().unwrap();
            for m in made {
                let at = (c.count as usize % SG_COLS) * 2 * SG_ROWS;
                c.data[at..at + 2 * SG_ROWS].copy_from_slice(&m);
                c.count += 1;
            }
            c.last_end = next;
            c.epoch = epoch;
        }
    }
}

/// Frequency over time, scrolling left as the music plays: left channel
/// above, right below, linear frequency, colour for level.
pub struct Spectrogram {
    cols: Arc<Mutex<Columns>>,
    stop: Arc<AtomicBool>,
    img: Image,
    /// the pixel column written next (the image is a ring of columns)
    head: u32,
    /// pixel columns drawn so far (in the numbering of the current width)
    drawn_px: u64,
    /// the position shown, in data columns (never goes back)
    shown: f64,
    /// when the next pixel column is due
    pub next_due: Option<std::time::Duration>,
    /// the picture was redrawn from scratch (no scrolling shortcut)
    reset: bool,
    scope: Arc<Mutex<Scope>>,
    lut: Vec<u32>,
}

impl Drop for Spectrogram {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Black through purple, red and yellow to white.
fn palette(v: f32) -> u32 {
    const STOPS: [(f32, [f32; 3]); 8] = [
        (0.0, [0.0, 0.0, 0.0]),
        (0.18, [30.0, 0.0, 70.0]),
        (0.38, [100.0, 0.0, 130.0]),
        (0.55, [190.0, 0.0, 90.0]),
        (0.68, [235.0, 20.0, 10.0]),
        (0.82, [255.0, 150.0, 0.0]),
        (0.93, [255.0, 235.0, 70.0]),
        (1.0, [255.0, 255.0, 255.0]),
    ];
    let v = v.clamp(0.0, 1.0);
    let mut i = 0;
    while i + 2 < STOPS.len() && v > STOPS[i + 1].0 {
        i += 1;
    }
    let (a, b) = (STOPS[i], STOPS[i + 1]);
    let t = ((v - a.0) / (b.0 - a.0)).clamp(0.0, 1.0);
    let c = |k: usize| (a.1[k] + (b.1[k] - a.1[k]) * t).round() as u32;
    0xff00_0000 | c(0) << 16 | c(1) << 8 | c(2)
}

impl Spectrogram {
    pub fn new(scope: Arc<Mutex<Scope>>) -> Spectrogram {
        let cols = Arc::new(Mutex::new(Columns { data: vec![0; SG_COLS * 2 * SG_ROWS], count: 0, last_end: 0, epoch: u64::MAX }));
        let stop = Arc::new(AtomicBool::new(false));
        let (c, s, sc) = (cols.clone(), stop.clone(), scope.clone());
        let _ = std::thread::Builder::new().name("spectrogram".into()).spawn(move || analyse(sc, c, s));
        Spectrogram {
            cols,
            stop,
            img: Image { width: 0, height: 0, pixels: Vec::new() },
            head: 0,
            drawn_px: 0,
            shown: 0.0,
            next_due: None,
            reset: true,
            scope,
            lut: (0..256).map(|i| palette(i as f32 / 255.0)).collect(),
        }
    }

    /// Draws into `r`. The picture runs a little behind the audio clock so
    /// the analysis is always ready, and moves by exactly one pixel column
    /// each time one is due (see `next_due`).
    pub fn draw(&mut self, ui: &mut ugui::Ui, r: Rect) {
        let c = &mut ui.canvas;
        let (w, h) = (r.w.max(1.0) as u32, r.h.max(2.0) as u32);
        let (now, rate, epoch, playing) = {
            let sc = self.scope.lock().unwrap();
            (sc.now(), sc.rate.max(1), sc.epoch, sc.playing)
        };
        let fpc = frames_per_col(rate) as f64;
        let target = now as f64 - rate as f64 * 0.03;
        let cols = self.cols.lock().unwrap();
        // the position in data columns that matches `target`
        let mut pos = cols.count as f64;
        if cols.epoch == epoch && target < cols.last_end as f64 {
            pos -= (cols.last_end as f64 - target) / fpc;
        }
        self.shown = self.shown.max(pos.min(cols.count as f64));
        let px_target = (self.shown * w as f64 / SG_COLS as f64).floor() as u64;
        if self.img.width != w || self.img.height != h {
            self.img = Image { width: w, height: h, pixels: vec![0xff00_0000; (w * h) as usize] };
            self.head = 0;
            self.drawn_px = px_target.saturating_sub(w as u64);
            self.reset = true;
        }
        if px_target < self.drawn_px || px_target - self.drawn_px > w as u64 {
            self.drawn_px = px_target.saturating_sub(w as u64);
            self.reset = true;
        }
        let before = self.drawn_px;
        while self.drawn_px < px_target {
            self.drawn_px += 1;
            // the data column at the right edge of this pixel column
            let n = (self.drawn_px * SG_COLS as u64 / w as u64).saturating_sub(1);
            if cols.count == 0 || n + (SG_COLS as u64) < cols.count {
                paint_blank(&mut self.img, self.head);
            } else {
                let n = n.min(cols.count - 1);
                let at = (n as usize % SG_COLS) * 2 * SG_ROWS;
                paint_column(&mut self.img, self.head, &self.lut, &cols.data[at..at + 2 * SG_ROWS]);
            }
            self.head = (self.head + 1) % w;
        }
        drop(cols);
        // when the next pixel column comes due
        self.next_due = playing.then(|| {
            let next = (px_target + 1) as f64 * SG_COLS as f64 / w as f64;
            std::time::Duration::from_secs_f64(((next - self.shown) * fpc / rate as f64).clamp(0.001, 0.1))
        });
        // oldest column at the left, newest at the right
        let (x, y) = (r.x as i32, r.y as i32);
        c.blit(&self.img, self.head, w - self.head, x, y);
        c.blit(&self.img, 0, self.head, x + (w - self.head) as i32, y);
        c.fill(Rect::new(r.x, (r.y + (h / 2) as f32).round(), r.w, 1.0), Color::rgb(60, 60, 70));
        // the picture moved left by the columns added: let the server move it
        let moved = self.drawn_px.saturating_sub(before);
        if moved > 0 && !self.reset {
            ui.scroll_hint(Rect::new(r.x.round(), r.y.round(), w as f32, h as f32), moved as i32);
        }
        self.reset = false;
    }

}

fn paint_blank(img: &mut Image, x: u32) {
    let w = img.width as usize;
    for y in 0..img.height as usize {
        img.pixels[y * w + x as usize] = 0xff00_0000;
    }
}

/// Paints pixel column `x` from a data column; 0 Hz at the bottom of each
/// half, the Nyquist frequency at its top.
fn paint_column(img: &mut Image, x: u32, lut: &[u32], data: &[u8]) {
    {
        let (w, h) = (img.width as usize, img.height as usize);
        let half = h / 2;
        for ch in 0..2 {
            let (top, rows) = if ch == 0 { (0, half) } else { (half + 1, h - half - 1) };
            let d = &data[ch * SG_ROWS..(ch + 1) * SG_ROWS];
            for row in 0..rows {
                let f0 = (rows - 1 - row) * SG_ROWS / rows;
                let f1 = ((rows - row) * SG_ROWS / rows).max(f0 + 1);
                let v = d[f0..f1].iter().copied().max().unwrap_or(0);
                img.pixels[(top + row) * w + x as usize] = lut[v as usize];
            }
        }
    }
}

// ------------------------------------------------------------- waveform

const BUCKETS: usize = 1600;

/// Loudness over time of one track, computed in the background.
pub struct Waveform {
    key: Option<(PathBuf, u32, u64)>,
    data: Arc<Mutex<Vec<(f32, f32)>>>, // peak, rms per bucket (filled in order)
    cancel: Arc<AtomicBool>,
}

impl Default for Waveform {
    fn default() -> Self {
        Waveform { key: None, data: Arc::new(Mutex::new(Vec::new())), cancel: Arc::new(AtomicBool::new(false)) }
    }
}

impl Waveform {
    /// Starts computing the waveform of `t` unless it is already there.
    pub fn set_track(&mut self, t: Option<&Arc<Track>>) {
        let key = t.map(|t| (t.path.clone(), t.subsong, t.start));
        if key == self.key {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        self.key = key;
        self.data = Arc::new(Mutex::new(Vec::new()));
        self.cancel = Arc::new(AtomicBool::new(false));
        let Some(t) = t.cloned() else { return };
        let (data, cancel) = (self.data.clone(), self.cancel.clone());
        let _ = std::thread::Builder::new().name("waveform".into()).spawn(move || compute(&t, &data, &cancel));
    }

    /// Fraction of the track computed so far.
    fn filled(&self) -> usize {
        self.data.lock().unwrap().len()
    }

    pub fn loading(&self) -> bool {
        self.key.is_some() && self.filled() < BUCKETS && !self.cancel.load(Ordering::Relaxed)
    }

    /// Draws the waveform with the play position `frac` (0..1).
    pub fn draw(&self, c: &mut Canvas, r: Rect, th: &Theme, frac: Option<f32>, hot: bool) {
        c.fill(r, th.input_bg);
        let data = self.data.lock().unwrap();
        let mid = r.y + r.h / 2.0;
        let half = r.h / 2.0 - 1.0;
        let w = r.w.max(1.0) as usize;
        let px = frac.map(|f| r.x + f.clamp(0.0, 1.0) * r.w);
        let played = th.accent;
        let ahead = th.text_dim.mix(th.input_bg, 0.35);
        for x in 0..w {
            let b0 = x * BUCKETS / w;
            let b1 = ((x + 1) * BUCKETS / w).max(b0 + 1);
            if b0 >= data.len() {
                break;
            }
            let (mut pk, mut rms) = (0.0f32, 0.0f32);
            for &(p, q) in &data[b0..b1.min(data.len())] {
                pk = pk.max(p);
                rms = rms.max(q);
            }
            let fx = r.x + x as f32;
            let col = if px.is_some_and(|p| fx < p) { played } else { ahead };
            let hp = (shape(pk) * half).max(0.5);
            let hr = (shape(rms) * half).max(0.5);
            c.fill(Rect::new(fx, (mid - hp).round(), 1.0, (2.0 * hp).round().max(1.0)), col.with_alpha(110));
            c.fill(Rect::new(fx, (mid - hr).round(), 1.0, (2.0 * hr).round().max(1.0)), col);
        }
        if let Some(p) = px {
            c.fill(Rect::new(p.round() - 1.0, r.y, 2.0, r.h), th.text);
        }
        c.stroke(r, if hot { th.accent } else { th.border });
    }
}

/// Maps amplitude to height: a gentle curve so quiet passages stay visible.
fn shape(a: f32) -> f32 {
    a.clamp(0.0, 1.0).powf(0.6)
}

fn compute(t: &Track, data: &Mutex<Vec<(f32, f32)>>, cancel: &AtomicBool) {
    let Ok(mut dec) = fdecode::Decoder::open(&t.path) else { return };
    let info = dec.info().clone();
    let ch = info.channels.max(1) as usize;
    let end = t.end.or(info.frames).unwrap_or(0);
    let total = end.saturating_sub(t.start);
    if total == 0 {
        return;
    }
    if t.start > 0 && dec.seek(t.start).is_err() {
        return;
    }
    let mut buf = Vec::new();
    let mut done: u64 = 0;
    let (mut pk, mut sq, mut n) = (0.0f32, 0.0f64, 0u64);
    let mut bucket = 0usize;
    let mut next_edge = total / BUCKETS as u64;
    let mut pending = Vec::new();
    while done < total && bucket < BUCKETS {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        buf.clear();
        match dec.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        for f in buf.chunks_exact(ch) {
            let mut m = 0.0f32;
            for &s in f {
                m = m.max(s.abs());
                sq += (s * s) as f64 / ch as f64;
            }
            pk = pk.max(m);
            n += 1;
            done += 1;
            if done >= next_edge || done >= total {
                pending.push((pk, ((sq / n.max(1) as f64).sqrt() * std::f64::consts::SQRT_2) as f32));
                (pk, sq, n) = (0.0, 0.0, 0);
                bucket += 1;
                next_edge = total * (bucket as u64 + 1) / BUCKETS as u64;
                if bucket >= BUCKETS || done >= total {
                    break;
                }
            }
        }
        if pending.len() >= 16 || bucket >= BUCKETS || done >= total {
            data.lock().unwrap().append(&mut pending);
        }
    }
    data.lock().unwrap().append(&mut pending);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_finds_a_sine() {
        let n = 1024;
        let mut re: Vec<f32> = (0..n).map(|i| (2.0 * PI * 50.0 * i as f32 / n as f32).sin()).collect();
        let mut im = vec![0.0; n];
        fft(&mut re, &mut im);
        let mags: Vec<f32> = (0..n / 2).map(|k| (re[k] * re[k] + im[k] * im[k]).sqrt()).collect();
        let best = (0..n / 2).max_by(|&a, &b| mags[a].total_cmp(&mags[b])).unwrap();
        assert_eq!(best, 50);
        assert!((mags[50] - n as f32 / 2.0).abs() < 1.0);
    }
}
