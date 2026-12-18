// SPDX-License-Identifier: GPL-3.0-only
//! The main window.

use crate::config::{Settings, data_dir};
use crate::fmt::{Format, format_duration};
use crate::library::{self, Library, Track};
use crate::player::{Cmd, Player, ReplayGain, State, Status};
use crate::playlist::{self, Disp, Playlist};
use crate::art::ArtCache;
use crate::search::{Query, fold, haystack};
use crate::tree;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use ugui::{Align, App, Column, Icon, Id, Key, MenuItem, Rect, RowStyle, TabEvent, TableEvent, TableState, Ui};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Order {
    Default,
    RepeatPlaylist,
    RepeatTrack,
    Shuffle,
}

impl Order {
    const ALL: [Order; 4] = [Order::Default, Order::RepeatPlaylist, Order::RepeatTrack, Order::Shuffle];
    fn name(self) -> &'static str {
        match self {
            Order::Default => "In order",
            Order::RepeatPlaylist => "Repeat playlist",
            Order::RepeatTrack => "Repeat track",
            Order::Shuffle => "Shuffle",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Order::Default => "default",
            Order::RepeatPlaylist => "repeat-playlist",
            Order::RepeatTrack => "repeat-track",
            Order::Shuffle => "shuffle",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowseMode {
    AddFiles,
    AddFolder,
    LoadPlaylist,
    SavePlaylist,
    MusicFolder,
    /// a cover image for the album folder in `art_target`
    Cover,
}

struct Browser {
    mode: BrowseMode,
    dir: PathBuf,
    entries: Vec<(std::ffi::OsString, bool)>,
    sel: Vec<bool>,
    anchor: usize,
    view: TableState,
    name: String,
    path_text: String,
}

enum Dialog {
    Browse(Browser),
    Rename(usize, String),
    NewAuto(String),
    Folders { sel: Option<usize> },
    About,
    Tags(TagEdit),
}

/// Fields the tag editor offers: (label, tag key).
const TAG_FIELDS: &[(&str, &str)] = &[
    ("Artist", "ARTIST"),
    ("Album artist", "ALBUMARTIST"),
    ("Album", "ALBUM"),
    ("Title", "TITLE"),
    ("Track", "TRACKNUMBER"),
    ("Disc", "DISCNUMBER"),
    ("Date", "DATE"),
    ("Genre", "GENRE"),
    ("Composer", "COMPOSER"),
    ("Comment", "COMMENT"),
];

type TagResult = (PathBuf, Result<(), String>, Option<Track>);

/// A library tree with the track list its indices refer to.
struct TreeView {
    node: tree::Node,
    tracks: Arc<Vec<Arc<Track>>>,
}

struct TagEdit {
    tracks: Vec<Arc<Track>>,
    /// per field: the common value (None when the tracks differ) and the edit
    fields: Vec<(Option<String>, String)>,
    focused: bool,
}

impl TagEdit {
    fn new(tracks: Vec<Arc<Track>>) -> TagEdit {
        let fields = TAG_FIELDS
            .iter()
            .map(|(_, k)| {
                let first = tracks[0].tag_all(k).unwrap_or_default();
                let same = tracks.iter().all(|t| t.tag_all(k).unwrap_or_default() == first);
                if same { (Some(first.clone()), first) } else { (None, String::new()) }
            })
            .collect();
        TagEdit { tracks, fields, focused: false }
    }

    /// The fields the user changed. Several values are separated by "; ".
    fn edits(&self) -> Vec<(String, Vec<String>)> {
        TAG_FIELDS
            .iter()
            .zip(&self.fields)
            .filter(|(_, (orig, v))| match orig {
                Some(o) => o != v,
                None => !v.is_empty(), // "multiple values" stays unless typed over
            })
            .map(|((_, k), (_, v))| (k.to_string(), v.split("; ").map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect()))
            .collect()
    }
}

pub struct FoolinApp {
    settings: Settings,
    player: Player,
    status: Status,
    library: Library,
    hay: Arc<Vec<String>>,
    /// the library's tracks, shareable with the tree-building thread
    lib_tracks: Arc<Vec<Arc<Track>>>,
    lib_gen: u64,
    /// built trees by (view, search) for the current library generation
    tree_cache: HashMap<(tree::View, String), Arc<TreeView>>,
    tree_rx: Option<std::sync::mpsc::Receiver<(u64, tree::View, String, tree::Node)>>,
    /// bumped for every request, so a builder can see it is out of date
    tree_req: Arc<std::sync::atomic::AtomicU64>,
    scan_rx: Option<library::ScanOut>,
    scan_cancel: Arc<AtomicBool>,
    scan_progress: Option<(usize, usize)>,
    /// (when, files read) samples of the scan, for its time estimate
    scan_marks: std::collections::VecDeque<(std::time::Instant, usize)>,
    scan_queued: bool,
    prof: [Duration; 3],
    prof_n: u32,
    /// tag writes in progress: results, how many files, results so far
    tag_job: Option<(std::sync::mpsc::Receiver<TagResult>, usize, Vec<TagResult>)>,
    waker: ugui::Waker,
    spectrum: crate::vis::Spectrum,
    spectrogram: crate::vis::Spectrogram,
    /// "spectrogram" or "bars"
    vis_mode: String,
    wave: crate::vis::Waveform,
    /// height of the upper part (library and playlist); the spectrum is below
    vsplit: f32,
    /// the dividers as fractions of the space they divide (0 = not known
    /// yet: use the pixel values), so they keep proportions on resizes
    split_frac: f32,
    vsplit_frac: f32,
    /// the sizes they divided last frame
    split_space: (f32, f32),
    /// the seek bar is being dragged to this time
    seek_drag: Option<f64>,
    /// the last seek sent to the player, and when
    seek_sent: Option<(f64, std::time::Instant)>,
    center_pending: bool,
    /// the track to resume is not read yet: retry after the next library update
    resume_wait: bool,
    resume_saved: std::time::Instant,
    scan_saved: std::time::Instant,
    // library view
    lib_search: String,
    lib_search_applied: Option<String>,
    view: tree::View,
    tree: Arc<TreeView>,
    expanded: HashSet<String>,
    rows: Vec<tree::Row>,
    lib_sel: Vec<bool>,
    lib_anchor: usize,
    /// keys of the library rows the user selected
    lib_keys: HashSet<String>,
    /// the search changed: show the selected row once the new tree is in
    lib_reveal: bool,
    /// the file chooser's size, and its drag (mouse, size at the start)
    browser_box: DialogBox,
    about_box: DialogBox,
    /// the window behind a dialog whose corner is being dragged: it is put
    /// back instead of drawn again, so the drag keeps up with the mouse
    frozen: Option<(i32, i32, Vec<u32>)>,
    /// a press on a track inside a selection of several: once the button
    /// comes up without a drag, that track alone is selected
    pl_click: Option<(usize, usize)>,
    /// width of the cover column, as the user set it
    art_w: f32,
    /// the size covers are decoded at: it follows `art_w` once the mouse
    /// button is up, so a drag only scales what is already there
    art_px: u32,
    lib_view: TableState,
    lib_cols: Vec<Column>,
    // playlists
    lists: Vec<Playlist>,
    active: usize,
    playing: Option<(usize, usize, Arc<Track>)>,
    cols: Vec<Column>,
    col_fmts: Vec<Format>,
    order: Order,
    rg: ReplayGain,
    volume: f32,
    split: f32,
    stop_after_current: bool,
    last_changes: u64,
    failures: u32,
    rng: u64,
    dialog: Option<Dialog>,
    title_fmt: Format,
    message: Option<String>,
    menu_target: Option<usize>,
    art: ArtCache,
    /// the album folder the cover menu is about
    art_target: Option<PathBuf>,
    /// the playlist as it was before the last clear/remove/crop/close:
    /// (its position, its name, its tracks, whether it was closed)
    undo: Option<(usize, String, Vec<Arc<Track>>, bool)>,
    /// the undo keeps the order from before a run of sorts of this
    /// playlist, which has this generation after the last of them
    undo_sort: Option<(usize, u64)>,
    /// playlist entries whose tags the library has not read yet are read
    /// on this thread at once, ahead of the library scan
    fill_tx: std::sync::mpsc::Sender<(PathBuf, u32)>,
    fill_rx: std::sync::mpsc::Receiver<Arc<Track>>,
    fill_asked: HashSet<(PathBuf, u32)>,
    /// what that thread read, until the library scan has read it too
    filled: HashMap<(PathBuf, u32), Arc<Track>>,
    fill_checked: std::time::Instant,
    /// a music folder was missing: scan when it is back
    scan_waiting: bool,
    /// the user removed a music folder: the saved library may shrink
    allow_shrink: bool,
    scan_wait_checked: std::time::Instant,
    stats: crate::stats::Recorder,
}

const COLUMNS_DEFAULT: &[(&str, f32, &str, &str)] = &[
    ("", 22.0, "c", ""),
    ("#", 44.0, "r", "[{discnumber}.]{tracknumber}"),
    ("Artist", 180.0, "l", "{artist}"),
    ("Album", 200.0, "l", "{album}"),
    ("Title", 260.0, "l", "{title}"),
    ("Length", 60.0, "c", "{length}"),
];

/// Text columns share the width the others leave; the short ones (counts,
/// times, ratings) keep to their own widths.
const STRETCHING: &[&str] = &["Artist", "Album artist", "Album", "Title", "Genre", "Composer", "File name", "Path"];

fn column(title: &str, width: f32, align: &str) -> Column {
    // the catalogue knows how each column reads best
    let align = COLUMN_CATALOG.iter().find(|c| c.0 == title).map(|c| c.2).unwrap_or(align);
    let align = match align {
        "r" => Align::Right,
        "c" => Align::Center,
        _ => Align::Left,
    };
    Column::new(title, width, align).stretching(STRETCHING.contains(&title))
}

/// Columns that can be shown (title, width, alignment, format).
const COLUMN_CATALOG: &[(&str, f32, &str, &str)] = &[
    ("#", 44.0, "r", "[{discnumber}.]{tracknumber}"),
    ("Artist", 180.0, "l", "{artist}"),
    ("Album artist", 180.0, "l", "{albumartist}"),
    ("Album", 200.0, "l", "{album}"),
    ("Title", 260.0, "l", "{title}"),
    ("Year", 50.0, "c", "{year}"),
    ("Genre", 120.0, "l", "{genre}"),
    ("Composer", 160.0, "l", "{composer}"),
    ("Length", 60.0, "c", "{length}"),
    ("Codec", 60.0, "c", "{codec}"),
    ("Bitrate", 80.0, "r", "{bitrate}"),
    ("Sample rate", 90.0, "r", "{samplerate}"),
    ("Bits", 40.0, "c", "{bits}"),
    ("Rating", 80.0, "c", "{rating}"),
    ("Play count", 90.0, "c", "{playcount}"),
    ("Skip count", 90.0, "c", "{skipcount}"),
    ("Last played", 130.0, "c", "{lastplayed}"),
    ("First played", 130.0, "c", "{firstplayed}"),
    ("Listened", 70.0, "r", "{listened}"),
    ("Added", 90.0, "c", "{added}"),
    ("File name", 220.0, "l", "{filename}"),
    ("Path", 300.0, "l", "{path}"),
];

fn id(s: &str) -> Id {
    Id::new(s)
}

impl FoolinApp {
    pub fn new(waker: ugui::Waker, files: Vec<PathBuf>) -> FoolinApp {
        let settings = Settings::load();
        let player = Player::new(waker.clone());
        let (fill_tx, fill_rx) = {
            let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, u32)>();
            let (otx, orx) = std::sync::mpsc::channel();
            let w = waker.clone();
            std::thread::Builder::new()
                .name("tag-reader".into())
                .spawn(move || {
                    for (path, sub) in rx {
                        let t = if sub == 0 {
                            Track::from_file(&path)
                        } else {
                            library::cue_tracks_of(&path).into_iter().find(|t| t.subsong == sub)
                        };
                        if let Some(t) = t {
                            if otx.send(Arc::new(t)).is_err() {
                                return;
                            }
                            w.wake();
                        }
                    }
                })
                .expect("spawn tag reader");
            (tx, orx)
        };
        let spectrogram = crate::vis::Spectrogram::new(player.scope.clone());
        let t0 = std::time::Instant::now();
        let tracks = library::load_index_or_backup(&data_dir().join("library.idx"));
        let library = Library::from_tracks(tracks);
        let mut lists = playlist::load_all(&data_dir().join("playlists"), &library);
        if lists.is_empty() {
            lists.push(Playlist::new("Default"));
        }
        // columns
        let mut cols = Vec::new();
        let mut col_fmts = Vec::new();
        let saved = settings.list("column");
        let defs: Vec<(String, f32, String, String)> = if saved.is_empty() {
            COLUMNS_DEFAULT.iter().map(|(a, b, c, d)| (a.to_string(), *b, c.to_string(), d.to_string())).collect()
        } else {
            saved
                .iter()
                .filter_map(|s| {
                    let mut it = s.splitn(4, '|');
                    Some((it.next()?.to_string(), it.next()?.parse().ok()?, it.next()?.to_string(), it.next()?.to_string()))
                })
                .collect()
        };
        for (t, w, a, f) in defs {
            // a width left over from when the last column stretched to fill
            // the table is not one the user chose
            let w = if w > 1200.0 { COLUMN_CATALOG.iter().find(|c| c.0 == t).map(|c| c.1).unwrap_or(100.0) } else { w };
            cols.push(column(&t, w, &a));
            col_fmts.push(Format::new(&f));
        }
        let order = Order::ALL.into_iter().find(|o| settings.get("order") == Some(o.key())).unwrap_or(Order::Default);
        let rg = match settings.get("replaygain") {
            Some("track") => ReplayGain::Track,
            Some("album") => ReplayGain::Album,
            _ => ReplayGain::Off,
        };
        let volume = settings.f32("volume", 1.0).clamp(0.0, 1.0);
        let active = (settings.f32("active_playlist", 0.0) as usize).min(lists.len() - 1);
        let vsplit = settings.f32("vsplit", 0.0);
        let browser_box = DialogBox::new((settings.f32("browser_w", 760.0), settings.f32("browser_h", 560.0)), (420.0, 300.0));
        let art_w = settings.f32("art_w", 0.0);
        let about_box = DialogBox::new((settings.f32("about_w", 420.0), settings.f32("about_h", 200.0)), (300.0, 170.0));
        let vis_mode = settings.str("visualization", "spectrogram").to_string();
        let library_view = settings.str("library_view", "folders");
        // statistics live next to the music unless configured otherwise
        let stats_dir = match settings.get("stats_dir") {
            Some(d) => PathBuf::from(d),
            None => settings.list("music_folder").first().map(|f| Path::new(f).join("logs")).unwrap_or_else(|| data_dir().join("logs")),
        };
        let mut app = FoolinApp {
            split: settings.f32("split", 320.0),
            split_frac: settings.f32("split_frac", 0.0),
            vsplit_frac: settings.f32("vsplit_frac", 0.0),
            split_space: (0.0, 0.0),
            seek_drag: None,
            seek_sent: None,
            title_fmt: Format::new(&settings.str("title_format", "[{artist} - ]{title}")),
            settings,
            player,
            status: Status::default(),
            hay: Arc::new(Vec::new()),
            lib_tracks: Arc::new(Vec::new()),
            lib_gen: 0,
            tree_cache: HashMap::new(),
            tree_rx: None,
            tree_req: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            library,
            scan_rx: None,
            scan_cancel: Arc::new(AtomicBool::new(false)),
            scan_progress: None,
            scan_marks: std::collections::VecDeque::new(),
            scan_queued: false,
            prof: [Duration::ZERO; 3],
            prof_n: 0,
            tag_job: None,
            waker: waker.clone(),
            spectrum: Default::default(),
            spectrogram,
            vis_mode,
            wave: Default::default(),
            vsplit,
            center_pending: false,
            resume_wait: false,
            resume_saved: std::time::Instant::now(),
            scan_saved: std::time::Instant::now(),
            lib_search: String::new(),
            lib_search_applied: None,
            view: tree::View::from_key(&library_view),
            tree: Arc::new(TreeView { node: tree::Node { label: String::new(), key: String::new(), children: Vec::new(), tracks: Vec::new(), track: None }, tracks: Arc::new(Vec::new()) }),
            expanded: HashSet::new(),
            rows: Vec::new(),
            lib_sel: Vec::new(),
            lib_anchor: 0,
            lib_keys: HashSet::new(),
            lib_reveal: false,
            browser_box,
            about_box,
            frozen: None,
            pl_click: None,
            art_w,
            art_px: 0,
            lib_view: TableState::default(),
            lib_cols: vec![Column::new("Library", 200.0, Align::Left), Column::new("", 50.0, Align::Right)],
            lists,
            active,
            playing: None,
            cols,
            col_fmts,
            order,
            rg,
            volume,
            stop_after_current: false,
            last_changes: 0,
            failures: 0,
            rng: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1,
            dialog: None,
            message: None,
            menu_target: None,
            art: ArtCache::new(waker.clone()),
            art_target: None,
            undo: None,
            undo_sort: None,
            fill_tx,
            fill_rx,
            fill_asked: HashSet::new(),
            filled: HashMap::new(),
            fill_checked: std::time::Instant::now(),
            scan_waiting: false,
            allow_shrink: false,
            scan_wait_checked: std::time::Instant::now(),
            stats: crate::stats::Recorder::open(stats_dir),
        };
        eprintln!("foolin2000: loaded {} library tracks in {:?}", app.library.tracks.len(), t0.elapsed());
        app.player.send(Cmd::Volume(app.gain()));
        app.player.send(Cmd::ReplayGain(app.rg, app.settings.f32("replaygain_preamp", 0.0)));
        app.library_changed();
        if !files.is_empty() {
            let tracks = app.tracks_from_paths(&files);
            if !tracks.is_empty() {
                let p = &mut app.lists[app.active];
                let at = p.items.len();
                p.insert(at, tracks);
                app.play_index(app.active, at);
            }
        }
        if app.playing.is_none() {
            app.resume();
        }
        if app.folders().is_empty() {
            app.dialog = Some(Dialog::Folders { sel: None });
        } else {
            app.start_scan();
        }
        app
    }

    fn folders(&self) -> Vec<String> {
        self.settings.list("music_folder")
    }

    fn gain(&self) -> f32 {
        // the slider is in dB from -50 to 0; the bottom position mutes
        if self.volume <= 0.001 { 0.0 } else { 10f32.powf((self.volume - 1.0) * 50.0 / 20.0) }
    }

    fn rand(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    // ------------------------------------------------------------ library

    /// Music folders that are not there now (e.g. their disk is not mounted).
    fn missing_folders(&self) -> Vec<String> {
        self.folders().into_iter().filter(|f| std::fs::read_dir(f).map(|mut d| d.next().is_none()).unwrap_or(true)).collect()
    }

    fn start_scan(&mut self) {
        // a missing folder would look like a library emptied of all its
        // music: keep the library as it is, and scan once the folder is back
        let missing = self.missing_folders();
        if !missing.is_empty() {
            self.scan_waiting = true;
            self.message = Some(format!(
                "The music folder {} is not available (is its disk mounted?). The library is kept as it was; it is scanned again as soon as the folder is back.",
                missing.join(", ")
            ));
            return;
        }
        self.scan_waiting = false;
        if self.scan_rx.is_some() {
            self.scan_queued = true;
            return;
        }
        let folders: Vec<PathBuf> = self.folders().into_iter().map(PathBuf::from).collect();
        let mut old = self.library.tracks.clone();
        // once: re-read what older versions read wrongly (cue sheets; stacked
        // ID3 tags whose values were doubled)
        if self.settings.get("index_fix") != Some("1") {
            old.retain(|t| {
                let ext = t.path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                let doubled = |k: &str| t.tags.iter().filter(|(kk, _)| kk == k).count() > 1;
                t.cue.is_none() && !(matches!(ext.as_str(), "mp3" | "wav") && (doubled("ARTIST") || doubled("ALBUM") || doubled("TITLE")))
            });
            self.settings.set("index_fix", "1");
        }
        let out = library::ScanOut::default();
        self.scan_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.scan_cancel.clone();
        let o = out.clone();
        std::thread::Builder::new()
            .name("scanner".into())
            .spawn(move || library::scan(&folders, &old, &o, &cancel))
            .expect("spawn scanner");
        self.scan_rx = Some(out);
        self.scan_progress = Some((0, 0));
    }

    fn poll_scan(&mut self) {
        let Some(out) = &self.scan_rx else { return };
        let (snapshot, done) = {
            let mut st = out.0.lock().unwrap();
            if let Some(p) = st.progress {
                self.scan_progress = Some(p);
                let now = std::time::Instant::now();
                if p.1 > 0 && self.scan_marks.back().is_none_or(|m| now - m.0 >= Duration::from_secs(1)) {
                    if self.scan_marks.back().is_some_and(|m| m.1 > p.0) {
                        self.scan_marks.clear(); // a new scan
                    }
                    self.scan_marks.push_back((now, p.0));
                    // the speed over the last two minutes
                    while self.scan_marks.front().is_some_and(|m| now - m.0 > Duration::from_secs(120)) {
                        self.scan_marks.pop_front();
                    }
                }
            }
            let snap = st.snapshot.take();
            (snap, st.done && st.snapshot.is_none())
        };
        if let Some(prep) = snapshot {
            let t0 = std::time::Instant::now();
            let prep = *prep;
            self.library = prep.library;
            self.hay = Arc::new(prep.hay);
            // keep what was read ahead of the scan
            if !self.filled.is_empty() {
                let mut hay = (*self.hay).clone();
                for (i, t) in self.library.tracks.iter_mut().enumerate() {
                    let k = (t.path.clone(), t.subsong);
                    if t.sample_rate != 0 {
                        self.filled.remove(&k);
                    } else if let Some(n) = self.filled.get(&k) {
                        *t = n.clone();
                        if let Some(h) = hay.get_mut(i) {
                            *h = haystack(n);
                        }
                        self.library.by_key.insert(n.key(), n.clone());
                    }
                }
                self.hay = Arc::new(hay);
            }
            for p in self.lists.iter_mut() {
                playlist::relink(p, &self.library);
            }
            if self.resume_wait && self.playing.is_none() {
                self.resume_wait = false;
                self.resume();
            }
            self.library_changed_prepared();
            if std::env::var_os("UGUI_TIMING").is_some() {
                eprintln!("foolin2000: library snapshot of {} tracks took {:.0} ms", self.library.tracks.len(), t0.elapsed().as_secs_f64() * 1000.0);
            }
            // save progress now and then, so a restart doesn't lose it
            if done || self.scan_saved.elapsed().as_secs() >= 60 {
                self.scan_saved = std::time::Instant::now();
                let _ = std::fs::create_dir_all(data_dir());
                let idx = data_dir().join("library.idx");
                match library::save_index(&idx, &self.library.tracks, self.allow_shrink) {
                    Ok(()) if done => {
                        self.allow_shrink = false;
                        library::backup_daily(&idx);
                    }
                    Ok(()) => {}
                    Err(e) => self.message = Some(format!("The library was not saved: {e}")),
                }
            }
        }
        if done {
            self.scan_rx = None;
            self.scan_progress = None;
            if std::mem::take(&mut self.scan_queued) {
                self.start_scan();
            }
        }
    }

    fn library_changed(&mut self) {
        self.hay = Arc::new(self.library.tracks.iter().map(|t| haystack(t)).collect());
        self.library_changed_prepared();
    }

    /// After `library` and `hay` were replaced.
    fn library_changed_prepared(&mut self) {
        self.lib_tracks = Arc::new(self.library.tracks.clone());
        self.lib_gen += 1;
        self.tree_cache.clear();
        self.lib_search_applied = None;
        self.refresh_autoplaylists();
    }

    fn sorted_matches(&self, q: &Query) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..self.library.tracks.len()).filter(|&i| q.is_empty() || q.matches(&self.library.tracks[i], &self.hay[i])).collect();
        let key = |t: &Track| {
            (
                fold(&t.album_artist().unwrap_or_default()),
                t.year().unwrap_or("").to_string(),
                fold(t.tag("ALBUM").unwrap_or("")),
                t.disc_number().unwrap_or(0),
                t.track_number().unwrap_or(0),
                t.path.clone(),
                t.subsong,
            )
        };
        idx.sort_by_cached_key(|&i| key(&self.library.tracks[i]));
        idx
    }

