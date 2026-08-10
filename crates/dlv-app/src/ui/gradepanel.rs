//! The grade panel (§5 `g`, §6 M4): eight sliders over the picture.
//!
//! Painted by hand like the info panel, and for the same reason — the window
//! is small and the picture is the point. `↑`/`↓` walk the rows and `←`/`→`
//! move the focused one, which is what makes a grade adjustable without ever
//! taking the pointer off the image; dragging a track works too.
//!
//! It sits on the **left**, clear of the edit toolbar above it, so it and the
//! info bar can be up at once and neither has to move.
//!
//! Double-clicking a row puts that one slider back — anywhere on the row, name
//! and number included ([`row_at`]). It is the idiom every mixer and colour
//! panel already has, and it is the only way to undo one slider without
//! undoing the eight moves you made after it.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use crate::edit::grade::{Slider, SLIDERS};
use crate::edit::EditState;

use super::{card, ACCENT, CARD_PADDING, CARD_ROUNDING, FONT_SIZE, MARGIN, TEXT, TEXT_DIM};

const LABEL_W: f32 = 74.0;
const TRACK_W: f32 = 130.0;
const VALUE_W: f32 = 44.0;
const ROW_H: f32 = 22.0;
const HEADER_H: f32 = 22.0;
const TRACK_THICK: f32 = 3.0;
const KNOB_R: f32 = 5.0;

pub fn rect(area: Rect) -> Rect {
    let width = CARD_PADDING * 2.0 + LABEL_W + TRACK_W + VALUE_W + 16.0;
    let height = CARD_PADDING * 2.0 + HEADER_H + SLIDERS.len() as f32 * ROW_H;
    Rect::from_min_size(
        egui::pos2(area.left() + MARGIN, area.center().y - height / 2.0),
        Vec2::new(width, height),
    )
}

/// The track rectangle for row `i`.
fn track(panel: Rect, i: usize) -> Rect {
    let y = panel.top() + CARD_PADDING + HEADER_H + i as f32 * ROW_H + ROW_H / 2.0;
    Rect::from_min_size(
        egui::pos2(panel.left() + CARD_PADDING + LABEL_W, y - TRACK_THICK / 2.0),
        Vec2::new(TRACK_W, TRACK_THICK),
    )
}

/// Which row's track `pos` is on, if any — the grab area is the whole row
/// height, not the three-pixel line that is merely what it looks like.
pub fn hit(area: Rect, pos: egui::Pos2) -> Option<(usize, f32)> {
    let panel = rect(area);
    if !panel.contains(pos) {
        return None;
    }
    for i in 0..SLIDERS.len() {
        let t = track(panel, i);
        if t.expand2(Vec2::new(KNOB_R, ROW_H / 2.0)).contains(pos) {
            return Some((i, ((pos.x - t.left()) / t.width()).clamp(0.0, 1.0)));
        }
    }
    None
}

/// Which row `pos` is on, anywhere across the panel's width.
///
/// Wider than [`hit`] on purpose. `hit` answers "is this a grab on the track",
/// which is a question about a three-pixel line; this answers "which slider is
/// the pointer talking about", which for a double-click is the whole row —
/// the word `exposure`, the track, and the number on the right are three parts
/// of one control, and a reset that only worked on the middle third would be a
/// reset you had to aim.
pub fn row_at(area: Rect, pos: egui::Pos2) -> Option<usize> {
    let panel = rect(area);
    if !panel.contains(pos) {
        return None;
    }
    let first = panel.top() + CARD_PADDING + HEADER_H;
    if pos.y < first {
        return None;
    }
    let row = ((pos.y - first) / ROW_H) as usize;
    (row < SLIDERS.len()).then_some(row)
}

/// Does the panel cover `pos`? A drag that starts on it is not a drag on the
/// picture.
pub fn covers(area: Rect, pos: egui::Pos2) -> bool {
    rect(area).contains(pos)
}

fn format(slider: &Slider, v: f64) -> String {
    match slider.label {
        // Stops read as stops, with their sign — "+1.0" is a photographic
        // instruction and "1.0" is a number.
        "exposure" => format!("{v:+.1}"),
        "contrast" | "saturation" => format!("{v:.2}"),
        _ => format!("{v:+.2}"),
    }
}

