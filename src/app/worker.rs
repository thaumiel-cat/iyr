//! Background threads: preview rendering, thumbnails and export.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use egui::ColorImage;

use crate::export::{self, ExportOptions};
use crate::libraw::{RawProcessor, Rgb16Image};
use crate::metadata::RawMetadata;
use crate::params::{DevelopParams, EditParams};
use crate::pipeline::{self, Histogram};

/// Preview images are downscaled to this many pixels on the long edge so that
/// sliders stay responsive.
pub const PREVIEW_MAX: u32 = 2560;
pub const THUMB_MAX: u32 = 256;

pub struct RenderJob {
    pub generation: u64,
    pub path: PathBuf,
    pub edit: EditParams,
    /// Show the image without tone adjustments.
    pub original: bool,
}

#[allow(clippy::large_enum_variant)]
pub enum Msg {
    Meta {
        generation: u64,
        meta: Box<RawMetadata>,
    },
    Embedded {
        generation: u64,
        image: ColorImage,
    },
    Preview {
        generation: u64,
        image: ColorImage,
        histogram: Histogram,
        auto_ev: f32,
    },
    Error {
        generation: u64,
        error: String,
    },
    Thumb {
        folder_gen: u64,
        path: PathBuf,
        image: Option<ColorImage>,
    },
    ExportProgress {
        done: usize,
        total: usize,
        message: String,
    },
    ExportFinished {
        ok: usize,
        total: usize,
        message: String,
    },
    SizeProgress {
        generation: u64,
        message: String,
    },
    SizeEstimate {
        generation: u64,
        result: super::estimator::SizeResult,
    },
    SizeError {
        generation: u64,
        error: String,
    },
}

pub fn color_image(img: &image::DynamicImage) -> ColorImage {
    let rgb = img.to_rgb8();
    ColorImage::from_rgb([rgb.width() as usize, rgb.height() as usize], rgb.as_raw())
}

/// Run `f`, turning a panic into an error message so that a bug in one job
/// (or in a library it calls) cannot take down a worker thread.
pub(super) fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
        let msg = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".into());
        format!("internal error: {msg}")
    })
}

struct Cached {
    path: PathBuf,
    develop: DevelopParams,
    linear: Arc<Rgb16Image>,
    auto_ev: f32,
    baseline_ev: f32,
}

pub struct Renderer {
    jobs: Sender<RenderJob>,
    latest: Arc<AtomicU64>,
}

impl Renderer {
    pub fn spawn(msgs: Sender<Msg>, ctx: egui::Context) -> Self {
        let (jobs, rx) = channel();
        let latest = Arc::new(AtomicU64::new(0));
        let out = Outbox {
            tx: msgs,
            ctx,
            latest: latest.clone(),
        };
        std::thread::Builder::new()
            .name("iyr-render".into())
            .spawn(move || render_loop(rx, out, handle_job))
            .expect("spawn render thread");
        Renderer { jobs, latest }
    }

    pub fn submit(&self, job: RenderJob) {
        // Publish the generation before queueing so that the render thread
        // can tell, at any point, whether the job it is working on is stale.
        self.latest.store(job.generation, Ordering::SeqCst);
        let _ = self.jobs.send(job);
    }
}

/// Where the render thread sends its results.
struct Outbox {
    tx: Sender<Msg>,
    ctx: egui::Context,
    latest: Arc<AtomicU64>,
}

impl Outbox {
    fn stale(&self, generation: u64) -> bool {
        self.latest.load(Ordering::SeqCst) != generation
    }
    fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }
}

/// Process jobs until the `Renderer` is dropped. Only the newest queued job is
/// rendered; a job is abandoned as soon as a newer one has been submitted.
/// A panic inside `handle` is reported as `Msg::Error` and the loop goes on.
fn render_loop(
    rx: Receiver<RenderJob>,
    out: Outbox,
    mut handle: impl FnMut(&RenderJob, &mut Option<Cached>, &Outbox),
) {
    let mut cache: Option<Cached> = None;
    while let Ok(mut job) = rx.recv() {
        // Only the newest request matters.
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        if out.stale(job.generation) {
            continue;
        }
        if let Err(error) = guarded(|| handle(&job, &mut cache, &out)) {
            // The cache may be half-updated; start afresh.
            cache = None;
            out.send(Msg::Error {
                generation: job.generation,
                error,
            });
        }
    }
}

