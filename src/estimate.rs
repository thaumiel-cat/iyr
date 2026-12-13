//! Guessing how large an export will be, and tuning options to hit a size.
//!
//! Exporting means developing every raw at full resolution, which is far too
//! slow to do just to show a number. Instead a few images are rendered small
//! ("samples"), encoded with the real options, and the byte counts scaled up
//! to the real output size:
//!
//! - When the output is no larger than the sample, the sample is shrunk to
//!   the output size and encoded, which is close to exact.
//! - Otherwise the sample is encoded at two sizes, a power law
//!   `bytes = c · pixels^α` is fitted through the pair, and extrapolated.
//!   Compressed size grows a little slower than the pixel count, as larger
//!   images have more redundancy; α captures that per image and format.
//!
//! Images without a sample are assumed to compress like the sampled ones
//! (bytes per output pixel, averaged), scaled by their own output size.

use std::path::Path;

use anyhow::{Context, Result};
use image::imageops::{self, FilterType};
use rayon::prelude::*;

use crate::export::{self, ExportOptions, QUALITY_RANGE};
use crate::libraw::{RawProcessor, Rgb16Image};
use crate::params::{EditParams, Geometry};
use crate::pipeline;

/// Long edge of sample renders.
pub const SAMPLE_MAX: u32 = 1600;

/// Full-resolution size of `path` as the pipeline develops it (raws are
/// already turned upright), read without decoding the pixels.
pub fn source_dims(path: &Path) -> Result<(u32, u32)> {
    if pipeline::is_raw(path) {
        let m = RawProcessor::open(path)
            .with_context(|| format!("opening {}", path.display()))?
            .metadata(path);
        Ok((m.width, m.height))
    } else {
        image::ImageReader::open(path)
            .and_then(|r| r.with_guessed_format())
            .with_context(|| format!("opening {}", path.display()))?
            .into_dimensions()
            .with_context(|| format!("reading the size of {}", path.display()))
    }
}

/// Size after rotation and crop, as [`pipeline::apply_geometry`] produces.
pub fn edited_dims((w, h): (u32, u32), g: &Geometry) -> (u32, u32) {
    let (w, h) = if g.rotate % 2 == 1 { (h, w) } else { (w, h) };
    if g.has_crop() {
        let (_, _, cw, ch) = pipeline::crop_rect(w, h, g.crop);
        (cw, ch)
    } else {
        (w, h)
    }
}

/// A small render of `path` with `edit` applied, at most [`SAMPLE_MAX`] on
/// the long edge before cropping.
pub fn render_sample(path: &Path, edit: &EditParams) -> Result<Rgb16Image> {
    let d = pipeline::decode(path, &edit.develop, true)?;
    let linear = pipeline::downscale(&d.linear, SAMPLE_MAX).unwrap_or(d.linear);
    Ok(pipeline::render(&linear, edit, d.baseline_ev))
}

/// One image to be exported.
#[derive(Clone, Copy)]
pub struct Item<'a> {
    /// Size after crop and rotation, before the export size limit.
    pub dims: (u32, u32),
    /// A small render of the edited image, if this image was sampled.
    pub sample: Option<&'a Rgb16Image>,
    /// The edited image at full resolution, if it was developed for
    /// calibration (see [`estimate`]).
    pub full: Option<&'a Rgb16Image>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    /// Expected bytes for all images together.
    pub total: f64,
    pub count: usize,
    /// How many images the guess is based on.
    pub sampled: usize,
    /// Whether a full-resolution image corrected the guess.
    pub calibrated: bool,
}

impl Estimate {
    pub fn per_image(&self) -> f64 {
        self.total / self.count.max(1) as f64
    }
}

/// Lowest quality the fitter will choose before it starts shrinking images.
pub const FIT_MIN_QUALITY: u8 = 60;
/// Quality used while shrinking images to meet a target.
pub const FIT_SHRINK_QUALITY: u8 = 80;
/// Smallest long edge the fitter will choose.
pub const FIT_MIN_EDGE: u32 = 320;

