// SPDX-License-Identifier: GPL-3.0-only
//! The playback thread: decodes tracks and feeds the sound server,
//! joining consecutive tracks without gaps when their formats match.

use crate::library::Track;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum State {
    #[default]
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ReplayGain {
    #[default]
    Off,
    Track,
    Album,
}

pub enum Cmd {
    /// track, start position in seconds, start paused
    Play(Arc<Track>, f64, bool),
    SetNext(Option<Arc<Track>>),
    Pause(bool),
    Stop,
    Seek(f64),
    /// linear gain
    Volume(f32),
    ReplayGain(ReplayGain, f32),
    Quit,
}

#[derive(Default, Clone)]
pub struct Status {
    pub state: State,
    /// the track being heard
    pub track: Option<Arc<Track>>,
    /// seconds into `track`
    pub position: f64,
    /// increments whenever the heard track changes
    pub changes: u64,
    /// set when playback stopped by itself after the last track
    pub finished: bool,
    /// a track that could not be played (the app moves on)
    pub failed: Option<(Arc<Track>, String)>,
    /// finished listens, for the statistics (the app takes them)
    pub listens: Vec<Listen>,
    /// bitrate of the last second heard, in kbit/s
    pub kbps: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    /// played to the end (or the next track took over)
    Finished,
    /// the user started another track
    Skipped,
    Stopped,
    Quit,
    Error,
}

impl End {
    pub fn name(self) -> &'static str {
        match self {
            End::Finished => "finished",
            End::Skipped => "skipped",
            End::Stopped => "stopped",
            End::Quit => "quit",
            End::Error => "error",
        }
    }
}

/// One listen of one track, as measured by the playback thread.
#[derive(Clone, Debug)]
pub struct Listen {
    pub track: Arc<Track>,
    pub started: std::time::SystemTime,
    /// seconds of audio actually heard
    pub listened: f64,
    /// track position when it ended, and the furthest position reached
    pub end_pos: f64,
    pub max_pos: f64,
    pub seeks: u32,
    pub pauses: u32,
    pub paused: f64,
    pub end: End,
    /// true when the track followed the previous one by itself
    pub auto: bool,
    /// joined to the previous track without a gap
    pub gapless: bool,
    pub rate: u32,
    pub channels: u8,
}

struct Acc {
    l: Listen,
    last_pos: u64,
    paused_since: Option<Instant>,
}

/// The most recent audio sent to the output, for the visualisations.
pub struct Scope {
    /// left and right (mono files: the same), indexed by frame number
    /// modulo their length
    ring: [Vec<f32>; 2],
    /// frames written in total (same count as the engine's `written`)
    end: u64,
    /// the frame being heard at `at`
    heard: u64,
    at: Instant,
    pub rate: u32,
    pub playing: bool,
    /// bumped whenever the frame numbering starts over (new output stream)
    pub epoch: u64,
}

const SCOPE_LEN: usize = 1 << 16;

impl Default for Scope {
    fn default() -> Self {
        Scope { ring: [vec![0.0; SCOPE_LEN], vec![0.0; SCOPE_LEN]], end: 0, heard: 0, at: Instant::now(), rate: 44100, playing: false, epoch: 0 }
    }
}

impl Scope {
    fn push(&mut self, interleaved: &[f32], ch: usize) {
        let ch = ch.max(1);
        for f in interleaved.chunks_exact(ch) {
            let i = (self.end as usize) % SCOPE_LEN;
            self.ring[0][i] = f[0];
            self.ring[1][i] = f[if ch > 1 { 1 } else { 0 }];
            self.end += 1;
        }
    }

    /// The frame the speakers play now.
    pub fn now(&self) -> u64 {
        let since = if self.playing { (self.at.elapsed().as_secs_f64() * self.rate as f64) as u64 } else { 0 };
        (self.heard + since).min(self.end)
    }

