//! Trim and cut editing (§4.5, §5, §6 M5) — the session half, and the
//! timeline strip that shows it.
//!
//! The document half is `dlv_doc::edit` (`trim`, `cuts`) and the arithmetic is
//! `dlv_doc::trim`; this is the three keys and the picture of them.
//!
//! **The interaction, as designed.** §5 says "`X` cut selected middle range"
//! and leaves the selection to M5.
//!
//! - `i` sets the in point at the playhead, `o` the out point. Either alone is
//!   enough — the other end stays where it was, at the file's own edge — and
//!   an `i` past the current out (or an `o` before the current in) simply
//!   swaps them rather than refusing, because `dlv_doc::trim` normalizes the
//!   pair anyway and a viewer arguing about which mark came first is a viewer
//!   nobody uses.
//! - `X` is a **two-press range**: the first press drops a mark at the
//!   playhead and says so; the second, at a different playhead, removes
//!   everything between them. `Esc` (or a third `X` on the same frame)
//!   abandons the mark.
//!
//! Two presses rather than a drag because the playhead is already the
//! precision instrument here: `j`/`l` shuttle to it, `,`/`.` step to the exact
//! frame, and a cut placed by dragging a mouse over a 300 px strip could never
//! be frame-accurate. It also means the whole feature works from
//! `DLV_DEBUG_CMDS`, which is how it is verified (§8).
//!
//! **The strip.** A thin bar directly above the transport strip: the clip as a
//! track, the trimmed-off ends dimmed, cut ranges struck through in red, the
//! playhead as a bright line, and the pending cut mark as a dashed one. It is
//! only on screen in edit mode — view mode's transport strip is unchanged, so
//! nothing about watching a video regressed.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke};

use dlv_doc::edit::EditDoc;

use crate::ui::{ACCENT, DANGER, MARGIN, TEXT_DIM};

/// The strip's own height, and how far above the transport strip it sits.
const HEIGHT: f32 = 14.0;
const GAP: f32 = 8.0;
/// Room for the "0:01.2 - 0:02.5 · 2 cuts" caption above the track.
const CAPTION_H: f32 = 15.0;

/// A drag on the track has to move at least this far to count as a scrub
/// rather than a click, which keeps a click on a cut from nudging the
/// playhead by a pixel's worth of time.
pub const TRACK_COLOR: Color32 = Color32::from_rgb(58, 58, 68);
const KEPT_COLOR: Color32 = Color32::from_rgb(126, 178, 255);
const CUT_COLOR: Color32 = Color32::from_rgb(120, 44, 44);

/// The track's rect: directly above the transport strip, same margins, so the
/// two read as one instrument.
pub fn rect(area: Rect) -> Rect {
    let transport = crate::ui::transport::rect(area);
    Rect::from_min_max(
        egui::pos2(transport.left(), transport.top() - GAP - HEIGHT),
        egui::pos2(transport.right(), transport.top() - GAP),
    )
}

/// Where a click on the track lands, as a fraction of the duration. `None`
/// when the pointer is not on it. The caption row is included so a slightly
/// high click still scrubs.
pub fn seek_fraction(area: Rect, pos: egui::Pos2) -> Option<f32> {
    let track = rect(area);
    let hit = Rect::from_min_max(
        egui::pos2(track.left(), track.top() - CAPTION_H),
        egui::pos2(track.right(), track.bottom() + 4.0),
    );
    hit.contains(pos)
        .then(|| ((pos.x - track.left()) / track.width().max(1.0)).clamp(0.0, 1.0))
}

/// What the strip needs to draw itself.
pub struct Strip<'a> {
    pub doc: &'a EditDoc,
    pub duration_us: i64,
    pub position_us: i64,
    /// The first `X` press, waiting for its second.
    pub pending_cut: Option<i64>,
}

