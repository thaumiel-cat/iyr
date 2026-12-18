//! Background thread that estimates export sizes and fits options to a budget.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use image::imageops::{self, FilterType};
use rayon::prelude::*;

use super::worker::Msg;
use crate::estimate::{self, Estimate, Fit, Item};
use crate::export::{ExportOptions, Format};
use crate::libraw::Rgb16Image;
use crate::params::EditParams;

/// Images rendered small to base a guess on.
const SAMPLES: usize = 6;
/// AVIF encodes slowly, so it gets fewer and smaller samples.
const AVIF_SAMPLES: usize = 3;
const AVIF_SAMPLE_MAX: u32 = 800;
/// Sample renders kept between jobs.
const SAMPLE_CACHE: usize = 32;

pub struct SizeJob {
    pub generation: u64,
    pub items: Vec<(PathBuf, EditParams)>,
    /// Item to develop at full size for calibration (the one on screen).
    pub calibrate: usize,
    pub opts: ExportOptions,
    /// Fit the options to this many bytes in total.
    pub budget: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
pub struct SizeResult {
    pub estimate: Estimate,
    pub fit: Option<Fit>,
    /// More precise results are still being worked out.
    pub provisional: bool,
    /// Images whose size could not be read; left out of the estimate.
    pub unreadable: usize,
}

pub struct Estimator {
    jobs: Sender<SizeJob>,
    latest: Arc<AtomicU64>,
}

impl Estimator {
    pub fn spawn(msgs: Sender<Msg>, ctx: egui::Context) -> Self {
        let (jobs, rx) = channel();
        let latest = Arc::new(AtomicU64::new(0));
        let mut worker = Worker {
            tx: msgs,
            ctx,
            latest: latest.clone(),
            dims: HashMap::new(),
            samples: Vec::new(),
            full: None,
        };
        std::thread::Builder::new()
            .name("iyr-estimate".into())
            .spawn(move || worker.run(rx))
            .expect("spawn estimate thread");
        Estimator { jobs, latest }
    }

    pub fn submit(&self, job: SizeJob) {
        self.latest.store(job.generation, Ordering::SeqCst);
        let _ = self.jobs.send(job);
    }

    /// Abandon any job in progress.
    pub fn cancel(&self) {
        self.latest.fetch_add(1, Ordering::SeqCst);
    }
}

type Key = (PathBuf, EditParams);

struct Worker {
    tx: Sender<Msg>,
    ctx: egui::Context,
    latest: Arc<AtomicU64>,
    /// Full-size dimensions (before edits) by file.
    dims: HashMap<PathBuf, Option<(u32, u32)>>,
    samples: Vec<(Key, Arc<Rgb16Image>)>,
    full: Option<(Key, Arc<Rgb16Image>)>,
}

impl Worker {
    fn run(&mut self, rx: Receiver<SizeJob>) {
        while let Ok(mut job) = rx.recv() {
            while let Ok(newer) = rx.try_recv() {
                job = newer;
            }
            if self.stale(job.generation) {
                continue;
            }
            let g = job.generation;
            let result = super::worker::guarded(|| self.handle(&job))
                .and_then(|r| r)
                .err();
            if let Some(error) = result
                && !self.stale(g)
            {
                // A failed job may leave a half-built cache entry behind.
                self.full = None;
                self.send(Msg::SizeError {
                    generation: g,
                    error,
                });
            }
        }
    }

    fn stale(&self, generation: u64) -> bool {
        self.latest.load(Ordering::SeqCst) != generation
    }

    fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }

    fn progress(&self, g: u64, message: impl Into<String>) {
        self.send(Msg::SizeProgress {
            generation: g,
            message: message.into(),
        });
    }

