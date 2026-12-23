//! A yazi-style file browser: Miller columns (parent | current |
//! contents | preview grid, or parent | current | large preview), vim keys,
//! per-directory cursor memory, history, find.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{
    self, Align2, Color32, ColorImage, Event, FontId, Key, Rect, TextureHandle, TextureOptions, pos2, vec2,
};

use strawberry::decode::{self, Level};
use strawberry::preview::is_raw;

use crate::app::paint_image;

const ROW_H: f32 = 22.0;
const HEADER_H: f32 = 28.0;
const FOOTER_H: f32 = 24.0;
/// Column widths. On a folder: parent, current, contents, preview grid.
const RATIO_DIR: [f32; 4] = [1.0, 2.0, 2.0, 4.0];
/// On a file: parent, current, large preview.
const RATIO_FILE: [f32; 3] = [1.0, 2.0, 6.0];
/// Grid cell width in points, and thumbnail size (long side, pixels).
const GRID_CELL: f32 = 190.0;
pub(crate) const GRID_PX: u32 = 384;

const BG: Color32 = Color32::from_rgb(24, 25, 30);
const FG: Color32 = Color32::from_rgb(205, 208, 214);
const DIM: Color32 = Color32::from_rgb(120, 124, 134);
const DIR: Color32 = Color32::from_rgb(122, 162, 247);
const RAW: Color32 = Color32::from_rgb(224, 175, 104);
const SEL_BG: Color32 = Color32::from_rgb(122, 162, 247);
const SEL_FG: Color32 = Color32::from_rgb(24, 25, 30);
const PARENT_SEL_BG: Color32 = Color32::from_rgb(52, 56, 70);

#[derive(Clone)]
struct Item {
    name: String,
    path: PathBuf,
    is_dir: bool,
    is_raw: bool,
    size: u64,
}

#[derive(Clone, Default)]
struct Listing {
    items: Vec<Item>,
    error: Option<String>,
}

impl Listing {
    fn read(dir: &Path, hidden: bool) -> Listing {
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) => return Listing { items: Vec::new(), error: Some(e.to_string()) },
        };
        let mut items: Vec<Item> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !hidden && name.starts_with('.') {
                    return None;
                }
                let path = e.path();
                // Follow symlinks for the type, like yazi.
                let meta = std::fs::metadata(&path).or_else(|_| e.metadata()).ok();
                let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                let size = meta.as_ref().map_or(0, |m| m.len());
                Some(Item { is_raw: !is_dir && is_raw(&path), name, path, is_dir, size })
            })
            .collect();
        // Directories first, then case-insensitive by name.
        items.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Listing { items, error: None }
    }
}

/// What the app should do after a browser frame.
pub enum Action {
    None,
    /// Cull `dir`, starting at `file`.
    Open { dir: PathBuf, file: Option<PathBuf> },
    /// Back to the culling view.
    Close,
    Quit,
}

struct Find {
    query: String,
    /// Cursor before the search started (restored on Esc).
    origin: usize,
}

pub struct Browser {
    cwd: PathBuf,
    cur: Listing,
    cursor: usize,
    offset: usize,
    hidden: bool,
    /// Last selected child name per directory (yazi remembers these).
    remembered: HashMap<PathBuf, String>,
    /// Cached listings for the parent and preview columns.
    listings: HashMap<PathBuf, Listing>,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    find: Option<Find>,
    last_query: Option<String>,
    pending_g: bool,
    help: bool,
    /// Whether there is a culling view to go back to (Esc).
    can_close: bool,
    thumbs: Thumbs,
    /// How many thumbnails the grid showed last frame (for prefetching the
    /// grids of neighbouring folders).
    grid_capacity: usize,
}

