// SPDX-License-Identifier: GPL-3.0-only
//! Library search.
//!
//! A query is a list of terms that must all match. A plain word matches
//! any common field; `field:word` matches inside one field and
//! `field=value` matches it exactly; `-term` excludes. Quotes group words.
//! Matching ignores case and accents ("dvorak" finds "Dvořák").

use crate::fmt;
use crate::library::Track;

/// Lower-cases and strips diacritics from Latin letters.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        for l in c.to_lowercase() {
            out.push(base_letter(l));
        }
    }
    out
}

fn base_letter(c: char) -> char {
    if c.is_ascii() {
        return c;
    }
    match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ß' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        c => c,
    }
}

/// The text plain words are matched against.
pub fn haystack(t: &Track) -> String {
    let mut s = String::new();
    for f in ["artist", "albumartist", "album", "title", "genre", "date", "composer", "performer", "conductor"] {
        if let Some(v) = fmt::field(t, f) {
            s.push_str(&v);
            s.push('\n');
        }
    }
    if t.sample_rate == 0 {
        // tags not read yet: the folders and file name say what it is
        s.push_str(&t.path.to_string_lossy());
    } else if t.tag("TITLE").is_none() {
        s.push_str(&t.file_stem());
    }
    fold(&s)
}

#[derive(Debug)]
enum Term {
    /// field, operator, number
    Cmp(String, &'static str, f64),
    Any(String),
    Contains(String, String),
    Equals(String, String),
}

#[derive(Debug, Default)]
pub struct Query {
    terms: Vec<(bool, Term)>,
}

fn split_terms(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in q.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

impl Query {
    pub fn parse(q: &str) -> Query {
        let mut terms = Vec::new();
        for raw in split_terms(q) {
            let (neg, s) = match raw.strip_prefix('-') {
                Some(r) if !r.is_empty() => (true, r.to_string()),
                _ => (false, raw),
            };
            let term = if let Some(c) = parse_cmp(&s) {
                c
            } else if let Some((f, v)) = s.split_once('=').filter(|(f, _)| is_field(f)) {
                Term::Equals(f.to_ascii_lowercase(), fold(v))
            } else if let Some((f, v)) = s.split_once(':').filter(|(f, _)| is_field(f)) {
                Term::Contains(f.to_ascii_lowercase(), fold(v))
            } else {
                Term::Any(fold(&s))
            };
            terms.push((neg, term));
        }
        Query { terms }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn matches(&self, t: &Track, hay: &str) -> bool {
        self.terms.iter().all(|(neg, term)| {
            let m = match term {
                Term::Cmp(f, op, n) => numeric(t, f).is_some_and(|v| match *op {
                    ">" => v > *n,
                    "<" => v < *n,
                    ">=" => v >= *n,
                    "<=" => v <= *n,
                    "!=" => v != *n,
                    _ => v == *n,
                }),
                Term::Any(w) => hay.contains(w.as_str()),
                Term::Contains(f, w) => fmt::field(t, f).is_some_and(|v| fold(&v).contains(w.as_str())),
                Term::Equals(f, w) => fmt::field(t, f).is_some_and(|v| fold(&v) == *w),
            };
            m != *neg
        })
    }
}

/// Numeric fields: statistics, and some track properties.
fn numeric(t: &Track, f: &str) -> Option<f64> {
    if let Some(v) = crate::stats::numeric(t, f) {
        return Some(v);
    }
    Some(match f {
        "year" => t.year()?.parse().ok()?,
        "length" => t.duration,
        "bitrate" => t.bitrate as f64 / 1000.0,
        "samplerate" => t.sample_rate as f64,
        "bits" => t.bits as f64,
        "tracknumber" | "track" => t.track_number()? as f64,
        "discnumber" | "disc" => t.disc_number()? as f64,
        _ => return None,
    })
}

const NUMERIC_FIELDS: &[&str] = &[
    "playcount", "skipcount", "rating", "listened", "lastplayed", "firstplayed", "added", "year", "length", "bitrate",
    "samplerate", "bits", "tracknumber", "track", "discnumber", "disc",
];

/// `playcount>10`, `rating>=4`, `lastplayed>30d` (more than 30 days ago).
fn parse_cmp(s: &str) -> Option<Term> {
    for op in [">=", "<=", "!=", ">", "<", "="] {
        if let Some((f, v)) = s.split_once(op) {
            let f = f.to_ascii_lowercase();
            if !NUMERIC_FIELDS.contains(&f.as_str()) {
                return None;
            }
            let n: f64 = v.trim_end_matches(['d', 'D']).parse().ok()?;
            return Some(Term::Cmp(f, op, n));
        }
    }
    None
}

fn is_field(f: &str) -> bool {
    !f.is_empty() && f.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_and_queries() {
        assert_eq!(fold("Dvořák ŠČŽ"), "dvorak scz");
        let t = Track {
            tags: vec![("ARTIST".into(), "Antonín Dvořák".into()), ("DATE".into(), "1893".into())],
            ..Default::default()
        };
        let h = haystack(&t);
        assert!(Query::parse("dvorak").matches(&t, &h));
        assert!(Query::parse("artist:anton date=1893").matches(&t, &h));
        assert!(!Query::parse("-dvorak").matches(&t, &h));
        assert!(Query::parse("\"antonin dvorak\"").matches(&t, &h));
        assert!(Query::parse("year<1900 playcount=0").matches(&t, &h));
        assert!(!Query::parse("year>1900").matches(&t, &h));
    }
}
