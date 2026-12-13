//! Writing processed images to portable formats.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use image::codecs::avif::AvifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::codecs::tiff::TiffEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::{self, FilterType};
use image::{DynamicImage, ExtendedColorType, ImageEncoder};
use serde::{Deserialize, Serialize};

use crate::libraw::Rgb16Image;
use crate::metadata::RawMetadata;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default, clap::ValueEnum,
)]
pub enum Format {
    #[default]
    #[value(alias = "jpeg")]
    Jpg,
    Png,
    #[value(alias = "tif")]
    Tiff,
    Webp,
    Avif,
}

impl Format {
    pub const ALL: [Self; 5] = [Self::Jpg, Self::Png, Self::Tiff, Self::Webp, Self::Avif];

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpg => "jpg",
            Self::Png => "png",
            Self::Tiff => "tif",
            Self::Webp => "webp",
            Self::Avif => "avif",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Jpg => "JPEG",
            Self::Png => "PNG",
            Self::Tiff => "TIFF",
            Self::Webp => "WebP (lossless)",
            Self::Avif => "AVIF",
        }
    }
    pub fn supports_16bit(self) -> bool {
        matches!(self, Self::Png | Self::Tiff)
    }
    pub fn has_quality(self) -> bool {
        matches!(self, Self::Jpg | Self::Avif)
    }
    pub fn supports_exif(self) -> bool {
        matches!(self, Self::Jpg | Self::Png | Self::Webp)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportOptions {
    pub format: Format,
    /// 1..=100 (JPEG, AVIF).
    pub quality: u8,
    /// Write 16 bits per channel where the format allows it.
    pub sixteen_bit: bool,
    /// Longest edge in pixels; `None` keeps full size.
    pub max_size: Option<u32>,
    pub write_exif: bool,
    /// AVIF encoder speed 1 (slow, small) ..= 10 (fast).
    pub avif_speed: u8,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: Format::Jpg,
            quality: 90,
            sixteen_bit: true,
            max_size: None,
            write_exif: true,
            avif_speed: 6,
        }
    }
}

/// Valid JPEG/AVIF quality values.
pub const QUALITY_RANGE: RangeInclusive<u8> = 1..=100;
/// Valid AVIF encoder speeds (1 = slowest/smallest).
pub const AVIF_SPEED_RANGE: RangeInclusive<u8> = 1..=10;

impl ExportOptions {
    /// Reject options that cannot be honoured (e.g. `max_size == Some(0)`).
    ///
    /// Quality and AVIF speed are *not* rejected here: they are clamped by
    /// [`ExportOptions::normalized`], so old or hand-edited configs still work.
    pub fn validate(&self) -> Result<()> {
        if self.max_size == Some(0) {
            bail!("maximum size must be at least 1 pixel");
        }
        Ok(())
    }

    /// Copy with quality and AVIF speed clamped into their valid ranges.
    pub fn normalized(&self) -> Self {
        Self {
            quality: self
                .quality
                .clamp(*QUALITY_RANGE.start(), *QUALITY_RANGE.end()),
            avif_speed: self
                .avif_speed
                .clamp(*AVIF_SPEED_RANGE.start(), *AVIF_SPEED_RANGE.end()),
            ..*self
        }
    }
}

/// Output size for an image of `w`×`h` limited to `max_size` on its longest edge.
///
/// The longest edge becomes exactly `max_size` (never upscales); the other
/// edge is rounded and kept at least 1 pixel.
pub fn fit_size(w: u32, h: u32, max_size: Option<u32>) -> (u32, u32) {
    let long = w.max(h);
    match max_size {
        Some(max) if long > max && max > 0 => {
            let scale = |v: u32| {
                if v == long {
                    max
                } else {
                    // Integer rounding of v * max / long.
                    let r = (v as u128 * max as u128 * 2 + long as u128) / (long as u128 * 2);
                    (r as u32).max(1)
                }
            };
            (scale(w), scale(h))
        }
        _ => (w, h),
    }
}

/// `<dir>/<stem>.<ext>`, where `<stem>` is the input's file name without its
/// last extension (`a.b.arw` → `a.b.jpg`, `.hidden` → `.hidden.jpg`). Inputs
/// without a file name fall back to `image`.
pub fn output_path(input: &Path, out_dir: &Path, format: Format) -> PathBuf {
    let mut name: OsString = input
        .file_stem()
        .filter(|s| !s.is_empty())
        .map_or_else(|| "image".into(), OsStr::to_os_string);
    name.push(".");
    name.push(format.extension());
    out_dir.join(name)
}

