// SPDX-License-Identifier: GPL-3.0-only
//! The media library: tracks found under the music folders, an on-disk
//! index so startup is instant, and a background scanner.

use crate::cue;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

/// File extensions the decoder handles.
pub const AUDIO_EXTS: &[&str] = &["flac", "mp3", "m4a", "mp4", "wav", "ogg"];

pub fn is_audio(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

pub fn is_cue(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("cue"))
}

#[derive(Debug, Clone, Default)]
pub struct Track {
    /// The audio file.
    pub path: PathBuf,
    /// For tracks defined by a cue sheet: the sheet and the track number.
    pub cue: Option<PathBuf>,
    pub subsong: u32,
    /// first and last frame (exclusive) inside the file, for cue tracks
    pub start: u64,
    pub end: Option<u64>,
    pub mtime: i64,
    pub size: u64,
    pub duration: f64,
    pub sample_rate: u32,
    pub channels: u8,
    pub bits: u8,
    pub codec: String,
    pub bitrate: u32,
    pub tags: Vec<(String, String)>,
}

impl Track {
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
    }

    /// All values of a tag joined with ", ".
    pub fn tag_all(&self, key: &str) -> Option<String> {
        let v: Vec<&str> = self.tags.iter().filter(|(k, v)| k == key && !v.is_empty()).map(|(_, v)| v.as_str()).collect();
        if v.is_empty() { None } else { Some(v.join(", ")) }
    }

    pub fn artist(&self) -> Option<String> {
        self.tag_all("ARTIST").or_else(|| self.tag_all("ALBUMARTIST"))
    }

    pub fn album_artist(&self) -> Option<String> {
        self.tag("ALBUMARTIST")
            .or_else(|| self.tag("ALBUM ARTIST"))
            .map(|s| s.to_string())
            .or_else(|| self.tag_all("ARTIST"))
    }

    pub fn title(&self) -> String {
        match self.tag("TITLE") {
            Some(t) => t.to_string(),
            None => self.file_stem(),
        }
    }

    pub fn file_stem(&self) -> String {
        self.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    pub fn year(&self) -> Option<&str> {
        let d = self.tag("DATE").or_else(|| self.tag("YEAR"))?;
        Some(d.get(..4).filter(|y| y.chars().all(|c| c.is_ascii_digit())).unwrap_or(d))
    }

    pub fn track_number(&self) -> Option<u32> {
        self.tag("TRACKNUMBER").and_then(|t| t.split('/').next()?.trim().parse().ok())
    }

    pub fn disc_number(&self) -> Option<u32> {
        self.tag("DISCNUMBER").and_then(|t| t.split('/').next()?.trim().parse().ok())
    }

    /// Key that identifies this track across sessions.
    pub fn key(&self) -> (u64, u32) {
        path_key(&self.path, self.subsong)
    }

    /// Reads a single file outside the library.
    pub fn from_file(path: &Path) -> Option<Track> {
        let md = std::fs::metadata(path).ok()?;
        let (info, tags) = fdecode::read_meta(path).ok()?;
        let mut t = Track {
            path: path.to_path_buf(),
            mtime: mtime(&md),
            size: md.len(),
            ..Default::default()
        };
        fill_info(&mut t, &info);
        t.tags = clean_tags(tags.fields);
        Some(t)
    }

    /// A stand-in until the library has read the file (sample_rate is 0).
    pub fn placeholder(path: &Path, subsong: u32) -> Track {
        Track { path: path.to_path_buf(), subsong, ..Default::default() }
    }
}