    /// `Err` for a real failure; `Ok` also when abandoned as stale.
    fn handle(&mut self, job: &SizeJob) -> Result<(), String> {
        let g = job.generation;
        let n = job.items.len();
        if n == 0 {
            return Err("nothing to export".into());
        }

        // Sizes of every image (cheap: headers only), in parallel.
        let missing: Vec<PathBuf> = job
            .items
            .iter()
            .map(|(p, _)| p)
            .filter(|p| !self.dims.contains_key(*p))
            .cloned()
            .collect();
        if !missing.is_empty() {
            self.progress(g, format!("Reading {} image sizes…", missing.len()));
            let found: Vec<_> = missing
                .into_par_iter()
                .map(|p| {
                    let d = estimate::source_dims(&p).ok();
                    (p, d)
                })
                .collect();
            self.dims.extend(found);
        }
        if self.stale(g) {
            return Ok(());
        }

        // Samples spread evenly over the list, always including the
        // calibration image.
        let avif = job.opts.format == Format::Avif;
        let k = if avif { AVIF_SAMPLES } else { SAMPLES }.min(n);
        let calibrate = job.calibrate.min(n - 1);
        let mut picks: Vec<usize> = (0..k).map(|i| (i * n + n / 2) / k).collect();
        if !picks.contains(&calibrate) {
            picks[0] = calibrate;
        }
        let todo: Vec<Key> = picks
            .iter()
            .map(|&i| job.items[i].clone())
            .filter(|key| self.sample(key).is_none())
            .collect();
        if !todo.is_empty() {
            self.progress(g, format!("Rendering {} samples…", todo.len()));
            let stale = || self.stale(g);
            let made: Vec<(Key, Arc<Rgb16Image>)> = todo
                .into_par_iter()
                .filter_map(|key| {
                    if stale() {
                        return None;
                    }
                    let img = estimate::render_sample(&key.0, &key.1).ok()?;
                    Some((key, Arc::new(img)))
                })
                .collect();
            for m in made {
                self.samples.push(m);
            }
            let extra = self.samples.len().saturating_sub(SAMPLE_CACHE);
            self.samples.drain(..extra);
        }
        if self.stale(g) {
            return Ok(());
        }

        // AVIF samples are shrunk further to keep encoding quick.
        let shrunk: HashMap<usize, Arc<Rgb16Image>> = picks
            .iter()
            .filter_map(|&i| {
                let s = self.sample(&job.items[i])?;
                let (w, h) = s.dimensions();
                let s = if avif && w.max(h) > AVIF_SAMPLE_MAX {
                    let (nw, nh) = crate::export::fit_size(w, h, Some(AVIF_SAMPLE_MAX));
                    Arc::new(imageops::resize(&*s, nw, nh, FilterType::Triangle))
                } else {
                    s
                };
                Some((i, s))
            })
            .collect();

        let calibrated = self
            .full
            .as_ref()
            .filter(|(key, _)| *key == job.items[calibrate])
            .map(|(_, f)| f.clone());

        let unreadable = job
            .items
            .iter()
            .filter(|(p, _)| self.dims.get(p).copied().flatten().is_none())
            .count();
        let run = |me: &Self, full: Option<&Rgb16Image>| -> Result<SizeResult, String> {
            let items = me.items(job, &shrunk, calibrate, full);
            let estimate = estimate::estimate(&items, &job.opts).map_err(|e| format!("{e:#}"))?;
            Ok(SizeResult {
                estimate,
                fit: None,
                provisional: true,
                unreadable,
            })
        };

        // Quick guess first, unless the calibration image is already known.
        if calibrated.is_none() {
            let r = run(self, None)?;
            if self.stale(g) {
                return Ok(());
            }
            self.send(Msg::SizeEstimate {
                generation: g,
                result: r,
            });
            self.progress(g, "Checking one image at full size…");
        }

        // Develop the calibration image at full resolution.
        let full = match calibrated {
            Some(f) => Some(f),
            None => {
                let key = &job.items[calibrate];
                match crate::pipeline::process_full(&key.0, &key.1) {
                    Ok((img, _)) => {
                        let img = Arc::new(img);
                        self.full = Some((key.clone(), img.clone()));
                        Some(img)
                    }
                    // Not fatal: keep the quick guess.
                    Err(_) => None,
                }
            }
        };
        if self.stale(g) {
            return Ok(());
        }

        let mut result = run(self, full.as_deref())?;
        if let Some(budget) = job.budget {
            self.progress(g, "Finding settings that fit…");
            let items = self.items(job, &shrunk, calibrate, full.as_deref());
            let stale = || self.stale(g);
            match estimate::fit(&items, &job.opts, budget, &stale) {
                Ok(f) => {
                    result.estimate = f.estimate;
                    result.fit = Some(f);
                }
                Err(_) if self.stale(g) => return Ok(()),
                Err(e) => return Err(format!("{e:#}")),
            }
        }
        result.provisional = false;
        if !self.stale(g) {
            self.send(Msg::SizeEstimate {
                generation: g,
                result,
            });
        }
        Ok(())
    }