fn pixels((w, h): (u32, u32)) -> f64 {
    w as f64 * h as f64
}

fn shrink(img: &Rgb16Image, (w, h): (u32, u32)) -> Rgb16Image {
    imageops::resize(img, w.max(1), h.max(1), FilterType::Triangle)
}

/// Expected bytes for an image that looks like `sample`, exported at `out`.
pub fn estimate_one(sample: &Rgb16Image, out: (u32, u32), opts: &ExportOptions) -> Result<f64> {
    let have = sample.dimensions();
    if pixels(out) <= pixels(have) {
        let img = if out == have {
            sample.clone()
        } else {
            shrink(sample, out)
        };
        return Ok(export::encoded_len(&img, opts)? as f64);
    }
    let big = export::encoded_len(sample, opts)? as f64;
    let half = (have.0.div_ceil(2), have.1.div_ceil(2));
    let small = export::encoded_len(&shrink(sample, half), opts)? as f64;
    let alpha = if small > 0.0 && big > small {
        (big / small).ln() / (pixels(have) / pixels(half)).ln()
    } else {
        1.0
    };
    // Guard against odd pairs (tiny or noisy samples).
    let alpha = alpha.clamp(0.6, 1.05);
    Ok(big * (pixels(out) / pixels(have)).powf(alpha))
}

/// Side of the tiles in a calibration mosaic, in output pixels.
const TILE: u32 = 256;

/// Stand-in for `full` exported at `out` that is cheap to encode: the whole
/// image resized when the output is small, else a 3×3 mosaic of tiles taken
/// across the frame at output scale (so it has the output's detail per pixel).
fn mosaic(full: &Rgb16Image, (ow, oh): (u32, u32)) -> Rgb16Image {
    let (fw, fh) = full.dimensions();
    if (ow, oh) == (fw, fh) && ow * oh <= 9 * TILE * TILE {
        return full.clone();
    }
    if ow < 3 * TILE || oh < 3 * TILE {
        return imageops::resize(full, ow.max(1), oh.max(1), FilterType::Lanczos3);
    }
    let (sx, sy) = (fw as f64 / ow as f64, fh as f64 / oh as f64);
    let mut m = Rgb16Image::new(3 * TILE, 3 * TILE);
    for gy in 0..3 {
        for gx in 0..3 {
            // Tile centred in its cell of the output frame.
            let x0 = (2 * gx + 1) * ow / 6 - TILE / 2;
            let y0 = (2 * gy + 1) * oh / 6 - TILE / 2;
            let fx = ((x0 as f64 * sx) as u32).min(fw - 1);
            let fy = ((y0 as f64 * sy) as u32).min(fh - 1);
            let w = ((TILE as f64 * sx).round() as u32).clamp(1, fw - fx);
            let h = ((TILE as f64 * sy).round() as u32).clamp(1, fh - fy);
            let src = imageops::crop_imm(full, fx, fy, w, h).to_image();
            let tile = if (w, h) == (TILE, TILE) {
                src
            } else {
                imageops::resize(&src, TILE, TILE, FilterType::Lanczos3)
            };
            imageops::replace(&mut m, &tile, (gx * TILE) as i64, (gy * TILE) as i64);
        }
    }
    m
}

/// Expected bytes for `full` exported at `out`, measured on a [`mosaic`].
pub fn measure_full(full: &Rgb16Image, out: (u32, u32), opts: &ExportOptions) -> Result<f64> {
    let m = mosaic(full, out);
    let bytes = export::encoded_len(&m, opts)? as f64;
    Ok(bytes * pixels(out) / pixels(m.dimensions()))
}

