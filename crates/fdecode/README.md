# fdecode

Minimal, dependency-free audio decoding for foolin2000: FLAC, MP3 (layer III),
MP4/M4A (AAC-LC and ALAC), Ogg Vorbis and RIFF WAVE (PCM), with tags, embedded
pictures, gapless playback and sample-accurate seeking.

## Origin and licence

fdecode is derived from [Symphonia](https://github.com/pdeljanov/Symphonia)
0.6.1, Copyright (c) 2019-2026 The Project Symphonia Developers, and like
Symphonia it is licensed under the Mozilla Public License 2.0 (see `LICENSE`).
Every source file keeps the MPL-2.0 header and copyright notice and says that
it was modified for foolin2000. foolin2000 itself (GPL-3.0-only) uses this crate
as part of a Larger Work, which MPL-2.0 permits.

## How it was reduced

- **Formats and codecs:** only what the foolin2000 library needs. The kept
  parts come from symphonia-bundle-flac, symphonia-bundle-mp3 (layer III only),
  symphonia-codec-aac (the AAC-LC decoder, without ADTS), symphonia-codec-alac,
  symphonia-codec-vorbis, symphonia-format-isomp4, symphonia-format-ogg (Vorbis
  mapping only), symphonia-format-riff (WAVE PCM/float only) and
  symphonia-metadata (ID3v1, ID3v2, APE, Vorbis comments, FLAC pictures, iTunes
  atoms). Dropped: video, subtitles, AIFF, CAF, MKV, ADPCM, A-law/mu-law, MP1/MP2,
  Opus, Ogg FLAC, ADTS, fragmented MP4, chapters and cue sheets.
- **Architecture:** the generic probe, codec registry, track/packet and
  audio-buffer machinery, sample-format conversions and channel layouts are
  gone. Each format module (`flac`, `mp3`, `mp4`, `ogg`, `wav`) gives a
  `read_meta`, a `read_picture` and a backend that decodes straight to
  interleaved `f32`. A shared wrapper in `lib.rs` does gapless trimming and
  decode-and-discard seeking. The format is chosen by sniffing the content,
  with the file extension only as a fallback.
- **Dependencies:** none. `log` became no-op macros, `lazy_static` became
  `std::sync::LazyLock`/`OnceLock` or `const` tables, and `rustfft`/SIMD were
  replaced by Symphonia's scalar FFT (`dsp.rs`). `bitflags`, `smallvec`,
  `bytemuck` and `extended` went away with the generic audio-buffer, channel
  and AIFF code that used them. The CRC tables are built at compile time.
  MD5 is used only by the tests, to check FLAC decoding.
- **Tags** are flattened to upper-case Vorbis-comment-style keys
  (`Tags::fields`).
- **Gapless playback is always on:** MP3 uses the LAME/Xing delay and padding,
  M4A uses `iTunSMPB` or else the edit list, and Ogg uses granule positions.
  Symphonia's MP4 reader had no gapless support; it was added here.
- **Fixes against upstream:** Vorbis channel uncoupling now runs in the
  reverse order the specification requires. It was wrong for more than two
  channels.
- `#![forbid(unsafe_code)]`.

## API

```rust
let (info, tags) = fdecode::read_meta(path)?;     // headers and tags only
let picture = fdecode::read_picture(path)?;       // front cover, if any
let mut dec = fdecode::Decoder::open(path)?;
let mut buf = Vec::new();
while dec.read(&mut buf)? > 0 { /* interleaved f32 */ }
dec.seek(frame)?;
```

## Tests

`cargo test -p fdecode --release` runs the unit tests. The tests on real files
are ignored by default. To run them, put a newline-separated list of paths in a
file and pass its name in `FDECODE_FILES`:

```
FDECODE_FILES=list.txt cargo test -p fdecode --release -- --ignored --nocapture
```