impl Browser {
    /// Open at `dir`, with `select` (a child of `dir`) under the cursor.
    pub fn new(ctx: &egui::Context, dir: &Path, select: Option<&Path>, can_close: bool) -> Self {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let mut b = Browser {
            cwd: dir.clone(),
            cur: Listing::default(),
            cursor: 0,
            offset: 0,
            hidden: false,
            remembered: HashMap::new(),
            listings: HashMap::new(),
            back: Vec::new(),
            forward: Vec::new(),
            find: None,
            last_query: None,
            pending_g: false,
            help: false,
            can_close,
            thumbs: Thumbs::new(ctx.clone()),
            grid_capacity: 24,
        };
        if let Some(name) = select.and_then(|p| p.file_name()) {
            b.remembered.insert(dir.clone(), name.to_string_lossy().into_owned());
        }
        b.load_cwd();
        b
    }

    pub fn set_can_close(&mut self, can_close: bool) {
        self.can_close = can_close;
    }

    /// Show `dir` with `select` under the cursor (e.g. the photo being culled).
    /// Re-reads the directory: rejects may have changed it.
    pub fn reveal(&mut self, dir: &Path, select: Option<&Path>) {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if dir != self.cwd {
            self.remember();
            self.back.push(self.cwd.clone());
            self.forward.clear();
            self.cwd = dir.clone();
        }
        if let Some(name) = select.and_then(|p| p.file_name()) {
            self.remembered.insert(dir, name.to_string_lossy().into_owned());
        }
        self.listings.clear();
        self.load_cwd();
    }

    fn load_cwd(&mut self) {
        self.cur = Listing::read(&self.cwd, self.hidden);
        self.listings.insert(self.cwd.clone(), self.cur.clone());
        let want = self.remembered.get(&self.cwd);
        self.cursor = want
            .and_then(|n| self.cur.items.iter().position(|i| &i.name == n))
            .unwrap_or(0);
        self.offset = 0;
        self.find = None;
    }

    fn listing(&mut self, dir: &Path) -> &Listing {
        if !self.listings.contains_key(dir) {
            let l = Listing::read(dir, self.hidden);
            self.listings.insert(dir.to_path_buf(), l);
        }
        &self.listings[dir]
    }

    fn selected(&self) -> Option<&Item> {
        self.cur.items.get(self.cursor)
    }

    fn remember(&mut self) {
        if let Some(i) = self.selected() {
            let name = i.name.clone();
            self.remembered.insert(self.cwd.clone(), name);
        }
    }

    fn cd(&mut self, dir: PathBuf, record: bool) {
        if dir == self.cwd {
            return;
        }
        self.remember();
        if record {
            self.back.push(self.cwd.clone());
            self.forward.clear();
        }
        // Coming back up: select the directory we came from.
        if let Some(child) = self.cwd.strip_prefix(&dir).ok().and_then(|r| r.components().next()) {
            self.remembered.insert(dir.clone(), child.as_os_str().to_string_lossy().into_owned());
        }
        self.cwd = dir;
        self.load_cwd();
    }

    fn up(&mut self) {
        if let Some(p) = self.cwd.parent() {
            self.cd(p.to_path_buf(), true);
        }
    }

    /// `l` / Enter: enter a directory, or cull the folder of a raw file.
    fn open(&mut self) -> Action {
        let Some(item) = self.selected().cloned() else { return Action::None };
        if item.is_dir {
            self.cd(item.path, true);
            Action::None
        } else if item.is_raw {
            self.remember();
            Action::Open { dir: self.cwd.clone(), file: Some(item.path) }
        } else {
            Action::None
        }
    }

    fn move_by(&mut self, d: isize) {
        let n = self.cur.items.len();
        if n > 0 {
            self.cursor = (self.cursor as isize + d).clamp(0, n as isize - 1) as usize;
        }
    }

    fn find_next(&mut self, query: &str, from: usize, forward: bool, include_from: bool) {
        let n = self.cur.items.len();
        if n == 0 || query.is_empty() {
            return;
        }
        let q = query.to_lowercase();
        for k in 0..n {
            let step = if include_from { k } else { k + 1 };
            let i = if forward { (from + step) % n } else { (from + n * 2 - step) % n };
            if self.cur.items[i].name.to_lowercase().contains(&q) {
                self.cursor = i;
                return;
            }
        }
    }

