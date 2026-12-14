// SPDX-License-Identifier: GPL-3.0-only
//! A small X11 client speaking the core protocol and MIT-SHM directly over
//! the X server's Unix socket. No Xlib, no xcb.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;

fn err(msg: &str) -> io::Error {
    io::Error::other(msg.to_string())
}

fn pad4(n: usize) -> usize {
    (4 - (n % 4)) % 4
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn i16_at(b: &[u8], o: usize) -> i16 {
    i16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Builder for one request; the length field is filled in by `Conn::send`.
struct Req(Vec<u8>);

impl Req {
    fn new(opcode: u8, data: u8) -> Req {
        Req(vec![opcode, data, 0, 0])
    }
    fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    fn u16(mut self, v: u16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn i16(mut self, v: i16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        let p = pad4(self.0.len());
        self.0.extend(std::iter::repeat_n(0, p));
        self
    }
}

pub struct Screen {
    pub root: u32,
    pub root_visual: u32,
    pub root_depth: u8,
    pub width: u16,
    pub height: u16,
    pub width_mm: u16,
}

/// Low level events that ugui cares about.
#[derive(Debug, Clone)]
pub enum XEvent {
    KeyPress { keycode: u8, state: u16 },
    KeyRelease { keycode: u8, state: u16 },
    ButtonPress { button: u8, x: i16, y: i16, state: u16, time: u32 },
    ButtonRelease { button: u8, x: i16, y: i16, state: u16 },
    Motion { x: i16, y: i16, state: u16 },
    Leave,
    FocusIn,
    FocusOut,
    Expose,
    /// false when the window cannot be seen at all (e.g. on another tag)
    Visibility(bool),
    Configure { width: u16, height: u16 },
    ClientMessage { atom: u32, data0: u32 },
    KeyboardMapping,
    ShmCompletion,
    SelectionRequest { time: u32, requestor: u32, selection: u32, target: u32, property: u32 },
    SelectionNotify { property: u32 },
    Other,
}

pub struct Conn {
    sock: UnixStream,
    out: Vec<u8>,
    inbuf: Vec<u8>,
    seq: u16,
    id_base: u32,
    id_inc: u32,
    id_next: u32,
    pub screen: Screen,
    pub min_keycode: u8,
    pub max_keycode: u8,
    max_request_bytes: usize,
    events: VecDeque<XEvent>,
    shm_major: u8,
    shm_event: u8,
}

/// Reads the MIT-MAGIC-COOKIE-1 for display `num` from the Xauthority file.
fn read_cookie(num: &str) -> Option<Vec<u8>> {
    let path = std::env::var_os("XAUTHORITY").map(std::path::PathBuf::from).or_else(|| {
        std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".Xauthority"))
    })?;
    let data = std::fs::read(path).ok()?;
    let mut p = 0usize;
    let rd = |p: &mut usize| -> Option<Vec<u8>> {
        let n = u16::from_be_bytes([*data.get(*p)?, *data.get(*p + 1)?]) as usize;
        let s = data.get(*p + 2..*p + 2 + n)?.to_vec();
        *p += 2 + n;
        Some(s)
    };
    let mut fallback = None;
    while p + 2 <= data.len() {
        let _family = u16::from_be_bytes([data[p], data[p + 1]]);
        p += 2;
        let _addr = rd(&mut p)?;
        let number = rd(&mut p)?;
        let name = rd(&mut p)?;
        let cookie = rd(&mut p)?;
        if name == b"MIT-MAGIC-COOKIE-1" {
            if number == num.as_bytes() {
                return Some(cookie);
            }
            if number.is_empty() && fallback.is_none() {
                fallback = Some(cookie);
            }
        }
    }
    fallback
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    fn shmget(key: i32, size: usize, flags: i32) -> i32;
    fn shmat(id: i32, addr: *const u8, flags: i32) -> *mut u8;
    fn shmdt(addr: *const u8) -> i32;
    fn shmctl(id: i32, cmd: i32, buf: *mut u8) -> i32;
}

/// Waits until one of the file descriptors is readable or the timeout (ms,
/// negative = forever) passes. Returns which ones are readable.
pub fn poll_read(fds: &[i32], timeout_ms: i32) -> Vec<bool> {
    let mut p: Vec<PollFd> = fds.iter().map(|&fd| PollFd { fd, events: 1, revents: 0 }).collect();
    // SAFETY: p is a valid array of pollfd structs of the given length.
    let r = unsafe { poll(p.as_mut_ptr(), p.len() as u64, timeout_ms) };
    if r <= 0 {
        return vec![false; fds.len()];
    }
    p.iter().map(|x| x.revents != 0).collect()
}

/// A System V shared memory segment attached both here and in the X server.
pub struct ShmSeg {
    pub xid: u32,
    shmid: i32,
    ptr: *mut u8,
    pub size: usize,
}

impl ShmSeg {
    pub fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: ptr is a live mapping of `size` bytes, page aligned.
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u32, self.size / 4) }
    }
}

