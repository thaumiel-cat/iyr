//! Thin safe wrapper around the LibRaw C API.

mod ffi;

use std::ffi::{CStr, CString, c_char};
use std::path::Path;
use std::ptr::NonNull;

use anyhow::{Context, Result, anyhow, bail};
use image::{DynamicImage, ImageBuffer, Rgb, RgbImage};

use crate::metadata::RawMetadata;
use crate::params::DevelopParams;

pub type Rgb16Image = ImageBuffer<Rgb<u16>, Vec<u16>>;

const IMAGE_JPEG: ffi::LibRaw_image_formats = ffi::LibRaw_image_formats_LIBRAW_IMAGE_JPEG;
const IMAGE_BITMAP: ffi::LibRaw_image_formats = ffi::LibRaw_image_formats_LIBRAW_IMAGE_BITMAP;

/// One LibRaw processor bound to one opened file.
pub struct RawProcessor {
    ptr: NonNull<ffi::libraw_data_t>,
    unpacked: bool,
    /// `libraw_unpack_thumb` may only be called once per handle (a second call
    /// fails with "out of order call"), but its result stays valid.
    thumb_unpacked: bool,
}

// A processor is only ever used by one thread at a time (it is not `Sync`, and
// every LibRaw call goes through `&mut self` or reads plain data); we link the
// thread-safe libraw_r variant, which keeps no global mutable state.
unsafe impl Send for RawProcessor {}

impl Drop for RawProcessor {
    fn drop(&mut self) {
        // Frees the handle and everything LibRaw allocated for it.
        unsafe { ffi::libraw_close(self.ptr.as_ptr()) }
    }
}

fn check(code: i32, what: &str) -> Result<()> {
    if code == 0 {
        return Ok(());
    }
    let p = unsafe { ffi::libraw_strerror(code) };
    let msg = if p.is_null() {
        format!("error {code}")
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    };
    Err(anyhow!("LibRaw {what} failed: {msg}"))
}

/// A fixed-size C string field (NUL-terminated or filling the whole buffer)
/// as trimmed, lossily decoded UTF-8.
pub(crate) fn cstr(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Owned `libraw_processed_image_t`.
struct MemImage(NonNull<ffi::libraw_processed_image_t>);

impl Drop for MemImage {
    fn drop(&mut self) {
        unsafe { ffi::libraw_dcraw_clear_mem(self.0.as_ptr()) }
    }
}

impl MemImage {
    fn header(&self) -> &ffi::libraw_processed_image_t {
        unsafe { self.0.as_ref() }
    }

    /// The pixel payload, validated against what the header describes.
    fn bytes(&self) -> &[u8] {
        let len = self.header().data_size as usize;
        // `data` is a C flexible array member declared as `[u8; 1]`; derive the
        // pointer from the raw allocation rather than from a reference to that
        // one-element array so that reading `data_size` bytes stays in bounds of
        // its provenance.
        let p = unsafe { std::ptr::addr_of!((*self.0.as_ptr()).data) } as *const u8;
        unsafe { std::slice::from_raw_parts(p, len) }
    }
}

/// Number of payload bytes a `width × height × colors` bitmap at `bits` per
/// sample needs, or `None` on overflow / nonsense values.
fn expected_len(width: u32, height: u32, colors: u32, bits: u32) -> Option<usize> {
    if width == 0 || height == 0 || colors == 0 || !matches!(bits, 8 | 16) {
        return None;
    }
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(colors as usize)?
        .checked_mul(bits as usize / 8)
}

/// Convert an uncompressed bitmap as produced by LibRaw (interleaved samples,
/// 8 or 16 bits in native byte order, 1, 3 or 4 colours) into an image.
/// A fourth colour channel is dropped.
fn bitmap_to_image(
    width: u32,
    height: u32,
    colors: u32,
    bits: u32,
    data: &[u8],
) -> Result<DynamicImage> {
    let need = expected_len(width, height, colors, bits).ok_or_else(|| {
        anyhow!("unsupported bitmap: {width}×{height}, {colors} colours, {bits} bits")
    })?;
    if data.len() < need {
        bail!(
            "bitmap data too short: {} bytes for {width}×{height}×{colors} at {bits} bits ({need} needed)",
            data.len()
        );
    }
    let data = &data[..need];
    let samples16 = || -> Vec<u16> {
        data.as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_ne_bytes(c))
            .collect()
    };
    let bad = || anyhow!("bad bitmap size");
    Ok(match (colors, bits) {
        (1, 8) => DynamicImage::ImageLuma8(
            image::GrayImage::from_raw(width, height, data.to_vec()).ok_or_else(bad)?,
        ),
        (1, 16) => DynamicImage::ImageLuma16(
            ImageBuffer::from_raw(width, height, samples16()).ok_or_else(bad)?,
        ),
        (3, 8) => DynamicImage::ImageRgb8(
            RgbImage::from_raw(width, height, data.to_vec()).ok_or_else(bad)?,
        ),
        (3, 16) => DynamicImage::ImageRgb16(
            ImageBuffer::from_raw(width, height, samples16()).ok_or_else(bad)?,
        ),
        (4, 8) => {
            let px: Vec<u8> = data
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|c| [c[0], c[1], c[2]])
                .collect();
            DynamicImage::ImageRgb8(RgbImage::from_raw(width, height, px).ok_or_else(bad)?)
        }
        (4, 16) => {
            let s = samples16();
            let px: Vec<u16> = s
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|c| [c[0], c[1], c[2]])
                .collect();
            DynamicImage::ImageRgb16(ImageBuffer::from_raw(width, height, px).ok_or_else(bad)?)
        }
        _ => bail!("unsupported bitmap: {colors} colours, {bits} bits"),
    })
}

