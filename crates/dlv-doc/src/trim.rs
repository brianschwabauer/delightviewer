//! Trim and cuts (§4.5, §6 M5): the interval arithmetic that turns
//! `EditDoc { trim, cuts }` plus a duration into the list of ranges that
//! survive — and the keyframe chooser a stream-copy save snaps them to.
//!
//! Everything here is pure. The export pipeline, the timeline strip and the
//! `C` stream-copy path all read *one* answer to "what is kept", so a strip
//! that shows a gap and a file that has one are the same computation.
//!
//! **The model.** `trim` is an in/out pair that narrows the whole clip;
//! `cuts` are ranges *removed from the middle*. A cut is stored as the user
//! marked it, in source microseconds, without reference to the trim — so
//! moving the in point does not silently relocate a cut. Kept segments are
//! `trim ∖ ⋃cuts`, normalized: sorted, non-overlapping, non-empty, in source
//! order.

use dv_media::KeyframeIndex;

/// A half-open range of source microseconds, `[0] < [1]`.
pub type Range = (i64, i64);

/// Normalize one range: min-first, clamped to `[0, duration]`. `None` when
/// nothing is left of it.
fn norm(r: Range, duration: i64) -> Option<Range> {
    let a = r.0.min(r.1).clamp(0, duration);
    let b = r.0.max(r.1).clamp(0, duration);
    (b > a).then_some((a, b))
}