/// Expected size of exporting every item with `opts`.
///
/// Samples come from LibRaw's fast half-size decode, which is smoother than a
/// full demosaic, so lossy formats compress them noticeably better than the
/// real thing. Items that carry a `full` render are measured directly, and
/// the ratio between that and their sample's guess corrects every other
/// sample.
///
/// Errors only if no item can be estimated at all (no samples, or every
/// sample failed to encode).
pub fn estimate(items: &[Item], opts: &ExportOptions) -> Result<Estimate> {
    let out = |it: &Item| export::fit_size(it.dims.0, it.dims.1, opts.max_size);
    // (guess from the sample, measured from the full image, output pixels)
    let known: Vec<(Option<f64>, Option<f64>, f64)> = items
        .par_iter()
        .filter(|it| it.sample.is_some() || it.full.is_some())
        .map(|it| {
            let o = out(it);
            let guess = it.sample.map(|s| estimate_one(s, o, opts)).transpose()?;
            let real = it.full.map(|f| measure_full(f, o, opts)).transpose()?;
            Ok((guess, real, pixels(o)))
        })
        .collect::<Result<_>>()?;
    if known.is_empty() {
        anyhow::bail!("nothing to estimate from");
    }
    // Geometric mean of real / guess over items that have both.
    let ratios: Vec<f64> = known
        .iter()
        .filter_map(|&(g, r, _)| Some((r? / g?.max(1.0)).ln()))
        .collect();
    let factor = if ratios.is_empty() {
        1.0
    } else {
        (ratios.iter().sum::<f64>() / ratios.len() as f64)
            .exp()
            .clamp(0.5, 5.0)
    };
    let (bytes, px) = known.iter().fold((0.0, 0.0), |(b, p), &(g, r, px)| {
        (b + r.or(g.map(|g| g * factor)).unwrap_or(0.0), p + px)
    });
    let bytes_per_px = bytes / px.max(1.0);
    let rest: f64 = items
        .iter()
        .filter(|it| it.sample.is_none() && it.full.is_none())
        .map(|it| pixels(out(it)) * bytes_per_px)
        .sum();
    Ok(Estimate {
        total: bytes + rest,
        count: items.len(),
        sampled: known.len(),
        calibrated: !ratios.is_empty(),
    })
}

/// Options chosen to meet a size budget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    pub opts: ExportOptions,
    pub estimate: Estimate,
    /// False if even the smallest settings tried are over budget.
    pub met: bool,
}

/// Choose options so the whole export is at most `budget` bytes, keeping the
/// format and changing as little else as possible:
///
/// 1. For JPEG/AVIF, the highest quality (down to [`FIT_MIN_QUALITY`]) that
///    fits at the current size limit.
/// 2. Otherwise the largest long edge that fits (at [`FIT_SHRINK_QUALITY`]
///    for lossy formats). The current size limit is never exceeded.
///
/// `cancelled` is polled between steps; when it returns true the search stops
/// early with an error.
pub fn fit(
    items: &[Item],
    opts: &ExportOptions,
    budget: f64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Fit> {
    let check = || {
        if cancelled() {
            anyhow::bail!("cancelled")
        }
        Ok(())
    };
    let opts = opts.normalized();
    let fits = |o: &ExportOptions| -> Result<(bool, Estimate)> {
        check()?;
        let e = estimate(items, o)?;
        Ok((e.total <= budget, e))
    };

    if opts.format.has_quality() {
        // Highest quality in [FIT_MIN_QUALITY, 100] that fits.
        let with_q = |q| ExportOptions { quality: q, ..opts };
        let (ok, e) = fits(&with_q(FIT_MIN_QUALITY))?;
        if ok {
            let (mut lo, mut hi, mut best) = (FIT_MIN_QUALITY, *QUALITY_RANGE.end(), e);
            // Invariant: `lo` fits; everything above `hi` does not.
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                let (ok, e) = fits(&with_q(mid))?;
                if ok {
                    (lo, best) = (mid, e);
                } else {
                    hi = mid - 1;
                }
            }
            return Ok(Fit {
                opts: with_q(lo),
                estimate: best,
                met: true,
            });
        }
    }

    // Shrink. Search the long edge in steps of 16 px.
    let base = ExportOptions {
        quality: if opts.format.has_quality() {
            FIT_SHRINK_QUALITY.min(opts.quality.max(FIT_MIN_QUALITY))
        } else {
            opts.quality
        },
        ..opts
    };
    let longest = items
        .iter()
        .map(|it| it.dims.0.max(it.dims.1))
        .max()
        .unwrap_or(0);
    let ceiling = opts.max_size.map_or(longest, |m| m.min(longest));
    let with_edge = |e: u32| ExportOptions {
        max_size: Some(e),
        ..base
    };
    // Already within budget at the current limit (lossless formats only, as
    // lossy ones failed above at a lower quality): nothing to change.
    let (ok, e) = fits(&base)?;
    if ok {
        return Ok(Fit {
            opts: base,
            estimate: e,
            met: true,
        });
    }
    const STEP: u32 = 16;
    let lo_unit = FIT_MIN_EDGE.div_ceil(STEP).min(ceiling / STEP).max(1);
    let hi_unit = (ceiling / STEP).max(lo_unit);
    let (ok, e) = fits(&with_edge(lo_unit * STEP))?;
    if !ok {
        return Ok(Fit {
            opts: with_edge(lo_unit * STEP),
            estimate: e,
            met: false,
        });
    }
    let (mut lo, mut hi, mut best) = (lo_unit, hi_unit, e);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let (ok, e) = fits(&with_edge(mid * STEP))?;
        if ok {
            (lo, best) = (mid, e);
        } else {
            hi = mid - 1;
        }
    }
    Ok(Fit {
        opts: with_edge(lo * STEP),
        estimate: best,
        met: true,
    })
}

