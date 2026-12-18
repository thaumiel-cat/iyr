//! The egui desktop application.

mod browser;
mod estimator;
mod panels;
mod viewer;
mod worker;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::Result;
use egui::{Key, TextureHandle, TextureOptions};
use serde::{Deserialize, Serialize};

use crate::export::ExportOptions;
use crate::metadata::RawMetadata;
use crate::params::EditParams;
use crate::pipeline::{self, Histogram};
use worker::{Msg, RenderJob, Renderer};

pub fn run(path: Option<PathBuf>) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("iyr")
            .with_app_id("iyr")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([800.0, 500.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "iyr",
        options,
        Box::new(move |cc| Ok(Box::new(IyrApp::new(cc, path)))),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Settings remembered between runs.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Config {
    last_folder: Option<PathBuf>,
    export: ExportOptions,
    export_dir: Option<PathBuf>,
    size_target: SizeTarget,
}

/// The size the user wants an export to come out at.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(default)]
pub struct SizeTarget {
    pub megabytes: f64,
    /// The target is per image rather than for the whole export.
    pub per_image: bool,
}

impl Default for SizeTarget {
    fn default() -> Self {
        Self {
            megabytes: 100.0,
            per_image: false,
        }
    }
}

impl Config {
    fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("", "", "iyr").map(|d| d.config_dir().join("config.json"))
    }
    fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    fn save(&self) {
        if let Some(p) = Self::path() {
            let _ = std::fs::create_dir_all(p.parent().unwrap());
            let _ = std::fs::write(p, serde_json::to_string_pretty(self).unwrap_or_default());
        }
    }
}

pub struct ViewState {
    /// `None` = fit to window.
    pub zoom: Option<f32>,
    pub pan: egui::Vec2,
}

pub struct ExportState {
    pub open: bool,
    /// Export every image on the film strip rather than just the current one.
    pub whole_strip: bool,
    /// When exporting the strip, use the current image's lens correction
    /// for every image (adapted to each one's lens, focal length and
    /// aperture).
    pub lens_for_all: bool,
    pub overwrite: bool,
    pub running: bool,
    pub progress: (usize, usize),
    pub message: String,
    pub size: SizeState,
}

/// Size estimate shown in the export window.
#[derive(Default)]
pub struct SizeState {
    generation: u64,
    /// What the last submitted job was for (see `IyrApp::size_key`).
    submitted: Option<u64>,
    /// A change waiting to settle before it is estimated.
    pending: Option<(u64, Instant)>,
    pub result: Option<estimator::SizeResult>,
    pub busy: bool,
    pub fitting: bool,
    pub progress: String,
    pub error: Option<String>,
    /// What the last "Fit" changed.
    pub fit_note: Option<String>,
}

pub struct IyrApp {
    msgs_tx: Sender<Msg>,
    msgs: Receiver<Msg>,
    renderer: Renderer,
    estimator: estimator::Estimator,
    generation: u64,
    /// First render generation of the currently selected file.
    file_generation: u64,
    thumb_pool: rayon::ThreadPool,
    folder_gen: Arc<AtomicU64>,
    config: Config,

    pub folder: Option<PathBuf>,
    /// The film strip: the folder's images minus any the user removed.
    pub files: Vec<PathBuf>,
    /// Every image in the folder, in order, so removals can be undone.
    all_files: Vec<PathBuf>,
    pub current: Option<usize>,
    pub thumbs: HashMap<PathBuf, Option<TextureHandle>>,
    /// Selection the filmstrip last scrolled into view.
    pub filmstrip_scrolled_to: Option<usize>,

    pub meta: Option<RawMetadata>,
    pub edit: EditParams,
    saved_edit: EditParams,
    /// The current image's sidecar exists but could not be read; back it up
    /// before the first save instead of silently overwriting it.
    corrupt_sidecar: bool,
    last_change: Instant,
    pub clipboard: Option<EditParams>,
    /// Text in the lens search box.
    pub lens_query: String,
    /// Lens matched from the current photo's EXIF lens name (cached by name).
    pub lens_suggestion: Option<(String, Option<crate::lens::LensId>)>,

    pub texture: Option<TextureHandle>,
    pub showing_embedded: bool,
    pub histogram: Option<Histogram>,
    pub auto_ev: Option<f32>,
    pub loading: bool,
    pub error: Option<String>,
    pub show_original: bool,
    pub view: ViewState,
    pub export: ExportState,
    pub status: String,
}

impl IyrApp {
    fn new(cc: &eframe::CreationContext<'_>, path: Option<PathBuf>) -> Self {
        let ctx = cc.egui_ctx.clone();
        ctx.set_theme(egui::Theme::Dark);
        let (msgs_tx, msgs) = channel();
        let renderer = Renderer::spawn(msgs_tx.clone(), ctx.clone());
        let estimator = estimator::Estimator::spawn(msgs_tx.clone(), ctx.clone());
        let thumb_pool = rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .thread_name(|i| format!("iyr-thumb-{i}"))
            .build()
            .expect("thumbnail pool");
        let config = Config::load();
        let mut app = IyrApp {
            msgs_tx,
            msgs,
            renderer,
            estimator,
            generation: 0,
            file_generation: 0,
            thumb_pool,
            folder_gen: Arc::new(AtomicU64::new(0)),
            config,
            folder: None,
            files: Vec::new(),
            all_files: Vec::new(),
            current: None,
            thumbs: HashMap::new(),
            filmstrip_scrolled_to: None,
            meta: None,
            edit: EditParams::default(),
            saved_edit: EditParams::default(),
            corrupt_sidecar: false,
            last_change: Instant::now(),
            clipboard: None,
            lens_query: String::new(),
            lens_suggestion: None,
            texture: None,
            showing_embedded: false,
            histogram: None,
            auto_ev: None,
            loading: false,
            error: None,
            show_original: false,
            view: ViewState {
                zoom: None,
                pan: egui::Vec2::ZERO,
            },
            export: ExportState {
                open: false,
                whole_strip: false,
                lens_for_all: true,
                overwrite: false,
                running: false,
                progress: (0, 0),
                message: String::new(),
                size: SizeState::default(),
            },
            status: format!("LibRaw {}", crate::libraw::version()),
        };
        let start = path.or_else(|| app.config.last_folder.clone().filter(|p| p.is_dir()));
        if let Some(p) = start {
            app.open_path(&ctx, &p);
        }
        app
    }

    pub fn export_options(&mut self) -> &mut ExportOptions {
        &mut self.config.export
    }

    pub fn export_dir(&self) -> Option<PathBuf> {
        self.config
            .export_dir
            .clone()
            .or_else(|| self.folder.as_ref().map(|f| f.join("export")))
    }

    pub fn set_export_dir(&mut self, dir: PathBuf) {
        self.config.export_dir = Some(dir);
        self.config.save();
    }

    pub fn current_path(&self) -> Option<&Path> {
        self.current
            .and_then(|i| self.files.get(i))
            .map(|p| p.as_path())
    }

    /// Open a file (selecting it within its folder) or a folder.
    pub fn open_path(&mut self, ctx: &egui::Context, path: &Path) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if path.is_dir() {
            self.open_folder(ctx, &path);
            if !self.files.is_empty() {
                self.select(ctx, 0);
            }
        } else if let Some(parent) = path.parent() {
            self.open_folder(ctx, parent);
            match self.files.iter().position(|f| *f == path) {
                Some(i) => self.select(ctx, i),
                None => {
                    self.files.push(path.clone());
                    self.all_files.push(path.clone());
                    self.select(ctx, self.files.len() - 1);
                }
            }
        }
    }

    fn open_folder(&mut self, ctx: &egui::Context, dir: &Path) {
        if self.folder.as_deref() == Some(dir) {
            return;
        }
        self.flush_sidecar();
        match pipeline::list_images(dir) {
            Ok(files) => {
                self.folder = Some(dir.to_path_buf());
                self.all_files = files.clone();
                self.files = files;
                self.current = None;
                self.filmstrip_scrolled_to = None;
                self.thumbs.clear();
                let fg = self.folder_gen.fetch_add(1, Ordering::SeqCst) + 1;
                worker::spawn_thumbnails(
                    &self.thumb_pool,
                    self.folder_gen.clone(),
                    fg,
                    self.files.clone(),
                    self.msgs_tx.clone(),
                    ctx.clone(),
                );
                self.config.last_folder = Some(dir.to_path_buf());
                self.config.save();
                self.status = format!("{} images in {}", self.files.len(), dir.display());
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    pub fn select(&mut self, _ctx: &egui::Context, index: usize) {
        if index >= self.files.len() || self.current == Some(index) {
            return;
        }
        self.flush_sidecar();
        self.current = Some(index);
        let path = self.files[index].clone();
        self.corrupt_sidecar = false;
        self.edit = match EditParams::try_load_sidecar(&path) {
            Ok(p) => p.unwrap_or_default(),
            Err(e) => {
                self.corrupt_sidecar = true;
                self.status = format!("Ignoring unreadable edits: {e:#}");
                EditParams::default()
            }
        };
        self.saved_edit = self.edit;
        self.meta = None;
        self.histogram = None;
        self.auto_ev = None;
        self.error = None;
        self.view = ViewState {
            zoom: None,
            pan: egui::Vec2::ZERO,
        };
        // Show the folder thumbnail until the real preview arrives.
        self.texture = self.thumbs.get(&path).cloned().flatten();
        self.showing_embedded = true;
        self.request_render();
        self.file_generation = self.generation;
    }

    pub fn step(&mut self, ctx: &egui::Context, delta: isize) {
        if self.files.is_empty() {
            return;
        }
        let n = self.files.len() as isize;
        let i = self
            .current
            .map_or(0, |c| (c as isize + delta).rem_euclid(n));
        self.select(ctx, i as usize);
    }

    /// Number of folder images currently taken off the film strip.
    pub fn removed_count(&self) -> usize {
        self.all_files.len() - self.files.len()
    }

    /// Take an image off the film strip (the file on disk is untouched).
    pub fn remove_from_strip(&mut self, ctx: &egui::Context, index: usize) {
        if index >= self.files.len() {
            return;
        }
        let removed = self.files.remove(index);
        self.status = format!(
            "Removed {} from the film strip",
            crate::metadata::file_name(&removed)
        );
        match self.current {
            Some(c) if c == index => {
                // The selected image went away: show its neighbour instead.
                self.flush_sidecar_for(&removed);
                self.current = None;
                self.filmstrip_scrolled_to = None;
                if self.files.is_empty() {
                    self.clear_view();
                } else {
                    self.select(ctx, index.min(self.files.len() - 1));
                }
            }
            Some(c) if c > index => {
                self.current = Some(c - 1);
                self.filmstrip_scrolled_to = self.current;
            }
            _ => {}
        }
    }

    /// Put every removed image back on the film strip, in folder order.
    pub fn restore_strip(&mut self) {
        let current = self.current_path().map(Path::to_path_buf);
        self.files = self.all_files.clone();
        self.current = current.and_then(|p| self.files.iter().position(|f| *f == p));
        self.filmstrip_scrolled_to = None;
        self.status = format!("{} images on the film strip", self.files.len());
    }

    fn clear_view(&mut self) {
        self.edit = EditParams::default();
        self.saved_edit = self.edit;
        self.corrupt_sidecar = false;
        self.meta = None;
        self.histogram = None;
        self.auto_ev = None;
        self.error = None;
        self.texture = None;
        self.loading = false;
        self.export.open = false;
    }

    pub fn request_render(&mut self) {
        let Some(path) = self.current_path().map(Path::to_path_buf) else {
            return;
        };
        self.generation += 1;
        self.loading = true;
        self.renderer.submit(RenderJob {
            generation: self.generation,
            path,
            edit: self.edit,
            original: self.show_original,
        });
    }

    fn flush_sidecar(&mut self) {
        if let Some(p) = self.current_path().map(Path::to_path_buf) {
            self.flush_sidecar_for(&p);
        }
    }

    /// Save the in-memory edits, which belong to `p`, if they changed.
    fn flush_sidecar_for(&mut self, p: &Path) {
        if self.edit != self.saved_edit {
            if self.corrupt_sidecar {
                let side = crate::params::sidecar_path(p);
                let mut backup = side.clone().into_os_string();
                backup.push(".corrupt");
                if let Err(e) = std::fs::rename(&side, &backup) {
                    self.status = format!(
                        "Not saving edits: could not back up {}: {e}",
                        side.display()
                    );
                    return;
                }
                self.corrupt_sidecar = false;
            }
            if let Err(e) = self.edit.save_sidecar(p) {
                self.status = format!("Could not save edits: {e:#}");
            }
            self.saved_edit = self.edit;
        }
    }

    pub fn start_export(&mut self, ctx: &egui::Context) {
        self.flush_sidecar();
        let Some(out_dir) = self.export_dir() else {
            return;
        };
        if let Err(e) = std::fs::create_dir_all(&out_dir) {
            self.export.message = format!("Cannot create {}: {e}", out_dir.display());
            return;
        }
        let items = self.export_items();
        if items.is_empty() {
            return;
        }
        self.cancel_size_estimate();
        self.export.running = true;
        self.export.progress = (0, items.len());
        self.export.message = "Starting…".into();
        self.config.save();
        worker::spawn_export(
            worker::ExportJob {
                items,
                opts: self.config.export,
                out_dir,
                overwrite: self.export.overwrite,
                lens_for_all: self.lens_template(),
            },
            self.msgs_tx.clone(),
            ctx.clone(),
        );
    }

    /// The current image's lens correction, if the strip export should use
    /// it for every image.
    fn lens_template(&self) -> Option<worker::LensTemplate> {
        if !(self.export.whole_strip && self.export.lens_for_all) {
            return None;
        }
        Some(worker::LensTemplate {
            lens: self.edit.lens,
            lens_name: self
                .meta
                .as_ref()
                .map(|m| m.lens.clone())
                .unwrap_or_default(),
            source: self.current_path()?.to_path_buf(),
        })
    }

    /// What an export would write: every image on the film strip with its
    /// saved edits, or just the current one. The current image always uses
    /// its in-memory edits.
    fn export_items(&self) -> Vec<(PathBuf, EditParams)> {
        if self.export.whole_strip {
            self.files
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let edit = if Some(i) == self.current {
                        self.edit
                    } else {
                        EditParams::load_sidecar(f).unwrap_or_default()
                    };
                    (f.clone(), edit)
                })
                .collect()
        } else {
            self.current_path()
                .map(|p| vec![(p.to_path_buf(), self.edit)])
                .unwrap_or_default()
        }
    }

    pub fn size_target(&mut self) -> &mut SizeTarget {
        &mut self.config.size_target
    }

    /// Changes whenever the size estimate would.
    fn size_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.export.whole_strip.hash(&mut h);
        if self.export.whole_strip {
            self.files.hash(&mut h);
        }
        self.current_path().hash(&mut h);
        serde_json::to_string(&(self.config.export, self.edit))
            .unwrap_or_default()
            .hash(&mut h);
        h.finish()
    }

    /// Keep the estimate in step with the export settings, once they have
    /// stopped changing for a moment. Call every frame the window is open.
    pub fn update_size_estimate(&mut self, ctx: &egui::Context) {
        const SETTLE: Duration = Duration::from_millis(350);
        if self.export.running || self.current.is_none() {
            return;
        }
        let key = self.size_key();
        if self.export.size.submitted == Some(key) {
            self.export.size.pending = None;
            return;
        }
        match self.export.size.pending {
            Some((k, since)) if k == key => {
                if since.elapsed() >= SETTLE {
                    self.submit_size_job(None);
                } else {
                    ctx.request_repaint_after(SETTLE - since.elapsed());
                }
            }
            _ => {
                self.export.size.pending = Some((key, Instant::now()));
                ctx.request_repaint_after(SETTLE);
            }
        }
    }

    /// Re-estimate now and choose options that fit the target size.
    pub fn fit_to_target(&mut self) {
        let t = self.config.size_target;
        let n = if self.export.whole_strip {
            self.files.len()
        } else {
            1
        };
        let budget = t.megabytes * 1e6 * if t.per_image { n as f64 } else { 1.0 };
        self.submit_size_job(Some(budget));
    }

    fn submit_size_job(&mut self, budget: Option<f64>) {
        let items = self.export_items();
        if items.is_empty() {
            return;
        }
        let calibrate = if self.export.whole_strip {
            self.current.unwrap_or(0)
        } else {
            0
        };
        let key = self.size_key();
        let s = &mut self.export.size;
        s.generation += 1;
        s.submitted = Some(key);
        s.pending = None;
        s.busy = true;
        s.fitting = budget.is_some();
        s.error = None;
        s.progress = "Estimating…".into();
        // Any new job means the settings moved on from the last fit.
        s.fit_note = None;
        self.estimator.submit(estimator::SizeJob {
            generation: s.generation,
            items,
            calibrate,
            opts: self.config.export,
            budget,
        });
    }

    /// Stop estimating (the window closed or an export started). The next
    /// `update_size_estimate` starts afresh.
    pub fn cancel_size_estimate(&mut self) {
        self.estimator.cancel();
        let s = &mut self.export.size;
        s.submitted = None;
        s.pending = None;
        s.busy = false;
        s.fitting = false;
    }

    fn apply_fit(&mut self, fit: crate::estimate::Fit) {
        let old = self.config.export;
        let new = fit.opts;
        let mut changes = Vec::new();
        if new.quality != old.quality && new.format.has_quality() {
            changes.push(format!("quality {}", new.quality));
        }
        if new.max_size != old.max_size {
            match new.max_size {
                Some(px) => changes.push(format!("long edge {px} px")),
                None => changes.push("full size".into()),
            }
        }
        let est = crate::estimate::human_bytes(fit.estimate.total);
        self.export.size.fit_note = Some(if !fit.met {
            format!(
                "Can't get that small in {}: the smallest tried is ≈ {est}. \
                 Try a lossy format such as JPEG.",
                new.format.label()
            )
        } else if changes.is_empty() {
            format!("Already fits (≈ {est}); nothing changed.")
        } else {
            format!("Set {} (≈ {est}).", changes.join(", "))
        });
        self.config.export = new;
        self.config.save();
        // The result already describes the new options.
        self.export.size.submitted = Some(self.size_key());
    }

    fn handle_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.msgs.try_recv() {
            match msg {
                Msg::Meta { generation, meta } if generation >= self.file_generation => {
                    self.meta = Some(*meta);
                }
                Msg::Embedded { generation, image } if generation >= self.file_generation => {
                    if self.showing_embedded || self.texture.is_none() {
                        self.set_texture(ctx, image);
                        self.showing_embedded = true;
                    }
                }
                Msg::Preview {
                    generation,
                    image,
                    histogram,
                    auto_ev,
                } if generation >= self.file_generation => {
                    if generation == self.generation {
                        self.loading = false;
                    }
                    self.set_texture(ctx, image);
                    self.showing_embedded = false;
                    self.histogram = Some(histogram);
                    self.auto_ev = Some(auto_ev);
                }
                Msg::Error { generation, error } if generation == self.generation => {
                    self.loading = false;
                    self.error = Some(error);
                }
                Msg::Thumb {
                    folder_gen,
                    path,
                    image,
                } => {
                    if folder_gen == self.folder_gen.load(Ordering::SeqCst) {
                        let tex = image.map(|img| {
                            ctx.load_texture(
                                format!("thumb:{}", path.display()),
                                img,
                                TextureOptions::LINEAR,
                            )
                        });
                        self.thumbs.insert(path, tex);
                    }
                }
                Msg::ExportProgress {
                    done,
                    total,
                    message,
                } => {
                    self.export.progress = (done, total);
                    self.export.message = message;
                }
                Msg::SizeProgress {
                    generation,
                    message,
                } if generation == self.export.size.generation => {
                    self.export.size.progress = message;
                }
                Msg::SizeEstimate { generation, result }
                    if generation == self.export.size.generation =>
                {
                    let s = &mut self.export.size;
                    s.busy = result.provisional;
                    s.error = None;
                    s.result = Some(result);
                    if !result.provisional {
                        s.fitting = false;
                        if let Some(f) = result.fit {
                            self.apply_fit(f);
                        }
                    }
                }
                Msg::SizeError { generation, error }
                    if generation == self.export.size.generation =>
                {
                    let s = &mut self.export.size;
                    s.busy = false;
                    s.fitting = false;
                    s.error = Some(error);
                }
                Msg::ExportFinished { ok, total, message } => {
                    self.export.running = false;
                    self.export.progress = (ok, total);
                    self.status = message.clone();
                    self.export.message = message;
                }
                _ => {}
            }
        }
    }

    fn set_texture(&mut self, ctx: &egui::Context, image: egui::ColorImage) {
        // Thumbnail textures are shared with the filmstrip, so never overwrite those.
        match &mut self.texture {
            Some(t) if t.name() == "preview" => t.set(image, TextureOptions::LINEAR),
            _ => self.texture = Some(ctx.load_texture("preview", image, TextureOptions::LINEAR)),
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if let Some(p) = dropped.first() {
            self.open_path(ctx, p);
        }
        // Only a text field keeps the keyboard to itself. A clicked button or
        // slider also holds focus, but must not swallow the shortcuts.
        if ctx.text_edit_focused() {
            return;
        }
        let none = egui::Modifiers::NONE;
        // Consume the arrows before the panels run, so a focused slider or
        // combo box doesn't also react to them.
        let (left, right, remove) = ctx.input_mut(|i| {
            (
                i.consume_key(none, Key::ArrowLeft) | i.consume_key(none, Key::ArrowUp),
                i.consume_key(none, Key::ArrowRight)
                    | i.consume_key(none, Key::ArrowDown)
                    | i.key_pressed(Key::Space),
                i.consume_key(none, Key::Delete),
            )
        });
        if left || right {
            // Arrow keys also move egui's focus between widgets while one has
            // focus; drop it so the next press browses again.
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
        let (fit, one, export, orig, save) = ctx.input(|i| {
            (
                i.key_pressed(Key::F),
                i.key_pressed(Key::Num1),
                i.modifiers.command && i.key_pressed(Key::E),
                i.key_down(Key::Backslash),
                i.modifiers.command && i.key_pressed(Key::S),
            )
        });
        if left {
            self.step(ctx, -1);
        }
        if right {
            self.step(ctx, 1);
        }
        if remove && let Some(i) = self.current {
            self.remove_from_strip(ctx, i);
        }
        if fit {
            self.view = ViewState {
                zoom: None,
                pan: egui::Vec2::ZERO,
            };
        }
        if one {
            self.view.zoom = Some(1.0);
        }
        if export && self.current.is_some() {
            self.export.open = true;
        }
        if save {
            self.flush_sidecar();
            self.status = "Edits saved".into();
        }
        if orig != self.show_original && !self.export.open {
            self.show_original = orig;
            self.request_render();
        }
    }

    /// Persist edits once the user pauses.
    fn autosave(&mut self, ctx: &egui::Context) {
        if self.edit != self.saved_edit {
            let dragging = ctx.input(|i| i.pointer.any_down());
            if !dragging && self.last_change.elapsed() > Duration::from_millis(800) {
                self.flush_sidecar();
            } else {
                ctx.request_repaint_after(Duration::from_millis(900));
            }
        }
    }
}

impl eframe::App for IyrApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_messages(&ctx);
        self.handle_input(&ctx);

        let before = (self.edit, self.show_original);
        panels::top_bar(self, ui);
        panels::status_bar(self, ui);
        browser::filmstrip(self, ui);
        panels::side_panel(self, ui);
        viewer::central(self, ui);
        panels::export_window(self, &ctx);

        if (self.edit, self.show_original) != before {
            self.last_change = Instant::now();
            self.request_render();
        }
        self.autosave(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_sidecar();
        self.config.save();
    }
}
