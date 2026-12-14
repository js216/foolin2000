// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Byte readers: `Source` (a buffered file) and `BufReader` (a byte slice), both implementing
//! `ReadBytes`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

fn eof<T>() -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected end of file"))
}

/// Reading bytes and multi-byte integers.
#[allow(dead_code)]
pub trait ReadBytes {
    fn read_byte(&mut self) -> io::Result<u8>;
    /// Reads up to `buf.len()` bytes, returning the number read (0 only at end of stream).
    fn read_buf(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn read_buf_exact(&mut self, buf: &mut [u8]) -> io::Result<()>;
    fn ignore_bytes(&mut self, count: u64) -> io::Result<()>;
    /// Absolute position in the stream.
    fn pos(&self) -> u64;

    #[inline(always)]
    fn read_u8(&mut self) -> io::Result<u8> {
        self.read_byte()
    }
    #[inline(always)]
    fn read_i8(&mut self) -> io::Result<i8> {
        Ok(self.read_byte()? as i8)
    }
    fn read_double_bytes(&mut self) -> io::Result<[u8; 2]> {
        let mut b = [0; 2];
        self.read_buf_exact(&mut b)?;
        Ok(b)
    }
    fn read_triple_bytes(&mut self) -> io::Result<[u8; 3]> {
        let mut b = [0; 3];
        self.read_buf_exact(&mut b)?;
        Ok(b)
    }
    fn read_quad_bytes(&mut self) -> io::Result<[u8; 4]> {
        let mut b = [0; 4];
        self.read_buf_exact(&mut b)?;
        Ok(b)
    }
    fn read_u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.read_double_bytes()?))
    }
    fn read_i16(&mut self) -> io::Result<i16> {
        Ok(i16::from_le_bytes(self.read_double_bytes()?))
    }
    fn read_be_u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_be_bytes(self.read_double_bytes()?))
    }
    fn read_be_i16(&mut self) -> io::Result<i16> {
        Ok(i16::from_be_bytes(self.read_double_bytes()?))
    }
    fn read_u24(&mut self) -> io::Result<u32> {
        let b = self.read_triple_bytes()?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], 0]))
    }
    fn read_be_u24(&mut self) -> io::Result<u32> {
        let b = self.read_triple_bytes()?;
        Ok(u32::from_be_bytes([0, b[0], b[1], b[2]]))
    }
    fn read_u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.read_quad_bytes()?))
    }
    fn read_i32(&mut self) -> io::Result<i32> {
        Ok(i32::from_le_bytes(self.read_quad_bytes()?))
    }
    fn read_be_u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(self.read_quad_bytes()?))
    }
    fn read_be_i32(&mut self) -> io::Result<i32> {
        Ok(i32::from_be_bytes(self.read_quad_bytes()?))
    }
    fn read_u64(&mut self) -> io::Result<u64> {
        let mut b = [0; 8];
        self.read_buf_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn read_be_u64(&mut self) -> io::Result<u64> {
        let mut b = [0; 8];
        self.read_buf_exact(&mut b)?;
        Ok(u64::from_be_bytes(b))
    }
    fn read_be_i64(&mut self) -> io::Result<i64> {
        Ok(self.read_be_u64()? as i64)
    }
    fn read_f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_bits(self.read_u32()?))
    }
    fn read_be_f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_bits(self.read_be_u32()?))
    }
    fn read_f64(&mut self) -> io::Result<f64> {
        Ok(f64::from_bits(self.read_u64()?))
    }
    fn read_be_f64(&mut self) -> io::Result<f64> {
        Ok(f64::from_bits(self.read_be_u64()?))
    }
    /// Reads exactly `len` bytes into a new boxed slice.
    fn read_boxed_slice_exact(&mut self, len: usize) -> io::Result<Box<[u8]>> {
        let mut buf = vec![0u8; len];
        self.read_buf_exact(&mut buf)?;
        Ok(buf.into_boxed_slice())
    }
    /// Reads exactly `len` bytes into a new vector. Does not pre-allocate more than a sane
    /// amount before data actually arrives, so a corrupt length cannot exhaust memory.
    fn read_vec_exact(&mut self, len: usize) -> io::Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(len.min(1 << 20));
        let mut chunk = [0u8; 8192];
        while buf.len() < len {
            let want = (len - buf.len()).min(chunk.len());
            let n = self.read_buf(&mut chunk[..want])?;
            if n == 0 {
                return eof();
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok(buf)
    }
}

const BUF_LEN: usize = 32 * 1024;

/// A buffered, seekable file.
pub struct Source {
    file: File,
    buf: Box<[u8]>,
    /// Read position within `buf`.
    off: usize,
    /// Valid bytes in `buf`.
    len: usize,
    /// File position of `buf[0]`.
    base: u64,
    /// Total file length.
    file_len: u64,
}

