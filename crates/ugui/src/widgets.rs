// SPDX-License-Identifier: GPL-3.0-only
//! The widgets: all are methods on [`Ui`].

use crate::render::{Align, Color, Rect};
use crate::{CursorShape, DragState, EditState, Id, Key, KeyEvent, Mods, Press, Ui};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Play,
    Pause,
    Stop,
    Prev,
    Next,
    Shuffle,
    Expanded,
    Collapsed,
}

pub enum MenuItem<'a> {
    Item(&'a str),
    /// An item shown with a check mark when true
    Check(&'a str, bool),
    Disabled(&'a str),
    Separator,
}

/// Thickness of the lines between panes and between column headings.
pub const LINE: f32 = 3.0;

#[derive(Clone, Debug)]
pub struct Column {
    pub title: String,
    /// the width the user set; a stretching column is shown wider
    pub width: f32,
    pub align: Align,
    /// takes a share of the room the other columns leave
    pub stretch: bool,
}

impl Column {
    pub fn new(title: &str, width: f32, align: Align) -> Column {
        Column { title: title.to_string(), width, align, stretch: false }
    }

    pub fn stretching(mut self, on: bool) -> Column {
        self.stretch = on;
        self
    }
}

/// Shown widths: the room left over (or missing) is shared by the
/// stretching columns in proportion to their widths, or goes to the
/// last column when none stretches.
pub fn column_widths(cols: &[Column], room: f32) -> Vec<f32> {
    let mut w: Vec<f32> = cols.iter().map(|c| c.width).collect();
    let mut flex: Vec<usize> = (0..cols.len()).filter(|&i| cols[i].stretch).collect();
    if flex.is_empty() && !cols.is_empty() {
        flex.push(cols.len() - 1);
    }
    let spare = room - w.iter().sum::<f32>();
    let base: f32 = flex.iter().map(|&i| w[i].max(1.0)).sum();
    if base > 0.0 {
        for &i in &flex {
            w[i] = (w[i] + spare * w[i].max(1.0) / base).max(40.0);
        }
    }
    w
}

#[derive(Clone, Debug, Default)]
pub struct TableState {
    /// pixels scrolled from the top
    pub scroll: f32,
    /// set by the table each frame
    pub view_h: f32,
    pub row_h: f32,
    /// the area rows are drawn in (set by the table each frame)
    pub body: Rect,
}

impl TableState {
    /// Scrolls so that `row` is visible.
    pub fn scroll_to(&mut self, row: usize) {
        if self.row_h <= 0.0 {
            return;
        }
        let top = row as f32 * self.row_h;
        if top < self.scroll {
            self.scroll = top;
        } else if top + self.row_h > self.scroll + self.view_h {
            self.scroll = top + self.row_h - self.view_h;
        }
    }

    /// Scrolls so that `row` is in the middle of the view.
    pub fn center_on(&mut self, row: usize) {
        self.scroll = (row as f32 * self.row_h - self.view_h / 2.0).max(0.0);
    }

    pub fn rows_visible(&self) -> usize {
        if self.row_h <= 0.0 { 1 } else { ((self.view_h / self.row_h) as usize).max(1) }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RowStyle {
    pub selected: bool,
    pub focused: bool,
    pub playing: bool,
    pub bold: bool,
    pub dim: bool,
    /// tree indent level for the first column
    pub depth: u8,
    /// Some(expanded) draws an expander in the first column
    pub expander: Option<bool>,
    /// a group header: cell (row, 0) is drawn bold across all columns
    /// after `header_indent` pixels, cell (row, 1) right-aligned
    pub header: bool,
    pub header_indent: f32,
}

#[derive(Clone, Copy, Debug)]
pub enum TableEvent {
    /// a press on a row (None = below the last row)
    Press { row: Option<usize>, press: Press },
    /// a click on a row's expander
    Toggle(usize),
    HeaderClick(usize),
    HeaderRightClick((f32, f32)),
    /// a double click on the right edge of column i: fit it to its contents
    FitColumn(usize),
    /// selected rows were dragged out of this table
    DragStart,
    /// something dragged from `source` was dropped before `row`
    Drop { source: Id, row: usize },
    /// a key pressed while the table has focus
    Key(KeyEvent),
}

pub enum TabEvent {
    Select(usize),
    Close(usize),
    Context(Option<usize>, (f32, f32)),
    DoubleClick(Option<usize>),
    Drop { source: Id, tab: usize },
}

impl<'a> Ui<'a> {
    pub(crate) fn end_frame(&mut self) {
        if let Some(o) = self.st.overlay.take() {
            self.canvas.paste(&o);
        }
        if let Some(b) = self.input.release
            && b == 1 {
                self.st.active = None;
                self.st.resize_col = None;
                if self.st.drag.take().is_some_and(|d| d.active) {
                    self.st.repaint = true;
                }
            }
        // an unconsumed drag that moved far enough becomes active
        if let Some(d) = &mut self.st.drag {
            let (dx, dy) = (self.input.mouse.0 - d.start.0, self.input.mouse.1 - d.start.1);
            if !d.active && dx * dx + dy * dy > 36.0 {
                d.active = true;
                self.st.repaint = true;
            }
        }
        if let Some(p) = self.input.press {
            // a press outside any open popup closes it
            if self.st.popup.id.is_some() && self.st.popup.opened_frame != self.st.frame {
                let inside = self.st.popup.rect.is_some_and(|r| r.contains(p.pos));
                if !inside {
                    self.close_popup();
                }
            }
        }
        if self.input.keys.iter().any(|k| k.key == Key::Escape) && self.st.popup.id.is_some() {
            self.close_popup();
        }
    }

    pub fn panel(&mut self, r: Rect, c: Color) {
        self.canvas.fill(r, c);
    }

    pub fn label(&mut self, r: Rect, s: &str, color: Color, align: Align) {
        let px = self.theme.font_px;
        self.canvas.text_in(self.text, r, s, px, false, color, align);
    }

    pub fn label_bold(&mut self, r: Rect, s: &str, color: Color, align: Align) {
        let px = self.theme.font_px;
        self.canvas.text_in(self.text, r, s, px, true, color, align);
    }

    pub fn label_sized(&mut self, r: Rect, s: &str, px: f32, bold: bool, color: Color, align: Align) {
        self.canvas.text_in(self.text, r, s, px, bold, color, align);
    }

    pub fn measure(&mut self, s: &str) -> f32 {
        self.text.measure(s, self.theme.font_px, false)
    }

    fn hover_fill(&mut self, r: Rect, id: Id) {
        if self.st.active == Some(id) {
            self.canvas.fill(r, self.theme.hover.with_alpha(self.theme.hover.alpha().saturating_mul(2)));
        } else if self.mouse_over(r) {
            self.canvas.fill(r, self.theme.hover);
        }
    }

    /// A flat button; returns true when clicked.
    pub fn button(&mut self, id: Id, r: Rect, label: &str) -> bool {
        self.canvas.fill(r, self.theme.header);
        self.canvas.stroke(r, self.theme.border);
        let clicked = self.click_logic(id, r);
        self.hover_fill(r, id);
        let c = self.theme.text;
        self.label(r.shrink_xy(6.0, 0.0), label, c, Align::Center);
        clicked
    }

    /// Press-then-release-inside click handling.
    fn click_logic(&mut self, id: Id, r: Rect) -> bool {
        if self.pressed(r, 1).is_some() {
            self.st.active = Some(id);
            self.st.repaint = true;
        }
        if self.input.release == Some(1) && self.st.active == Some(id) {
            self.st.repaint = true;
            return self.mouse_over(r);
        }
        false
    }

    pub fn icon_button(&mut self, id: Id, r: Rect, icon: Icon, active: bool) -> bool {
        let clicked = self.click_logic(id, r);
        self.hover_fill(r, id);
        let c = if active { self.theme.accent } else { self.theme.text };
        let s = r.w.min(r.h) * 0.42;
        self.draw_icon(icon, (r.x + r.w / 2.0, r.y + r.h / 2.0), s, c);
        clicked
    }

    pub fn draw_icon(&mut self, icon: Icon, (cx, cy): (f32, f32), s: f32, c: Color) {
        let h = s / 2.0;
        match icon {
            Icon::Play => self.canvas.fill_polygon(&[(cx - h * 0.8, cy - h), (cx + h, cy), (cx - h * 0.8, cy + h)], c),
            Icon::Pause => {
                self.canvas.fill(Rect::new((cx - h * 0.8).round(), (cy - h).round(), (h * 0.6).round(), (s).round()), c);
                self.canvas.fill(Rect::new((cx + h * 0.2).round(), (cy - h).round(), (h * 0.6).round(), (s).round()), c);
            }
            Icon::Stop => self.canvas.fill(Rect::new((cx - h * 0.85).round(), (cy - h * 0.85).round(), (s * 0.85).round(), (s * 0.85).round()), c),
            Icon::Prev => {
                self.canvas.fill(Rect::new((cx - h).round(), (cy - h).round(), (s * 0.18).round().max(2.0), s.round()), c);
                self.canvas.fill_polygon(&[(cx + h, cy - h), (cx - h * 0.6, cy), (cx + h, cy + h)], c);
            }
            Icon::Next => {
                self.canvas.fill_polygon(&[(cx - h, cy - h), (cx + h * 0.6, cy), (cx - h, cy + h)], c);
                let bw = (s * 0.18).round().max(2.0);
                self.canvas.fill(Rect::new((cx + h).round() - bw, (cy - h).round(), bw, s.round()), c);
            }
            Icon::Shuffle => {
                let t = (s * 0.14).max(1.5);
                self.canvas.fill_polygon(&[(cx - h, cy - h), (cx - h + t, cy - h - t * 0.0), (cx + h, cy + h - t), (cx + h - t, cy + h)], c);
                self.canvas.fill_polygon(&[(cx - h, cy + h - t), (cx + h - t, cy - h), (cx + h, cy - h + t), (cx - h + t, cy + h)], c);
            }
            Icon::Expanded => self.canvas.fill_polygon(&[(cx - h, cy - h * 0.5), (cx + h, cy - h * 0.5), (cx, cy + h * 0.6)], c),
            Icon::Collapsed => self.canvas.fill_polygon(&[(cx - h * 0.5, cy - h), (cx + h * 0.6, cy), (cx - h * 0.5, cy + h)], c),
        }
    }

    /// A horizontal slider over 0..=1. Returns Some(value) while the user
    /// drags or clicks it. `wheel_step` adjusts it with the mouse wheel.
    pub fn slider(&mut self, id: Id, r: Rect, value: f32, wheel_step: f32) -> Option<f32> {
        let track = Rect::new(r.x, r.y + r.h / 2.0 - 2.0, r.w, 4.0);
        let mut out = None;
        if self.pressed(r, 1).is_some() {
            self.st.active = Some(id);
        }
        if self.st.active == Some(id) && self.input.down[0] {
            out = Some(((self.input.mouse.0 - r.x) / r.w).clamp(0.0, 1.0));
        }
        if wheel_step != 0.0 && self.input.wheel != 0.0 && self.mouse_over(r) {
            out = Some((value - self.input.wheel * wheel_step).clamp(0.0, 1.0));
        }
        let v = out.unwrap_or(value).clamp(0.0, 1.0);
        self.canvas.fill(track, self.theme.border);
        self.canvas.fill(Rect::new(track.x, track.y, (track.w * v).round(), track.h), self.theme.accent);
        let hot = self.mouse_over(r) || self.st.active == Some(id);
        let kw = if hot { 10.0 } else { 8.0 };
        let kx = (r.x + r.w * v - kw / 2.0).round();
        let knob = Rect::new(kx, (r.y + r.h / 2.0 - kw / 2.0).round(), kw, kw);
        self.canvas.fill(knob, if hot { self.theme.text } else { self.theme.text_dim });
        out
    }

    /// Press-and-drag over `r` without drawing anything: the horizontal
    /// position under the mouse, 0..1, while the button is held.
    pub fn drag_value(&mut self, id: Id, r: Rect) -> Option<f32> {
        if self.pressed(r, 1).is_some() {
            self.st.active = Some(id);
        }
        if self.st.active == Some(id) && self.input.down[0] {
            return Some(((self.input.mouse.0 - r.x) / r.w).clamp(0.0, 1.0));
        }
        None
    }

    pub fn checkbox(&mut self, id: Id, r: Rect, label: &str, value: &mut bool) -> bool {
        let b = Rect::new(r.x, (r.y + r.h / 2.0 - 7.0).round(), 14.0, 14.0);
        let clicked = self.click_logic(id, r);
        if clicked {
            *value = !*value;
        }
        self.canvas.fill(b, self.theme.input_bg);
        self.canvas.stroke(b, self.theme.border);
        if *value {
            self.canvas.fill(b.shrink(3.0), self.theme.accent);
        }
        let c = self.theme.text;
        self.label(Rect::new(r.x + 20.0, r.y, r.w - 20.0, r.h), label, c, Align::Left);
        clicked
    }

    /// A single line text field. Returns true when the text changed.
    /// `submitted` is set when Enter is pressed in it.
    pub fn text_input(&mut self, id: Id, r: Rect, s: &mut String, placeholder: &str, submitted: &mut bool) -> bool {
        let px = self.theme.font_px;
        let inner = r.shrink_xy(5.0, 0.0);
        if self.mouse_over(r) {
            self.set_cursor(CursorShape::Text);
        }
        let focused = self.st.focus == Some(id);
        let mut changed = false;
        let st = self.st.edits.entry(id).or_insert(EditState { cursor: s.len(), anchor: s.len(), scroll: 0.0 });
        st.cursor = st.cursor.min(s.len());
        st.anchor = st.anchor.min(s.len());
        while !s.is_char_boundary(st.cursor) {
            st.cursor -= 1;
        }
        while !s.is_char_boundary(st.anchor) {
            st.anchor -= 1;
        }
        let mut cursor = st.cursor;
        let mut anchor = st.anchor;
        let mut scroll = st.scroll;
        if let Some(p) = self.pressed(r, 1) {
            self.st.focus = Some(id);
            self.st.active = Some(id);
            let pos = self.text.char_positions(s, px, false);
            let x = p.pos.0 - inner.x + scroll;
            cursor = pos.iter().min_by(|a, b| (a.1 - x).abs().total_cmp(&(b.1 - x).abs())).map(|p| p.0).unwrap_or(0);
            if p.count >= 2 {
                anchor = 0;
                cursor = s.len();
            } else if !p.mods.shift {
                anchor = cursor;
            }
            self.st.repaint = true;
        } else if self.st.active == Some(id) && self.input.down[0] {
            let pos = self.text.char_positions(s, px, false);
            let x = self.input.mouse.0 - inner.x + scroll;
            cursor = pos.iter().min_by(|a, b| (a.1 - x).abs().total_cmp(&(b.1 - x).abs())).map(|p| p.0).unwrap_or(0);
        }
        if focused {
            self.st.focus_is_text = true;
            for k in &self.input.keys {
                let sel = (cursor.min(anchor), cursor.max(anchor));
                let prev = |i: usize| s[..i].char_indices().next_back().map(|(j, _)| j).unwrap_or(0);
                let next = |i: usize| s[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i);
                let word_prev = |i: usize| {
                    let t = s[..i].trim_end();
                    t.rfind(char::is_whitespace).map(|j| j + 1).unwrap_or(0)
                };
                match (k.key, k.mods) {
                    (Key::Char(c), m) if !m.ctrl && !m.alt => {
                        s.replace_range(sel.0..sel.1, c.encode_utf8(&mut [0; 4]));
                        cursor = sel.0 + c.len_utf8();
                        anchor = cursor;
                        changed = true;
                    }
                    (Key::Char('a'), m) if m.ctrl => {
                        anchor = 0;
                        cursor = s.len();
                    }
                    (Key::Char('u'), m) if m.ctrl => {
                        s.clear();
                        cursor = 0;
                        anchor = 0;
                        changed = true;
                    }
                    (Key::Backspace, m) => {
                        if sel.0 != sel.1 {
                            s.replace_range(sel.0..sel.1, "");
                            cursor = sel.0;
                        } else if cursor > 0 {
                            let from = if m.ctrl { word_prev(cursor) } else { prev(cursor) };
                            s.replace_range(from..cursor, "");
                            cursor = from;
                        }
                        anchor = cursor;
                        changed = true;
                    }
                    (Key::Delete, _) => {
                        if sel.0 != sel.1 {
                            s.replace_range(sel.0..sel.1, "");
                            cursor = sel.0;
                        } else if cursor < s.len() {
                            let to = next(cursor);
                            s.replace_range(cursor..to, "");
                        }
                        anchor = cursor;
                        changed = true;
                    }
                    (Key::Left, m) => {
                        cursor = if m.ctrl { word_prev(cursor) } else { prev(cursor) };
                        if !m.shift {
                            anchor = cursor;
                        }
                    }
                    (Key::Right, m) => {
                        cursor = if m.ctrl {
                            let rest = &s[cursor..];
                            let skip = rest.len() - rest.trim_start().len();
                            let r2 = &rest[skip..];
                            cursor + skip + r2.find(char::is_whitespace).unwrap_or(r2.len())
                        } else {
                            next(cursor)
                        };
                        if !m.shift {
                            anchor = cursor;
                        }
                    }
                    (Key::Home, m) => {
                        cursor = 0;
                        if !m.shift {
                            anchor = 0;
                        }
                    }
                    (Key::End, m) => {
                        cursor = s.len();
                        if !m.shift {
                            anchor = cursor;
                        }
                    }
                    (Key::Enter, _) => *submitted = true,
                    (Key::Escape, _) => {
                        self.st.focus = None;
                        self.st.focus_is_text = false;
                    }
                    _ => {}
                }
            }
            if !self.input.keys.is_empty() {
                self.st.repaint = true;
            }
        }
        // a press anywhere else takes the focus away
        if self.input.press.is_some_and(|p| !r.contains(p.pos)) && self.st.focus == Some(id) {
            self.st.focus = None;
            self.st.focus_is_text = false;
        }
        // drawing
        self.canvas.fill(r, self.theme.input_bg);
        let focused = self.st.focus == Some(id);
        self.canvas.stroke(r, if focused { self.theme.accent } else { self.theme.border });
        let pos = self.text.char_positions(s, px, false);
        let xat = |i: usize| pos.iter().find(|p| p.0 == i).map(|p| p.1).unwrap_or(0.0);
        let cx = xat(cursor);
        if cx - scroll > inner.w - 2.0 {
            scroll = cx - inner.w + 2.0;
        }
        if cx - scroll < 0.0 {
            scroll = cx;
        }
        let total = pos.last().map(|p| p.1).unwrap_or(0.0);
        if total - scroll < inner.w - 2.0 {
            scroll = (total - inner.w + 2.0).max(0.0);
        }
        self.canvas.push_clip(inner);
        let base = r.y + ((r.h - self.text.line_height(px)) / 2.0).round() + self.text.ascent(px);
        if focused && anchor != cursor {
            let (a, b) = (xat(cursor.min(anchor)), xat(cursor.max(anchor)));
            self.canvas.fill(Rect::new(inner.x + a - scroll, r.y + 3.0, b - a, r.h - 6.0), self.theme.selection);
        }
        if s.is_empty() && !focused {
            let c = self.theme.text_dim;
            self.canvas.text(self.text, inner.x, base, placeholder, px, false, c);
        } else {
            let c = self.theme.text;
            self.canvas.text(self.text, inner.x - scroll, base, s, px, false, c);
        }
        if focused {
            self.canvas.fill(Rect::new((inner.x + cx - scroll).round(), r.y + 4.0, 1.0, r.h - 8.0), self.theme.text);
        }
        self.canvas.pop_clip();
        let st = self.st.edits.get_mut(&id).unwrap();
        st.cursor = cursor;
        st.anchor = anchor;
        st.scroll = scroll;
        changed
    }

    /// Moves the cursor of a text field to its end (e.g. after setting text).
    pub fn text_input_reset(&mut self, id: Id) {
        self.st.edits.remove(&id);
    }

    /// A vertical scrollbar for content of height `content` in a view of
    /// height `r.h`. Updates `scroll`.
    pub fn scrollbar(&mut self, id: Id, r: Rect, content: f32, scroll: &mut f32) {
        let max = (content - r.h).max(0.0);
        *scroll = scroll.clamp(0.0, max);
        if max <= 0.0 {
            return;
        }
        let th = (r.h * r.h / content).max(20.0).min(r.h);
        let ty = r.y + (r.h - th) * (*scroll / max);
        let thumb = Rect::new(r.x + 2.0, ty, r.w - 4.0, th);
        if let Some(p) = self.pressed(r, 1) {
            self.st.active = Some(id);
            if !thumb.contains(p.pos) {
                // jump so the thumb centres on the click
                *scroll = ((p.pos.1 - r.y - th / 2.0) / (r.h - th) * max).clamp(0.0, max);
            }
            self.st.drag = None;
            self.st.resize_col = Some((id, 0, p.pos.1, *scroll));
        }
        if self.st.active == Some(id) && self.input.down[0]
            && let Some((cid, _, y0, s0)) = self.st.resize_col
                && cid == id {
                    *scroll = (s0 + (self.input.mouse.1 - y0) / (r.h - th) * max).clamp(0.0, max);
                }
        let ty = r.y + (r.h - th) * (*scroll / max);
        let hot = self.st.active == Some(id) || self.mouse_over(r);
        let c = if hot { self.theme.text_dim } else { self.theme.border };
        self.canvas.fill(Rect::new(r.x + 3.0, ty, r.w - 6.0, th), c);
    }

    /// A draggable divider between two panes, `pos` = width of the left
    /// pane. Returns (left, right).
    /// `pos` is only changed by dragging: a window too small for it shows
    /// it squeezed, but keeps the user's position for when it grows again.
    pub fn splitter(&mut self, id: Id, r: Rect, pos: &mut f32, min: f32) -> (Rect, Rect) {
        let shown = pos.clamp(min, (r.w - min).max(min));
        let bar = Rect::new(r.x + shown - 2.0, r.y, LINE + 4.0, r.h);
        if self.mouse_over(bar) || self.st.active == Some(id) {
            self.set_cursor(CursorShape::ResizeH);
        }
        if self.pressed(bar, 1).is_some() {
            self.st.active = Some(id);
        }
        if self.st.active == Some(id) && self.input.down[0] {
            *pos = (self.input.mouse.0 - r.x).clamp(min, (r.w - min).max(min));
        }
        let (a, b) = r.split_left(if self.st.active == Some(id) { *pos } else { shown });
        self.canvas.fill(Rect::new(b.x, b.y, LINE, b.h), self.theme.text_dim);
        (a, Rect::new(b.x + LINE, b.y, b.w - LINE, b.h))
    }

    /// A horizontal divider: `pos` is the height of the upper part.
    pub fn splitter_v(&mut self, id: Id, r: Rect, pos: &mut f32, min: f32) -> (Rect, Rect) {
        let shown = pos.clamp(min, (r.h - min).max(min));
        let bar = Rect::new(r.x, r.y + shown - 2.0, r.w, LINE + 4.0);
        if self.mouse_over(bar) || self.st.active == Some(id) {
            self.set_cursor(CursorShape::ResizeV);
        }
        if self.pressed(bar, 1).is_some() {
            self.st.active = Some(id);
        }
        if self.st.active == Some(id) && self.input.down[0] {
            *pos = (self.input.mouse.1 - r.y).clamp(min, (r.h - min).max(min));
        }
        let (a, b) = r.split_top(if self.st.active == Some(id) { *pos } else { shown });
        self.canvas.fill(Rect::new(b.x, b.y, b.w, LINE), self.theme.text_dim);
        (a, Rect::new(b.x, b.y + LINE, b.w, b.h - LINE))
    }

    /// A row of tabs.
    pub fn tabs(&mut self, id: Id, r: Rect, names: &[&str], selected: usize) -> Option<TabEvent> {
        self.canvas.fill(r, self.theme.panel);
        let mut x = r.x;
        let mut ev = None;
        let px = self.theme.font_px;
        for (i, name) in names.iter().enumerate() {
            let w = (self.text.measure(name, px, i == selected) + 24.0).clamp(60.0, 240.0);
            let t = Rect::new(x, r.y, w, r.h);
            if i == selected {
                self.canvas.fill(t, self.theme.bg);
                self.canvas.fill(Rect::new(t.x, t.bottom() - 2.0, t.w, 2.0), self.theme.accent);
            } else if self.mouse_over(t) {
                self.canvas.fill(t, self.theme.hover);
            }
            let c = if i == selected { self.theme.text } else { self.theme.text_dim };
            self.canvas.text_in(self.text, t.shrink_xy(10.0, 0.0), name, px, i == selected, c, Align::Center);
            if let Some(p) = self.input.press.filter(|_| self.mouse_over(t)) {
                ev = Some(match p.button {
                    1 if p.count == 2 => TabEvent::DoubleClick(Some(i)),
                    1 => TabEvent::Select(i),
                    2 => TabEvent::Close(i),
                    _ => TabEvent::Context(Some(i), p.pos),
                });
                let _ = id;
            }
            if self.input.release == Some(1) && self.mouse_over(t)
                && let Some(src) = self.dragging() {
                    ev = Some(TabEvent::Drop { source: src, tab: i });
                }
            x += w;
            if x > r.right() {
                break;
            }
        }
        let rest = Rect::new(x, r.y, (r.right() - x).max(0.0), r.h);
        if let Some(p) = self.input.press.filter(|_| self.mouse_over(rest)) {
            ev = Some(match p.button {
                1 if p.count == 2 => TabEvent::DoubleClick(None),
                3 => TabEvent::Context(None, p.pos),
                _ => return None,
            });
        }
        self.canvas.fill(Rect::new(r.x, r.bottom() - 1.0, r.w, 1.0), self.theme.border);
        ev
    }

    /// A row of menu titles; opens popup `id.with(i)` when one is clicked.
    pub fn menu_bar(&mut self, id: Id, r: Rect, titles: &[&str]) {
        self.canvas.fill(r, self.theme.panel);
        let px = self.theme.font_px;
        let mut x = r.x + 4.0;
        let open = self.st.popup.id;
        let any_open = titles.iter().enumerate().any(|(i, _)| open == Some(id.with(i)));
        for (i, t) in titles.iter().enumerate() {
            let w = self.text.measure(t, px, false) + 18.0;
            let b = Rect::new(x, r.y, w, r.h);
            let mid = id.with(i);
            let is_open = open == Some(mid);
            if is_open || self.mouse_over(b) {
                self.canvas.fill(b, self.theme.hover);
            }
            if self.pressed(b, 1).is_some() {
                if is_open {
                    self.close_popup();
                } else {
                    self.open_popup(mid, (b.x, b.bottom()));
                }
            } else if any_open && !is_open && self.mouse_over(b) {
                // sliding along the bar switches menus
                self.open_popup(mid, (b.x, b.bottom()));
            }
            let c = self.theme.text;
            self.canvas.text_in(self.text, b, t, px, false, c, Align::Center);
            x += w;
        }
    }

    /// Draws popup menu `id` if it is open; call after all other widgets.
    /// Returns the index of the chosen item.
    pub fn popup_menu(&mut self, id: Id, items: &[MenuItem]) -> Option<usize> {
        if self.st.popup.id != Some(id) {
            return None;
        }
        self.in_popup = true;
        let px = self.theme.font_px;
        let ih = self.theme.row_h + 2.0;
        let mut w: f32 = 120.0;
        let mut h = 6.0;
        for it in items {
            match it {
                MenuItem::Item(s) | MenuItem::Check(s, _) | MenuItem::Disabled(s) => {
                    w = w.max(self.text.measure(s, px, false) + 48.0);
                    h += ih;
                }
                MenuItem::Separator => h += 7.0,
            }
        }
        let (sw, sh) = self.size();
        let (mut x, mut y) = self.st.popup.pos;
        if x + w > sw {
            x = (sw - w).max(0.0);
        }
        if y + h > sh {
            y = (y - h).max(0.0);
        }
        let r = Rect::new(x.round(), y.round(), w, h);
        self.st.popup.rect = Some(r);
        self.canvas.fill(Rect::new(r.x + 3.0, r.y + 3.0, r.w, r.h), Color::rgba(0, 0, 0, 0x50));
        self.canvas.fill(r, self.theme.panel);
        self.canvas.stroke(r, self.theme.border);
        let mut yy = r.y + 3.0;
        let mut chosen = None;
        for (i, it) in items.iter().enumerate() {
            match it {
                MenuItem::Separator => {
                    self.canvas.fill(Rect::new(r.x + 6.0, yy + 3.0, r.w - 12.0, 1.0), self.theme.border);
                    yy += 7.0;
                }
                MenuItem::Item(s) | MenuItem::Check(s, _) | MenuItem::Disabled(s) => {
                    let row = Rect::new(r.x + 1.0, yy, r.w - 2.0, ih);
                    let enabled = !matches!(it, MenuItem::Disabled(_));
                    let hot = enabled && self.mouse_over(row);
                    if hot {
                        self.canvas.fill(row, self.theme.selection);
                    }
                    if let MenuItem::Check(_, true) = it {
                        let c = if hot { self.theme.selection_text } else { self.theme.accent };
                        self.canvas.fill(Rect::new(row.x + 9.0, row.y + ih / 2.0 - 3.0, 6.0, 6.0), c);
                    }
                    let c = if !enabled {
                        self.theme.text_dim
                    } else if hot {
                        self.theme.selection_text
                    } else {
                        self.theme.text
                    };
                    self.canvas.text_in(self.text, Rect::new(row.x + 24.0, row.y, row.w - 30.0, row.h), s, px, false, c, Align::Left);
                    if hot && (self.input.release == Some(1) || self.input.press.is_some_and(|p| p.button == 3 && self.st.popup.opened_frame != self.st.frame)) {
                        // ignore the release of the press that opened the menu
                        if self.st.popup.opened_frame != self.st.frame {
                            chosen = Some(i);
                        }
                    }
                    yy += ih;
                }
            }
        }
        self.in_popup = false;
        // whatever is drawn after the menu must not cover it: keep its
        // pixels and put them back at the end of the frame
        self.st.overlay = Some(self.canvas.copy_out(Rect::new(r.x, r.y, r.w + 3.0, r.h + 3.0)));
        if chosen.is_some() {
            self.close_popup();
        }
        chosen
    }

    /// A virtual table: only visible rows are drawn. `cell(row, col, out)`
    /// writes the text of a cell into `out`.
    #[allow(clippy::too_many_arguments)]
    pub fn table(
        &mut self,
        id: Id,
        r: Rect,
        cols: &mut [Column],
        header: bool,
        rows: usize,
        state: &mut TableState,
        style: &dyn Fn(usize) -> RowStyle,
        cell: &mut dyn FnMut(usize, usize, &mut String),
    ) -> Vec<TableEvent> {
        let mut ev = Vec::new();
        let th = self.theme;
        let px = th.font_px;
        let rh = th.row_h;
        let (head, body) = if header { r.split_top(rh + 2.0) } else { (Rect::default(), r) };
        let sb_w = 12.0;
        let (sb, body_in) = body.split_right(sb_w);
        state.view_h = body.h;
        state.body = body_in;
        state.row_h = rh;
        let content = rows as f32 * rh;
        let focused = self.st.focus == Some(id);

        // stretching columns fill the width
        let shown = column_widths(cols, body_in.w);
        // the columns right of a stretching one keep to the right edge, so
        // a divider there moves by resizing the column on its right
        let first_flex = cols.iter().position(|c| c.stretch).unwrap_or(cols.len().saturating_sub(1));

        // header with resizable columns
        if header {
            self.canvas.fill(head, th.header);
            self.canvas.fill(Rect::new(head.x, head.bottom() - 1.0, head.w, 1.0), th.border);
            let mut x = head.x;
            let n = cols.len();
            for i in 0..n {
                let cw = shown[i];
                let cr = Rect::new(x, head.y, cw, head.h);
                let edge = Rect::new(x + cw - 3.0, head.y, 6.0, head.h);
                if i + 1 < n {
                    if self.mouse_over(edge) || matches!(self.st.resize_col, Some((rid, ci, _, _)) if rid == id && ci == i) {
                        self.set_cursor(CursorShape::ResizeH);
                    }
                    if let Some(p) = self.pressed(edge, 1)
                        && p.count == 2
                    {
                        ev.push(TableEvent::FitColumn(i));
                    } else if self.pressed(edge, 1).is_some() {
                        self.st.active = Some(id.with("resize"));
                        self.st.resize_col = Some((id, i, self.input.mouse.0, 0.0));
                        self.st.resize_pair = [(cols[i].width, cw), (cols[i + 1].width, shown[i + 1])];
                    }
                    if let Some((rid, ci, x0, _)) = self.st.resize_col
                        && rid == id && ci == i && self.input.down[0] {
                            let d = self.input.mouse.0 - x0;
                            let [(l0, ls), (r0, rs)] = self.st.resize_pair;
                            // a stretching column's set width changes by
                            // less than it is shown to
                            let set = |w0: f32, s: f32, d: f32| (w0 + d * w0.max(1.0) / s.max(1.0)).max(20.0);
                            if cols[i].stretch && cols[i + 1].stretch {
                                cols[i].width = set(l0, ls, d);
                                cols[i + 1].width = set(r0, rs, -d);
                            } else if first_flex <= i {
                                cols[i + 1].width = set(r0, rs, -d);
                            } else {
                                cols[i].width = set(l0, ls, d);
                            }
                        }
                }
                if self.st.resize_col.is_none() && !self.mouse_over(edge)
                    && let Some(p) = self.input.press.filter(|_| self.mouse_over(cr)) {
                        if p.button == 1 {
                            ev.push(TableEvent::HeaderClick(i));
                        } else if p.button == 3 {
                            ev.push(TableEvent::HeaderRightClick(p.pos));
                        }
                    }
                let c = &cols[i];
                self.canvas.text_in(self.text, cr.shrink_xy(6.0, 0.0), &c.title, px, false, th.text_dim, c.align);
                self.canvas.fill(Rect::new(x + cw - LINE, head.y + 4.0, LINE, head.h - 8.0), th.text_dim);
                x += cw;
            }
        }

        // scrolling
        if self.input.wheel != 0.0 && self.mouse_over(body) {
            state.scroll += self.input.wheel * rh * 3.0;
        }
        state.scroll = state.scroll.clamp(0.0, (content - body.h).max(0.0));
        self.scrollbar(id.with("sb"), sb, content, &mut state.scroll);

        // rows
        self.canvas.push_clip(body_in);
        let first = (state.scroll / rh) as usize;
        let last = (((state.scroll + body.h) / rh).ceil() as usize).min(rows);
        let mut buf = String::new();
        for row in first..last {
            let y = body.y + row as f32 * rh - state.scroll;
            let rr = Rect::new(body_in.x, y.round(), body_in.w, rh);
            let s = style(row);
            if s.selected {
                self.canvas.fill(rr, if focused { th.selection } else { th.selection_inactive });
            } else if row % 2 == 1 {
                self.canvas.fill(rr, th.row_alt);
            }
            if s.focused && focused {
                self.canvas.stroke(rr, th.accent.with_alpha(0xa0));
            }
            let color = if s.selected && focused {
                th.selection_text
            } else if s.playing {
                th.playing
            } else if s.dim {
                th.text_dim
            } else {
                th.text
            };
            if s.header {
                let hr = rr.shrink_xy(6.0, 0.0);
                let hr = Rect::new(hr.x + s.header_indent, hr.y, hr.w - s.header_indent, hr.h);
                buf.clear();
                cell(row, 1, &mut buf);
                let rw = if buf.is_empty() { 0.0 } else { self.text.measure(&buf, px, false) + 12.0 };
                if rw > 0.0 {
                    let dim = if s.selected && focused { color } else { th.text_dim };
                    self.canvas.text_in(self.text, hr, &buf, px, false, dim, Align::Right);
                }
                buf.clear();
                cell(row, 0, &mut buf);
                let tr = Rect::new(hr.x, hr.y, (hr.w - rw).max(0.0), hr.h);
                self.canvas.text_in(self.text, tr, &buf, px, true, color, Align::Left);
                self.canvas.fill(Rect::new(hr.x, rr.bottom() - 1.0, hr.w, 1.0), th.border);
                continue;
            }
            let mut x = body_in.x;
            for (ci, c) in cols.iter().enumerate() {
                let mut cr = Rect::new(x, rr.y, shown[ci], rh).shrink_xy(6.0, 0.0);
                if ci == 0 {
                    let ind = s.depth as f32 * 16.0;
                    cr.x += ind;
                    cr.w -= ind;
                    if let Some(exp) = s.expander {
                        let er = Rect::new(cr.x - 2.0, rr.y, 16.0, rh);
                        self.draw_icon(if exp { Icon::Expanded } else { Icon::Collapsed }, (er.x + 7.0, er.y + rh / 2.0), 8.0, th.text_dim);
                        if let Some(p) = self.pressed(er, 1)
                            && p.count == 1 {
                                ev.push(TableEvent::Toggle(row));
                            }
                        cr.x += 16.0;
                        cr.w -= 16.0;
                    }
                }
                buf.clear();
                cell(row, ci, &mut buf);
                if !buf.is_empty() && cr.w > 4.0 {
                    self.canvas.text_in(self.text, cr, &buf, px, s.bold, color, c.align);
                }
                x += shown[ci];
            }
        }
        // drop indicator
        let mut drop_row = None;
        if let Some(src) = self.dragging()
            && self.mouse_over(body) {
                let rel = self.input.mouse.1 - body.y + state.scroll;
                let row = ((rel / rh + 0.5) as usize).min(rows);
                drop_row = Some(row);
                let y = body.y + row as f32 * rh - state.scroll;
                self.canvas.fill(Rect::new(body_in.x, y.round() - 1.0, body_in.w, 2.0), th.accent);
                if self.input.release == Some(1) {
                    ev.push(TableEvent::Drop { source: src, row });
                }
            }
        let _ = drop_row;
        self.canvas.pop_clip();

        // presses on rows
        if let Some(p) = self.input.press.filter(|_| self.mouse_over(body_in)) {
            let consumed = ev.iter().any(|e| matches!(e, TableEvent::Toggle(_)));
            if !consumed {
                let row = ((p.pos.1 - body.y + state.scroll) / rh) as usize;
                let row = if row < rows { Some(row) } else { None };
                self.st.focus = Some(id);
                self.st.focus_is_text = false;
                ev.push(TableEvent::Press { row, press: p });
                if p.button == 1 && row.is_some() && p.count == 1 {
                    self.st.drag = Some(DragState { source: id, start: p.pos, active: false });
                }
                self.st.repaint = true;
            }
        }
        if let Some(d) = &self.st.drag
            && d.source == id && !d.active && self.input.down[0] {
                let (dx, dy) = (self.input.mouse.0 - d.start.0, self.input.mouse.1 - d.start.1);
                if dx * dx + dy * dy > 36.0 {
                    ev.push(TableEvent::DragStart);
                }
            }
        if focused && !self.keyboard_taken() {
            for k in &self.input.keys {
                ev.push(TableEvent::Key(*k));
            }
        }
        ev
    }

    /// Common selection behaviour for list-like tables: plain click selects
    /// one row, ctrl toggles, shift extends from `anchor`.
    pub fn apply_selection(sel: &mut Vec<bool>, anchor: &mut usize, row: usize, mods: Mods, keep_if_selected: bool) {
        if row >= sel.len() {
            return;
        }
        if mods.ctrl {
            sel[row] = !sel[row];
            *anchor = row;
        } else if mods.shift {
            let (a, b) = (*anchor.min(&mut row.clone()), (*anchor).max(row));
            for (i, s) in sel.iter_mut().enumerate() {
                *s = i >= a && i <= b;
            }
        } else if !(keep_if_selected && sel[row]) {
            for s in sel.iter_mut() {
                *s = false;
            }
            sel[row] = true;
            *anchor = row;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Canvas, Input, Text, Theme, UiState};

    fn menu_frame(st: &mut UiState, text: &mut Text, input: &Input, pixels: &mut [u32]) {
        st.frame += 1;
        let theme = Theme::dark();
        let mut ui = Ui {
            canvas: Canvas::new(pixels, 400, 300),
            text,
            input,
            theme: &theme,
            st,
            in_modal: false,
            in_popup: false,
        };
        let mb = Id::new("menubar");
        ui.menu_bar(mb, Rect::new(0.0, 0.0, 400.0, 24.0), &["File", "Edit"]);
        ui.popup_menu(mb.with(0usize), &[MenuItem::Item("Add files…"), MenuItem::Item("Quit")]);
        ui.popup_menu(mb.with(1usize), &[MenuItem::Item("Select all")]);
        ui.end_frame();
    }

    #[test]
    fn menu_stays_open_after_click() {
        let mut st = UiState::default();
        let mut text = Text::new();
        let mut pixels = vec![0; 400 * 300];
        let mb = Id::new("menubar");
        let mut input = Input {
            mouse: (20.0, 12.0),
            mouse_inside: true,
            down: [true, false, false],
            press: Some(Press { button: 1, pos: (20.0, 12.0), count: 1, mods: Mods::default() }),
            ..Default::default()
        };
        menu_frame(&mut st, &mut text, &input, &mut pixels);
        assert_eq!(st.popup.id, Some(mb.with(0usize)), "press should open the menu");

        input.down = [false; 3];
        input.press = None;
        input.release = Some(1);
        menu_frame(&mut st, &mut text, &input, &mut pixels);
        assert_eq!(st.popup.id, Some(mb.with(0usize)), "opening click's release should not close the menu");

        input.release = None;
        menu_frame(&mut st, &mut text, &input, &mut pixels);
        assert_eq!(st.popup.id, Some(mb.with(0usize)), "an idle frame should keep the menu open");
    }

    #[test]
    fn stretching_columns_share_the_spare_room() {
        let cols = [
            Column::new("#", 40.0, Align::Right),
            Column::new("Artist", 100.0, Align::Left).stretching(true),
            Column::new("Title", 300.0, Align::Left).stretching(true),
            Column::new("Rating", 60.0, Align::Center),
        ];
        let w = column_widths(&cols, 900.0);
        assert_eq!(w, vec![40.0, 200.0, 600.0, 60.0]);
        // none stretches: the last one takes the room
        let plain = [Column::new("a", 50.0, Align::Left), Column::new("b", 50.0, Align::Left)];
        assert_eq!(column_widths(&plain, 300.0), vec![50.0, 250.0]);
    }
}
