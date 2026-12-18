//! Top bar, status bar, the right-hand edit panel and the export window.

use std::ops::RangeInclusive;

use egui::{Color32, RichText, Sense, Slider, Vec2};

use super::IyrApp;
use crate::export::Format;
use crate::lens::{self, LensId, PhotoLens};
use crate::params::{
    Demosaic, DevelopParams, EditParams, Geometry, Highlights, LensParams, LensProfile,
    Perspective, ToneParams, WhiteBalance,
};
use crate::pipeline::{PLAIN_EXTENSIONS, RAW_EXTENSIONS};

pub fn top_bar(app: &mut IyrApp, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    egui::Panel::top("top").show(ui, |ui| {
        ui.horizontal(|ui| {
            let open_file = ui
                .button("📂 Open…")
                .on_hover_text("Open an image (Ctrl+O)")
                .clicked()
                || ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::O));
            if open_file {
                let exts: Vec<&str> = RAW_EXTENSIONS
                    .iter()
                    .chain(PLAIN_EXTENSIONS)
                    .copied()
                    .collect();
                let mut dlg = rfd::FileDialog::new().add_filter("Images", &exts);
                if let Some(f) = &app.folder {
                    dlg = dlg.set_directory(f);
                }
                if let Some(p) = dlg.pick_file() {
                    app.open_path(&ctx, &p);
                }
            }
            if ui.button("🗁 Folder…").clicked() {
                let mut dlg = rfd::FileDialog::new();
                if let Some(f) = &app.folder {
                    dlg = dlg.set_directory(f);
                }
                if let Some(p) = dlg.pick_folder() {
                    app.open_path(&ctx, &p);
                }
            }
            ui.separator();
            let has = !app.files.is_empty();
            if ui
                .add_enabled(has, egui::Button::new("◀"))
                .on_hover_text("Previous (Left arrow)")
                .clicked()
            {
                app.step(&ctx, -1);
            }
            if ui
                .add_enabled(has, egui::Button::new("▶"))
                .on_hover_text("Next (Right arrow)")
                .clicked()
            {
                app.step(&ctx, 1);
            }
            if let (Some(i), Some(p)) = (app.current, app.current_path()) {
                ui.label(RichText::new(crate::metadata::file_name(p)).strong());
                ui.weak(format!("{}/{}", i + 1, app.files.len()));
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can = app.current.is_some();
                if ui
                    .add_enabled(can, egui::Button::new("💾 Export…"))
                    .on_hover_text("Ctrl+E")
                    .clicked()
                {
                    app.export.open = true;
                }
                ui.separator();
                if ui
                    .selectable_label(app.show_original, "Original")
                    .on_hover_text("Compare with unedited (hold \\)")
                    .clicked()
                {
                    app.show_original = !app.show_original;
                }
                if ui
                    .selectable_label(app.view.zoom == Some(1.0), "1:1")
                    .clicked()
                {
                    app.view.zoom = Some(1.0);
                }
                if ui
                    .selectable_label(app.view.zoom.is_none(), "Fit")
                    .clicked()
                {
                    app.view = super::ViewState {
                        zoom: None,
                        pan: Vec2::ZERO,
                    };
                }
            });
        });
    });
}

pub fn status_bar(app: &mut IyrApp, ui: &mut egui::Ui) {
    egui::Panel::bottom("status").show(ui, |ui| {
        ui.horizontal(|ui| {
            if app.loading || app.export.running {
                ui.spinner();
            }
            if app.export.running {
                let (d, t) = app.export.progress;
                ui.label(format!("{} ({}/{})", app.export.message, d, t));
            } else {
                ui.weak(&app.status);
            }
            if let Some(m) = &app.meta {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let mut parts = vec![m.camera()];
                    if m.iso > 0.0 {
                        parts.push(format!("ISO {:.0}", m.iso));
                    }
                    if m.shutter > 0.0 {
                        parts.push(m.shutter_text());
                    }
                    if m.aperture > 0.0 {
                        parts.push(format!("f/{:.1}", m.aperture));
                    }
                    if m.focal_length > 0.0 {
                        parts.push(format!("{:.0} mm", m.focal_length));
                    }
                    parts.retain(|p| !p.is_empty());
                    ui.weak(parts.join("  ·  "));
                });
            }
        });
    });
}

