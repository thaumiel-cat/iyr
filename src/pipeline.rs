//! Image processing: decode (LibRaw or `image`), then geometry and tone in linear light.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use image::imageops::{self, FilterType};
use rayon::prelude::*;

use crate::libraw::{RawProcessor, Rgb16Image};
use crate::metadata::RawMetadata;
use crate::params::{DevelopParams, EditParams, Geometry, LensParams, Perspective, ToneParams};

pub const RAW_EXTENSIONS: &[&str] = &[
    "3fr", "ari", "arw", "bay", "cr2", "cr3", "crw", "cap", "dcr", "dcs", "dng", "drf", "eip",
    "erf", "fff", "iiq", "k25", "kdc", "mdc", "mef", "mos", "mrw", "nef", "nrw", "orf", "pef",
    "ptx", "raf", "raw", "rw2", "rwl", "rwz", "sr2", "srf", "srw", "x3f",
];
pub const PLAIN_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "tif", "tiff", "webp", "avif"];

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

pub fn is_raw(path: &Path) -> bool {
    RAW_EXTENSIONS.contains(&ext_lower(path).as_str())
}

pub fn is_supported(path: &Path) -> bool {
    let e = ext_lower(path);
    RAW_EXTENSIONS.contains(&e.as_str()) || PLAIN_EXTENSIONS.contains(&e.as_str())
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.as_encoded_bytes().starts_with(b"."))
}

/// Supported images in a folder (not recursive), sorted by name.
///
/// Hidden files (names starting with `.`, e.g. macOS `._IMG.ARW` AppleDouble
/// files) are skipped: they are never real images and would only fail to decode.
pub fn list_images(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| !is_hidden(p) && is_supported(p) && p.is_file())
        .collect();
    files.sort();
    Ok(files)
}

/// Raw files are developed without LibRaw's auto-brightening; like darktable we
/// add a fixed exposure boost so that "Exposure 0" looks like a normal photo.
pub const RAW_BASELINE_EV: f32 = 0.7;

/// A decoded image in linear-light sRGB primaries.
pub struct Decoded {
    pub linear: Rgb16Image,
    pub meta: RawMetadata,
    /// Exposure added on top of the user's setting.
    pub baseline_ev: f32,
}

/// Decode a file. `preview` uses LibRaw's half-size mode (≈4× faster).
pub fn decode(path: &Path, dev: &DevelopParams, preview: bool) -> Result<Decoded> {
    if is_raw(path) {
        let mut p =
            RawProcessor::open(path).with_context(|| format!("opening {}", path.display()))?;
        let meta = p.metadata(path);
        let linear = p.develop(dev, preview)?;
        Ok(Decoded {
            linear,
            meta,
            baseline_ev: RAW_BASELINE_EV,
        })
    } else {
        let img = open_plain(path)?;
        let meta = RawMetadata::for_plain_image(path, img.width(), img.height());
        let mut linear = img.into_rgb16();
        let lut = srgb_to_linear_lut();
        linear.par_iter_mut().for_each(|v| *v = lut[*v as usize]);
        Ok(Decoded {
            linear,
            meta,
            baseline_ev: 0.0,
        })
    }
}

/// Decode a non-raw image. The format is sniffed from the content, so a PNG
/// saved as `.jpg` still opens; the extension is only a fallback.
fn open_plain(path: &Path) -> Result<image::DynamicImage> {
    image::ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .with_context(|| format!("opening {}", path.display()))?
        .decode()
        .with_context(|| format!("decoding {}", path.display()))
}

/// Embedded preview of a raw, or a downscaled copy of a plain image.
/// The longest edge is at most `max_size` (but never below 1 pixel).
pub fn quick_preview(path: &Path, max_size: u32) -> Result<image::DynamicImage> {
    let max_size = max_size.max(1);
    let img = if is_raw(path) {
        RawProcessor::open(path)
            .with_context(|| format!("opening {}", path.display()))?
            .thumbnail()?
    } else {
        open_plain(path)?
    };
    Ok(if img.width().max(img.height()) > max_size {
        img.thumbnail(max_size, max_size)
    } else {
        img
    })
}

/// Shrink so the longest edge is `max_size` (at least 1 pixel; `max_size == 0`
/// is treated as 1). `None` if the image already fits.
pub fn downscale(img: &Rgb16Image, max_size: u32) -> Option<Rgb16Image> {
    let max_size = max_size.max(1);
    let (w, h) = img.dimensions();
    let long = w.max(h);
    if long <= max_size {
        return None;
    }
    let s = max_size as f64 / long as f64;
    let (nw, nh) = (
        ((w as f64 * s).round() as u32).max(1),
        ((h as f64 * s).round() as u32).max(1),
    );
    Some(imageops::resize(img, nw, nh, FilterType::Triangle))
}

/// Largest crop inset per edge, as a fraction of the size (matches the UI slider).
pub const MAX_CROP: f32 = crate::params::MAX_CROP;

/// A crop inset made safe: non-finite → 0, then clamped to `0..=MAX_CROP`.
fn sanitize_inset(c: f32) -> f32 {
    if c.is_finite() {
        c.clamp(0.0, MAX_CROP)
    } else {
        0.0
    }
}

/// Start and length of the kept span of `len` pixels, with fractional insets
/// `a` (start) and `b` (end). Always in bounds and at least 1 pixel for `len > 0`.
fn crop_span(len: u32, a: f32, b: f32) -> (u32, u32) {
    if len == 0 {
        return (0, 0);
    }
    let lf = len as f64;
    let start = ((sanitize_inset(a) as f64 * lf).round() as u32).min(len - 1);
    let cut = ((sanitize_inset(b) as f64 * lf).round() as u32).min(len);
    let end = (len - cut).clamp(start + 1, len);
    (start, end - start)
}

/// Pixel rectangle `(x, y, width, height)` that `crop` (left, top, right,
/// bottom insets) selects from a `w`×`h` image. Hostile values (negative, NaN,
/// infinite, sums ≥ 1) are clamped; the result is never empty for a non-empty
/// image and always lies inside it.
pub fn crop_rect(w: u32, h: u32, crop: [f32; 4]) -> (u32, u32, u32, u32) {
    let [l, t, r, b] = crop;
    let (x, cw) = crop_span(w, l, r);
    let (y, ch) = crop_span(h, t, b);
    (x, y, cw, ch)
}

/// Rotate / flip. `None` when there is nothing to do.
fn orient(img: &Rgb16Image, g: &Geometry) -> Option<Rgb16Image> {
    let mut out = match g.rotate % 4 {
        1 => Some(imageops::rotate90(img)),
        2 => Some(imageops::rotate180(img)),
        3 => Some(imageops::rotate270(img)),
        _ => None,
    };
    if g.flip_horizontal {
        let mut o = out.unwrap_or_else(|| img.clone());
        imageops::flip_horizontal_in_place(&mut o);
        out = Some(o);
    }
    out
}

/// Crop as in [`crop_rect`]. `None` when nothing is cut.
fn crop_image(img: &Rgb16Image, g: &Geometry) -> Option<Rgb16Image> {
    // `has_crop` is false for all-zero/negative/NaN insets, which sanitise to 0.
    if !g.has_crop() {
        return None;
    }
    let (w, h) = img.dimensions();
    let rect = crop_rect(w, h, g.crop);
    if rect == (0, 0, w, h) {
        return None;
    }
    let (x, y, cw, ch) = rect;
    Some(imageops::crop_imm(img, x, y, cw, ch).to_image())
}

/// Rotate / flip / crop. `rotate` is taken modulo 4; crop insets are sanitised
/// as in [`crop_rect`]. ([`render`] does the same in two steps, with the lens
/// corrections in between.)
#[cfg(test)]
pub fn apply_geometry(img: &Rgb16Image, g: &Geometry) -> Rgb16Image {
    let oriented = orient(img, g);
    let base = oriented.as_ref().unwrap_or(img);
    match crop_image(base, g) {
        Some(c) => c,
        None => oriented.unwrap_or_else(|| img.clone()),
    }
}

/// Strength of the radial term at the slider's ends. Must stay below 1/3 so
/// the mapping `r·(1 + k·r²)` is monotonic out to the corners (r = 1).
const MAX_DISTORTION_K: f64 = 0.25;
/// Stops of brightening in the corners at the vignetting slider's ends.
const MAX_VIGNETTING_STOPS: f64 = 1.0;
/// Relative channel scale at the fringe sliders' ends (0.2%: about 7 px in
/// the corners of a 24 MP image).
const MAX_CA: f64 = 0.002;
/// Camera tilt at the perspective sliders' ends.
const MAX_PERSPECTIVE_DEG: f64 = 30.0;
/// Focal length assumed for perspective, in half-diagonals (about 26 mm on
/// full frame). Only changes how strong a given slider value is.
const PERSPECTIVE_FOCAL: f64 = 1.2;
/// Most a profile may brighten a pixel (4 stops), against extrapolated
/// nonsense. A few lenses need nearly that in their extreme corners wide open.
const MAX_VIGNETTING_GAIN: f64 = 16.0;

/// Every lens and perspective correction as one mapping. Coordinates are in
/// half-diagonals of the image, centred, y down. An output pixel at `p`
/// (after the fill-the-frame scale) samples green at [`Warp::green`]`(p)`;
/// red and blue are scaled from there ([`Warp::red_blue`]); the result is
/// multiplied by [`Warp::gain`].
struct Warp {
    /// Projective map `(x, y, 1) → H·(x, y, 1)`, for perspective.
    persp: Option<[[f64; 3]; 3]>,
    /// cos, sin of the straightening angle.
    rot: Option<(f64, f64)>,
    /// Profile distortion and its Hugin scale.
    radial: Option<(crate::lens::Radial, f64)>,
    /// Manual radial coefficient.
    k: f64,
    /// Profile TCA and its Hugin scale.
    tca: Option<(crate::lens::Tca, f64)>,
    /// Manual red / blue scales.
    ca: (f64, f64),
    /// Profile vignetting, its scale and its amount.
    vig: Option<(crate::lens::Vignetting, f64, f64)>,
    /// Manual vignetting, stops at r = 1 (output corners).
    vig_stops: f64,
}

impl Warp {
    /// `None` when every correction is off.
    fn new(lens: &LensParams, persp: &Perspective) -> Option<Self> {
        let lens = lens.sanitized();
        let persp = persp.sanitized();
        let p = lens.profile.map(|p| (crate::lens::db().lens(p.lens), p));
        let radial = p.and_then(|(l, p)| {
            p.distortion
                .then(|| l.radial_at(p.focal).map(|r| (r, l.hugin_scale(p.crop))))?
        });
        let tca = p.and_then(|(l, p)| {
            p.tca
                .then(|| l.tca_at(p.focal).map(|t| (t, l.hugin_scale(p.crop))))?
        });
        let vig = p.and_then(|(l, p)| {
            p.vignetting.then(|| {
                l.vignetting_at(p.focal, p.aperture)
                    .map(|v| (v, l.vignetting_scale(p.crop), p.vignetting_amount as f64))
            })?
        });
        let (v, h) = (persp.vertical as f64, persp.horizontal as f64);
        let w = Self {
            persp: (v != 0.0 || h != 0.0).then(|| homography(v, h)),
            rot: (persp.straighten != 0.0).then(|| {
                let a = (persp.straighten as f64).to_radians();
                (a.cos(), a.sin())
            }),
            radial,
            k: -(lens.distortion as f64) * MAX_DISTORTION_K,
            tca,
            ca: (
                1.0 - lens.ca_red as f64 * MAX_CA,
                1.0 - lens.ca_blue as f64 * MAX_CA,
            ),
            vig,
            vig_stops: lens.vignetting as f64 * MAX_VIGNETTING_STOPS,
        };
        let identity = w.persp.is_none()
            && w.rot.is_none()
            && w.radial.is_none()
            && w.k == 0.0
            && w.tca.is_none()
            && w.ca == (1.0, 1.0)
            && w.vig.is_none()
            && w.vig_stops == 0.0;
        (!identity).then_some(w)
    }

