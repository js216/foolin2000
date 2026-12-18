// SPDX-License-Identifier: GPL-3.0-only
//! Playlists: ordered lists of tracks with a selection, saved between
//! sessions, plus M3U import and export.

use crate::library::{self, Library, Track};
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use ugui::TableState;

/// One row of the grouped playlist view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disp {
    Header(usize),
    Item(usize),
    /// an empty row below a short album, to make room for its cover
    Pad(usize),
}

/// Every album gets at least this many rows, the height of its cover.
pub const ART_ROWS: usize = 4;

#[derive(Clone, Debug)]
pub struct Group {
    pub start: usize,
    pub len: usize,
}

#[derive(Default)]
pub struct Playlist {
    pub name: String,
    pub items: Vec<Arc<Track>>,
    pub sel: Vec<bool>,
    pub anchor: usize,
    pub focus: usize,
    pub view: TableState,
    /// an auto playlist: its contents are the library tracks matching this
    pub query: Option<String>,
    /// bumped on every change of `items`
    pub generation: u64,
    layout_gen: Option<u64>,
    /// rows each group takes at least, for its cover (0 = ART_ROWS)
    pub art_rows: usize,
    layout_rows: usize,
    /// album groups (runs of consecutive tracks of one album)
    pub groups: Vec<Group>,
    /// display rows: a header before each group, then its tracks
    pub disp: Vec<Disp>,
    /// display row of each item
    pub item_row: Vec<usize>,
}

/// Tracks belong to one group when album artist and album match, or, if
/// there is no album tag, when they are in the same folder.
/// What decides whether neighbouring tracks are one album: the folder,
/// and the album (with its artist) where the tags say.
struct GroupKey {
    dir: std::path::PathBuf,
    album: Option<(String, String)>,
}

fn group_key(t: &Track) -> GroupKey {
    GroupKey {
        dir: t.path.parent().map(|p| p.to_path_buf()).unwrap_or_default(),
        album: t.tag("ALBUM").map(|a| (crate::search::fold(&t.album_artist().unwrap_or_default()), crate::search::fold(a))),
    }
}

/// Same album: the same tagged album, or the same folder where at least
/// one side has no album tag (e.g. not read yet).
fn same_group(a: &GroupKey, b: &GroupKey) -> bool {
    match (&a.album, &b.album) {
        (Some(x), Some(y)) => x == y,
        _ => a.dir == b.dir,
    }
}

impl Playlist {
    pub fn new(name: &str) -> Playlist {
        Playlist { name: name.to_string(), ..Default::default() }
    }

    /// Recomputes groups and display rows if the items changed.
    pub fn layout(&mut self) {
        let rows = if self.art_rows == 0 { ART_ROWS } else { self.art_rows };
        if self.layout_gen == Some(self.generation) && self.item_row.len() == self.items.len() && self.layout_rows == rows {
            return;
        }
        self.layout_gen = Some(self.generation);
        self.layout_rows = rows;
        self.groups.clear();
        self.disp.clear();
        self.item_row.clear();
        let mut prev: Option<GroupKey> = None;
        let pad = |disp: &mut Vec<Disp>, groups: &[Group]| {
            if let Some(g) = groups.last() {
                for _ in g.len..rows {
                    disp.push(Disp::Pad(groups.len() - 1));
                }
            }
        };
        for (i, t) in self.items.iter().enumerate() {
            let k = group_key(t);
            if !prev.as_ref().is_some_and(|p| same_group(p, &k)) {
                pad(&mut self.disp, &self.groups);
                self.groups.push(Group { start: i, len: 0 });
                self.disp.push(Disp::Header(self.groups.len() - 1));
                prev = Some(k);
            }
            self.groups.last_mut().unwrap().len += 1;
            self.item_row.push(self.disp.len());
            self.disp.push(Disp::Item(i));
        }
        pad(&mut self.disp, &self.groups);
    }

    /// The item a drop before display row `row` lands at.
    pub fn item_at_row(&self, row: usize) -> usize {
        match self.disp.get(row) {
            Some(Disp::Item(i)) => *i,
            Some(Disp::Header(g)) => self.groups[*g].start,
            Some(Disp::Pad(g)) => self.groups[*g].start + self.groups[*g].len,
            None => self.items.len(),
        }
    }

    pub fn set_items(&mut self, items: Vec<Arc<Track>>) {
        self.generation += 1;
        self.sel = vec![false; items.len()];
        self.items = items;
        self.anchor = 0;
        self.focus = 0;
    }

