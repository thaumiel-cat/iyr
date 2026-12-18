//! Lens profiles (distortion, TCA, vignetting) from the embedded lensfun
//! database (`data/lensfun.tsv`, CC BY-SA 3.0; see `data/LENSFUN.md`).
//!
//! Lensfun's distortion models describe where an undistorted point lands on
//! the sensor: `r_d = r_u · P(r_u)`, with `r` in Hugin units (1 = half the
//! short side of a sensor with the lens's calibration crop factor and aspect
//! ratio). Only the shape of `P` matters here: [`crate::pipeline::apply_lens`]
//! rescales the result to fill the frame anyway.
//!
//! TCA (lateral chromatic aberration) uses the same units on the distorted
//! image: red is found at `r · Tca::red(r)` where green is at `r`. Vignetting
//! uses `r = 1` at the corner of the calibration sensor: brightness there is
//! `Vignetting::eval(r)` times the centre's.

use std::sync::OnceLock;

const DB_TEXT: &str = include_str!("../data/lensfun.tsv");

/// `P(r) = c0 + c1·r + c2·r² + c3·r³ + c4·r⁴`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Radial(pub [f64; 5]);

impl Radial {
    /// Parses `p:a,b,c` (ptlens), `3:k1` (poly3) or `5:k1,k2` (poly5).
    fn parse(s: &str) -> Option<Self> {
        let (kind, terms) = s.split_once(':')?;
        let t: Vec<f64> = terms
            .split(',')
            .map(|v| v.parse().ok().filter(|v: &f64| v.is_finite()))
            .collect::<Option<_>>()?;
        match (kind, t.as_slice()) {
            // r·(a·r³ + b·r² + c·r + 1 - a - b - c)
            ("p", &[a, b, c]) => Some(Self([1.0 - a - b - c, c, b, a, 0.0])),
            // r·(1 - k1 + k1·r²)
            ("3", &[k1]) => Some(Self([1.0 - k1, 0.0, k1, 0.0, 0.0])),
            // r·(1 + k1·r² + k2·r⁴)
            ("5", &[k1, k2]) => Some(Self([1.0, 0.0, k1, 0.0, k2])),
            _ => None,
        }
    }

    pub fn eval(&self, r: f64) -> f64 {
        let c = &self.0;
        c[0] + r * (c[1] + r * (c[2] + r * (c[3] + r * c[4])))
    }

    fn lerp(&self, other: &Self, t: f64) -> Self {
        Self(std::array::from_fn(|i| {
            self.0[i] + (other.0[i] - self.0[i]) * t
        }))
    }
}

/// Lensfun's poly3 TCA model, `[vr, vb, cr, cb, br, bb]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tca(pub [f64; 6]);

impl Tca {
    fn parse(s: &str) -> Option<Self> {
        let t: Vec<f64> = s
            .split(',')
            .map(|v| v.parse().ok().filter(|v: &f64| v.is_finite()))
            .collect::<Option<_>>()?;
        Some(Self(t.try_into().ok()?))
    }

    /// Radial scale of the red channel relative to green at `r`.
    pub fn red(&self, r: f64) -> f64 {
        let [vr, _, cr, _, br, _] = self.0;
        vr + r * (cr + r * br)
    }

    /// Radial scale of the blue channel relative to green at `r`.
    pub fn blue(&self, r: f64) -> f64 {
        let [_, vb, _, cb, _, bb] = self.0;
        vb + r * (cb + r * bb)
    }

    fn lerp(&self, other: &Self, t: f64) -> Self {
        Self(std::array::from_fn(|i| {
            self.0[i] + (other.0[i] - self.0[i]) * t
        }))
    }
}

/// Lensfun's pa vignetting model, `[k1, k2, k3]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vignetting(pub [f64; 3]);

