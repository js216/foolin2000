// SPDX-License-Identifier: GPL-3.0-only
//! Cue sheet parsing (the plain text format CD rippers write).

use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct CueTrack {
    pub number: u32,
    pub title: String,
    pub performer: String,
    /// INDEX 01 position in CD frames (1/75 s)
    pub start_frames_75: u64,
    pub rem: Vec<(String, String)>,
}

#[derive(Debug, Default)]
pub struct CueFile {
    pub name: String,
    pub tracks: Vec<CueTrack>,
}

#[derive(Debug, Default)]
pub struct CueSheet {
    pub title: String,
    pub performer: String,
    pub rem: Vec<(String, String)>,
    pub files: Vec<CueFile>,
    /// one FILE per track, with each track's start under the next FILE
    /// (EAC "gaps appended"): the files are whole tracks, not images
    pub per_track: bool,
}

/// Whether non-UTF-8 text is Windows-1251 (Cyrillic) rather than 1252:
/// Cyrillic words are runs of bytes 0xC0-0xFF, while Western text has
/// accented letters one at a time.
fn looks_cp1251(data: &[u8]) -> bool {
    let (mut high, mut in_runs, mut run) = (0usize, 0usize, 0usize);
    for &b in data.iter().chain(std::iter::once(&b' ')) {
        if b >= 0xc0 {
            high += 1;
            run += 1;
        } else {
            if run >= 3 {
                in_runs += run;
            }
            run = 0;
        }
    }
    high >= 3 && in_runs * 2 > high
}

/// Decodes text as UTF-8 (with or without BOM), falling back to
/// Windows-1251 for Cyrillic and else Windows-1252, which is what most
/// old rippers wrote.
pub fn decode_text(data: &[u8]) -> String {
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    if let Ok(s) = std::str::from_utf8(data) {
        return s.to_string();
    }
    if looks_cp1251(data) {
        const HIGH1251: [u16; 64] = [
            0x402, 0x403, 0x201a, 0x453, 0x201e, 0x2026, 0x2020, 0x2021, 0x20ac, 0x2030, 0x409, 0x2039, 0x40a, 0x40c, 0x40b, 0x40f,
            0x452, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0xfffd, 0x2122, 0x459, 0x203a, 0x45a, 0x45c, 0x45b, 0x45f,
            0xa0, 0x40e, 0x45e, 0x408, 0xa4, 0x490, 0xa6, 0xa7, 0x401, 0xa9, 0x404, 0xab, 0xac, 0xad, 0xae, 0x407,
            0xb0, 0xb1, 0x406, 0x456, 0x491, 0xb5, 0xb6, 0xb7, 0x451, 0x2116, 0x454, 0xbb, 0x458, 0x405, 0x455, 0x457,
        ];
        return data
            .iter()
            .map(|&b| match b {
                0x80..=0xbf => char::from_u32(HIGH1251[(b - 0x80) as usize] as u32).unwrap_or('?'),
                0xc0..=0xff => char::from_u32(0x410 + (b - 0xc0) as u32).unwrap_or('?'),
                _ => b as char,
            })
            .collect();
    }
    const HIGH: [u16; 32] = [
        0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039, 0x152, 0x8d, 0x17d,
        0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d,
        0x17e, 0x178,
    ];
    data.iter()
        .map(|&b| match b {
            0x80..=0x9f => char::from_u32(HIGH[(b - 0x80) as usize] as u32).unwrap_or('?'),
            _ => b as char,
        })
        .collect()
}

/// Splits a line into words, honouring double quotes.
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut had = false;
    for c in line.chars() {
        match c {
            '"' => {
                in_q = !in_q;
                had = true;
            }
            c if c.is_whitespace() && !in_q => {
                if had || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    had = false;
                }
            }
            c => cur.push(c),
        }
    }
    if had || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn parse_time(s: &str) -> Option<u64> {
    let mut it = s.split(':');
    let m: u64 = it.next()?.trim().parse().ok()?;
    let sec: u64 = it.next()?.trim().parse().ok()?;
    let f: u64 = it.next()?.trim().parse().ok()?;
    Some((m * 60 + sec) * 75 + f)
}

fn rem_key(k: &str) -> String {
    match k {
        "DATE" | "YEAR" => "DATE".into(),
        k => k.to_string(),
    }
}

