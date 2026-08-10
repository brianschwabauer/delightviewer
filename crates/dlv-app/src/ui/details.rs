//! The expanded info panel (`I`, §6 M1 revised 2026-08-10): everything
//! [`Meta::rows`] knows, as a two-column table on a card.
//!
//! The info bar is one line read left to right, and it earns that by dropping
//! things: it has no labels, it truncates from the left in a narrow window, and
//! the nine EXIF fields a photograph carries have never been on it at all. Those
//! fields were computed, formatted and thrown away — `Meta::rows()` existed and
//! nothing but a test ever called it.
//!
//! So this is the other length of the same question. A **label column and a
//! value column**, because a table of nine camera settings with no labels is
//! nine numbers, and the whole reason to open this rather than glance at the bar
//! is that you want to know which is which.
//!
//! **On the right, vertically centred.** The bar owns the top strip, the
//! transport owns the bottom one, the zoom readout sits under the bar on the
//! right and the position number under it on the left — so the two things this
//! could fight with are chrome at the top and chrome at the bottom, and the
//! middle of one side is the one place that is neither. It is also where the
//! original info *card* lived before it became a bar, which is the shape a
//! reader already has for "the long answer".

use dlv_doc::Meta;
use egui::{Align2, FontId, Painter, Rect, Vec2};

use super::{card, text_width_in, CARD_PADDING, MARGIN, TEXT, TEXT_DIM};

/// Body size — the overlays' card text, which is what this is.
const FONT: f32 = 12.5;
const ROW: f32 = 19.0;
/// The heading is the file name, and it is the one line here that is a *name*
/// rather than a fact, so it is a size larger and the air under it says so.
const TITLE: f32 = 14.0;
const TITLE_GAP: f32 = 12.0;
/// Between the label column and the value column. Wide enough that the eye
/// never has to ask which value belongs to which label — there is no rule
/// between them, so the gap is the only thing saying so.
const COLUMN_GAP: f32 = 22.0;
/// A label column past this is a label nobody is reading — the long ones
/// ("Dimensions (mm assumed)", "Layer height (measured)") get an ellipsis
/// instead, because their *value* is the thing being looked up.
const MAX_LABEL: f32 = 190.0;
/// …and values, which on a lens name can be sixty characters.
const MAX_VALUE: f32 = 300.0;

/// Where the panel drew, so a click on it can be told from a click on the
/// picture behind it.
pub type Hit = Rect;

/// Draw the panel for `meta` on the right of `area`. `None` when there is no
/// file to describe — a blank window gets no empty card.
pub fn draw(painter: &Painter, area: Rect, meta: &Meta) -> Option<Hit> {
    if meta.file_name.is_empty() {
        return None;
    }
    let rows = meta.rows();
    // Only rows with content, which is `rows()`'s own rule — it drops an empty
    // value rather than printing a label with nothing after it. This is the
    // second half of that promise: a *format* nothing has named yet is a blank
    // first row, and the bar has the same silence.
    let rows: Vec<(String, String)> = rows
        .into_iter()
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect();
    if rows.is_empty() {
        return None;
    }

    let body = FontId::proportional(FONT);
    let title = FontId::proportional(TITLE);
    let label_w = rows
        .iter()
        .map(|(k, _)| text_width_in(painter, k, body.clone()))
        .fold(0.0f32, f32::max)
        .min(MAX_LABEL);
    let value_w = rows
        .iter()
        .map(|(_, v)| text_width_in(painter, v, body.clone()))
        .fold(0.0f32, f32::max)
        .min(MAX_VALUE);
    let title_w = text_width_in(painter, &meta.file_name, title.clone());

    let inner = (label_w + COLUMN_GAP + value_w).max(title_w);
    let width = (inner + CARD_PADDING * 2.0).min(area.width() - MARGIN * 2.0);
    let height = (TITLE + TITLE_GAP + ROW * rows.len() as f32 + CARD_PADDING * 2.0)
        .min(area.height() - MARGIN * 2.0);

    let rect = Rect::from_min_size(
        egui::pos2(
            area.right() - MARGIN - width,
            (area.center().y - height / 2.0).max(area.top() + MARGIN),
        ),
        Vec2::new(width, height),
    );
    card(painter, rect);

    // Clipped rather than elided at the bottom: the card is already as tall as
    // the window allows, and a folder of 8K RAWs in a 400 px window is the one
    // case where there is genuinely no room for the answer.
    let painter = painter.with_clip_rect(rect.shrink(CARD_PADDING - 2.0));
    let left = rect.left() + CARD_PADDING;
    painter.text(
        egui::pos2(left, rect.top() + CARD_PADDING),
        Align2::LEFT_TOP,
        elide(&painter, &meta.file_name, &title, inner),
        title.clone(),
        TEXT,
    );
    let mut y = rect.top() + CARD_PADDING + TITLE + TITLE_GAP;
    for (key, value) in &rows {
        // The label recedes and the value does not: the labels are what you
        // scan down and the values are what you came for, and two columns at
        // the same weight read as a paragraph in two pieces.
        painter.text(
            egui::pos2(left, y),
            Align2::LEFT_TOP,
            elide(&painter, key, &body, label_w),
            body.clone(),
            TEXT_DIM,
        );
        painter.text(
            egui::pos2(left + label_w + COLUMN_GAP, y),
            Align2::LEFT_TOP,
            elide(&painter, value, &body, value_w),
            body.clone(),
            TEXT,
        );
        y += ROW;
    }
    Some(rect)
}

