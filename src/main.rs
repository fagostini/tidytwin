mod cli;
mod junk;
mod media;
mod merge;
mod scan;
mod sync;
mod tree;
mod undo;

use eframe::egui::{self, Color32, RichText};
use merge::{Chunk, Merge, Pick};
use scan::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, atomic::Ordering, mpsc};
use std::time::Instant;
use undo::{Journal, new_batch};

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Only folders given (file manager "Open with"): GUI with those folders, else headless CLI.
    let open_dirs = !args.is_empty() && args.iter().all(|a| std::path::Path::new(a).is_dir());
    if !args.is_empty() && !open_dirs {
        std::process::exit(cli::run(&args));
    }
    eframe::run_native(
        "TidyTwin",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 820.0]).with_icon(app_icon()).with_app_id("tidytwin"),
            ..Default::default()
        },
        Box::new(|cc| {
            setup_style(&cc.egui_ctx);
            let mut app = App::default();
            if let Some(saved) = cc.storage.and_then(|st| eframe::get_value::<Saved>(st, eframe::APP_KEY)) {
                app.load_saved(saved);
            }
            if open_dirs {
                app.s.mode = Mode::Dirs;
                app.s.exclude = merge_excludes(app.s.mode, Mode::Dirs, &app.s.exclude);
                app.s.roots = args.iter().map(|a| std::fs::canonicalize(a).unwrap_or_else(|_| a.into())).collect();
            }
            app.refresh_schedule();
            // A scheduled scan ran in the background: show its newest report right away.
            if app.sched.0.is_some()
                && let Some(p) = app.sched.1.clone()
            {
                app.load_report(&p);
            }
            let days = app.journal.settings.retention_days;
            match app.journal.purge(days) {
                Ok(0) => {}
                Ok(n) => app.log.push(format!("purged {n} quarantined files older than {days} days")),
                Err(e) => app.error(format!("purge: {e}")),
            }
            Ok(Box::new(app))
        }),
    )
}

/// Larger, consistent text and roomier spacing for both light and dark themes.
fn setup_style(ctx: &egui::Context) {
    use egui::{FontFamily::*, FontId, TextStyle};
    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (TextStyle::Heading, FontId::new(22.0, Proportional)),
            (TextStyle::Body, FontId::new(16.0, Proportional)),
            (TextStyle::Button, FontId::new(16.0, Proportional)),
            (TextStyle::Monospace, FontId::new(15.0, Monospace)),
            (TextStyle::Small, FontId::new(13.5, Proportional)),
        ]
        .into();
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(8.0, 4.0);
        s.spacing.interact_size.y = 26.0;
        s.spacing.icon_width = 18.0; // checkbox / radio box, scaled with the text
        s.spacing.icon_width_inner = 10.0;
        // One corner radius everywhere; windows/menus a bit rounder.
        let v = &mut s.visuals;
        for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
            w.corner_radius = RADIUS.into();
        }
        v.window_corner_radius = 10.into();
        v.menu_corner_radius = 8.into();
        v.selection.bg_fill = accent(v.dark_mode);
        v.selection.stroke.color = Color32::WHITE;
        v.hyperlink_color = if v.dark_mode { Color32::from_rgb(0x5f, 0xd4, 0xa8) } else { Color32::from_rgb(0x0b, 0x6e, 0x50) };
    });
}

const RADIUS: u8 = 6;

/// Brand accent (teal): selection, primary button, progress, highlights.
fn accent(dark: bool) -> Color32 {
    if dark { Color32::from_rgb(0x14, 0x87, 0x6a) } else { Color32::from_rgb(0x10, 0x7a, 0x5e) }
}

/// Window icon drawn in code: two overlapping rounded squares ("twins").
fn app_icon() -> egui::IconData {
    const N: usize = 64;
    let mut rgba = vec![0u8; N * N * 4];
    // (x0, y0, size, rgb)
    let squares = [(6.0, 6.0, 36.0, [0x5f, 0xd4, 0xa8]), (22.0, 22.0, 36.0, [0x14, 0x87, 0x6a])];
    for y in 0..N {
        for x in 0..N {
            for (x0, y0, s, c) in squares {
                let (r, px, py) = (8.0f32, x as f32 + 0.5, y as f32 + 0.5);
                // Signed distance to a rounded rectangle, antialiased over 1px.
                let (cx, cy, h) = (x0 + s / 2.0, y0 + s / 2.0, s / 2.0 - r);
                let (dx, dy) = (((px - cx).abs() - h).max(0.0), ((py - cy).abs() - h).max(0.0));
                let a = (r + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
                if a > 0.0 {
                    let i = (y * N + x) * 4;
                    rgba[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], (a * 255.0) as u8]);
                }
            }
        }
    }
    egui::IconData { rgba, width: N as u32, height: N as u32 }
}

#[derive(PartialEq, Clone, Copy, Serialize, Deserialize)]
enum Mode {
    Dirs,
    Home,
    System,
    TwoDirs,
}

impl Mode {
    const ALL: [Mode; 4] = [Mode::Dirs, Mode::Home, Mode::TwoDirs, Mode::System];

    fn name(self) -> &'static str {
        match self {
            Mode::Dirs => "Selected directories",
            Mode::Home => "User directory",
            Mode::TwoDirs => "Compare two directories",
            Mode::System => "Whole system",
        }
    }

    fn tip(self) -> &'static str {
        match self {
            Mode::Dirs => "Find duplicates inside one or more folders",
            Mode::Home => "Scan your home folder, skipping caches and app data",
            Mode::TwoDirs => "Compare folder A with folder B; enables the A ⇄ B sync tab",
            Mode::System => "Scan the whole disk from the filesystem root",
        }
    }

    /// Default Exclude string for this mode (path substrings, ;-separated).
    fn excludes(self) -> String {
        const DEV: &str = "/.git/;node_modules;/target/debug/;/target/release/;/__pycache__/;/.venv/";
        match self {
            Mode::System => SYSTEM_EXCLUDES.join(";") + ";" + DEV,
            // ponytail: Linux/macOS cache paths; add Windows AppData ones if Windows users scan homes.
            Mode::Home => format!("/.cache/;/.local/share/Trash/;/snap/;/.cargo/registry/;/.rustup/;/.npm/;/.var/app/;/.mozilla/;/.config/google-chrome/;/Library/Caches/;{DEV}"),
            Mode::Dirs | Mode::TwoDirs => DEV.into(),
        }
    }
}

/// New Exclude string after switching mode: the new presets plus whatever the user added
/// on top of the old ones.
fn merge_excludes(old: Mode, new: Mode, cur: &str) -> String {
    let preset = old.excludes();
    let preset: Vec<&str> = preset.split(';').collect();
    let mut out = new.excludes();
    for x in cur.split(';').map(str::trim).filter(|x| !x.is_empty() && !preset.contains(x)) {
        if !out.split(';').any(|y| y == x) {
            out = format!("{out};{x}");
        }
    }
    out
}

#[test]
fn excludes_keep_user_entries() {
    let cur = format!("{};/mine/", Mode::Dirs.excludes());
    let m = merge_excludes(Mode::Dirs, Mode::Home, &cur);
    assert!(m.starts_with(&Mode::Home.excludes()) && m.ends_with(";/mine/"), "{m}");
    assert_eq!(merge_excludes(Mode::Home, Mode::Dirs, &m), cur);
}

fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Tab {
    Dups,
    Folders,
    Images,
    Audio,
    Clutter,
    Largest,
    Sync,
    Merge,
    History,
}

#[derive(Default)]
struct ScanResult {
    roots: Vec<PathBuf>,
    groups: Vec<Group>,
    dirs: Vec<Group>,
    images: Vec<Group>,
    audio: Vec<Group>,
    /// One group per clutter kind found; `junk_kind[i]` labels `junk[i]`.
    junk: Vec<Group>,
    junk_kind: Vec<junk::Kind>,
    /// Reason a clutter item was flagged (link target, decoder error).
    why: HashMap<(junk::Kind, PathBuf), String>,
    largest: Vec<FileEntry>,
    tree: Option<tree::Tree>,
    sync: Vec<sync::Row>,
    scanned: usize,
    secs: f32,
    /// Scan stopped early: lists are incomplete.
    cancelled: bool,
}

/// Result lists before an action, to put back if that action's batch is undone.
#[derive(Clone)]
struct Snap {
    groups: Vec<Group>,
    dirs: Vec<Group>,
    images: Vec<Group>,
    audio: Vec<Group>,
    junk: Vec<Group>,
    junk_kind: Vec<junk::Kind>,
    largest: Vec<FileEntry>,
}

impl Snap {
    fn of(r: &ScanResult) -> Self {
        Snap { groups: r.groups.clone(), dirs: r.dirs.clone(), images: r.images.clone(), audio: r.audio.clone(), junk: r.junk.clone(), junk_kind: r.junk_kind.clone(), largest: r.largest.clone() }
    }
    fn restore(self, r: &mut ScanResult) {
        (r.groups, r.dirs, r.images, r.audio, r.junk, r.junk_kind, r.largest) = (self.groups, self.dirs, self.images, self.audio, self.junk, self.junk_kind, self.largest);
    }
}

/// Short-lived message over the results; `undo` = batch its Undo button reverts.
struct Toast {
    msg: String,
    err: bool,
    undo: Option<u64>,
    at: Instant,
}

/// Everything about *what* to scan: saved between runs and as named presets.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct ScanPrefs {
    mode: Mode,
    roots: Vec<PathBuf>,
    crit: Criteria,
    min_kib: u64,
    exclude: String,
    hidden: bool,
    top_n: usize,
    find_dirs: bool,
    find_images: bool,
    img_dist: u32,
    find_audio: bool,
    audio_tol: u64,
    find_junk: bool,
    find_corrupt: bool,
}

impl Default for ScanPrefs {
    fn default() -> Self {
        Self {
            mode: Mode::Dirs,
            roots: vec![],
            crit: Criteria::default(),
            min_kib: 1,
            exclude: Mode::Dirs.excludes(),
            hidden: false,
            top_n: 200,
            find_dirs: true,
            find_images: false,
            img_dist: 6,
            find_audio: false,
            audio_tol: 3,
            find_junk: true,
            find_corrupt: false,
        }
    }
}

/// What eframe persists between runs.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Saved {
    scan: ScanPrefs,
    presets: Vec<(String, ScanPrefs)>,
    keep: Option<KeepRule>,
    prefer: String,
    action: Option<Action>,
    sort: Option<Sort>,
    sched_freq: String,
}

struct MergeState {
    left: PathBuf,
    right: PathBuf,
    base: Option<PathBuf>,
    m: Merge,
    edited: Option<String>, // Some = user is hand-editing result
}

struct App {
    s: ScanPrefs,
    presets: Vec<(String, ScanPrefs)>,
    preset_name: String,
    sched_freq: &'static str,
    /// (installed schedule frequency, newest scheduled report)
    sched: (Option<String>, Option<PathBuf>),
    tab: Tab,
    running: Option<(Arc<Progress>, mpsc::Receiver<ScanResult>)>,
    res: Option<ScanResult>,
    sel: HashSet<PathBuf>,
    filter: String,
    filter_ext: String,
    filter_mb: u64,
    keep: KeepRule,
    prefer: String,
    action: Action,
    confirm: Option<Tab>,
    log: Vec<String>,
    merge: Option<MergeState>,
    journal: Journal,
    cache: Arc<HashCache>,
    confirm_purge: bool,
    treemap: bool,
    tm_node: usize,
    sync_show: [bool; 6],
    sync_sel: HashSet<PathBuf>,
    sort: Sort,
    collapsed: HashSet<(u8, usize)>,
    thumbs: Thumbs,
    /// Large decodes for the image compare view.
    previews: Thumbs,
    thumb_ch: (mpsc::Sender<Decoded>, mpsc::Receiver<Decoded>),
    /// Image group open in the compare view.
    compare: Option<usize>,
    compare_size: f32,
    log_open: bool,
    title: String,
    toast: Option<Toast>,
    /// Lists before the last action, restored if its batch is undone.
    snap: Option<(u64, Snap)>,
    /// (phase, when it started) for the time-left estimate.
    phase_t: (u8, Instant),
    /// Phases this scan runs, in order.
    steps: Vec<u8>,
    /// Keyboard cursor in the groups list (row index), shown once arrows are used.
    cursor: usize,
    kb_nav: bool,
    /// Groups list scroll offset and viewport height from the last frame.
    scroll: (f32, f32),
}

/// Decoded image: (path, pixels, is large preview, original width × height).
type Decoded = (PathBuf, egui::ColorImage, bool, [u32; 2]);
// ponytail: thumbnail cache capped by wholesale clear (see ui()); true LRU if the flicker shows.
type Thumbs = HashMap<PathBuf, Option<(egui::TextureHandle, [u32; 2])>>;

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum Sort {
    Wasted,
    Size,
    Count,
    Path,
}

impl Sort {
    fn label(self) -> &'static str {
        match self {
            Sort::Wasted => "Most wasted",
            Sort::Size => "Biggest",
            Sort::Count => "Most copies",
            Sort::Path => "Path",
        }
    }
}

/// One line of the virtualized groups list.
enum Row {
    Head(usize),
    File(usize, usize),
}

const THUMB: f32 = 72.0;