pub fn draw(painter: &Painter, area: Rect, state: &EditState) {
    let panel = rect(area);
    card(painter, panel);
    painter.text(
        egui::pos2(panel.left() + CARD_PADDING, panel.top() + CARD_PADDING),
        Align2::LEFT_TOP,
        "grade",
        FontId::proportional(12.0),
        TEXT_DIM,
    );
    if !state.doc.grade.is_identity() {
        painter.text(
            egui::pos2(panel.right() - CARD_PADDING, panel.top() + CARD_PADDING),
            Align2::RIGHT_TOP,
            "edited",
            FontId::proportional(10.0),
            ACCENT,
        );
    }

    for (i, slider) in SLIDERS.iter().enumerate() {
        let t = track(panel, i);
        let focused = i == state.grade_row;
        let value = slider.value(&state.doc.grade);
        let f = slider.fraction(&state.doc.grade);

        if focused {
            painter.rect_filled(
                Rect::from_min_size(
                    egui::pos2(panel.left() + 4.0, t.center().y - ROW_H / 2.0),
                    Vec2::new(panel.width() - 8.0, ROW_H),
                ),
                CornerRadius::same(CARD_ROUNDING / 2),
                Color32::from_rgba_unmultiplied(126, 178, 255, 26),
            );
        }
        painter.text(
            egui::pos2(panel.left() + CARD_PADDING, t.center().y),
            Align2::LEFT_CENTER,
            slider.label,
            FontId::proportional(FONT_SIZE),
            if focused { TEXT } else { TEXT_DIM },
        );

        painter.rect_filled(t, CornerRadius::same(2), Color32::from_rgb(52, 52, 62));
        // The identity's position is marked, so "back to neutral" is a place
        // you can see rather than a number you have to read.
        let neutral = Slider::fraction(slider, &Default::default());
        painter.line_segment(
            [
                egui::pos2(t.left() + t.width() * neutral, t.top() - 3.0),
                egui::pos2(t.left() + t.width() * neutral, t.bottom() + 3.0),
            ],
            Stroke::new(1.0, Color32::from_rgb(84, 84, 96)),
        );
        // The travelled part of the track, from neutral to here.
        let (a, b) = (neutral.min(f), neutral.max(f));
        if (b - a) > 1e-3 {
            painter.rect_filled(
                Rect::from_min_max(
                    egui::pos2(t.left() + t.width() * a, t.top()),
                    egui::pos2(t.left() + t.width() * b, t.bottom()),
                ),
                CornerRadius::same(2),
                ACCENT,
            );
        }
        let knob = egui::pos2(t.left() + t.width() * f, t.center().y);
        painter.circle_filled(
            knob,
            KNOB_R,
            if focused {
                TEXT
            } else {
                Color32::from_gray(190)
            },
        );
        if focused {
            painter.circle_stroke(knob, KNOB_R + 2.0, Stroke::new(1.0, ACCENT));
        }

        painter.text(
            egui::pos2(panel.right() - CARD_PADDING, t.center().y),
            Align2::RIGHT_CENTER,
            format(slider, value),
            FontId::proportional(FONT_SIZE),
            if focused { TEXT } else { TEXT_DIM },
        );
    }

    // The hint lives on the panel's edge rather than in a help sheet: this is
    // the one overlay whose keys are not the ones the rest of the app uses.
    painter.rect_stroke(
        panel,
        CornerRadius::same(CARD_ROUNDING),
        Stroke::new(1.0, Color32::from_rgb(48, 48, 58)),
        StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0))
    }

    #[test]
    fn every_row_is_hit_over_its_own_track() {
        let panel = rect(area());
        for i in 0..SLIDERS.len() {
            let t = track(panel, i);
            let (row, f) = hit(area(), t.center()).expect("hit");
            assert_eq!(row, i);
            assert!((f - 0.5).abs() < 0.02, "{f}");
            // The ends of the track are 0 and 1.
            assert!(hit(area(), t.left_center()).expect("left").1 < 0.01);
            assert!(hit(area(), t.right_center()).expect("right").1 > 0.99);
        }
        assert!(hit(area(), egui::pos2(700.0, 300.0)).is_none());
    }

    #[test]
    fn the_panel_stays_inside_a_small_window() {
        let small = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
        let panel = rect(small);
        assert!(panel.top() >= 0.0 && panel.bottom() <= 600.0, "{panel:?}");
        assert!(panel.right() < small.width() / 2.0, "it covers the picture");
    }

    /// A double-click resets the row it lands on, and the row is the whole
    /// row: the word on the left, the track, and the number on the right.
    #[test]
    fn every_part_of_a_row_names_the_same_slider() {
        let panel = rect(area());
        for i in 0..SLIDERS.len() {
            let t = track(panel, i);
            for x in [
                panel.left() + CARD_PADDING + 2.0,  // the label
                t.center().x,                       // the track
                panel.right() - CARD_PADDING - 2.0, // the value
            ] {
                assert_eq!(
                    row_at(area(), egui::pos2(x, t.center().y)),
                    Some(i),
                    "row {i} at x={x}"
                );
            }
        }
        // The header is not a row, and neither is anything off the panel.
        assert_eq!(row_at(area(), panel.left_top() + Vec2::new(4.0, 4.0)), None);
        assert_eq!(row_at(area(), egui::pos2(700.0, 300.0)), None);
    }

    /// …and resetting one puts it back exactly, without touching the others.
    #[test]
    fn resetting_a_row_restores_its_identity_alone() {
        let mut g = dlv_doc::grade::GradeParams::default();
        SLIDERS[0].nudge(&mut g, 20.0);
        SLIDERS[1].nudge(&mut g, 20.0);
        assert!(
            SLIDERS[0].reset(&mut g),
            "a moved slider reports the change"
        );
        assert_eq!(SLIDERS[0].value(&g), SLIDERS[0].value(&Default::default()));
        assert_ne!(SLIDERS[1].value(&g), SLIDERS[1].value(&Default::default()));
        // An untouched slider is not a change, so it is not an undo step.
        assert!(!SLIDERS[0].reset(&mut g));
    }

    #[test]
    fn dragging_a_track_sets_the_value_it_points_at() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        let panel = rect(area());
        let t = track(panel, 0); // exposure, −3…3
        let (row, f) = hit(area(), t.right_center()).expect("hit");
        SLIDERS[row].set_fraction(&mut state.doc.grade, f);
        assert!((state.doc.grade.exposure - 3.0).abs() < 1e-6);
    }
}