impl Drop for ShmSeg {
    fn drop(&mut self) {
        // SAFETY: ptr came from shmat and is detached once.
        unsafe {
            shmdt(self.ptr);
        }
    }
}

impl Conn {
    pub fn connect() -> io::Result<Conn> {
        let display = std::env::var("DISPLAY").map_err(|_| err("DISPLAY is not set"))?;
        let rest = display.strip_prefix("unix").unwrap_or(&display);
        let rest = rest.strip_prefix(':').ok_or_else(|| err("only local X displays are supported"))?;
        let num = rest.split('.').next().unwrap_or("0").to_string();
        let sock = UnixStream::connect(format!("/tmp/.X11-unix/X{num}"))?;
        let cookie = read_cookie(&num).unwrap_or_default();
        let auth_name: &[u8] = if cookie.is_empty() { b"" } else { b"MIT-MAGIC-COOKIE-1" };
        let mut setup = vec![b'l', 0];
        setup.extend_from_slice(&11u16.to_le_bytes());
        setup.extend_from_slice(&0u16.to_le_bytes());
        setup.extend_from_slice(&(auth_name.len() as u16).to_le_bytes());
        setup.extend_from_slice(&(cookie.len() as u16).to_le_bytes());
        setup.extend_from_slice(&[0, 0]);
        setup.extend_from_slice(auth_name);
        setup.extend(std::iter::repeat_n(0, pad4(auth_name.len())));
        setup.extend_from_slice(&cookie);
        setup.extend(std::iter::repeat_n(0, pad4(cookie.len())));
        let mut sock2 = sock.try_clone()?;
        sock2.write_all(&setup)?;
        let mut head = [0u8; 8];
        sock2.read_exact(&mut head)?;
        let extra = u16_at(&head, 6) as usize * 4;
        let mut body = vec![0u8; extra];
        sock2.read_exact(&mut body)?;
        if head[0] != 1 {
            let n = head[1] as usize;
            let reason = String::from_utf8_lossy(&body[..n.min(body.len())]).to_string();
            return Err(err(&format!("X server refused connection: {reason}")));
        }
        // body offsets are relative to byte 8 of the reply
        let id_base = u32_at(&body, 4);
        let id_mask = u32_at(&body, 8);
        let vendor_len = u16_at(&body, 16) as usize;
        let max_req = u16_at(&body, 18) as usize;
        let num_formats = body[21] as usize;
        let min_keycode = body[26];
        let max_keycode = body[27];
        let mut o = 32 + vendor_len + pad4(vendor_len) + 8 * num_formats;
        let screen = Screen {
            root: u32_at(&body, o),
            width: u16_at(&body, o + 20),
            height: u16_at(&body, o + 22),
            width_mm: u16_at(&body, o + 24),
            root_visual: u32_at(&body, o + 32),
            root_depth: body[o + 38],
        };
        o += 40;
        let _ = o;
        let mut c = Conn {
            sock,
            out: Vec::with_capacity(4096),
            inbuf: Vec::with_capacity(4096),
            seq: 0,
            id_base,
            id_inc: id_mask.isolate_lowest_one(),
            id_next: 0,
            screen,
            min_keycode,
            max_keycode,
            max_request_bytes: max_req * 4,
            events: VecDeque::new(),
            shm_major: 0,
            shm_event: 0,
        };
        if c.screen.root_depth != 24 && c.screen.root_depth != 32 {
            return Err(err("only 24-bit TrueColor X displays are supported"));
        }
        if let Some((major, ev)) = c.query_extension("MIT-SHM")? {
            c.shm_major = major;
            c.shm_event = ev;
        }
        Ok(c)
    }

    pub fn fd(&self) -> i32 {
        self.sock.as_raw_fd()
    }

    pub fn new_id(&mut self) -> u32 {
        self.id_next += self.id_inc;
        self.id_base | self.id_next
    }