fn mtime(md: &std::fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Trims values and drops empty ones.
fn clean_tags(v: Vec<(String, String)>) -> Vec<(String, String)> {
    v.into_iter()
        .map(|(k, v)| (k, v.trim().trim_matches('\0').to_string()))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

fn fill_info(t: &mut Track, info: &fdecode::Info) {
    t.sample_rate = info.sample_rate;
    t.channels = info.channels;
    t.bits = info.bits_per_sample.unwrap_or(0) as u8;
    t.codec = info.codec.to_string();
    t.bitrate = info.bitrate.unwrap_or(0);
    t.duration = match (info.frames, info.sample_rate) {
        (Some(f), r) if r > 0 => f as f64 / r as f64,
        _ => 0.0,
    };
}

#[derive(Default)]
pub struct Library {
    pub tracks: Vec<Arc<Track>>,
    /// by (hash of the path, subsong): no second copy of every path
    pub by_key: HashMap<(u64, u32), Arc<Track>>,
}

impl Library {
    pub fn from_tracks(tracks: Vec<Arc<Track>>) -> Library {
        let by_key = tracks.iter().map(|t| (path_key(&t.path, t.subsong), t.clone())).collect();
        Library { tracks, by_key }
    }

    pub fn get(&self, path: &Path, subsong: u32) -> Option<Arc<Track>> {
        // a hash collision (vanishingly rare) only makes a lookup miss
        self.by_key.get(&path_key(path, subsong)).filter(|t| t.path == path).cloned()
    }
}

/// The tracks one FILE entry of a cue sheet cuts out of its audio file.
fn cue_file_tracks(cue_path: &Path, sheet: &cue::CueSheet, file: &cue::CueFile, audio: &Path, stamp: i64, size: u64) -> Vec<Track> {
    let Ok((info, tags)) = fdecode::read_meta(audio) else { return Vec::new() };
    let mut out = Vec::new();
            let rate = info.sample_rate.max(1) as u64;
            let total = info.frames;
            for (i, ct) in file.tracks.iter().enumerate() {
                let start = ct.start_frames_75 * rate / 75;
                let end = file.tracks.get(i + 1).map(|n| n.start_frames_75 * rate / 75).or(total);
                let mut t = Track {
                    path: audio.to_path_buf(),
                    cue: Some(cue_path.to_path_buf()),
                    subsong: ct.number,
                    start,
                    end,
                    mtime: stamp,
                    size,
                    ..Default::default()
                };
                fill_info(&mut t, &info);
                t.duration = end.map(|e| e.saturating_sub(start) as f64 / rate as f64).unwrap_or(0.0);
                // the file's own tags first, then the sheet's override them
                let mut tg: Vec<(String, String)> = clean_tags(tags.fields.clone())
                    .into_iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "TITLE" | "TRACKNUMBER" | "TRACKTOTAL" | "CUESHEET"))
                    .collect();
                let mut set = |k: &str, v: &str| {
                    let v = v.trim();
                    if v.is_empty() {
                        return;
                    }
                    tg.retain(|(kk, _)| kk != k);
                    tg.push((k.to_string(), v.to_string()));
                };
                set("ALBUM", &sheet.title);
                if !sheet.performer.is_empty() {
                    set("ALBUMARTIST", &sheet.performer);
                }
                set("ARTIST", if ct.performer.is_empty() { &sheet.performer } else { &ct.performer });
                set("TITLE", &ct.title);
                set("TRACKNUMBER", &ct.number.to_string());
                set("TRACKTOTAL", &file.tracks.len().to_string());
                for (k, v) in &sheet.rem {
                    set(k, v);
                }
                for (k, v) in &ct.rem {
                    set(k, v);
                }
                t.tags = tg;
                out.push(t);
            }
    out
}

/// Reads the cue-sheet tracks of an audio file directly, without the library
/// (for playlists loaded before the scan has reached the file).
pub fn cue_tracks_of(audio: &Path) -> Vec<Track> {
    let Some(dir) = audio.parent() else { return Vec::new() };
    let Ok(md) = std::fs::metadata(audio) else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    for e in rd.flatten() {
        let p = e.path();
        if !is_cue(&p) {
            continue;
        }
        let Ok(data) = std::fs::read(&p) else { continue };
        let Some(sheet) = cue::parse(&data) else { continue };
        for file in &sheet.files {
            if sheet.per_track || file.tracks.len() < 2 || cue::resolve_file(dir, &file.name).as_deref() != Some(audio) {
                continue;
            }
            let stamp = e.metadata().map(|m| mtime(&m)).unwrap_or(0).max(mtime(&md));
            return cue_file_tracks(&p, &sheet, file, audio, stamp, md.len());
        }
    }
    Vec::new()
}

pub fn path_key(path: &Path, subsong: u32) -> (u64, u32) {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    (h.finish(), subsong)
}

// ---------------------------------------------------------------- index file

const MAGIC: &[u8; 8] = b"FL2KLIB\x02";