/// Trim with a trailing ellipsis until it fits. The bar's own [`super::info`]
/// rule, and the same few-dozen-character strings, so the same character-wise
/// walk.
fn elide(painter: &Painter, text: &str, font: &FontId, max: f32) -> String {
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

const ELLIPSIS: &str = "\u{2026}";

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0))
    }

    fn photograph() -> Meta {
        Meta {
            file_name: "IMG_20250915_162143.CR3".into(),
            format: "CR3 RAW".into(),
            size_bytes: 1024 * 1024 * 58,
            dimensions: Some((1620, 1080)),
            preview_dimensions: true,
            modified: Some(std::time::SystemTime::UNIX_EPOCH),
            created: Some(std::time::SystemTime::UNIX_EPOCH),
            exif: vec![
                ("Camera".into(), "Canon".into()),
                ("Model".into(), "Canon EOS R6 Mark II".into()),
                ("Lens".into(), "RF24-105mm F4 L IS USM".into()),
                ("Aperture".into(), "f/4".into()),
                ("Shutter".into(), "1/250".into()),
                ("ISO".into(), "800".into()),
                ("Focal length".into(), "50 mm".into()),
            ],
            rich: true,
            ..Default::default()
        }
    }

    /// The panel draws on the right, inside the window, and clear of the strip
    /// the info bar owns — the two coexist, which is the whole point of `I`
    /// being its own key rather than a second state of `i`.
    #[test]
    fn the_panel_sits_on_the_right_and_clear_of_the_bar() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let rect = draw(ui.painter(), area(), &photograph()).expect("a card");
            assert!(rect.right() <= area().right() - MARGIN + 0.01, "{rect:?}");
            assert!(rect.left() > area().center().x, "{rect:?}");
            assert!(rect.top() >= area().top() + MARGIN - 0.01, "{rect:?}");
            assert!(rect.bottom() <= area().bottom() - MARGIN + 0.01, "{rect:?}");
            assert!(
                rect.top() >= super::super::info::HEIGHT,
                "a 600 pt window has room for the bar above it: {rect:?}"
            );
        });
    }

    /// **The EXIF is the reason it exists.** Every field the summary found gets
    /// a labelled row — which is what the bar has never been able to say.
    #[test]
    fn every_exif_field_gets_a_labelled_row() {
        let meta = photograph();
        let rows = meta.rows();
        for label in [
            "Camera",
            "Model",
            "Lens",
            "Aperture",
            "Shutter",
            "ISO",
            "Focal length",
        ] {
            assert!(rows.iter().any(|(k, _)| k == label), "no {label} row");
        }
        // …and the RAW's caveat comes through in the label, as it does on the
        // bar: the number is the preview's, and saying so is not optional.
        assert!(rows.iter().any(|(k, _)| k == "Embedded preview"));
        assert!(rows.iter().all(|(_, v)| !v.is_empty()));
    }

    /// A window with no room for it still draws something, and a file with
    /// nothing to say draws nothing at all rather than an empty card.
    #[test]
    fn a_tiny_window_clips_and_an_empty_file_draws_no_card() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let tiny = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(320.0, 240.0));
            let rect = draw(ui.painter(), tiny, &photograph()).expect("a card");
            assert!(
                rect.width() <= tiny.width() - MARGIN * 2.0 + 0.01,
                "{rect:?}"
            );
            assert!(
                rect.height() <= tiny.height() - MARGIN * 2.0 + 0.01,
                "{rect:?}"
            );

            // The cheap half alone is a real panel — the format, the size and a
            // date, with no blank rows and no waiting for the EXIF.
            let cheap = Meta {
                file_name: "shot.jpg".into(),
                format: "JPEG".into(),
                size_bytes: 4096,
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                ..Default::default()
            };
            assert!(draw(ui.painter(), area(), &cheap).is_some());

            // No file at all: no card. And a format nothing has named yet is
            // a row that is simply absent rather than a blank one.
            assert!(draw(ui.painter(), area(), &Meta::default()).is_none());
            let unnamed = Meta {
                file_name: "clip.mkv".into(),
                size_bytes: 4096,
                ..Default::default()
            };
            assert!(!unnamed.rows().iter().any(|(k, _)| k == "Format"));
            assert!(draw(ui.painter(), area(), &unnamed).is_some());
        });
    }
}
