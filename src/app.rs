//! The culling UI: one image at a time, vim-style keys, aggressive prefetching.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{
    self, Align2, Color32, ColorImage, Event, FontId, Key, Mesh, Pos2, Rect, Shape, TextureHandle,
    TextureOptions, Vec2, pos2, vec2,
};

use strawberry::decode::{self, Level, swaps_axes};
use strawberry::folder::{self, Rejection};
use strawberry::scene::{self, Stamp};

use crate::browser::{self, Browser, GRID_PX, TKey, Thumbs};

/// Sharp images prefetched on both sides of the current one: going back and
/// forth between neighbours never waits.
const AROUND: usize = 8;
/// Sharp images prefetched in the direction of travel (for flicking).
const AHEAD: usize = 12;
/// Quick placeholders prefetched on both sides.
const QUICK_AHEAD: usize = 4;
/// Sharp images kept on each side, whatever the direction (one is ~18 MB of
/// GPU memory at 1440p, so this caps usage at ~450 MB).
const KEEP: usize = 12;
/// RAW mode: raw renders prefetched on each side (LibRaw takes ~175 ms per
/// image at display size, so this is a smaller window than for JPEGs).
const RAW_AROUND: usize = 2;
/// Raw renders kept on each side (~33 MB of GPU memory each at 1440p).
const RAW_KEEP: usize = 5;
/// Full-resolution raws (100% zoom, ~130 MB each) kept on each side.
const RAW_FULL_KEEP: usize = 1;
/// Height of the bottom status bar.
const STATUS_H: f32 = 24.0;

pub fn run(dir: Option<PathBuf>, flick: Option<u64>, raw: bool) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("stRAWberry")
            .with_app_id("strawberry")
            .with_inner_size([1600.0, 1000.0])
            .with_maximized(true),
        ..Default::default()
    };
    eframe::run_native(
        "stRAWberry",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, dir, flick, raw)))),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

// ---------------------------------------------------------------------------
// Background loader

type Key_ = (u64, Level);

struct Job {
    key: Key_,
    path: PathBuf,
    /// For the image on screen (as opposed to prefetch).
    current: bool,
}

#[derive(Clone)]
struct Loaded {
    tex: TextureHandle,
    /// Texture size (stored orientation).
    size: [u32; 2],
    orientation: u8,
    /// Size of the largest embedded preview (stored orientation): 100% zoom.
    full: [u32; 2],
}

#[derive(Clone)]
enum Slot {
    Ready(Loaded),
    Failed(String),
}

struct Done {
    key: Key_,
    result: Result<Loaded, String>,
    /// Abandoned because it was no longer wanted: not a failure, not cached.
    cancelled: bool,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    in_flight: HashSet<Key_>,
    /// Everything the UI currently wants (queued or in flight).
    wanted: HashSet<Key_>,
    shutdown: bool,
}

struct Loader {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    rx: Receiver<Done>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Loader {
    fn new(ctx: egui::Context) -> Self {
        let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let (tx, rx) = crossbeam_channel::unbounded();
        let n = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(3, 10) - 2;
        let threads = (0..n)
            .map(|i| {
                let shared = shared.clone();
                let tx = tx.clone();
                let ctx = ctx.clone();
                std::thread::Builder::new()
                    .name(format!("loader-{i}"))
                    .spawn(move || worker(shared, tx, ctx))
                    .unwrap()
            })
            .collect();
        Loader { shared, rx, threads }
    }