struct W<T: Write>(T);
impl<T: Write> W<T> {
    fn u8(&mut self, v: u8) -> io::Result<()> {
        self.0.write_all(&[v])
    }
    fn u32(&mut self, v: u32) -> io::Result<()> {
        self.0.write_all(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) -> io::Result<()> {
        self.0.write_all(&v.to_le_bytes())
    }
    fn bytes(&mut self, b: &[u8]) -> io::Result<()> {
        self.u32(b.len() as u32)?;
        self.0.write_all(b)
    }
}

struct R<T: Read>(T);
impl<T: Read> R<T> {
    fn u8(&mut self) -> io::Result<u8> {
        let mut b = [0; 1];
        self.0.read_exact(&mut b)?;
        Ok(b[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        let mut b = [0; 4];
        self.0.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> io::Result<u64> {
        let mut b = [0; 8];
        self.0.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let n = self.u32()? as usize;
        if n > 1 << 24 {
            return Err(io::Error::other("corrupt library index"));
        }
        let mut v = vec![0; n];
        self.0.read_exact(&mut v)?;
        Ok(v)
    }
    fn string(&mut self) -> io::Result<String> {
        Ok(String::from_utf8_lossy(&self.bytes()?).into_owned())
    }
}

/// Saves the library index durably. The previous index is kept as
/// `<name>.bak`. An empty library never replaces a non-empty index (a
/// music folder that is missing, e.g. a disk not mounted, is not a reason
/// to forget everything).
///
/// Nor does one that lost more than half the tracks of the saved index,
/// unless `allow_shrink` (the user removed a music folder): a folder that
/// went away while being scanned must not cost the library.
pub fn save_index(path: &Path, tracks: &[Arc<Track>], allow_shrink: bool) -> io::Result<()> {
    if tracks.is_empty() && std::fs::metadata(path).is_ok_and(|m| m.len() > 12) {
        return Ok(());
    }
    if !allow_shrink {
        let old = saved_count(path);
        if old > 1000 && tracks.len() * 2 < old {
            return Err(io::Error::other(format!(
                "not saving a library of {} tracks over the saved one of {old}: are music folders missing?",
                tracks.len()
            )));
        }
    }
    let tmp = path.with_extension("tmp");
    {
        let mut w = W(BufWriter::new(std::fs::File::create(&tmp)?));
        w.0.write_all(MAGIC)?;
        w.u32(tracks.len() as u32)?;
        for t in tracks {
            w.bytes(t.path.as_os_str().as_bytes())?;
            w.bytes(t.cue.as_ref().map(|c| c.as_os_str().as_bytes()).unwrap_or(b""))?;
            w.u32(t.subsong)?;
            w.u64(t.start)?;
            w.u64(t.end.map(|e| e + 1).unwrap_or(0))?;
            w.u64(t.mtime as u64)?;
            w.u64(t.size)?;
            w.u64(t.duration.to_bits())?;
            w.u32(t.sample_rate)?;
            w.u8(t.channels)?;
            w.u8(t.bits)?;
            w.bytes(t.codec.as_bytes())?;
            w.u32(t.bitrate)?;
            w.u32(t.tags.len() as u32)?;
            for (k, v) in &t.tags {
                w.bytes(k.as_bytes())?;
                w.bytes(v.as_bytes())?;
            }
        }
        w.0.flush()?;
        w.0.get_ref().sync_all()?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 12) {
        let _ = std::fs::rename(path, path.with_extension("idx.bak"));
    }
    std::fs::rename(tmp, path)?;
    crate::config::sync_dir(path);
    Ok(())
}

/// The number of tracks in a saved index (0 if unreadable).
fn saved_count(path: &Path) -> usize {
    let mut b = [0u8; 12];
    match std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut b)) {
        Ok(()) if &b[..8] == MAGIC => u32::from_le_bytes([b[8], b[9], b[10], b[11]]) as usize,
        _ => 0,
    }
}

/// Keeps a dated copy of the index in `backups/` next to it, one a day,
/// the newest 7.
pub fn backup_daily(path: &Path) {
    let Some(dir) = path.parent().map(|d| d.join("backups")) else { return };
    let day = &crate::stats::iso_utc(crate::stats::now())[..10];
    let dst = dir.join(format!("library-{day}.idx"));
    if dst.exists() || std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let tmp = dst.with_extension("tmp");
    if std::fs::copy(path, &tmp).is_ok() && std::fs::File::open(&tmp).and_then(|f| f.sync_all()).is_ok() {
        let _ = std::fs::rename(&tmp, &dst);
        crate::config::sync_dir(&dst);
    }
    let mut old: Vec<_> = std::fs::read_dir(&dir)
        .map(|r| r.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("library-") && n.to_string_lossy().ends_with(".idx"))).collect())
        .unwrap_or_default();
    old.sort();
    while old.len() > 7 {
        let _ = std::fs::remove_file(old.remove(0));
    }
}

