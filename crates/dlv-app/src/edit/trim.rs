//! Trim and cut editing (§4.5, §5, §6 M5) — the session half.
//!
//! The document half is `dlv_doc::edit` (`trim`, `cuts`) and the arithmetic is
//! `dlv_doc::trim`; this is the three keys.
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
//! **Where it is drawn.** M5 gave this its own strip above the transport's,
//! which left a clip being edited with two timelines at two widths and two
//! playheads. There is one now: `ui::transport` draws the trim *into* the
//! position bar, whose handle is the good one. What is left here is the
//! arithmetic and the three keys — plus [`caption`], which is what the toasts
//! say when a mark moves.

use dlv_doc::edit::EditDoc;

/// What the save is going to write, in one line.
///
/// It used to be printed above the old trim strip at all times, which meant a
/// clip wore a running commentary on itself whether or not anything had been
/// marked. The bar shows the trim now; this is what the toast says when a mark
/// actually moves.
pub fn caption(doc: &EditDoc, duration_us: i64, pending_cut: Option<i64>) -> String {
    use crate::ui::transport::timecode;
    if let Some(mark) = pending_cut {
        return format!("Cut from {} · X again to end, Esc to cancel", timecode(mark));
    }
    let kept = dlv_doc::trim::kept_duration(duration_us, doc.trim, &doc.cuts);
    let mut s = match doc.trim {
        // A plain hyphen, not an arrow: egui's default font has no `→` and
        // drew tofu for it, which is the trap M2's `▶` fell into. `·` is the
        // only non-ASCII character here, and it is the one the toast already
        // proves renders.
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

}
