// SPDX-License-Identifier: GPL-3.0-only
//! Playback statistics.
//!
//! Every listen is appended as one line to `plays.tsv`, and other signals
//! (ratings, searches that were used, playlist edits) to `events.tsv`, in
//! the statistics folder (by default `logs` inside the first music folder).
//! The files are never rewritten. Per-track figures (play count, skips,
//! first/last played, time listened, rating) are rebuilt from them at
//! startup and kept up to date while playing.

use crate::library::Track;
use crate::player::{End, Listen};
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Default)]
pub struct TrackStats {
    pub plays: u32,
    pub skips: u32,
    /// unix seconds, 0 = never
    pub first: i64,
    pub last: i64,
    /// seconds listened in total
    pub listened: f64,
    /// 1..=5, 0 = not rated
    pub rating: u8,
    /// the user has rated it (0 included), so a rating tag in the file
    /// no longer counts
    pub rated: bool,
}

#[derive(Default)]
struct Agg {
    by_path: HashMap<(Vec<u8>, u32), TrackStats>,
    /// artist/album/title/length → path key, to follow moved files
    by_tags: HashMap<String, (Vec<u8>, u32)>,
}

static AGG: LazyLock<RwLock<Agg>> = LazyLock::new(|| RwLock::new(Agg::default()));

fn tag_key(artist: &str, album: &str, title: &str, duration: f64) -> String {
    use crate::search::fold;
    format!("{}\u{1}{}\u{1}{}\u{1}{}", fold(artist), fold(album), fold(title), duration.round() as i64)
}

fn track_tag_key(t: &Track) -> Option<String> {
    let title = t.tag("TITLE")?;
    Some(tag_key(&t.artist().unwrap_or_default(), t.tag("ALBUM").unwrap_or(""), title, t.duration))
}

/// The statistics of a track (None if it was never played or rated).
pub fn get(t: &Track) -> Option<TrackStats> {
    let agg = AGG.read().ok()?;
    let k = (t.path.as_os_str().as_bytes().to_vec(), t.subsong);
    if let Some(s) = agg.by_path.get(&k) {
        return Some(*s);
    }
    let pk = agg.by_tags.get(&track_tag_key(t)?)?;
    agg.by_path.get(pk).copied()
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[repr(C)]
struct Tm {
    sec: i32,
    min: i32,
    hour: i32,
    mday: i32,
    mon: i32,
    year: i32,
    wday: i32,
    yday: i32,
    isdst: i32,
    gmtoff: i64,
    zone: *const u8,
}

unsafe extern "C" {
    fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
}

/// The local UTC offset in seconds at time `t`.
pub fn utc_offset(t: i64) -> i64 {
    let mut tm = Tm { sec: 0, min: 0, hour: 0, mday: 0, mon: 0, year: 0, wday: 0, yday: 0, isdst: 0, gmtoff: 0, zone: std::ptr::null() };
    // SAFETY: localtime_r writes only into `tm`, which outlives the call.
    let r = unsafe { localtime_r(&t, &mut tm) };
    if r.is_null() { 0 } else { tm.gmtoff }
}

/// (year, month, day) of a day count since 1970-01-01.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// "2026-12-14 18:05" in local time.
pub fn local_date_time(t: i64) -> String {
    let l = t + utc_offset(t);
    let (y, m, d) = civil(l.div_euclid(86_400));
    let s = l.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", s / 3600, s / 60 % 60)
}

pub fn iso_utc(t: i64) -> String {
    let (y, m, d) = civil(t.div_euclid(86_400));
    let s = t.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// Text field: tabs and line breaks become spaces.
fn esc(s: &str) -> String {
    s.chars().map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c }).collect()
}