/// A slider that resets to `default` on double-click.
fn slider(ui: &mut egui::Ui, label: &str, v: &mut f32, range: RangeInclusive<f32>, default: f32) {
    let r = ui
        .add(
            Slider::new(v, range)
                .text(label)
                .step_by(0.01)
                .fixed_decimals(2),
        )
        .on_hover_text("Double-click to reset");
    if r.double_clicked() {
        *v = default;
    }
}

fn combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    label: &str,
    v: &mut T,
    all: &[T],
    name: fn(T) -> &'static str,
) {
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt(id)
            .selected_text(name(*v))
            .show_ui(ui, |ui| {
                for &o in all {
                    ui.selectable_value(v, o, name(o));
                }
            });
        ui.label(label);
    });
}

fn section(
    ui: &mut egui::Ui,
    title: &str,
    open: bool,
    reset: impl FnOnce(),
    body: impl FnOnce(&mut egui::Ui),
) {
    let id = ui.make_persistent_id(title);
    egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, open)
        .show_header(ui, |ui| {
            ui.strong(title);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("↺")
                    .on_hover_text("Reset this section")
                    .clicked()
                {
                    reset();
                }
            });
        })
        .body(body);
}

pub fn side_panel(app: &mut IyrApp, ui: &mut egui::Ui) {
    egui::Panel::right("edit")
        .resizable(true)
        .default_size(340.0)
        .size_range(280.0..=520.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    histogram(app, ui);
                    ui.add_space(4.0);
                    if app.current.is_none() {
                        ui.weak("No image selected.");
                        return;
                    }
                    info(app, ui);
                    ui.separator();
                    edit_controls(app, ui);
                });
        });
}

fn histogram(app: &IyrApp, ui: &mut egui::Ui) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 110.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, Color32::from_gray(18));
    let Some(h) = &app.histogram else { return };
    // Ignore the clipped end bins when scaling so they don't flatten everything.
    let max = h.bins[..3]
        .iter()
        .flat_map(|c| c[1..255].iter())
        .copied()
        .max()
        .unwrap_or(1)
        .max(1) as f32;
    let colors = [
        Color32::from_rgba_unmultiplied(255, 60, 60, 90),
        Color32::from_rgba_unmultiplied(60, 220, 60, 90),
        Color32::from_rgba_unmultiplied(70, 110, 255, 110),
    ];
    let bw = rect.width() / 256.0;
    for (c, color) in colors.iter().enumerate() {
        for (i, &n) in h.bins[c].iter().enumerate() {
            if n == 0 {
                continue;
            }
            let v = (n as f32 / max).sqrt().min(1.0) * (rect.height() - 4.0);
            let x = rect.min.x + i as f32 * bw;
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(x, rect.max.y - v),
                    egui::pos2(x + bw.max(1.0), rect.max.y),
                ),
                0.0,
                *color,
            );
        }
    }
    // Clipping warnings.
    let total: u32 = h.bins[3].iter().sum();
    let clip_hi =
        h.bins[..3].iter().map(|c| c[255]).max().unwrap_or(0) as f32 / total.max(1) as f32;
    let clip_lo = h.bins[3][0] as f32 / total.max(1) as f32;
    if clip_hi > 0.002 {
        painter.circle_filled(
            rect.right_top() + Vec2::new(-8.0, 8.0),
            4.0,
            Color32::from_rgb(255, 80, 80),
        );
    }
    if clip_lo > 0.002 {
        painter.circle_filled(
            rect.left_top() + Vec2::new(8.0, 8.0),
            4.0,
            Color32::from_rgb(90, 140, 255),
        );
    }
}

fn info(app: &IyrApp, ui: &mut egui::Ui) {
    egui::CollapsingHeader::new(RichText::new("Information").strong())
        .default_open(true)
        .show(ui, |ui| match &app.meta {
            None => {
                ui.weak("Reading…");
            }
            Some(m) => {
                egui::Grid::new("info")
                    .num_columns(2)
                    .spacing([10.0, 3.0])
                    .striped(true)
                    .show(ui, |ui| {
                        for (k, v) in m.rows() {
                            ui.label(RichText::new(k).color(Color32::GRAY));
                            ui.add(egui::Label::new(v).wrap());
                            ui.end_row();
                        }
                    });
            }
        });
}

