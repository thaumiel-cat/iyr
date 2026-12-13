//! Headless commands: `info` and batch `convert`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Args, Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;

use crate::export::{self, ExportOptions, Format};
use crate::params::EditParams;
use crate::pipeline;

#[derive(Debug, Parser)]
#[command(
    name = "iyr",
    version,
    about = "Raw photo viewer, light editor and transcoder"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    /// Image file or folder to open in the viewer.
    pub path: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Open the viewer (the default when no command is given).
    Open { path: Option<PathBuf> },
    /// Print image information.
    Info {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Output JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Convert images to portable formats.
    Convert(ConvertArgs),
}

#[derive(Debug, Args)]
pub struct ConvertArgs {
    /// Files or folders to convert.
    #[arg(required = true)]
    pub inputs: Vec<PathBuf>,
    /// Output format(s); repeat or separate with commas.
    #[arg(short = 't', long = "to", value_delimiter = ',', default_value = "jpg")]
    pub formats: Vec<Format>,
    /// Output folder (default: next to each input).
    #[arg(short, long)]
    pub out: Option<PathBuf>,
    /// Quality for JPEG/AVIF, 1-100.
    #[arg(short, long, default_value_t = 90, value_parser = clap::value_parser!(u8).range(1..=100))]
    pub quality: u8,
    /// Resize so the longest edge is at most this many pixels (at least 1).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub max_size: Option<u32>,
    /// Bits per channel for PNG/TIFF: 8 or 16.
    #[arg(
        long,
        default_value_t = 16,
        value_parser = PossibleValuesParser::new(["8", "16"]).map(|s| s.parse::<u8>().unwrap())
    )]
    pub bits: u8,
    /// AVIF encoder speed, 1 (slow, smaller) to 10 (fast).
    #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u8).range(1..=10))]
    pub avif_speed: u8,
    /// Ignore edits saved by the viewer (`.iyr.json` sidecars).
    #[arg(long)]
    pub no_sidecar: bool,
    /// Don't copy camera EXIF data into the output.
    #[arg(long)]
    pub no_exif: bool,
    /// Replace existing output files.
    #[arg(long)]
    pub overwrite: bool,
    /// Files to process at once, at least 1 (default: half the CPU cores, at most 4).
    #[arg(short, long, value_parser = parse_jobs)]
    pub jobs: Option<usize>,
}

fn parse_jobs(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(0) => Err("must be at least 1".into()),
        Ok(n) => Ok(n),
        Err(e) => Err(e.to_string()),
    }
}

impl ConvertArgs {
    /// Re-check the constraints clap enforces at parse time, for arguments
    /// built in code.
    pub fn validate(&self) -> Result<()> {
        if self.bits != 8 && self.bits != 16 {
            bail!("--bits must be 8 or 16, not {}", self.bits);
        }
        if !export::QUALITY_RANGE.contains(&self.quality) {
            bail!("--quality must be 1-100, not {}", self.quality);
        }
        if !export::AVIF_SPEED_RANGE.contains(&self.avif_speed) {
            bail!("--avif-speed must be 1-10, not {}", self.avif_speed);
        }
        if self.max_size == Some(0) {
            bail!("--max-size must be at least 1");
        }
        if self.jobs == Some(0) {
            bail!("--jobs must be at least 1");
        }
        if self.formats.is_empty() {
            bail!("no output format given");
        }
        Ok(())
    }

    /// Export options for one output format.
    pub fn export_options(&self, format: Format) -> ExportOptions {
        ExportOptions {
            format,
            quality: self.quality,
            sixteen_bit: self.bits == 16,
            max_size: self.max_size,
            write_exif: !self.no_exif,
            avif_speed: self.avif_speed,
        }
    }

    /// Requested formats in order, without duplicates (`-t jpg,jpeg` → `[Jpg]`).
    pub fn unique_formats(&self) -> Vec<Format> {
        let mut out: Vec<Format> = Vec::with_capacity(self.formats.len());
        for &f in &self.formats {
            if !out.contains(&f) {
                out.push(f);
            }
        }
        out
    }
}

/// One input and the files it will be written to.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvertJob {
    pub input: PathBuf,
    pub targets: Vec<(Format, PathBuf)>,
}

