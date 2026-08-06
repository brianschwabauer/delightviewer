//! The info bar (§5 `i`, §6 M1): what the file *is*, along the top edge.
//!
//! It was a card pinned to the right of the picture — a two-column key/value
//! table over the one thing the window is for. A quick look is a picture in a
//! small window, and a panel that covers a fifth of it to say "PNG · 1920 ×
//! 1080" is charging the picture for a caption. So the panel became a **bar**:
//! full width, along the top, on the same scrim the transport strip wears
//! along the bottom (flipped, dark at the edge) rather than on a plate of its
//! own. Nothing is covered that was not already chrome.
//!
//! The bar reads left to right as *where am I* → *what is this file* → *what
//! is in it*: position, name, then a gap, then format, dimensions, size and
//! the dates. The dates are the one field with a shorter and a longer answer —
//! "4:21pm" is what anybody wants and "2026-08-05 16:21" is what somebody
//! occasionally needs — so the short one is printed and the long one is a
//! hover away.

use dlv_doc::Meta;
use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Shape, Stroke, StrokeKind, Vec2};

use super::{text_width_in, CARD_EDGE, FONT_SIZE, MARGIN, TEXT, TEXT_DIM};

/// The bar's own height — the strip the text sits in, not the scrim behind it.
pub const HEIGHT: f32 = 36.0;
/// The bar sets its own type rather than taking the overlays' 12 pt body size.
///
/// Those 12 pt are for text on a *card*, read at the distance you lean in to a
/// panel. This is a strip of chrome you take in at a glance from wherever you
/// are sitting, over an arbitrary photograph, and at 12 pt grey it was
/// something you had to decide to read. Bigger and brighter costs nothing —
/// the bar's height was already set by the scrim, not by the type.
const BAR_FONT: f32 = 13.5;
/// The facts on the right. Well above the overlays' `TEXT_DIM`: they are the
/// content of the bar, not a caption on it, and only the separators between
/// them are meant to recede.
const BAR_TEXT: Color32 = Color32::from_rgb(206, 206, 216);
/// The separators, and only the separators.
const BAR_FAINT: Color32 = Color32::from_rgb(120, 120, 132);
/// The one dot between two fields. Named so the glyph-coverage test can check
/// it against the font — see `every_character_the_bar_can_print_has_a_glyph`.
const SEPARATOR: &str = "\u{00B7}";
/// How far the scrim reaches past the bar before it is gone. The transport's
/// is 44 px past a 30 px strip; this is the same ramp, flipped.
const SCRIM_FADE: f32 = 44.0;
/// Between the fields on the right.
const FIELD_GAP: f32 = 16.0;
/// Between the position and the file name.
const NAME_GAP: f32 = 12.0;
/// The name is the one field that can be arbitrarily long; past this it is
/// elided, so the fields on the right never move.
const MAX_NAME: f32 = 340.0;

/// Where the dates were drawn, so the caller can hover them for the raw stamp.
pub type DateHit = Rect;

/// Draw the bar for `meta` across the top of `area`. Returns the rect the
/// dates occupy, when there are any — the one field with a tooltip behind it.
pub fn draw_bar(
    painter: &Painter,
    area: Rect,
    meta: &Meta,
    index: usize,
    total: usize,
) -> Option<DateHit> {
    scrim(painter, area);

    let bar = Rect::from_min_max(
        egui::pos2(area.left(), area.top()),
        egui::pos2(area.right(), area.top() + HEIGHT),
    );
    let mid = bar.center().y;
    let font = FontId::proportional(BAR_FONT);

    // ── Left: where you are, and what it is called ──────────────────────────
    // Unconditional, unlike the bare indicator: with the bar deliberately up,
    // "1 / 1" is the answer to "is there anything either side of this" and
    // leaving it out would make its absence ambiguous with a folder the app
    // has not finished listing.
    let mut x = bar.left() + MARGIN;
    if total > 0 {
        let text = format!("{} / {}", index + 1, total);
        painter.text(
            egui::pos2(x, mid),
            Align2::LEFT_CENTER,
            &text,
            font.clone(),
            BAR_TEXT,
        );
        x += text_width_in(painter, &text, font.clone()) + NAME_GAP;
    }

    // ── Right: what is in it, laid out from the right edge inwards ──────────
    //
    // Right to left because the field that can grow is the *first* one drawn
    // — a longer date must not push the size off the end of the bar.
    let mut fields: Vec<String> = Vec::with_capacity(4);
    fields.push(meta.format.clone());
    if let Some((w, h)) = meta.dimensions {
        fields.push(format!("{w} × {h}"));
    }
    fields.push(dlv_doc::meta::human_size(meta.size_bytes));
    let dates = meta.dates();
    if let Some((friendly, _)) = &dates {
        fields.push(friendly.clone());
    }

    // The name gives way, not the facts. It is the one field that can be
    // arbitrarily long and the only one the eye can reconstruct from an
    // ellipsis — "IMG_20250915_10…" is still recognizably the file you are
    // looking at, where a truncated resolution is a wrong number.
    let fields_w: f32 = fields
        .iter()
        .map(|f| text_width_in(painter, f, font.clone()))
        .sum::<f32>()
        + FIELD_GAP * (fields.len().saturating_sub(1)) as f32;
    let name_room = (bar.right() - MARGIN - fields_w - NAME_GAP - x).min(MAX_NAME);
    painter.text(
        egui::pos2(x, mid),
        Align2::LEFT_CENTER,
        elide(painter, &meta.file_name, &font, name_room),
        font.clone(),
        TEXT,
    );

    let mut right = bar.right() - MARGIN;
    let mut date_rect = None;
    for (i, field) in fields.iter().enumerate().rev() {
        let w = text_width_in(painter, field, font.clone());
        // The last field is the dates when there are any, and it is the only
        // one whose box is worth remembering.
        if dates.is_some() && i + 1 == fields.len() {
            date_rect = Some(Rect::from_min_max(
                egui::pos2(right - w, mid - HEIGHT / 2.0),
                egui::pos2(right, mid + HEIGHT / 2.0),
            ));
        }
        painter.text(
            egui::pos2(right, mid),
            Align2::RIGHT_CENTER,
            field,
            font.clone(),
            BAR_TEXT,
        );
        right -= w;
        if i > 0 {
            // A separator rather than a gap alone: four grey strings in a row
            // read as one sentence, and they are four answers.
            let at = right - FIELD_GAP / 2.0;
            painter.text(
                egui::pos2(at, mid),
                Align2::CENTER_CENTER,
                SEPARATOR,
                font.clone(),
                BAR_FAINT,
            );
            right -= FIELD_GAP;
        }
    }
    date_rect
}

