//! Image information shown in the info panel and written to exported EXIF.

use std::path::Path;

use chrono::{Local, TimeZone};
use serde::Serialize;

use crate::libraw::{RawData, cstr};

#[derive(Debug, Clone, Default, Serialize)]
pub struct RawMetadata {
    pub file_name: String,
    pub file_size: u64,
    pub make: String,
    pub model: String,
    pub lens: String,
    pub software: String,
    pub artist: String,
    pub iso: f32,
    /// Seconds.
    pub shutter: f32,
    pub aperture: f32,
    /// Millimetres.
    pub focal_length: f32,
    pub focal_length_35mm: u16,
    pub timestamp: i64,
    pub raw_width: u32,
    pub raw_height: u32,
    pub width: u32,
    pub height: u32,
    pub flip: i32,
    pub colors: i32,
    pub color_desc: String,
    pub as_shot_wb: [f32; 4],
    pub black_level: u32,
    pub white_level: u32,
    pub dng_version: u32,
    pub is_raw: bool,
}

impl RawMetadata {
    pub(crate) fn from_libraw(d: &RawData, path: &Path) -> Self {
        let mut lens = cstr(&d.lens.Lens);
        if lens.is_empty() {
            lens = cstr(&d.lens.makernotes.Lens);
        }
        let (mut width, mut height) = (d.sizes.width as u32, d.sizes.height as u32);
        if d.sizes.flip & 4 != 0 {
            std::mem::swap(&mut width, &mut height);
        }
        let mut make = cstr(&d.idata.normalized_make);
        if make.is_empty() {
            make = cstr(&d.idata.make);
        }
        let mut model = cstr(&d.idata.normalized_model);
        if model.is_empty() {
            model = cstr(&d.idata.model);
        }
        RawMetadata {
            file_name: file_name(path),
            file_size: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            make,
            model,
            lens,
            software: cstr(&d.idata.software),
            artist: cstr(&d.other.artist),
            iso: d.other.iso_speed,
            shutter: d.other.shutter,
            aperture: d.other.aperture,
            focal_length: d.other.focal_len,
            focal_length_35mm: d.lens.FocalLengthIn35mmFormat,
            timestamp: d.other.timestamp,
            raw_width: d.sizes.raw_width as u32,
            raw_height: d.sizes.raw_height as u32,
            width,
            height,
            flip: d.sizes.flip,
            colors: d.idata.colors,
            color_desc: cstr(&d.idata.cdesc),
            as_shot_wb: d.color.cam_mul,
            black_level: d.color.black,
            white_level: d.color.maximum,
            dng_version: d.idata.dng_version,
            is_raw: true,
        }
    }

    /// Minimal info for ordinary (non-raw) images.
    pub fn for_plain_image(path: &Path, width: u32, height: u32) -> Self {
        RawMetadata {
            file_name: file_name(path),
            file_size: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            width,
            height,
            ..Default::default()
        }
    }

