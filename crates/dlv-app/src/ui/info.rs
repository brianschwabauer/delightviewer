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
use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use super::{text_width_in, CARD_EDGE, MARGIN, TEXT};

/// The bar's own height — the strip the text sits in, not the scrim behind it.
pub const HEIGHT: f32 = 36.0;
/// The bar sets its own type rather than taking the overlays' 12 pt body size.
///
/// Those 12 pt are for text on a *card*, read at the distance you lean in to a
/// panel. This is a strip of chrome you take in at a glance from wherever you
/// are sitting, over an arbitrary photograph, and at 12 pt gray it was
/// something you had to decide to read. Bigger and brighter costs nothing —
/// the bar's height was already set by the scrim, not by the type.
const BAR_FONT: f32 = 13.5;
/// The facts on the right. Well above the overlays' `TEXT_DIM`: they are the
/// content of the bar, not a caption on it, and only the separators between
/// them are meant to recede.
const BAR_TEXT: Color32 = Color32::from_rgb(169, 177, 214);
/// The separators, and only the separators.
const BAR_FAINT: Color32 = Color32::from_rgb(115, 122, 162);
/// The one dot between two fields. Named so the glyph-coverage test can check
/// it against the font — see `every_character_the_bar_can_print_has_a_glyph`.
const SEPARATOR: &str = "\u{00B7}";
/// How dark the scrim is under the bar itself. How far it reaches past it, and
/// the shape of the falloff, are the overlays' own ([`super::scrim`]).
const PEAK: f32 = 0.8;
/// Between the fields on the right.
const FIELD_GAP: f32 = 16.0;
/// Between the position and the file name.
const NAME_GAP: f32 = 12.0;
/// The name is the one field that can be arbitrarily long; past this it is
/// elided, so the fields on the right never move.
const MAX_NAME: f32 = 340.0;
/// The room the name keeps whatever the facts want — a mark and a character or
/// two of it. Below this the facts start giving way instead, which is the only
/// case where they do.
const MIN_NAME: f32 = 44.0;

/// Where the dates were drawn, so the caller can hover them for the raw stamp.
pub type DateHit = Rect;

/// What the bar drew, and what it could not fit.
///
/// The bar is a fixed strip of chrome over a window of any width, and the facts
/// it carries are the file's, not the window's: a mesh brings five and a font
/// brings six. In a small window they used to run off the left edge and print
/// over the file name — two grays on one line, both unreadable. Now the bar
/// **truncates**, and says so, and the whole of what it dropped is one hover
/// away, which is the same bargain the dates already struck (§6 M1, revised
/// 2026-08-09).
pub struct Bar {
    /// The strip itself — what the pointer has to be inside for the overflow
    /// panel to open.
    pub rect: Rect,
    /// The dates' box, when there are dates: the one field with a tooltip.
    pub dates: Option<DateHit>,
    /// Every field the bar *wanted* to print, and the whole file name, present
    /// only when what was drawn is not all of it. `None` means the bar fits and
    /// there is nothing behind it to reveal.
    pub overflow: Option<Overflow>,
}

/// The untruncated bar, for the hover panel.
pub struct Overflow {
    pub name: String,
    pub fields: Vec<String>,
}

