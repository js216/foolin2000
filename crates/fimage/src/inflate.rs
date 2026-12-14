// SPDX-License-Identifier: GPL-3.0-only

//! zlib (RFC 1950) and deflate (RFC 1951) decompression.

/// LSB-first bit reader. Reading past the end yields zero bits; `overrun`
/// tells whether any of those were consumed.
struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    buf: u64,
    n: u32,
}

impl Bits<'_> {
    #[inline]
    fn refill(&mut self) {
        if let Some(b) = self.d.get(self.pos..self.pos + 8) {
            let mut a = [0u8; 8];
            a.copy_from_slice(b);
            self.buf |= u64::from_le_bytes(a) << self.n;
            self.pos += ((63 - self.n) >> 3) as usize;
            self.n |= 56;
        } else {
            while self.n <= 56 {
                let b = self.d.get(self.pos).copied().unwrap_or(0);
                self.pos += 1;
                self.buf |= (b as u64) << self.n;
                self.n += 8;
            }
        }
    }

    #[inline]
    fn bits(&mut self, k: u32) -> u32 {
        if k == 0 {
            return 0;
        }
        if self.n < k {
            self.refill();
        }
        let v = (self.buf & ((1u64 << k) - 1)) as u32;
        self.buf >>= k;
        self.n -= k;
        v
    }

    fn overrun(&self) -> bool {
        (self.pos as u64) * 8 - self.n as u64 > self.d.len() as u64 * 8
    }
}

const FAST: u32 = 10;

/// Canonical Huffman decoding table.
struct Huff {
    /// Indexed by the next FAST bits: `sym | len << 9`, 0 if the code is longer.
    fast: [u16; 1 << FAST],
    count: [u16; 16],
    sym: [u16; 320],
}

impl Huff {
    /// Builds a table from code lengths. Incomplete codes are allowed;
    /// over-subscribed ones are not.
    fn new(lens: &[u8]) -> Option<Box<Huff>> {
        let mut h = Box::new(Huff {
            fast: [0; 1 << FAST],
            count: [0; 16],
            sym: [0; 320],
        });
        if lens.len() > 320 {
            return None;
        }
        for &l in lens {
            if l > 15 {
                return None;
            }
            h.count[l as usize] += 1;
        }
        h.count[0] = 0;
        let mut left: i32 = 1;
        for l in 1..16 {
            left = (left << 1) - h.count[l] as i32;
            if left < 0 {
                return None;
            }
        }
        let mut offs = [0u16; 16];
        for l in 1..15 {
            offs[l + 1] = offs[l] + h.count[l];
        }
        let mut next = [0u32; 16];
        let mut code = 0u32;
        for (l, n) in next.iter_mut().enumerate().skip(1) {
            // RFC 1951 3.2.2, with count[0] = 0.
            code = (code + h.count[l - 1] as u32) << 1;
            *n = code;
        }
        for (s, &l) in lens.iter().enumerate() {
            if l == 0 {
                continue;
            }
            let l = l as usize;
            h.sym[offs[l] as usize] = s as u16;
            offs[l] += 1;
            let c = next[l];
            next[l] += 1;
            if l as u32 <= FAST {
                let mut rev = 0u32;
                for i in 0..l {
                    rev |= ((c >> i) & 1) << (l - 1 - i);
                }
                let e = s as u16 | (l as u16) << 9;
                let mut i = rev as usize;
                while i < 1 << FAST {
                    h.fast[i] = e;
                    i += 1 << l;
                }
            }
        }
        Some(h)
    }

