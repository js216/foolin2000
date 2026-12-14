// SPDX-License-Identifier: GPL-3.0-only
//! The library browser's tree, grouped by folder or by tags.

use crate::fmt::Format;
use crate::library::Track;
use crate::playlist::natural_cmp;
use crate::search::fold;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum View {
    Folders,
    AlbumArtist,
    Artist,
    Composer,
    Genre,
    Year,
}

impl View {
    pub const ALL: [View; 6] = [View::Folders, View::AlbumArtist, View::Artist, View::Composer, View::Genre, View::Year];

    pub fn name(self) -> &'static str {
        match self {
            View::Folders => "By folder",
            View::AlbumArtist => "By album artist",
            View::Artist => "By artist",
            View::Composer => "By composer",
            View::Genre => "By genre",
            View::Year => "By year",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            View::Folders => "folders",
            View::AlbumArtist => "album-artist",
            View::Artist => "artist",
            View::Composer => "composer",
            View::Genre => "genre",
            View::Year => "year",
        }
    }

    pub fn from_key(k: &str) -> View {
        View::ALL.into_iter().find(|v| v.key() == k).unwrap_or(View::Folders)
    }

    /// Group formats per level and the label used when a value is missing.
    fn levels(self) -> Vec<(Format, &'static str)> {
        let album = (Format::new("[{year} - ]{album}"), "(no album)");
        match self {
            View::Folders => Vec::new(),
            View::AlbumArtist => vec![(Format::new("{albumartist}"), "(no artist)"), album],
            View::Artist => vec![(Format::new("{artist}"), "(no artist)"), album],
            View::Composer => vec![(Format::new("{composer}"), "(no composer)"), album],
            View::Genre => vec![(Format::new("{genre}"), "(no genre)"), (Format::new("{albumartist}"), "(no artist)"), album],
            View::Year => vec![(Format::new("{year}"), "(no year)"), (Format::new("{albumartist} - {album}"), "(no album)")],
        }
    }
}

pub struct Node {
    pub label: String,
    pub key: String,
    pub children: Vec<Node>,
    /// all tracks below this node, in display order
    pub tracks: Vec<usize>,
    /// set for leaves
    pub track: Option<usize>,
}

pub struct Row {
    pub path: Vec<u32>,
    pub depth: u8,
    pub label: String,
    pub count: usize,
    pub expandable: bool,
    pub key: String,
}

/// Grouping key: ignores case, accents, punctuation and spacing, and
/// treats "Bach, Johann Sebastian" like "Johann Sebastian Bach".
pub fn norm(s: &str) -> String {
    let f = fold(s.trim());
    let f = f.strip_prefix("the ").unwrap_or(&f).to_string();
    let f = match f.split_once(", ") {
        Some((last, first)) if !first.contains(',') && !first.contains(" - ") && !last.contains(" - ") => format!("{first} {last}"),
        _ => f,
    };
    let mut out = String::with_capacity(f.len());
    let mut space = false;
    for c in f.chars() {
        if c.is_alphanumeric() {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        } else {
            space = true;
        }
    }
    if out.is_empty() { f } else { out }
}

fn leaf_label(t: &Track) -> String {
    match t.track_number() {
        Some(n) => format!("{n:02}. {}", t.title()),
        None => t.title(),
    }
}

type KeyFn<'a> = dyn Fn(usize, usize) -> Option<String> + 'a;

fn group(tracks: &[Arc<Track>], idx: Vec<usize>, depth: usize, keyfn: &KeyFn, parent: &str) -> Node {
    let mut groups: Vec<(String, HashMap<String, usize>, Vec<usize>)> = Vec::new();
    let mut pos: HashMap<String, usize> = HashMap::new();
    let mut leaves = Vec::new();
    for &i in &idx {
        match keyfn(i, depth) {
            Some(label) => {
                let k = norm(&label);
                let g = *pos.entry(k.clone()).or_insert_with(|| {
                    groups.push((k, HashMap::new(), Vec::new()));
                    groups.len() - 1
                });
                *groups[g].1.entry(label).or_default() += 1;
                groups[g].2.push(i);
            }
            None => leaves.push(i),
        }
    }
    let children: Vec<Node> = groups
        .into_iter()
        .map(|(k, labels, members)| {
            // show the most common spelling
            let label = labels.into_iter().max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0))).map(|l| l.0).unwrap_or_default();
            let key = format!("{parent}\u{1f}{k}");
            let mut n = group(tracks, members, depth + 1, keyfn, &key);
            n.label = label;
            n.key = key;
            n
        })
        .collect();
    let mut keyed: Vec<(bool, String, Node)> = children.into_iter().map(|n| (n.label.starts_with('('), fold(&n.label), n)).collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| natural_cmp(&a.1, &b.1)));
    let mut children: Vec<Node> = keyed.into_iter().map(|k| k.2).collect();
    let mut all: Vec<usize> = children.iter().flat_map(|c| c.tracks.iter().copied()).collect();
    for &i in &leaves {
        children.push(Node {
            label: leaf_label(&tracks[i]),
            key: format!("{parent}\u{1f}#{i}"),
            children: Vec::new(),
            tracks: vec![i],
            track: Some(i),
        });
        all.push(i);
    }
    Node { label: String::new(), key: parent.to_string(), children, tracks: all, track: None }
}