fn handle_job(job: &RenderJob, cache: &mut Option<Cached>, out: &Outbox) {
    let g = job.generation;
    let same_file = cache.as_ref().is_some_and(|c| c.path == job.path);
    let hit = same_file
        && cache
            .as_ref()
            .is_some_and(|c| c.develop == job.edit.develop);

    if !hit {
        if !same_file {
            *cache = None;
            send_quick_info(&job.path, g, out);
        }
        if out.stale(g) {
            return;
        }
        match pipeline::decode(&job.path, &job.edit.develop, true) {
            Ok(d) => {
                if !pipeline::is_raw(&job.path) {
                    out.send(Msg::Meta {
                        generation: g,
                        meta: Box::new(d.meta),
                    });
                }
                let linear = pipeline::downscale(&d.linear, PREVIEW_MAX).unwrap_or(d.linear);
                let auto_ev = pipeline::auto_exposure(&linear) - d.baseline_ev;
                *cache = Some(Cached {
                    path: job.path.clone(),
                    develop: job.edit.develop,
                    linear: Arc::new(linear),
                    auto_ev,
                    baseline_ev: d.baseline_ev,
                });
            }
            Err(e) => {
                if !out.stale(g) {
                    out.send(Msg::Error {
                        generation: g,
                        error: format!("{e:#}"),
                    });
                }
                return;
            }
        }
    }
    if out.stale(g) {
        return;
    }
    let Some(c) = cache.as_ref() else {
        return;
    };
    let edit = if job.original {
        EditParams {
            geometry: job.edit.geometry,
            ..Default::default()
        }
    } else {
        job.edit
    };
    let rendered = pipeline::render(&c.linear, &edit, c.baseline_ev);
    let rgb8 = pipeline::to_rgb8(&rendered);
    let histogram = Histogram::from_rgb8(&rgb8);
    let image = ColorImage::from_rgb(
        [rendered.width() as usize, rendered.height() as usize],
        &rgb8,
    );
    out.send(Msg::Preview {
        generation: g,
        image,
        histogram,
        auto_ev: c.auto_ev,
    });
}

/// Metadata and embedded preview: fast, so the UI has something to show at once.
fn send_quick_info(path: &Path, g: u64, out: &Outbox) {
    if !pipeline::is_raw(path) {
        return;
    }
    if let Ok(mut p) = RawProcessor::open(path) {
        out.send(Msg::Meta {
            generation: g,
            meta: Box::new(p.metadata(path)),
        });
        if out.stale(g) {
            return;
        }
        if let Ok(img) = p.thumbnail() {
            let img = if img.width().max(img.height()) > PREVIEW_MAX {
                img.thumbnail(PREVIEW_MAX, PREVIEW_MAX)
            } else {
                img
            };
            out.send(Msg::Embedded {
                generation: g,
                image: color_image(&img),
            });
        }
    }
}

/// Thumbnail for the folder browser; `None` if the file cannot be decoded
/// (including when the decoder panics).
fn make_thumb(path: &Path) -> Option<ColorImage> {
    guarded(|| {
        pipeline::quick_preview(path, THUMB_MAX)
            .ok()
            .map(|i| color_image(&i))
    })
    .ok()
    .flatten()
}

/// Decode thumbnails for `files` on `pool`, one `Msg::Thumb` each, unless the
/// folder generation moves on from `my_gen` (then remaining work is dropped).
pub fn spawn_thumbnails(
    pool: &rayon::ThreadPool,
    folder_gen: Arc<AtomicU64>,
    my_gen: u64,
    files: Vec<PathBuf>,
    tx: Sender<Msg>,
    ctx: egui::Context,
) {
    for path in files {
        let (tx, ctx, fg) = (tx.clone(), ctx.clone(), folder_gen.clone());
        pool.spawn_fifo(move || {
            let current = || fg.load(Ordering::SeqCst) == my_gen;
            if !current() {
                return;
            }
            let image = make_thumb(&path);
            if !current() {
                return;
            }
            let _ = tx.send(Msg::Thumb {
                folder_gen: my_gen,
                path,
                image,
            });
            ctx.request_repaint();
        });
    }
}

pub struct ExportJob {
    pub items: Vec<(PathBuf, EditParams)>,
    pub opts: ExportOptions,
    pub out_dir: PathBuf,
    pub overwrite: bool,
    /// Lens correction to use for every item instead of its own.
    pub lens_for_all: Option<LensTemplate>,
}

