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
    for &cmd in Command::ALL {
        let Some(binding) = keymap.binding_label(cmd) else {
            continue;
        };
        let cat = cmd.category();
        match sections.iter_mut().find(|(c, _)| *c == cat) {
            Some((_, rows)) => rows.push((binding, cmd.title())),
            None => sections.push((cat, vec![(binding, cmd.title())])),
        }
    }

    // Two columns of sections; split so the taller column is as short as
    // possible rather than always halfway down the list.
    let total_rows: usize = sections
        .iter()
        .map(|(_, r)| r.len() + 2)
        .sum();
    let mut columns: Vec<Vec<usize>> = vec![Vec::new(), Vec::new()];
    let mut used = 0usize;
    for (i, (_, rows)) in sections.iter().enumerate() {
        let col = if used * 2 < total_rows { 0 } else { 1 };
        columns[col].push(i);
        used += rows.len() + 2;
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

    let (w0, h0) = column_size(&columns[0]);
    let (w1, h1) = column_size(&columns[1]);
    let width = w0 + w1 + COLUMN_SPACING + CARD_PADDING * 2.0;
    let height = h0.max(h1) + CARD_PADDING * 2.0 + 22.0;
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
        let col_w = if n == 0 { w0 } else { w1 };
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