impl Vignetting {
    fn parse(s: &str) -> Option<Self> {
        let t: Vec<f64> = s
            .split(',')
            .map(|v| v.parse().ok().filter(|v: &f64| v.is_finite()))
            .collect::<Option<_>>()?;
        Some(Self(t.try_into().ok()?))
    }

    /// Relative brightness at `r`: `1 + k1·r² + k2·r⁴ + k3·r⁶`.
    pub fn eval(&self, r: f64) -> f64 {
        let [k1, k2, k3] = self.0;
        let r2 = r * r;
        1.0 + r2 * (k1 + r2 * (k2 + r2 * k3))
    }

    fn lerp(&self, other: &Self, t: f64) -> Self {
        Self(std::array::from_fn(|i| {
            self.0[i] + (other.0[i] - self.0[i]) * t
        }))
    }
}

/// Linear interpolation in a sorted table, held at the ends. `None` when the
/// table is empty.
fn interp<T: Copy>(table: &[(f32, T)], x: f32, lerp: impl Fn(&T, &T, f64) -> T) -> Option<T> {
    let i = table.partition_point(|(k, _)| *k < x);
    if i == 0 {
        return table.first().map(|e| e.1);
    }
    if i == table.len() {
        return Some(table[i - 1].1);
    }
    let ((x0, v0), (x1, v1)) = (table[i - 1], table[i]);
    Some(lerp(&v0, &v1, ((x - x0) / (x1 - x0)) as f64))
}

/// Parses `key=terms;...` into a sorted table without duplicate keys.
fn parse_table<K: PartialOrd + Copy, T>(
    s: &str,
    key: impl Fn(&str) -> Option<K>,
    terms: impl Fn(&str) -> Option<T>,
) -> Vec<(K, T)> {
    let mut t: Vec<(K, T)> = s
        .split(';')
        .filter_map(|c| {
            let (k, v) = c.split_once('=')?;
            Some((key(k)?, terms(v)?))
        })
        .collect();
    t.sort_by(|a, b| a.0.partial_cmp(&b.0).expect("keys are finite"));
    t.dedup_by(|a, b| a.0 == b.0);
    t
}

fn positive(s: &str) -> Option<f32> {
    s.parse().ok().filter(|v: &f32| v.is_finite() && *v > 0.0)
}

#[derive(Debug, Clone)]
pub struct Lens {
    pub maker: String,
    pub model: String,
    pub mount: String,
    /// Crop factor of the sensor it was calibrated on.
    pub crop: f32,
    /// Aspect ratio (long / short) of that sensor.
    pub aspect: f32,
    /// Distortion by focal length (mm), sorted.
    calib: Vec<(f32, Radial)>,
    /// TCA by focal length (mm), sorted.
    tca: Vec<(f32, Tca)>,
    /// Vignetting by focal length (mm), then aperture (f-number), sorted.
    vig: Vec<(f32, Vec<(f32, Vignetting)>)>,
    /// Shortest and longest calibrated focal length, of any kind.
    focal_range: (f32, f32),
    tokens: Vec<String>,
}

impl Lens {
    /// Shortest and longest calibrated focal lengths.
    pub fn focal_range(&self) -> (f32, f32) {
        self.focal_range
    }

    pub fn has_distortion(&self) -> bool {
        !self.calib.is_empty()
    }

    pub fn has_tca(&self) -> bool {
        !self.tca.is_empty()
    }

    pub fn has_vignetting(&self) -> bool {
        !self.vig.is_empty()
    }

    /// Distortion at `focal` mm, interpolated between calibrations and held
    /// at the ends.
    pub fn radial_at(&self, focal: f32) -> Option<Radial> {
        interp(&self.calib, focal, Radial::lerp)
    }

    /// TCA at `focal` mm, interpolated and held at the ends like distortion.
    pub fn tca_at(&self, focal: f32) -> Option<Tca> {
        interp(&self.tca, focal, Tca::lerp)
    }

