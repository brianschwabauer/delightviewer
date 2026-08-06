//! The keymap help overlay (§5 `?`).
//!
//! Generated from the command table and the live keymap, so a rebind in
//! `keymap.toml` shows up here and the help can never describe keys the app
//! does not have.
//!
//! **One scrolling column, not four static ones.** M1 split the list in half
//! and M4 grew it past the bottom of an 875×600 window; the answer since then
//! has been to add columns, which buys room by making the type smaller and the
//! eye jump. A list this long is a thing you *search*, so it is a list you can
//! scroll and a field you can type into: every keystroke filters, fuzzily, and
//! the rows that survive are the ones that matched. Typing "cro" finds the crop
//! tool and the crop nudges; typing "esc" finds the key rather than the word.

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
/// The filter field, and the air under it before the list starts.
const FIELD_H: f32 = 30.0;
const FIELD_GAP: f32 = 12.0;
/// Inside the field, from its edge to its text.
const FIELD_PAD: f32 = 10.0;
const FOOTER_H: f32 = 24.0;
const MAX_WIDTH: f32 = 620.0;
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
        // separately buries the rest of edit mode under a column of colours.
        let (key, title) = if cmd.name().starts_with("color-") {
            if palette_shown {
                continue;
            }
            palette_shown = true;
            ("1 – 9".to_string(), "Colour palette")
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

/// Draw the sheet. Returns the scroll offset it actually used, clamped to the
/// content — the caller stores it back, so a list that shrank under the filter
/// cannot leave the view parked past its own end.
pub fn draw(painter: &Painter, area: Rect, keymap: &Keymap, help: &mut Help) -> f32 {
    let sections = sections(keymap, &help.query);

    let content_h: f32 = sections
        .iter()
        .map(|(_, rows)| HEADING_ROW + rows.len() as f32 * ROW + 8.0)
        .sum();
    let mut width: f32 = 320.0;
    for (_, rows) in &sections {
        for (key, title, _) in rows {
            width = width.max(
                text_width_in(painter, key, key_font(FONT - 1.0))
                    + COLUMN_GAP
                    + text_width(painter, title, FONT),
            );
        }
    }
    let width = (width + CARD_PADDING * 2.0)
        .min(MAX_WIDTH)
        .min(area.width() - OUTER_MARGIN * 2.0);
    let chrome = CARD_PADDING + FIELD_H + FIELD_GAP + FOOTER_H;
    let height = (content_h + chrome).min(area.height() - OUTER_MARGIN * 2.0);
    let rect = Rect::from_center_size(area.center(), Vec2::new(width, height));
    help.rect = Some(rect);

    // A scrim. This is modal — it takes the whole keyboard while it is up — and
    // the picture behind it is not what the eye should be working on.
    painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
    // …and an opaque plate under the usual card. Every other overlay is a
    // near-opaque wash over the picture, which is right for something you
    // glance at; this is a page of small type you *read*, and 7 % of a
    // saturated photograph coming through it is 7 % too much.
    painter.rect_filled(rect, egui::CornerRadius::same(super::CARD_ROUNDING), Color32::from_rgb(16, 16, 20));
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
    painter.rect_filled(field, egui::CornerRadius::same(6), Color32::from_rgb(28, 28, 34));
    painter.rect_stroke(
        field,
        egui::CornerRadius::same(6),
        egui::Stroke::new(1.0, Color32::from_rgb(52, 52, 62)),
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
            if showing == 0 { super::DANGER } else { TEXT_DIM },
        );
    }

    // ── The list, clipped to its own window and scrolled ────────────────────
    let view = Rect::from_min_max(
        egui::pos2(rect.left() + CARD_PADDING, field.bottom() + FIELD_GAP),
        egui::pos2(rect.right() - CARD_PADDING, rect.bottom() - FOOTER_H),
    );
    let scroll = help.scroll.clamp(0.0, (content_h - view.height()).max(0.0));
    let list = painter.with_clip_rect(view);
    let mut y = view.top() - scroll;
    for (cat, rows) in &sections {
        // Skipping what is entirely above or below the window is not an
        // optimization here so much as it is what keeps the headings from
        // painting over the field they scroll under.
        if y > view.bottom() {
            break;
        }
        list.text(
            egui::pos2(view.left(), y),
            Align2::LEFT_TOP,
            cat.label(),
            FontId::proportional(FONT),
            super::ACCENT,
        );
        y += HEADING_ROW;
        for (key, title, _) in rows {
            if y > view.bottom() {
                break;
            }
            if y + ROW >= view.top() {
                list.text(
                    egui::pos2(view.left(), y),
                    Align2::LEFT_TOP,
                    key,
                    key_font(FONT - 1.0),
                    TEXT,
                );
                list.text(
                    egui::pos2(view.right(), y),
                    Align2::RIGHT_TOP,
                    title,
                    FontId::proportional(FONT),
                    TEXT_DIM,
                );
            }
            y += ROW;
        }
        y += 8.0;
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
            Color32::from_rgb(72, 72, 84),
        );
    }

    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 8.0),
        Align2::CENTER_BOTTOM,
        "Esc or a click outside closes · type to filter · ⏶ ⏷ or the wheel scrolls",
        FontId::proportional(11.0),
        Color32::from_rgb(96, 96, 108),
    );
    scroll
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert!(help.on_sheet(area.center()), "the centre is the sheet");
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
}
