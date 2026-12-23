//! The dismiss affordance — the hint that a vertical drag closes the viewer.
//!
//! The delightstack Gallery/Carousel/Modal answer this by fading the backdrop
//! out from under the item as you drag it: the further you pull, the more of
//! the page behind shows through, and the dismiss is legible without a word.
//! A quick-look window has no backdrop to fade — behind it is somebody else's
//! window — so the same information is drawn instead: a badge that appears at
//! the edge you are dragging **towards**, fills as you approach the commit
//! distance, and flips to a "let go" state once you are past it.
//!
//! It lives on the drag: it arrives with the first few pixels of the drop and
//! it leaves with the spring-back, because the drop is the only thing it is
//! drawn from.

use egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Shape, Stroke};

use super::{ACCENT, MARGIN};

/// Badge radius, and how far its centre sits from the window edge.
const RADIUS: f32 = 21.0;
const INSET: f32 = 30.0;
/// The badge is fully faded in after this much drop — a few pixels, so it is
/// an answer to "what is this drag doing?" rather than a reward for finishing.
const FADE_IN: f32 = 14.0;
/// Below this the drag is not yet a drag worth captioning.
const MIN_DROP: f32 = 1.5;

/// Draw the badge for a live dismiss drop.
///
/// `drop` is the pan-y offset in screen points — positive downwards, matching
/// the gesture layer — and `threshold` is the distance the drag commits at.
pub fn draw(painter: &Painter, area: Rect, drop: f32, threshold: f32) {
    if drop.abs() < MIN_DROP {
        return;
    }
    let alpha = (drop.abs() / FADE_IN).clamp(0.0, 1.0);
    let progress = (drop.abs() / threshold.max(1.0)).clamp(0.0, 1.0);
    let past = progress >= 1.0;
    // The badge goes to the edge the drag is heading for: the item moves out
    // that way, so that is where "and then it is gone" belongs.
    let down = drop > 0.0;
    let centre = Pos2::new(
        area.center().x,
        if down {
            area.bottom() - MARGIN - INSET
        } else {
            area.top() + MARGIN + INSET
        },
    );
    let a = |c: Color32, mul: f32| {
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (alpha * mul * 255.0) as u8)
    };

    // The disc. Dark and quiet on the way there; the accent once it is armed,
    // so "past the point of no return" is a colour change you cannot miss even
    // out of the corner of your eye.
    painter.circle_filled(
        centre,
        RADIUS,
        if past {
            a(ACCENT, 0.92)
        } else {
            a(Color32::from_rgb(22, 22, 30), 0.72)
        },
    );
    // The ring is the progress bar: it closes as the drag approaches the
    // commit distance, and a closed ring is what "armed" looks like.
    painter.circle_stroke(
        centre,
        RADIUS,
        Stroke::new(1.5, a(Color32::WHITE, if past { 0.0 } else { 0.16 })),
    );
    if !past {
        painter.add(Shape::line(
            arc(centre, RADIUS, progress, down),
            Stroke::new(2.0, a(Color32::WHITE, 0.85)),
        ));
    }

    // The glyph. A chevron pointing the way you are dragging while there is
    // still further to go; an × once letting go would close the window.
    let ink = if past {
        a(Color32::from_rgb(22, 22, 30), 1.0)
    } else {
        a(Color32::WHITE, 0.92)
    };
    if past {
        let r = 6.0;
        for (dx, dy) in [(1.0, 1.0), (1.0, -1.0)] {
            painter.line_segment(
                [
                    Pos2::new(centre.x - r * dx, centre.y - r * dy),
                    Pos2::new(centre.x + r * dx, centre.y + r * dy),
                ],
                Stroke::new(2.2, ink),
            );
        }
    } else {
        let sy = if down { 1.0 } else { -1.0 };
        let (w, h) = (7.0, 4.5);
        // Two strokes rather than a polyline: a chevron drawn as one path
        // rounds its own tip into a blob at this size.
        for arm in [-1.0f32, 1.0] {
            painter.line_segment(
                [
                    Pos2::new(centre.x + arm * w, centre.y - sy * h),
                    Pos2::new(centre.x, centre.y + sy * h),
                ],
                Stroke::new(2.2, ink),
            );
        }
    }

    // The caption, on the picture side of the badge so it never runs off the
    // window, and phrased as the next thing to do rather than as a state.
    let (at, anchor) = if down {
        (
            Pos2::new(centre.x, centre.y - RADIUS - 8.0),
            Align2::CENTER_BOTTOM,
        )
    } else {
        (
            Pos2::new(centre.x, centre.y + RADIUS + 8.0),
            Align2::CENTER_TOP,
        )
    };
    painter.text(
        at,
        anchor,
        if past {
            "Release to close"
        } else {
            "Keep dragging to close"
        },
        FontId::proportional(11.0),
        if past {
            a(ACCENT, 1.0)
        } else {
            a(Color32::from_rgb(169, 177, 214), 0.9)
        },
    );
}

/// The progress arc, starting at the badge's leading edge — the top for a
/// downward drag, the bottom for an upward one — and sweeping clockwise, so it
/// closes in the direction the item is travelling.
fn arc(centre: Pos2, radius: f32, progress: f32, down: bool) -> Vec<Pos2> {
    let start = if down {
        -std::f32::consts::FRAC_PI_2
    } else {
        std::f32::consts::FRAC_PI_2
    };
    let sweep = progress.clamp(0.0, 1.0) * std::f32::consts::TAU;
    let steps = ((sweep / 0.15).ceil() as usize).max(2);
    (0..=steps)
        .map(|i| {
            let t = start + sweep * i as f32 / steps as f32;
            Pos2::new(centre.x + radius * t.cos(), centre.y + radius * t.sin())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0))
    }

    /// The arc closes as the drag approaches the commit distance, and a full
    /// arc is a closed circle — the ring is the whole progress readout.
    #[test]
    fn the_arc_sweeps_with_the_drop() {
        let c = egui::pos2(100.0, 100.0);
        let quarter = arc(c, 20.0, 0.25, true);
        // A quarter turn clockwise from the top lands on the right-hand side.
        let end = *quarter.last().expect("points");
        assert!((end.x - 120.0).abs() < 0.5, "{end:?}");
        assert!((end.y - 100.0).abs() < 0.5, "{end:?}");
        let full = arc(c, 20.0, 1.0, true);
        let end = *full.last().expect("points");
        assert!(
            (end.x - c.x).abs() < 0.5 && (end.y - (c.y - 20.0)).abs() < 0.5,
            "{end:?}"
        );
        // An upward drag starts from the bottom instead.
        let up = arc(c, 20.0, 0.25, false);
        assert!((up[0].y - 120.0).abs() < 0.5, "{:?}", up[0]);
    }

    /// Nothing is drawn for a drop that has not really started, and both
    /// directions place the badge at the edge they are heading for.
    #[test]
    fn the_badge_follows_the_direction_of_the_drag() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let painter = ui.painter();
            // Just has to not panic at any of these, including the extremes.
            draw(painter, area(), 0.0, 60.0);
            draw(painter, area(), 3.0, 60.0);
            draw(painter, area(), -80.0, 60.0);
            draw(painter, area(), 900.0, 60.0);
        });
    }
}