    /// Vignetting at `focal` mm and f-number `aperture`: interpolated in
    /// stops between calibrated apertures, then linearly in focal length,
    /// and held at the ends of both.
    pub fn vignetting_at(&self, focal: f32, aperture: f32) -> Option<Vignetting> {
        let stops = aperture.max(0.1).log2();
        let at_focal: Vec<(f32, Vignetting)> = self
            .vig
            .iter()
            .map(|(f, by_ap)| {
                let in_stops: Vec<(f32, Vignetting)> =
                    by_ap.iter().map(|&(a, v)| (a.log2(), v)).collect();
                let v = interp(&in_stops, stops, Vignetting::lerp).expect("never empty");
                (*f, v)
            })
            .collect();
        interp(&at_focal, focal, Vignetting::lerp)
    }

    /// Calibrated apertures (f-numbers), widest first, across all focal
    /// lengths.
    pub fn vignetting_apertures(&self) -> Vec<f32> {
        let mut a: Vec<f32> = self
            .vig
            .iter()
            .flat_map(|(_, v)| v.iter().map(|e| e.0))
            .collect();
        a.sort_by(f32::total_cmp);
        a.dedup();
        a
    }

    /// Factor from image half-diagonals to this lens's Hugin units, for an
    /// image from a sensor with crop factor `image_crop`.
    pub fn hugin_scale(&self, image_crop: f32) -> f64 {
        (self.crop as f64 / image_crop as f64) * (self.aspect as f64).hypot(1.0)
    }

    /// Factor from image half-diagonals to the units of [`Vignetting`] (the
    /// calibration sensor's half-diagonal).
    pub fn vignetting_scale(&self, image_crop: f32) -> f64 {
        self.crop as f64 / image_crop as f64
    }

    /// Model, with the maker in front if the model doesn't already say it.
    pub fn label(&self) -> String {
        if self.maker.is_empty()
            || self
                .model
                .to_lowercase()
                .starts_with(&self.maker.to_lowercase())
        {
            self.model.clone()
        } else {
            format!("{} {}", self.maker, self.model)
        }
    }
}

#[derive(Debug, Clone)]
struct Camera {
    maker: String,
    model: String,
    model_en: String,
    crop: f32,
}

/// Index of a lens in [`db`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LensId(pub u16);

pub struct Db {
    lenses: Vec<Lens>,
    cameras: Vec<Camera>,
}

pub fn db() -> &'static Db {
    static DB: OnceLock<Db> = OnceLock::new();
    DB.get_or_init(|| Db::parse(DB_TEXT))
}

/// Lowercase words, split between letters and digits, with "mm" and lone
/// "f" dropped: "EF16-35mm f/2.8L" → ef 16 35 2.8 l.
fn tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev: Option<char> = None;
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        let t = cur.trim_matches('.');
        if !t.is_empty() && t != "mm" && t != "f" {
            out.push(t.to_string());
        }
        cur.clear();
    };
    let chars: Vec<char> = s.to_lowercase().chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        let is_dec_point = ch == '.'
            && prev.is_some_and(|p| p.is_ascii_digit())
            && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit());
        if ch.is_alphanumeric() || is_dec_point {
            let boundary = prev.is_some_and(|p| {
                !cur.is_empty()
                    && ch != '.'
                    && p != '.'
                    && p.is_ascii_digit() != ch.is_ascii_digit()
            });
            if boundary {
                flush(&mut cur, &mut out);
            }
            cur.push(ch);
        } else {
            flush(&mut cur, &mut out);
        }
        prev = Some(ch);
    }
    flush(&mut cur, &mut out);
    out
}

fn is_number(t: &str) -> bool {
    t.starts_with(|c: char| c.is_ascii_digit())
}