    /// "Make Model", without repeating the make when the model already
    /// starts with it (as a whole word, case-insensitively).
    pub fn camera(&self) -> String {
        let make = self.make.trim();
        let model = self.model.trim();
        let model_lc = model.to_lowercase();
        let starts_with_make = model_lc
            .strip_prefix(&make.to_lowercase())
            .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric));
        if make.is_empty() || starts_with_make {
            model.to_string()
        } else {
            format!("{make} {model}").trim().to_string()
        }
    }

    pub fn shutter_text(&self) -> String {
        format_shutter(self.shutter)
    }

    pub fn date_text(&self) -> Option<String> {
        self.datetime("%Y-%m-%d %H:%M:%S")
    }

    /// `YYYY:MM:DD HH:MM:SS`, as EXIF wants it.
    pub fn exif_date(&self) -> Option<String> {
        self.datetime("%Y:%m:%d %H:%M:%S")
    }

    fn datetime(&self, fmt: &str) -> Option<String> {
        if self.timestamp <= 0 {
            return None;
        }
        Local
            .timestamp_opt(self.timestamp, 0)
            .single()
            .map(|t| t.format(fmt).to_string())
    }

    /// Ordered (label, value) rows for display; empty values are skipped.
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let mut rows = vec![
            ("File", self.file_name.clone()),
            ("File size", format_bytes(self.file_size)),
        ];
        let mut push = |k: &'static str, v: String| {
            if !v.is_empty() {
                rows.push((k, v));
            }
        };
        push("Camera", self.camera());
        push("Lens", self.lens.clone());
        if positive(self.iso) {
            push("ISO", format!("{:.0}", self.iso));
        }
        push("Exposure", self.shutter_text());
        if positive(self.aperture) {
            push("Aperture", format!("f/{:.1}", self.aperture));
        }
        if positive(self.focal_length) {
            let mut s = format!("{:.0} mm", self.focal_length);
            if self.focal_length_35mm > 0
                && self.focal_length_35mm as f32 != self.focal_length.round()
            {
                s.push_str(&format!(" ({} mm eq.)", self.focal_length_35mm));
            }
            push("Focal length", s);
        }
        push("Date", self.date_text().unwrap_or_default());
        push("Artist", self.artist.clone());
        push("Software", self.software.clone());
        if self.width > 0 {
            let mp = self.width as f64 * self.height as f64 / 1e6;
            push(
                "Image size",
                format!("{} × {} ({mp:.1} MP)", self.width, self.height),
            );
        }
        if self.is_raw {
            push(
                "Sensor size",
                format!("{} × {}", self.raw_width, self.raw_height),
            );
            push("Color filter", self.color_desc.clone());
            if self.as_shot_wb[..3]
                .iter()
                .all(|&c| c.is_finite() && c >= 0.0)
                && positive(self.as_shot_wb[1])
            {
                let g = self.as_shot_wb[1];
                push(
                    "As-shot WB",
                    format!(
                        "R {:.3}  G 1.000  B {:.3}",
                        self.as_shot_wb[0] / g,
                        self.as_shot_wb[2] / g
                    ),
                );
            }
            push(
                "Black / white",
                format!("{} / {}", self.black_level, self.white_level),
            );
            if self.dng_version > 0 {
                let v = self.dng_version;
                push(
                    "DNG version",
                    format!(
                        "{}.{}.{}.{}",
                        v >> 24,
                        (v >> 16) & 255,
                        (v >> 8) & 255,
                        v & 255
                    ),
                );
            }
            push("Orientation", orientation_text(self.flip));
        }
        rows
    }
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Finite and > 0 (LibRaw uses 0 for "unknown").
fn positive(v: f32) -> bool {
    v.is_finite() && v > 0.0
}

/// Exposure time in seconds as `1/250 s`, `0.5 s` or `30 s`; empty if
/// unknown (zero, negative or non-finite).
pub fn format_shutter(s: f32) -> String {
    if !positive(s) {
        String::new()
    } else if s >= 10.0 {
        format!("{s:.0} s")
    } else if s >= 0.3 {
        format!("{s:.1} s")
    } else {
        format!("1/{:.0} s", 1.0 / s as f64)
    }
}

/// Human-readable decimal size: `512 B`, `12 KB`, `25.3 MB`, `1.20 GB`, `2.00 TB`.
/// Units switch where rounding would otherwise print `1000 KB` etc.
pub fn format_bytes(b: u64) -> String {
    let f = b as f64;
    if f >= 999.995e9 {
        format!("{:.2} TB", f / 1e12)
    } else if f >= 999.95e6 {
        format!("{:.2} GB", f / 1e9)
    } else if f >= 999.5e3 {
        format!("{:.1} MB", f / 1e6)
    } else if b >= 1000 {
        format!("{:.0} KB", f / 1e3)
    } else {
        format!("{b} B")
    }
}