    fn sample(&self, key: &Key) -> Option<Arc<Rgb16Image>> {
        self.samples
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, s)| s.clone())
    }

    /// Estimator items for the readable images of `job`.
    fn items<'a>(
        &self,
        job: &SizeJob,
        samples: &'a HashMap<usize, Arc<Rgb16Image>>,
        calibrate: usize,
        full: Option<&'a Rgb16Image>,
    ) -> Vec<Item<'a>> {
        job.items
            .iter()
            .enumerate()
            .filter_map(|(i, (path, edit))| {
                let dims = self.dims.get(path).copied().flatten()?;
                Some(Item {
                    dims: estimate::edited_dims(dims, &edit.geometry),
                    sample: samples.get(&i).map(|s| &**s),
                    full: full.filter(|_| i == calibrate),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::Format;
    use image::{Rgb, RgbImage};
    use std::path::Path;
    use std::time::Duration;

    fn photo(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let p = dir.join(name);
        RgbImage::from_fn(w, h, |x, y| {
            let n = ((x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)) >> 9) & 31;
            Rgb([
                (x * 200 / w) as u8 + n as u8,
                (y * 200 / h) as u8 + n as u8,
                90,
            ])
        })
        .save(&p)
        .unwrap();
        p
    }

    /// Run one job to completion: (last result, progress messages seen).
    fn run(job: SizeJob) -> Result<SizeResult, String> {
        let (tx, rx) = channel();
        let est = Estimator::spawn(tx, egui::Context::default());
        est.submit(job);
        loop {
            match rx.recv_timeout(Duration::from_secs(60)).expect("timed out") {
                Msg::SizeEstimate { result, .. } if !result.provisional => return Ok(result),
                Msg::SizeError { error, .. } => return Err(error),
                _ => {}
            }
        }
    }

    fn job(items: Vec<(PathBuf, EditParams)>, opts: ExportOptions, budget: Option<f64>) -> SizeJob {
        SizeJob {
            generation: 1,
            items,
            calibrate: 0,
            opts,
            budget,
        }
    }

    #[test]
    fn estimates_a_strip_close_to_real_export() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..8)
            .map(|i| photo(dir.path(), &format!("{i}.png"), 900 + i * 40, 600))
            .collect();
        let opts = ExportOptions {
            format: Format::Jpg,
            quality: 85,
            ..Default::default()
        };
        let items: Vec<_> = files
            .iter()
            .map(|f| (f.clone(), EditParams::default()))
            .collect();
        let r = run(job(items, opts, None)).unwrap();
        assert_eq!(r.estimate.count, 8);
        assert_eq!(r.estimate.sampled, SAMPLES);
        assert!(r.estimate.calibrated);
        assert_eq!(r.unreadable, 0);
        let real: u64 = files
            .iter()
            .map(|f| {
                let (img, _) = crate::pipeline::process_full(f, &EditParams::default()).unwrap();
                crate::export::encoded_len(&img, &opts).unwrap()
            })
            .sum();
        let ratio = r.estimate.total / real as f64;
        assert!(
            (0.8..1.25).contains(&ratio),
            "guess {} real {real}",
            r.estimate.total
        );
    }

    #[test]
    fn unreadable_files_are_counted_separately() {
        let dir = tempfile::tempdir().unwrap();
        let good = photo(dir.path(), "good.png", 300, 200);
        let bad = dir.path().join("bad.png");
        std::fs::write(&bad, b"not an image").unwrap();
        let items = vec![(good, EditParams::default()), (bad, EditParams::default())];
        let r = run(job(items, ExportOptions::default(), None)).unwrap();
        assert_eq!((r.estimate.count, r.unreadable), (1, 1));
    }

    #[test]
    fn fit_job_returns_options_within_budget() {
        let dir = tempfile::tempdir().unwrap();
        let items: Vec<_> = (0..3)
            .map(|i| {
                let f = photo(dir.path(), &format!("{i}.png"), 1200, 800);
                (f, EditParams::default())
            })
            .collect();
        let opts = ExportOptions {
            quality: 100,
            ..Default::default()
        };
        let full = run(job(items.clone(), opts, None)).unwrap().estimate.total;
        let r = run(job(items, opts, Some(full / 2.0))).unwrap();
        let f = r.fit.expect("fit result");
        assert!(f.met);
        assert!(f.opts.quality < 100);
        assert!(r.estimate.total <= full / 2.0);
    }

    #[test]
    fn empty_job_is_an_error() {
        assert!(run(job(Vec::new(), ExportOptions::default(), None)).is_err());
    }
}