    fn send(&mut self, mut r: Req) -> u16 {
        let len = r.0.len() / 4;
        r.0[2..4].copy_from_slice(&(len as u16).to_le_bytes());
        self.out.extend_from_slice(&r.0);
        self.seq = self.seq.wrapping_add(1);
        if self.out.len() > 64 * 1024 {
            let _ = self.flush();
        }
        self.seq
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if !self.out.is_empty() {
            let r = (&self.sock).write_all(&self.out);
            self.out.clear();
            r?;
        }
        Ok(())
    }

    /// Reads whatever is available (blocking for at least one byte).
    fn fill(&mut self) -> io::Result<()> {
        let mut buf = [0u8; 16384];
        let n = (&self.sock).read(&mut buf)?;
        if n == 0 {
            return Err(err("X server closed the connection"));
        }
        self.inbuf.extend_from_slice(&buf[..n]);
        Ok(())
    }

    /// Splits off one complete packet from the input buffer, if present.
    fn take_packet(&mut self) -> Option<Vec<u8>> {
        if self.inbuf.len() < 32 {
            return None;
        }
        let len = if self.inbuf[0] == 1 { 32 + u32_at(&self.inbuf, 4) as usize * 4 } else { 32 };
        if self.inbuf.len() < len {
            return None;
        }
        let rest = self.inbuf.split_off(len);
        Some(std::mem::replace(&mut self.inbuf, rest))
    }

    fn handle_packet(&mut self, p: &[u8]) {
        match p[0] {
            0 => {
                eprintln!(
                    "ugui: X error {} (request {}.{}, value {:#x})",
                    p[1],
                    p[10],
                    u16_at(p, 8),
                    u32_at(p, 4)
                );
            }
            1 => {}
            t => {
                let e = self.parse_event(t & 0x7f, p);
                self.events.push_back(e);
            }
        }
    }

    fn parse_event(&self, t: u8, p: &[u8]) -> XEvent {
        match t {
            2 => XEvent::KeyPress { keycode: p[1], state: u16_at(p, 28) },
            3 => XEvent::KeyRelease { keycode: p[1], state: u16_at(p, 28) },
            4 => XEvent::ButtonPress {
                button: p[1],
                x: i16_at(p, 24),
                y: i16_at(p, 26),
                state: u16_at(p, 28),
                time: u32_at(p, 4),
            },
            5 => XEvent::ButtonRelease { button: p[1], x: i16_at(p, 24), y: i16_at(p, 26), state: u16_at(p, 28) },
            6 => XEvent::Motion { x: i16_at(p, 24), y: i16_at(p, 26), state: u16_at(p, 28) },
            8 => XEvent::Leave,
            9 => XEvent::FocusIn,
            10 => XEvent::FocusOut,
            // Expose, and GraphicsExpose: a copy_area found part of its
            // source hidden
            12 | 13 => XEvent::Expose,
            15 => XEvent::Visibility(p[8] != 2),
            22 => XEvent::Configure { width: u16_at(p, 20), height: u16_at(p, 22) },
            30 => XEvent::SelectionRequest {
                time: u32_at(p, 4),
                requestor: u32_at(p, 12),
                selection: u32_at(p, 16),
                target: u32_at(p, 20),
                property: u32_at(p, 24),
            },
            31 => XEvent::SelectionNotify { property: u32_at(p, 20) },
            33 => XEvent::ClientMessage { atom: u32_at(p, 8), data0: u32_at(p, 12) },
            34 => {
                if p[4] == 1 {
                    XEvent::KeyboardMapping
                } else {
                    XEvent::Other
                }
            }
            t if self.shm_major != 0 && t == self.shm_event => XEvent::ShmCompletion,
            _ => XEvent::Other,
        }
    }

    /// Waits for the reply (or error) to request `seq`, queueing events.
    fn reply(&mut self, seq: u16) -> io::Result<Vec<u8>> {
        self.flush()?;
        loop {
            while let Some(p) = self.take_packet() {
                if (p[0] == 1 || p[0] == 0) && u16_at(&p, 2) == seq {
                    if p[0] == 0 {
                        return Err(err(&format!("X error {} for request {}", p[1], p[10])));
                    }
                    return Ok(p);
                }
                self.handle_packet(&p);
            }
            self.fill()?;
        }
    }