fn edit_controls(app: &mut IyrApp, ui: &mut egui::Ui) {
    let is_raw = app.current_path().is_some_and(crate::pipeline::is_raw);
    let auto_ev = app.auto_ev;
    let photo = app.meta.as_ref().map(PhotoLens::from_meta);
    let suggestion = lens_suggestion(app);
    let lens_query = &mut app.lens_query;
    let e = &mut app.edit;

    if is_raw {
        let mut reset = false;
        section(
            ui,
            "Raw development",
            true,
            || reset = true,
            |ui| {
                let d = &mut e.develop;
                combo(
                    ui,
                    "wb",
                    "White balance",
                    &mut d.white_balance,
                    &WhiteBalance::ALL,
                    WhiteBalance::label,
                );
                combo(
                    ui,
                    "demosaic",
                    "Demosaic",
                    &mut d.demosaic,
                    &Demosaic::ALL,
                    Demosaic::label,
                );
                combo(
                    ui,
                    "hl",
                    "Highlights",
                    &mut d.highlights,
                    &Highlights::ALL,
                    Highlights::label,
                );
                const NR: [(f32, &str); 5] = [
                    (0.0, "Off"),
                    (100.0, "Low"),
                    (300.0, "Medium"),
                    (600.0, "High"),
                    (1000.0, "Very high"),
                ];
                let current = NR
                    .iter()
                    .find(|(v, _)| *v == d.denoise)
                    .map_or("Custom", |(_, n)| n);
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("nr")
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            for (v, n) in NR {
                                ui.selectable_value(&mut d.denoise, v, n);
                            }
                        });
                    ui.label("Noise reduction");
                });
                ui.weak("Demosaic applies to export; the preview uses fast half-size decoding.");
            },
        );
        if reset {
            e.develop = DevelopParams::default();
        }
    }

    let mut reset = false;
    section(
        ui,
        "Exposure & tone",
        true,
        || reset = true,
        |ui| {
            let t = &mut e.tone;
            ui.horizontal(|ui| {
                slider(ui, "Exposure", &mut t.exposure, -5.0..=5.0, 0.0);
                if let Some(ev) = auto_ev
                    && ui
                        .small_button("Auto")
                        .on_hover_text(format!("Set exposure to {ev:+.2} EV"))
                        .clicked()
                {
                    t.exposure = (ev * 100.0).round() / 100.0;
                }
            });
            slider(ui, "Contrast", &mut t.contrast, -1.0..=1.0, 0.0);
            slider(ui, "Highlights", &mut t.highlights, -1.0..=1.0, 0.0);
            slider(ui, "Shadows", &mut t.shadows, -1.0..=1.0, 0.0);
            slider(ui, "Blacks", &mut t.blacks, -1.0..=1.0, 0.0);
        },
    );
    if reset {
        let t = &mut e.tone;
        (t.exposure, t.contrast, t.highlights, t.shadows, t.blacks) = (0.0, 0.0, 0.0, 0.0, 0.0);
    }

    let mut reset = false;
    section(
        ui,
        "Color",
        true,
        || reset = true,
        |ui| {
            let t = &mut e.tone;
            slider(ui, "Temperature", &mut t.temperature, -1.0..=1.0, 0.0);
            slider(ui, "Tint", &mut t.tint, -1.0..=1.0, 0.0);
            slider(ui, "Saturation", &mut t.saturation, -1.0..=1.0, 0.0);
            slider(ui, "Vibrance", &mut t.vibrance, -1.0..=1.0, 0.0);
        },
    );
    if reset {
        let d = ToneParams::default();
        let t = &mut e.tone;
        (t.temperature, t.tint, t.saturation, t.vibrance) =
            (d.temperature, d.tint, d.saturation, d.vibrance);
    }

    let mut reset = false;
    section(
        ui,
        "Lens correction",
        true,
        || reset = true,
        |ui| {
            lens_controls(ui, &mut e.lens, lens_query, suggestion, photo.as_ref());
        },
    );
    if reset {
        e.lens = Default::default();
    }

    let mut reset = false;
    section(
        ui,
        "Perspective",
        false,
        || reset = true,
        |ui| perspective_controls(ui, &mut e.perspective),
    );
    if reset {
        e.perspective = Default::default();
    }

    let mut reset = false;
    section(
        ui,
        "Crop & rotate",
        false,
        || reset = true,
        |ui| {
            let g = &mut e.geometry;
            ui.horizontal(|ui| {
                if ui.button("⟲ 90°").clicked() {
                    g.rotate = (g.rotate + 3) % 4;
                }
                if ui.button("⟳ 90°").clicked() {
                    g.rotate = (g.rotate + 1) % 4;
                }
                ui.checkbox(&mut g.flip_horizontal, "Mirror");
            });
            for (i, name) in ["Left", "Top", "Right", "Bottom"].iter().enumerate() {
                let r = ui.add(
                    Slider::new(&mut g.crop[i], 0.0..=crate::params::MAX_CROP)
                        .text(*name)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                );
                if r.double_clicked() {
                    g.crop[i] = 0.0;
                }
            }
        },
    );
    if reset {
        e.geometry = Geometry::default();
    }

    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui.button("Reset all").clicked() {
            app.edit = EditParams::default();
        }
        if ui.button("Copy settings").clicked() {
            app.clipboard = Some(app.edit);
            app.status = "Settings copied".into();
        }
        if let Some(c) = app.clipboard
            && ui
                .button("Paste settings")
                .on_hover_text("Paste everything except crop")
                .clicked()
        {
            app.edit = EditParams {
                geometry: app.edit.geometry,
                ..c
            };
            // A pasted lens profile keeps its lens and which corrections are
            // on, but takes this photo's focal length, aperture and camera.
            if let (Some(p), Some(photo)) = (
                &mut app.edit.lens.profile,
                app.meta.as_ref().map(PhotoLens::from_meta),
            ) {
                *p = LensProfile {
                    distortion: p.distortion,
                    tca: p.tca,
                    vignetting: p.vignetting,
                    vignetting_amount: p.vignetting_amount,
                    ..photo.profile(p.lens)
                };
            }
        }
    });
}