/// Encode a display-referred (sRGB) 16-bit image to `path`.
///
/// Quality and AVIF speed are clamped to their valid ranges; invalid options
/// (see [`ExportOptions::validate`]) and empty images are errors. If encoding
/// fails, the partially written file is removed.
pub fn write_image(
    img: &Rgb16Image,
    opts: &ExportOptions,
    meta: Option<&RawMetadata>,
    path: &Path,
) -> Result<()> {
    let opts = opts.normalized();
    opts.validate()?;
    if img.width() == 0 || img.height() == 0 {
        bail!(
            "cannot export an empty image ({}×{})",
            img.width(),
            img.height()
        );
    }
    let resized;
    let img = match fit_size(img.width(), img.height(), opts.max_size) {
        size if size == img.dimensions() => img,
        (w, h) => {
            resized = imageops::resize(img, w, h, FilterType::Lanczos3);
            &resized
        }
    };
    let (w, h) = img.dimensions();

    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    if let Err(e) = encode(img, &opts, file) {
        let _ = std::fs::remove_file(path);
        return Err(e.context(format!(
            "encoding {} as {}",
            path.display(),
            opts.format.label()
        )));
    }

    if opts.write_exif
        && opts.format.supports_exif()
        && let Some(meta) = meta
        && meta.is_raw
        && let Err(e) = write_exif(path, meta).and_then(|_| {
            if opts.format == Format::Webp {
                fix_webp_canvas(path, w, h)
            } else {
                Ok(())
            }
        })
    {
        eprintln!("warning: could not write EXIF to {}: {e:#}", path.display());
    }
    Ok(())
}

/// Number of bytes `img` encodes to with `opts`, at its current size (no
/// resizing, no EXIF). Used to estimate export sizes.
pub fn encoded_len(img: &Rgb16Image, opts: &ExportOptions) -> Result<u64> {
    /// Discards bytes, keeping the length the file would have had.
    /// TIFF seeks back to patch offsets, so track the position too.
    #[derive(Default)]
    struct Counter {
        pos: u64,
        len: u64,
    }
    impl Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.pos += buf.len() as u64;
            self.len = self.len.max(self.pos);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Seek for Counter {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            let base = match to {
                SeekFrom::Start(n) => n as i128,
                SeekFrom::End(d) => self.len as i128 + d as i128,
                SeekFrom::Current(d) => self.pos as i128 + d as i128,
            };
            self.pos = u64::try_from(base).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before start")
            })?;
            Ok(self.pos)
        }
    }
    if img.width() == 0 || img.height() == 0 {
        bail!("cannot encode an empty image");
    }
    let mut c = Counter::default();
    encode(img, &opts.normalized(), &mut c)?;
    Ok(c.len)
}

fn encode(img: &Rgb16Image, opts: &ExportOptions, sink: impl Write + Seek) -> Result<()> {
    let (w, h) = img.dimensions();
    let sixteen = opts.sixteen_bit && opts.format.supports_16bit();
    let rgb8 = || DynamicImage::ImageRgb16(img.clone()).into_rgb8();
    // image's encoders take 16-bit samples as native-endian bytes.
    let rgb16 = || -> Vec<u8> { img.as_raw().iter().flat_map(|v| v.to_ne_bytes()).collect() };
    let mut out = BufWriter::new(sink);

    match (opts.format, sixteen) {
        (Format::Jpg, _) => {
            JpegEncoder::new_with_quality(&mut out, opts.quality).write_image(
                &rgb8(),
                w,
                h,
                ExtendedColorType::Rgb8,
            )?;
        }
        (Format::Png, true) => {
            PngEncoder::new_with_quality(&mut out, CompressionType::Default, PngFilter::Adaptive)
                .write_image(&rgb16(), w, h, ExtendedColorType::Rgb16)?;
        }
        (Format::Png, false) => {
            PngEncoder::new_with_quality(&mut out, CompressionType::Default, PngFilter::Adaptive)
                .write_image(&rgb8(), w, h, ExtendedColorType::Rgb8)?;
        }
        (Format::Tiff, true) => {
            TiffEncoder::new(&mut out).write_image(&rgb16(), w, h, ExtendedColorType::Rgb16)?;
        }
        (Format::Tiff, false) => {
            TiffEncoder::new(&mut out).write_image(&rgb8(), w, h, ExtendedColorType::Rgb8)?;
        }
        (Format::Webp, _) => {
            WebPEncoder::new_lossless(&mut out).write_image(
                &rgb8(),
                w,
                h,
                ExtendedColorType::Rgb8,
            )?;
        }
        (Format::Avif, _) => {
            AvifEncoder::new_with_speed_quality(&mut out, opts.avif_speed, opts.quality)
                .write_image(&rgb8(), w, h, ExtendedColorType::Rgb8)?;
        }
    }
    // Surface write errors (e.g. disk full) that dropping the BufWriter would hide.
    out.flush()?;
    Ok(())
}

