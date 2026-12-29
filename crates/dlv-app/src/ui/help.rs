//! The keymap help overlay (§5 `?`).
//!
//! Generated from the command table and the live keymap, so a rebind in
//! `keymap.toml` shows up here and the help can never describe keys the app
//! does not have.
//!
//! **Newspaper columns, filled by the window.** A list this long is a thing you
//! *search*, so it is a list you can scroll and a field you can type into:
//! every keystroke filters, fuzzily, and the rows that survive are the ones
//! that matched. Typing "cro" finds the crop tool and the crop nudges; typing
//! "esc" finds the key rather than the word.
//!
//! But searching is not the only reading. The other one is *browsing* — coming
//! here to find out what the app can do at all — and for that, one tall column
//! through a 600 px window shows a tenth of the answer at a time. So the rows
//! flow into as many columns as the window has room for, at a column height
//! balanced so the last column is as full as the first, and the type stays the
//! size it was: the columns come out of the width the window was already
//! wasting, not out of the reader's eyes. The old four static columns had a
//! fixed shape and a fixed content; these have neither. Filter to three matches
//! and the sheet is one narrow column with three rows in it.

use egui::{Align2, Color32, FontId, Painter, Rect, Vec2};

use crate::command::{Category, Command};
use crate::keymap::Keymap;

use super::{card, key_font, text_width, text_width_in, CARD_PADDING, TEXT, TEXT_DIM};

/// Body size. Bigger than the 11.5 the columns forced: this is a sheet you read
/// at arm's length, and it is the only overlay whose whole job is being read.
const FONT: f32 = 14.0;
const ROW: f32 = 21.0;
const HEADING_ROW: f32 = 27.0;
/// Between a key and the thing it does.
const COLUMN_GAP: f32 = 26.0;
/// The air under a section before the next heading.
const SECTION_GAP: f32 = 10.0;
/// Between one column and the next. Wide enough that the eye never has to ask
/// which column a right-aligned title belongs to — there is no rule between
/// them, so the gap is the only thing saying so.
const COL_SEP: f32 = 30.0;
/// A column narrower than this cannot hold "Ctrl+Shift+S" and a title without
/// eliding half of every title; wider than this and the key drifts so far from
/// its own row that the two stop reading as one line.
const COL_MIN: f32 = 268.0;
const COL_MAX: f32 = 340.0;
/// A heading will not be left with fewer than this many of its rows under it
/// before a column break — a lone heading at the foot of a column reads as an
/// empty section.
const MIN_ORPHAN: usize = 2;
/// The filter field, and the air under it before the list starts.
const FIELD_H: f32 = 30.0;
const FIELD_GAP: f32 = 12.0;
/// Inside the field, from its edge to its text.
const FIELD_PAD: f32 = 10.0;
const FOOTER_H: f32 = 24.0;
/// Everything on the sheet that is not the list.
const CHROME: f32 = CARD_PADDING + FIELD_H + FIELD_GAP + FOOTER_H;
/// Named because the card is measured against it as well as printed with it.
const FOOTER: &str = "Esc or a click outside closes · type to filter · ⏶ ⏷ or the wheel scrolls";
/// How much window is left showing around the sheet. Deliberately more than the
/// 16 px every other overlay uses: this one is modal, and a card that runs to
/// within a hair of every edge reads as a new screen rather than as something
/// *over* the picture.
const OUTER_MARGIN: f32 = 44.0;

/// The overlay's own state: what has been typed into it, how far down it has
/// been scrolled, and where it last drew itself.
#[derive(Default)]
pub struct Help {
    pub open: bool,
    pub query: String,
    pub scroll: f32,
    /// The sheet's rect as of the last frame that drew it.
    ///
    /// Recorded rather than recomputed because the layout is measured off a
    /// painter and the caller hit-tests before it has drawn anything. It is at
    /// most one frame stale, and the only thing that changes it is typing —
    /// so a click can never land on a sheet that was not there when the mouse
    /// went down.
    rect: Option<Rect>,
}

