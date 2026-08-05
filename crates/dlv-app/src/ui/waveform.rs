//! The audio view (§4.6): `dv_media::generate_waveform` peaks as one filled
//! path across the content area, with the playhead over it.
//!
//! An audio file has no picture, so the waveform *is* the picture — it gets
//! the whole content rect the way an image would, letterboxed by nothing.
//! Clicking or dragging anywhere on it seeks (§6 M2), which is the one gesture
//! this view has: arrow keys stay sibling navigation, `jkl` stay transport.

use egui::{Color32, Painter, Pos2, Rect, Shape};

use dv_media::Waveform;

use crate::ui::{ACCENT, TEXT_DIM};

/// How tall the waveform draws, as a fraction of the content rect.
const AMPLITUDE: f32 = 0.34;
/// Column budget: one polygon point per pixel is plenty, and it keeps the
/// tessellator's work proportional to the window rather than to the file.
const MAX_COLUMNS: usize = 1200;
/// How far a quiet file may be lifted so its shape is legible. A viewer is not
/// a meter: a -18 dBFS recording must not draw as a hairline just because a
/// louder file exists somewhere. Capped, so near-silence stays near-silent.
const MAX_NORMALIZE: f32 = 8.0;

/// The rect the waveform is drawn in — also what a seek click is measured
/// against. It leaves the bottom of the window to the transport strip.
pub fn rect(area: Rect) -> Rect {
    let strip = crate::ui::transport::rect(area);
    Rect::from_min_max(
        egui::pos2(area.left() + 24.0, area.top() + 24.0),
        egui::pos2(area.right() - 24.0, strip.top() - 16.0),
    )
}

/// Draw the peaks. `progress` is the playhead, 0..=1.
pub fn draw(painter: &Painter, area: Rect, waveform: &Waveform, progress: f32) {
    let rect = rect(area);
    if rect.width() < 10.0 || rect.height() < 10.0 {
        return;
    }
    let mid = rect.center().y;
    let amp = rect.height() * AMPLITUDE;

    // The zero line is always drawn: it is what an empty or silent file looks
    // like, and it is the thing the playhead crosses.
    painter.line_segment(
        [
            egui::pos2(rect.left(), mid),
            egui::pos2(rect.right(), mid),
        ],
        egui::Stroke::new(1.0, Color32::from_rgb(46, 46, 56)),
    );

    let peaks = &waveform.peaks;
    let gain = normalize_gain(peaks);
    if !peaks.is_empty() {
        let columns = peaks.len().clamp(2, MAX_COLUMNS);
        let mut top: Vec<Pos2> = Vec::with_capacity(columns);
        let mut bottom: Vec<Pos2> = Vec::with_capacity(columns);
        for c in 0..columns {
            // Each column summarises the bucket range it covers, so zooming
            // the window never invents detail or drops a transient.
            let lo = c * peaks.len() / columns;
            let hi = ((c + 1) * peaks.len() / columns).max(lo + 1).min(peaks.len());
            let mut min = 0i32;
            let mut max = 0i32;
            for &(a, b) in &peaks[lo..hi] {
                min = min.min(a as i32);
                max = max.max(b as i32);
            }
            let x = rect.left() + rect.width() * (c as f32 / (columns - 1) as f32);
            let scale = amp * gain / 127.0;
            top.push(egui::pos2(x, mid - (max as f32 * scale).clamp(-amp, amp)));
            bottom.push(egui::pos2(x, mid - (min as f32 * scale).clamp(-amp, amp)));
        }
        // One closed path: the positive envelope out, the negative envelope
        // back. `convex_polygon` is a misnomer in egui — it fills any simple
        // polygon — and it is one shape rather than a thousand rectangles.
        let mut points = top;
        points.extend(bottom.into_iter().rev());
        painter.add(Shape::convex_polygon(
            points,
            Color32::from_rgb(62, 74, 96),
            egui::Stroke::NONE,
        ));
    }

    // The played part of the waveform is tinted, and the playhead is a hairline
    // with a cap, so the position reads at a glance without any text.
    let x = rect.left() + rect.width() * progress.clamp(0.0, 1.0);
    painter.rect_filled(
        Rect::from_min_max(rect.left_top(), egui::pos2(x, rect.bottom())),
        0,
        Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), 26),
    );
    painter.line_segment(
        [
            egui::pos2(x, rect.top()),
            egui::pos2(x, rect.bottom()),
        ],
        egui::Stroke::new(1.5, ACCENT),
    );
    painter.circle_filled(egui::pos2(x, rect.top()), 3.0, ACCENT);
}

/// Display gain for a set of peaks: enough to fill the ribbon, never more than
/// [`MAX_NORMALIZE`], and never applied to something that is essentially
/// silent (which would draw dither as a waveform).
fn normalize_gain(peaks: &[(i8, i8)]) -> f32 {
    let loudest = peaks
        .iter()
        .map(|&(lo, hi)| (lo as i32).abs().max((hi as i32).abs()))
        .max()
        .unwrap_or(0) as f32;
    if loudest < 4.0 {
        return 1.0;
    }
    (127.0 / loudest).clamp(1.0, MAX_NORMALIZE)
}

/// Nothing decoded yet — say so where the waveform will be, rather than
/// leaving the window empty while the decode pass runs.
pub fn draw_pending(painter: &Painter, area: Rect) {
    let rect = rect(area);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "reading waveform…",
        egui::FontId::proportional(crate::ui::FONT_SIZE),
        TEXT_DIM,
    );
}

/// Where in the file a click at `x` points, 0..=1. `None` when the pointer is
/// nowhere near the waveform.
pub fn seek_fraction(area: Rect, pos: Pos2) -> Option<f32> {
    let rect = rect(area);
    // Generous vertically (the waveform is a thin ribbon in a tall rect) but
    // measured against the real rect, so its left edge is 0.0 exactly.
    if !rect.expand(12.0).contains(pos) || rect.width() <= 0.0 {
        return None;
    }
    Some(((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0))
    }

    #[test]
    fn the_waveform_leaves_room_for_the_transport_strip() {
        let r = rect(area());
        assert!(r.bottom() < crate::ui::transport::rect(area()).top());
        assert!(r.width() > 700.0);
    }

    #[test]
    fn a_quiet_file_is_lifted_but_silence_is_not() {
        // A full-scale file is drawn as it is.
        assert_eq!(normalize_gain(&[(-127, 127), (-10, 10)]), 1.0);
        // A −12 dBFS file is lifted to exactly fill the ribbon.
        assert!((normalize_gain(&[(-32, 32)]) - 127.0 / 32.0).abs() < 1e-4);
        // The −18 dBFS mp3 fixture wants 8.5× and gets the 8× ceiling.
        assert_eq!(normalize_gain(&[(-15, 15)]), MAX_NORMALIZE);
        // …and dither is left alone.
        assert_eq!(normalize_gain(&[(-1, 1)]), 1.0);
        assert_eq!(normalize_gain(&[]), 1.0);
    }

    #[test]
    fn a_click_maps_to_a_fraction_of_the_file() {
        let r = rect(area());
        assert_eq!(
            seek_fraction(area(), egui::pos2(r.left(), r.center().y)),
            Some(0.0)
        );
        let mid = seek_fraction(area(), r.center()).expect("inside");
        assert!((mid - 0.5).abs() < 0.05, "{mid}");
        // Well outside is not a seek — it is a click on something else.
        assert_eq!(seek_fraction(area(), egui::pos2(400.0, 595.0)), None);
    }
}