    pub fn handle_input(&mut self, ctx: &egui::Context) -> Action {
        let events = ctx.input(|i| i.events.clone());
        let page = self.rows_visible(ctx).max(2) as isize;
        for ev in events {
            // Find mode: typing goes into the query.
            if let Some(f) = &mut self.find {
                match ev {
                    Event::Text(t) => {
                        f.query.push_str(&t);
                        let (q, o) = (f.query.clone(), f.origin);
                        self.find_next(&q, o, true, true);
                    }
                    Event::Key { key: Key::Backspace, pressed: true, .. } => {
                        f.query.pop();
                        let (q, o) = (f.query.clone(), f.origin);
                        self.cursor = o;
                        self.find_next(&q, o, true, true);
                    }
                    Event::Key { key: Key::Enter, pressed: true, .. } => {
                        self.last_query = Some(f.query.clone()).filter(|q| !q.is_empty());
                        self.find = None;
                    }
                    Event::Key { key: Key::Escape, pressed: true, .. } => {
                        self.cursor = f.origin;
                        self.find = None;
                    }
                    _ => {}
                }
                continue;
            }
            match ev {
                Event::Key { key, pressed: true, modifiers, .. } if modifiers.ctrl => match key {
                    Key::D => self.move_by(page / 2),
                    Key::U => self.move_by(-page / 2),
                    Key::F => self.move_by(page),
                    Key::B => self.move_by(-page),
                    _ => {}
                },
                Event::Key { key, pressed: true, .. } => match key {
                    Key::ArrowDown => self.move_by(1),
                    Key::ArrowUp => self.move_by(-1),
                    Key::ArrowLeft | Key::Backspace => self.up(),
                    Key::ArrowRight | Key::Enter => {
                        let a = self.open();
                        if !matches!(a, Action::None) {
                            return a;
                        }
                    }
                    Key::PageDown => self.move_by(page),
                    Key::PageUp => self.move_by(-page),
                    Key::Home => self.cursor = 0,
                    Key::End => self.cursor = self.cur.items.len().saturating_sub(1),
                    Key::Escape => {
                        if self.help {
                            self.help = false;
                        } else if self.can_close {
                            return Action::Close;
                        }
                    }
                    _ => {}
                },
                Event::Text(t) => {
                    for c in t.chars() {
                        let a = self.handle_char(c);
                        if !matches!(a, Action::None) {
                            return a;
                        }
                    }
                }
                _ => {}
            }
        }
        Action::None
    }

    fn handle_char(&mut self, c: char) -> Action {
        if self.pending_g {
            self.pending_g = false;
            match c {
                'g' => self.cursor = 0,
                'h' => {
                    if let Some(h) = std::env::var_os("HOME") {
                        self.cd(PathBuf::from(h), true);
                    }
                }
                _ => {}
            }
            return Action::None;
        }
        match c {
            'j' => self.move_by(1),
            'k' => self.move_by(-1),
            'J' => self.move_by(5),
            'K' => self.move_by(-5),
            'h' => self.up(),
            'l' => return self.open(),
            'g' => self.pending_g = true,
            'G' => self.cursor = self.cur.items.len().saturating_sub(1),
            '~' => {
                if let Some(h) = std::env::var_os("HOME") {
                    self.cd(PathBuf::from(h), true);
                }
            }
            'H' => {
                if let Some(d) = self.back.pop() {
                    self.forward.push(self.cwd.clone());
                    self.cd(d, false);
                }
            }
            'L' => {
                if let Some(d) = self.forward.pop() {
                    self.back.push(self.cwd.clone());
                    self.cd(d, false);
                }
            }
            '.' => {
                self.remember();
                self.hidden = !self.hidden;
                self.listings.clear();
                self.load_cwd();
            }
            '/' => self.find = Some(Find { query: String::new(), origin: self.cursor }),
            'n' | 'N' => {
                if let Some(q) = self.last_query.clone() {
                    self.find_next(&q, self.cursor, c == 'n', false);
                }
            }
            '?' => self.help = !self.help,
            'q' => return Action::Quit,
            _ => {}
        }
        Action::None
    }

