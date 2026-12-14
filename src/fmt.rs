// SPDX-License-Identifier: GPL-3.0-only
//! Display formats for columns, the window title and library grouping.
//!
//! A format is literal text with fields in braces, e.g. `{artist} - {title}`.
//! Square brackets make an optional section, dropped when none of the
//! fields inside it has a value: `[{discnumber}.]{tracknumber}`.
//! Field names are tag names (case-insensitive) or the special fields
//! listed in [`special`].

use crate::library::Track;

#[derive(Debug, Clone)]
enum Part {
    Text(String),
    Field(String),
    Optional(Vec<Part>),
}

#[derive(Debug, Clone)]
pub struct Format {
    parts: Vec<Part>,
    pub source: String,
}

fn parse_parts(chars: &mut std::iter::Peekable<std::str::Chars>, nested: bool) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut text = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    text.push(n);
                }
            }
            '{' => {
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                let mut name = String::new();
                for n in chars.by_ref() {
                    if n == '}' {
                        break;
                    }
                    name.push(n);
                }
                parts.push(Part::Field(name.trim().to_ascii_lowercase()));
            }
            '[' => {
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                parts.push(Part::Optional(parse_parts(chars, true)));
            }
            ']' if nested => break,
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        parts.push(Part::Text(text));
    }
    parts
}

pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return String::new();
    }
    let s = secs.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Fields that are not plain tags.
pub fn special(t: &Track, name: &str) -> Option<String> {
    Some(match name {
        "artist" => t.artist()?,
        "albumartist" | "album artist" => t.album_artist()?,
        "title" => t.title(),
        "tracknumber" | "track" => format!("{:02}", t.track_number()?),
        "discnumber" | "disc" => t.disc_number()?.to_string(),
        "year" => t.year()?.to_string(),
        "length" => format_duration(t.duration),
        "codec" => t.codec.clone(),
        "bitrate" if t.bitrate > 0 => format!("{} kbps", (t.bitrate + 500) / 1000),
        "samplerate" if t.sample_rate > 0 => format!("{} Hz", t.sample_rate),
        "bits" if t.bits > 0 => t.bits.to_string(),
        "channels" if t.channels > 0 => t.channels.to_string(),
        "filename" => t.path.file_name()?.to_string_lossy().into_owned(),
        "path" => t.path.to_string_lossy().into_owned(),
        "directory" => t.path.parent()?.file_name()?.to_string_lossy().into_owned(),
        _ => return crate::stats::field(t, name),
    })
}

pub fn field(t: &Track, name: &str) -> Option<String> {
    if let Some(v) = special(t, name) {
        return if v.is_empty() { None } else { Some(v) };
    }
    t.tag_all(&name.to_ascii_uppercase())
}

impl Format {
    pub fn new(src: &str) -> Format {
        Format { parts: parse_parts(&mut src.chars().peekable(), false), source: src.to_string() }
    }

    fn eval_parts(parts: &[Part], t: &Track, out: &mut String) -> bool {
        let mut any = false;
        for p in parts {
            match p {
                Part::Text(s) => out.push_str(s),
                Part::Field(f) => {
                    if let Some(v) = field(t, f) {
                        out.push_str(&v);
                        any = true;
                    }
                }
                Part::Optional(inner) => {
                    let mut tmp = String::new();
                    if Self::eval_parts(inner, t, &mut tmp) {
                        out.push_str(&tmp);
                        any = true;
                    }
                }
            }
        }
        any
    }

    pub fn eval_into(&self, t: &Track, out: &mut String) {
        Self::eval_parts(&self.parts, t, out);
    }

    pub fn eval(&self, t: &Track) -> String {
        let mut s = String::new();
        self.eval_into(t, &mut s);
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Track {
        Track {
            tags: vec![
                ("ARTIST".into(), "Bob".into()),
                ("TITLE".into(), "Song".into()),
                ("TRACKNUMBER".into(), "3/12".into()),
            ],
            duration: 125.4,
            ..Default::default()
        }
    }

    #[test]
    fn formats() {
        let t = track();
        assert_eq!(Format::new("{artist} - {title}").eval(&t), "Bob - Song");
        assert_eq!(Format::new("[{discnumber}.]{tracknumber}").eval(&t), "03");
        assert_eq!(Format::new("[{album} ]x").eval(&t), "x");
        assert_eq!(Format::new("{length}").eval(&t), "2:05");
        assert_eq!(Format::new("a\\[b").eval(&t), "a[b");
    }
}
