//! The transport strip (§6 M2) — the only chrome temporal media gets.
//!
//! One line across the bottom of the window: play state, timecode, a position
//! bar, and the shuttle rate when it is not 1×. It is drawn for Video and
//! Audio only (an animated still has no transport at all, §1) and it fades out
//! after 1.5 s of no pointer or transport activity, so a video you are
//! *watching* is a video, not a video with a widget under it.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Shape};

use crate::playback::TransportState;
use crate::ui::{ACCENT, FONT_SIZE, MARGIN, TEXT, TEXT_DIM};

/// Strip height, and the space the bar leaves for the labels either side.
const HEIGHT: f32 = 30.0;
const BAR_HEIGHT: f32 = 3.0;
const GAP: f32 = 10.0;

/// The strip's own rect, so hit-testing and drawing agree.
pub fn rect(area: Rect) -> Rect {
    Rect::from_min_max(
        egui::pos2(area.left() + MARGIN, area.bottom() - MARGIN - HEIGHT),
        egui::pos2(area.right() - MARGIN, area.bottom() - MARGIN),
    )
}

/// `h:mm:ss.d` — the tenth matters when you are frame-stepping, and the hour
/// only shows up when there is one.
pub fn timecode(us: i64) -> String {
    let us = us.max(0);
    let total_ds = us / 100_000;
    let (d, s) = (total_ds % 10, total_ds / 10);
    let (secs, mins, hours) = (s % 60, (s / 60) % 60, s / 3600);
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}.{d}")
    } else {
        format!("{mins}:{secs:02}.{d}")
    }
}

/// A shuttle rate, as the transport says it: `2×`, `128×`, `−4×`.
pub fn rate_label(rate: f64) -> String {
    let sign = if rate < 0.0 { "−" } else { "" };
    let mag = rate.abs();
    if (mag - mag.round()).abs() < 0.01 {
        format!("{sign}{}×", mag.round() as i64)
    } else {
        format!("{sign}{mag:.1}×")
    }
}

/// The play/pause indicator, drawn rather than typed.
fn draw_state_glyph(painter: &Painter, centre: egui::Pos2, playing: bool, color: Color32) {
    const R: f32 = 5.0;
    if playing {
        painter.add(Shape::convex_polygon(
            vec![
                egui::pos2(centre.x - R * 0.7, centre.y - R),
                egui::pos2(centre.x + R * 0.8, centre.y),
                egui::pos2(centre.x - R * 0.7, centre.y + R),
            ],
            color,
            egui::Stroke::NONE,
        ));
    } else {
        for dx in [-R * 0.65, R * 0.15] {
            painter.rect_filled(
                Rect::from_min_size(
                    egui::pos2(centre.x + dx, centre.y - R),
                    egui::vec2(R * 0.5, R * 2.0),
                ),
                0,
                color,
            );
        }
    }
}

