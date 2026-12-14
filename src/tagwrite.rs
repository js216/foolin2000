// SPDX-License-Identifier: GPL-3.0-only
//! Tag editing for FLAC (Vorbis comments) and MP3 (ID3v2, plus an existing ID3v1 tag).
//!
//! Written from the format specifications (FLAC metadata blocks, Vorbis comment, ID3v2.2,
//! ID3v2.3, ID3v2.4, ID3v1/v1.1).
//!
//! The user's files are never deleted or moved; only the tags inside them are rewritten:
//!
//! - When the new tags fit in the space the old ones used (FLAC: the VORBIS_COMMENT block and
//!   the PADDING blocks next to it; MP3: the ID3v2 tag including its padding), only that region
//!   (and, for MP3, the 128-byte ID3v1 tag at the end, if there is one) is overwritten in place
//!   and the file is fsynced. The written bytes are read back and compared.
//! - Otherwise the complete new file is written to a temporary file `.<name>.foolin-tmp` in the
//!   same directory, fsynced, given the original's owner and permission bits, re-read and
//!   verified (tags re-parsed; audio payload byte-identical to the original's), and only then
//!   renamed over the original. On any failure the temporary file (and only it) is removed and
//!   the original is left untouched.
//!
//! Symbolic links are resolved first, so the real file is edited and the link stays a link.
//! A file with several hard links is only edited in place (replacing it would split the links).

// Not every caller is wired up yet.
#![cfg_attr(not(test), allow(dead_code))]

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

type Res<T> = Result<T, String>;

/// Padding left after the tags when a file has to be rewritten.
const NEW_PADDING: usize = 4096;
/// Buffer size for copying and comparing audio data.
const COPY_BUF: usize = 1 << 20;

#[cfg(test)]
thread_local! {
    /// Test hook: fail just before the temporary file would be renamed over the original.
    static FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test hook: 0 nothing written, 1 written in place, 2 file rewritten.
    static LAST_PATH: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

fn note_path(_p: u8) {
    #[cfg(test)]
    LAST_PATH.with(|c| c.set(_p));
}

/// Formats whose tags can be edited (by content sniffing: "fLaC" magic, or MP3: ID3 header / MPEG frame sync).
pub fn can_edit(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    match f.metadata() {
        Ok(m) if m.is_file() => {}
        _ => return false,
    }
    matches!(sniff(&mut f), Ok(Some(_)))
}

/// Applies edits: for each (KEY, values), replace all values of KEY with `values` (empty = remove the field).
/// Keys are Vorbis-comment style upper-case names: TITLE ARTIST ALBUMARTIST ALBUM DATE GENRE TRACKNUMBER TRACKTOTAL DISCNUMBER DISCTOTAL COMPOSER COMMENT, and any other name.
/// Fields not mentioned are preserved exactly (including pictures, ReplayGain, other frames/blocks).
pub fn write_tags(path: &Path, edits: &[(String, Vec<String>)]) -> Result<(), String> {
    note_path(0);
    let edits = normalise_edits(edits)?;
    if edits.is_empty() {
        return Ok(());
    }
    let ctx = |e: io::Error| format!("{}: {e}", path.display());
    let real = fs::canonicalize(path).map_err(ctx)?;
    let mut f = OpenOptions::new().read(true).write(true).open(&real).map_err(ctx)?;
    if !f.metadata().map_err(ctx)?.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let r = match sniff(&mut f).map_err(ctx)? {
        Some(Kind::Flac { prefix }) => write_flac(&mut f, &real, prefix, &edits),
        Some(Kind::Mp3) => write_mp3(&mut f, &real, &edits),
        None => Err("unsupported format (only FLAC and MP3 tags can be edited)".into()),
    };
    r.map_err(|e| format!("{}: {e}", path.display()))
}

// ---------------------------------------------------------------------------------------------
// Edits and key names

struct Edit {
    /// Canonical upper-case key.
    key: String,
    /// New values (none = remove the field).
    values: Vec<String>,
}

/// Maps alternative key spellings to the canonical upper-case Vorbis-comment name (the same
/// normalisation the tag reader applies, so that e.g. editing DATE also replaces YEAR).
fn canonical_key(key: &str) -> String {
    let up = key.trim().to_ascii_uppercase();
    let k = match up.as_str() {
        "YEAR" => "DATE",
        "ALBUM ARTIST" | "ALBUM_ARTIST" => "ALBUMARTIST",
        "TRACK" | "TRACKNUM" => "TRACKNUMBER",
        "DISC" | "DISK" | "DISKNUMBER" => "DISCNUMBER",
        "TOTALTRACKS" | "TRACKSTOTAL" => "TRACKTOTAL",
        "TOTALDISCS" | "DISKTOTAL" | "DISCSTOTAL" => "DISCTOTAL",
        "UNSYNCEDLYRICS" | "UNSYNCED LYRICS" => "LYRICS",
        _ => return up,
    };
    k.to_string()
}

fn normalise_edits(edits: &[(String, Vec<String>)]) -> Res<Vec<Edit>> {
    let mut out: Vec<Edit> = Vec::new();
    for (k, vals) in edits {
        let key = canonical_key(k);
        if key.is_empty() || !key.bytes().all(|b| (0x20..=0x7d).contains(&b) && b != b'=') {
            return Err(format!("invalid tag name {k:?}"));
        }
        let mut values = Vec::new();
        for v in vals {
            if v.contains('\0') {
                return Err(format!("value of {key} contains a NUL character"));
            }
            if !v.trim().is_empty() {
                values.push(v.clone());
            }
        }
        // A later edit of the same key wins.
        out.retain(|e| e.key != key);
        out.push(Edit { key, values });
    }
    Ok(out)
}

fn find_edit<'a>(edits: &'a [Edit], key: &str) -> Option<&'a Edit> {
    edits.iter().find(|e| e.key == key)
}

/// Splits "n/total" into trimmed parts.
fn split_slash(s: &str) -> (String, String) {
    match s.split_once('/') {
        Some((a, b)) => (a.trim().to_string(), b.trim().to_string()),
        None => (s.trim().to_string(), String::new()),
    }
}

// ---------------------------------------------------------------------------------------------
// File helpers