/// Draw the bar for `meta` across the top of `area`.
pub fn draw_bar(painter: &Painter, area: Rect, meta: &Meta, index: usize, total: usize) -> Bar {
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
    // **A field with nothing in it is not a field.** The bar is drawn from
    // whichever half of the `Meta` has landed, and for a container no magic
    // sniffer names — an A/V file, before its probe's answer arrives — the
    // format is genuinely not known yet. An empty string here would print as a
    // separator with a gap either side of it, which reads as a fact that failed
    // rather than as one that has not been said.
    if !meta.format.is_empty() {
        fields.push(meta.format.clone());
    }
    if let Some(field) = dimension_field(meta) {
        fields.push(field);
    }
    // A model's facts (§6 M11), in the order they are asked about: how big is
    // it, how heavy is the mesh, will it print, and what will it cost in
    // filament. The last one is absent when there is no volume to quote, which
    // is the same silence `rows()` keeps for the same reason.
    if let Some(m) = &meta.model {
        fields.push(m.triangle_field());
        fields.push(m.watertight_field().to_string());
        if let Some(field) = m.volume_field() {
            fields.push(field);
        }
    }
    // A print's facts (§6 M14), the mesh's rule exactly: how big, how it is
    // built, and what it costs. The estimate is absent where the slicer's
    // comments did not carry one.
    if let Some(g) = &meta.gcode {
        fields.push(g.layer_field());
        if let Some(field) = g.estimate_field() {
            fields.push(field);
        }
    }
    // A typeface's facts (§6 M13): what it is called, how much of it there
    // is, and — only for a collection, where it is a fact rather than a
    // formality — how many faces the file holds.
    if let Some(f) = &meta.font {
        fields.push(f.name_field());
        fields.push(f.glyph_field());
        fields.push(f.upem_field());
        if let Some(field) = f.faces_field() {
            fields.push(field);
        }
        // The weight axis, for a variable face — which is what the sheet's
        // waterfall is now *of*, so the bar names the range the picture walks.
        if let Some(field) = f.weight_field() {
            fields.push(field);
        }
    }
    // Same silence as the format, for the same reason: a bar drawn off a
    // `Meta::naming` — the navigation frame, before any read has answered — has
    // no size yet, and "0 B" is a fact that failed rather than one nobody has
    // stated.
    if meta.size_bytes > 0 {
        fields.push(dlv_doc::meta::human_size(meta.size_bytes));
    }
    let dates = meta.dates();
    if let Some((friendly, _)) = &dates {
        fields.push(friendly.clone());
    }

    // Everything the bar wanted to say, kept whole for the hover panel before
    // anything is taken away from it.
    let whole = fields.clone();

    // The name gives way, not the facts. It is the one field that can be
    // arbitrarily long and the only one the eye can reconstruct from an
    // ellipsis — "IMG_20250915_10…" is still recognizably the file you are
    // looking at, where a truncated resolution is a wrong number.
    let width_of = |fields: &[String]| -> f32 {
        fields
            .iter()
            .map(|f| text_width_in(painter, f, font.clone()))
            .sum::<f32>()
            + FIELD_GAP * (fields.len().saturating_sub(1)) as f32
    };

    // …and when even the facts do not fit, they give way **from the left**,
    // whole fields at a time (§6 M13 found this with a `NotoSansCJK-Regular
    // .ttc`: six fields, one of them "65535 glyphs"; a 3D print brings seven).
    // The fields are drawn right to left, so the leftmost is the most general
    // and the one whose loss costs the reader least — and a field is dropped
    // rather than shortened because half a number is a wrong number, which is
    // the same reason the name is the only thing here that gets an ellipsis.
    //
    // What is dropped is replaced by a single mark, so the bar never quietly
    // claims to be the whole story: the mark is what the hover is advertised
    // by, and the panel behind it is the story.
    let room = bar.right() - MARGIN - x - NAME_GAP - MIN_NAME;
    let mut dropped = false;
    if width_of(&fields) > room {
        dropped = true;
        // The mark costs a field's worth of room itself, so it is paid for
        // before the fitting rather than added on top of a bar that just fit.
        let mark_w = text_width_in(painter, ELLIPSIS, font.clone()) + FIELD_GAP;
        while fields.len() > 1 && width_of(&fields) + mark_w > room {
            fields.remove(0);
        }
        // One field that still does not fit: nothing is left to drop, so this
        // is the one place a fact wears an ellipsis of its own.
        if width_of(&fields) + mark_w > room {
            let allowed = room - mark_w;
            fields[0] = elide(painter, &fields[0], &font, allowed);
        }
        fields.insert(0, ELLIPSIS.to_string());
    }
    let fields_w = width_of(&fields);
    let name_room = (bar.right() - MARGIN - fields_w - NAME_GAP - x).min(MAX_NAME);
    let name = elide(painter, &meta.file_name, &font, name_room);
    painter.text(
        egui::pos2(x, mid),
        Align2::LEFT_CENTER,
        &name,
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
            // A separator rather than a gap alone: four gray strings in a row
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
    Bar {
        rect: bar,
        dates: date_rect,
        overflow: (dropped || name != meta.file_name).then(|| Overflow {
            name: meta.file_name.clone(),
            fields: whole,
        }),
    }
}

/// The size field, which on a camera RAW says what it is the size **of**.
///
/// The bar carries no labels — it is four facts in a row, read as a sentence —
/// so a qualification has to ride inside the value or it does not exist. A
/// forty-megapixel RAW whose embedded preview is 1620 × 1080 would otherwise
/// print a small number for a big file, which is a lie a photographer would
/// act on (§6 M10).
fn dimension_field(meta: &Meta) -> Option<String> {
    // A mesh is measured in millimeters in three directions, and it says so in
    // the value for exactly the RAW's reason: "20 × 20 × 20" with no unit on a
    // bar with no labels is a number nobody can act on, and mm is a *decision*
    // for three of the four formats (§6 M11) rather than something read out of
    // the file.
    if let Some(m) = &meta.model {
        return Some(m.size_field());
    }
    if let Some(g) = &meta.gcode {
        return Some(g.size_field());
    }
    let (w, h) = meta.dimensions?;
    Some(if meta.preview_dimensions {
        format!("embedded preview {w} × {h}")
    } else {
        format!("{w} × {h}")
    })
}

/// The transport's scrim, flipped: opaque at the top edge, gone by the time it
/// reaches the picture. Painted rather than a card, so the bar has no bottom
/// edge to read as a box sitting on the image.
fn scrim(painter: &Painter, area: Rect) {
    super::scrim(painter, area, HEIGHT / 4.0, PEAK, true);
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
    painter.text(rect.center(), Align2::CENTER_CENTER, raw, font, TEXT);
}

/// **The whole bar, as a card under it**, for the pointer that went looking for
/// what the ellipsis swallowed.
///
/// One fact per line rather than the bar's one long row: the row is a shape you
/// take in at a glance, and this is the thing you are reading because the glance
/// was not enough. `raw` is the exact timestamp, which the dates' own tooltip
/// would have said — with the panel open it says it here instead, so hovering
/// the bar never opens two cards at once.
pub fn draw_overflow(painter: &Painter, area: Rect, over: &Overflow, raw: Option<&str>) {
    const PAD: f32 = 10.0;
    const ROW: f32 = 19.0;
    let font = FontId::proportional(BAR_FONT);
    let mut rows: Vec<(String, Color32)> = Vec::with_capacity(over.fields.len() + 2);
    rows.push((over.name.clone(), TEXT));
    rows.extend(over.fields.iter().map(|f| (f.clone(), BAR_TEXT)));
    if let Some(raw) = raw {
        rows.push((raw.to_string(), BAR_FAINT));
    }

    let w = rows
        .iter()
        .map(|(t, _)| text_width_in(painter, t, font.clone()))
        .fold(0.0f32, f32::max)
        + PAD * 2.0;
    let w = w.min(area.width() - MARGIN * 2.0);
    let h = ROW * rows.len() as f32 + PAD * 2.0;
    let rect = Rect::from_min_size(
        egui::pos2(area.left() + MARGIN, area.top() + HEIGHT + 4.0),
        Vec2::new(w, h),
    );
    painter.rect_filled(
        rect,
        CornerRadius::same(6),
        Color32::from_rgba_unmultiplied(24, 24, 30, 244),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0, CARD_EDGE),
        StrokeKind::Inside,
    );
    // Clipped rather than elided: the card is already as wide as the window
    // allows, and a second ellipsis inside the thing that exists to undo one
    // would be a joke at the reader's expense.
    let painter = painter.with_clip_rect(rect.shrink(PAD - 2.0));
    for (i, (text, ink)) in rows.iter().enumerate() {
        painter.text(
            egui::pos2(rect.left() + PAD, rect.top() + PAD + ROW * i as f32),
            Align2::LEFT_TOP,
            text,
            font.clone(),
            *ink,
        );
    }
}