    /// The preview grid of a folder's photos. Returns the photo clicked on.
    fn draw_grid(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        rect: Rect,
        raws: &[Item],
        wanted: &mut Vec<TKey>,
    ) -> Option<PathBuf> {
        let painter = painter.with_clip_rect(rect);
        let font = FontId::monospace(11.0);
        let inner = rect.shrink(10.0);
        if raws.is_empty() {
            painter.text(inner.left_top(), Align2::LEFT_TOP, "no raw files", FontId::monospace(13.0), DIM);
            self.grid_capacity = 0;
            return None;
        }
        let ncols = ((inner.width() / GRID_CELL).floor() as usize).max(1);
        let cell_w = inner.width() / ncols as f32;
        let label_h = 16.0;
        let cell_h = cell_w * 2.0 / 3.0 + label_h;
        let nrows = ((inner.height() / cell_h).floor() as usize).max(1);
        let capacity = ncols * nrows;
        self.grid_capacity = capacity;
        // If not everything fits, the last cell says how many are left.
        let shown = if raws.len() > capacity { capacity - 1 } else { raws.len() };

        let cell = |i: usize| {
            let (r, c) = (i / ncols, i % ncols);
            Rect::from_min_size(inner.min + vec2(c as f32 * cell_w, r as f32 * cell_h), vec2(cell_w, cell_h))
        };
        for (i, item) in raws.iter().take(shown).enumerate() {
            let c = cell(i).shrink(4.0);
            let img_area = Rect::from_min_max(c.min, pos2(c.right(), c.bottom() - label_h));
            let key = (item.path.clone(), GRID_PX);
            wanted.push(key.clone());
            match self.thumbs.get(&key) {
                Some(Ok(t)) => {
                    let swap = decode::swaps_axes(t.orientation);
                    let (tw, th) = if swap { (t.size[1], t.size[0]) } else { (t.size[0], t.size[1]) };
                    let s = (img_area.width() / tw as f32).min(img_area.height() / th as f32);
                    let r = Rect::from_center_size(img_area.center(), vec2(tw as f32 * s, th as f32 * s));
                    paint_image(&painter, &t.tex, r, t.orientation, c);
                }
                Some(Err(_)) => {
                    painter.rect_filled(img_area, 2.0, Color32::from_rgb(40, 30, 32));
                }
                None => {
                    painter.rect_filled(img_area, 2.0, Color32::from_rgb(34, 36, 44));
                }
            }
            painter.text(
                pos2(c.center().x, c.bottom() - label_h / 2.0),
                Align2::CENTER_CENTER,
                &item.name,
                font.clone(),
                DIM,
            );
        }
        if shown < raws.len() {
            let c = cell(shown).shrink(4.0);
            painter.rect_filled(c, 2.0, Color32::from_rgb(34, 36, 44));
            painter.text(c.center(), Align2::CENTER_CENTER, format!("+{}", raws.len() - shown), FontId::monospace(16.0), DIM);
        }

        // Click a thumbnail: cull that folder from this photo.
        let resp = ui.interact(rect, ui.scope_id().with("browser-grid"), egui::Sense::click());
        if resp.clicked()
            && let Some(p) = resp.interact_pointer_pos()
        {
            let (c, r) = (((p.x - inner.left()) / cell_w) as usize, ((p.y - inner.top()) / cell_h) as usize);
            if p.x >= inner.left() && p.y >= inner.top() && c < ncols {
                let i = r * ncols + c;
                if i < shown {
                    return Some(raws[i].path.clone());
                }
            }
        }
        None
    }

    fn rows_visible(&self, ctx: &egui::Context) -> usize {
        let h = ctx.content_rect().height() - HEADER_H - FOOTER_H;
        (h / ROW_H).floor().max(1.0) as usize
    }

    // ------------------------------------------------------------------
    // Drawing