impl Help {
    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.query.clear();
        self.scroll = 0.0;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.scroll = 0.0;
        self.rect = None;
    }

    /// Is `pos` on the sheet itself, as opposed to the scrim around it?
    ///
    /// The sheet is **modal**: while it is up it takes the whole keyboard, and
    /// it has to take the whole pointer too. A click that went through to the
    /// picture behind it would seek a video, pick a tool, or start a swipe
    /// underneath a sheet the eye is reading — every one of which is the app
    /// acting on a window the user cannot see. So everything outside this rect
    /// is the scrim, and the scrim is a dismiss.
    pub fn on_sheet(&self, pos: egui::Pos2) -> bool {
        self.rect.is_some_and(|r| r.contains(pos))
    }
}

/// A fuzzy subsequence score, or `None` when `needle` is not in `hay` at all.
///
/// Deliberately the simplest scoring that behaves: every character of the query
/// has to appear in order, a run of adjacent matches is worth more than the
/// same characters scattered, and a match at the start of a word is worth more
/// than one in the middle of one. That is enough to put "crop tool" above
/// "Crop: right edge" for `cro`, which is the whole of what anybody wants here.
pub fn fuzzy(needle: &str, hay: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let hay: Vec<char> = hay.chars().flat_map(char::to_lowercase).collect();
    let mut score = 0;
    let mut run = 0;
    let mut at = 0usize;
    for want in needle.chars().flat_map(char::to_lowercase) {
        if want == ' ' {
            continue;
        }
        let found = hay[at..].iter().position(|c| *c == want)?;
        let i = at + found;
        // Adjacent to the last match, or at the head of a word.
        if found == 0 && at > 0 {
            run += 1;
            score += 6 + run;
        } else {
            run = 0;
            let word_start = i == 0 || !hay[i - 1].is_alphanumeric();
            score += if word_start { 5 } else { 1 };
        }
        at = i + 1;
    }
    // A short haystack that matched is a better answer than a long one.
    Some(score - (hay.len() as i32 / 12))
}