/// The lens the current photo's EXIF names, if it is in the database.
fn lens_suggestion(app: &mut IyrApp) -> Option<LensId> {
    let m = app.meta.as_ref()?;
    match &app.lens_suggestion {
        Some((name, id)) if *name == m.lens => *id,
        _ => {
            let id = lens::db().match_exif(&m.lens, &m.make);
            app.lens_suggestion = Some((m.lens.clone(), id));
            id
        }
    }
}

fn lens_controls(
    ui: &mut egui::Ui,
    l: &mut LensParams,
    query: &mut String,
    suggestion: Option<LensId>,
    photo: Option<&PhotoLens>,
) {
    let db = lens::db();
    let choose = |id: LensId| match photo {
        Some(p) => p.profile(id),
        None => LensProfile::new(id, f32::NAN, f32::NAN, f32::NAN),
    };

    match &mut l.profile {
        Some(p) => {
            let lens = db.lens(p.lens);
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new(lens.label()).strong()).wrap())
                    .on_hover_text(format!("Mount: {}", lens.mount));
            });
            let (lo, hi) = lens.focal_range();
            if hi > lo {
                ui.add(
                    Slider::new(&mut p.focal, lo..=hi)
                        .text("Focal length")
                        .suffix(" mm")
                        .max_decimals(1),
                )
                .on_hover_text("The focal length the photo was taken at");
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::DragValue::new(&mut p.crop)
                        .range(crate::params::CROP_FACTOR_RANGE)
                        .speed(0.01)
                        .max_decimals(3)
                        .prefix("×"),
                )
                .on_hover_text(
                    "Crop factor of the camera: 1 for full frame, ~1.5 for APS-C, \
                     2 for Micro Four Thirds",
                );
                ui.label("Camera crop factor");
                if let Some(photo) = photo
                    && let Some(c) = photo.crop
                    && (c - p.crop).abs() > 1e-3
                    && ui
                        .small_button("From photo")
                        .on_hover_text(format!("{c:.3} for {}", photo.camera))
                        .clicked()
                {
                    p.crop = c;
                }
            });
            if lens.has_vignetting() {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::DragValue::new(&mut p.aperture)
                            .range(crate::params::APERTURE_RANGE)
                            .speed(0.05)
                            .max_decimals(1)
                            .prefix("f/"),
                    )
                    .on_hover_text("The aperture the photo was taken at, for vignetting");
                    ui.label("Aperture");
                    if let Some(photo) = photo
                        && let Some(a) = photo.aperture
                        && (a - p.aperture).abs() > 1e-3
                        && ui
                            .small_button("From photo")
                            .on_hover_text(format!("f/{a:.1}"))
                            .clicked()
                    {
                        p.aperture = a;
                    }
                });
            }
            ui.horizontal_wrapped(|ui| {
                let toggle = |ui: &mut egui::Ui, on: &mut bool, has: bool, name, what| {
                    ui.add_enabled(has, egui::Checkbox::new(on, name))
                        .on_hover_text(what)
                        .on_disabled_hover_text("Not calibrated for this lens");
                };
                toggle(
                    ui,
                    &mut p.distortion,
                    lens.has_distortion(),
                    "Distortion",
                    "Straighten lines curved by the lens",
                );
                toggle(
                    ui,
                    &mut p.tca,
                    lens.has_tca(),
                    "Fringing",
                    "Remove red/cyan and blue/yellow fringes along edges \
                     towards the corners (lateral chromatic aberration)",
                );
                toggle(
                    ui,
                    &mut p.vignetting,
                    lens.has_vignetting(),
                    "Vignetting",
                    "Brighten corners darkened by the lens",
                );
            });
            if p.vignetting && lens.has_vignetting() {
                let r = ui
                    .add(
                        Slider::new(
                            &mut p.vignetting_amount,
                            crate::params::VIGNETTING_AMOUNT_RANGE,
                        )
                        .text("Vignetting amount")
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                    )
                    .on_hover_text(
                        "How strongly to apply the profile's vignetting correction. \
                         Lower it if the corners come out too bright: some \
                         calibrations overcorrect for some cameras.\n\
                         Double-click to reset to 100%.",
                    );
                if r.double_clicked() {
                    p.vignetting_amount = 1.0;
                }
            }
            ui.horizontal(|ui| {
                if ui.button("Remove profile").clicked() {
                    l.profile = None;
                }
            });
        }
        None => {
            if let Some(id) = suggestion {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Photo's lens:");
                    if ui
                        .button(db.lens(id).label())
                        .on_hover_text("Apply this lens's profile")
                        .clicked()
                    {
                        l.profile = Some(choose(id));
                    }
                });
            }
        }
    }

    ui.add(
        egui::TextEdit::singleline(query)
            .hint_text(format!("Search {} lenses…", db.len()))
            .desired_width(f32::INFINITY),
    );
    if !query.trim().is_empty() {
        let hits = db.search(query, 60);
        if hits.is_empty() {
            ui.weak("No lens found. Try fewer words, e.g. \"sigma 35\".");
        }
        egui::ScrollArea::vertical()
            .id_salt("lens_hits")
            .max_height(160.0)
            .show(ui, |ui| {
                for id in hits {
                    let lens = db.lens(id);
                    let selected = l.profile.is_some_and(|p| p.lens == id);
                    if ui
                        .selectable_label(selected, lens.label())
                        .on_hover_text(format!("Mount: {}", lens.mount))
                        .clicked()
                    {
                        l.profile = Some(choose(id));
                        query.clear();
                    }
                }
            });
    }

    ui.add_space(4.0);
    ui.weak(if l.profile.is_some() {
        "Fine-tune"
    } else {
        "Manual"
    });
    let manual = |ui: &mut egui::Ui, v: &mut f32, range, name: &str, what: &str| {
        let r = ui
            .add(
                Slider::new(v, range)
                    .text(name)
                    .custom_formatter(|v, _| format!("{:+.0}", v * 100.0)),
            )
            .on_hover_text(format!("{what}\nDouble-click to reset."));
        if r.double_clicked() {
            *v = 0.0;
        }
    };
    manual(
        ui,
        &mut l.distortion,
        crate::params::DISTORTION_RANGE,
        "Distortion",
        "Straightens curved lines near the edges.\n\
         Right: fixes barrel distortion (lines bow outwards, wide angles).\n\
         Left: fixes pincushion (lines bow inwards, telephotos).\n\
         The image is zoomed slightly to fill the frame.",
    );
    manual(
        ui,
        &mut l.vignetting,
        crate::params::VIGNETTING_RANGE,
        "Vignetting",
        "Right brightens dark corners (up to one stop), left darkens them.",
    );
    manual(
        ui,
        &mut l.ca_red,
        crate::params::CA_RANGE,
        "Red fringe",
        "Moves the red channel outwards (right) or inwards (left) from the \
         centre. Zoom in on a high-contrast edge near a corner and move it \
         until red or cyan fringes disappear.",
    );
    manual(
        ui,
        &mut l.ca_blue,
        crate::params::CA_RANGE,
        "Blue fringe",
        "Moves the blue channel outwards (right) or inwards (left) from the \
         centre, to remove blue or yellow fringes.",
    );
    ui.weak("Lens profiles from lensfun (CC BY-SA 3.0)");
}

