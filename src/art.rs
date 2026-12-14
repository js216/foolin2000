// SPDX-License-Identifier: GPL-3.0-only
//! Album cover thumbnails, loaded on background threads.
//!
//! A cover is looked for as an image file next to the track (cover,
//! folder, front, ... or any picture; also in a Scans/Artwork subfolder),
//! then as a picture embedded in the track itself. A cover the user chose
//! for a folder comes first; that choice is kept in foolin2000's own data
//! folder (`covers.tsv`), never written to the music folders.

use crate::library::Track;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use ugui::Image;

enum Entry {
    Pending,
    Missing,
    Ready(Rc<Image>, u64),
}

struct Request {
    key: PathBuf,
    track: PathBuf,
    size: u32,
    chosen: Option<PathBuf>,
}

type Queue = Arc<(Mutex<Vec<Request>>, Condvar)>;

pub struct ArtCache {
    map: HashMap<PathBuf, Entry>,
    queue: Queue,
    results: Receiver<(PathBuf, Option<fimage::Rgba>)>,
    clock: u64,
    size: u32,
    /// album folder -> image the user chose for it
    chosen: HashMap<PathBuf, PathBuf>,
}

const MAX_READY: usize = 120;

impl ArtCache {
    pub fn new(waker: ugui::Waker) -> ArtCache {
        let queue: Queue = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let (tx, rx) = channel();
        for n in 0..2 {
            let q = queue.clone();
            let tx: Sender<_> = tx.clone();
            let w = waker.clone();
            std::thread::Builder::new().name(format!("art-{n}")).spawn(move || loader(q, tx, w)).expect("spawn art loader");
        }
        let chosen = std::fs::read_to_string(chosen_file())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(d, i)| (PathBuf::from(d), PathBuf::from(i)))
            .collect();
        ArtCache { map: HashMap::new(), queue, results: rx, clock: 0, size: 0, chosen }
    }

    /// Whether a cover is shown for album folder `dir` (None: not known yet).
    pub fn has_cover(&self, dir: &Path) -> Option<bool> {
        match self.map.get(dir) {
            Some(Entry::Ready(..)) => Some(true),
            Some(Entry::Missing) => Some(false),
            _ => None,
        }
    }

    pub fn chosen(&self, dir: &Path) -> Option<&PathBuf> {
        self.chosen.get(dir)
    }

    /// Uses `image` as the cover of album folder `dir` (None: back to the
    /// folder's own cover).
    pub fn choose(&mut self, dir: &Path, image: Option<PathBuf>) -> std::io::Result<()> {
        match image {
            Some(i) => self.chosen.insert(dir.to_path_buf(), i),
            None => self.chosen.remove(dir),
        };
        self.map.remove(dir);
        let mut v: Vec<_> = self.chosen.iter().collect();
        v.sort();
        let mut out = String::new();
        for (d, i) in v {
            out.push_str(&format!("{}\t{}\n", d.display(), i.display()));
        }
        let f = chosen_file();
        std::fs::create_dir_all(f.parent().unwrap())?;
        let tmp = f.with_extension("tmp");
        std::fs::write(&tmp, out)?;
        std::fs::rename(tmp, f)
    }

    /// The thumbnail for the album of `t`, or None while loading or if
    /// there is none. `size` is the wanted size in pixels.
    pub fn get(&mut self, t: &Track, size: u32) -> Option<Rc<Image>> {
        if size != self.size {
            // the row height changed: start over at the new size
            self.size = size;
            self.map.clear();
        }
        self.clock += 1;
        while let Ok((k, img)) = self.results.try_recv() {
            let e = match img {
                Some(i) => Entry::Ready(Rc::new(Image { width: i.width, height: i.height, pixels: i.pixels }), self.clock),
                None => Entry::Missing,
            };
            self.map.insert(k, e);
        }
        self.evict();
        let key = t.path.parent().map(Path::to_path_buf).unwrap_or_default();
        match self.map.get_mut(&key) {
            Some(Entry::Ready(img, used)) => {
                *used = self.clock;
                Some(img.clone())
            }
            Some(_) => None,
            None => {
                self.map.insert(key.clone(), Entry::Pending);
                let (lock, cv) = &*self.queue;
                let chosen = self.chosen.get(&key).cloned();
                lock.lock().unwrap().push(Request { key, track: t.path.clone(), size, chosen });
                cv.notify_one();
                None
            }
        }
    }

    fn evict(&mut self) {
        let ready: Vec<u64> = self.map.values().filter_map(|e| if let Entry::Ready(_, u) = e { Some(*u) } else { None }).collect();
        if ready.len() <= MAX_READY {
            return;
        }
        let mut v = ready;
        v.sort_unstable();
        let cut = v[v.len() - MAX_READY / 2];
        self.map.retain(|_, e| !matches!(e, Entry::Ready(_, u) if *u < cut));
    }
}

fn loader(q: Queue, tx: Sender<(PathBuf, Option<fimage::Rgba>)>, waker: ugui::Waker) {
    loop {
        let req = {
            let (lock, cv) = &*q;
            let mut v = lock.lock().unwrap();
            loop {
                // newest first: those are the ones on screen now
                if let Some(r) = v.pop() {
                    break r;
                }
                v = cv.wait(v).unwrap();
            }
        };
        let img = load(&req);
        if tx.send((req.key, img)).is_err() {
            return;
        }
        waker.wake();
    }
}

fn chosen_file() -> PathBuf {
    crate::config::data_dir().join("covers.tsv")
}

pub fn is_image(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png"))
}

/// Picks the most cover-like image in a folder.
fn pick(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(i32, PathBuf)> = None;
    let mut subdirs = Vec::new();
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_lowercase();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if ["scans", "artwork", "covers", "cover", "art"].contains(&name.as_str()) {
                subdirs.push(p);
            }
            continue;
        }
        if !is_image(&p) {
            continue;
        }
        let score = if name.starts_with("cover") || name.starts_with("folder") || name.starts_with("front") {
            3
        } else if name.contains("front") || name.contains("cover") {
            2
        } else if ["back", "cd", "disc", "inlay", "inside", "booklet", "tray", "matrix"].iter().any(|w| name.contains(w)) {
            0
        } else {
            1
        };
        if best.as_ref().is_none_or(|(s, bp)| score > *s || (score == *s && p < *bp)) {
            best = Some((score, p));
        }
    }
    if best.as_ref().is_none_or(|(s, _)| *s < 2) {
        for d in subdirs {
            if let Some(p) = pick(&d) {
                return Some(p);
            }
        }
    }
    best.map(|b| b.1)
}

fn load(r: &Request) -> Option<fimage::Rgba> {
    if let Some(i) = r.chosen.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|d| fimage::thumbnail(&d, r.size)) {
        return Some(i);
    }
    if let Some(p) = pick(&r.key) {
        if let Ok(md) = std::fs::metadata(&p) {
            if md.len() < 40 << 20 {
                if let Some(i) = std::fs::read(&p).ok().and_then(|d| fimage::thumbnail(&d, r.size)) {
                    return Some(i);
                }
            }
        }
    }
    let pic = fdecode::read_picture(&r.track).ok()??;
    fimage::thumbnail(&pic.data, r.size)
}
