// SPDX-License-Identifier: GPL-3.0-only
//! A minimal client for the PulseAudio native protocol, written against
//! std only, for playing float32 audio through PulseAudio or PipeWire's
//! Pulse server.
//!
//! ```no_run
//! let mut p = fpulse::Playback::open("demo", "beep", 48000, 2)?;
//! let silence = vec![0.0f32; 48000 * 2];
//! p.write(&silence)?;
//! p.drain()?;
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! The server is found through `$PULSE_SERVER` (`unix:/path`) or else
//! `$XDG_RUNTIME_DIR/pulse/native`. Data travels over the socket itself;
//! shared memory is not used.

mod conn;
mod tagstruct;

use conn::{Conn, Packet};
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tagstruct::{Proplist, Reader, SampleSpec, Writer};

/// The protocol version we speak; the server may speak an older one.
const PROTOCOL_VERSION: u32 = 32;
/// Oldest server protocol we accept (proplists arrived in 13).
const MIN_PROTOCOL_VERSION: u32 = 13;

/// Target amount of audio buffered in the server, in milliseconds.
const TARGET_BUFFER_MS: u32 = 200;
/// Largest audio packet we send, in bytes.
const MAX_CHUNK_BYTES: usize = 32 * 1024;

const SAMPLE_FLOAT32LE: u8 = 5;
const VOLUME_NORM: u32 = 0x10000;
const INVALID_INDEX: u32 = u32::MAX;
const NO_TAG: u32 = u32::MAX;

mod cmd {
    pub const ERROR: u32 = 0;
    pub const REPLY: u32 = 2;
    pub const CREATE_PLAYBACK_STREAM: u32 = 3;
    pub const DELETE_PLAYBACK_STREAM: u32 = 4;
    pub const AUTH: u32 = 8;
    pub const SET_CLIENT_NAME: u32 = 9;
    pub const DRAIN_PLAYBACK_STREAM: u32 = 12;
    pub const GET_PLAYBACK_LATENCY: u32 = 14;
    // (36 is SET_SINK_VOLUME: a device, never ours to change)
    pub const SET_SINK_INPUT_VOLUME: u32 = 37;
    pub const CORK_PLAYBACK_STREAM: u32 = 41;
    pub const FLUSH_PLAYBACK_STREAM: u32 = 42;
    pub const REQUEST: u32 = 61;
    pub const PLAYBACK_STREAM_KILLED: u32 = 64;
}

/// Channel positions for `channels` interleaved channels, in the usual
/// WAV/FLAC order (FL FR FC LFE RL RR SL SR); more than 8 become AUX.
fn channel_map(channels: u8) -> Vec<u8> {
    const MONO: u8 = 0;
    const FL: u8 = 1;
    const FR: u8 = 2;
    const FC: u8 = 3;
    const RC: u8 = 4;
    const RL: u8 = 5;
    const RR: u8 = 6;
    const LFE: u8 = 7;
    const SL: u8 = 10;
    const SR: u8 = 11;
    const AUX0: u8 = 12;
    match channels {
        1 => vec![MONO],
        2 => vec![FL, FR],
        3 => vec![FL, FR, FC],
        4 => vec![FL, FR, RL, RR],
        5 => vec![FL, FR, FC, RL, RR],
        6 => vec![FL, FR, FC, LFE, RL, RR],
        7 => vec![FL, FR, FC, LFE, RC, SL, SR],
        8 => vec![FL, FR, FC, LFE, RL, RR, SL, SR],
        n => (0..n).map(|i| AUX0 + i).collect(),
    }
}

fn error_name(code: u32) -> &'static str {
    const NAMES: [&str; 27] = [
        "ok",
        "access denied",
        "unknown command",
        "invalid argument",
        "entity exists",
        "no such entity",
        "connection refused",
        "protocol error",
        "timeout",
        "no authentication key",
        "internal error",
        "connection terminated",
        "entity killed",
        "invalid server",
        "module initialization failed",
        "bad state",
        "no data",
        "incompatible protocol version",
        "data too large",
        "not supported",
        "unknown error",
        "no such extension",
        "obsolete functionality",
        "missing implementation",
        "client forked",
        "input/output error",
        "device busy",
    ];
    NAMES.get(code as usize).copied().unwrap_or("unknown error")
}

/// A reply to one of our commands: the tagstruct after command and tag,
/// or the server's error code.
type Reply = Result<Vec<u8>, u32>;

