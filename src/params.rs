//! Edit settings. Saved next to the image as `<file>.iyr.json`.

use std::io::ErrorKind;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer, Serialize};

use crate::lens::{self, LensId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum WhiteBalance {
    #[default]
    AsShot,
    Auto,
    Daylight,
}

impl WhiteBalance {
    pub const ALL: [Self; 3] = [Self::AsShot, Self::Auto, Self::Daylight];
    pub fn label(self) -> &'static str {
        match self {
            Self::AsShot => "As shot",
            Self::Auto => "Auto",
            Self::Daylight => "Daylight",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Demosaic {
    Bilinear,
    Vng,
    Ppg,
    #[default]
    Ahd,
    Dcb,
    Dht,
    Aahd,
}

impl Demosaic {
    pub const ALL: [Self; 7] = [
        Self::Bilinear,
        Self::Vng,
        Self::Ppg,
        Self::Ahd,
        Self::Dcb,
        Self::Dht,
        Self::Aahd,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Bilinear => "Bilinear (fast)",
            Self::Vng => "VNG",
            Self::Ppg => "PPG",
            Self::Ahd => "AHD",
            Self::Dcb => "DCB",
            Self::Dht => "DHT",
            Self::Aahd => "AAHD",
        }
    }
    pub fn libraw_code(self) -> i32 {
        match self {
            Self::Bilinear => 0,
            Self::Vng => 1,
            Self::Ppg => 2,
            Self::Ahd => 3,
            Self::Dcb => 4,
            Self::Dht => 11,
            Self::Aahd => 12,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Highlights {
    #[default]
    Clip,
    Unclip,
    Blend,
    Rebuild,
}

impl Highlights {
    pub const ALL: [Self; 4] = [Self::Clip, Self::Unclip, Self::Blend, Self::Rebuild];
    pub fn label(self) -> &'static str {
        match self {
            Self::Clip => "Clip",
            Self::Unclip => "Unclip",
            Self::Blend => "Blend",
            Self::Rebuild => "Reconstruct",
        }
    }
    pub fn libraw_code(self) -> i32 {
        match self {
            Self::Clip => 0,
            Self::Unclip => 1,
            Self::Blend => 2,
            Self::Rebuild => 5,
        }
    }
}

/// Valid range of [`ToneParams::exposure`], in stops.
pub const EXPOSURE_RANGE: RangeInclusive<f32> = -5.0..=5.0;
/// Valid range of every other [`ToneParams`] slider.
pub const TONE_RANGE: RangeInclusive<f32> = -1.0..=1.0;
/// Largest crop inset per edge, as a fraction of the image size.
pub const MAX_CROP: f32 = 0.45;

/// Deserialises an `f32` that may be `null` (serde_json writes non-finite
/// floats as `null`); `null` becomes NaN, which [`EditParams::sanitized`]
/// then resets to the default.
fn nullable_f32<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    Ok(Option::<f32>::deserialize(d)?.unwrap_or(f32::NAN))
}

fn nullable_crop<'de, D: Deserializer<'de>>(d: D) -> Result<[f32; 4], D::Error> {
    Ok(<[Option<f32>; 4]>::deserialize(d)?.map(|c| c.unwrap_or(f32::NAN)))
}

/// Non-finite values become `default`, everything else is clamped to `range`.
fn clamp_or(v: f32, range: &RangeInclusive<f32>, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(*range.start(), *range.end())
    } else {
        default
    }
}

fn check_range(name: &str, v: f32, range: &RangeInclusive<f32>) -> Result<()> {
    if !range.contains(&v) {
        bail!(
            "{name} = {v} is outside {}..={}",
            range.start(),
            range.end()
        );
    }
    Ok(())
}

/// Settings that require re-running LibRaw (slow).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevelopParams {
    pub white_balance: WhiteBalance,
    pub demosaic: Demosaic,
    pub highlights: Highlights,
    /// Wavelet denoise threshold (0 = off, ~100-1000 useful). Finite, >= 0.
    #[serde(deserialize_with = "nullable_f32")]
    pub denoise: f32,
}

impl Default for DevelopParams {
    fn default() -> Self {
        Self {
            white_balance: WhiteBalance::AsShot,
            demosaic: Demosaic::Ahd,
            highlights: Highlights::Clip,
            denoise: 0.0,
        }
    }
}

impl DevelopParams {
    /// Negative denoise becomes 0, non-finite becomes the default.
    pub fn sanitized(self) -> Self {
        Self {
            denoise: clamp_or(self.denoise, &(0.0..=f32::MAX), Self::default().denoise),
            ..self
        }
    }

    pub fn validate(&self) -> Result<()> {
        check_range("denoise", self.denoise, &(0.0..=f32::MAX))
    }
}

/// Fast adjustments applied to the linear image (re-run on every slider move).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToneParams {
    /// Stops, -5..5.
    #[serde(deserialize_with = "nullable_f32")]
    pub exposure: f32,
    /// -1..1 for all of the following.
    #[serde(deserialize_with = "nullable_f32")]
    pub contrast: f32,
    #[serde(deserialize_with = "nullable_f32")]
    pub highlights: f32,
    #[serde(deserialize_with = "nullable_f32")]
    pub shadows: f32,
    #[serde(deserialize_with = "nullable_f32")]
    pub blacks: f32,
    #[serde(deserialize_with = "nullable_f32")]
    pub saturation: f32,
    #[serde(deserialize_with = "nullable_f32")]
    pub vibrance: f32,
    /// Warm (+) / cool (-) shift on top of the white balance.
    #[serde(deserialize_with = "nullable_f32")]
    pub temperature: f32,
    /// Magenta (+) / green (-).
    #[serde(deserialize_with = "nullable_f32")]
    pub tint: f32,
}

impl Default for ToneParams {
    fn default() -> Self {
        Self {
            exposure: 0.0,
            contrast: 0.0,
            highlights: 0.0,
            shadows: 0.0,
            blacks: 0.0,
            saturation: 0.0,
            vibrance: 0.0,
            temperature: 0.0,
            tint: 0.0,
        }
    }
}

