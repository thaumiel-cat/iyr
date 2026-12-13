//! Left-hand filmstrip of the current folder.

use egui::{Color32, Sense, Stroke, Vec2};

use super::IyrApp;

const THUMB: f32 = 150.0;

pub fn filmstrip(app: &mut IyrApp, ui: &mut egui::Ui) {
    egui::Panel::left("filmstrip")
        .resizable(true)
        .default_size(THUMB + 36.0)
        .size_range(120.0..=420.0)
        .show(ui, |ui| {
            ui.add_space(4.0);
            match &app.folder {
                Some(f) => {
                    let name = f
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    ui.strong(name).on_hover_text(f.display().to_string());
                    ui.weak(format!("{} images", app.files.len()));
                }
                None => {
                    ui.weak("No folder open");
                }
            }
            ui.separator();

            let width = ui.available_width() - 8.0;
            let mut clicked = None;
            // Scroll to the selection only once each time it changes, so the
            // list can still be scrolled freely by hand.
            let scroll_to = app
                .current
                .filter(|_| app.current != app.filmstrip_scrolled_to);
            app.filmstrip_scrolled_to = app.current;
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (i, path) in app.files.iter().enumerate() {
                        let selected = app.current == Some(i);
                        let thumb = app.thumbs.get(path);
                        let img_h = match thumb {
                            Some(Some(t)) => {
                                let s = t.size_vec2();
                                (width * s.y / s.x).min(width)
                            }
                            _ => width * 0.66,
                        };
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(width, img_h + 22.0), Sense::click());
                        let painter = ui.painter_at(rect);
                        if selected {
                            painter.rect_filled(rect, 4.0, Color32::from_rgb(45, 70, 110));
                        } else if resp.hovered() {
                            painter.rect_filled(rect, 4.0, Color32::from_gray(45));
                        }
                        let img_rect = egui::Rect::from_min_size(
                            rect.min + Vec2::new(4.0, 4.0),
                            Vec2::new(width - 8.0, img_h - 8.0),
                        );
                        match thumb {
                            Some(Some(t)) => {
                                let s = t.size_vec2();
                                let scale = (img_rect.width() / s.x).min(img_rect.height() / s.y);
                                let r = egui::Rect::from_center_size(img_rect.center(), s * scale);
                                painter.image(
                                    t.id(),
                                    r,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    Color32::WHITE,
                                );
                            }
                            Some(None) => {
                                painter.rect_stroke(
                                    img_rect,
                                    2.0,
                                    Stroke::new(1.0, Color32::DARK_GRAY),
                                    egui::StrokeKind::Inside,
                                );
                                painter.text(
                                    img_rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "no preview",
                                    egui::FontId::proportional(11.0),
                                    Color32::GRAY,
                                );
                            }
                            None => {
                                painter.rect_filled(img_rect, 2.0, Color32::from_gray(35));
                            }
                        }
                        let name = crate::metadata::file_name(path);
                        let has_edits = crate::params::sidecar_path(path).exists();
                        let label = if has_edits {
                            format!("✏ {name}")
                        } else {
                            name
                        };
                        painter.text(
                            egui::pos2(rect.center().x, rect.max.y - 11.0),
                            egui::Align2::CENTER_CENTER,
                            label,
                            egui::FontId::proportional(12.0),
                            if selected {
                                Color32::WHITE
                            } else {
                                Color32::LIGHT_GRAY
                            },
                        );
                        if resp.clicked() {
                            clicked = Some(i);
                        }
                        if scroll_to == Some(i) && !ui.clip_rect().contains_rect(resp.rect) {
                            resp.scroll_to_me(None);
                        }
                        ui.add_space(2.0);
                    }
                });
            if let Some(i) = clicked {
                let ctx = ui.ctx().clone();
                app.select(&ctx, i);
            }
        });
}