    /// Reads all events that are available without blocking further.
    pub fn poll_events(&mut self, block: bool) -> io::Result<()> {
        if block {
            self.fill()?;
        } else {
            while poll_read(&[self.fd()], 0)[0] {
                self.fill()?;
            }
        }
        while let Some(p) = self.take_packet() {
            self.handle_packet(&p);
        }
        Ok(())
    }

    pub fn next_event(&mut self) -> Option<XEvent> {
        self.events.pop_front()
    }

    pub fn has_buffered_input(&self) -> bool {
        !self.events.is_empty() || self.inbuf.len() >= 32
    }

    pub fn intern_atom(&mut self, name: &str) -> io::Result<u32> {
        let seq = self.send(Req::new(16, 0).u16(name.len() as u16).u16(0).bytes(name.as_bytes()));
        let r = self.reply(seq)?;
        Ok(u32_at(&r, 8))
    }

    fn query_extension(&mut self, name: &str) -> io::Result<Option<(u8, u8)>> {
        let seq = self.send(Req::new(98, 0).u16(name.len() as u16).u16(0).bytes(name.as_bytes()));
        let r = self.reply(seq)?;
        Ok(if r[8] != 0 { Some((r[9], r[10])) } else { None })
    }

    pub fn create_window(&mut self, w: u16, h: u16, bg: u32) -> u32 {
        let id = self.new_id();
        // event mask: KeyPress KeyRelease ButtonPress ButtonRelease LeaveWindow
        // PointerMotion Exposure StructureNotify FocusChange
        let mask = 0x1 | 0x2 | 0x4 | 0x8 | 0x20 | 0x40 | 0x8000 | 0x10000 | 0x20000 | 0x200000;
        let r = Req::new(1, self.screen.root_depth)
            .u32(id)
            .u32(self.screen.root)
            .i16(0)
            .i16(0)
            .u16(w)
            .u16(h)
            .u16(0)
            .u16(1)
            .u32(self.screen.root_visual)
            .u32(0x2 | 0x10 | 0x800)
            .u32(bg)
            .u32(1) // NorthWestGravity
            .u32(mask);
        self.send(r);
        id
    }

    pub fn map_window(&mut self, w: u32) {
        self.send(Req::new(8, 0).u32(w));
    }

    pub fn change_property(&mut self, win: u32, prop: u32, ty: u32, format: u8, data: &[u8]) {
        let units = data.len() / (format as usize / 8);
        let r = Req::new(18, 0)
            .u32(win)
            .u32(prop)
            .u32(ty)
            .u8(format)
            .u8(0)
            .u16(0)
            .u32(units as u32)
            .bytes(data);
        self.send(r);
    }

    pub fn create_gc(&mut self, drawable: u32) -> u32 {
        let id = self.new_id();
        // graphics-exposures off
        self.send(Req::new(55, 0).u32(id).u32(drawable).u32(0x10000).u32(0));
        id
    }

    /// Creates a cursor from the standard "cursor" font glyph number.
    pub fn font_cursor(&mut self, glyph: u16) -> u32 {
        let font = self.new_id();
        let name = b"cursor";
        self.send(Req::new(45, 0).u32(font).u16(name.len() as u16).u16(0).bytes(name));
        let id = self.new_id();
        let r = Req::new(94, 0)
            .u32(id)
            .u32(font)
            .u32(font)
            .u16(glyph)
            .u16(glyph + 1)
            .u16(0)
            .u16(0)
            .u16(0)
            .u16(0xffff)
            .u16(0xffff)
            .u16(0xffff);
        self.send(r);
        self.send(Req::new(46, 0).u32(font)); // CloseFont
        id
    }

    /// Grabs a key on the root window with any modifiers, so its presses
    /// reach us whichever window has focus.
    pub fn grab_key(&mut self, keycode: u8) {
        let root = self.screen.root;
        self.send(Req::new(33, 1).u32(root).u16(0x8000).u8(keycode).u8(1).u8(1).u8(0).u16(0));
    }

    pub fn ungrab_key(&mut self, keycode: u8) {
        let root = self.screen.root;
        self.send(Req::new(34, keycode).u32(root).u16(0x8000).u16(0));
    }

    pub fn set_cursor(&mut self, win: u32, cursor: u32) {
        self.send(Req::new(2, 0).u32(win).u32(0x4000).u32(cursor));
    }