fn perspective_controls(ui: &mut egui::Ui, p: &mut Perspective) {
    let row = |ui: &mut egui::Ui, v: &mut f32, range, name: &str, unit: bool, what: &str| {
        let r = ui
            .add(
                Slider::new(v, range)
                    .text(name)
                    .custom_formatter(move |v, _| {
                        if unit {
                            format!("{v:+.1}°")
                        } else {
                            format!("{:+.0}", v * 100.0)
                        }
                    }),
            )
            .on_hover_text(format!("{what}\nDouble-click to reset."));
        if r.double_clicked() {
            *v = 0.0;
        }
    };
    row(
        ui,
        &mut p.vertical,
        crate::params::PERSPECTIVE_RANGE,
        "Vertical",
        false,
        "Right widens the top: makes walls that lean together (camera tilted \
         up) parallel. Left widens the bottom.",
    );
    row(
        ui,
        &mut p.horizontal,
        crate::params::PERSPECTIVE_RANGE,
        "Horizontal",
        false,
        "Right widens the right side, left the left side: for a wall shot \
         at an angle.",
    );
    row(
        ui,
        &mut p.straighten,
        crate::params::STRAIGHTEN_RANGE,
        "Straighten",
        true,
        "Rotates the photo, clockwise to the right, to level a horizon.",
    );
    ui.weak("The photo is zoomed to fill the frame.");
}