impl ToneParams {
    /// `(name, value, valid range)` for every slider.
    fn fields(&self) -> [(&'static str, f32, RangeInclusive<f32>); 9] {
        [
            ("exposure", self.exposure, EXPOSURE_RANGE),
            ("contrast", self.contrast, TONE_RANGE),
            ("highlights", self.highlights, TONE_RANGE),
            ("shadows", self.shadows, TONE_RANGE),
            ("blacks", self.blacks, TONE_RANGE),
            ("saturation", self.saturation, TONE_RANGE),
            ("vibrance", self.vibrance, TONE_RANGE),
            ("temperature", self.temperature, TONE_RANGE),
            ("tint", self.tint, TONE_RANGE),
        ]
    }

    /// Clamps every slider to its range; non-finite values become the default.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        Self {
            exposure: clamp_or(self.exposure, &EXPOSURE_RANGE, d.exposure),
            contrast: clamp_or(self.contrast, &TONE_RANGE, d.contrast),
            highlights: clamp_or(self.highlights, &TONE_RANGE, d.highlights),
            shadows: clamp_or(self.shadows, &TONE_RANGE, d.shadows),
            blacks: clamp_or(self.blacks, &TONE_RANGE, d.blacks),
            saturation: clamp_or(self.saturation, &TONE_RANGE, d.saturation),
            vibrance: clamp_or(self.vibrance, &TONE_RANGE, d.vibrance),
            temperature: clamp_or(self.temperature, &TONE_RANGE, d.temperature),
            tint: clamp_or(self.tint, &TONE_RANGE, d.tint),
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.fields()
            .iter()
            .try_for_each(|(name, v, range)| check_range(name, *v, range))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Geometry {
    /// Clockwise quarter turns, 0..=3.
    pub rotate: u8,
    pub flip_horizontal: bool,
    /// Insets from each edge as a fraction of the size: left, top, right, bottom.
    /// Each is in `0..=MAX_CROP`.
    #[serde(deserialize_with = "nullable_crop")]
    pub crop: [f32; 4],
}

impl Geometry {
    pub fn has_crop(&self) -> bool {
        self.crop.iter().any(|&c| c > 0.0)
    }

    /// Reduces `rotate` modulo 4 and clamps the crop insets to
    /// `0..=MAX_CROP` (non-finite insets become 0).
    pub fn sanitized(self) -> Self {
        Self {
            rotate: self.rotate % 4,
            crop: self.crop.map(|c| clamp_or(c, &(0.0..=MAX_CROP), 0.0)),
            ..self
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.rotate > 3 {
            bail!("rotate = {} is outside 0..=3", self.rotate);
        }
        for (name, c) in ["crop left", "crop top", "crop right", "crop bottom"]
            .into_iter()
            .zip(self.crop)
        {
            check_range(name, c, &(0.0..=MAX_CROP))?;
        }
        Ok(())
    }
}

/// Valid range of [`LensParams::distortion`].
pub const DISTORTION_RANGE: RangeInclusive<f32> = -1.0..=1.0;

/// Valid range of [`LensProfile::crop`].
pub const CROP_FACTOR_RANGE: RangeInclusive<f32> = 0.1..=20.0;

/// Valid range of [`LensProfile::aperture`] (f-number).
pub const APERTURE_RANGE: RangeInclusive<f32> = 0.5..=64.0;

/// Valid range of [`LensProfile::vignetting_amount`].
pub const VIGNETTING_AMOUNT_RANGE: RangeInclusive<f32> = 0.0..=2.0;

/// Valid range of [`LensParams::vignetting`].
pub const VIGNETTING_RANGE: RangeInclusive<f32> = -1.0..=1.0;

/// Valid range of [`LensParams::ca_red`] and [`LensParams::ca_blue`].
pub const CA_RANGE: RangeInclusive<f32> = -1.0..=1.0;

/// Valid range of [`Perspective::vertical`] and [`Perspective::horizontal`].
pub const PERSPECTIVE_RANGE: RangeInclusive<f32> = -1.0..=1.0;

/// Valid range of [`Perspective::straighten`], degrees.
pub const STRAIGHTEN_RANGE: RangeInclusive<f32> = -20.0..=20.0;

fn yes() -> bool {
    true
}

/// A lensfun profile applied to a photo. Saved by lens name, so a sidecar
/// naming a lens this build doesn't know loads without a profile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LensProfile {
    pub lens: LensId,
    /// Focal length the photo was taken at, mm. Within the lens's range.
    pub focal: f32,
    /// Crop factor of the camera that took the photo.
    pub crop: f32,
    /// Aperture (f-number) the photo was taken at, for vignetting.
    pub aperture: f32,
    /// Which of the profile's corrections to apply (each only does anything
    /// if the lens has that kind of calibration).
    pub distortion: bool,
    pub tca: bool,
    pub vignetting: bool,
    /// Strength of the profile's vignetting correction, 0..2 (1 = as
    /// calibrated), scaling the brightening in stops. Some calibrations
    /// overcorrect for some cameras.
    pub vignetting_amount: f32,
}

fn one() -> f32 {
    1.0
}

fn unknown() -> f32 {
    f32::NAN
}

/// Missing or null numbers are unknown (NaN), which sanitising replaces with
/// the lens's defaults.
#[derive(Serialize, Deserialize)]
struct LensProfileRepr {
    lens: String,
    #[serde(default = "unknown", deserialize_with = "nullable_f32")]
    focal: f32,
    #[serde(default = "unknown", deserialize_with = "nullable_f32")]
    crop: f32,
    #[serde(default = "unknown", deserialize_with = "nullable_f32")]
    aperture: f32,
    #[serde(default = "yes")]
    distortion: bool,
    #[serde(default = "yes")]
    tca: bool,
    #[serde(default = "yes")]
    vignetting: bool,
    #[serde(default = "one", deserialize_with = "nullable_f32")]
    vignetting_amount: f32,
}

impl Serialize for LensProfile {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        LensProfileRepr {
            lens: lens::db().lens(self.lens).label(),
            focal: self.focal,
            crop: self.crop,
            aperture: self.aperture,
            distortion: self.distortion,
            tca: self.tca,
            vignetting: self.vignetting,
            vignetting_amount: self.vignetting_amount,
        }
        .serialize(s)
    }
}

/// An unknown lens name gives `None` rather than an error.
fn lenient_profile<'de, D: Deserializer<'de>>(d: D) -> Result<Option<LensProfile>, D::Error> {
    let repr = Option::<LensProfileRepr>::deserialize(d)?;
    Ok(repr.and_then(|r| {
        Some(LensProfile {
            lens: lens::db().find_name(&r.lens)?,
            focal: r.focal,
            crop: r.crop,
            aperture: r.aperture,
            distortion: r.distortion,
            tca: r.tca,
            vignetting: r.vignetting,
            vignetting_amount: r.vignetting_amount,
        })
    }))
}

impl LensProfile {
    /// A profile for `lens` at `focal` mm and f/`aperture` on a camera with
    /// crop factor `crop`, with every correction on. Unknown (non-finite or
    /// out-of-range) values fall back to the lens's shortest focal length,
    /// its calibration crop factor and its widest calibrated aperture.
    pub fn new(lens: LensId, focal: f32, crop: f32, aperture: f32) -> Self {
        Self {
            lens,
            focal,
            crop,
            aperture,
            distortion: true,
            tca: true,
            vignetting: true,
            vignetting_amount: 1.0,
        }
        .sanitized()
    }