    /// Returns (keysyms_per_keycode, keysyms) for all keycodes.
    pub fn keyboard_mapping(&mut self) -> io::Result<(usize, Vec<u32>)> {
        let count = self.max_keycode - self.min_keycode + 1;
        let seq = self.send(Req::new(101, 0).u8(self.min_keycode).u8(count).u16(0));
        let r = self.reply(seq)?;
        let per = r[1] as usize;
        let n = u32_at(&r, 4) as usize;
        let syms = (0..n).map(|i| u32_at(&r, 32 + i * 4)).collect();
        Ok((per, syms))
    }

    pub fn has_shm(&self) -> bool {
        self.shm_major != 0
    }

    /// Creates a shared memory segment of `size` bytes and attaches it to
    /// the server. Returns None if anything fails (e.g. remote display).
    pub fn shm_create(&mut self, size: usize) -> Option<ShmSeg> {
        if self.shm_major == 0 {
            return None;
        }
        // SAFETY: plain System V shm calls; results are checked.
        let (shmid, ptr) = unsafe {
            let id = shmget(0, size, 0o1000 | 0o600);
            if id < 0 {
                return None;
            }
            let ptr = shmat(id, std::ptr::null(), 0);
            if ptr as isize == -1 {
                shmctl(id, 0, std::ptr::null_mut());
                return None;
            }
            (id, ptr)
        };
        let xid = self.new_id();
        self.send(Req::new(self.shm_major, 1).u32(xid).u32(shmid as u32).u8(0).u8(0).u16(0));
        // round trip (GetInputFocus) so we know whether the attach worked
        let seq = self.send(Req::new(43, 0));
        let attach_seq = seq.wrapping_sub(1);
        let ok = self.reply_checked(attach_seq, seq);
        // SAFETY: marks the segment for removal once both sides detach.
        unsafe {
            shmctl(shmid, 0, std::ptr::null_mut());
        }
        let seg = ShmSeg { xid, shmid, ptr, size };
        if !ok {
            return None;
        }
        Some(seg)
    }

    /// Waits for the reply to `sync_seq`; returns false if `check_seq` failed.
    fn reply_checked(&mut self, check_seq: u16, sync_seq: u16) -> bool {
        if self.flush().is_err() {
            return false;
        }
        let mut ok = true;
        loop {
            while let Some(p) = self.take_packet() {
                let s = u16_at(&p, 2);
                if p[0] == 0 && s == check_seq {
                    ok = false;
                    continue;
                }
                if (p[0] == 1 || p[0] == 0) && s == sync_seq {
                    return ok;
                }
                self.handle_packet(&p);
            }
            if self.fill().is_err() {
                return false;
            }
        }
    }

    /// Round trip: returns once the server has processed every request.
    pub fn sync(&mut self) -> io::Result<()> {
        let seq = self.send(Req::new(43, 0));
        self.reply(seq).map(|_| ())
    }

    pub fn shm_detach(&mut self, seg: &ShmSeg) {
        let _ = seg.shmid;
        self.send(Req::new(self.shm_major, 2).u32(seg.xid));
    }

    #[allow(clippy::too_many_arguments)]
    /// Copies a rectangle of the window within itself (CopyArea).
    #[allow(clippy::too_many_arguments)]
    pub fn copy_area(&mut self, win: u32, gc: u32, sx: i16, sy: i16, dx: i16, dy: i16, w: u16, h: u16) {
        let r = Req::new(62, 0).u32(win).u32(win).u32(gc).i16(sx).i16(sy).i16(dx).i16(dy).u16(w).u16(h);
        self.send(r);
    }

    pub fn shm_put_image(&mut self, win: u32, gc: u32, seg: &ShmSeg, total_w: u16, total_h: u16, x: u16, y: u16, w: u16, h: u16) {
        let r = Req::new(self.shm_major, 3)
            .u32(win)
            .u32(gc)
            .u16(total_w)
            .u16(total_h)
            .u16(x)
            .u16(y)
            .u16(w)
            .u16(h)
            .i16(x as i16)
            .i16(y as i16)
            .u8(self.screen.root_depth)
            .u8(2) // ZPixmap
            .u8(0) // no completion event; we sync instead
            .u8(0)
            .u32(seg.xid)
            .u32(0);
        self.send(r);
    }