/// Reject develop parameters LibRaw cannot handle sensibly.
fn validate_params(p: &DevelopParams) -> Result<()> {
    if !p.denoise.is_finite() || p.denoise < 0.0 {
        bail!(
            "invalid denoise threshold {} (must be a finite number ≥ 0)",
            p.denoise
        );
    }
    Ok(())
}

impl RawProcessor {
    pub fn open(path: &Path) -> Result<Self> {
        // Checked up front: LibRaw would happily fopen() a directory and report
        // a confusing "unsupported file format".
        let md =
            std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
        if !md.is_file() {
            bail!("{} is not a regular file", path.display());
        }
        #[cfg(unix)]
        let c_path = {
            use std::os::unix::ffi::OsStrExt;
            CString::new(path.as_os_str().as_bytes())
        };
        #[cfg(not(unix))]
        let c_path = CString::new(path.to_string_lossy().into_owned());
        let c_path = c_path.map_err(|_| anyhow!("path contains a NUL byte: {}", path.display()))?;

        let ptr = NonNull::new(unsafe { ffi::libraw_init(0) })
            .ok_or_else(|| anyhow!("libraw_init failed"))?;
        // From here on `this` owns the handle, so every early return closes it.
        let this = RawProcessor {
            ptr,
            unpacked: false,
            thumb_unpacked: false,
        };
        check(
            unsafe { ffi::libraw_open_file(this.ptr.as_ptr(), c_path.as_ptr()) },
            "open",
        )?;
        Ok(this)
    }

    fn data(&self) -> &ffi::libraw_data_t {
        unsafe { self.ptr.as_ref() }
    }

    fn data_mut(&mut self) -> &mut ffi::libraw_data_t {
        unsafe { self.ptr.as_mut() }
    }

    pub fn metadata(&self, path: &Path) -> RawMetadata {
        RawMetadata::from_libraw(self.data(), path)
    }

    /// Orientation code as stored by LibRaw (0, 3 = 180°, 5 = 90° CCW, 6 = 90° CW).
    pub fn flip(&self) -> i32 {
        self.data().sizes.flip
    }