    pub fn ui(&mut self, ui: &mut egui::Ui) -> Action {
        let ctx = ui.ctx().clone();
        self.thumbs.poll();
        let area = ctx.content_rect();
        let painter = ui.painter().clone();
        painter.rect_filled(area, 0.0, BG);

        // Header: current directory, ~ for home.
        let header = Rect::from_min_size(area.min, vec2(area.width(), HEADER_H));
        let font = FontId::monospace(13.0);
        painter.text(
            pos2(header.left() + 10.0, header.center().y),
            Align2::LEFT_CENTER,
            pretty_path(&self.cwd),
            FontId::monospace(14.0),
            DIR,
        );

        let body = Rect::from_min_max(pos2(area.left(), header.bottom()), pos2(area.right(), area.bottom() - FOOTER_H));
        // On a folder: parent | current | its contents | preview grid.
        // On a file:   parent | current | large preview.
        // Parent and current keep their width either way.
        let on_dir = self.selected().is_some_and(|i| i.is_dir);
        let ratio: &[f32] = if on_dir { &RATIO_DIR } else { &RATIO_FILE };
        let total: f32 = ratio.iter().sum();
        let mut cols = Vec::with_capacity(ratio.len());
        let mut x = body.left();
        for (i, r) in ratio.iter().enumerate() {
            let right = if i + 1 == ratio.len() { body.right() } else { x + body.width() * r / total };
            cols.push(Rect::from_min_max(pos2(x, body.top()), pos2(right, body.bottom())));
            x = right;
        }
        let (c0, c1, c2) = (cols[0], cols[1], cols[2]);
        for c in &cols[..cols.len() - 1] {
            painter.vline(c.right(), body.y_range(), egui::Stroke::new(1.0, Color32::from_rgb(45, 48, 58)));
        }
        let rows = (body.height() / ROW_H).floor().max(1.0) as usize;
        let ppp = ctx.pixels_per_point();
        // Thumbnails wanted this frame, most important first.
        let mut wanted: Vec<TKey> = Vec::new();

        // Parent column, with the current directory highlighted.
        if let Some(parent) = self.cwd.parent().map(Path::to_path_buf) {
            let name = self.cwd.file_name().map(|n| n.to_string_lossy().into_owned());
            let l = self.listing(&parent).clone();
            let sel = name.and_then(|n| l.items.iter().position(|i| i.name == n));
            let off = centered_offset(sel.unwrap_or(0), l.items.len(), rows);
            draw_list(&painter, c0, &l, sel, off, PARENT_SEL_BG, false);
        }

        // Current column; keep the cursor in view with a little padding.
        let n = self.cur.items.len();
        let pad = (rows / 6).min(5);
        if self.cursor < self.offset + pad {
            self.offset = self.cursor.saturating_sub(pad);
        } else if self.cursor + pad >= self.offset + rows {
            self.offset = (self.cursor + pad + 1).saturating_sub(rows);
        }
        self.offset = self.offset.min(n.saturating_sub(rows));
        draw_list(&painter, c1, &self.cur, Some(self.cursor), self.offset, SEL_BG, true);

        // Preview column(s).
        let mut action = Action::None;
        if let Some(item) = self.selected().cloned() {
            let inner = c2.shrink(10.0);
            if item.is_dir {
                let l = self.listing(&item.path).clone();
                let sel = self.remembered.get(&item.path).and_then(|n| l.items.iter().position(|i| &i.name == n));
                draw_list(&painter, c2, &l, sel, centered_offset(sel.unwrap_or(0), l.items.len(), rows), PARENT_SEL_BG, false);
                // Fourth column: a grid of the folder's photos. Click one to cull from it.
                let raws: Vec<Item> = l.items.iter().filter(|i| i.is_raw).cloned().collect();
                let grid = cols[3];
                let clicked = self.draw_grid(ui, &painter, grid, &raws, &mut wanted);
                if let Some(file) = clicked {
                    self.remember();
                    action = Action::Open { dir: item.path.clone(), file: Some(file) };
                }
            } else if item.is_raw {
                let size = bucket((inner.width().max(inner.height()) * ppp) as u32);
                let key = (item.path.clone(), size);
                let small = (item.path.clone(), GRID_PX);
                // The small thumbnail (~3 ms) shows while the sharp one loads.
                wanted.push(small.clone());
                wanted.push(key.clone());
                let shown = match self.thumbs.get(&key) {
                    Some(r) => Some(r),
                    None => self.thumbs.get(&small),
                };
                match shown {
                    Some(Ok(t)) => {
                        let swap = decode::swaps_axes(t.orientation);
                        let (tw, th) = if swap { (t.size[1], t.size[0]) } else { (t.size[0], t.size[1]) };
                        let s = (inner.width() / tw as f32).min((inner.height() - 40.0) / th as f32);
                        let r = Rect::from_min_size(inner.min, vec2(tw as f32 * s, th as f32 * s));
                        paint_image(&painter, &t.tex, r, t.orientation, c2);
                        let (fw, fh) = if swap { (t.full[1], t.full[0]) } else { (t.full[0], t.full[1]) };
                        let info = format!("{fw} x {fh}   {}", human_size(item.size));
                        painter.text(pos2(r.left(), r.bottom() + 12.0), Align2::LEFT_TOP, info, font.clone(), DIM);
                    }
                    Some(Err(e)) => {
                        painter.text(inner.left_top(), Align2::LEFT_TOP, e, font.clone(), Color32::LIGHT_RED);
                    }
                    None => {
                        painter.text(inner.left_top(), Align2::LEFT_TOP, "loading…", font.clone(), DIM);
                    }
                }
            } else {
                let info = format!("{}\n\n{}", item.name, human_size(item.size));
                painter.text(inner.left_top(), Align2::LEFT_TOP, info, font.clone(), DIM);
            }
        }
        // Grid thumbnails of the neighbouring folders, so moving through a
        // list of shoots shows their grids right away.
        if on_dir {
            for d in [1isize, -1] {
                let i = self.cursor as isize + d;
                if let Some(it) = usize::try_from(i).ok().and_then(|i| self.cur.items.get(i)).cloned()
                    && it.is_dir
                {
                    let l = self.listing(&it.path).clone();
                    let cap = self.grid_capacity.max(1);
                    wanted.extend(l.items.iter().filter(|i| i.is_raw).take(cap).map(|i| (i.path.clone(), GRID_PX)));
                }
            }
        } else {
            // Previews of the neighbouring photos: sharp for the next and
            // previous one, small two steps out.
            let inner = c2.shrink(10.0);
            let large = bucket((inner.width().max(inner.height()) * ppp) as u32);
            for (d, px) in [(1isize, large), (-1, large), (2, GRID_PX), (-2, GRID_PX)] {
                let i = self.cursor as isize + d;
                if let Some(it) = usize::try_from(i).ok().and_then(|i| self.cur.items.get(i))
                    && it.is_raw
                {
                    wanted.push((it.path.clone(), px));
                }
            }
        }
        self.thumbs.request(wanted);
        // Mouse: wheel moves, click selects, double-click opens.
        let resp = ui.interact(c1, ui.scope_id().with("browser-list"), egui::Sense::click());
        let scroll = ctx.input(|i| i.smooth_scroll_delta.y);
        if resp.hovered() && scroll.abs() > 0.5 {
            self.move_by(if scroll > 0.0 { -1 } else { 1 });
        }
        if let Some(p) = resp.interact_pointer_pos() {
            let row = ((p.y - c1.top()) / ROW_H) as usize + self.offset;
            if row < n {
                self.cursor = row;
                if resp.double_clicked() {
                    action = self.open();
                }
            }
        }

        // Footer: find prompt or selection info; position on the right.
        let footer = Rect::from_min_max(pos2(area.left(), area.bottom() - FOOTER_H), area.max);
        painter.rect_filled(footer, 0.0, Color32::from_rgb(32, 34, 42));
        let left = match &self.find {
            Some(f) => format!("Find: {}▏", f.query),
            None => match self.selected() {
                Some(i) if i.is_dir => i.name.clone(),
                Some(i) => format!("{}   {}", i.name, human_size(i.size)),
                None => self.cur.error.clone().unwrap_or_else(|| "empty".into()),
            },
        };
        let raws = self.cur.items.iter().filter(|i| i.is_raw).count();
        let mut right = String::new();
        if raws > 0 {
            right.push_str(&format!("{raws} raw   "));
        }
        right.push_str(&format!("{}/{}   ? help", if n == 0 { 0 } else { self.cursor + 1 }, n));
        painter.text(pos2(footer.left() + 10.0, footer.center().y), Align2::LEFT_CENTER, left, font.clone(), FG);
        painter.text(pos2(footer.right() - 10.0, footer.center().y), Align2::RIGHT_CENTER, right, font.clone(), DIM);

        if self.help {
            let galley = painter.layout_no_wrap(HELP.into(), FontId::monospace(15.0), Color32::WHITE);
            let r = Rect::from_center_size(area.center(), galley.size() + vec2(48.0, 40.0));
            painter.rect_filled(r, 8.0, Color32::from_black_alpha(235));
            painter.galley(r.min + vec2(24.0, 20.0), galley, Color32::WHITE);
        }
        action
    }
}