impl Default for App {
    fn default() -> Self {
        Self {
            s: ScanPrefs::default(),
            presets: vec![],
            preset_name: String::new(),
            sched_freq: "daily",
            sched: (None, None),
            tab: Tab::Dups,
            running: None,
            res: None,
            sel: HashSet::new(),
            filter: String::new(),
            filter_ext: String::new(),
            filter_mb: 0,
            keep: KeepRule::Oldest,
            prefer: String::new(),
            action: Action::Delete,
            confirm: None,
            log: vec![],
            merge: None,
            journal: Journal::open(undo::data_dir()),
            cache: Arc::new(HashCache::load(undo::data_dir().join("hashcache.jsonl"))),
            confirm_purge: false,
            treemap: true,
            tm_node: 0,
            sync_show: [true, true, false, true, true, true],
            sync_sel: HashSet::new(),
            sort: Sort::Wasted,
            collapsed: HashSet::new(),
            thumbs: HashMap::new(),
            previews: HashMap::new(),
            thumb_ch: mpsc::channel(),
            compare: None,
            compare_size: 420.0,
            log_open: false,
            title: String::new(),
            toast: None,
            snap: None,
            phase_t: (0, Instant::now()),
            steps: vec![],
            cursor: 0,
            kb_nav: false,
            scroll: (0.0, 0.0),
        }
    }
}

const SYNC_STATES: [sync::State; 6] = [sync::State::OnlyA, sync::State::OnlyB, sync::State::Same, sync::State::NewerA, sync::State::NewerB, sync::State::Differ];