    pub fn sanitized(self) -> Self {
        let l = lens::db().lens(self.lens);
        let (lo, hi) = l.focal_range();
        let widest = l.vignetting_apertures().first().copied().unwrap_or(8.0);
        Self {
            focal: clamp_or(self.focal, &(lo..=hi), lo),
            crop: clamp_or(self.crop, &CROP_FACTOR_RANGE, l.crop),
            aperture: clamp_or(self.aperture, &APERTURE_RANGE, widest),
            vignetting_amount: clamp_or(self.vignetting_amount, &VIGNETTING_AMOUNT_RANGE, 1.0),
            ..self
        }
    }

    pub fn validate(&self) -> Result<()> {
        let (lo, hi) = lens::db().lens(self.lens).focal_range();
        check_range("lens focal length", self.focal, &(lo..=hi))?;
        check_range("crop factor", self.crop, &CROP_FACTOR_RANGE)?;
        check_range("aperture", self.aperture, &APERTURE_RANGE)?;
        check_range(
            "vignetting amount",
            self.vignetting_amount,
            &VIGNETTING_AMOUNT_RANGE,
        )
    }
}

/// Lens corrections, applied before rotation and crop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LensParams {
    /// Lensfun distortion profile, if one was chosen.
    #[serde(
        deserialize_with = "lenient_profile",
        skip_serializing_if = "Option::is_none"
    )]
    pub profile: Option<LensProfile>,
    /// Manual radial distortion correction, -1..1, on top of the profile.
    /// Positive straightens barrel distortion (lines bowing outwards, typical
    /// of wide angles), negative straightens pincushion (lines bowing
    /// inwards, typical of telephotos). The result is scaled to fill the
    /// frame, so the size never changes.
    #[serde(deserialize_with = "nullable_f32")]
    pub distortion: f32,
    /// Manual vignetting correction, -1..1, on top of the profile: positive
    /// brightens the corners (up to one stop), negative darkens them.
    #[serde(deserialize_with = "nullable_f32")]
    pub vignetting: f32,
    /// Manual lateral chromatic aberration correction, -1..1, on top of the
    /// profile: positive moves the red (or blue) channel outwards relative
    /// to green, by up to 0.2% of the distance from the centre.
    #[serde(deserialize_with = "nullable_f32")]
    pub ca_red: f32,
    #[serde(deserialize_with = "nullable_f32")]
    pub ca_blue: f32,
}

impl LensParams {
    pub fn sanitized(self) -> Self {
        Self {
            profile: self.profile.map(LensProfile::sanitized),
            distortion: clamp_or(self.distortion, &DISTORTION_RANGE, 0.0),
            vignetting: clamp_or(self.vignetting, &VIGNETTING_RANGE, 0.0),
            ca_red: clamp_or(self.ca_red, &CA_RANGE, 0.0),
            ca_blue: clamp_or(self.ca_blue, &CA_RANGE, 0.0),
        }
    }

    /// These settings carried over to another photo, as when one photo's
    /// lens correction is used for a whole film strip. `lens_name` is the
    /// EXIF lens name of the photo they came from. The profile is kept if the
    /// photo has the same EXIF lens name; otherwise the photo's own lens is
    /// looked up, and without a match the profile is dropped (the manual
    /// sliders still apply). Focal length, aperture and crop factor come
    /// from the photo where it gives them; which corrections are on, the
    /// vignetting amount and the manual sliders are kept.
    pub fn for_photo(self, lens_name: &str, photo: &lens::PhotoLens) -> Self {
        let profile = self.profile.and_then(|p| {
            let id = if photo.lens_name == lens_name.trim() {
                p.lens
            } else {
                lens::db().match_exif(&photo.lens_name, &photo.make)?
            };
            Some(
                LensProfile {
                    lens: id,
                    focal: photo.focal.unwrap_or(p.focal),
                    crop: photo.crop.unwrap_or(p.crop),
                    aperture: photo.aperture.unwrap_or(p.aperture),
                    ..p
                }
                .sanitized(),
            )
        });
        Self { profile, ..self }
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(p) = &self.profile {
            p.validate()?;
        }
        check_range("distortion", self.distortion, &DISTORTION_RANGE)?;
        check_range("vignetting", self.vignetting, &VIGNETTING_RANGE)?;
        check_range("red fringe", self.ca_red, &CA_RANGE)?;
        check_range("blue fringe", self.ca_blue, &CA_RANGE)
    }
}

/// Perspective and straightening, in the orientation shown (after quarter
/// turns and mirroring). The result is scaled to fill the frame.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Perspective {
    /// -1..1: positive widens the top (fixes lines converging upwards, as
    /// from tilting the camera up at a building), negative the bottom.
    #[serde(deserialize_with = "nullable_f32")]
    pub vertical: f32,
    /// -1..1: positive widens the right side, negative the left.
    #[serde(deserialize_with = "nullable_f32")]
    pub horizontal: f32,
    /// Rotation in degrees, -20..20, positive clockwise.
    #[serde(deserialize_with = "nullable_f32")]
    pub straighten: f32,
}