/// Paths keep every byte: non-UTF-8 bytes and backslashes are written as
/// `\xHH`.
fn esc_path(p: &Path) -> String {
    let mut out = String::new();
    for chunk in p.as_os_str().as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' | '\t' | '\n' | '\r' => out.push_str(&format!("\\x{:02x}", c as u32)),
                c => out.push(c),
            }
        }
        for b in chunk.invalid() {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

fn unesc_path(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1] == b'x' {
            if let Ok(v) = u8::from_str_radix(&s[i + 2..i + 4], 16) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// What the app knows about a listen beyond what the player measured.
pub struct Context<'a> {
    pub playlist: &'a str,
    pub order: &'a str,
    pub replaygain: &'a str,
    pub volume_db: f32,
}

const PLAYS_HEADER: &str = "start_utc\tstart_unix\tutc_offset_min\tsession\tpath\tsubsong\tartist\talbum_artist\talbum\ttitle\ttrack\tdisc\tdate\tgenre\tcomposer\tduration\tlistened\tend_pos\tmax_pos\tfraction\tend\tcounted\tskip\tseeks\tpauses\tpaused\tauto\tgapless\tprev_path\tprev_subsong\tplaylist\torder\treplaygain\tvolume_db\tcodec\tsample_rate\tchannels\tbits\tbitrate";
const EVENTS_HEADER: &str = "time_utc\ttime_unix\tutc_offset_min\tsession\tkind\tpath\tsubsong\tartist\talbum\ttitle\tvalue";

pub struct Recorder {
    dir: PathBuf,
    session: i64,
    last_activity: i64,
    prev: Option<(PathBuf, u32)>,
    pub error: Option<String>,
}

/// A listen counts as a play after half the track or four minutes.
pub fn counts(listened: f64, duration: f64) -> bool {
    listened >= 240.0 || (duration > 0.0 && listened >= duration * 0.5)
}

fn apply(agg: &mut Agg, key: (Vec<u8>, u32), tkey: Option<String>, start: i64, listened: f64, counted: bool, skip: bool) {
    let s = agg.by_path.entry(key.clone()).or_default();
    if counted {
        s.plays += 1;
        if s.first == 0 || start < s.first {
            s.first = start;
        }
        s.last = s.last.max(start);
    }
    if skip {
        s.skips += 1;
    }
    s.listened += listened;
    if let Some(k) = tkey {
        agg.by_tags.insert(k, key);
    }
}

impl Recorder {
    /// Opens the statistics folder and rebuilds the per-track figures.
    pub fn open(dir: PathBuf) -> Recorder {
        let mut r = Recorder { dir, session: 0, last_activity: 0, prev: None, error: None };
        r.load();
        r
    }

    fn load(&mut self) {
        let mut agg = Agg::default();
        if let Ok(data) = std::fs::read(self.dir.join("plays.tsv")) {
            let text = String::from_utf8_lossy(&data);
            let mut cols: HashMap<&str, usize> = HashMap::new();
            for (n, line) in text.lines().enumerate() {
                let f: Vec<&str> = line.split('\t').collect();
                if n == 0 || line.starts_with("start_utc") {
                    cols = f.iter().enumerate().map(|(i, c)| (*c, i)).collect();
                    continue;
                }
                let g = |c: &str| cols.get(c).and_then(|&i| f.get(i)).copied().unwrap_or("");
                let path = unesc_path(g("path"));
                let sub: u32 = g("subsong").parse().unwrap_or(0);
                let start: i64 = g("start_unix").parse().unwrap_or(0);
                let listened: f64 = g("listened").parse().unwrap_or(0.0);
                let duration: f64 = g("duration").parse().unwrap_or(0.0);
                let tkey = (!g("title").is_empty()).then(|| tag_key(g("artist"), g("album"), g("title"), duration));
                apply(&mut agg, (path, sub), tkey, start, listened, g("counted") == "1", g("skip") == "1");
                self.session = self.session.max(g("session").parse().unwrap_or(0));
                self.last_activity = self.last_activity.max(start + listened as i64);
            }
        }
        if let Ok(data) = std::fs::read(self.dir.join("events.tsv")) {
            let text = String::from_utf8_lossy(&data);
            for line in text.lines().skip(1) {
                let f: Vec<&str> = line.split('\t').collect();
                if f.get(4) == Some(&"rating") {
                    let key = (unesc_path(f.get(5).unwrap_or(&"")), f.get(6).and_then(|s| s.parse().ok()).unwrap_or(0));
                    let v = f.get(10).and_then(|s| s.parse().ok()).unwrap_or(0);
                    let e = agg.by_path.entry(key).or_default();
                    e.rating = v;
                    e.rated = true;
                }
            }
        }
        if let Ok(mut a) = AGG.write() {
            *a = agg;
        }
    }

    fn append(&mut self, file: &str, header: &str, line: &str) {
        let res = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            let p = self.dir.join(file);
            let new = !p.exists();
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
            let mut buf = String::new();
            if new {
                buf.push_str(header);
                buf.push('\n');
            }
            buf.push_str(line);
            buf.push('\n');
            f.write_all(buf.as_bytes())
        })();
        if let Err(e) = res {
            self.error = Some(format!("cannot write statistics to {}: {e}", self.dir.display()));
        }
    }

    /// Listening sessions are separated by 30 minutes of silence.
    fn session_for(&mut self, t: i64) -> i64 {
        if self.session == 0 || t - self.last_activity > 30 * 60 {
            self.session += 1;
            self.prev = None;
        }
        self.session
    }

    pub fn record(&mut self, l: &Listen, ctx: &Context) {
        let t = &l.track;
        let start = l.started.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let session = self.session_for(start);
        let counted = counts(l.listened, t.duration);
        let skip = !counted && l.end == End::Skipped;
        let tag = |k: &str| esc(t.tag_all(k).as_deref().unwrap_or(""));
        let (prev_path, prev_sub) = match &self.prev {
            Some((p, s)) => (esc_path(p), s.to_string()),
            None => (String::new(), String::new()),
        };
        let fraction = if t.duration > 0.0 { (l.max_pos / t.duration).min(1.0) } else { 0.0 };
        let fields: Vec<String> = vec![
            iso_utc(start),
            start.to_string(),
            (utc_offset(start) / 60).to_string(),
            session.to_string(),
            esc_path(&t.path),
            t.subsong.to_string(),
            esc(&t.artist().unwrap_or_default()),
            esc(&t.album_artist().unwrap_or_default()),
            tag("ALBUM"),
            tag("TITLE"),
            t.track_number().map(|n| n.to_string()).unwrap_or_default(),
            t.disc_number().map(|n| n.to_string()).unwrap_or_default(),
            tag("DATE"),
            tag("GENRE"),
            tag("COMPOSER"),
            format!("{:.3}", t.duration),
            format!("{:.3}", l.listened),
            format!("{:.3}", l.end_pos),
            format!("{:.3}", l.max_pos),
            format!("{fraction:.4}"),
            l.end.name().to_string(),
            u8::from(counted).to_string(),
            u8::from(skip).to_string(),
            l.seeks.to_string(),
            l.pauses.to_string(),
            format!("{:.1}", l.paused),
            u8::from(l.auto).to_string(),
            u8::from(l.gapless).to_string(),
            prev_path,
            prev_sub,
            esc(ctx.playlist),
            ctx.order.to_string(),
            ctx.replaygain.to_string(),
            format!("{:.1}", ctx.volume_db),
            esc(&t.codec),
            l.rate.to_string(),
            l.channels.to_string(),
            t.bits.to_string(),
            t.bitrate.to_string(),
        ];
        self.append("plays.tsv", PLAYS_HEADER, &fields.join("\t"));
        self.last_activity = start + (l.listened + l.paused) as i64;
        self.prev = Some((t.path.clone(), t.subsong));
        if let Ok(mut a) = AGG.write() {
            apply(&mut a, (t.path.as_os_str().as_bytes().to_vec(), t.subsong), track_tag_key(t), start, l.listened, counted, skip);
        }
    }

    /// Records another kind of signal about a track (or none).
    pub fn event(&mut self, kind: &str, track: Option<&Track>, value: &str) {
        let now = now();
        let session = self.session_for(now);
        self.last_activity = self.last_activity.max(now);
        let (p, s, ar, al, ti) = match track {
            Some(t) => (
                esc_path(&t.path),
                t.subsong.to_string(),
                esc(&t.artist().unwrap_or_default()),
                esc(t.tag("ALBUM").unwrap_or("")),
                esc(t.tag("TITLE").unwrap_or("")),
            ),
            None => Default::default(),
        };
        let line = [iso_utc(now), now.to_string(), (utc_offset(now) / 60).to_string(), session.to_string(), kind.to_string(), p, s, ar, al, ti, esc(value)].join("\t");
        self.append("events.tsv", EVENTS_HEADER, &line);
    }

    pub fn rate(&mut self, t: &Track, rating: u8) {
        self.event("rating", Some(t), &rating.to_string());
        if let Ok(mut a) = AGG.write() {
            let e = a.by_path.entry((t.path.as_os_str().as_bytes().to_vec(), t.subsong)).or_default();
            e.rating = rating;
            e.rated = true;
        }
    }
}