/// Best-effort absolute, symlink-free form of `p` for comparing paths; works
/// for files that don't exist yet as long as their folder does.
fn normalize(p: &Path) -> PathBuf {
    if let Ok(c) = p.canonicalize() {
        return c;
    }
    match (p.parent(), p.file_name()) {
        (Some(dir), Some(name)) => {
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            dir.canonicalize()
                .map_or_else(|_| p.to_path_buf(), |d| d.join(name))
        }
        _ => p.to_path_buf(),
    }
}

/// Work out every output file of a batch, rejecting batches where an output
/// would replace one of the inputs or two inputs would write the same file.
/// Inputs given twice (e.g. a file and its folder) are converted once.
pub fn plan_conversion(files: &[PathBuf], a: &ConvertArgs) -> Result<Vec<ConvertJob>> {
    let formats = a.unique_formats();
    let mut inputs: HashMap<PathBuf, &Path> = HashMap::new();
    let mut jobs = Vec::new();
    for file in files {
        let key = normalize(file);
        if inputs.contains_key(&key) {
            continue;
        }
        inputs.insert(key, file);
        let out_dir = match &a.out {
            Some(o) => o.clone(),
            None => file.parent().unwrap_or(Path::new(".")).to_path_buf(),
        };
        let targets = formats
            .iter()
            .map(|&f| (f, export::output_path(file, &out_dir, f)))
            .collect();
        jobs.push(ConvertJob {
            input: file.clone(),
            targets,
        });
    }
    let mut outputs: HashMap<PathBuf, &Path> = HashMap::new();
    for job in &jobs {
        for (_, t) in &job.targets {
            let key = normalize(t);
            if let Some(src) = inputs.get(&key) {
                bail!(
                    "converting {} would overwrite the input {}",
                    job.input.display(),
                    src.display()
                );
            }
            if let Some(other) = outputs.insert(key, &job.input) {
                bail!(
                    "{} and {} would both be written to {}",
                    other.display(),
                    job.input.display(),
                    t.display()
                );
            }
        }
    }
    Ok(jobs)
}

fn expand_inputs(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for p in inputs {
        if p.is_dir() {
            files.extend(pipeline::list_images(p)?);
        } else if p.is_file() {
            files.push(p.clone());
        } else {
            bail!("{} does not exist", p.display());
        }
    }
    Ok(files)
}

pub fn info(files: &[PathBuf], json: bool) -> Result<()> {
    for f in expand_inputs(files)? {
        let meta = if pipeline::is_raw(&f) {
            crate::libraw::RawProcessor::open(&f)?.metadata(&f)
        } else {
            let (w, h) = image::image_dimensions(&f)?;
            crate::metadata::RawMetadata::for_plain_image(&f, w, h)
        };
        if json {
            println!("{}", serde_json::to_string_pretty(&meta)?);
        } else {
            for (k, v) in meta.rows() {
                println!("{k:>14}  {v}");
            }
            println!();
        }
    }
    Ok(())
}

pub fn convert(a: ConvertArgs) -> Result<()> {
    a.validate()?;
    let files = expand_inputs(&a.inputs)?;
    if files.is_empty() {
        bail!("no supported images found");
    }
    if let Some(out) = &a.out {
        std::fs::create_dir_all(out)
            .with_context(|| format!("creating output folder {}", out.display()))?;
    }
    let plan = plan_conversion(&files, &a)?;
    let jobs = a.jobs.unwrap_or_else(|| {
        (std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).clamp(1, 4)
    });
    let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs).build()?;

    let outputs: usize = plan.iter().map(|j| j.targets.len()).sum();
    let bar = ProgressBar::new(outputs as u64);
    bar.set_style(
        ProgressStyle::with_template(
            "{spinner} [{elapsed_precise}] {bar:30} {pos}/{len} {wide_msg}",
        )
        .unwrap()
        .progress_chars("=> "),
    );
    let failures = AtomicUsize::new(0);

    pool.install(|| {
        plan.par_iter().for_each(|job| {
            if let Err(e) = convert_one(job, &a, &bar) {
                failures.fetch_add(1, Ordering::Relaxed);
                bar.println(format!("error: {}: {e:#}", job.input.display()));
            }
        });
    });
    bar.finish_and_clear();
    let failed = failures.into_inner();
    let ok = plan.len() - failed;
    eprintln!("Converted {ok} of {} image(s).", plan.len());
    if failed > 0 {
        bail!("{failed} of {} image(s) failed", plan.len());
    }
    Ok(())
}