const HELP: &str = "\
Browser: keys (like yazi)

  j k  ↓ ↑         move            J K   move by 5
  h  ← Backspace   parent directory
  l  → Enter       enter directory / cull the folder of a raw file
  gg  G            top / bottom    Ctrl-d Ctrl-u  half page
  gh  ~            home
  H  L             back / forward in history
  /  n  N          find, next / previous match
  .                show hidden files
  Esc              back to the photo   q  quit";

fn centered_offset(sel: usize, n: usize, rows: usize) -> usize {
    sel.saturating_sub(rows / 2).min(n.saturating_sub(rows))
}

fn draw_list(
    painter: &egui::Painter,
    rect: Rect,
    l: &Listing,
    sel: Option<usize>,
    offset: usize,
    sel_bg: Color32,
    sizes: bool,
) {
    let painter = painter.with_clip_rect(rect);
    let font = FontId::monospace(13.0);
    if let Some(e) = &l.error {
        painter.text(rect.left_top() + vec2(10.0, 6.0), Align2::LEFT_TOP, e, font, Color32::LIGHT_RED);
        return;
    }
    if l.items.is_empty() {
        painter.text(rect.left_top() + vec2(10.0, 6.0), Align2::LEFT_TOP, "empty", font, DIM);
        return;
    }
    let rows = (rect.height() / ROW_H).ceil() as usize;
    for (row, (i, item)) in l.items.iter().enumerate().skip(offset).take(rows).enumerate() {
        let r = Rect::from_min_size(pos2(rect.left(), rect.top() + row as f32 * ROW_H), vec2(rect.width(), ROW_H));
        let selected = sel == Some(i);
        if selected {
            painter.rect_filled(r.shrink2(vec2(4.0, 1.0)), 3.0, sel_bg);
        }
        let color = match () {
            _ if selected && sel_bg == SEL_BG => SEL_FG,
            _ if item.is_dir => DIR,
            _ if item.is_raw => RAW,
            _ if item.name.starts_with('.') => DIM,
            _ => FG,
        };
        let icon = if item.is_dir { "▸ " } else if item.is_raw { "◆ " } else { "  " };
        painter.text(pos2(r.left() + 10.0, r.center().y), Align2::LEFT_CENTER, format!("{icon}{}", item.name), font.clone(), color);
        if sizes && !item.is_dir {
            let c = if selected { SEL_FG } else { DIM };
            painter.text(pos2(r.right() - 10.0, r.center().y), Align2::RIGHT_CENTER, human_size(item.size), font.clone(), c);
        }
    }
}

