//! Container chapters: what `[` / `]` land on in view mode, what the strip
//! draws a notch for, and what its caption is allowed to say.
//!
//! Everything here is pure — the app hands it a chapter list and a playhead
//! and gets back a number or a string, so all of it is testable without a
//! window, a decoder or a file.

use dv_media::Chapter;

/// How far past a chapter's start `[` still means "the *previous* chapter"
/// rather than "the start of this one" — the convention every music player
/// has. It does not apply to `]`, which always means the next thing forward.
pub const PREV_GRACE_US: i64 = 2_000_000;

/// The edge set `[` / `]` walk in view mode: the file's own two ends plus
/// every chapter start, sorted and de-duplicated. A file with no chapters
/// gives back exactly `[0, duration]`, which is what the two keys did before
/// chapters existed.
pub fn edges(duration_us: i64, chapters: &[Chapter]) -> Vec<i64> {
    let duration = duration_us.max(0);
    let mut out = Vec::with_capacity(chapters.len() + 2);
    out.push(0);
    out.push(duration);
    out.extend(
        chapters
            .iter()
            .map(|c| c.start_us)
            .filter(|&s| s > 0 && s < duration),
    );
    out.sort_unstable();
    out.dedup();
    out
}

/// Where `[` (`forward == false`) or `]` lands from `at`, or `None` when there
/// is nothing that way.
///
/// Backwards is the grace rule: more than [`PREV_GRACE_US`] past the edge you
/// are inside and you go back to *that* edge, so `[` on a chapter you are in
/// the middle of restarts it. Inside the grace it steps to the one before.
pub fn seek_target(edges: &[i64], at: i64, forward: bool) -> Option<i64> {
    if forward {
        return edges.iter().copied().find(|&e| e > at);
    }
    // The last edge at or before the playhead — the start of what is playing.
    let current = edges.iter().copied().rfind(|&e| e <= at);
    match current {
        Some(c) if at - c > PREV_GRACE_US => Some(c),
        // Already inside the grace of the first edge: staying there is what
        // "restart" means, not refusing the key.
        Some(c) => edges.iter().copied().rfind(|&e| e < c).or(Some(c)),
        None => None,
    }
}

/// The chapter the playhead is in, as an index. `None` before the first one
/// starts (a file whose chapters do not begin at zero) or when there are none.
pub fn current(chapters: &[Chapter], at: i64) -> Option<usize> {
    chapters.iter().rposition(|c| c.start_us <= at)
}