    /// Uploads pixels (0x00RRGGBB, stride = w) with plain PutImage, in chunks
    /// that fit the server's maximum request size.
    pub fn put_image(&mut self, win: u32, gc: u32, px: &[u32], w: u16, y0: u16, h: u16) {
        let row_bytes = w as usize * 4;
        let max_rows = ((self.max_request_bytes.saturating_sub(64)) / row_bytes.max(1)).max(1);
        let mut y = y0 as usize;
        let end = y0 as usize + h as usize;
        while y < end {
            let rows = max_rows.min(end - y);
            let mut r = Req::new(72, 2)
                .u32(win)
                .u32(gc)
                .u16(w)
                .u16(rows as u16)
                .i16(0)
                .i16(y as i16)
                .u8(0)
                .u8(self.screen.root_depth)
                .u16(0);
            r.0.reserve(rows * row_bytes);
            for p in &px[y * w as usize..(y + rows) * w as usize] {
                r.0.extend_from_slice(&p.to_le_bytes());
            }
            self.send(r);
            let _ = self.flush();
            y += rows;
        }
    }

    pub fn set_selection_owner(&mut self, owner: u32, selection: u32, time: u32) {
        self.send(Req::new(22, 0).u32(owner).u32(selection).u32(time));
    }

    pub fn convert_selection(&mut self, requestor: u32, selection: u32, target: u32, property: u32) {
        self.send(Req::new(24, 0).u32(requestor).u32(selection).u32(target).u32(property).u32(0));
    }

    /// GetProperty with delete; returns the raw bytes.
    /// Reads a window property. `delete` also removes it, as a clipboard
    /// receiver must; never pass true for a property that is not ours
    /// (e.g. the root window's resource database).
    pub fn get_property(&mut self, win: u32, prop: u32, delete: bool) -> io::Result<Vec<u8>> {
        let seq = self.send(Req::new(20, delete as u8).u32(win).u32(prop).u32(0).u32(0).u32(1 << 24));
        let r = self.reply(seq)?;
        let format = r[1] as usize;
        let n = u32_at(&r, 16) as usize * (format / 8).max(1);
        Ok(r.get(32..32 + n).unwrap_or(&[]).to_vec())
    }

    /// Sends a SelectionNotify event to `requestor`.
    pub fn send_selection_notify(&mut self, requestor: u32, selection: u32, target: u32, property: u32, time: u32) {
        let mut ev = [0u8; 32];
        ev[0] = 31;
        ev[4..8].copy_from_slice(&time.to_le_bytes());
        ev[8..12].copy_from_slice(&requestor.to_le_bytes());
        ev[12..16].copy_from_slice(&selection.to_le_bytes());
        ev[16..20].copy_from_slice(&target.to_le_bytes());
        ev[20..24].copy_from_slice(&property.to_le_bytes());
        self.send(Req::new(25, 0).u32(requestor).u32(0).bytes(&ev));
    }
}

/// Keysym to character for the keysym ranges we care about.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    match ks {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(ks),
        0x0100_0000..=0x0110_ffff => char::from_u32(ks - 0x0100_0000),
        0x1a1..=0x1ff => {
            // Latin-2 keysyms (Slovenian, Croatian, Czech, Polish, ...)
            const L2: [u16; 95] = [
                0x104, 0x2d8, 0x141, 0, 0x13d, 0x15a, 0, 0, 0x160, 0x15e, 0x164, 0x179, 0, 0x17d, 0x17b, 0, 0x105,
                0x2db, 0x142, 0, 0x13e, 0x15b, 0x2c7, 0, 0x161, 0x15f, 0x165, 0x17a, 0x2dd, 0x17e, 0x17c, 0x154, 0,
                0, 0x102, 0, 0x139, 0x106, 0, 0x10c, 0, 0x118, 0, 0x11a, 0, 0, 0x10e, 0x110, 0x143, 0x147, 0, 0,
                0x150, 0, 0, 0x158, 0x16e, 0, 0x170, 0, 0, 0x162, 0, 0x155, 0, 0, 0x103, 0, 0x13a, 0x107, 0,
                0x10d, 0, 0x119, 0, 0x11b, 0, 0, 0x10f, 0x111, 0x144, 0x148, 0, 0, 0x151, 0, 0, 0x159, 0x16f, 0,
                0x171, 0, 0, 0x163, 0x2d9,
            ];
            let v = L2[(ks - 0x1a1) as usize];
            if v == 0 { char::from_u32(ks - 0x1a1 + 0xa1) } else { char::from_u32(v as u32) }
        }
        0xffaa..=0xffb9 => {
            // keypad * + , - . / 0-9
            b"*+,-./0123456789".get((ks - 0xffaa) as usize).map(|&b| b as char)
        }
        _ => None,
    }
}