/// A track's rating, 0 (none) to 5: the user's own (where "no rating"
/// counts too), or else the one a tagger wrote into the file. Taggers
/// use several scales: 1-5, 1-10, 0-100, and FMPS_RATING from 0 to 1.
pub fn rating(t: &Track) -> u8 {
    if let Some(s) = get(t).filter(|s| s.rated) {
        return s.rating;
    }
    rating_tag(t.tag("RATING"), t.tag("FMPS_RATING"))
}

fn rating_tag(rating: Option<&str>, fmps: Option<&str>) -> u8 {
    let num = |v: Option<&str>| v.and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v > 0.0);
    let stars = if let Some(v) = num(rating) {
        if v <= 5.0 {
            v
        } else if v <= 10.0 {
            v / 2.0
        } else if v <= 100.0 {
            v / 20.0
        } else {
            return 0;
        }
    } else if let Some(v) = num(fmps).filter(|v| *v <= 1.0) {
        v * 5.0
    } else {
        return 0;
    };
    stars.round().clamp(1.0, 5.0) as u8
}

/// Values for display-format fields.
pub fn field(t: &Track, name: &str) -> Option<String> {
    let s = get(t);
    Some(match name {
        "playcount" => s.map(|s| s.plays).unwrap_or(0).to_string(),
        "skipcount" => s.map(|s| s.skips).unwrap_or(0).to_string(),
        "lastplayed" => local_date_time(s.filter(|s| s.last > 0)?.last),
        "firstplayed" => local_date_time(s.filter(|s| s.first > 0)?.first),
        "listened" => crate::fmt::format_duration(s.filter(|s| s.listened > 0.0)?.listened),
        "rating" => {
            let r = rating(t);
            if r == 0 {
                // empty, not None: the raw RATING tag must not show through
                return Some(String::new());
            }
            "★".repeat(r as usize) + &"☆".repeat(5 - r as usize)
        }
        "added" => local_date_time(t.mtime).get(..10)?.to_string(),
        _ => return None,
    })
}