    /// Demosaic and colour-convert the raw data into a **linear** 16-bit sRGB image.
    /// The result is already rotated according to the camera orientation.
    /// May be called repeatedly with different parameters.
    pub fn develop(&mut self, p: &DevelopParams, half_size: bool) -> Result<Rgb16Image> {
        validate_params(p)?;
        if !self.unpacked {
            check(unsafe { ffi::libraw_unpack(self.ptr.as_ptr()) }, "unpack")?;
            self.unpacked = true;
        }
        {
            let o = &mut self.data_mut().params;
            o.output_bps = 16;
            o.gamm[0] = 1.0;
            o.gamm[1] = 1.0;
            o.no_auto_bright = 1;
            o.bright = 1.0;
            o.output_color = 1; // sRGB primaries
            o.half_size = half_size as i32;
            o.user_qual = p.demosaic.libraw_code();
            o.highlight = p.highlights.libraw_code();
            o.threshold = p.denoise;
            o.use_camera_matrix = 1;
            o.use_camera_wb = 0;
            o.use_auto_wb = 0;
            o.user_mul = [0.0; 4];
            match p.white_balance {
                crate::params::WhiteBalance::AsShot => o.use_camera_wb = 1,
                crate::params::WhiteBalance::Auto => o.use_auto_wb = 1,
                crate::params::WhiteBalance::Daylight => {}
            }
        }
        check(
            unsafe { ffi::libraw_dcraw_process(self.ptr.as_ptr()) },
            "processing",
        )?;
        let mut err = 0;
        let img =
            NonNull::new(unsafe { ffi::libraw_dcraw_make_mem_image(self.ptr.as_ptr(), &mut err) })
                .map(MemImage)
                .ok_or_else(|| match check(err, "image output") {
                    Err(e) => e,
                    Ok(()) => anyhow!("LibRaw could not produce an image"),
                })?;
        let h = img.header();
        if h.type_ != IMAGE_BITMAP || h.bits != 16 || h.colors != 3 {
            bail!(
                "unexpected LibRaw output: type {} bits {} colors {}",
                h.type_,
                h.bits,
                h.colors
            );
        }
        let (w, hgt) = (h.width as u32, h.height as u32);
        let need = expected_len(w, hgt, 3, 16)
            .ok_or_else(|| anyhow!("LibRaw produced an empty image ({w}×{hgt})"))?;
        let bytes = img.bytes();
        if bytes.len() < need {
            bail!(
                "LibRaw output too short: {} bytes for {w}×{hgt} (expected {need})",
                bytes.len()
            );
        }
        let px: Vec<u16> = bytes[..need]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_ne_bytes(c))
            .collect();
        ImageBuffer::from_raw(w, hgt, px).ok_or_else(|| anyhow!("bad image buffer size"))
    }

    /// The camera-embedded preview (usually a JPEG), rotated upright.
    pub fn thumbnail(&mut self) -> Result<DynamicImage> {
        if !self.thumb_unpacked {
            check(
                unsafe { ffi::libraw_unpack_thumb(self.ptr.as_ptr()) },
                "thumbnail unpack",
            )?;
            self.thumb_unpacked = true;
        }
        let mut err = 0;
        let img =
            NonNull::new(unsafe { ffi::libraw_dcraw_make_mem_thumb(self.ptr.as_ptr(), &mut err) })
                .map(MemImage)
                .ok_or_else(|| match check(err, "thumbnail output") {
                    Err(e) => e.context("no usable embedded thumbnail"),
                    Ok(()) => anyhow!("no embedded thumbnail"),
                })?;
        let h = img.header();
        let decoded = match h.type_ {
            IMAGE_JPEG => {
                image::load_from_memory(img.bytes()).context("decoding embedded JPEG thumbnail")?
            }
            IMAGE_BITMAP => bitmap_to_image(
                h.width as u32,
                h.height as u32,
                h.colors as u32,
                h.bits as u32,
                img.bytes(),
            )
            .context("embedded bitmap thumbnail")?,
            t => bail!("unsupported thumbnail format {t} ({} bits)", h.bits),
        };
        Ok(apply_flip(decoded, self.flip()))
    }
}