pub fn export_window(app: &mut IyrApp, ctx: &egui::Context) {
    if !app.export.open {
        return;
    }
    let mut open = true;
    let mut go = false;
    let export_dir = app.export_dir();
    egui::Window::new("Export")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            let running = app.export.running;
            ui.add_enabled_ui(!running, |ui| {
                let o = app.export_options();
                egui::Grid::new("export")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Format");
                        egui::ComboBox::from_id_salt("fmt")
                            .selected_text(o.format.label())
                            .show_ui(ui, |ui| {
                                for f in Format::ALL {
                                    ui.selectable_value(&mut o.format, f, f.label());
                                }
                            });
                        ui.end_row();

                        if o.format.has_quality() {
                            ui.label("Quality");
                            ui.add(Slider::new(&mut o.quality, 1..=100));
                            ui.end_row();
                        }
                        if o.format == Format::Avif {
                            ui.label("Speed");
                            ui.add(Slider::new(&mut o.avif_speed, 1..=10))
                                .on_hover_text("Lower is slower but smaller");
                            ui.end_row();
                        }
                        if o.format.supports_16bit() {
                            ui.label("Bit depth");
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut o.sixteen_bit, false, "8-bit");
                                ui.radio_value(&mut o.sixteen_bit, true, "16-bit");
                            });
                            ui.end_row();
                        }

                        ui.label("Size");
                        ui.horizontal(|ui| {
                            let mut limit = o.max_size.is_some();
                            ui.checkbox(&mut limit, "Limit long edge to");
                            let mut v = o.max_size.unwrap_or(2048);
                            ui.add_enabled(
                                limit,
                                egui::DragValue::new(&mut v).range(64..=20000).suffix(" px"),
                            );
                            o.max_size = limit.then_some(v);
                        });
                        ui.end_row();

                        ui.label("Metadata");
                        ui.add_enabled(
                            o.format.supports_exif(),
                            egui::Checkbox::new(&mut o.write_exif, "Copy camera EXIF"),
                        );
                        ui.end_row();
                    });
            });
            ui.separator();
            size_estimate(app, ui);
            ui.separator();
            ui.add_enabled_ui(!running, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Folder");
                    let shown = export_dir
                        .as_ref()
                        .map(|d| d.display().to_string())
                        .unwrap_or_default();
                    ui.add(egui::Label::new(RichText::new(shown).monospace()).truncate());
                });
                ui.horizontal(|ui| {
                    if ui.button("Choose…").clicked() {
                        let mut dlg = rfd::FileDialog::new();
                        if let Some(d) = export_dir
                            .as_ref()
                            .filter(|d| d.exists())
                            .or(app.folder.as_ref())
                        {
                            dlg = dlg.set_directory(d);
                        }
                        if let Some(d) = dlg.pick_folder() {
                            app.set_export_dir(d);
                        }
                    }
                    ui.checkbox(&mut app.export.overwrite, "Overwrite existing");
                });
                ui.horizontal(|ui| {
                    ui.radio_value(&mut app.export.whole_strip, false, "This image");
                    ui.radio_value(
                        &mut app.export.whole_strip,
                        true,
                        format!("All {} on film strip", app.files.len()),
                    );
                });
                if app.export.whole_strip {
                    ui.checkbox(
                        &mut app.export.lens_for_all,
                        "Use this image's lens correction for all",
                    )
                    .on_hover_text(
                        "Every image gets this image's lens correction (profile, \
                         fringing, vignetting and the manual sliders), at its own \
                         focal length and aperture. Images taken with another lens \
                         use that lens's profile, if it is in the database. \
                         Perspective, crop and tone stay as set for each image.",
                    );
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                if running {
                    ui.spinner();
                    let (d, t) = app.export.progress;
                    ui.add(egui::ProgressBar::new(d as f32 / t.max(1) as f32).desired_width(200.0));
                } else if ui.button(RichText::new("Export").strong()).clicked() {
                    go = true;
                }
            });
            if !app.export.message.is_empty() {
                ui.add(egui::Label::new(RichText::new(&app.export.message).weak()).wrap());
            }
        });
    if go {
        app.start_export(ctx);
    }
    app.export.open = open;
    if open {
        app.update_size_estimate(ctx);
    } else {
        app.cancel_size_estimate();
    }
}