/// Draw the strip and report where the seek bar landed, so the pointer layer
/// can claim exactly the bar — and nothing else — as a scrubber.
///
/// The look is the delightstack Video's control bar: a scrim gradient under
/// white-on-dark controls, and the position bar is its Range — two rounded
/// track segments with a notch either side of a pill handle that grows under
/// the pointer and grows a halo while scrubbing.
pub fn draw(
    painter: &Painter,
    area: Rect,
    state: &TransportState,
    alpha: f32,
    pointer: Option<egui::Pos2>,
    scrubbing: bool,
) -> Option<Rect> {
    if alpha <= 0.01 {
        return None;
    }
    let strip = rect(area);
    let a = |c: Color32, mul: f32| {
        Color32::from_rgba_unmultiplied(
            c.r(),
            c.g(),
            c.b(),
            (alpha.clamp(0.0, 1.0) * mul * 255.0) as u8,
        )
    };
    // The Video's scrim: a gradient rising from the bottom edge, so a bright
    // frame cannot swallow the controls and there is no box floating on the
    // picture.
    let scrim_top = area.bottom() - HEIGHT - MARGIN - 44.0;
    let mut scrim = egui::Mesh::default();
    let top_color = a(Color32::BLACK, 0.0);
    let bottom_color = a(Color32::BLACK, 0.7);
    let r = Rect::from_min_max(
        egui::pos2(area.left(), scrim_top),
        egui::pos2(area.right(), area.bottom()),
    );
    scrim.colored_vertex(r.left_top(), top_color);
    scrim.colored_vertex(r.right_top(), top_color);
    scrim.colored_vertex(r.right_bottom(), bottom_color);
    scrim.colored_vertex(r.left_bottom(), bottom_color);
    scrim.add_triangle(0, 1, 2);
    scrim.add_triangle(0, 2, 3);
    painter.add(Shape::mesh(scrim));

    let font = FontId::proportional(FONT_SIZE);
    let mid = strip.center().y;
    // The play glyph is a button-sized target: a soft backdrop appears under
    // the pointer, exactly like the Video's `.btn:hover`.
    let glyph_centre = egui::pos2(strip.left() + 8.0, mid);
    let glyph_rect = Rect::from_center_size(glyph_centre, egui::vec2(26.0, 26.0));
    if pointer.is_some_and(|p| glyph_rect.contains(p)) {
        painter.rect_filled(
            glyph_rect,
            CornerRadius::same(6),
            a(Color32::from_rgb(255, 255, 255), 0.14),
        );
    }
    // Painted, not typed: egui's default font has no ▶ or ❙❙ and draws tofu.
    draw_state_glyph(painter, glyph_centre, state.playing, a(TEXT, 1.0));

    let elapsed = timecode(state.position_us);
    let total = timecode(state.duration_us);
    let left_x = strip.left() + 22.0;
    painter.text(
        egui::pos2(left_x, mid),
        Align2::LEFT_CENTER,
        &elapsed,
        font.clone(),
        a(TEXT, 1.0),
    );
    let elapsed_w = crate::ui::text_width(painter, &elapsed, FONT_SIZE);

    // Right-hand labels: total duration, plus the shuttle rate and the mute
    // state when they are not the boring answer.
    let mut right = strip.right();
    if state.muted || state.volume < 0.999 {
        let label = if state.muted {
            "muted".to_string()
        } else {
            format!("vol {}%", (state.volume * 100.0).round() as i32)
        };
        let w = crate::ui::text_width(painter, &label, FONT_SIZE);
        painter.text(
            egui::pos2(right, mid),
            Align2::RIGHT_CENTER,
            &label,
            font.clone(),
            a(if state.muted { ACCENT } else { TEXT_DIM }, 1.0),
        );
        right -= w + GAP;
    }
    if (state.rate - 1.0).abs() > 0.01 && state.playing {
        let label = rate_label(state.rate);
        let w = crate::ui::text_width(painter, &label, FONT_SIZE);
        painter.text(
            egui::pos2(right, mid),
            Align2::RIGHT_CENTER,
            &label,
            font.clone(),
            a(ACCENT, 1.0),
        );
        right -= w + GAP;
    }
    painter.text(
        egui::pos2(right, mid),
        Align2::RIGHT_CENTER,
        &total,
        font,
        a(TEXT_DIM, 1.0),
    );
    right -= crate::ui::text_width(painter, &total, FONT_SIZE) + GAP;

    // The position bar fills whatever is left between the two label groups.
    let bar = Rect::from_min_max(
        egui::pos2(left_x + elapsed_w + GAP, mid - BAR_HEIGHT / 2.0),
        egui::pos2(right, mid + BAR_HEIGHT / 2.0),
    );
    if bar.width() < 20.0 {
        return None;
    }

    // ── The Range, painted (delightstack `Range.svelte`) ───────────────────
    let hovered = scrubbing || pointer.is_some_and(|p| bar.expand2(egui::vec2(4.0, 10.0)).contains(p));
    let f = progress(state);
    let fx = bar.left() + bar.width() * f;
    // Track heights: the played (active) segment runs thicker than the rest,
    // and both grow 2 px under the pointer.
    let grow = if hovered { 2.0 } else { 0.0 };
    let active_h = 5.0 + grow;
    let inactive_h = 3.0 + grow;
    // The notch: a gap either side of the handle, so it sits *in* the track
    // rather than on it.
    let notch = 6.0;
    let fill = Color32::from_rgb(240, 244, 255);
    if fx - notch > bar.left() {
        painter.rect_filled(
            Rect::from_min_max(
                egui::pos2(bar.left(), mid - active_h / 2.0),
                egui::pos2(fx - notch, mid + active_h / 2.0),
            ),
            CornerRadius::same((active_h / 2.0) as u8),
            a(fill, 1.0),
        );
    }
    if fx + notch < bar.right() {
        painter.rect_filled(
            Rect::from_min_max(
                egui::pos2(fx + notch, mid - inactive_h / 2.0),
                egui::pos2(bar.right(), mid + inactive_h / 2.0),
            ),
            CornerRadius::same((inactive_h / 2.0) as u8),
            a(Color32::from_rgb(255, 255, 255), 0.26),
        );
    }
    // The handle: a pill that widens under the pointer and squashes slightly
    // while held, with a halo saying how engaged it is.
    let (hw, hh, halo, halo_a) = if scrubbing {
        (7.5, 16.0, 15.0, 0.18)
    } else if hovered {
        (7.5, 18.0, 13.0, 0.12)
    } else {
        (5.0, 14.0, 0.0, 0.0)
    };
    if halo > 0.0 {
        painter.circle_filled(egui::pos2(fx, mid), halo, a(Color32::WHITE, halo_a));
    }
    painter.rect_filled(
        Rect::from_center_size(egui::pos2(fx, mid), egui::vec2(hw, hh)),
        CornerRadius::same((hw / 2.0) as u8),
        a(fill, 1.0),
    );

    // The hover timecode, floating above the bar like the Video's seek
    // tooltip — where the click would land, not where the playhead is.
    if hovered && state.duration_us > 0 {
        if let Some(p) = pointer {
            let hover_f = ((p.x - bar.left()) / bar.width().max(1.0)).clamp(0.0, 1.0);
            let label = timecode((hover_f as f64 * state.duration_us as f64) as i64);
            let w = crate::ui::text_width(painter, &label, FONT_SIZE);
            let cx = p.x.clamp(area.left() + w / 2.0 + 8.0, area.right() - w / 2.0 - 8.0);
            let tip = Rect::from_center_size(
                egui::pos2(cx, bar.top() - 18.0),
                egui::vec2(w + 12.0, 20.0),
            );
            painter.rect_filled(tip, CornerRadius::same(4), a(Color32::from_rgb(0, 0, 0), 0.85));
            painter.text(
                tip.center(),
                Align2::CENTER_CENTER,
                &label,
                FontId::proportional(FONT_SIZE),
                a(TEXT, 1.0),
            );
        }
    }
    Some(bar)
}