#[cfg(test)]
mod timing {
    use super::*;
    use std::time::{Duration, Instant};

    /// How long estimates and fits take on `$IYR_ESTIMATE_DIR` (run by hand
    /// with `--release --ignored --nocapture`).
    #[test]
    #[ignore]
    fn timings_on_real_folder() {
        let Ok(dir) = std::env::var("IYR_ESTIMATE_DIR") else {
            return;
        };
        let items: Vec<_> = crate::pipeline::list_images(std::path::Path::new(&dir))
            .unwrap()
            .into_iter()
            .map(|f| (f, EditParams::default()))
            .collect();
        let (tx, rx) = channel();
        let est = Estimator::spawn(tx, egui::Context::default());
        let mut generation = 0;
        let mut go = |opts: ExportOptions, budget: Option<f64>, label: &str| {
            generation += 1;
            let t = Instant::now();
            est.submit(SizeJob {
                generation,
                items: items.clone(),
                calibrate: 0,
                opts,
                budget,
            });
            let mut first = None;
            loop {
                match rx.recv_timeout(Duration::from_secs(300)).unwrap() {
                    Msg::SizeEstimate { result, .. } if result.provisional => {
                        first = Some(t.elapsed());
                    }
                    Msg::SizeEstimate { result, .. } => {
                        let fit = result.fit.map(|f| {
                            format!(
                                " -> q{} {:?} met={}",
                                f.opts.quality, f.opts.max_size, f.met
                            )
                        });
                        println!(
                            "{label}: first {:?}, final {:?}: {} for {}{}",
                            first,
                            t.elapsed(),
                            crate::estimate::human_bytes(result.estimate.total),
                            result.estimate.count,
                            fit.unwrap_or_default()
                        );
                        return;
                    }
                    Msg::SizeError { error, .. } => panic!("{error}"),
                    _ => {}
                }
            }
        };
        let jpg = ExportOptions::default();
        go(jpg, None, "jpeg cold");
        go(ExportOptions { quality: 80, ..jpg }, None, "jpeg q80 warm");
        go(jpg, Some(100e6), "jpeg fit 100 MB");
        go(jpg, Some(20e6), "jpeg fit 20 MB");
        let avif = ExportOptions {
            format: Format::Avif,
            quality: 70,
            ..jpg
        };
        go(avif, None, "avif");
        go(avif, Some(30e6), "avif fit 30 MB");
        let png = ExportOptions {
            format: Format::Png,
            sixteen_bit: false,
            ..jpg
        };
        go(png, Some(500e6), "png fit 500 MB");
    }
}