    /// Where the green channel of output point `(x, y)` comes from. `None`
    /// for a point perspective puts behind the camera.
    fn green(&self, mut x: f64, mut y: f64) -> Option<(f64, f64)> {
        if let Some(m) = &self.persp {
            let z = m[2][0] * x + m[2][1] * y + m[2][2];
            if z <= 1e-6 {
                return None;
            }
            (x, y) = (
                (m[0][0] * x + m[0][1] * y + m[0][2]) / z,
                (m[1][0] * x + m[1][1] * y + m[1][2]) / z,
            );
        }
        if let Some((c, s)) = self.rot {
            (x, y) = (c * x + s * y, -s * x + c * y);
        }
        let r = x.hypot(y);
        let mut g = 1.0 + self.k * r * r;
        if let Some((rad, rho)) = &self.radial {
            g *= rad.eval(r * rho);
        }
        Some((x * g, y * g))
    }

    /// Scales from the green source position `(x, y)` to red's and blue's.
    fn red_blue(&self, x: f64, y: f64) -> (f64, f64) {
        let (mut red, mut blue) = self.ca;
        if let Some((t, rho)) = &self.tca {
            let r = x.hypot(y) * rho;
            red *= t.red(r);
            blue *= t.blue(r);
        }
        (red, blue)
    }

    /// Brightness factor for the green source position `(x, y)` of output
    /// point `(ox, oy)` (unscaled: 1 at the frame's corners).
    fn gain(&self, x: f64, y: f64, ox: f64, oy: f64) -> f64 {
        let mut gain = 1.0;
        if let Some((v, scale, amount)) = &self.vig {
            // The amount scales the correction in stops; the cap applies to
            // the result.
            let c = v.eval(x.hypot(y) * scale).max(1.0 / MAX_VIGNETTING_GAIN);
            gain = c.powf(-amount).min(MAX_VIGNETTING_GAIN);
        }
        if self.vig_stops != 0.0 {
            gain *= (self.vig_stops * (ox * ox + oy * oy)).exp2();
        }
        gain
    }

    /// Largest scale `s` for which the output frame `±hx × ±hy`, scaled by
    /// `s`, maps inside the source frame. The images of the scaled frames are
    /// nested (the map is one-to-one), so containment is monotonic in `s` and
    /// a bisection over the border finds it.
    fn fill_scale(&self, hx: f64, hy: f64) -> f64 {
        const N: usize = 256;
        if self.persp.is_none() && self.rot.is_none() && self.radial.is_none() && self.k == 0.0 {
            return 1.0;
        }
        let fits = |s: f64| {
            let inside = |px: f64, py: f64| {
                self.green(px * s, py * s).is_some_and(|(x, y)| {
                    x.abs() <= hx * (1.0 + 1e-9) && y.abs() <= hy * (1.0 + 1e-9)
                })
            };
            (0..=N).all(|i| {
                let t = i as f64 / N as f64 * 2.0 - 1.0;
                inside(t * hx, hy)
                    && inside(t * hx, -hy)
                    && inside(hx, t * hy)
                    && inside(-hx, t * hy)
            })
        };
        let (mut lo, mut hi) = (0.0, 1.0);
        while fits(hi) {
            lo = hi;
            hi *= 2.0;
            if hi > 64.0 {
                return lo;
            }
        }
        for _ in 0..40 {
            let mid = (lo + hi) / 2.0;
            if fits(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        if lo > 0.0 { lo } else { 1.0 }
    }
}

/// Perspective as a projective map from output to source: the camera is
/// tilted (about the horizontal axis, by `v`) and panned (about the vertical
/// axis, by `h`), each -1..1 of [`MAX_PERSPECTIVE_DEG`], and the result is
/// recentred so the middle stays in the middle.
fn homography(v: f64, h: f64) -> [[f64; 3]; 3] {
    let f = PERSPECTIVE_FOCAL;
    // Positive `v` widens the top: points at the top (y < 0) land further
    // from the camera (larger z), so they sample a narrower part of the
    // source. Likewise `h` and the right side.
    let (a, b) = (
        -(v * MAX_PERSPECTIVE_DEG).to_radians(),
        -(h * MAX_PERSPECTIVE_DEG).to_radians(),
    );
    let (ca, sa, cb, sb) = (a.cos(), a.sin(), b.cos(), b.sin());
    // R = Rx(a)·Ry(b), applied to the ray (x, y, f).
    let r = [
        [cb, 0.0, sb],
        [sa * sb, ca, -sa * cb],
        [-ca * sb, sa, ca * cb],
    ];
    // Source point = f·(R·d).xy / (R·d).z with d = (x, y, f), minus where
    // the centre lands. As a matrix on (x, y, 1):
    let (cx, cy) = (f * r[0][2] / r[2][2], f * r[1][2] / r[2][2]);
    let row = |i: usize| [r[i][0], r[i][1], r[i][2] * f];
    let (r0, r1, r2) = (row(0), row(1), row(2));
    [
        std::array::from_fn(|j| f * r0[j] - cx * r2[j]),
        std::array::from_fn(|j| f * r1[j] - cy * r2[j]),
        r2,
    ]
}

/// Lens corrections (distortion, TCA, vignetting; from a lensfun profile
/// and/or the manual sliders) and perspective / straightening, in one pass,
/// scaled to fill the frame so the size is unchanged. Works in normalised
/// coordinates, so a preview and the full-size image match. Returns `None`
/// when there is nothing to do.
pub fn apply_lens(img: &Rgb16Image, lens: &LensParams, persp: &Perspective) -> Option<Rgb16Image> {
    let (w, h) = img.dimensions();
    if w < 2 || h < 2 {
        return None;
    }
    let warp = Warp::new(lens, persp)?;
    let (wf, hf) = (w as f64, h as f64);
    let half_diag = wf.hypot(hf) / 2.0;
    let s = warp.fill_scale(wf / 2.0 / half_diag, hf / 2.0 / half_diag);
    let src = img.as_raw();
    let (cx, cy) = (wf / 2.0, hf / 2.0);
    let (wu, hu) = (w as usize, h as usize);
    // Bilinear sample of channel `c` at a normalised position, clamped to
    // the edge.
    let sample = |c: usize, x: f64, y: f64| {
        let sx = (x * half_diag + cx - 0.5).clamp(0.0, wf - 1.0);
        let sy = (y * half_diag + cy - 0.5).clamp(0.0, hf - 1.0);
        let (x0, y0) = (sx as usize, sy as usize);
        let (x1, y1) = ((x0 + 1).min(wu - 1), (y0 + 1).min(hu - 1));
        let (fx, fy) = (sx - x0 as f64, sy - y0 as f64);
        let at = |xx: usize, yy: usize| src[(yy * wu + xx) * 3 + c] as f64;
        let top = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
        let bot = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
        top * (1.0 - fy) + bot * fy
    };
    let mut out = Rgb16Image::new(w, h);
    out.par_chunks_mut(wu * 3).enumerate().for_each(|(y, row)| {
        let oy = (y as f64 + 0.5 - cy) / half_diag;
        for (x, d) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let ox = (x as f64 + 0.5 - cx) / half_diag;
            // Behind the camera can't happen inside the fill scale; the
            // centre is a safe stand-in.
            let (gx, gy) = warp.green(ox * s, oy * s).unwrap_or((0.0, 0.0));
            let (red, blue) = warp.red_blue(gx, gy);
            let gain = warp.gain(gx, gy, ox, oy);
            let v = [
                sample(0, gx * red, gy * red),
                sample(1, gx, gy),
                sample(2, gx * blue, gy * blue),
            ];
            for (o, v) in d.iter_mut().zip(v) {
                *o = (v * gain).round().clamp(0.0, 65535.0) as u16;
            }
        }
    });
    Some(out)
}

fn srgb_to_linear_lut() -> &'static [u16] {
    static LUT: OnceLock<Vec<u16>> = OnceLock::new();
    LUT.get_or_init(|| {
        (0..=65535u32)
            .map(|i| {
                let v = i as f32 / 65535.0;
                let l = if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                };
                (l * 65535.0).round() as u16
            })
            .collect()
    })
}

const ENC_LUT_SIZE: usize = 1 << 16;

fn linear_to_srgb_lut() -> &'static [u16] {
    static LUT: OnceLock<Vec<u16>> = OnceLock::new();
    LUT.get_or_init(|| {
        (0..ENC_LUT_SIZE)
            .map(|i| {
                let l = i as f32 / (ENC_LUT_SIZE - 1) as f32;
                let v = if l <= 0.003_130_8 {
                    l * 12.92
                } else {
                    1.055 * l.powf(1.0 / 2.4) - 0.055
                };
                (v * 65535.0).round() as u16
            })
            .collect()
    })
}

#[inline]
fn encode(l: f32) -> u16 {
    let lut = linear_to_srgb_lut();
    lut[(l.clamp(0.0, 1.0) * (ENC_LUT_SIZE - 1) as f32 + 0.5) as usize]
}

#[inline]
fn luma(r: f32, g: f32, b: f32) -> f32 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Tone curve on perceptual lightness `l` (≈ L^(1/2.2)).
#[inline]
fn tone_curve(l: f32, t: &ToneParams) -> f32 {
    // Blacks: positive lifts, negative crushes.
    let bp = -t.blacks * 0.08;
    let mut l = if bp >= 0.0 {
        ((l - bp) / (1.0 - bp)).max(0.0)
    } else {
        bp.abs() + l * (1.0 + bp)
    };
    let c = l.clamp(0.0, 1.0);
    l += t.shadows * 0.6 * c * (1.0 - c) * (1.0 - c);
    l += t.highlights * 0.6 * c * c * (1.0 - c);
    let c = l.clamp(0.0, 1.0);
    l += t.contrast * c * (1.0 - c) * (2.0 * c - 1.0);
    l.max(0.0)
}

/// Largest exposure change (stops) `apply_tone` honours. Beyond ±16 EV every
/// 16-bit value is already black or clipped, and float overflow would follow.
pub const MAX_EXPOSURE: f32 = 16.0;

/// Tone parameters made safe: non-finite values become 0 (neutral), exposure
/// is clamped to `±MAX_EXPOSURE` and every other slider to `-1..=1`, the
/// range the UI offers and the curve maths is designed (and monotonic) for.
pub fn sanitize_tone(t: &ToneParams) -> ToneParams {
    fn s(v: f32, lim: f32) -> f32 {
        if v.is_finite() {
            v.clamp(-lim, lim)
        } else {
            0.0
        }
    }
    ToneParams {
        exposure: s(t.exposure, MAX_EXPOSURE),
        contrast: s(t.contrast, 1.0),
        highlights: s(t.highlights, 1.0),
        shadows: s(t.shadows, 1.0),
        blacks: s(t.blacks, 1.0),
        saturation: s(t.saturation, 1.0),
        vibrance: s(t.vibrance, 1.0),
        temperature: s(t.temperature, 1.0),
        tint: s(t.tint, 1.0),
    }
}