pub fn parse(data: &[u8]) -> Option<CueSheet> {
    let text = decode_text(data);
    let mut sheet = CueSheet::default();
    let mut in_track = false;
    for line in text.lines() {
        let w = words(line.trim());
        let Some(cmd) = w.first() else { continue };
        let arg = |i: usize| w.get(i).cloned().unwrap_or_default();
        match cmd.to_ascii_uppercase().as_str() {
            "FILE" => {
                sheet.files.push(CueFile { name: arg(1), tracks: Vec::new() });
                in_track = false;
            }
            "TRACK" => {
                let file = sheet.files.last_mut()?;
                let number = arg(1).parse().unwrap_or(file.tracks.len() as u32 + 1);
                file.tracks.push(CueTrack { number, ..Default::default() });
                in_track = true;
            }
            // a track's start under a FILE that has no tracks of its own:
            // the "one file per track, gaps appended" layout
            "INDEX" if !in_track && arg(1).parse::<u32>().ok() == Some(1) && sheet.files.len() >= 2 && sheet.files.last().is_some_and(|f| f.tracks.is_empty()) => {
                sheet.per_track = true;
            }
            "INDEX" if in_track => {
                if arg(1).parse::<u32>().ok() == Some(1) {
                    if let (Some(t), Some(file)) = (parse_time(&arg(2)), sheet.files.last_mut()) {
                        if let Some(tr) = file.tracks.last_mut() {
                            tr.start_frames_75 = t;
                        }
                    }
                }
            }
            "TITLE" | "PERFORMER" | "SONGWRITER" => {
                let v = arg(1);
                let key = cmd.to_ascii_uppercase();
                if in_track {
                    let tr = sheet.files.last_mut()?.tracks.last_mut()?;
                    match key.as_str() {
                        "TITLE" => tr.title = v,
                        "PERFORMER" => tr.performer = v,
                        _ => tr.rem.push(("COMPOSER".into(), v)),
                    }
                } else {
                    match key.as_str() {
                        "TITLE" => sheet.title = v,
                        "PERFORMER" => sheet.performer = v,
                        _ => sheet.rem.push(("COMPOSER".into(), v)),
                    }
                }
            }
            "REM" if w.len() >= 3 => {
                let key = rem_key(&w[1].to_ascii_uppercase());
                if matches!(key.as_str(), "COMMENT" | "DISCID") {
                    continue;
                }
                let val = w[2..].join(" ");
                if in_track {
                    sheet.files.last_mut()?.tracks.last_mut()?.rem.push((key, val));
                } else {
                    sheet.rem.push((key, val));
                }
            }
            _ => {}
        }
    }
    if sheet.files.iter().all(|f| f.tracks.is_empty()) {
        return None;
    }
    Some(sheet)
}

/// Finds the audio file a cue sheet refers to, tolerating wrong case and a
/// changed extension (sheets often still say .wav after encoding to FLAC).
pub fn resolve_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    let base = Path::new(&name).file_name()?.to_owned();
    let direct = dir.join(&base);
    if direct.is_file() {
        return Some(direct);
    }
    let want = base.to_string_lossy().to_lowercase();
    let want_stem = Path::new(&want).file_stem()?.to_string_lossy().into_owned();
    let mut stem_match = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let n = e.file_name().to_string_lossy().to_lowercase();
        if n == want {
            return Some(e.path());
        }
        let p = e.path();
        if crate::library::is_audio(&p) && Path::new(&n).file_stem().map(|s| s.to_string_lossy() == want_stem.as_str()).unwrap_or(false) {
            stem_match = Some(p);
        }
    }
    stem_match
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sheet() {
        let s = b"REM GENRE Classical\nREM DATE 2010\nPERFORMER \"Ensemble\"\nTITLE \"La Gamba\"\nFILE \"La Gamba.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    PERFORMER \"Solo\"\n    INDEX 00 02:10:00\n    INDEX 01 02:11:72\n";
        let c = parse(s).unwrap();
        assert_eq!(c.title, "La Gamba");
        assert_eq!(c.files.len(), 1);
        let f = &c.files[0];
        assert_eq!(f.name, "La Gamba.flac");
        assert_eq!(f.tracks.len(), 2);
        assert_eq!(f.tracks[1].start_frames_75, (2 * 60 + 11) * 75 + 72);
        assert_eq!(f.tracks[1].performer, "Solo");
        assert!(c.rem.contains(&("DATE".into(), "2010".into())));
    }

    #[test]
    fn decodes_cp1252() {
        assert_eq!(decode_text(b"Path\xe9tique \x9a"), "Pathétique š");
        assert_eq!(decode_text("Čas".as_bytes()), "Čas");
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::*;

    #[test]
    fn cyrillic_cp1251_cue() {
        let s = decode_text(b"PERFORMER \"\xC2\xE8\xED\xF2\xE0\xE6\"");
        assert_eq!(s, "PERFORMER \"\u{412}\u{438}\u{43d}\u{442}\u{430}\u{436}\"");
    }

    #[test]
    fn western_cp1252_cue() {
        // isolated accented letters stay Windows-1252
        assert_eq!(decode_text(b"TITLE \"Caf\xE9 M\xFCller\""), "TITLE \"Caf\u{e9} M\u{fc}ller\"");
    }

    #[test]
    fn gaps_appended_sheet_is_per_track() {
        let cue = b"FILE \"01.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 00 03:00:00\nFILE \"02.flac\" WAVE\n    INDEX 01 00:00:00\n";
        assert!(parse(cue).unwrap().per_track);
        let image = b"FILE \"a.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 03:00:00\n";
        assert!(!parse(image).unwrap().per_track);
    }
}
