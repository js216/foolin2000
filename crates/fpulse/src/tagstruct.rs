// SPDX-License-Identifier: GPL-3.0-only
//! The "tagstruct" serialisation used by the Pulse native protocol.
//!
//! A tagstruct is a flat byte sequence of values, each preceded by a
//! one-byte type tag. All integers are big-endian.

// A complete codec; not every type is used by the playback client.
#![allow(dead_code)]

use std::io;

pub const TAG_STRING: u8 = b't';
pub const TAG_STRING_NULL: u8 = b'N';
pub const TAG_U32: u8 = b'L';
pub const TAG_U8: u8 = b'B';
pub const TAG_U64: u8 = b'R';
pub const TAG_S64: u8 = b'r';
pub const TAG_SAMPLE_SPEC: u8 = b'a';
pub const TAG_ARBITRARY: u8 = b'x';
pub const TAG_TRUE: u8 = b'1';
pub const TAG_FALSE: u8 = b'0';
pub const TAG_TIMEVAL: u8 = b'T';
pub const TAG_USEC: u8 = b'U';
pub const TAG_CHANNEL_MAP: u8 = b'm';
pub const TAG_CVOLUME: u8 = b'v';
pub const TAG_PROPLIST: u8 = b'P';
pub const TAG_VOLUME: u8 = b'V';
pub const TAG_FORMAT_INFO: u8 = b'f';

/// Sample format, channel count and rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleSpec {
    pub format: u8,
    pub channels: u8,
    pub rate: u32,
}

/// An ordered list of property keys with byte-string values.
///
/// String values carry their terminating NUL, as the protocol expects.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Proplist(pub Vec<(String, Vec<u8>)>);

impl Proplist {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a string property (stored NUL-terminated).
    pub fn set_str(&mut self, key: &str, value: &str) {
        let mut v: Vec<u8> = value.bytes().filter(|&b| b != 0).collect();
        v.push(0);
        self.0.push((key.to_owned(), v));
    }

    /// Look up a string property, without its terminating NUL.
    pub fn get_str(&self, key: &str) -> Option<&str> {
        let (_, v) = self.0.iter().find(|(k, _)| k == key)?;
        let v = v.strip_suffix(&[0]).unwrap_or(v);
        std::str::from_utf8(v).ok()
    }
}