/// LibRaw `flip`: bit 2 = transpose, bit 1 = vertical, bit 0 = horizontal.
fn orientation_text(flip: i32) -> String {
    match flip {
        0 => "Normal".into(),
        1 => "Mirrored horizontally".into(),
        2 => "Mirrored vertically".into(),
        3 => "Rotated 180°".into(),
        4 => "Transposed".into(),
        5 => "Rotated 90° CCW".into(),
        6 => "Rotated 90° CW".into(),
        7 => "Transversed".into(),
        _ => format!("Unknown ({flip})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_char;

    fn meta(make: &str, model: &str) -> RawMetadata {
        RawMetadata {
            make: make.into(),
            model: model.into(),
            ..Default::default()
        }
    }

    fn row<'a>(rows: &'a [(&'static str, String)], key: &str) -> Option<&'a str> {
        rows.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
    }

    fn raw_meta() -> RawMetadata {
        RawMetadata {
            file_name: "IMG_0001.CR3".into(),
            file_size: 25_300_000,
            make: "Canon".into(),
            model: "EOS R5".into(),
            lens: "RF24-105mm F4 L IS USM".into(),
            iso: 400.0,
            shutter: 1.0 / 250.0,
            aperture: 4.0,
            focal_length: 50.0,
            focal_length_35mm: 50,
            raw_width: 8192,
            raw_height: 5464,
            width: 8192,
            height: 5464,
            flip: 0,
            colors: 3,
            color_desc: "RGBG".into(),
            as_shot_wb: [2.0, 1.0, 1.5, 1.0],
            black_level: 512,
            white_level: 16383,
            is_raw: true,
            ..Default::default()
        }
    }

    // ---- camera() ----

    #[test]
    fn camera_joins_make_and_model() {
        assert_eq!(meta("Canon", "EOS R5").camera(), "Canon EOS R5");
        assert_eq!(meta("Sony", "ILCE-7M4").camera(), "Sony ILCE-7M4");
    }

    #[test]
    fn camera_does_not_repeat_make() {
        assert_eq!(meta("Nikon", "Nikon Z 6").camera(), "Nikon Z 6");
        assert_eq!(meta("Nikon", "NIKON D850").camera(), "NIKON D850");
        assert_eq!(meta("PENTAX", "Pentax K-1").camera(), "Pentax K-1");
        assert_eq!(meta("Leica", "Leica").camera(), "Leica");
        assert_eq!(meta("Ricoh", "RICOH-GR").camera(), "RICOH-GR");
    }

    #[test]
    fn camera_make_prefix_must_be_whole_word() {
        assert_eq!(meta("Canon", "Canonet QL17").camera(), "Canon Canonet QL17");
        assert_eq!(meta("Sony", "Sonya").camera(), "Sony Sonya");
    }

    #[test]
    fn camera_empty_or_whitespace_parts() {
        assert_eq!(meta("", "").camera(), "");
        assert_eq!(meta("", "X100V").camera(), "X100V");
        assert_eq!(meta("Fujifilm", "").camera(), "Fujifilm");
        assert_eq!(meta("  ", "  X100V ").camera(), "X100V");
        assert_eq!(meta(" Fujifilm ", " X-T5 ").camera(), "Fujifilm X-T5");
        assert_eq!(meta(" Fujifilm ", "   ").camera(), "Fujifilm");
    }

    #[test]
    fn camera_unicode_case_insensitive() {
        assert_eq!(meta("Ünicam", "ÜNICAM Ω1").camera(), "ÜNICAM Ω1");
        assert_eq!(meta("Ünicam", "Ω1").camera(), "Ünicam Ω1");
    }

    // ---- format_shutter ----

    #[test]
    fn shutter_fractions() {
        assert_eq!(format_shutter(1.0 / 250.0), "1/250 s");
        assert_eq!(format_shutter(1.0 / 8000.0), "1/8000 s");
        assert_eq!(format_shutter(0.0125), "1/80 s");
        assert_eq!(format_shutter(0.25), "1/4 s");
        assert_eq!(format_shutter(0.2999), "1/3 s");
    }

    #[test]
    fn shutter_seconds() {
        assert_eq!(format_shutter(0.3), "0.3 s");
        assert_eq!(format_shutter(0.5), "0.5 s");
        assert_eq!(format_shutter(1.0), "1.0 s");
        assert_eq!(format_shutter(2.5), "2.5 s");
        assert_eq!(format_shutter(10.0), "10 s");
        assert_eq!(format_shutter(30.0), "30 s");
        assert_eq!(format_shutter(3600.0), "3600 s");
        let s = format_shutter(f32::MAX);
        assert!(s.ends_with(" s") && !s.contains("inf"), "{s}");
    }

    #[test]
    fn shutter_unknown_is_empty() {
        for s in [0.0, -0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(format_shutter(s), "", "{s}");
        }
    }

    #[test]
    fn shutter_tiny_does_not_print_inf() {
        let s = format_shutter(f32::MIN_POSITIVE);
        assert!(s.starts_with("1/") && !s.contains("inf"), "{s}");
        let s = format_shutter(1e-45); // subnormal
        assert!(!s.contains("inf"), "{s}");
    }

    // ---- format_bytes ----

    #[test]
    fn bytes_small() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1), "1 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1000), "1 KB");
        assert_eq!(format_bytes(1499), "1 KB");
        assert_eq!(format_bytes(512_000), "512 KB");
    }

    #[test]
    fn bytes_unit_boundaries_never_show_1000() {
        assert_eq!(format_bytes(999_499), "999 KB");
        assert_eq!(format_bytes(999_500), "1.0 MB");
        assert_eq!(format_bytes(999_999), "1.0 MB");
        assert_eq!(format_bytes(1_000_000), "1.0 MB");
        assert_eq!(format_bytes(25_300_000), "25.3 MB");
        assert_eq!(format_bytes(999_940_000), "999.9 MB");
        assert_eq!(format_bytes(999_999_999), "1.00 GB");
        assert_eq!(format_bytes(1_000_000_000), "1.00 GB");
        assert_eq!(format_bytes(1_234_567_890), "1.23 GB");
        assert_eq!(format_bytes(999_999_999_999), "1.00 TB");
        assert_eq!(format_bytes(2_000_000_000_000), "2.00 TB");
        for b in [999, 999_499, 999_999, 999_949_999, 999_994_999_999] {
            assert!(!format_bytes(b).starts_with("1000"), "{b}");
        }
    }

    #[test]
    fn bytes_huge() {
        assert_eq!(format_bytes(u64::MAX), "18446744.07 TB");
    }

    // ---- dates ----

    #[test]
    fn date_unknown_timestamps() {
        for ts in [0, -1, i64::MIN] {
            let m = RawMetadata {
                timestamp: ts,
                ..Default::default()
            };
            assert_eq!(m.date_text(), None, "{ts}");
            assert_eq!(m.exif_date(), None, "{ts}");
        }
    }

    #[test]
    fn date_out_of_range_timestamp_is_none() {
        let m = RawMetadata {
            timestamp: i64::MAX,
            ..Default::default()
        };
        assert_eq!(m.date_text(), None);
        assert_eq!(m.exif_date(), None);
    }

    #[test]
    fn date_formats() {
        let ts = 1_700_000_000; // 2023-11-14 UTC
        let m = RawMetadata {
            timestamp: ts,
            ..Default::default()
        };
        let local = Local.timestamp_opt(ts, 0).single().unwrap();
        assert_eq!(
            m.date_text().unwrap(),
            local.format("%Y-%m-%d %H:%M:%S").to_string()
        );
        let exif = m.exif_date().unwrap();
        assert_eq!(exif, local.format("%Y:%m:%d %H:%M:%S").to_string());
        // EXIF DateTime is exactly "YYYY:MM:DD HH:MM:SS".
        assert_eq!(exif.len(), 19);
        assert_eq!(exif.as_bytes()[4], b':');
        assert_eq!(exif.as_bytes()[10], b' ');
        assert!(exif.starts_with("2023:11:"));
    }

    #[test]
    fn date_smallest_positive_timestamp() {
        let m = RawMetadata {
            timestamp: 1,
            ..Default::default()
        };
        let d = m.date_text().unwrap();
        assert!(
            d.starts_with("1970-01-01") || d.starts_with("1969-12-31"),
            "{d}"
        );
    }

    // ---- file_name ----

    #[test]
    fn file_name_cases() {
        assert_eq!(file_name(Path::new("/a/b/c.nef")), "c.nef");
        assert_eq!(file_name(Path::new("c.nef")), "c.nef");
        assert_eq!(file_name(Path::new("/фото/日本.ARW")), "日本.ARW");
        assert_eq!(file_name(Path::new("")), "");
        assert_eq!(file_name(Path::new("/")), "");
        assert_eq!(file_name(Path::new("/a/..")), "");
        assert_eq!(file_name(Path::new("/a/b/")), "b");
    }

    #[cfg(unix)]
    #[test]
    fn file_name_non_utf8_is_lossy() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let p = Path::new(OsStr::from_bytes(b"/x/a\xffb.dng"));
        assert_eq!(file_name(p), "a\u{fffd}b.dng");
    }

    // ---- orientation ----

    #[test]
    fn orientation_all_flip_values() {
        assert_eq!(orientation_text(0), "Normal");
        assert_eq!(orientation_text(3), "Rotated 180°");
        assert_eq!(orientation_text(5), "Rotated 90° CCW");
        assert_eq!(orientation_text(6), "Rotated 90° CW");
        for f in [1, 2, 4, 7] {
            let t = orientation_text(f);
            assert!(t != "Normal" && !t.starts_with("Unknown"), "{f}: {t}");
        }
        assert_eq!(orientation_text(-1), "Unknown (-1)");
        assert_eq!(orientation_text(8), "Unknown (8)");
        assert_eq!(
            orientation_text(i32::MIN),
            format!("Unknown ({})", i32::MIN)
        );
    }

    // ---- rows() ----

    #[test]
    fn rows_full_raw() {
        let rows = raw_meta().rows();
        assert_eq!(rows[0], ("File", "IMG_0001.CR3".to_string()));
        assert_eq!(row(&rows, "File size"), Some("25.3 MB"));
        assert_eq!(row(&rows, "Camera"), Some("Canon EOS R5"));
        assert_eq!(row(&rows, "ISO"), Some("400"));
        assert_eq!(row(&rows, "Exposure"), Some("1/250 s"));
        assert_eq!(row(&rows, "Aperture"), Some("f/4.0"));
        assert_eq!(row(&rows, "Focal length"), Some("50 mm"));
        assert_eq!(row(&rows, "Image size"), Some("8192 × 5464 (44.8 MP)"));
        assert_eq!(row(&rows, "Sensor size"), Some("8192 × 5464"));
        assert_eq!(row(&rows, "Color filter"), Some("RGBG"));
        assert_eq!(row(&rows, "As-shot WB"), Some("R 2.000  G 1.000  B 1.500"));
        assert_eq!(row(&rows, "Black / white"), Some("512 / 16383"));
        assert_eq!(row(&rows, "Orientation"), Some("Normal"));
        assert_eq!(row(&rows, "Date"), None);
        assert_eq!(row(&rows, "DNG version"), None);
        assert_eq!(row(&rows, "Artist"), None);
        // Every non-file row has a value.
        assert!(rows.iter().skip(2).all(|(_, v)| !v.is_empty()));
    }

    #[test]
    fn rows_default_has_only_file_rows() {
        let rows = RawMetadata::default().rows();
        assert_eq!(
            rows,
            vec![("File", String::new()), ("File size", "0 B".to_string())]
        );
    }

    #[test]
    fn rows_plain_image_omits_raw_rows() {
        let m = RawMetadata {
            file_name: "a.jpg".into(),
            width: 100,
            height: 50,
            ..Default::default()
        };
        let rows = m.rows();
        assert_eq!(row(&rows, "Image size"), Some("100 × 50 (0.0 MP)"));
        for k in ["Sensor size", "Orientation", "Black / white", "Camera"] {
            assert_eq!(row(&rows, k), None, "{k}");
        }
    }

    #[test]
    fn rows_skip_non_finite_and_negative_numbers() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, 0.0] {
            let m = RawMetadata {
                iso: bad,
                shutter: bad,
                aperture: bad,
                focal_length: bad,
                ..raw_meta()
            };
            let rows = m.rows();
            for k in ["ISO", "Exposure", "Aperture", "Focal length"] {
                assert_eq!(row(&rows, k), None, "{k} = {bad}");
            }
            for (k, v) in &rows {
                assert!(!v.contains("NaN") && !v.contains("inf"), "{k}: {v}");
            }
        }
    }

    #[test]
    fn rows_focal_length_equivalent() {
        let m = RawMetadata {
            focal_length: 23.0,
            focal_length_35mm: 35,
            ..raw_meta()
        };
        assert_eq!(row(&m.rows(), "Focal length"), Some("23 mm (35 mm eq.)"));
        // Same after rounding: no "eq." suffix.
        let m = RawMetadata {
            focal_length: 49.6,
            focal_length_35mm: 50,
            ..raw_meta()
        };
        assert_eq!(row(&m.rows(), "Focal length"), Some("50 mm"));
        let m = RawMetadata {
            focal_length: 50.0,
            focal_length_35mm: 0,
            ..raw_meta()
        };
        assert_eq!(row(&m.rows(), "Focal length"), Some("50 mm"));
    }

    #[test]
    fn rows_white_balance_guards() {
        for wb in [
            [2.0, 0.0, 1.5, 0.0],
            [2.0, -1.0, 1.5, 0.0],
            [2.0, f32::NAN, 1.5, 0.0],
            [2.0, f32::INFINITY, 1.5, 0.0],
            [f32::NAN, 1.0, 1.5, 0.0],
            [2.0, 1.0, f32::INFINITY, 0.0],
            [-2.0, 1.0, 1.5, 0.0],
        ] {
            let m = RawMetadata {
                as_shot_wb: wb,
                ..raw_meta()
            };
            assert_eq!(row(&m.rows(), "As-shot WB"), None, "{wb:?}");
        }
        // Normalised to green; the 4th (second green) channel is irrelevant.
        let m = RawMetadata {
            as_shot_wb: [1024.0, 512.0, 768.0, f32::NAN],
            ..raw_meta()
        };
        assert_eq!(
            row(&m.rows(), "As-shot WB"),
            Some("R 2.000  G 1.000  B 1.500")
        );
    }

    #[test]
    fn rows_dng_version() {
        let m = RawMetadata {
            dng_version: 0x01_04_00_00,
            ..raw_meta()
        };
        assert_eq!(row(&m.rows(), "DNG version"), Some("1.4.0.0"));
        let m = RawMetadata {
            dng_version: u32::MAX,
            ..raw_meta()
        };
        assert_eq!(row(&m.rows(), "DNG version"), Some("255.255.255.255"));
    }

    #[test]
    fn rows_rotated_orientation_and_date() {
        let m = RawMetadata {
            flip: 6,
            timestamp: 1_700_000_000,
            artist: "Ада".into(),
            software: "fw 1.0".into(),
            ..raw_meta()
        };
        let rows = m.rows();
        assert_eq!(row(&rows, "Orientation"), Some("Rotated 90° CW"));
        assert!(row(&rows, "Date").is_some());
        assert_eq!(row(&rows, "Artist"), Some("Ада"));
        assert_eq!(row(&rows, "Software"), Some("fw 1.0"));
    }

    #[test]
    fn rows_huge_dimensions_do_not_overflow() {
        let m = RawMetadata {
            width: u32::MAX,
            height: u32::MAX,
            ..Default::default()
        };
        let size = row(&m.rows(), "Image size").unwrap().to_string();
        assert!(size.contains("MP"), "{size}");
    }

    // ---- constructors ----

    #[test]
    fn for_plain_image_reads_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pic ü.png");
        std::fs::write(&path, vec![0u8; 2048]).unwrap();
        let m = RawMetadata::for_plain_image(&path, 640, 480);
        assert_eq!(m.file_name, "pic ü.png");
        assert_eq!(m.file_size, 2048);
        assert_eq!((m.width, m.height), (640, 480));
        assert!(!m.is_raw);
        assert_eq!(m.camera(), "");
    }

    #[test]
    fn for_plain_image_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let m = RawMetadata::for_plain_image(&dir.path().join("gone.jpg"), 0, 0);
        assert_eq!(m.file_size, 0);
        assert_eq!(m.file_name, "gone.jpg");
        let rows = m.rows();
        assert_eq!(row(&rows, "Image size"), None);
    }

    fn zeroed_raw() -> Box<RawData> {
        // SAFETY: libraw_data_t is a plain C struct; all-zero is a valid
        // value (null pointers, `None` callbacks, zero numbers).
        unsafe { Box::<RawData>::new_zeroed().assume_init() }
    }

    fn set(buf: &mut [c_char], s: &str) {
        buf.fill(0);
        for (d, &b) in buf.iter_mut().zip(s.as_bytes()) {
            *d = b as c_char;
        }
    }

    #[test]
    fn from_libraw_zeroed() {
        let d = zeroed_raw();
        let m = RawMetadata::from_libraw(&d, Path::new("/no/such/file.cr2"));
        assert_eq!(m.file_name, "file.cr2");
        assert_eq!(m.file_size, 0);
        assert!(m.is_raw);
        assert_eq!(m.camera(), "");
        assert_eq!((m.width, m.height), (0, 0));
        assert_eq!(m.date_text(), None);
        assert_eq!(row(&m.rows(), "Orientation"), Some("Normal"));
    }

    #[test]
    fn from_libraw_fields_and_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.nef");
        std::fs::write(&path, [1u8; 10]).unwrap();
        let mut d = zeroed_raw();
        // Only the raw make/model and makernotes lens are set: fallbacks used.
        set(&mut d.idata.make, "NIKON CORPORATION");
        set(&mut d.idata.model, "  NIKON D850  ");
        set(&mut d.lens.makernotes.Lens, "AF-S 50mm f/1.8G");
        set(&mut d.idata.cdesc, "RGBG");
        d.sizes.width = 6000;
        d.sizes.height = 4000;
        d.sizes.raw_width = 6048;
        d.sizes.raw_height = 4032;
        d.other.iso_speed = 64.0;
        d.other.shutter = 2.0;
        d.other.timestamp = 1_700_000_000;
        d.color.cam_mul = [2.0, 1.0, 1.25, 1.0];
        let m = RawMetadata::from_libraw(&d, &path);
        assert_eq!(m.file_size, 10);
        assert_eq!(m.make, "NIKON CORPORATION");
        assert_eq!(m.model, "NIKON D850");
        assert_eq!(m.lens, "AF-S 50mm f/1.8G");
        assert_eq!(m.color_desc, "RGBG");
        assert_eq!((m.width, m.height), (6000, 4000));
        assert_eq!((m.raw_width, m.raw_height), (6048, 4032));
        assert_eq!(m.shutter_text(), "2.0 s");
        assert!(m.date_text().is_some());

        // Normalised names and the main lens field take priority.
        set(&mut d.idata.normalized_make, "Nikon");
        set(&mut d.idata.normalized_model, "D850");
        set(&mut d.lens.Lens, "50mm");
        let m = RawMetadata::from_libraw(&d, &path);
        assert_eq!(m.camera(), "Nikon D850");
        assert_eq!(m.lens, "50mm");
    }

    #[test]
    fn from_libraw_flip_swaps_dimensions() {
        let mut d = zeroed_raw();
        d.sizes.width = 300;
        d.sizes.height = 200;
        for (flip, swapped) in [(0, false), (3, false), (5, true), (6, true), (4, true)] {
            d.sizes.flip = flip;
            let m = RawMetadata::from_libraw(&d, Path::new("a.dng"));
            let want = if swapped { (200, 300) } else { (300, 200) };
            assert_eq!((m.width, m.height), want, "flip {flip}");
            assert_eq!(m.flip, flip);
        }
    }

    #[test]
    fn from_libraw_non_utf8_strings() {
        let mut d = zeroed_raw();
        d.idata.make[0] = 0xffu8 as c_char;
        d.idata.make[1] = b'X' as c_char;
        let m = RawMetadata::from_libraw(&d, Path::new(""));
        assert_eq!(m.make, "\u{fffd}X");
        assert_eq!(m.file_name, "");
    }

    #[test]
    fn serializes_to_json() {
        let v = serde_json::to_value(raw_meta()).unwrap();
        assert_eq!(v["make"], "Canon");
        assert_eq!(v["iso"], 400.0);
    }
}