/// A float32le interleaved playback stream on a Pulse server.
///
/// All methods are blocking and talk to the server synchronously.
/// Notifications the server sends in between replies (buffer requests,
/// underflows, stream moves, ...) are handled as they arrive.
pub struct Playback {
    conn: Conn,
    /// Negotiated protocol version.
    version: u32,
    next_tag: u32,
    /// The stream's channel index, used in commands and data packets.
    channel: u32,
    /// the server's index for our stream, to set its volume
    sink_input: u32,
    rate: u32,
    channels: u8,
    frame_bytes: usize,
    /// Bytes the server asked for that we have not sent yet.
    requested: usize,
    paused: bool,
    /// Set when the server killed the stream (e.g. its sink went away).
    killed: bool,
}

impl Playback {
    /// Connect and create a float32le interleaved playback stream.
    ///
    /// `app_name` names the client and `stream_name` the stream in mixer
    /// applications. The server keeps about 200 ms of audio buffered.
    /// Channels are taken to be in WAV order (FL FR FC LFE RL RR SL SR).
    pub fn open(
        app_name: &str,
        stream_name: &str,
        rate: u32,
        channels: u8,
    ) -> io::Result<Playback> {
        if channels == 0 || channels > 32 || rate == 0 || rate > 768_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported format: {rate} Hz, {channels} channels"),
            ));
        }
        let mut p = Playback {
            conn: Conn::connect()?,
            version: PROTOCOL_VERSION,
            next_tag: 0,
            channel: INVALID_INDEX,
            sink_input: INVALID_INDEX,
            rate,
            channels,
            frame_bytes: 4 * channels as usize,
            requested: 0,
            paused: false,
            killed: false,
        };
        p.handshake(app_name)?;
        p.create_stream(stream_name)?;
        Ok(p)
    }

    /// Sample rate in frames per second.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Number of interleaved channels.
    pub fn channels(&self) -> u8 {
        self.channels
    }

    /// Write interleaved samples; blocks until the server has asked for
    /// enough data to take all of them. `samples.len()` must be a whole
    /// number of frames. While paused the server stops asking once its
    /// buffer is full, so this then blocks until unpaused by another
    /// means; use [`write_timeout`](Self::write_timeout) if that matters.
    pub fn write(&mut self, samples: &[f32]) -> io::Result<()> {
        self.write_until(samples, None).map(|_| ())
    }

    /// Like [`write`](Self::write), but gives up once `timeout` has passed
    /// and returns how many samples (always whole frames) were sent. A zero
    /// timeout sends only what the server has already asked for.
    pub fn write_timeout(&mut self, samples: &[f32], timeout: Duration) -> io::Result<usize> {
        self.write_until(samples, Some(Instant::now() + timeout))
    }

    /// Pause (cork) or resume the stream. Buffered audio is kept.
    /// Sets this stream's volume as a linear gain (1.0 = unchanged). The
    /// server applies it as it mixes, so it is heard at once, buffered audio
    /// included. Only this stream changes, not the device's volume.
    pub fn set_volume(&mut self, gain: f32) -> io::Result<()> {
        // the server's volume scale is cubic: gain = (v / NORM)^3
        let v = (VOLUME_NORM as f64 * (gain.max(0.0) as f64).cbrt()).round() as u32;
        let (mut w, tag) = self.command(cmd::SET_SINK_INPUT_VOLUME);
        w.put_u32(self.sink_input).put_cvolume(&vec![v; self.channels as usize]);
        self.roundtrip(w, tag, Some(Instant::now() + Duration::from_millis(500)))?;
        Ok(())
    }

    pub fn set_paused(&mut self, paused: bool) -> io::Result<()> {
        let (mut w, tag) = self.command(cmd::CORK_PLAYBACK_STREAM);
        w.put_u32(self.channel).put_bool(paused);
        self.roundtrip(w, tag, None)?;
        self.paused = paused;
        Ok(())
    }

    /// Drop all audio buffered in the server, e.g. before seeking.
    pub fn flush(&mut self) -> io::Result<()> {
        let (mut w, tag) = self.command(cmd::FLUSH_PLAYBACK_STREAM);
        w.put_u32(self.channel);
        self.roundtrip(w, tag, None)?;
        Ok(())
    }

    /// Wait until all written audio has been played. Fails with
    /// `InvalidInput` while paused, as it would never return.
    pub fn drain(&mut self) -> io::Result<()> {
        if self.paused {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot drain a paused stream",
            ));
        }
        let (mut w, tag) = self.command(cmd::DRAIN_PLAYBACK_STREAM);
        w.put_u32(self.channel);
        self.roundtrip(w, tag, None)?;
        Ok(())
    }

    /// Audio written but not yet heard, in frames: what is queued in the
    /// server's buffer plus, while playing, the latency of the sink behind
    /// it. While paused only the queued part counts, so `written -
    /// latency` stays put. Typically about 200-250 ms worth while playing.
    pub fn latency_frames(&mut self) -> io::Result<u64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let (mut w, tag) = self.command(cmd::GET_PLAYBACK_LATENCY);
        w.put_u32(self.channel)
            .put_timeval(now.as_secs() as u32, now.subsec_micros());
        let sent_at = Instant::now();
        let reply = self.roundtrip(w, tag, None)?;
        let mut r = Reader::new(&reply);
        let sink_usec = r.get_usec()?;
        let _source_usec = r.get_usec()?;
        let playing = r.get_bool()?;
        let _local = r.get_timeval()?;
        let _remote = r.get_timeval()?;
        let write_index = r.get_s64()?;
        let read_index = r.get_s64()?;
        let rate = self.rate as i64;
        // Bytes queued in the server. The read index runs ahead of the
        // write index while the stream underruns: that silence has gone
        // into the sink and pushed our last audio through it.
        let mut frames = (write_index - read_index) / self.frame_bytes as i64;
        if playing {
            // The sink's own latency only holds audio while it plays; a
            // corked stream's share of it plays out at once.
            frames += sink_usec.min(i64::MAX as u64 / 2) as i64 * rate / 1_000_000;
            // The figures date from when the server handled the request,
            // about half a round trip ago; that much has played since.
            frames -= sent_at.elapsed().as_micros() as i64 / 2 * rate / 1_000_000;
        }
        Ok(frames.max(0) as u64)
    }

    // ---- internals ----

    fn handshake(&mut self, app_name: &str) -> io::Result<()> {
        let (mut w, tag) = self.command(cmd::AUTH);
        w.put_u32(PROTOCOL_VERSION).put_arbitrary(&conn::cookie());
        let reply = self.roundtrip(w, tag, None)?;
        // The high bits carry shared-memory capability flags.
        let server = Reader::new(&reply).get_u32()? & 0xffff;
        if server < MIN_PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("sound server speaks protocol {server}, need {MIN_PROTOCOL_VERSION}"),
            ));
        }
        self.version = server.min(PROTOCOL_VERSION);

        let mut props = Proplist::new();
        props.set_str("application.name", app_name);
        props.set_str("application.process.id", &std::process::id().to_string());
        if let Some(bin) = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        {
            props.set_str("application.process.binary", &bin);
        }
        let (mut w, tag) = self.command(cmd::SET_CLIENT_NAME);
        w.put_proplist(&props);
        self.roundtrip(w, tag, None)?;
        Ok(())
    }

    fn create_stream(&mut self, stream_name: &str) -> io::Result<()> {
        let v = self.version;
        let ss = SampleSpec {
            format: SAMPLE_FLOAT32LE,
            channels: self.channels,
            rate: self.rate,
        };
        let target = self.rate as u64 * TARGET_BUFFER_MS as u64 / 1000;
        let tlength = (target * self.frame_bytes as u64) as u32;
        let mut props = Proplist::new();
        props.set_str("media.name", stream_name);
        props.set_str("media.role", "music");

        let (mut w, tag) = self.command(cmd::CREATE_PLAYBACK_STREAM);
        w.put_sample_spec(&ss)
            .put_channel_map(&channel_map(self.channels))
            .put_u32(INVALID_INDEX) // default sink
            .put_string(None)
            .put_u32(u32::MAX) // maxlength: server default
            .put_bool(false) // start corked
            .put_u32(tlength)
            .put_u32(u32::MAX) // prebuf: server default
            .put_u32(u32::MAX) // minreq: server default
            .put_u32(0) // sync group
            .put_cvolume(&vec![VOLUME_NORM; self.channels as usize]);
        if v >= 12 {
            // no_remap, no_remix, fix_format, fix_rate, fix_channels,
            // no_move, variable_rate
            for _ in 0..7 {
                w.put_bool(false);
            }
        }
        // v >= 13 is guaranteed by the handshake.
        w.put_bool(false) // muted
            .put_bool(false) // adjust_latency
            .put_proplist(&props);
        if v >= 14 {
            w.put_bool(false).put_bool(false); // volume_set, early_requests
        }
        if v >= 15 {
            // muted_set, dont_inhibit_auto_suspend, fail_on_suspend
            w.put_bool(false).put_bool(false).put_bool(false);
        }
        if v >= 17 {
            w.put_bool(false); // relative_volume
        }
        if v >= 18 {
            w.put_bool(false); // passthrough
        }
        if v >= 21 {
            w.put_u8(0); // no format list: the sample spec says it all
        }
        let reply = self.roundtrip(w, tag, None)?;
        let mut r = Reader::new(&reply);
        self.channel = r.get_u32()?;
        self.sink_input = r.get_u32()?;
        self.requested += r.get_u32()? as usize;
        Ok(())
    }

    /// Start a command: a tagstruct with the command and a fresh tag.
    fn command(&mut self, command: u32) -> (Writer, u32) {
        let tag = self.next_tag;
        self.next_tag = self.next_tag.wrapping_add(1) % NO_TAG;
        let mut w = Writer::new();
        w.put_u32(command).put_u32(tag);
        (w, tag)
    }

    /// Send a command and wait for its reply, handling anything else the
    /// server sends meanwhile.
    fn roundtrip(&mut self, w: Writer, tag: u32, deadline: Option<Instant>) -> io::Result<Vec<u8>> {
        self.check_alive()?;
        self.conn.send_control(&w.into_bytes())?;
        loop {
            while let Some(pkt) = self.conn.next_packet()? {
                if let Some((t, reply)) = self.handle(pkt)?
                    && t == tag
                {
                    return reply.map_err(|code| {
                        io::Error::other(format!("sound server: {}", error_name(code)))
                    });
                }
            }
            if !self.conn.fill(deadline)? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "sound server did not reply",
                ));
            }
        }
    }

    /// Process one incoming packet. Returns a reply if it was one.
    fn handle(&mut self, pkt: Packet) -> io::Result<Option<(u32, Reply)>> {
        let Packet::Control(payload) = pkt else {
            return Ok(None);
        };
        let mut r = Reader::new(&payload);
        let command = r.get_u32()?;
        let tag = r.get_u32()?;
        match command {
            cmd::REPLY => Ok(Some((tag, Ok(r.rest().to_vec())))),
            cmd::ERROR => Ok(Some((tag, Err(r.get_u32().unwrap_or(20))))),
            cmd::REQUEST => {
                let channel = r.get_u32()?;
                let bytes = r.get_u32()?;
                if channel == self.channel {
                    self.requested += bytes as usize;
                }
                Ok(None)
            }
            cmd::PLAYBACK_STREAM_KILLED => {
                if r.get_u32()? == self.channel {
                    self.killed = true;
                }
                Ok(None)
            }
            // STARTED, UNDERFLOW, OVERFLOW, SUSPENDED, MOVED, buffer
            // attribute changes, subscription events, ...: nothing to do.
            _ => Ok(None),
        }
    }

    fn check_alive(&self) -> io::Result<()> {
        if self.killed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the sound server killed the playback stream",
            ));
        }
        Ok(())
    }

    /// Wait for and handle incoming packets until at least one arrived or
    /// the deadline passed (returns false then).
    fn pump(&mut self, deadline: Option<Instant>) -> io::Result<bool> {
        let mut any = false;
        loop {
            while let Some(pkt) = self.conn.next_packet()? {
                self.handle(pkt)?;
                any = true;
            }
            if any {
                return Ok(true);
            }
            if !self.conn.fill(deadline)? {
                return Ok(false);
            }
        }
    }

    fn write_until(&mut self, samples: &[f32], deadline: Option<Instant>) -> io::Result<usize> {
        let ch = self.channels as usize;
        if !samples.len().is_multiple_of(ch) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sample count is not a whole number of frames",
            ));
        }
        let max_frames = MAX_CHUNK_BYTES / self.frame_bytes;
        let mut done = 0;
        let mut buf = Vec::new();
        while done < samples.len() {
            self.check_alive()?;
            let room = (self.requested / self.frame_bytes).min(max_frames);
            if room == 0 {
                if !self.pump(deadline)? {
                    break;
                }
                continue;
            }
            let n = room.min((samples.len() - done) / ch) * ch;
            buf.clear();
            buf.extend(samples[done..done + n].iter().flat_map(|s| s.to_le_bytes()));
            self.conn.send_data(self.channel, &buf)?;
            self.requested -= buf.len();
            done += n;
        }
        Ok(done)
    }
}

impl Drop for Playback {
    /// Deletes the stream, waiting at most a second for the server.
    fn drop(&mut self) {
        if self.killed || self.channel == INVALID_INDEX {
            return;
        }
        let (mut w, tag) = self.command(cmd::DELETE_PLAYBACK_STREAM);
        w.put_u32(self.channel);
        let _ = self.roundtrip(w, tag, Some(Instant::now() + Duration::from_secs(1)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_maps_have_right_length() {
        for n in 1..=32u8 {
            assert_eq!(channel_map(n).len(), n as usize);
        }
        assert_eq!(channel_map(2), vec![1, 2]);
    }

    #[test]
    fn error_names() {
        assert_eq!(error_name(1), "access denied");
        assert_eq!(error_name(26), "device busy");
        assert_eq!(error_name(999), "unknown error");
    }
}