type Row = (String, &'static str, i32);

/// The rows, grouped by category, filtered and scored against `query`.
fn sections(keymap: &Keymap, query: &str) -> Vec<(Category, Vec<Row>)> {
    let mut out: Vec<(Category, Vec<Row>)> = Vec::new();
    let mut palette_shown = false;
    for &cmd in Command::ALL {
        let Some(binding) = keymap.binding_label(cmd) else {
            continue;
        };
        // The nine palette keys are one fact, not nine: listing them
        // separately buries the rest of edit mode under a column of colors.
        let (key, title) = if cmd.name().starts_with("color-") {
            if palette_shown {
                continue;
            }
            palette_shown = true;
            ("1 – 9".to_string(), "Color palette, or a crop ratio")
        } else {
            (binding, cmd.title())
        };
        // The key is searchable too — "esc" should find Escape, and "ctrl"
        // should find everything that needs it.
        let score = match (fuzzy(query, title), fuzzy(query, &key)) {
            (None, None) => continue,
            (a, b) => a.unwrap_or(i32::MIN).max(b.unwrap_or(i32::MIN)),
        };
        let cat = cmd.category();
        let row = (key, title, score);
        match out.iter_mut().find(|(c, _)| *c == cat) {
            Some((_, rows)) => rows.push(row),
            None => out.push((cat, vec![row])),
        }
    }
    // Only re-order once there is a query: with none, the table's own order is
    // the documentation, and shuffling it every keystroke would be seasickness.
    if !query.is_empty() {
        for (_, rows) in &mut out {
            rows.sort_by_key(|(_, _, s)| -s);
        }
        out.sort_by_key(|(_, rows)| -rows.iter().map(|(_, _, s)| *s).max().unwrap_or(0));
    }
    out
}

/// One drawn line, placed at `y` from the top of the column it lives in.
struct Line {
    y: f32,
    kind: Kind,
}

enum Kind {
    /// A category heading. The flag marks a heading repeated at the head of a
    /// column because its section ran over the break.
    Heading(Category, bool),
    /// Indices into `sections`: which section, and which of its rows.
    Row(usize, usize),
}

/// Pour the sections into columns no taller than `col_h`, top to bottom and
/// then left to right, breaking a section across columns when it will not fit.
///
/// Returns each column's lines with their offsets, and each column's height.
/// A row always makes progress even when `col_h` is absurdly small, so the
/// search below cannot spin.
fn flow(sections: &[(Category, Vec<Row>)], col_h: f32) -> Vec<(Vec<Line>, f32)> {
    let mut cols: Vec<(Vec<Line>, f32)> = vec![(Vec::new(), 0.0)];
    let mut y = 0.0f32;
    for (si, (cat, rows)) in sections.iter().enumerate() {
        let mut i = 0usize;
        let mut continued = false;
        while i < rows.len() {
            let left = rows.len() - i;
            // Enough room for the heading and a couple of its rows, or this
            // section starts in the next column rather than dangling in this one.
            let need = HEADING_ROW + ROW * left.min(MIN_ORPHAN) as f32;
            if y > 0.0 && y + need > col_h {
                cols.push((Vec::new(), 0.0));
                y = 0.0;
            }
            let col = cols.last_mut().expect("a column");
            col.0.push(Line {
                y,
                kind: Kind::Heading(*cat, continued),
            });
            y += HEADING_ROW;
            let room = ((col_h - y) / ROW).floor().max(1.0) as usize;
            let take = room.min(left);
            for r in i..i + take {
                col.0.push(Line {
                    y,
                    kind: Kind::Row(si, r),
                });
                y += ROW;
            }
            col.1 = y;
            i += take;
            continued = true;
            if i < rows.len() {
                cols.push((Vec::new(), 0.0));
                y = 0.0;
            }
        }
        y += SECTION_GAP;
    }
    cols
}

/// The shortest column height that still fits inside `want` columns.
///
/// Bisection rather than arithmetic: where the breaks land depends on where the
/// sections are, so `content / n` is a guess and not an answer. Balancing this
/// way is what keeps the last column from holding two rows while the first
/// holds thirty.
fn balanced_height(sections: &[(Category, Vec<Row>)], want: usize, max_h: f32) -> f32 {
    let (mut lo, mut hi) = (ROW, max_h);
    for _ in 0..24 {
        let mid = (lo + hi) * 0.5;
        if flow(sections, mid).len() <= want {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

/// Trim `text` until it fits `max`, with an ellipsis to say it was trimmed.
///
/// Columns have a hard right edge, and a title that overruns it would print
/// into the gap — or under the next column's keys. Only the tail of the longest
/// titles is ever lost, and the filter still searches the whole thing.
fn elide(painter: &Painter, text: &str, size: f32, max: f32) -> String {
    if text_width(painter, text, size) <= max {
        return text.to_string();
    }
    let mut cut: Vec<char> = text.chars().collect();
    while !cut.is_empty() {
        cut.pop();
        let s: String = cut.iter().collect::<String>().trim_end().to_string() + "…";
        if text_width(painter, &s, size) <= max {
            return s;
        }
    }
    "…".to_string()
}

/// Where the sheet goes and how its rows are poured into columns.
struct Layout {
    columns: Vec<(Vec<Line>, f32)>,
    /// The tallest column.
    content_h: f32,
    /// Each column's width, as drawn.
    col_w: f32,
    /// The sheet itself.
    rect: Rect,
}

/// Lay the sheet out in `area`. Apart from drawing, so a test can check
/// what the columns will hold.
fn layout(painter: &Painter, area: Rect, sections: &[(Category, Vec<Row>)]) -> Layout {
    // ── How wide is a column, and how many of them fit? ──────────────────────
    let mut col_w: f32 = COL_MIN;
    for (_, rows) in sections {
        for (key, title, _) in rows {
            col_w = col_w.max(
                text_width_in(painter, key, key_font(FONT - 1.0))
                    + COLUMN_GAP
                    + text_width(painter, title, FONT),
            );
        }
    }
    let col_w = col_w.min(COL_MAX);
    let usable_w = (area.width() - OUTER_MARGIN * 2.0 - CARD_PADDING * 2.0).max(col_w);
    let max_cols = (((usable_w + COL_SEP) / (col_w + COL_SEP)).floor() as usize).max(1);

    // ── How tall is a column? ────────────────────────────────────────────────
    //
    // As tall as the window allows, and then as *short* as it can be while
    // still fitting in the columns we are going to draw: the first pass says
    // how many columns the list wants, the second evens them up. Only when the
    // list wants more columns than the window has does the sheet scroll.
    let view_h = (area.height() - OUTER_MARGIN * 2.0 - CHROME).max(ROW);
    let total_h: f32 = sections
        .iter()
        .map(|(_, rows)| HEADING_ROW + rows.len() as f32 * ROW + SECTION_GAP)
        .sum();
    let want = flow(sections, view_h).len().min(max_cols);
    let col_h = balanced_height(sections, want, total_h.max(view_h));
    let columns = flow(sections, col_h);
    let content_h = columns.iter().fold(0.0f32, |m, (_, h)| m.max(*h));

    let n = columns.len().max(1);
    let gaps = (n - 1) as f32 * COL_SEP;
    // The card is never narrower than its own footer, and never wider than the
    // window will hold. Whatever the floor adds goes back into the columns
    // rather than sitting as dead space to the right of the last one.
    let width = (n as f32 * col_w + gaps + CARD_PADDING * 2.0)
        .max(text_width(painter, FOOTER, 11.0) + CARD_PADDING * 2.0)
        .min(area.width() - OUTER_MARGIN * 2.0);
    let col_w = ((width - CARD_PADDING * 2.0 - gaps) / n as f32).max(1.0);
    let height = (content_h + CHROME).min(area.height() - OUTER_MARGIN * 2.0);
    let rect = Rect::from_center_size(area.center(), Vec2::new(width, height));
    Layout {
        columns,
        content_h,
        col_w,
        rect,
    }
}

/// Draw the sheet. Returns the scroll offset it actually used, clamped to the
/// content — the caller stores it back, so a list that shrank under the filter
/// cannot leave the view parked past its own end.
pub fn draw(painter: &Painter, area: Rect, keymap: &Keymap, help: &mut Help) -> f32 {
    let sections = sections(keymap, &help.query);
    let Layout {
        columns,
        content_h,
        col_w,
        rect,
    } = layout(painter, area, &sections);
    help.rect = Some(rect);

    // A scrim. This is modal — it takes the whole keyboard while it is up — and
    // the picture behind it is not what the eye should be working on.
    painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
    // …and an opaque plate under the usual card. Every other overlay is a
    // near-opaque wash over the picture, which is right for something you
    // glance at; this is a page of small type you *read*, and 7 % of a
    // saturated photograph coming through it is 7 % too much.
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(super::CARD_ROUNDING),
        Color32::from_rgb(22, 22, 30),
    );
    card(painter, rect);

    // ── The filter field ────────────────────────────────────────────────────
    //
    // No title over it. "delightviewer — keys" is a caption on a sheet you
    // opened on purpose, in an app whose name is in the window title — a line
    // of chrome answering a question nobody asked, in the space the answer
    // wanted.
    let field = Rect::from_min_max(
        egui::pos2(rect.left() + CARD_PADDING, rect.top() + CARD_PADDING),
        egui::pos2(
            rect.right() - CARD_PADDING,
            rect.top() + CARD_PADDING + FIELD_H,
        ),
    );
    painter.rect_filled(
        field,
        egui::CornerRadius::same(6),
        Color32::from_rgb(31, 35, 53),
    );
    painter.rect_stroke(
        field,
        egui::CornerRadius::same(6),
        egui::Stroke::new(1.0, Color32::from_rgb(47, 53, 73)),
        egui::StrokeKind::Inside,
    );
    let showing = sections.iter().map(|(_, r)| r.len()).sum::<usize>();
    let text_at = egui::pos2(field.left() + FIELD_PAD, field.center().y);
    if help.query.is_empty() {
        painter.text(
            text_at,
            Align2::LEFT_CENTER,
            "Type to filter…",
            FontId::proportional(FONT),
            TEXT_DIM,
        );
    } else {
        painter.text(
            text_at,
            Align2::LEFT_CENTER,
            &help.query,
            FontId::proportional(FONT),
            TEXT,
        );
        // The caret, *drawn*. It was a `▏` before, which the default font does
        // not have — so the field ended every query with a tofu box, which
        // reads as a broken glyph and not as a cursor.
        let x = field.left() + FIELD_PAD + text_width(painter, &help.query, FONT) + 2.0;
        painter.rect_filled(
            Rect::from_min_size(
                egui::pos2(x, field.center().y - FONT * 0.55),
                Vec2::new(1.5, FONT * 1.1),
            ),
            0,
            super::ACCENT,
        );
        painter.text(
            egui::pos2(field.right() - FIELD_PAD, field.center().y),
            Align2::RIGHT_CENTER,
            format!("{showing} match{}", if showing == 1 { "" } else { "es" }),
            FontId::proportional(11.5),
            if showing == 0 {
                super::DANGER
            } else {
                TEXT_DIM
            },
        );
    }

    // ── The list, clipped to its own window and scrolled ────────────────────
    let view = Rect::from_min_max(
        egui::pos2(rect.left() + CARD_PADDING, field.bottom() + FIELD_GAP),
        egui::pos2(rect.right() - CARD_PADDING, rect.bottom() - FOOTER_H),
    );
    let scroll = help.scroll.clamp(0.0, (content_h - view.height()).max(0.0));
    for (c, (lines, _)) in columns.iter().enumerate() {
        let left = view.left() + c as f32 * (col_w + COL_SEP);
        let col = Rect::from_min_max(
            egui::pos2(left, view.top()),
            egui::pos2(left + col_w, view.bottom()),
        );
        // Its own clip, so a long title runs out of *its* column rather than
        // into the next one's keys.
        let list = painter.with_clip_rect(col.intersect(view));
        for line in lines {
            // Skipping what is entirely above or below the window is not an
            // optimization here so much as it is what keeps the headings from
            // painting over the field they scroll under.
            let y = view.top() - scroll + line.y;
            if y > view.bottom() {
                break;
            }
            match &line.kind {
                Kind::Heading(cat, continued) => {
                    if y + HEADING_ROW < view.top() {
                        continue;
                    }
                    let label = if *continued {
                        format!("{} (cont.)", cat.label())
                    } else {
                        cat.label().to_string()
                    };
                    list.text(
                        egui::pos2(col.left(), y),
                        Align2::LEFT_TOP,
                        label,
                        FontId::proportional(FONT),
                        super::ACCENT,
                    );
                }
                Kind::Row(si, ri) => {
                    if y + ROW < view.top() {
                        continue;
                    }
                    let (key, title, _) = &sections[*si].1[*ri];
                    let key_w = text_width_in(&list, key, key_font(FONT - 1.0));
                    list.text(
                        egui::pos2(col.left(), y),
                        Align2::LEFT_TOP,
                        key,
                        key_font(FONT - 1.0),
                        TEXT,
                    );
                    list.text(
                        egui::pos2(col.right(), y),
                        Align2::RIGHT_TOP,
                        elide(&list, title, FONT, col_w - key_w - COLUMN_GAP),
                        FontId::proportional(FONT),
                        TEXT_DIM,
                    );
                }
            }
        }
    }

    // The scrollbar: a hairline that only exists when there is somewhere to go.
    if content_h > view.height() {
        let track = view.height();
        let thumb = (track * (track / content_h)).max(24.0);
        let t = scroll / (content_h - track).max(1.0);
        painter.rect_filled(
            Rect::from_min_size(
                egui::pos2(rect.right() - 5.0, view.top() + (track - thumb) * t),
                Vec2::new(2.0, thumb),
            ),
            egui::CornerRadius::same(1),
            Color32::from_rgb(65, 72, 104),
        );
    }

    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 8.0),
        Align2::CENTER_BOTTOM,
        FOOTER,
        FontId::proportional(11.0),
        Color32::from_rgb(86, 95, 137),
    );
    scroll
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The grade panel's keys are on the sheet, under the keys that reach
    /// them.
    #[test]
    fn the_grade_panels_keys_are_listed() {
        let km = Keymap::default_bindings();
        let rows: Vec<Row> = sections(&km, "")
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .collect();
        for cmd in [
            Command::ToggleClipping,
            Command::PickWhite,
            Command::CopyLook,
            Command::PasteLook,
            Command::GradeCompare,
            Command::GradeSectionPrev,
            Command::GradeSectionNext,
            Command::GradeFirst,
            Command::GradeLast,
            Command::GradeType,
            Command::GradeReset,
            Command::GradeResetRow,
        ] {
            let key = km.binding_label(cmd).expect("bound");
            assert!(
                rows.iter().any(|(k, t, _)| *k == key && *t == cmd.title()),
                "{} ({key}) is not on the sheet",
                cmd.title()
            );
        }
    }

    /// The compare is taught on `\`, held or tapped, and Space is on the
    /// sheet once, as what it is everywhere: play, or how it is shown.
    #[test]
    fn the_compare_is_listed_on_backslash_and_space_is_not_a_compare() {
        let km = Keymap::default_bindings();
        let rows: Vec<Row> = sections(&km, "")
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .collect();
        assert!(rows
            .iter()
            .any(|(k, t, _)| k == "\\" && *t == Command::GradeCompare.title()));
        let space: Vec<&str> = rows
            .iter()
            .filter(|(k, _, _)| k == "Space")
            .map(|(_, t, _)| *t)
            .collect();
        assert_eq!(space, vec![Command::CycleDisplay.title()]);
    }

    /// The straighten's keys are on the sheet, under the keys that reach
    /// them — the level, the angle or keystone a step (or with Shift ten) at
    /// a time, and the selector that picks which — and the frame steps they shadow in the crop tool are still
    /// there under their own.
    #[test]
    fn the_straighten_keys_are_listed() {
        let km = Keymap::default_bindings();
        let rows: Vec<Row> = sections(&km, "")
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .collect();
        for (cmd, key) in [
            (Command::Level, "\\"),
            (Command::StraightenLess, ","),
            (Command::StraightenMore, "."),
            // …and what they move: the turn or a keystone, cycled.
            (Command::StraightenAxis, "/"),
            (Command::StepBack, ","),
            (Command::StepForward, "."),
            // …and the crop's aspect lock beside them, and its reset, which
            // is `0`'s meaning while the tool is in hand.
            (Command::CropLock, "X"),
            (Command::ResetEdits, "0"),
        ] {
            assert!(
                rows.iter().any(|(k, t, _)| k == key && *t == cmd.title()),
                "{} ({key}) is not on the sheet",
                cmd.title()
            );
        }
    }

    #[test]
    fn an_empty_query_matches_everything_and_a_missing_letter_matches_nothing() {
        assert_eq!(fuzzy("", "anything"), Some(0));
        assert!(fuzzy("crop", "Crop tool").is_some());
        assert!(fuzzy("zzz", "Crop tool").is_none());
        // Out of order is not a match: the letters have to arrive in sequence.
        assert!(fuzzy("porc", "Crop tool").is_none());
    }

    /// The whole point of scoring: the tighter, earlier match wins.
    #[test]
    fn a_run_at_the_start_of_a_word_beats_scattered_letters() {
        let tight = fuzzy("crop", "Crop tool").expect("tight");
        let loose = fuzzy("crop", "Crop: right edge (Alt grows)").expect("loose");
        assert!(tight > loose, "{tight} vs {loose}");
        let word = fuzzy("edge", "Next edge").expect("word start");
        let mid = fuzzy("dge", "Next edge").expect("mid word");
        assert!(word > mid, "{word} vs {mid}");
    }

    /// A filter that matches a *key* rather than a title still finds its row —
    /// "ctrl" is a thing people search for.
    #[test]
    fn the_filter_searches_keys_as_well_as_titles() {
        let km = Keymap::default_bindings();
        let rows = sections(&km, "ctrl");
        assert!(!rows.is_empty());
        for (_, rows) in &rows {
            for (key, title, _) in rows {
                assert!(
                    fuzzy("ctrl", key).is_some() || fuzzy("ctrl", title).is_some(),
                    "{key} / {title} matched nothing"
                );
            }
        }
        // …and a query nothing answers leaves an empty sheet rather than the
        // whole list.
        assert!(sections(&km, "qqqqqq").is_empty());
    }

    /// Unfiltered, the sheet is the command table in its own order — the
    /// documentation reading, not the search reading.
    #[test]
    fn no_query_keeps_the_table_order() {
        let km = Keymap::default_bindings();
        let rows = sections(&km, "");
        let cats: Vec<Category> = rows.iter().map(|(c, _)| *c).collect();
        assert_eq!(cats.first(), Some(&Category::Transport));
        assert!(cats.contains(&Category::Edit));
    }

    /// The sheet is modal: it knows its own rect, everything outside it is
    /// scrim, and a closed sheet claims nothing at all.
    #[test]
    fn the_sheet_owns_its_rect_and_calls_everything_else_scrim() {
        let ctx = egui::Context::default();
        let km = Keymap::default_bindings();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
            let mut help = Help {
                open: true,
                ..Default::default()
            };
            // Nothing is on the sheet until it has drawn itself once.
            assert!(!help.on_sheet(area.center()));
            draw(ui.painter(), area, &km, &mut help);
            assert!(help.on_sheet(area.center()), "the center is the sheet");
            for corner in [area.left_top(), area.right_top(), area.left_bottom()] {
                assert!(
                    !help.on_sheet(corner + Vec2::new(2.0, 2.0)),
                    "{corner:?} is scrim, and a click there dismisses"
                );
            }
            // Closing forgets it, so a stale rect cannot swallow a later click.
            help.close();
            assert!(!help.on_sheet(area.center()));
        });
    }

    /// It draws, at every size, filtered and not — including the degenerate
    /// window where the list is taller than the screen.
    #[test]
    fn the_sheet_draws_and_clamps_its_own_scroll() {
        let ctx = egui::Context::default();
        let km = Keymap::default_bindings();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
            let mut help = Help {
                open: true,
                query: String::new(),
                // Further than the list is long.
                scroll: 100_000.0,
                rect: None,
            };
            let clamped = draw(ui.painter(), area, &km, &mut help);
            assert!(clamped < 100_000.0, "scroll was not clamped: {clamped}");
            assert!(clamped > 0.0, "a full list has somewhere to scroll");
            help.query = "crop".to_string();
            help.scroll = clamped;
            // A filter that shrinks the list below one screen scrolls to zero.
            assert_eq!(draw(ui.painter(), area, &km, &mut help), 0.0);
        });
    }

    /// The columns come out of the window: a wide one gets several, and a
    /// window wide enough for the whole list never scrolls.
    #[test]
    fn a_wider_window_buys_columns_rather_than_scroll() {
        let ctx = egui::Context::default();
        let km = Keymap::default_bindings();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let mut widths = Vec::new();
            for w in [900.0, 1440.0, 2200.0] {
                let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(w, 760.0));
                let mut help = Help {
                    open: true,
                    scroll: 100_000.0,
                    ..Default::default()
                };
                let scroll = draw(ui.painter(), area, &km, &mut help);
                widths.push((help.rect.expect("drawn").width(), scroll));
            }
            assert!(
                widths[0].0 < widths[1].0 && widths[1].0 <= widths[2].0,
                "the sheet should widen with the window: {widths:?}"
            );
            assert_eq!(widths[2].1, 0.0, "a wide window fits the list in columns");
        });
    }

    /// …and a filter that leaves a handful of rows collapses back to one
    /// narrow column, rather than spreading three rows over four columns.
    #[test]
    fn a_short_list_is_one_column_however_wide_the_window() {
        let ctx = egui::Context::default();
        let km = Keymap::default_bindings();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(2400.0, 1200.0));
            let mut help = Help {
                open: true,
                query: "crop".to_string(),
                ..Default::default()
            };
            draw(ui.painter(), area, &km, &mut help);
            let narrow = help.rect.expect("drawn").width();
            help.query.clear();
            draw(ui.painter(), area, &km, &mut help);
            assert!(
                narrow < help.rect.expect("drawn").width(),
                "filtered sheet ({narrow}) should be narrower than the full one"
            );
        });
    }

    /// Every title fits its column whole at the app's default window and at
    /// a common larger one: a title the sheet has to trim says less than it
    /// should, so a label too long for a column is reworded instead.
    #[test]
    fn no_title_is_trimmed_at_the_default_window() {
        let ctx = egui::Context::default();
        let km = Keymap::default_bindings();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let painter = ui.painter();
            let s = sections(&km, "");
            for size in [Vec2::new(875.0, 600.0), Vec2::new(1280.0, 800.0)] {
                let area = Rect::from_min_size(egui::pos2(0.0, 0.0), size);
                let l = layout(painter, area, &s);
                let mut trimmed = Vec::new();
                for (lines, _) in &l.columns {
                    for line in lines {
                        let Kind::Row(si, ri) = line.kind else {
                            continue;
                        };
                        let (key, title, _) = &s[si].1[ri];
                        // The same room `elide` is given when it is drawn.
                        let room = l.col_w
                            - text_width_in(painter, key, key_font(FONT - 1.0))
                            - COLUMN_GAP;
                        if text_width(painter, title, FONT) > room {
                            trimmed.push(format!("{key}: {title}"));
                        }
                    }
                }
                assert!(trimmed.is_empty(), "trimmed at {size:?}: {trimmed:#?}");
            }
        });
    }

    /// The flow fills columns evenly and never strands a heading at the foot of
    /// one — and it makes progress even when told a column is a row tall, which
    /// is what stops the height search from spinning.
    #[test]
    fn the_flow_balances_its_columns_and_keeps_headings_with_their_rows() {
        let km = Keymap::default_bindings();
        let s = sections(&km, "");
        let cols = flow(&s, balanced_height(&s, 4, 4000.0));
        assert!(cols.len() <= 4, "{} columns, wanted 4", cols.len());
        let tallest = cols.iter().fold(0.0f32, |m, (_, h)| m.max(*h));
        let shortest = cols.iter().fold(f32::MAX, |m, (_, h)| m.min(*h));
        assert!(
            shortest > tallest * 0.5,
            "columns are lopsided: {shortest} vs {tallest}"
        );
        for (lines, _) in &cols {
            for (i, line) in lines.iter().enumerate() {
                if matches!(line.kind, Kind::Heading(..)) {
                    let under = lines[i + 1..]
                        .iter()
                        .take_while(|l| matches!(l.kind, Kind::Row(..)))
                        .count();
                    assert!(under >= 1, "a heading with nothing under it");
                }
            }
        }
        // A degenerate height still terminates, one row to a column.
        assert!(flow(&s, 1.0).len() >= s.iter().map(|(_, r)| r.len()).sum::<usize>());
    }
}