pub fn draw(painter: &Painter, area: Rect, strip: &Strip) {
    let track = rect(area);
    let duration = strip.duration_us.max(1);
    let at = |us: i64| {
        track.left() + track.width() * (us.clamp(0, duration) as f32 / duration as f32)
    };
    let band = |a: i64, b: i64| {
        Rect::from_min_max(
            egui::pos2(at(a), track.top()),
            egui::pos2(at(b).max(at(a) + 1.0), track.bottom()),
        )
    };

    // The whole clip, as the thing being cut down.
    painter.rect_filled(track, CornerRadius::same(3), TRACK_COLOR);

    // What survives — the one computation the exported file also runs, so the
    // strip cannot show a cut the file does not have.
    let kept = dlv_doc::trim::kept_segments(duration, strip.doc.trim, &strip.doc.cuts);
    for (a, b) in &kept {
        painter.rect_filled(band(*a, *b), CornerRadius::same(3), KEPT_COLOR.gamma_multiply(0.55));
    }

    // Cuts on top, so an explicit removal reads as a removal rather than as
    // an absence. Only the part inside the trim is drawn: a cut outside it
    // does not bite, and drawing it would say it did.
    let (in_us, out_us) = strip.doc.trim.map_or((0, duration), |(a, b)| (a.min(b), a.max(b)));
    for (a, b) in &strip.doc.cuts {
        let (a, b) = (a.min(b).max(&in_us), b.max(a).min(&out_us));
        if b > a {
            painter.rect_filled(band(*a, *b), CornerRadius::same(2), CUT_COLOR);
        }
    }

    // The trim marks: a bracket at each end, drawn only when they have been
    // moved off the file's own edges.
    if let Some((a, b)) = strip.doc.trim {
        let (a, b) = (a.min(b), a.max(b));
        for (x, dir) in [(at(a), 1.0f32), (at(b), -1.0)] {
            let stroke = Stroke::new(2.0, ACCENT);
            painter.line_segment(
                [egui::pos2(x, track.top()), egui::pos2(x, track.bottom())],
                stroke,
            );
            for y in [track.top() + 1.0, track.bottom() - 1.0] {
                painter.line_segment([egui::pos2(x, y), egui::pos2(x + dir * 5.0, y)], stroke);
            }
        }
    }

    // The pending `X` mark, dashed so it does not read as a committed edge.
    if let Some(mark) = strip.pending_cut {
        let x = at(mark);
        let mut y = track.top();
        while y < track.bottom() {
            let end = (y + 3.0).min(track.bottom());
            painter.line_segment(
                [egui::pos2(x, y), egui::pos2(x, end)],
                Stroke::new(2.0, DANGER),
            );
            y += 6.0;
        }
    }

    // The playhead last: it is what is on screen, and nothing may hide it.
    let x = at(strip.position_us);
    painter.line_segment(
        [
            egui::pos2(x, track.top() - 3.0),
            egui::pos2(x, track.bottom() + 3.0),
        ],
        Stroke::new(1.5, Color32::WHITE),
    );

    painter.text(
        egui::pos2(track.left(), track.top() - 3.0),
        Align2::LEFT_BOTTOM,
        caption(strip.doc, duration, strip.pending_cut),
        FontId::proportional(10.0),
        TEXT_DIM,
    );
    let _ = MARGIN;
}

/// The line above the track: what the save is going to write.
pub fn caption(doc: &EditDoc, duration_us: i64, pending_cut: Option<i64>) -> String {
    use crate::ui::transport::timecode;
    if let Some(mark) = pending_cut {
        return format!("Cut from {} · X again to end, Esc to cancel", timecode(mark));
    }
    let kept = dlv_doc::trim::kept_duration(duration_us, doc.trim, &doc.cuts);
    let mut s = match doc.trim {
        // A plain hyphen, not an arrow: egui's default font has no `→` and
        // drew tofu for it, which is the trap M2's `▶` fell into. `·` is the
        // only non-ASCII character on the strip, and it is the one the toast
        // already proves renders.
        Some((a, b)) => format!("{} - {}", timecode(a.min(b)), timecode(a.max(b))),
        None => "whole clip".to_string(),
    };
    match doc.cuts.len() {
        0 => {}
        1 => s.push_str(" · 1 cut"),
        n => s.push_str(&format!(" · {n} cuts")),
    }
    format!("{s} · {} out", timecode(kept))
}

// ── The three keys ─────────────────────────────────────────────────────────

/// `i` / `o`. Returns the trim after the mark, given the one before it.
///
/// A mark that would produce an empty or inverted range is *swapped* rather
/// than refused: `dlv_doc::trim` normalizes the pair anyway, so refusing would
/// only be a way of being unhelpful about it.
pub fn set_mark(trim: Option<(i64, i64)>, duration_us: i64, at: i64, is_in: bool) -> (i64, i64) {
    let (a, b) = trim.map_or((0, duration_us.max(0)), |(a, b)| (a.min(b), a.max(b)));
    let at = at.clamp(0, duration_us.max(0));
    if is_in {
        (at, b)
    } else {
        (a, at)
    }
}

/// What an `X` press does, given the mark that may already be down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutPress {
    /// The first press: hold this instant and wait for the second.
    Mark(i64),
    /// The second press: remove this range.
    Commit((i64, i64)),
    /// Second press on the same instant — nothing to remove, so the mark is
    /// simply dropped.
    Cancel,
}

/// The `X` state machine. `MIN_CUT_US` is a frame at 240 fps: below it the
/// two presses are the same instant and the user meant to cancel.
const MIN_CUT_US: i64 = 4_000;

