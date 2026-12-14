// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests on real files. These are ignored by default; run them with a newline-separated list of
//! paths (which may be non-UTF-8) in the file named by `FDECODE_FILES`:
//!
//! FDECODE_FILES=list.txt cargo test --release -p fdecode -- --ignored --nocapture

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::md5::Md5;
use crate::{Decoder, read_meta, read_picture};

fn files() -> Vec<PathBuf> {
    let Some(list) = std::env::var_os("FDECODE_FILES")
    else {
        return Vec::new();
    };
    let data = std::fs::read(list).expect("read FDECODE_FILES");
    data.split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| PathBuf::from(OsStr::from_bytes(l)))
        .collect()
}

fn decode_all(path: &Path) -> (Decoder, Vec<f32>) {
    let mut dec = Decoder::open(path).expect("open");
    let mut out = Vec::new();
    while dec.read(&mut out).expect("read") > 0 {}
    (dec, out)
}

/// Prints metadata of every file as tab-separated values and the scan speed.
#[test]
#[ignore]
fn real_meta() {
    let files = files();
    let t = Instant::now();
    let mut ok = 0;
    for f in &files {
        match read_meta(f) {
            Ok((info, tags)) => {
                ok += 1;
                let secs = info.frames.map(|n| n as f64 / f64::from(info.sample_rate));
                println!(
                    "META\t{}\t{}\t{}\t{}\t{:?}\t{:.3}\t{:?}\t{:?}\t{}\t{}\t{}\t{}",
                    f.display(),
                    info.codec,
                    info.sample_rate,
                    info.channels,
                    info.frames,
                    secs.unwrap_or(-1.0),
                    info.bitrate,
                    info.bits_per_sample,
                    tags.get("TITLE").unwrap_or("-"),
                    tags.get("ARTIST").unwrap_or("-"),
                    tags.get("TRACKNUMBER").unwrap_or("-"),
                    tags.fields.len(),
                );
            }
            Err(e) => println!("METAERR\t{}\t{e}", f.display()),
        }
    }
    let dt = t.elapsed().as_secs_f64();
    println!("SPEED\t{} files ({} ok) in {:.3} s = {:.0} files/s", files.len(), ok, dt, files.len() as f64 / dt);
}

/// Prints all tags and the picture of each file.
#[test]
#[ignore]
fn real_tags() {
    for f in files() {
        println!("FILE\t{}", f.display());
        match read_meta(&f) {
            Ok((_, tags)) => {
                for (k, v) in &tags.fields {
                    let v: String = v.chars().take(80).collect();
                    println!("  {k}={v}");
                }
            }
            Err(e) => println!("  ERR {e}"),
        }
        match read_picture(&f) {
            Ok(Some(p)) => println!("  PICTURE {} {} bytes", p.mime, p.data.len()),
            Ok(None) => println!("  PICTURE none"),
            Err(e) => println!("  PICTURE ERR {e}"),
        }
    }
}

/// Decodes each file fully: compares the frame count with Info.frames, and for FLAC checks the
/// STREAMINFO MD5 (bit-exact decoding).
#[test]
#[ignore]
fn real_decode() {
    for f in files() {
        let t = Instant::now();
        let (dec, out) = decode_all(&f);
        let info = dec.info().clone();
        let n = out.len() as u64 / u64::from(info.channels);
        let mut md5_res = "";
        if info.codec == "FLAC" {
            if let Some(expected) = crate::flac::stream_md5(&f) {
                let bps = info.bits_per_sample.unwrap();
                let bytes = bps.div_ceil(8) as usize;
                let scale = (1u64 << (bps - 1)) as f32;
                let mut md5 = Md5::default();
                let mut buf = Vec::with_capacity(out.len() * bytes);
                for &s in &out {
                    let v = (s * scale) as i32;
                    buf.extend_from_slice(&v.to_le_bytes()[..bytes]);
                }
                md5.update(&buf);
                md5_res = if md5.finish() == expected { "md5-ok" } else { "MD5-MISMATCH" };
            }
            else {
                md5_res = "no-md5";
            }
        }
        let peak = out.iter().fold(0f32, |a, &s| a.max(s.abs()));
        println!(
            "DECODE\t{}\t{}\tframes={n}\tinfo={:?}\t{}\t{md5_res}\tpeak={peak:.3}\t{:.2}s ({:.0}x realtime)",
            f.display(),
            info.codec,
            info.frames,
            if Some(n) == info.frames { "count-ok" } else { "COUNT-MISMATCH" },
            t.elapsed().as_secs_f64(),
            n as f64 / f64::from(info.sample_rate) / t.elapsed().as_secs_f64(),
        );
    }
}

/// Seeks to a few positions in each file and compares the samples read after the seek with the
/// same samples from a full decode.
#[test]
#[ignore]
fn real_seek() {
    for f in files() {
        let (dec, full) = decode_all(&f);
        let ch = usize::from(dec.info().channels);
        let total = (full.len() / ch) as u64;
        drop(dec);
        let mut dec = Decoder::open(&f).expect("open");
        let mut report = String::new();
        let mut worst = 0f32;
        let mut exact = true;
        for frac in [0.5, 0.1, 0.9, 0.0, 0.33, 0.999] {
            let target = (total as f64 * frac) as u64;
            let got = dec.seek(target).expect("seek");
            if got != target {
                exact = false;
            }
            let mut out = Vec::new();
            while out.len() < 4096 * ch {
                if dec.read(&mut out).expect("read") == 0 {
                    break;
                }
            }
            let start = got as usize * ch;
            let len = out.len().min(full.len().saturating_sub(start));
            let diff = out[..len].iter().zip(&full[start..start + len]).fold(0f32, |a, (x, y)| a.max((x - y).abs()));
            worst = worst.max(diff);
            report.push_str(&format!(" {target}->{got}:{diff:.2e}"));
        }
        println!(
            "SEEK\t{}\t{}\t{}\tworst={worst:.2e}\t{report}",
            f.display(),
            dec.info().codec,
            if exact { "exact" } else { "INEXACT" }
        );
    }
}