impl Perspective {
    pub fn sanitized(self) -> Self {
        Self {
            vertical: clamp_or(self.vertical, &PERSPECTIVE_RANGE, 0.0),
            horizontal: clamp_or(self.horizontal, &PERSPECTIVE_RANGE, 0.0),
            straighten: clamp_or(self.straighten, &STRAIGHTEN_RANGE, 0.0),
        }
    }

    pub fn validate(&self) -> Result<()> {
        check_range("vertical perspective", self.vertical, &PERSPECTIVE_RANGE)?;
        check_range(
            "horizontal perspective",
            self.horizontal,
            &PERSPECTIVE_RANGE,
        )?;
        check_range("straighten", self.straighten, &STRAIGHTEN_RANGE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct EditParams {
    pub develop: DevelopParams,
    pub tone: ToneParams,
    pub lens: LensParams,
    pub perspective: Perspective,
    pub geometry: Geometry,
}

pub fn sidecar_path(image: &Path) -> PathBuf {
    let mut s = image.as_os_str().to_owned();
    s.push(".iyr.json");
    PathBuf::from(s)
}

impl EditParams {
    /// Brings every value into its valid range: out-of-range values are
    /// clamped, non-finite ones reset to their default and `rotate` is
    /// reduced modulo 4. The result always passes [`Self::validate`].
    pub fn sanitized(self) -> Self {
        Self {
            develop: self.develop.sanitized(),
            tone: self.tone.sanitized(),
            lens: self.lens.sanitized(),
            perspective: self.perspective.sanitized(),
            geometry: self.geometry.sanitized(),
        }
    }

    /// Errors on the first value outside its valid range (including NaN/inf).
    pub fn validate(&self) -> Result<()> {
        self.develop.validate()?;
        self.tone.validate()?;
        self.lens.validate()?;
        self.perspective.validate()?;
        self.geometry.validate()
    }

    /// Loads and sanitises the sidecar of `image`. `None` if there is no
    /// sidecar *or* it can't be read or parsed; use [`Self::try_load_sidecar`]
    /// to tell those apart.
    pub fn load_sidecar(image: &Path) -> Option<Self> {
        Self::try_load_sidecar(image).ok().flatten()
    }

    /// Like [`Self::load_sidecar`], but `Ok(None)` means "no sidecar" and
    /// `Err` means the sidecar exists but is unreadable or corrupt.
    pub fn try_load_sidecar(image: &Path) -> Result<Option<Self>> {
        let path = sidecar_path(image);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let params: Self =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        Ok(Some(params.sanitized()))
    }

    /// Writes the (sanitised) params next to `image`, or removes the sidecar
    /// if they are all defaults.
    pub fn save_sidecar(&self, image: &Path) -> Result<()> {
        let path = sidecar_path(image);
        // serde_json writes NaN/inf as `null`, so never write them.
        let params = self.sanitized();
        debug_assert!(params.validate().is_ok(), "{params:?}");
        if params == Self::default() {
            // Nothing to remember: don't litter the folder.
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    Err(e).with_context(|| format!("removing {}", path.display()))
                }
                _ => Ok(()),
            };
        }
        std::fs::write(&path, serde_json::to_string_pretty(&params)?)
            .with_context(|| format!("writing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone_values(t: &ToneParams) -> Vec<f32> {
        t.fields().iter().map(|f| f.1).collect()
    }

    fn write_sidecar(image: &Path, text: &str) {
        std::fs::write(sidecar_path(image), text).unwrap();
    }

    // ---- serde ----

    #[test]
    fn serde_round_trip() {
        let mut p = EditParams::default();
        p.tone.exposure = 1.25;
        p.develop.white_balance = WhiteBalance::Auto;
        p.geometry.crop = [0.1, 0.0, 0.05, 0.2];
        p.lens.distortion = -0.35;
        let s = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<EditParams>(&s).unwrap(), p);
    }

    #[test]
    fn serde_round_trip_every_enum_variant() {
        for wb in WhiteBalance::ALL {
            for dm in Demosaic::ALL {
                for hl in Highlights::ALL {
                    let mut p = EditParams::default();
                    p.develop.white_balance = wb;
                    p.develop.demosaic = dm;
                    p.develop.highlights = hl;
                    let s = serde_json::to_string(&p).unwrap();
                    assert_eq!(serde_json::from_str::<EditParams>(&s).unwrap(), p);
                }
            }
        }
    }

    #[test]
    fn missing_fields_default() {
        let p: EditParams = serde_json::from_str(r#"{"tone":{"exposure":0.5}}"#).unwrap();
        assert_eq!(p.tone.exposure, 0.5);
        assert_eq!(p.develop, DevelopParams::default());
    }

    #[test]
    fn empty_object_is_default() {
        let p: EditParams = serde_json::from_str("{}").unwrap();
        assert_eq!(p, EditParams::default());
        let p: EditParams =
            serde_json::from_str(r#"{"develop":{},"tone":{},"geometry":{}}"#).unwrap();
        assert_eq!(p, EditParams::default());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let p: EditParams = serde_json::from_str(
            r#"{"future":1,"tone":{"exposure":1.0,"clarity":0.3},"geometry":{"skew":2}}"#,
        )
        .unwrap();
        assert_eq!(p.tone.exposure, 1.0);
        assert_eq!(p.geometry, Geometry::default());
    }

    #[test]
    fn null_floats_become_nan_then_default() {
        let p: EditParams = serde_json::from_str(
            r#"{"develop":{"denoise":null},"tone":{"exposure":null,"tint":0.5},
                "geometry":{"crop":[null,0.1,null,0.2]}}"#,
        )
        .unwrap();
        assert!(p.develop.denoise.is_nan());
        assert!(p.tone.exposure.is_nan());
        let p = p.sanitized();
        assert_eq!(p.develop.denoise, 0.0);
        assert_eq!(p.tone.exposure, 0.0);
        assert_eq!(p.tone.tint, 0.5);
        assert_eq!(p.geometry.crop, [0.0, 0.1, 0.0, 0.2]);
    }

    #[test]
    fn wrong_types_are_errors() {
        for bad in [
            r#"{"tone":{"exposure":"1.0"}}"#,
            r#"{"tone":{"exposure":true}}"#,
            r#"{"geometry":{"rotate":-1}}"#,
            r#"{"geometry":{"rotate":256}}"#,
            r#"{"geometry":{"rotate":1.5}}"#,
            r#"{"geometry":{"crop":[0.1,0.1,0.1]}}"#,
            r#"{"geometry":{"crop":[0.1,0.1,0.1,0.1,0.1]}}"#,
            r#"{"geometry":{"crop":null}}"#,
            r#"{"geometry":{"flip_horizontal":1}}"#,
            r#"{"develop":{"denoise":"high"}}"#,
            "null",
            "42",
        ] {
            assert!(serde_json::from_str::<EditParams>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn invalid_enum_names_are_errors() {
        for bad in [
            r#"{"develop":{"white_balance":"Tungsten"}}"#,
            r#"{"develop":{"white_balance":"asshot"}}"#,
            r#"{"develop":{"demosaic":"AMaZE"}}"#,
            r#"{"develop":{"demosaic":3}}"#,
            r#"{"develop":{"highlights":""}}"#,
        ] {
            assert!(serde_json::from_str::<EditParams>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn huge_numbers_saturate_then_clamp() {
        // 1e300 overflows f32 to infinity; sanitising resets it.
        let p: EditParams =
            serde_json::from_str(r#"{"tone":{"exposure":1e300,"contrast":-1e30}}"#).unwrap();
        let p = p.sanitized();
        assert_eq!(p.tone.exposure, 0.0);
        assert_eq!(p.tone.contrast, -1.0);
    }

    // ---- enums ----

    #[test]
    fn enum_tables_are_complete_and_unique() {
        let codes: std::collections::HashSet<_> =
            Demosaic::ALL.iter().map(|d| d.libraw_code()).collect();
        assert_eq!(codes.len(), Demosaic::ALL.len());
        let codes: std::collections::HashSet<_> =
            Highlights::ALL.iter().map(|h| h.libraw_code()).collect();
        assert_eq!(codes.len(), Highlights::ALL.len());
        for l in WhiteBalance::ALL.map(WhiteBalance::label) {
            assert!(!l.is_empty());
        }
        for l in Demosaic::ALL.map(Demosaic::label) {
            assert!(!l.is_empty());
        }
        for l in Highlights::ALL.map(Highlights::label) {
            assert!(!l.is_empty());
        }
        assert!(WhiteBalance::ALL.contains(&WhiteBalance::default()));
        assert!(Demosaic::ALL.contains(&Demosaic::default()));
        assert!(Highlights::ALL.contains(&Highlights::default()));
    }

    #[test]
    fn enum_defaults_match_params_default() {
        let d = DevelopParams::default();
        assert_eq!(d.white_balance, WhiteBalance::default());
        assert_eq!(d.demosaic, Demosaic::default());
        assert_eq!(d.highlights, Highlights::default());
    }

    // ---- sanitising / validation ----

    #[test]
    fn default_is_valid_and_fixed_point() {
        let d = EditParams::default();
        d.validate().unwrap();
        assert_eq!(d.sanitized(), d);
    }

    #[test]
    fn in_range_values_untouched() {
        let mut p = EditParams::default();
        p.tone.exposure = -5.0;
        p.tone.contrast = 1.0;
        p.tone.tint = -1.0;
        p.tone.vibrance = 0.3;
        p.develop.denoise = 1000.0;
        p.geometry.rotate = 3;
        p.geometry.crop = [0.0, MAX_CROP, 0.2, 0.45];
        p.validate().unwrap();
        assert_eq!(p.sanitized(), p);
    }

    #[test]
    fn tone_out_of_range_clamped() {
        let t = ToneParams {
            exposure: 7.0,
            contrast: -3.0,
            highlights: 1.0001,
            shadows: -1.5,
            blacks: 2.0,
            saturation: -2.0,
            vibrance: 100.0,
            temperature: f32::MAX,
            tint: f32::MIN,
        };
        assert!(t.validate().is_err());
        let s = t.sanitized();
        assert_eq!(
            tone_values(&s),
            [5.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, 1.0, -1.0]
        );
        s.validate().unwrap();
    }

    #[test]
    fn exposure_negative_bound() {
        let t = ToneParams {
            exposure: -5.5,
            ..Default::default()
        };
        assert_eq!(t.sanitized().exposure, -5.0);
        // Exposure has its own wider range; 3 is fine there but not for contrast.
        let t = ToneParams {
            exposure: 3.0,
            contrast: 3.0,
            ..Default::default()
        };
        let s = t.sanitized();
        assert_eq!((s.exposure, s.contrast), (3.0, 1.0));
    }

    #[test]
    fn non_finite_tone_becomes_default() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let t = ToneParams {
                exposure: bad,
                contrast: bad,
                highlights: bad,
                shadows: bad,
                blacks: bad,
                saturation: bad,
                vibrance: bad,
                temperature: bad,
                tint: bad,
            };
            let err = t.validate().unwrap_err().to_string();
            assert!(err.contains("exposure"), "{err}");
            assert_eq!(t.sanitized(), ToneParams::default());
        }
    }

    #[test]
    fn validate_names_offending_field() {
        let t = ToneParams {
            vibrance: 1.5,
            ..Default::default()
        };
        let err = t.validate().unwrap_err().to_string();
        assert!(err.contains("vibrance"), "{err}");
    }

    #[test]
    fn denoise_constraints() {
        let d = |denoise| DevelopParams {
            denoise,
            ..Default::default()
        };
        assert_eq!(d(-1.0).sanitized().denoise, 0.0);
        assert_eq!(d(f32::NAN).sanitized().denoise, 0.0);
        assert_eq!(d(f32::INFINITY).sanitized().denoise, 0.0);
        assert_eq!(d(f32::NEG_INFINITY).sanitized().denoise, 0.0);
        assert_eq!(d(1e9).sanitized().denoise, 1e9);
        assert!(d(-0.1).validate().is_err());
        assert!(d(f32::NAN).validate().is_err());
        assert!(d(f32::INFINITY).validate().is_err());
        d(0.0).validate().unwrap();
        d(f32::MAX).validate().unwrap();
        // Enums are left alone.
        let p = DevelopParams {
            demosaic: Demosaic::Dht,
            denoise: -5.0,
            ..Default::default()
        };
        assert_eq!(p.sanitized().demosaic, Demosaic::Dht);
    }

    #[test]
    fn rotate_reduced_mod_4() {
        for (r, want) in [(0, 0), (3, 3), (4, 0), (5, 1), (255, 3)] {
            let g = Geometry {
                rotate: r,
                ..Default::default()
            };
            assert_eq!(g.sanitized().rotate, want, "{r}");
            assert_eq!(g.validate().is_ok(), r <= 3, "{r}");
        }
    }

    #[test]
    fn crop_clamped() {
        let g = Geometry {
            rotate: 1,
            flip_horizontal: true,
            crop: [-0.1, 0.5, f32::NAN, f32::INFINITY],
        };
        assert!(g.validate().is_err());
        let s = g.sanitized();
        assert_eq!(s.crop, [0.0, MAX_CROP, 0.0, 0.0]);
        assert_eq!((s.rotate, s.flip_horizontal), (1, true));
        s.validate().unwrap();
        // Each edge is named in the error.
        let g = Geometry {
            crop: [0.0, 0.0, 0.0, 0.46],
            ..Default::default()
        };
        assert!(g.validate().unwrap_err().to_string().contains("bottom"));
    }

    #[test]
    fn lens_sanitize_and_validate() {
        for (v, want) in [(0.5, 0.5), (3.0, 1.0), (-7.0, -1.0), (f32::NAN, 0.0)] {
            let l = LensParams {
                distortion: v,
                ..Default::default()
            };
            assert_eq!(l.validate().is_ok(), (-1.0..=1.0).contains(&v));
            assert_eq!(l.sanitized().distortion, want);
        }
        // Old sidecars without "lens" still load; null becomes the default.
        let p: EditParams = serde_json::from_str(r#"{"lens":{"distortion":null}}"#).unwrap();
        assert_eq!(p.sanitized(), EditParams::default());
    }

    #[test]
    fn lens_profile_sidecar() {
        let id = lens::db()
            .find_name("Canon EF 16-35mm f/2.8L II USM")
            .unwrap();
        let mut p = EditParams::default();
        p.lens.profile = Some(LensProfile {
            tca: false,
            ..LensProfile::new(id, 24.0, 1.6, 4.0)
        });
        let s = serde_json::to_string(&p).unwrap();
        assert!(s.contains("Canon EF 16-35mm f/2.8L II USM"), "{s}");
        assert_eq!(serde_json::from_str::<EditParams>(&s).unwrap(), p);
        // No profile: the key is left out entirely.
        let none = serde_json::to_string(&EditParams::default()).unwrap();
        assert!(!none.contains("profile"));
        // An unknown lens loads without a profile, other settings kept.
        let p: EditParams = serde_json::from_str(
            r#"{"lens":{"profile":{"lens":"Imaginary 1-2mm","focal":1,"crop":1},"distortion":0.2}}"#,
        )
        .unwrap();
        assert_eq!((p.lens.profile, p.lens.distortion), (None, 0.2));
        // Out-of-range focal / crop are clamped or reset by sanitising.
        let p: EditParams = serde_json::from_str(
            r#"{"lens":{"profile":{"lens":"Canon EF 16-35mm f/2.8L II USM","focal":300,"crop":null}}}"#,
        )
        .unwrap();
        assert!(p.validate().is_err());
        let prof = p.sanitized().lens.profile.unwrap();
        assert_eq!((prof.focal, prof.crop), (35.0, 1.0));
        assert!(p.sanitized().validate().is_ok());
        // Sidecars from before aperture and the toggles: every correction
        // on, aperture the lens's widest calibrated one.
        // Every correction on, as for a new profile.
        assert!(prof.distortion && prof.tca && prof.vignetting);
        let new = LensProfile::new(id, 24.0, 1.0, 4.0);
        assert!(new.distortion && new.tca && new.vignetting);
        assert_eq!(prof.vignetting_amount, 1.0);
        // The amount round-trips, and null or out of range is sanitised.
        let mut q = EditParams::default();
        q.lens.profile = Some(LensProfile {
            vignetting_amount: 0.45,
            ..prof
        });
        let json = serde_json::to_string(&q).unwrap();
        assert_eq!(serde_json::from_str::<EditParams>(&json).unwrap(), q);
        let wild: EditParams = serde_json::from_str(&json.replace("0.45", "7")).unwrap();
        assert!(wild.validate().is_err());
        assert_eq!(
            wild.sanitized().lens.profile.unwrap().vignetting_amount,
            2.0
        );
        let null: EditParams = serde_json::from_str(&json.replace("0.45", "null")).unwrap();
        assert_eq!(
            null.sanitized().lens.profile.unwrap().vignetting_amount,
            1.0
        );
        let widest = lens::db().lens(id).vignetting_apertures()[0];
        assert_eq!(prof.aperture, widest);
    }

    #[test]
    fn lens_settings_for_another_photo() {
        let db = lens::db();
        let sony = db
            .find_name("Sony E PZ 16-50mm f/3.5-5.6 OSS I/II")
            .unwrap();
        let template = LensParams {
            profile: Some(LensProfile {
                vignetting_amount: 0.45,
                tca: false,
                ..LensProfile::new(sony, 16.0, 1.534, 3.5)
            }),
            distortion: 0.1,
            vignetting: -0.2,
            ..Default::default()
        };
        let exif = "E PZ 16-50mm F3.5-5.6 OSS";
        let photo = |lens: &str, focal, aperture| lens::PhotoLens {
            focal,
            crop: Some(1.534),
            aperture,
            lens_name: lens.into(),
            make: "Sony".into(),
            ..Default::default()
        };
        // Same lens: its focal length and aperture, everything else kept.
        let l = template.for_photo(exif, &photo(exif, Some(35.0), Some(8.0)));
        let p = l.profile.unwrap();
        assert_eq!((p.lens, p.focal, p.aperture), (sony, 35.0, 8.0));
        assert_eq!(
            (p.tca, p.vignetting, p.vignetting_amount),
            (false, true, 0.45)
        );
        assert_eq!((l.distortion, l.vignetting), (0.1, -0.2));
        // What the photo doesn't say comes from the template.
        let p = template
            .for_photo(exif, &photo(exif, None, None))
            .profile
            .unwrap();
        assert_eq!((p.focal, p.aperture), (16.0, 3.5));
        // Another lens in the database: that lens's profile.
        let other = "FE 28-70mm F3.5-5.6 OSS";
        let p = template
            .for_photo(exif, &photo(other, Some(50.0), Some(5.6)))
            .profile
            .unwrap();
        assert!(
            db.lens(p.lens).label().contains("28-70"),
            "{}",
            db.lens(p.lens).label()
        );
        assert_eq!((p.focal, p.vignetting_amount), (50.0, 0.45));
        // An unknown lens: no profile, the manual sliders still apply.
        let l = template.for_photo(exif, &photo("Mystery 12mm", Some(12.0), None));
        assert_eq!((l.profile, l.distortion), (None, 0.1));
        // No profile stays no profile.
        let none = LensParams {
            profile: None,
            ..template
        };
        assert_eq!(none.for_photo(exif, &photo(exif, Some(20.0), None)), none);
    }

    #[test]
    fn new_lens_and_perspective_settings() {
        for (v, ok) in [(0.5, true), (1.0, true), (1.5, false), (f32::NAN, false)] {
            let l = LensParams {
                vignetting: v,
                ca_red: v,
                ca_blue: -v,
                ..Default::default()
            };
            assert_eq!(l.validate().is_ok(), ok, "{v}");
            let p = Perspective {
                vertical: v,
                horizontal: -v,
                straighten: v * 20.0,
            };
            assert_eq!(p.validate().is_ok(), ok, "{v}");
            assert!(l.sanitized().validate().is_ok() && p.sanitized().validate().is_ok());
        }
        let p = Perspective {
            straighten: 45.0,
            ..Default::default()
        };
        assert_eq!(p.sanitized().straighten, 20.0);
        // Round trip, and old sidecars without them load as zero.
        let e = EditParams {
            lens: LensParams {
                vignetting: 0.3,
                ca_red: -0.2,
                ca_blue: 0.1,
                ..Default::default()
            },
            perspective: Perspective {
                vertical: 0.4,
                horizontal: -0.1,
                straighten: 2.5,
            },
            ..Default::default()
        };
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<EditParams>(&s).unwrap(), e);
        let old: EditParams = serde_json::from_str(r#"{"lens":{"distortion":0.1}}"#).unwrap();
        assert_eq!(
            (old.lens.vignetting, old.perspective),
            (0.0, Perspective::default())
        );
    }

    #[test]
    fn has_crop_edge_cases() {
        assert!(!Geometry::default().has_crop());
        let g = |crop| Geometry {
            crop,
            ..Default::default()
        };
        assert!(g([0.0, 0.0, 0.0, f32::MIN_POSITIVE]).has_crop());
        assert!(!g([-0.0, 0.0, 0.0, 0.0]).has_crop());
        assert!(!g([-0.2, 0.0, 0.0, 0.0]).has_crop());
        assert!(!g([f32::NAN; 4]).has_crop());
        assert!(!g([-0.2, f32::NAN, 0.0, 0.0]).sanitized().has_crop());
    }

    #[test]
    fn sanitized_is_idempotent_and_valid() {
        let vals = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -1e9,
            -5.0,
            -1.0,
            -0.0,
            0.0,
            0.45,
            0.5,
            1.0,
            5.0,
            1e9,
        ];
        for &v in &vals {
            let p = EditParams {
                develop: DevelopParams {
                    denoise: v,
                    ..Default::default()
                },
                tone: ToneParams {
                    exposure: v,
                    contrast: v,
                    highlights: v,
                    shadows: v,
                    blacks: v,
                    saturation: v,
                    vibrance: v,
                    temperature: v,
                    tint: v,
                },
                lens: LensParams {
                    profile: None,
                    distortion: v,
                    vignetting: v,
                    ca_red: v,
                    ca_blue: v,
                },
                perspective: Perspective {
                    vertical: v,
                    horizontal: v,
                    straighten: v * 10.0,
                },
                geometry: Geometry {
                    rotate: v.abs().min(255.0) as u8,
                    flip_horizontal: false,
                    crop: [v; 4],
                },
            };
            let s = p.sanitized();
            s.validate().unwrap_or_else(|e| panic!("{v}: {e}"));
            assert_eq!(s.sanitized(), s, "{v}");
        }
    }

    // ---- sidecar path ----

    #[test]
    fn sidecar_path_appends_suffix() {
        assert_eq!(
            sidecar_path(Path::new("/a/b/IMG_0001.CR3")),
            Path::new("/a/b/IMG_0001.CR3.iyr.json")
        );
        assert_eq!(sidecar_path(Path::new("x")), Path::new("x.iyr.json"));
        assert_eq!(
            sidecar_path(Path::new("dir.d/no_ext")),
            Path::new("dir.d/no_ext.iyr.json")
        );
        // Never replaces an extension.
        assert_eq!(
            sidecar_path(Path::new("a.tar.gz")),
            Path::new("a.tar.gz.iyr.json")
        );
        assert_eq!(sidecar_path(Path::new("")), Path::new(".iyr.json"));
    }

    #[test]
    fn sidecar_path_unicode_and_spaces() {
        assert_eq!(
            sidecar_path(Path::new("/фото/日本 sp ace/ü.nef")),
            Path::new("/фото/日本 sp ace/ü.nef.iyr.json")
        );
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_path_non_utf8() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let p = Path::new(OsStr::from_bytes(b"/tmp/\xff\xfe.dng"));
        assert_eq!(
            sidecar_path(p).as_os_str().as_bytes(),
            b"/tmp/\xff\xfe.dng.iyr.json"
        );
    }

    // ---- load / save ----

    #[test]
    fn save_then_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("IMG 1 ü.ARW");
        let mut p = EditParams::default();
        p.tone.exposure = -2.5;
        p.develop.demosaic = Demosaic::Dcb;
        p.geometry.rotate = 2;
        p.geometry.crop = [0.1, 0.2, 0.3, 0.4];
        p.save_sidecar(&img).unwrap();
        assert!(sidecar_path(&img).exists());
        assert!(!img.exists(), "only the sidecar is written");
        assert_eq!(EditParams::load_sidecar(&img), Some(p));
        assert_eq!(EditParams::try_load_sidecar(&img).unwrap(), Some(p));
    }

    #[test]
    fn save_overwrites_existing() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.nef");
        let mut p = EditParams::default();
        p.tone.contrast = 0.5;
        p.save_sidecar(&img).unwrap();
        p.tone.contrast = -0.5;
        p.save_sidecar(&img).unwrap();
        assert_eq!(EditParams::load_sidecar(&img).unwrap().tone.contrast, -0.5);
    }

    #[test]
    fn load_missing_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("none.raf");
        assert_eq!(EditParams::load_sidecar(&img), None);
        assert_eq!(EditParams::try_load_sidecar(&img).unwrap(), None);
        // Parent directory that doesn't exist either.
        let img = dir.path().join("no/such/dir/x.raf");
        assert_eq!(EditParams::try_load_sidecar(&img).unwrap(), None);
    }

    #[test]
    fn save_default_writes_nothing_and_removes_existing() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.dng");
        EditParams::default().save_sidecar(&img).unwrap();
        assert!(!sidecar_path(&img).exists());

        let mut p = EditParams::default();
        p.geometry.flip_horizontal = true;
        p.save_sidecar(&img).unwrap();
        assert!(sidecar_path(&img).exists());
        EditParams::default().save_sidecar(&img).unwrap();
        assert!(!sidecar_path(&img).exists());
        // Removing again (already gone) is fine.
        EditParams::default().save_sidecar(&img).unwrap();
    }

    #[test]
    fn save_default_in_missing_dir_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("missing/a.dng");
        EditParams::default().save_sidecar(&img).unwrap();
    }

    #[test]
    fn save_into_missing_dir_errors() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("missing/a.dng");
        let mut p = EditParams::default();
        p.tone.tint = 0.1;
        let err = p.save_sidecar(&img).unwrap_err();
        assert!(format!("{err:#}").contains("a.dng.iyr.json"), "{err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn save_into_readonly_dir_errors() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ro = dir.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let img = ro.join("a.dng");
        let mut p = EditParams::default();
        p.tone.tint = 0.1;
        let res = p.save_sidecar(&img);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Root ignores permissions; only assert when they apply.
        if !sidecar_path(&img).exists() {
            assert!(res.is_err());
        }
    }

    #[test]
    fn save_sanitizes_non_finite() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.cr2");
        let mut p = EditParams::default();
        p.tone.exposure = f32::NAN;
        p.tone.contrast = 0.25;
        p.develop.denoise = f32::INFINITY;
        p.geometry.crop[0] = 9.0;
        p.save_sidecar(&img).unwrap();
        let text = std::fs::read_to_string(sidecar_path(&img)).unwrap();
        assert!(!text.contains("null"), "{text}");
        let back = EditParams::load_sidecar(&img).unwrap();
        assert_eq!(back, p.sanitized());
        assert_eq!(back.tone.contrast, 0.25);
    }

    #[test]
    fn save_only_non_finite_counts_as_default() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.cr2");
        let mut p = EditParams::default();
        p.tone.exposure = f32::NAN;
        p.save_sidecar(&img).unwrap();
        assert!(!sidecar_path(&img).exists());
    }

    #[test]
    fn load_sanitizes_out_of_range() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.orf");
        write_sidecar(
            &img,
            r#"{"develop":{"denoise":-50},
                "tone":{"exposure":12,"saturation":-4,"tint":null},
                "geometry":{"rotate":7,"crop":[0.9,-1,0.1,null]}}"#,
        );
        let p = EditParams::load_sidecar(&img).unwrap();
        p.validate().unwrap();
        assert_eq!(p.develop.denoise, 0.0);
        assert_eq!(p.tone.exposure, 5.0);
        assert_eq!(p.tone.saturation, -1.0);
        assert_eq!(p.tone.tint, 0.0);
        assert_eq!(p.geometry.rotate, 3);
        assert_eq!(p.geometry.crop, [MAX_CROP, 0.0, 0.1, 0.0]);
    }

    #[test]
    fn load_corrupt_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.pef");
        for bad in [
            "",
            "   \n",
            "{",
            r#"{"tone":{"exposure":1.0}"#,
            "not json",
            r#"{"develop":{"demosaic":"Nope"}}"#,
            r#"{"tone":{"exposure":"loud"}}"#,
            "[1]",
            "NaN",
            r#"{"tone":{"exposure":NaN}}"#,
        ] {
            write_sidecar(&img, bad);
            assert_eq!(EditParams::load_sidecar(&img), None, "{bad:?}");
            let err = EditParams::try_load_sidecar(&img).unwrap_err();
            assert!(format!("{err:#}").contains("parsing"), "{bad:?}: {err:#}");
        }
    }

    #[test]
    fn load_non_utf8_sidecar_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.pef");
        std::fs::write(sidecar_path(&img), b"{\"tone\":\xff}").unwrap();
        assert_eq!(EditParams::load_sidecar(&img), None);
        assert!(EditParams::try_load_sidecar(&img).is_err());
    }

    #[test]
    fn load_sidecar_with_bom_is_error() {
        // serde_json rejects a UTF-8 BOM; make sure we don't panic.
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.pef");
        write_sidecar(&img, "\u{feff}{}");
        assert!(EditParams::try_load_sidecar(&img).is_err());
    }

    #[test]
    fn load_sidecar_that_is_a_directory_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.rw2");
        std::fs::create_dir(sidecar_path(&img)).unwrap();
        assert_eq!(EditParams::load_sidecar(&img), None);
        let err = EditParams::try_load_sidecar(&img).unwrap_err();
        assert!(format!("{err:#}").contains("reading"), "{err:#}");
        // Saving defaults can't remove a directory either.
        assert!(EditParams::default().save_sidecar(&img).is_err());
    }

    #[test]
    fn load_unknown_fields_in_file() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.rw2");
        write_sidecar(&img, r#"{"version":2,"tone":{"exposure":0.5,"dehaze":1}}"#);
        assert_eq!(EditParams::load_sidecar(&img).unwrap().tone.exposure, 0.5);
    }

    #[test]
    fn load_empty_object_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.rw2");
        write_sidecar(&img, "{}");
        assert_eq!(EditParams::load_sidecar(&img), Some(EditParams::default()));
    }
}