/// Loads the index, or its backup if the index is unreadable or empty.
pub fn load_index_or_backup(path: &Path) -> Vec<Arc<Track>> {
    match load_index(path) {
        Ok(t) if !t.is_empty() => t,
        _ => load_index(&path.with_extension("idx.bak")).unwrap_or_default(),
    }
}

pub fn load_index(path: &Path) -> io::Result<Vec<Arc<Track>>> {
    let mut r = R(BufReader::with_capacity(1 << 20, std::fs::File::open(path)?));
    let mut magic = [0u8; 8];
    r.0.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::other("library index has an old format"));
    }
    let n = r.u32()? as usize;
    let mut out = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let path = PathBuf::from(OsString::from_vec(r.bytes()?));
        let cue = r.bytes()?;
        let cue = if cue.is_empty() { None } else { Some(PathBuf::from(OsString::from_vec(cue))) };
        let subsong = r.u32()?;
        let start = r.u64()?;
        let end = match r.u64()? {
            0 => None,
            e => Some(e - 1),
        };
        let mtime = r.u64()? as i64;
        let size = r.u64()?;
        let duration = f64::from_bits(r.u64()?);
        let sample_rate = r.u32()?;
        let channels = r.u8()?;
        let bits = r.u8()?;
        let codec = r.string()?;
        let bitrate = r.u32()?;
        let nt = r.u32()? as usize;
        let mut tags = Vec::with_capacity(nt.min(256));
        for _ in 0..nt {
            tags.push((r.string()?, r.string()?));
        }
        out.push(Arc::new(Track {
            path,
            cue,
            subsong,
            start,
            end,
            mtime,
            size,
            duration,
            sample_rate,
            channels,
            bits,
            codec,
            bitrate,
            tags,
        }));
    }
    Ok(out)
}

// ------------------------------------------------------------------ scanning

/// What a scan reports. Only the latest snapshot is kept: the interface
/// may not look for a long time (e.g. while its window is hidden).
#[derive(Default)]
pub struct ScanState {
    pub progress: Option<(usize, usize)>,
    pub snapshot: Option<Box<Prepared>>,
    /// the scan is complete (the snapshot, if any, is the final one)
    pub done: bool,
}

#[derive(Clone, Default)]
pub struct ScanOut(pub Arc<std::sync::Mutex<ScanState>>);

impl ScanOut {
    fn snapshot(&self, p: Box<Prepared>, fin: bool) {
        let old = {
            let mut st = self.0.lock().unwrap();
            st.done |= fin;
            st.snapshot.replace(p)
        };
        drop(old); // freed here, not under the lock
    }

    fn progress(&self, done: usize, total: usize) {
        self.0.lock().unwrap().progress = Some((done, total));
    }
}

/// A library with its search text, built off the interface thread.
pub struct Prepared {
    pub library: Library,
    pub hay: Vec<String>,
}

pub fn prepare(tracks: Vec<Arc<Track>>) -> Box<Prepared> {
    let hay = tracks.iter().map(|t| crate::search::haystack(t)).collect();
    Box::new(Prepared { library: Library::from_tracks(tracks), hay })
}

struct FileStat {
    path: PathBuf,
    mtime: i64,
    size: u64,
}

fn walk(dir: &Path, out: &mut Vec<FileStat>, cancel: &AtomicBool, tick: &mut dyn FnMut(&[FileStat])) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    tick(out);
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            walk(&p, out, cancel, tick);
        } else if ft.is_file() && (is_audio(&p) || is_cue(&p)) {
            if let Ok(md) = e.metadata() {
                out.push(FileStat { path: p, mtime: mtime(&md), size: md.len() });
            }
        }
    }
}