/// The transport's scrim, flipped: opaque at the top edge, gone by the time it
/// reaches the picture. Painted rather than a card, so the bar has no bottom
/// edge to read as a box sitting on the image.
fn scrim(painter: &Painter, area: Rect) {
    let r = Rect::from_min_max(
        egui::pos2(area.left(), area.top()),
        egui::pos2(area.right(), area.top() + HEIGHT + SCRIM_FADE),
    );
    let top = Color32::from_rgba_unmultiplied(0, 0, 0, 179);
    let bottom = Color32::from_rgba_unmultiplied(0, 0, 0, 0);
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(r.left_top(), top);
    mesh.colored_vertex(r.right_top(), top);
    mesh.colored_vertex(r.right_bottom(), bottom);
    mesh.colored_vertex(r.left_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(Shape::mesh(mesh));
}

/// The raw timestamps, as a tooltip under the dates the pointer is on.
///
/// The bar prints "4:21pm" because that is the answer; this is the exact
/// instant, for the one time in fifty somebody needs it.
pub fn draw_date_tooltip(painter: &Painter, anchor: Rect, raw: &str) {
    const PAD: f32 = 7.0;
    const H: f32 = 22.0;
    let font = FontId::proportional(BAR_FONT - 1.0);
    let w = text_width_in(painter, raw, font.clone()) + PAD * 2.0;
    let rect = Rect::from_min_size(
        egui::pos2(
            (anchor.center().x - w / 2.0).min(anchor.right() - w),
            anchor.bottom() + 4.0,
        ),
        Vec2::new(w, H),
    );
    painter.rect_filled(
        rect,
        CornerRadius::same(5),
        Color32::from_rgba_unmultiplied(24, 24, 30, 244),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(5),
        Stroke::new(1.0, CARD_EDGE),
        StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        raw,
        font,
        TEXT,
    );
}

/// Trim `text` with a trailing ellipsis until it fits `max`. Character-wise
/// rather than binary search: the strings here are a few dozen characters and
/// the bar is drawn at most once a frame.
fn elide(painter: &Painter, text: &str, font: &FontId, max: f32) -> String {
    if max <= 0.0 || text_width_in(painter, text, font.clone()) <= max {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let candidate: String = chars.iter().collect::<String>() + ELLIPSIS;
        if text_width_in(painter, &candidate, font.clone()) <= max {
            return candidate;
        }
    }
    ELLIPSIS.to_string()
}

/// Also named for the glyph test — a truncation mark that draws as a tofu box
/// would make every long filename look corrupted.
const ELLIPSIS: &str = "\u{2026}";

/// The one-line status the viewer shows *without* the bar: `3 / 42` position
/// in the directory, drawn top-left.
///
/// Top-left, where the bar's own copy of it goes, so turning `i` on and off
/// does not move the number: it is the same fact in the same place, wearing
/// the bar's scrim or nothing at all.
pub fn draw_position(painter: &Painter, area: Rect, index: usize, total: usize, alpha: f32) {
    if total <= 1 || alpha <= 0.01 {
        return;
    }
    let text = format!("{} / {}", index + 1, total);
    let a = (alpha.clamp(0.0, 1.0) * 255.0) as u8;
    // A shadow under it: this is the one bit of chrome with no plate and no
    // scrim, and a flat grey line vanishes on a bright frame.
    let at = egui::pos2(area.left() + MARGIN, area.top() + MARGIN);
    painter.text(
        at + Vec2::new(0.0, 1.0),
        Align2::LEFT_TOP,
        &text,
        FontId::proportional(BAR_FONT),
        Color32::from_rgba_unmultiplied(0, 0, 0, (alpha.clamp(0.0, 1.0) * 170.0) as u8),
    );
    painter.text(
        at,
        Align2::LEFT_TOP,
        text,
        FontId::proportional(BAR_FONT),
        Color32::from_rgba_unmultiplied(BAR_TEXT.r(), BAR_TEXT.g(), BAR_TEXT.b(), a),
    );
}

/// `page 2 / 3` for a PDF, bottom-left (§6 M3).
///
/// It does not fade: which page you are on is a fact about what is on screen,
/// not an event that just happened, and a document with no page number is a
/// document you have to count your way through.
pub fn draw_page_position(painter: &Painter, area: Rect, page: usize, total: usize) {
    if total <= 1 {
        return;
    }
    painter.text(
        egui::pos2(area.left() + MARGIN, area.bottom() - MARGIN),
        Align2::LEFT_BOTTOM,
        format!("page {} / {}", page + 1, total),
        FontId::proportional(FONT_SIZE),
        TEXT_DIM,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0))
    }

    /// The bar draws, stays inside its own strip, and hands back a dates box
    /// that is on the right-hand end of it.
    #[test]
    fn the_bar_lays_its_fields_out_inside_itself() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let meta = Meta {
                file_name: "a-screenshot-with-a-long-name.png".into(),
                format: "PNG".into(),
                size_bytes: 1024 * 900,
                dimensions: Some((3840, 2160)),
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                created: Some(std::time::SystemTime::UNIX_EPOCH),
                ..Default::default()
            };
            let hit = draw_bar(ui.painter(), area(), &meta, 2, 42).expect("dates");
            assert!(hit.right() <= area().right() - MARGIN + 0.01, "{hit:?}");
            assert!(hit.left() > area().center().x, "dates belong on the right");
            assert!(hit.top() >= area().top() && hit.bottom() <= area().top() + HEIGHT + 0.01);
        });
    }

    /// The name is what gives way in a narrow window; the facts on the right
    /// keep their room, because a truncated resolution is a wrong number where
    /// a truncated name is still a recognizable name.
    #[test]
    fn a_long_name_never_pushes_the_fields_off_the_bar() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let meta = Meta {
                file_name: "an-absurdly-long-file-name-".repeat(8),
                format: "AVIF / HEIF".into(),
                size_bytes: 1024 * 1024 * 12,
                dimensions: Some((7680, 4320)),
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                ..Default::default()
            };
            // Narrow enough that the two groups genuinely compete.
            let narrow = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(560.0, 400.0));
            let hit = draw_bar(ui.painter(), narrow, &meta, 9, 250).expect("dates");
            assert!(hit.left() > narrow.left(), "the dates were pushed off {hit:?}");
            assert!(hit.right() <= narrow.right() - MARGIN + 0.01);
        });
    }

    /// **Every glyph the chrome prints has to exist in the font.**
    ///
    /// egui ships one proportional face and falls back to a tofu box for
    /// anything it does not have — which does not fail, does not warn, and
    /// looks exactly like a bug in the app. `→` between two dates was one:
    /// it only appeared on files whose created and modified times differ, so
    /// it was invisible in every test that had just written the file.
    #[test]
    fn every_character_the_bar_can_print_has_a_glyph() {
        let ctx = egui::Context::default();
        let font = FontId::proportional(BAR_FONT);
        // The font set does not exist until a frame has run.
        let _ = ctx.run_ui(Default::default(), |_| {});
        ctx.fonts_mut(|f| {
            for s in [
                SEPARATOR,
                ELLIPSIS,
                "\u{00D7}", // the × between the dimensions
                "0123456789 / ",
                "abcdefghijklmnopqrstuvwxyz",
                "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
                "Jan Feb Mar Apr May June July Aug Sept Oct Nov Dec",
                // The mark on a modified stamp. This is the whole reason the
                // test exists: it is a symbol chosen *because* the font has
                // it, and a later edit that reaches for a prettier one has to
                // find out here rather than on screen.
                dlv_doc::meta::EDITED_MARK,
            ] {
                for c in s.chars() {
                    assert!(
                        f.has_glyph(&font, c),
                        "no glyph for {c:?} (U+{:04X}) — it will draw as a tofu box",
                        c as u32
                    );
                }
            }
        });
    }

    /// A file with no stat at all still draws — it simply has no dates box.
    #[test]
    fn a_file_with_no_dates_has_no_tooltip_target() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let meta = Meta {
                file_name: "x".into(),
                format: "PNG".into(),
                ..Default::default()
            };
            assert!(draw_bar(ui.painter(), area(), &meta, 0, 1).is_none());
        });
    }
}