/// Builder for an outgoing tagstruct.
#[derive(Debug, Default, Clone)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn put_u32(&mut self, v: u32) -> &mut Self {
        self.buf.push(TAG_U32);
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn put_u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(TAG_U8);
        self.buf.push(v);
        self
    }

    pub fn put_u64(&mut self, v: u64) -> &mut Self {
        self.buf.push(TAG_U64);
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn put_s64(&mut self, v: i64) -> &mut Self {
        self.buf.push(TAG_S64);
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn put_usec(&mut self, v: u64) -> &mut Self {
        self.buf.push(TAG_USEC);
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn put_bool(&mut self, v: bool) -> &mut Self {
        self.buf.push(if v { TAG_TRUE } else { TAG_FALSE });
        self
    }

    /// A string, or the null string for `None`. Interior NULs are dropped.
    pub fn put_string(&mut self, v: Option<&str>) -> &mut Self {
        match v {
            None => self.buf.push(TAG_STRING_NULL),
            Some(s) => {
                self.buf.push(TAG_STRING);
                self.buf.extend(s.bytes().filter(|&b| b != 0));
                self.buf.push(0);
            }
        }
        self
    }

    pub fn put_arbitrary(&mut self, v: &[u8]) -> &mut Self {
        self.buf.push(TAG_ARBITRARY);
        self.buf.extend_from_slice(&(v.len() as u32).to_be_bytes());
        self.buf.extend_from_slice(v);
        self
    }

    pub fn put_timeval(&mut self, sec: u32, usec: u32) -> &mut Self {
        self.buf.push(TAG_TIMEVAL);
        self.buf.extend_from_slice(&sec.to_be_bytes());
        self.buf.extend_from_slice(&usec.to_be_bytes());
        self
    }

    pub fn put_sample_spec(&mut self, ss: &SampleSpec) -> &mut Self {
        self.buf.push(TAG_SAMPLE_SPEC);
        self.buf.push(ss.format);
        self.buf.push(ss.channels);
        self.buf.extend_from_slice(&ss.rate.to_be_bytes());
        self
    }

    pub fn put_channel_map(&mut self, map: &[u8]) -> &mut Self {
        self.buf.push(TAG_CHANNEL_MAP);
        self.buf.push(map.len() as u8);
        self.buf.extend_from_slice(map);
        self
    }

    pub fn put_cvolume(&mut self, vols: &[u32]) -> &mut Self {
        self.buf.push(TAG_CVOLUME);
        self.buf.push(vols.len() as u8);
        for v in vols {
            self.buf.extend_from_slice(&v.to_be_bytes());
        }
        self
    }

    pub fn put_proplist(&mut self, p: &Proplist) -> &mut Self {
        self.buf.push(TAG_PROPLIST);
        for (k, v) in &p.0 {
            self.put_string(Some(k));
            self.put_u32(v.len() as u32);
            self.put_arbitrary(v);
        }
        self.put_string(None)
    }
}

fn bad(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("malformed tagstruct: {what}"),
    )
}

/// Reader over an incoming tagstruct.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// The bytes not read yet.
    pub fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    pub fn eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.data.len() - self.pos < n {
            return Err(bad("truncated"));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn tag(&mut self, want: u8) -> io::Result<()> {
        let t = self.take(1)?[0];
        if t != want {
            return Err(bad(&format!(
                "expected tag '{}', got 0x{t:02x}",
                want as char
            )));
        }
        Ok(())
    }

    fn raw_u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn raw_u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }

    pub fn get_u32(&mut self) -> io::Result<u32> {
        self.tag(TAG_U32)?;
        self.raw_u32()
    }

    pub fn get_u8(&mut self) -> io::Result<u8> {
        self.tag(TAG_U8)?;
        Ok(self.take(1)?[0])
    }

    pub fn get_u64(&mut self) -> io::Result<u64> {
        self.tag(TAG_U64)?;
        self.raw_u64()
    }

    pub fn get_s64(&mut self) -> io::Result<i64> {
        self.tag(TAG_S64)?;
        Ok(self.raw_u64()? as i64)
    }

    pub fn get_usec(&mut self) -> io::Result<u64> {
        self.tag(TAG_USEC)?;
        self.raw_u64()
    }

    pub fn get_bool(&mut self) -> io::Result<bool> {
        match self.take(1)?[0] {
            TAG_TRUE => Ok(true),
            TAG_FALSE => Ok(false),
            t => Err(bad(&format!("expected boolean, got 0x{t:02x}"))),
        }
    }

    pub fn get_string(&mut self) -> io::Result<Option<String>> {
        match self.take(1)?[0] {
            TAG_STRING_NULL => Ok(None),
            TAG_STRING => {
                let rest = &self.data[self.pos..];
                let n = rest
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or_else(|| bad("unterminated string"))?;
                let s = String::from_utf8_lossy(&rest[..n]).into_owned();
                self.pos += n + 1;
                Ok(Some(s))
            }
            t => Err(bad(&format!("expected string, got 0x{t:02x}"))),
        }
    }

    pub fn get_arbitrary(&mut self) -> io::Result<&'a [u8]> {
        self.tag(TAG_ARBITRARY)?;
        let n = self.raw_u32()? as usize;
        self.take(n)
    }

    /// Returns (seconds, microseconds).
    pub fn get_timeval(&mut self) -> io::Result<(u32, u32)> {
        self.tag(TAG_TIMEVAL)?;
        Ok((self.raw_u32()?, self.raw_u32()?))
    }

    pub fn get_sample_spec(&mut self) -> io::Result<SampleSpec> {
        self.tag(TAG_SAMPLE_SPEC)?;
        let b = self.take(2)?;
        let (format, channels) = (b[0], b[1]);
        Ok(SampleSpec {
            format,
            channels,
            rate: self.raw_u32()?,
        })
    }

    pub fn get_channel_map(&mut self) -> io::Result<Vec<u8>> {
        self.tag(TAG_CHANNEL_MAP)?;
        let n = self.take(1)?[0] as usize;
        Ok(self.take(n)?.to_vec())
    }

    pub fn get_cvolume(&mut self) -> io::Result<Vec<u32>> {
        self.tag(TAG_CVOLUME)?;
        let n = self.take(1)?[0] as usize;
        (0..n).map(|_| self.raw_u32()).collect()
    }

    pub fn get_proplist(&mut self) -> io::Result<Proplist> {
        self.tag(TAG_PROPLIST)?;
        let mut p = Proplist::new();
        while let Some(key) = self.get_string()? {
            let len = self.get_u32()? as usize;
            let v = self.get_arbitrary()?;
            if v.len() != len {
                return Err(bad("proplist length mismatch"));
            }
            p.0.push((key, v.to_vec()));
        }
        Ok(p)
    }

    /// Returns (encoding, properties).
    pub fn get_format_info(&mut self) -> io::Result<(u8, Proplist)> {
        self.tag(TAG_FORMAT_INFO)?;
        Ok((self.get_u8()?, self.get_proplist()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_encoding_is_tagged_big_endian() {
        let mut w = Writer::new();
        w.put_u32(0x01020304)
            .put_u8(7)
            .put_bool(true)
            .put_bool(false);
        assert_eq!(w.into_bytes(), [b'L', 1, 2, 3, 4, b'B', 7, b'1', b'0']);
    }

    #[test]
    fn string_encoding() {
        let mut w = Writer::new();
        w.put_string(Some("ab"))
            .put_string(None)
            .put_string(Some("a\0b"));
        assert_eq!(w.into_bytes(), b"tab\0Ntab\0");
    }

    #[test]
    fn round_trip_everything() {
        let mut p = Proplist::new();
        p.set_str("application.name", "foolin2000");
        p.0.push(("raw".into(), vec![1, 2, 3]));
        let ss = SampleSpec {
            format: 5,
            channels: 2,
            rate: 48000,
        };
        let mut w = Writer::new();
        w.put_u32(u32::MAX)
            .put_u8(200)
            .put_u64(u64::MAX - 1)
            .put_s64(-42)
            .put_usec(123_456)
            .put_bool(true)
            .put_string(Some("héllo"))
            .put_string(None)
            .put_arbitrary(&[9, 8, 7])
            .put_timeval(10, 999_999)
            .put_sample_spec(&ss)
            .put_channel_map(&[1, 2])
            .put_cvolume(&[0x10000, 0x8000])
            .put_proplist(&p);
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        assert_eq!(r.get_u32().unwrap(), u32::MAX);
        assert_eq!(r.get_u8().unwrap(), 200);
        assert_eq!(r.get_u64().unwrap(), u64::MAX - 1);
        assert_eq!(r.get_s64().unwrap(), -42);
        assert_eq!(r.get_usec().unwrap(), 123_456);
        assert!(r.get_bool().unwrap());
        assert_eq!(r.get_string().unwrap().as_deref(), Some("héllo"));
        assert_eq!(r.get_string().unwrap(), None);
        assert_eq!(r.get_arbitrary().unwrap(), &[9, 8, 7]);
        assert_eq!(r.get_timeval().unwrap(), (10, 999_999));
        assert_eq!(r.get_sample_spec().unwrap(), ss);
        assert_eq!(r.get_channel_map().unwrap(), vec![1, 2]);
        assert_eq!(r.get_cvolume().unwrap(), vec![0x10000, 0x8000]);
        let q = r.get_proplist().unwrap();
        assert_eq!(q, p);
        assert_eq!(q.get_str("application.name"), Some("foolin2000"));
        assert!(r.eof());
    }

    #[test]
    fn proplist_wire_format() {
        let mut p = Proplist::new();
        p.set_str("k", "v");
        let mut w = Writer::new();
        w.put_proplist(&p);
        assert_eq!(
            w.into_bytes(),
            [
                b'P', b't', b'k', 0, b'L', 0, 0, 0, 2, b'x', 0, 0, 0, 2, b'v', 0, b'N'
            ]
        );
    }

    #[test]
    fn format_info_decodes() {
        let bytes = [b'f', b'B', 1, b'P', b'N'];
        let mut r = Reader::new(&bytes);
        let (enc, p) = r.get_format_info().unwrap();
        assert_eq!(enc, 1);
        assert!(p.0.is_empty());
    }

    #[test]
    fn wrong_tag_and_truncation_are_errors() {
        let mut r = Reader::new(&[b'L', 0, 0]);
        assert!(r.get_u32().is_err());
        let mut r = Reader::new(&[b'B', 1]);
        assert!(r.get_u32().is_err());
        let mut r = Reader::new(b"tabc");
        assert!(r.get_string().is_err());
        let mut r = Reader::new(&[b'x', 0, 0, 0, 5, 1]);
        assert!(r.get_arbitrary().is_err());
    }
}