pub fn apply_flip(img: DynamicImage, flip: i32) -> DynamicImage {
    match flip {
        3 => img.rotate180(),
        5 => img.rotate270(),
        6 => img.rotate90(),
        _ => img,
    }
}

pub fn version() -> String {
    let p = unsafe { ffi::libraw_version() };
    if p.is_null() {
        return String::from("unknown");
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

pub(crate) use ffi::libraw_data_t as RawData;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::{Demosaic, Highlights, WhiteBalance};
    use image::GenericImageView;
    use std::path::PathBuf;

    /// Path from an env var, or `None` (test silently skipped) when unset.
    fn env_raw(var: &str) -> Option<PathBuf> {
        let p = PathBuf::from(std::env::var_os(var)?);
        assert!(p.is_file(), "{var}={} is not a file", p.display());
        Some(p)
    }

    fn test_raw() -> Option<PathBuf> {
        env_raw("IYR_TEST_RAW")
    }

    fn portrait_raw() -> Option<PathBuf> {
        env_raw("IYR_TEST_RAW_PORTRAIT")
    }

    fn c(bytes: &[u8]) -> Vec<c_char> {
        bytes.iter().map(|&b| b as c_char).collect()
    }

    fn err_text<T>(r: Result<T>) -> String {
        match r {
            Ok(_) => panic!("expected an error"),
            Err(e) => format!("{e:#}"),
        }
    }

    /// Output must match the (orientation-corrected) metadata size, allowing
    /// a couple of pixels of slack for half-size rounding.
    fn assert_dims(img: &Rgb16Image, meta: &RawMetadata, half: bool) {
        let (w, h) = img.dimensions();
        let (ew, eh) = if half {
            (meta.width / 2, meta.height / 2)
        } else {
            (meta.width, meta.height)
        };
        assert!(
            w.abs_diff(ew) <= 2 && h.abs_diff(eh) <= 2,
            "output {w}×{h}, expected ≈{ew}×{eh} (half={half})"
        );
    }

    // ---- open: bad inputs -------------------------------------------------

    #[test]
    fn open_missing_file() {
        let e = err_text(RawProcessor::open(Path::new("/nonexistent/iyr/x.ARW")));
        assert!(e.contains("/nonexistent/iyr/x.ARW"), "{e}");
    }

    #[test]
    fn open_directory() {
        let dir = tempfile::tempdir().unwrap();
        let e = err_text(RawProcessor::open(dir.path()));
        assert!(e.contains("not a regular file"), "{e}");
    }

    #[test]
    fn open_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("empty.ARW");
        std::fs::write(&p, b"").unwrap();
        let e = err_text(RawProcessor::open(&p));
        assert!(e.contains("LibRaw open failed"), "{e}");
    }

    #[test]
    fn open_text_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("notes.NEF");
        std::fs::write(&p, "this is not a raw file\n".repeat(1000)).unwrap();
        let e = err_text(RawProcessor::open(&p));
        assert!(e.contains("LibRaw open failed"), "{e}");
    }

    #[test]
    fn open_path_with_interior_nul() {
        #[cfg(unix)]
        let p = {
            use std::os::unix::ffi::OsStrExt;
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/a\0b.ARW"))
        };
        #[cfg(not(unix))]
        let p = PathBuf::from("a\0b.ARW");
        assert!(RawProcessor::open(&p).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn open_non_utf8_path() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9-\xff.ARW");
        let p = dir.path().join(name);
        assert!(p.to_str().is_none());
        // Missing: a clean error, no panic.
        assert!(RawProcessor::open(&p).is_err());
        // Present but not a raw: LibRaw sees the right file and rejects it.
        std::fs::write(&p, b"garbage").unwrap();
        assert!(err_text(RawProcessor::open(&p)).contains("LibRaw open failed"));
        // A real raw behind a non-UTF-8 name opens fine.
        if let Some(raw) = test_raw() {
            std::fs::remove_file(&p).unwrap();
            std::os::unix::fs::symlink(&raw, &p).unwrap();
            let rp = RawProcessor::open(&p).unwrap();
            let meta = rp.metadata(&p);
            assert!(meta.file_name.starts_with("caf"), "{}", meta.file_name);
            assert!(meta.file_size > 0);
        }
    }

    #[test]
    fn open_truncated_raw() {
        let Some(raw) = test_raw() else { return };
        let full = std::fs::read(&raw).unwrap();
        let dir = tempfile::tempdir().unwrap();
        for len in [16, 4096, 64 * 1024, 1 << 20, full.len() / 2, full.len() - 1] {
            let p = dir.path().join(format!("trunc-{len}.ARW"));
            std::fs::write(&p, &full[..len]).unwrap();
            // Anything goes except crashing / panicking; and if it decodes,
            // the result must be self-consistent.
            let Ok(mut rp) = RawProcessor::open(&p) else {
                continue;
            };
            let _ = rp.metadata(&p);
            if let Ok(t) = rp.thumbnail() {
                assert!(t.width() > 0 && t.height() > 0);
            }
            if let Ok(img) = rp.develop(&DevelopParams::default(), true) {
                assert_eq!(
                    img.as_raw().len(),
                    img.width() as usize * img.height() as usize * 3
                );
            }
        }
    }

    // ---- real raw: metadata / develop / thumbnail ------------------------

    #[test]
    fn metadata_plausible() {
        let Some(raw) = test_raw() else { return };
        let rp = RawProcessor::open(&raw).unwrap();
        let m = rp.metadata(&raw);
        assert!(m.is_raw);
        assert!(!m.make.is_empty() && !m.model.is_empty(), "{m:?}");
        assert_eq!(m.file_size, std::fs::metadata(&raw).unwrap().len());
        assert!(m.iso >= 25.0 && m.iso <= 1_000_000.0, "iso {}", m.iso);
        assert!(
            m.shutter > 0.0 && m.shutter < 3600.0,
            "shutter {}",
            m.shutter
        );
        assert!(m.aperture == 0.0 || (0.5..=128.0).contains(&m.aperture));
        assert!(m.focal_length >= 0.0);
        assert!(m.width >= 100 && m.height >= 100);
        assert!(m.raw_width >= m.width.min(m.height));
        assert!(m.raw_height >= m.width.min(m.height));
        assert!(m.colors == 3 || m.colors == 4 || m.colors == 1);
        assert!(
            m.white_level > m.black_level,
            "{} {}",
            m.white_level,
            m.black_level
        );
        assert!(m.timestamp > 946_684_800, "timestamp {}", m.timestamp); // after 2000
        assert_eq!(m.flip, rp.flip());
        assert!(!m.color_desc.is_empty());
    }

    #[test]
    fn develop_half_and_full_match_metadata() {
        let Some(raw) = test_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let meta = rp.metadata(&raw);
        let half = rp.develop(&DevelopParams::default(), true).unwrap();
        assert_dims(&half, &meta, true);
        assert!(half.as_raw().iter().any(|&v| v > 0), "all black");
        let full = rp.develop(&DevelopParams::default(), false).unwrap();
        assert_dims(&full, &meta, false);
        // Same processor again, back to half size: still consistent.
        let again = rp.develop(&DevelopParams::default(), true).unwrap();
        assert_eq!(again.dimensions(), half.dimensions());
        assert_eq!(
            again.as_raw(),
            half.as_raw(),
            "re-develop not deterministic"
        );
    }

    #[test]
    fn develop_portrait_is_rotated() {
        let Some(raw) = portrait_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let meta = rp.metadata(&raw);
        assert!(matches!(rp.flip(), 5 | 6), "flip {}", rp.flip());
        assert!(meta.height > meta.width, "metadata not swapped: {meta:?}");
        let img = rp.develop(&DevelopParams::default(), true).unwrap();
        assert_dims(&img, &meta, true);
        assert!(img.height() > img.width());
    }

    #[test]
    fn develop_every_variant() {
        let Some(raw) = test_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let meta = rp.metadata(&raw);
        let mut variants = Vec::new();
        for demosaic in Demosaic::ALL {
            variants.push(DevelopParams {
                demosaic,
                ..Default::default()
            });
        }
        for highlights in Highlights::ALL {
            variants.push(DevelopParams {
                highlights,
                ..Default::default()
            });
        }
        for white_balance in WhiteBalance::ALL {
            variants.push(DevelopParams {
                white_balance,
                ..Default::default()
            });
        }
        for denoise in [0.0, 2000.0] {
            variants.push(DevelopParams {
                denoise,
                ..Default::default()
            });
        }
        for p in variants {
            let img = rp
                .develop(&p, true)
                .unwrap_or_else(|e| panic!("{p:?}: {e:#}"));
            assert_dims(&img, &meta, true);
        }
    }

    #[test]
    fn develop_full_size_non_default_demosaic() {
        // Half-size mode skips demosaicing; exercise one real interpolation
        // besides the default AHD.
        let Some(raw) = test_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let meta = rp.metadata(&raw);
        let p = DevelopParams {
            demosaic: Demosaic::Bilinear,
            ..Default::default()
        };
        assert_dims(&rp.develop(&p, false).unwrap(), &meta, false);
    }

    #[test]
    fn white_balance_changes_output() {
        let Some(raw) = test_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let mean = |img: &Rgb16Image, ch: usize| {
            img.pixels().map(|p| p[ch] as f64).sum::<f64>() / (img.width() * img.height()) as f64
        };
        let a = rp.develop(&DevelopParams::default(), true).unwrap();
        let d = rp
            .develop(
                &DevelopParams {
                    white_balance: WhiteBalance::Daylight,
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        let ratio = |i: &Rgb16Image| mean(i, 0) / mean(i, 2).max(1.0);
        assert!((ratio(&a) - ratio(&d)).abs() > 1e-3, "WB had no effect");
    }

    #[test]
    fn develop_rejects_bad_denoise() {
        for denoise in [f32::NAN, -1.0, f32::INFINITY, f32::NEG_INFINITY] {
            let p = DevelopParams {
                denoise,
                ..Default::default()
            };
            assert!(validate_params(&p).is_err(), "{denoise}");
        }
        assert!(validate_params(&DevelopParams::default()).is_ok());
        let Some(raw) = test_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let bad = DevelopParams {
            denoise: f32::NAN,
            ..Default::default()
        };
        assert!(err_text(rp.develop(&bad, true)).contains("denoise"));
        // The processor is still usable afterwards.
        rp.develop(&DevelopParams::default(), true).unwrap();
    }

    #[test]
    fn thumbnail_landscape() {
        let Some(raw) = test_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let t = rp.thumbnail().unwrap();
        assert!(t.width() >= 160 && t.height() >= 120);
        if rp.flip() == 0 {
            assert!(t.width() > t.height(), "{}×{}", t.width(), t.height());
        }
        // Thumbnail twice, then develop: all on one processor.
        let t2 = rp.thumbnail().unwrap();
        assert_eq!(t.dimensions(), t2.dimensions());
        rp.develop(&DevelopParams::default(), true).unwrap();
        // And a thumbnail after developing.
        assert_eq!(rp.thumbnail().unwrap().dimensions(), t.dimensions());
        // Develop first, thumbnail second on a fresh processor.
        let mut rp = RawProcessor::open(&raw).unwrap();
        rp.develop(&DevelopParams::default(), true).unwrap();
        assert_eq!(rp.thumbnail().unwrap().dimensions(), t.dimensions());
    }

    #[test]
    fn thumbnail_portrait_is_upright() {
        let Some(raw) = portrait_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let t = rp.thumbnail().unwrap();
        assert!(t.height() > t.width(), "{}×{}", t.width(), t.height());
    }

    #[test]
    fn processor_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<RawProcessor>();
        let Some(raw) = test_raw() else { return };
        let mut rp = RawProcessor::open(&raw).unwrap();
        let meta = rp.metadata(&raw);
        let handle = std::thread::spawn(move || {
            let t = rp.thumbnail().unwrap();
            (rp, t.width())
        });
        let (mut rp, w) = handle.join().unwrap();
        assert!(w > 0);
        // And back on this thread.
        assert_dims(
            &rp.develop(&DevelopParams::default(), true).unwrap(),
            &meta,
            true,
        );
        // Several processors in parallel (libraw_r is thread-safe).
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let raw = raw.clone();
                std::thread::spawn(move || {
                    RawProcessor::open(&raw)
                        .unwrap()
                        .thumbnail()
                        .unwrap()
                        .width()
                })
            })
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), w);
        }
    }

    // ---- pure helpers -----------------------------------------------------

    #[test]
    fn cstr_cases() {
        assert_eq!(cstr(&c(b"Sony")), "Sony");
        assert_eq!(cstr(&c(b"Sony\0\0\0")), "Sony");
        assert_eq!(cstr(&c(b"So\0ny")), "So");
        assert_eq!(cstr(&c(b"\0\0\0\0")), "");
        assert_eq!(cstr(&[]), "");
        assert_eq!(cstr(&c(b"  ILCE-7M3   \0junk")), "ILCE-7M3");
        assert_eq!(cstr(&c(b"caf\xe9")), "caf\u{fffd}");
        assert_eq!(cstr(&c(b"\xff\xfe\0")), "\u{fffd}\u{fffd}");
        assert_eq!(cstr(&c("Ñikon".as_bytes())), "Ñikon");
    }

    fn flip_fixture() -> DynamicImage {
        // 3×2, every pixel distinct.
        DynamicImage::ImageRgb8(RgbImage::from_fn(3, 2, |x, y| Rgb([x as u8, y as u8, 0])))
    }

    fn px(img: &DynamicImage, x: u32, y: u32) -> [u8; 2] {
        let p = img.to_rgb8().get_pixel(x, y).0;
        [p[0], p[1]]
    }

    #[test]
    fn apply_flip_cases() {
        let src = flip_fixture();
        for f in [0, 1, 2, 4, 7, 8, -1, i32::MIN, i32::MAX] {
            let out = apply_flip(src.clone(), f);
            assert_eq!(out.to_rgb8(), src.to_rgb8(), "flip {f} should be a no-op");
        }
        let r180 = apply_flip(src.clone(), 3);
        assert_eq!(r180.dimensions(), (3, 2));
        assert_eq!(px(&r180, 0, 0), [2, 1]);
        // 6 = 90° clockwise: the bottom-left source pixel becomes top-left.
        let cw = apply_flip(src.clone(), 6);
        assert_eq!(cw.dimensions(), (2, 3));
        assert_eq!(px(&cw, 0, 0), [0, 1]);
        assert_eq!(px(&cw, 1, 0), [0, 0]);
        // 5 = 90° counter-clockwise: the top-right source pixel becomes top-left.
        let ccw = apply_flip(src, 5);
        assert_eq!(ccw.dimensions(), (2, 3));
        assert_eq!(px(&ccw, 0, 0), [2, 0]);
        assert_eq!(px(&ccw, 0, 2), [0, 0]);
    }

    #[test]
    fn version_non_empty() {
        let v = version();
        assert!(!v.is_empty());
        assert!(v.chars().next().unwrap().is_ascii_digit(), "{v}");
    }

    #[test]
    fn check_error_text() {
        assert!(check(0, "x").is_ok());
        // LIBRAW_FILE_UNSUPPORTED
        let e = err_text(check(-2, "open"));
        assert!(e.starts_with("LibRaw open failed: "), "{e}");
        assert!(e.to_lowercase().contains("unsupported"), "{e}");
        // Unknown codes still give some text and never crash.
        for code in [1, -9999, i32::MIN, i32::MAX] {
            let e = err_text(check(code, "thing"));
            assert!(e.len() > "LibRaw thing failed: ".len(), "{e}");
        }
    }

    #[test]
    fn expected_len_cases() {
        assert_eq!(expected_len(2, 3, 3, 16), Some(36));
        assert_eq!(expected_len(2, 3, 1, 8), Some(6));
        assert_eq!(expected_len(0, 3, 3, 8), None);
        assert_eq!(expected_len(3, 0, 3, 8), None);
        assert_eq!(expected_len(3, 3, 0, 8), None);
        assert_eq!(expected_len(3, 3, 3, 12), None);
        assert_eq!(expected_len(3, 3, 3, 0), None);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(expected_len(u32::MAX, u32::MAX, 4, 16), None);
    }

    #[test]
    fn bitmap_to_image_cases() {
        let (w, h) = (2u32, 2u32);
        let n = (w * h) as usize;
        let rgb8: Vec<u8> = (0..n * 3).map(|i| i as u8).collect();
        let img = bitmap_to_image(w, h, 3, 8, &rgb8).unwrap();
        assert_eq!(img.to_rgb8().as_raw(), &rgb8);

        let gray8 = vec![7u8; n];
        let img = bitmap_to_image(w, h, 1, 8, &gray8).unwrap();
        assert!(matches!(img, DynamicImage::ImageLuma8(_)));

        let rgb16: Vec<u8> = (0..n * 3)
            .flat_map(|i| (i as u16 * 1000).to_ne_bytes())
            .collect();
        let img = bitmap_to_image(w, h, 3, 16, &rgb16).unwrap();
        let DynamicImage::ImageRgb16(b) = &img else {
            panic!("not rgb16")
        };
        assert_eq!(b.get_pixel(1, 0).0, [3000, 4000, 5000]);

        let gray16: Vec<u8> = (0..n)
            .flat_map(|i| (i as u16 * 300).to_ne_bytes())
            .collect();
        let img = bitmap_to_image(w, h, 1, 16, &gray16).unwrap();
        assert!(matches!(img, DynamicImage::ImageLuma16(_)));

        let rgbx8: Vec<u8> = (0..n * 4).map(|i| i as u8).collect();
        let img = bitmap_to_image(w, h, 4, 8, &rgbx8).unwrap();
        assert_eq!(img.to_rgb8().get_pixel(1, 0).0, [4, 5, 6]);

        let rgbx16: Vec<u8> = (0..n * 4).flat_map(|i| (i as u16).to_ne_bytes()).collect();
        let img = bitmap_to_image(w, h, 4, 16, &rgbx16).unwrap();
        let DynamicImage::ImageRgb16(b) = &img else {
            panic!("not rgb16")
        };
        assert_eq!(b.get_pixel(1, 1).0, [12, 13, 14]);

        // Extra trailing bytes are ignored.
        let mut long = rgb8.clone();
        long.extend([0; 10]);
        assert!(bitmap_to_image(w, h, 3, 8, &long).is_ok());

        // Rejections.
        assert!(bitmap_to_image(w, h, 3, 8, &rgb8[..rgb8.len() - 1]).is_err());
        assert!(bitmap_to_image(w, h, 3, 16, &rgb8).is_err());
        assert!(bitmap_to_image(0, h, 3, 8, &rgb8).is_err());
        assert!(bitmap_to_image(w, h, 2, 8, &rgb8).is_err());
        assert!(bitmap_to_image(w, h, 3, 12, &rgb8).is_err());
        assert!(bitmap_to_image(w, h, 0, 8, &rgb8).is_err());
        assert!(bitmap_to_image(u32::MAX, u32::MAX, 3, 8, &rgb8).is_err());
    }
}
