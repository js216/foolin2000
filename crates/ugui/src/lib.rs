// SPDX-License-Identifier: GPL-3.0-only
//! ugui: a tiny immediate-mode GUI toolkit for X11, with no dependencies.
//!
//! The application implements [`App`]; [`run`] opens a window and calls
//! [`App::frame`] whenever input arrives, a wake-up is signalled, or the
//! app's tick interval passes. Each frame redraws the whole window.

pub mod font;
pub mod render;
mod widgets;
pub mod x11;

pub use render::{Align, Canvas, Color, Image, Rect, Text};
pub use widgets::*;

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use x11::{Conn, XEvent};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Id(pub u64);

impl Id {
    pub fn new(s: &str) -> Id {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.hash(&mut h);
        Id(h.finish())
    }
    pub fn with(self, v: impl Hash) -> Id {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.0.hash(&mut h);
        v.hash(&mut h);
        Id(h.finish())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Char(char),
    Enter,
    Escape,
    Backspace,
    Delete,
    Tab,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    F(u8),
    /// multimedia keys (grabbed globally with `WindowOptions::media_keys`)
    MediaPlay,
    MediaPause,
    MediaStop,
    MediaPrev,
    MediaNext,
}

/// XF86AudioPlay, Stop, Prev, Next, Pause
const MEDIA_KEYSYMS: [u32; 5] = [0x1008ff14, 0x1008ff15, 0x1008ff16, 0x1008ff17, 0x1008ff31];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Mods {
    pub fn none(&self) -> bool {
        !self.shift && !self.ctrl && !self.alt
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct KeyEvent {
    pub key: Key,
    pub mods: Mods,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Press {
    /// 1 left, 2 middle, 3 right
    pub button: u8,
    pub pos: (f32, f32),
    /// 1 for a single click, 2 for a double click, ...
    pub count: u8,
    pub mods: Mods,
}

/// The input of one frame.
#[derive(Clone, Debug, Default)]
pub struct Input {
    pub mouse: (f32, f32),
    pub mouse_inside: bool,
    /// buttons currently held (index 0 = left)
    pub down: [bool; 3],
    pub press: Option<Press>,
    pub release: Option<u8>,
    /// wheel notches this frame, positive = towards the user (down)
    pub wheel: f32,
    pub keys: Vec<KeyEvent>,
    pub mods: Mods,
    pub focused: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CursorShape {
    #[default]
    Arrow,
    ResizeH,
    Text,
    ResizeV,
    /// dragging a window's bottom right corner
    ResizeCorner,
}

pub struct Theme {
    pub bg: Color,
    pub panel: Color,
    pub header: Color,
    pub border: Color,
    pub text: Color,
    pub text_dim: Color,
    pub accent: Color,
    pub selection: Color,
    pub selection_inactive: Color,
    pub selection_text: Color,
    pub row_alt: Color,
    pub hover: Color,
    pub playing: Color,
    pub input_bg: Color,
    pub font_px: f32,
    pub row_h: f32,
}

impl Theme {
    pub fn dark() -> Theme {
        Theme {
            bg: Color::rgb(0x1c, 0x1d, 0x20),
            panel: Color::rgb(0x25, 0x27, 0x2b),
            header: Color::rgb(0x2d, 0x30, 0x35),
            border: Color::rgb(0x3a, 0x3d, 0x43),
            text: Color::rgb(0xdc, 0xde, 0xe2),
            text_dim: Color::rgb(0x8e, 0x93, 0x9b),
            accent: Color::rgb(0x5b, 0x9b, 0xe0),
            selection: Color::rgb(0x2f, 0x5a, 0x8e),
            selection_inactive: Color::rgb(0x3a, 0x40, 0x4a),
            selection_text: Color::rgb(0xff, 0xff, 0xff),
            row_alt: Color::rgb(0x21, 0x22, 0x26),
            hover: Color::rgba(0xff, 0xff, 0xff, 0x14),
            playing: Color::rgb(0xf0, 0xb4, 0x50),
            input_bg: Color::rgb(0x16, 0x17, 0x19),
            font_px: 13.0,
            row_h: 20.0,
        }
    }

    pub fn light() -> Theme {
        Theme {
            bg: Color::rgb(0xf7, 0xf7, 0xf8),
            panel: Color::rgb(0xec, 0xed, 0xef),
            header: Color::rgb(0xe2, 0xe4, 0xe7),
            border: Color::rgb(0xc8, 0xcb, 0xd0),
            text: Color::rgb(0x1e, 0x20, 0x24),
            text_dim: Color::rgb(0x6a, 0x6f, 0x77),
            accent: Color::rgb(0x2a, 0x6c, 0xc4),
            selection: Color::rgb(0x3d, 0x7f, 0xd6),
            selection_inactive: Color::rgb(0xcc, 0xd3, 0xdd),
            selection_text: Color::rgb(0xff, 0xff, 0xff),
            row_alt: Color::rgb(0xf0, 0xf1, 0xf3),
            hover: Color::rgba(0x00, 0x00, 0x00, 0x10),
            playing: Color::rgb(0xb0, 0x5c, 0x00),
            input_bg: Color::rgb(0xff, 0xff, 0xff),
            font_px: 13.0,
            row_h: 20.0,
        }
    }

    pub fn scaled(mut self, s: f32) -> Theme {
        self.font_px = (self.font_px * s).round();
        self.row_h = (self.row_h * s).round();
        self
    }
}

pub(crate) struct EditState {
    pub cursor: usize,
    pub anchor: usize,
    pub scroll: f32,
}

pub(crate) struct DragState {
    pub source: Id,
    pub start: (f32, f32),
    pub active: bool,
}

#[derive(Default)]
pub(crate) struct PopupState {
    pub id: Option<Id>,
    pub pos: (f32, f32),
    pub opened_frame: u64,
    pub rect: Option<Rect>,
}

/// State kept across frames.
#[derive(Default)]
pub(crate) struct UiState {
    pub active: Option<Id>,
    pub focus: Option<Id>,
    pub focus_is_text: bool,
    pub popup: PopupState,
    pub modal_rect: Option<Rect>,
    pub modal_next: Option<Rect>,
    pub edits: HashMap<Id, EditState>,
    pub repaint: bool,
    pub cursor: CursorShape,
    pub drag: Option<DragState>,
    pub frame: u64,
    pub title: Option<String>,
    pub quit: bool,
    pub resize_col: Option<(Id, usize, f32, f32)>,
    /// widths of the two columns either side of a dragged divider, as
    /// set and as shown, when the drag began
    pub resize_pair: [(f32, f32); 2],
    /// pixels of an open menu, put back on top at the end of the frame
    pub overlay: Option<(i32, i32, i32, i32, Vec<u32>)>,
    /// an area whose content moved left by some pixels since the last
    /// present: (x, y, w, h, pixels), so the server can move it itself
    pub scroll_hint: Option<(i32, i32, i32, i32, i32)>,
}

pub struct Ui<'a> {
    pub canvas: Canvas<'a>,
    pub text: &'a mut Text,
    pub input: &'a Input,
    pub theme: &'a Theme,
    pub(crate) st: &'a mut UiState,
    in_modal: bool,
    in_popup: bool,
}

impl<'a> Ui<'a> {
    pub fn size(&self) -> (f32, f32) {
        (self.canvas.width as f32, self.canvas.height as f32)
    }

    pub fn rect(&self) -> Rect {
        Rect::new(0.0, 0.0, self.canvas.width as f32, self.canvas.height as f32)
    }

    /// True if the mouse may interact with ordinary widgets at `r`.
    pub fn mouse_over(&self, r: Rect) -> bool {
        if !self.input.mouse_inside || !r.contains(self.input.mouse) || !self.canvas.clip().contains(self.input.mouse) {
            return false;
        }
        if !self.in_popup
            && let (Some(_), Some(pr)) = (self.st.popup.id, self.st.popup.rect)
                && pr.contains(self.input.mouse) {
                    return false;
                }
        if let Some(m) = self.st.modal_rect {
            if !self.in_modal && !self.in_popup {
                return false;
            }
            if !self.in_popup && !m.contains(self.input.mouse) {
                return false;
            }
        }
        true
    }

    /// A press of `button` inside `r` this frame.
    pub fn pressed(&self, r: Rect, button: u8) -> Option<Press> {
        match self.input.press {
            Some(p) if p.button == button && self.mouse_over(r) => Some(p),
            _ => None,
        }
    }

    /// Tells the presenter that the content of `r` moved `px` pixels to
    /// the left since the previous frame (everything else in `r` but the
    /// new columns at the right is unchanged), so only those need sending.
    pub fn scroll_hint(&mut self, r: Rect, px: i32) {
        let (x, y, w, h) = (r.x.round() as i32, r.y.round() as i32, r.w.round() as i32, r.h.round() as i32);
        self.st.scroll_hint = match self.st.scroll_hint {
            Some((x0, y0, w0, h0, p)) if (x0, y0, w0, h0) == (x, y, w, h) => Some((x, y, w, h, p + px)),
            None if px > 0 => Some((x, y, w, h, px)),
            other => other.map(|_| (x, y, w, h, -1)), // inconsistent: no shortcut
        };
    }

    pub fn request_repaint(&mut self) {
        self.st.repaint = true;
    }

    pub fn set_cursor(&mut self, c: CursorShape) {
        self.st.cursor = c;
    }

    pub fn set_title(&mut self, t: &str) {
        if self.st.title.as_deref() != Some(t) {
            self.st.title = Some(t.to_string());
        }
    }

    pub fn quit(&mut self) {
        self.st.quit = true;
    }

    pub fn has_focus(&self, id: Id) -> bool {
        self.st.focus == Some(id)
    }

    pub fn set_focus(&mut self, id: Option<Id>) {
        if self.st.focus != id {
            self.st.focus = id;
            self.st.focus_is_text = false;
            self.st.repaint = true;
        }
    }

    /// True while a text field has keyboard focus or a modal dialog is
    /// open: the app should not treat keys as global shortcuts then.
    pub fn keyboard_taken(&self) -> bool {
        self.st.focus_is_text || self.st.modal_rect.is_some() || self.st.popup.id.is_some()
    }

    pub fn popup_open(&self) -> bool {
        self.st.popup.id.is_some()
    }

    pub fn is_popup_open(&self, id: Id) -> bool {
        self.st.popup.id == Some(id)
    }

    pub fn open_popup(&mut self, id: Id, pos: (f32, f32)) {
        self.st.popup = PopupState { id: Some(id), pos, opened_frame: self.st.frame, rect: None };
        self.st.repaint = true;
    }

    pub fn close_popup(&mut self) {
        self.st.popup = PopupState::default();
        self.st.repaint = true;
    }

    /// Starts a modal area: until `end_modal`, only widgets inside the modal
    /// get the mouse, and widgets outside it get nothing.
    pub fn begin_modal(&mut self, r: Rect) {
        self.canvas.fill(self.rect(), Color::rgba(0, 0, 0, 0x70));
        self.st.modal_next = Some(r);
        if self.st.modal_rect.is_none() {
            self.st.modal_rect = Some(r);
            self.st.repaint = true;
        }
        self.in_modal = true;
    }

    pub fn end_modal(&mut self) {
        self.in_modal = false;
    }

    /// Keys typed this frame, unless a text field or modal has them.
    pub fn shortcut_keys(&self) -> &[KeyEvent] {
        if self.keyboard_taken() { &[] } else { &self.input.keys }
    }

    pub fn dragging(&self) -> Option<Id> {
        self.st.drag.as_ref().filter(|d| d.active).map(|d| d.source)
    }
}

pub trait App {
    fn frame(&mut self, ui: &mut Ui);
    /// How soon to run another frame even without input (e.g. while playing).
    fn tick(&self) -> Option<Duration> {
        None
    }
    /// The window's close button was pressed; return true to quit.
    fn close_requested(&mut self) -> bool {
        true
    }
}

pub struct WindowOptions {
    pub title: String,
    /// WM_CLASS instance name (window managers match on it)
    pub instance: String,
    pub class: String,
    pub width: u32,
    pub height: u32,
    pub theme: Theme,
    /// grab the multimedia keys for the whole display
    pub media_keys: bool,
}

/// Wakes a running [`run`] loop from another thread.
#[derive(Clone)]
pub struct Waker(std::sync::Arc<UnixStream>);

pub struct WakeReceiver(UnixStream);

impl Waker {
    pub fn new() -> io::Result<(Waker, WakeReceiver)> {
        let (a, b) = UnixStream::pair()?;
        a.set_nonblocking(true)?;
        b.set_nonblocking(true)?;
        Ok((Waker(std::sync::Arc::new(a)), WakeReceiver(b)))
    }
    pub fn wake(&self) {
        let _ = (&*self.0).write(&[1]);
    }
}

struct Keymap {
    min: u8,
    per: usize,
    syms: Vec<u32>,
}

impl Keymap {
    fn load(c: &mut Conn) -> io::Result<Keymap> {
        let (per, syms) = c.keyboard_mapping()?;
        Ok(Keymap { min: c.min_keycode, per, syms })
    }

    /// Keycodes that produce any of `syms` (without modifiers).
    fn codes_for(&self, syms: &[u32]) -> Vec<u8> {
        if self.per == 0 {
            return Vec::new();
        }
        (0..self.syms.len() / self.per)
            .filter(|&k| syms.contains(&self.syms[k * self.per]))
            .map(|k| self.min + k as u8)
            .collect()
    }

    fn sym(&self, code: u8, idx: usize) -> u32 {
        if self.per == 0 || code < self.min {
            return 0;
        }
        let base = (code - self.min) as usize * self.per;
        *self.syms.get(base + idx.min(self.per - 1)).unwrap_or(&0)
    }

    fn translate(&self, code: u8, state: u16) -> Option<KeyEvent> {
        let shift = state & 1 != 0;
        let lock = state & 2 != 0;
        let mods = Mods { shift, ctrl: state & 4 != 0, alt: state & 8 != 0 };
        let level3 = state & 0x80 != 0 && self.per > 4;
        let base_idx = if level3 { 4 } else { 0 };
        let s0 = self.sym(code, base_idx);
        let s1 = self.sym(code, base_idx + 1);
        let s1 = if s1 == 0 { s0 } else { s1 };
        let mut sym = if shift { s1 } else { s0 };
        // keypad with num lock (Mod2) uses the shifted symbol
        if (0xff80..=0xffbd).contains(&s0) && state & 0x10 != 0 && (0xffaa..=0xffb9).contains(&s1) {
            sym = s1;
        }
        let key = match sym {
            0xff0d | 0xff8d => Key::Enter,
            0xff1b => Key::Escape,
            0xff08 => Key::Backspace,
            0xffff | 0xff9f => Key::Delete,
            0xff09 | 0xfe20 => Key::Tab,
            0xff51 | 0xff96 => Key::Left,
            0xff53 | 0xff98 => Key::Right,
            0xff52 | 0xff97 => Key::Up,
            0xff54 | 0xff99 => Key::Down,
            0xff50 | 0xff95 => Key::Home,
            0xff57 | 0xff9c => Key::End,
            0xff55 | 0xff9a => Key::PageUp,
            0xff56 | 0xff9b => Key::PageDown,
            0xff63 | 0xff9e => Key::Insert,
            0xffbe..=0xffc9 => Key::F((sym - 0xffbe + 1) as u8),
            0xff80 => Key::Char(' '),
            0x1008ff14 => Key::MediaPlay,
            0x1008ff15 => Key::MediaStop,
            0x1008ff16 => Key::MediaPrev,
            0x1008ff17 => Key::MediaNext,
            0x1008ff31 => Key::MediaPause,
            _ => {
                let mut c = x11::keysym_to_char(sym)?;
                if lock && !shift && c.is_lowercase() {
                    c = c.to_uppercase().next().unwrap_or(c);
                }
                Key::Char(c)
            }
        };
        Some(KeyEvent { key, mods })
    }
}

fn mods_of(state: u16) -> Mods {
    Mods { shift: state & 1 != 0, ctrl: state & 4 != 0, alt: state & 8 != 0 }
}

/// Input read from a file named by UGUI_SCRIPT, one command per line:
/// `wait MS`, `move X Y`, `click X Y [BUTTON]`, `type TEXT`, `key NAME`,
/// `dump FILE.ppm` (the next frame), `quit`.
struct Script {
    lines: std::collections::VecDeque<String>,
    due: Instant,
    dump_next: Option<std::path::PathBuf>,
}

enum Surface {
    Shm(x11::ShmSeg),
    Plain(Vec<u32>),
}

/// Opens the window and runs the event loop until the app quits.
/// The scale the desktop asks for: its Xft.dpi setting (from the X
/// resource database) over 96. None if it sets none.
pub fn desktop_scale() -> Option<f32> {
    let mut c = Conn::connect().ok()?;
    const RESOURCE_MANAGER: u32 = 23; // a predefined atom
    let root = c.screen.root;
    let db = c.get_property(root, RESOURCE_MANAGER, false).ok()?;
    let db = String::from_utf8_lossy(&db);
    let dpi: f32 = db.lines().find_map(|l| l.strip_prefix("Xft.dpi:"))?.trim().parse().ok()?;
    (dpi >= 48.0 && dpi <= 480.0).then_some(dpi / 96.0)
}

pub fn run<A: App>(opts: WindowOptions, app: &mut A, wake: Option<WakeReceiver>) -> io::Result<()> {
    let mut c = Conn::connect()?;
    let theme = opts.theme;
    let mut w = opts.width.max(100) as usize;
    let mut h = opts.height.max(100) as usize;
    let bg = theme.bg.0 & 0xffffff;
    let win = c.create_window(w as u16, h as u16, bg);
    let wm_protocols = c.intern_atom("WM_PROTOCOLS")?;
    let wm_delete = c.intern_atom("WM_DELETE_WINDOW")?;
    let net_wm_name = c.intern_atom("_NET_WM_NAME")?;
    let utf8 = c.intern_atom("UTF8_STRING")?;
    const ATOM: u32 = 4;
    const STRING: u32 = 31;
    const WM_NAME: u32 = 39;
    const WM_CLASS: u32 = 67;
    c.change_property(win, wm_protocols, ATOM, 32, &wm_delete.to_le_bytes());
    let mut class = Vec::new();
    class.extend_from_slice(opts.instance.as_bytes());
    class.push(0);
    class.extend_from_slice(opts.class.as_bytes());
    class.push(0);
    c.change_property(win, WM_CLASS, STRING, 8, &class);
    let set_title = |c: &mut Conn, t: &str| {
        c.change_property(win, net_wm_name, utf8, 8, t.as_bytes());
        let latin: Vec<u8> = t.chars().map(|ch| if (ch as u32) < 256 { ch as u8 } else { b'?' }).collect();
        c.change_property(win, WM_NAME, STRING, 8, &latin);
    };
    set_title(&mut c, &opts.title);
    let gc = c.create_gc(win);
    // cursor font glyphs: left_ptr, sb_h_double_arrow, xterm, sb_v_double_arrow, bottom_right_corner
    let cursors = [c.font_cursor(68), c.font_cursor(108), c.font_cursor(152), c.font_cursor(116), c.font_cursor(14)];
    let mut cur_cursor = CursorShape::Arrow;
    c.map_window(win);
    c.flush()?;
    let mut keymap = Keymap::load(&mut c)?;
    let mut grabbed: Vec<u8> = Vec::new();
    if opts.media_keys {
        grabbed = keymap.codes_for(&MEDIA_KEYSYMS);
        for &k in &grabbed {
            c.grab_key(k);
        }
    }

    let mut text = Text::new();
    let mut st = UiState::default();
    let mut input = Input { focused: true, ..Default::default() };
    let mut surface: Option<Surface> = None;
    let mut last_click: Option<(Instant, u8, (f32, f32), u8)> = None;
    let mut need_frame = true;
    let mut need_present = false;
    let mut last_tick = Instant::now();
    let mut wake = wake;
    let dump = std::env::var_os("UGUI_DUMP").map(std::path::PathBuf::from);
    let mut last_dump = Instant::now() - Duration::from_secs(1);
    let mut visible = true;
    let mut script = std::env::var_os("UGUI_SCRIPT").and_then(|p| std::fs::read_to_string(p).ok()).map(|t| Script {
        lines: t.lines().map(str::to_string).collect(),
        due: Instant::now(),
        dump_next: None,
    });
    // the window size the surface was last drawn at
    let mut drawn = (0usize, 0usize);
    // what the window shows, to send only the parts that changed
    let mut prev: Vec<u32> = Vec::new();
    let timing = std::env::var_os("UGUI_TIMING").is_some();
    let (mut t_sum, mut t_n, mut t_max, mut t_report) = (Duration::ZERO, 0u32, Duration::ZERO, Instant::now());
    let (mut t_app, mut t_present) = (Duration::ZERO, Duration::ZERO);

    loop {
        // --- wait for something to happen
        if !need_frame && !c.has_buffered_input() {
            let timeout = app.tick().filter(|_| visible).map(|t| t.saturating_sub(last_tick.elapsed()).as_millis() as i32).unwrap_or(-1);
            let timeout = match script.as_ref().filter(|s| !s.lines.is_empty()) {
                Some(sc) => {
                    let t = sc.due.saturating_duration_since(Instant::now()).as_millis() as i32;
                    if timeout < 0 { t } else { timeout.min(t) }
                }
                None => timeout,
            };
            let mut fds = vec![c.fd()];
            if let Some(wr) = &wake {
                fds.push(wr.0.as_raw_fd());
            }
            let ready = x11::poll_read(&fds, timeout);
            if ready.get(1).copied().unwrap_or(false) {
                let mut buf = [0u8; 256];
                if let Some(wr) = wake.as_mut() {
                    while matches!((&wr.0).read(&mut buf), Ok(n) if n > 0) {}
                }
                need_frame = true;
            }
            if ready[0] {
                c.poll_events(false)?;
            }
            // animation ticks only while the window can be seen
            if visible
                && let Some(t) = app.tick()
                && last_tick.elapsed() >= t {
                    need_frame = true;
                }
        } else {
            c.poll_events(false)?;
        }

        // --- handle events; discrete events each get their own frame
        let mut frames: Vec<Input> = Vec::new();
        while let Some(ev) = c.next_event() {
            match ev {
                XEvent::Configure { width, height } => {
                    if width as usize != w || height as usize != h {
                        w = width as usize;
                        h = height as usize;
                        need_frame = true;
                    }
                }
                XEvent::Expose => need_present = true,
                XEvent::Visibility(v) => {
                    if v && !visible {
                        need_frame = true; // show the current state at once
                    }
                    visible = v;
                }
                XEvent::Motion { x, y, state } => {
                    input.mouse = (x as f32, y as f32);
                    input.mouse_inside = true;
                    input.mods = mods_of(state);
                    need_frame = true;
                }
                XEvent::Leave => {
                    input.mouse_inside = false;
                    need_frame = true;
                }
                XEvent::FocusIn => {
                    input.focused = true;
                    need_frame = true;
                }
                XEvent::FocusOut => {
                    input.focused = false;
                    need_frame = true;
                }
                XEvent::ButtonPress { button, x, y, state, .. } => {
                    input.mouse = (x as f32, y as f32);
                    input.mouse_inside = true;
                    input.mods = mods_of(state);
                    match button {
                        4 | 5 => {
                            let mut f = input.clone();
                            f.wheel = if button == 4 { -1.0 } else { 1.0 };
                            frames.push(f);
                        }
                        1..=3 => {
                            let now = Instant::now();
                            let pos = (x as f32, y as f32);
                            let count = match last_click {
                                Some((t, b, p, n))
                                    if b == button
                                        && now.duration_since(t) < Duration::from_millis(400)
                                        && (p.0 - pos.0).abs() < 5.0
                                        && (p.1 - pos.1).abs() < 5.0 =>
                                {
                                    n + 1
                                }
                                _ => 1,
                            };
                            last_click = Some((now, button, pos, count));
                            input.down[(button - 1) as usize] = true;
                            let mut f = input.clone();
                            f.press = Some(Press { button, pos, count, mods: mods_of(state) });
                            frames.push(f);
                        }
                        _ => {}
                    }
                }
                XEvent::ButtonRelease { button, x, y, state } => {
                    if (1..=3).contains(&button) {
                        input.mouse = (x as f32, y as f32);
                        input.mods = mods_of(state);
                        input.down[(button - 1) as usize] = false;
                        let mut f = input.clone();
                        f.release = Some(button);
                        frames.push(f);
                    }
                }
                XEvent::KeyPress { keycode, state } => {
                    input.mods = mods_of(state);
                    if let Some(k) = keymap.translate(keycode, state) {
                        let mut f = input.clone();
                        f.keys.push(k);
                        frames.push(f);
                    }
                }
                XEvent::KeyRelease { state, .. } => input.mods = mods_of(state),
                XEvent::ClientMessage { atom, data0 } => {
                    if atom == wm_protocols && data0 == wm_delete && app.close_requested() {
                        return Ok(());
                    }
                }
                XEvent::KeyboardMapping => {
                    keymap = Keymap::load(&mut c)?;
                    if opts.media_keys {
                        for &k in &grabbed {
                            c.ungrab_key(k);
                        }
                        grabbed = keymap.codes_for(&MEDIA_KEYSYMS);
                        for &k in &grabbed {
                            c.grab_key(k);
                        }
                    }
                }
                _ => {}
            }
        }
        // scripted input, for tests (UGUI_SCRIPT)
        if let Some(sc) = script.as_mut() {
            while sc.due <= Instant::now() {
                let Some(line) = sc.lines.pop_front() else { break };
                let w: Vec<&str> = line.split_whitespace().collect();
                let num = |i: usize| w.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                match w.first().copied() {
                    Some("wait") => sc.due = Instant::now() + Duration::from_millis(num(1) as u64),
                    Some("move") => {
                        input.mouse = (num(1), num(2));
                        input.mouse_inside = true;
                        frames.push(input.clone());
                    }
                    Some("click") => {
                        let b = if w.len() > 3 { num(3) as u8 } else { 1 };
                        input.mouse = (num(1), num(2));
                        input.mouse_inside = true;
                        input.down[(b - 1) as usize] = true;
                        let mut f = input.clone();
                        f.press = Some(Press { button: b, pos: input.mouse, count: 1, mods: Mods::default() });
                        frames.push(f);
                        input.down[(b - 1) as usize] = false;
                        let mut f = input.clone();
                        f.release = Some(b);
                        frames.push(f);
                    }
                    Some("type") => {
                        for ch in line[5.min(line.len())..].chars() {
                            let mut f = input.clone();
                            f.keys.push(KeyEvent { key: Key::Char(ch), mods: Mods::default() });
                            frames.push(f);
                        }
                    }
                    Some("key") => {
                        let key = match w.get(1).copied().unwrap_or("") {
                            "Enter" => Key::Enter,
                            "Escape" => Key::Escape,
                            "Up" => Key::Up,
                            "Down" => Key::Down,
                            "Backspace" => Key::Backspace,
                            k => Key::Char(k.chars().next().unwrap_or(' ')),
                        };
                        let mut f = input.clone();
                        f.keys.push(KeyEvent { key, mods: Mods::default() });
                        frames.push(f);
                    }
                    Some("dump") => {
                        sc.dump_next = Some(std::path::PathBuf::from(w.get(1).copied().unwrap_or("/dev/null")));
                        frames.push(input.clone());
                    }
                    Some("quit") => {
                        if app.close_requested() {
                            return Ok(());
                        }
                    }
                    _ => {}
                }
                if !frames.is_empty() {
                    break; // one step per batch, so each is drawn
                }
            }
        }

        // Shown again (e.g. switching to its tag): put the last frame up at
        // once, before taking the time to draw a new one.
        if need_present && surface.is_some() && drawn == (w, h) {
            present(&mut c, win, gc, &mut surface, w, h)?;
            need_present = false;
        }
        if need_frame && frames.is_empty() {
            frames.push(input.clone());
        }
        if frames.is_empty() {
            if need_present {
                present(&mut c, win, gc, &mut surface, w, h)?;
                need_present = false;
            }
            continue;
        }
        need_frame = false;

        // --- make sure the surface matches the window size
        let bytes = w * h * 4;
        let ok = match &surface {
            Some(Surface::Shm(s)) => s.size >= bytes,
            Some(Surface::Plain(v)) => v.len() == w * h,
            None => false,
        };
        if !ok {
            if let Some(Surface::Shm(s)) = &surface {
                c.shm_detach(s);
            }
            // leave slack so small resizes don't reallocate
            let alloc = ((w + 256) * (h + 256) * 4).next_multiple_of(4096);
            surface = Some(match c.shm_create(alloc) {
                Some(s) => Surface::Shm(s),
                None => Surface::Plain(vec![0; w * h]),
            });
        }

        // --- run frames
        let frame_start = Instant::now();
        let mut runs = 0;
        let mut queue: std::collections::VecDeque<Input> = frames.into();
        while let Some(inp) = queue.pop_front() {
            runs += 1;
            st.frame += 1;
            st.repaint = false;
            st.cursor = CursorShape::Arrow;
            st.modal_next = None;
            let px: &mut [u32] = match surface.as_mut().unwrap() {
                Surface::Shm(s) => &mut s.pixels()[..w * h],
                Surface::Plain(v) => &mut v[..],
            };
            let mut ui = Ui {
                canvas: Canvas::new(px, w as i32, h as i32),
                text: &mut text,
                input: &inp,
                theme: &theme,
                st: &mut st,
                in_modal: false,
                in_popup: false,
            };
            let tf = Instant::now();
            ui.canvas.fill(ui.rect(), theme.bg);
            app.frame(&mut ui);
            ui.end_frame();
            t_app += tf.elapsed();
            if st.quit {
                return Ok(());
            }
            if st.modal_rect != st.modal_next {
                st.modal_rect = st.modal_next;
                st.repaint = true;
            }
            if let Some(t) = st.title.take() {
                set_title(&mut c, &t);
            }
            if st.repaint && queue.is_empty() && runs < 6 {
                let mut again = input.clone();
                again.keys.clear();
                queue.push_back(again);
            }
        }
        last_tick = Instant::now();
        if timing {
            let el = frame_start.elapsed();
            t_sum += el;
            t_n += runs as u32;
            t_max = t_max.max(el);
            if t_report.elapsed() >= Duration::from_secs(5) {
                let ms = |d: Duration| d.as_secs_f64() * 1000.0 / t_n.max(1) as f64;
                eprintln!("ugui: {} frames, {:.1} ms avg (app {:.1}, present {:.1}), {:.1} ms max per batch", t_n, ms(t_sum), ms(t_app), ms(t_present), t_max.as_secs_f64() * 1000.0);
                (t_sum, t_n, t_max, t_report, t_app, t_present) = (Duration::ZERO, 0, Duration::ZERO, Instant::now(), Duration::ZERO, Duration::ZERO);
            }
        }
        if st.cursor != cur_cursor {
            cur_cursor = st.cursor;
            c.set_cursor(win, cursors[cur_cursor as usize]);
            // hovering often changes nothing else, and then nothing below
            // would send the request
            c.flush()?;
        }
        let tp = Instant::now();
        let hint = st.scroll_hint.take().filter(|h| h.4 > 0 && h.4 < h.2);
        present_changed(&mut c, win, gc, &mut surface, w, h, &mut prev, drawn != (w, h), hint)?;
        t_present += tp.elapsed();
        drawn = (w, h);
        need_present = false;
        if let Some(sc) = script.as_mut()
            && let Some(path) = sc.dump_next.take()
        {
            let px: &[u32] = match surface.as_mut().unwrap() {
                Surface::Shm(s) => &s.pixels()[..w * h],
                Surface::Plain(v) => &v[..],
            };
            dump_ppm(&path, px, w, h);
        }
        if let Some(path) = &dump
            && last_dump.elapsed() >= Duration::from_millis(500)
            && std::fs::remove_file(path.with_extension("req")).is_ok() {
                last_dump = Instant::now();
                let px: &[u32] = match surface.as_mut().unwrap() {
                    Surface::Shm(s) => &s.pixels()[..w * h],
                    Surface::Plain(v) => &v[..],
                };
                dump_ppm(path, px, w, h);
            }
    }
}

/// Debug aid: with UGUI_DUMP=/path/file.ppm set, creating /path/file.req makes
/// the next frame be written to /path/file.ppm (and the .req file removed).
fn dump_ppm(path: &std::path::Path, px: &[u32], w: usize, h: usize) {
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.reserve(w * h * 3);
    for p in px {
        out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

/// Sends only the rows and columns that differ from `prev` (what the window
/// shows), then updates `prev`. `full` sends everything.
#[allow(clippy::too_many_arguments)]
fn present_changed(c: &mut Conn, win: u32, gc: u32, surface: &mut Option<Surface>, w: usize, h: usize, prev: &mut Vec<u32>, full: bool, hint: Option<(i32, i32, i32, i32, i32)>) -> io::Result<()> {
    let Some(Surface::Shm(s)) = surface else {
        return present(c, win, gc, surface, w, h);
    };
    let px = &s.pixels()[..w * h];
    if full || prev.len() != w * h {
        prev.clear();
        prev.extend_from_slice(px);
        c.shm_put_image(win, gc, s, w as u16, h as u16, 0, 0, w as u16, h as u16);
        return c.sync();
    }
    // a scrolled area: the server moves what it shows, and `prev` the same
    if let Some((x, y, rw, rh, d)) = hint {
        let (x0, y0) = (x.max(0) as usize, y.max(0) as usize);
        let x1 = ((x + rw) as usize).min(w);
        let y1 = ((y + rh) as usize).min(h);
        let d = d as usize;
        if x1 > x0 + d && y1 > y0 {
            c.copy_area(win, gc, (x0 + d) as i16, y0 as i16, x0 as i16, y0 as i16, (x1 - x0 - d) as u16, (y1 - y0) as u16);
            for yy in y0..y1 {
                prev.copy_within(yy * w + x0 + d..yy * w + x1, yy * w + x0);
            }
        }
    }
    // bands of changed rows, each with the span of changed columns
    let mut bands: Vec<(usize, usize, usize, usize)> = Vec::new(); // y0, y1, x0, x1
    for y in 0..h {
        let (a, b) = (&px[y * w..(y + 1) * w], &prev[y * w..(y + 1) * w]);
        if a == b {
            continue;
        }
        let x0 = a.iter().zip(b).position(|(p, q)| p != q).unwrap_or(0);
        let x1 = w - a.iter().rev().zip(b.iter().rev()).position(|(p, q)| p != q).unwrap_or(0);
        match bands.last_mut() {
            // join bands close together: fewer, larger requests
            Some(bd) if y <= bd.1 + 16 => {
                bd.1 = y + 1;
                bd.2 = bd.2.min(x0);
                bd.3 = bd.3.max(x1);
            }
            _ => bands.push((y, y + 1, x0, x1)),
        }
    }
    if bands.is_empty() {
        return Ok(());
    }
    for &(y0, y1, x0, x1) in &bands {
        for y in y0..y1 {
            prev[y * w + x0..y * w + x1].copy_from_slice(&px[y * w + x0..y * w + x1]);
        }
    }
    for &(y0, y1, x0, x1) in &bands {
        c.shm_put_image(win, gc, s, w as u16, h as u16, x0 as u16, y0 as u16, (x1 - x0) as u16, (y1 - y0) as u16);
    }
    c.sync()
}

fn present(c: &mut Conn, win: u32, gc: u32, surface: &mut Option<Surface>, w: usize, h: usize) -> io::Result<()> {
    match surface {
        Some(Surface::Shm(s)) => {
            c.shm_put_image(win, gc, s, w as u16, h as u16, 0, 0, w as u16, h as u16);
            c.sync()?;
        }
        Some(Surface::Plain(v)) => {
            c.put_image(win, gc, v, w as u16, 0, h as u16);
            c.flush()?;
        }
        None => {}
    }
    Ok(())
}