    /// Replace the pending queue (priority order). In-flight jobs continue.
    fn set_queue(&self, jobs: impl IntoIterator<Item = Job>) {
        let (m, cv) = &*self.shared;
        let mut q = m.lock().unwrap();
        let in_flight = std::mem::take(&mut q.in_flight);
        let jobs: Vec<Job> = jobs.into_iter().collect();
        q.wanted = jobs.iter().map(|j| j.key).collect();
        q.jobs = jobs.into_iter().filter(|j| !in_flight.contains(&j.key)).collect();
        q.in_flight = in_flight;
        cv.notify_all();
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        let (m, cv) = &*self.shared;
        m.lock().unwrap().shutdown = true;
        cv.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn worker(shared: Arc<(Mutex<Queue>, Condvar)>, tx: Sender<Done>, ctx: egui::Context) {
    let max_side = 16384;
    loop {
        let job = {
            let (m, cv) = &*shared;
            let mut q = m.lock().unwrap();
            loop {
                if q.shutdown {
                    return;
                }
                if let Some(j) = q.jobs.pop_front() {
                    q.in_flight.insert(j.key);
                    break j;
                }
                q = cv.wait(q).unwrap();
            }
        };
        let max_side = max_side.min(ctx.input(|i| i.max_texture_side) as u32);
        // Raw prefetches take turns; the raw on screen starts right away.
        let _raw_slot = (job.key.1.is_raw() && !job.current).then(strawberry::raw::gate::acquire);
        // Long raw reads give up as soon as the image is no longer wanted.
        let cancelled = || !shared.0.lock().unwrap().wanted.contains(&job.key);
        let load = || {
            decode::load_cancellable(&job.path, job.key.1, max_side, &cancelled).map(|(d, _)| {
                let pixels: Vec<Color32> = bytemuck::cast_vec(d.rgba);
                let img = ColorImage::new([d.width as usize, d.height as usize], pixels);
                let name = format!("{}#{:?}", job.path.display(), job.key.1);
                Loaded {
                    tex: ctx.load_texture(name, img, TextureOptions::LINEAR),
                    size: [d.width, d.height],
                    orientation: d.orientation,
                    full: [d.full_width, d.full_height],
                }
            })
        };
        // A malformed file must never take a worker down with it.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(load))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("decoder crashed on this file")));
        let cancelled = matches!(&outcome, Err(e) if e.is::<strawberry::raw::Cancelled>());
        let result = outcome.map_err(|e| format!("{e:#}"));
        shared.0.lock().unwrap().in_flight.remove(&job.key);
        if tx.send(Done { key: job.key, result, cancelled }).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// App

struct Entry {
    id: u64,
    path: PathBuf,
    /// When it was taken; filled in by a background reader after the folder opens.
    stamp: Option<Stamp>,
}

enum Mode {
    Normal,
    Help,
    ConfirmDelete(usize),
    /// Overview of the folder's scenes.
    Scenes,
}

/// How the folder splits into scenes (see `scene.rs`).
#[derive(Default)]
struct Scenes {
    /// Ranges of indices into `App::files`, tiling it. Empty until every
    /// photo's time has been read.
    list: Vec<Range<usize>>,
    /// Capture time of each photo, parallel to `App::files`.
    times: Vec<Option<f64>>,
    /// The gap chosen for this shoot, and the user's override (`+` / `-`).
    auto_gap: f64,
    gap_override: Option<f64>,
    /// Photos whose time is still being read.
    pending: usize,
    /// Results of the background reader, and its cancel flag.
    rx: Option<Receiver<(u64, Stamp)>>,
    cancel: Option<Arc<AtomicBool>>,
    // Overview state.
    sel: usize,
    top_row: usize,
    cols: usize,
    rows: usize,
}

impl Scenes {
    fn gap(&self) -> f64 {
        self.gap_override.unwrap_or(self.auto_gap)
    }
}

/// Read the capture times of `jobs` on a couple of threads. Small header
/// reads only; two threads are enough, and leave the link to the images.
fn read_stamps(jobs: Vec<(u64, PathBuf)>, tx: Sender<(u64, Stamp)>, cancel: Arc<AtomicBool>, ctx: egui::Context) {
    let jobs = Arc::new(jobs);
    let next = Arc::new(AtomicUsize::new(0));
    for i in 0..2 {
        let (jobs, next, tx, cancel, ctx) = (jobs.clone(), next.clone(), tx.clone(), cancel.clone(), ctx.clone());
        std::thread::Builder::new()
            .name(format!("stamps-{i}"))
            .spawn(move || {
                while !cancel.load(Ordering::Relaxed) {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    let Some((id, path)) = jobs.get(k) else { break };
                    let s = std::panic::catch_unwind(|| scene::stamp(path)).unwrap_or_default();
                    if tx.send((*id, s)).is_err() {
                        break;
                    }
                    // Repaint only now and then: the results are applied in a batch.
                    if k % 16 == 0 || k + 1 == jobs.len() {
                        ctx.request_repaint();
                    }
                }
                ctx.request_repaint();
            })
            .unwrap();
    }
}

struct App {
    dir: Option<PathBuf>,
    files: Vec<Entry>,
    next_id: u64,
    cur: usize,
    forward: bool,
    cache: HashMap<Key_, Slot>,
    loader: Loader,
    /// Image area in physical pixels.
    target: (u32, u32),
    zoom: bool,
    /// Show the LibRaw rendering of the raw data instead of the embedded JPEG.
    raw_mode: bool,
    /// Zoom center, normalized display coordinates.
    zoom_center: Vec2,
    count: Option<usize>,
    pending_g: bool,
    undo: Vec<(Rejection, usize, Entry)>,
    scenes: Scenes,
    ctx: egui::Context,
    /// Thumbnails for the scene overview.
    thumbs: Thumbs,
    mode: Mode,
    message: Option<(String, Instant)>,
    rejected: usize,
    /// When the user navigated to the current image, until it is shown sharp.
    nav_at: Option<Instant>,
    last_latency: Option<Duration>,
    queue_dirty: bool,
    flick: Option<FlickBench>,
    /// Keys injected for end-to-end tests (`STRAWBERRY_KEYS`), last first.
    script: Vec<char>,
    /// The yazi-style file browser (kept alive so it remembers where it was).
    browser: Option<Browser>,
    show_browser: bool,
    script_next: Instant,
    shots: usize,
    /// Status messages from background tasks (e.g. clipboard copy).
    notes: (Sender<String>, Receiver<String>),
}

impl App {
    fn new(cc: &eframe::CreationContext, dir: Option<PathBuf>, flick: Option<u64>, raw: bool) -> Self {
        let ctx = cc.egui_ctx.clone();
        ctx.set_visuals(egui::Visuals::dark());
        let mut app = App {
            dir: None,
            files: Vec::new(),
            next_id: 0,
            cur: 0,
            forward: true,
            cache: HashMap::new(),
            loader: Loader::new(ctx.clone()),
            target: (0, 0),
            zoom: false,
            raw_mode: raw,
            zoom_center: vec2(0.5, 0.5),
            count: None,
            pending_g: false,
            undo: Vec::new(),
            scenes: Scenes::default(),
            ctx: ctx.clone(),
            thumbs: Thumbs::new(ctx.clone()),
            mode: Mode::Normal,
            message: None,
            rejected: 0,
            nav_at: None,
            last_latency: None,
            queue_dirty: true,
            flick: flick.map(|ms| FlickBench::new(Duration::from_millis(ms))),
            script: std::env::var("STRAWBERRY_KEYS").unwrap_or_default().chars().rev().collect(),
            notes: crossbeam_channel::unbounded(),
            browser: None,
            show_browser: false,
            script_next: Instant::now(),
            shots: 0,
        };
        match dir {
            // A raw file: cull its folder, starting there.
            Some(p) if p.is_file() => {
                let parent = p.parent().map(Path::to_path_buf).unwrap_or_default();
                app.open_at(&parent, Some(&p));
            }
            // A folder with raws: cull it. Anything else: browse.
            Some(d) if folder::scan(&d).is_ok_and(|f| !f.is_empty()) => app.open_folder(&d),
            Some(d) => {
                app.browser = Some(Browser::new(&ctx, &d, None, false));
                app.show_browser = true;
            }
            None => app.open_browser(&ctx),
        }
        app
    }

    fn open_folder(&mut self, dir: &Path) {
        match folder::scan(dir) {
            Ok(paths) => {
                self.files = paths
                    .into_iter()
                    .map(|path| {
                        self.next_id += 1;
                        Entry { id: self.next_id, path, stamp: None }
                    })
                    .collect();
                self.dir = Some(dir.to_path_buf());
                self.cur = 0;
                self.forward = true;
                self.cache.clear();
                self.undo.clear();
                self.rejected = folder::rejected_count(dir).unwrap_or(0);
                self.mode = Mode::Normal;
                self.zoom = false;
                self.navigated();
                self.start_scenes();
                let n = self.files.len();
                self.say(format!("{n} raw files in {}", dir.display()));
            }
            Err(e) => self.say(format!("Cannot open folder: {e:#}")),
        }
    }

    // ------------------------------------------------------------------
    // Scenes

    /// Start reading the capture times of the open folder.
    fn start_scenes(&mut self) {
        if let Some(c) = self.scenes.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        let jobs: Vec<(u64, PathBuf)> = self.files.iter().map(|e| (e.id, e.path.clone())).collect();
        self.scenes = Scenes {
            pending: jobs.len(),
            rx: Some(rx),
            cancel: Some(cancel.clone()),
            ..Scenes::default()
        };
        read_stamps(jobs, tx, cancel, self.ctx.clone());
    }

    /// Apply the capture times that have arrived; group once all are in.
    fn poll_scenes(&mut self) {
        let Some(rx) = self.scenes.rx.clone() else { return };
        let mut got = false;
        while let Ok((id, stamp)) = rx.try_recv() {
            // A rejected photo waits in the undo stack: it still needs its time.
            let entry = match self.files.iter_mut().find(|e| e.id == id) {
                Some(e) => Some(e),
                None => self.undo.iter_mut().map(|u| &mut u.2).find(|e| e.id == id),
            };
            if let Some(e) = entry {
                e.stamp = Some(stamp);
            }
            self.scenes.pending = self.scenes.pending.saturating_sub(1);
            got = true;
        }
        if got && self.scenes.pending == 0 {
            self.scenes.rx = None;
            self.scenes.cancel = None;
            self.regroup();
        }
    }

    /// Recompute the scenes from the capture times (cheap).
    fn regroup(&mut self) {
        if self.scenes.pending > 0 {
            return;
        }
        let stamps: Vec<Stamp> = self.files.iter().map(|e| e.stamp.unwrap_or_default()).collect();
        let times = scene::times(&stamps);
        self.scenes.auto_gap = scene::auto_gap(&times);
        self.scenes.list = scene::split(&times, self.scenes.gap());
        self.scenes.times = times;
        self.scenes.sel = scene::scene_of(&self.scenes.list, self.cur);
    }

    /// (index, range) of the scene the current photo is in.
    fn current_scene(&self) -> Option<(usize, Range<usize>)> {
        let s = &self.scenes.list;
        (!s.is_empty()).then(|| {
            let i = scene::scene_of(s, self.cur);
            (i, s[i].clone())
        })
    }

    /// Jump `n` scenes forward (or backward when negative). Going back from
    /// inside a scene first returns to its start.
    fn scene_jump(&mut self, n: isize) {
        let Some((s, r)) = self.current_scene() else {
            let msg = if self.scenes.pending > 0 { "Still reading capture times…" } else { "No scenes" };
            self.say(msg.into());
            return;
        };
        let last = self.scenes.list.len() as isize - 1;
        let target = if n > 0 {
            s as isize + n
        } else if self.cur > r.start {
            s as isize + n + 1
        } else {
            s as isize + n
        };
        if target < 0 || target > last {
            self.say(if n > 0 { "Last scene".into() } else { "First scene".into() });
            // Still go as far as possible.
        }
        let target = target.clamp(0, last) as usize;
        self.go(self.scenes.list[target].start);
        self.forward = n > 0;
    }

    fn say(&mut self, msg: String) {
        self.message = Some((msg, Instant::now()));
    }

    fn navigated(&mut self) {
        self.nav_at = Some(Instant::now());
        self.queue_dirty = true;
    }

    fn go(&mut self, idx: usize) {
        if self.files.is_empty() {
            return;
        }
        let idx = idx.min(self.files.len() - 1);
        if idx != self.cur {
            self.forward = idx > self.cur;
            self.cur = idx;
            self.navigated();
        }
    }

    fn step(&mut self, delta: isize) {
        let idx = (self.cur as isize + delta).max(0) as usize;
        self.go(idx);
        // Keep the direction of travel even when bumping into the ends.
        self.forward = delta > 0;
    }

    fn fit_level(&self) -> Level {
        Level::Fit(self.target.0.max(1), self.target.1.max(1))
    }

    fn raw_level(&self) -> Level {
        Level::Raw(self.target.0.max(1), self.target.1.max(1))
    }

    /// The raw rendering the current view needs.
    fn raw_mode_level(&self) -> Level {
        if self.zoom { Level::RawFull } else { self.raw_level() }
    }

    /// Copy the current image (full-size camera JPEG, upright) to the
    /// clipboard. Runs in the background; the status bar reports back.
    fn yank(&mut self, ctx: &egui::Context) {
        let Some(e) = self.files.get(self.cur) else { return };
        let path = e.path.clone();
        let tx = self.notes.0.clone();
        let ctx = ctx.clone();
        self.say(format!("Copying {}…", file_name(&path)));
        std::thread::spawn(move || {
            let msg = match strawberry::clipboard::copy_image(&path) {
                Ok(c) => format!(
                    "Copied {}: PNG {}x{} ({:.1} MB) + JPEG {}x{} ({:.1} MB)",
                    file_name(&path),
                    c.png_width,
                    c.png_height,
                    c.png_bytes as f64 / 1e6,
                    c.width,
                    c.height,
                    c.jpeg_bytes as f64 / 1e6
                ),
                Err(e) => format!("Copy failed: {e:#}"),
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    fn toggle_raw(&mut self) {
        self.raw_mode = !self.raw_mode;
        self.queue_dirty = true;
        // Measure how long the switch takes (status bar latency).
        self.nav_at = Some(Instant::now());
    }

    /// Keys we want loaded, most important first.
    fn wanted(&self) -> Vec<(usize, Level)> {
        let n = self.files.len();
        if n == 0 || self.target.0 == 0 {
            return Vec::new();
        }
        let fit = self.fit_level();
        let quick = Level::Quick(self.target.0, self.target.1);
        let at = |off: isize| -> Option<usize> {
            let d = if self.forward { off } else { -off };
            let i = self.cur as isize + d;
            (0..n as isize).contains(&i).then_some(i as usize)
        };
        let mut w = Vec::new();
        if self.raw_mode {
            w.push((self.cur, self.raw_mode_level()));
        }
        if self.zoom {
            w.push((self.cur, Level::Full));
        }
        let has_fit = |i: usize| self.cache.contains_key(&(self.files[i].id, fit));
        if !has_fit(self.cur) {
            w.push((self.cur, quick));
        }
        w.push((self.cur, fit));
        // Raw renders on both sides (nearest first, direction of travel wins
        // ties), but only once the one on screen is done: a raw is a whole
        // 45 MB file, and on a network share the current image must not share
        // the link with its neighbours. Full-res raws are huge: direct
        // neighbours only.
        let cur_raw_done =
            self.cache.contains_key(&(self.files[self.cur].id, self.raw_mode_level()));
        if self.raw_mode && cur_raw_done {
            let reach = if self.zoom { 1 } else { RAW_AROUND as isize };
            for d in 1..=reach {
                w.extend(at(d).map(|i| (i, self.raw_mode_level())));
                w.extend(at(-d).map(|i| (i, self.raw_mode_level())));
            }
        }
        if self.zoom && !self.raw_mode {
            w.extend(at(1).map(|i| (i, Level::Full)));
        }
        // In RAW mode JPEGs are only placeholders: keep their prefetch close,
        // so they don't eat into the raw reads.
        let (around, ahead) = if self.raw_mode { (RAW_AROUND, RAW_AROUND) } else { (AROUND, AHEAD) };
        // Cheap placeholders for the next few, in case flicking outruns the
        // sharp prefetch (slow network shares): never show an empty screen.
        for d in 1..=QUICK_AHEAD as isize {
            w.extend(at(d).filter(|&i| !has_fit(i)).map(|i| (i, quick)));
            w.extend(at(-d).filter(|&i| !has_fit(i)).map(|i| (i, quick)));
        }
        // A buffer on both sides, so going back and forth is always instant,
        // nearest first (direction of travel wins ties)...
        for d in 1..=around as isize {
            w.extend(at(d).map(|i| (i, fit)));
            w.extend(at(-d).map(|i| (i, fit)));
        }
        // ...plus extra lookahead in the direction of travel for flicking.
        for d in around as isize + 1..=ahead as isize {
            w.extend(at(d).map(|i| (i, fit)));
        }
        w
    }

    fn update_queue(&mut self) {
        let wanted = self.wanted();
        // Evict what we no longer need.
        // Keep sharp images on both sides regardless of direction: reversing
        // direction must never throw away what was just looked at.
        let (lo, hi) = (self.cur.saturating_sub(KEEP), self.cur + KEEP);
        let keep_fit: HashSet<u64> = self
            .files
            .get(lo..=hi.min(self.files.len().saturating_sub(1)))
            .unwrap_or_default()
            .iter()
            .map(|e| e.id)
            .collect();
        let wanted_keys: HashSet<Key_> =
            wanted.iter().map(|&(i, l)| (self.files[i].id, l)).collect();
        let cur_id = self.files.get(self.cur).map(|e| e.id);
        let fit = self.fit_level();
        // Raw renders: kept within a smaller window, also both directions.
        let near = |keep: usize| -> HashSet<u64> {
            let (lo, hi) = (self.cur.saturating_sub(keep), self.cur + keep);
            let hi = hi.min(self.files.len().saturating_sub(1));
            self.files.get(lo..=hi).unwrap_or_default().iter().map(|e| e.id).collect()
        };
        let keep_raw = near(RAW_KEEP);
        let keep_raw_full = near(RAW_FULL_KEEP);
        let raw = self.raw_level();
        self.cache.retain(|k, _| {
            wanted_keys.contains(k)
                || Some(k.0) == cur_id
                || (k.1 == fit && keep_fit.contains(&k.0))
                || (k.1 == raw && keep_raw.contains(&k.0))
                || (k.1 == Level::RawFull && keep_raw_full.contains(&k.0))
        });

        let jobs: Vec<Job> = wanted
            .into_iter()
            .filter(|&(i, l)| !self.cache.contains_key(&(self.files[i].id, l)))
            .map(|(i, l)| Job {
                key: (self.files[i].id, l),
                path: self.files[i].path.clone(),
                current: i == self.cur,
            })
            .collect();
        self.loader.set_queue(jobs);
        self.queue_dirty = false;
    }

    fn reject_current(&mut self) {
        let Some(e) = self.files.get(self.cur) else { return };
        match folder::reject(&e.path) {
            Ok(r) => {
                let name = file_name(&e.path);
                let moved = r.moves.len();
                let entry = self.files.remove(self.cur);
                self.cache.retain(|k, _| k.0 != entry.id);
                self.undo.push((r, self.cur, entry));
                self.regroup();
                self.rejected += moved;
                if self.cur >= self.files.len() {
                    self.cur = self.files.len().saturating_sub(1);
                    self.forward = false;
                }
                self.navigated();
                let extra = if moved > 1 { format!(" (+{} sidecars)", moved - 1) } else { String::new() };
                self.say(format!("Rejected {name}{extra}  ·  u to undo"));
            }
            Err(err) => self.say(format!("Reject failed: {err:#}")),
        }
    }

    fn undo(&mut self) {
        let Some((r, idx, entry)) = self.undo.pop() else {
            self.say("Nothing to undo".into());
            return;
        };
        match folder::unreject(&r) {
            Ok(()) => {
                self.rejected = self.rejected.saturating_sub(r.moves.len());
                let name = file_name(&entry.path);
                let idx = idx.min(self.files.len());
                self.files.insert(idx, entry);
                self.regroup();
                self.cur = idx;
                self.navigated();
                self.say(format!("Restored {name}"));
            }
            Err(err) => {
                self.say(format!("Undo failed: {err:#}"));
                self.undo.push((r, idx, entry));
            }
        }
    }

    fn delete_rejected(&mut self) {
        let Some(dir) = self.dir.clone() else { return };
        match folder::delete_rejected(&dir) {
            Ok(n) => {
                self.undo.clear();
                self.rejected = 0;
                self.say(format!("Deleted {n} files from {}/", folder::REJECTED_DIR));
            }
            Err(e) => self.say(format!("Delete failed: {e:#}")),
        }
    }

    /// Show the file browser at the folder being culled (or the working
    /// directory), with the current photo selected.
    fn open_browser(&mut self, ctx: &egui::Context) {
        let current = self.files.get(self.cur).map(|e| e.path.clone());
        let dir = self
            .dir
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/"));
        let can_close = !self.files.is_empty();
        match &mut self.browser {
            Some(b) => {
                b.reveal(&dir, current.as_deref());
                b.set_can_close(can_close);
            }
            None => self.browser = Some(Browser::new(ctx, &dir, current.as_deref(), can_close)),
        }
        self.show_browser = true;
    }

    /// Cull `dir`, starting at `file`. Re-opening the folder that is already
    /// open keeps everything that is loaded.
    fn open_at(&mut self, dir: &Path, file: Option<&Path>) {
        let same = self.dir.as_deref().zip(std::fs::canonicalize(dir).ok()).is_some_and(|(a, b)| {
            std::fs::canonicalize(a).is_ok_and(|a| a == b)
        });
        if !same {
            self.open_folder(dir);
        }
        if let Some(f) = file.and_then(|f| f.file_name())
            && let Some(i) = self.files.iter().position(|e| e.path.file_name() == Some(f))
        {
            self.go(i);
            self.forward = true;
        }
        self.show_browser = false;
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            if let Mode::Scenes = self.mode {
                self.scenes_input(&ev);
                continue;
            }
            if let Mode::ConfirmDelete(_) = self.mode {
                match ev {
                    Event::Text(t) if t == "y" || t == "Y" => {
                        self.mode = Mode::Normal;
                        self.delete_rejected();
                    }
                    // The `y` key also arrives as a Key event (before its Text).
                    Event::Key { key: Key::Y, .. } => {}
                    Event::Text(_) | Event::Key { pressed: true, .. } => {
                        self.mode = Mode::Normal;
                        self.say("Delete cancelled".into());
                    }
                    _ => {}
                }
                continue;
            }
            match ev {
                Event::Text(t) => {
                    for c in t.chars() {
                        self.handle_char(ctx, c);
                    }
                }
                Event::Key { key, pressed: true, modifiers, .. } => {
                    if modifiers.ctrl || modifiers.command {
                        continue;
                    }
                    // Letters and digits are handled via their Text event; only take
                    // the count for keys that use it.
                    let mut n = || self.count.take().unwrap_or(1) as isize;
                    match key {
                        Key::ArrowRight | Key::ArrowDown | Key::Space | Key::PageDown => {
                            let n = n();
                            self.step(n)
                        }
                        Key::ArrowLeft | Key::ArrowUp | Key::Backspace | Key::PageUp => {
                            let n = n();
                            self.step(-n)
                        }
                        Key::Home => self.go(0),
                        Key::End => self.go(usize::MAX),
                        Key::Delete => self.reject_current(),
                        Key::Enter => self.toggle_zoom(None),
                        Key::Escape => {
                            if matches!(self.mode, Mode::Help) {
                                self.mode = Mode::Normal;
                            } else if self.zoom {
                                self.toggle_zoom(None);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    fn handle_char(&mut self, ctx: &egui::Context, c: char) {
        if let Some(d) = c.to_digit(10)
            && (d != 0 || self.count.is_some())
        {
            self.count = Some(self.count.unwrap_or(0).saturating_mul(10).saturating_add(d as usize));
            return;
        }
        let count = self.count.take();
        let n = count.unwrap_or(1) as isize;
        if c != 'g' {
            self.pending_g = false;
        }
        let pan = 0.1;
        match c {
            'l' | 'j' => self.step(n),
            'h' | 'k' => self.step(-n),
            'g' if self.pending_g => {
                self.pending_g = false;
                self.go(count.map_or(0, |c| c - 1));
            }
            'g' => {
                self.pending_g = true;
                self.count = count;
            }
            'G' => self.go(count.map_or(usize::MAX, |c| c - 1)),
            '0' | '^' => self.go(0),
            '$' => self.go(usize::MAX),
            'x' | 'd' => self.reject_current(),
            'u' => self.undo(),
            'D' => match self.dir.as_deref().and_then(folder::rejected_count) {
                Some(n) if n > 0 => self.mode = Mode::ConfirmDelete(n),
                _ => self.say(format!("No {}/ folder to delete", folder::REJECTED_DIR)),
            },
            'z' => self.toggle_zoom(None),
            'r' => self.toggle_raw(),
            'y' => self.yank(ctx),
            'H' => self.zoom_center.x -= pan,
            'L' => self.zoom_center.x += pan,
            'K' => self.zoom_center.y -= pan,
            'J' => self.zoom_center.y += pan,
            ']' => self.scene_jump(n),
            '[' => self.scene_jump(-n),
            's' => self.open_scenes(),
            'o' => self.open_browser(ctx),
            '?' => {
                self.mode = if matches!(self.mode, Mode::Help) { Mode::Normal } else { Mode::Help }
            }
            'q' => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            _ => {}
        }
    }

    fn toggle_zoom(&mut self, at: Option<Vec2>) {
        self.zoom = !self.zoom;
        self.nav_at = Some(Instant::now());
        if let Some(c) = at {
            self.zoom_center = c;
        }
        self.queue_dirty = true;
    }

    /// Why the raw rendering of the current image failed, if it did.
    fn raw_error(&self) -> Option<&str> {
        let id = self.files.get(self.cur)?.id;
        [self.raw_mode_level(), self.raw_level(), Level::RawFull].iter().find_map(|l| {
            match self.cache.get(&(id, *l)) {
                Some(Slot::Failed(e)) => Some(e.as_str()),
                _ => None,
            }
        })
    }

    /// Best available texture for the current image.
    fn current_slot(&self) -> Option<(&Slot, Level)> {
        let id = self.files.get(self.cur)?.id;
        let fit = self.fit_level();
        let raw = self.raw_level();
        let order = match (self.raw_mode, self.zoom) {
            // In raw mode the embedded JPEG is only a stand-in while LibRaw
            // works (the status bar says so).
            (true, true) => vec![Level::RawFull, raw, Level::Full, fit],
            (true, false) => vec![raw, Level::RawFull, fit, Level::Full],
            (false, true) => vec![Level::Full, fit],
            (false, false) => vec![fit],
        };
        for l in order {
            match self.cache.get(&(id, l)) {
                // A raw LibRaw can't read: fall back to the JPEG (the status
                // bar shows the error).
                Some(Slot::Failed(_)) if l.is_raw() => {}
                Some(s) => return Some((s, l)),
                None => {}
            }
        }
        // Anything else for this image: a Fit for another window size, the
        // quick preview, or a full-res texture.
        let mut others: Vec<_> = self
            .cache
            .iter()
            .filter(|(k, s)| k.0 == id && matches!(s, Slot::Ready(_)))
            // Never pass off a raw render as the JPEG.
            .filter(|(k, _)| self.raw_mode || !k.1.is_raw())
            .collect();
        others.sort_by_key(|(k, _)| match k.1 {
            Level::Raw(..) | Level::RawFull => 0,
            Level::Fit(..) => 1,
            Level::Full => 2,
            Level::Quick(..) => 3,
        });
        others.first().map(|(k, s)| (*s, k.1))
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        // End-to-end tests (`STRAWBERRY_KEYS`): one scripted key at a time,
        // in the culling view once the current image is shown sharp. `<` is
        // Escape, `>` Enter, `#` saves a screenshot of the window (`STRAWBERRY_SHOT`).
        let settled = Instant::now() >= self.script_next
            && (self.show_browser || (self.nav_at.is_none() && !self.files.is_empty()));
        if !self.script.is_empty() && settled {
            let c = self.script.pop().unwrap();
            match self.files.get(self.cur) {
                Some(e) if !self.show_browser => println!(
                    "on {} {:?} after {:?} -> key {c:?}  {}",
                    file_name(&e.path),
                    self.current_slot().map(|(_, l)| l),
                    self.last_latency.unwrap_or_default(),
                    self.raw_error().unwrap_or_default(),
                ),
                _ => println!("browser -> key {c:?}"),
            }
            match c {
                '#' => {
                    self.shots += 1;
                    let base = std::env::var("STRAWBERRY_SHOT").unwrap_or_else(|_| "shot".into());
                    let path = format!("{base}-{}.png", self.shots);
                    let cb = egui::ScreenshotCallback::new(move |img| match save_png(&path, &img) {
                        Ok(()) => println!("screenshot -> {path}"),
                        Err(e) => println!("screenshot failed: {e:#}"),
                    });
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(cb));
                }
                '<' | '>' => raw.events.push(Event::Key {
                    key: if c == '<' { Key::Escape } else { Key::Enter },
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                }),
                c => raw.events.push(Event::Text(c.to_string())),
            }
            self.script_next = Instant::now() + Duration::from_millis(250);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.script.is_empty() {
            // Keep frames coming while a test script runs.
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        let frame_start = Instant::now();

        // Window size -> decode target.
        let ppp = ctx.pixels_per_point();
        // The photo gets everything above the status bar.
        let full = ctx.content_rect();
        let area = Rect::from_min_max(full.min, pos2(full.max.x, full.max.y - STATUS_H));
        let target = ((area.width() * ppp).round() as u32, (area.height() * ppp).round() as u32);
        if target != self.target {
            self.target = target;
            self.queue_dirty = true;
        }

        // Dropped folder or file.
        if let Some(p) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty())) {
            if p.is_dir() {
                self.open_at(&p, None);
            } else if let Some(d) = p.parent() {
                self.open_at(d, Some(&p));
            }
        }

        if self.show_browser
            && let Some(b) = &mut self.browser
        {
            let mut action = b.handle_input(&ctx);
            let clicked = b.ui(ui);
            if matches!(action, browser::Action::None) {
                action = clicked;
            }
            match action {
                browser::Action::None => {}
                browser::Action::Open { dir, file } => self.open_at(&dir, file.as_deref()),
                browser::Action::Close => self.show_browser = false,
                browser::Action::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            }
            return;
        }

        self.handle_input(&ctx);

        self.poll_scenes();
        while let Ok(m) = self.notes.1.try_recv() {
            self.say(m);
        }
        while let Ok(done) = self.loader.rx.try_recv() {
            if done.cancelled {
                // Re-request it if it became wanted again in the meantime.
                self.queue_dirty = true;
                continue;
            }
            let slot = match done.result {
                Ok(l) => Slot::Ready(l),
                Err(e) => Slot::Failed(e),
            };
            self.cache.insert(done.key, slot);
            self.queue_dirty = true;
        }

        if let Some(mut f) = self.flick.take() {
            let before = self.cur;
            let action = f.tick(self, frame.info().cpu_usage);
            self.flick = Some(f);
            if let Some(action) = action {
                match action {
                    FlickAction::Go(i) => self.go(i),
                    FlickAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                }
            }
            if before != self.cur {
                let fit = if self.raw_mode { self.raw_mode_level() } else { self.fit_level() };
                let id = self.files[self.cur].id;
                // A raw LibRaw cannot read counts as ready: nothing to wait for.
                let hit = self.cache.contains_key(&(id, fit));
                if !hit && std::env::var_os("STRAWBERRY_DEBUG").is_some() {
                    eprintln!("miss at {} {}", self.cur, file_name(&self.files[self.cur].path));
                }
                let placeholder = self.current_slot().is_some();
                self.flick.as_mut().unwrap().on_nav(hit, placeholder);
            }
            ctx.request_repaint();
        }

        if self.queue_dirty && !self.files.is_empty() {
            self.update_queue();
        }

        // ---- draw ---------------------------------------------------------
        let painter = ui.painter().clone();
        painter.rect_filled(area, 0.0, Color32::from_gray(18));
        let mut sharp_shown = false;
        let mut loading = false;
        let mut shown: Option<Level> = None;

        if self.files.is_empty() {
            let msg = if self.dir.is_some() {
                "No raw files in this folder.\n\nPress o to open another folder."
            } else {
                "stRAWberry\n\nPress o to open a folder (or drop one here)  ·  ? for help"
            };
            painter.text(area.center(), Align2::CENTER_CENTER, msg, FontId::proportional(20.0), Color32::GRAY);
        } else {
            let current = self.current_slot().map(|(s, level)| (s.clone(), level));
            match current {
                Some((Slot::Ready(l), level)) => {
                    let (rect, img_rect) = self.layout(area, &l, ppp);
                    paint_image(&painter, &l.tex, img_rect, l.orientation, rect);
                    shown = Some(level);
                    if self.raw_mode {
                        let failed = self.raw_error().is_some();
                        sharp_shown = level == self.raw_mode_level()
                            || (!self.zoom && level == Level::RawFull)
                            || failed;
                        loading = !sharp_shown;
                    } else {
                        sharp_shown = level == Level::Full || (!self.zoom && level == self.fit_level());
                        loading = !sharp_shown;
                    }

                    // Mouse: drag pans when zoomed, click toggles zoom there.
                    let resp = ui.interact(area, ui.scope_id().with("img"), egui::Sense::click_and_drag());
                    if self.zoom && resp.dragged() {
                        let d = resp.drag_delta();
                        self.zoom_center -= vec2(d.x / img_rect.width(), d.y / img_rect.height());
                    }
                    if resp.clicked()
                        && let Some(p) = resp.interact_pointer_pos()
                    {
                        let c = (p - img_rect.min) / img_rect.size();
                        self.toggle_zoom((!self.zoom).then_some(c));
                    }
                }
                Some((Slot::Failed(e), _)) => {
                    let msg = format!("Cannot show {}\n\n{e}", file_name(&self.files[self.cur].path));
                    painter.text(area.center(), Align2::CENTER_CENTER, msg, FontId::proportional(16.0), Color32::LIGHT_RED);
                    sharp_shown = true;
                }
                None => loading = true,
            }
        }

        if sharp_shown && let Some(t) = self.nav_at.take() {
            self.last_latency = Some(t.elapsed());
            if let Some(f) = &mut self.flick {
                f.on_shown(t.elapsed());
            }
        }
        let has_placeholder = self.current_slot().is_some();
        if !sharp_shown && let Some(f) = &mut self.flick {
            f.on_not_sharp(has_placeholder);
        }

        self.status_bar(ui, full, loading, shown);
        if matches!(self.mode, Mode::Scenes) {
            self.draw_scenes(ui, area);
        } else {
            self.draw_scene_strip(ui, area);
        }
        self.draw_overlays(&painter, area);

        if let Some(f) = &mut self.flick {
            f.frame_cpu(frame_start.elapsed());
        }
        if let Some((_, at)) = &self.message {
            let left = Duration::from_secs(4).saturating_sub(at.elapsed());
            if left.is_zero() {
                self.message = None;
            } else {
                ctx.request_repaint_after(left);
            }
        }
    }
}

impl App {
    /// (visible area, rect the whole image is drawn in)
    fn layout(&mut self, area: Rect, l: &Loaded, ppp: f32) -> (Rect, Rect) {
        let swap = swaps_axes(l.orientation);
        let (tw, th) = if swap { (l.size[1], l.size[0]) } else { (l.size[0], l.size[1]) };
        let (fw, fh) = if swap { (l.full[1], l.full[0]) } else { (l.full[0], l.full[1]) };
        if self.zoom {
            // 100%: one embedded-JPEG pixel per physical screen pixel.
            let size = vec2(fw as f32, fh as f32) / ppp;
            let half = area.size() / 2.0 / size;
            let clamp = |c: f32, h: f32| if h >= 0.5 { 0.5 } else { c.clamp(h, 1.0 - h) };
            self.zoom_center = vec2(clamp(self.zoom_center.x, half.x), clamp(self.zoom_center.y, half.y));
            let min = area.center() - self.zoom_center * size;
            let min = pos2((min.x * ppp).round() / ppp, (min.y * ppp).round() / ppp);
            (area, Rect::from_min_size(min, size))
        } else {
            let s = (area.width() / tw as f32).min(area.height() / th as f32);
            let size = vec2(tw as f32 * s, th as f32 * s);
            let px = |v: f32| (v * ppp).round() / ppp;
            let min = area.center() - size / 2.0;
            let r = Rect::from_min_max(pos2(px(min.x), px(min.y)), pos2(px(min.x + size.x), px(min.y + size.y)));
            (area, r)
        }
    }

    /// Bottom bar: position and file on the left; JPEG | RAW switch, latency,
    /// reject count and help hint on the right.
    fn status_bar(&mut self, ui: &mut egui::Ui, area: Rect, loading: bool, shown: Option<Level>) {
        let bar = Rect::from_min_max(pos2(area.left(), area.bottom() - STATUS_H), area.max);
        let painter = ui.painter().clone();
        painter.rect_filled(bar, 0.0, Color32::from_black_alpha(190));
        let font = FontId::monospace(13.0);

        let mut left = String::new();
        if let Some(e) = self.files.get(self.cur) {
            left = format!("{}/{}  {}", self.cur + 1, self.files.len(), file_name(&e.path));
            if let Some((s, r)) = self.current_scene() {
                left.push_str(&format!(
                    "  scene {}/{} ({}/{})",
                    s + 1,
                    self.scenes.list.len(),
                    self.cur - r.start + 1,
                    r.len()
                ));
            } else if self.scenes.pending > 0 {
                left.push_str("  scenes…");
            }
            if self.raw_mode && !shown.is_some_and(Level::is_raw) && shown.is_some() {
                match self.raw_error() {
                    Some(e) => left.push_str(&format!("  [RAW unavailable ({e}), showing JPEG]")),
                    None => left.push_str("  [RAW decoding, showing JPEG]"),
                }
            }
            if self.zoom {
                left.push_str("  [100%]");
            }
            if loading {
                left.push_str("  …");
            }
        }
        if let Some(c) = self.count {
            left.push_str(&format!("  {c}"));
        }
        if self.pending_g {
            left.push_str("  g");
        }
        painter.text(pos2(bar.left() + 8.0, bar.center().y), Align2::LEFT_CENTER, left, font.clone(), Color32::from_gray(220));

        let mut right = String::new();
        if let Some(l) = self.last_latency {
            right.push_str(&format!("{:.0} ms   ", l.as_secs_f64() * 1000.0));
        }
        right.push_str(&format!("rejected: {}   ? help", self.rejected));
        let right = painter.layout_no_wrap(right, font.clone(), Color32::from_gray(150));
        let right_x = bar.right() - 8.0 - right.size().x;
        painter.galley(pos2(right_x, bar.center().y - right.size().y / 2.0), right, Color32::from_gray(150));

        if !self.files.is_empty() {
            // JPEG | RAW switch, left of the stats.
            let size = vec2(44.0, STATUS_H - 4.0);
            let raw_rect = Rect::from_min_size(pos2(right_x - 16.0 - size.x, bar.top() + 2.0), size);
            let jpeg_rect = raw_rect.translate(vec2(-size.x - 1.0, 0.0));
            // RAW is marked pending while LibRaw is still working.
            let pending = self.raw_mode && !shown.is_some_and(Level::is_raw) && self.raw_error().is_none();
            let label = |s: &str| egui::RichText::new(s).monospace().size(12.0);
            let jpeg = ui.put(jpeg_rect, egui::Button::new(label("JPEG")).selected(!self.raw_mode));
            let raw = ui.put(raw_rect, egui::Button::new(label(if pending { "RAW…" } else { "RAW" })).selected(self.raw_mode));
            let jpeg = jpeg.on_hover_text("Embedded camera JPEG (fast)  ·  r");
            let raw = raw.on_hover_text("Actual raw data, rendered with LibRaw  ·  r");
            if (jpeg.clicked() && self.raw_mode) || (raw.clicked() && !self.raw_mode) {
                self.toggle_raw();
            }
        }

        if let Some((m, _)) = &self.message {
            painter.text(bar.center(), Align2::CENTER_CENTER, m, font, Color32::from_rgb(255, 200, 120));
        }
    }

    // ------------------------------------------------------------------
    // Scene overview and strip

    fn open_scenes(&mut self) {
        if self.files.is_empty() {
            return;
        }
        if self.scenes.list.is_empty() {
            let msg = if self.scenes.pending > 0 {
                format!("Still reading capture times ({} left)…", self.scenes.pending)
            } else {
                "No scenes".into()
            };
            self.say(msg);
            return;
        }
        self.scenes.sel = scene::scene_of(&self.scenes.list, self.cur);
        self.mode = Mode::Scenes;
    }

    fn enter_scene(&mut self) {
        if let Some(r) = self.scenes.list.get(self.scenes.sel).cloned() {
            self.go(r.start);
            self.forward = true;
        }
        self.mode = Mode::Normal;
    }

    /// Change the scene gap, keeping the selected scene's first photo selected.
    fn change_gap(&mut self, gap: Option<f64>) {
        let anchor = self.scenes.list.get(self.scenes.sel).map_or(self.cur, |r| r.start);
        self.scenes.gap_override = gap;
        self.regroup();
        self.scenes.sel = scene::scene_of(&self.scenes.list, anchor);
        let n = self.scenes.list.len();
        let tag = if gap.is_none() { " (auto)" } else { "" };
        self.say(format!("Scene pause: {}{tag}  ·  {n} scenes", scene::duration(self.scenes.gap())));
    }

    fn scenes_input(&mut self, ev: &Event) {
        let n = self.scenes.list.len() as isize;
        let cols = self.scenes.cols.max(1) as isize;
        let mv = |app: &mut App, d: isize| {
            app.scenes.sel = (app.scenes.sel as isize + d).clamp(0, (n - 1).max(0)) as usize;
        };
        match ev {
            Event::Text(t) => {
                for c in t.chars() {
                    match c {
                        'h' => mv(self, -1),
                        'l' => mv(self, 1),
                        'k' => mv(self, -cols),
                        'j' => mv(self, cols),
                        'g' => self.scenes.sel = 0,
                        'G' => self.scenes.sel = (n - 1).max(0) as usize,
                        '+' | '=' => {
                            let g = (self.scenes.gap() * 2.0).min(scene::MAX_GAP);
                            self.change_gap(Some(g));
                        }
                        '-' => {
                            let g = (self.scenes.gap() / 2.0).max(2.0);
                            self.change_gap(Some(g));
                        }
                        'a' => self.change_gap(None),
                        's' => self.mode = Mode::Normal,
                        'q' => self.ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                        _ => {}
                    }
                }
            }
            Event::Key { key, pressed: true, modifiers, .. } if !modifiers.ctrl && !modifiers.command => {
                match key {
                    Key::ArrowLeft => mv(self, -1),
                    Key::ArrowRight => mv(self, 1),
                    Key::ArrowUp => mv(self, -cols),
                    Key::ArrowDown => mv(self, cols),
                    Key::Home => self.scenes.sel = 0,
                    Key::End => self.scenes.sel = (n - 1).max(0) as usize,
                    Key::Enter => self.enter_scene(),
                    Key::Escape => self.mode = Mode::Normal,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// A thin bar along the top of the photo: one segment per scene, as wide
    /// as the scene is long, with the current scene and photo marked. Click to jump.
    fn draw_scene_strip(&mut self, ui: &mut egui::Ui, area: Rect) {
        let n = self.files.len();
        if self.scenes.list.len() < 2 || n == 0 {
            return;
        }
        let painter = ui.painter().clone();
        let strip = Rect::from_min_size(area.min, vec2(area.width(), 6.0));
        painter.rect_filled(strip, 0.0, Color32::from_black_alpha(150));
        let (cur_scene, _) = self.current_scene().unwrap();
        let x = |i: usize| strip.left() + strip.width() * i as f32 / n as f32;
        for (i, r) in self.scenes.list.iter().enumerate() {
            let seg = Rect::from_min_max(pos2(x(r.start) + 0.5, strip.top()), pos2((x(r.end) - 0.5).max(x(r.start) + 1.0), strip.bottom()));
            let color = if i == cur_scene {
                Color32::from_rgb(224, 175, 104)
            } else if i % 2 == 0 {
                Color32::from_gray(95)
            } else {
                Color32::from_gray(65)
            };
            painter.rect_filled(seg, 0.0, color);
        }
        let tick = x(self.cur) + strip.width() / n as f32 / 2.0;
        painter.rect_filled(
            Rect::from_min_max(pos2(tick - 1.0, strip.top()), pos2(tick + 1.0, strip.bottom() + 3.0)),
            0.0,
            Color32::WHITE,
        );
        let hit = Rect::from_min_size(strip.min, vec2(strip.width(), 12.0));
        let resp = ui.interact(hit, ui.scope_id().with("scene-strip"), egui::Sense::click());
        if resp.clicked()
            && let Some(p) = resp.interact_pointer_pos()
        {
            let i = ((p.x - strip.left()) / strip.width() * n as f32) as usize;
            self.go(i.min(n - 1));
        }
        resp.on_hover_text("Scenes: click to jump  ·  [ ] previous / next scene  ·  s overview");
    }

    /// Overview of all scenes: a card per scene with its first photo.
    fn draw_scenes(&mut self, ui: &mut egui::Ui, area: Rect) {
        const BG: Color32 = Color32::from_rgb(24, 25, 30);
        const DIM: Color32 = Color32::from_rgb(120, 124, 134);
        const FG: Color32 = Color32::from_rgb(205, 208, 214);
        const SEL: Color32 = Color32::from_rgb(122, 162, 247);
        const CUR: Color32 = Color32::from_rgb(224, 175, 104);

        self.thumbs.poll();
        let painter = ui.painter().with_clip_rect(area);
        painter.rect_filled(area, 0.0, BG);
        let n = self.scenes.list.len();
        let auto = if self.scenes.gap_override.is_none() { " (auto)" } else { "" };
        let head = format!(
            "{n} scenes · {} photos · new scene after a pause of {}{auto}      + - pause   a auto   Enter open   Esc close",
            self.files.len(),
            scene::duration(self.scenes.gap()),
        );
        painter.text(pos2(area.left() + 12.0, area.top() + 15.0), Align2::LEFT_CENTER, head, FontId::monospace(13.0), DIM);

        let grid = Rect::from_min_max(pos2(area.left(), area.top() + 30.0), area.max).shrink2(vec2(10.0, 6.0));
        let cols = ((grid.width() / 230.0).floor() as usize).max(1);
        let cell_w = grid.width() / cols as f32;
        let label_h = 36.0;
        let cell_h = cell_w * 2.0 / 3.0 + label_h;
        let rows = ((grid.height() / cell_h).floor() as usize).max(1);
        self.scenes.cols = cols;
        self.scenes.rows = rows;

        // The wheel moves the selection by a row.
        let wheel = ui.input(|i| i.smooth_scroll_delta.y);
        if wheel.abs() > 0.5 {
            let d = if wheel > 0.0 { -(cols as isize) } else { cols as isize };
            self.scenes.sel = (self.scenes.sel as isize + d).clamp(0, n as isize - 1) as usize;
        }
        self.scenes.sel = self.scenes.sel.min(n.saturating_sub(1));
        let sel_row = self.scenes.sel / cols;
        let total_rows = n.div_ceil(cols);
        let top = &mut self.scenes.top_row;
        if sel_row < *top {
            *top = sel_row;
        } else if sel_row >= *top + rows {
            *top = sel_row + 1 - rows;
        }
        *top = (*top).min(total_rows.saturating_sub(rows));
        let top = *top;

        let cur_scene = scene::scene_of(&self.scenes.list, self.cur);
        let first = top * cols;
        let last = ((top + rows) * cols).min(n);
        let mut wanted: Vec<TKey> = Vec::new();
        // The selected scene's thumbnail first, then reading order, then the next row.
        let key_of = |app: &App, i: usize| (app.files[app.scenes.list[i].start].path.clone(), GRID_PX);
        wanted.push(key_of(self, self.scenes.sel));
        for i in first..(last + cols).min(n) {
            wanted.push(key_of(self, i));
        }
        for i in first..last {
            let r = self.scenes.list[i].clone();
            let (row, col) = ((i - first) / cols, (i - first) % cols);
            let cell = Rect::from_min_size(grid.min + vec2(col as f32 * cell_w, row as f32 * cell_h), vec2(cell_w, cell_h)).shrink(5.0);
            let img = Rect::from_min_max(cell.min, pos2(cell.right(), cell.bottom() - label_h));
            // A stack of cards for scenes with several photos.
            let stack = if r.len() > 1 { 4.0 } else { 0.0 };
            let face = Rect::from_min_max(img.min, img.max - vec2(stack, stack));
            if r.len() > 2 {
                painter.rect_filled(face.translate(vec2(stack, stack)), 2.0, Color32::from_rgb(44, 46, 56));
            }
            if r.len() > 1 {
                painter.rect_filled(face.translate(vec2(stack / 2.0, stack / 2.0)), 2.0, Color32::from_rgb(54, 57, 68));
            }
            painter.rect_filled(face, 2.0, Color32::from_rgb(34, 36, 44));
            if let Some(Ok(t)) = self.thumbs.get(&key_of(self, i)) {
                let (tw, th) = if swaps_axes(t.orientation) { (t.size[1], t.size[0]) } else { (t.size[0], t.size[1]) };
                let s = (face.width() / tw as f32).min(face.height() / th as f32);
                let rect = Rect::from_center_size(face.center(), vec2(tw as f32 * s, th as f32 * s));
                paint_image(&painter, &t.tex, rect, t.orientation, face);
            }
            if i == self.scenes.sel {
                painter.rect_stroke(face.expand(2.0), 3.0, egui::Stroke::new(2.0, SEL), egui::StrokeKind::Outside);
            } else if i == cur_scene {
                painter.rect_stroke(face.expand(2.0), 3.0, egui::Stroke::new(1.5, CUR), egui::StrokeKind::Outside);
            }
            let count = if r.len() == 1 { "1 photo".to_string() } else { format!("{} photos", r.len()) };
            painter.text(pos2(cell.left() + 2.0, img.bottom() + 12.0), Align2::LEFT_CENTER, format!("{:>2}  {count}", i + 1), FontId::monospace(12.0), if i == self.scenes.sel { FG } else { Color32::from_gray(170) });
            if let (Some(a), Some(b)) = (self.scenes.times[r.start], self.scenes.times[r.end - 1]) {
                let span = if r.len() > 1 { format!("{}–{} · {}", scene::clock(a), scene::clock(b), scene::duration(b - a)) } else { scene::clock(a) };
                painter.text(pos2(cell.left() + 2.0, img.bottom() + 27.0), Align2::LEFT_CENTER, span, FontId::monospace(11.0), DIM);
            }
        }
        if n > last || top > 0 {
            let msg = format!("{}–{} of {n}", first + 1, last);
            painter.text(pos2(area.right() - 12.0, area.top() + 15.0), Align2::RIGHT_CENTER, msg, FontId::monospace(12.0), DIM);
        }
        self.thumbs.request(wanted);

        // Click a card: open that scene.
        let resp = ui.interact(grid, ui.scope_id().with("scene-overview"), egui::Sense::click_and_drag());
        if resp.clicked()
            && let Some(p) = resp.interact_pointer_pos()
        {
            let (c, r) = (((p.x - grid.left()) / cell_w) as usize, ((p.y - grid.top()) / cell_h) as usize);
            let i = first + r * cols + c;
            if c < cols && i < last {
                self.scenes.sel = i;
                self.enter_scene();
            }
        }
    }

    fn draw_overlays(&self, painter: &egui::Painter, area: Rect) {
        let text = match self.mode {
            Mode::Normal | Mode::Scenes => return,
            Mode::Help => HELP.to_string(),
            Mode::ConfirmDelete(n) => format!(
                "Permanently delete {n} files in {}/ ?\n\n[y] delete      any other key: cancel",
                folder::REJECTED_DIR
            ),
        };
        let font = FontId::monospace(15.0);
        let galley = painter.layout_no_wrap(text, font, Color32::WHITE);
        let r = Rect::from_center_size(area.center(), galley.size() + vec2(48.0, 40.0));
        painter.rect_filled(r, 8.0, Color32::from_black_alpha(225));
        painter.galley(r.min + vec2(24.0, 20.0), galley, Color32::WHITE);
    }
}

const HELP: &str = "\
stRAWberry: keys

  l j → ↓ space    next image         (count prefix: 5l)
  h k ← ↑          previous image
  gg  G  5G        first / last / image #5
  ] [              next / previous scene (5] jumps 5; [ first returns to scene start)
  s                overview of all scenes (hjkl move, Enter open, + - pause, a auto)
  x d Del          reject: move to rejected/ (with sidecars)
  u                undo last reject
  D                delete rejected/ folder (asks first)
  r  JPEG|RAW btn  show the actual raw (LibRaw) instead of the embedded JPEG
  y                copy the full-size JPEG to the clipboard
  z Enter click    toggle 100% zoom (stays on while flicking)
  H J K L  drag    pan while zoomed
  o                file browser (yazi-style)
  ?                this help
  q                quit";

/// Draw `tex` (stored orientation) into `rect` (display orientation).
pub(crate) fn paint_image(painter: &egui::Painter, tex: &TextureHandle, rect: Rect, orientation: u8, clip: Rect) {
    // UVs of the display corners TL, TR, BR, BL for each EXIF orientation.
    let uv: [(f32, f32); 4] = match orientation {
        2 => [(1., 0.), (0., 0.), (0., 1.), (1., 1.)],
        3 => [(1., 1.), (0., 1.), (0., 0.), (1., 0.)],
        4 => [(0., 1.), (1., 1.), (1., 0.), (0., 0.)],
        5 => [(0., 0.), (0., 1.), (1., 1.), (1., 0.)],
        6 => [(0., 1.), (0., 0.), (1., 0.), (1., 1.)],
        7 => [(1., 1.), (1., 0.), (0., 0.), (0., 1.)],
        8 => [(1., 0.), (1., 1.), (0., 1.), (0., 0.)],
        _ => [(0., 0.), (1., 0.), (1., 1.), (0., 1.)],
    };
    let pos: [Pos2; 4] = [rect.left_top(), rect.right_top(), rect.right_bottom(), rect.left_bottom()];
    let mut mesh = Mesh::with_texture(tex.id());
    for (p, (u, v)) in pos.iter().zip(uv) {
        mesh.vertices.push(egui::epaint::Vertex { pos: *p, uv: pos2(u, v), color: Color32::WHITE });
    }
    mesh.indices.extend([0, 1, 2, 0, 2, 3]);
    painter.with_clip_rect(clip).add(Shape::mesh(mesh));
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// --flick-bench: automated end-to-end measurement in the real UI.

enum FlickAction {
    Go(usize),
    Quit,
}

enum FlickPhase {
    /// Wait until the first image is sharp and the prefetcher settled.
    Warmup(Instant),
    /// Step forward every `interval`, like holding down `l`.
    Flick { last: Instant },
    /// Step backwards to measure revisiting.
    Back { last: Instant },
    /// Random far jumps; wait for each to become sharp.
    Jump { n: usize, waiting_since: Instant, saw_quick: Option<Duration> },
    Done,
}

struct FlickBench {
    interval: Duration,
    phase: FlickPhase,
    // per navigation in flick phases
    hits: usize,
    misses: usize,
    placeholder_at_miss: usize,
    latencies: Vec<f64>,
    back_hits: usize,
    back_n: usize,
    jump_sharp: Vec<f64>,
    jump_quick: Vec<f64>,
    frame_cpu: Vec<f64>,
    paint_cpu: Vec<f64>,
    rng: u64,
}

impl FlickBench {
    fn new(interval: Duration) -> Self {
        FlickBench {
            interval,
            phase: FlickPhase::Warmup(Instant::now()),
            hits: 0,
            misses: 0,
            placeholder_at_miss: 0,
            latencies: Vec::new(),
            back_hits: 0,
            back_n: 0,
            jump_sharp: Vec::new(),
            jump_quick: Vec::new(),
            frame_cpu: Vec::new(),
            paint_cpu: Vec::new(),
            rng: 0x9E3779B97F4A7C15,
        }
    }

    fn tick(&mut self, app: &App, cpu_usage: Option<f32>) -> Option<FlickAction> {
        if let Some(c) = cpu_usage {
            self.paint_cpu.push(c as f64 * 1000.0);
        }
        let n = app.files.len();
        if n == 0 {
            return None;
        }
        match &mut self.phase {
            FlickPhase::Warmup(t) => {
                if app.nav_at.is_none() && t.elapsed() > Duration::from_millis(1500) {
                    self.phase = FlickPhase::Flick { last: Instant::now() };
                    self.paint_cpu.clear();
                }
                None
            }
            FlickPhase::Flick { last } => {
                if last.elapsed() < self.interval {
                    return None;
                }
                *last = Instant::now();
                if app.cur + 1 >= n {
                    self.phase = FlickPhase::Back { last: Instant::now() };
                    return None;
                }
                Some(FlickAction::Go(app.cur + 1))
            }
            FlickPhase::Back { last } => {
                if last.elapsed() < self.interval {
                    return None;
                }
                *last = Instant::now();
                // Back and forth with frequent reversals, like comparing frames
                // of a burst: back 6, forward 3, back 2, forward 5, back 8, forward 4, back 2
                const PINGPONG: [i8; 30] = [
                    -1, -1, -1, -1, -1, -1, 1, 1, 1, -1, -1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1,
                    -1, -1, 1, 1, 1, 1, -1, -1,
                ];
                let Some(&d) = PINGPONG.get(self.back_n) else {
                    self.phase =
                        FlickPhase::Jump { n: 0, waiting_since: Instant::now(), saw_quick: None };
                    return None;
                };
                self.back_n += 1;
                let target = (app.cur as isize + d as isize).clamp(0, n as isize - 1) as usize;
                Some(FlickAction::Go(target))
            }
            FlickPhase::Done => None,
            FlickPhase::Jump { n: k, waiting_since, .. } => {
                if app.nav_at.is_some() && waiting_since.elapsed() < Duration::from_secs(5) {
                    return None;
                }
                if *k >= 15 {
                    self.phase = FlickPhase::Done;
                    self.report(n);
                    return Some(FlickAction::Quit);
                }
                *k += 1;
                // Far jump to an image that is not cached.
                let mut target;
                loop {
                    self.rng ^= self.rng << 13;
                    self.rng ^= self.rng >> 7;
                    self.rng ^= self.rng << 17;
                    target = (self.rng % n as u64) as usize;
                    if target.abs_diff(app.cur) > KEEP + 2 || n < 3 * KEEP {
                        break;
                    }
                }
                *waiting_since = Instant::now();
                if let FlickPhase::Jump { saw_quick, .. } = &mut self.phase {
                    *saw_quick = None;
                }
                Some(FlickAction::Go(target))
            }
        }
    }

    fn on_nav(&mut self, hit: bool, placeholder: bool) {
        match self.phase {
            FlickPhase::Flick { .. } => {
                if hit {
                    self.hits += 1;
                } else {
                    self.misses += 1;
                    if placeholder {
                        self.placeholder_at_miss += 1;
                    }
                }
            }
            FlickPhase::Back { .. } if hit => self.back_hits += 1,
            _ => {}
        }
    }

    fn on_not_sharp(&mut self, has_placeholder: bool) {
        if let FlickPhase::Jump { waiting_since, saw_quick, .. } = &mut self.phase
            && has_placeholder
            && saw_quick.is_none()
        {
            let d = waiting_since.elapsed();
            *saw_quick = Some(d);
            self.jump_quick.push(d.as_secs_f64() * 1000.0);
        }
    }

    fn on_shown(&mut self, d: Duration) {
        let ms = d.as_secs_f64() * 1000.0;
        match &mut self.phase {
            FlickPhase::Flick { .. } => self.latencies.push(ms),
            FlickPhase::Jump { n, saw_quick, .. } if *n > 0 => {
                self.jump_sharp.push(ms);
                if saw_quick.is_none() {
                    // Sharp arrived before any placeholder was needed.
                    self.jump_quick.push(ms);
                }
            }
            _ => {}
        }
    }

    fn frame_cpu(&mut self, d: Duration) {
        if !matches!(self.phase, FlickPhase::Warmup(_)) {
            self.frame_cpu.push(d.as_secs_f64() * 1000.0);
        }
    }

    fn report(&self, n: usize) {
        fn stats(v: &[f64]) -> String {
            if v.is_empty() {
                return "n/a".into();
            }
            let mut s = v.to_vec();
            s.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let p = |q: f64| s[((s.len() - 1) as f64 * q).round() as usize];
            format!(
                "mean {:6.1} ms  p50 {:6.1}  p95 {:6.1}  max {:6.1}  (n={})",
                s.iter().sum::<f64>() / s.len() as f64,
                p(0.5),
                p(0.95),
                s[s.len() - 1],
                s.len()
            )
        }
        let total = self.hits + self.misses;
        println!("flick bench: {n} images, one step every {} ms", self.interval.as_millis());
        println!(
            "  forward flick: {}/{} steps had the sharp image ready ({:.0}% hits); on {} of the misses a quick preview was already shown",
            self.hits,
            total,
            100.0 * self.hits as f64 / total.max(1) as f64,
            self.placeholder_at_miss
        );
        println!("  step -> sharp image drawn:   {}", stats(&self.latencies));
        println!(
            "  back and forth ({} steps, 6 reversals): {}/{} had the sharp image ready",
            self.back_n, self.back_hits, self.back_n
        );
        println!("  random jump -> first pixels: {}", stats(&self.jump_quick));
        println!("  random jump -> sharp:        {}", stats(&self.jump_sharp));
        println!("  UI frame (logic + draw):      {}", stats(&self.frame_cpu));
        println!("  full frame incl. GPU upload:  {}", stats(&self.paint_cpu));
    }
}

/// Save a window screenshot (end-to-end tests).
fn save_png(path: &str, img: &ColorImage) -> anyhow::Result<()> {
    let f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(f, img.width() as u32, img.height() as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let bytes: &[u8] = bytemuck::cast_slice(img.pixels());
    enc.write_header()?.write_image_data(bytes)?;
    Ok(())
}