    pub fn insert(&mut self, at: usize, tracks: Vec<Arc<Track>>) -> std::ops::Range<usize> {
        self.generation += 1;
        let at = at.min(self.items.len());
        let n = tracks.len();
        self.items.splice(at..at, tracks);
        self.sel.iter_mut().for_each(|s| *s = false);
        self.sel.splice(at..at, std::iter::repeat_n(true, n));
        self.focus = at;
        self.anchor = at;
        at..at + n
    }

    pub fn selected(&self) -> Vec<usize> {
        self.sel.iter().enumerate().filter(|(_, s)| **s).map(|(i, _)| i).collect()
    }

    pub fn selected_tracks(&self) -> Vec<Arc<Track>> {
        self.selected().into_iter().map(|i| self.items[i].clone()).collect()
    }

    pub fn remove_selected(&mut self) {
        self.generation += 1;
        let mut i = 0;
        let sel = std::mem::take(&mut self.sel);
        self.items.retain(|_| {
            let keep = !sel[i];
            i += 1;
            keep
        });
        self.sel = vec![false; self.items.len()];
        self.focus = self.focus.min(self.items.len().saturating_sub(1));
        if let Some(s) = self.sel.get_mut(self.focus) {
            *s = true;
        }
        self.anchor = self.focus;
    }

    pub fn crop_selected(&mut self) {
        for s in self.sel.iter_mut() {
            *s = !*s;
        }
        self.remove_selected();
        self.sel.iter_mut().for_each(|s| *s = false);
    }

    /// Moves the selected rows so they start before row `to`.
    pub fn move_selected(&mut self, to: usize) {
        let sel = self.selected();
        if sel.is_empty() {
            return;
        }
        let before = sel.iter().filter(|&&i| i < to).count();
        let moved: Vec<_> = sel.iter().map(|&i| self.items[i].clone()).collect();
        self.remove_selected();
        let at = to - before;
        self.insert(at, moved);
    }

    pub fn select_all(&mut self) {
        self.sel.iter_mut().for_each(|s| *s = true);
    }

    pub fn sort_by(&mut self, key: impl Fn(&Track) -> String) {
        self.generation += 1;
        let mut v: Vec<(String, Arc<Track>)> = self.items.drain(..).map(|t| (crate::search::fold(&key(&t)), t)).collect();
        let sorted = v.windows(2).all(|w| w[0].0 <= w[1].0);
        v.sort_by(|a, b| natural_cmp(&a.0, &b.0));
        if sorted {
            v.reverse();
        }
        self.items = v.into_iter().map(|(_, t)| t).collect();
        self.sel = vec![false; self.items.len()];
    }

    pub fn index_of(&self, t: &Arc<Track>, hint: usize) -> Option<usize> {
        if self.items.get(hint).is_some_and(|x| Arc::ptr_eq(x, t)) {
            return Some(hint);
        }
        self.items.iter().position(|x| Arc::ptr_eq(x, t))
    }

    pub fn duration(&self) -> f64 {
        self.items.iter().map(|t| t.duration).sum()
    }
}