pub fn press_cut(pending: Option<i64>, at: i64) -> CutPress {
    match pending {
        None => CutPress::Mark(at),
        Some(mark) if (at - mark).abs() < MIN_CUT_US => CutPress::Cancel,
        Some(mark) => CutPress::Commit((mark.min(at), mark.max(at))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: i64 = 3_000_000;

    #[test]
    fn the_first_mark_leaves_the_other_end_alone() {
        assert_eq!(set_mark(None, D, 500_000, true), (500_000, D));
        assert_eq!(set_mark(None, D, 2_500_000, false), (0, 2_500_000));
    }

    #[test]
    fn a_second_mark_narrows_the_existing_range() {
        let t = set_mark(None, D, 500_000, true);
        assert_eq!(set_mark(Some(t), D, 2_500_000, false), (500_000, 2_500_000));
    }

    /// An out point dragged before the in point swaps rather than refusing —
    /// and the kept range is still the sane one.
    #[test]
    fn crossed_marks_still_produce_a_range() {
        let t = set_mark(Some((1_000_000, 2_000_000)), D, 500_000, false);
        assert_eq!(t, (1_000_000, 500_000));
        assert_eq!(
            dlv_doc::trim::kept_segments(D, Some(t), &[]),
            vec![(500_000, 1_000_000)]
        );
    }

    #[test]
    fn marks_clamp_to_the_clip() {
        assert_eq!(set_mark(None, D, -50, true), (0, D));
        assert_eq!(set_mark(None, D, D + 50, false), (0, D));
    }

    #[test]
    fn two_presses_make_a_cut() {
        assert_eq!(press_cut(None, 1_000_000), CutPress::Mark(1_000_000));
        assert_eq!(
            press_cut(Some(1_000_000), 2_000_000),
            CutPress::Commit((1_000_000, 2_000_000))
        );
        // Backwards is the same cut.
        assert_eq!(
            press_cut(Some(2_000_000), 1_000_000),
            CutPress::Commit((1_000_000, 2_000_000))
        );
    }

    #[test]
    fn a_second_press_on_the_same_frame_cancels() {
        assert_eq!(press_cut(Some(1_000_000), 1_000_000), CutPress::Cancel);
        assert_eq!(press_cut(Some(1_000_000), 1_001_000), CutPress::Cancel);
        assert!(matches!(
            press_cut(Some(1_000_000), 1_010_000),
            CutPress::Commit(_)
        ));
    }

    /// Every character the strip can print has to exist in egui's default
    /// font — a missing glyph is a tofu box, not a compile error.
    #[test]
    fn the_caption_uses_no_glyph_the_font_lacks() {
        let doc = EditDoc {
            trim: Some((500_000, 2_500_000)),
            cuts: vec![(1_000_000, 1_500_000)],
            ..Default::default()
        };
        for text in [
            caption(&doc, D, None),
            caption(&doc, D, Some(1_200_000)),
        ] {
            for ch in text.chars() {
                assert!(
                    ch.is_ascii() || ch == '·',
                    "{ch:?} in {text:?} is not a glyph the default font is known to have"
                );
            }
        }
    }

    #[test]
    fn the_caption_says_what_will_come_out() {
        let mut doc = EditDoc::default();
        assert_eq!(caption(&doc, D, None), "whole clip · 0:03.0 out");
        doc.trim = Some((500_000, 2_500_000));
        assert_eq!(caption(&doc, D, None), "0:00.5 - 0:02.5 · 0:02.0 out");
        doc.cuts.push((1_000_000, 1_500_000));
        assert_eq!(
            caption(&doc, D, None),
            "0:00.5 - 0:02.5 · 1 cut · 0:01.5 out"
        );
        doc.cuts.push((1_800_000, 1_900_000));
        assert!(caption(&doc, D, None).contains("2 cuts"));
        // A pending mark takes the caption over — it is the only thing the
        // next keystroke is about.
        assert!(caption(&doc, D, Some(1_200_000)).starts_with("Cut from 0:01.2"));
    }

    /// The strip sits above the transport strip and never overlaps it.
    #[test]
    fn the_strip_is_above_the_transport() {
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0));
        let track = rect(area);
        let transport = crate::ui::transport::rect(area);
        assert!(track.bottom() < transport.top());
        assert_eq!(track.left(), transport.left());
        assert_eq!(track.right(), transport.right());
    }

    #[test]
    fn clicking_the_track_scrubs_and_clicking_elsewhere_does_not() {
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0));
        let track = rect(area);
        assert_eq!(seek_fraction(area, track.center()), Some(0.5));
        assert_eq!(seek_fraction(area, egui::pos2(track.left(), track.center().y)), Some(0.0));
        assert_eq!(seek_fraction(area, egui::pos2(track.right(), track.center().y)), Some(1.0));
        assert_eq!(seek_fraction(area, egui::pos2(400.0, 100.0)), None);
    }
}