/// Linear 16-bit in → display-referred (sRGB-encoded) 16-bit out.
/// Parameters are passed through [`sanitize_tone`] first.
pub fn apply_tone(img: &Rgb16Image, t: &ToneParams) -> Rgb16Image {
    let t = &sanitize_tone(t);
    let (w, h) = img.dimensions();
    let mut out = Rgb16Image::new(w, h);
    if w == 0 || h == 0 {
        return out;
    }
    let gain = 2f32.powf(t.exposure) / 65535.0;
    let wr = 2f32.powf(t.temperature * 0.5) * 2f32.powf(t.tint * 0.15);
    let wg = 2f32.powf(-t.tint * 0.3);
    let wb = 2f32.powf(-t.temperature * 0.5) * 2f32.powf(t.tint * 0.15);
    // Keep overall brightness when shifting white balance.
    let norm = 1.0 / luma(wr, wg, wb);
    let (wr, wg, wb) = (wr * norm * gain, wg * norm * gain, wb * norm * gain);
    let curve = t.contrast != 0.0 || t.highlights != 0.0 || t.shadows != 0.0 || t.blacks != 0.0;
    let color = t.saturation != 0.0 || t.vibrance != 0.0;

    out.par_chunks_mut(w as usize * 3)
        .zip(img.par_chunks(w as usize * 3))
        .for_each(|(dst, src)| {
            for (d, s) in dst
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<3>().0)
            {
                let mut r = s[0] as f32 * wr;
                let mut g = s[1] as f32 * wg;
                let mut b = s[2] as f32 * wb;
                if curve {
                    let y = luma(r, g, b);
                    if y > 1e-7 {
                        let l = y.powf(1.0 / 2.2);
                        let k = tone_curve(l, t).powf(2.2) / y;
                        r *= k;
                        g *= k;
                        b *= k;
                    } else {
                        // (Near-)black has no hue to preserve: map it through
                        // the curve as neutral grey, so lifted blacks don't
                        // leave pure-black pixels behind (a visible jump).
                        let v = tone_curve(0.0, t).powf(2.2);
                        (r, g, b) = (v, v, v);
                    }
                }
                if color {
                    let y = luma(r, g, b);
                    let mx = r.max(g).max(b);
                    let mn = r.min(g).min(b);
                    let sat = if mx > 1e-7 { (mx - mn) / mx } else { 0.0 };
                    let f = ((1.0 + t.saturation) * (1.0 + t.vibrance * (1.0 - sat))).max(0.0);
                    r = y + (r - y) * f;
                    g = y + (g - y) * f;
                    b = y + (b - y) * f;
                }
                d[0] = encode(r);
                d[1] = encode(g);
                d[2] = encode(b);
            }
        });
    out
}

/// Full edit: lens correction, geometry, then tone.
pub fn render(linear: &Rgb16Image, edit: &EditParams, baseline_ev: f32) -> Rgb16Image {
    // Quarter turns and mirroring first, so perspective works in the
    // orientation shown; the lens corrections are radial, so the order
    // doesn't matter to them. Crop last.
    let g = &edit.geometry;
    let oriented = orient(linear, g);
    let base = oriented.as_ref().unwrap_or(linear);
    let corrected = apply_lens(base, &edit.lens, &edit.perspective);
    let base = corrected.as_ref().unwrap_or(base);
    let cropped = crop_image(base, g);
    let geo = cropped.as_ref().unwrap_or(base);
    let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
    let tone = ToneParams {
        exposure: finite(edit.tone.exposure) + finite(baseline_ev),
        ..edit.tone
    };
    apply_tone(geo, &tone)
}

/// Suggested exposure (stops) to bring the image to a pleasing mid-grey.
/// Always finite and within `-4..=5`; 0 for an empty image.
pub fn auto_exposure(linear: &Rgb16Image) -> f32 {
    let px = linear.as_raw();
    let n = px.len() / 3;
    let step = (n / 200_000).max(1);
    let mut lum: Vec<f32> = (0..n)
        .step_by(step)
        .map(|i| luma(px[i * 3] as f32, px[i * 3 + 1] as f32, px[i * 3 + 2] as f32) / 65535.0)
        .collect();
    if lum.is_empty() {
        return 0.0;
    }
    let mean_log = lum.iter().map(|&y| (y.max(1e-5)).ln()).sum::<f32>() / lum.len() as f32;
    let geomean = mean_log.exp();
    lum.sort_by(f32::total_cmp);
    let p99 = lum[(lum.len() as f32 * 0.99) as usize].max(1e-5);
    let ev_mid = (0.16 / geomean).log2();
    let ev_hi = (1.0 / p99).log2() + 0.5;
    (ev_mid.min(ev_hi)).clamp(-4.0, 5.0)
}

/// Run the whole pipeline at full resolution, as used for export.
pub fn process_full(path: &Path, edit: &EditParams) -> Result<(Rgb16Image, RawMetadata)> {
    let d = decode(path, &edit.develop, false)?;
    Ok((render(&d.linear, edit, d.baseline_ev), d.meta))
}

pub struct Histogram {
    /// R, G, B, luma; 256 bins each.
    pub bins: [[u32; 256]; 4],
}

impl Histogram {
    pub fn from_rgb8(px: &[u8]) -> Self {
        let mut bins = [[0u32; 256]; 4];
        for p in px.as_chunks::<3>().0 {
            bins[0][p[0] as usize] += 1;
            bins[1][p[1] as usize] += 1;
            bins[2][p[2] as usize] += 1;
            let y = (54 * p[0] as u32 + 183 * p[1] as u32 + 19 * p[2] as u32) >> 8;
            bins[3][y.min(255) as usize] += 1;
        }
        Histogram { bins }
    }
}