#[allow(dead_code)]
impl Source {
    pub fn open(path: &Path) -> io::Result<Source> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        Ok(Source { file, buf: vec![0; BUF_LEN].into_boxed_slice(), off: 0, len: 0, base: 0, file_len })
    }

    /// The file position reading has reached.
    pub fn pos(&self) -> u64 {
        self.base + self.off as u64
    }

    /// Total length of the file in bytes.
    pub fn len(&self) -> u64 {
        self.file_len
    }

    /// Seeks to an absolute position. Seeking within the buffered data is free.
    pub fn seek_to(&mut self, pos: u64) -> io::Result<u64> {
        if pos >= self.base && pos <= self.base + self.len as u64 {
            self.off = (pos - self.base) as usize;
        }
        else {
            self.file.seek(SeekFrom::Start(pos))?;
            self.base = pos;
            self.off = 0;
            self.len = 0;
        }
        Ok(pos)
    }

    pub fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let pos = match from {
            SeekFrom::Start(p) => p,
            SeekFrom::End(d) => self.file_len.saturating_add_signed(d),
            SeekFrom::Current(d) => self.pos().saturating_add_signed(d),
        };
        self.seek_to(pos)
    }

    fn fill(&mut self) -> io::Result<usize> {
        // Keep reading from where the buffer ends.
        self.base += self.len as u64;
        self.off = 0;
        self.len = 0;
        self.file.seek(SeekFrom::Start(self.base))?;
        loop {
            match self.file.read(&mut self.buf) {
                Ok(n) => {
                    self.len = n;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl ReadBytes for Source {
    #[inline]
    fn read_byte(&mut self) -> io::Result<u8> {
        if self.off >= self.len && self.fill()? == 0 {
            return eof();
        }
        let b = self.buf[self.off];
        self.off += 1;
        Ok(b)
    }

    fn read_buf(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.off >= self.len {
            if buf.len() >= BUF_LEN {
                // Large read: bypass the buffer.
                let pos = self.pos();
                self.file.seek(SeekFrom::Start(pos))?;
                let n = self.file.read(buf)?;
                self.base = pos + n as u64;
                self.off = 0;
                self.len = 0;
                return Ok(n);
            }
            if self.fill()? == 0 {
                return Ok(0);
            }
        }
        let n = buf.len().min(self.len - self.off);
        buf[..n].copy_from_slice(&self.buf[self.off..self.off + n]);
        self.off += n;
        Ok(n)
    }

    fn read_buf_exact(&mut self, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.read_buf(buf)?;
            if n == 0 {
                return eof();
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn ignore_bytes(&mut self, count: u64) -> io::Result<()> {
        let pos = self.pos() + count;
        if pos > self.file_len {
            self.seek_to(self.file_len)?;
            return eof();
        }
        self.seek_to(pos)?;
        Ok(())
    }

    #[inline]
    fn pos(&self) -> u64 {
        self.base + self.off as u64
    }
}

/// A reader over a byte slice.
pub struct BufReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

#[allow(dead_code)]
impl<'a> BufReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        BufReader { buf, pos: 0 }
    }

    /// Bytes remaining.
    pub fn bytes_available(&self) -> u64 {
        (self.buf.len() - self.pos) as u64
    }

    /// Reads `len` bytes and returns a reference to them.
    pub fn read_buf_bytes_ref(&mut self, len: usize) -> io::Result<&'a [u8]> {
        if len > self.buf.len() - self.pos {
            return eof();
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }

    /// Reads all remaining bytes and returns a reference to them.
    pub fn read_buf_bytes_available_ref(&mut self) -> &'a [u8] {
        let s = &self.buf[self.pos..];
        self.pos = self.buf.len();
        s
    }

    /// Reads bytes up to and including the first occurrence of `pattern` (or to the end), and
    /// returns them.
    pub fn scan_bytes_aligned_ref(&mut self, pattern: &[u8], align: usize) -> &'a [u8] {
        let start = self.pos;
        let mut i = start;
        while i + pattern.len() <= self.buf.len() {
            if &self.buf[i..i + pattern.len()] == pattern {
                self.pos = i + pattern.len();
                return &self.buf[start..self.pos];
            }
            i += align;
        }
        self.pos = self.buf.len();
        &self.buf[start..]
    }

    pub fn seek_to(&mut self, pos: usize) {
        self.pos = pos.min(self.buf.len());
    }
}

impl ReadBytes for BufReader<'_> {
    #[inline]
    fn read_byte(&mut self) -> io::Result<u8> {
        match self.buf.get(self.pos) {
            Some(&b) => {
                self.pos += 1;
                Ok(b)
            }
            None => eof(),
        }
    }

    fn read_buf(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.buf.len() - self.pos);
        buf[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }

    fn read_buf_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        if buf.len() > self.buf.len() - self.pos {
            return eof();
        }
        buf.copy_from_slice(&self.buf[self.pos..self.pos + buf.len()]);
        self.pos += buf.len();
        Ok(())
    }

    fn ignore_bytes(&mut self, count: u64) -> io::Result<()> {
        if count > self.bytes_available() {
            self.pos = self.buf.len();
            return eof();
        }
        self.pos += count as usize;
        Ok(())
    }

    #[inline]
    fn pos(&self) -> u64 {
        self.pos as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_reader() {
        let data = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        let mut r = BufReader::new(&data);
        assert_eq!(r.read_be_u16().unwrap(), 0x0102);
        assert_eq!(r.read_u16().unwrap(), 0x0403);
        assert_eq!(r.read_be_u24().unwrap(), 0x050607);
        assert_eq!(r.pos(), 7);
        assert!(r.read_be_u32().is_err());
        assert_eq!(r.read_buf_bytes_available_ref(), &[8, 9]);
    }
}