/// Scans `folders`, reusing entries of `old` whose files did not change.
/// Runs on the calling thread; sends progress and snapshots to `tx`.
pub fn scan(folders: &[PathBuf], old: &[Arc<Track>], out: &ScanOut, cancel: &AtomicBool) {
    // What is known before any tags are read: the old entries of the files
    // found, and placeholders for new ones. Enough for the folder view.
    let mut by_path: HashMap<&Path, Vec<&Arc<Track>>> = HashMap::new();
    for t in old {
        by_path.entry(t.path.as_path()).or_default().push(t);
    }
    let quick = |files: &[FileStat]| -> Vec<Arc<Track>> {
        let mut v = Vec::with_capacity(files.len());
        for f in files.iter().filter(|f| is_audio(&f.path)) {
            match by_path.get(f.path.as_path()) {
                Some(ts) => v.extend(ts.iter().map(|t| (*t).clone())),
                None => v.push(Arc::new(Track::placeholder(&f.path, 0))),
            }
        }
        v
    };
    // While walking, everything of the old index stays (the walk has not
    // reached most of it yet), plus placeholders for new files found.
    let partial = |found: &[FileStat]| -> Vec<Arc<Track>> {
        let mut v: Vec<Arc<Track>> = old.to_vec();
        v.extend(found.iter().filter(|f| is_audio(&f.path) && !by_path.contains_key(f.path.as_path())).map(|f| Arc::new(Track::placeholder(&f.path, 0))));
        v
    };
    let mut files = Vec::new();
    let mut last_snapshot = std::time::Instant::now();
    let mut sent_new = 0;
    for f in folders {
        walk(f, &mut files, cancel, &mut |found| {
            if last_snapshot.elapsed().as_secs() >= 2 {
                last_snapshot = std::time::Instant::now();
                // only when the walk found files the library lacks
                let new = found.iter().filter(|f| is_audio(&f.path) && !by_path.contains_key(f.path.as_path())).count();
                if new != sent_new {
                    sent_new = new;
                    out.snapshot(prepare(partial(found)), false);
                }
            }
        });
    }
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    out.snapshot(prepare(quick(&files)), false);
    let mut old_files: HashMap<&Path, Vec<&Arc<Track>>> = HashMap::new();
    let mut old_cues: HashMap<&Path, Vec<&Arc<Track>>> = HashMap::new();
    for t in old {
        match &t.cue {
            Some(c) => old_cues.entry(c.as_path()).or_default().push(t),
            None => old_files.entry(t.path.as_path()).or_default().push(t),
        }
    }
    let stat_of: HashMap<&Path, &FileStat> = files.iter().map(|f| (f.path.as_path(), f)).collect();

    // cue sheets that split one audio file into several tracks
    let mut covered: HashSet<PathBuf> = HashSet::new();
    let mut cue_tracks: Vec<Arc<Track>> = Vec::new();
    for f in files.iter().filter(|f| is_cue(&f.path)) {
        let Ok(data) = std::fs::read(&f.path) else { continue };
        let Some(sheet) = cue::parse(&data) else { continue };
        let dir = f.path.parent().unwrap_or(Path::new("/"));
        for file in &sheet.files {
            if sheet.per_track || file.tracks.len() < 2 {
                continue; // one file per track: the files themselves are listed
            }
            let Some(audio) = cue::resolve_file(dir, &file.name) else { continue };
            let Some(ast) = stat_of.get(audio.as_path()) else { continue };
            // the cue's mtime plus the audio file's decide whether to re-read
            let stamp = f.mtime.max(ast.mtime);
            let reuse = old_cues.get(f.path.as_path()).filter(|v| {
                v.iter().any(|t| t.path == audio) && v.iter().all(|t| t.mtime == stamp && (t.path != audio || t.size == ast.size))
            });
            covered.insert(audio.clone());
            if let Some(v) = reuse {
                cue_tracks.extend(v.iter().filter(|t| t.path == audio).map(|t| (*t).clone()));
                continue;
            }
            cue_tracks.extend(cue_file_tracks(&f.path, &sheet, file, &audio, stamp, ast.size).into_iter().map(Arc::new));
        }
    }

    let audio: Vec<&FileStat> = files.iter().filter(|f| is_audio(&f.path) && !covered.contains(&f.path)).collect();
    let total = audio.len();
    let mut tracks: Vec<Arc<Track>> = Vec::with_capacity(total + cue_tracks.len());
    tracks.extend(cue_tracks);
    // reuse unchanged entries; read the rest on several threads so the
    // disk always has requests queued
    let mut slots: Vec<Option<Arc<Track>>> = audio
        .iter()
        .map(|f| old_files.get(f.path.as_path()).filter(|v| v[0].mtime == f.mtime && v[0].size == f.size).map(|v| v[0].clone()))
        .collect();
    let todo: Vec<usize> = (0..slots.len()).filter(|&i| slots[i].is_none()).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (rtx, rrx) = std::sync::mpsc::channel::<(usize, Arc<Track>)>();
    std::thread::scope(|sc| {
        for _ in 0..6 {
            let rtx = rtx.clone();
            let (todo, next, audio) = (&todo, &next, &audio);
            sc.spawn(move || {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&i) = todo.get(k) else { return };
                    let f = audio[i];
                    let mut t = Track { path: f.path.clone(), mtime: f.mtime, size: f.size, ..Default::default() };
                    // unreadable files stay listed so the user sees them
                    if let Ok((info, tags)) = fdecode::read_meta(&f.path) {
                        fill_info(&mut t, &info);
                        t.tags = clean_tags(tags.fields);
                    }
                    if rtx.send((i, Arc::new(t))).is_err() {
                        return;
                    }
                }
            });
        }
        drop(rtx);
        let mut done = total - todo.len();
        for (i, t) in rrx {
            slots[i] = Some(t);
            done += 1;
            if done % 200 == 0 {
                out.progress(done, total);
            }
            if last_snapshot.elapsed().as_secs() >= 30 {
                last_snapshot = std::time::Instant::now();
                let mut snap = tracks.clone();
                // files not read yet stay listed, as placeholders
                snap.extend(slots.iter().zip(&audio).map(|(t, f)| t.clone().unwrap_or_else(|| Arc::new(Track::placeholder(&f.path, 0)))));
                out.snapshot(prepare(snap), false);
            }
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    tracks.extend(slots.into_iter().flatten());
    out.progress(total, total);
    out.snapshot(prepare(tracks), true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fl2k-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("lib.idx");
        let t = Track {
            path: PathBuf::from(OsString::from_vec(b"/music/Path\xe9tique.flac".to_vec())),
            cue: Some(PathBuf::from("/music/a.cue")),
            subsong: 3,
            start: 1000,
            end: Some(5000),
            duration: 1.5,
            sample_rate: 44100,
            channels: 2,
            bits: 16,
            codec: "FLAC".into(),
            tags: vec![("ARTIST".into(), "Čajkovski".into())],
            ..Default::default()
        };
        save_index(&p, &[Arc::new(t.clone())], false).unwrap();
        let back = load_index(&p).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].path, t.path);
        assert_eq!(back[0].end, Some(5000));
        assert_eq!(back[0].tag("ARTIST"), Some("Čajkovski"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn index_is_never_emptied_or_halved() {
        let dir = std::env::temp_dir().join(format!("foolin-idx-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("library.idx");
        let many: Vec<Arc<Track>> = (0..3000).map(|i| Arc::new(Track { path: format!("/m/{i}.flac").into(), ..Default::default() })).collect();
        save_index(&p, &many, false).unwrap();
        // a missing music folder looks like an empty library: not saved
        save_index(&p, &[], false).unwrap();
        assert_eq!(load_index(&p).unwrap().len(), 3000);
        // nor is a library that lost more than half its tracks
        assert!(save_index(&p, &many[..1000], false).is_err());
        assert_eq!(load_index(&p).unwrap().len(), 3000);
        // unless the user removed a music folder; the old one is the backup
        save_index(&p, &many[..1000], true).unwrap();
        assert_eq!(load_index(&p).unwrap().len(), 1000);
        assert_eq!(load_index(&p.with_extension("idx.bak")).unwrap().len(), 3000);
        // an unreadable index falls back to the backup
        std::fs::write(&p, b"garbage").unwrap();
        assert_eq!(load_index_or_backup(&p).len(), 3000);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
