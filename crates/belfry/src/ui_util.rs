//! Small drawing helpers shared by the panels.

use belfry_engine::audio::Levels;
use eframe::egui::{self, Color32, Rect, Sense, Ui, Vec2};

pub fn u32_to_rgba(c: u32) -> [u8; 4] {
    c.to_be_bytes()
}

pub fn rgba_to_u32(c: [u8; 4]) -> u32 {
    u32::from_be_bytes(c)
}

/// Edit a 0xRRGGBBAA colour with egui's picker.
pub fn color_edit(ui: &mut Ui, c: &mut u32) -> egui::Response {
    let mut rgba = u32_to_rgba(*c);
    let r = ui.color_edit_button_srgba_unmultiplied(&mut rgba);
    if r.changed() {
        *c = rgba_to_u32(rgba);
    }
    r
}

pub fn gain_to_db(g: f32) -> f32 {
    if g <= 0.000_01 {
        f32::NEG_INFINITY
    } else {
        20.0 * g.log10()
    }
}

pub fn db_label(g: f32) -> String {
    let db = gain_to_db(g);
    if db.is_infinite() {
        "-inf dB".into()
    } else {
        format!("{db:+.1} dB")
    }
}

const METER_FLOOR: f32 = -60.0;

fn db_frac(db: f32) -> f32 {
    ((db - METER_FLOOR) / -METER_FLOOR).clamp(0.0, 1.0)
}

/// A stereo meter: two thin bars, green to -12 dB, yellow to -3 dB, red above.
pub fn meter(ui: &mut Ui, levels: &Levels, width: f32, dim: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 12.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, Color32::from_gray(48));
    let peak = levels.peak_db();
    let rms = levels.rms_db();
    let alpha = if dim { 110 } else { 255 };
    for ch in 0..2 {
        let row = Rect::from_min_size(rect.min + Vec2::new(0.0, ch as f32 * 6.0 + 1.0), Vec2::new(rect.width(), 4.0));
        let segs = [(-12.0f32, Color32::from_rgba_unmultiplied(60, 200, 90, alpha)), (-3.0, Color32::from_rgba_unmultiplied(230, 200, 60, alpha)), (0.0, Color32::from_rgba_unmultiplied(230, 70, 60, alpha))];
        let mut from = METER_FLOOR;
        let level = rms[ch].max(peak[ch] - 6.0);
        for (to, col) in segs {
            let a = db_frac(from);
            let b = db_frac(level.min(to));
            if b > a {
                let r = Rect::from_min_max(row.min + Vec2::new(row.width() * a, 0.0), row.min + Vec2::new(row.width() * b, row.height()));
                painter.rect_filled(r, 0.0, col);
            }
            from = to;
        }
        let p = db_frac(peak[ch]);
        if p > 0.0 {
            let x = row.min.x + row.width() * p;
            painter.line_segment([egui::pos2(x, row.min.y), egui::pos2(x, row.max.y)], egui::Stroke::new(1.5, Color32::WHITE));
        }
    }
    let p = peak[0].max(peak[1]);
    resp.on_hover_text(if p.is_finite() { format!("peak {p:.1} dBFS") } else { "silent".into() })
}

pub fn format_duration(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
}

/// Fit a box of aspect `w/h` inside `area`, centred.
pub fn fit_rect(area: Rect, w: f32, h: f32) -> Rect {
    let scale = (area.width() / w).min(area.height() / h);
    Rect::from_center_size(area.center(), Vec2::new(w * scale, h * scale))
}