impl App {
    fn scan_opts(&self) -> ScanOpts {
        let roots = match self.s.mode {
            Mode::System => vec![PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" })],
            Mode::Home => vec![home()],
            _ => self.s.roots.clone(),
        };
        ScanOpts { roots, min_size: self.s.min_kib * 1024, exclude: self.s.exclude.split(';').map(|s| s.trim().to_string()).collect(), follow_hidden: self.s.hidden }
    }

    fn start_scan(&mut self) {
        let opts = self.scan_opts();
        let (crit, two, top_n) = (self.s.crit, self.s.mode == Mode::TwoDirs, self.s.top_n);
        let (fd, fi, fa, dist, tol) = (self.s.find_dirs, self.s.find_images, self.s.find_audio, self.s.img_dist, self.s.audio_tol);
        let (fj, fc) = (self.s.find_junk, self.s.find_corrupt);
        // Same order as the thread below runs them; indices into scan::PHASES.
        self.steps = [(0, true), (5, fj), (1, fd), (2, fi), (3, fa), (4, true)].into_iter().filter(|s| s.1).map(|s| s.0).collect();
        self.phase_t = (0, Instant::now());
        let ignored = self.journal.settings.ignored.clone();
        let prog = Arc::new(Progress::default());
        let (p, cache) = (prog.clone(), self.cache.clone());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let t = Instant::now();
            let live = || !p.cancel.load(Ordering::Relaxed);
            let files = collect(&opts, &p);
            let clutter = if fj && live() {
                p.set_phase(5);
                junk::find(&opts, &p, fc)
            } else {
                vec![]
            };
            let roots = opts.roots;
            if live() {
                cache.prune(&roots, &files);
            }
            let mut r = ScanResult {
                largest: largest(&files, top_n),
                tree: Some(tree::Tree::build(&files, &roots)),
                scanned: files.len(),
                sync: if two { sync::compare(&files, &roots, crit.content, &cache) } else { vec![] },
                ..Default::default()
            };
            if fd && live() {
                p.set_phase(1);
                r.dirs = tree::dup_dirs(&files, &roots, &p, &cache);
            }
            if fi && live() {
                p.set_phase(2);
                r.images = media::similar_images(&files, dist, &p);
            }
            if fa && live() {
                p.set_phase(3);
                r.audio = media::similar_audio(&files, tol, &p);
            }
            (r.junk, r.junk_kind, r.why) = junk::group(clutter);
            if live() {
                p.set_phase(4);
                r.groups = find_dups(files, crit, two, &p, &cache);
            }
            for list in [&mut r.groups, &mut r.dirs, &mut r.images, &mut r.audio] {
                drop_ignored(list, &ignored);
            }
            r.roots = roots;
            r.cancelled = !live();
            r.secs = t.elapsed().as_secs_f32();
            let _ = cache.save();
            let _ = tx.send(r);
        });
        self.running = Some((prog, rx));
        self.sel.clear();
        self.sync_sel.clear();
        self.tm_node = 0;
        self.collapsed.clear();
        self.thumbs.clear();
        self.previews.clear();
        self.snap = None;
        self.compare = None;
        self.cursor = 0;
    }

    /// Visible text color for warnings in the current theme.
    fn warn(ui: &egui::Ui) -> Color32 {
        ui.visuals().warn_fg_color
    }
    fn err(ui: &egui::Ui) -> Color32 {
        ui.visuals().error_fg_color
    }

    /// Right-click menu for a file path. Returns a folder the user asked to protect.
    fn file_menu(resp: &egui::Response, path: &std::path::Path) -> Option<PathBuf> {
        let mut protect = None;
        resp.context_menu(|ui| {
            if ui.button("Open file").clicked() {
                let _ = open::that(path);
                ui.close();
            }
            if ui.button("Open containing folder").clicked() {
                let _ = open::that(path.parent().unwrap_or(path));
                ui.close();
            }
            if ui.button("Copy path").clicked() {
                ui.ctx().copy_text(path.display().to_string());
                ui.close();
            }
            if let Some(dir) = path.parent()
                && ui.button("🔒 Protect this folder").clicked()
            {
                protect = Some(dir.to_path_buf());
                ui.close();
            }
        });
        protect
    }

    fn protect(&mut self, dir: PathBuf) {
        if !self.journal.settings.protected.contains(&dir) {
            self.log.push(format!("protected {}", dir.display()));
            self.journal.settings.protected.push(dir);
            self.save_settings();
        }
    }

    /// Image for a row (thumbnail) or the compare view (`big`), fitted in a `side`-px square;
    /// decodes off the UI thread on first request. Returns the response (clickable) and the
    /// original width × height once decoded.
    fn thumb(map: &mut Thumbs, tx: &mpsc::Sender<Decoded>, ui: &mut egui::Ui, path: &std::path::Path, side: f32, big: bool) -> (egui::Response, Option<[u32; 2]>) {
        match map.get(path) {
            Some(Some((t, dim))) => {
                let s = t.size_vec2();
                let k = side / s.x.max(s.y);
                (ui.add_sized([side, side], egui::Image::new((t.id(), s * k)).sense(egui::Sense::click())), Some(*dim))
            }
            Some(None) => (ui.add_sized([side, side], egui::Spinner::new()), None),
            None => {
                map.insert(path.to_path_buf(), None);
                let (tx, p, ctx) = (tx.clone(), path.to_path_buf(), ui.ctx().clone());
                let max = if big { 1600 } else { THUMB as u32 * 2 };
                rayon::spawn(move || {
                    // Undecodable file → blank 1×1, so it isn't retried every frame.
                    let (img, dim) = image::open(&p)
                        .map(|i| {
                            let t = i.thumbnail(max, max).to_rgba8();
                            (egui::ColorImage::from_rgba_unmultiplied([t.width() as usize, t.height() as usize], t.as_raw()), [i.width(), i.height()])
                        })
                        .unwrap_or_else(|_| (egui::ColorImage::new([1, 1], vec![Color32::TRANSPARENT]), [0, 0]));
                    let _ = tx.send((p, img, big, dim));
                    ctx.request_repaint();
                });
                (ui.add_sized([side, side], egui::Spinner::new()), None)
            }
        }
    }

    fn open_merge(&mut self, l: PathBuf, r: PathBuf, base: Option<PathBuf>) {
        let read = |p: &PathBuf| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()));
        let res = (|| {
            let (a, b) = (read(&l)?, read(&r)?);
            Ok::<_, String>(match &base {
                Some(bp) => Merge::new3(&read(bp)?, &a, &b),
                None => Merge::new(&a, &b),
            })
        })();
        match res {
            Ok(m) => {
                self.merge = Some(MergeState { m, left: l, right: r, base, edited: None });
                self.tab = Tab::Merge;
            }
            Err(e) => self.error(format!("open failed: {e}")),
        }
    }

    /// Folders can't be permanently deleted (no rebuild path), so Delete quarantines them.
    fn effective_action(&self, tab: Tab) -> Action {
        if self.action == Action::Delete && (self.journal.settings.quarantine || tab == Tab::Folders) { Action::Quarantine } else { self.action }
    }

    fn save_settings(&mut self) {
        if let Err(e) = self.journal.save() {
            self.error(format!("settings: {e}"));
        }
    }

    fn load_saved(&mut self, v: Saved) {
        self.s = v.scan;
        self.s.roots.retain(|r| r.is_dir());
        self.presets = v.presets;
        self.keep = v.keep.unwrap_or(self.keep);
        self.prefer = v.prefer;
        self.action = v.action.unwrap_or(self.action);
        self.sort = v.sort.unwrap_or(self.sort);
        self.sched_freq = ["hourly", "daily", "weekly"].into_iter().find(|f| *f == v.sched_freq).unwrap_or(self.sched_freq);
    }

    fn saved(&self) -> Saved {
        Saved {
            scan: self.s.clone(),
            presets: self.presets.clone(),
            keep: Some(self.keep),
            prefer: self.prefer.clone(),
            action: Some(self.action),
            sort: Some(self.sort),
            sched_freq: self.sched_freq.into(),
        }
    }

    fn refresh_schedule(&mut self) {
        self.sched = (cli::schedule_status(), cli::latest_report());
    }

    /// Log an error and flash it, so it isn't lost in the folded log.
    fn error(&mut self, msg: String) {
        self.toast = Some(Toast { msg: msg.clone(), err: true, undo: None, at: Instant::now() });
        self.log.push(format!("⚠ {msg}"));
    }

    /// Journal a file action's `done` entries, log the outcome and flash it with an Undo button.
    /// `snap` = result lists from before the action, put back if it is undone.
    fn finished(&mut self, msg: String, batch: u64, done: Vec<undo::Entry>, mut errs: Vec<String>, snap: Option<Snap>) {
        let any = !done.is_empty();
        let recorded = match self.journal.record(done) {
            Ok(()) => true,
            Err(e) => {
                errs.push(format!("JOURNAL WRITE FAILED, undo unavailable: {e}"));
                false
            }
        };
        let n_err = errs.len();
        self.log.push(msg.clone());
        self.log.extend(errs.into_iter().map(|e| format!("⚠ {e}")));
        let msg = if n_err > 0 { format!("{msg} · {n_err} errors, see log") } else { msg };
        let undo = (any && recorded).then_some(batch);
        self.toast = Some(Toast { msg, err: n_err > 0, undo, at: Instant::now() });
        if undo.is_some() {
            self.snap = snap.map(|s| (batch, s));
        }
    }

    fn undo(&mut self, b: u64) {
        let errs = self.journal.undo_batch(b);
        let restored = errs.is_empty() && self.snap.as_ref().is_some_and(|(sb, _)| *sb == b);
        if restored
            && let Some((_, snap)) = self.snap.take()
            && let Some(res) = &mut self.res
        {
            snap.restore(res);
        }
        let msg = match (errs.len(), restored) {
            (0, true) => "Undone".to_string(),
            (0, false) => "Undone (rescan to refresh the lists)".to_string(),
            (n, _) => format!("Undo: {n} errors, see log (rescan to refresh)"),
        };
        self.log.push(msg.clone());
        self.log.extend(errs.iter().map(|e| format!("⚠ {e}")));
        self.toast = Some(Toast { msg, err: !errs.is_empty(), undo: None, at: Instant::now() });
    }

    fn load_report(&mut self, p: &std::path::Path) {
        match std::fs::read_to_string(p).map_err(|e| e.to_string()).and_then(|s| serde_json::from_str::<Report>(&s).map_err(|e| e.to_string())) {
            Ok(mut r) => {
                // Reports written before a group was ignored still contain it.
                drop_ignored(&mut r.groups, &self.journal.settings.ignored);
                let (junk, junk_kind, why) = junk::group(r.clutter);
                self.res = Some(ScanResult { roots: r.roots, groups: r.groups, largest: r.largest, scanned: r.scanned, secs: r.secs, junk, junk_kind, why, ..Default::default() });
                self.tab = Tab::Dups;
                self.sel.clear();
                self.snap = None;
                self.log.push(format!("loaded report {} ({})", p.display(), chrono_lite::Dt::from(r.created)));
            }
            Err(e) => self.error(format!("report: {e}")),
        }
    }

    fn ready(&self) -> bool {
        let any_crit = self.s.crit.name || self.s.crit.size || self.s.crit.mtime || self.s.crit.content;
        any_crit
            && match self.s.mode {
                Mode::System | Mode::Home => true,
                Mode::Dirs => !self.s.roots.is_empty(),
                Mode::TwoDirs => self.s.roots.len() == 2,
            }
    }

    /// Left rail: Scan button, result views with counts, tools.
    fn nav(&mut self, ui: &mut egui::Ui) {
        self.scan_bar(ui);
        let n = |f: fn(&ScanResult) -> usize| self.res.as_ref().map(f).unwrap_or(0);
        // Sync only means something for a two-folder compare.
        let sync = self.s.mode == Mode::TwoDirs || self.res.as_ref().is_some_and(|r| !r.sync.is_empty());
        let results = vec![
            (Tab::Dups, "🗐 Duplicates", n(|r| r.groups.len()), "Groups of duplicate files"),
            (Tab::Folders, "📁 Folders", n(|r| r.dirs.len()), "Folders with identical contents"),
            (Tab::Images, "🖼 Images", n(|r| r.images.len()), "Visually similar images"),
            (Tab::Audio, "🎵 Music", n(|r| r.audio.len()), "Same song in several files"),
            (Tab::Clutter, "🗑 Clutter", n(|r| r.junk.iter().map(Vec::len).sum()), "Empty folders, temporary files, broken symlinks and broken files"),
        ];
        let mut tools = vec![(Tab::Largest, "📊 Disk usage", 0, "Treemap and largest files")];
        if sync {
            tools.push((Tab::Sync, "⇄ Sync", 0, "Differences between folders A and B"));
        } else if self.tab == Tab::Sync {
            self.tab = Tab::Dups;
        }
        tools.push((Tab::Merge, "📝 Merge", 0, "Compare and merge two text files"));
        tools.push((Tab::History, "↶ History", 0, "Past actions; undo them here"));
        // Ctrl+F from a view without a filter: go to Duplicates (its filter grabs the key next frame).
        if !matches!(self.tab, Tab::Dups | Tab::Folders | Tab::Images | Tab::Audio | Tab::Clutter) && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) {
            self.tab = Tab::Dups;
        }
        let before = self.tab;
        // Ctrl+1…9 jump to the n-th visible view.
        let mut keys = [egui::Key::Num1, egui::Key::Num2, egui::Key::Num3, egui::Key::Num4, egui::Key::Num5, egui::Key::Num6, egui::Key::Num7, egui::Key::Num8, egui::Key::Num9].into_iter().zip(1..);
        let w = ui.available_width();
        ui.spacing_mut().item_spacing.y = 2.0;
        for (title, items) in [("RESULTS", results), ("TOOLS", tools)] {
            ui.add_space(10.0);
            ui.label(RichText::new(title).small().weak());
            ui.add_space(2.0);
            for (t, label, count, tip) in items {
                let (key, i) = keys.next().unwrap();
                let on = self.tab == t;
                let ink = |r: RichText| if on { r.color(Color32::WHITE) } else { r };
                let cnt = if count > 0 { count.to_string() } else { String::new() };
                let btn = egui::Button::new(ink(RichText::new(label)))
                    .right_text(ink(RichText::new(cnt).small()))
                    .fill(if on { accent(ui.visuals().dark_mode) } else { Color32::TRANSPARENT })
                    .stroke(egui::Stroke::NONE)
                    .min_size(egui::vec2(w, 34.0));
                if ui.add(btn).on_hover_text(format!("{tip} (Ctrl+{i})")).clicked() || ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, key)) {
                    self.tab = t;
                }
            }
        }
        if self.tab != before {
            self.cursor = 0;
            self.kb_nav = false;
        }
        if let Some(f) = &self.sched.0 {
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("⏰ Scheduled scan: {f}")).small().weak());
            });
        }
    }

    /// Top-bar button that opens a panel of settings; stays open while you click inside.
    fn popup(ui: &mut egui::Ui, label: String, body: impl FnOnce(&mut egui::Ui)) {
        use egui::containers::menu::{MenuButton, MenuConfig};
        MenuButton::new(label).config(MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)).ui(ui, |ui| {
            ui.set_min_width(340.0);
            body(ui);
        });
    }

    /// Top of the nav rail: big accent Scan button, or progress while running.
    fn scan_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        let w = ui.available_width();
        if let Some((p, _)) = &self.running {
            let ph = p.phase.load(Ordering::Relaxed);
            if ph != self.phase_t.0 {
                self.phase_t = (ph, Instant::now());
            }
            let (done, total) = (p.hashed.load(Ordering::Relaxed), p.total.load(Ordering::Relaxed));
            let step = self.steps.iter().position(|&s| s == ph).map_or(0, |i| i + 1);
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(format!("Step {step}/{} · {}… {} files found", self.steps.len(), scan::PHASES[ph as usize], p.files_seen.load(Ordering::Relaxed)));
            });
            let bar = if total > 0 {
                // Linear estimate from this phase's rate so far; shown once it has settled a little.
                let el = self.phase_t.1.elapsed().as_secs_f32();
                let left = if done > 0 && el > 2.0 { format!(" · {} left", eta(el / done as f32 * (total - done.min(total)) as f32)) } else { String::new() };
                egui::ProgressBar::new(done as f32 / total as f32).text(format!("{done} / {total}{left}"))
            } else {
                egui::ProgressBar::new(0.0).animate(true)
            };
            ui.add(bar.fill(accent(ui.visuals().dark_mode)).desired_height(22.0));
            let esc = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if ui.add_sized([w, 32.0], egui::Button::new("Cancel")).on_hover_text("Stop the scan and show what was found so far (Esc)").clicked() || esc {
                p.cancel.store(true, Ordering::Relaxed);
            }
        } else {
            let ready = self.ready();
            let hotkey = ready && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::R));
            let btn = egui::Button::new(RichText::new("🔍  Scan").size(20.0).strong().color(Color32::WHITE)).fill(accent(ui.visuals().dark_mode));
            if ui
                .add_enabled(ready, btn.min_size(egui::vec2(w, 44.0)))
                .on_hover_text("Scan the folders in the top bar with its options (Ctrl+R)")
                .on_disabled_hover_text("Pick folders in the top bar and at least one match criterion")
                .clicked()
                || hotkey
            {
                self.start_scan();
            }
        }
        ui.add_space(8.0);
    }

    /// Top bar, one wrapping row: scan mode, folders, then settings behind buttons.
    fn where_bar(&mut self, ui: &mut egui::Ui) {
        let h = ui.spacing().interact_size.y;
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            let old = self.s.mode;
            egui::ComboBox::from_id_salt("mode")
                .selected_text(self.s.mode.name())
                .width(180.0)
                .show_ui(ui, |ui| {
                    for m in Mode::ALL {
                        if ui.selectable_value(&mut self.s.mode, m, m.name()).on_hover_text(m.tip()).changed() {
                            self.s.exclude = merge_excludes(old, m, &self.s.exclude);
                        }
                    }
                })
                .response
                .on_hover_text("What to scan. Picking an option swaps in its Exclude presets and keeps your own entries");
            match self.s.mode {
                Mode::System | Mode::Home => {
                    let root = self.scan_opts().roots.remove(0);
                    ui.add_sized([0.0, h], egui::Label::new(format!("📁 {}", root.display())));
                }
                Mode::Dirs | Mode::TwoDirs => {
                    let mut rm = None;
                    for (i, r) in self.s.roots.iter().enumerate() {
                        let tag = if self.s.mode == Mode::TwoDirs { ["A: ", "B: "].get(i).copied().unwrap_or("") } else { "" };
                        // Folder "chip": same height as the buttons around it.
                        egui::Frame::new()
                            .fill(ui.visuals().faint_bg_color)
                            .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                            .corner_radius(4)
                            .inner_margin(egui::Margin::symmetric(8, 0))
                            .show(ui, |ui| {
                                ui.set_min_height(h);
                                ui.label(format!("📁 {tag}{}", r.display()));
                                if ui.add(egui::Button::new("✖").frame(false)).on_hover_text("Remove this folder").clicked() {
                                    rm = Some(i);
                                }
                            });
                    }
                    if let Some(i) = rm {
                        self.s.roots.remove(i);
                    }
                    let full = self.s.mode == Mode::TwoDirs && self.s.roots.len() >= 2;
                    if ui
                        .add_enabled(!full, egui::Button::new("➕ Add folder…"))
                        .on_hover_text("Add a folder to scan")
                        .on_disabled_hover_text("Compare uses exactly two folders; remove one first")
                        .clicked()
                        && let Some(p) = rfd::FileDialog::new().pick_folder()
                    {
                        self.s.roots.push(p);
                    }
                    if self.s.mode == Mode::TwoDirs && self.s.roots.len() == 2 && ui.button("⇄ Swap").on_hover_text("Swap folders A and B").clicked() {
                        self.s.roots.swap(0, 1);
                    }
                    for p in ui.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect::<Vec<_>>()) {
                        let full = self.s.mode == Mode::TwoDirs && self.s.roots.len() >= 2;
                        if p.is_dir() && !self.s.roots.contains(&p) && !full {
                            self.s.roots.push(p);
                        }
                    }
                    if self.s.mode == Mode::TwoDirs && self.s.roots.len() != 2 {
                        ui.colored_label(Self::warn(ui), "Pick exactly 2 folders (A, B)");
                    }
                }
            }
            ui.separator();
            let c = self.s.crit;
            let on: Vec<&str> = [(c.name, "name"), (c.size, "size"), (c.mtime, "date"), (c.content, "content")].into_iter().filter(|x| x.0).map(|x| x.1).collect();
            let what = if on.is_empty() { "nothing".into() } else { on.join(" + ") };
            Self::popup(ui, format!("🔍 Match: {what}"), |ui| self.sidebar_what(ui));
            let n = self.s.exclude.split(';').filter(|e| !e.trim().is_empty()).count();
            Self::popup(ui, format!("🚫 {n} excludes"), |ui| {
                let mut skip = !self.s.hidden;
                if ui.checkbox(&mut skip, "Skip hidden files").on_hover_text("Ignore dot-files and dot-folders").changed() {
                    self.s.hidden = !skip;
                }
                ui.label("Skip paths containing any of these, separated by ;");
                ui.add(egui::TextEdit::multiline(&mut self.s.exclude).desired_rows(3).desired_width(420.0));
                if ui.button("↺ Reset").on_hover_text("Reset to the presets for the selected mode (drops your own entries)").clicked() {
                    self.s.exclude = self.s.mode.excludes();
                }
            });
            self.presets_menu(ui);
            let ready = self.ready();
            Self::popup(ui, "⏰ Schedule".into(), |ui| self.sidebar_schedule(ui, ready));
            Self::popup(ui, "🛡 Safety".into(), |ui| self.sidebar_safety(ui));
            egui::widgets::global_theme_preference_buttons(ui);
        });
        ui.add_space(8.0);
    }

    /// Load, save and delete named scan setups.
    fn presets_menu(&mut self, ui: &mut egui::Ui) {
        let cur = self.presets.iter().find(|(_, p)| *p == self.s).map_or("Presets", |(n, _)| n.as_str()).to_string();
        let (mut load, mut del) = (None, None);
        egui::ComboBox::from_id_salt("presets")
            .selected_text(format!("⭐ {cur}"))
            .width(170.0)
            .show_ui(ui, |ui| {
                ui.set_min_width(260.0);
                for (i, (name, _)) in self.presets.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.small_button("✖").on_hover_text("Delete this preset").clicked() {
                            del = Some(i);
                        }
                        if ui.selectable_label(*name == cur, name).on_hover_text("Load: folders, mode, excludes and What to find").clicked() {
                            load = Some(i);
                        }
                    });
                }
                if !self.presets.is_empty() {
                    ui.separator();
                }
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.preset_name).hint_text("preset name").desired_width(140.0));
                    let name = self.preset_name.trim().to_string();
                    if ui.add_enabled(!name.is_empty(), egui::Button::new("💾 Save current")).on_hover_text("Save the current scan setup; same name overwrites").clicked() {
                        self.presets.retain(|(n, _)| *n != name);
                        self.presets.push((name, self.s.clone()));
                        self.preset_name.clear();
                    }
                });
            })
            .response
            .on_hover_text("Saved scan setups (folders, mode, excludes, What to find)");
        if let Some(i) = load {
            self.s = self.presets[i].1.clone();
        }
        if let Some(i) = del {
            self.presets.remove(i);
        }
    }

    fn sidebar_what(&mut self, ui: &mut egui::Ui) {
        ui.label("Duplicates match on:");
        ui.checkbox(&mut self.s.crit.name, "Name").on_hover_text("Same file name");
        ui.checkbox(&mut self.s.crit.size, "Size").on_hover_text("Same size in bytes");
        ui.checkbox(&mut self.s.crit.mtime, "Modified date").on_hover_text("Same last-modified time");
        ui.checkbox(&mut self.s.crit.content, "Content (BLAKE3 hash)").on_hover_text("Identical bytes. Slowest but the only safe choice before deleting; results are cached");
        ui.label("Also find:");
        ui.checkbox(&mut self.s.find_dirs, "Duplicate folders").on_hover_text("Folders whose whole contents match another folder");
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.s.find_images, "Similar images, distance").on_hover_text("Visually similar pictures (resized, recompressed…)");
            ui.add(egui::DragValue::new(&mut self.s.img_dist).range(0..=20)).on_hover_text("Max perceptual-hash difference: 0 = near identical, higher = looser");
        });
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.s.find_audio, "Similar music (tags), ±s").on_hover_text("Tracks with the same artist and title tags");
            ui.add(egui::DragValue::new(&mut self.s.audio_tol).range(0..=30)).on_hover_text("Allowed duration difference in seconds");
        });
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.s.find_junk, "Clutter")
                .on_hover_text("Empty folders and files, temporary files, broken symlinks, rebuildable build/cache folders, misnamed images, problem file names");
            ui.add_enabled(self.s.find_junk, egui::Checkbox::new(&mut self.s.find_corrupt, "+ broken images & music"))
                .on_hover_text("Try to open every image and music file to find unreadable ones; slow on big libraries");
        });
        ui.horizontal(|ui| {
            ui.label("Min size KiB");
            ui.add(egui::DragValue::new(&mut self.s.min_kib)).on_hover_text("Ignore files smaller than this");
            ui.label("Largest: top");
            ui.add(egui::DragValue::new(&mut self.s.top_n).range(1..=100_000)).on_hover_text("How many files to list in Disk usage → Largest files");
        });
        let n = self.journal.settings.ignored.len();
        if n > 0 {
            ui.horizontal(|ui| {
                ui.label(format!("{n} ignored groups"));
                if ui.small_button("Show again").on_hover_text("Forget all ignored groups; they reappear on the next scan").clicked() {
                    self.journal.settings.ignored.clear();
                    self.save_settings();
                }
            });
        }
    }

    fn sidebar_schedule(&mut self, ui: &mut egui::Ui, ready: bool) {
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("freq")
                .selected_text(self.sched_freq)
                .width(70.0)
                .show_ui(ui, |ui| {
                    for f in ["hourly", "daily", "weekly"] {
                        ui.selectable_value(&mut self.sched_freq, f, f);
                    }
                })
                .response
                .on_hover_text("How often the scheduled scan runs");
            if ui
                .add_enabled(ready, egui::Button::new("⏰ Schedule"))
                .on_hover_text("Run this scan periodically in the background; open results with Load report")
                .clicked()
            {
                let a = cli::to_args(&self.scan_opts(), self.s.crit, self.s.mode == Mode::TwoDirs, self.s.find_junk, self.s.find_corrupt);
                match cli::schedule(self.sched_freq, &a) {
                    Ok(m) => self.log.push(m),
                    Err(e) => self.error(e),
                }
                self.refresh_schedule();
            }
            if ui.small_button("Unschedule").on_hover_text("Remove the scheduled background scan").clicked() {
                match cli::unschedule() {
                    Ok(m) => self.log.push(m),
                    Err(e) => self.error(e),
                }
                self.refresh_schedule();
            }
        });
        let when = |p: &PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).map(|t| chrono_lite::Dt::from(t).to_string()).unwrap_or_default();
        let status = match &self.sched {
            (Some(f), _) => format!("Scheduled: {f}"),
            (None, _) if cfg!(target_os = "linux") => "Not scheduled".into(),
            _ => "Schedule status unknown on this system".into(),
        };
        let last = self.sched.1.as_ref().map_or("no reports yet".into(), |p| format!("last report {}", when(p)));
        ui.label(RichText::new(format!("{status} · {last}")).small().weak());
        ui.horizontal(|ui| {
            if let Some(p) = self.sched.1.clone()
                && ui.button("📄 Open latest").on_hover_text(format!("Open {}", p.display())).clicked()
            {
                self.load_report(&p);
            }
            if ui.button("📂 Load report…").on_hover_text("Open results saved by a scheduled scan").clicked()
                && let Some(p) = rfd::FileDialog::new().set_directory(cli::reports_dir()).add_filter("report", &["json"]).pick_file()
            {
                self.load_report(&p);
            }
        });
    }

    fn sidebar_safety(&mut self, ui: &mut egui::Ui) {
        ui.label("Protected folders (never removed):");
        let mut rm = None;
        for (i, r) in self.journal.settings.protected.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui.small_button("✖").on_hover_text("Stop protecting this folder").clicked() {
                    rm = Some(i);
                }
                ui.label(format!("🔒 {}", r.display()));
            });
        }
        let mut changed = false;
        if let Some(i) = rm {
            self.journal.settings.protected.remove(i);
            changed = true;
        }
        if ui.button("➕ Protect folder…").on_hover_text("Files in protected folders are never selected or removed").clicked()
            && let Some(p) = rfd::FileDialog::new().pick_folder()
        {
            self.journal.settings.protected.push(p);
            changed = true;
        }
        changed |= ui.checkbox(&mut self.journal.settings.verify_bytes, "Byte-by-byte verify before removing").on_hover_text("Compare full contents again right before removing, in case files changed since the scan").changed();
        if changed {
            self.save_settings();
        }
        ui.horizontal(|ui| {
            ui.label(format!("Hash cache: {} files", self.cache.len()));
            if ui.small_button("Clear").on_hover_text("Forget all cached hashes; the next scan rereads every file").clicked()
                && let Err(e) = self.cache.clear()
            {
                self.error(format!("hash cache: {e}"));
            }
        });
    }

    /// Fixed-width date and right-aligned size columns, so rows line up.
    fn meta_cols(ui: &mut egui::Ui, fe: &FileEntry, h: f32) {
        let weak = ui.visuals().weak_text_color();
        ui.add_sized([130.0, h], egui::Label::new(RichText::new(chrono_lite::Dt::from(fe.mtime).to_string()).monospace().color(weak)));
        ui.allocate_ui_with_layout(egui::vec2(80.0, h), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.set_min_width(80.0);
            ui.label(RichText::new(human(fe.size)).monospace());
        });
        ui.add_space(6.0);
    }

    /// Path as dimmed folder + bold file name; clickable. Hover shows the full path.
    fn path_link(ui: &mut egui::Ui, path: &std::path::Path) -> egui::Response {
        let font = egui::TextStyle::Body.resolve(ui.style());
        let (weak, strong) = (ui.visuals().weak_text_color(), ui.visuals().strong_text_color());
        let mut job = egui::text::LayoutJob::default();
        if let Some(dir) = path.parent() {
            let sep = std::path::MAIN_SEPARATOR;
            job.append(&format!("{}{sep}", dir.display()), 0.0, egui::TextFormat::simple(font.clone(), weak));
        }
        let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        job.append(&name, 0.0, egui::TextFormat::simple(font, strong));
        ui.add(egui::Label::new(job).sense(egui::Sense::click()).truncate())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("{}\nClick: open containing folder · right-click for more", path.display()))
    }

    /// Alternate-row stripe behind a row of a plain list.
    fn stripe(ui: &egui::Ui, idx: egui::layers::ShapeIdx, rect: egui::Rect, i: usize) {
        if i % 2 == 1 {
            ui.painter().set(idx, egui::Shape::rect_filled(rect.expand2(egui::vec2(0.0, ui.spacing().item_spacing.y / 2.0)), 0.0, ui.visuals().faint_bg_color));
        }
    }

    /// Centered big icon + title + hint for views with nothing to show yet.
    fn empty_state(ui: &mut egui::Ui, icon: &str, title: &str, hint: &str) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.3).max(20.0));
            ui.label(RichText::new(icon).size(56.0).weak());
            ui.add_space(8.0);
            ui.label(RichText::new(title).size(20.0).strong());
            ui.label(RichText::new(hint).weak());
        });
    }

    /// Bottom status bar: last log line, expandable to the full log.
    fn log_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let arrow = if self.log_open { "▾ Log" } else { "▸ Log" };
            if ui.selectable_label(self.log_open, format!("{arrow} ({})", self.log.len())).on_hover_text("Show or hide the full log").clicked() {
                self.log_open = !self.log_open;
            }
            if ui.small_button("clear").on_hover_text("Clear the log").clicked() {
                self.log.clear();
            }
            // Right side: scan summary. Laid out before the log line so truncation eats the log, not the summary.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(res) = &self.res {
                    let g = Self::groups_of(res, self.tab);
                    let wasted: u64 = g.iter().map(|g| g[0].size * (g.len() as u64 - 1)).sum();
                    let sel: Vec<&FileEntry> = g.iter().flatten().filter(|f| self.sel.contains(&f.path)).collect();
                    ui.label(RichText::new(format!(
                        "{} files · {} reclaimable · {} selected ({})",
                        res.scanned,
                        human(wasted),
                        sel.len(),
                        human(sel.iter().map(|f| f.size).sum())
                    ))
                    .small()
                    .strong());
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if !self.log_open
                        && let Some(l) = self.log.last()
                    {
                        let t = RichText::new(l).small();
                        ui.add(egui::Label::new(if l.starts_with('⚠') { t.color(ui.visuals().error_fg_color) } else { t.weak() }).truncate());
                    }
                });
            });
        });
        if self.log_open {
            egui::ScrollArea::vertical().id_salt("log").max_height(160.0).stick_to_bottom(true).show(ui, |ui| {
                for l in &self.log {
                    let t = RichText::new(l).small();
                    ui.label(if l.starts_with('⚠') { t.color(ui.visuals().error_fg_color) } else { t });
                }
            });
        }
    }

    fn groups_of(res: &ScanResult, tab: Tab) -> &Vec<Group> {
        match tab {
            Tab::Folders => &res.dirs,
            Tab::Images => &res.images,
            Tab::Audio => &res.audio,
            Tab::Clutter => &res.junk,
            _ => &res.groups,
        }
    }

    fn groups_view(&mut self, ui: &mut egui::Ui, tab: Tab) {
        let Some(res) = &self.res else {
            Self::empty_state(ui, "🔍", "No scan yet", "Pick what to scan in the top bar, then press Scan.");
            return;
        };
        let groups = Self::groups_of(res, tab);
        if groups.is_empty() {
            let (icon, what) = match tab {
                Tab::Folders => ("📁", "duplicate folders"),
                Tab::Images => ("🖼", "similar images"),
                Tab::Audio => ("🎵", "similar music"),
                Tab::Clutter => ("🗑", "clutter"),
                _ => ("✔", "duplicates"),
            };
            let flag = match tab {
                Tab::Folders => Some(&mut self.s.find_dirs),
                Tab::Images => Some(&mut self.s.find_images),
                Tab::Audio => Some(&mut self.s.find_audio),
                Tab::Clutter => Some(&mut self.s.find_junk),
                _ => None,
            };
            match flag {
                Some(on) if !*on => {
                    Self::empty_state(ui, icon, &format!("Search for {what} is off"), "Turn it on under “What to find”, or:");
                    let go = ui.vertical_centered(|ui| ui.button(format!("Find {what} and rescan")).clicked()).inner;
                    if go {
                        *on = true;
                        if self.ready() && self.running.is_none() {
                            self.start_scan();
                        }
                    }
                }
                _ => Self::empty_state(ui, icon, &format!("No {what} found"), "Nothing to clean up here."),
            }
            return;
        }
        // Clutter items have no kept copy: all of it is reclaimable.
        let reclaim = |g: &Group| {
            if tab == Tab::Clutter { g.iter().map(|f| f.size).sum() } else { g[0].size * (g.len() as u64 - 1) }
        };
        let wasted: u64 = groups.iter().map(reclaim).sum();
        let sel_n = groups.iter().flatten().filter(|f| self.sel.contains(&f.path)).count();
        let sel_bytes: u64 = groups.iter().flatten().filter(|f| self.sel.contains(&f.path)).map(|f| f.size).sum();
        let mut errs = vec![];
        if sel_n > 0 {
            // Shown only while something is selected, so the action sits next to its target.
            egui::Panel::bottom("act").show(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{sel_n} selected"));
                    ui.label(format!("· {}", human(sel_bytes)));
                    ui.separator();
                    let actions: &[Action] = if tab == Tab::Folders || tab == Tab::Clutter {
                        &[Action::Trash, Action::Delete, Action::MoveTo]
                    } else {
                        &[Action::Trash, Action::Delete, Action::Hardlink, Action::Reflink, Action::MoveTo]
                    };
                    if !actions.contains(&self.action) {
                        self.action = Action::Trash;
                    }
                    egui::ComboBox::from_id_salt("action")
                        .selected_text(self.action.label())
                        .show_ui(ui, |ui| {
                            for &a in actions {
                                let r = ui.selectable_value(&mut self.action, a, a.label());
                                r.on_hover_text(match a {
                                    Action::Trash => "Move selected files to the system trash",
                                    Action::Delete => "Delete selected files (quarantined instead if Quarantine is on)",
                                    Action::Hardlink => "All copies become one file: they share the kept copy's permissions, owner and modified date, and editing one edits all.",
                                    Action::Reflink => "Copy-on-write clone: keeps permissions and modified date, but the owner becomes you.",
                                    Action::MoveTo => "Move selected files to a folder you choose",
                                    _ => "",
                                });
                            }
                        })
                        .response
                        .on_hover_text("What to do with the selected files");
                    if ui
                        .add_enabled(sel_n > 0, egui::Button::new(RichText::new("Run on selected…").strong().color(Color32::WHITE)).fill(accent(ui.visuals().dark_mode)))
                        .on_hover_text("Review and confirm the action on the selected files")
                        .on_disabled_hover_text("Select some files first")
                        .clicked()
                    {
                        self.confirm = Some(tab);
                    }
                    let st = &mut self.journal.settings;
                    let mut changed = ui
                        .checkbox(&mut st.quarantine, "Quarantine")
                        .on_hover_text("Delete moves files to a quarantine folder instead; undo is instant and lossless. Space is freed only when purged.")
                        .changed();
                    if st.quarantine {
                        ui.label("purge after");
                        changed |= ui.add(egui::DragValue::new(&mut st.retention_days).range(1..=3650).suffix(" d")).changed();
                    }
                    if changed && let Err(e) = self.journal.save() {
                        errs.push(format!("settings: {e}"));
                    }
                    if ui.button("Clear").on_hover_text("Deselect everything").clicked() {
                        self.sel.clear();
                    }
                });
                ui.add_space(6.0);
            });
        }
        let noun = match tab {
            Tab::Folders => "duplicate folder groups",
            Tab::Images => "similar image groups",
            Tab::Audio => "similar music groups",
            Tab::Clutter => "kinds of clutter",
            _ => "duplicate groups",
        };
        ui.add_space(4.0);
        ui.label(RichText::new(format!("{} {noun}", groups.len())).heading().strong());
        ui.label(RichText::new(format!("{} reclaimable · {} files scanned in {:.1}s", human(wasted), res.scanned, res.secs)).weak());
        if res.cancelled {
            ui.colored_label(Self::warn(ui), "Scan was cancelled: these results are incomplete.");
        }
        if tab == Tab::Images || tab == Tab::Audio {
            ui.colored_label(Self::warn(ui), "Similar ≠ identical: removed files can't be rebuilt from the kept one. Use Trash or Quarantine.");
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Filter:");
            let f = ui
                .add(egui::TextEdit::singleline(&mut self.filter).desired_width(160.0).hint_text("path contains…"))
                .on_hover_text("Show only groups with a file whose path contains this text (Ctrl+F)");
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
                f.request_focus();
            }
            ui.add(egui::TextEdit::singleline(&mut self.filter_ext).desired_width(80.0).hint_text("jpg,png")).on_hover_text("Show only groups with a file of these types (comma-separated extensions)");
            ui.add(egui::DragValue::new(&mut self.filter_mb).range(0..=1_000_000).prefix("≥ ").suffix(" MB")).on_hover_text("Show only groups with a file at least this big (drag or type)");
            ui.label("Sort:");
            egui::ComboBox::from_id_salt("sort")
                .selected_text(self.sort.label())
                .show_ui(ui, |ui| {
                    for (s, tip) in [(Sort::Wasted, "Most reclaimable space first"), (Sort::Size, "Biggest files first"), (Sort::Count, "Most copies first"), (Sort::Path, "Alphabetical by path")] {
                        ui.selectable_value(&mut self.sort, s, s.label()).on_hover_text(tip);
                    }
                })
                .response
                .on_hover_text("Order of the groups below");
            ui.separator();
            if tab == Tab::Clutter {
                if ui
                    .button("Select junk")
                    .on_hover_text("Select every empty folder and file, temporary file and broken symlink. Other kinds need a look first. Protected files are never selected.")
                    .clicked()
                {
                    let prot = &self.journal.settings.protected;
                    let junk = groups.iter().zip(&res.junk_kind).filter(|(_, k)| k.bulk()).flat_map(|(g, _)| g);
                    self.sel.extend(junk.filter(|f| !is_protected(&f.path, prot)).map(|f| f.path.clone()));
                }
            } else {
                ui.label("Auto-select, keep:");
                egui::ComboBox::from_id_salt("keep")
                    .selected_text(self.keep.label())
                    .show_ui(ui, |ui| {
                        for k in KeepRule::ALL {
                            ui.selectable_value(&mut self.keep, k, k.label()).on_hover_text(k.tip());
                        }
                    })
                    .response
                    .on_hover_text("Which copy Apply rule keeps in each group");
                ui.add(egui::TextEdit::singleline(&mut self.prefer).hint_text("prefer paths…").desired_width(130.0))
                    .on_hover_text("Keep copies whose path contains this text (e.g. /Photos/). Several: /Photos/;/Archive/ — the first one found in a group wins; the rule breaks ties");
                if ui.button("Apply rule").on_hover_text("In each group, select every copy except the one the rule keeps (protected files are never selected)").clicked() {
                    self.sel.extend(auto_select(groups, self.keep, &self.prefer, &self.journal.settings.protected));
                }
            }
            if ui.button("Collapse all").on_hover_text("Fold all groups").clicked() {
                self.collapsed.extend((0..groups.len()).map(|gi| (tab as u8, gi)));
            }
            if ui.button("Expand all").on_hover_text("Unfold all groups").clicked() {
                self.collapsed.retain(|(t, _)| *t != tab as u8);
            }
            if ui.button("Export CSV…").on_hover_text("Save all groups in this tab as a CSV file").clicked()
                && let Some(p) = rfd::FileDialog::new().set_file_name("duplicates.csv").save_file()
                && let Err(e) = std::fs::write(&p, to_csv(groups))
            {
                errs.push(format!("csv: {e}"));
            }
        });
        ui.separator();
        let f = self.filter.to_lowercase();
        let exts: Vec<String> = self.filter_ext.split(',').map(|e| e.trim().trim_start_matches('.').to_lowercase()).filter(|e| !e.is_empty()).collect();
        let min = self.filter_mb * 1_000_000;
        let shown = |x: &FileEntry| {
            x.size >= min
                && (f.is_empty() || x.path.to_string_lossy().to_lowercase().contains(&f))
                && (exts.is_empty() || x.path.extension().is_some_and(|e| exts.contains(&e.to_string_lossy().to_lowercase())))
        };
        let mut order: Vec<usize> = (0..groups.len()).filter(|&gi| groups[gi].iter().any(shown)).collect();
        let wasted = reclaim;
        match self.sort {
            Sort::Wasted => order.sort_by_key(|&i| std::cmp::Reverse(wasted(&groups[i]))),
            Sort::Size => order.sort_by_key(|&i| std::cmp::Reverse(groups[i][0].size)),
            Sort::Count => order.sort_by_key(|&i| std::cmp::Reverse(groups[i].len())),
            Sort::Path => order.sort_by(|&a, &b| groups[a][0].path.cmp(&groups[b][0].path)),
        }
        let mut rows = Vec::with_capacity(order.len() * 3);
        for gi in order {
            rows.push(Row::Head(gi));
            if !self.collapsed.contains(&(tab as u8, gi)) {
                rows.extend((0..groups[gi].len()).map(|fi| Row::File(gi, fi)));
            }
        }
        // Keyboard: ↑/↓ move, Space toggles the file (or folds the group), Enter on an image opens compare.
        let (mut moved, mut compare) = (false, None);
        if !ui.ctx().egui_wants_keyboard_input() && !rows.is_empty() && self.compare.is_none() && self.confirm.is_none() {
            use egui::{Key, Modifiers as M};
            let (dn, up, sp, en) =
                ui.input_mut(|i| (i.consume_key(M::NONE, Key::ArrowDown), i.consume_key(M::NONE, Key::ArrowUp), i.consume_key(M::NONE, Key::Space), i.consume_key(M::NONE, Key::Enter)));
            if dn || up || sp || en {
                moved = dn || up || !self.kb_nav;
                self.kb_nav = true;
                self.cursor = self.cursor.min(rows.len() - 1);
                if dn {
                    self.cursor = (self.cursor + 1).min(rows.len() - 1);
                }
                if up {
                    self.cursor = self.cursor.saturating_sub(1);
                }
                match rows[self.cursor] {
                    Row::Head(gi) if sp => {
                        let key = (tab as u8, gi);
                        if !self.collapsed.remove(&key) {
                            self.collapsed.insert(key);
                        }
                    }
                    Row::File(gi, fi) if sp => {
                        let p = &groups[gi][fi].path;
                        if !self.sel.remove(p) && !is_protected(p, &self.journal.settings.protected) {
                            self.sel.insert(p.clone());
                        }
                    }
                    Row::Head(gi) | Row::File(gi, _) if en && tab == Tab::Images => compare = Some(gi),
                    _ => {}
                }
            }
        }
        let cursor = self.kb_nav.then_some(self.cursor);
        let (mut open, mut protect, mut keep_only, mut ignore, mut fix) = (None, None, None, None, false);
        let two = res.roots.len() == 2 && self.s.mode == Mode::TwoDirs;
        let prot = &self.journal.settings.protected;
        let row_h = if tab == Tab::Images { THUMB + 2.0 } else { ui.spacing().interact_size.y };
        // Gap between cards = item spacing; rows inside a card bridge it with their background.
        const GAP: f32 = 12.0;
        ui.spacing_mut().item_spacing.y = GAP;
        let (head_bg, card_bg) = (ui.visuals().widgets.noninteractive.weak_bg_fill, ui.visuals().faint_bg_color);
        let pill = accent(ui.visuals().dark_mode);
        let mut area = egui::ScrollArea::vertical().id_salt(("groups", tab as u8)).auto_shrink(false);
        if moved {
            // Keep the cursor row in view: show_rows lays rows out every row_h + GAP.
            let (off, h) = self.scroll;
            let y = self.cursor as f32 * (row_h + GAP);
            if y < off {
                area = area.vertical_scroll_offset(y);
            } else if y + row_h > off + h {
                area = area.vertical_scroll_offset(y + row_h - h);
            }
        }
        let out = area.show_rows(ui, row_h, rows.len(), |ui, range| {
            let full_x = ui.max_rect().x_range();
            let start = range.start;
            for (ri, row) in rows[range].iter().enumerate() {
                let ri = start + ri;
                let bg = ui.painter().add(egui::Shape::Noop);
                // (first row of card, last row of card, fill)
                let (mut first, mut last, mut fill) = (false, false, card_bg);
                let r = ui.horizontal(|ui| {
                    ui.set_min_height(row_h);
                    match *row {
                        Row::Head(gi) => {
                            let g = &groups[gi];
                            let key = (tab as u8, gi);
                            let open_now = !self.collapsed.contains(&key);
                            (first, last, fill) = (true, !open_now, head_bg);
                            ui.add_space(8.0);
                            let arrow = if open_now { "▾" } else { "▸" };
                            let head = if tab == Tab::Clutter {
                                format!("{arrow}  {} · {}", res.junk_kind[gi].label(), g.len())
                            } else {
                                format!("{arrow}  {} copies × {}", g.len(), human(g[0].size))
                            };
                            let n_sel = g.iter().filter(|f| self.sel.contains(&f.path)).count();
                            let mut all = n_sel == g.len();
                            let partial = n_sel > 0 && !all;
                            if ui
                                .add(egui::Checkbox::without_text(&mut all).indeterminate(partial))
                                .on_hover_text("Select or deselect every item in this group")
                                .changed()
                            {
                                for f in g.iter() {
                                    if all { self.sel.insert(f.path.clone()) } else { self.sel.remove(&f.path) };
                                }
                            }
                            if ui
                                .add(egui::Label::new(RichText::new(head).strong()).sense(egui::Sense::click()))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Click to fold or unfold this group")
                                .clicked()
                            {
                                if open_now { self.collapsed.insert(key) } else { self.collapsed.remove(&key) };
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                egui::Frame::new().fill(pill).corner_radius(10).inner_margin(egui::Margin::symmetric(10, 2)).show(ui, |ui| {
                                    ui.label(RichText::new(format!("{}{}", human(wasted(g)), if tab == Tab::Clutter { "" } else { " wasted" })).small().strong().color(Color32::WHITE));
                                });
                                if tab != Tab::Clutter && all {
                                    ui.colored_label(ui.visuals().error_fg_color, RichText::new("⚠ all copies selected").strong())
                                        .on_hover_text("Nothing would be left of this file; this group is skipped when you run the action");
                                }
                                if tab == Tab::Images && ui.small_button("🔍 Compare").on_hover_text("View these images side by side (Enter)").clicked() {
                                    compare = Some(gi);
                                }
                                if tab == Tab::Clutter && res.junk_kind[gi] == junk::Kind::WrongExt {
                                    fix |= ui.small_button("Fix selected").on_hover_text("Rename the selected files to the extension their content has (undo in History)").clicked();
                                }
                                if tab != Tab::Clutter && ui.small_button("ignore").on_hover_text("Hide this group from future scans (it comes back if its files change)").clicked() {
                                    ignore = Some(gi);
                                }
                                if tab == Tab::Dups
                                    && g[0].size < 50 << 20
                                    && is_text(&g[0].path)
                                    && ui.small_button("Compare / merge").on_hover_text("Open the first two files in the Text compare / merge tab").clicked()
                                {
                                    open = Some((g[0].path.clone(), g[1].path.clone()));
                                }
                            });
                        }
                        Row::File(gi, fi) => {
                            let fe = &groups[gi][fi];
                            last = fi + 1 == groups[gi].len();
                            ui.add_space(12.0);
                            let locked = is_protected(&fe.path, prot);
                            let mut on = self.sel.contains(&fe.path);
                            if ui.add_enabled(!locked, egui::Checkbox::without_text(&mut on)).changed() {
                                if on { self.sel.insert(fe.path.clone()) } else { self.sel.remove(&fe.path) };
                            }
                            if tab != Tab::Clutter && ui.small_button("keep").on_hover_text("Keep this copy, select the others").clicked() {
                                keep_only = Some((gi, fi));
                            }
                            if tab == Tab::Images {
                                let (r, _) = Self::thumb(&mut self.thumbs, &self.thumb_ch.0, ui, &fe.path, THUMB, false);
                                if r.on_hover_cursor(egui::CursorIcon::ZoomIn).on_hover_text("Click to compare this group side by side").clicked() {
                                    compare = Some(gi);
                                }
                            }
                            Self::meta_cols(ui, fe, row_h);
                            if two {
                                ui.label(RichText::new(["A", "B"][fe.root.min(1)]).strong());
                            }
                            if locked {
                                ui.label("🔒").on_hover_text("In a protected folder");
                            }
                            if tab == Tab::Clutter && let Some(w) = res.why.get(&(res.junk_kind[gi], fe.path.clone())) {
                                ui.add_sized([220.0, row_h], egui::Label::new(RichText::new(w).weak()).truncate()).on_hover_text(w);
                            }
                            let r = Self::path_link(ui, &fe.path);
                            if r.clicked() {
                                let _ = open::that(fe.path.parent().unwrap_or(&fe.path));
                            }
                            if let Some(d) = Self::file_menu(&r, &fe.path) {
                                protect = Some(d);
                            }
                        }
                    }
                });
                let (top, bot) = (if first { 0.0 } else { GAP / 2.0 }, if last { 0.0 } else { GAP / 2.0 });
                let rect = egui::Rect::from_x_y_ranges(full_x, r.response.rect.min.y - top - 2.0 * first as u8 as f32..=r.response.rect.max.y + bot + 2.0 * last as u8 as f32);
                let rad = RADIUS + 2;
                let cr = egui::CornerRadius { nw: rad * first as u8, ne: rad * first as u8, sw: rad * last as u8, se: rad * last as u8 };
                ui.painter().set(bg, egui::Shape::rect_filled(rect, cr, fill));
                if cursor == Some(ri) {
                    ui.painter().rect_stroke(
                        r.response.rect.expand2(egui::vec2(0.0, 2.0)).with_min_x(full_x.min + 2.0).with_max_x(full_x.max - 2.0),
                        4.0,
                        egui::Stroke::new(2.0, pill),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        });
        self.scroll = (out.state.clamped_offset().y, out.inner_rect.height());
        if compare.is_some() {
            self.compare = compare;
        }
        if let Some((gi, fi)) = keep_only {
            for (i, fe) in groups[gi].iter().enumerate() {
                if i == fi || is_protected(&fe.path, prot) {
                    self.sel.remove(&fe.path);
                } else {
                    self.sel.insert(fe.path.clone());
                }
            }
        }
        if let Some(d) = protect {
            self.protect(d);
        }
        if let Some(gi) = ignore {
            self.ignore_group(tab, gi);
        }
        if fix {
            self.fix_extensions();
        }
        if let Some((l, r)) = open {
            self.open_merge(l, r, None);
        }
        for e in errs {
            self.error(e);
        }
    }

    fn ignore_group(&mut self, tab: Tab, gi: usize) {
        let Some(res) = &mut self.res else { return };
        let list = match tab {
            Tab::Folders => &mut res.dirs,
            Tab::Images => &mut res.images,
            Tab::Audio => &mut res.audio,
            _ => &mut res.groups,
        };
        let g = list.remove(gi);
        for f in &g {
            self.sel.remove(&f.path);
        }
        // Group indices shifted: fold state keyed by index no longer lines up.
        self.collapsed.retain(|(t, _)| *t != tab as u8);
        self.journal.settings.ignored.push(group_key(&g));
        self.save_settings();
    }

    /// Rename selected misnamed images to their real extension, as one undoable batch.
    fn fix_extensions(&mut self) {
        let Some(res) = &mut self.res else { return };
        let Some(gi) = res.junk_kind.iter().position(|k| *k == junk::Kind::WrongExt) else {
            return;
        };
        let snap = Snap::of(res);
        let batch = new_batch();
        let (mut done, mut errs) = (vec![], vec![]);
        for f in res.junk[gi].iter().filter(|f| self.sel.contains(&f.path)) {
            match junk::fix_ext(&f.path, batch) {
                Ok(e) => done.push(e),
                Err(e) => errs.push(format!("{}: {e}", f.path.display())),
            }
        }
        let fixed: HashSet<PathBuf> = done.iter().map(|e| e.orig.clone()).collect();
        res.junk[gi].retain(|f| !fixed.contains(&f.path));
        if res.junk[gi].is_empty() {
            res.junk.remove(gi);
            res.junk_kind.remove(gi);
        }
        self.sel.retain(|p| !fixed.contains(p));
        self.finished(format!("Fixed extensions of {} files", fixed.len()), batch, done, errs, Some(snap));
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.confirm else { return };
        let Some(res) = &self.res else { return };
        let groups = Self::groups_of(res, tab);
        let eff = self.effective_action(tab);
        let n = groups.iter().flatten().filter(|f| self.sel.contains(&f.path)).count();
        let (go, cancel) = Self::modal(ctx, "Confirm action", &format!("{} {n} items", eff.label()), eff == Action::Delete, |ui| {
            ui.label(RichText::new(format!("{}: {n} selected items?", eff.label())).size(16.0));
            ui.add_space(4.0);
            if tab != Tab::Clutter && removes_all_copies(groups, &self.sel) {
                Self::note(ui, Self::err(ui), "⚠ Some groups have ALL copies selected — those groups will be skipped.");
            }
            if matches!(eff, Action::Hardlink | Action::Reflink) {
                Self::note(
                    ui,
                    Self::warn(ui),
                    if eff == Action::Hardlink {
                        "Hardlink: replaced files take the kept copy's permissions, owner and modified date."
                    } else {
                        "Reflink: replaced files keep permissions and modified date, but the owner becomes you."
                    },
                );
            }
            if tab == Tab::Folders {
                Self::note(
                    ui,
                    Self::warn(ui),
                    "Folders were compared only on files the scan saw. Hidden files, files under the min size and excluded paths (.git, node_modules…) were NOT checked and are removed with the folder. Quarantined folders are purged after the retention period.",
                );
            }
            if tab == Tab::Dups && !self.s.crit.content {
                Self::note(ui, Self::warn(ui), "Content not compared: files that differ from the kept copy can't be rebuilt by undo (links refuse them).");
            }
            if eff == Action::Delete {
                Self::note(
                    ui,
                    Self::err(ui),
                    if tab == Tab::Clutter {
                        "Permanent delete: cannot be undone. Only empty folders are deleted; trash or quarantine build/cache folders."
                    } else {
                        "Permanent delete: undo only works by re-copying the kept duplicate."
                    },
                );
            }
        });
        if cancel {
            self.confirm = None;
        }
        if !go {
            return;
        }
        self.confirm = None;
        let batch = new_batch();
        let dest = match eff {
            Action::MoveTo => rfd::FileDialog::new().set_title("Move duplicates to…").pick_folder(),
            Action::Quarantine => Some(self.journal.quarantine_dir(batch)),
            _ => None,
        };
        if dest.is_none() && matches!(eff, Action::MoveTo) {
            return;
        }
        let o = ApplyOpts { action: Some(eff), dest, batch, protected: self.journal.settings.protected.clone(), verify_bytes: self.journal.settings.verify_bytes, no_keep: tab == Tab::Clutter };
        let snap = Snap::of(res);
        let (done, errs) = apply(groups, &self.sel, &o);
        let gone: Vec<PathBuf> = done.iter().map(|e| e.orig.clone()).collect();
        let bytes: u64 = done.iter().map(|e| e.size).sum();
        let msg = format!("{}: {} items ({})", eff.label(), done.len(), human(bytes));
        self.finished(msg, batch, done, errs, Some(snap));
        // Drop handled items (and anything inside removed folders) from every view.
        self.sel.retain(|p| !gone.iter().any(|x| p.starts_with(x)));
        if let Some(res) = &mut self.res {
            for list in [&mut res.groups, &mut res.dirs, &mut res.images, &mut res.audio] {
                for g in list.iter_mut() {
                    g.retain(|f| !gone.iter().any(|x| f.path.starts_with(x)));
                }
                list.retain(|g| g.len() > 1);
            }
            let left: Vec<(Group, junk::Kind)> = std::mem::take(&mut res.junk)
                .into_iter()
                .zip(std::mem::take(&mut res.junk_kind))
                .filter_map(|(mut g, k)| {
                    g.retain(|f| !gone.iter().any(|x| f.path.starts_with(x)));
                    (!g.is_empty()).then_some((g, k))
                })
                .collect();
            (res.junk, res.junk_kind) = left.into_iter().unzip();
        }
    }

    fn history_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let freed: u64 =
                self.journal.entries.iter().filter(|e| !e.undone && matches!(e.action, Action::Trash | Action::Delete | Action::Quarantine | Action::Hardlink | Action::Reflink)).map(|e| e.size).sum();
            ui.label(RichText::new(format!("Cleaned up so far: {}", human(freed))).strong())
                .on_hover_text("Duplicates trashed, deleted, quarantined or linked and not undone. Trash and quarantine free the space once emptied.");
            ui.separator();
            ui.label(format!("Quarantine: {} · data dir {}", human(self.journal.quarantine_bytes()), self.journal.dir.display()));
            if ui.button("Empty quarantine…").on_hover_text("Permanently delete everything in quarantine and the backups").clicked() {
                self.confirm_purge = true;
            }
        });
        ui.separator();
        let mut batches: Vec<u64> = self.journal.entries.iter().map(|e| e.batch).collect();
        batches.sort_unstable_by(|a, b| b.cmp(a));
        batches.dedup();
        if batches.is_empty() {
            Self::empty_state(ui, "↶", "Nothing to undo", "Actions you run on files appear here and can be undone.");
            return;
        }
        let mut undo = None;
        egui::ScrollArea::vertical().id_salt("hist").show(ui, |ui| {
            for b in batches {
                let es: Vec<_> = self.journal.entries.iter().filter(|e| e.batch == b).collect();
                let open = es.iter().filter(|e| !e.undone).count();
                let head = format!(
                    "{} · {} · {} items · {}{}",
                    chrono_lite::Dt::from(es[0].time),
                    es[0].action.label(),
                    es.len(),
                    human(es.iter().map(|e| e.size).sum()),
                    if open == 0 { " · undone" } else { "" }
                );
                ui.horizontal(|ui| {
                    if ui.add_enabled(open > 0, egui::Button::new("↶ Undo")).clicked() {
                        undo = Some(b);
                    }
                    egui::CollapsingHeader::new(head).id_salt(b).show(ui, |ui| {
                        for e in &es {
                            let state = if e.undone {
                                "restored"
                            } else if e.stash.is_some() {
                                "stashed"
                            } else if e.keep.is_some() {
                                "rebuildable"
                            } else if matches!(e.action, Action::Trash | Action::Created) {
                                "undoable"
                            } else {
                                "unrecoverable"
                            };
                            ui.label(format!("[{state}] {}", e.orig.display()));
                        }
                    });
                });
            }
        });
        // Ctrl+Z here undoes the newest batch; elsewhere only the one the toast names (see ui()).
        let undo = undo.or_else(|| ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)).then(|| self.journal.entries.iter().filter(|e| !e.undone).map(|e| e.batch).max()).flatten());
        if let Some(b) = undo {
            self.undo(b);
        }
    }

    /// Floating message above the status bar; Undo button (or Ctrl+Z) reverts its batch.
    fn toast_ui(&mut self, ctx: &egui::Context) {
        let Some(t) = &self.toast else { return };
        let life = if t.err { 15.0 } else { 10.0 };
        let left = life - t.at.elapsed().as_secs_f32();
        if left <= 0.0 {
            self.toast = None;
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_secs_f32(left.min(1.0)));
        let (mut undo, mut close) = (None, false);
        if let Some(b) = t.undo
            && self.tab != Tab::History
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z))
        {
            undo = Some(b);
        }
        egui::Area::new(egui::Id::unique("toast")).anchor(egui::Align2::CENTER_BOTTOM, [0.0, -44.0]).order(egui::Order::Foreground).show(ctx, |ui| {
            let v = ui.visuals();
            let stroke = egui::Stroke::new(1.5, if t.err { v.error_fg_color } else { accent(v.dark_mode) });
            egui::Frame::popup(ui.style()).stroke(stroke).inner_margin(egui::Margin::symmetric(14, 8)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let txt = RichText::new(&t.msg).strong();
                    ui.label(if t.err { txt.color(ui.visuals().error_fg_color) } else { txt });
                    if let Some(b) = t.undo
                        && ui.button("↶ Undo").on_hover_text("Revert this action (Ctrl+Z)").clicked()
                    {
                        undo = Some(b);
                    }
                    close = ui.small_button("✖").on_hover_text("Dismiss").clicked();
                });
            });
        });
        if close {
            self.toast = None;
        }
        if let Some(b) = undo {
            self.undo(b);
        }
    }

    /// Side-by-side view of one similar-images group, with resolution and a Keep button per image.
    fn compare_dialog(&mut self, ctx: &egui::Context) {
        let Some(gi) = self.compare else { return };
        let Some(g) = self.res.as_ref().and_then(|r| r.images.get(gi)).cloned() else {
            self.compare = None;
            return;
        };
        let mut keep = None;
        let resp = egui::Modal::new(egui::Id::unique("compare")).show(ctx, |ui| {
            let scr = ctx.content_rect().size();
            ui.set_max_size(scr * 0.92);
            ui.horizontal(|ui| {
                ui.heading(format!("Compare {} similar images", g.len()));
                ui.add(egui::Slider::new(&mut self.compare_size, 200.0..=1200.0).text("zoom").show_value(false)).on_hover_text("Image size");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").on_hover_text("Esc").clicked() {
                        self.compare = None;
                    }
                });
            });
            ui.separator();
            let side = self.compare_size;
            egui::ScrollArea::both().max_height(scr.y * 0.92 - 80.0).show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    let best = g.iter().map(|f| f.size).max().unwrap_or(0);
                    for (fi, fe) in g.iter().enumerate() {
                        ui.vertical(|ui| {
                            ui.set_width(side);
                            let (r, dim) = Self::thumb(&mut self.previews, &self.thumb_ch.0, ui, &fe.path, side, true);
                            if r.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Open in the image viewer").clicked() {
                                let _ = open::that(&fe.path);
                            }
                            let px = dim.map_or("…".into(), |[w, h]| format!("{w} × {h} px"));
                            ui.label(RichText::new(format!("{px} · {}", human(fe.size))).strong().color(if fe.size == best {
                                accent(ui.visuals().dark_mode)
                            } else {
                                ui.visuals().strong_text_color()
                            }));
                            ui.weak(chrono_lite::Dt::from(fe.mtime).to_string());
                            ui.add(egui::Label::new(fe.path.display().to_string()).wrap());
                            let on = self.sel.contains(&fe.path);
                            ui.label(if on { RichText::new("selected for removal").color(ui.visuals().warn_fg_color) } else { RichText::new("kept").weak() });
                            if ui.button("Keep this one").on_hover_text("Keep this image, select the others").clicked() {
                                keep = Some(fi);
                            }
                        });
                    }
                });
            });
        });
        if resp.should_close() {
            self.compare = None;
        }
        if let Some(fi) = keep {
            let prot = &self.journal.settings.protected;
            for (i, fe) in g.iter().enumerate() {
                if i == fi || is_protected(&fe.path, prot) {
                    self.sel.remove(&fe.path);
                } else {
                    self.sel.insert(fe.path.clone());
                }
            }
        }
    }


    fn purge_dialog(&mut self, ctx: &egui::Context) {
        if !self.confirm_purge {
            return;
        }
        let (go, cancel) = Self::modal(ctx, "🗑  Empty quarantine", "Delete permanently", true, |ui| {
            ui.label(format!("Permanently delete {} of quarantined files and backups?", human(self.journal.quarantine_bytes())));
            Self::note(ui, Self::err(ui), "Undo will afterwards only work by re-copying kept duplicates.");
        });
        if go {
            let r = self.journal.purge(0);
            self.log.push(format!("purge: {r:?}"));
        }
        if go || cancel {
            self.confirm_purge = false;
        }
    }

    /// Centered modal: dims and blocks the window behind it. Returns (proceed, cancel);
    /// Esc or a click outside counts as cancel.
    fn modal(ctx: &egui::Context, title: &str, ok: &str, danger: bool, body: impl FnOnce(&mut egui::Ui)) -> (bool, bool) {
        let (mut go, mut cancel) = (false, false);
        let r = egui::Modal::new(egui::Id::unique(title)).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading(title);
            ui.add_space(6.0);
            body(ui);
            ui.add_space(10.0);
            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let fill = if danger { Self::err(ui) } else { accent(ui.visuals().dark_mode) };
                go = ui.add(egui::Button::new(RichText::new(ok).strong().color(Color32::WHITE)).fill(fill).min_size(egui::vec2(110.0, 30.0))).clicked();
                cancel = ui.add(egui::Button::new("Cancel").min_size(egui::vec2(90.0, 30.0))).clicked();
            });
        });
        (go, cancel || r.should_close())
    }

    /// Tinted callout box for warnings inside dialogs.
    fn note(ui: &mut egui::Ui, color: Color32, text: &str) {
        egui::Frame::new()
            .fill(color.gamma_multiply(0.12))
            .stroke(egui::Stroke::new(1.0, color.gamma_multiply(0.5)))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.colored_label(color, text);
            });
        ui.add_space(4.0);
    }

    fn largest_view(&mut self, ui: &mut egui::Ui) {
        let Some(res) = &self.res else {
            Self::empty_state(ui, "📊", "No scan yet", "Scan a folder to see what takes up space.");
            return;
        };
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.treemap, true, "Treemap").on_hover_text("Map of disk usage by folder");
            ui.selectable_value(&mut self.treemap, false, "Largest files").on_hover_text("Biggest files, largest first");
            if res.cancelled {
                ui.colored_label(Self::warn(ui), "Scan was cancelled: only folders walked so far are shown.");
            }
        });
        if self.treemap {
            match &res.tree {
                Some(t) => {
                    if let Some(n) = treemap_view(ui, t, self.tm_node) {
                        self.tm_node = n;
                    }
                }
                None => {
                    ui.label("No tree for a loaded report. Rescan for the treemap.");
                }
            }
            return;
        }
        let (mut trashed, mut protect) = (vec![], None);
        let row_h = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical().id_salt("largest").auto_shrink(false).show_rows(ui, row_h, res.largest.len(), |ui, range| {
            let full_x = ui.max_rect().x_range();
            for (i, f) in res.largest[range.clone()].iter().enumerate() {
                let bg = ui.painter().add(egui::Shape::Noop);
                let r = ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    if ui.small_button("🗑 Trash").on_hover_text("Move to the system trash (undo in History)").clicked() {
                        trashed.push(f.clone());
                    }
                    Self::meta_cols(ui, f, row_h);
                    let r = Self::path_link(ui, &f.path);
                    if r.clicked() {
                        let _ = open::that(f.path.parent().unwrap_or(&f.path));
                    }
                    if let Some(d) = Self::file_menu(&r, &f.path) {
                        protect = Some(d);
                    }
                });
                Self::stripe(ui, bg, egui::Rect::from_x_y_ranges(full_x, r.response.rect.y_range()), range.start + i);
            }
        });
        if let Some(d) = protect {
            self.protect(d);
        }
        for f in trashed {
            if is_protected(&f.path, &self.journal.settings.protected) {
                self.error(format!("{}: protected", f.path.display()));
                continue;
            }
            let snap = self.res.as_ref().map(Snap::of);
            let batch = new_batch();
            match undo::trash_file(&f.path) {
                Ok(stash) => {
                    let done = vec![undo::Entry {
                        batch,
                        time: std::time::SystemTime::now(),
                        action: Action::Trash,
                        orig: f.path.clone(),
                        keep: None,
                        hash: None,
                        size: f.size,
                        mtime: f.mtime,
                        perms: 0,
                        stash,
                        undone: false,
                    }];
                    self.finished(format!("Trashed {} ({})", f.path.display(), human(f.size)), batch, done, vec![], snap);
                    if let Some(res) = &mut self.res {
                        res.largest.retain(|x| x.path != f.path);
                    }
                }
                Err(e) => self.error(format!("{}: {e}", f.path.display())),
            }
        }
    }

    fn sync_view(&mut self, ui: &mut egui::Ui) {
        let Some(res) = &self.res else {
            Self::empty_state(ui, "⇄", "Compare two folders", "Choose “Compare two directories” in the top bar, add folders A and B, then Scan.");
            return;
        };
        if res.sync.is_empty() {
            Self::empty_state(ui, "⇄", "Compare two folders", "Choose “Compare two directories” in the top bar, add folders A and B, then Scan.");
            return;
        }
        let count = |s: sync::State| res.sync.iter().filter(|r| r.state == s).count();
        ui.label(format!("A = {}   B = {}", res.roots[0].display(), res.roots[1].display()));
        ui.horizontal_wrapped(|ui| {
            for (i, s) in SYNC_STATES.iter().enumerate() {
                ui.checkbox(&mut self.sync_show[i], format!("{} ({})", s.label(), count(*s))).on_hover_text("Show rows in this state");
            }
        });
        let mut copy: Option<bool> = None; // Some(true) = A→B
        ui.horizontal(|ui| {
            if ui.button("Select all missing/newer").on_hover_text("Select files that exist on only one side or are newer on one side").clicked() {
                self.sync_sel = res.sync.iter().filter(|r| !matches!(r.state, sync::State::Same | sync::State::Differ)).map(|r| r.rel.clone()).collect();
            }
            if ui.button("Clear").on_hover_text("Deselect everything").clicked() {
                self.sync_sel.clear();
            }
            ui.separator();
            if ui.button("Copy selected A → B").on_hover_text("Rows that exist in A. Overwritten files are backed up; undo in History.").clicked() {
                copy = Some(true);
            }
            if ui.button("Copy selected B → A").on_hover_text("Rows that exist in B. Overwritten files are backed up; undo in History.").clicked() {
                copy = Some(false);
            }
        });
        ui.separator();
        let show = self.sync_show;
        let visible: Vec<&sync::Row> = res.sync.iter().filter(|r| show[SYNC_STATES.iter().position(|s| *s == r.state).unwrap()]).collect();
        let (mut open, mut protect) = (None, None);
        let (blue, green) = if ui.visuals().dark_mode {
            (Color32::LIGHT_BLUE, Color32::LIGHT_GREEN)
        } else {
            (Color32::from_rgb(0, 80, 190), Color32::from_rgb(0, 120, 40))
        };
        let (gray, warn) = (ui.visuals().weak_text_color(), Self::warn(ui));
        let row_h = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical().id_salt("sync").auto_shrink(false).show_rows(ui, row_h, visible.len(), |ui, range| {
            let full_x = ui.max_rect().x_range();
            for (i, r) in visible[range.clone()].iter().enumerate() {
                let bg = ui.painter().add(egui::Shape::Noop);
                let row = ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    let mut on = self.sync_sel.contains(&r.rel);
                    if ui.checkbox(&mut on, "").changed() {
                        if on { self.sync_sel.insert(r.rel.clone()) } else { self.sync_sel.remove(&r.rel) };
                    }
                    let (c, sym) = match r.state {
                        sync::State::OnlyA => (blue, "A only "),
                        sync::State::OnlyB => (green, "B only "),
                        sync::State::Same => (gray, "same   "),
                        sync::State::NewerA => (blue, "A newer"),
                        sync::State::NewerB => (green, "B newer"),
                        sync::State::Differ => (warn, "differ "),
                    };
                    ui.colored_label(c, RichText::new(sym).monospace());
                    let lbl = ui.add(egui::Label::new(r.rel.display().to_string()).sense(egui::Sense::click()));
                    if let Some(fe) = r.a.as_ref().or(r.b.as_ref())
                        && let Some(d) = Self::file_menu(&lbl, &fe.path)
                    {
                        protect = Some(d);
                    }
                    if let (Some(a), Some(b)) = (&r.a, &r.b)
                        && r.state != sync::State::Same
                        && a.size < 50 << 20
                        && is_text(&a.path)
                        && ui.small_button("diff/merge").on_hover_text("Compare the A and B versions in the Text compare / merge tab").clicked()
                    {
                        open = Some((a.path.clone(), b.path.clone()));
                    }
                });
                Self::stripe(ui, bg, egui::Rect::from_x_y_ranges(full_x, row.response.rect.y_range()), range.start + i);
            }
        });
        if let Some(d) = protect {
            self.protect(d);
        }
        if let Some((a, b)) = open {
            self.open_merge(a, b, None);
        }
        if let Some(a_to_b) = copy {
            let batch = new_batch();
            let (mut done, mut errs) = (vec![], vec![]);
            let res = self.res.as_mut().unwrap();
            for r in res.sync.iter_mut().filter(|r| self.sync_sel.contains(&r.rel)) {
                let (src, dst_root) = if a_to_b { (&r.a, &res.roots[1]) } else { (&r.b, &res.roots[0]) };
                let Some(src) = src.clone() else { continue };
                let dst = dst_root.join(&r.rel);
                if is_protected(&dst, &self.journal.settings.protected) {
                    errs.push(format!("{}: protected", dst.display()));
                    continue;
                }
                match self.journal.copy_over(&src.path, &dst, batch) {
                    Ok(e) => {
                        done.push(e);
                        let copied = FileEntry { path: dst, root: a_to_b as usize, ..src };
                        if a_to_b { r.b = Some(copied) } else { r.a = Some(copied) }
                        r.state = sync::State::Same;
                    }
                    Err(e) => errs.push(format!("{}: {e}", dst.display())),
                }
            }
            let msg = format!("Copied {} files {}", done.len(), if a_to_b { "A → B" } else { "B → A" });
            // ponytail: no snapshot for sync rows; rescan after undoing a copy.
            self.finished(msg, batch, done, errs, None);
            self.sync_sel.clear();
        }
    }

    fn merge_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Pick two text files…").on_hover_text("Choose a left and a right file to compare").clicked()
                && let Some(l) = rfd::FileDialog::new().set_title("Left file").pick_file()
                && let Some(r) = rfd::FileDialog::new().set_title("Right file").pick_file()
            {
                self.open_merge(l, r, None);
            }
            if let Some(ms) = &self.merge
                && ui.button("Set common base (3-way)…").on_hover_text("The version both files came from; one-sided changes then merge automatically").clicked()
                && let Some(b) = rfd::FileDialog::new().set_title("Base (ancestor) file").pick_file()
            {
                let (l, r) = (ms.left.clone(), ms.right.clone());
                self.open_merge(l, r, Some(b));
            }
        });
        let Some(ms) = &mut self.merge else {
            Self::empty_state(ui, "📝", "Compare two text files", "Use “Pick two text files…”, or “Compare / merge” on a duplicate group.");
            return;
        };
        ui.label(format!(
            "L: {}\nR: {}{}\n{} differing hunks, {} conflicts",
            ms.left.display(),
            ms.right.display(),
            ms.base.as_ref().map(|b| format!("\nBase: {}", b.display())).unwrap_or_default(),
            ms.m.diffs(),
            ms.m.conflicts()
        ));
        let mut save = None;
        ui.horizontal_wrapped(|ui| {
            ui.label("All conflicts:");
            for (p, t) in [(Pick::Left, "Accept left"), (Pick::Right, "Accept right"), (Pick::LeftThenRight, "Both L+R")] {
                if ui.button(t).on_hover_text("Apply this choice to every conflicting hunk").clicked() {
                    ms.m.pick_all(p);
                    ms.edited = None;
                }
            }
            ui.separator();
            if ui.button("💾 Save to left").on_hover_text("Overwrite the left file with the result (undo in History)").clicked() {
                save = Some(ms.left.clone());
            }
            if ui.button("💾 Save to right").on_hover_text("Overwrite the right file with the result (undo in History)").clicked() {
                save = Some(ms.right.clone());
            }
            if ui.button("💾 Save as…").on_hover_text("Write the result to a new file").clicked() {
                save = rfd::FileDialog::new().save_file();
            }
            let mut manual = ms.edited.is_some();
            if ui.checkbox(&mut manual, "Hand-edit result").on_hover_text("Edit the merged text by hand; hunk choices stop applying").changed() {
                ms.edited = manual.then(|| ms.m.result());
            }
        });
        if let Some(p) = save {
            let txt = ms.edited.clone().unwrap_or_else(|| ms.m.result());
            let r = self.journal.save_text(&p, &txt);
            match r {
                Ok(()) => self.log.push(format!("saved {} (undo in History)", p.display())),
                Err(e) => self.error(format!("{}: {e}", p.display())),
            }
            return;
        }
        ui.separator();
        let h = ui.available_height();
        let three = ms.base.is_some();
        let (red, green) = if ui.visuals().dark_mode {
            (Color32::from_rgb(220, 90, 90), Color32::from_rgb(90, 190, 90))
        } else {
            (Color32::from_rgb(170, 20, 20), Color32::from_rgb(0, 120, 30))
        };
        // Prefix each line with its 1-based number, starting at `from`.
        let numbered = |lines: &[String], from: usize| lines.iter().enumerate().map(|(i, l)| format!("{:>5} {}", from + i, l.trim_end_matches(['\r', '\n']))).collect::<Vec<_>>().join("\n");
        ui.columns(2, |c| {
            egui::ScrollArea::vertical().id_salt("hunks").max_height(h).show(&mut c[0], |ui| {
                let (mut ln_l, mut ln_r) = (1, 1);
                for (i, ch) in ms.m.chunks.iter_mut().enumerate() {
                    match ch {
                        Chunk::Same(l) => {
                            // Collapse long unchanged runs. Numbers are left-side line numbers.
                            let n = l.len();
                            let s = if n > 6 {
                                format!("{}\n      … {} same lines …\n{}", numbered(&l[..2], ln_l), n - 4, numbered(&l[n - 2..], ln_l + n - 2))
                            } else {
                                numbered(l, ln_l)
                            };
                            ui.label(RichText::new(s).monospace().weak());
                            ln_l += n;
                            ln_r += n;
                        }
                        Chunk::Diff { left, right, base, pick, conflict } => {
                            ui.group(|ui| {
                                if !*conflict {
                                    ui.small("auto-resolved");
                                }
                                if let Some(b) = base {
                                    ui.label(RichText::new(format!("base:\n{}", b.concat().trim_end())).monospace().weak());
                                }
                                ui.columns(2, |lr| {
                                    lr[0].small("left");
                                    lr[0].label(RichText::new(numbered(left, ln_l)).monospace().color(red));
                                    lr[1].small("right");
                                    lr[1].label(RichText::new(numbered(right, ln_r)).monospace().color(green));
                                });
                                ln_l += left.len();
                                ln_r += right.len();
                                let mut opts = vec![
                                    (Pick::Left, "Left", "Use the left version"),
                                    (Pick::Right, "Right", "Use the right version"),
                                    (Pick::LeftThenRight, "Left + Right", "Keep both: left lines first"),
                                    (Pick::RightThenLeft, "Right + Left", "Keep both: right lines first"),
                                ];
                                if three {
                                    opts.push((Pick::Base, "Base", "Keep the common ancestor's lines"));
                                }
                                opts.push((Pick::Neither, "None", "Drop this hunk from the result"));
                                let cur = opts.iter().find(|o| o.0 == *pick).map_or("?", |o| o.1);
                                ui.horizontal(|ui| {
                                    ui.label("Use:");
                                    egui::ComboBox::from_id_salt(("pick", i))
                                        .selected_text(cur)
                                        .show_ui(ui, |ui| {
                                            for (p, t, tip) in opts {
                                                ui.selectable_value(pick, p, t).on_hover_text(tip);
                                            }
                                        })
                                        .response
                                        .on_hover_text("Which version of this hunk goes into the result");
                                });
                            });
                        }
                    }
                }
            });
            c[1].label("Result:");
            egui::ScrollArea::vertical().id_salt("result").max_height(h).show(&mut c[1], |ui| match &mut ms.edited {
                Some(t) => {
                    ui.add(egui::TextEdit::multiline(t).code_editor().desired_width(f32::INFINITY));
                }
                None => {
                    ui.label(RichText::new(ms.m.result()).monospace());
                }
            });
        });
    }
}

