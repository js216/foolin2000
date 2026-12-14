// SPDX-License-Identifier: GPL-3.0-only
//! Socket connection and packet framing for the Pulse native protocol.
//!
//! Every packet starts with a 20-byte descriptor of five big-endian u32s:
//! payload length, channel, offset high, offset low, flags. Channel
//! `u32::MAX` carries control packets (a tagstruct); any other channel
//! carries audio data for the stream with that channel index.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Instant;

pub const CONTROL_CHANNEL: u32 = u32::MAX;
const HEADER_LEN: usize = 20;
/// Refuse packets larger than this; the protocol's own limit is 16 MiB.
const MAX_PACKET: usize = 16 * 1024 * 1024;

pub enum Packet {
    /// A control packet (tagstruct payload).
    Control(Vec<u8>),
    /// Audio data on a stream channel (we only play, so these are ignored).
    Memblock,
    /// A shared-memory release/revoke notice or other packet we skip.
    Other,
}

pub struct Conn {
    sock: UnixStream,
    inbuf: Vec<u8>,
    /// Read timeout currently set on the socket, to avoid redundant syscalls.
    cur_timeout: Option<std::time::Duration>,
}

/// Where to connect: `$PULSE_SERVER` (`unix:/path` or a bare path; the
/// first usable entry of a space-separated list), else
/// `$XDG_RUNTIME_DIR/pulse/native`.
pub fn server_path() -> io::Result<PathBuf> {
    if let Ok(list) = std::env::var("PULSE_SERVER") {
        for entry in list.split_whitespace() {
            // Entries may be prefixed with "{machine-id}"; skip that part.
            let entry = match entry.strip_prefix('{') {
                Some(rest) => rest.split_once('}').map(|(_, e)| e).unwrap_or(""),
                None => entry,
            };
            if let Some(p) = entry.strip_prefix("unix:") {
                return Ok(PathBuf::from(p));
            }
            if entry.starts_with('/') {
                return Ok(PathBuf::from(entry));
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("PULSE_SERVER={list:?} names no unix socket"),
        ));
    }
    let runtime = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            use std::os::unix::fs::MetadataExt;
            let uid = std::fs::metadata("/proc/self")?.uid();
            PathBuf::from(format!("/run/user/{uid}"))
        }
    };
    Ok(runtime.join("pulse").join("native"))
}

/// The auth cookie: `~/.config/pulse/cookie` if present and 256 bytes
/// long, otherwise 256 zero bytes (PipeWire does not check it).
pub fn cookie() -> Vec<u8> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    if let Some(dir) = dir
        && let Ok(c) = std::fs::read(dir.join("pulse").join("cookie"))
        && c.len() == 256
    {
        return c;
    }
    vec![0; 256]
}

impl Conn {
    pub fn connect() -> io::Result<Conn> {
        let path = server_path()?;
        let sock = UnixStream::connect(&path).map_err(|e| {
            io::Error::new(e.kind(), format!("connecting to {}: {e}", path.display()))
        })?;
        Ok(Conn {
            sock,
            inbuf: Vec::new(),
            cur_timeout: None,
        })
    }

    fn send_packet(&mut self, channel: u32, flags: u32, payload: &[u8]) -> io::Result<()> {
        let mut pkt = Vec::with_capacity(HEADER_LEN + payload.len());
        for v in [payload.len() as u32, channel, 0, 0, flags] {
            pkt.extend_from_slice(&v.to_be_bytes());
        }
        pkt.extend_from_slice(payload);
        self.sock.write_all(&pkt)
    }

    pub fn send_control(&mut self, tagstruct: &[u8]) -> io::Result<()> {
        self.send_packet(CONTROL_CHANNEL, 0, tagstruct)
    }

    /// Send audio on a stream channel, appended at the write index
    /// (offset 0, seek mode "relative").
    pub fn send_data(&mut self, channel: u32, data: &[u8]) -> io::Result<()> {
        self.send_packet(channel, 0, data)
    }

    /// Take one complete packet out of the receive buffer, if there is one.
    pub fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        if self.inbuf.len() < HEADER_LEN {
            return Ok(None);
        }
        let word = |i: usize| u32::from_be_bytes(self.inbuf[i * 4..i * 4 + 4].try_into().unwrap());
        let len = word(0) as usize;
        let channel = word(1);
        let flags = word(4);
        if len > MAX_PACKET {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized packet",
            ));
        }
        if self.inbuf.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let payload: Vec<u8> = self.inbuf[HEADER_LEN..HEADER_LEN + len].to_vec();
        self.inbuf.drain(..HEADER_LEN + len);
        Ok(Some(if channel != CONTROL_CHANNEL {
            Packet::Memblock
        } else if flags != 0 {
            Packet::Other
        } else {
            Packet::Control(payload)
        }))
    }

    /// Read whatever the server has sent into the receive buffer, waiting
    /// at most until `deadline` (forever for `None`). Returns false if the
    /// deadline passed with nothing to read.
    pub fn fill(&mut self, deadline: Option<Instant>) -> io::Result<bool> {
        let timeout = match deadline {
            None => None,
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    // A zero read timeout is not allowed; poll instead.
                    self.sock.set_nonblocking(true)?;
                    let r = self.read_once();
                    self.sock.set_nonblocking(false)?;
                    return r;
                }
                Some(left)
            }
        };
        if timeout != self.cur_timeout {
            self.sock.set_read_timeout(timeout)?;
            self.cur_timeout = timeout;
        }
        self.read_once()
    }

    fn read_once(&mut self) -> io::Result<bool> {
        let mut buf = [0u8; 16384];
        loop {
            match self.sock.read(&mut buf) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "sound server closed the connection",
                    ));
                }
                Ok(n) => {
                    self.inbuf.extend_from_slice(&buf[..n]);
                    return Ok(true);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
    }
}
