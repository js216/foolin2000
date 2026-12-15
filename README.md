# foolin2000

A lightweight, playlist-centric music player with a media library, for
Linux/X11, written in Rust with no third-party dependencies.

foolin2000 is inspired by foobar2000. It is not affiliated with or
endorsed by foobar2000 or its author, and shares no code or assets with it.

![foolin2000: library, playlist with album art, waveform seek bar and spectrogram](screenshot.png)

## Features

- Media library: music folders are scanned in the background into an index
  that loads instantly at startup; later scans only re-read changed files.
  Cue sheets that split one image file into tracks are understood.
- Library browser grouped by album artist and album, with search
  (`dvorak`, `artist:davis date=1959`, `-live`; accents and case ignored).
- Playlists in tabs, auto playlists defined by a search, drag and drop,
  sorting by column, M3U/M3U8 import and export; everything is restored on
  the next start.
- Gapless playback, ReplayGain (track/album), playback order (in order,
  repeat playlist, repeat track, shuffle), stop after current.
- Formats: FLAC, MP3, AAC and ALAC (M4A/MP4), Ogg Vorbis, WAV.
- Sound goes to PulseAudio or PipeWire through their native protocol.

## Building and running

    cargo build --release
    ./target/release/foolin2000 [--name INSTANCE] [--light] [--scale 1.5] [FILES...]

On first start, choose your music folders (Library → Music folders…).
Settings live in `~/.config/foolin2000/settings.conf`; the library index and
playlists in `~/.local/share/foolin2000/`.

### Keys

| Key | Action |
|---|---|
| Space | play / pause |
| Enter | play the focused track (or send the library selection) |
| Delete | remove selected tracks |
| Ctrl+A | select all |
| Ctrl+1 … Ctrl+5 | rate the selected tracks (Ctrl+0 clears) |
| Ctrl+F | search the library |
| Ctrl+N / Ctrl+W | new / close playlist |
| Ctrl+PgUp / Ctrl+PgDn | previous / next playlist |
| Ctrl+Left / Ctrl+Right | previous / next track |
| Alt+Left / Alt+Right | seek 10 s |
| Ctrl+S | stop |
| Ctrl+O | add files |
| Ctrl+Q | quit |

Middle-click a tab to close it, double-click the empty tab bar for a new
playlist, middle-click in the library to add to the current playlist.

## Layout

| Crate | What | License |
|---|---|---|
| `foolin2000` (root) | the player | GPL-3.0-only |
| `crates/ugui` | tiny immediate-mode GUI toolkit: X11 wire protocol, MIT-SHM, TrueType rasterizer, widgets | GPL-3.0-only |
| `crates/fpulse` | PulseAudio native protocol client (playback only) | GPL-3.0-only |
| `crates/fdecode` | audio decoders and tag readers, reduced from Symphonia | MPL-2.0 |

## License

foolin2000 is free software under the GNU General Public License version 3
only (see `LICENSE`). `crates/fdecode` is derived from Symphonia and stays
under the Mozilla Public License 2.0 (see `crates/fdecode/LICENSE`), which
permits its use in this GPL-3.0 program.