/// Builds the tree of `idx` (indices into `tracks`).
pub fn build(view: View, tracks: &[Arc<Track>], roots: &[PathBuf], mut idx: Vec<usize>) -> Node {
    let mut root = if view == View::Folders {
        // fold each path once, not in every comparison
        let mut keyed: Vec<(String, u32, usize)> = idx.iter().map(|&i| (fold(&tracks[i].path.to_string_lossy()), tracks[i].subsong, i)).collect();
        keyed.sort_by(|a, b| natural_cmp(&a.0, &b.0).then(a.1.cmp(&b.1)));
        idx = keyed.into_iter().map(|k| k.2).collect();
        // folder names below the music folder the track is in
        let mut comps: Vec<Vec<String>> = vec![Vec::new(); tracks.len()];
        for &i in &idx {
            let p = &tracks[i].path;
            let rel = roots.iter().filter_map(|r| p.strip_prefix(r).ok()).min_by_key(|r| r.components().count()).unwrap_or(p);
            let parent = rel.parent().map(|d| d.to_path_buf()).unwrap_or_default();
            comps[i] = parent.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        }
        group(tracks, idx, 0, &|i, d| comps[i].get(d).cloned(), "")
    } else {
        idx.sort_by_cached_key(|&i| {
            let t = &tracks[i];
            (t.disc_number().unwrap_or(0), t.track_number().unwrap_or(0), t.path.clone(), t.subsong)
        });
        let levels = view.levels();
        group(
            tracks,
            idx,
            0,
            &|i, d| {
                let (f, missing) = levels.get(d)?;
                let v = f.eval(&tracks[i]);
                Some(if v.trim().is_empty() || v.trim() == "-" { missing.to_string() } else { v })
            },
            "",
        )
    };
    root.label = "All music".into();
    root
}

pub fn node<'a>(root: &'a Node, path: &[u32]) -> &'a Node {
    let mut n = root;
    for &i in path {
        n = &n.children[i as usize];
    }
    n
}

/// The visible rows: "All music", then the expanded part of the tree.
pub fn flatten(root: &Node, expanded: &HashSet<String>) -> Vec<Row> {
    let mut rows = vec![Row { path: Vec::new(), depth: 0, label: root.label.clone(), count: root.tracks.len(), expandable: false, key: String::new() }];
    fn walk(n: &Node, path: &mut Vec<u32>, depth: u8, expanded: &HashSet<String>, rows: &mut Vec<Row>) {
        for (i, c) in n.children.iter().enumerate() {
            path.push(i as u32);
            let expandable = c.track.is_none();
            rows.push(Row {
                path: path.clone(),
                depth,
                label: c.label.clone(),
                count: if expandable { c.tracks.len() } else { 0 },
                expandable,
                key: c.key.clone(),
            });
            if expandable && expanded.contains(&c.key) {
                walk(c, path, depth + 1, expanded, rows);
            }
            path.pop();
        }
    }
    walk(root, &mut Vec::new(), 0, expanded, &mut rows);
    rows
}

/// Keys of all nodes with at most `max_tracks` tracks, for auto-expanding
/// small search results.
pub fn small_nodes(root: &Node, max_tracks: usize, out: &mut HashSet<String>) {
    for c in &root.children {
        if c.track.is_none() {
            if c.tracks.len() <= max_tracks {
                out.insert(c.key.clone());
            }
            small_nodes(c, max_tracks, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_names() {
        assert_eq!(norm("Bach, Johann Sebastian"), norm("Johann Sebastian Bach"));
        assert_eq!(norm("J.S. Bach"), norm("J. S. Bach"));
        assert_eq!(norm("The Beatles"), norm("Beatles"));
        assert_eq!(norm("Dvořák"), "dvorak");
        assert_ne!(norm("Bach"), norm("Bach, J.S. - Gardiner"));
    }

    #[test]
    fn groups_by_folder() {
        let mk = |p: &str| Arc::new(Track { path: PathBuf::from(p), ..Default::default() });
        let tracks = vec![mk("/m/baroque/Bach/a.flac"), mk("/m/baroque/Bach/b.flac"), mk("/m/pop/x.mp3")];
        let root = build(View::Folders, &tracks, &[PathBuf::from("/m")], vec![0, 1, 2]);
        assert_eq!(root.children.len(), 2);
        assert_eq!(root.children[0].label, "baroque");
        assert_eq!(root.children[0].children[0].label, "Bach");
        assert_eq!(root.children[0].children[0].tracks.len(), 2);
        let rows = flatten(&root, &HashSet::from([root.children[0].key.clone()]));
        assert_eq!(rows.len(), 1 + 2 + 1);
    }
}
