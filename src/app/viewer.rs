//! Central image view with zoom and pan.

use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Vec2, pos2};

use super::IyrApp;

pub fn central(app: &mut IyrApp, ui: &mut egui::Ui) {
    let frame = egui::Frame::new().fill(Color32::from_gray(24));
    egui::CentralPanel::default().frame(frame).show(ui, |ui| {
        let rect = ui.max_rect();
        let response = ui.allocate_rect(rect, Sense::click_and_drag());
        let painter = ui.painter_at(rect);

        let Some(tex) = app.texture.clone() else {
            let msg = if app.files.is_empty() {
                "Open a folder or drop an image here\n\nCtrl+O  open file    Arrows  browse    Del  remove from strip    F  fit    1  zoom 1:1\n\\ (hold)  show original    Ctrl+E  export"
            } else if let Some(e) = &app.error {
                e.as_str()
            } else {
                "Loading…"
            };
            painter.text(rect.center(), Align2::CENTER_CENTER, msg, FontId::proportional(16.0), Color32::GRAY);
            return;
        };

        let size = tex.size_vec2();
        let fit = (rect.width() / size.x).min(rect.height() / size.y).min(1.0) * 0.98;
        let mut zoom = app.view.zoom.unwrap_or(fit);

        // Scroll to zoom about the cursor.
        if let Some(hover) = response.hover_pos() {
            let scroll = ui.input(|i| i.smooth_scroll_delta.y + (i.zoom_delta() - 1.0) * 200.0);
            if scroll != 0.0 {
                let new_zoom = (zoom * (scroll * 0.002).exp()).clamp(0.02, 16.0);
                let origin = rect.center() - size * zoom / 2.0 + app.view.pan;
                let img_pt = (hover - origin) / zoom;
                let new_origin = hover - img_pt * new_zoom;
                app.view.pan = new_origin - (rect.center() - size * new_zoom / 2.0);
                zoom = new_zoom;
                app.view.zoom = Some(zoom);
            }
        }
        if response.dragged() {
            app.view.pan += response.drag_delta();
            if app.view.zoom.is_none() {
                app.view.zoom = Some(zoom);
            }
        }
        if response.double_clicked() {
            app.view = if app.view.zoom.is_some() {
                super::ViewState { zoom: None, pan: Vec2::ZERO }
            } else {
                // Zoom to 1:1 around the clicked point.
                let origin = rect.center() - size * zoom / 2.0;
                let p = response.interact_pointer_pos().unwrap_or(rect.center());
                let img_pt = (p - origin) / zoom;
                let new_origin = p - img_pt;
                super::ViewState { zoom: Some(1.0), pan: new_origin - (rect.center() - size / 2.0) }
            };
            zoom = app.view.zoom.unwrap_or(fit);
        }
        if app.view.zoom.is_none() {
            app.view.pan = Vec2::ZERO;
        }

        let origin = rect.center() - size * zoom / 2.0 + app.view.pan;
        let img_rect = Rect::from_min_size(origin, size * zoom);
        painter.image(tex.id(), img_rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);

        // Overlays.
        let mut tags = Vec::new();
        if app.loading || app.showing_embedded {
            tags.push(if app.showing_embedded { "embedded preview — developing…" } else { "updating…" });
        }
        if app.show_original {
            tags.push("ORIGINAL");
        }
        let zoom_text = match app.view.zoom {
            None => "fit".to_string(),
            Some(z) => format!("{:.0}%", z * 100.0),
        };
        let label = if tags.is_empty() { zoom_text } else { format!("{}   {}", tags.join("   "), zoom_text) };
        let pos = rect.right_bottom() + Vec2::new(-10.0, -10.0);
        let galley = painter.layout_no_wrap(label, FontId::proportional(13.0), Color32::from_gray(220));
        let bg = Rect::from_min_size(pos - galley.size() - Vec2::splat(6.0), galley.size() + Vec2::splat(12.0));
        painter.rect_filled(bg.translate(Vec2::splat(-6.0) + Vec2::splat(6.0)), 4.0, Color32::from_black_alpha(160));
        painter.galley(bg.min + Vec2::splat(6.0), galley, Color32::WHITE);

        if let Some(e) = &app.error {
            painter.text(
                rect.center_top() + Vec2::new(0.0, 20.0),
                Align2::CENTER_TOP,
                e,
                FontId::proportional(15.0),
                Color32::from_rgb(255, 120, 100),
            );
        }
    });
}