/// Focal range in mm ("16-35mm", "50mm", "24-105 mm") from a lens name.
fn focal_range(name: &str) -> Option<(f32, f32)> {
    let s = name.to_lowercase().replace(['–', '—'], "-");
    let mm = s.find("mm")?;
    let head = s[..mm].trim_end();
    let num_start = head
        .char_indices()
        .rfind(|&(_, c)| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let mut parts = head[num_start..].split('-').filter(|p| !p.is_empty());
    let a: f32 = parts.next()?.parse().ok()?;
    let b: f32 = parts.next().map_or(Some(a), |p| p.parse().ok())?;
    Some((a, b))
}

/// Widest aperture ("f/2.8", "F4", "1:1.8", "f/3.5-5.6" → 3.5).
fn max_aperture(name: &str) -> Option<f32> {
    let s = name.to_lowercase();
    let at = s.find("f/").map(|i| i + 2).or_else(|| {
        s.find("1:").map(|i| i + 2).or_else(|| {
            s.char_indices()
                .find(|&(i, c)| {
                    c == 'f'
                        && s[i + 1..].starts_with(|n: char| n.is_ascii_digit())
                        && (i == 0 || !s.as_bytes()[i - 1].is_ascii_alphanumeric())
                })
                .map(|(i, _)| i + 1)
        })
    })?;
    let num: String = s[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.trim_end_matches('.').parse().ok()
}

fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

impl Db {
    fn parse(text: &str) -> Self {
        let mut lenses = Vec::new();
        let mut cameras = Vec::new();
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let f: Vec<&str> = line.split('\t').collect();
            match f.as_slice() {
                ["C", maker, model, model_en, crop] => {
                    if let Ok(crop) = crop.parse::<f32>()
                        && crop > 0.0
                    {
                        cameras.push(Camera {
                            maker: maker.to_string(),
                            model: model.to_string(),
                            model_en: model_en.to_string(),
                            crop,
                        });
                    }
                }
                ["L", maker, model, mount, crop, aspect, cal, rest @ ..] if rest.len() <= 2 => {
                    let (Ok(crop), Ok(aspect)) = (crop.parse::<f32>(), aspect.parse::<f32>())
                    else {
                        continue;
                    };
                    let calib = parse_table(cal, positive, Radial::parse);
                    let tca = parse_table(rest.first().unwrap_or(&""), positive, Tca::parse);
                    let mut vig: Vec<(f32, Vec<(f32, Vignetting)>)> = Vec::new();
                    let flat = parse_table(
                        rest.get(1).unwrap_or(&""),
                        |k| {
                            let (f, a) = k.split_once('@')?;
                            Some((positive(f)?, positive(a)?))
                        },
                        Vignetting::parse,
                    );
                    for ((f, a), v) in flat {
                        match vig.last_mut() {
                            Some((lf, by_ap)) if *lf == f => by_ap.push((a, v)),
                            _ => vig.push((f, vec![(a, v)])),
                        }
                    }
                    let focals = calib
                        .iter()
                        .map(|e| e.0)
                        .chain(tca.iter().map(|e| e.0))
                        .chain(vig.iter().map(|e| e.0));
                    let focal_range = focals.fold(None, |r: Option<(f32, f32)>, f| {
                        Some(r.map_or((f, f), |(lo, hi)| (lo.min(f), hi.max(f))))
                    });
                    let Some(focal_range) = focal_range else {
                        continue;
                    };
                    if crop <= 0.0 || aspect < 1.0 {
                        continue;
                    }
                    let mut lens = Lens {
                        maker: maker.to_string(),
                        model: model.to_string(),
                        mount: mount.to_string(),
                        crop,
                        aspect,
                        calib,
                        tca,
                        vig,
                        focal_range,
                        tokens: Vec::new(),
                    };
                    lens.tokens = tokens(&lens.label());
                    lenses.push(lens);
                }
                _ => {}
            }
        }
        lenses.truncate(u16::MAX as usize);
        Self { lenses, cameras }
    }

    pub fn len(&self) -> usize {
        self.lenses.len()
    }

    /// Panics on an id that didn't come from this database.
    pub fn lens(&self, id: LensId) -> &Lens {
        &self.lenses[id.0 as usize]
    }

    /// The lens whose label or model is exactly `name`.
    pub fn find_name(&self, name: &str) -> Option<LensId> {
        self.lenses
            .iter()
            .position(|l| l.label() == name || l.model == name)
            .map(|i| LensId(i as u16))
    }

    /// Lenses matching every word of `query` (numbers exactly, words as
    /// prefixes), best first: fewest extra words, then shortest name.
    pub fn search(&self, query: &str, limit: usize) -> Vec<LensId> {
        let q = tokens(query);
        if q.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<(usize, usize, usize)> = self
            .lenses
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                q.iter().all(|qt| {
                    l.tokens.iter().any(|t| {
                        if is_number(qt) {
                            t == qt
                        } else {
                            t.starts_with(qt.as_str())
                        }
                    })
                })
            })
            .map(|(i, l)| (l.tokens.len(), l.model.len(), i))
            .collect();
        hits.sort();
        hits.into_iter()
            .take(limit)
            .map(|(_, _, i)| LensId(i as u16))
            .collect()
    }

    /// Crop factor of a camera, from the make and model a raw reports.
    pub fn camera_crop(&self, make: &str, model: &str) -> Option<f32> {
        let (make, model) = (squash(make), squash(model));
        if model.is_empty() {
            return None;
        }
        let full = format!("{make}{model}");
        self.cameras
            .iter()
            .filter(|c| {
                let maker = squash(&c.maker);
                make.is_empty() || maker.contains(&make) || make.contains(&maker)
            })
            .find(|c| {
                let (m, en) = (squash(&c.model), squash(&c.model_en));
                m == model || m == full || (!en.is_empty() && en == model)
            })
            .map(|c| c.crop)
    }

    /// The lens a photo's EXIF lens name most likely refers to. Requires the
    /// same focal range (and widest aperture, when both names give one) and
    /// most of the words in common.
    pub fn match_exif(&self, lens_name: &str, camera_make: &str) -> Option<LensId> {
        let range = focal_range(lens_name)?;
        let aperture = max_aperture(lens_name);
        let want = tokens(lens_name);
        let make = squash(camera_make);
        let mut best: Option<(f64, usize)> = None;
        for (i, l) in self.lenses.iter().enumerate() {
            let label = l.label();
            let Some(r) = focal_range(&label) else {
                continue;
            };
            if (r.0 - range.0).abs() > 0.5 || (r.1 - range.1).abs() > 0.5 {
                continue;
            }
            if let (Some(a), Some(b)) = (aperture, max_aperture(&label))
                && (a - b).abs() > 0.05
            {
                continue;
            }
            let common = want.iter().filter(|t| l.tokens.contains(t)).count();
            let union = want.len() + l.tokens.len() - common;
            let mut score = common as f64 / union.max(1) as f64;
            if !make.is_empty() && squash(&l.maker) == make {
                score += 0.05;
            }
            if score >= 0.5 && best.is_none_or(|(s, _)| score > s) {
                best = Some((score, i));
            }
        }
        best.map(|(_, i)| LensId(i as u16))
    }
}