/// Trim `text` with a trailing ellipsis until it fits `max`. Character-wise
/// rather than binary search: the strings here are a few dozen characters and
/// the bar is drawn at most once a frame.
fn elide(painter: &Painter, text: &str, font: &FontId, max: f32) -> String {
    // No room at all is a real answer, and the mark is what says so. It used
    // to return the whole name, which drew it *over* the facts — invisible
    // until a file turned up whose name and facts together were wider than the
    // bar, which is exactly what a font's five fields and a
    // `NotoSansCJK-Regular.ttc` are (§6 M13).
    if max <= 0.0 {
        return ELLIPSIS.to_string();
    }
    if text_width_in(painter, text, font.clone()) <= max {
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
    let at = egui::pos2(area.left() + MARGIN, area.top() + MARGIN);
    transient(
        painter,
        at,
        Align2::LEFT_TOP,
        &format!("{} / {}", index + 1, total),
        alpha,
    );
}

/// The other transient number: the live zoom, as `240%`, drawn top-**right**.
///
/// The opposite corner from the position indicator on purpose. The two appear
/// together constantly — arrowing through a folder zoomed in shows both at once
/// — and one slot with two numbers taking turns in it is a slot you have to
/// read before you know which fact you are looking at.
///
/// `top` is its top edge: [`zoom_top`] in its own corner, which drops it
/// below the info bar, since the bar owns the whole top strip while it is up
/// and this is the one fact the bar does not carry itself. The app moves it
/// under the find card while that card holds the corner.
pub fn draw_zoom(painter: &Painter, area: Rect, percent: u32, alpha: f32, top: f32) {
    if alpha <= 0.01 {
        return;
    }
    let at = egui::pos2(area.right() - MARGIN, top);
    transient(
        painter,
        at,
        Align2::RIGHT_TOP,
        &format!("{percent}%"),
        alpha,
    );
}

/// The zoom readout's top edge in its own corner: under the bar when the bar
/// is up.
pub fn zoom_top(area: Rect, under_bar: bool) -> f32 {
    area.top() + MARGIN + if under_bar { HEIGHT } else { 0.0 }
}

/// One transient number, in the bar's type with a shadow under it.
///
/// A shadow rather than a plate: these are the two bits of chrome with no card
/// and no scrim, and a flat gray line vanishes on a bright frame.
fn transient(painter: &Painter, at: egui::Pos2, align: Align2, text: &str, alpha: f32) {
    let alpha = alpha.clamp(0.0, 1.0);
    painter.text(
        at + Vec2::new(0.0, 1.0),
        align,
        text,
        FontId::proportional(BAR_FONT),
        Color32::from_rgba_unmultiplied(0, 0, 0, (alpha * 170.0) as u8),
    );
    painter.text(
        at,
        align,
        text,
        FontId::proportional(BAR_FONT),
        Color32::from_rgba_unmultiplied(
            BAR_TEXT.r(),
            BAR_TEXT.g(),
            BAR_TEXT.b(),
            (alpha * 255.0) as u8,
        ),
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
            let hit = draw_bar(ui.painter(), area(), &meta, 2, 42)
                .dates
                .expect("dates");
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
            let hit = draw_bar(ui.painter(), narrow, &meta, 9, 250)
                .dates
                .expect("dates");
            assert!(
                hit.left() > narrow.left(),
                "the dates were pushed off {hit:?}"
            );
            assert!(hit.right() <= narrow.right() - MARGIN + 0.01);
        });
    }

    /// A window too small for the facts drops them from the left, marks that it
    /// did, and hands the whole set back for the hover panel — rather than
    /// running the grays off the edge and over the file name.
    #[test]
    fn a_narrow_window_truncates_and_keeps_the_whole_bar_for_the_hover() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let meta = Meta {
                file_name: "benchy-hull-v3-repaired.3mf".into(),
                format: "3MF".into(),
                size_bytes: 1024 * 1024 * 3,
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                model: Some(dlv_doc::meta::ModelFacts {
                    size_mm: (120.0, 80.4, 45.3),
                    triangles: 412_480,
                    watertight: true,
                    volume_cm3: Some(31.7),
                    pla_grams: Some(39.3),
                    petg_grams: Some(40.2),
                    unit_assumed: true,
                }),
                ..Default::default()
            };
            // Six fields in a phone-sized window: they cannot all fit.
            let tiny = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(420.0, 300.0));
            let bar = draw_bar(ui.painter(), tiny, &meta, 3, 12);
            let over = bar.overflow.expect("it did not all fit");
            assert_eq!(over.name, meta.file_name);
            assert!(
                over.fields.len() >= 5,
                "the panel gets everything: {:?}",
                over.fields
            );
            let dates = bar.dates.expect("dates");
            assert!(dates.left() > tiny.left(), "the dates were pushed off");

            // …and a window with room for all of it has nothing to reveal, so
            // the hover stays the dates' own and no mark is printed.
            let wide = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1600.0, 900.0));
            let bar = draw_bar(ui.painter(), wide, &meta, 3, 12);
            assert!(bar.overflow.is_none(), "1600 pt fits six fields and a name");

            // The panel draws, with the raw stamp standing in for the dates'
            // own tooltip.
            let over = draw_bar(ui.painter(), tiny, &meta, 3, 12)
                .overflow
                .expect("overflow");
            draw_overflow(ui.painter(), tiny, &over, Some("2026-08-05 16:21"));
        });
    }

    /// A camera RAW's number goes out saying what it is a number of (§6 M10).
    /// The bar has no labels — it is four facts in a row — so the label has to
    /// ride inside the value or it does not exist.
    #[test]
    fn a_raws_dimensions_say_they_are_the_previews() {
        let raw = Meta {
            file_name: "IMG_0042.CR3".into(),
            format: "CR3 RAW".into(),
            dimensions: Some((1620, 1080)),
            preview_dimensions: true,
            ..Default::default()
        };
        assert_eq!(
            dimension_field(&raw).as_deref(),
            Some("embedded preview 1620 × 1080")
        );

        // Everything else is the bare pair it has always been.
        let jpeg = Meta {
            dimensions: Some((4000, 3000)),
            ..Default::default()
        };
        assert_eq!(dimension_field(&jpeg).as_deref(), Some("4000 × 3000"));
        assert_eq!(dimension_field(&Meta::default()), None);

        // The bar still lays out with the longer string in it.
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let meta = Meta {
                size_bytes: 1024 * 1024 * 32,
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                ..raw.clone()
            };
            let hit = draw_bar(ui.painter(), area(), &meta, 0, 1)
                .dates
                .expect("dates");
            assert!(hit.right() <= area().right() - MARGIN + 0.01, "{hit:?}");
        });
    }

    /// **The navigation frame, before anything has been read** (2026-08-10): a
    /// `Meta::naming` carries a name and nothing else, and the bar draws from it
    /// rather than standing down — the blank strip on every arrow key was the
    /// flash, and even a cache hit is a frame late.
    ///
    /// What it must *not* do is invent the missing facts. A size of nothing is
    /// nobody having said what the size is, so the fields list is genuinely
    /// empty and the name has the whole strip until the read answers.
    #[test]
    fn a_bar_with_only_a_name_draws_the_name_and_claims_nothing_else() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let name = "an-absurdly-long-file-name-".repeat(8) + ".png";
            let meta = Meta::naming(&std::path::PathBuf::from("/photos").join(&name));
            assert_eq!(meta.file_name, name);
            let bar = draw_bar(ui.painter(), area(), &meta, 3, 12);
            assert!(bar.dates.is_none(), "no date, so nothing to hover");
            // Long enough to be elided, which is what puts the whole story in
            // the hover panel — and the whole story here is the name alone.
            let over = bar.overflow.expect("the name was cut, so there is a panel");
            assert_eq!(over.name, meta.file_name);
            assert!(
                over.fields.is_empty(),
                "a bar with no facts printed some: {:?}",
                over.fields
            );
        });
    }

    /// The two transient numbers draw at every stage of their fade, in both of
    /// the zoom readout's positions — the smoke test for a painter that has no
    /// plate to lay out and so nothing else to catch a bad call.
    #[test]
    fn the_transient_numbers_draw_through_their_fade() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            for alpha in [0.0, 0.01, 0.5, 1.0, 2.0] {
                draw_position(ui.painter(), area(), 2, 42, alpha);
                for under_bar in [false, true] {
                    draw_zoom(
                        ui.painter(),
                        area(),
                        240,
                        alpha,
                        zoom_top(area(), under_bar),
                    );
                }
            }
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
                // The zoom readout's own sign — `240%`.
                "%",
                "abcdefghijklmnopqrstuvwxyz",
                "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
                "Jan Feb Mar Apr May June July Aug Sept Oct Nov Dec",
                // The mark on a modified stamp. This is the whole reason the
                // test exists: it is a symbol chosen *because* the font has
                // it, and a later edit that reaches for a prettier one has to
                // find out here rather than on screen.
                dlv_doc::meta::EDITED_MARK,
                // A model's own vocabulary (§6 M11): the cubed sign in
                // "8.0 cm³" and the thin space grouping "12 480 triangles".
                "\u{00B3}\u{2009}",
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

    /// §6 M11: a model's dimension field is three numbers and a unit, and the
    /// mesh facts follow it as their own fields.
    #[test]
    fn a_models_bar_says_millimeters_and_grams() {
        let mut meta = Meta::default();
        assert_eq!(dimension_field(&meta), None);
        meta.dimensions = Some((800, 600));
        assert_eq!(dimension_field(&meta).as_deref(), Some("800 × 600"));
        // The model's three numbers win over any pixel size that got set:
        // there is no pixel size a mesh could honestly report.
        meta.model = Some(dlv_doc::meta::ModelFacts {
            size_mm: (120.0, 80.4, 45.3),
            triangles: 12_480,
            watertight: true,
            volume_cm3: Some(31.7),
            pla_grams: Some(39.3),
            petg_grams: Some(40.2),
            unit_assumed: true,
        });
        assert_eq!(
            dimension_field(&meta).as_deref(),
            Some("120 × 80.4 × 45.3 mm")
        );
        let facts = meta.model.expect("facts");
        assert_eq!(facts.triangle_field(), "12\u{2009}480 triangles");
        assert_eq!(
            facts.volume_field().as_deref(),
            Some("31.7 cm³ · 39.3 g PLA")
        );

        // …and it draws, which is what the glyph test above is protecting.
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = ui.max_rect();
            draw_bar(ui.painter(), area, &meta, 0, 1);
        });
    }

    /// §6 M13: a font has no dimensions to print — the specimen sheet's size
    /// is the app's, not the file's — so the bar says what a typeface is
    /// instead, and a collection's face count only when there is more than one.
    #[test]
    fn a_fonts_bar_names_the_face_instead_of_a_size() {
        let mut meta = Meta {
            font: Some(dlv_doc::vector::font::FontFacts {
                family: "Caveat".into(),
                style: "Regular".into(),
                glyphs: 254,
                units_per_em: 1000,
                faces: 1,
                variable: false,
                weight_axis: None,
            }),
            ..Meta::default()
        };
        assert_eq!(
            dimension_field(&meta),
            None,
            "a sheet is not a picture's size"
        );
        let facts = meta.font.clone().expect("facts");
        assert_eq!(facts.name_field(), "Caveat Regular");
        assert_eq!(facts.glyph_field(), "254 glyphs");
        assert_eq!(facts.upem_field(), "1000 units/em");
        assert_eq!(facts.faces_field(), None, "one face is not worth a field");
        assert_eq!(facts.weight_field(), None, "a static face has no axis");
        // A variable one wears the axis its waterfall walks (the review's
        // second item), which is a sixth field and gives way like the rest.
        let mut variable = facts.clone();
        variable.variable = true;
        variable.weight_axis = Some((400.0, 700.0));
        assert_eq!(variable.weight_field().as_deref(), Some("wght 400–700"));

        // The five fields plus a long name is what first pushed the name into
        // the facts: it must give way to a mark rather than draw over them.
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let font = FontId::proportional(BAR_FONT);
            assert_eq!(
                elide(ui.painter(), "NotoSansCJK-Regular.ttc", &font, -20.0),
                ELLIPSIS
            );
        });

        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = ui.max_rect();
            draw_bar(ui.painter(), area, &meta, 0, 1);
        });

        // A collection says how many faces it kept out of sight (§6 M13 shows
        // the first one).
        if let Some(f) = &mut meta.font {
            f.faces = 6;
        }
        assert_eq!(
            meta.font.expect("facts").faces_field().as_deref(),
            Some("6 faces")
        );
    }

    /// **The cheap half is a whole bar.** Name, position, format, size and the
    /// dates, with no dimensions and no EXIF — which is what is on screen for
    /// the frame or two before the decode lands, and used to be a blank strip.
    #[test]
    fn the_bar_draws_from_the_cheap_half_alone() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let cheap = Meta {
                file_name: "IMG_0042.CR3".into(),
                format: "CR3 RAW".into(),
                size_bytes: 1024 * 1024 * 58,
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                created: Some(std::time::SystemTime::UNIX_EPOCH),
                ..Default::default()
            };
            let bar = draw_bar(ui.painter(), area(), &cheap, 2, 42);
            assert!(bar.dates.is_some(), "the dates are a stat");
            assert!(bar.overflow.is_none(), "four fields fit in 875 pt");

            // A container nothing has named yet prints one field fewer rather
            // than an empty one with a separator hanging off it.
            let unnamed = Meta {
                file_name: "clip.mkv".into(),
                size_bytes: 1024 * 1024,
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                ..Default::default()
            };
            let narrow = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(260.0, 200.0));
            let over = draw_bar(ui.painter(), narrow, &unnamed, 0, 1).overflow;
            if let Some(over) = over {
                assert!(
                    over.fields.iter().all(|f| !f.is_empty()),
                    "{:?}",
                    over.fields
                );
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
            assert!(draw_bar(ui.painter(), area(), &meta, 0, 1).dates.is_none());
        });
    }
}