/// Numeric values for search comparisons; dates are ages in days.
pub fn numeric(t: &Track, name: &str) -> Option<f64> {
    let s = get(t).unwrap_or_default();
    let age = |ts: i64| if ts > 0 { (now() - ts) as f64 / 86_400.0 } else { f64::INFINITY };
    Some(match name {
        "playcount" => s.plays as f64,
        "skipcount" => s.skips as f64,
        "rating" => rating(t) as f64,
        "listened" => s.listened / 60.0,
        "lastplayed" => age(s.last),
        "firstplayed" => age(s.first),
        "added" => age(t.mtime),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_ratings_on_any_scale_become_stars() {
        use super::rating_tag;
        assert_eq!(rating_tag(Some("3"), None), 3);
        assert_eq!(rating_tag(Some(" 8 "), None), 4);
        assert_eq!(rating_tag(Some("60"), None), 3);
        assert_eq!(rating_tag(Some("1"), None), 1);
        assert_eq!(rating_tag(None, Some("0.8")), 4);
        assert_eq!(rating_tag(Some("0"), None), 0);
        assert_eq!(rating_tag(Some("great"), None), 0);
        assert_eq!(rating_tag(Some("255"), None), 0);
    }

    use super::*;

    #[test]
    fn dates() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_797_206_400), "2026-12-14T00:00:00Z");
        assert_eq!(civil(-1), (1969, 12, 31));
    }

    #[test]
    fn path_escaping_roundtrips() {
        use std::os::unix::ffi::OsStringExt;
        let p = PathBuf::from(std::ffi::OsString::from_vec(b"/m/Path\xe9tique\\x.flac".to_vec()));
        assert_eq!(unesc_path(&esc_path(&p)), p.as_os_str().as_bytes());
    }

    #[test]
    fn counting_rule() {
        assert!(counts(120.0, 200.0));
        assert!(counts(240.0, 3600.0));
        assert!(!counts(30.0, 200.0));
    }
}