fn ioerr(what: &str) -> impl Fn(io::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// Reads up to `buf.len()` bytes at `off`; returns the number read (short only at end of file).
fn read_at(f: &mut File, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    f.seek(SeekFrom::Start(off))?;
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn read_exact_at(f: &mut File, off: u64, len: usize) -> Res<Vec<u8>> {
    let mut v = vec![0u8; len];
    let n = read_at(f, off, &mut v).map_err(ioerr("read"))?;
    if n != len {
        return Err("unexpected end of file".into());
    }
    Ok(v)
}

/// Copies `len` bytes starting at `off` in `src` to `dst`.
fn copy_range(src: &mut File, off: u64, len: u64, dst: &mut dyn Write) -> Res<()> {
    src.seek(SeekFrom::Start(off)).map_err(ioerr("seek"))?;
    let mut buf = vec![0u8; COPY_BUF];
    let mut left = len;
    while left > 0 {
        let n = (left.min(COPY_BUF as u64)) as usize;
        src.read_exact(&mut buf[..n]).map_err(ioerr("read"))?;
        dst.write_all(&buf[..n]).map_err(ioerr("write"))?;
        left -= n as u64;
    }
    Ok(())
}

/// Checks that `len` bytes at `aoff` in `a` equal `len` bytes at `boff` in `b`.
fn compare_range(a: &mut File, aoff: u64, b: &mut File, boff: u64, len: u64) -> Res<()> {
    a.seek(SeekFrom::Start(aoff)).map_err(ioerr("seek"))?;
    b.seek(SeekFrom::Start(boff)).map_err(ioerr("seek"))?;
    let mut ba = vec![0u8; COPY_BUF];
    let mut bb = vec![0u8; COPY_BUF];
    let mut left = len;
    while left > 0 {
        let n = (left.min(COPY_BUF as u64)) as usize;
        a.read_exact(&mut ba[..n]).map_err(ioerr("verify: read"))?;
        b.read_exact(&mut bb[..n]).map_err(ioerr("verify: read"))?;
        if ba[..n] != bb[..n] {
            return Err("verify: audio data differs from the original".into());
        }
        left -= n as u64;
    }
    Ok(())
}

/// Overwrites the given byte ranges of the file in place, fsyncs, and reads them back. If the
/// read-back differs, the old bytes are put back (best effort) and an error is returned.
fn write_in_place(f: &mut File, parts: &[(u64, Vec<u8>)]) -> Res<()> {
    let mut old = Vec::new();
    for (off, data) in parts {
        old.push(read_exact_at(f, *off, data.len())?);
    }
    let write_all = |f: &mut File, parts: &[(u64, &[u8])]| -> io::Result<()> {
        for (off, data) in parts {
            f.seek(SeekFrom::Start(*off))?;
            f.write_all(data)?;
        }
        f.sync_all()
    };
    let new: Vec<(u64, &[u8])> = parts.iter().map(|(o, d)| (*o, d.as_slice())).collect();
    write_all(f, &new).map_err(ioerr("write"))?;
    let mut ok = true;
    for (off, data) in parts {
        if read_exact_at(f, *off, data.len())? != *data {
            ok = false;
        }
    }
    if !ok {
        let back: Vec<(u64, &[u8])> = parts.iter().zip(&old).map(|((o, _), d)| (*o, d.as_slice())).collect();
        let _ = write_all(f, &back);
        return Err("verify: data read back differs from data written".into());
    }
    note_path(1);
    Ok(())
}

/// Creates a new temporary file next to the original (never overwriting anything).
fn create_temp(dir: &Path, name: &OsStr) -> Res<(PathBuf, File)> {
    const SUFFIX: &[u8] = b".foolin-tmp";
    let mut base = name.as_bytes().to_vec();
    let max = 255 - 1 - SUFFIX.len() - 2;
    base.truncate(max);
    for i in 0..10 {
        let mut n = b".".to_vec();
        n.extend_from_slice(&base);
        n.extend_from_slice(SUFFIX);
        if i > 0 {
            n.extend_from_slice(format!(".{i}").as_bytes());
        }
        let p = dir.join(OsStr::from_bytes(&n));
        match OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create temporary file in {}: {e}", dir.display())),
        }
    }
    Err(format!("cannot create temporary file in {}: names in use", dir.display()))
}

/// Builds a new version of `real` in a temporary file (`body` writes it, given the original),
/// verifies it (`verify` gets the original and a fresh read handle of the new file), and
/// atomically renames it over the original. On failure the temporary file is removed.
fn replace_file(
    real: &Path,
    orig: &mut File,
    body: impl FnOnce(&mut File, &mut dyn Write) -> Res<()>,
    verify: impl FnOnce(&mut File, &mut File) -> Res<()>,
) -> Res<()> {
    let before = orig.metadata().map_err(ioerr("stat"))?;
    if before.nlink() > 1 {
        return Err("the new tags do not fit in place and the file has several hard links".into());
    }
    let dir = real.parent().ok_or("file has no parent directory")?;
    let name = real.file_name().ok_or("file has no name")?;
    let (tmp_path, tmp) = create_temp(dir, name)?;
    let res = (|| -> Res<()> {
        let mut tmp = tmp;
        {
            let mut w = BufWriter::with_capacity(COPY_BUF, &mut tmp);
            body(orig, &mut w)?;
            w.flush().map_err(ioerr("write"))?;
        }
        let tm = tmp.metadata().map_err(ioerr("stat"))?;
        if tm.uid() != before.uid() || tm.gid() != before.gid() {
            std::os::unix::fs::fchown(&tmp, Some(before.uid()), Some(before.gid()))
                .map_err(|e| format!("cannot give the new file the original's owner: {e}"))?;
        }
        let mode = before.mode() & 0o7777;
        tmp.set_permissions(fs::Permissions::from_mode(mode)).map_err(ioerr("chmod"))?;
        tmp.sync_all().map_err(ioerr("fsync"))?;
        let tm = tmp.metadata().map_err(ioerr("stat"))?;
        if tm.uid() != before.uid() || tm.gid() != before.gid() || tm.mode() & 0o7777 != mode {
            return Err("cannot give the new file the original's owner and permissions".into());
        }
        drop(tmp);
        let mut check = File::open(&tmp_path).map_err(ioerr("verify: open"))?;
        verify(orig, &mut check)?;
        #[cfg(test)]
        if FAULT.with(|c| c.get()) {
            return Err("injected fault".into());
        }
        let now = fs::symlink_metadata(real).map_err(ioerr("stat"))?;
        if now.dev() != before.dev()
            || now.ino() != before.ino()
            || now.len() != before.len()
            || now.mtime() != before.mtime()
            || now.mtime_nsec() != before.mtime_nsec()
        {
            return Err("the file changed while its tags were being written".into());
        }
        fs::rename(&tmp_path, real).map_err(ioerr("rename"))
    })();
    match res {
        Ok(()) => {
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
            note_path(2);
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Format sniffing

enum Kind {
    /// FLAC; `prefix` bytes (ID3v2 tags) precede the "fLaC" marker.
    Flac { prefix: u64 },
    Mp3,
}

fn syncsafe(b: &[u8]) -> u32 {
    b.iter().fold(0u32, |a, &x| (a << 7) | u32::from(x & 0x7f))
}

fn to_syncsafe(n: u32) -> [u8; 4] {
    [(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]
}

/// Total size (header, body, footer) of the ID3v2 tag whose header starts `h`.
fn id3_total_size(h: &[u8]) -> Option<u64> {
    if h.len() < 10 || &h[..3] != b"ID3" || h[3] == 0xff || h[4] == 0xff || h[6..10].iter().any(|b| b & 0x80 != 0) {
        return None;
    }
    let footer = if h[3] == 4 && h[5] & 0x10 != 0 { 10 } else { 0 };
    Some(10 + u64::from(syncsafe(&h[6..10])) + footer)
}

/// Length of the MPEG audio frame whose header starts `h` (None if not a valid header or a
/// free-format frame).
fn mpeg_frame_len(h: &[u8]) -> Option<usize> {
    if h.len() < 4 || h[0] != 0xff || h[1] & 0xe0 != 0xe0 {
        return None;
    }
    let ver = (h[1] >> 3) & 3; // 0: MPEG 2.5, 1: reserved, 2: MPEG 2, 3: MPEG 1
    let layer = (h[1] >> 1) & 3; // 1: III, 2: II, 3: I
    let bri = usize::from(h[2] >> 4);
    let sri = usize::from((h[2] >> 2) & 3);
    let pad = usize::from((h[2] >> 1) & 1);
    if ver == 1 || layer == 0 || bri == 0 || bri == 15 || sri == 3 {
        return None;
    }
    const V1L1: [usize; 15] = [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448];
    const V1L2: [usize; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384];
    const V1L3: [usize; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const V2L1: [usize; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256];
    const V2L23: [usize; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let sr = [44100usize, 48000, 32000][sri]
        >> match ver {
            3 => 0,
            2 => 1,
            _ => 2,
        };
    let table = match (ver == 3, layer) {
        (true, 3) => &V1L1,
        (true, 2) => &V1L2,
        (true, _) => &V1L3,
        (false, 3) => &V2L1,
        (false, _) => &V2L23,
    };
    let br = table[bri] * 1000;
    Some(match layer {
        3 => (12 * br / sr + pad) * 4,
        2 => 144 * br / sr + pad,
        _ if ver == 3 => 144 * br / sr + pad,
        _ => 72 * br / sr + pad,
    })
}

fn sniff(f: &mut File) -> io::Result<Option<Kind>> {
    let len = f.metadata()?.len();
    let mut pos = 0u64;
    let mut first_ver = None;
    loop {
        let mut h = [0u8; 10];
        let n = read_at(f, pos, &mut h)?;
        match id3_total_size(&h[..n]) {
            Some(s) => {
                first_ver.get_or_insert(h[3]);
                pos += s;
                if pos > len {
                    return Ok(None);
                }
            }
            None => break,
        }
    }
    const SCAN: usize = 64 * 1024;
    let mut buf = vec![0u8; SCAN + 4096];
    let n = read_at(f, pos, &mut buf)?;
    let at_eof = n < buf.len();
    buf.truncate(n);
    if buf.starts_with(b"fLaC") {
        return Ok(Some(Kind::Flac { prefix: pos }));
    }
    if let Some(v) = first_ver
        && !(2..=4).contains(&v)
    {
        return Ok(None);
    }
    for magic in [&b"OggS"[..], b"RIFF", b"FORM", b"\x1a\x45\xdf\xa3", b"MAC ", b"wvpk"] {
        if buf.starts_with(magic) {
            return Ok(None);
        }
    }
    if buf.len() >= 8 && &buf[4..8] == b"ftyp" {
        return Ok(None);
    }
    // MPEG audio: a valid frame header followed by another one (or the end of the file). With
    // an ID3v2 tag, the first frame may follow some junk or zero padding.
    let scan = if first_ver.is_some() { SCAN } else { 1 };
    for i in 0..scan.min(buf.len()) {
        if let Some(fl) = mpeg_frame_len(&buf[i..]) {
            let j = i + fl;
            if j + 4 <= buf.len() {
                if mpeg_frame_len(&buf[j..]).is_some()
                    && (buf[j + 1] & 0xfe) == (buf[i + 1] & 0xfe)
                {
                    return Ok(Some(Kind::Mp3));
                }
            }
            else if at_eof {
                return Ok(Some(Kind::Mp3));
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------------------------
// FLAC

const FLAC_STREAMINFO: u8 = 0;
const FLAC_PADDING: u8 = 1;
const FLAC_VORBIS_COMMENT: u8 = 4;
const FLAC_MAX_BLOCK: usize = (1 << 24) - 1;

/// A metadata block. Padding blocks keep only their length (`data` is empty).
#[derive(Clone, Debug, PartialEq)]
struct FBlock {
    kind: u8,
    len: u32,
    data: Vec<u8>,
}

impl FBlock {
    fn new(kind: u8, data: Vec<u8>) -> FBlock {
        FBlock { kind, len: data.len() as u32, data }
    }
    fn padding(len: usize) -> FBlock {
        FBlock { kind: FLAC_PADDING, len: len as u32, data: Vec::new() }
    }
    fn size(&self) -> u64 {
        4 + u64::from(self.len)
    }
}

struct FlacMeta {
    blocks: Vec<FBlock>,
    /// File offset of each block's header.
    offsets: Vec<u64>,
    /// Offset of the first audio frame.
    audio_off: u64,
}

fn read_flac_meta<R: Read + Seek>(r: &mut R, prefix: u64) -> Res<FlacMeta> {
    let file_len = r.seek(SeekFrom::End(0)).map_err(ioerr("seek"))?;
    r.seek(SeekFrom::Start(prefix)).map_err(ioerr("seek"))?;
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).map_err(ioerr("read"))?;
    if &magic != b"fLaC" {
        return Err("not a FLAC file".into());
    }
    let mut pos = prefix + 4;
    let mut blocks = Vec::new();
    let mut offsets = Vec::new();
    loop {
        let mut h = [0u8; 4];
        r.read_exact(&mut h).map_err(|_| "FLAC metadata is truncated".to_string())?;
        let last = h[0] & 0x80 != 0;
        let kind = h[0] & 0x7f;
        let len = u32::from_be_bytes([0, h[1], h[2], h[3]]);
        if kind == 127 {
            return Err("invalid FLAC metadata block".into());
        }
        if pos + 4 + u64::from(len) > file_len {
            return Err("FLAC metadata is truncated".into());
        }
        offsets.push(pos);
        if kind == FLAC_PADDING {
            r.seek(SeekFrom::Current(i64::from(len))).map_err(ioerr("seek"))?;
            blocks.push(FBlock::padding(len as usize));
        }
        else {
            let mut d = vec![0u8; len as usize];
            r.read_exact(&mut d).map_err(ioerr("read"))?;
            blocks.push(FBlock::new(kind, d));
        }
        pos += 4 + u64::from(len);
        if last {
            break;
        }
        if blocks.len() > 100_000 {
            return Err("too many FLAC metadata blocks".into());
        }
    }
    if blocks[0].kind != FLAC_STREAMINFO || blocks[0].len != 34 {
        return Err("FLAC file does not start with STREAMINFO".into());
    }
    Ok(FlacMeta { blocks, offsets, audio_off: pos })
}

/// Serialises blocks (setting the last-block flag on the final one).
fn flac_blocks_bytes(blocks: &[FBlock]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        let last = if i + 1 == blocks.len() { 0x80 } else { 0 };
        out.push(b.kind | last);
        out.extend_from_slice(&b.len.to_be_bytes()[1..]);
        if b.kind == FLAC_PADDING {
            out.resize(out.len() + b.len as usize, 0);
        }
        else {
            out.extend_from_slice(&b.data);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
struct Vc {
    vendor: Vec<u8>,
    comments: Vec<Vec<u8>>,
}

fn parse_vc(d: &[u8]) -> Res<Vc> {
    let bad = || "malformed VORBIS_COMMENT block".to_string();
    let mut pos = 0usize;
    let mut take = |n: usize| -> Res<&[u8]> {
        let s = d.get(pos..pos.checked_add(n).ok_or_else(bad)?).ok_or_else(bad)?;
        pos += n;
        Ok(s)
    };
    let u32le = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
    let vlen = u32le(take(4)?);
    let vendor = take(vlen)?.to_vec();
    let n = u32le(take(4)?);
    let mut comments = Vec::new();
    for _ in 0..n {
        let l = u32le(take(4)?);
        comments.push(take(l)?.to_vec());
    }
    Ok(Vc { vendor, comments })
}

fn vc_bytes(vc: &Vc) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(vc.vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(&vc.vendor);
    out.extend_from_slice(&(vc.comments.len() as u32).to_le_bytes());
    for c in &vc.comments {
        out.extend_from_slice(&(c.len() as u32).to_le_bytes());
        out.extend_from_slice(c);
    }
    out
}

/// Canonical key of a "KEY=value" comment ("" if it has no '=').
fn comment_key(c: &[u8]) -> String {
    match c.iter().position(|&b| b == b'=') {
        Some(eq) => canonical_key(&String::from_utf8_lossy(&c[..eq])),
        None => String::new(),
    }
}

/// Applies the edits to the comments of all VORBIS_COMMENT blocks (`vcs` is not empty). New
/// values go where the first old value of the key was in the first block, else at the end.
fn apply_vc_edits(vcs: &mut [Vc], edits: &[Edit]) {
    // Editing only the total must not leave a total behind in an old "n/total" number.
    for (num, total) in [("TRACKNUMBER", "TRACKTOTAL"), ("DISCNUMBER", "DISCTOTAL")] {
        if find_edit(edits, total).is_none() || find_edit(edits, num).is_some() {
            continue;
        }
        for vc in vcs.iter_mut() {
            let old = std::mem::take(&mut vc.comments);
            for c in old {
                if comment_key(&c) == num {
                    let eq = c.iter().position(|&b| b == b'=').unwrap_or(0);
                    if let Some(sl) = c[eq + 1..].iter().position(|&b| b == b'/') {
                        let n = String::from_utf8_lossy(&c[eq + 1..eq + 1 + sl]).trim().to_string();
                        if !n.is_empty() {
                            let mut nc = c[..=eq].to_vec();
                            nc.extend_from_slice(n.as_bytes());
                            vc.comments.push(nc);
                        }
                        continue;
                    }
                }
                vc.comments.push(c);
            }
        }
    }
    for e in edits {
        let new: Vec<Vec<u8>> = e.values.iter().map(|v| format!("{}={v}", e.key).into_bytes()).collect();
        for (i, vc) in vcs.iter_mut().enumerate() {
            let mut out = Vec::new();
            let mut inserted = i != 0;
            for c in vc.comments.drain(..) {
                if comment_key(&c) == e.key {
                    if !inserted {
                        out.extend(new.iter().cloned());
                        inserted = true;
                    }
                }
                else {
                    out.push(c);
                }
            }
            if !inserted {
                out.extend(new.iter().cloned());
            }
            vc.comments = out;
        }
    }
}

fn write_flac(f: &mut File, real: &Path, prefix: u64, edits: &[Edit]) -> Res<()> {
    let meta = read_flac_meta(f, prefix)?;
    let file_len = f.metadata().map_err(ioerr("stat"))?.len();
    let vc_idx: Vec<usize> = (0..meta.blocks.len()).filter(|&i| meta.blocks[i].kind == FLAC_VORBIS_COMMENT).collect();
    let mut vcs = vc_idx.iter().map(|&i| parse_vc(&meta.blocks[i].data)).collect::<Res<Vec<Vc>>>()?;
    let created = vcs.is_empty();
    if created {
        vcs.push(Vc { vendor: b"foolin2000".to_vec(), comments: Vec::new() });
    }
    let old_vcs = vcs.clone();
    apply_vc_edits(&mut vcs, edits);
    if vcs == old_vcs {
        return Ok(()); // nothing changes
    }
    let new_data: Vec<Vec<u8>> = vcs.iter().map(vc_bytes).collect();
    if new_data.iter().any(|d| d.len() > FLAC_MAX_BLOCK) {
        return Err("tags too large for a FLAC metadata block".into());
    }

    // In place: the edited block replaces a run of blocks made of the (first) VORBIS_COMMENT
    // block and the PADDING blocks around it (or, with no VORBIS_COMMENT, a run of PADDING
    // blocks), if it fits exactly or leaves room for a PADDING block. Any further
    // VORBIS_COMMENT blocks must stay unchanged.
    let others_same = vc_idx.iter().skip(1).zip(new_data.iter().skip(1)).all(|(&i, d)| meta.blocks[i].data == *d);
    if others_same {
        let is_run = |i: usize| meta.blocks[i].kind == FLAC_PADDING || (!created && i == vc_idx[0]);
        let mut seeds: Vec<usize> = if created {
            (1..meta.blocks.len()).filter(|&i| meta.blocks[i].kind == FLAC_PADDING).collect()
        }
        else {
            vec![vc_idx[0]]
        };
        seeds.dedup();
        let vsize = 4 + new_data[0].len() as u64;
        for s in seeds {
            let mut a = s;
            while a > 1 && is_run(a - 1) {
                a -= 1;
            }
            let mut b = s;
            while b + 1 < meta.blocks.len() && is_run(b + 1) {
                b += 1;
            }
            let region: u64 = meta.blocks[a..=b].iter().map(FBlock::size).sum();
            if vsize != region && vsize + 4 > region {
                continue;
            }
            let mut blocks: Vec<FBlock> = meta.blocks[..a].to_vec();
            blocks.push(FBlock::new(FLAC_VORBIS_COMMENT, new_data[0].clone()));
            if vsize < region {
                blocks.push(FBlock::padding((region - vsize - 4) as usize));
            }
            blocks.extend_from_slice(&meta.blocks[b + 1..]);
            let mut image = b"fLaC".to_vec();
            image.extend(flac_blocks_bytes(&blocks));
            // Check the new metadata before writing anything.
            let check = read_flac_meta(&mut io::Cursor::new(&image), 0)?;
            if check.blocks != blocks || check.audio_off + prefix != meta.audio_off {
                return Err("internal error: new FLAC metadata does not verify".into());
            }
            let start = (meta.offsets[a] - prefix) as usize;
            let region_bytes = image[start..start + region as usize].to_vec();
            return write_in_place(f, &[(meta.offsets[a], region_bytes)]);
        }
    }

    // Rewrite: all blocks in their order (VORBIS_COMMENT created after STREAMINFO), old padding
    // replaced by one PADDING block right after the (first) VORBIS_COMMENT block, so that later
    // edits can be made in place.
    let mut blocks = Vec::new();
    let mut vi = 0;
    for (i, b) in meta.blocks.iter().enumerate() {
        match b.kind {
            FLAC_PADDING => {}
            FLAC_VORBIS_COMMENT => {
                blocks.push(FBlock::new(FLAC_VORBIS_COMMENT, new_data[vi].clone()));
                if vi == 0 {
                    blocks.push(FBlock::padding(NEW_PADDING));
                }
                vi += 1;
            }
            _ => blocks.push(b.clone()),
        }
        if i == 0 && created {
            blocks.push(FBlock::new(FLAC_VORBIS_COMMENT, new_data[0].clone()));
            blocks.push(FBlock::padding(NEW_PADDING));
        }
    }
    let mut image = b"fLaC".to_vec();
    image.extend(flac_blocks_bytes(&blocks));
    let audio_len = file_len - meta.audio_off;
    let new_audio_off = prefix + image.len() as u64;
    replace_file(
        real,
        f,
        |orig, w| {
            copy_range(orig, 0, prefix, w)?;
            w.write_all(&image).map_err(ioerr("write"))?;
            copy_range(orig, meta.audio_off, audio_len, w)
        },
        |orig, tmp| {
            let len = tmp.metadata().map_err(ioerr("stat"))?.len();
            if len != new_audio_off + audio_len {
                return Err("verify: new file has the wrong size".into());
            }
            compare_range(orig, 0, tmp, 0, prefix)?;
            let check = read_flac_meta(tmp, prefix)?;
            if check.blocks != blocks || check.audio_off != new_audio_off {
                return Err("verify: new FLAC metadata differs from what was intended".into());
            }
            compare_range(orig, meta.audio_off, tmp, new_audio_off, audio_len)
        },
    )
}

// ---------------------------------------------------------------------------------------------
// ID3v2

#[derive(Clone, Debug, PartialEq)]
struct Frame {
    id: String,
    /// Frame flags (unused in ID3v2.2).
    flags: [u8; 2],
    /// Frame contents as stored in the tag (tag-level unsynchronisation removed).
    data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
struct Id3 {
    /// Major version: 2, 3 or 4.
    ver: u8,
    frames: Vec<Frame>,
}

/// Removes unsynchronisation (0xFF 0x00 -> 0xFF).
fn deunsync(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len());
    let mut i = 0;
    while i < d.len() {
        out.push(d[i]);
        if d[i] == 0xff && d.get(i + 1) == Some(&0) {
            i += 1;
        }
        i += 1;
    }
    out
}

fn valid_frame_id(b: &[u8]) -> bool {
    b.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// Parses a complete ID3v2 tag (starting with its 10-byte header).
fn parse_id3(tag: &[u8]) -> Res<Id3> {
    let total = id3_total_size(tag).ok_or("invalid ID3v2 header")? as usize;
    if tag.len() < total {
        return Err("ID3v2 tag is truncated".into());
    }
    let ver = tag[3];
    let flags = tag[5];
    let size = syncsafe(&tag[6..10]) as usize;
    let unsync = flags & 0x80 != 0;
    let mut body = tag[10..10 + size].to_vec();
    match ver {
        2 => {
            if flags & 0x40 != 0 {
                return Err("compressed ID3v2.2 tags are not supported".into());
            }
        }
        3 | 4 => {}
        _ => return Err(format!("unsupported ID3v2 version 2.{ver}")),
    }
    if unsync && ver < 4 {
        body = deunsync(&body);
    }
    let mut pos = 0usize;
    if ver >= 3 && flags & 0x40 != 0 {
        if body.len() < 4 {
            return Err("ID3v2 extended header is truncated".into());
        }
        let ext = if ver == 3 {
            4 + u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize
        }
        else {
            syncsafe(&body[0..4]) as usize
        };
        if ext > body.len() {
            return Err("ID3v2 extended header is truncated".into());
        }
        pos = ext;
    }
    let (idlen, hlen) = if ver == 2 { (3, 6) } else { (4, 10) };
    let mut frames = Vec::new();
    while pos + hlen <= body.len() {
        let id = &body[pos..pos + idlen];
        if id[0] == 0 || !valid_frame_id(id) {
            break; // padding (or junk after the frames)
        }
        let sz_bytes = &body[pos + idlen..pos + idlen + if ver == 2 { 3 } else { 4 }];
        let plain = sz_bytes.iter().fold(0usize, |a, &b| (a << 8) | usize::from(b));
        let fsize = if ver == 4 && sz_bytes.iter().all(|b| b & 0x80 == 0) {
            // Some writers put plain sizes in v2.4 frames: use whichever lands on a valid place.
            let ok = |sz: usize| {
                let next = pos + hlen + sz;
                next <= body.len()
                    && (next + idlen > body.len() || body[next] == 0 || valid_frame_id(&body[next..next + idlen]))
            };
            let ss = syncsafe(sz_bytes) as usize;
            if !ok(ss) && ok(plain) { plain } else { ss }
        }
        else {
            plain
        };
        if pos + hlen + fsize > body.len() {
            return Err(format!("ID3v2 frame {} overruns the tag", String::from_utf8_lossy(id)));
        }
        let fflags = if ver == 2 { [0, 0] } else { [body[pos + 8], body[pos + 9]] };
        let raw = &body[pos + hlen..pos + hlen + fsize];
        // In v2.4 the header flag means every frame is unsynchronised; frames that do not say
        // so themselves are stored without it (the new tag has no unsynchronisation).
        let data = if ver == 4 && unsync && fflags[1] & 0x02 == 0 { deunsync(raw) } else { raw.to_vec() };
        frames.push(Frame { id: String::from_utf8_lossy(id).into_owned(), flags: fflags, data });
        pos += hlen + fsize;
    }
    Ok(Id3 { ver, frames })
}

fn id3_frames_bytes(t: &Id3) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    for fr in &t.frames {
        let n = fr.data.len();
        out.extend_from_slice(fr.id.as_bytes());
        match t.ver {
            2 => {
                if n >= 1 << 24 {
                    return Err("ID3v2 frame too large".into());
                }
                out.extend_from_slice(&(n as u32).to_be_bytes()[1..]);
            }
            3 => {
                out.extend_from_slice(&(n as u32).to_be_bytes());
                out.extend_from_slice(&fr.flags);
            }
            _ => {
                if n >= 1 << 28 {
                    return Err("ID3v2 frame too large".into());
                }
                out.extend_from_slice(&to_syncsafe(n as u32));
                out.extend_from_slice(&fr.flags);
            }
        }
        out.extend_from_slice(&fr.data);
    }
    Ok(out)
}

/// Serialises a tag (no unsynchronisation, extended header or footer), padded to exactly
/// `total` bytes if given (None if it does not fit), else with `NEW_PADDING` bytes of padding.
fn id3_bytes(t: &Id3, total: Option<usize>) -> Res<Option<Vec<u8>>> {
    let frames = id3_frames_bytes(t)?;
    let total = match total {
        Some(n) if frames.len() + 10 > n => return Ok(None),
        Some(n) => n,
        None => frames.len() + 10 + NEW_PADDING,
    };
    if total - 10 >= 1 << 28 {
        return Err("ID3v2 tag too large".into());
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"ID3");
    out.extend_from_slice(&[t.ver, 0, 0]);
    out.extend_from_slice(&to_syncsafe((total - 10) as u32));
    out.extend_from_slice(&frames);
    out.resize(total, 0);
    Ok(Some(out))
}

/// The frame contents with frame-level grouping byte, data length indicator and
/// unsynchronisation undone; None if compressed or encrypted.
fn frame_payload(ver: u8, fr: &Frame) -> Option<Vec<u8>> {
    let f = fr.flags[1];
    let mut d = fr.data.as_slice();
    match ver {
        3 => {
            if f & 0xc0 != 0 {
                return None;
            }
            if f & 0x20 != 0 {
                d = d.get(1..)?;
            }
        }
        4 => {
            if f & 0x0c != 0 {
                return None;
            }
            if f & 0x40 != 0 {
                d = d.get(1..)?;
            }
            if f & 0x01 != 0 {
                d = d.get(4..)?;
            }
            if f & 0x02 != 0 {
                return Some(deunsync(d));
            }
        }
        _ => {}
    }
    Some(d.to_vec())
}

fn term_len(enc: u8) -> usize {
    if enc == 1 || enc == 2 { 2 } else { 1 }
}

/// Splits off the first terminated string: (string bytes, rest after the terminator).
fn split_first(enc: u8, d: &[u8]) -> (&[u8], &[u8]) {
    if term_len(enc) == 1 {
        match d.iter().position(|&b| b == 0) {
            Some(i) => (&d[..i], &d[i + 1..]),
            None => (d, &[]),
        }
    }
    else {
        let mut i = 0;
        while i + 1 < d.len() {
            if d[i] == 0 && d[i + 1] == 0 {
                return (&d[..i], &d[i + 2..]);
            }
            i += 2;
        }
        (d, &[])
    }
}

/// Decodes one string. `be` carries the UTF-16 byte order between strings.
fn decode_str(enc: u8, d: &[u8], be: &mut bool) -> String {
    match enc {
        0 => d.iter().map(|&b| char::from(b)).collect(),
        3 => String::from_utf8_lossy(d).into_owned(),
        _ => {
            let mut d = d;
            if enc == 2 {
                *be = true;
            }
            else if d.len() >= 2 && d[..2] == [0xff, 0xfe] {
                *be = false;
                d = &d[2..];
            }
            else if d.len() >= 2 && d[..2] == [0xfe, 0xff] {
                *be = true;
                d = &d[2..];
            }
            let units: Vec<u16> = d
                .chunks_exact(2)
                .map(|c| if *be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
                .collect();
            String::from_utf16_lossy(&units)
        }
    }
}

/// Decodes all (terminator-separated) strings.
fn decode_strings(enc: u8, mut d: &[u8]) -> Vec<String> {
    let mut be = false;
    let mut out = Vec::new();
    while !d.is_empty() {
        let (s, rest) = split_first(enc, d);
        out.push(decode_str(enc, s, &mut be));
        d = rest;
    }
    out
}

/// Values of a text information frame.
fn text_values(ver: u8, fr: &Frame) -> Option<Vec<String>> {
    let p = frame_payload(ver, fr)?;
    let (&enc, rest) = p.split_first()?;
    Some(decode_strings(enc, rest))
}

/// (description, values) of a TXXX frame, or (description, text) of a COMM frame.
fn described(ver: u8, fr: &Frame, comm: bool) -> Option<(String, Vec<String>)> {
    let p = frame_payload(ver, fr)?;
    let (&enc, mut rest) = p.split_first()?;
    if comm {
        rest = rest.get(3..)?;
    }
    let (desc, rest) = split_first(enc, rest);
    let mut be = false;
    let desc = decode_str(enc, desc, &mut be);
    Some((desc, decode_strings(enc, rest)))
}

/// Encodes strings for a frame of the given version: (encoding byte, encoded strings with BOMs).
fn encode_strings(ver: u8, strs: &[&str]) -> (u8, Vec<Vec<u8>>) {
    if ver == 4 {
        return (3, strs.iter().map(|s| s.as_bytes().to_vec()).collect());
    }
    if strs.iter().all(|s| s.chars().all(|c| u32::from(c) <= 0xff)) {
        return (0, strs.iter().map(|s| s.chars().map(|c| c as u8).collect()).collect());
    }
    let enc = strs
        .iter()
        .map(|s| {
            let mut v = vec![0xff, 0xfe];
            for u in s.encode_utf16() {
                v.extend_from_slice(&u.to_le_bytes());
            }
            v
        })
        .collect();
    (1, enc)
}

/// Joins multiple values: null-separated in v2.4, " / " before.
fn join_values(ver: u8, values: &[String]) -> Vec<String> {
    if ver == 4 { values.to_vec() } else { vec![values.join(" / ")] }
}

fn text_frame(ver: u8, id: &str, values: &[String]) -> Frame {
    let vals = join_values(ver, values);
    let refs: Vec<&str> = vals.iter().map(String::as_str).collect();
    let (enc, strs) = encode_strings(ver, &refs);
    let mut data = vec![enc];
    for (i, s) in strs.iter().enumerate() {
        if i > 0 {
            data.extend(std::iter::repeat_n(0u8, term_len(enc)));
        }
        data.extend_from_slice(s);
    }
    Frame { id: frame_id(ver, id).to_string(), flags: [0, 0], data }
}

/// TXXX (description + values) or COMM (language "eng", empty description, text).
fn described_frame(ver: u8, comm: bool, desc: &str, values: &[String]) -> Frame {
    let vals = if comm { vec![values.join("\n")] } else { join_values(ver, values) };
    let mut refs: Vec<&str> = vec![desc];
    refs.extend(vals.iter().map(String::as_str));
    let (enc, strs) = encode_strings(ver, &refs);
    let mut data = vec![enc];
    if comm {
        data.extend_from_slice(b"eng");
    }
    // Description, terminator, then the value(s), separated by terminators.
    for (i, s) in strs.iter().enumerate() {
        if i > 0 {
            data.extend(std::iter::repeat_n(0u8, term_len(enc)));
        }
        data.extend_from_slice(s);
    }
    let id = if comm { "COMM" } else { "TXXX" };
    Frame { id: frame_id(ver, id).to_string(), flags: [0, 0], data }
}

/// The frame ID for the given version (v2.3/v2.4 names are mapped to v2.2 names).
fn frame_id(ver: u8, id: &str) -> &str {
    if ver != 2 {
        return id;
    }
    const V22: &[(&str, &str)] = &[
        ("TIT2", "TT2"),
        ("TPE1", "TP1"),
        ("TPE2", "TP2"),
        ("TALB", "TAL"),
        ("TCON", "TCO"),
        ("TCOM", "TCM"),
        ("TBPM", "TBP"),
        ("TCOP", "TCR"),
        ("TENC", "TEN"),
        ("TEXT", "TXT"),
        ("TPE3", "TP3"),
        ("TIT1", "TT1"),
        ("TIT3", "TT3"),
        ("TSRC", "TRC"),
        ("TMED", "TMT"),
        ("TRCK", "TRK"),
        ("TPOS", "TPA"),
        ("TYER", "TYE"),
        ("TDAT", "TDA"),
        ("TIME", "TIM"),
        ("TRDA", "TRD"),
        ("COMM", "COM"),
        ("TXXX", "TXX"),
    ];
    V22.iter().find(|(a, _)| *a == id).map_or(id, |(_, b)| b)
}

/// Keys stored in standard text frames (v2.3/v2.4 IDs).
const KEY_FRAMES: &[(&str, &str)] = &[
    ("TITLE", "TIT2"),
    ("ARTIST", "TPE1"),
    ("ALBUMARTIST", "TPE2"),
    ("ALBUM", "TALB"),
    ("GENRE", "TCON"),
    ("COMPOSER", "TCOM"),
    ("BPM", "TBPM"),
    ("COPYRIGHT", "TCOP"),
    ("ENCODEDBY", "TENC"),
    ("LYRICIST", "TEXT"),
    ("CONDUCTOR", "TPE3"),
    ("GROUPING", "TIT1"),
    ("SUBTITLE", "TIT3"),
    ("ISRC", "TSRC"),
    ("MEDIA", "TMED"),
];

/// Replaces the frames matching `pred` by `new`, placed where the first match was (else at
/// the end).
fn replace_frames(frames: &mut Vec<Frame>, pred: impl Fn(&Frame) -> bool, new: Vec<Frame>) {
    let at = frames.iter().position(&pred);
    frames.retain(|f| !pred(f));
    let at = at.map_or(frames.len(), |a| a.min(frames.len()));
    frames.splice(at..at, new);
}

/// Date frames for v2.2/v2.3: year (and DDMM if the date is YYYY-MM-DD...).
fn old_date_frames(ver: u8, values: &[String]) -> Vec<Frame> {
    let Some(v) = values.first() else { return Vec::new() };
    let v = v.trim();
    let b = v.as_bytes();
    let digits = |r: std::ops::Range<usize>| b.get(r).is_some_and(|s| s.iter().all(u8::is_ascii_digit));
    if !digits(0..4) {
        return vec![text_frame(ver, "TYER", &[v.to_string()])];
    }
    let mut out = vec![text_frame(ver, "TYER", &[v[..4].to_string()])];
    if b.len() >= 10 && b[4] == b'-' && b[7] == b'-' && digits(5..7) && digits(8..10) {
        out.push(text_frame(ver, "TDAT", &[format!("{}{}", &v[8..10], &v[5..7])]));
    }
    out
}

fn apply_id3_edits(t: &mut Id3, edits: &[Edit]) {
    let ver = t.ver;
    let is = |fr: &Frame, id: &str| fr.id == frame_id(ver, id);
    let txxx_key = |fr: &Frame| -> Option<String> {
        if fr.id == frame_id(ver, "TXXX") { described(ver, fr, false).map(|(d, _)| canonical_key(&d)) } else { None }
    };
    for (num, total, id) in [("TRACKNUMBER", "TRACKTOTAL", "TRCK"), ("DISCNUMBER", "DISCTOTAL", "TPOS")] {
        let (en, et) = (find_edit(edits, num), find_edit(edits, total));
        if en.is_none() && et.is_none() {
            continue;
        }
        let old = t
            .frames
            .iter()
            .find(|f| is(f, id))
            .and_then(|f| text_values(ver, f))
            .and_then(|v| v.into_iter().next())
            .unwrap_or_default();
        let (mut n, mut tt) = split_slash(&old);
        if let Some(e) = en {
            let (a, b) = split_slash(e.values.first().map_or("", String::as_str));
            n = a;
            if et.is_none() && !b.is_empty() {
                tt = b;
            }
        }
        if let Some(e) = et {
            tt = e.values.first().map_or("", String::as_str).trim().to_string();
        }
        let text = match (n.is_empty(), tt.is_empty()) {
            (true, true) => None,
            (_, true) => Some(n),
            _ => Some(format!("{n}/{tt}")),
        };
        let new = text.map(|s| vec![text_frame(ver, id, &[s])]).unwrap_or_default();
        replace_frames(
            &mut t.frames,
            |f| {
                is(f, id)
                    || txxx_key(f).is_some_and(|k| (k == num && en.is_some()) || (k == total && et.is_some()))
            },
            new,
        );
    }
    for e in edits {
        let k = e.key.as_str();
        let has = !e.values.is_empty();
        match k {
            "TRACKNUMBER" | "TRACKTOTAL" | "DISCNUMBER" | "DISCTOTAL" => {}
            "DATE" => {
                let new = if !has {
                    Vec::new()
                }
                else if ver == 4 {
                    vec![text_frame(ver, "TDRC", &e.values)]
                }
                else {
                    old_date_frames(ver, &e.values)
                };
                let ids = ["TDRC", "TYER", "TDAT", "TIME", "TRDA"];
                replace_frames(&mut t.frames, |f| ids.iter().any(|i| is(f, i)) || txxx_key(f).as_deref() == Some(k), new);
            }
            "COMMENT" => {
                let new = if has { vec![described_frame(ver, true, "", &e.values)] } else { Vec::new() };
                replace_frames(
                    &mut t.frames,
                    |f| {
                        (is(f, "COMM") && described(ver, f, true).is_some_and(|(d, _)| d.is_empty()))
                            || txxx_key(f).as_deref() == Some(k)
                    },
                    new,
                );
            }
            _ => {
                let std_id = KEY_FRAMES.iter().find(|(key, _)| *key == k).map(|(_, id)| *id);
                let new = match (has, std_id) {
                    (false, _) => Vec::new(),
                    (true, Some(id)) => vec![text_frame(ver, id, &e.values)],
                    (true, None) => vec![described_frame(ver, false, k, &e.values)],
                };
                replace_frames(
                    &mut t.frames,
                    |f| std_id.is_some_and(|id| is(f, id)) || txxx_key(f).as_deref() == Some(k),
                    new,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// ID3v1

/// Updates an existing ID3v1/v1.1 tag: title, artist, album, year, comment and track number
/// (Latin-1, truncated; characters outside Latin-1 become '?'). The genre byte is kept.
fn update_v1(old: &[u8; 128], edits: &[Edit]) -> [u8; 128] {
    let mut t = *old;
    let put = |t: &mut [u8; 128], range: std::ops::Range<usize>, s: &str| {
        let bytes: Vec<u8> = s.chars().map(|c| if u32::from(c) <= 0xff { c as u8 } else { b'?' }).collect();
        for (i, slot) in t[range.clone()].iter_mut().enumerate() {
            *slot = bytes.get(i).copied().unwrap_or(0);
        }
    };
    let joined = |e: &Edit| e.values.join(" / ");
    for (key, range) in [("TITLE", 3..33), ("ARTIST", 33..63), ("ALBUM", 63..93)] {
        if let Some(e) = find_edit(edits, key) {
            put(&mut t, range, &joined(e));
        }
    }
    if let Some(e) = find_edit(edits, "DATE") {
        let y: String = e.values.first().map_or("", |v| v.trim()).chars().take(4).collect();
        put(&mut t, 93..97, &y);
    }
    let v11 = t[125] == 0;
    if let Some(e) = find_edit(edits, "TRACKNUMBER") {
        let n = e.values.first().map(|v| split_slash(v).0).and_then(|n| n.parse::<u8>().ok()).unwrap_or(0);
        if n != 0 {
            if !v11 {
                t[125] = 0; // the comment shrinks to 28 bytes
            }
            t[126] = n;
        }
        else if v11 {
            t[126] = 0;
        }
    }
    if let Some(e) = find_edit(edits, "COMMENT") {
        if t[125] == 0 && t[126] != 0 {
            put(&mut t, 97..125, &e.values.join("\n"));
        }
        else {
            put(&mut t, 97..127, &e.values.join("\n"));
        }
    }
    t
}

// ---------------------------------------------------------------------------------------------
// MP3

fn write_mp3(f: &mut File, real: &Path, edits: &[Edit]) -> Res<()> {
    let len = f.metadata().map_err(ioerr("stat"))?.len();
    let mut h = [0u8; 10];
    let n = read_at(f, 0, &mut h).map_err(ioerr("read"))?;
    let (old_total, mut tag) = match id3_total_size(&h[..n]) {
        Some(total) => {
            if total > len {
                return Err("ID3v2 tag is truncated".into());
            }
            let bytes = read_exact_at(f, 0, total as usize)?;
            (total, parse_id3(&bytes)?)
        }
        None => (0, Id3 { ver: 4, frames: Vec::new() }),
    };
    let v1: Option<[u8; 128]> = if len >= old_total + 128 {
        let b = read_exact_at(f, len - 128, 128)?;
        if b.starts_with(b"TAG") { Some(b.try_into().unwrap()) } else { None }
    }
    else {
        None
    };
    let old_frames = tag.frames.clone();
    apply_id3_edits(&mut tag, edits);
    let new_v1 = v1.map(|b| update_v1(&b, edits));
    if tag.frames == old_frames && new_v1 == v1 {
        return Ok(()); // nothing changes
    }
    let v1len = if v1.is_some() { 128 } else { 0 };
    let payload_len = len - old_total - v1len;

    if old_total > 0
        && let Some(bytes) = id3_bytes(&tag, Some(old_total as usize))?
    {
        if parse_id3(&bytes)? != tag {
            return Err("internal error: new ID3v2 tag does not verify".into());
        }
        let mut parts = vec![(0u64, bytes)];
        if let (Some(old), Some(new)) = (v1, new_v1)
            && old != new
        {
            parts.push((len - 128, new.to_vec()));
        }
        return write_in_place(f, &parts);
    }

    let bytes = id3_bytes(&tag, None)?.ok_or("internal error")?;
    if parse_id3(&bytes)? != tag {
        return Err("internal error: new ID3v2 tag does not verify".into());
    }
    let new_total = bytes.len() as u64;
    replace_file(
        real,
        f,
        |orig, w| {
            w.write_all(&bytes).map_err(ioerr("write"))?;
            copy_range(orig, old_total, payload_len, w)?;
            if let Some(v) = &new_v1 {
                w.write_all(v).map_err(ioerr("write"))?;
            }
            Ok(())
        },
        |orig, tmp| {
            let tlen = tmp.metadata().map_err(ioerr("stat"))?.len();
            if tlen != new_total + payload_len + v1len {
                return Err("verify: new file has the wrong size".into());
            }
            let head = read_exact_at(tmp, 0, 10)?;
            if id3_total_size(&head) != Some(new_total) {
                return Err("verify: new ID3v2 header is wrong".into());
            }
            if parse_id3(&read_exact_at(tmp, 0, new_total as usize)?)? != tag {
                return Err("verify: new ID3v2 tag differs from what was intended".into());
            }
            compare_range(orig, old_total, tmp, new_total, payload_len)?;
            if let Some(v) = &new_v1
                && read_exact_at(tmp, tlen - 128, 128)? != v
            {
                return Err("verify: new ID3v1 tag differs from what was intended".into());
            }
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    const REAL_DIR: &str = "/tmp/claude-1000/s/080396266989/scratchpad/tagtest";

    fn tdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("foolin-tagwrite-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ed(k: &str, v: &[&str]) -> (String, Vec<String>) {
        (k.to_string(), v.iter().map(|s| s.to_string()).collect())
    }

    fn last_path() -> u8 {
        LAST_PATH.with(|c| c.get())
    }

    fn dir_names(d: &Path) -> Vec<OsString> {
        let mut v: Vec<OsString> = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name()).collect();
        v.sort();
        v
    }

    fn values(tags: &fdecode::Tags, key: &str) -> Vec<String> {
        tags.fields.iter().filter(|(k, _)| k == key).map(|(_, v)| v.clone()).collect()
    }

    /// FNV-1a over the decoded samples (None if the file cannot be decoded).
    fn audio_hash(p: &Path) -> Option<(u64, u64)> {
        let mut d = fdecode::Decoder::open(p).ok()?;
        let mut h = 0xcbf29ce484222325u64;
        let mut n = 0u64;
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let k = d.read(&mut buf).ok()?;
            if k == 0 {
                break;
            }
            for s in &buf {
                for b in s.to_bits().to_le_bytes() {
                    h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
            }
            n += buf.len() as u64;
        }
        Some((h, n))
    }

    // --- synthetic FLAC ---

    fn crc8(d: &[u8]) -> u8 {
        let mut c = 0u8;
        for &b in d {
            c ^= b;
            for _ in 0..8 {
                c = if c & 0x80 != 0 { (c << 1) ^ 0x07 } else { c << 1 };
            }
        }
        c
    }

    fn crc16(d: &[u8]) -> u16 {
        let mut c = 0u16;
        for &b in d {
            c ^= u16::from(b) << 8;
            for _ in 0..8 {
                c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
            }
        }
        c
    }

    /// A 16-bit stereo 44.1 kHz FLAC with verbatim subframes, with the given metadata blocks
    /// after STREAMINFO.
    fn synth_flac(extra: Vec<FBlock>) -> Vec<u8> {
        let total = 4096 * 3 + 1000;
        let samples: Vec<i16> = (0..total * 2).map(|i| ((i * 37 % 2000) as i16) - 1000).collect();
        let mut si = Vec::new();
        si.extend_from_slice(&4096u16.to_be_bytes());
        si.extend_from_slice(&4096u16.to_be_bytes());
        si.extend_from_slice(&[0; 6]);
        let packed: u64 = (44100u64 << 44) | (1 << 41) | (15 << 36) | total as u64;
        si.extend_from_slice(&packed.to_be_bytes());
        si.extend_from_slice(&[0; 16]);
        let mut blocks = vec![FBlock::new(FLAC_STREAMINFO, si)];
        blocks.extend(extra);
        let mut out = b"fLaC".to_vec();
        out.extend(flac_blocks_bytes(&blocks));
        for (idx, chunk) in samples.chunks(4096 * 2).enumerate() {
            let n = chunk.len() / 2;
            let bs = if n == 4096 { 0xc } else { 0x7 };
            let mut h = vec![0xff, 0xf8, (bs << 4) | 0x9, 0x18, idx as u8];
            if bs == 7 {
                h.extend_from_slice(&((n - 1) as u16).to_be_bytes());
            }
            h.push(crc8(&h));
            for ch in 0..2 {
                h.push(0x02);
                for i in 0..n {
                    h.extend_from_slice(&chunk[i * 2 + ch].to_be_bytes());
                }
            }
            let c = crc16(&h);
            h.extend_from_slice(&c.to_be_bytes());
            out.extend(h);
        }
        out
    }

    fn vc_block(comments: &[&str]) -> FBlock {
        FBlock::new(
            FLAC_VORBIS_COMMENT,
            vc_bytes(&Vc {
                vendor: b"test vendor".to_vec(),
                comments: comments.iter().map(|c| c.as_bytes().to_vec()).collect(),
            }),
        )
    }

    fn picture_block() -> FBlock {
        let png = b"\x89PNG\r\n\x1a\n fake picture data".to_vec();
        let mut d = Vec::new();
        d.extend_from_slice(&3u32.to_be_bytes());
        d.extend_from_slice(&9u32.to_be_bytes());
        d.extend_from_slice(b"image/png");
        d.extend_from_slice(&0u32.to_be_bytes());
        d.extend_from_slice(&[0; 16]);
        d.extend_from_slice(&(png.len() as u32).to_be_bytes());
        d.extend_from_slice(&png);
        FBlock::new(6, d)
    }

    fn flac_blocks(p: &Path) -> FlacMeta {
        read_flac_meta(&mut File::open(p).unwrap(), 0).unwrap()
    }

    #[test]
    fn flac_in_place_with_padding() {
        let d = tdir("flac-inplace");
        let p = d.join("a.flac");
        let app = FBlock::new(2, b"TESTapplication data".to_vec());
        fs::write(
            &p,
            synth_flac(vec![
                vc_block(&["TITLE=Old", "Artist=Someone", "REPLAYGAIN_TRACK_GAIN=-3.2 dB", "YEAR=1999", "TRACKNUMBER=3/9"]),
                FBlock::padding(2000),
                app.clone(),
                picture_block(),
            ]),
        )
        .unwrap();
        let before_audio = audio_hash(&p).unwrap();
        let before_pic = fdecode::read_picture(&p).unwrap().unwrap();
        let len = fs::metadata(&p).unwrap().len();
        let audio_off = flac_blocks(&p).audio_off;
        write_tags(
            &p,
            &[
                ed("title", &["New ✓ title"]),
                ed("DATE", &["2001-02-03"]),
                ed("TRACKTOTAL", &["12"]),
                ed("GENRE", &["Rock", "Jazz"]),
            ],
        )
        .unwrap();
        assert_eq!(last_path(), 1);
        assert_eq!(fs::metadata(&p).unwrap().len(), len);
        let m = flac_blocks(&p);
        assert_eq!(m.audio_off, audio_off);
        assert!(m.blocks.contains(&app));
        let (_, tags) = fdecode::read_meta(&p).unwrap();
        assert_eq!(values(&tags, "TITLE"), ["New ✓ title"]);
        assert_eq!(values(&tags, "ARTIST"), ["Someone"]);
        assert_eq!(values(&tags, "DATE"), ["2001-02-03"]);
        assert_eq!(values(&tags, "TRACKNUMBER"), ["3"]);
        assert_eq!(values(&tags, "TRACKTOTAL"), ["12"]);
        assert_eq!(values(&tags, "GENRE"), ["Rock", "Jazz"]);
        assert_eq!(values(&tags, "REPLAYGAIN_TRACK_GAIN"), ["-3.2 dB"]);
        assert_eq!(fdecode::read_picture(&p).unwrap().unwrap(), before_pic);
        assert_eq!(audio_hash(&p).unwrap(), before_audio);
        // Untouched comments keep their exact spelling; the vendor string is kept.
        let vc = parse_vc(&m.blocks.iter().find(|b| b.kind == FLAC_VORBIS_COMMENT).unwrap().data).unwrap();
        assert_eq!(vc.vendor, b"test vendor");
        assert!(vc.comments.contains(&b"Artist=Someone".to_vec()));
        assert_eq!(vc.comments[0], b"TITLE=New \xe2\x9c\x93 title");

        // Removing a field.
        write_tags(&p, &[ed("GENRE", &[])]).unwrap();
        assert_eq!(last_path(), 1);
        let (_, tags) = fdecode::read_meta(&p).unwrap();
        assert!(values(&tags, "GENRE").is_empty());
        assert_eq!(values(&tags, "TITLE"), ["New ✓ title"]);
        // No change: nothing written.
        write_tags(&p, &[ed("GENRE", &[])]).unwrap();
        assert_eq!(last_path(), 0);
        assert_eq!(dir_names(&d), [OsString::from("a.flac")]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn flac_rewrite_without_padding() {
        let d = tdir("flac-rewrite");
        let name = OsString::from_vec(b"caf\xe9 \xff name.flac".to_vec()); // not UTF-8
        let p = d.join(&name);
        let app = FBlock::new(2, b"TESTapp".to_vec());
        fs::write(&p, synth_flac(vec![app.clone(), vc_block(&["TITLE=Old", "ALBUM=Keep me"]), picture_block()])).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
        let before_audio = audio_hash(&p).unwrap();
        let before_pic = fdecode::read_picture(&p).unwrap().unwrap();
        write_tags(&p, &[ed("TITLE", &["A much longer title than before"]), ed("FOOLIN_X", &["1"])]).unwrap();
        assert_eq!(last_path(), 2);
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o7777, 0o640);
        assert_eq!(dir_names(&d), [name.clone()]);
        let m = flac_blocks(&p);
        let kinds: Vec<u8> = m.blocks.iter().map(|b| b.kind).collect();
        assert_eq!(kinds, [0, 2, 4, 1, 6]);
        assert_eq!(m.blocks[3].len as usize, NEW_PADDING);
        assert_eq!(m.blocks[1], app);
        let (_, tags) = fdecode::read_meta(&p).unwrap();
        assert_eq!(values(&tags, "TITLE"), ["A much longer title than before"]);
        assert_eq!(values(&tags, "ALBUM"), ["Keep me"]);
        assert_eq!(values(&tags, "FOOLIN_X"), ["1"]);
        assert_eq!(fdecode::read_picture(&p).unwrap().unwrap(), before_pic);
        assert_eq!(audio_hash(&p).unwrap(), before_audio);
        // The next edit fits in the new padding.
        write_tags(&p, &[ed("COMMENT", &["hello"])]).unwrap();
        assert_eq!(last_path(), 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn flac_without_vorbis_comment() {
        let d = tdir("flac-novc");
        let p = d.join("b.flac");
        fs::write(&p, synth_flac(vec![])).unwrap();
        let before_audio = audio_hash(&p).unwrap();
        write_tags(&p, &[ed("ARTIST", &["X"])]).unwrap();
        assert_eq!(last_path(), 2);
        let m = flac_blocks(&p);
        assert_eq!(m.blocks[1].kind, FLAC_VORBIS_COMMENT);
        let (_, tags) = fdecode::read_meta(&p).unwrap();
        assert_eq!(values(&tags, "ARTIST"), ["X"]);
        assert_eq!(audio_hash(&p).unwrap(), before_audio);

        // Created inside existing padding when there is room.
        let p2 = d.join("c.flac");
        fs::write(&p2, synth_flac(vec![FBlock::padding(500)])).unwrap();
        let len = fs::metadata(&p2).unwrap().len();
        write_tags(&p2, &[ed("ARTIST", &["Y"])]).unwrap();
        assert_eq!(last_path(), 1);
        assert_eq!(fs::metadata(&p2).unwrap().len(), len);
        let (_, tags) = fdecode::read_meta(&p2).unwrap();
        assert_eq!(values(&tags, "ARTIST"), ["Y"]);
        assert_eq!(audio_hash(&p2).unwrap(), before_audio);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn failures_leave_original_untouched() {
        let d = tdir("fail");
        let p = d.join("f.flac");
        fs::write(&p, synth_flac(vec![vc_block(&["TITLE=Old"])])).unwrap();
        let orig = fs::read(&p).unwrap();

        // Injected failure just before the rename.
        FAULT.with(|c| c.set(true));
        let r = write_tags(&p, &[ed("TITLE", &["New and longer"])]);
        FAULT.with(|c| c.set(false));
        assert!(r.is_err());
        assert_eq!(fs::read(&p).unwrap(), orig);
        assert_eq!(dir_names(&d), [OsString::from("f.flac")]);

        // A stale temporary file of the same name is never overwritten or removed.
        let stale = d.join(".f.flac.foolin-tmp");
        fs::write(&stale, b"not ours").unwrap();
        FAULT.with(|c| c.set(true));
        assert!(write_tags(&p, &[ed("TITLE", &["New and longer"])]).is_err());
        FAULT.with(|c| c.set(false));
        assert_eq!(fs::read(&stale).unwrap(), b"not ours");
        assert_eq!(fs::read(&p).unwrap(), orig);
        fs::remove_file(&stale).unwrap();

        // Read-only file: refused.
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
        if OpenOptions::new().write(true).open(&p).is_err() {
            assert!(write_tags(&p, &[ed("TITLE", &["x"])]).is_err());
            assert_eq!(fs::read(&p).unwrap(), orig);
        }
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();

        // Read-only directory: the rewrite path fails cleanly.
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        if File::create(d.join("probe")).is_err() {
            assert!(write_tags(&p, &[ed("TITLE", &["New and longer"])]).is_err());
            assert_eq!(fs::read(&p).unwrap(), orig);
        }
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_file(d.join("probe"));

        // Hard links: only in-place edits.
        let link = d.join("link.flac");
        fs::hard_link(&p, &link).unwrap();
        assert!(write_tags(&p, &[ed("TITLE", &["New and longer"])]).is_err());
        assert_eq!(fs::read(&p).unwrap(), orig);
        fs::remove_file(&link).unwrap();

        // Bad input.
        assert!(write_tags(&p, &[ed("A=B", &["x"])]).is_err());
        assert!(write_tags(&p, &[ed("TITLE", &["a\0b"])]).is_err());
        let txt = d.join("t.txt");
        fs::write(&txt, b"hello world, not audio").unwrap();
        assert!(!can_edit(&txt));
        assert!(write_tags(&txt, &[ed("TITLE", &["x"])]).is_err());
        assert_eq!(fs::read(&txt).unwrap(), b"hello world, not audio");
        assert_eq!(fs::read(&p).unwrap(), orig);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn symlink_edits_target() {
        let d = tdir("symlink");
        let p = d.join("real.flac");
        fs::write(&p, synth_flac(vec![vc_block(&["TITLE=Old"])])).unwrap();
        let l = d.join("link.flac");
        std::os::unix::fs::symlink("real.flac", &l).unwrap();
        write_tags(&l, &[ed("TITLE", &["Through the link, longer"])]).unwrap();
        assert!(fs::symlink_metadata(&l).unwrap().file_type().is_symlink());
        let (_, tags) = fdecode::read_meta(&p).unwrap();
        assert_eq!(values(&tags, "TITLE"), ["Through the link, longer"]);
        fs::remove_dir_all(&d).unwrap();
    }

    // --- synthetic MP3 ---

    fn synth_mpeg(frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..frames {
            out.extend_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
            out.extend((0..413).map(|j| (i * 7 + j) as u8));
        }
        out
    }

    fn v1_tag() -> [u8; 128] {
        let mut t = [0u8; 128];
        t[..3].copy_from_slice(b"TAG");
        t[3..6].copy_from_slice(b"Old");
        t[33..37].copy_from_slice(b"Band");
        t[93..97].copy_from_slice(b"1999");
        t[126] = 5;
        t[127] = 17;
        t
    }

    fn read_tag(p: &Path) -> Id3 {
        let b = fs::read(p).unwrap();
        let total = id3_total_size(&b).unwrap() as usize;
        parse_id3(&b[..total]).unwrap()
    }

    fn text_of(t: &Id3, id: &str) -> Option<Vec<String>> {
        t.frames.iter().find(|f| f.id == id).and_then(|f| text_values(t.ver, f))
    }

    fn sample_frames(ver: u8) -> Vec<Frame> {
        let apic = Frame { id: "APIC".into(), flags: [0, 0], data: b"\0image/jpeg\0\x03\0\xff\xd8\xff\xe0 jpeg".to_vec() };
        let priv_ = Frame { id: "PRIV".into(), flags: [0, 0], data: b"owner\0\x01\x02\x03".to_vec() };
        vec![
            text_frame(ver, "TIT2", &["Old title".into()]),
            text_frame(ver, "TPE1", &["Old artist".into()]),
            text_frame(ver, "TALB", &["Album ÄÖ".into()]),
            text_frame(ver, "TRCK", &["3/10".into()]),
            described_frame(ver, false, "replaygain_track_gain", &["-6.5 dB".into()]),
            described_frame(ver, true, "", &["old comment".into()]),
            described_frame(ver, true, "iTunNORM", &[" 0000 1111".into()]),
            apic,
            priv_,
        ]
    }

    fn mp3_file(tag: Option<&Id3>, pad: Option<usize>, v1: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(t) = tag {
            let frames = id3_frames_bytes(t).unwrap();
            let total = 10 + frames.len() + pad.unwrap_or(0);
            out.extend(id3_bytes(t, Some(total)).unwrap().unwrap());
        }
        out.extend(synth_mpeg(30));
        if v1 {
            out.extend_from_slice(&v1_tag());
        }
        out
    }

    fn check_mp3_common(p: &Path, orig: &[u8], old_total: usize, v1: bool) {
        let new = fs::read(p).unwrap();
        let nt = id3_total_size(&new).unwrap() as usize;
        let v1len = if v1 { 128 } else { 0 };
        assert_eq!(&new[nt..new.len() - v1len], &orig[old_total..orig.len() - v1len]);
    }

    #[test]
    fn mp3_v23_edits() {
        let d = tdir("mp3-v23");
        for (pad, expect_path) in [(4000usize, 1u8), (0, 2)] {
            let p = d.join(format!("s{pad}.mp3"));
            let t = Id3 { ver: 3, frames: sample_frames(3) };
            fs::write(&p, mp3_file(Some(&t), Some(pad), true)).unwrap();
            assert!(can_edit(&p));
            let orig = fs::read(&p).unwrap();
            let old_total = id3_total_size(&orig).unwrap() as usize;
            write_tags(
                &p,
                &[
                    ed("TITLE", &["Nový název ✓"]),
                    ed("ARTIST", &["A", "B"]),
                    ed("DATE", &["2004-05-06"]),
                    ed("TRACKNUMBER", &["7"]),
                    ed("COMMENT", &["new comment"]),
                    ed("REPLAYGAIN_TRACK_GAIN", &["-1.0 dB"]),
                    ed("MOOD", &["calm"]),
                    ed("ALBUMARTIST", &[]),
                ],
            )
            .unwrap();
            assert_eq!(last_path(), expect_path);
            let new = fs::read(&p).unwrap();
            if expect_path == 1 {
                assert_eq!(new.len(), orig.len());
            }
            check_mp3_common(&p, &orig, old_total, true);
            let t2 = read_tag(&p);
            assert_eq!(t2.ver, 3);
            assert_eq!(text_of(&t2, "TIT2").unwrap(), ["Nový název ✓"]);
            assert_eq!(text_of(&t2, "TPE1").unwrap(), ["A / B"]);
            assert_eq!(text_of(&t2, "TALB").unwrap(), ["Album ÄÖ"]);
            assert_eq!(text_of(&t2, "TYER").unwrap(), ["2004"]);
            assert_eq!(text_of(&t2, "TDAT").unwrap(), ["0605"]);
            assert_eq!(text_of(&t2, "TRCK").unwrap(), ["7/10"]);
            let descs: Vec<(String, Vec<String>)> =
                t2.frames.iter().filter(|f| f.id == "TXXX").filter_map(|f| described(3, f, false)).collect();
            assert_eq!(
                descs,
                [
                    ("REPLAYGAIN_TRACK_GAIN".to_string(), vec!["-1.0 dB".to_string()]),
                    ("MOOD".to_string(), vec!["calm".to_string()])
                ]
            );
            let comms: Vec<(String, Vec<String>)> =
                t2.frames.iter().filter(|f| f.id == "COMM").filter_map(|f| described(3, f, true)).collect();
            assert_eq!(comms.len(), 2);
            assert!(comms.contains(&("".into(), vec!["new comment".into()])));
            assert!(comms.contains(&("iTunNORM".into(), vec![" 0000 1111".into()])));
            // Unknown frames are kept verbatim.
            let old = sample_frames(3);
            for id in ["APIC", "PRIV"] {
                assert_eq!(t2.frames.iter().find(|f| f.id == id), old.iter().find(|f| f.id == id));
            }
            // ID3v1 updated, genre kept.
            let v1 = &new[new.len() - 128..];
            assert_eq!(&v1[3..15], b"Nov\xfd n\xe1zev ?");
            assert_eq!(&v1[33..40], b"A / B\0\0");
            assert_eq!(&v1[93..97], b"2004");
            assert_eq!(&v1[97..108], b"new comment");
            assert_eq!((v1[125], v1[126], v1[127]), (0, 7, 17));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn mp3_v24_and_untagged() {
        let d = tdir("mp3-v24");
        let p = d.join("n.mp3");
        let audio = synth_mpeg(30);
        fs::write(&p, &audio).unwrap();
        assert!(can_edit(&p));
        write_tags(&p, &[ed("TITLE", &["T"]), ed("GENRE", &["Rock", "Pop"]), ed("DISCNUMBER", &["1/2"])]).unwrap();
        assert_eq!(last_path(), 2);
        let t = read_tag(&p);
        assert_eq!(t.ver, 4);
        assert_eq!(text_of(&t, "TCON").unwrap(), ["Rock", "Pop"]);
        assert_eq!(text_of(&t, "TPOS").unwrap(), ["1/2"]);
        let new = fs::read(&p).unwrap();
        let nt = id3_total_size(&new).unwrap() as usize;
        assert_eq!(nt, 10 + id3_frames_bytes(&t).unwrap().len() + NEW_PADDING);
        assert_eq!(&new[nt..], &audio[..]);
        write_tags(&p, &[ed("DATE", &["2020"]), ed("DISCTOTAL", &["3"])]).unwrap();
        assert_eq!(last_path(), 1);
        let t = read_tag(&p);
        assert_eq!(text_of(&t, "TDRC").unwrap(), ["2020"]);
        assert_eq!(text_of(&t, "TPOS").unwrap(), ["1/3"]);
        assert!(can_edit(&p));
        fs::remove_dir_all(&d).unwrap();
    }

    /// A hand-made v2.4 tag with extended header, footer, unsynchronisation and an iTunes-style
    /// frame with a plain (non-syncsafe) size.
    #[test]
    fn id3v24_parse_features() {
        let mut body = Vec::new();
        body.extend_from_slice(&[0, 0, 0, 6, 1, 0]); // extended header, 6 bytes
        // TIT2 with a value containing 0xFF 0xE0 (unsynchronised: 0xFF 0x00 0xE0), size 4.
        body.extend_from_slice(b"TIT2\0\0\0\x05\0\0\x00a\xff\x00\xe0");
        // A text frame of 200 bytes, with a plain size (0xC8 is not syncsafe-valid).
        let long = vec![b'x'; 199];
        body.extend_from_slice(b"TPE1\0\0\0\xc8\0\0\x03");
        body.extend_from_slice(&long);
        body.extend_from_slice(&[0; 20]);
        let mut tag = b"ID3\x04\x00\xd0".to_vec();
        tag.extend_from_slice(&to_syncsafe(body.len() as u32));
        tag.extend_from_slice(&body);
        tag.extend_from_slice(b"3DI\x04\x00\xd0");
        tag.extend_from_slice(&to_syncsafe(body.len() as u32));
        let t = parse_id3(&tag).unwrap();
        assert_eq!(t.frames.len(), 2);
        assert_eq!(t.frames[0].data, b"\0a\xff\xe0");
        assert_eq!(text_values(4, &t.frames[1]).unwrap(), [String::from_utf8(long).unwrap()]);

        let d = tdir("id3v24");
        let p = d.join("x.mp3");
        let mut file = tag.clone();
        let audio = synth_mpeg(10);
        file.extend_from_slice(&audio);
        fs::write(&p, &file).unwrap();
        assert!(can_edit(&p));
        write_tags(&p, &[ed("ALBUM", &["Z"])]).unwrap();
        assert_eq!(last_path(), 1);
        let new = fs::read(&p).unwrap();
        assert_eq!(new.len(), file.len());
        assert_eq!(&new[tag.len()..], &audio[..]);
        let t2 = read_tag(&p);
        assert_eq!(t2.frames[..2], t.frames[..]);
        assert_eq!(text_of(&t2, "TALB").unwrap(), ["Z"]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn id3v22_and_v23_unsync() {
        // v2.2 stays v2.2, with its frames kept.
        let mut t = Id3 { ver: 2, frames: vec![text_frame(2, "TIT2", &["Old".into()])] };
        t.frames.push(Frame { id: "PIC".into(), flags: [0, 0], data: b"\0JPG\x03\0\xff\xd8".to_vec() });
        let d = tdir("id3v22");
        let p = d.join("a.mp3");
        fs::write(&p, mp3_file(Some(&t), Some(100), false)).unwrap();
        write_tags(&p, &[ed("TITLE", &["Neu ✓"]), ed("DATE", &["1987"])]).unwrap();
        let t2 = read_tag(&p);
        assert_eq!(t2.ver, 2);
        assert_eq!(text_of(&t2, "TT2").unwrap(), ["Neu ✓"]);
        assert_eq!(text_of(&t2, "TYE").unwrap(), ["1987"]);
        assert_eq!(t2.frames.iter().find(|f| f.id == "PIC"), t.frames.get(1));

        // v2.3 with tag-level unsynchronisation.
        let frame = b"TIT2\0\0\0\x04\0\0\0a\xff\xe0";
        let mut body = Vec::new();
        for (i, &b) in frame.iter().enumerate() {
            body.push(b);
            if b == 0xff && i + 1 < frame.len() {
                body.push(0);
            }
        }
        body.extend_from_slice(&[0; 10]);
        let mut tag = b"ID3\x03\x00\x80".to_vec();
        tag.extend_from_slice(&to_syncsafe(body.len() as u32));
        tag.extend_from_slice(&body);
        let parsed = parse_id3(&tag).unwrap();
        assert_eq!(parsed.frames[0].data, b"\0a\xff\xe0");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn sniffing() {
        let d = tdir("sniff");
        let p = d.join("x");
        fs::write(&p, synth_flac(vec![])).unwrap();
        assert!(can_edit(&p));
        let mut id3flac = id3_bytes(&Id3 { ver: 3, frames: vec![] }, None).unwrap().unwrap();
        id3flac.extend(synth_flac(vec![vc_block(&["TITLE=a"])]));
        fs::write(&p, &id3flac).unwrap();
        assert!(can_edit(&p));
        write_tags(&p, &[ed("TITLE", &["b"])]).unwrap();
        assert_eq!(&fs::read(&p).unwrap()[..10], &id3flac[..10]);
        let (_, tags) = fdecode::read_meta(&p).unwrap();
        assert_eq!(values(&tags, "TITLE"), ["b"]);
        fs::write(&p, b"OggS and more").unwrap();
        assert!(!can_edit(&p));
        let mut junk = synth_mpeg(3);
        junk[0] = 0;
        fs::write(&p, &junk).unwrap();
        assert!(!can_edit(&p));
        assert!(!can_edit(&d));
        fs::remove_dir_all(&d).unwrap();
    }

    // --- real files (only when the scratch copies exist) ---

    fn file_hash(p: &Path) -> u64 {
        let mut f = File::open(p).unwrap();
        let mut buf = vec![0u8; COPY_BUF];
        let mut h = 0xcbf29ce484222325u64;
        loop {
            let n = f.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            for &b in &buf[..n] {
                h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
            }
        }
        h
    }

    /// Fields not touched by the given keys, as fdecode reads them.
    fn others(tags: &fdecode::Tags, keys: &[&str]) -> Vec<(String, String)> {
        tags.fields.iter().filter(|(k, _)| !keys.contains(&k.as_str())).cloned().collect()
    }

    fn check_real(p: &Path) {
        let is_flac = p.extension().is_some_and(|e| e == "flac");
        assert!(can_edit(p), "{}", p.display());
        let (_, tags0) = fdecode::read_meta(p).unwrap();
        let pic0 = fdecode::read_picture(p).ok().flatten();
        let audio0 = audio_hash(p);
        if is_flac {
            assert!(audio0.is_some());
        }
        let raw0 = fs::read(p).unwrap();
        let id3_0 = if is_flac { 0 } else { id3_total_size(&raw0).unwrap_or(0) as usize };
        let v1 = !is_flac && raw0.len() >= 128 && raw0[raw0.len() - 128..].starts_with(b"TAG");
        drop(raw0);

        let keys = ["TITLE", "ARTIST", "TRACKNUMBER", "TRACKTOTAL", "FOOLIN_TEST"];
        let edits = [
            ed("TITLE", &["Tëst title ✓"]),
            ed("ARTIST", &["One", "Two"]),
            ed("TRACKNUMBER", &["7"]),
            ed("TRACKTOTAL", &["12"]),
            ed("FOOLIN_TEST", &["x"]),
        ];
        for round in 0..2 {
            let mut edits = edits.to_vec();
            if round == 1 {
                // Too big for any padding: forces a rewrite.
                edits.push(ed("FOOLIN_TEST", &[&"y".repeat(300_000)]));
            }
            let raw_before = fs::read(p).unwrap();
            let id3_before = if is_flac { 0 } else { id3_total_size(&raw_before).unwrap_or(0) as usize };
            write_tags(p, &edits).unwrap();
            eprintln!("{}: round {round}: path {}", p.display(), last_path());
            if round == 1 {
                assert_eq!(last_path(), 2);
            }
            let (_, tags) = fdecode::read_meta(p).unwrap();
            if is_flac || !tags.fields.is_empty() {
                assert_eq!(values(&tags, "TITLE"), ["Tëst title ✓"]);
                assert_eq!(values(&tags, "TRACKNUMBER"), ["7"]);
                assert_eq!(values(&tags, "TRACKTOTAL"), ["12"]);
                assert_eq!(others(&tags, &keys), others(&tags0, &keys));
                if is_flac {
                    assert_eq!(values(&tags, "ARTIST"), ["One", "Two"]);
                }
            }
            assert_eq!(fdecode::read_picture(p).ok().flatten(), pic0);
            assert_eq!(audio_hash(p), audio0);
            if !is_flac {
                let t = read_tag(p);
                assert_eq!(text_of(&t, frame_id(t.ver, "TIT2")).unwrap(), ["Tëst title ✓"]);
                assert_eq!(text_of(&t, frame_id(t.ver, "TRCK")).unwrap(), ["7/12"]);
                let raw = fs::read(p).unwrap();
                let nt = id3_total_size(&raw).unwrap() as usize;
                let v1len = if v1 { 128 } else { 0 };
                assert_eq!(raw[nt..raw.len() - v1len], raw_before[id3_before..raw_before.len() - v1len]);
                let _ = id3_0;
            }
        }

        // A failed rewrite leaves the file byte-identical.
        let h = file_hash(p);
        FAULT.with(|c| c.set(true));
        assert!(write_tags(p, &[ed("FOOLIN_TEST", &[&"z".repeat(400_000)])]).is_err());
        FAULT.with(|c| c.set(false));
        assert_eq!(file_hash(p), h);
    }

    #[test]
    fn real_files() {
        let src = Path::new(REAL_DIR);
        if !src.is_dir() {
            eprintln!("skipping: {REAL_DIR} does not exist");
            return;
        }
        let work = src.join(format!("work-{}", std::process::id()));
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).unwrap();
        let mut n = 0;
        let mut entries: Vec<PathBuf> = fs::read_dir(src).unwrap().map(|e| e.unwrap().path()).collect();
        entries.sort();
        for (i, e) in entries.iter().enumerate() {
            let ext = match e.extension().and_then(|x| x.to_str()) {
                Some(x @ ("flac" | "mp3")) if e.is_file() => x,
                _ => continue,
            };
            // Every other copy gets a non-UTF-8 name.
            let name = if i % 2 == 0 {
                OsString::from_vec(format!("caf\u{e9} {i}.{ext}").into_bytes().into_iter().map(|b| if b == 0xc3 { 0xff } else { b }).collect())
            }
            else {
                e.file_name().unwrap().to_os_string()
            };
            let p = work.join(name);
            fs::copy(e, &p).unwrap();
            check_real(&p);
            fs::remove_file(&p).unwrap();
            n += 1;
            let names = dir_names(&work);
            assert!(names.is_empty(), "stray files: {names:?}");
        }
        eprintln!("checked {n} real files");
        fs::remove_dir_all(&work).unwrap();
    }

    /// Prints every tag of the audio files listed (one path per line) in the file named by
    /// FIX_DUMP, as "path<TAB>key<TAB>value" lines. Not a test: a helper for tag fixes.
    #[test]
    #[ignore]
    fn dump_fix_tags() {
        let Ok(list) = std::env::var("FIX_DUMP") else { return };
        for line in fs::read_to_string(list).unwrap().lines().filter(|l| !l.is_empty()) {
            match fdecode::read_meta(Path::new(line)) {
                Ok((_, tags)) => {
                    for (k, v) in &tags.fields {
                        println!("{line}\t{k}\t{}", v.replace(['\t', '\n', '\r'], " "));
                    }
                    println!("{line}\t#EDITABLE\t{}", can_edit(Path::new(line)));
                }
                Err(e) => println!("{line}\t#ERROR\t{e}"),
            }
        }
    }

    /// Applies the audio-file rows of the tag fix list named by FIX_LIST (TSV: path, field,
    /// old value, new value; rows for .cue files are skipped). Each file's current values must
    /// contain the old value, else the file is left alone; an empty old value adds a field the
    /// file does not have. With FIX_DRY=1 nothing is written.
    /// Every written file is read back and compared. Not a test: a helper for tag fixes.
    #[test]
    #[ignore]
    fn apply_fix_list() {
        let Ok(list) = std::env::var("FIX_LIST") else { return };
        let dry = std::env::var("FIX_DRY").is_ok_and(|v| v == "1");
        let text = fs::read_to_string(list).unwrap();
        let mut files: Vec<(String, Vec<(String, String, String)>)> = Vec::new();
        for line in text.lines().skip(1).filter(|l| !l.is_empty()) {
            let c: Vec<&str> = line.split('\t').collect();
            assert_eq!(c.len(), 4, "bad row: {line}");
            if c[0].to_ascii_lowercase().ends_with(".cue") {
                continue;
            }
            let row = (c[1].to_string(), c[2].to_string(), c[3].to_string());
            match files.iter_mut().find(|(p, _)| p == c[0]) {
                Some((_, rows)) => rows.push(row),
                None => files.push((c[0].to_string(), vec![row])),
            }
        }
        let (mut ok, mut bad) = (0, 0);
        for (path, rows) in &files {
            let p = Path::new(path);
            let fail = |why: String| println!("FAIL\t{path}\t{why}");
            if !can_edit(p) {
                fail("format not editable".into());
                bad += 1;
                continue;
            }
            let before = match fdecode::read_meta(p) {
                Ok((_, t)) => t,
                Err(e) => {
                    fail(format!("read: {e}"));
                    bad += 1;
                    continue;
                }
            };
            let mut want: Vec<(String, Vec<String>)> = Vec::new();
            let mut mismatch = None;
            for (field, old, new) in rows {
                let cur = match want.iter().find(|(k, _)| k == field) {
                    Some((_, v)) => v.clone(),
                    None => values(&before, field),
                };
                // an empty old value adds a field the file does not have yet
                if old.is_empty() {
                    if !cur.is_empty() {
                        mismatch = Some(format!("{field}: {cur:?} is not absent"));
                        break;
                    }
                    want.retain(|(k, _)| k != field);
                    want.push((field.clone(), vec![new.clone()]));
                    continue;
                }
                if !cur.iter().any(|v| v == old) {
                    mismatch = Some(format!("{field}: {cur:?} has no {old:?}"));
                    break;
                }
                let mut next: Vec<String> = Vec::new();
                for v in cur {
                    let v = if &v == old { new.clone() } else { v };
                    if !v.is_empty() && !next.contains(&v) {
                        next.push(v);
                    }
                }
                want.retain(|(k, _)| k != field);
                want.push((field.clone(), next));
            }
            if let Some(m) = mismatch {
                fail(format!("mismatch {m}"));
                bad += 1;
                continue;
            }
            if dry {
                println!("DRY\t{path}\t{want:?}");
                ok += 1;
                continue;
            }
            if let Err(e) = write_tags(p, &want) {
                fail(format!("write: {e}"));
                bad += 1;
                continue;
            }
            let after = match fdecode::read_meta(p) {
                Ok((_, t)) => t,
                Err(e) => {
                    fail(format!("read back: {e}"));
                    bad += 1;
                    continue;
                }
            };
            let others = |t: &fdecode::Tags| -> Vec<(String, String)> {
                t.fields.iter().filter(|(k, _)| !want.iter().any(|(w, _)| w == k)).cloned().collect()
            };
            let mut problems = Vec::new();
            for (k, v) in &want {
                let got = values(&after, k);
                if &got != v {
                    problems.push(format!("{k}: want {v:?} got {got:?}"));
                }
            }
            if others(&before) != others(&after) {
                problems.push("other fields changed".into());
            }
            if problems.is_empty() {
                println!("OK\t{path}\t{want:?}");
                ok += 1;
            }
            else {
                fail(format!("verify: {}", problems.join("; ")));
                bad += 1;
            }
        }
        println!("files ok {ok}, failed {bad}{}", if dry { " (dry run)" } else { "" });
    }
}