pub fn to_rgb8(img: &Rgb16Image) -> Vec<u8> {
    img.as_raw().par_iter().map(|&v| (v >> 8) as u8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_tone_is_plain_srgb_encode() {
        let img = Rgb16Image::from_fn(16, 4, |x, y| {
            let v = (x * 4000 + y * 100) as u16;
            image::Rgb([v, v / 2, v / 3])
        });
        let out = apply_tone(&img, &ToneParams::default());
        for (o, i) in out.as_raw().iter().zip(img.as_raw()) {
            assert!((*o as i32 - encode(*i as f32 / 65535.0) as i32).abs() <= 1);
        }
    }

    #[test]
    fn exposure_brightens() {
        let img = Rgb16Image::from_pixel(4, 4, image::Rgb([5000, 5000, 5000]));
        let t = ToneParams {
            exposure: 1.0,
            ..Default::default()
        };
        assert!(
            apply_tone(&img, &t).get_pixel(0, 0)[0]
                > apply_tone(&img, &ToneParams::default()).get_pixel(0, 0)[0]
        );
    }

    #[test]
    fn tone_curve_identity_and_monotonic() {
        let t = ToneParams::default();
        for i in 0..=100 {
            let l = i as f32 / 100.0;
            assert!((tone_curve(l, &t) - l).abs() < 1e-6);
        }
        let t = ToneParams {
            contrast: 1.0,
            shadows: 1.0,
            highlights: -1.0,
            blacks: 1.0,
            ..Default::default()
        };
        let mut prev = -1.0;
        for i in 0..=100 {
            let v = tone_curve(i as f32 / 100.0, &t);
            assert!(v >= prev, "not monotonic at {i}");
            prev = v;
        }
    }

    #[test]
    fn geometry_rotate_and_crop() {
        let img = Rgb16Image::new(100, 50);
        let g = Geometry {
            rotate: 1,
            flip_horizontal: false,
            crop: [0.1, 0.0, 0.1, 0.4],
        };
        // 100×50 rotated → 50×100, then 80% × 60%.
        assert_eq!(apply_geometry(&img, &g).dimensions(), (40, 60));
    }

    #[test]
    fn histogram_counts_every_pixel() {
        let px = vec![10u8; 3 * 1000];
        let h = Histogram::from_rgb8(&px);
        for bins in &h.bins {
            assert_eq!(bins.iter().sum::<u32>(), 1000);
        }
    }

    // ---------------------------------------------------------------- helpers

    fn px(img: &Rgb16Image, x: u32, y: u32) -> [u16; 3] {
        img.get_pixel(x, y).0
    }

    /// Tone one pixel.
    fn tone1(p: [u16; 3], t: &ToneParams) -> [u16; 3] {
        let img = Rgb16Image::from_pixel(1, 1, image::Rgb(p));
        px(&apply_tone(&img, t), 0, 0)
    }

    fn tone(f: impl FnOnce(&mut ToneParams)) -> ToneParams {
        let mut t = ToneParams::default();
        f(&mut t);
        t
    }

    fn geo(rotate: u8, flip: bool, crop: [f32; 4]) -> Geometry {
        Geometry {
            rotate,
            flip_horizontal: flip,
            crop,
        }
    }

    /// Pixel (x, y) encodes its coordinates, so geometry can be checked exactly.
    fn coord_img(w: u32, h: u32) -> Rgb16Image {
        Rgb16Image::from_fn(w, h, |x, y| image::Rgb([x as u16, y as u16, 7]))
    }

    fn all_sliders(v: f32) -> ToneParams {
        ToneParams {
            exposure: v,
            contrast: v,
            highlights: v,
            shadows: v,
            blacks: v,
            saturation: v,
            vibrance: v,
            temperature: v,
            tint: v,
        }
    }

    // ------------------------------------------------------ extension checks

    #[test]
    fn raw_extension_case_insensitive() {
        for p in [
            "a.ARW",
            "a.arw",
            "a.ArW",
            "/x/y/z.NEF",
            "dir.d/img.cr3",
            "a.json.dng",
        ] {
            assert!(is_raw(Path::new(p)), "{p}");
            assert!(is_supported(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn plain_extensions_supported_not_raw() {
        for p in [
            "a.jpg", "a.JPEG", "b.Png", "c.tif", "c.TIFF", "d.webp", "e.AVIF",
        ] {
            assert!(!is_raw(Path::new(p)), "{p}");
            assert!(is_supported(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn unsupported_and_odd_names() {
        for p in [
            "",
            "arw",
            ".arw",
            ".ARW",
            "a.",
            "a.gif",
            "a.bmp",
            "a.heic",
            "a.txt",
            "a.ARW.iyr.json",
            "a.jpg.iyr.json",
            "a.arw~",
            "a. arw",
            "/",
        ] {
            assert!(!is_raw(Path::new(p)), "{p:?}");
            assert!(!is_supported(Path::new(p)), "{p:?}");
        }
    }

    #[test]
    fn extension_lists_lowercase_unique_and_disjoint() {
        let mut all: Vec<&str> = RAW_EXTENSIONS
            .iter()
            .chain(PLAIN_EXTENSIONS)
            .copied()
            .collect();
        for e in &all {
            assert_eq!(*e, e.to_lowercase());
            let upper = format!("x.{}", e.to_uppercase());
            assert!(is_supported(Path::new(&upper)));
            assert_eq!(is_raw(Path::new(&upper)), RAW_EXTENSIONS.contains(e));
        }
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n, "duplicate extension");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let p = Path::new(OsStr::from_bytes(b"/tmp/\xff\xfe.ARW"));
        assert!(is_raw(p) && is_supported(p));
        let p = Path::new(OsStr::from_bytes(b"/tmp/\xff.jpg"));
        assert!(!is_raw(p) && is_supported(p));
        let p = Path::new(OsStr::from_bytes(b"/tmp/a.\xffarw"));
        assert!(!is_raw(p) && !is_supported(p));
    }

    // ------------------------------------------------------------ list_images

    fn touch(p: &Path) {
        std::fs::write(p, b"x").unwrap();
    }

    #[test]
    fn list_images_empty_dir() {
        let d = tempfile::tempdir().unwrap();
        assert!(list_images(d.path()).unwrap().is_empty());
    }

    #[test]
    fn list_images_missing_dir_errors() {
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("nope");
        let err = list_images(&missing).unwrap_err();
        assert!(format!("{err:#}").contains("nope"), "{err:#}");
    }

    #[test]
    fn list_images_on_a_file_errors() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.jpg");
        touch(&f);
        assert!(list_images(&f).is_err());
    }

    #[test]
    fn list_images_filters_and_sorts() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        for n in [
            "c.png",
            "b.jpg",
            "A.ARW",
            "A.ARW.iyr.json",
            "notes.txt",
            "noext",
            ".hidden.jpg",
            "._A.ARW",
            "z.NEF",
        ] {
            touch(&p.join(n));
        }
        std::fs::create_dir(p.join("sub.jpg")).unwrap();
        std::fs::create_dir(p.join("sub")).unwrap();
        touch(&p.join("sub/inner.jpg"));
        let got: Vec<String> = list_images(p)
            .unwrap()
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        // Byte order: uppercase sorts before lowercase.
        assert_eq!(got, ["A.ARW", "b.jpg", "c.png", "z.NEF"]);
        for f in list_images(p).unwrap() {
            assert_eq!(f.parent(), Some(p));
        }
    }

    #[cfg(unix)]
    #[test]
    fn list_images_follows_file_symlinks_skips_dangling() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        touch(&p.join("real.jpg"));
        std::os::unix::fs::symlink(p.join("real.jpg"), p.join("link.jpg")).unwrap();
        std::os::unix::fs::symlink(p.join("gone.jpg"), p.join("dangling.jpg")).unwrap();
        let got = list_images(p).unwrap();
        assert_eq!(got, [p.join("link.jpg"), p.join("real.jpg")]);
    }

    // ------------------------------------------------- decode / quick_preview

    fn lin(v8: u8) -> u16 {
        srgb_to_linear_lut()[v8 as usize * 257]
    }

    #[test]
    fn decode_png8_linearises() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.png");
        image::RgbImage::from_fn(3, 2, |x, y| {
            image::Rgb([(x * 100) as u8, (y * 255) as u8, 128])
        })
        .save(&f)
        .unwrap();
        let dec = decode(&f, &DevelopParams::default(), false).unwrap();
        assert_eq!(dec.linear.dimensions(), (3, 2));
        assert_eq!(dec.baseline_ev, 0.0);
        assert_eq!((dec.meta.width, dec.meta.height), (3, 2));
        assert_eq!(px(&dec.linear, 0, 0), [0, 0, lin(128)]);
        assert_eq!(px(&dec.linear, 2, 1), [lin(200), 65535, lin(128)]);
        // sRGB 128 ≈ 21.6 % linear.
        assert!((lin(128) as f32 / 65535.0 - 0.2158).abs() < 0.001);
        // `preview` makes no difference for plain images.
        let dec2 = decode(&f, &DevelopParams::default(), true).unwrap();
        assert_eq!(dec2.linear, dec.linear);
    }

    #[test]
    fn decode_png16_keeps_precision() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.png");
        let img = image::ImageBuffer::<image::Rgb<u16>, _>::from_fn(2, 1, |x, _| {
            image::Rgb([60000 + x as u16, 65535, 0])
        });
        img.save(&f).unwrap();
        let dec = decode(&f, &DevelopParams::default(), false).unwrap();
        let lut = srgb_to_linear_lut();
        assert_eq!(px(&dec.linear, 0, 0), [lut[60000], 65535, 0]);
        assert_eq!(px(&dec.linear, 1, 0), [lut[60001], 65535, 0]);
        assert!(lut[60001] > lut[60000]);
    }

    #[test]
    fn decode_grayscale_and_rgba() {
        let d = tempfile::tempdir().unwrap();
        let g = d.path().join("g.png");
        image::GrayImage::from_pixel(2, 2, image::Luma([77]))
            .save(&g)
            .unwrap();
        let dec = decode(&g, &DevelopParams::default(), false).unwrap();
        assert!(dec.linear.pixels().all(|p| p.0 == [lin(77); 3]));

        let a = d.path().join("a.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 10, 0]))
            .save(&a)
            .unwrap();
        let dec = decode(&a, &DevelopParams::default(), false).unwrap();
        // Alpha is dropped (not composited).
        assert_eq!(px(&dec.linear, 0, 0), [65535, 0, lin(10)]);

        let ga = d.path().join("ga.png");
        image::GrayAlphaImage::from_pixel(1, 1, image::LumaA([255, 0]))
            .save(&ga)
            .unwrap();
        let dec = decode(&ga, &DevelopParams::default(), false).unwrap();
        assert_eq!(px(&dec.linear, 0, 0), [65535; 3]);
    }

    #[test]
    fn decode_jpeg_and_1x1() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.JPG");
        image::RgbImage::from_pixel(16, 8, image::Rgb([128, 128, 128]))
            .save_with_format(&f, image::ImageFormat::Jpeg)
            .unwrap();
        let dec = decode(&f, &DevelopParams::default(), false).unwrap();
        assert_eq!(dec.linear.dimensions(), (16, 8));
        let want = lin(128) as i32;
        for p in dec.linear.pixels() {
            for c in p.0 {
                assert!((c as i32 - want).abs() < 600, "{c} vs {want}");
            }
        }

        let one = d.path().join("one.png");
        image::RgbImage::from_pixel(1, 1, image::Rgb([255, 255, 255]))
            .save(&one)
            .unwrap();
        let dec = decode(&one, &DevelopParams::default(), false).unwrap();
        assert_eq!(dec.linear.dimensions(), (1, 1));
        assert_eq!(px(&dec.linear, 0, 0), [65535; 3]);
    }

    #[test]
    fn decode_sniffs_content_over_extension() {
        let d = tempfile::tempdir().unwrap();
        // PNG bytes behind a .jpg name, and with no extension at all.
        for name in ["really_png.jpg", "really_png"] {
            let f = d.path().join(name);
            image::RgbImage::from_pixel(2, 3, image::Rgb([255, 0, 0]))
                .save_with_format(&f, image::ImageFormat::Png)
                .unwrap();
            let dec = decode(&f, &DevelopParams::default(), false).unwrap();
            assert_eq!(dec.linear.dimensions(), (2, 3), "{name}");
            assert_eq!(quick_preview(&f, 100).unwrap().width(), 2, "{name}");
        }
    }

    #[test]
    fn decode_errors() {
        let d = tempfile::tempdir().unwrap();
        let dev = DevelopParams::default();
        let missing = d.path().join("missing.png");
        let err = decode(&missing, &dev, false).err().unwrap();
        assert!(format!("{err:#}").contains("missing.png"));
        assert!(decode(&d.path().join("missing.ARW"), &dev, true).is_err());

        for (name, bytes) in [
            ("empty.png", &b""[..]),
            ("text.jpg", b"this is not an image"),
            ("trunc.png", b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
            ("junk.ARW", b"definitely not a raw file at all"),
            ("empty.NEF", b""),
        ] {
            let f = d.path().join(name);
            std::fs::write(&f, bytes).unwrap();
            assert!(decode(&f, &dev, false).is_err(), "{name}");
            assert!(decode(&f, &dev, true).is_err(), "{name}");
            assert!(quick_preview(&f, 64).is_err(), "{name}");
        }
        // A directory is not an image either.
        let dir = d.path().join("dir.png");
        std::fs::create_dir(&dir).unwrap();
        assert!(decode(&dir, &dev, false).is_err());
    }

    #[test]
    fn decode_truncated_png_errors() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.png");
        image::RgbImage::from_fn(64, 64, |x, y| image::Rgb([x as u8, y as u8, 0]))
            .save(&f)
            .unwrap();
        let bytes = std::fs::read(&f).unwrap();
        std::fs::write(&f, &bytes[..bytes.len() / 2]).unwrap();
        assert!(decode(&f, &DevelopParams::default(), false).is_err());
    }

    #[test]
    fn quick_preview_sizes() {
        let d = tempfile::tempdir().unwrap();
        let save = |name: &str, w, h| {
            let f = d.path().join(name);
            image::RgbImage::from_pixel(w, h, image::Rgb([9, 9, 9]))
                .save(&f)
                .unwrap();
            f
        };
        let f = save("wide.png", 400, 200);
        let dims = |max| {
            let i = quick_preview(&f, max).unwrap();
            (i.width(), i.height())
        };
        assert_eq!(dims(100), (100, 50));
        assert_eq!(dims(400), (400, 200)); // exact fit: untouched
        assert_eq!(dims(1000), (400, 200));
        assert_eq!(dims(399).0, 399);
        let (w, h) = dims(1);
        assert!(w.max(h) <= 1 && w.min(h) >= 1);
        let (w, h) = dims(0); // treated as 1
        assert!(w.max(h) <= 1 && w.min(h) >= 1);

        let f = save("line.png", 1000, 1);
        let i = quick_preview(&f, 10).unwrap();
        assert_eq!((i.width(), i.height()), (10, 1));
        let f = save("tall.png", 1, 1000);
        let i = quick_preview(&f, 10).unwrap();
        assert_eq!((i.width(), i.height()), (1, 10));

        assert!(quick_preview(&d.path().join("missing.jpg"), 10).is_err());
    }

    /// Real raw file, only when `IYR_TEST_RAW` points at one.
    #[test]
    fn real_raw_if_available() {
        let Some(path) = std::env::var_os("IYR_TEST_RAW") else {
            return;
        };
        let path = PathBuf::from(path);
        assert!(is_raw(&path));
        let dec = decode(&path, &DevelopParams::default(), true).unwrap();
        let (w, h) = dec.linear.dimensions();
        assert!(w > 0 && h > 0);
        assert_eq!(dec.baseline_ev, RAW_BASELINE_EV);
        let small = downscale(&dec.linear, 256).unwrap_or(dec.linear);
        assert!(small.width().max(small.height()) <= 256);
        let ev = auto_exposure(&small);
        assert!(ev.is_finite() && (-4.0..=5.0).contains(&ev));
        let edit = EditParams {
            geometry: geo(1, true, [0.1, 0.1, 0.1, 0.1]),
            ..Default::default()
        };
        let out = render(&small, &edit, RAW_BASELINE_EV);
        assert_eq!(
            out.width(),
            crop_rect(small.height(), small.width(), edit.geometry.crop).2
        );
        let rgb8 = to_rgb8(&out);
        // A real photo isn't all black.
        assert!(rgb8.iter().any(|&v| v > 16));
        let thumb = quick_preview(&path, 128).unwrap();
        assert!(thumb.width().max(thumb.height()) <= 128);
    }

    // -------------------------------------------------------------- downscale

    #[test]
    fn downscale_noop_when_it_fits() {
        let img = Rgb16Image::new(100, 50);
        assert!(downscale(&img, 100).is_none());
        assert!(downscale(&img, 101).is_none());
        assert!(downscale(&img, u32::MAX).is_none());
        assert!(downscale(&Rgb16Image::new(0, 0), 0).is_none());
        assert!(downscale(&Rgb16Image::new(1, 1), 1).is_none());
    }

    #[test]
    fn downscale_boundaries_and_extremes() {
        let d = |w, h, m| downscale(&Rgb16Image::new(w, h), m).map(|i| i.dimensions());
        assert_eq!(d(101, 50, 100), Some((100, 50)));
        assert_eq!(d(200, 100, 100), Some((100, 50)));
        assert_eq!(d(100, 200, 100), Some((50, 100)));
        assert_eq!(d(10000, 1, 100), Some((100, 1)));
        assert_eq!(d(1, 10000, 100), Some((1, 100)));
        assert_eq!(d(3, 2, 1), Some((1, 1)));
        assert_eq!(d(3, 2, 0), Some((1, 1)));
        assert_eq!(d(2, 2, 0), Some((1, 1)));
    }

    #[test]
    fn downscale_preserves_uniform_colour() {
        let img = Rgb16Image::from_pixel(97, 13, image::Rgb([1000, 20000, 65535]));
        let out = downscale(&img, 10).unwrap();
        assert!(out.pixels().all(|p| p.0 == [1000, 20000, 65535]));
    }

    // --------------------------------------------------------------- geometry

    #[test]
    fn rotations() {
        // 2×1: A=(0,0) B=(1,0).
        let img = coord_img(2, 1);
        let a = [0, 0, 7];
        let b = [1, 0, 7];
        let r0 = apply_geometry(&img, &geo(0, false, [0.0; 4]));
        assert_eq!(r0, img);
        let r1 = apply_geometry(&img, &geo(1, false, [0.0; 4]));
        assert_eq!(r1.dimensions(), (1, 2));
        assert_eq!((px(&r1, 0, 0), px(&r1, 0, 1)), (a, b)); // clockwise
        let r2 = apply_geometry(&img, &geo(2, false, [0.0; 4]));
        assert_eq!((px(&r2, 0, 0), px(&r2, 1, 0)), (b, a));
        let r3 = apply_geometry(&img, &geo(3, false, [0.0; 4]));
        assert_eq!(r3.dimensions(), (1, 2));
        assert_eq!((px(&r3, 0, 0), px(&r3, 0, 1)), (b, a));
        // Rotation is taken modulo 4.
        for r in [4u8, 5, 6, 7, 254, 255] {
            assert_eq!(
                apply_geometry(&img, &geo(r, false, [0.0; 4])),
                apply_geometry(&img, &geo(r % 4, false, [0.0; 4])),
                "rotate {r}"
            );
        }
    }

    #[test]
    fn four_quarter_turns_is_identity() {
        let img = coord_img(5, 3);
        let mut out = img.clone();
        for _ in 0..4 {
            out = apply_geometry(&out, &geo(1, false, [0.0; 4]));
        }
        assert_eq!(out, img);
    }

    #[test]
    fn flip_after_rotate() {
        let img = coord_img(3, 2);
        let f = apply_geometry(&img, &geo(0, true, [0.0; 4]));
        assert_eq!(px(&f, 0, 0), [2, 0, 7]);
        assert_eq!(px(&f, 2, 1), [0, 1, 7]);
        // rotate 1 then flip: 2×3, top-left is what rotate put at top-right.
        let r = apply_geometry(&img, &geo(1, false, [0.0; 4]));
        let rf = apply_geometry(&img, &geo(1, true, [0.0; 4]));
        assert_eq!(rf.dimensions(), (2, 3));
        assert_eq!(px(&rf, 0, 0), px(&r, 1, 0));
        // flip twice is identity
        assert_eq!(apply_geometry(&f, &geo(0, true, [0.0; 4])), img);
    }

    #[test]
    fn crop_selects_the_right_pixels() {
        let img = coord_img(4, 4);
        let out = apply_geometry(&img, &geo(0, false, [0.25; 4]));
        assert_eq!(out.dimensions(), (2, 2));
        assert_eq!(px(&out, 0, 0), [1, 1, 7]);
        assert_eq!(px(&out, 1, 1), [2, 2, 7]);
        let out = apply_geometry(&img, &geo(0, false, [0.0, 0.0, 0.25, 0.0]));
        assert_eq!(out.dimensions(), (3, 4));
        assert_eq!(px(&out, 0, 0), [0, 0, 7]);
    }

    #[test]
    fn crop_extremes_are_clamped() {
        let img = Rgb16Image::new(100, 100);
        let dims = |c| apply_geometry(&img, &geo(0, false, c)).dimensions();
        assert_eq!(dims([0.0; 4]), (100, 100));
        assert_eq!(dims([MAX_CROP; 4]), (10, 10));
        // Over-max / sums ≥ 1: clamped per edge to MAX_CROP.
        assert_eq!(dims([1.0; 4]), (10, 10));
        assert_eq!(dims([0.9, 0.0, 0.9, 0.0]), (10, 100));
        assert_eq!(dims([1e30, 1e30, 0.0, 0.0]), (55, 55));
        // Negative insets mean "no crop".
        assert_eq!(dims([-0.5; 4]), (100, 100));
        assert_eq!(dims([-0.5, 0.1, -1.0, 0.0]), (100, 90));
        // Non-finite insets are ignored (treated as 0).
        assert_eq!(dims([f32::NAN; 4]), (100, 100));
        assert_eq!(dims([f32::NAN, 0.0, 0.1, 0.0]), (90, 100));
        assert_eq!(
            dims([f32::INFINITY, f32::NEG_INFINITY, 0.0, 0.0]),
            (100, 100)
        );
        assert_eq!(dims([0.1, f32::NAN, f32::INFINITY, 0.2]), (90, 80));
    }

    #[test]
    fn geometry_on_degenerate_images() {
        let one = Rgb16Image::from_pixel(1, 1, image::Rgb([1, 2, 3]));
        for r in 0..8 {
            for flip in [false, true] {
                for c in [[0.0; 4], [MAX_CROP; 4], [1.0; 4], [f32::NAN; 4]] {
                    let out = apply_geometry(&one, &geo(r, flip, c));
                    assert_eq!(out, one);
                }
            }
        }
        for (w, h) in [(0, 0), (0, 5), (5, 0)] {
            let img = Rgb16Image::new(w, h);
            for r in 0..4 {
                let out = apply_geometry(&img, &geo(r, true, [0.3; 4]));
                assert_eq!(out.width() * out.height(), 0);
            }
        }
        // 10000×1 strips.
        let strip = Rgb16Image::new(10000, 1);
        let out = apply_geometry(&strip, &geo(1, false, [0.45; 4]));
        assert_eq!(out.dimensions(), (1, 1000));
    }

    #[test]
    fn crop_rect_never_empty_or_out_of_bounds() {
        let vals = [
            -1.0,
            0.0,
            0.001,
            0.1,
            0.249,
            0.25,
            0.333,
            0.4,
            0.44999,
            0.45,
            0.5,
            1.0,
            f32::NAN,
            f32::INFINITY,
        ];
        for w in (0..=12).chain([99, 100, 101, 4095]) {
            for &l in &vals {
                for &r in &vals {
                    let (x, _, cw, _) = crop_rect(w, 1, [l, 0.0, r, 0.0]);
                    if w == 0 {
                        assert_eq!((x, cw), (0, 0));
                    } else {
                        assert!(cw >= 1, "w={w} l={l} r={r}");
                        assert!(x + cw <= w, "w={w} l={l} r={r}");
                    }
                    // Same logic on the vertical axis.
                    let (_, y, _, ch) = crop_rect(1, w, [0.0, l, 0.0, r]);
                    assert_eq!((y, ch), (x, cw));
                }
            }
        }
    }

    #[test]
    fn crop_rect_rounding() {
        assert_eq!(crop_rect(100, 50, [0.0; 4]), (0, 0, 100, 50));
        assert_eq!(crop_rect(3, 3, [0.45; 4]), (1, 1, 1, 1));
        assert_eq!(crop_rect(2, 2, [0.45; 4]), (1, 1, 1, 1));
        assert_eq!(crop_rect(10, 10, [0.15, 0.0, 0.15, 0.0]), (2, 0, 6, 10));
        assert_eq!(crop_rect(u32::MAX, 1, [0.0; 4]), (0, 0, u32::MAX, 1));
    }

    // ------------------------------------------------------------------- tone

    #[test]
    fn tone_identity_endpoints() {
        let t = ToneParams::default();
        assert_eq!(tone1([0, 0, 0], &t), [0, 0, 0]);
        assert_eq!(tone1([65535; 3], &t), [65535; 3]);
        assert_eq!(tone1([65535, 0, 0], &t), [65535, 0, 0]);
        // Linear 18 % grey ≈ sRGB 46 %.
        let g = tone1([(0.18 * 65535.0) as u16; 3], &t)[0] as f32 / 65535.0;
        assert!((g - 0.4613).abs() < 0.002, "{g}");
    }

    #[test]
    fn tone_exposure_direction_and_extremes() {
        let p = [5000, 5000, 5000];
        let at = |ev| tone1(p, &tone(|t| t.exposure = ev))[0];
        let mut prev = 0;
        for i in -10..=10 {
            let v = at(i as f32 * 0.5);
            assert!(v >= prev, "exposure not monotonic at {i}");
            prev = v;
        }
        assert!(at(-5.0) < at(0.0) && at(0.0) < at(5.0));
        assert_eq!(at(5.0), 65535);
        // One stop doubles linear light.
        let lut = srgb_to_linear_lut();
        let l0 = lut[at(0.0) as usize] as f32;
        let l1 = lut[at(1.0) as usize] as f32;
        assert!((l1 / l0 - 2.0).abs() < 0.02, "{}", l1 / l0);
    }

    #[test]
    fn tone_each_slider_direction() {
        let dark = [3000, 3000, 3000];
        let mid = [12000, 12000, 12000];
        let bright = [45000, 45000, 45000];
        let base = |p| tone1(p, &ToneParams::default())[0];
        let with = |p, f: fn(&mut ToneParams, f32), v| tone1(p, &tone(|t| f(t, v)))[0];

        // Contrast: darks darker, brights brighter; negative the opposite.
        assert!(with(dark, |t, v| t.contrast = v, 1.0) < base(dark));
        assert!(with(bright, |t, v| t.contrast = v, 1.0) > base(bright));
        assert!(with(dark, |t, v| t.contrast = v, -1.0) > base(dark));
        assert!(with(bright, |t, v| t.contrast = v, -1.0) < base(bright));
        // Shadows / highlights.
        assert!(with(dark, |t, v| t.shadows = v, 1.0) > base(dark));
        assert!(with(dark, |t, v| t.shadows = v, -1.0) < base(dark));
        assert!(with(bright, |t, v| t.highlights = v, 1.0) > base(bright));
        assert!(with(bright, |t, v| t.highlights = v, -1.0) < base(bright));
        // Blacks: + lifts, - crushes.
        assert!(with(dark, |t, v| t.blacks = v, 1.0) > base(dark));
        assert!(with(dark, |t, v| t.blacks = v, -1.0) < base(dark));
        assert!(with(mid, |t, v| t.blacks = v, -1.0) < base(mid));
        // Whites stay white under every single slider at the extremes.
        for v in [-1.0, 1.0] {
            for f in [
                (|t: &mut ToneParams, v| t.contrast = v) as fn(&mut ToneParams, f32),
                |t, v| t.highlights = v,
                |t, v| t.shadows = v,
                |t, v| t.blacks = v,
                |t, v| t.saturation = v,
                |t, v| t.vibrance = v,
            ] {
                let out = with([0; 3], f, v);
                assert!(out <= tone1([0; 3], &tone(|t| t.blacks = 1.0))[0]);
            }
        }
    }

    #[test]
    fn blacks_lift_has_no_jump_at_zero() {
        let t = tone(|t| t.blacks = 1.0);
        let z = tone1([0, 0, 0], &t);
        let one = tone1([1, 1, 1], &t);
        assert!(z[0] > 0, "pure black must be lifted too");
        assert_eq!(z[0], z[1]);
        assert_eq!(z[1], z[2]);
        assert!(one[0] >= z[0] && one[0] - z[0] < 600, "{z:?} vs {one:?}");
        // Crushing leaves black black.
        assert_eq!(tone1([0; 3], &tone(|t| t.blacks = -1.0)), [0; 3]);
    }

    #[test]
    fn saturation_and_vibrance() {
        let c = [20000, 10000, 5000];
        let spread = |p: [u16; 3]| p.iter().max().unwrap() - p.iter().min().unwrap();
        let base = tone1(c, &ToneParams::default());
        let grey = tone1(c, &tone(|t| t.saturation = -1.0));
        assert!(spread(grey) <= 1, "{grey:?}");
        assert!(spread(tone1(c, &tone(|t| t.saturation = 1.0))) > spread(base));
        assert!(spread(tone1(c, &tone(|t| t.saturation = -0.5))) < spread(base));
        assert!(spread(tone1(c, &tone(|t| t.vibrance = 1.0))) > spread(base));
        assert!(spread(tone1(c, &tone(|t| t.vibrance = -1.0))) < spread(base));
        // Vibrance boosts dull colours more than vivid ones (relative to base).
        let dull = [12000, 10000, 9000];
        let vivid = [20000, 1000, 500];
        let gain = |p| {
            spread(tone1(p, &tone(|t| t.vibrance = 1.0))) as f32
                / spread(tone1(p, &ToneParams::default())) as f32
        };
        assert!(gain(dull) > gain(vivid));
        // Grey stays grey.
        let g = [9000; 3];
        for v in [-1.0, 1.0] {
            let out = tone1(
                g,
                &tone(|t| {
                    t.saturation = v;
                    t.vibrance = v;
                }),
            );
            assert!(spread(out) <= 1);
        }
    }

    #[test]
    fn temperature_and_tint() {
        let g = [10000; 3];
        let warm = tone1(g, &tone(|t| t.temperature = 1.0));
        assert!(warm[0] > warm[2]);
        let cool = tone1(g, &tone(|t| t.temperature = -1.0));
        assert!(cool[0] < cool[2]);
        let magenta = tone1(g, &tone(|t| t.tint = 1.0));
        assert!(magenta[1] < magenta[0] && magenta[1] < magenta[2]);
        let green = tone1(g, &tone(|t| t.tint = -1.0));
        assert!(green[1] > green[0] && green[1] > green[2]);
    }

    #[test]
    fn non_finite_params_are_neutral() {
        let img = Rgb16Image::from_fn(8, 8, |x, y| {
            image::Rgb([(x * 8000) as u16, (y * 8000) as u16, 3000])
        });
        let neutral = apply_tone(&img, &ToneParams::default());
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(apply_tone(&img, &all_sliders(bad)), neutral, "{bad}");
            assert_eq!(apply_tone(&img, &tone(|t| t.exposure = bad)), neutral);
            assert_eq!(apply_tone(&img, &tone(|t| t.tint = bad)), neutral);
        }
    }

    #[test]
    fn out_of_range_params_are_clamped() {
        let img = Rgb16Image::from_fn(16, 1, |x, _| image::Rgb([(x * 4000) as u16; 3]));
        for v in [1.0f32, -1.0] {
            let mut huge = all_sliders(v * 1000.0);
            huge.exposure = v;
            assert_eq!(apply_tone(&img, &huge), apply_tone(&img, &all_sliders(v)));
        }
        let t = sanitize_tone(&all_sliders(1e9));
        assert_eq!(t.exposure, MAX_EXPOSURE);
        assert_eq!(t.contrast, 1.0);
        let t = sanitize_tone(&all_sliders(-0.3));
        assert_eq!(t, all_sliders(-0.3));
    }

    #[test]
    fn huge_exposure_clips_to_white_not_black() {
        // Before clamping, 2^200 overflowed to inf and the curve turned it into NaN → black.
        let t = ToneParams {
            exposure: 200.0,
            contrast: 0.5,
            saturation: 0.5,
            ..Default::default()
        };
        assert_eq!(tone1([1, 1, 1], &t), [65535; 3]);
        assert_eq!(tone1([65535; 3], &t), [65535; 3]);
        // Clamped to -16 EV: full white becomes 1/65535 linear (≈ sRGB 13/65535).
        let t = tone(|t| t.exposure = -200.0);
        assert!(tone1([65535; 3], &t).iter().all(|&v| v <= 16));
        assert_eq!(
            tone1([65535; 3], &t),
            tone1([65535; 3], &tone(|t| t.exposure = -16.0))
        );
    }

    #[test]
    fn tone_monotonic_on_grey_ramp_for_extreme_settings() {
        let ramp = Rgb16Image::from_fn(1024, 1, |x, _| image::Rgb([(x * 64) as u16; 3]));
        let vals = [-1.0, 0.0, 1.0];
        for &c in &vals {
            for &h in &vals {
                for &s in &vals {
                    for &b in &vals {
                        for ev in [-5.0, 0.0, 5.0] {
                            let t = ToneParams {
                                exposure: ev,
                                contrast: c,
                                highlights: h,
                                shadows: s,
                                blacks: b,
                                ..Default::default()
                            };
                            let out = apply_tone(&ramp, &t);
                            let mut prev = 0;
                            for p in out.pixels() {
                                assert!(p[0] == p[1] && p[1] == p[2]);
                                assert!(p[0] >= prev, "{t:?}");
                                prev = p[0];
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tone_never_panics_on_degenerate_images_and_params() {
        let imgs = [
            Rgb16Image::new(0, 0),
            Rgb16Image::new(0, 7),
            Rgb16Image::new(7, 0),
            Rgb16Image::new(1, 1),
            Rgb16Image::from_pixel(3, 3, image::Rgb([65535, 0, 65535])),
        ];
        let params = [
            ToneParams::default(),
            all_sliders(1.0),
            all_sliders(-1.0),
            all_sliders(f32::NAN),
            all_sliders(f32::MAX),
            all_sliders(f32::MIN),
            all_sliders(f32::MIN_POSITIVE),
        ];
        for img in &imgs {
            for t in &params {
                let out = apply_tone(img, t);
                assert_eq!(out.dimensions(), img.dimensions());
            }
        }
    }

    #[test]
    fn tone_curve_properties() {
        let vals = [-1.0, -0.5, 0.0, 0.5, 1.0];
        for &c in &vals {
            for &h in &vals {
                for &s in &vals {
                    for &b in &vals {
                        let t = ToneParams {
                            contrast: c,
                            highlights: h,
                            shadows: s,
                            blacks: b,
                            ..Default::default()
                        };
                        let mut prev = -1.0;
                        for i in 0..=200 {
                            let v = tone_curve(i as f32 / 200.0, &t);
                            assert!(v.is_finite() && v >= 0.0);
                            assert!(v >= prev - 1e-6, "{t:?} at {i}");
                            prev = v;
                        }
                        // Above 1 (overexposed) values pass through blacks only.
                        assert!(tone_curve(2.0, &t) >= tone_curve(1.0, &t));
                    }
                }
            }
        }
        let t = tone(|t| t.blacks = 1.0);
        assert!((tone_curve(0.0, &t) - 0.08).abs() < 1e-6);
        assert!((tone_curve(1.0, &t) - 1.0).abs() < 1e-6);
        let t = tone(|t| t.blacks = -1.0);
        assert_eq!(tone_curve(0.08, &t), 0.0);
        assert_eq!(tone_curve(0.0, &t), 0.0);
        assert!((tone_curve(1.0, &t) - 1.0).abs() < 1e-6);
        // Fixed points of the S-curve.
        let t = tone(|t| t.contrast = 1.0);
        for l in [0.0, 0.5, 1.0] {
            assert!((tone_curve(l, &t) - l).abs() < 1e-6);
        }
        // Negative input is clamped to 0, not propagated.
        assert_eq!(tone_curve(-1.0, &ToneParams::default()), 0.0);
    }

    // ------------------------------------------------------------------- lens

    fn apply_lens_only(img: &Rgb16Image, l: &LensParams) -> Option<Rgb16Image> {
        apply_lens(img, l, &Perspective::default())
    }

    fn lens(d: f32) -> LensParams {
        LensParams {
            distortion: d,
            ..Default::default()
        }
    }

    /// Value = distance from the centre (in pixels), so it shows where each
    /// output pixel sampled from.
    fn radial_img(w: u32, h: u32) -> Rgb16Image {
        Rgb16Image::from_fn(w, h, |x, y| {
            let dx = x as f64 + 0.5 - w as f64 / 2.0;
            let dy = y as f64 + 0.5 - h as f64 / 2.0;
            let r = ((dx * dx + dy * dy).sqrt() * 100.0) as u16;
            image::Rgb([r, r, r])
        })
    }

    #[test]
    fn lens_zero_and_hostile_values_do_nothing() {
        let img = radial_img(40, 30);
        assert!(apply_lens_only(&img, &lens(0.0)).is_none());
        assert!(apply_lens_only(&img, &lens(f32::NAN)).is_none());
        assert!(apply_lens_only(&Rgb16Image::new(1, 1), &lens(1.0)).is_none());
        assert!(apply_lens_only(&Rgb16Image::new(0, 0), &lens(1.0)).is_none());
        // Out of range is clamped, not wild.
        assert_eq!(
            apply_lens_only(&img, &lens(50.0)),
            apply_lens_only(&img, &lens(1.0))
        );
    }

    #[test]
    fn lens_keeps_size_and_fills_frame() {
        // A uniform image stays uniform: no black or smeared-in borders.
        let img = Rgb16Image::from_pixel(61, 37, image::Rgb([1000, 20000, 65535]));
        for d in [-1.0, -0.3, 0.3, 1.0] {
            let out = apply_lens_only(&img, &lens(d)).unwrap();
            assert_eq!(out, img, "distortion {d}");
        }
    }

    #[test]
    fn lens_samples_within_source_and_is_symmetric() {
        let img = radial_img(80, 50);
        let max_r = img.pixels().map(|p| p[0]).max().unwrap();
        for d in [-1.0, -0.5, 0.5, 1.0] {
            let out = apply_lens_only(&img, &lens(d)).unwrap();
            assert_eq!(out.dimensions(), (80, 50));
            for (x, y, p) in out.enumerate_pixels() {
                assert!(p[0] <= max_r + 1);
                // Radial: mirror-symmetric in both axes.
                assert_eq!(p, out.get_pixel(79 - x, y), "d {d} at {x},{y}");
                assert_eq!(p, out.get_pixel(x, 49 - y), "d {d} at {x},{y}");
            }
        }
    }

    #[test]
    fn lens_direction() {
        let img = radial_img(80, 50);
        let corner = |i: &Rgb16Image| i.get_pixel(0, 0)[0];
        let mid_long = |i: &Rgb16Image| i.get_pixel(40, 0)[0];
        // Fixing barrel stretches the edges: corners pull in from the source
        // corner, the middle of the edge stays at the source edge.
        let barrel = apply_lens_only(&img, &lens(1.0)).unwrap();
        assert!(corner(&barrel) < corner(&img) * 9 / 10);
        assert!(mid_long(&barrel).abs_diff(mid_long(&img)) < 150);
        // Fixing pincushion squeezes the edges: corners stay, mid-edges pull in.
        let pin = apply_lens_only(&img, &lens(-1.0)).unwrap();
        assert!(corner(&pin).abs_diff(corner(&img)) < 150);
        assert!(mid_long(&pin) < mid_long(&img) * 9 / 10);
    }

    #[test]
    fn lens_preview_matches_full_size() {
        // Normalised coordinates: a downscaled render looks like the full one.
        let full = radial_img(400, 300);
        let out = apply_lens_only(&full, &lens(0.7)).unwrap();
        let small = apply_lens_only(&radial_img(200, 150), &lens(0.7)).unwrap();
        for (x, y) in [(0, 0), (100, 0), (50, 40), (199, 149)] {
            let a = out.get_pixel(2 * x + 1, 2 * y + 1)[0] as f64;
            let b = small.get_pixel(x, y)[0] as f64 * 2.0;
            assert!((a - b).abs() / a.max(1.0) < 0.03, "{x},{y}: {a} vs {b}");
        }
    }

    /// Brightness-weighted x of a thin vertical line in each row (rows 10%
    /// from the top and bottom skipped); returns max - min, i.e. how far the
    /// line bends.
    fn line_bend(img: &Rgb16Image) -> f64 {
        let (w, h) = img.dimensions();
        let xs: Vec<f64> = (h / 10..h - h / 10)
            .filter_map(|y| {
                let (mut sum, mut wsum) = (0.0, 0.0);
                for x in 0..w {
                    let v = img.get_pixel(x, y)[0] as f64;
                    sum += v * x as f64;
                    wsum += v;
                }
                (wsum > 0.0).then(|| sum / wsum)
            })
            .collect();
        assert!(xs.len() as u32 > h / 2, "line lost");
        let max = xs.iter().copied().fold(f64::MIN, f64::max);
        let min = xs.iter().copied().fold(f64::MAX, f64::min);
        max - min
    }

    #[test]
    fn lens_profile_straightens_lensfun_distortion() {
        use crate::params::LensProfile;
        // A kit zoom with strong barrel distortion (~7% at the corners) at
        // its widest, on its own sensor.
        let db = crate::lens::db();
        let id = db.find_name("Canon EF-S 18-55mm f/3.5-5.6 III").unwrap();
        let l = db.lens(id);
        let profile = LensProfile::new(id, 18.0, l.crop, 8.0);
        let (rad, rho) = (l.radial_at(18.0).unwrap(), l.hugin_scale(l.crop));
        let (w, h) = (600u32, 400u32);
        let hd = (w as f64).hypot(h as f64) / 2.0;
        for line_x in [40.0, 120.0, 520.0] {
            // What the lens records: the source pixel at distorted radius r_d
            // shows the scene point at r_u, where r_d = r_u·P(ρ·r_u).
            let distorted = Rgb16Image::from_fn(w, h, |x, y| {
                let (px, py) = ((x as f64 + 0.5 - 300.0) / hd, (y as f64 + 0.5 - 200.0) / hd);
                let rd = px.hypot(py);
                let mut ru = rd;
                for _ in 0..30 {
                    let f = ru * rad.eval(ru * rho) - rd;
                    let e = 1e-6;
                    let df = ((ru + e) * rad.eval((ru + e) * rho) - (ru * rad.eval(ru * rho))) / e;
                    ru -= f / df;
                }
                let scale = if rd > 0.0 { ru / rd } else { 1.0 };
                let xu = px * scale * hd + 300.0;
                let v = (1.0 - ((xu - line_x).abs() / 1.5)).max(0.0);
                image::Rgb([(v * 60000.0) as u16; 3])
            });
            let before = line_bend(&distorted);
            assert!(
                before > 2.0,
                "x {line_x}: test line barely bends ({before})"
            );
            // Distortion only: the line test is about geometry.
            let lens = LensParams {
                profile: Some(LensProfile {
                    tca: false,
                    vignetting: false,
                    ..profile
                }),
                ..Default::default()
            };
            let fixed = apply_lens_only(&distorted, &lens).unwrap();
            let after = line_bend(&fixed);
            // Measured ~0.1-0.2px (from ~2.4px) for this lens.
            assert!(
                after < 0.3,
                "x {line_x}: still bends {after:.2}px (was {before:.2})"
            );
        }
    }

    #[test]
    fn lens_profile_crop_factor_matters() {
        use crate::params::LensProfile;
        let db = crate::lens::db();
        let id = db.find_name("Canon EF 16-35mm f/2.8L II USM").unwrap();
        let img = radial_img(90, 60);
        let at = |crop| {
            apply_lens_only(
                &img,
                &LensParams {
                    profile: Some(LensProfile {
                        vignetting: false,
                        ..LensProfile::new(id, 16.0, crop, 8.0)
                    }),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        // On a smaller sensor only the milder centre of the field is seen.
        let diff = |a: &Rgb16Image| {
            a.pixels()
                .zip(img.pixels())
                .map(|(p, q)| p[0].abs_diff(q[0]) as u64)
                .sum::<u64>()
        };
        assert!(diff(&at(1.6)) < diff(&at(1.0)));
        // Hostile values are sanitised, never NaN.
        let hostile = LensParams {
            profile: Some(LensProfile {
                lens: id,
                focal: f32::NAN,
                crop: -3.0,
                aperture: f32::NEG_INFINITY,
                distortion: true,
                tca: true,
                vignetting: true,
                vignetting_amount: f32::NAN,
            }),
            distortion: f32::INFINITY,
            vignetting: f32::NAN,
            ca_red: 1e9,
            ca_blue: -1e9,
        };
        assert_eq!(
            apply_lens_only(&img, &hostile).unwrap().dimensions(),
            (90, 60)
        );
    }

    fn sony_profile() -> crate::params::LensProfile {
        let id = crate::lens::db()
            .find_name("Sony E PZ 16-50mm f/3.5-5.6 OSS I/II")
            .unwrap();
        crate::params::LensProfile::new(id, 16.0, 1.534, 3.5)
    }

    fn only(
        p: crate::params::LensProfile,
        distortion: bool,
        tca: bool,
        vignetting: bool,
    ) -> LensParams {
        LensParams {
            profile: Some(crate::params::LensProfile {
                distortion,
                tca,
                vignetting,
                ..p
            }),
            ..Default::default()
        }
    }

    #[test]
    fn vignetting_profile_flattens_lensfun_falloff() {
        let p = sony_profile();
        let l = crate::lens::db().lens(p.lens);
        // f/10: about 2.5 stops darker in the corners.
        let (v, scale) = (
            l.vignetting_at(16.0, 10.0).unwrap(),
            l.vignetting_scale(1.534),
        );
        let (w, h) = (300u32, 200u32);
        let hd = (w as f64).hypot(h as f64) / 2.0;
        // What the lens records of a uniform grey wall.
        let shot = Rgb16Image::from_fn(w, h, |x, y| {
            let r = (x as f64 + 0.5 - 150.0).hypot(y as f64 + 0.5 - 100.0) / hd;
            image::Rgb([(30000.0 * v.eval(r * scale)) as u16; 3])
        });
        let corner = shot.get_pixel(0, 0)[0];
        assert!(corner < 21000, "test falloff too weak: {corner}");
        let p = crate::params::LensProfile {
            aperture: 10.0,
            ..p
        };
        let fixed = apply_lens_only(&shot, &only(p, false, false, true)).unwrap();
        for px in fixed.pixels() {
            assert!(px[0].abs_diff(30000) < 60, "{px:?}");
        }
        // Amount scales the correction in stops: 0 does nothing, 0.5 is
        // half the stops.
        let at = |amount: f32| {
            let p = crate::params::LensProfile {
                vignetting_amount: amount,
                ..p
            };
            apply_lens_only(&shot, &only(p, false, false, true)).unwrap()
        };
        assert_eq!(at(0.0).get_pixel(0, 0)[0], corner);
        let half = at(0.5).get_pixel(0, 0)[0] as f64;
        let want = (corner as f64 * 30000.0).sqrt();
        assert!((half - want).abs() < 30.0, "{half} vs {want}");
    }

    #[test]
    fn manual_vignetting_brightens_corners() {
        let img = Rgb16Image::from_pixel(40, 30, image::Rgb([10000; 3]));
        let at = |v: f32| {
            let l = LensParams {
                vignetting: v,
                ..Default::default()
            };
            apply_lens_only(&img, &l).unwrap()
        };
        let (bright, dark) = (at(1.0), at(-1.0));
        // Centre untouched, corners about one stop up / down.
        assert!(bright.get_pixel(20, 15)[0].abs_diff(10000) < 20);
        let c = bright.get_pixel(0, 0)[0] as f64 / 10000.0;
        assert!((1.8..2.0).contains(&c), "{c}");
        let c = dark.get_pixel(39, 29)[0] as f64 / 10000.0;
        assert!((0.5..0.56).contains(&c), "{c}");
        // No geometric change, so no zoom: the size and the middle are kept.
        assert_eq!(bright.dimensions(), (40, 30));
    }

    #[test]
    fn fringe_corrections_scale_red_and_blue() {
        let img = radial_img(400, 300);
        // Manual: positive moves red outwards, i.e. samples it from nearer
        // the centre. Blue untouched.
        let l = LensParams {
            ca_red: 1.0,
            ..Default::default()
        };
        let out = apply_lens_only(&img, &l).unwrap();
        let p = out.get_pixel(0, 0);
        let ratio = p[0] as f64 / p[1] as f64;
        assert!((ratio - (1.0 - MAX_CA)).abs() < 2e-4, "{ratio}");
        assert_eq!(p[2], p[1]);
        // Profile: red and blue are sampled at r·T(r), as lensfun corrects.
        let prof = sony_profile();
        let lens = crate::lens::db().lens(prof.lens);
        let (t, rho) = (lens.tca_at(16.0).unwrap(), lens.hugin_scale(1.534));
        let out = apply_lens_only(&img, &only(prof, false, true, false)).unwrap();
        let hd = 250.0;
        // Inside the frame: at the very edge, samples just outside are
        // clamped to it.
        for (x, y) in [(40u32, 30u32), (370, 150), (60, 270)] {
            let px = out.get_pixel(x, y);
            let r = (x as f64 + 0.5 - 200.0).hypot(y as f64 + 0.5 - 150.0) / hd;
            let (red, blue) = (px[0] as f64 / px[1] as f64, px[2] as f64 / px[1] as f64);
            assert!((red - t.red(r * rho)).abs() < 3e-4, "{x},{y}: red {red}");
            assert!(
                (blue - t.blue(r * rho)).abs() < 3e-4,
                "{x},{y}: blue {blue}"
            );
        }
    }

    #[test]
    fn full_profile_is_finite_and_brightens_corners() {
        let img = Rgb16Image::from_pixel(120, 80, image::Rgb([20000; 3]));
        let l = only(sony_profile(), true, true, true);
        let out = apply_lens_only(&img, &l).unwrap();
        assert_eq!(out.dimensions(), (120, 80));
        assert!(out.get_pixel(0, 0)[1] > 25000);
        assert!(out.get_pixel(60, 40)[1].abs_diff(20000) < 100);
        assert!(out.pixels().all(|p| p[1] >= 19900));
    }

    fn persp(vertical: f32, horizontal: f32, straighten: f32) -> Perspective {
        Perspective {
            vertical,
            horizontal,
            straighten,
        }
    }

    /// Red = source x, green = source y (×100), for seeing where samples
    /// came from (with sub-pixel precision).
    fn coord_img100(w: u32, h: u32) -> Rgb16Image {
        Rgb16Image::from_fn(w, h, |x, y| {
            image::Rgb([(x * 100) as u16, (y * 100) as u16, 0])
        })
    }

    #[test]
    fn perspective_directions() {
        let img = coord_img100(300, 200);
        let none = LensParams::default();
        let span =
            |o: &Rgb16Image, y: u32| o.get_pixel(299, y)[0] as u32 - o.get_pixel(0, y)[0] as u32;
        // Vertical > 0 widens the top: the top row covers less of the
        // source than the bottom row.
        let v = apply_lens(&img, &none, &persp(0.5, 0.0, 0.0)).unwrap();
        assert!(
            span(&v, 0) * 10 < span(&v, 199) * 9,
            "{} {}",
            span(&v, 0),
            span(&v, 199)
        );
        let v = apply_lens(&img, &none, &persp(-0.5, 0.0, 0.0)).unwrap();
        assert!(span(&v, 199) * 10 < span(&v, 0) * 9);
        // Horizontal > 0 widens the right side.
        let col =
            |o: &Rgb16Image, x: u32| o.get_pixel(x, 199)[1] as u32 - o.get_pixel(x, 0)[1] as u32;
        let hz = apply_lens(&img, &none, &persp(0.0, 0.5, 0.0)).unwrap();
        assert!(col(&hz, 299) * 10 < col(&hz, 0) * 9);
        // Straighten > 0 turns the picture clockwise: along the middle row,
        // the right end shows what was higher up than the left end.
        let r = apply_lens(&img, &none, &persp(0.0, 0.0, 5.0)).unwrap();
        assert!(r.get_pixel(290, 100)[1] + 500 < r.get_pixel(10, 100)[1]);
        // Hostile values do nothing (NaN) or are clamped.
        assert!(apply_lens(&img, &none, &persp(f32::NAN, f32::NAN, f32::NAN)).is_none());
        assert_eq!(
            apply_lens(&img, &none, &persp(9.0, 0.0, 90.0)),
            apply_lens(&img, &none, &persp(1.0, 0.0, 20.0))
        );
    }

    #[test]
    fn perspective_fills_the_frame() {
        // A uniform image stays uniform: no borders pulled in from outside.
        let img = Rgb16Image::from_pixel(61, 37, image::Rgb([1000, 20000, 65535]));
        for p in [
            persp(1.0, 0.0, 0.0),
            persp(-1.0, 1.0, 0.0),
            persp(0.0, 0.0, -20.0),
            persp(0.7, -0.4, 12.0),
        ] {
            let mut l = lens(0.8);
            l.profile = Some(crate::params::LensProfile {
                vignetting: false,
                ..sony_profile()
            });
            let out = apply_lens(&img, &l, &p).unwrap();
            assert_eq!(out, img, "{p:?}");
            // And every sample lands inside the source.
            let warp = Warp::new(&l, &p).unwrap();
            let (hx, hy) = (61.0 / 71.6, 37.0 / 71.6);
            let s = warp.fill_scale(hx, hy);
            for (x, y) in [(hx, hy), (-hx, hy), (0.0, -hy), (-hx, 0.0)] {
                let (gx, gy) = warp.green(x * s, y * s).unwrap();
                assert!(gx.abs() <= hx * 1.0001 && gy.abs() <= hy * 1.0001);
            }
        }
    }

    #[test]
    fn render_applies_perspective_in_the_shown_orientation() {
        let img = coord_img100(30, 20);
        let edit = EditParams {
            perspective: persp(0.6, 0.0, 3.0),
            geometry: geo(1, true, [0.1, 0.0, 0.0, 0.0]),
            ..Default::default()
        };
        let oriented = apply_geometry(&img, &geo(1, true, [0.0; 4]));
        let warped = apply_lens(&oriented, &edit.lens, &edit.perspective).unwrap();
        let expect = apply_tone(
            &apply_geometry(&warped, &geo(0, false, [0.1, 0.0, 0.0, 0.0])),
            &edit.tone,
        );
        assert_eq!(render(&img, &edit, 0.0), expect);
    }

    #[test]
    fn render_applies_lens_before_geometry() {
        let img = radial_img(30, 20);
        let edit = EditParams {
            lens: lens(0.6),
            geometry: geo(1, false, [0.1, 0.0, 0.0, 0.0]),
            ..Default::default()
        };
        // Radial corrections commute with quarter turns and mirroring.
        let expect = apply_tone(
            &apply_geometry(&apply_lens_only(&img, &edit.lens).unwrap(), &edit.geometry),
            &edit.tone,
        );
        assert_eq!(render(&img, &edit, 0.0), expect);
    }

    // ----------------------------------------------------------------- render

    #[test]
    fn render_is_geometry_then_tone_with_baseline() {
        let img = Rgb16Image::from_fn(6, 4, |x, y| {
            image::Rgb([(x * 9000) as u16, (y * 15000) as u16, 4000])
        });
        let edit = EditParams {
            geometry: geo(1, true, [0.2, 0.0, 0.0, 0.25]),
            tone: tone(|t| {
                t.exposure = 0.5;
                t.contrast = 0.3;
            }),
            ..Default::default()
        };
        let out = render(&img, &edit, 0.7);
        let expect = apply_tone(
            &apply_geometry(&img, &edit.geometry),
            &ToneParams {
                exposure: 1.2,
                ..edit.tone
            },
        );
        assert_eq!(out, expect);
        // 6×4 → rotated 4×6 → left 0.2·4 ≈ 1, bottom 0.25·6 ≈ 2 (rounded half away).
        assert_eq!(out.dimensions(), (3, 4));
    }

    #[test]
    fn render_hostile_inputs() {
        let img = Rgb16Image::from_pixel(5, 5, image::Rgb([3000, 3000, 3000]));
        let neutral = render(&img, &EditParams::default(), 0.0);
        assert_eq!(render(&img, &EditParams::default(), f32::NAN), neutral);
        assert_eq!(render(&img, &EditParams::default(), f32::INFINITY), neutral);
        let edit = EditParams {
            tone: all_sliders(f32::NAN),
            geometry: geo(u8::MAX, true, [f32::NAN, 2.0, -3.0, f32::INFINITY]),
            ..Default::default()
        };
        let out = render(&img, &edit, 0.0);
        assert_eq!(out.dimensions(), (5, 3));
        assert!(render(&Rgb16Image::new(0, 0), &edit, 0.7).is_empty());
    }

    // ---------------------------------------------------------- auto_exposure

    #[test]
    fn auto_exposure_cases() {
        assert_eq!(auto_exposure(&Rgb16Image::new(0, 0)), 0.0);
        assert_eq!(auto_exposure(&Rgb16Image::new(0, 10)), 0.0);
        // Black: maximum boost.
        assert_eq!(auto_exposure(&Rgb16Image::new(10, 10)), 5.0);
        assert_eq!(auto_exposure(&Rgb16Image::new(1, 1)), 5.0);
        // White: pull down to 16 % grey.
        let white = Rgb16Image::from_pixel(4, 4, image::Rgb([65535; 3]));
        assert!((auto_exposure(&white) - 0.16f32.log2()).abs() < 1e-3);
        // Already at target grey → ~0.
        let v = (0.16 * 65535.0) as u16;
        let grey = Rgb16Image::from_pixel(3, 2, image::Rgb([v; 3]));
        assert!(auto_exposure(&grey).abs() < 0.01);
        // One stop under → ~+1.
        let under = Rgb16Image::from_pixel(1, 1, image::Rgb([v / 2; 3]));
        assert!((auto_exposure(&under) - 1.0).abs() < 0.01);
        // Bright highlights limit the boost.
        let mut mixed = Rgb16Image::new(10, 10);
        for x in 0..10 {
            mixed.put_pixel(x, 9, image::Rgb([65535; 3]));
        }
        assert!(auto_exposure(&mixed) <= 0.5 + 1e-4);
    }

    #[test]
    fn auto_exposure_always_finite_in_range() {
        for img in [
            Rgb16Image::from_pixel(1, 1, image::Rgb([65535, 0, 0])),
            Rgb16Image::from_pixel(1, 1, image::Rgb([0, 0, 1])),
            Rgb16Image::from_fn(1000, 1000, |x, y| {
                image::Rgb([(x * 65) as u16, (y * 65) as u16, 0])
            }),
        ] {
            let ev = auto_exposure(&img);
            assert!(ev.is_finite() && (-4.0..=5.0).contains(&ev), "{ev}");
        }
    }

    // ------------------------------------------------------ histogram / rgb8

    #[test]
    fn histogram_edge_cases() {
        let h = Histogram::from_rgb8(&[]);
        assert!(h.bins.iter().all(|b| b.iter().all(|&c| c == 0)));
        // Trailing partial pixel is ignored.
        let h = Histogram::from_rgb8(&[0, 0, 0, 255, 255, 255, 9]);
        for b in &h.bins {
            assert_eq!(b.iter().sum::<u32>(), 2);
            assert_eq!((b[0], b[255]), (1, 1));
        }
        let h = Histogram::from_rgb8(&[1, 2]);
        assert!(h.bins.iter().all(|b| b.iter().sum::<u32>() == 0));
        // Channels and luma land in the right bins.
        let h = Histogram::from_rgb8(&[255, 0, 0, 0, 255, 0, 0, 0, 255]);
        assert_eq!((h.bins[0][255], h.bins[0][0]), (1, 2));
        assert_eq!((h.bins[1][255], h.bins[2][255]), (1, 1));
        assert_eq!(h.bins[3][(54 * 255) >> 8], 1);
        assert_eq!(h.bins[3][(183 * 255) >> 8], 1);
        assert_eq!(h.bins[3][(19 * 255) >> 8], 1);
    }

    #[test]
    fn to_rgb8_truncates_high_byte() {
        let img = Rgb16Image::from_raw(2, 1, vec![0, 255, 256, 32767, 65280, 65535]).unwrap();
        assert_eq!(to_rgb8(&img), [0, 0, 1, 127, 255, 255]);
        assert!(to_rgb8(&Rgb16Image::new(0, 0)).is_empty());
        assert_eq!(to_rgb8(&Rgb16Image::new(7, 3)).len(), 63);
    }

    // ---------------------------------------------------------------- sRGB LUTs

    #[test]
    fn srgb_luts_endpoints_and_monotonic() {
        let dec = srgb_to_linear_lut();
        let enc = linear_to_srgb_lut();
        assert_eq!((dec.len(), enc.len()), (65536, ENC_LUT_SIZE));
        assert_eq!((dec[0], dec[65535]), (0, 65535));
        assert_eq!((enc[0], enc[ENC_LUT_SIZE - 1]), (0, 65535));
        assert!(dec.windows(2).all(|w| w[0] <= w[1]));
        assert!(enc.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(encode(-1.0), 0);
        assert_eq!(encode(2.0), 65535);
        assert_eq!(encode(f32::NAN), 0);
        assert_eq!(encode(f32::INFINITY), 65535);
    }

    #[test]
    fn srgb_round_trip_8bit_exact() {
        let dec = srgb_to_linear_lut();
        for v in 0..=255u16 {
            let s = v * 257;
            let back = encode(dec[s as usize] as f32 / 65535.0);
            assert_eq!((back as u32 * 255 + 32767) / 65535, v as u32, "8-bit {v}");
        }
    }

    #[test]
    fn srgb_round_trip_16bit_accuracy() {
        // Linear 16-bit can't resolve the darkest sRGB steps (slope 1/12.92),
        // so allow a coarser error there.
        let dec = srgb_to_linear_lut();
        for s in 0..=65535u32 {
            let back = encode(dec[s as usize] as f32 / 65535.0) as i32;
            let err = (back - s as i32).abs();
            let tol = match s {
                0..8192 => 7,
                8192..16384 => 3,
                _ => 2,
            };
            assert!(err <= tol, "{s} → {} → {back}", dec[s as usize]);
        }
    }
}
