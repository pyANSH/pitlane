//! Long engine text in narrow places: cut with an ellipsis instead of running out of its box.

use eframe::egui::{self, Color32, FontId};

/// A one-row galley that ends in an ellipsis when it wouldn't fit in `max_w` (for text painted at a spot).
pub fn clipped(p: &egui::Painter, text: &str, font: FontId, color: Color32, max_w: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = egui::text::TextWrapping { max_width: max_w.max(8.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    p.layout_job(job)
}

/// Paints `text` anchored at `pos` (as `Painter::text` would), cut with an ellipsis when wider than `max_w`.
/// Returns the rect it covers.
pub fn put(p: &egui::Painter, pos: egui::Pos2, align: egui::Align2, text: &str, font: FontId, color: Color32, max_w: f32) -> egui::Rect {
    let g = clipped(p, text, font, color, max_w);
    let rect = align.anchor_size(pos, g.size());
    p.galley(rect.min, g, color);
    rect
}