/// One photo's lens correction, to carry over to others (see
/// [`crate::params::LensParams::for_photo`]).
pub struct LensTemplate {
    pub lens: crate::params::LensParams,
    /// EXIF lens name of the photo it came from.
    pub lens_name: String,
    /// That photo, which keeps its settings exactly.
    pub source: PathBuf,
}

pub fn spawn_export(job: ExportJob, tx: Sender<Msg>, ctx: egui::Context) {
    std::thread::Builder::new()
        .name("iyr-export".into())
        .spawn(move || run_export(&job, &tx, &ctx))
        .expect("spawn export thread");
}

/// Export every item, reporting progress; always ends with `ExportFinished`.
fn run_export(job: &ExportJob, tx: &Sender<Msg>, ctx: &egui::Context) {
    let send = |msg| {
        let _ = tx.send(msg);
        ctx.request_repaint();
    };
    let total = job.items.len();
    let mut ok = 0;
    let mut last_err = None;
    let mut last_target = None;
    let mut written: HashSet<PathBuf> = HashSet::new();
    for (i, (path, edit)) in job.items.iter().enumerate() {
        let name = crate::metadata::file_name(path);
        send(Msg::ExportProgress {
            done: i,
            total,
            message: format!("Exporting {name}…"),
        });
        let target = export::output_path(path, &job.out_dir, job.opts.format);
        let result = guarded(|| export_one(path, edit, &target, job, &written))
            .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
        match result {
            Ok(()) => {
                ok += 1;
                written.insert(normalize(&target));
                last_target = Some(target);
            }
            Err(e) => last_err = Some(format!("{name}: {e:#}")),
        }
    }
    let message = match (last_err, last_target) {
        (_, _) if total == 0 => "Nothing to export".to_string(),
        (None, Some(t)) if total == 1 => format!("Saved {}", t.display()),
        (None, _) => format!("Exported {ok} images to {}", job.out_dir.display()),
        (Some(e), _) => format!("Exported {ok}/{total}. Last error: {e}"),
    };
    send(Msg::ExportFinished { ok, total, message });
}