/// Estimated output size, and a target size to fit the options to.
fn size_estimate(app: &mut IyrApp, ui: &mut egui::Ui) {
    use crate::estimate::human_bytes;
    let n = if app.export.whole_strip {
        app.files.len()
    } else {
        1
    };
    let s = &app.export.size;
    ui.horizontal(|ui| {
        ui.label("Estimated size");
        match &s.result {
            Some(r) => {
                let e = r.estimate;
                let text = if e.count > 1 {
                    format!(
                        "≈ {} each · ≈ {} for {} images",
                        human_bytes(e.per_image()),
                        human_bytes(e.total),
                        e.count
                    )
                } else {
                    format!("≈ {}", human_bytes(e.total))
                };
                let label = ui.label(RichText::new(text).strong());
                let mut how = format!(
                    "Rendered {} of {} images small and encoded them with these settings",
                    e.sampled, e.count
                );
                if e.calibrated {
                    how.push_str(", corrected against one image developed at full size.");
                } else {
                    how.push_str(". Not yet checked at full size, so a rough guess.");
                }
                label.on_hover_text(how);
            }
            None if s.error.is_none() => {
                ui.weak("…");
            }
            None => {}
        }
        if s.busy {
            ui.spinner();
            ui.weak(&s.progress);
        }
    });
    if let Some(r) = &s.result
        && r.unreadable > 0
    {
        ui.weak(format!(
            "{} images could not be read and are not counted.",
            r.unreadable
        ));
    }
    if let Some(e) = &s.error {
        ui.colored_label(Color32::from_rgb(255, 120, 100), e);
    }

    let running = app.export.running;
    let fitting = app.export.size.fitting;
    let mut fit = false;
    ui.add_enabled_ui(!running, |ui| {
        ui.horizontal(|ui| {
            ui.label("Target");
            let t = app.size_target();
            ui.add(
                egui::DragValue::new(&mut t.megabytes)
                    .range(0.05..=1_000_000.0)
                    .speed(0.5)
                    .max_decimals(2)
                    .suffix(" MB"),
            );
            if n > 1 {
                ui.radio_value(&mut t.per_image, false, "in total");
                ui.radio_value(&mut t.per_image, true, "per image");
            }
            fit = ui
                .add_enabled(!fitting, egui::Button::new("Fit"))
                .on_hover_text(
                    "Pick the highest quality that stays under the target; \
                     if that isn't enough, make the images smaller.\n\
                     The format is kept and the size limit is never raised.",
                )
                .clicked();
        });
    });
    if fit {
        app.fit_to_target();
    }
    if let Some(note) = &app.export.size.fit_note {
        ui.add(egui::Label::new(RichText::new(note).weak()).wrap());
    }
}
