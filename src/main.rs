// SPDX-License-Identifier: GPL-3.0-only
//! foolin2000: a playlist-centric music player with a media library.

mod app;
mod art;
mod config;
mod cue;
mod fmt;
mod library;
mod player;
mod playlist;
mod search;
mod stats;
mod tagwrite;
mod tree;
mod vis;

use std::path::PathBuf;

const USAGE: &str = "usage: foolin2000 [--name INSTANCE] [--light] [--scale FACTOR] [FILE|FOLDER...]

  --name INSTANCE   X11 instance name for the window (WM_CLASS)
  --light           use the light colour theme
  --scale FACTOR    scale fonts and rows (e.g. 1.5 on high-DPI screens);
                    the setting `scale` in settings.conf does the same;
                    by default the desktop's Xft.dpi / 96 is used
  FILE|FOLDER       add to the active playlist and start playing";

unsafe extern "C" {
    fn mallopt(param: i32, value: i32) -> i32;
}

fn main() {
    // glibc gives every thread its own heap ("arena"); memory freed by the
    // scanning threads then stays with the process. Two arenas are plenty.
    const M_ARENA_MAX: i32 = -8;
    // SAFETY: mallopt only changes allocator settings; called before any
    // other thread exists.
    unsafe {
        mallopt(M_ARENA_MAX, 2);
    }
    let mut instance = String::from("foolin2000");
    let mut light = false;
    // the `scale` setting if there is one, else what the desktop asks for
    let mut scale = match config::Settings::load().get("scale") {
        Some(s) => s.trim().parse().unwrap_or(1.0),
        None => ugui::desktop_scale().unwrap_or(1.0),
    };
    let mut files = Vec::new();
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--name") => instance = args.next().map(|s| s.to_string_lossy().into_owned()).unwrap_or(instance),
            Some("--light") => light = true,
            Some("--scale") => scale = args.next().and_then(|s| s.to_str()?.parse().ok()).unwrap_or(1.0),
            Some("-h" | "--help") => {
                println!("{USAGE}");
                return;
            }
            Some(s) if s.starts_with("--") => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
            _ => files.push(PathBuf::from(a)),
        }
    }
    let (waker, wake_rx) = match ugui::Waker::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("foolin2000: {e}");
            std::process::exit(1);
        }
    };
    let mut app = app::FoolinApp::new(waker, files);
    let theme = if light { ugui::Theme::light() } else { ugui::Theme::dark() }.scaled(scale);
    let opts = ugui::WindowOptions {
        title: "foolin2000".into(),
        instance,
        class: "Foolin2000".into(),
        width: 1400,
        height: 860,
        theme,
        media_keys: config::Settings::load().get("media_keys") != Some("no"),
    };
    if let Err(e) = ugui::run(opts, &mut app, Some(wake_rx)) {
        eprintln!("foolin2000: {e}");
        app.save();
        std::process::exit(1);
    }
}