fn pretty_path(p: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(rest) = p.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() { "~".into() } else { format!("~/{}", rest.display()) };
    }
    p.display().to_string()
}

fn human_size(b: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < U.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{b}B") } else { format!("{v:.1}{}", U[u]) }
}

// ---------------------------------------------------------------------------
// Preview thumbnails: a few background workers and a priority queue that is
// replaced every frame, so only what is on screen (or next to it) gets loaded
// and moving quickly never builds up a backlog.

pub(crate) struct Thumb {
    pub(crate) tex: TextureHandle,
    pub(crate) size: [u32; 2],
    pub(crate) orientation: u8,
    full: [u32; 2],
}

/// (file, long side in pixels)
pub(crate) type TKey = (PathBuf, u32);

/// Round preview sizes up to steps of 256 px, so resizing the window by a
/// few pixels doesn't decode everything again.
fn bucket(px: u32) -> u32 {
    px.div_ceil(256).max(1) * 256
}

#[derive(Default)]
struct Queue {
    jobs: std::collections::VecDeque<TKey>,
    in_flight: std::collections::HashSet<TKey>,
}

pub(crate) struct Thumbs {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    rx: Receiver<(TKey, Result<Thumb, String>)>,
    cache: HashMap<TKey, Result<Thumb, String>>,
    last: Vec<TKey>,
}