/// Squarified, nested treemap (folders drawn inside folders, 3 levels deep).
/// Returns the node to navigate to, if clicked.
fn treemap_view(ui: &mut egui::Ui, t: &tree::Tree, cur: usize) -> Option<usize> {
    let cur = cur.min(t.nodes.len() - 1);
    let mut next = None;
    ui.horizontal(|ui| {
        if ui.add_enabled(t.nodes[cur].parent.is_some(), egui::Button::new("⬆ Up")).on_hover_text("Go to the parent folder").clicked() {
            next = t.nodes[cur].parent;
        }
        ui.label(RichText::new(format!("{} — {}", if cur == 0 { "all roots".into() } else { t.path(cur).display().to_string() }, human(t.nodes[cur].size))).strong());
        ui.weak("click: zoom into folder · ctrl+click: open in file manager");
    });
    let dark = ui.visuals().dark_mode;
    // Legend: one swatch per file kind, plus folders.
    ui.horizontal_wrapped(|ui| {
        let swatch = |ui: &mut egui::Ui, c: Color32, name: &str| {
            let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
            ui.painter().rect_filled(r, 3.0, c);
            ui.label(name);
            ui.add_space(6.0);
        };
        for (i, (name, _)) in KINDS.iter().enumerate() {
            swatch(ui, kind_color(Some(i), dark), name);
        }
        swatch(ui, kind_color(None, dark), "Other");
        swatch(ui, folder_color(0, dark), "Folder");
    });
    let (resp, painter) = ui.allocate_painter(ui.available_size(), egui::Sense::click());
    let mut hovered = None;
    draw_level(&painter, t, cur, resp.rect, 0, resp.hover_pos(), &mut hovered, dark);
    if let Some(k) = hovered {
        let clicked = resp.clicked();
        resp.on_hover_text_at_pointer(format!("{}\n{}", t.path(k).display(), human(t.nodes[k].size)));
        if clicked {
            let dir = if t.nodes[k].dir { Some(k) } else { t.nodes[k].parent };
            if ui.input(|i| i.modifiers.ctrl) {
                let _ = open::that(t.path(dir.unwrap_or(k)));
            } else {
                next = dir;
            }
        }
    }
    next
}

