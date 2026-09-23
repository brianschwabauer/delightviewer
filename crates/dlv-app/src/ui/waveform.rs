//! The audio view (§4.6): `dv_media::generate_waveform` peaks as one filled
//! path across the content area, with the playhead over it.
//!
//! A bare audio file has no picture, so the waveform *is* the picture — it
//! gets the whole content rect the way an image would, letterboxed by nothing.
//! A *tagged* one does have a picture, and then the waveform steps down into a
//! band along the bottom and hands the rest to the sleeve. Which of the two it
//! is comes from the probe, not from whether the art has finished decoding, so
//! the layout is settled the moment the file opens and nothing moves under the
//! pointer when the picture lands.
//!
//! Clicking or dragging on the *waveform* seeks (§6 M2), which is the one
//! gesture this view has: arrow keys stay sibling navigation, `jkl` stay
//! transport. The sleeve is not a scrubber — a click on it does nothing, which
//! is why [`rects`] exists rather than two functions that could drift apart.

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

/// How much of the audio view the waveform keeps when it is sharing with a
/// sleeve. A third reads as "the picture, with its sound underneath"; the
/// clamps stop a tall window turning the band into a second picture and a
/// short one squeezing it into a line.
const BAND_FRACTION: f32 = 0.30;
const BAND_MIN: f32 = 96.0;
const BAND_MAX: f32 = 220.0;
/// Air between the sleeve and the waveform band.
const ART_GAP: f32 = 16.0;
/// Below this, the space left over is not a picture, it is a strip. The sleeve
/// is dropped entirely and the waveform takes the whole rect back — better one
/// thing at a full size than two at neither.
const ART_MIN_HEIGHT: f32 = 120.0;
/// The sleeve's corner rounding, in points.
pub const ART_CORNER: u8 = 12;

/// The audio view's two slots: `(sleeve, waveform)`.
///
/// **The single source of truth for this view's geometry.** Drawing and seek
/// hit-testing both come through here, so there is no arrangement in which a
/// click lands on a waveform that is drawn somewhere else.
///
/// `has_art` is the probe's answer — "this file has a picture in it" — not
/// "the picture is ready". The sleeve's slot is `None` when the file has no
/// art, and also when what would be left for it is too short to be worth
/// calling a picture.
pub fn rects(area: Rect, has_art: bool) -> (Option<Rect>, Rect) {
    let strip = crate::ui::transport::rect(area);
    let full = Rect::from_min_max(
        egui::pos2(area.left() + 24.0, area.top() + 24.0),
        egui::pos2(area.right() - 24.0, strip.top() - 16.0),
    );
    if !has_art {
        return (None, full);
    }
    let band = (full.height() * BAND_FRACTION).clamp(BAND_MIN, BAND_MAX);
    let art_height = full.height() - band - ART_GAP;
    if art_height < ART_MIN_HEIGHT {
        return (None, full);
    }
    (
        Some(Rect::from_min_max(
            full.left_top(),
            egui::pos2(full.right(), full.top() + art_height),
        )),
        Rect::from_min_max(
            egui::pos2(full.left(), full.bottom() - band),
            full.right_bottom(),
        ),
    )
}

/// The rect the waveform is drawn in — also what a seek click is measured
/// against. It leaves the bottom of the window to the transport strip, and the
/// top of it to the sleeve when there is one.
pub fn rect(area: Rect, has_art: bool) -> Rect {
    rects(area, has_art).1
}

/// Where a sleeve of `size` pixels sits inside its slot: aspect-fit, centred,
/// and never blown up past one point per pixel. A 300 px cover in a 600 pt
/// slot draws at 300 pt with air around it, which is what it looks like in
/// every music player — an upscaled 300 px JPEG is a smear, and the slot is
/// not a frame that has to be filled.
pub fn art_fit(slot: Rect, size: (u32, u32)) -> Rect {
    let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
    let scale = (slot.width() / w).min(slot.height() / h).clamp(0.0, 1.0);
    Rect::from_center_size(slot.center(), egui::vec2(w * scale, h * scale))
}