/// What a photo says about its lens and camera.
#[derive(Debug, Clone, Default)]
pub struct PhotoLens {
    pub focal: Option<f32>,
    pub crop: Option<f32>,
    pub aperture: Option<f32>,
    /// Make and model, for display.
    pub camera: String,
    /// The lens name in the photo's EXIF (may be empty).
    pub lens_name: String,
    pub make: String,
}

impl PhotoLens {
    pub fn from_meta(m: &crate::metadata::RawMetadata) -> Self {
        let focal = (m.focal_length.is_finite() && m.focal_length > 0.0).then_some(m.focal_length);
        let crop = db().camera_crop(&m.make, &m.model).or_else(|| {
            focal
                .filter(|_| m.focal_length_35mm > 0)
                .map(|f| m.focal_length_35mm as f32 / f)
        });
        let aperture = (m.aperture.is_finite() && m.aperture > 0.0).then_some(m.aperture);
        Self {
            focal,
            crop,
            aperture,
            camera: format!("{} {}", m.make, m.model).trim().to_string(),
            lens_name: m.lens.trim().to_string(),
            make: m.make.clone(),
        }
    }

    /// A profile for `lens` at this photo's focal length, crop factor and
    /// aperture (falling back to the lens's own where the photo doesn't say).
    pub fn profile(&self, lens: LensId) -> crate::params::LensProfile {
        crate::params::LensProfile::new(
            lens,
            self.focal.unwrap_or(f32::NAN),
            self.crop.unwrap_or(f32::NAN),
            self.aperture.unwrap_or(f32::NAN),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(id: Option<LensId>) -> Option<String> {
        id.map(|id| db().lens(id).label())
    }

    #[test]
    fn database_loads() {
        let db = db();
        assert!(db.len() > 1000, "{} lenses", db.len());
        assert!(db.cameras.len() > 1000);
        for l in &db.lenses {
            let (a, b) = l.focal_range();
            assert!(a > 0.0 && a <= b, "{}", l.model);
            assert!(l.crop > 0.0 && l.aspect >= 1.0, "{}", l.model);
            // Every profile is sane at its calibrated focal lengths: P > 0
            // across the frame (no fold-over).
            for &(f, _) in &l.calib {
                let rad = l.radial_at(f).unwrap();
                let edge = l.hugin_scale(l.crop);
                for i in 0..=20 {
                    let r = edge * i as f64 / 20.0;
                    assert!(rad.eval(r) > 0.0, "{} at {f}mm r {r}", l.model);
                }
            }
        }
    }

    #[test]
    fn tca_and_vignetting_data_are_sane() {
        let db = db();
        let (mut tca, mut vig) = (0, 0);
        for l in &db.lenses {
            let edge = l.hugin_scale(l.crop);
            for &(f, _) in &l.tca {
                let t = l.tca_at(f).unwrap();
                tca += 1;
                for i in 0..=10 {
                    let r = edge * i as f64 / 10.0;
                    // Fringes are a fraction of a percent, never more than 2%.
                    assert!((t.red(r) - 1.0).abs() < 0.02, "{} {f}mm", l.model);
                    assert!((t.blue(r) - 1.0).abs() < 0.02, "{} {f}mm", l.model);
                }
            }
            for (f, by_ap) in &l.vig {
                for &(a, _) in by_ap {
                    let v = l.vignetting_at(*f, a).unwrap();
                    vig += 1;
                    // Positive and at most a little above 1 over most of the
                    // calibration sensor's frame. Some fits go wild in the
                    // extreme corners (about 80 of 13,000 dip to zero or
                    // below, mostly compacts and lenses made for in-camera
                    // correction, whose distortion correction crops those
                    // corners away); the pipeline caps the gain there.
                    for i in 0..=8 {
                        let r = i as f64 / 10.0;
                        let c = v.eval(r);
                        assert!(c > 0.1 && c < 1.3, "{} {f}mm f/{a}: {c} at {r}", l.model);
                    }
                }
            }
        }
        assert!(tca > 3000 && vig > 5000, "{tca} TCA, {vig} vignetting");
        // A lens with only some kinds of calibration still loads.
        assert!(db.lenses.iter().any(|l| !l.has_distortion()));
    }

    #[test]
    fn vignetting_and_tca_interpolation() {
        let db = db();
        let id = db
            .find_name("Sony E PZ 16-50mm f/3.5-5.6 OSS I/II")
            .unwrap();
        let l = db.lens(id);
        assert!(l.has_distortion() && l.has_tca() && l.has_vignetting());
        assert_eq!(l.vignetting_apertures()[0], 3.5);
        // Calibrated points are reproduced exactly.
        let at35 = l.vignetting_at(16.0, 3.5).unwrap();
        assert_eq!(at35.0, [-0.6128, -0.6331, 0.2769]);
        let at5 = l.vignetting_at(16.0, 5.0).unwrap();
        // Between apertures: between the two, by stops.
        let mid = l
            .vignetting_at(16.0, 3.5 * 2f32.powf(0.5 * (5.0f32 / 3.5).log2()))
            .unwrap();
        for i in 0..3 {
            let (a, b) = (at35.0[i].min(at5.0[i]), at35.0[i].max(at5.0[i]));
            assert!(mid.0[i] >= a - 1e-9 && mid.0[i] <= b + 1e-9);
            assert!((mid.0[i] - (at35.0[i] + at5.0[i]) / 2.0).abs() < 1e-4);
        }
        // Held at the ends of both apertures and focal lengths.
        assert_eq!(l.vignetting_at(16.0, 1.0), Some(at35));
        assert_eq!(l.vignetting_at(1.0, 3.5), Some(at35));
        // Wider open vignettes more (darker corner).
        assert!(at35.eval(1.0) < l.vignetting_at(16.0, 8.0).unwrap().eval(1.0));
        let t16 = l.tca_at(16.0).unwrap();
        assert_eq!(t16.0, [1.000006, 1.000369, 0.0, 0.0, 0.0002723, -0.0002083]);
        assert_eq!(l.tca_at(10.0), Some(t16));
        assert!((t16.red(1.0) - (1.000006 + 0.0002723)).abs() < 1e-12);
        assert!((t16.blue(2.0) - (1.000369 - 4.0 * 0.0002083)).abs() < 1e-12);
    }

    #[test]
    fn radial_models() {
        // ptlens: a r³ + b r² + c r + d, with d = 1 - a - b - c, so P(1) = 1.
        let p = Radial::parse("p:0.01,-0.03,0.02").unwrap();
        assert!((p.eval(1.0) - 1.0).abs() < 1e-12);
        assert!((p.eval(0.0) - 1.0).abs() < 1e-12);
        let p3 = Radial::parse("3:-0.02").unwrap();
        assert!((p3.eval(1.0) - 1.0).abs() < 1e-12);
        assert!((p3.eval(0.5) - (1.02 - 0.02 * 0.25)).abs() < 1e-12);
        let p5 = Radial::parse("5:0.1,0.01").unwrap();
        assert!((p5.eval(2.0) - (1.0 + 0.4 + 0.16)).abs() < 1e-12);
        for bad in ["", "p:1,2", "x:1", "3:nan", "5:1", "p:a,b,c"] {
            assert!(Radial::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn focal_interpolation() {
        let id = db().find_name("Canon EF 16-35mm f/2.8L II USM").unwrap();
        let l = db().lens(id);
        assert_eq!(l.focal_range(), (16.0, 35.0));
        let (a, b) = (l.radial_at(16.0).unwrap(), l.radial_at(19.0).unwrap());
        assert_eq!(l.radial_at(1.0), Some(a));
        assert_eq!(l.radial_at(500.0), l.radial_at(35.0));
        let mid = l.radial_at(17.5).unwrap();
        for i in 0..5 {
            assert!((mid.0[i] - (a.0[i] + b.0[i]) / 2.0).abs() < 1e-9);
        }
    }

    #[test]
    fn tokenizer_and_name_parsing() {
        assert_eq!(
            tokens("EF16-35mm f/2.8L II USM"),
            ["ef", "16", "35", "2.8", "l", "ii", "usm"]
        );
        assert_eq!(tokens("AF-S 50mm f/1.8G"), ["af", "s", "50", "1.8", "g"]);
        assert_eq!(tokens(" .. "), Vec::<String>::new());
        assert_eq!(focal_range("RF24-105mm F4 L IS USM"), Some((24.0, 105.0)));
        assert_eq!(focal_range("AF-S 50mm f/1.8G"), Some((50.0, 50.0)));
        assert_eq!(focal_range("XF18-55mm F2.8-4 R LM OIS"), Some((18.0, 55.0)));
        assert_eq!(focal_range("Lumix G 20 mm"), Some((20.0, 20.0)));
        assert_eq!(focal_range("no focal"), None);
        assert_eq!(max_aperture("RF24-105mm F4 L IS USM"), Some(4.0));
        assert_eq!(max_aperture("EF-S 18-55mm f/3.5-5.6 IS"), Some(3.5));
        assert_eq!(max_aperture("Planar 1:1.4 50mm"), Some(1.4));
        assert_eq!(max_aperture("Sony FE 85mm"), None);
    }

    #[test]
    fn search_finds_lenses() {
        let s = |q| -> Vec<String> {
            db().search(q, 50)
                .into_iter()
                .map(|id| db().lens(id).label())
                .collect()
        };
        let hits = s("canon 16-35 2.8");
        assert!(
            hits.contains(&"Canon EF 16-35mm f/2.8L II USM".to_string()),
            "{hits:?}"
        );
        assert!(hits.iter().all(|h| h.contains("16-35")));
        // Prefixes work for words, numbers must be whole.
        assert!(!s("sigm 35").is_empty());
        assert!(s("canon 16-3").iter().all(|h| !h.contains("16-35")));
        assert!(s("").is_empty() && s("  ").is_empty());
        assert!(s("zzzz nothing").is_empty());
        assert!(db().search("canon", 5).len() == 5);
    }

    #[test]
    fn exif_lens_names_match() {
        let m = |name, make| label(db().match_exif(name, make));
        assert_eq!(
            m("EF16-35mm f/2.8L II USM", "Canon").as_deref(),
            Some("Canon EF 16-35mm f/2.8L II USM")
        );
        let rf = m("RF24-105mm F4 L IS USM", "Canon").unwrap();
        assert!(rf.contains("24-105") && rf.contains("RF"), "{rf}");
        let nik = m("AF-S 50mm f/1.8G", "Nikon").unwrap();
        assert!(nik.contains("50mm") && nik.contains("1.8G"), "{nik}");
        assert_eq!(
            m("E PZ 16-50mm F3.5-5.6 OSS", "Sony").as_deref(),
            Some("Sony E PZ 16-50mm f/3.5-5.6 OSS I/II")
        );
        // Wrong focal range or aperture never matches.
        assert_eq!(m("EF 17-36mm f/2.8L II USM", "Canon"), None);
        assert_eq!(
            m("EF16-35mm f/4L IS USM", "Canon").map(|l| l.contains("2.8")),
            Some(false)
        );
        assert_eq!(m("", "Canon"), None);
        assert_eq!(m("----", ""), None);
    }

    #[test]
    fn camera_crop_factors() {
        let db = db();
        assert_eq!(db.camera_crop("Canon", "EOS 650D"), Some(1.613));
        assert_eq!(db.camera_crop("Canon", "Canon EOS 650D"), Some(1.613));
        assert_eq!(db.camera_crop("Sony", "ILCE-7M3"), Some(1.0));
        assert!(
            db.camera_crop("Sony", "ILCE-6300")
                .is_some_and(|c| (c - 1.53).abs() < 0.01)
        );
        assert_eq!(db.camera_crop("Sony", ""), None);
        assert_eq!(db.camera_crop("Nobody", "Nothing 1"), None);
    }

    #[test]
    fn hugin_scale_matches_lensfun() {
        // Same sensor, 3:2: the half-diagonal is √(1 + 1.5²) half-heights.
        let id = db().find_name("Canon EF 16-35mm f/2.8L II USM").unwrap();
        let l = db().lens(id);
        assert!((l.hugin_scale(1.0) - 1.5f64.hypot(1.0)).abs() < 1e-6);
        // A smaller sensor sees only the middle of the calibrated field.
        assert!((l.hugin_scale(1.6) - 1.5f64.hypot(1.0) / 1.6).abs() < 1e-6);
    }
}
