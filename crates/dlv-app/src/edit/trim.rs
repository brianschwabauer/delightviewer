//! Trim and cut editing (§4.5, §5, §6 M5) — the session half.
//!
//! The document half is `dlv_doc::edit` (`trim`, `cuts`) and the arithmetic is
//! `dlv_doc::trim`; this is the three keys.
//!
//! **The interaction, as designed.**
//!
//! - `i` sets the in point at the playhead (`set-out` does the other end, from
//!   the edit bar's button). Either alone is enough — the other end stays
//!   where it was, at the file's own edge — and an `i` past the current out
//!   (or an out before the current in) simply swaps them rather than refusing,
//!   because `dlv_doc::trim` normalizes the pair anyway and a viewer arguing
//!   about which mark came first is a viewer nobody uses.
//! - A cut is the same grammar applied to the *removed* range: `;` drops the
//!   start mark at the playhead — and re-pressed elsewhere, **moves** it,
//!   which is the whole advantage over the old two-press `X` — and `'`
//!   commits everything between the mark and the playhead. `Esc` (or `;` on
//!   the marked frame) abandons the mark.
//!
//! Marks rather than a drag because the playhead is already the precision
//! instrument here: `j`/`l` shuttle to it, `,`/`.` step to the exact frame,
//! and a cut placed by dragging a mouse over a 300 px strip could never be
//! frame-accurate. It also means the whole feature works from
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
        return format!("Cut from {} · ' to end it, Esc to cancel", timecode(mark));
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

/// What a cut key does, given the mark that may already be down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutPress {
    /// Hold (or move) the start mark to this instant and wait for the end.
    Mark(i64),
    /// The end: remove this range.
    Commit((i64, i64)),
    /// The mark is dropped without cutting anything.
    Cancel,
    /// `'` with no mark down — nothing to end.
    NoMark,
}

/// Two instants closer than this are the same instant: a frame at 240 fps.
const MIN_CUT_US: i64 = 4_000;

/// `;` — drop the start mark, move it, or (on the marked frame) take it back.
pub fn start_cut(pending: Option<i64>, at: i64) -> CutPress {
    match pending {
        Some(mark) if (at - mark).abs() < MIN_CUT_US => CutPress::Cancel,
        _ => CutPress::Mark(at),
    }
}

/// `'` — commit the range between the mark and the playhead. On the marked
/// frame there is nothing between them, which reads as changing your mind.
pub fn end_cut(pending: Option<i64>, at: i64) -> CutPress {
    match pending {
        None => CutPress::NoMark,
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
    fn a_mark_and_an_end_make_a_cut() {
        assert_eq!(start_cut(None, 1_000_000), CutPress::Mark(1_000_000));
        assert_eq!(
            end_cut(Some(1_000_000), 2_000_000),
            CutPress::Commit((1_000_000, 2_000_000))
        );
        // Backwards is the same cut.
        assert_eq!(
            end_cut(Some(2_000_000), 1_000_000),
            CutPress::Commit((1_000_000, 2_000_000))
        );
    }

    /// `;` again somewhere else *moves* the mark — the thing the old two-press
    /// key could not do — and on the marked frame it takes the mark back.
    #[test]
    fn the_start_mark_moves_and_toggles() {
        assert_eq!(start_cut(Some(1_000_000), 2_000_000), CutPress::Mark(2_000_000));
        assert_eq!(start_cut(Some(1_000_000), 1_000_000), CutPress::Cancel);
        assert_eq!(start_cut(Some(1_000_000), 1_001_000), CutPress::Cancel);
    }

    #[test]
    fn ending_on_the_marked_frame_cancels_and_ending_nothing_says_so() {
        assert_eq!(end_cut(Some(1_000_000), 1_000_000), CutPress::Cancel);
        assert_eq!(end_cut(Some(1_000_000), 1_001_000), CutPress::Cancel);
        assert_eq!(end_cut(None, 1_000_000), CutPress::NoMark);
        assert!(matches!(
            end_cut(Some(1_000_000), 1_010_000),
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