    #[inline]
    fn decode(&self, b: &mut Bits) -> Option<u16> {
        if b.n < 15 {
            b.refill();
        }
        let e = self.fast[(b.buf & ((1 << FAST) - 1)) as usize];
        if e != 0 {
            let l = (e >> 9) as u32;
            b.buf >>= l;
            b.n -= l;
            return Some(e & 511);
        }
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for l in 1..16u32 {
            code |= ((b.buf >> (l - 1)) & 1) as i32;
            let count = self.count[l as usize] as i32;
            if code - first < count {
                b.buf >>= l;
                b.n -= l;
                return Some(self.sym[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

const LBASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEXT: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DBASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DEXT: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CLEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Decompresses a zlib stream, producing at most `limit` bytes. Returns the
/// output and whether the stream decoded without error. On error the output
/// holds what was decoded before it.
pub(crate) fn zlib(data: &[u8], limit: usize) -> (Vec<u8>, bool) {
    if data.len() < 2 {
        return (Vec::new(), false);
    }
    let (cmf, flg) = (data[0], data[1]);
    if cmf & 15 != 8
        || cmf >> 4 > 7
        || !(cmf as u16 * 256 + flg as u16).is_multiple_of(31)
        || flg & 0x20 != 0
    {
        return (Vec::new(), false);
    }
    inflate(&data[2..], limit)
}

/// Decompresses raw deflate data, producing at most `limit` bytes.
pub(crate) fn inflate(data: &[u8], limit: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(limit.min(64 << 20));
    let ok = inflate_into(data, limit, &mut out).is_some();
    out.truncate(limit);
    (out, ok)
}

fn inflate_into(data: &[u8], limit: usize, out: &mut Vec<u8>) -> Option<()> {
    let mut b = Bits {
        d: data,
        pos: 0,
        buf: 0,
        n: 0,
    };
    let mut fixed: Option<(Box<Huff>, Box<Huff>)> = None;
    loop {
        let last = b.bits(1);
        match b.bits(2) {
            0 => {
                // Stored block: drop to a byte boundary, then copy.
                let skip = b.n % 8;
                b.bits(skip);
                let len = b.bits(16);
                let nlen = b.bits(16);
                if len != !nlen & 0xFFFF || b.overrun() {
                    return None;
                }
                let start = b.pos - (b.n / 8) as usize;
                let src = data.get(start..start + len as usize)?;
                out.extend_from_slice(src);
                b = Bits {
                    d: data,
                    pos: start + len as usize,
                    buf: 0,
                    n: 0,
                };
            }
            1 => {
                if fixed.is_none() {
                    let mut l = [0u8; 288];
                    l[..144].fill(8);
                    l[144..256].fill(9);
                    l[256..280].fill(7);
                    l[280..].fill(8);
                    fixed = Some((Huff::new(&l)?, Huff::new(&[5; 30])?));
                }
                let (lit, dist) = fixed.as_ref()?;
                block(&mut b, lit, dist, out, limit)?;
            }
            2 => {
                let hlit = b.bits(5) as usize + 257;
                let hdist = b.bits(5) as usize + 1;
                let hclen = b.bits(4) as usize + 4;
                let mut cl = [0u8; 19];
                for &i in &CLEN_ORDER[..hclen] {
                    cl[i] = b.bits(3) as u8;
                }
                let ch = Huff::new(&cl)?;
                let mut lens = [0u8; 320];
                let mut i = 0;
                while i < hlit + hdist {
                    let s = ch.decode(&mut b)?;
                    let (v, rep) = match s {
                        0..=15 => (s as u8, 1),
                        16 => (*lens.get(i.checked_sub(1)?)?, 3 + b.bits(2) as usize),
                        17 => (0, 3 + b.bits(3) as usize),
                        _ => (0, 11 + b.bits(7) as usize),
                    };
                    if i + rep > hlit + hdist || b.overrun() {
                        return None;
                    }
                    lens[i..i + rep].fill(v);
                    i += rep;
                }
                let lit = Huff::new(&lens[..hlit])?;
                let dist = Huff::new(&lens[hlit..hlit + hdist])?;
                block(&mut b, &lit, &dist, out, limit)?;
            }
            _ => return None,
        }
        if b.overrun() {
            return None;
        }
        if last == 1 || out.len() >= limit {
            return Some(());
        }
    }
}

fn block(b: &mut Bits, lit: &Huff, dist: &Huff, out: &mut Vec<u8>, limit: usize) -> Option<()> {
    loop {
        let s = lit.decode(b)?;
        if s < 256 {
            out.push(s as u8);
        } else if s == 256 {
            return Some(());
        } else {
            let i = s as usize - 257;
            let len = *LBASE.get(i)? as usize + b.bits(*LEXT.get(i)? as u32) as usize;
            let ds = dist.decode(b)? as usize;
            let d = *DBASE.get(ds)? as usize + b.bits(*DEXT.get(ds)? as u32) as usize;
            if d > out.len() {
                return None;
            }
            let start = out.len() - d;
            if d >= len {
                out.extend_from_within(start..start + len);
            } else {
                for k in 0..len {
                    let v = out[start + k];
                    out.push(v);
                }
            }
        }
        if out.len() >= limit {
            return Some(());
        }
        if b.overrun() {
            return None;
        }
    }
}