/// Draw the peaks. `progress` is the playhead, 0..=1.
pub fn draw(painter: &Painter, area: Rect, has_art: bool, waveform: &Waveform, progress: f32) {
    let rect = rect(area, has_art);
    if rect.width() < 10.0 || rect.height() < 10.0 {
        return;
    }
    let mid = rect.center().y;
    let amp = rect.height() * AMPLITUDE;

    // The zero line is always drawn: it is what an empty or silent file looks
    // like, and it is the thing the playhead crosses.
    painter.line_segment(
        [egui::pos2(rect.left(), mid), egui::pos2(rect.right(), mid)],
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
            let hi = ((c + 1) * peaks.len() / columns)
                .max(lo + 1)
                .min(peaks.len());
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
        [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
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
pub fn draw_pending(painter: &Painter, area: Rect, has_art: bool) {
    let rect = rect(area, has_art);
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
pub fn seek_fraction(area: Rect, has_art: bool, pos: Pos2) -> Option<f32> {
    let rect = rect(area, has_art);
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
        let r = rect(area(), false);
        assert!(r.bottom() < crate::ui::transport::rect(area()).top());
        assert!(r.width() > 700.0);
    }

    #[test]
    fn a_sleeve_pushes_the_waveform_into_a_band_at_the_bottom() {
        let (art, wave) = rects(area(), true);
        let full = rect(area(), false);
        let art = art.expect("800×600 has room for a sleeve");
        // The band is the fraction, and it still ends where the full rect did.
        assert!((wave.height() - full.height() * BAND_FRACTION).abs() < 0.01);
        assert_eq!(wave.bottom(), full.bottom());
        // The sleeve takes the rest, with the gap between them and nothing
        // spilling outside what the waveform used to own.
        assert_eq!(art.top(), full.top());
        assert!((wave.top() - art.bottom() - ART_GAP).abs() < 0.01);
        assert_eq!(art.width(), full.width());
        // Both slots span the same column, so nothing is off-centre.
        assert_eq!(art.left(), wave.left());
        assert_eq!(art.right(), wave.right());
    }

    #[test]
    fn a_window_too_short_for_a_picture_gives_the_waveform_everything_back() {
        // 300 px tall: the band clamps to its 96 pt minimum, which leaves the
        // sleeve under 120 pt and so leaves it nothing.
        let short = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 300.0));
        let (art, wave) = rects(short, true);
        assert!(art.is_none());
        assert_eq!(wave, rect(short, false));
        // …and a file with no art never gets a slot however tall the window is.
        assert!(rects(area(), false).0.is_none());
    }

    #[test]
    fn a_sleeve_is_fitted_and_centred_but_never_enlarged() {
        let slot = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        // Square art is bounded by the short side and centred across the long.
        let r = art_fit(slot, (1000, 1000));
        assert_eq!(r.size(), egui::vec2(300.0, 300.0));
        assert_eq!(r.center(), slot.center());
        // A wide cover is bounded by the width instead.
        assert_eq!(art_fit(slot, (2000, 1000)).size(), egui::vec2(400.0, 200.0));
        // A small cover is left at its own size rather than blown up.
        assert_eq!(art_fit(slot, (120, 90)).size(), egui::vec2(120.0, 90.0));
        // A degenerate size is a degenerate rect, not a divide by zero.
        assert!(art_fit(slot, (0, 0)).size().x.is_finite());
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
        let r = rect(area(), false);
        assert_eq!(
            seek_fraction(area(), false, egui::pos2(r.left(), r.center().y)),
            Some(0.0)
        );
        let mid = seek_fraction(area(), false, r.center()).expect("inside");
        assert!((mid - 0.5).abs() < 0.05, "{mid}");
        // Well outside is not a seek — it is a click on something else.
        assert_eq!(seek_fraction(area(), false, egui::pos2(400.0, 595.0)), None);
    }

    /// The sleeve is a picture, not a scrubber: a click on it must not seek,
    /// and the band underneath must still measure from its own left edge.
    #[test]
    fn a_click_on_the_sleeve_is_not_a_seek() {
        let (art, wave) = rects(area(), true);
        let art = art.expect("room for a sleeve");
        assert_eq!(seek_fraction(area(), true, art.center()), None);
        assert_eq!(
            seek_fraction(area(), true, egui::pos2(wave.left(), wave.center().y)),
            Some(0.0)
        );
        let mid = seek_fraction(area(), true, wave.center()).expect("inside");
        assert!((mid - 0.5).abs() < 0.05, "{mid}");
    }
}