/// Absolute, symlink-resolved form of `p` if it exists, else `p` itself.
fn normalize(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn export_one(
    path: &Path,
    edit: &EditParams,
    target: &Path,
    job: &ExportJob,
    written: &HashSet<PathBuf>,
) -> anyhow::Result<()> {
    let norm = normalize(target);
    if norm == normalize(path) {
        anyhow::bail!(
            "{} would overwrite the source image; choose another folder or format",
            target.display()
        );
    }
    if written.contains(&norm) {
        anyhow::bail!(
            "{} was already written by this export (two inputs share a name)",
            target.display()
        );
    }
    export::ensure_writable(target, job.overwrite)?;
    let d = pipeline::decode(path, &edit.develop, false)?;
    let edit = match &job.lens_for_all {
        Some(t) if t.source != path => EditParams {
            lens: t
                .lens
                .for_photo(&t.lens_name, &crate::lens::PhotoLens::from_meta(&d.meta)),
            ..*edit
        },
        _ => *edit,
    };
    let img = pipeline::render(&d.linear, &edit, d.baseline_ev);
    export::write_image(&img, &job.opts, Some(&d.meta), target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::Format;
    use image::{DynamicImage, ImageBuffer, Luma, Rgb, RgbImage, Rgba};
    use std::collections::HashMap;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(60);

    fn ctx() -> egui::Context {
        egui::Context::default()
    }

    fn png(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let p = dir.join(name);
        RgbImage::from_fn(w, h, |x, y| Rgb([(x * 7) as u8, (y * 13) as u8, 128]))
            .save(&p)
            .unwrap();
        p
    }

    fn garbage(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, b"definitely not an image").unwrap();
        p
    }

    fn png_opts() -> ExportOptions {
        ExportOptions {
            format: Format::Png,
            write_exif: false,
            ..Default::default()
        }
    }

    // ---- color_image / guarded -------------------------------------------

    #[test]
    fn color_image_rgb() {
        let img = RgbImage::from_fn(3, 2, |x, y| Rgb([x as u8, y as u8, 200]));
        let c = color_image(&DynamicImage::ImageRgb8(img));
        assert_eq!(c.size, [3, 2]);
        assert_eq!(c.pixels.len(), 6);
        // Row-major: index 1*3+2 is (x=2, y=1).
        assert_eq!(c.pixels[5], egui::Color32::from_rgb(2, 1, 200));
        assert_eq!(c.pixels[0], egui::Color32::from_rgb(0, 0, 200));
    }

    #[test]
    fn color_image_rgba_drops_alpha() {
        let img = ImageBuffer::from_pixel(2, 2, Rgba([10u8, 20, 30, 0]));
        let c = color_image(&DynamicImage::ImageRgba8(img));
        assert_eq!(c.size, [2, 2]);
        assert!(
            c.pixels
                .iter()
                .all(|&p| p == egui::Color32::from_rgb(10, 20, 30))
        );
    }

    #[test]
    fn color_image_gray() {
        let img = ImageBuffer::from_fn(4, 1, |x, _| Luma([(x * 60) as u8]));
        let c = color_image(&DynamicImage::ImageLuma8(img));
        assert_eq!(c.size, [4, 1]);
        assert_eq!(c.pixels[3], egui::Color32::from_rgb(180, 180, 180));
    }

    #[test]
    fn color_image_16_bit() {
        let img: ImageBuffer<Rgb<u16>, Vec<u16>> =
            ImageBuffer::from_fn(3, 1, |x, _| Rgb([[0, 0x8080, 0xffff][x as usize]; 3]));
        let c = color_image(&DynamicImage::ImageRgb16(img));
        assert_eq!(c.pixels[0], egui::Color32::from_rgb(0, 0, 0));
        assert_eq!(c.pixels[1], egui::Color32::from_rgb(128, 128, 128));
        assert_eq!(c.pixels[2], egui::Color32::from_rgb(255, 255, 255));
    }

    #[test]
    fn color_image_1x1() {
        let c = color_image(&DynamicImage::ImageRgb8(RgbImage::from_pixel(
            1,
            1,
            Rgb([1, 2, 3]),
        )));
        assert_eq!(c.size, [1, 1]);
        assert_eq!(c.pixels, vec![egui::Color32::from_rgb(1, 2, 3)]);
    }

    #[test]
    fn guarded_reports_panics() {
        assert_eq!(guarded(|| 42), Ok(42));
        let e = guarded(|| -> u8 { panic!("static boom") }).unwrap_err();
        assert!(e.contains("static boom"), "{e}");
        let n = 7;
        let e = guarded(|| -> u8 { panic!("formatted {n}") }).unwrap_err();
        assert!(e.contains("formatted 7"), "{e}");
        let e = guarded(|| std::panic::panic_any(5u32)).unwrap_err();
        assert!(e.contains("unknown panic"), "{e}");
    }

    // ---- export -----------------------------------------------------------

    /// (done, total, message) per progress update; (ok, total, message) at the end.
    type ExportLog = (Vec<(usize, usize, String)>, (usize, usize, String));

    /// Collect messages up to and including `ExportFinished`.
    fn export_msgs(rx: &Receiver<Msg>) -> ExportLog {
        let mut progress = Vec::new();
        loop {
            match rx.recv_timeout(TIMEOUT).expect("export timed out") {
                Msg::ExportProgress {
                    done,
                    total,
                    message,
                } => progress.push((done, total, message)),
                Msg::ExportFinished { ok, total, message } => {
                    return (progress, (ok, total, message));
                }
                _ => panic!("unexpected message"),
            }
        }
    }

    fn export(items: Vec<(PathBuf, EditParams)>, out_dir: &Path, overwrite: bool) -> ExportLog {
        let (tx, rx) = channel();
        spawn_export(
            ExportJob {
                items,
                opts: png_opts(),
                out_dir: out_dir.to_path_buf(),
                overwrite,
                lens_for_all: None,
            },
            tx,
            ctx(),
        );
        export_msgs(&rx)
    }

    #[test]
    fn export_single_success() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let input = png(src.path(), "one.png", 20, 10);
        let (progress, (ok, total, msg)) =
            export(vec![(input, EditParams::default())], out.path(), false);
        assert_eq!(progress.len(), 1);
        assert_eq!((progress[0].0, progress[0].1), (0, 1));
        assert!(progress[0].2.contains("one.png"), "{}", progress[0].2);
        assert_eq!((ok, total), (1, 1));
        let target = out.path().join("one.png");
        assert!(msg.starts_with("Saved") && msg.contains("one.png"), "{msg}");
        let written = image::open(&target).unwrap();
        assert_eq!((written.width(), written.height()), (20, 10));
    }

    #[test]
    fn export_missing_input() {
        let out = tempfile::tempdir().unwrap();
        let (progress, (ok, total, msg)) = export(
            vec![(out.path().join("nope.png"), EditParams::default())],
            out.path(),
            false,
        );
        assert_eq!(progress.len(), 1);
        assert_eq!((ok, total), (0, 1));
        assert!(
            msg.contains("Last error") && msg.contains("nope.png"),
            "{msg}"
        );
    }

    #[test]
    fn export_existing_output() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let input = png(src.path(), "pic.png", 8, 8);
        let target = out.path().join("pic.png");
        std::fs::write(&target, b"keep me").unwrap();
        let (_, (ok, _, msg)) = export(
            vec![(input.clone(), EditParams::default())],
            out.path(),
            false,
        );
        assert_eq!(ok, 0);
        assert!(msg.contains("already exists"), "{msg}");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
        // With overwrite it is replaced.
        let (_, (ok, _, _)) = export(vec![(input, EditParams::default())], out.path(), true);
        assert_eq!(ok, 1);
        assert_eq!(image::open(&target).unwrap().width(), 8);
    }

    #[test]
    fn export_multiple_items() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut rotated = EditParams::default();
        rotated.geometry.rotate = 1;
        let items = vec![
            (png(src.path(), "a.png", 30, 10), EditParams::default()),
            (src.path().join("missing.png"), EditParams::default()),
            (png(src.path(), "c.png", 30, 10), rotated),
        ];
        let (progress, (ok, total, msg)) = export(items, out.path(), false);
        let dones: Vec<_> = progress.iter().map(|p| (p.0, p.1)).collect();
        assert_eq!(dones, vec![(0, 3), (1, 3), (2, 3)]);
        assert_eq!((ok, total), (2, 3));
        assert!(
            msg.starts_with("Exported 2/3") && msg.contains("missing.png"),
            "{msg}"
        );
        assert_eq!(image::open(out.path().join("a.png")).unwrap().width(), 30);
        assert_eq!(image::open(out.path().join("c.png")).unwrap().width(), 10);
    }

    #[test]
    fn export_lens_for_all() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let flat = |name: &str| {
            let p = src.path().join(name);
            RgbImage::from_pixel(40, 30, Rgb([60, 60, 60]))
                .save(&p)
                .unwrap();
            p
        };
        let (a, b, c) = (flat("a.png"), flat("b.png"), flat("c.png"));
        // `b` has its own edit: a quarter turn, which it keeps.
        let mut turned = EditParams::default();
        turned.geometry.rotate = 1;
        let template = LensTemplate {
            lens: crate::params::LensParams {
                vignetting: 1.0,
                ..Default::default()
            },
            lens_name: String::new(),
            source: a.clone(),
        };
        let (tx, rx) = channel();
        spawn_export(
            ExportJob {
                items: vec![
                    (a, EditParams::default()),
                    (b, turned),
                    (c, EditParams::default()),
                ],
                opts: png_opts(),
                out_dir: out.path().to_path_buf(),
                overwrite: false,
                lens_for_all: Some(template),
            },
            tx,
            ctx(),
        );
        let (_, (ok, _, msg)) = export_msgs(&rx);
        assert_eq!(ok, 3, "{msg}");
        let corner = |n: &str| image::open(out.path().join(n)).unwrap().to_rgb8()[(0, 0)][0];
        let centre = |n: &str| {
            let i = image::open(out.path().join(n)).unwrap().to_rgb8();
            i[(i.width() / 2, i.height() / 2)][0]
        };
        // The source image keeps its own (here: no) lens correction.
        assert_eq!(corner("a.png"), centre("a.png"));
        // The others get the brighter corners, and keep their own edits.
        for n in ["b.png", "c.png"] {
            assert!(
                corner(n) > centre(n) + 10,
                "{n}: {} vs {}",
                corner(n),
                centre(n)
            );
        }
        assert_eq!(image::open(out.path().join("b.png")).unwrap().width(), 30);
    }

    #[test]
    fn export_all_ok_message() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let items = vec![
            (png(src.path(), "a.png", 4, 4), EditParams::default()),
            (png(src.path(), "b.png", 4, 4), EditParams::default()),
        ];
        let (_, (ok, total, msg)) = export(items, out.path(), false);
        assert_eq!((ok, total), (2, 2));
        assert!(msg.starts_with("Exported 2 images"), "{msg}");
    }

    #[test]
    fn export_nothing() {
        let out = tempfile::tempdir().unwrap();
        let (progress, (ok, total, msg)) = export(vec![], out.path(), false);
        assert!(progress.is_empty());
        assert_eq!((ok, total), (0, 0));
        assert_eq!(msg, "Nothing to export");
    }

    #[test]
    fn export_never_overwrites_source() {
        let src = tempfile::tempdir().unwrap();
        let input = png(src.path(), "self.png", 6, 6);
        let before = std::fs::read(&input).unwrap();
        let (_, (ok, _, msg)) = export(
            vec![(input.clone(), EditParams::default())],
            src.path(),
            true,
        );
        assert_eq!(ok, 0);
        assert!(msg.contains("source"), "{msg}");
        assert_eq!(std::fs::read(&input).unwrap(), before);
    }

    #[test]
    fn export_name_collision_within_batch() {
        let src = tempfile::tempdir().unwrap();
        let sub = src.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let out = tempfile::tempdir().unwrap();
        let items = vec![
            (png(src.path(), "x.png", 5, 5), EditParams::default()),
            (png(&sub, "x.png", 9, 9), EditParams::default()),
        ];
        let (_, (ok, total, msg)) = export(items, out.path(), true);
        assert_eq!((ok, total), (1, 2));
        assert!(msg.contains("already written"), "{msg}");
        assert_eq!(image::open(out.path().join("x.png")).unwrap().width(), 5);
    }

    // ---- renderer ---------------------------------------------------------

    fn job(generation: u64, path: &Path) -> RenderJob {
        RenderJob {
            generation,
            path: path.to_path_buf(),
            edit: EditParams::default(),
            original: false,
        }
    }

    /// Wait for the first `Preview` or `Error`, returning everything seen.
    fn until_result(rx: &Receiver<Msg>) -> Vec<Msg> {
        let mut seen = Vec::new();
        loop {
            let m = rx.recv_timeout(TIMEOUT).expect("renderer timed out");
            let done = matches!(m, Msg::Preview { .. } | Msg::Error { .. });
            seen.push(m);
            if done {
                return seen;
            }
        }
    }

    #[test]
    fn renderer_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let p = png(dir.path(), "r.png", 40, 30);
        let (tx, rx) = channel();
        let r = Renderer::spawn(tx, ctx());

        r.submit(job(1, &p));
        let msgs = until_result(&rx);
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Msg::Meta { generation: 1, meta } if meta.width == 40))
        );
        let Some(Msg::Preview {
            generation,
            image,
            histogram,
            auto_ev,
        }) = msgs.last()
        else {
            panic!("expected a preview")
        };
        assert_eq!(*generation, 1);
        assert_eq!(image.size, [40, 30]);
        assert_eq!(histogram.bins[3].iter().sum::<u32>(), 1200);
        assert!(auto_ev.is_finite());

        // Tone-only change: served from the cache (no new Meta), geometry applied.
        let mut j = job(2, &p);
        j.edit.tone.exposure = 1.0;
        j.edit.geometry.rotate = 1;
        r.submit(j);
        let msgs = until_result(&rx);
        assert_eq!(msgs.len(), 1, "cache miss on a tone-only change");
        assert!(
            matches!(&msgs[0], Msg::Preview { generation: 2, image, .. } if image.size == [30, 40])
        );

        // "Original" keeps geometry but drops tone.
        let mut j = job(3, &p);
        j.edit.tone.exposure = 3.0;
        j.edit.geometry.rotate = 1;
        j.original = true;
        r.submit(j);
        let msgs = until_result(&rx);
        assert!(
            matches!(&msgs[0], Msg::Preview { generation: 3, image, .. } if image.size == [30, 40])
        );

        // Missing file → error for that generation; the thread keeps working.
        r.submit(job(4, &dir.path().join("gone.png")));
        let msgs = until_result(&rx);
        match msgs.last() {
            Some(Msg::Error { generation, error }) => {
                assert_eq!(*generation, 4);
                assert!(error.contains("gone.png"), "{error}");
            }
            _ => panic!("expected an error"),
        }
        r.submit(job(5, &p));
        assert!(matches!(
            until_result(&rx).last(),
            Some(Msg::Preview { generation: 5, .. })
        ));
    }

    #[test]
    fn renderer_corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = channel();
        let r = Renderer::spawn(tx, ctx());
        r.submit(job(1, &garbage(dir.path(), "bad.png")));
        assert!(matches!(
            until_result(&rx).last(),
            Some(Msg::Error { generation: 1, .. })
        ));
        r.submit(job(2, &garbage(dir.path(), "bad.ARW")));
        assert!(matches!(
            until_result(&rx).last(),
            Some(Msg::Error { generation: 2, .. })
        ));
    }

    /// Run `render_loop` over pre-queued jobs with `latest` fixed, and return
    /// every message it produced once the queue is exhausted.
    fn run_queued(
        jobs: Vec<RenderJob>,
        latest: u64,
        handle: impl FnMut(&RenderJob, &mut Option<Cached>, &Outbox) + Send + 'static,
    ) -> Vec<Msg> {
        let (jtx, jrx) = channel();
        let (tx, rx) = channel();
        for j in jobs {
            jtx.send(j).unwrap();
        }
        drop(jtx);
        let out = Outbox {
            tx,
            ctx: ctx(),
            latest: Arc::new(AtomicU64::new(latest)),
        };
        std::thread::spawn(move || render_loop(jrx, out, handle))
            .join()
            .unwrap();
        rx.try_iter().collect()
    }

    fn generations(msgs: &[Msg]) -> Vec<u64> {
        msgs.iter()
            .filter_map(|m| match m {
                Msg::Meta { generation, .. }
                | Msg::Embedded { generation, .. }
                | Msg::Preview { generation, .. }
                | Msg::Error { generation, .. } => Some(*generation),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn queued_jobs_render_only_the_latest() {
        let dir = tempfile::tempdir().unwrap();
        let p = png(dir.path(), "q.png", 16, 16);
        let jobs = (1..=5).map(|g| job(g, &p)).collect();
        let msgs = run_queued(jobs, 5, handle_job);
        assert!(generations(&msgs).iter().all(|&g| g == 5));
        let previews = msgs
            .iter()
            .filter(|m| matches!(m, Msg::Preview { .. }))
            .count();
        assert_eq!(previews, 1);
    }

    #[test]
    fn stale_jobs_produce_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = png(dir.path(), "s.png", 16, 16);
        // A newer generation (10) has been announced but not queued yet.
        let msgs = run_queued(vec![job(1, &p), job(2, &p)], 10, handle_job);
        assert!(msgs.is_empty(), "{:?}", generations(&msgs));
        // Stale errors are not reported either.
        let msgs = run_queued(
            vec![job(3, &dir.path().join("missing.png"))],
            10,
            handle_job,
        );
        assert!(msgs.is_empty());
    }

    #[test]
    fn panicking_job_reports_error_and_loop_survives() {
        let dir = tempfile::tempdir().unwrap();
        let p = png(dir.path(), "ok.png", 8, 8);
        let (jtx, jrx) = channel();
        let (tx, rx) = channel();
        let latest = Arc::new(AtomicU64::new(0));
        let out = Outbox {
            tx,
            ctx: ctx(),
            latest: latest.clone(),
        };
        let worker = std::thread::spawn(move || {
            render_loop(jrx, out, |j, cache, out| {
                if j.generation == 1 {
                    // Leave the cache populated to check it gets reset.
                    *cache = Some(Cached {
                        path: j.path.clone(),
                        develop: j.edit.develop,
                        linear: Arc::new(Rgb16Image::new(1, 1)),
                        auto_ev: 0.0,
                        baseline_ev: 0.0,
                    });
                    panic!("job exploded");
                }
                assert!(
                    j.generation != 2 || cache.is_none(),
                    "cache survived a panic"
                );
                handle_job(j, cache, out)
            })
        });
        latest.store(1, Ordering::SeqCst);
        jtx.send(job(1, &p)).unwrap();
        match rx.recv_timeout(TIMEOUT).unwrap() {
            Msg::Error { generation, error } => {
                assert_eq!(generation, 1);
                assert!(error.contains("job exploded"), "{error}");
            }
            _ => panic!("expected an error"),
        }
        latest.store(2, Ordering::SeqCst);
        jtx.send(job(2, &p)).unwrap();
        assert!(matches!(
            until_result(&rx).last(),
            Some(Msg::Preview { generation: 2, .. })
        ));
        drop(jtx);
        worker.join().unwrap();
    }

    #[test]
    fn renderer_raw_sends_quick_info() {
        let Some(raw) = std::env::var_os("IYR_TEST_RAW").map(PathBuf::from) else {
            return;
        };
        let (tx, rx) = channel();
        let r = Renderer::spawn(tx, ctx());
        r.submit(job(1, &raw));
        let msgs = until_result(&rx);
        assert!(matches!(msgs.first(), Some(Msg::Meta { generation: 1, meta }) if meta.is_raw));
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Msg::Embedded { generation: 1, .. }))
        );
        match msgs.last() {
            Some(Msg::Preview {
                generation: 1,
                image,
                ..
            }) => {
                assert!(image.size[0].max(image.size[1]) <= PREVIEW_MAX as usize);
            }
            Some(Msg::Error { error, .. }) => panic!("{error}"),
            _ => panic!("expected a preview"),
        }
    }

    // ---- thumbnails ---------------------------------------------------------

    fn pool(threads: usize) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap()
    }

    #[test]
    fn thumbnails_for_each_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = vec![
            png(dir.path(), "small.png", 20, 10),
            png(dir.path(), "big.png", 600, 300),
            garbage(dir.path(), "corrupt.png"),
            garbage(dir.path(), "corrupt.ARW"),
            dir.path().join("missing.jpg"),
        ];
        if let Some(raw) = std::env::var_os("IYR_TEST_RAW") {
            files.push(PathBuf::from(raw));
        }
        let (tx, rx) = channel();
        let fg = Arc::new(AtomicU64::new(3));
        spawn_thumbnails(&pool(2), fg, 3, files.clone(), tx, ctx());
        let mut got = HashMap::new();
        for _ in 0..files.len() {
            match rx.recv_timeout(TIMEOUT).expect("thumbnail timed out") {
                Msg::Thumb {
                    folder_gen,
                    path,
                    image,
                } => {
                    assert_eq!(folder_gen, 3);
                    assert!(got.insert(path, image).is_none(), "duplicate");
                }
                _ => panic!("unexpected message"),
            }
        }
        assert_eq!(got.len(), files.len());
        let size = |n: &str| got[&dir.path().join(n)].as_ref().map(|i| i.size);
        assert_eq!(size("small.png"), Some([20, 10]));
        assert_eq!(
            size("big.png"),
            Some([THUMB_MAX as usize, THUMB_MAX as usize / 2])
        );
        assert_eq!(size("corrupt.png"), None);
        assert_eq!(size("corrupt.ARW"), None);
        assert_eq!(size("missing.jpg"), None);
        if files.len() > 5 {
            let s = got[&files[5]].as_ref().expect("raw thumbnail").size;
            assert!(s[0].max(s[1]) <= THUMB_MAX as usize && s[0].min(s[1]) > 0);
        }
    }

    #[test]
    fn thumbnails_stale_generation_produces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..4)
            .map(|i| png(dir.path(), &format!("{i}.png"), 10, 10))
            .collect();
        let (tx, rx) = channel();
        // The folder has already moved on to generation 2.
        let fg = Arc::new(AtomicU64::new(2));
        let pool = pool(1);
        spawn_thumbnails(&pool, fg, 1, files, tx, ctx());
        // FIFO on a single thread: once this runs, every thumbnail job has.
        let (done_tx, done_rx) = channel();
        pool.spawn_fifo(move || done_tx.send(()).unwrap());
        done_rx.recv_timeout(TIMEOUT).unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn thumbnails_generation_change_midway_stops_work() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..6)
            .map(|i| png(dir.path(), &format!("{i}.png"), 10, 10))
            .collect();
        let (tx, rx) = channel();
        let fg = Arc::new(AtomicU64::new(1));
        let pool = pool(1);
        // Block the only worker until the generation has changed.
        let (go_tx, go_rx) = channel::<()>();
        pool.spawn_fifo(move || {
            let _ = go_rx.recv_timeout(TIMEOUT);
        });
        spawn_thumbnails(&pool, fg.clone(), 1, files, tx, ctx());
        fg.store(2, Ordering::SeqCst);
        go_tx.send(()).unwrap();
        let (done_tx, done_rx) = channel();
        pool.spawn_fifo(move || done_tx.send(()).unwrap());
        done_rx.recv_timeout(TIMEOUT).unwrap();
        assert!(rx.try_recv().is_err());
    }
}