impl Thumbs {
    pub(crate) fn new(ctx: egui::Context) -> Self {
        let shared: Arc<(Mutex<Queue>, Condvar)> = Default::default();
        let (tx, rx) = crossbeam_channel::unbounded();
        for i in 0..3 {
            let (s, tx, ctx) = (shared.clone(), tx.clone(), ctx.clone());
            std::thread::Builder::new()
                .name(format!("browser-preview-{i}"))
                .spawn(move || thumb_worker(s, tx, ctx))
                .unwrap();
        }
        Thumbs { shared, rx, cache: HashMap::new(), last: Vec::new() }
    }

    pub(crate) fn poll(&mut self) {
        while let Ok((k, r)) = self.rx.try_recv() {
            self.cache.insert(k, r);
        }
    }

    pub(crate) fn get(&self, key: &TKey) -> Option<&Result<Thumb, String>> {
        self.cache.get(key)
    }

    /// Set what should be loaded, most important first.
    pub(crate) fn request(&mut self, wanted: Vec<TKey>) {
        if wanted == self.last {
            return;
        }
        // Bound memory: forget thumbnails that are not wanted any more once
        // the cache gets big (a 384 px thumbnail is ~0.4 MB of GPU memory).
        if self.cache.len() > 600 {
            let keep: std::collections::HashSet<&TKey> = wanted.iter().collect();
            self.cache.retain(|k, _| keep.contains(k));
        }
        let (m, cv) = &*self.shared;
        let mut q = m.lock().unwrap();
        q.jobs = wanted
            .iter()
            .filter(|k| !self.cache.contains_key(*k) && !q.in_flight.contains(*k))
            .cloned()
            .collect();
        cv.notify_all();
        drop(q);
        self.last = wanted;
    }
}

fn thumb_worker(
    shared: Arc<(Mutex<Queue>, Condvar)>,
    tx: Sender<(TKey, Result<Thumb, String>)>,
    ctx: egui::Context,
) {
    loop {
        let key = {
            let (m, cv) = &*shared;
            let mut q = m.lock().unwrap();
            loop {
                if let Some(k) = q.jobs.pop_front() {
                    q.in_flight.insert(k.clone());
                    break k;
                }
                q = cv.wait(q).unwrap();
            }
        };
        let (path, px) = &key;
        // Grid thumbnails come from the small embedded preview; larger ones are
        // decoded from the full-size JPEG so they are sharp.
        let level = if *px <= GRID_PX { Level::Quick(*px, *px) } else { Level::Fit(*px, *px) };
        let r = std::panic::catch_unwind(|| decode::load(path, level, 8192))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("decoder crashed")))
            .map(|(d, _)| {
                let pixels: Vec<Color32> = bytemuck::cast_vec(d.rgba);
                let img = ColorImage::new([d.width as usize, d.height as usize], pixels);
                Thumb {
                    tex: ctx.load_texture(format!("thumb:{}:{px}", path.display()), img, TextureOptions::LINEAR),
                    size: [d.width, d.height],
                    orientation: d.orientation,
                    full: [d.full_width, d.full_height],
                }
            })
            .map_err(|e| format!("{e:#}"));
        shared.0.lock().unwrap().in_flight.remove(&key);
        if tx.send((key, r)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}