fn rational(v: f32, den: u32) -> little_exif::rational::uR64 {
    little_exif::rational::uR64 {
        nominator: (v * den as f32).round() as u32,
        denominator: den,
    }
}

fn write_exif(path: &Path, meta: &RawMetadata) -> Result<()> {
    use little_exif::exif_tag::ExifTag;
    use little_exif::metadata::Metadata;

    if !meta.is_raw {
        return Ok(());
    }
    let mut m = Metadata::new();
    m.set_tag(ExifTag::Software(format!(
        "iyr {}",
        env!("CARGO_PKG_VERSION")
    )));
    m.set_tag(ExifTag::Orientation(vec![1]));
    if !meta.make.is_empty() {
        m.set_tag(ExifTag::Make(meta.make.clone()));
    }
    if !meta.model.is_empty() {
        m.set_tag(ExifTag::Model(meta.model.clone()));
    }
    if !meta.lens.is_empty() {
        m.set_tag(ExifTag::LensModel(meta.lens.clone()));
    }
    if !meta.artist.is_empty() {
        m.set_tag(ExifTag::Artist(meta.artist.clone()));
    }
    if meta.iso > 0.0 {
        m.set_tag(ExifTag::ISO(vec![meta.iso.round().min(65535.0) as u16]));
    }
    if meta.shutter > 0.0 {
        let r = if meta.shutter < 1.0 {
            little_exif::rational::uR64 {
                nominator: 1,
                denominator: (1.0 / meta.shutter).round() as u32,
            }
        } else {
            rational(meta.shutter, 10)
        };
        m.set_tag(ExifTag::ExposureTime(vec![r]));
    }
    if meta.aperture > 0.0 {
        m.set_tag(ExifTag::FNumber(vec![rational(meta.aperture, 10)]));
    }
    if meta.focal_length > 0.0 {
        m.set_tag(ExifTag::FocalLength(vec![rational(meta.focal_length, 10)]));
    }
    if let Some(d) = meta.exif_date() {
        m.set_tag(ExifTag::DateTimeOriginal(d));
    }
    m.write_to_file(path).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// little_exif writes the WebP VP8X canvas size with width and height swapped,
/// which makes decoders reject the file. Rewrite it with the real size.
/// Files that are not extended (VP8X) WebP are left untouched.
fn fix_webp_canvas(path: &Path, w: u32, h: u32) -> Result<()> {
    const MAX: u32 = 1 << 24;
    if !(1..=MAX).contains(&w) || !(1..=MAX).contains(&h) {
        bail!("invalid WebP canvas size {w}×{h}");
    }
    let mut data = std::fs::read(path)?;
    if data.len() >= 30
        && &data[0..4] == b"RIFF"
        && &data[8..12] == b"WEBP"
        && &data[12..16] == b"VP8X"
        && u32::from_le_bytes([data[16], data[17], data[18], data[19]]) >= 10
    {
        data[24..27].copy_from_slice(&(w - 1).to_le_bytes()[..3]);
        data[27..30].copy_from_slice(&(h - 1).to_le_bytes()[..3]);
        std::fs::write(path, data)?;
    }
    Ok(())
}

/// Check that an output file can be written (used by the CLI before heavy work).
pub fn ensure_writable(path: &Path, overwrite: bool) -> Result<()> {
    if path.is_dir() {
        bail!("{} is a directory", path.display());
    }
    if path.exists() && !overwrite {
        bail!("{} already exists (use --overwrite)", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ColorType, GenericImageView};
    use little_exif::exif_tag::ExifTag;
    use little_exif::metadata::Metadata;
    use tempfile::TempDir;

    fn gradient(w: u32, h: u32) -> Rgb16Image {
        Rgb16Image::from_fn(w, h, |x, y| {
            let r = (x * 65535 / w.max(2).saturating_sub(1).max(1)).min(65535) as u16;
            let g = (y * 65535 / h.max(2).saturating_sub(1).max(1)).min(65535) as u16;
            image::Rgb([r, g, 0x1234])
        })
    }

    fn raw_meta() -> RawMetadata {
        RawMetadata {
            file_name: "test.arw".into(),
            make: "Sony".into(),
            model: "ILCE-7M3".into(),
            lens: "FE 35mm F1.8".into(),
            artist: "Tester".into(),
            iso: 400.0,
            shutter: 1.0 / 250.0,
            aperture: 2.8,
            focal_length: 35.0,
            timestamp: 1_700_000_000,
            is_raw: true,
            ..Default::default()
        }
    }

    fn opts(format: Format) -> ExportOptions {
        ExportOptions {
            format,
            ..Default::default()
        }
    }

    fn is_avif(path: &Path) -> bool {
        let data = std::fs::read(path).unwrap();
        data.len() > 12 && &data[4..8] == b"ftyp" && &data[8..12] == b"avif"
    }

    fn exif_make(path: &Path) -> Option<String> {
        let m = Metadata::new_from_path(path).ok()?;
        m.get_tag(&ExifTag::Make(String::new()))
            .find_map(|t| match t {
                ExifTag::Make(s) => Some(s.trim_end_matches('\0').to_string()),
                _ => None,
            })
    }

    fn exif_model(path: &Path) -> Option<String> {
        let m = Metadata::new_from_path(path).ok()?;
        m.get_tag(&ExifTag::Model(String::new()))
            .find_map(|t| match t {
                ExifTag::Model(s) => Some(s.trim_end_matches('\0').to_string()),
                _ => None,
            })
    }

    // ---- Format helpers -------------------------------------------------

    #[test]
    fn format_extensions_are_unique_and_recognised() {
        let mut seen = std::collections::HashSet::new();
        for f in Format::ALL {
            assert!(seen.insert(f.extension()), "duplicate extension {f:?}");
            assert!(!f.label().is_empty());
            let p = PathBuf::from(format!("x.{}", f.extension()));
            assert!(crate::pipeline::is_supported(&p), "{f:?} not readable back");
            assert!(!crate::pipeline::is_raw(&p));
            assert!(image::ImageFormat::from_extension(f.extension()).is_some());
        }
        assert_eq!(seen.len(), 5);
        assert_eq!(Format::default(), Format::Jpg);
    }

    #[test]
    fn format_capabilities() {
        use Format::*;
        assert_eq!(Format::ALL.iter().filter(|f| f.supports_16bit()).count(), 2);
        assert!(Png.supports_16bit() && Tiff.supports_16bit());
        assert!(Jpg.has_quality() && Avif.has_quality());
        assert!(!Png.has_quality() && !Tiff.has_quality() && !Webp.has_quality());
        assert!(Jpg.supports_exif() && Png.supports_exif() && Webp.supports_exif());
        assert!(!Tiff.supports_exif() && !Avif.supports_exif());
    }

    #[test]
    fn format_value_enum_aliases() {
        use clap::ValueEnum;
        assert_eq!(Format::from_str("jpeg", true).unwrap(), Format::Jpg);
        assert_eq!(Format::from_str("JPG", true).unwrap(), Format::Jpg);
        assert_eq!(Format::from_str("tif", false).unwrap(), Format::Tiff);
        assert_eq!(Format::from_str("tiff", false).unwrap(), Format::Tiff);
        assert!(Format::from_str("gif", true).is_err());
        assert!(Format::from_str("", true).is_err());
    }

    // ---- output_path ----------------------------------------------------

    #[test]
    fn output_path_cases() {
        let out = Path::new("/out");
        let op = |i: &str, f| output_path(Path::new(i), out, f);
        assert_eq!(
            op("/in/photo.arw", Format::Jpg),
            Path::new("/out/photo.jpg")
        );
        assert_eq!(op("photo", Format::Png), Path::new("/out/photo.png"));
        assert_eq!(op("a.b.c.ARW", Format::Tiff), Path::new("/out/a.b.c.tif"));
        assert_eq!(op("v1.0", Format::Webp), Path::new("/out/v1.webp"));
        assert_eq!(
            op("фото 写真.NEF", Format::Webp),
            Path::new("/out/фото 写真.webp")
        );
        assert_eq!(op(".hidden", Format::Avif), Path::new("/out/.hidden.avif"));
        assert_eq!(
            op(".hidden.dng", Format::Jpg),
            Path::new("/out/.hidden.jpg")
        );
        assert_eq!(op("photo.arw", Format::Jpg), Path::new("/out/photo.jpg"));
        // No usable file name: fall back instead of mangling the folder name.
        assert_eq!(op("/", Format::Jpg), Path::new("/out/image.jpg"));
        assert_eq!(op("", Format::Jpg), Path::new("/out/image.jpg"));
        assert_eq!(op("..", Format::Jpg), Path::new("/out/image.jpg"));
        assert_eq!(
            output_path(Path::new("x.arw"), Path::new(""), Format::Png),
            Path::new("x.png")
        );
        assert_eq!(
            output_path(Path::new("x.arw"), Path::new("rel/dir.d/"), Format::Png),
            Path::new("rel/dir.d/x.png")
        );
    }

    #[test]
    fn output_path_distinguishes_multi_dot_inputs() {
        let out = Path::new("/o");
        assert_ne!(
            output_path(Path::new("a.1.arw"), out, Format::Jpg),
            output_path(Path::new("a.2.arw"), out, Format::Jpg)
        );
    }

    // ---- options --------------------------------------------------------

    #[test]
    fn options_serde_defaults() {
        let o: ExportOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(o, ExportOptions::default());
        let o: ExportOptions =
            serde_json::from_str(r#"{"quality":50,"format":"Png","bogus":[1,2]}"#).unwrap();
        assert_eq!(o.quality, 50);
        assert_eq!(o.format, Format::Png);
        assert_eq!(o.avif_speed, 6);
        assert!(o.sixteen_bit && o.write_exif && o.max_size.is_none());
        let o: ExportOptions = serde_json::from_str(r#"{"max_size":1200}"#).unwrap();
        assert_eq!(o.max_size, Some(1200));
        assert!(serde_json::from_str::<ExportOptions>(r#"{"format":"Gif"}"#).is_err());
        assert!(serde_json::from_str::<ExportOptions>(r#"{"quality":300}"#).is_err());
        assert!(serde_json::from_str::<ExportOptions>(r#"{"quality":-1}"#).is_err());
        let o = ExportOptions {
            format: Format::Avif,
            quality: 1,
            sixteen_bit: false,
            max_size: Some(7),
            write_exif: false,
            avif_speed: 10,
        };
        let s = serde_json::to_string(&o).unwrap();
        assert_eq!(serde_json::from_str::<ExportOptions>(&s).unwrap(), o);
    }

    #[test]
    fn options_normalize_and_validate() {
        let o = ExportOptions {
            quality: 0,
            avif_speed: 0,
            ..Default::default()
        }
        .normalized();
        assert_eq!((o.quality, o.avif_speed), (1, 1));
        let o = ExportOptions {
            quality: 255,
            avif_speed: 255,
            ..Default::default()
        }
        .normalized();
        assert_eq!((o.quality, o.avif_speed), (100, 10));
        assert_eq!(
            ExportOptions::default().normalized(),
            ExportOptions::default()
        );
        assert!(ExportOptions::default().validate().is_ok());
        let zero = ExportOptions {
            max_size: Some(0),
            ..Default::default()
        };
        assert!(zero.validate().is_err());
        assert!(
            ExportOptions {
                max_size: Some(1),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn fit_size_cases() {
        assert_eq!(fit_size(3000, 2000, None), (3000, 2000));
        assert_eq!(fit_size(3000, 2000, Some(1000)), (1000, 667));
        assert_eq!(fit_size(2000, 3000, Some(1000)), (667, 1000));
        assert_eq!(fit_size(40, 24, Some(16)), (16, 10));
        assert_eq!(fit_size(100, 100, Some(33)), (33, 33));
        assert_eq!(fit_size(3, 2, Some(2)), (2, 1));
        assert_eq!(fit_size(10_000, 1, Some(100)), (100, 1));
        assert_eq!(fit_size(1, 10_000, Some(100)), (1, 100));
        assert_eq!(fit_size(500, 400, Some(1)), (1, 1));
        // Never upscale.
        assert_eq!(fit_size(500, 400, Some(500)), (500, 400));
        assert_eq!(fit_size(500, 400, Some(5000)), (500, 400));
        assert_eq!(fit_size(1, 1, Some(1)), (1, 1));
        // Zero is treated as "no limit" here; write_image rejects it.
        assert_eq!(fit_size(10, 10, Some(0)), (10, 10));
        // No overflow at the extremes.
        assert_eq!(
            fit_size(u32::MAX, u32::MAX - 1, Some(u32::MAX - 2)).0,
            u32::MAX - 2
        );
    }

    // ---- write_image ------------------------------------------------------

    #[test]
    fn write_matrix_round_trips() {
        let dir = TempDir::new().unwrap();
        let img = gradient(40, 24);
        let meta = raw_meta();
        for format in Format::ALL {
            for sixteen_bit in [false, true] {
                for max_size in [None, Some(16)] {
                    for exif in [false, true] {
                        let o = ExportOptions {
                            format,
                            sixteen_bit,
                            max_size,
                            write_exif: exif,
                            avif_speed: 10,
                            ..Default::default()
                        };
                        let name =
                            format!("{sixteen_bit}_{max_size:?}_{exif}.{}", format.extension());
                        let path = dir.path().join(name);
                        write_image(&img, &o, Some(&meta), &path)
                            .unwrap_or_else(|e| panic!("{o:?}: {e:#}"));
                        let ctx = format!("{o:?}");
                        let (ew, eh) = if max_size.is_some() {
                            (16, 10)
                        } else {
                            (40, 24)
                        };
                        if format == Format::Avif {
                            assert!(is_avif(&path), "{ctx}");
                            continue;
                        }
                        let dec = image::open(&path).unwrap_or_else(|e| panic!("{ctx}: {e}"));
                        assert_eq!(dec.dimensions(), (ew, eh), "{ctx}");
                        let want = if sixteen_bit && format.supports_16bit() {
                            ColorType::Rgb16
                        } else {
                            ColorType::Rgb8
                        };
                        assert_eq!(dec.color(), want, "{ctx}");
                        let has_exif = exif && format.supports_exif();
                        if format.supports_exif() {
                            assert_eq!(
                                exif_make(&path).as_deref(),
                                has_exif.then_some("Sony"),
                                "{ctx}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn sixteen_bit_pixels_are_exact() {
        let dir = TempDir::new().unwrap();
        let img = Rgb16Image::from_fn(7, 3, |x, y| {
            image::Rgb([0x0102 * (x as u16 + 1), 0xff00 + y as u16, 0x00ff])
        });
        for format in [Format::Png, Format::Tiff] {
            let path = dir.path().join(format!("p.{}", format.extension()));
            write_image(&img, &opts(format), None, &path).unwrap();
            let dec = image::open(&path).unwrap().into_rgb16();
            assert_eq!(
                dec.as_raw(),
                img.as_raw(),
                "{format:?} 16-bit samples differ"
            );
        }
    }

    #[test]
    fn eight_bit_pixels_match_rounded_values() {
        let dir = TempDir::new().unwrap();
        let img = Rgb16Image::from_fn(5, 2, |x, y| {
            image::Rgb([x as u16 * 16000, y as u16 * 65535, 257 * 100])
        });
        for format in [Format::Png, Format::Tiff, Format::Webp] {
            let path = dir.path().join(format!("p8.{}", format.extension()));
            let o = ExportOptions {
                format,
                sixteen_bit: false,
                ..Default::default()
            };
            write_image(&img, &o, None, &path).unwrap();
            let dec = image::open(&path).unwrap().into_rgb8();
            for (a, b) in dec.as_raw().iter().zip(img.as_raw()) {
                assert!((*a as i32 - (*b as f32 / 257.0).round() as i32).abs() <= 1);
            }
        }
    }

    #[test]
    fn quality_and_speed_extremes() {
        let dir = TempDir::new().unwrap();
        let img = gradient(32, 32);
        let jpg = |q: u8| {
            let p = dir.path().join(format!("q{q}.jpg"));
            let o = ExportOptions {
                quality: q,
                ..Default::default()
            };
            write_image(&img, &o, None, &p).unwrap();
            assert_eq!(image::open(&p).unwrap().dimensions(), (32, 32));
            std::fs::read(p).unwrap()
        };
        let (q0, q1, q100, q255) = (jpg(0), jpg(1), jpg(100), jpg(255));
        assert_eq!(q0, q1, "quality 0 should clamp to 1");
        assert_eq!(q255, q100, "quality 255 should clamp to 100");
        assert!(q100.len() > q1.len());

        for (q, s) in [(0, 0), (1, 11), (100, 0), (255, 255)] {
            let p = dir.path().join(format!("q{q}s{s}.avif"));
            let o = ExportOptions {
                format: Format::Avif,
                quality: q,
                avif_speed: s,
                ..Default::default()
            };
            write_image(&img, &o, None, &p).unwrap();
            assert!(is_avif(&p));
        }
    }

    #[test]
    fn max_size_edge_cases() {
        let dir = TempDir::new().unwrap();
        let img = gradient(40, 24);
        let run = |m: Option<u32>, f: Format| {
            let p = dir.path().join(format!("m{m:?}.{}", f.extension()));
            let o = ExportOptions {
                format: f,
                max_size: m,
                ..Default::default()
            };
            write_image(&img, &o, None, &p).map(|_| p)
        };
        let p = run(Some(1), Format::Png).unwrap();
        assert_eq!(image::open(p).unwrap().dimensions(), (1, 1));
        let p = run(Some(40), Format::Png).unwrap();
        assert_eq!(image::open(p).unwrap().dimensions(), (40, 24));
        let p = run(Some(10_000), Format::Jpg).unwrap();
        assert_eq!(image::open(p).unwrap().dimensions(), (40, 24));
        let p = run(Some(25), Format::Webp).unwrap();
        assert_eq!(image::open(p).unwrap().dimensions(), (25, 15));
        // Zero is rejected before any file is created.
        let err = run(Some(0), Format::Png).unwrap_err();
        assert!(format!("{err:#}").contains("at least 1"), "{err:#}");
        assert!(!dir.path().join("mSome(0).png").exists());
    }

    #[test]
    fn tiny_and_extreme_aspect_images() {
        let dir = TempDir::new().unwrap();
        let cases = [
            (gradient(1, 1), None, (1, 1)),
            (gradient(2000, 1), Some(100), (100, 1)),
            (gradient(1, 2000), Some(100), (1, 100)),
            (gradient(3, 1000), None, (3, 1000)),
        ];
        for (i, (img, max_size, want)) in cases.iter().enumerate() {
            for format in Format::ALL {
                let p = dir.path().join(format!("t{i}.{}", format.extension()));
                let o = ExportOptions {
                    format,
                    max_size: *max_size,
                    avif_speed: 10,
                    ..Default::default()
                };
                write_image(img, &o, Some(&raw_meta()), &p)
                    .unwrap_or_else(|e| panic!("{format:?} case {i}: {e:#}"));
                if format == Format::Avif {
                    assert!(is_avif(&p));
                } else {
                    let d = image::open(&p).unwrap_or_else(|e| panic!("{format:?} {i}: {e}"));
                    assert_eq!(d.dimensions(), *want, "{format:?} case {i}");
                }
            }
        }
    }

    #[test]
    fn empty_image_is_an_error() {
        let dir = TempDir::new().unwrap();
        for (w, h) in [(0, 0), (0, 5), (5, 0)] {
            for format in Format::ALL {
                let p = dir.path().join(format!("e.{}", format.extension()));
                let err = write_image(&Rgb16Image::new(w, h), &opts(format), None, &p);
                assert!(err.is_err(), "{format:?} {w}×{h}");
                assert!(!p.exists());
            }
        }
    }

    #[test]
    fn oversized_webp_errors_and_cleans_up() {
        // WebP is limited to 16384 px per side; the encoder must error, not panic,
        // and the partial file must not be left behind.
        let dir = TempDir::new().unwrap();
        let p = dir.path().join("big.webp");
        let err = write_image(&gradient(16_385, 1), &opts(Format::Webp), None, &p).unwrap_err();
        assert!(format!("{err:#}").contains("WebP"), "{err:#}");
        assert!(!p.exists());
    }

    #[test]
    fn exif_contents_for_raw() {
        let dir = TempDir::new().unwrap();
        let img = gradient(8, 8);
        for format in [Format::Jpg, Format::Png, Format::Webp] {
            let p = dir.path().join(format!("x.{}", format.extension()));
            write_image(&img, &opts(format), Some(&raw_meta()), &p).unwrap();
            assert_eq!(exif_make(&p).as_deref(), Some("Sony"), "{format:?}");
            assert_eq!(exif_model(&p).as_deref(), Some("ILCE-7M3"), "{format:?}");
            let m = Metadata::new_from_path(&p).unwrap();
            let iso = m.get_tag(&ExifTag::ISO(vec![])).find_map(|t| match t {
                ExifTag::ISO(v) => v.first().copied(),
                _ => None,
            });
            assert_eq!(iso, Some(400), "{format:?}");
            let exp = m
                .get_tag(&ExifTag::ExposureTime(vec![]))
                .find_map(|t| match t {
                    ExifTag::ExposureTime(v) => v.first().map(|r| (r.nominator, r.denominator)),
                    _ => None,
                });
            assert_eq!(exp, Some((1, 250)), "{format:?}");
            // Still a valid image after EXIF insertion.
            assert_eq!(image::open(&p).unwrap().dimensions(), (8, 8), "{format:?}");
        }
    }

    #[test]
    fn exif_skipped_for_plain_or_missing_meta() {
        let dir = TempDir::new().unwrap();
        let img = gradient(8, 8);
        let plain = RawMetadata {
            make: "ShouldNotAppear".into(),
            ..RawMetadata::for_plain_image(Path::new("x.png"), 8, 8)
        };
        for format in [Format::Jpg, Format::Png, Format::Webp] {
            for (i, meta) in [None, Some(&plain)].into_iter().enumerate() {
                let p = dir.path().join(format!("n{i}.{}", format.extension()));
                write_image(&img, &opts(format), meta, &p).unwrap();
                assert_eq!(exif_make(&p), None, "{format:?} {i}");
                assert!(image::open(&p).is_ok());
            }
        }
    }

    #[test]
    fn exif_with_empty_raw_fields() {
        // A raw with no camera info should still produce a valid file.
        let dir = TempDir::new().unwrap();
        let meta = RawMetadata {
            is_raw: true,
            shutter: 2.5,
            ..Default::default()
        };
        for format in [Format::Jpg, Format::Png, Format::Webp] {
            let p = dir.path().join(format!("e.{}", format.extension()));
            write_image(&gradient(4, 4), &opts(format), Some(&meta), &p).unwrap();
            assert_eq!(exif_make(&p), None);
            assert_eq!(image::open(&p).unwrap().dimensions(), (4, 4));
        }
    }

    #[test]
    fn write_into_missing_directory_errors() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().join("nope/sub/x.jpg");
        let err = write_image(&gradient(4, 4), &opts(Format::Jpg), None, &p).unwrap_err();
        assert!(format!("{err:#}").contains("creating"), "{err:#}");
        assert!(!dir.path().join("nope").exists());
        // Writing onto a directory errors too.
        let err = write_image(&gradient(4, 4), &opts(Format::Jpg), None, dir.path());
        assert!(err.is_err());
        assert!(dir.path().is_dir());
    }

    #[test]
    fn write_overwrites_existing_file() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().join("o.png");
        std::fs::write(&p, b"garbage").unwrap();
        write_image(&gradient(6, 5), &opts(Format::Png), None, &p).unwrap();
        assert_eq!(image::open(&p).unwrap().dimensions(), (6, 5));
    }

    // ---- fix_webp_canvas --------------------------------------------------

    #[test]
    fn webp_canvas_fix() {
        let dir = TempDir::new().unwrap();
        // An extended (VP8X) WebP, as produced with EXIF.
        let p = dir.path().join("c.webp");
        write_image(
            &gradient(30, 10),
            &opts(Format::Webp),
            Some(&raw_meta()),
            &p,
        )
        .unwrap();
        let good = std::fs::read(&p).unwrap();
        assert_eq!(&good[12..16], b"VP8X");
        // Swap the canvas size like little_exif does, then repair it.
        let mut bad = good.clone();
        bad[24..27].copy_from_slice(&9u32.to_le_bytes()[..3]);
        bad[27..30].copy_from_slice(&29u32.to_le_bytes()[..3]);
        std::fs::write(&p, &bad).unwrap();
        fix_webp_canvas(&p, 30, 10).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), good);
        assert_eq!(image::open(&p).unwrap().dimensions(), (30, 10));
        // Idempotent.
        fix_webp_canvas(&p, 30, 10).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), good);
        // Invalid sizes are rejected without touching the file.
        assert!(fix_webp_canvas(&p, 0, 10).is_err());
        assert!(fix_webp_canvas(&p, 10, (1 << 24) + 1).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), good);
    }

    #[test]
    fn webp_canvas_fix_ignores_other_files() {
        let dir = TempDir::new().unwrap();
        // Simple (VP8L) WebP: untouched.
        let simple = dir.path().join("s.webp");
        write_image(&gradient(5, 3), &opts(Format::Webp), None, &simple).unwrap();
        let before = std::fs::read(&simple).unwrap();
        assert_ne!(&before[12..16], b"VP8X");
        fix_webp_canvas(&simple, 99, 99).unwrap();
        assert_eq!(std::fs::read(&simple).unwrap(), before);

        let cases: [&[u8]; 4] = [
            b"",
            b"RIFF\0\0\0\0WEBPVP8X", // truncated
            b"RIFF\0\0\0\0WEBPVP8X\x02\0\0\0\0\0\0\0\0\0\0\0\0\0", // chunk too small
            b"\x89PNG\r\n\x1a\n0123456789abcdef0123456789abcdef", // not WebP
        ];
        for (i, data) in cases.iter().enumerate() {
            let p = dir.path().join(format!("f{i}"));
            std::fs::write(&p, data).unwrap();
            fix_webp_canvas(&p, 4, 4).unwrap();
            assert_eq!(&std::fs::read(&p).unwrap(), data, "case {i}");
        }
        assert!(fix_webp_canvas(&dir.path().join("missing.webp"), 4, 4).is_err());
    }

    // ---- ensure_writable --------------------------------------------------

    #[test]
    fn ensure_writable_cases() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().join("a.jpg");
        assert!(ensure_writable(&p, false).is_ok());
        assert!(ensure_writable(&p, true).is_ok());
        std::fs::write(&p, b"x").unwrap();
        let err = ensure_writable(&p, false).unwrap_err();
        assert!(err.to_string().contains("--overwrite"));
        assert!(ensure_writable(&p, true).is_ok());
        assert!(ensure_writable(dir.path(), true).is_err());
        assert!(ensure_writable(dir.path(), false).is_err());
        // Missing parent is not ensure_writable's concern.
        assert!(ensure_writable(&dir.path().join("x/y.jpg"), false).is_ok());
    }
}