/// "4.2 MB", "830 KB", "1.3 GB" (decimal units, as file managers show).
pub fn human_bytes(b: f64) -> String {
    let b = b.max(0.0);
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} KB", b / 1e3)
    } else {
        format!("{b:.0} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::Format;
    use image::{ImageBuffer, Rgb};

    /// Smooth gradient with a little deterministic texture, like a photo.
    fn photo(w: u32, h: u32) -> Rgb16Image {
        ImageBuffer::from_fn(w, h, |x, y| {
            let n = ((x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)) >> 7) & 0x0fff;
            let r = (x * 60_000 / w.max(1)) as u16;
            let g = (y * 60_000 / h.max(1)) as u16;
            Rgb([
                r.saturating_add(n as u16),
                g.saturating_add(n as u16),
                30_000,
            ])
        })
    }

    fn opts(format: Format) -> ExportOptions {
        ExportOptions {
            format,
            sixteen_bit: false,
            ..Default::default()
        }
    }

    #[test]
    fn exact_when_output_is_sample_size() {
        let img = photo(300, 200);
        let o = opts(Format::Jpg);
        let real = export::encoded_len(&img, &o).unwrap() as f64;
        assert_eq!(estimate_one(&img, (300, 200), &o).unwrap(), real);
    }

    #[test]
    fn extrapolation_is_in_the_right_ballpark() {
        let full = photo(1600, 1000);
        let sample = shrink(&full, (400, 250));
        for f in [Format::Jpg, Format::Png, Format::Webp] {
            let o = opts(f);
            let real = export::encoded_len(&full, &o).unwrap() as f64;
            let guess = estimate_one(&sample, (1600, 1000), &o).unwrap();
            let ratio = guess / real;
            assert!((0.5..2.0).contains(&ratio), "{f:?}: {guess} vs {real}");
        }
    }

    #[test]
    fn tiff_extrapolation_is_near_exact() {
        let full = photo(800, 600);
        let sample = shrink(&full, (200, 150));
        let o = opts(Format::Tiff);
        let real = export::encoded_len(&full, &o).unwrap() as f64;
        let guess = estimate_one(&sample, (800, 600), &o).unwrap();
        assert!((guess / real - 1.0).abs() < 0.05, "{guess} vs {real}");
    }

    #[test]
    fn unsampled_items_scale_with_pixels() {
        let s = photo(200, 100);
        let o = opts(Format::Tiff);
        let one = estimate(
            &[Item {
                dims: (200, 100),
                sample: Some(&s),
                full: None,
            }],
            &o,
        )
        .unwrap();
        let three = estimate(
            &[
                Item {
                    dims: (200, 100),
                    sample: Some(&s),
                    full: None,
                },
                Item {
                    dims: (200, 100),
                    sample: None,
                    full: None,
                },
                Item {
                    dims: (400, 200),
                    sample: None,
                    full: None,
                },
            ],
            &o,
        )
        .unwrap();
        assert_eq!((three.count, three.sampled), (3, 1));
        let ratio = three.total / one.total;
        assert!((ratio - 6.0).abs() < 0.1, "{ratio}");
    }

    #[test]
    fn size_limit_shrinks_estimate() {
        let s = photo(400, 300);
        let items = [Item {
            dims: (4000, 3000),
            sample: Some(&s),
            full: None,
        }];
        let big = estimate(&items, &opts(Format::Jpg)).unwrap();
        let small = estimate(
            &items,
            &ExportOptions {
                max_size: Some(1000),
                ..opts(Format::Jpg)
            },
        )
        .unwrap();
        assert!(small.total < big.total / 4.0, "{small:?} {big:?}");
    }

    #[test]
    fn no_samples_is_an_error() {
        let items = [Item {
            dims: (10, 10),
            sample: None,
            full: None,
        }];
        assert!(estimate(&items, &opts(Format::Jpg)).is_err());
    }

    fn items(s: &Rgb16Image) -> Vec<Item<'_>> {
        (0..4)
            .map(|i| Item {
                dims: (2400, 1600),
                sample: (i % 2 == 0).then_some(s),
                full: None,
            })
            .collect()
    }

    #[test]
    fn fit_lowers_quality_first() {
        let s = photo(600, 400);
        let items = items(&s);
        let o = ExportOptions {
            quality: 100,
            ..opts(Format::Jpg)
        };
        let at = |q| {
            estimate(&items, &ExportOptions { quality: q, ..o })
                .unwrap()
                .total
        };
        let budget = (at(75) + at(76)) / 2.0;
        let f = fit(&items, &o, budget, &|| false).unwrap();
        assert!(f.met);
        assert_eq!(f.opts.max_size, None);
        assert_eq!(f.opts.quality, 75);
        assert!(f.estimate.total <= budget);
    }

    #[test]
    fn fit_shrinks_when_quality_is_not_enough() {
        let s = photo(600, 400);
        let items = items(&s);
        let o = opts(Format::Jpg);
        let floor = estimate(
            &items,
            &ExportOptions {
                quality: FIT_MIN_QUALITY,
                ..o
            },
        )
        .unwrap()
        .total;
        let f = fit(&items, &o, floor / 3.0, &|| false).unwrap();
        assert!(f.met);
        assert_eq!(f.opts.quality, FIT_SHRINK_QUALITY);
        let edge = f.opts.max_size.unwrap();
        assert!((FIT_MIN_EDGE..2400).contains(&edge), "{edge}");
        assert_eq!(edge % 16, 0);
        assert!(f.estimate.total <= floor / 3.0);
    }

    #[test]
    fn fit_lossless_only_shrinks() {
        let s = photo(600, 400);
        let items = items(&s);
        let o = opts(Format::Png);
        let full = estimate(&items, &o).unwrap().total;
        let f = fit(&items, &o, full / 2.0, &|| false).unwrap();
        assert!(f.met);
        assert!(f.opts.max_size.unwrap() < 2400);
        // A generous budget changes nothing.
        let f = fit(&items, &o, full * 2.0, &|| false).unwrap();
        assert_eq!(f.opts, o);
    }

    #[test]
    fn fit_never_raises_the_size_limit() {
        let s = photo(600, 400);
        let items = items(&s);
        let o = ExportOptions {
            max_size: Some(1000),
            ..opts(Format::Png)
        };
        let f = fit(&items, &o, f64::MAX, &|| false).unwrap();
        assert_eq!(f.opts.max_size, Some(1000));
    }

    #[test]
    fn fit_reports_impossible_budget() {
        let s = photo(600, 400);
        let items = items(&s);
        let f = fit(&items, &opts(Format::Tiff), 10.0, &|| false).unwrap();
        assert!(!f.met);
        assert_eq!(f.opts.max_size, Some(FIT_MIN_EDGE));
    }

    #[test]
    fn fit_can_be_cancelled() {
        let s = photo(100, 100);
        let items = items(&s);
        assert!(fit(&items, &opts(Format::Jpg), 1.0, &|| true).is_err());
    }

    #[test]
    fn edited_dims_follow_geometry() {
        let g = Geometry {
            rotate: 1,
            crop: [0.1, 0.0, 0.1, 0.0],
            ..Default::default()
        };
        assert_eq!(edited_dims((600, 400), &g), (320, 600));
        let img = pipeline::apply_geometry(&photo(600, 400), &g);
        assert_eq!(img.dimensions(), (320, 600));
    }

    /// Compare guesses with real full-resolution exports of the images in
    /// `$IYR_ESTIMATE_DIR` (slow; run by hand with `--ignored --nocapture`).
    #[test]
    #[ignore]
    fn accuracy_on_real_images() {
        let Ok(dir) = std::env::var("IYR_ESTIMATE_DIR") else {
            return;
        };
        let files: Vec<_> = pipeline::list_images(Path::new(&dir))
            .unwrap()
            .into_iter()
            .take(4)
            .collect();
        let edit = EditParams::default();
        let samples: Vec<_> = files
            .iter()
            .map(|f| render_sample(f, &edit).unwrap())
            .collect();
        let fulls: Vec<_> = files
            .iter()
            .map(|f| pipeline::process_full(f, &edit).unwrap().0)
            .collect();
        for (i, f) in files.iter().enumerate() {
            let src = source_dims(f).unwrap();
            assert_eq!(src, fulls[i].dimensions(), "{}", f.display());
        }
        let cases = [
            (Format::Jpg, 90, None),
            (Format::Jpg, 70, None),
            (Format::Jpg, 90, Some(2048)),
            (Format::Png, 90, None),
            (Format::Webp, 90, None),
            (Format::Avif, 60, Some(2048)),
        ];
        for (format, quality, max_size) in cases {
            let o = ExportOptions {
                format,
                quality,
                max_size,
                sixteen_bit: false,
                ..Default::default()
            };
            // Real: resize as write_image does, then encode.
            let real: f64 = fulls
                .iter()
                .map(|img| {
                    let (w, h) = export::fit_size(img.width(), img.height(), max_size);
                    let img = if (w, h) == img.dimensions() {
                        img.clone()
                    } else {
                        imageops::resize(img, w, h, FilterType::Lanczos3)
                    };
                    export::encoded_len(&img, &o).unwrap() as f64
                })
                .sum();
            // Guess from two of the four samples, as the app does for big strips.
            let items: Vec<_> = files
                .iter()
                .enumerate()
                .map(|(i, f)| Item {
                    dims: source_dims(f).unwrap(),
                    sample: (i % 2 == 0).then_some(&samples[i]),
                    full: (i == 0).then_some(&fulls[0]),
                })
                .collect();
            let guess = estimate(&items, &o).unwrap().total;
            let uncal: Vec<_> = items.iter().map(|it| Item { full: None, ..*it }).collect();
            let raw_guess = estimate(&uncal, &o).unwrap().total;
            println!(
                "{format:?} q{quality} {max_size:?}: real {} guess {} ({:+.0}%), uncalibrated {:+.0}%",
                human_bytes(real),
                human_bytes(guess),
                (guess / real - 1.0) * 100.0,
                (raw_guess / real - 1.0) * 100.0
            );
        }
    }

    #[test]
    fn human_bytes_units() {
        assert_eq!(human_bytes(512.0), "512 B");
        assert_eq!(human_bytes(830_000.0), "830 KB");
        assert_eq!(human_bytes(4_200_000.0), "4.2 MB");
        assert_eq!(human_bytes(1_300_000_000.0), "1.3 GB");
    }
}