/// A chapter title, made safe for the transport strip.
///
/// The strip is drawn in egui's default font, which has no glyph for most of
/// Unicode and paints a tofu box instead — PLAN §M5's rule is that nothing on
/// it is outside ASCII plus `·`. Chapter titles are whatever a muxer was
/// handed, so every run of non-ASCII collapses to a single `·`, whitespace
/// collapses to single spaces, and a title that survives none of that becomes
/// "Chapter N" (`number` is 1-based).
pub fn strip_title(title: &str, number: usize) -> String {
    let mut out = String::with_capacity(title.len());
    let mut dotted = false;
    let mut space = false;
    for ch in title.chars() {
        if ch.is_whitespace() {
            space = !out.is_empty();
            dotted = false;
        } else if ch.is_ascii_graphic() {
            if space {
                out.push(' ');
            }
            out.push(ch);
            (dotted, space) = (false, false);
        } else if ch.is_ascii() {
            // An ASCII control character is not printable and is not a run of
            // anything: it just goes.
        } else if !dotted {
            if space {
                out.push(' ');
            }
            out.push('·');
            (dotted, space) = (true, false);
        }
    }
    // A title that was *only* unreadable says nothing a number does not say
    // better, so it is not worth a lone `·` on the strip.
    if out.is_empty() || out.chars().all(|c| c == '·' || c == ' ') {
        return format!("Chapter {number}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chapters(starts: &[i64]) -> Vec<Chapter> {
        starts
            .iter()
            .map(|&s| Chapter {
                start_us: s,
                end_us: s + 1_000_000,
                title: String::new(),
            })
            .collect()
    }

    #[test]
    fn a_file_with_no_chapters_has_the_two_edges_it_always_had() {
        assert_eq!(edges(10_000_000, &[]), vec![0, 10_000_000]);
        // A duration the probe never learned still gives a usable pair.
        assert_eq!(edges(0, &[]), vec![0]);
    }

    #[test]
    fn chapter_starts_join_the_edge_set_once_each_and_in_order() {
        let ch = chapters(&[4_000_000, 0, 2_000_000]);
        assert_eq!(
            edges(10_000_000, &ch),
            vec![0, 2_000_000, 4_000_000, 10_000_000]
        );
        // A chapter starting at or past the end adds nothing: the end is
        // already an edge, and one beyond it is not a place to seek to.
        let ch = chapters(&[10_000_000, 12_000_000]);
        assert_eq!(edges(10_000_000, &ch), vec![0, 10_000_000]);
    }

    #[test]
    fn forward_always_takes_the_next_edge() {
        let e = edges(10_000_000, &chapters(&[0, 2_000_000, 4_000_000]));
        assert_eq!(seek_target(&e, 0, true), Some(2_000_000));
        assert_eq!(seek_target(&e, 2_500_000, true), Some(4_000_000));
        assert_eq!(seek_target(&e, 4_000_000, true), Some(10_000_000));
        assert_eq!(seek_target(&e, 10_000_000, true), None);
    }

    #[test]
    fn back_restarts_the_chapter_unless_it_only_just_started() {
        let e = edges(12_000_000, &chapters(&[0, 4_000_000, 8_000_000]));
        // Well into the second chapter: back to its own start.
        assert_eq!(seek_target(&e, 7_000_000, false), Some(4_000_000));
        // Exactly on the grace boundary is still the chapter *before* — the
        // rule is *more* than two seconds.
        assert_eq!(seek_target(&e, 6_000_000, false), Some(0));
        assert_eq!(seek_target(&e, 6_000_001, false), Some(4_000_000));
        // Just inside it: the chapter before.
        assert_eq!(seek_target(&e, 4_500_000, false), Some(0));
        assert_eq!(seek_target(&e, 4_000_000, false), Some(0));
        // Inside the grace of the very first edge there is nowhere further
        // back, so it stays at the start rather than refusing.
        assert_eq!(seek_target(&e, 500_000, false), Some(0));
        assert_eq!(seek_target(&e, 3_000_000, false), Some(0));
        assert_eq!(seek_target(&e, 0, false), Some(0));
    }

    #[test]
    fn back_on_an_unchaptered_file_is_the_start_and_forward_is_the_end() {
        let e = edges(10_000_000, &[]);
        assert_eq!(seek_target(&e, 8_000_000, false), Some(0));
        assert_eq!(seek_target(&e, 8_000_000, true), Some(10_000_000));
        assert_eq!(seek_target(&e, 10_000_000, true), None);
    }

    #[test]
    fn the_current_chapter_is_the_last_one_that_has_started() {
        let ch = chapters(&[0, 2_000_000, 4_000_000]);
        assert_eq!(current(&ch, 0), Some(0));
        assert_eq!(current(&ch, 1_999_999), Some(0));
        assert_eq!(current(&ch, 2_000_000), Some(1));
        assert_eq!(current(&ch, 9_000_000), Some(2));
        assert_eq!(current(&[], 0), None);
        // Chapters that start late leave the head of the file uncovered.
        assert_eq!(current(&chapters(&[1_000_000]), 500_000), None);
    }

    #[test]
    fn titles_are_reduced_to_what_the_strip_can_draw() {
        assert_eq!(strip_title("Intro", 1), "Intro");
        assert_eq!(strip_title("  The   Middle  ", 2), "The Middle");
        // A run of non-ASCII is one dot, not one per character.
        assert_eq!(strip_title("Fin — ünïcode", 3), "Fin · ·n·code");
        assert_eq!(strip_title("Ch\u{e9}rie", 4), "Ch·rie");
        // Nothing usable falls back to the number.
        assert_eq!(strip_title("", 5), "Chapter 5");
        assert_eq!(strip_title("   ", 6), "Chapter 6");
        assert_eq!(strip_title("第一章", 7), "Chapter 7");
        assert_eq!(strip_title("\u{1f3b5}\u{1f3b5}", 8), "Chapter 8");
        // Control characters are not printable and do not survive either.
        assert_eq!(strip_title("A\u{7}B", 9), "AB");
    }

    #[test]
    fn a_sanitized_title_is_ascii_plus_the_one_dot() {
        for raw in [
            "Fin — ünïcode",
            "第一章 · はじめに",
            "Tab\there\u{a0}and nbsp",
            "\u{1f600} emoji \u{1f600}",
        ] {
            for ch in strip_title(raw, 1).chars() {
                assert!(
                    ch.is_ascii() || ch == '·',
                    "{raw:?} kept {ch:?}, which the strip draws as tofu"
                );
            }
        }
    }
}
