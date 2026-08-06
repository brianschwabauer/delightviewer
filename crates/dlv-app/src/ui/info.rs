//! The info panel (§5 `i`, §6 M1): dimensions, file size, dates, format and an
//! EXIF summary when the file carries one.
//!
//! It is a card pinned to the right edge rather than an egui `SidePanel` — see
//! `ui/mod.rs` for why. Layout is by hand because the content is a two-column
//! key/value table whose key column must be as wide as its widest key and not
//! one pixel wider.

use dlv_doc::Meta;
use egui::{Align2, Color32, FontId, Painter, Rect, Vec2};

use super::{card, text_width, CARD_PADDING, FONT_SIZE, LINE_HEIGHT, MARGIN, TEXT, TEXT_DIM};

/// Gap between the key and value columns.
const COLUMN_GAP: f32 = 18.0;
/// The panel never grows past this, however chatty a lens name is.
const MAX_WIDTH: f32 = 340.0;
/// Height of the file-name header, which sits above the rows.
const HEADER_HEIGHT: f32 = 26.0;

/// Draw the panel for `meta` inside `area` (the whole window). Returns the rect
/// it occupied, so the caller knows what is covered.
pub fn draw(painter: &Painter, area: Rect, meta: &Meta) -> Rect {
    let rows = meta.rows();
    let font = FontId::proportional(FONT_SIZE);
    let header_font = FontId::proportional(13.0);

    let key_width = rows
        .iter()
        .map(|(k, _)| text_width(painter, k, FONT_SIZE))
        .fold(0.0f32, f32::max);
    let value_width = rows
        .iter()
        .map(|(_, v)| text_width(painter, v, FONT_SIZE))
        .fold(0.0f32, f32::max);
    let header_width = text_width(painter, &meta.file_name, 13.0);

    let content_width = (key_width + COLUMN_GAP + value_width)
        .max(header_width)
        .min(MAX_WIDTH);
    let width = content_width + CARD_PADDING * 2.0;
    let height =
        HEADER_HEIGHT + rows.len() as f32 * LINE_HEIGHT + CARD_PADDING * 2.0;

    // Pinned to the right, vertically centred, and never taller than the window.
    let height = height.min(area.height() - MARGIN * 2.0);
    let rect = Rect::from_min_size(
        egui::pos2(
            area.right() - MARGIN - width,
            area.center().y - height / 2.0,
        ),
        Vec2::new(width, height),
    );
    card(painter, rect);

    let left = rect.left() + CARD_PADDING;
    let mut y = rect.top() + CARD_PADDING;

    // The file name reads as the panel's title; ellipsize rather than wrap so
    // the two-column table below always starts at the same place.
    painter.text(
        egui::pos2(left, y),
        Align2::LEFT_TOP,
        elide(painter, &meta.file_name, 13.0, content_width),
        header_font,
        TEXT,
    );
    y += HEADER_HEIGHT;

    for (key, value) in &rows {
        painter.text(
            egui::pos2(left, y),
            Align2::LEFT_TOP,
            key,
            font.clone(),
            TEXT_DIM,
        );
        painter.text(
            egui::pos2(rect.right() - CARD_PADDING, y),
            Align2::RIGHT_TOP,
            elide(painter, value, FONT_SIZE, content_width - key_width - COLUMN_GAP),
            font.clone(),
            TEXT,
        );
        y += LINE_HEIGHT;
        if y > rect.bottom() - CARD_PADDING {
            break;
        }
    }
    rect
}

/// Trim `text` with a trailing ellipsis until it fits `max`. Character-wise
/// rather than binary search: the strings here are a few dozen characters and
/// the panel is drawn at most once a frame.
fn elide(painter: &Painter, text: &str, size: f32, max: f32) -> String {
    if max <= 0.0 || text_width(painter, text, size) <= max {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let candidate: String = chars.iter().collect::<String>() + "…";
        if text_width(painter, &candidate, size) <= max {
            return candidate;
        }
    }
    "…".to_string()
}

/// The one-line status the viewer shows without the panel: `3 / 42` position in
/// the directory, drawn bottom-left. Cheap enough to always be there, and it is
/// the answer to "how far through this folder am I".
pub fn draw_position(painter: &Painter, area: Rect, index: usize, total: usize, alpha: f32) {
    if total <= 1 || alpha <= 0.01 {
        return;
    }
    let text = format!("{} / {}", index + 1, total);
    let a = (alpha.clamp(0.0, 1.0) * 255.0) as u8;
    painter.text(
        egui::pos2(area.left() + MARGIN, area.bottom() - MARGIN),
        Align2::LEFT_BOTTOM,
        text,
        FontId::proportional(FONT_SIZE),
        Color32::from_rgba_unmultiplied(TEXT_DIM.r(), TEXT_DIM.g(), TEXT_DIM.b(), a),
    );
}

/// `page 2 / 3` for a PDF, immediately above the sibling indicator (§6 M3).
///
/// It does not fade: which page you are on is a fact about what is on screen,
/// not an event that just happened, and a document with no page number is a
/// document you have to count your way through.
pub fn draw_page_position(painter: &Painter, area: Rect, page: usize, total: usize) {
    if total <= 1 {
        return;
    }
    painter.text(
        egui::pos2(area.left() + MARGIN, area.bottom() - MARGIN - LINE_HEIGHT),
        Align2::LEFT_BOTTOM,
        format!("page {} / {}", page + 1, total),
        FontId::proportional(FONT_SIZE),
        TEXT_DIM,
    );
}
