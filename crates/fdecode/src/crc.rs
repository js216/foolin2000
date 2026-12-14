// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
// Modified for foolin2000 (2026): reduced and made dependency-free.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The non-reflected CRCs used by FLAC (CRC-8 CCITT, CRC-16 ANSI) and Ogg (CRC-32), with tables
//! generated at compile time.

#![allow(dead_code)]

const fn table8(poly: u8) -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x80 != 0 { (c << 1) ^ poly } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn table16(poly: u16) -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ poly } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn table32(poly: u32) -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ poly } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC8_TABLE: [u8; 256] = table8(0x07);
static CRC16_TABLE: [u16; 256] = table16(0x8005);
static CRC32_TABLE: [u32; 256] = table32(0x04c1_1db7);

/// CRC-8, polynomial 0x07, initial value as given (FLAC frame headers use 0).
#[derive(Clone, Copy)]
pub struct Crc8Ccitt(u8);

impl Crc8Ccitt {
    pub fn new(state: u8) -> Self {
        Crc8Ccitt(state)
    }
    #[inline]
    pub fn process_byte(&mut self, b: u8) {
        self.0 = CRC8_TABLE[usize::from(self.0 ^ b)];
    }
    pub fn process_buf_bytes(&mut self, buf: &[u8]) {
        for &b in buf {
            self.process_byte(b);
        }
    }
    pub fn crc(&self) -> u8 {
        self.0
    }
}

/// CRC-16, polynomial 0x8005, non-reflected (FLAC frame footers, MPEG audio).
#[derive(Clone, Copy)]
pub struct Crc16Ansi(u16);

impl Crc16Ansi {
    pub fn new(state: u16) -> Self {
        Crc16Ansi(state)
    }
    #[inline]
    pub fn process_byte(&mut self, b: u8) {
        self.0 = (self.0 << 8) ^ CRC16_TABLE[usize::from((self.0 >> 8) as u8 ^ b)];
    }
    pub fn process_buf_bytes(&mut self, buf: &[u8]) {
        for &b in buf {
            self.process_byte(b);
        }
    }
    pub fn crc(&self) -> u16 {
        self.0
    }
}

/// CRC-32, polynomial 0x04c11db7, non-reflected (Ogg pages).
#[derive(Clone, Copy)]
pub struct Crc32(u32);

impl Crc32 {
    pub fn new(state: u32) -> Self {
        Crc32(state)
    }
    #[inline]
    pub fn process_byte(&mut self, b: u8) {
        self.0 = (self.0 << 8) ^ CRC32_TABLE[usize::from((self.0 >> 24) as u8 ^ b)];
    }
    pub fn process_buf_bytes(&mut self, buf: &[u8]) {
        for &b in buf {
            self.process_byte(b);
        }
    }
    pub fn crc(&self) -> u32 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_values() {
        // Standard "123456789" check values.
        let mut c = Crc8Ccitt::new(0);
        c.process_buf_bytes(b"123456789");
        assert_eq!(c.crc(), 0xf4);
        let mut c = Crc16Ansi::new(0);
        c.process_buf_bytes(b"123456789");
        assert_eq!(c.crc(), 0xfee8); // CRC-16/UMTS (BUYPASS)
        let mut c = Crc32::new(0);
        c.process_buf_bytes(b"123456789");
        assert_eq!(c.crc(), 0x89a1_897f); // CRC-32/MPEG-2 with init 0 and no xorout
    }
}