    /// Fills `out` with the samples of channel `ch` (0 or 1) ending at
    /// frame `end`. False if they are not (or no longer) available.
    pub fn window_at(&self, ch: usize, end: u64, out: &mut [f32]) -> bool {
        let n = out.len() as u64;
        if end < n || end > self.end || self.end - end + n > SCOPE_LEN as u64 {
            return false;
        }
        let r = &self.ring[ch.min(1)];
        for (i, o) in out.iter_mut().enumerate() {
            *o = r[((end - n + i as u64) as usize) % SCOPE_LEN];
        }
        true
    }

    /// Fills `out` with the mono mix ending at what is heard now.
    pub fn window(&self, out: &mut [f32]) -> bool {
        let now = self.now();
        if !self.window_at(0, now, out) {
            return false;
        }
        let n = out.len() as u64;
        let r = &self.ring[1];
        for (i, o) in out.iter_mut().enumerate() {
            *o = 0.5 * (*o + r[((now - n + i as u64) as usize) % SCOPE_LEN]);
        }
        true
    }
}

pub struct Player {
    tx: Sender<Cmd>,
    pub status: Arc<Mutex<Status>>,
    pub scope: Arc<Mutex<Scope>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Player {
    pub fn new(waker: ugui::Waker) -> Player {
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let st = status.clone();
        let scope = Arc::new(Mutex::new(Scope::default()));
        let sc = scope.clone();
        let thread = std::thread::Builder::new()
            .name("playback".into())
            .spawn(move || Engine::new(rx, st, sc, waker).run())
            .expect("spawn playback thread");
        Player { tx, status, scope, thread: Some(thread) }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

impl Player {
    /// Stops the playback thread; the last listen is then in the status.
    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn parse_gain(s: &str) -> Option<f32> {
    s.trim().trim_end_matches("dB").trim_end_matches("db").trim().parse().ok()
}

struct Segment {
    /// stream frame index at which this track starts being heard
    at: u64,
    track: Arc<Track>,
    /// track position (frames from the track's start) at `at`
    offset: u64,
}

struct Source {
    dec: fdecode::Decoder,
    track: Arc<Track>,
    /// next frame to be read, counted from the file start
    pos: u64,
    gain: f32,
}

struct Engine {
    /// (frame written, bytes read so far) after each decoded chunk
    rate_marks: std::collections::VecDeque<(u64, u64)>,
    bytes_total: u64,
    last_bytes: u64,
    rx: Receiver<Cmd>,
    status: Arc<Mutex<Status>>,
    scope: Arc<Mutex<Scope>>,
    waker: ugui::Waker,
    out: Option<fpulse::Playback>,
    src: Option<Source>,
    next: Option<Arc<Track>>,
    state: State,
    pending: Vec<f32>,
    pending_pos: usize,
    written: u64,
    segments: VecDeque<Segment>,
    volume: f32,
    rg: ReplayGain,
    preamp: f32,
    last_latency: u64,
    last_status: Instant,
    eof: bool,
    acc: Option<Acc>,
    /// how the next track to be heard was started
    next_auto: bool,
    next_gapless: bool,
    seeking: bool,
}

impl Engine {
    fn new(rx: Receiver<Cmd>, status: Arc<Mutex<Status>>, scope: Arc<Mutex<Scope>>, waker: ugui::Waker) -> Engine {
        Engine {
            rate_marks: Default::default(),
            bytes_total: 0,
            last_bytes: 0,
            rx,
            status,
            scope,
            waker,
            out: None,
            src: None,
            next: None,
            state: State::Stopped,
            pending: Vec::new(),
            pending_pos: 0,
            written: 0,
            segments: VecDeque::new(),
            volume: 1.0,
            rg: ReplayGain::Off,
            preamp: 0.0,
            last_latency: 0,
            last_status: Instant::now(),
            eof: false,
            acc: None,
            next_auto: false,
            next_gapless: false,
            seeking: false,
        }
    }

    fn track_gain(&self, t: &Track) -> f32 {
        let (g, p) = match self.rg {
            ReplayGain::Off => return 1.0,
            ReplayGain::Track => (
                t.tag("REPLAYGAIN_TRACK_GAIN").or(t.tag("REPLAYGAIN_ALBUM_GAIN")),
                t.tag("REPLAYGAIN_TRACK_PEAK").or(t.tag("REPLAYGAIN_ALBUM_PEAK")),
            ),
            ReplayGain::Album => (
                t.tag("REPLAYGAIN_ALBUM_GAIN").or(t.tag("REPLAYGAIN_TRACK_GAIN")),
                t.tag("REPLAYGAIN_ALBUM_PEAK").or(t.tag("REPLAYGAIN_TRACK_PEAK")),
            ),
        };
        let Some(db) = g.and_then(parse_gain) else { return 1.0 };
        let mut lin = 10f32.powf((db + self.preamp) / 20.0);
        if let Some(peak) = p.and_then(|s| s.trim().parse::<f32>().ok()).filter(|p| *p > 0.0) {
            lin = lin.min(1.0 / peak);
        }
        lin
    }

    fn open_source(&self, t: &Arc<Track>, offset_secs: f64) -> Result<Source, String> {
        let mut dec = fdecode::Decoder::open(&t.path).map_err(|e| e.to_string())?;
        let rate = dec.info().sample_rate as f64;
        let mut pos = t.start + (offset_secs.max(0.0) * rate) as u64;
        if pos > 0 {
            pos = dec.seek(pos).map_err(|e| e.to_string())?;
        }
        Ok(Source { dec, track: t.clone(), pos, gain: self.track_gain(t) })
    }

    fn format_of(s: &Source) -> (u32, u8) {
        (s.dec.info().sample_rate, s.dec.info().channels)
    }

    fn publish(&mut self, force: bool) {
        if !force && self.last_status.elapsed() < Duration::from_millis(50) {
            return;
        }
        self.last_status = Instant::now();
        if let Some(o) = self.out.as_mut() {
            if let Ok(l) = o.latency_frames() {
                self.last_latency = l;
            }
        }
        let heard = self.written.saturating_sub(self.last_latency);
        {
            let mut sc = self.scope.lock().unwrap();
            if sc.end != self.written {
                // the output was reopened: start over
                let epoch = sc.epoch + 1;
                *sc = Scope { end: self.written, epoch, ..Scope::default() };
            }
            // Follow the output's clock smoothly: its latency figures jitter
            // by milliseconds, which would make the picture stutter.
            let playing = self.state == State::Playing;
            let predicted = sc.now() as i64;
            let diff = heard as i64 - predicted;
            if playing && sc.playing && diff.abs() < sc.rate as i64 / 10 {
                sc.heard = (predicted + diff / 8).max(0) as u64;
            } else {
                sc.heard = heard;
            }
            sc.at = Instant::now();
            sc.rate = self.out.as_ref().map(|o| o.rate()).unwrap_or(44100);
            sc.playing = self.state == State::Playing;
        }
        while self.segments.len() > 1 && self.segments[1].at <= heard {
            self.segments.pop_front();
        }
        let rate = self.out.as_ref().map(|o| o.rate()).unwrap_or(44100) as f64;
        // bitrate over the last second heard
        let kbps = {
            let at = |f: u64| self.rate_marks.iter().find(|m| m.0 >= f).copied();
            match (at(heard.saturating_sub(rate as u64)), at(heard)) {
                (Some(a), Some(b)) if b.0 > a.0 => Some(((b.1 - a.1) as f64 * 8.0 / ((b.0 - a.0) as f64 / rate) / 1000.0).round() as u32),
                _ => None,
            }
        };
        let mut st = self.status.lock().unwrap();
        st.kbps = if self.state == State::Stopped { None } else { kbps };
        let old = st.track.clone();
        st.state = self.state;
        match self.segments.front() {
            Some(seg) => {
                let frames = heard.saturating_sub(seg.at) + seg.offset;
                st.position = frames as f64 / rate;
                st.track = Some(seg.track.clone());
                let t = seg.track.clone();
                drop(st);
                self.track_listen(&t, frames, rate as u32);
                st = self.status.lock().unwrap();
            }
            None => {
                if self.state == State::Stopped {
                    st.track = None;
                }
                st.position = 0.0;
            }
        }
        let changed = match (&old, &st.track) {
            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        if changed {
            st.changes += 1;
        }
        drop(st);
        if changed || force {
            self.waker.wake();
        }
    }

    /// Closes the current listen and hands it to the app.
    fn end_listen(&mut self, end: End) {
        if let Some(mut a) = self.acc.take() {
            if let Some(ps) = a.paused_since {
                a.l.paused += ps.elapsed().as_secs_f64();
            }
            a.l.end = end;
            if a.l.listened > 0.5 || end == End::Error {
                self.status.lock().unwrap().listens.push(a.l);
            }
        }
    }

    /// Bookkeeping of what is being heard, called whenever the position
    /// is recomputed.
    fn track_listen(&mut self, track: &Arc<Track>, pos: u64, rate: u32) {
        let same = self.acc.as_ref().is_some_and(|a| Arc::ptr_eq(&a.l.track, track));
        if !same {
            self.end_listen(End::Finished);
            let channels = self.out.as_ref().map(|o| o.channels()).unwrap_or(0);
            self.acc = Some(Acc {
                l: Listen {
                    track: track.clone(),
                    started: std::time::SystemTime::now(),
                    listened: 0.0,
                    end_pos: 0.0,
                    max_pos: 0.0,
                    seeks: 0,
                    pauses: 0,
                    paused: 0.0,
                    end: End::Finished,
                    auto: std::mem::replace(&mut self.next_auto, true),
                    gapless: std::mem::replace(&mut self.next_gapless, true),
                    rate,
                    channels,
                },
                last_pos: pos,
                paused_since: None,
            });
        }
        let a = self.acc.as_mut().unwrap();
        if pos > a.last_pos && pos - a.last_pos < rate as u64 * 2 {
            a.l.listened += (pos - a.last_pos) as f64 / rate as f64;
        }
        a.last_pos = pos;
        a.l.end_pos = pos as f64 / rate as f64;
        a.l.max_pos = a.l.max_pos.max(a.l.end_pos);
    }

    fn fail(&mut self, t: &Arc<Track>, msg: String) {
        self.end_listen(End::Finished);
        self.stop();
        let mut st = self.status.lock().unwrap();
        st.failed = Some((t.clone(), msg));
        drop(st);
        self.publish(true);
    }

    fn stop(&mut self) {
        self.out = None;
        self.src = None;
        self.pending.clear();
        self.pending_pos = 0;
        self.segments.clear();
        self.written = 0;
        self.state = State::Stopped;
        self.eof = false;
    }

    /// Starts `t` from scratch (new stream if the format differs).
    fn start(&mut self, t: Arc<Track>, offset: f64) {
        if std::mem::take(&mut self.seeking) {
            if let Some(a) = self.acc.as_mut() {
                a.l.seeks += 1;
                a.last_pos = u64::MAX; // the jump is not listening time
            }
        }
        let src = match self.open_source(&t, offset) {
            Ok(s) => s,
            Err(e) => return self.fail(&t, e),
        };
        let (rate, ch) = Self::format_of(&src);
        let reuse = self.out.as_ref().is_some_and(|o| o.rate() == rate && o.channels() == ch);
        if reuse {
            let o = self.out.as_mut().unwrap();
            let _ = o.flush();
            let _ = o.set_paused(false);
        } else {
            self.out = None;
            match fpulse::Playback::open("foolin2000", "Music", rate, ch) {
                Ok(mut o) => {
                    let _ = o.set_volume(self.volume);
                    self.out = Some(o);
                }
                Err(e) => return self.fail(&t, format!("cannot open audio output: {e}")),
            }
        }
        self.pending.clear();
        self.pending_pos = 0;
        self.segments.clear();
        self.segments.push_back(Segment { at: self.written, track: t, offset: src.pos - src.track.start });
        self.src = Some(src);
        self.state = State::Playing;
        self.eof = false;
        {
            let mut st = self.status.lock().unwrap();
            st.finished = false;
            st.failed = None;
        }
        self.publish(true);
    }

    /// The current source ran out: continue with the next track if possible.
    fn advance(&mut self) {
        let Some(next) = self.next.take() else {
            self.eof = true;
            return;
        };
        let cur = self.src.as_ref();
        // consecutive tracks of one cue sheet image: keep decoding
        if let Some(c) = cur {
            if c.track.path == next.path && c.track.end == Some(next.start) && c.pos == next.start {
                let gain = self.track_gain(&next);
                let s = self.src.as_mut().unwrap();
                s.track = next.clone();
                s.gain = gain;
                let at = self.written + (self.pending.len() - self.pending_pos) as u64 / self.out.as_ref().map(|o| o.channels() as u64).unwrap_or(2);
                self.segments.push_back(Segment { at, track: next, offset: 0 });
                return;
            }
        }
        match self.open_source(&next, 0.0) {
            Ok(src) => {
                let fmt = Self::format_of(&src);
                let same = self.out.as_ref().is_some_and(|o| (o.rate(), o.channels()) == fmt);
                if same {
                    let ch = fmt.1 as u64;
                    let at = self.written + (self.pending.len() - self.pending_pos) as u64 / ch;
                    self.segments.push_back(Segment { at, track: next, offset: 0 });
                    self.src = Some(src);
                } else {
                    // different format: let the old stream play out first
                    self.flush_pending();
                    if let Some(o) = self.out.as_mut() {
                        let _ = o.drain();
                    }
                    self.start(next, 0.0);
                }
            }
            Err(e) => {
                // let what is buffered play, then report
                self.flush_pending();
                if let Some(o) = self.out.as_mut() {
                    let _ = o.drain();
                }
                self.fail(&next, e);
            }
        }
    }

    fn flush_pending(&mut self) {
        if let Some(o) = self.out.as_mut() {
            let rest = &self.pending[self.pending_pos..];
            if o.write(rest).is_ok() {
                self.written += rest.len() as u64 / o.channels() as u64;
                self.scope.lock().unwrap().push(rest, o.channels() as usize);
            }
        }
        self.pending.clear();
        self.pending_pos = 0;
    }

    /// Decodes the next chunk into `pending`.
    fn decode(&mut self) {
        let Some(src) = self.src.as_mut() else {
            self.eof = true;
            return;
        };
        let ch = src.dec.info().channels.max(1) as usize;
        self.pending.clear();
        self.pending_pos = 0;
        let end = src.track.end;
        if end.is_some_and(|e| src.pos >= e) {
            self.advance();
            return;
        }
        match src.dec.read(&mut self.pending) {
            Ok(0) => {
                self.advance();
            }
            Ok(n) => {
                let mut n = n as u64;
                if let Some(e) = end {
                    if src.pos + n > e {
                        n = e - src.pos;
                        self.pending.truncate(n as usize * ch);
                    }
                }
                src.pos += n;
                // bytes read for this chunk, for the current bitrate
                let b = src.dec.byte_pos();
                let d = b.wrapping_sub(self.last_bytes);
                self.last_bytes = b;
                if d < 1 << 22 {
                    self.bytes_total += d;
                }
                if self.rate_marks.back().is_some_and(|m| m.0 > self.written + n) {
                    self.rate_marks.clear(); // a new output stream counts from 0
                }
                self.rate_marks.push_back((self.written + n, self.bytes_total));
                if self.rate_marks.len() > 400 {
                    self.rate_marks.pop_front();
                }
                // (the volume is applied by the sound server: at once)
                let g = src.gain;
                if g != 1.0 {
                    for s in &mut self.pending {
                        *s *= g;
                    }
                }
            }
            Err(e) => {
                let t = src.track.clone();
                eprintln!("foolin2000: decode error in {}: {e}", t.path.display());
                self.advance();
            }
        }
    }

    fn handle(&mut self, c: Cmd) -> bool {
        match c {
            Cmd::Quit => {
                self.end_listen(End::Quit);
                return false;
            }
            Cmd::Play(t, off, paused) => {
                self.end_listen(End::Skipped);
                self.next_auto = false;
                self.next_gapless = false;
                self.start(t, off);
                if paused && self.state == State::Playing {
                    // nothing has been written yet, so nothing is heard
                    if let Some(o) = self.out.as_mut() {
                        let _ = o.set_paused(true);
                    }
                    self.state = State::Paused;
                    self.publish(true);
                }
            }
            Cmd::SetNext(n) => self.next = n,
            Cmd::Pause(p) => {
                if self.state != State::Stopped {
                    if let Some(o) = self.out.as_mut() {
                        let _ = o.set_paused(p);
                    }
                    self.state = if p { State::Paused } else { State::Playing };
                    if let Some(a) = self.acc.as_mut() {
                        match (p, a.paused_since) {
                            (true, None) => {
                                a.l.pauses += 1;
                                a.paused_since = Some(Instant::now());
                            }
                            (false, Some(ps)) => {
                                a.l.paused += ps.elapsed().as_secs_f64();
                                a.paused_since = None;
                            }
                            _ => {}
                        }
                    }
                    self.publish(true);
                }
            }
            Cmd::Stop => {
                self.end_listen(End::Stopped);
                self.stop();
                self.publish(true);
            }
            Cmd::Seek(secs) => {
                if let Some(seg) = self.segments.front() {
                    let t = seg.track.clone();
                    let was_paused = self.state == State::Paused;
                    self.seeking = true;
                    self.start(t, secs);
                    if was_paused {
                        if let Some(o) = self.out.as_mut() {
                            let _ = o.set_paused(true);
                        }
                        self.state = State::Paused;
                        self.publish(true);
                    }
                }
            }
            Cmd::Volume(v) => {
                self.volume = v;
                if let Some(o) = self.out.as_mut() {
                    let _ = o.set_volume(v);
                }
            }
            Cmd::ReplayGain(m, pre) => {
                self.rg = m;
                self.preamp = pre;
                if let Some(s) = self.src.as_ref() {
                    let t = s.track.clone();
                    let g = self.track_gain(&t);
                    self.src.as_mut().unwrap().gain = g;
                }
            }
        }
        true
    }

    fn run(mut self) {
        loop {
            // commands
            let idle = self.state != State::Playing;
            let cmd = if idle {
                match self.rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                self.rx.try_recv().ok()
            };
            if let Some(c) = cmd {
                if !self.handle(c) {
                    return;
                }
                continue;
            }
            if self.state != State::Playing {
                continue;
            }
            // feed the output
            if self.pending_pos >= self.pending.len() {
                if self.eof {
                    // everything is written: wait for it to be heard
                    if let Some(o) = self.out.as_mut() {
                        let _ = o.drain();
                    }
                    self.publish(true);
                    self.end_listen(End::Finished);
                    self.stop();
                    self.status.lock().unwrap().finished = true;
                    self.publish(true);
                    continue;
                }
                self.decode();
                continue;
            }
            let Some(o) = self.out.as_mut() else {
                self.stop();
                continue;
            };
            let ch = o.channels() as usize;
            match o.write_timeout(&self.pending[self.pending_pos..], Duration::from_millis(40)) {
                Ok(n) => {
                    self.scope.lock().unwrap().push(&self.pending[self.pending_pos..self.pending_pos + n], ch);
                    self.pending_pos += n;
                    self.written += (n / ch) as u64;
                }
                Err(e) => {
                    eprintln!("foolin2000: audio output error: {e}");
                    let t = self.segments.front().map(|s| s.track.clone());
                    self.stop();
                    if let Some(t) = t {
                        self.fail(&t, format!("audio output error: {e}"));
                    }
                    continue;
                }
            }
            self.publish(false);
        }
    }
}