/// Sort and merge a set of ranges into disjoint ones. Touching ranges
/// (`b == a`) merge too — two abutting cuts are one gap, and describing them
/// as two would put a zero-length segment between them.
pub fn merge(mut ranges: Vec<Range>) -> Vec<Range> {
    ranges.sort_unstable();
    let mut out: Vec<Range> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The ranges of the source that survive `trim` and `cuts`, in source order.
///
/// The whole clip when nothing is set; empty when everything has been cut
/// away, which the callers treat as "there is nothing to save".
pub fn kept_segments(duration_us: i64, trim: Option<Range>, cuts: &[Range]) -> Vec<Range> {
    let duration = duration_us.max(0);
    let Some((in_us, out_us)) = (match trim {
        Some(t) => norm(t, duration),
        None => (duration > 0).then_some((0, duration)),
    }) else {
        return Vec::new();
    };

    // A cut outside the trim simply does not bite; one that straddles an edge
    // bites the part that overlaps. Clamping into the trim before subtracting
    // is what makes both cases fall out.
    let holes = merge(
        cuts.iter()
            .filter_map(|&c| norm(c, duration))
            .filter_map(|(a, b)| {
                let a = a.max(in_us);
                let b = b.min(out_us);
                (b > a).then_some((a, b))
            })
            .collect(),
    );

    let mut kept = Vec::with_capacity(holes.len() + 1);
    let mut cursor = in_us;
    for (a, b) in holes {
        if a > cursor {
            kept.push((cursor, a));
        }
        cursor = cursor.max(b);
    }
    if out_us > cursor {
        kept.push((cursor, out_us));
    }
    kept
}

/// How long the result runs — the sum of the kept segments, which is what the
/// exported file's duration must come out as.
pub fn kept_duration(duration_us: i64, trim: Option<Range>, cuts: &[Range]) -> i64 {
    kept_segments(duration_us, trim, cuts)
        .iter()
        .map(|(a, b)| b - a)
        .sum()
}

/// Map a source instant onto the output timeline (how far into the exported
/// file it lands), or `None` when it falls in a cut or outside the trim. The
/// timeline strip uses it, and so does anything that has to answer "where in
/// the result am I?".
pub fn source_to_output(
    duration_us: i64,
    trim: Option<Range>,
    cuts: &[Range],
    t: i64,
) -> Option<i64> {
    let mut acc = 0;
    for (a, b) in kept_segments(duration_us, trim, cuts) {
        if t < a {
            return None;
        }
        if t < b {
            return Some(acc + (t - a));
        }
        acc += b - a;
    }
    None
}

/// Every instant on the clip that an edit has marked, ascending and unique:
/// the file's own two ends, the in and out points, and both edges of every
/// cut. This is what `[` and `]` walk.
///
/// The clip's ends are always in the list, so the keys still do what they did
/// before anything has been marked — jumping to the start and to the end.
pub fn edges(duration_us: i64, trim: Option<Range>, cuts: &[Range]) -> Vec<i64> {
    let duration = duration_us.max(0);
    let mut out = vec![0, duration];
    if let Some((a, b)) = trim {
        out.push(a.clamp(0, duration));
        out.push(b.clamp(0, duration));
    }
    for &(a, b) in cuts {
        out.push(a.clamp(0, duration));
        out.push(b.clamp(0, duration));
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The next edge strictly after `at` (or strictly before it, going back).
///
/// Strict on purpose, and with a frame's worth of slack: a seek lands *near*
/// where it was asked to, not exactly on it, so an edge the playhead is
/// already parked on must not count as the next one or the key would stop
/// working. `None` when there is nothing further that way.
pub fn next_edge(edges: &[i64], at: i64, forward: bool) -> Option<i64> {
    /// Half a frame at 24 fps — comfortably more than any seek's landing error
    /// and comfortably less than any gap worth jumping.
    const SLACK: i64 = 20_000;
    if forward {
        edges.iter().copied().find(|&e| e > at + SLACK)
    } else {
        edges.iter().rev().copied().find(|&e| e < at - SLACK)
    }
}

// ── Keyframe snapping (§4.5's `C` stream-copy save) ────────────────────────

/// Every keyframe presentation timestamp in an index, ascending. Pulled out
/// of the index so the snap chooser is pure arithmetic over a sorted list and
/// can be tested without a file.
pub fn keyframe_times(index: &KeyframeIndex) -> Vec<i64> {
    let mut out: Vec<i64> = index
        .entries
        .iter()
        .filter(|e| e.keyframe)
        .filter_map(|e| e.pts_us)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Where a stream copy may *start*: the nearest keyframe at or before
/// `target`. Falls back to 0 when the target precedes the first keyframe — a
/// copy has to begin at a keyframe, and the file's own start is one in every
/// practical sense.
pub fn snap_in(keyframes: &[i64], target: i64) -> i64 {
    match keyframes.partition_point(|&k| k <= target) {
        0 => 0,
        n => keyframes[n - 1],
    }
}

/// Where a stream copy may *end*: the nearest keyframe at or after `target`,
/// so the last kept frame is complete. Past the final keyframe there is
/// nothing to snap to and the end of the file is the answer — which is why
/// this one needs the duration.
pub fn snap_out(keyframes: &[i64], target: i64, duration_us: i64) -> i64 {
    match keyframes.partition_point(|&k| k < target) {
        n if n < keyframes.len() => keyframes[n],
        _ => duration_us.max(target),
    }
}

/// One kept range snapped to keyframes, with how far each edge had to move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapped {
    pub range: Range,
    /// `|snapped − asked|` on each edge, in microseconds.
    pub in_shift_us: i64,
    pub out_shift_us: i64,
}

impl Snapped {
    /// The larger of the two shifts — what the toast reports, because it is
    /// the worst the cut moved.
    pub fn max_shift_us(&self) -> i64 {
        self.in_shift_us.max(self.out_shift_us)
    }
}

/// Snap every kept segment for a stream copy. Segments that collapse to
/// nothing after snapping are dropped — they cannot be copied.
pub fn snap_segments(keyframes: &[i64], segments: &[Range], duration_us: i64) -> Vec<Snapped> {
    segments
        .iter()
        .filter_map(|&(a, b)| {
            let sa = snap_in(keyframes, a);
            let sb = snap_out(keyframes, b, duration_us);
            (sb > sa).then_some(Snapped {
                range: (sa, sb),
                in_shift_us: (sa - a).abs(),
                out_shift_us: (sb - b).abs(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: i64 = 3_000_000;

    #[test]
    fn nothing_set_keeps_the_whole_clip() {
        assert_eq!(kept_segments(D, None, &[]), vec![(0, D)]);
        assert_eq!(kept_duration(D, None, &[]), D);
    }

    /// `[` and `]` walk the marks. With nothing marked that is still the
    /// clip's two ends, which is what they always did.
    #[test]
    fn the_edges_are_the_clip_ends_plus_every_mark() {
        assert_eq!(edges(D, None, &[]), vec![0, D]);
        assert_eq!(
            edges(D, Some((500_000, 2_500_000)), &[(1_000_000, 1_200_000)]),
            vec![0, 500_000, 1_000_000, 1_200_000, 2_500_000, D]
        );
        // Duplicates collapse: an in point at the file's start is one edge.
        assert_eq!(edges(D, Some((0, D)), &[]), vec![0, D]);
        // …and a mark past the end is clamped rather than escaping the clip.
        assert_eq!(edges(D, Some((0, D * 2)), &[]), vec![0, D]);
    }

    #[test]
    fn the_next_edge_is_strict_and_forgives_a_seek_landing_short() {
        let e = edges(D, Some((500_000, 2_500_000)), &[(1_000_000, 1_200_000)]);
        assert_eq!(next_edge(&e, 0, true), Some(500_000));
        assert_eq!(next_edge(&e, 500_000, true), Some(1_000_000));
        assert_eq!(next_edge(&e, 2_500_000, true), Some(D));
        assert_eq!(next_edge(&e, D, true), None);
        assert_eq!(next_edge(&e, D, false), Some(2_500_000));
        assert_eq!(next_edge(&e, 0, false), None);
        // A seek that landed 5 ms short of the edge it asked for must not
        // count that edge as the next one — the key would stop moving.
        assert_eq!(next_edge(&e, 995_000, true), Some(1_200_000));
        assert_eq!(next_edge(&e, 1_005_000, false), Some(500_000));
    }

    #[test]
    fn a_zero_length_source_keeps_nothing() {
        assert!(kept_segments(0, None, &[]).is_empty());
        assert!(kept_segments(0, Some((0, 10)), &[]).is_empty());
    }

    #[test]
    fn trim_narrows_and_clamps() {
        assert_eq!(
            kept_segments(D, Some((500_000, 2_500_000)), &[]),
            vec![(500_000, 2_500_000)]
        );
        // Out of order marks are the same trim.
        assert_eq!(
            kept_segments(D, Some((2_500_000, 500_000)), &[]),
            vec![(500_000, 2_500_000)]
        );
        // Past the ends, clamped rather than refused.
        assert_eq!(kept_segments(D, Some((-9, D + 9)), &[]), vec![(0, D)]);
        // Degenerate: in == out keeps nothing at all.
        assert!(kept_segments(D, Some((1, 1)), &[]).is_empty());
    }

    #[test]
    fn a_middle_cut_splits_the_result() {
        let kept = kept_segments(D, None, &[(1_000_000, 2_000_000)]);
        assert_eq!(kept, vec![(0, 1_000_000), (2_000_000, D)]);
        assert_eq!(kept_duration(D, None, &[(1_000_000, 2_000_000)]), 2_000_000);
    }

    #[test]
    fn a_cut_at_the_very_start_or_end_leaves_one_segment() {
        assert_eq!(
            kept_segments(D, None, &[(0, 1_000_000)]),
            vec![(1_000_000, D)]
        );
        assert_eq!(
            kept_segments(D, None, &[(2_000_000, D)]),
            vec![(0, 2_000_000)]
        );
        // And a cut covering everything leaves nothing.
        assert!(kept_segments(D, None, &[(0, D)]).is_empty());
    }

    #[test]
    fn overlapping_and_touching_cuts_merge_into_one_gap() {
        let kept = kept_segments(D, None, &[(1_000_000, 1_800_000), (1_500_000, 2_000_000)]);
        assert_eq!(kept, vec![(0, 1_000_000), (2_000_000, D)]);
        // Abutting: 1.0–1.5 and 1.5–2.0 must not leave a zero-length segment.
        let kept = kept_segments(D, None, &[(1_000_000, 1_500_000), (1_500_000, 2_000_000)]);
        assert_eq!(kept, vec![(0, 1_000_000), (2_000_000, D)]);
        // Out of order in the list, and stored min-last: same answer.
        let kept = kept_segments(D, None, &[(2_000_000, 1_500_000), (1_500_000, 1_000_000)]);
        assert_eq!(kept, vec![(0, 1_000_000), (2_000_000, D)]);
    }

    #[test]
    fn a_cut_outside_the_trim_does_not_bite() {
        let trim = Some((1_000_000, 2_000_000));
        assert_eq!(
            kept_segments(D, trim, &[(2_400_000, 2_800_000)]),
            vec![(1_000_000, 2_000_000)]
        );
        assert_eq!(
            kept_segments(D, trim, &[(0, 500_000)]),
            vec![(1_000_000, 2_000_000)]
        );
    }

    #[test]
    fn a_cut_straddling_the_trim_edge_bites_only_the_overlap() {
        let trim = Some((1_000_000, 2_000_000));
        assert_eq!(
            kept_segments(D, trim, &[(800_000, 1_200_000)]),
            vec![(1_200_000, 2_000_000)]
        );
        assert_eq!(
            kept_segments(D, trim, &[(1_800_000, 2_400_000)]),
            vec![(1_000_000, 1_800_000)]
        );
    }

    #[test]
    fn several_cuts_inside_a_trim_come_back_in_source_order() {
        let trim = Some((500_000, 2_500_000));
        let cuts = [(2_000_000, 2_200_000), (900_000, 1_000_000)];
        assert_eq!(
            kept_segments(D, trim, &cuts),
            vec![
                (500_000, 900_000),
                (1_000_000, 2_000_000),
                (2_200_000, 2_500_000)
            ]
        );
        assert_eq!(kept_duration(D, trim, &cuts), 400_000 + 1_000_000 + 300_000);
    }

    #[test]
    fn source_instants_map_onto_the_output_timeline() {
        let cuts = [(1_000_000, 2_000_000)];
        assert_eq!(source_to_output(D, None, &cuts, 0), Some(0));
        assert_eq!(source_to_output(D, None, &cuts, 500_000), Some(500_000));
        // Inside the cut: nowhere.
        assert_eq!(source_to_output(D, None, &cuts, 1_500_000), None);
        // After it: shifted back by the length of the hole.
        assert_eq!(source_to_output(D, None, &cuts, 2_500_000), Some(1_500_000));
        // Before the trim: nowhere.
        assert_eq!(
            source_to_output(D, Some((1_000_000, 2_000_000)), &[], 0),
            None
        );
    }

    // ── Keyframe snapping ──────────────────────────────────────────────────

    const KF: [i64; 4] = [0, 1_000_000, 2_000_000, 2_800_000];

    #[test]
    fn the_in_point_snaps_back_and_the_out_point_forward() {
        assert_eq!(snap_in(&KF, 1_400_000), 1_000_000);
        assert_eq!(snap_out(&KF, 1_400_000, D), 2_000_000);
        // Exactly on a keyframe, neither moves.
        assert_eq!(snap_in(&KF, 2_000_000), 2_000_000);
        assert_eq!(snap_out(&KF, 2_000_000, D), 2_000_000);
    }

    #[test]
    fn snapping_degrades_gracefully_at_the_ends() {
        // Before the first keyframe there is nothing to snap back to: 0.
        assert_eq!(snap_in(&[500_000, 1_500_000], 100_000), 0);
        // Past the last keyframe the end of the file is the only answer.
        assert_eq!(snap_out(&KF, 2_900_000, D), D);
        // …and it is never *before* the target, even with a bad duration.
        assert_eq!(snap_out(&KF, 2_900_000, 0), 2_900_000);
        // No keyframes at all: the whole file.
        assert_eq!(snap_in(&[], 1_000_000), 0);
        assert_eq!(snap_out(&[], 1_000_000, D), D);
    }

    #[test]
    fn snapped_segments_report_how_far_they_moved() {
        let snapped = snap_segments(&KF, &[(1_400_000, 2_400_000)], D);
        assert_eq!(snapped.len(), 1);
        assert_eq!(snapped[0].range, (1_000_000, 2_800_000));
        assert_eq!(snapped[0].in_shift_us, 400_000);
        assert_eq!(snapped[0].out_shift_us, 400_000);
        assert_eq!(snapped[0].max_shift_us(), 400_000);
        // An exact-on-keyframe segment reports no movement at all.
        let snapped = snap_segments(&KF, &[(1_000_000, 2_000_000)], D);
        assert_eq!(snapped[0].max_shift_us(), 0);
    }

    /// A segment that lives entirely inside one GOP snaps outward to that
    /// GOP's bounds — never to nothing.
    #[test]
    fn a_sub_gop_segment_grows_rather_than_vanishing() {
        let snapped = snap_segments(&KF, &[(1_100_000, 1_200_000)], D);
        assert_eq!(snapped[0].range, (1_000_000, 2_000_000));
    }

    #[test]
    fn every_kept_segment_gets_snapped() {
        let kept = kept_segments(D, Some((500_000, 2_500_000)), &[(1_100_000, 1_900_000)]);
        assert_eq!(kept, vec![(500_000, 1_100_000), (1_900_000, 2_500_000)]);
        let snapped = snap_segments(&KF, &kept, D);
        assert_eq!(snapped.len(), 2);
        assert_eq!(snapped[0].range, (0, 2_000_000));
        assert_eq!(snapped[1].range, (1_000_000, 2_800_000));
    }
}
