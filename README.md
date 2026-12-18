# iyr

A lightweight raw photo viewer, editor and transcoder: a small darktable-style tool written in Rust with [egui](https://github.com/emilk/egui) and [LibRaw](https://www.libraw.org/).

- **View** camera raws (CR2/CR3, NEF, ARW, RAF, ORF, RW2, DNG and the rest of LibRaw's list) and ordinary JPEG/PNG/TIFF/WebP files.
- **Inspect** camera, lens, exposure, date, sensor size, as-shot white balance and an RGB histogram with clipping warnings.
- **Edit**: white balance mode, demosaic algorithm, highlight recovery, noise reduction, exposure (with Auto), contrast, highlights, shadows, blacks, temperature, tint, saturation, vibrance, lens correction of distortion, colour fringing and vignetting (search 1,500 lens profiles or match the photo's lens), perspective, straighten, rotate, mirror and crop.
- **Export** to JPEG, PNG (8/16-bit), TIFF (8/16-bit), WebP (lossless) and AVIF, with optional resizing and camera EXIF copied over.
- **Batch convert** from the command line.

Edits are non-destructive. They are saved next to the image as `<file>.iyr.json`, and the CLI applies them too.

## Building

You need the Rust toolchain and the LibRaw development files:

```bash
sudo dnf install LibRaw-devel        # Fedora
sudo apt install libraw-dev          # Debian / Ubuntu
sudo pacman -S libraw                # Arch
brew install libraw                  # macOS
```

Bindings are generated at build time with bindgen, which needs libclang. The build finds clang's builtin headers on its own even when the `clang` binary isn't installed.

```bash
cargo build --release
```

## Installing

```bash
make install
```

This builds a release binary and installs it for your user:

- `~/.local/bin/iyr`: the program (make sure `~/.local/bin` is on your `PATH`)
- `~/.local/share/applications/iyr.desktop`: an app-launcher entry, which also adds iyr to "Open with" for raw files

`make uninstall` removes both. Set `PREFIX` for another location, for example `sudo make install PREFIX=/usr/local` for a system-wide install. `DESTDIR` is supported for packaging. You can also run `cargo install --path . --root ~/.local`, which installs just the binary.

## Development

```bash
make check      # rustfmt, clippy (warnings are errors) and tests
```

Tests that need a real raw file are skipped unless you point them at one:

```bash
IYR_TEST_RAW=/path/to/landscape.ARW IYR_TEST_RAW_PORTRAIT=/path/to/portrait.ARW cargo test
```

CI (`.github/workflows/ci.yml`) runs formatting, clippy, tests, a release build and the install target on Ubuntu 24.04. It also uploads the Linux binary as a build artifact.

## Viewer

```bash
iyr                      # reopen the last folder
iyr ~/Pictures/shoot     # open a folder
iyr photo.ARW            # open a file (and its folder)
```

You can also drag a file or folder onto the window.

| Key | Action |
| --- | --- |
| ← / → or ↑ / ↓ (or Space) | previous / next image |
| Delete | remove the image from the film strip (the file is kept) |
| F, double-click | fit to window |
| 1, double-click | zoom 1:1 (of the preview) |
| scroll / drag | zoom / pan |
| hold `\` | show the original |
| Ctrl+O | open file |
| Ctrl+E | export |
| Ctrl+S | save edits now (they also autosave) |

**Lens correction** removes barrel and pincushion distortion, red/cyan and blue/yellow colour fringes towards the corners (lateral chromatic aberration) and dark corners (vignetting). If the photo's lens is in the database, it is offered as **Photo's lens**; otherwise type part of its name (e.g. `sony 16-50`) in the search box. The focal length, aperture and camera crop factor are read from the photo and can be adjusted, and each correction can be switched off (not every lens has all three calibrated). **Vignetting amount** scales the profile's vignetting correction: some calibrations overcorrect for some cameras, leaving the corners too bright. The **Distortion**, **Vignetting**, **Red fringe** and **Blue fringe** sliders fix lenses without a profile, or fine-tune one.

**Perspective** straightens buildings: **Vertical** makes walls that lean together (from tilting the camera up or down) parallel, **Horizontal** does the same for a wall shot at an angle, and **Straighten** rotates up to 20° to level a horizon. Distortion, perspective and straightening zoom the image slightly so no blank corners appear.

Double-click any slider to reset it. **Copy / Paste settings** applies one image's look to another (crop excluded; a pasted lens profile takes the target photo's focal length and aperture). Remove images you don't want from the film strip with its ✕ button, by right-clicking, or with Delete; **Restore** brings them back. Nothing is deleted from disk.

From the export window you can export the current image or every image on the film strip, each with its own saved edits. With **Use this image's lens correction for all** (on by default), every image on the strip gets the current image's lens correction at its own focal length and aperture; images from another lens use that lens's profile. Perspective, crop and tone stay per image. The window shows an estimated size per image and in total. A few images are rendered small and encoded with your settings, then corrected against one image developed at full size. Type a **Target** size (in total or per image) and press **Fit** to get the highest quality that fits. If lowering quality isn't enough, the images are made smaller.

The on-screen preview comes from LibRaw's fast half-size decode, downscaled to 2560 px. Exports always run the full-resolution pipeline with the chosen demosaic algorithm.

## Command line

```bash
iyr info photo.ARW               # metadata table
iyr info --json *.NEF            # machine-readable

iyr convert ~/shoot -t jpg -q 85 --max-size 2048 -o ~/shoot/web
iyr convert a.CR3 b.CR3 -t png,tiff --bits 16
iyr convert raw/ -t avif --avif-speed 4 -o out/
```

`convert` options: `-t/--to` (jpg, png, tiff, webp, avif; comma-separated or repeated), `-o/--out`, `-q/--quality`, `--max-size`, `--bits 8|16`, `--avif-speed`, `--no-sidecar`, `--no-exif`, `--overwrite`, `-j/--jobs`.

## How it works

1. **Develop** (`src/libraw`): LibRaw demosaics into linear 16-bit RGB with sRGB primaries. White balance, demosaic, highlight mode and denoise are applied here. Results are cached, so tone sliders don't re-decode.
2. **Edit** (`src/pipeline.rs`): rotate and mirror; lens and perspective corrections in one resampling pass (distortion, per-channel scaling for colour fringes and a brightness gain for vignetting from a lensfun profile, `src/lens.rs`, plus perspective and straightening, scaled to fill the frame); crop; then tone and colour in linear light. Raws get a +0.7 EV baseline (darktable does the same), and the result is encoded to sRGB.
3. **Export** (`src/export.rs`): the image is encoded with the `image` crate, and EXIF is written with `little_exif`.

## Lens data

Lens profiles come from the [lensfun](https://github.com/lensfun/lensfun) database, © the lensfun contributors, under [CC BY-SA 3.0](https://creativecommons.org/licenses/by-sa/3.0/). The converted table in `data/lensfun.tsv` is shared under the same license; see `data/LENSFUN.md` for how it was made and how to update it.