fn convert_one(job: &ConvertJob, a: &ConvertArgs, bar: &ProgressBar) -> Result<()> {
    for (_, t) in &job.targets {
        export::ensure_writable(t, a.overwrite)?;
    }
    let edit = if a.no_sidecar {
        EditParams::default()
    } else {
        match EditParams::try_load_sidecar(&job.input) {
            Ok(p) => p.unwrap_or_default(),
            Err(e) => {
                bar.println(format!("warning: ignoring unreadable edits: {e:#}"));
                EditParams::default()
            }
        }
    };
    bar.set_message(crate::metadata::file_name(&job.input));
    let (img, meta) = pipeline::process_full(&job.input, &edit)?;
    for &(format, ref target) in &job.targets {
        export::write_image(&img, &a.export_options(format), Some(&meta), target)?;
        bar.inc(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use clap::error::ErrorKind;
    use image::{ColorType, GenericImageView};
    use std::ffi::OsString;
    use tempfile::TempDir;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("iyr").chain(args.iter().copied()))
    }

    fn parse_convert<I, S>(args: I) -> Result<ConvertArgs, clap::Error>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let argv: Vec<OsString> = ["iyr", "convert"]
            .into_iter()
            .map(OsString::from)
            .chain(args.into_iter().map(Into::into))
            .collect();
        match Cli::try_parse_from(argv)?.command {
            Some(Command::Convert(c)) => Ok(c),
            other => panic!("expected convert, got {other:?}"),
        }
    }

    fn convert_err(args: &[&str]) -> ErrorKind {
        parse_convert(args.iter().copied()).unwrap_err().kind()
    }

    fn png(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let p = dir.join(name);
        image::RgbImage::from_fn(w, h, |x, y| image::Rgb([x as u8 * 10, y as u8 * 10, 128]))
            .save(&p)
            .unwrap();
        p
    }

    fn run(args: Vec<OsString>) -> Result<()> {
        convert(parse_convert(args).expect("parse"))
    }

    fn os(items: &[&dyn AsRef<std::ffi::OsStr>]) -> Vec<OsString> {
        items.iter().map(|s| s.as_ref().to_os_string()).collect()
    }

    // ---- parsing ----------------------------------------------------------

    #[test]
    fn clap_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn convert_defaults() {
        let c = parse_convert(["a.arw"]).unwrap();
        assert_eq!(c.inputs, [PathBuf::from("a.arw")]);
        assert_eq!(c.formats, [Format::Jpg]);
        assert_eq!((c.quality, c.bits, c.avif_speed), (90, 16, 6));
        assert_eq!((c.max_size, c.jobs, &c.out), (None, None, &None));
        assert!(!c.no_sidecar && !c.no_exif && !c.overwrite);
        assert!(c.validate().is_ok());
        assert_eq!(c.export_options(Format::Jpg), ExportOptions::default());
    }

    #[test]
    fn convert_all_flags() {
        let c = parse_convert([
            "a",
            "b",
            "-t",
            "png",
            "-o",
            "out",
            "-q",
            "75",
            "--max-size",
            "800",
            "--bits",
            "8",
            "--avif-speed",
            "3",
            "--no-sidecar",
            "--no-exif",
            "--overwrite",
            "-j",
            "3",
        ])
        .unwrap();
        assert_eq!(c.inputs.len(), 2);
        assert_eq!(c.out, Some(PathBuf::from("out")));
        assert_eq!((c.quality, c.bits, c.avif_speed), (75, 8, 3));
        assert_eq!((c.max_size, c.jobs), (Some(800), Some(3)));
        assert!(c.no_sidecar && c.no_exif && c.overwrite);
        let o = c.export_options(Format::Avif);
        assert_eq!(o.format, Format::Avif);
        assert!(!o.sixteen_bit && !o.write_exif);
        assert_eq!((o.quality, o.avif_speed, o.max_size), (75, 3, Some(800)));
    }

    #[test]
    fn formats_comma_repeat_and_aliases() {
        let c = parse_convert(["x", "-t", "png,webp", "-t", "tif", "--to=avif"]).unwrap();
        assert_eq!(
            c.formats,
            [Format::Png, Format::Webp, Format::Tiff, Format::Avif]
        );
        let c = parse_convert(["x", "-t", "jpeg,tiff,JPG"]).unwrap_err();
        assert_eq!(
            c.kind(),
            ErrorKind::InvalidValue,
            "values are case-sensitive"
        );
        let c = parse_convert(["x", "-t", "jpeg,tiff"]).unwrap();
        assert_eq!(c.formats, [Format::Jpg, Format::Tiff]);
        let c = parse_convert(["x", "-t", "jpg,jpeg", "-t", "jpg", "-t", "png"]).unwrap();
        assert_eq!(c.unique_formats(), [Format::Jpg, Format::Png]);
        assert_eq!(convert_err(&["x", "-t", "gif"]), ErrorKind::InvalidValue);
        assert_eq!(
            convert_err(&["x", "-t", "png,bmp"]),
            ErrorKind::InvalidValue
        );
        assert!(parse_convert(["x", "-t"]).is_err());
    }

    #[test]
    fn numeric_bounds() {
        for ok in ["1", "50", "100"] {
            assert!(parse_convert(["x", "-q", ok]).is_ok(), "quality {ok}");
        }
        for bad in ["0", "101", "255", "256", "-1", "abc", "50.5"] {
            assert!(parse_convert(["x", "-q", bad]).is_err(), "quality {bad}");
        }
        for (ok, v) in [("8", 8), ("16", 16)] {
            assert_eq!(parse_convert(["x", "--bits", ok]).unwrap().bits, v);
        }
        for bad in ["12", "0", "7", "9", "15", "32", "-8", "08x", ""] {
            assert!(parse_convert(["x", "--bits", bad]).is_err(), "bits {bad}");
        }
        assert_eq!(convert_err(&["x", "--bits", "12"]), ErrorKind::InvalidValue);
        for ok in ["1", "10"] {
            assert!(
                parse_convert(["x", "--avif-speed", ok]).is_ok(),
                "speed {ok}"
            );
        }
        for bad in ["0", "11", "-1", "fast"] {
            assert!(
                parse_convert(["x", "--avif-speed", bad]).is_err(),
                "speed {bad}"
            );
        }
        assert_eq!(parse_convert(["x", "-j", "1"]).unwrap().jobs, Some(1));
        assert_eq!(parse_convert(["x", "--jobs", "64"]).unwrap().jobs, Some(64));
        for bad in ["0", "-1", "many", ""] {
            assert!(parse_convert(["x", "--jobs", bad]).is_err(), "jobs {bad}");
        }
        assert_eq!(
            convert_err(&["x", "--jobs", "0"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            parse_convert(["x", "--max-size", "1"]).unwrap().max_size,
            Some(1)
        );
        assert_eq!(
            parse_convert(["x", "--max-size", "4294967295"])
                .unwrap()
                .max_size,
            Some(u32::MAX)
        );
        for bad in ["0", "-5", "4294967296", "big"] {
            assert!(
                parse_convert(["x", "--max-size", bad]).is_err(),
                "max {bad}"
            );
        }
    }

    #[test]
    fn missing_inputs_and_unknown_args() {
        assert_eq!(convert_err(&[]), ErrorKind::MissingRequiredArgument);
        assert_eq!(
            convert_err(&["-t", "png"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(convert_err(&["x", "--bogus"]), ErrorKind::UnknownArgument);
        assert_eq!(
            parse(&["info"]).unwrap_err().kind(),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn top_level_forms() {
        let c = parse(&[]).unwrap();
        assert!(c.command.is_none() && c.path.is_none());
        let c = parse(&["photo.arw"]).unwrap();
        assert!(c.command.is_none());
        assert_eq!(c.path, Some(PathBuf::from("photo.arw")));
        let c = parse(&["/some/folder"]).unwrap();
        assert_eq!(c.path, Some(PathBuf::from("/some/folder")));
        assert!(matches!(
            parse(&["open"]).unwrap().command,
            Some(Command::Open { path: None })
        ));
        match parse(&["open", "x.nef"]).unwrap().command {
            Some(Command::Open { path }) => assert_eq!(path, Some(PathBuf::from("x.nef"))),
            other => panic!("{other:?}"),
        }
        match parse(&["info", "a.arw", "b.jpg", "--json"])
            .unwrap()
            .command
        {
            Some(Command::Info { files, json }) => {
                assert_eq!(files.len(), 2);
                assert!(json);
            }
            other => panic!("{other:?}"),
        }
        match parse(&["info", "a.arw"]).unwrap().command {
            Some(Command::Info { json, .. }) => assert!(!json),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse(&["--version"]).unwrap_err().kind(),
            ErrorKind::DisplayVersion
        );
        assert_eq!(
            parse(&["--help"]).unwrap_err().kind(),
            ErrorKind::DisplayHelp
        );
        assert!(parse(&["a", "b"]).is_err());
    }

    #[test]
    fn validate_rejects_programmatic_values() {
        let base = parse_convert(["x"]).unwrap();
        let bad = [
            ConvertArgs {
                bits: 12,
                ..parse_convert(["x"]).unwrap()
            },
            ConvertArgs {
                quality: 0,
                ..parse_convert(["x"]).unwrap()
            },
            ConvertArgs {
                quality: 101,
                ..parse_convert(["x"]).unwrap()
            },
            ConvertArgs {
                avif_speed: 0,
                ..parse_convert(["x"]).unwrap()
            },
            ConvertArgs {
                avif_speed: 11,
                ..parse_convert(["x"]).unwrap()
            },
            ConvertArgs {
                max_size: Some(0),
                ..parse_convert(["x"]).unwrap()
            },
            ConvertArgs {
                jobs: Some(0),
                ..parse_convert(["x"]).unwrap()
            },
            ConvertArgs {
                formats: vec![],
                ..parse_convert(["x"]).unwrap()
            },
        ];
        assert!(base.validate().is_ok());
        for a in bad {
            assert!(a.validate().is_err(), "{a:?}");
            assert!(convert(a).is_err());
        }
    }

    // ---- expand_inputs / plan ---------------------------------------------

    #[test]
    fn expand_inputs_cases() {
        let dir = TempDir::new().unwrap();
        let d = dir.path();
        let b = png(d, "b.png", 2, 2);
        let a = png(d, "a.png", 2, 2);
        std::fs::write(d.join("notes.txt"), "x").unwrap();
        std::fs::write(d.join("a.png.iyr.json"), "{}").unwrap();
        std::fs::create_dir(d.join("sub")).unwrap();
        png(&d.join("sub"), "deep.png", 2, 2);
        std::fs::create_dir(d.join("empty")).unwrap();

        assert_eq!(
            expand_inputs(std::slice::from_ref(&a)).unwrap(),
            std::slice::from_ref(&a)
        );
        // Folders: supported files only, sorted, not recursive.
        assert_eq!(
            expand_inputs(&[d.to_path_buf()]).unwrap(),
            [a.clone(), b.clone()]
        );
        assert!(expand_inputs(&[d.join("empty")]).unwrap().is_empty());
        assert!(expand_inputs(&[]).unwrap().is_empty());
        // Explicit files are kept even if their extension is unknown.
        assert_eq!(expand_inputs(&[d.join("notes.txt")]).unwrap().len(), 1);
        let err = expand_inputs(&[a.clone(), d.join("missing.png")]).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert_eq!(
            expand_inputs(&[b.clone(), d.join("sub")]).unwrap(),
            [b, d.join("sub/deep.png")]
        );
    }

    #[test]
    fn plan_dedupes_and_detects_collisions() {
        let dir = TempDir::new().unwrap();
        let d = dir.path();
        let a = png(d, "a.png", 2, 2);
        let out = d.join("out");
        std::fs::create_dir(&out).unwrap();
        let mut args = parse_convert([&a, &out]).unwrap();
        args.inputs = vec![a.clone()];
        args.out = Some(out.clone());
        args.formats = vec![Format::Jpg, Format::Jpg, Format::Webp];

        // Same file twice, via a different spelling: one job, two targets.
        let dotted = d.join(".").join("a.png");
        let plan = plan_conversion(&[a.clone(), dotted], &args).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan[0].targets,
            [
                (Format::Jpg, out.join("a.jpg")),
                (Format::Webp, out.join("a.webp"))
            ]
        );

        // Two inputs with the same stem → same output.
        let a_jpg = png(d, "a.tif", 2, 2);
        let err = plan_conversion(&[a.clone(), a_jpg.clone()], &args).unwrap_err();
        assert!(err.to_string().contains("would both be written"), "{err}");

        // Distinct multi-dot names do not collide.
        let v1 = png(d, "x.v1.png", 2, 2);
        let v2 = png(d, "x.v2.png", 2, 2);
        assert_eq!(plan_conversion(&[v1, v2], &args).unwrap().len(), 2);

        // Output next to the input would replace the input itself.
        args.out = None;
        args.formats = vec![Format::Png];
        let err = plan_conversion(std::slice::from_ref(&a), &args).unwrap_err();
        assert!(err.to_string().contains("overwrite the input"), "{err}");
        // ... or another input in the batch.
        args.formats = vec![Format::Tiff];
        let err = plan_conversion(&[a.clone(), a_jpg], &args).unwrap_err();
        assert!(err.to_string().contains("overwrite the input"), "{err}");
    }

    // ---- convert end-to-end -------------------------------------------------

    #[test]
    fn convert_creates_output_dir() {
        let dir = TempDir::new().unwrap();
        let a = png(dir.path(), "a.png", 20, 10);
        let out = dir.path().join("x/y/z");
        run(os(&[&a, &"-o", &out, &"-j", &"1"])).unwrap();
        let img = image::open(out.join("a.jpg")).unwrap();
        assert_eq!(img.dimensions(), (20, 10));
    }

    #[test]
    fn convert_next_to_input_by_default() {
        let dir = TempDir::new().unwrap();
        let a = png(dir.path(), "a.png", 20, 10);
        run(os(&[&a, &"-t", &"webp"])).unwrap();
        assert!(image::open(dir.path().join("a.webp")).is_ok());
        // The input is untouched.
        assert_eq!(image::open(&a).unwrap().dimensions(), (20, 10));
    }

    #[test]
    fn convert_out_is_a_file_errors() {
        let dir = TempDir::new().unwrap();
        let a = png(dir.path(), "a.png", 4, 4);
        let err = run(os(&[&a, &"-o", &a])).unwrap_err();
        assert!(format!("{err:#}").contains("output folder"), "{err:#}");
    }

    #[test]
    fn convert_respects_overwrite() {
        let dir = TempDir::new().unwrap();
        let a = png(dir.path(), "a.png", 20, 10);
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let target = out.join("a.jpg");
        std::fs::write(&target, b"keep me").unwrap();
        let err = run(os(&[&a, &"-o", &out])).unwrap_err();
        assert!(err.to_string().contains("1 of 1 image(s) failed"), "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
        run(os(&[&a, &"-o", &out, &"--overwrite"])).unwrap();
        assert_eq!(image::open(&target).unwrap().dimensions(), (20, 10));
    }

    #[test]
    fn convert_never_overwrites_its_input() {
        let dir = TempDir::new().unwrap();
        let a = png(dir.path(), "a.png", 20, 10);
        let before = std::fs::read(&a).unwrap();
        let err = run(os(&[
            &a,
            &"-t",
            &"png",
            &"--overwrite",
            &"--max-size",
            &"5",
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("overwrite the input"), "{err}");
        assert_eq!(std::fs::read(&a).unwrap(), before);
    }

    #[test]
    fn convert_multiple_formats_and_options() {
        let dir = TempDir::new().unwrap();
        let a = png(dir.path(), "a.png", 20, 10);
        let out = dir.path().join("out");
        run(os(&[
            &a,
            &"-o",
            &out,
            &"-t",
            &"png,tif,jpeg",
            &"-t",
            &"webp",
            &"-t",
            &"jpg",
            &"-t",
            &"avif",
            &"--avif-speed",
            &"10",
            &"--max-size",
            &"5",
            &"--bits",
            &"8",
        ]))
        .unwrap();
        let mut names: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["a.avif", "a.jpg", "a.png", "a.tif", "a.webp"]);
        for n in ["a.jpg", "a.png", "a.tif", "a.webp"] {
            let img = image::open(out.join(n)).unwrap();
            assert_eq!(img.dimensions(), (5, 3), "{n}");
            assert_eq!(img.color(), ColorType::Rgb8, "{n}");
        }
        let avif = std::fs::read(out.join("a.avif")).unwrap();
        assert_eq!(&avif[4..12], b"ftypavif");

        // 16-bit (the default) for PNG/TIFF.
        run(os(&[&a, &"-o", &out, &"-t", &"png,tiff", &"--overwrite"])).unwrap();
        for n in ["a.png", "a.tif"] {
            assert_eq!(
                image::open(out.join(n)).unwrap().color(),
                ColorType::Rgb16,
                "{n}"
            );
        }
    }

    #[test]
    fn convert_folder_input() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        png(&src, "one.png", 4, 4);
        png(&src, "two.png", 6, 2);
        std::fs::write(src.join("readme.txt"), "x").unwrap();
        let out = dir.path().join("out");
        // The folder and one of its files: converted once each.
        run(os(&[
            &src,
            &src.join("one.png"),
            &"-o",
            &out,
            &"-t",
            &"png",
        ]))
        .unwrap();
        assert_eq!(
            image::open(out.join("one.png")).unwrap().dimensions(),
            (4, 4)
        );
        assert_eq!(
            image::open(out.join("two.png")).unwrap().dimensions(),
            (6, 2)
        );
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);
    }

    #[test]
    fn convert_empty_or_missing_inputs() {
        let dir = TempDir::new().unwrap();
        let err = run(os(&[&dir.path()])).unwrap_err();
        assert!(err.to_string().contains("no supported images"), "{err}");
        let err = run(os(&[&dir.path().join("missing.png")])).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        // Nothing was created.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn convert_applies_sidecar_unless_disabled() {
        let dir = TempDir::new().unwrap();
        let a = png(dir.path(), "a.png", 20, 10);
        let mut edit = EditParams::default();
        edit.geometry.rotate = 1;
        edit.save_sidecar(&a).unwrap();
        let out = dir.path().join("out");
        run(os(&[&a, &"-o", &out, &"-t", &"png"])).unwrap();
        assert_eq!(
            image::open(out.join("a.png")).unwrap().dimensions(),
            (10, 20)
        );
        run(os(&[
            &a,
            &"-o",
            &out,
            &"-t",
            &"png",
            &"--overwrite",
            &"--no-sidecar",
        ]))
        .unwrap();
        assert_eq!(
            image::open(out.join("a.png")).unwrap().dimensions(),
            (20, 10)
        );
        // A corrupt sidecar is ignored rather than failing the conversion.
        std::fs::write(crate::params::sidecar_path(&a), "{not json").unwrap();
        run(os(&[&a, &"-o", &out, &"-t", &"png", &"--overwrite"])).unwrap();
        assert_eq!(
            image::open(out.join("a.png")).unwrap().dimensions(),
            (20, 10)
        );
    }

    #[test]
    fn convert_reports_failures() {
        let dir = TempDir::new().unwrap();
        let good = png(dir.path(), "good.png", 8, 8);
        let bad = dir.path().join("bad.png");
        std::fs::write(&bad, b"not a png").unwrap();
        let out = dir.path().join("out");
        let err = run(os(&[&good, &bad, &"-o", &out])).unwrap_err();
        assert_eq!(err.to_string(), "1 of 2 image(s) failed");
        assert!(out.join("good.jpg").exists());
        assert!(!out.join("bad.jpg").exists());
    }

    // ---- info -------------------------------------------------------------

    #[test]
    fn info_cases() {
        let dir = TempDir::new().unwrap();
        let a = png(dir.path(), "a.png", 3, 2);
        info(std::slice::from_ref(&a), false).unwrap();
        info(std::slice::from_ref(&a), true).unwrap();
        info(&[dir.path().to_path_buf()], false).unwrap();
        let err = info(&[dir.path().join("missing.jpg")], false).unwrap_err();
        assert!(err.to_string().contains("does not exist"));
        let txt = dir.path().join("t.txt");
        std::fs::write(&txt, "hello").unwrap();
        assert!(info(&[txt], false).is_err());
    }

    // ---- optional real raw --------------------------------------------------

    /// Set `IYR_TEST_RAW=/path/to/file.ARW` to run; outputs go to a tempdir.
    #[test]
    fn convert_real_raw() {
        let Some(raw) = std::env::var_os("IYR_TEST_RAW").map(PathBuf::from) else {
            return;
        };
        info(std::slice::from_ref(&raw), true).unwrap();
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("out");
        run(os(&[
            &raw,
            &"-o",
            &out,
            &"-t",
            &"jpg,png,webp",
            &"--max-size",
            &"256",
            &"--bits",
            &"8",
        ]))
        .unwrap();
        let stem = raw.file_stem().unwrap().to_string_lossy().into_owned();
        for ext in ["jpg", "png", "webp"] {
            let p = out.join(format!("{stem}.{ext}"));
            let img = image::open(&p).unwrap();
            assert_eq!(img.width().max(img.height()), 256, "{ext}");
            let m = little_exif::metadata::Metadata::new_from_path(&p).unwrap();
            let make = m
                .get_tag(&little_exif::exif_tag::ExifTag::Make(String::new()))
                .next();
            assert!(make.is_some(), "{ext}: no EXIF Make");
        }
    }
}
