//! The keymap help overlay (§5 `?`).
//!
//! Generated from the command table and the live keymap, so a rebind in
//! `keymap.toml` shows up here and the help can never describe keys the app
//! does not have.

use egui::{Align2, Color32, FontId, Painter, Rect, Vec2};

use crate::command::{Category, Command};
use crate::keymap::Keymap;

use super::{card, text_width, CARD_PADDING, MARGIN, TEXT, TEXT_DIM};

const FONT: f32 = 11.5;
const ROW: f32 = 16.0;
const HEADING_ROW: f32 = 24.0;
const COLUMN_GAP: f32 = 22.0;
const COLUMN_SPACING: f32 = 28.0;

/// Draw the help card, centred, in as many columns as it takes to fit.
pub fn draw(painter: &Painter, area: Rect, keymap: &Keymap) {
    // Only categories with something bound, in the order the enum declares
    // them, so the layout is stable between runs.
    let mut sections: Vec<(Category, Vec<(String, &'static str)>)> = Vec::new();
    let mut palette_shown = false;
    for &cmd in Command::ALL {
        let Some(binding) = keymap.binding_label(cmd) else {
            continue;
        };
        // The nine palette keys are one fact, not nine: listing them
        // separately buries the rest of edit mode under a column of colours.
        let row = if cmd.name().starts_with("color-") {
            if palette_shown {
                continue;
            }
            palette_shown = true;
            ("1 – 9".to_string(), "Colour palette")
        } else {
            (binding, cmd.title())
        };
        let cat = cmd.category();
        match sections.iter_mut().find(|(c, _)| *c == cat) {
            Some((_, rows)) => rows.push(row),
            None => sections.push((cat, vec![row])),
        }
    }

    // As many columns as it takes: pack sections greedily until the next one
    // would run off the bottom of the window, then start another. M1 split the
    // list in half, which was right for twenty bindings and clipped the last
    // ten the moment M4 added edit mode — the height of the *window* is what
    // decides, not the length of the list.
    let section_height =
        |rows: &[(String, &'static str)]| HEADING_ROW + rows.len() as f32 * ROW + 6.0;
    let available = (area.height() - MARGIN * 2.0 - CARD_PADDING * 2.0 - 30.0).max(ROW * 4.0);
    let mut columns: Vec<Vec<usize>> = vec![Vec::new()];
    let mut used = 0.0f32;
    for (i, (_, rows)) in sections.iter().enumerate() {
        let h = section_height(rows);
        let column = columns.len() - 1;
        if used + h > available && !columns[column].is_empty() {
            columns.push(Vec::new());
            used = 0.0;
        }
        let last = columns.len() - 1;
        columns[last].push(i);
        used += h;
    }

    let column_size = |idx: &[usize]| -> (f32, f32) {
        let mut w: f32 = 0.0;
        let mut h: f32 = 0.0;
        for &i in idx {
            let (_, rows) = &sections[i];
            h += HEADING_ROW + rows.len() as f32 * ROW + 6.0;
            for (key, title) in rows {
                let kw = text_width(painter, key, FONT);
                let tw = text_width(painter, title, FONT);
                w = w.max(kw + COLUMN_GAP + tw);
            }
        }
        (w, h)
    };

    let sizes: Vec<(f32, f32)> = columns.iter().map(|c| column_size(c)).collect();
    let width: f32 = sizes.iter().map(|(w, _)| w).sum::<f32>()
        + COLUMN_SPACING * (columns.len().saturating_sub(1)) as f32
        + CARD_PADDING * 2.0;
    let height = sizes.iter().map(|(_, h)| *h).fold(0.0f32, f32::max) + CARD_PADDING * 2.0 + 22.0;
    let rect = Rect::from_center_size(area.center(), Vec2::new(width, height))
        .intersect(area.shrink(MARGIN));
    card(painter, rect);

    painter.text(
        egui::pos2(rect.center().x, rect.top() + CARD_PADDING),
        Align2::CENTER_TOP,
        "delightviewer — keys",
        FontId::proportional(12.5),
        TEXT,
    );

    let mut x = rect.left() + CARD_PADDING;
    for (n, idx) in columns.iter().enumerate() {
        let mut y = rect.top() + CARD_PADDING + 22.0;
        let col_w = sizes.get(n).map(|(w, _)| *w).unwrap_or(0.0);
        for &i in idx {
            let (cat, rows) = &sections[i];
            painter.text(
                egui::pos2(x, y),
                Align2::LEFT_TOP,
                cat.label(),
                FontId::proportional(FONT),
                super::ACCENT,
            );
            y += HEADING_ROW;
            for (key, title) in rows {
                painter.text(
                    egui::pos2(x, y),
                    Align2::LEFT_TOP,
                    key,
                    FontId::monospace(FONT),
                    TEXT,
                );
                painter.text(
                    egui::pos2(x + col_w, y),
                    Align2::RIGHT_TOP,
                    title,
                    FontId::proportional(FONT),
                    TEXT_DIM,
                );
                y += ROW;
            }
            y += 6.0;
        }
        x += col_w + COLUMN_SPACING;
    }

    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 6.0),
        Align2::CENTER_BOTTOM,
        "? or Esc to close",
        FontId::proportional(10.5),
        Color32::from_rgb(96, 96, 108),
    );
}