const TM_DEPTH: usize = 3;

/// File kinds for treemap colouring, in fixed palette order.
const KINDS: [(&str, &[&str]); 6] = [
    ("Images", &["jpg", "jpeg", "png", "gif", "webp", "heic", "tif", "tiff", "bmp", "raw", "cr2", "nef", "svg"]),
    ("Video", &["mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv"]),
    ("Audio", &["mp3", "flac", "ogg", "opus", "m4a", "wav", "aac"]),
    ("Documents", &["pdf", "doc", "docx", "odt", "xls", "xlsx", "ods", "ppt", "pptx", "txt", "md", "epub"]),
    ("Code & data", &["rs", "py", "js", "ts", "c", "h", "cpp", "go", "java", "json", "toml", "yaml", "yml", "html", "css", "sql", "db", "sqlite"]),
    ("Archives", &["zip", "tar", "gz", "xz", "zst", "7z", "rar", "iso", "deb", "rpm", "dmg", "img"]),
];

fn kind_of(name: &std::ffi::OsStr) -> Option<usize> {
    let ext = std::path::Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    KINDS.iter().position(|(_, exts)| exts.contains(&ext.as_str()))
}

/// Categorical palette, validated for CVD separation in each theme (dataviz validate_palette.js).
fn kind_color(kind: Option<usize>, dark: bool) -> Color32 {
    const LIGHT: [u32; 6] = [0x2a78d6, 0xeb6834, 0x1baf7a, 0xeda100, 0xe87ba4, 0x6250d6];
    const DARK: [u32; 6] = [0x3987e5, 0xd95926, 0x199e70, 0xc98500, 0xd55181, 0x9085e9];
    let hex = match kind {
        Some(i) => (if dark { DARK } else { LIGHT })[i],
        None => if dark { 0x6b7280 } else { 0xa3a9b3 },
    };
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// Neutral folder fill, a step darker/lighter per nesting level.
fn folder_color(depth: usize, dark: bool) -> Color32 {
    let d = depth as u8 * 10;
    if dark { Color32::from_gray(0x34 + d) } else { Color32::from_gray(0xe6 - d) }
}

/// Black or white, whichever reads better on `c`.
fn ink_on(c: Color32) -> Color32 {
    let l = |v: u8| (v as f32 / 255.0).powf(2.2);
    let lum = 0.2126 * l(c.r()) + 0.7152 * l(c.g()) + 0.0722 * l(c.b());
    if lum > 0.18 { Color32::BLACK } else { Color32::WHITE }
}

#[allow(clippy::too_many_arguments)]
fn draw_level(painter: &egui::Painter, t: &tree::Tree, node: usize, r: egui::Rect, depth: usize, hover: Option<egui::Pos2>, hovered: &mut Option<usize>, dark: bool) {
    // ponytail: top 400 children per level; tiny slivers beyond that aren't visible anyway.
    let kids: Vec<usize> = t.nodes[node].children.iter().copied().filter(|&k| t.nodes[k].size > 0).take(400).collect();
    let vals: Vec<f64> = kids.iter().map(|&k| t.nodes[k].size as f64).collect();
    for (&k, q) in kids.iter().zip(tree::squarify(&vals, r.min.x as f64, r.min.y as f64, r.width() as f64, r.height() as f64)) {
        let rr = egui::Rect::from_min_size(egui::pos2(q[0] as f32, q[1] as f32), egui::vec2(q[2] as f32, q[3] as f32));
        if rr.width() < 1.0 || rr.height() < 1.0 {
            continue;
        }
        let n = &t.nodes[k];
        let col = if n.dir { folder_color(depth, dark) } else { kind_color(kind_of(&n.name), dark) };
        let hit = hover.is_some_and(|p| rr.contains(p));
        if hit {
            *hovered = Some(k); // deeper levels overwrite → innermost wins
        }
        // 1px surface gap between tiles; hovered tile gets an outline instead of a colour shift.
        painter.rect_filled(rr.shrink(1.0), 3.0, col);
        if hit && !n.dir {
            painter.rect_stroke(rr.shrink(1.0), 3.0, egui::Stroke::new(2.0, ink_on(col)), egui::StrokeKind::Inside);
        }
        let ink = if n.dir { if dark { Color32::from_gray(230) } else { Color32::from_gray(30) } } else { ink_on(col) };
        let label = |txt: String| painter.with_clip_rect(rr.shrink(1.0)).text(rr.min + egui::vec2(5.0, 3.0), egui::Align2::LEFT_TOP, txt, egui::FontId::proportional(13.0), ink);
        let inner = egui::Rect::from_min_max(rr.min + egui::vec2(3.0, 20.0), rr.max - egui::vec2(3.0, 3.0));
        if n.dir && depth + 1 < TM_DEPTH && !n.children.is_empty() && inner.width() > 24.0 && inner.height() > 18.0 {
            label(format!("{}/  {}", n.name.to_string_lossy(), human(n.size)));
            draw_level(painter, t, k, inner, depth + 1, hover, hovered, dark);
        } else if rr.width() > 50.0 && rr.height() > 32.0 {
            label(format!("{}{}\n{}", n.name.to_string_lossy(), if n.dir { "/" } else { "" }, human(n.size)));
        }
    }
}

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.saved());
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        if let Some((_, rx)) = &self.running {
            match rx.try_recv() {
                Ok(r) => {
                    self.res = Some(r);
                    self.running = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.running = None,
                Err(_) => ui.ctx().request_repaint_after(std::time::Duration::from_millis(100)),
            }
        }
        let ctx = ui.ctx().clone();
        while let Ok((p, img, big, dim)) = self.thumb_ch.1.try_recv() {
            let map = if big { &mut self.previews } else { &mut self.thumbs };
            // ponytail: drop all textures past the cap (visible ones re-decode); true LRU if the flicker shows.
            if map.len() > 1500 {
                map.retain(|_, t| t.is_none());
            }
            let tex = ctx.load_texture(format!("{}{}", if big { "big:" } else { "" }, p.display()), img, Default::default());
            map.insert(p, Some((tex, dim)));
        }
        self.confirm_dialog(&ctx);
        self.purge_dialog(&ctx);
        self.compare_dialog(&ctx);
        self.toast_ui(&ctx);
        // Nav rail first so it spans the full window height.
        egui::Panel::left("nav").default_size(210.0).show(ui, |ui| self.nav(ui));
        egui::Panel::top("where").show(ui, |ui| self.where_bar(ui));
        egui::Panel::bottom("log").show(ui, |ui| self.log_bar(ui));
        let title = match &self.running {
            Some((p, _)) => {
                let (d, t) = (p.hashed.load(Ordering::Relaxed), p.total.load(Ordering::Relaxed));
                if t > 0 { format!("TidyTwin — scanning {}%", d * 100 / t) } else { "TidyTwin — scanning…".into() }
            }
            None => concat!("TidyTwin ", env!("CARGO_PKG_VERSION")).into(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        egui::CentralPanel::default().show(ui, |ui| {
            match self.tab {
                Tab::Dups | Tab::Folders | Tab::Images | Tab::Audio | Tab::Clutter => self.groups_view(ui, self.tab),
                Tab::Largest => self.largest_view(ui),
                Tab::Sync => self.sync_view(ui),
                Tab::Merge => self.merge_view(ui),
                Tab::History => self.history_view(ui),
            }
        });
    }
}

/// "~1m 20s" style time left.
fn eta(secs: f32) -> String {
    let s = secs.round() as u64;
    match s {
        0..60 => format!("~{s}s"),
        60..3600 => format!("~{}m {:02}s", s / 60, s % 60),
        _ => format!("~{}h {:02}m", s / 3600, s / 60 % 60),
    }
}

#[test]
fn eta_format() {
    assert_eq!((eta(5.2), eta(80.0), eta(3725.0)), ("~5s".into(), "~1m 20s".into(), "~1h 02m".into()));
}

/// Minimal UTC date formatting; avoids pulling chrono for one label.
mod chrono_lite {
    use std::time::{SystemTime, UNIX_EPOCH};
    pub struct Dt(i64);
    impl From<SystemTime> for Dt {
        fn from(t: SystemTime) -> Self {
            Dt(t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0))
        }
    }
    impl std::fmt::Display for Dt {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            // Howard Hinnant's civil_from_days.
            let z = self.0.div_euclid(86400) + 719468;
            let (era, doe) = (z.div_euclid(146097), z.rem_euclid(146097));
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + (m <= 2) as i64;
            let s = self.0.rem_euclid(86400);
            write!(f, "{y:04}-{m:02}-{d:02} {:02}:{:02}", s / 3600, s / 60 % 60)
        }
    }
    #[test]
    fn date() {
        assert_eq!(Dt(1_700_000_000).to_string(), "2023-11-14 22:13");
    }
}