/// Compares strings so that "2" sorts before "10".
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, _) => return std::cmp::Ordering::Less,
            (_, None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().filter(|c| c.is_ascii_digit()) {
                    na.push(*c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().filter(|c| c.is_ascii_digit()) {
                    nb.push(*c);
                    bi.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then(ta.cmp(tb));
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.cmp(y);
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

fn track_for(lib: &Library, path: &Path, subsong: u32, cues: &mut Vec<Track>) -> Arc<Track> {
    // Entries the library has not read yet are read here, but only a few
    // hundred per start: a huge playlist would take minutes on a slow disk
    // (the library scan fills in the rest).
    static DIRECT_READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if let Some(t) = lib.get(path, subsong)
        && (t.sample_rate != 0 || DIRECT_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 300)
    {
        return t;
    }
    if subsong == 0 {
        return Arc::new(Track::from_file(path).unwrap_or_else(|| Track::placeholder(path, 0)));
    }
    // a cue-sheet track: read the sheet once per image file
    if !cues.first().is_some_and(|t| t.path == path) {
        *cues = library::cue_tracks_of(path);
    }
    Arc::new(cues.iter().find(|t| t.subsong == subsong).cloned().unwrap_or_else(|| Track::placeholder(path, subsong)))
}

// --------------------------------------------------------- session storage

pub fn save_all(dir: &Path, lists: &[Playlist]) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (i, p) in lists.iter().enumerate() {
        let mut out = Vec::new();
        writeln!(out, "#name\t{}", p.name)?;
        if let Some(q) = &p.query {
            writeln!(out, "#query\t{q}")?;
        } else {
            for t in &p.items {
                out.extend_from_slice(t.path.as_os_str().as_bytes());
                writeln!(out, "\t{}", t.subsong)?;
            }
        }
        crate::config::write_durably(&dir.join(format!("playlist-{i:03}.txt")), &out)?;
    }
    // only now drop the files of playlists that no longer exist
    for e in std::fs::read_dir(dir)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if let Some(i) = n.strip_prefix("playlist-").and_then(|r| r.strip_suffix(".txt")).and_then(|r| r.parse::<usize>().ok())
            && i >= lists.len()
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(())
}

pub fn load_all(dir: &Path, lib: &Library) -> Vec<Playlist> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("playlist-"))).collect())
        .unwrap_or_default();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let Ok(data) = std::fs::read(&f) else { continue };
        let mut p = Playlist::new("Playlist");
        let mut items = Vec::new();
        let mut cues = Vec::new();
        for line in data.split(|&b| b == b'\n') {
            if let Some(rest) = line.strip_prefix(b"#name\t") {
                p.name = String::from_utf8_lossy(rest).into_owned();
            } else if let Some(rest) = line.strip_prefix(b"#query\t") {
                p.query = Some(String::from_utf8_lossy(rest).into_owned());
            } else if !line.is_empty() {
                let (path, sub) = match line.iter().rposition(|&b| b == b'\t') {
                    Some(i) => (&line[..i], std::str::from_utf8(&line[i + 1..]).ok().and_then(|s| s.parse().ok()).unwrap_or(0)),
                    None => (line, 0),
                };
                let path = PathBuf::from(OsString::from_vec(path.to_vec()));
                items.push(track_for(lib, &path, sub, &mut cues));
            }
        }
        p.set_items(items);
        out.push(p);
    }
    out
}

/// Reloads the tracks of a playlist from a fresh library (after a rescan).
pub fn relink(p: &mut Playlist, lib: &Library) {
    p.generation += 1;
    for t in p.items.iter_mut() {
        // a library entry not read yet must not replace one that was
        if let Some(n) = lib.get(&t.path, t.subsong)
            && (n.sample_rate != 0 || t.sample_rate == 0)
        {
            *t = n;
        }
    }
}

// ---------------------------------------------------------------- M3U

pub fn load_m3u(path: &Path, lib: &Library) -> Vec<Arc<Track>> {
    let Ok(data) = std::fs::read(path) else { return Vec::new() };
    let dir = path.parent().unwrap_or(Path::new("/"));
    let mut out = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let s = String::from_utf8_lossy(line);
        let raw = if std::str::from_utf8(line).is_ok() { s.replace('\\', "/").into_bytes() } else { line.to_vec() };
        let p = PathBuf::from(OsString::from_vec(raw));
        let p = if p.is_absolute() { p } else { dir.join(p) };
        out.push(track_for(lib, &p, 0, &mut Vec::new()));
    }
    out
}

pub fn save_m3u(path: &Path, items: &[Arc<Track>]) -> io::Result<()> {
    let mut out = b"#EXTM3U\n".to_vec();
    for t in items {
        if t.subsong != 0 {
            continue; // cue tracks can't be expressed in M3U
        }
        writeln!(out, "#EXTINF:{},{} - {}", t.duration.round() as i64, t.artist().unwrap_or_default(), t.title())?;
        out.extend_from_slice(t.path.as_os_str().as_bytes());
        out.push(b'\n');
    }
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: &str) -> Arc<Track> {
        Arc::new(Track { path: PathBuf::from(n), ..Default::default() })
    }

    #[test]
    fn natural() {
        assert_eq!(natural_cmp("track 2", "track 10"), std::cmp::Ordering::Less);
        assert_eq!(natural_cmp("a", "a"), std::cmp::Ordering::Equal);
    }

    #[test]
    fn move_rows() {
        let mut p = Playlist::new("x");
        p.set_items(vec![t("a"), t("b"), t("c"), t("d")]);
        p.sel[0] = true;
        p.move_selected(3);
        let names: Vec<_> = p.items.iter().map(|t| t.path.to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["b", "c", "a", "d"]);
        p.sel = vec![false, false, false, true];
        p.move_selected(0);
        let names: Vec<_> = p.items.iter().map(|t| t.path.to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["d", "b", "c", "a"]);
    }
}