/// How far through the file the playhead is, 0..=1.
pub fn progress(state: &TransportState) -> f32 {
    if state.duration_us <= 0 {
        return 0.0;
    }
    (state.position_us as f64 / state.duration_us as f64).clamp(0.0, 1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timecode_reads_the_way_a_transport_says_it() {
        assert_eq!(timecode(0), "0:00.0");
        assert_eq!(timecode(1_500_000), "0:01.5");
        assert_eq!(timecode(61_200_000), "1:01.2");
        assert_eq!(timecode(3_600_000_000), "1:00:00.0");
        // Negative positions can exist for a moment during a reverse shuttle.
        assert_eq!(timecode(-5), "0:00.0");
    }

    #[test]
    fn rates_are_labelled_with_a_sign_and_a_multiplication_glyph() {
        assert_eq!(rate_label(2.0), "2×");
        assert_eq!(rate_label(128.0), "128×");
        assert_eq!(rate_label(-4.0), "−4×");
        assert_eq!(rate_label(0.5), "0.5×");
    }

    #[test]
    fn progress_is_clamped_and_safe_on_an_unknown_duration() {
        let mut s = TransportState {
            position_us: 500,
            duration_us: 1000,
            playing: true,
            rate: 1.0,
            muted: false,
            volume: 1.0,
        };
        assert!((progress(&s) - 0.5).abs() < 1e-6);
        s.duration_us = 0;
        assert_eq!(progress(&s), 0.0);
        s.duration_us = 100;
        assert_eq!(progress(&s), 1.0);
    }
}