    fn refresh_autoplaylists(&mut self) {
        for i in 0..self.lists.len() {
            if let Some(q) = self.lists[i].query.clone() {
                let m = self.sorted_matches(&Query::parse(&q));
                let items = m.into_iter().map(|i| self.library.tracks[i].clone()).collect();
                self.lists[i].set_items(items);
            }
        }
    }

    /// Shows the tree for the current view and search: from the cache at
    /// once, else built on a background thread (the old tree stays up
    /// meanwhile). With no search, the other views are built too, so
    /// switching between them is instant.
    fn rebuild_tree(&mut self) {
        let key = (self.view, self.lib_search.clone());
        if let Some(t) = self.tree_cache.get(&key) {
            self.show_tree(t.clone());
            return;
        }
        // matches whose tags are not read yet: read them now, ahead of the scan
        if !self.lib_search.trim().is_empty() {
            let q = Query::parse(&self.lib_search);
            let mut ask = Vec::new();
            for (t, h) in self.library.tracks.iter().zip(self.hay.iter()) {
                if t.sample_rate == 0 && q.matches(t, h) && ask.len() < 2000 {
                    ask.push((t.path.clone(), t.subsong));
                }
            }
            for k in ask {
                if self.fill_asked.insert(k.clone()) {
                    let _ = self.fill_tx.send(k);
                }
            }
        }
        let req = self.tree_req.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = std::sync::mpsc::channel();
        self.tree_rx = Some(rx);
        let (tracks, hay, gen_, latest) = (self.lib_tracks.clone(), self.hay.clone(), self.lib_gen, self.tree_req.clone());
        let roots: Vec<PathBuf> = self.folders().into_iter().map(PathBuf::from).collect();
        let search = self.lib_search.clone();
        let mut views = vec![self.view];
        if search.trim().is_empty() {
            views.extend(tree::View::ALL.iter().copied().filter(|v| *v != self.view && !self.tree_cache.contains_key(&(*v, String::new()))));
        }
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let q = Query::parse(&search);
            for (n, view) in views.into_iter().enumerate() {
                // a newer request supersedes this one (the prebuilds only)
                if n > 0 && latest.load(Ordering::Relaxed) != req {
                    return;
                }
                // files whose tags are not read yet only make sense by folder
                let folders = view == tree::View::Folders;
                let idx: Vec<usize> = (0..tracks.len().min(hay.len()))
                    .filter(|&i| folders || tracks[i].sample_rate != 0)
                    .filter(|&i| q.is_empty() || q.matches(&tracks[i], &hay[i]))
                    .collect();
                let node = tree::build(view, &tracks, &roots, idx);
                if tx.send((gen_, view, search.clone(), node)).is_err() {
                    return;
                }
                waker.wake();
            }
        });
    }

    fn poll_tree(&mut self) {
        let Some(rx) = &self.tree_rx else { return };
        let mut got = Vec::new();
        while let Ok(m) = rx.try_recv() {
            got.push(m);
        }
        for (gen_, view, search, node) in got {
            if gen_ != self.lib_gen {
                continue; // built from an older library
            }
            let t = Arc::new(TreeView { node, tracks: self.lib_tracks.clone() });
            if view == self.view && search == self.lib_search {
                self.show_tree(t.clone());
            }
            self.tree_cache.insert((view, search), t);
        }
        // keep the cache to the views without a search, plus the current one
        let cur = (self.view, self.lib_search.clone());
        self.tree_cache.retain(|k, _| k.1.is_empty() || *k == cur);
    }

    fn show_tree(&mut self, t: Arc<TreeView>) {
        // the same tracks keep their keys in every tree of one library
        let same_library = Arc::ptr_eq(&self.tree.tracks, &t.tracks);
        self.tree = t;
        if !self.lib_search.trim().is_empty() && self.tree.node.tracks.len() <= 300 {
            tree::small_nodes(&self.tree.node, 300, &mut self.expanded);
        }
        if !same_library {
            // a single track's key is its place in the library, which may
            // have moved: keep only selected groups, known by their names
            self.lib_keys.retain(|k| !k.rsplit('\u{1f}').next().is_some_and(|k| k.starts_with('#')));
        }
        let reveal = std::mem::take(&mut self.lib_reveal);
        if reveal {
            // a selection that the new search no longer hides: open its parents
            for key in &self.lib_keys {
                {
                    let mut k = key.as_str();
                    while let Some(at) = k.rfind('\u{1f}') {
                        k = &k[..at];
                        if !k.is_empty() {
                            self.expanded.insert(k.to_string());
                        }
                    }
                }
            }
        }
        self.flatten_tree();
        if reveal && let Some(i) = self.lib_sel.iter().position(|s| *s) {
            self.lib_view.center_on(i);
        }
    }

    /// Lays out the rows again; rows that were selected stay selected.
    fn flatten_tree(&mut self) {
        // what the user selected, even if a search hid it for a while
        let keep = &self.lib_keys;
        self.rows = tree::flatten(&self.tree.node, &self.expanded);
        self.lib_sel = self.rows.iter().map(|r| keep.contains(&r.key)).collect();
        if let Some(i) = self.lib_sel.iter().position(|s| *s) {
            self.lib_anchor = i;
        }
    }

    fn lib_selection(&self) -> Vec<Arc<Track>> {
        let mut idx: Vec<usize> = Vec::new();
        let mut taken: Vec<&[u32]> = Vec::new();
        for (i, r) in self.rows.iter().enumerate() {
            if !self.lib_sel[i] || taken.iter().any(|p| r.path.starts_with(p)) {
                continue; // children of a selected node are already included
            }
            taken.push(&r.path);
            idx.extend(&tree::node(&self.tree.node, &r.path).tracks);
        }
        idx.into_iter().filter_map(|i| self.tree.tracks.get(i).cloned()).collect()
    }

    // ------------------------------------------------------------ playback

    fn play_index(&mut self, pl: usize, idx: usize) {
        self.play_index_at(pl, idx, 0.0, false);
    }

    /// The selection follows playback when it was just the track that was
    /// playing (item `from` of playlist `pl`, now `to`).
    fn selection_follows(&mut self, pl: usize, from: usize, to: usize) {
        let Some(p) = self.lists.get_mut(pl) else { return };
        if from != to && to < p.sel.len() && p.sel.get(from) == Some(&true) && p.sel.iter().filter(|s| **s).count() == 1 {
            p.sel[from] = false;
            p.sel[to] = true;
            if p.focus == from {
                p.focus = to;
            }
            p.anchor = to;
        }
    }

    fn play_index_at(&mut self, pl: usize, idx: usize, pos: f64, paused: bool) {
        let Some(t) = self.lists.get(pl).and_then(|p| p.items.get(idx)).cloned() else { return };
        if let Some((ppl, pidx, _)) = self.playing.clone()
            && ppl == pl
        {
            self.selection_follows(pl, pidx, idx);
        }
        self.playing = Some((pl, idx, t.clone()));
        self.player.send(Cmd::Play(t, pos, paused));
        self.update_next();
    }

    /// Remembers what is playing, so the next start continues there.
    fn save_resume(&mut self) {
        if self.resume_wait {
            return; // keep what the last session saved
        }
        let st = &self.status;
        let (state, pl, idx, path, sub, pos) = match (&self.playing, &st.track) {
            (Some((pl, idx, t)), Some(_)) if st.state != State::Stopped => {
                (if st.state == State::Paused { "paused" } else { "playing" }, *pl, *idx, t.path.to_string_lossy().into_owned(), t.subsong, st.position)
            }
            _ => {
                let p = &self.lists[self.active];
                let t = p.items.get(p.focus);
                ("stopped", self.active, p.focus, t.map(|t| t.path.to_string_lossy().into_owned()).unwrap_or_default(), t.map(|t| t.subsong).unwrap_or(0), 0.0)
            }
        };
        let s = &mut self.settings;
        s.set("resume.state", state);
        s.set("resume.playlist", pl);
        s.set("resume.index", idx);
        s.set("resume.path", path);
        s.set("resume.subsong", sub);
        s.set("resume.position", format!("{pos:.2}"));
    }

    /// Continues where the last session left off.
    fn resume(&mut self) {
        let s = &self.settings;
        let Some(state) = s.get("resume.state").map(str::to_string) else { return };
        let pl = (s.f32("resume.playlist", 0.0) as usize).min(self.lists.len() - 1);
        let hint = s.f32("resume.index", 0.0) as usize;
        let path = s.str("resume.path", "");
        let pos = s.get("resume.position").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        let sub = s.f32("resume.subsong", 0.0) as u32;
        let p = &self.lists[pl];
        let is = |t: &Arc<Track>| t.subsong == sub && t.path.to_string_lossy() == path;
        let idx = if p.items.get(hint).is_some_and(is) { Some(hint) } else { p.items.iter().position(is) };
        let Some(idx) = idx else { return };
        if !self.lists[pl].items[idx].path.exists() {
            // its disk is not there now: keep the saved state for later
            self.resume_wait = true;
            return;
        }
        if self.lists[pl].items[idx].sample_rate == 0 {
            // not read by the library yet: read this one file now
            let t = &self.lists[pl].items[idx];
            let fresh = if t.subsong == 0 { Track::from_file(&t.path) } else { library::cue_tracks_of(&t.path).into_iter().find(|c| c.subsong == t.subsong) };
            match fresh {
                Some(n) => {
                    self.lists[pl].items[idx] = Arc::new(n);
                    self.lists[pl].generation += 1;
                }
                None => {
                    self.resume_wait = true;
                    return;
                }
            }
        }
        self.active = pl;
        let p = &mut self.lists[pl];
        p.focus = idx;
        p.sel.iter_mut().for_each(|x| *x = false);
        if let Some(x) = p.sel.get_mut(idx) {
            *x = true;
        }
        match state.as_str() {
            "playing" => self.play_index_at(pl, idx, pos, false),
            "paused" => self.play_index_at(pl, idx, pos, true),
            _ => {}
        }
        self.center_pending = true;
    }


    /// Shows the playing track: its playlist, selected and centred.
    fn show_playing(&mut self) -> bool {
        let Some((pl, idx, _)) = self.playing.clone() else { return false };
        if pl >= self.lists.len() || idx >= self.lists[pl].items.len() {
            return false;
        }
        self.active = pl;
        let p = &mut self.lists[pl];
        p.sel.iter_mut().for_each(|s| *s = false);
        if let Some(x) = p.sel.get_mut(idx) {
            *x = true;
        }
        p.focus = idx;
        p.anchor = idx;
        self.center_pending = true;
        true
    }

        fn next_index(&mut self, pl: usize, idx: usize, user: bool) -> Option<usize> {
        let n = self.lists.get(pl)?.items.len();
        if n == 0 {
            return None;
        }
        match self.order {
            Order::Default => (idx + 1 < n).then_some(idx + 1),
            Order::RepeatPlaylist => Some((idx + 1) % n),
            Order::RepeatTrack if !user => Some(idx.min(n - 1)),
            Order::RepeatTrack => (idx + 1 < n).then_some(idx + 1),
            Order::Shuffle => {
                if n == 1 {
                    return Some(0);
                }
                let mut r = (self.rand() % n as u64) as usize;
                if r == idx {
                    r = (r + 1) % n;
                }
                Some(r)
            }
        }
    }

    fn update_next(&mut self) {
        let next = match self.playing.clone() {
            Some((pl, idx, _)) if !self.stop_after_current => self.next_index(pl, idx, false).and_then(|i| self.lists[pl].items.get(i).cloned()),
            _ => None,
        };
        self.player.send(Cmd::SetNext(next));
    }

    fn play_pause(&mut self) {
        match self.status.state {
            State::Playing => self.player.send(Cmd::Pause(true)),
            State::Paused => self.player.send(Cmd::Pause(false)),
            State::Stopped if self.resume_wait && self.playing.is_none() => {
                // continue the last session, now that its file may be back
                self.resume_wait = false;
                self.resume();
                if self.playing.is_none() && !self.resume_wait {
                    self.play_selected_or_first();
                }
            }
            State::Stopped => self.play_selected_or_first(),
        }
    }

    fn play_selected_or_first(&mut self) {
        let p = &self.lists[self.active];
        let idx = p.selected().first().copied().unwrap_or(if p.focus < p.items.len() { p.focus } else { 0 });
        self.play_index(self.active, idx);
    }

    fn skip(&mut self, forward: bool) {
        let Some((pl, idx, _)) = self.playing.clone() else {
            return self.play_selected_or_first();
        };
        let i = if forward {
            self.next_index(pl, idx, true)
        } else if idx > 0 {
            Some(idx - 1)
        } else {
            None
        };
        if let Some(i) = i {
            self.play_index(pl, i);
        }
    }

    fn poll_player(&mut self) {
        let mut st = self.player.status.lock().unwrap();
        let finished = std::mem::take(&mut st.finished);
        let failed = st.failed.take();
        let listens = std::mem::take(&mut st.listens);
        self.status = st.clone();
        drop(st);
        if self.status.changes != self.last_changes {
            self.last_changes = self.status.changes;
            if let (Some(t), Some((pl, idx, _))) = (self.status.track.clone(), self.playing.clone()) {
                if let Some(p) = self.lists.get(pl) {
                    let found = p.index_of(&t, idx + 1).or_else(|| p.index_of(&t, idx));
                    if let Some(i) = found {
                        self.selection_follows(pl, idx, i);
                        self.playing = Some((pl, i, t.clone()));
                        if self.lists[pl].view.row_h > 0.0 && pl == self.active && self.settings.get("follow_playback") != Some("no") {
                            let p = &mut self.lists[pl];
                            p.layout();
                            p.view.scroll_to(p.item_row[i]);
                        }
                    }
                }
                // logged at once, so the log shows what plays even before
                // the listen ends (and if the program never gets to say)
                self.stats.event("play_start", Some(&t), &format!("{:.1}", self.status.position));
                self.failures = 0;
                if self.stop_after_current {
                    self.stop_after_current = false;
                }
                self.update_next();
            }
        }
        self.record_listens(listens);
        if let Some((t, msg)) = failed {
            self.message = Some(format!("Cannot play {}: {msg}", t.path.display()));
            // its music folder is gone (disk not mounted): skipping on
            // through the playlist would only fail the same way
            let missing = self.missing_folders();
            if missing.iter().any(|f| t.path.starts_with(f)) {
                self.message = Some(format!("Cannot play {}: the music folder {} is not available (is its disk mounted?).", t.path.display(), missing.join(", ")));
                self.failures = 20;
            }
            self.failures += 1;
            if self.failures < 20 {
                if let Some((pl, idx, _)) = self.playing.clone() {
                    let i = self.lists[pl].index_of(&t, idx).unwrap_or(idx);
                    if let Some(n) = self.next_index(pl, i, true) {
                        self.play_index(pl, n);
                    }
                }
            }
        }
        if finished {
            self.playing = self.playing.take().filter(|_| false);
        }
    }

    fn record_listens(&mut self, listens: Vec<crate::player::Listen>) {
        if listens.is_empty() {
            return;
        }
        let playlist = self.playing.as_ref().and_then(|(pl, _, _)| self.lists.get(*pl)).map(|p| p.name.clone()).unwrap_or_default();
        let rg = match self.rg {
            ReplayGain::Off => "off",
            ReplayGain::Track => "track",
            ReplayGain::Album => "album",
        };
        let vol = if self.volume <= 0.001 { -100.0 } else { (self.volume - 1.0) * 50.0 };
        let ctx = crate::stats::Context { playlist: &playlist, order: self.order.key(), replaygain: rg, volume_db: vol };
        for l in &listens {
            self.stats.record(l, &ctx);
        }
        if let Some(e) = self.stats.error.take() {
            self.message = Some(e);
        }
    }

    // ------------------------------------------------------------ actions

    fn tracks_from_paths(&self, paths: &[PathBuf]) -> Vec<Arc<Track>> {
        let mut files = Vec::new();
        fn walk(p: &Path, out: &mut Vec<PathBuf>) {
            if p.is_dir() {
                let mut v: Vec<PathBuf> = std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
                v.sort();
                for c in v {
                    walk(&c, out);
                }
            } else {
                out.push(p.to_path_buf());
            }
        }
        for p in paths {
            walk(p, &mut files);
        }
        let mut out = Vec::new();
        for f in files {
            let ext = f.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if ext == "m3u" || ext == "m3u8" {
                out.extend(playlist::load_m3u(&f, &self.library));
            } else if library::is_audio(&f) {
                // prefer library entries (cue images expand to their tracks)
                let from_lib: Vec<_> = self.library.tracks.iter().filter(|t| t.path == f).cloned().collect();
                if !from_lib.is_empty() {
                    out.extend(from_lib);
                } else if let Some(t) = Track::from_file(&f) {
                    out.push(Arc::new(t));
                }
            }
        }
        out
    }

    /// Notes that a library search led to tracks being used.
    fn note_search(&mut self, how: &str, n: usize) {
        if !self.lib_search.trim().is_empty() {
            let v = format!("{}\t{how}\t{n}", self.lib_search.trim());
            self.stats.event("search_used", None, &v.replace('\t', " | "));
        }
    }

    fn send_to_playlist(&mut self, tracks: Vec<Arc<Track>>, play: bool) {
        self.note_search(if play { "play" } else { "send" }, tracks.len());
        let name = "Library selection";
        let pl = match self.lists.iter().position(|p| p.name == name && p.query.is_none()) {
            Some(i) => i,
            None => {
                self.lists.push(Playlist::new(name));
                self.lists.len() - 1
            }
        };
        self.lists[pl].set_items(tracks);
        self.lists[pl].view.scroll = 0.0;
        self.active = pl;
        if play {
            self.play_index(pl, 0);
        }
    }

    /// Reads the tags of playlist entries the library scan has not reached.
    fn poll_fill(&mut self) {
        let mut got: HashMap<(PathBuf, u32), Arc<Track>> = HashMap::new();
        while let Ok(t) = self.fill_rx.try_recv() {
            got.insert((t.path.clone(), t.subsong), t);
        }
        if !got.is_empty() {
            for p in self.lists.iter_mut() {
                let mut changed = false;
                for it in p.items.iter_mut() {
                    if it.sample_rate == 0
                        && let Some(n) = got.get(&(it.path.clone(), it.subsong))
                    {
                        *it = n.clone();
                        changed = true;
                    }
                }
                if changed {
                    p.generation += 1;
                }
            }
            // and into the library, so views and searches have them now
            let mut lib_changed = false;
            let tracks = &mut self.library.tracks;
            for (i, t) in tracks.clone().iter().enumerate() {
                if t.sample_rate == 0
                    && let Some(n) = got.get(&(t.path.clone(), t.subsong))
                {
                    tracks[i] = n.clone();
                    lib_changed = true;
                }
            }
            for (k, t) in got {
                self.library.by_key.insert(t.key(), t.clone());
                self.filled.insert(k, t);
            }
            if lib_changed {
                self.library_changed();
                self.rebuild_tree();
            }
        }
        if self.fill_checked.elapsed() < Duration::from_millis(300) {
            return;
        }
        self.fill_checked = std::time::Instant::now();
        for p in &self.lists {
            for it in p.items.iter().filter(|t| t.sample_rate == 0) {
                let k = (it.path.clone(), it.subsong);
                if self.fill_asked.insert(k.clone()) {
                    let _ = self.fill_tx.send(k);
                }
            }
        }
    }

    fn add_to_active(&mut self, tracks: Vec<Arc<Track>>) {
        self.note_search("add", tracks.len());
        let name = self.lists[self.active].name.clone();
        for t in tracks.iter().take(500) {
            self.stats.event("playlist_add", Some(t), &name);
        }
        let p = &mut self.lists[self.active];
        if p.query.is_some() {
            self.message = Some("Auto playlists are filled from the library and can't be edited.".into());
            return;
        }
        let at = p.items.len();
        p.insert(at, tracks);
        p.layout();
        if let Some(&r) = p.item_row.get(at) {
            p.view.scroll_to(r);
        }
    }

    fn new_playlist(&mut self, name: &str) -> usize {
        let mut n = name.to_string();
        let mut k = 2;
        while self.lists.iter().any(|p| p.name == n) {
            n = format!("{name} ({k})");
            k += 1;
        }
        self.lists.push(Playlist::new(&n));
        self.active = self.lists.len() - 1;
        self.active
    }

    /// Remembers playlist `i` so the next change to it can be undone.
    fn keep_undo(&mut self, i: usize, closing: bool) {
        if let Some(p) = self.lists.get(i)
            && p.query.is_none()
        {
            self.undo = Some((i, p.name.clone(), p.items.clone(), closing));
        }
        self.undo_sort = None;
    }

    /// Before sorting playlist `i`: a run of sorts (clicking one column
    /// after another) is undone in one step, back to the order before it.
    fn keep_undo_sort(&mut self, i: usize) {
        let Some(p) = self.lists.get(i) else { return };
        let same_run = self.undo_sort == Some((i, p.generation)) && self.undo.as_ref().is_some_and(|u| u.0 == i && !u.3);
        if !same_run {
            self.keep_undo(i, false);
        }
    }

    /// After sorting playlist `i`.
    fn sorted(&mut self, i: usize) {
        if let Some(p) = self.lists.get(i)
            && p.query.is_none()
        {
            self.undo_sort = Some((i, p.generation));
        }
    }

    fn undo(&mut self) {
        let Some((i, name, items, closed)) = self.undo.take() else { return };
        self.undo_sort = None;
        if closed {
            let i = i.min(self.lists.len());
            self.lists.insert(i, Playlist::new(&name));
            self.lists[i].set_items(items);
            if let Some((pl, idx, t)) = self.playing.clone()
                && pl >= i
            {
                self.playing = Some((pl + 1, idx, t));
            }
            self.active = i;
        } else if let Some(p) = self.lists.get_mut(i) {
            p.set_items(items);
            self.active = i;
        }
        self.update_next();
    }

    fn close_playlist(&mut self, i: usize) {
        if i >= self.lists.len() {
            return;
        }
        if self.lists[i].name == "Default" || self.lists.len() == 1 {
            self.message = Some(format!("The \"{}\" playlist can't be closed. (To empty it: Edit → Clear playlist.)", self.lists[i].name));
            return;
        }
        self.keep_undo(i, true);
        self.lists.remove(i);
        if self.lists.is_empty() {
            self.lists.push(Playlist::new("Default"));
        }
        if let Some((pl, idx, t)) = self.playing.clone() {
            if pl == i {
                self.playing = None;
            } else if pl > i {
                self.playing = Some((pl - 1, idx, t));
            }
        }
        if self.active >= self.lists.len() || self.active > i {
            self.active = self.active.saturating_sub(1).min(self.lists.len() - 1);
        }
        self.update_next();
    }

    pub fn save(&mut self) {
        self.save_resume();
        let s = &mut self.settings;
        s.set("order", self.order.key());
        s.set("replaygain", match self.rg {
            ReplayGain::Off => "off",
            ReplayGain::Track => "track",
            ReplayGain::Album => "album",
        });
        s.set("volume", format!("{:.3}", self.volume));
        s.set("split", self.split.round());
        s.set("vsplit", self.vsplit.round());
        s.set("browser_w", self.browser_box.size.0.round());
        s.set("browser_h", self.browser_box.size.1.round());
        s.set("about_w", self.about_box.size.0.round());
        if self.art_w > 0.0 {
            s.set("art_w", self.art_w.round());
        }
        s.set("about_h", self.about_box.size.1.round());
        // proportions, from the pixel positions if never dragged since
        let (w, h) = self.split_space;
        let frac = |f: f32, px: f32, space: f32| if f > 0.0 { f } else if space > px && px > 0.0 { px / space } else { 0.0 };
        let sf = frac(self.split_frac, self.split, w);
        let vf = frac(self.vsplit_frac, self.vsplit, h);
        if sf > 0.0 {
            s.set("split_frac", format!("{sf:.4}"));
        }
        if vf > 0.0 {
            s.set("vsplit_frac", format!("{vf:.4}"));
        }
        s.set("visualization", &self.vis_mode);
        s.set("library_view", self.view.key());
        s.set("active_playlist", self.active);
        let cols: Vec<String> = self
            .cols
            .iter()
            .zip(&self.col_fmts)
            .map(|(c, f)| {
                let a = match c.align {
                    Align::Left => "l",
                    Align::Right => "r",
                    Align::Center => "c",
                };
                format!("{}|{}|{}|{}", c.title, c.width.round(), a, f.source)
            })
            .collect();
        s.set_list("column", &cols);
        s.save();
        if let Err(e) = playlist::save_all(&data_dir().join("playlists"), &self.lists) {
            eprintln!("foolin2000: cannot save playlists: {e}");
        }
    }

    fn open_browser(&mut self, mode: BrowseMode) {
        let album = self.art_target.clone().filter(|d| mode == BrowseMode::Cover && d.is_dir());
        let start = album
            .or_else(|| self.settings
            .get("last_dir")
            .map(PathBuf::from)
            .filter(|p| p.is_dir()))
            .or_else(|| self.folders().first().map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into())));
        let mut b = Browser {
            mode,
            dir: start,
            entries: Vec::new(),
            sel: Vec::new(),
            anchor: 0,
            view: TableState::default(),
            name: if mode == BrowseMode::SavePlaylist { format!("{}.m3u8", self.lists[self.active].name) } else { String::new() },
            path_text: String::new(),
        };
        browser_load(&mut b);
        self.browser_box.pos = None;
        self.dialog = Some(Dialog::Browse(b));
    }

    // ------------------------------------------------------------ drawing

    fn toolbar(&mut self, ui: &mut Ui, r: Rect) {
        let th = ui.theme;
        ui.panel(r, th.panel);
        ui.canvas.fill(Rect::new(r.x, r.bottom() - 1.0, r.w, 1.0), th.border);
        let b = r.h - 6.0;
        let mut x = r.x + 6.0;
        let y = r.y + 3.0;
        let mut btn = |ui: &mut Ui, name: &str, icon: Icon, active: bool| {
            let hit = ui.icon_button(id(name), Rect::new(x, y, b + 4.0, b), icon, active);
            x += b + 6.0;
            hit
        };
        if btn(ui, "stop", Icon::Stop, false) {
            self.player.send(Cmd::Stop);
        }
        let playing = self.status.state == State::Playing;
        if btn(ui, "play", if playing { Icon::Pause } else { Icon::Play }, false) {
            self.play_pause();
        }
        if btn(ui, "prev", Icon::Prev, false) {
            self.skip(false);
        }
        if btn(ui, "next", Icon::Next, false) {
            self.skip(true);
        }
        // playback order
        let ow = 128.0;
        let orect = Rect::new(x + 4.0, y + 3.0, ow, b - 6.0);
        if ui.button(id("order"), orect, self.order.name()) {
            ui.open_popup(id("order-menu"), (orect.x, orect.bottom()));
        }
        x += ow + 14.0;
        // volume on the right
        let vw = 110.0;
        let vr = Rect::new(r.right() - vw - 10.0, y, vw, b);
        if let Some(v) = ui.slider(id("volume"), vr, self.volume, 0.05) {
            self.volume = v;
            self.player.send(Cmd::Volume(self.gain()));
        }
        let db = if self.volume <= 0.001 { "mute".to_string() } else { format!("{:.0} dB", (self.volume - 1.0) * 50.0) };
        let dbw = ui.measure("-50 dB") + 8.0;
        ui.label(Rect::new(vr.x - dbw - 6.0, y, dbw, b), &db, th.text_dim, Align::Right);
        // seek bar and time
        let tw = ui.measure("00:00:00 / 00:00:00") + 12.0;
        let seek = Rect::new(x, y, (vr.x - dbw - 20.0 - tw - x).max(40.0), b);
        let dur = self.status.track.as_ref().map(|t| t.duration).unwrap_or(0.0);
        self.wave.set_track(self.status.track.as_ref());
        let wr = Rect::new(seek.x, seek.y + 2.0, seek.w, seek.h - 4.0);
        let hot = ui.mouse_over(wr);
        let now = std::time::Instant::now();
        match ui.drag_value(id("seek"), wr) {
            Some(v) if dur > 0.0 && self.status.state != State::Stopped => {
                // the marker follows the mouse at once; the player seeks at
                // most every 150 ms meanwhile (each seek flushes the sound)
                let target = v as f64 * dur;
                self.seek_drag = Some(target);
                if self.seek_sent.is_none_or(|(t, at)| (t - target).abs() > 0.2 && now - at >= Duration::from_millis(150)) {
                    self.player.send(Cmd::Seek(target));
                    self.seek_sent = Some((target, now));
                }
            }
            _ => {
                if let Some(target) = self.seek_drag.take() {
                    // released: the exact place
                    if self.seek_sent.is_none_or(|(t, _)| t != target) {
                        self.player.send(Cmd::Seek(target));
                    }
                    self.seek_sent = Some((target, now));
                }
            }
        }
        // until the player reports the new place, show where it is going
        let pos = match (self.seek_drag, self.seek_sent) {
            (Some(t), _) => t,
            (None, Some((t, at))) if (self.status.position - t).abs() > 1.0 && now - at < Duration::from_millis(1500) => t,
            _ => self.status.position,
        };
        if self.seek_drag.is_some() || self.seek_sent.is_some_and(|(_, at)| now - at < Duration::from_millis(1500)) {
            ui.request_repaint();
        }
        let frac = if dur > 0.0 { (pos / dur) as f32 } else { 0.0 };
        self.wave.draw(&mut ui.canvas, wr, &th, self.status.track.as_ref().map(|_| frac), hot);
        let time = if self.status.track.is_some() { format!("{} / {}", fmt_time(pos), fmt_time(dur)) } else { String::new() };
        ui.label(Rect::new(seek.right() + 8.0, y, tw, b), &time, th.text, Align::Left);
    }

    fn library_panel(&mut self, ui: &mut Ui, r: Rect) {
        let th = ui.theme;
        let (top, rest) = r.split_top(th.row_h + 12.0);
        ui.panel(top, th.panel);
        let mut submit = false;
        let vw = ui.measure("By album artist") + 28.0;
        let (vr, sr) = top.shrink(5.0).split_right(vw);
        // an × to clear the search, while there is one
        let xw = if self.lib_search.is_empty() { 0.0 } else { sr.h.max(ui.measure("×") + 14.0) };
        let field = Rect::new(sr.x, sr.y, sr.w - 5.0 - xw, sr.h);
        if ui.text_input(id("lib-search"), field, &mut self.lib_search, "Search library", &mut submit) {
            ui.request_repaint();
        }
        if xw > 0.0 && ui.button(id("lib-search-clear"), Rect::new(field.right(), sr.y, xw, sr.h), "×") {
            self.lib_search.clear();
            ui.request_repaint();
        }
        if ui.button(id("lib-view"), vr, self.view.name()) {
            ui.open_popup(id("view-menu"), (vr.x, vr.bottom()));
        }
        let items: Vec<MenuItem> = tree::View::ALL.iter().map(|v| MenuItem::Check(v.name(), *v == self.view)).collect();
        if let Some(i) = ui.popup_menu(id("view-menu"), &items) {
            self.view = tree::View::ALL[i];
            self.lib_search_applied = None;
        }
        if self.lib_search_applied.as_deref() != Some(self.lib_search.as_str()) {
            let changed = self.lib_search_applied.is_some();
            self.lib_search_applied = Some(self.lib_search.clone());
            self.lib_view.scroll = 0.0;
            // a changed search keeps the selection, and shows it
            self.lib_reveal = changed;
            self.rebuild_tree();
        }
        if submit {
            let t = self.lib_selection_or_all();
            self.send_to_playlist(t, true);
        }
        let rows = &self.rows;
        let sel = &self.lib_sel;
        let expanded = &self.expanded;
        let lib_id = id("library");
        let count_w = ui.measure("000000") + 12.0;
        self.lib_cols[0].width = (rest.w - 12.0 - count_w).max(40.0);
        let ev = ui.table(
            lib_id,
            rest,
            &mut self.lib_cols,
            false,
            rows.len(),
            &mut self.lib_view,
            &|i| {
                let r = &rows[i];
                RowStyle {
                    selected: sel[i],
                    depth: r.depth,
                    expander: if r.expandable { Some(expanded.contains(&r.key)) } else { None },
                    bold: i == 0,
                    ..Default::default()
                }
            },
            &mut |i, c, out| {
                let r = &rows[i];
                if c == 0 {
                    out.push_str(&r.label);
                } else if r.count > 0 {
                    out.push_str(&r.count.to_string());
                }
            },
        );
        let touched = !ev.is_empty();
        for e in ev {
            match e {
                TableEvent::Toggle(i) => self.toggle_row(i),
                TableEvent::Press { row: Some(i), press } => {
                    if press.button == 1 && press.count == 2 {
                        let t = self.lib_selection();
                        self.send_to_playlist(t, true);
                    } else if press.button == 1 {
                        ugui::Ui::apply_selection(&mut self.lib_sel, &mut self.lib_anchor, i, press.mods, true);
                        if !press.mods.ctrl && !press.mods.shift {
                            for (j, s) in self.lib_sel.iter_mut().enumerate() {
                                *s = j == i;
                            }
                        }
                    } else if press.button == 2 {
                        if !self.lib_sel[i] {
                            ugui::Ui::apply_selection(&mut self.lib_sel, &mut self.lib_anchor, i, Default::default(), false);
                        }
                        let t = self.lib_selection();
                        self.add_to_active(t);
                    } else if press.button == 3 {
                        if !self.lib_sel[i] {
                            ugui::Ui::apply_selection(&mut self.lib_sel, &mut self.lib_anchor, i, Default::default(), false);
                        }
                        ui.open_popup(id("lib-menu"), press.pos);
                    }
                }
                TableEvent::Key(k) => match k.key {
                    Key::Enter => {
                        let t = self.lib_selection();
                        self.send_to_playlist(t, true);
                    }
                    Key::Up | Key::Down => {
                        let cur = self.lib_sel.iter().position(|s| *s).unwrap_or(0);
                        let n = if k.key == Key::Up { cur.saturating_sub(1) } else { (cur + 1).min(self.rows.len().saturating_sub(1)) };
                        ugui::Ui::apply_selection(&mut self.lib_sel, &mut self.lib_anchor, n, Default::default(), false);
                        self.lib_view.scroll_to(n);
                    }
                    Key::Right | Key::Left => {
                        if let Some(cur) = self.lib_sel.iter().position(|s| *s) {
                            let open = self.row_expanded(cur);
                            if open == Some(k.key == Key::Left) {
                                self.toggle_row(cur);
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if touched {
            self.lib_keys = self.rows.iter().zip(&self.lib_sel).filter(|(_, s)| **s).map(|(r, _)| r.key.clone()).collect();
        }
        let choice = ui.popup_menu(
            id("lib-menu"),
            &[
                MenuItem::Item("Play"),
                MenuItem::Item("Send to current playlist"),
                MenuItem::Item("Add to current playlist"),
                MenuItem::Item("Send to new playlist"),
                MenuItem::Separator,
                MenuItem::Item("Create auto playlist from search"),
            ],
        );
        match choice {
            Some(0) => {
                let t = self.lib_selection();
                self.send_to_playlist(t, true);
            }
            Some(1) => {
                let t = self.lib_selection();
                let p = &mut self.lists[self.active];
                if p.query.is_none() {
                    p.set_items(t);
                }
            }
            Some(2) => {
                let t = self.lib_selection();
                self.add_to_active(t);
            }
            Some(3) => {
                let t = self.lib_selection();
                let name = t.first().and_then(|t| t.tag("ALBUM").map(|s| s.to_string())).unwrap_or_else(|| "New playlist".into());
                let i = self.new_playlist(&name);
                self.lists[i].set_items(t);
            }
            Some(5) => self.dialog = Some(Dialog::NewAuto(self.lib_search.clone())),
            _ => {}
        }
    }

    fn lib_selection_or_all(&self) -> Vec<Arc<Track>> {
        let t = self.lib_selection();
        if !t.is_empty() {
            return t;
        }
        self.tree.node.tracks.iter().filter_map(|&i| self.tree.tracks.get(i).cloned()).collect()
    }

    fn row_expanded(&self, i: usize) -> Option<bool> {
        let r = self.rows.get(i)?;
        r.expandable.then(|| self.expanded.contains(&r.key))
    }

    fn toggle_row(&mut self, i: usize) {
        if !self.rows[i].expandable {
            return;
        }
        let key = self.rows[i].key.clone();
        if !self.expanded.remove(&key) {
            self.expanded.insert(key.clone());
        }
        self.flatten_tree();
        if let Some(j) = self.rows.iter().position(|r| r.key == key) {
            self.lib_sel[j] = true;
            self.lib_anchor = j;
        }
    }

    fn playlist_panel(&mut self, ui: &mut Ui, r: Rect) {
        let th = ui.theme;
        let (tabs_r, body) = r.split_top(th.row_h + 8.0);
        let names: Vec<&str> = self.lists.iter().map(|p| p.name.as_str()).collect();
        match ui.tabs(id("tabs"), tabs_r, &names, self.active) {
            Some(TabEvent::Select(i)) => self.active = i,
            Some(TabEvent::Close(i)) => self.close_playlist(i),
            Some(TabEvent::DoubleClick(Some(i))) => self.dialog = Some(Dialog::Rename(i, self.lists[i].name.clone())),
            Some(TabEvent::DoubleClick(None)) => {
                self.new_playlist("New playlist");
            }
            Some(TabEvent::Context(i, pos)) => {
                self.menu_target = i;
                if let Some(i) = i {
                    self.active = i;
                }
                ui.open_popup(id("tab-menu"), pos);
            }
            Some(TabEvent::Drop { source, tab }) => {
                if source == id("library") {
                    let t = self.lib_selection();
                    let keep = self.active;
                    self.active = tab;
                    self.add_to_active(t);
                    self.active = keep;
                }
            }
            None => {}
        }
        let tab_choice = ui.popup_menu(
            id("tab-menu"),
            &[
                MenuItem::Item("New playlist"),
                MenuItem::Item("New auto playlist…"),
                if self.menu_target.is_some() { MenuItem::Item("Rename…") } else { MenuItem::Disabled("Rename…") },
                if self.menu_target.is_some() { MenuItem::Item("Close") } else { MenuItem::Disabled("Close") },
                MenuItem::Separator,
                MenuItem::Item("Load M3U playlist…"),
                MenuItem::Item("Save as M3U…"),
            ],
        );
        match tab_choice {
            Some(0) => {
                self.new_playlist("New playlist");
            }
            Some(1) => self.dialog = Some(Dialog::NewAuto(String::new())),
            Some(2) => {
                if let Some(i) = self.menu_target {
                    self.dialog = Some(Dialog::Rename(i, self.lists[i].name.clone()));
                }
            }
            Some(3) => {
                if let Some(i) = self.menu_target {
                    self.close_playlist(i);
                }
            }
            Some(5) => self.open_browser(BrowseMode::LoadPlaylist),
            Some(6) => self.open_browser(BrowseMode::SavePlaylist),
            _ => {}
        }

        let active = self.active;
        let playing = self.playing.as_ref().filter(|(pl, _, _)| *pl == active).map(|(_, i, _)| *i);
        let state = self.status.state;
        let rh = th.row_h;
        // the cover column is as wide as the user made it (at first, four
        // rows high); each album takes enough rows for its cover
        if self.art_w <= 0.0 {
            self.art_w = (rh * playlist::ART_ROWS as f32 - 6.0 + 10.0).floor();
        }
        self.art_w = self.art_w.clamp(40.0, 600.0);
        let art_w = self.art_w;
        let art_rows = ((art_w - 10.0 + 6.0) / rh).ceil().max(1.0) as usize;
        for l in &mut self.lists {
            l.art_rows = art_rows;
        }
        if !ui.input.down[0] || self.art_px == 0 {
            self.art_px = (art_w - 10.0) as u32;
        }
        if ui.input.release == Some(1)
            && let Some((l, i)) = self.pl_click.take()
            && l == active
            && ui.dragging().is_none()
        {
            let p = &mut self.lists[active];
            if i < p.sel.len() {
                ugui::Ui::apply_selection(&mut p.sel, &mut p.anchor, i, Default::default(), false);
            }
        }
        let p = &mut self.lists[active];
        p.layout();
        if self.center_pending && p.view.row_h > 1.0 {
            self.center_pending = false;
            if let Some(&r) = p.item_row.get(p.focus) {
                p.view.center_on(r);
            }
        }
        let fmts = &self.col_fmts;
        let items = &p.items;
        let sel = &p.sel;
        let disp = &p.disp;
        let groups = &p.groups;
        let focus = p.focus;
        let pid = id("playlist");
        let mut tcols = vec![Column::new("", art_w, Align::Left)];
        tcols.extend(self.cols.iter().cloned());
        let ev = ui.table(
            pid,
            body,
            &mut tcols,
            true,
            disp.len(),
            &mut p.view,
            &|r| match disp[r] {
                Disp::Item(i) => RowStyle { selected: sel[i], focused: i == focus, playing: Some(i) == playing, ..Default::default() },
                Disp::Header(g) => {
                    let gr = &groups[g];
                    RowStyle { header: true, header_indent: 0.0, selected: (gr.start..gr.start + gr.len).all(|i| sel[i]), ..Default::default() }
                }
                Disp::Pad(_) => RowStyle::default(),
            },
            &mut |r, c, out| match disp[r] {
                Disp::Item(i) => {
                    if c == 1 {
                        if Some(i) == playing {
                            out.push_str(match state {
                                State::Paused => "‖",
                                _ => "▶",
                            });
                        }
                    } else if c > 1 {
                        fmts[c - 1].eval_into(&items[i], out);
                    }
                }
                Disp::Header(g) => {
                    let gr = &groups[g];
                    let t = &items[gr.start];
                    if c == 0 {
                        match t.tag("ALBUM") {
                            Some(album) => {
                                if let Some(a) = t.album_artist() {
                                    out.push_str(&a);
                                    out.push_str("  —  ");
                                }
                                out.push_str(album);
                                if let Some(y) = t.year() {
                                    out.push_str(&format!("  ({y})"));
                                }
                            }
                            None => out.push_str(&t.path.parent().and_then(|d| d.file_name()).map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()),
                        }
                    } else {
                        let d: f64 = items[gr.start..gr.start + gr.len].iter().map(|t| t.duration).sum();
                        out.push_str(&format!("{} {}  ·  {}", gr.len, if gr.len == 1 { "track" } else { "tracks" }, format_duration(d)));
                    }
                }
                Disp::Pad(_) => {}
            },
        );
        // keep widths the user set, the cover column's too
        self.art_w = tcols[0].width.clamp(40.0, 600.0);
        for (c, t) in self.cols.iter_mut().zip(tcols.iter().skip(1)) {
            c.width = t.width;
        }
        // cover art beside each visible group
        let p = &self.lists[active];
        let view = &p.view;
        if view.row_h > 0.0 {
            let first = (view.scroll / view.row_h) as usize;
            let last = (((view.scroll + view.view_h) / view.row_h) as usize + 1).min(p.disp.len());
            let mut seen = HashSet::new();
            ui.canvas.push_clip(view.body);
            for r in first..last {
                let g = match p.disp[r] {
                    Disp::Header(g) | Disp::Pad(g) => g,
                    Disp::Item(i) => match p.disp[..=p.item_row[i]].iter().rev().find_map(|d| if let Disp::Header(g) = d { Some(*g) } else { None }) {
                        Some(g) => g,
                        None => continue,
                    },
                };
                if !seen.insert(g) {
                    continue;
                }
                let gr = &p.groups[g];
                let y0 = view.body.y + p.item_row[gr.start] as f32 * view.row_h - view.scroll;
                let size = (art_w - 10.0).floor();
                let ar = Rect::new(view.body.x + 5.0, y0 + 3.0, size, size);
                match self.art.get(&p.items[gr.start], self.art_px) {
                    Some(img) => {
                        // fit, keeping the aspect ratio
                        let s = (size / img.width as f32).min(size / img.height as f32);
                        let (w, h) = ((img.width as f32 * s).round(), (img.height as f32 * s).round());
                        ui.canvas.image(&img, Rect::new(ar.x + ((size - w) / 2.0).round(), ar.y + ((size - h) / 2.0).round(), w, h));
                    }
                    None => ui.canvas.fill(ar, th.row_alt.mix(th.border, 0.5)),
                }
            }
            ui.canvas.pop_clip();
        }
        for e in ev {
            let p = &mut self.lists[active];
            // a press on a cover: the whole album, and a menu for its cover
            if let TableEvent::Press { row: Some(r), press } = &e
                && press.pos.0 < p.view.body.x + art_w
                && let Some(g) = group_of_row(p, *r)
                && (press.button == 1 || press.button == 3)
            {
                let gr = p.groups[g].clone();
                if press.button == 1 && press.count == 2 {
                    self.play_index(active, gr.start);
                    continue;
                }
                if !press.mods.ctrl {
                    p.sel.iter_mut().for_each(|s| *s = false);
                }
                for s in &mut p.sel[gr.start..gr.start + gr.len] {
                    *s = true;
                }
                p.focus = gr.start;
                p.anchor = gr.start;
                if press.button == 3 {
                    self.art_target = p.items[gr.start].path.parent().map(Path::to_path_buf);
                    ui.open_popup(id("art-menu"), press.pos);
                }
                continue;
            }
            match e {
                TableEvent::Press { row: Some(r), press } => match p.disp[r] {
                    Disp::Item(i) => {
                        p.focus = i;
                        if press.button == 1 && press.count == 2 {
                            self.play_index(active, i);
                        } else if press.button == 1 {
                            if p.sel[i] && !press.mods.ctrl && !press.mods.shift && p.sel.iter().filter(|s| **s).count() > 1 {
                                self.pl_click = Some((active, i));
                            }
                            ugui::Ui::apply_selection(&mut p.sel, &mut p.anchor, i, press.mods, true);
                        } else if press.button == 3 {
                            if !p.sel[i] {
                                ugui::Ui::apply_selection(&mut p.sel, &mut p.anchor, i, Default::default(), false);
                            }
                            ui.open_popup(id("pl-menu"), press.pos);
                        }
                    }
                    Disp::Header(g) => {
                        let gr = p.groups[g].clone();
                        if press.button == 1 && press.count == 2 {
                            self.play_index(active, gr.start);
                            continue;
                        }
                        if !press.mods.ctrl && !(press.button == 3 && p.sel[gr.start]) {
                            p.sel.iter_mut().for_each(|s| *s = false);
                        }
                        for s in &mut p.sel[gr.start..gr.start + gr.len] {
                            *s = true;
                        }
                        p.focus = gr.start;
                        p.anchor = gr.start;
                        if press.button == 3 {
                            ui.open_popup(id("pl-menu"), press.pos);
                        }
                    }
                    Disp::Pad(_) => p.sel.iter_mut().for_each(|s| *s = false),
                },
                TableEvent::Press { row: None, press } => {
                    p.sel.iter_mut().for_each(|s| *s = false);
                    if press.button == 3 {
                        ui.open_popup(id("pl-menu"), press.pos);
                    }
                }
                TableEvent::Drop { source, row } => {
                    let at = p.item_at_row(row);
                    if source == pid {
                        if p.query.is_none() {
                            p.move_selected(at);
                        }
                    } else if source == id("library") {
                        let t = self.lib_selection();
                        let p = &mut self.lists[active];
                        if p.query.is_none() {
                            p.insert(at, t);
                        }
                    }
                }
                TableEvent::HeaderClick(c) if c > 1 => {
                    let f = self.col_fmts[c - 1].clone();
                    self.keep_undo_sort(active);
                    // ratings sort by their number, not by star glyphs
                    if f.source == "{rating}" {
                        self.lists[active].sort_by(|t| crate::stats::rating(t).to_string());
                    } else {
                        self.lists[active].sort_by(|t| f.eval(t));
                    }
                    self.sorted(active);
                    self.message = Some("Sorted. Ctrl+Z (Edit → Undo) puts back the order from before sorting.".into());
                }
                TableEvent::Key(k) => self.playlist_key(k),
                TableEvent::HeaderRightClick(pos) => ui.open_popup(id("col-menu"), pos),
                TableEvent::FitColumn(c) if c >= 1 && c <= self.cols.len() => {
                    // the widest entry (and the title), like a spreadsheet
                    let f = &self.col_fmts[c - 1];
                    let mut w = ui.measure(&self.cols[c - 1].title);
                    let mut seen = HashSet::new();
                    for t in p.items.iter().take(50_000) {
                        let s = f.eval(t);
                        if seen.insert(s.clone()) {
                            w = w.max(ui.measure(&s));
                        }
                    }
                    self.cols[c - 1].width = (w + 14.0).ceil().clamp(24.0, 1200.0);
                }
                _ => {}
            }
        }
        if let Some(dir) = self.art_target.clone() {
            let has = self.art.has_cover(&dir).unwrap_or(false);
            let chosen = self.art.chosen(&dir).is_some();
            let items = [
                MenuItem::Item(if has { "Change cover image…" } else { "Locate cover image…" }),
                if chosen { MenuItem::Item("Use the folder's own cover") } else { MenuItem::Disabled("Use the folder's own cover") },
            ];
            match ui.popup_menu(id("art-menu"), &items) {
                Some(0) => self.open_browser(BrowseMode::Cover),
                Some(1) => {
                    if let Err(e) = self.art.choose(&dir, None) {
                        self.message = Some(format!("Cannot save the cover choice: {e}"));
                    }
                }
                _ => {}
            }
        }
        let shown: Vec<MenuItem> = COLUMN_CATALOG.iter().map(|c| MenuItem::Check(c.0, self.cols.iter().any(|x| x.title == c.0))).collect();
        if let Some(i) = ui.popup_menu(id("col-menu"), &shown) {
            let (title, w, a, f) = COLUMN_CATALOG[i];
            if let Some(j) = self.cols.iter().position(|x| x.title == title) {
                if self.cols.len() > 2 {
                    self.cols.remove(j);
                    self.col_fmts.remove(j);
                }
            } else {
                // insert in catalogue order
                let rank = |t: &str| COLUMN_CATALOG.iter().position(|c| c.0 == t).unwrap_or(usize::MAX);
                let at = self.cols.iter().position(|x| !x.title.is_empty() && rank(&x.title) > i).unwrap_or(self.cols.len());
                self.cols.insert(at, column(title, w, a));
                self.col_fmts.insert(at, Format::new(f));
            }
        }
        let p = &self.lists[active];
        let has_sel = p.sel.iter().any(|s| *s);
        let auto = p.query.is_some();
        let choice = ui.popup_menu(
            id("pl-menu"),
            &[
                if has_sel { MenuItem::Item("Play") } else { MenuItem::Disabled("Play") },
                if has_sel && !auto { MenuItem::Item("Remove") } else { MenuItem::Disabled("Remove") },
                if has_sel && !auto { MenuItem::Item("Crop") } else { MenuItem::Disabled("Crop") },
                MenuItem::Separator,
                MenuItem::Item("Select all"),
                if has_sel { MenuItem::Item("Send to new playlist") } else { MenuItem::Disabled("Send to new playlist") },
                MenuItem::Separator,
                if !auto { MenuItem::Item("Add files…") } else { MenuItem::Disabled("Add files…") },
                if !auto { MenuItem::Item("Add folder…") } else { MenuItem::Disabled("Add folder…") },
                MenuItem::Separator,
                if has_sel { MenuItem::Item("Rate…") } else { MenuItem::Disabled("Rate…") },
                if has_sel { MenuItem::Item("Edit tags…") } else { MenuItem::Disabled("Edit tags…") },
            ],
        );
        match choice {
            Some(0) => {
                if let Some(&i) = self.lists[active].selected().first() {
                    self.play_index(active, i);
                }
            }
            Some(1) => {
                let name = self.lists[active].name.clone();
                for t in self.lists[active].selected_tracks().iter().take(500) {
                    self.stats.event("playlist_remove", Some(t), &name);
                }
                self.keep_undo(active, false);
                self.lists[active].remove_selected();
            }
            Some(10) => ui.open_popup(id("rate-menu"), ui.input.mouse),
            Some(11) => self.edit_tags(self.lists[active].selected_tracks()),
            Some(2) => {
                self.keep_undo(active, false);
                self.lists[active].crop_selected();
            }
            Some(4) => self.lists[active].select_all(),
            Some(5) => {
                let t = self.lists[active].selected_tracks();
                let i = self.new_playlist("New playlist");
                self.lists[i].set_items(t);
            }
            Some(7) => self.open_browser(BrowseMode::AddFiles),
            Some(8) => self.open_browser(BrowseMode::AddFolder),
            _ => {}
        }
    }

    /// Opens the tag editor for the files among `tracks` whose tags can be
    /// written (not cue-sheet tracks, only FLAC and MP3).
    fn edit_tags(&mut self, tracks: Vec<Arc<Track>>) {
        let mut seen = HashSet::new();
        let total = tracks.len();
        let ok: Vec<Arc<Track>> = tracks
            .into_iter()
            .filter(|t| t.cue.is_none() && t.subsong == 0 && seen.insert(t.path.clone()) && crate::tagwrite::can_edit(&t.path))
            .collect();
        if ok.is_empty() {
            self.message = Some("Tags can only be edited in FLAC and MP3 files (not in cue-sheet tracks)".into());
            return;
        }
        if ok.len() < total {
            self.message = Some(format!("Editing {} of the {} selected tracks: the others are cue-sheet tracks or not FLAC/MP3", ok.len(), total));
        }
        self.dialog = Some(Dialog::Tags(TagEdit::new(ok)));
    }

    /// Writes the edits on a background thread; results come back to
    /// `poll_tag_jobs`.
    fn start_tag_job(&mut self, files: Vec<PathBuf>, edits: Vec<(String, Vec<String>)>) {
        if edits.is_empty() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.tag_job = Some((rx, files.len(), Vec::new()));
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            for f in files {
                let r = crate::tagwrite::write_tags(&f, &edits);
                let t = if r.is_ok() { Track::from_file(&f) } else { None };
                if tx.send((f, r, t)).is_err() {
                    return;
                }
                waker.wake();
            }
        });
    }

    fn poll_tag_jobs(&mut self) {
        let Some((rx, total, done)) = self.tag_job.as_mut() else { return };
        while let Ok((path, res, t)) = rx.try_recv() {
            done.push((path, res, t));
        }
        if done.len() < *total {
            self.message = Some(format!("Writing tags {} / {}", done.len(), total));
            return;
        }
        let (_, _, done) = self.tag_job.take().unwrap();
        let mut failed = Vec::new();
        let mut fresh: HashMap<PathBuf, Arc<Track>> = HashMap::new();
        for (path, res, t) in done {
            match (res, t) {
                (Ok(()), Some(t)) => {
                    fresh.insert(path, Arc::new(t));
                }
                (Ok(()), None) => {}
                (Err(e), _) => failed.push(format!("{}: {e}", path.display())),
            }
        }
        // the library and every playlist get the re-read tracks
        for t in self.library.tracks.iter_mut() {
            if t.subsong == 0 && let Some(n) = fresh.get(&t.path) {
                *t = n.clone();
                self.library.by_key.insert(n.key(), n.clone());
            }
        }
        for p in self.lists.iter_mut() {
            let mut changed = false;
            for t in p.items.iter_mut() {
                if t.subsong == 0 && let Some(n) = fresh.get(&t.path) {
                    *t = n.clone();
                    changed = true;
                }
            }
            if changed {
                p.generation += 1;
            }
        }
        if let Some((_, _, t)) = self.playing.as_mut() && let Some(n) = fresh.get(&t.path) && t.subsong == 0 {
            *t = n.clone();
        }
        self.library_changed();
        self.message = Some(match failed.len() {
            0 => format!("Tags written to {} file{}", fresh.len(), if fresh.len() == 1 { "" } else { "s" }),
            n => format!("Tags could not be written to {n} file(s): {}", failed[0]),
        });
        for f in failed.iter().skip(1) {
            eprintln!("foolin2000: {f}");
        }
    }

    fn rate_menu(&mut self, ui: &mut Ui) {
        let items = [
            MenuItem::Item("★★★★★"),
            MenuItem::Item("★★★★☆"),
            MenuItem::Item("★★★☆☆"),
            MenuItem::Item("★★☆☆☆"),
            MenuItem::Item("★☆☆☆☆"),
            MenuItem::Separator,
            MenuItem::Item("No rating"),
        ];
        if let Some(i) = ui.popup_menu(id("rate-menu"), &items) {
            let r = if i == 6 { 0 } else { 5 - i as u8 };
            for t in self.lists[self.active].selected_tracks() {
                self.stats.rate(&t, r);
            }
        }
    }

    fn playlist_key(&mut self, k: ugui::KeyEvent) {
        let active = self.active;
        let p = &mut self.lists[active];
        let n = p.items.len();
        if n == 0 {
            return;
        }
        let page = p.view.rows_visible().saturating_sub(1).max(1);
        let target = match k.key {
            Key::Up => Some(p.focus.saturating_sub(1)),
            Key::Down => Some((p.focus + 1).min(n - 1)),
            Key::PageUp => Some(p.focus.saturating_sub(page)),
            Key::PageDown => Some((p.focus + page).min(n - 1)),
            Key::Home => Some(0),
            Key::End => Some(n - 1),
            _ => None,
        };
        if let Some(t) = target {
            p.focus = t;
            if k.mods.shift {
                let (a, b) = (p.anchor.min(t), p.anchor.max(t));
                for (i, s) in p.sel.iter_mut().enumerate() {
                    *s = i >= a && i <= b;
                }
            } else if !k.mods.ctrl {
                p.sel.iter_mut().for_each(|s| *s = false);
                p.sel[t] = true;
                p.anchor = t;
            }
            p.layout();
            p.view.scroll_to(p.item_row[t]);
            return;
        }
        match (k.key, k.mods.ctrl) {
            (Key::Enter, _) => {
                let f = p.focus.min(n - 1);
                self.play_index(active, f);
            }
            (Key::Delete, _) if p.query.is_none() => {
                self.keep_undo(active, false);
                self.lists[active].remove_selected();
            }
            (Key::Char('a'), true) => p.select_all(),
            (Key::Char(' '), true) => {
                let f = p.focus;
                p.sel[f] = !p.sel[f];
            }
            _ => {}
        }
    }

    fn status_bar(&mut self, ui: &mut Ui, r: Rect) {
        let th = ui.theme;
        ui.panel(r, th.panel);
        ui.canvas.fill(Rect::new(r.x, r.y, r.w, 1.0), th.border);
        let left = if let Some(m) = &self.message {
            m.clone()
        } else if let Some(t) = &self.status.track {
            let mut parts = vec![t.codec.clone()];
            if let Some(k) = self.status.kbps.filter(|&k| k > 0) {
                parts.push(format!("{k} kbps"));
            } else if t.bitrate > 0 {
                parts.push(format!("{} kbps", (t.bitrate + 500) / 1000));
            }
            if t.sample_rate > 0 {
                parts.push(format!("{} Hz", t.sample_rate));
            }
            if t.bits > 0 {
                parts.push(format!("{} bit", t.bits));
            }
            parts.push(match t.channels {
                1 => "mono".into(),
                2 => "stereo".into(),
                n => format!("{n} ch"),
            });
            let state = match self.status.state {
                State::Paused => "Paused",
                _ => "Playing",
            };
            format!("{state}  ·  {}  ·  {}", self.title_fmt.eval(t), parts.join(" | "))
        } else {
            "Stopped".into()
        };
        let p = &self.lists[self.active];
        let mut right = match format_duration(p.duration()) {
            d if d.is_empty() => format!("{} tracks", p.items.len()),
            d => format!("{} tracks  ·  {d}", p.items.len()),
        };
        if let Some((d, t)) = self.scan_progress {
            right = if t == 0 {
                format!("Scanning music folders…   {right}")
            } else {
                // time left at the recent speed
                let eta = match (self.scan_marks.front(), self.scan_marks.back()) {
                    (Some(a), Some(b)) if b.1 > a.1 && (b.0 - a.0).as_secs_f64() >= 5.0 => {
                        let rate = (b.1 - a.1) as f64 / (b.0 - a.0).as_secs_f64();
                        let s = (t.saturating_sub(d) as f64 / rate) as u64;
                        let left = if s >= 3600 { format!("{}:{:02} h", s / 3600, s / 60 % 60) } else if s >= 60 { format!("{} min", s.div_ceil(60)) } else { "under a minute".to_string() };
                        format!(", {left} left ({rate:.0} files/s)")
                    }
                    _ => String::new(),
                };
                format!("Scanning library {d} / {t}{eta}   {right}")
            };
        }
        let rw = ui.measure(&right) + 16.0;
        let (rr, lr) = r.split_right(rw);
        ui.label(lr.shrink_xy(8.0, 0.0), &left, if self.message.is_some() { th.playing } else { th.text_dim }, Align::Left);
        ui.label(rr.shrink_xy(8.0, 0.0), &right, th.text_dim, Align::Right);
        if self.message.is_some() && ui.pressed(lr, 1).is_some() {
            self.message = None;
        }
    }

    fn menus(&mut self, ui: &mut Ui) {
        let mb = id("menubar");
        let file = ui.popup_menu(
            mb.with(0usize),
            &[
                MenuItem::Item("Add files…"),
                MenuItem::Item("Add folder…"),
                MenuItem::Separator,
                MenuItem::Item("New playlist"),
                MenuItem::Item("New auto playlist…"),
                MenuItem::Item("Load M3U playlist…"),
                MenuItem::Item("Save playlist as M3U…"),
                MenuItem::Separator,
                MenuItem::Item("Quit"),
            ],
        );
        match file {
            Some(0) => self.open_browser(BrowseMode::AddFiles),
            Some(1) => self.open_browser(BrowseMode::AddFolder),
            Some(3) => {
                self.new_playlist("New playlist");
            }
            Some(4) => self.dialog = Some(Dialog::NewAuto(String::new())),
            Some(5) => self.open_browser(BrowseMode::LoadPlaylist),
            Some(6) => self.open_browser(BrowseMode::SavePlaylist),
            Some(8) => {
                self.shutdown();
                ui.quit();
            }
            _ => {}
        }
        let has_sel = self.lists[self.active].sel.iter().any(|s| *s);
        let edit = ui.popup_menu(
            mb.with(1usize),
            &[
                MenuItem::Item("Select all"),
                if has_sel { MenuItem::Item("Remove") } else { MenuItem::Disabled("Remove") },
                if has_sel { MenuItem::Item("Crop") } else { MenuItem::Disabled("Crop") },
                MenuItem::Separator,
                if self.lists[self.active].items.is_empty() { MenuItem::Disabled("Clear playlist (removes all its tracks)") } else { MenuItem::Item("Clear playlist (removes all its tracks)") },
                MenuItem::Item("Sort by artist"),
                MenuItem::Item("Sort by album"),
                MenuItem::Item("Sort by track number"),
                MenuItem::Item("Sort by title"),
                MenuItem::Item("Sort by file path"),
                MenuItem::Item("Randomize"),
                MenuItem::Separator,
                if self.undo.is_some() { MenuItem::Item("Undo        Ctrl+Z") } else { MenuItem::Disabled("Undo        Ctrl+Z") },
            ],
        );
        let auto = self.lists[self.active].query.is_some();
        if matches!(edit, Some(1) | Some(2) | Some(4)) && !auto {
            self.keep_undo(self.active, false);
        }
        if edit == Some(12) {
            self.undo();
        }
        let sorting = matches!(edit, Some(5..=10));
        if sorting {
            self.keep_undo_sort(self.active);
        }
        let p = &mut self.lists[self.active];
        match edit {
            Some(0) => p.select_all(),
            Some(1) if !auto => p.remove_selected(),
            Some(2) if !auto => p.crop_selected(),
            Some(4) if !auto => p.set_items(Vec::new()),
            Some(5) => p.sort_by(|t| format!("{}\u{1}{}\u{1}{}", t.artist().unwrap_or_default(), t.year().unwrap_or(""), t.tag("ALBUM").unwrap_or(""))),
            Some(6) => p.sort_by(|t| format!("{}\u{1}{:03}{:04}", t.tag("ALBUM").unwrap_or(""), t.disc_number().unwrap_or(0), t.track_number().unwrap_or(0))),
            Some(7) => p.sort_by(|t| format!("{:03}{:04}", t.disc_number().unwrap_or(0), t.track_number().unwrap_or(0))),
            Some(8) => p.sort_by(|t| t.title()),
            Some(9) => p.sort_by(|t| t.path.to_string_lossy().into_owned()),
            Some(10) => {
                let n = p.items.len();
                for i in (1..n).rev() {
                    self.rng ^= self.rng << 13;
                    self.rng ^= self.rng >> 7;
                    self.rng ^= self.rng << 17;
                    let j = (self.rng % (i as u64 + 1)) as usize;
                    let p = &mut self.lists[self.active];
                    p.items.swap(i, j);
                    p.generation += 1;
                }
                let p = &mut self.lists[self.active];
                p.sel = vec![false; p.items.len()];
            }
            _ => {}
        }
        if sorting {
            self.sorted(self.active);
        }
        let mut items = vec![
            MenuItem::Item("Play / pause"),
            MenuItem::Item("Stop"),
            MenuItem::Item("Previous"),
            MenuItem::Item("Next"),
            MenuItem::Check("Stop after current", self.stop_after_current),
            MenuItem::Separator,
        ];
        for o in Order::ALL {
            items.push(MenuItem::Check(o.name(), self.order == o));
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::Check("ReplayGain off", self.rg == ReplayGain::Off));
        items.push(MenuItem::Check("ReplayGain: track", self.rg == ReplayGain::Track));
        items.push(MenuItem::Check("ReplayGain: album", self.rg == ReplayGain::Album));
        let pb = ui.popup_menu(mb.with(2usize), &items);
        match pb {
            Some(0) => self.play_pause(),
            Some(1) => self.player.send(Cmd::Stop),
            Some(2) => self.skip(false),
            Some(3) => self.skip(true),
            Some(4) => {
                self.stop_after_current = !self.stop_after_current;
                self.update_next();
            }
            Some(i @ 6..=9) => {
                self.order = Order::ALL[i - 6];
                self.update_next();
            }
            Some(i @ 11..=13) => {
                self.rg = [ReplayGain::Off, ReplayGain::Track, ReplayGain::Album][i - 11];
                self.player.send(Cmd::ReplayGain(self.rg, self.settings.f32("replaygain_preamp", 0.0)));
            }
            _ => {}
        }
        let lib = ui.popup_menu(mb.with(3usize), &[MenuItem::Item("Music folders…"), MenuItem::Item("Rescan now")]);
        match lib {
            Some(0) => self.dialog = Some(Dialog::Folders { sel: None }),
            Some(1) => self.start_scan(),
            _ => {}
        }
        if ui.popup_menu(mb.with(4usize), &[MenuItem::Item("About foolin2000")]) == Some(0) {
            self.about_box.pos = None;
            self.dialog = Some(Dialog::About);
        }
        let order = ui.popup_menu(
            id("order-menu"),
            &Order::ALL.iter().map(|o| MenuItem::Check(o.name(), self.order == *o)).collect::<Vec<_>>(),
        );
        if let Some(i) = order {
            self.order = Order::ALL[i];
            self.update_next();
        }
    }

    fn shortcuts(&mut self, ui: &mut Ui) {
        // multimedia keys work whatever has the keyboard
        for k in ui.input.keys.clone() {
            match k.key {
                Key::MediaPlay => self.play_pause(),
                Key::MediaPause => self.player.send(Cmd::Pause(true)),
                Key::MediaStop => self.player.send(Cmd::Stop),
                Key::MediaPrev => self.skip(false),
                Key::MediaNext => self.skip(true),
                _ => {}
            }
        }
        // Ctrl+J works wherever the keyboard focus is, a text field included,
        // and hands the focus to the playlist so the arrow keys move there
        if ui.input.keys.iter().any(|k| k.key == Key::Char('j') && k.mods.ctrl && !k.mods.alt)
            && self.show_playing()
        {
            ui.set_focus(Some(id("playlist")));
        }
        // Ctrl+Q quits wherever the keyboard focus is
        if ui.input.keys.iter().any(|k| k.key == Key::Char('q') && k.mods.ctrl && !k.mods.alt) {
            self.shutdown();
            ui.quit();
            return;
        }
        for k in ui.shortcut_keys().to_vec() {
            match (k.key, k.mods.ctrl, k.mods.alt) {
                (Key::Char(' '), false, false) => self.play_pause(),
                (Key::Char('f'), true, _) => ui.set_focus(Some(id("lib-search"))),
                (Key::Char('z'), true, false) => self.undo(),
                (Key::Char(c @ '0'..='5'), true, false) => {
                    let r = c as u8 - b'0';
                    // with nothing selected, rate the playing track
                    let mut tracks = self.lists[self.active].selected_tracks();
                    if tracks.is_empty()
                        && let Some((_, _, t)) = &self.playing
                    {
                        tracks.push(t.clone());
                    }
                    for t in tracks {
                        self.stats.rate(&t, r);
                    }
                }
                (Key::Char('n'), true, _) => {
                    self.new_playlist("New playlist");
                }
                (Key::Char('o'), true, _) => self.open_browser(BrowseMode::AddFiles),
                (Key::Char('w'), true, _) => self.close_playlist(self.active),
                (Key::Char('s'), true, _) => self.player.send(Cmd::Stop),
                (Key::Right, true, _) => self.skip(true),
                (Key::Left, true, _) => self.skip(false),
                (Key::Right, false, true) => self.player.send(Cmd::Seek(self.status.position + 10.0)),
                (Key::Left, false, true) => self.player.send(Cmd::Seek((self.status.position - 10.0).max(0.0))),
                (Key::PageDown, true, _) => self.active = (self.active + 1) % self.lists.len(),
                (Key::PageUp, true, _) => self.active = (self.active + self.lists.len() - 1) % self.lists.len(),
                _ => {}
            }
        }
    }

    fn dialogs(&mut self, ui: &mut Ui) {
        let Some(mut d) = self.dialog.take() else { return };
        let th = ui.theme;
        let (sw, sh) = ui.size();
        let keep = match &mut d {
            Dialog::About => {
                let r = self.about_box.place(sw, sh);
                ui.begin_modal(r);
                dialog_frame(ui, r, "About foolin2000");
                let lines = [
                    "foolin2000 0.1 — a playlist-centric music player",
                    "with a media library, written in Rust.",
                    "",
                    "Licensed under the GNU GPL version 3 only.",
                    "Audio decoding derived from Symphonia (MPL-2.0).",
                ];
                for (i, l) in lines.iter().enumerate() {
                    ui.label(Rect::new(r.x + 16.0, r.y + 40.0 + i as f32 * 20.0, r.w - 32.0, 20.0), l, th.text, Align::Left);
                }
                let ok = ui.button(id("about-ok"), Rect::new(r.right() - 90.0, r.bottom() - 36.0, 76.0, 26.0), "OK");
                self.about_box.grip(ui, r);
                let esc = ui.input.keys.iter().any(|k| matches!(k.key, Key::Escape | Key::Enter));
                ui.end_modal();
                !(ok || esc)
            }
            Dialog::Tags(te) => {
                let k = th.font_px / 13.0;
                let rowh = (30.0 * k).round();
                let lw = (110.0 * k).round();
                let w = (640.0 * k).round();
                let h = 44.0 * k + rowh * TAG_FIELDS.len() as f32 + 56.0 * k;
                let r = center(sw, sh, w, h);
                ui.begin_modal(r);
                let title = if te.tracks.len() == 1 {
                    format!("Edit tags — {}", te.tracks[0].path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                } else {
                    format!("Edit tags — {} files", te.tracks.len())
                };
                dialog_frame(ui, r, &title);
                let mut submit = false;
                for (i, (label, _)) in TAG_FIELDS.iter().enumerate() {
                    let y = r.y + 40.0 * k + i as f32 * rowh;
                    ui.label(Rect::new(r.x + 16.0 * k, y, lw, rowh - 4.0 * k), label, th.text_dim, Align::Left);
                    let (orig, v) = &mut te.fields[i];
                    let hint = if orig.is_none() { "(multiple values — type to replace all)" } else { "" };
                    let fid = Id(0x7a90_0000 + i as u64);
                    if i == 0 && !te.focused {
                        te.focused = true;
                        ui.set_focus(Some(fid));
                    }
                    ui.text_input(fid, Rect::new(r.x + 16.0 * k + lw, y, r.w - 32.0 * k - lw, rowh - 4.0 * k), v, hint, &mut submit);
                }
                let bw = (84.0 * k).round();
                let bh = (28.0 * k).round();
                let by = r.bottom() - 40.0 * k;
                ui.label(Rect::new(r.x + 16.0 * k, by, r.w - 2.0 * bw - 48.0 * k, bh), "Separate several values with \"; \"", th.text_dim, Align::Left);
                let ok = ui.button(id("tags-ok"), Rect::new(r.right() - 2.0 * bw - 24.0 * k, by, bw, bh), "Save");
                let cancel = ui.button(id("tags-cancel"), Rect::new(r.right() - bw - 16.0 * k, by, bw, bh), "Cancel");
                ui.end_modal();
                let esc = ui.input.keys.iter().any(|k| k.key == Key::Escape);
                if ok || submit {
                    let files = te.tracks.iter().map(|t| t.path.clone()).collect();
                    let edits = te.edits();
                    ui.set_focus(None);
                    self.start_tag_job(files, edits);
                    false
                } else if cancel || esc {
                    ui.set_focus(None);
                    false
                } else {
                    true
                }
            }
            Dialog::Rename(i, name) => {
                let r = center(sw, sh, 380.0, 130.0);
                ui.begin_modal(r);
                dialog_frame(ui, r, "Rename playlist");
                let mut submit = false;
                let fid = id("rename");
                ui.set_focus(Some(fid));
                ui.text_input(fid, Rect::new(r.x + 16.0, r.y + 44.0, r.w - 32.0, 26.0), name, "", &mut submit);
                let ok = ui.button(id("rename-ok"), Rect::new(r.right() - 176.0, r.bottom() - 38.0, 76.0, 26.0), "OK");
                let cancel = ui.button(id("rename-cancel"), Rect::new(r.right() - 92.0, r.bottom() - 38.0, 76.0, 26.0), "Cancel");
                ui.end_modal();
                let esc = ui.input.keys.iter().any(|k| k.key == Key::Escape);
                if (ok || submit) && !name.trim().is_empty() {
                    if let Some(p) = self.lists.get_mut(*i) {
                        p.name = name.trim().to_string();
                    }
                    ui.set_focus(None);
                    false
                } else if cancel || esc {
                    ui.set_focus(None);
                    false
                } else {
                    true
                }
            }
            Dialog::NewAuto(q) => {
                let r = center(sw, sh, 460.0, 160.0);
                ui.begin_modal(r);
                dialog_frame(ui, r, "New auto playlist");
                ui.label(Rect::new(r.x + 16.0, r.y + 36.0, r.w - 32.0, 20.0), "Tracks matching this search (e.g. genre:jazz date=1959):", th.text_dim, Align::Left);
                let mut submit = false;
                let fid = id("auto-q");
                ui.set_focus(Some(fid));
                ui.text_input(fid, Rect::new(r.x + 16.0, r.y + 62.0, r.w - 32.0, 26.0), q, "", &mut submit);
                let ok = ui.button(id("auto-ok"), Rect::new(r.right() - 176.0, r.bottom() - 38.0, 76.0, 26.0), "Create");
                let cancel = ui.button(id("auto-cancel"), Rect::new(r.right() - 92.0, r.bottom() - 38.0, 76.0, 26.0), "Cancel");
                ui.end_modal();
                let esc = ui.input.keys.iter().any(|k| k.key == Key::Escape);
                if (ok || submit) && !q.trim().is_empty() {
                    let i = self.new_playlist(q.trim());
                    self.lists[i].query = Some(q.trim().to_string());
                    self.refresh_autoplaylists();
                    ui.set_focus(None);
                    false
                } else if cancel || esc {
                    ui.set_focus(None);
                    false
                } else {
                    true
                }
            }
            Dialog::Folders { sel } => {
                let r = center(sw, sh, 520.0, 320.0);
                ui.begin_modal(r);
                dialog_frame(ui, r, "Music folders");
                ui.label(Rect::new(r.x + 16.0, r.y + 34.0, r.w - 32.0, 20.0), "The library contains the music found in these folders:", th.text_dim, Align::Left);
                let list_r = Rect::new(r.x + 16.0, r.y + 60.0, r.w - 32.0, r.h - 120.0);
                ui.canvas.fill(list_r, th.input_bg);
                ui.canvas.stroke(list_r, th.border);
                let folders = self.folders();
                for (i, f) in folders.iter().enumerate() {
                    let rr = Rect::new(list_r.x + 1.0, list_r.y + 1.0 + i as f32 * th.row_h, list_r.w - 2.0, th.row_h);
                    if *sel == Some(i) {
                        ui.canvas.fill(rr, th.selection);
                    }
                    if ui.pressed(rr, 1).is_some() {
                        *sel = Some(i);
                    }
                    ui.label(rr.shrink_xy(6.0, 0.0), f, th.text, Align::Left);
                }
                let by = r.bottom() - 40.0;
                let add = ui.button(id("fold-add"), Rect::new(r.x + 16.0, by, 90.0, 26.0), "Add…");
                let rm = ui.button(id("fold-rm"), Rect::new(r.x + 112.0, by, 90.0, 26.0), "Remove");
                let close = ui.button(id("fold-close"), Rect::new(r.right() - 106.0, by, 90.0, 26.0), "Close");
                ui.end_modal();
                if rm {
                    if let Some(i) = sel.take() {
                        let mut f = folders.clone();
                        if i < f.len() {
                            f.remove(i);
                            self.allow_shrink = true; // the library may shrink now
                            self.settings.set_list("music_folder", &f);
                            self.settings.save();
                            self.start_scan();
                        }
                    }
                }
                if add {
                    self.open_browser(BrowseMode::MusicFolder);
                    return;
                }
                !(close || ui.input.keys.iter().any(|k| k.key == Key::Escape))
            }
            Dialog::Browse(b) => self.browser_dialog(ui, b),
        };
        if keep && self.dialog.is_none() {
            self.dialog = Some(d);
        }
    }

    fn browser_dialog(&mut self, ui: &mut Ui, b: &mut Browser) -> bool {
        let th = ui.theme;
        let (sw, sh) = ui.size();
        // the size is the user's: drag the bottom right corner
        let r = self.browser_box.place(sw, sh);
        ui.begin_modal(r);
        let title = match b.mode {
            BrowseMode::AddFiles => "Add files",
            BrowseMode::AddFolder => "Add folder",
            BrowseMode::LoadPlaylist => "Load M3U playlist",
            BrowseMode::SavePlaylist => "Save playlist as M3U",
            BrowseMode::MusicFolder => "Choose a music folder",
            BrowseMode::Cover => "Choose a cover image (JPEG or PNG)",
        };
        dialog_frame(ui, r, title);
        // path line
        let pr = Rect::new(r.x + 16.0, r.y + 36.0, r.w - 32.0 - 60.0, 26.0);
        let up = ui.button(id("br-up"), Rect::new(pr.right() + 8.0, pr.y, 52.0, 26.0), "Up");
        let mut go = false;
        let pid = id("br-path");
        if !ui.has_focus(pid) {
            b.path_text = b.dir.to_string_lossy().into_owned();
        }
        ui.text_input(pid, pr, &mut b.path_text, "", &mut go);
        if go {
            let p = PathBuf::from(b.path_text.trim());
            if p.is_dir() {
                b.dir = p;
                browser_load(b);
                ui.set_focus(None);
            }
        }
        if up {
            if let Some(par) = b.dir.parent() {
                b.dir = par.to_path_buf();
                browser_load(b);
            }
        }
        let bottom_h = if b.mode == BrowseMode::SavePlaylist { 84.0 } else { 50.0 };
        let list_r = Rect::new(r.x + 16.0, r.y + 70.0, r.w - 32.0, r.h - 70.0 - bottom_h);
        let entries = &b.entries;
        let sel = &b.sel;
        let mut cols = [Column::new("Name", list_r.w, Align::Left)];
        let bid = id("browser");
        let ev = ui.table(
            bid,
            list_r,
            &mut cols,
            false,
            entries.len(),
            &mut b.view,
            &|i| RowStyle { selected: sel[i], bold: entries[i].1, ..Default::default() },
            &mut |i, _, out| {
                out.push_str(&entries[i].0.to_string_lossy());
                if entries[i].1 {
                    out.push('/');
                }
            },
        );
        let mut enter: Option<usize> = None;
        let mut accept = false;
        for e in ev {
            match e {
                TableEvent::Press { row: Some(i), press } if press.button == 1 => {
                    if press.count == 2 {
                        enter = Some(i);
                    } else {
                        ugui::Ui::apply_selection(&mut b.sel, &mut b.anchor, i, press.mods, false);
                        if b.mode == BrowseMode::SavePlaylist && !b.entries[i].1 {
                            b.name = b.entries[i].0.to_string_lossy().into_owned();
                        }
                    }
                }
                TableEvent::Key(k) if k.key == Key::Enter => {
                    if let Some(i) = b.sel.iter().position(|s| *s) {
                        enter = Some(i);
                    }
                }
                TableEvent::Key(k) if k.key == Key::Backspace => {
                    if let Some(par) = b.dir.parent() {
                        b.dir = par.to_path_buf();
                        browser_load(b);
                    }
                }
                TableEvent::Key(k) if matches!(k.key, Key::Up | Key::Down) => {
                    let cur = b.sel.iter().position(|s| *s).unwrap_or(0);
                    let n = if k.key == Key::Up { cur.saturating_sub(1) } else { (cur + 1).min(b.entries.len().saturating_sub(1)) };
                    ugui::Ui::apply_selection(&mut b.sel, &mut b.anchor, n, Default::default(), false);
                    b.view.scroll_to(n);
                }
                _ => {}
            }
        }
        if let Some(i) = enter {
            if b.entries[i].1 {
                b.dir = b.dir.join(&b.entries[i].0);
                browser_load(b);
            } else {
                accept = true;
            }
        }
        let by = r.bottom() - 40.0;
        if b.mode == BrowseMode::SavePlaylist {
            let mut s = false;
            ui.label(Rect::new(r.x + 16.0, by - 34.0, 80.0, 26.0), "File name:", th.text, Align::Left);
            ui.text_input(id("br-name"), Rect::new(r.x + 96.0, by - 34.0, r.w - 112.0, 26.0), &mut b.name, "", &mut s);
            accept |= s;
        }
        let ok_label = match b.mode {
            BrowseMode::AddFiles | BrowseMode::AddFolder => "Add",
            BrowseMode::LoadPlaylist => "Load",
            BrowseMode::SavePlaylist => "Save",
            BrowseMode::MusicFolder => "Choose",
            BrowseMode::Cover => "Use",
        };
        let hint = match b.mode {
            BrowseMode::AddFolder | BrowseMode::MusicFolder => "Selects the folder shown above, or the selected folder.",
            _ => "Ctrl or Shift selects several.",
        };
        ui.label(Rect::new(r.x + 16.0, by, r.w - 220.0, 26.0), hint, th.text_dim, Align::Left);
        accept |= ui.button(id("br-ok"), Rect::new(r.right() - 192.0, by, 84.0, 26.0), ok_label);
        let cancel = ui.button(id("br-cancel"), Rect::new(r.right() - 100.0, by, 84.0, 26.0), "Cancel");
        self.browser_box.grip(ui, r);
        ui.end_modal();
        if cancel || (ui.input.keys.iter().any(|k| k.key == Key::Escape) && !ui.has_focus(pid)) {
            return b.mode == BrowseMode::MusicFolder && {
                self.dialog = Some(Dialog::Folders { sel: None });
                false
            };
        }
        if !accept {
            return true;
        }
        if b.mode != BrowseMode::Cover {
            self.settings.set("last_dir", b.dir.to_string_lossy());
        }
        let chosen: Vec<PathBuf> = b.sel.iter().enumerate().filter(|(_, s)| **s).map(|(i, _)| b.dir.join(&b.entries[i].0)).collect();
        match b.mode {
            BrowseMode::AddFiles => {
                let t = self.tracks_from_paths(&chosen);
                self.add_to_active(t);
            }
            BrowseMode::AddFolder => {
                let dirs: Vec<PathBuf> = chosen.iter().filter(|p| p.is_dir()).cloned().collect();
                let t = self.tracks_from_paths(if dirs.is_empty() { std::slice::from_ref(&b.dir) } else { &dirs });
                self.add_to_active(t);
            }
            BrowseMode::LoadPlaylist => {
                for p in chosen.iter().filter(|p| p.is_file()) {
                    let t = playlist::load_m3u(p, &self.library);
                    let name = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    let i = self.new_playlist(&name);
                    self.lists[i].set_items(t);
                }
            }
            BrowseMode::SavePlaylist => {
                let name = if b.name.ends_with(".m3u") || b.name.ends_with(".m3u8") { b.name.clone() } else { format!("{}.m3u8", b.name) };
                let path = b.dir.join(name);
                if let Err(e) = playlist::save_m3u(&path, &self.lists[self.active].items) {
                    self.message = Some(format!("Cannot save {}: {e}", path.display()));
                }
            }
            BrowseMode::Cover => {
                let img = chosen.iter().find(|p| p.is_file() && crate::art::is_image(p)).cloned();
                if let (Some(img), Some(dir)) = (img, self.art_target.clone())
                    && let Err(e) = self.art.choose(&dir, Some(img))
                {
                    self.message = Some(format!("Cannot save the cover choice: {e}"));
                }
            }
            BrowseMode::MusicFolder => {
                let dir = chosen.iter().find(|p| p.is_dir()).cloned().unwrap_or_else(|| b.dir.clone());
                let mut f = self.folders();
                let s = dir.to_string_lossy().into_owned();
                if !f.contains(&s) {
                    f.push(s);
                    self.settings.set_list("music_folder", &f);
                    self.settings.save();
                    self.start_scan();
                }
                self.dialog = Some(Dialog::Folders { sel: None });
            }
        }
        false
    }
}

/// The album group a playlist display row belongs to.
fn group_of_row(p: &Playlist, r: usize) -> Option<usize> {
    match *p.disp.get(r)? {
        Disp::Header(g) | Disp::Pad(g) => Some(g),
        Disp::Item(_) => p.disp[..=r].iter().rev().find_map(|d| if let Disp::Header(g) = d { Some(*g) } else { None }),
    }
}

fn browser_load(b: &mut Browser) {
    let mut v: Vec<(std::ffi::OsString, bool)> = std::fs::read_dir(&b.dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| {
                    let is_dir = e.path().is_dir();
                    (e.file_name(), is_dir)
                })
                .filter(|(n, d)| {
                    *d || match b.mode {
                        BrowseMode::AddFiles => library::is_audio(Path::new(n)) || is_m3u(Path::new(n)),
                        BrowseMode::LoadPlaylist | BrowseMode::SavePlaylist => is_m3u(Path::new(n)),
                        BrowseMode::Cover => crate::art::is_image(Path::new(n)),
                        _ => false,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| playlist::natural_cmp(&fold(&a.0.to_string_lossy()), &fold(&b.0.to_string_lossy()))));
    b.sel = vec![false; v.len()];
    b.entries = v;
    b.view.scroll = 0.0;
    b.anchor = 0;
}

fn is_m3u(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("m3u") || e.eq_ignore_ascii_case("m3u8"))
}

/// A dialog the user can resize by its bottom right corner. It opens
/// centred; while the corner is dragged the top left corner stays put.
struct DialogBox {
    size: (f32, f32),
    min: (f32, f32),
    /// top left corner, once the user has resized the dialog
    pos: Option<(f32, f32)>,
    /// mouse and size when the drag began
    drag: Option<((f32, f32), (f32, f32))>,
}

impl DialogBox {
    fn new(size: (f32, f32), min: (f32, f32)) -> DialogBox {
        DialogBox { size, min, pos: None, drag: None }
    }

    fn place(&self, sw: f32, sh: f32) -> Rect {
        let w = self.size.0.clamp(self.min.0, (sw - 20.0).max(self.min.0));
        let h = self.size.1.clamp(self.min.1, (sh - 20.0).max(self.min.1));
        match self.pos {
            Some((x, y)) => Rect::new(x.min(sw - w).max(0.0), y.min(sh - h).max(0.0), w, h),
            None => center(sw, sh, w, h),
        }
    }

    /// Draws the grip in the bottom right corner of `r` and follows a drag.
    fn grip(&mut self, ui: &mut Ui, r: Rect) {
        let th = ui.theme;
        let grip = Rect::new(r.right() - 14.0, r.bottom() - 14.0, 14.0, 14.0);
        for i in 0..3 {
            let d = 4.0 * i as f32;
            ui.canvas.fill(Rect::new(grip.right() - 4.0 - d, grip.bottom() - 4.0, 2.0, 2.0), th.text_dim);
            ui.canvas.fill(Rect::new(grip.right() - 4.0, grip.bottom() - 4.0 - d, 2.0, 2.0), th.text_dim);
        }
        ui.canvas.fill(Rect::new(grip.right() - 8.0, grip.bottom() - 8.0, 2.0, 2.0), th.text_dim);
        if ui.mouse_over(grip) || self.drag.is_some() {
            ui.set_cursor(ugui::CursorShape::ResizeCorner);
        }
        if ui.pressed(grip, 1).is_some() {
            self.drag = Some((ui.input.mouse, (r.w, r.h)));
            self.pos = Some((r.x, r.y));
        }
        if let Some(((mx, my), (w0, h0))) = self.drag {
            if ui.input.down[0] {
                self.size = (w0 + ui.input.mouse.0 - mx, h0 + ui.input.mouse.1 - my);
            } else {
                self.drag = None;
                self.size = (r.w, r.h);
            }
        }
    }
}

fn center(sw: f32, sh: f32, w: f32, h: f32) -> Rect {
    Rect::new(((sw - w) / 2.0).round().max(0.0), ((sh - h) / 2.0).round().max(0.0), w, h)
}

fn dialog_frame(ui: &mut Ui, r: Rect, title: &str) {
    let th = ui.theme;
    ui.canvas.fill(Rect::new(r.x + 4.0, r.y + 4.0, r.w, r.h), ugui::Color::rgba(0, 0, 0, 0x60));
    ui.canvas.fill(r, th.panel);
    ui.canvas.stroke(r, th.border);
    ui.label_bold(Rect::new(r.x + 16.0, r.y + 6.0, r.w - 32.0, 24.0), title, th.text, Align::Left);
}

fn fmt_time(s: f64) -> String {
    let s = if s.is_finite() && s > 0.0 { s as u64 } else { 0 };
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

impl App for FoolinApp {
    fn frame(&mut self, ui: &mut Ui) {
        self.poll_scan();
        self.poll_tree();
        self.poll_player();
        self.poll_tag_jobs();
        self.poll_fill();
        if self.scan_waiting && self.scan_wait_checked.elapsed() >= Duration::from_secs(5) {
            self.scan_wait_checked = std::time::Instant::now();
            if self.missing_folders().is_empty() {
                self.message = None;
                self.start_scan();
                if self.playing.is_none() {
                    self.resume_wait = false;
                    self.resume();
                }
            }
        }
        if self.resume_saved.elapsed().as_secs() >= 10 {
            // survive crashes and kills too
            self.resume_saved = std::time::Instant::now();
            self.save_resume();
            self.settings.save();
        }
        // while a dialog's corner is dragged, the window behind it stays as
        // it was: putting it back costs far less than drawing it again
        let resizing = self.browser_box.drag.is_some() || self.about_box.drag.is_some();
        if !resizing {
            self.frozen = None;
        }
        if let Some(f) = &self.frozen
            && ui.canvas.restore(f)
        {
            self.dialogs(ui);
            return;
        }
        let th = ui.theme;
        let full = ui.rect();
        let (menu_r, rest) = full.split_top(th.row_h + 4.0);
        let (tool_r, rest) = rest.split_top(th.row_h + 18.0);
        let (status_r, main) = rest.split_bottom(th.row_h + 4.0);
        ui.menu_bar(id("menubar"), menu_r, &["File", "Edit", "Playback", "Library", "Help"]);
        self.toolbar(ui, tool_r);
        if self.vsplit <= 0.0 && self.vsplit_frac <= 0.0 {
            self.vsplit_frac = 0.5;
        }
        // the dividers keep their proportions when the window changes size;
        // an old pixel position becomes a proportion once it fits
        if self.vsplit_frac <= 0.0 && self.vsplit > 0.0 && self.vsplit < main.h - 120.0 {
            self.vsplit_frac = self.vsplit / main.h;
        }
        if self.vsplit_frac > 0.0 {
            self.vsplit = (self.vsplit_frac * main.h).round();
        }
        let before = self.vsplit;
        let vspace = main.h;
        let (main, vis_r) = ui.splitter_v(id("vsplit"), main, &mut self.vsplit, 120.0);
        if self.vsplit != before && vspace > 0.0 {
            self.vsplit_frac = self.vsplit / vspace;
        }
        let t_vis = std::time::Instant::now();
        if self.vis_mode == "bars" {
            self.spectrum.draw(&mut ui.canvas, vis_r, &th, &self.player.scope, th.font_px / 13.0);
        } else {
            self.spectrogram.draw(ui, vis_r);
        }
        if let Some(p) = ui.pressed(vis_r, 3) {
            ui.open_popup(id("vis-menu"), p.pos);
        }
        let items = [MenuItem::Check("Spectrogram", self.vis_mode != "bars"), MenuItem::Check("Spectrum bars", self.vis_mode == "bars")];
        if let Some(i) = ui.popup_menu(id("vis-menu"), &items) {
            self.vis_mode = if i == 0 { "spectrogram" } else { "bars" }.to_string();
        }
        let t_lib = std::time::Instant::now();
        if self.split_frac <= 0.0 && self.split > 0.0 && self.split < main.w - 160.0 {
            self.split_frac = self.split / main.w;
        }
        if self.split_frac > 0.0 {
            self.split = (self.split_frac * main.w).round();
        }
        let before = self.split;
        let (left, right) = ui.splitter(id("split"), main, &mut self.split, 160.0);
        if self.split != before && main.w > 0.0 {
            self.split_frac = self.split / main.w;
        }
        self.split_space = (main.w, vspace);
        self.library_panel(ui, left);
        let t_pl = std::time::Instant::now();
        self.playlist_panel(ui, right);
        let t_end = std::time::Instant::now();
        self.prof[0] += t_lib - t_vis;
        self.prof[1] += t_pl - t_lib;
        self.prof[2] += t_end - t_pl;
        self.prof_n += 1;
        if self.prof_n >= 100 && std::env::var_os("UGUI_TIMING").is_some() {
            let ms = |d: Duration| d.as_secs_f64() * 1000.0 / self.prof_n as f64;
            eprintln!("foolin2000: per frame: visualisation {:.1} ms, library {:.1} ms, playlist {:.1} ms", ms(self.prof[0]), ms(self.prof[1]), ms(self.prof[2]));
            self.prof = [Duration::ZERO; 3];
            self.prof_n = 0;
        }
        self.status_bar(ui, status_r);
        self.shortcuts(ui);
        self.menus(ui);
        self.rate_menu(ui);
        if resizing {
            self.frozen = Some(ui.canvas.snapshot());
        }
        self.dialogs(ui);
        let t_rest = std::time::Instant::now();
        if t_rest - t_vis > Duration::from_millis(30) && std::env::var_os("UGUI_TIMING").is_some() {
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            eprintln!(
                "foolin2000: slow frame: visualisation {:.1} ms, library {:.1} ms, playlist {:.1} ms, rest {:.1} ms",
                ms(t_lib - t_vis),
                ms(t_pl - t_lib),
                ms(t_end - t_pl),
                ms(t_rest - t_end)
            );
        }
        let title = match &self.status.track {
            Some(t) if self.status.state != State::Stopped => format!("{}  [foolin2000]", self.title_fmt.eval(t)),
            _ => "foolin2000".to_string(),
        };
        ui.set_title(&title);
    }

    fn tick(&self) -> Option<Duration> {
        if self.status.state == State::Playing && self.vis_mode != "bars" {
            // the spectrogram moves a pixel whenever one is due
            Some(self.spectrogram.next_due.unwrap_or(Duration::from_millis(16)))
        } else if self.status.state == State::Playing || self.spectrum.active() {
            // spectrum animation
            Some(Duration::from_millis(16))
        } else if self.wave.loading() {
            Some(Duration::from_millis(100))
        } else if self.scan_rx.is_some() {
            Some(Duration::from_millis(300))
        } else if self.status.state == State::Playing {
            Some(Duration::from_millis(250))
        } else {
            None
        }
    }

    fn close_requested(&mut self) -> bool {
        self.shutdown();
        true
    }
}

impl FoolinApp {
    /// Everything to do before exiting: the last listen goes to the log,
    /// settings, playlists and the library index are saved.
    fn shutdown(&mut self) {
        self.player.shutdown();
        let listens = std::mem::take(&mut self.player.status.lock().unwrap().listens);
        self.record_listens(listens);
        self.save();
        self.scan_cancel.store(true, Ordering::Relaxed);
        if self.scan_rx.is_some() && !self.library.tracks.is_empty() {
            // keep what the unfinished scan has read so far
            let _ = std::fs::create_dir_all(data_dir());
            let _ = library::save_index(&data_dir().join("library.idx"), &self.library.tracks, self.allow_shrink);
        }
    }
}
