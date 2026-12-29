//! The `s` chord helper — what the second letter can be, for *this* file.
//!
//! A which-key card, and it earns its place twice. Once as a reminder, which
//! is what any such card is for; and once as documentation, because the rows
//! are built from what the Save-as machinery says this document can actually
//! be written as (`App::save_chords`). Pressing `s` on a gif and pressing it
//! on a PDF show different lists, so the card answers "what can this file
//! become?" — a question the help sheet cannot answer, since the help sheet is
//! about the *app* and this is about the file.
//!
//! It waits [`DELAY`] before appearing. A chord typed at speed — `s s`, which
//! is the one everybody types — is finished long before that, so the common
//! case never flashes a card at anybody; the card is for the hand that
//! stopped, which is exactly the hand that wanted it.

use std::time::Duration;

use egui::{Align2, FontId, Painter, Rect, Vec2};

use super::{card, key_font, text_width, text_width_in, CARD_PADDING, TEXT, TEXT_DIM};

/// How long a chord has to be left unfinished before the card appears.
pub const DELAY: Duration = Duration::from_millis(175);

const FONT: f32 = 12.5;
const ROW: f32 = 19.0;
/// Between a key and what it saves.
const GAP: f32 = 14.0;
/// Between the formats column and the options column.
const COL_SEP: f32 = 24.0;

/// Draw the card centered on the window: two columns, the *formats* this file
/// can become and then everything else `s` can do with it.
///
/// Centered, unlike the toast: the toast is an aside about something that
/// already happened, and this is a question the app is asking — "which one?" —
/// that has paused the keyboard until it is answered. A prompt holding the
/// session belongs where the eyes already are.
///
/// The two groups are two columns rather than one wrapped list because they
/// answer different questions: the left one is "what can this file become",
/// the right one is "what else can a save do".
pub fn draw(
    painter: &Painter,
    area: Rect,
    formats: &[(String, String)],
    options: &[(String, String)],
) {
    let groups: Vec<&[(String, String)]> = [formats, options]
        .into_iter()
        .filter(|g| !g.is_empty())
        .collect();
    if groups.is_empty() {
        return;
    }
    // Each column is measured alone: the formats' labels are one word and the
    // options' are sentences, and a shared width would push the two apart by
    // the widest label on the card.
    let measure = |rows: &[(String, String)]| {
        let key_w = rows.iter().fold(0.0f32, |m, (key, _)| {
            m.max(text_width_in(painter, key, key_font(FONT)))
        });
        let label_w = rows.iter().fold(0.0f32, |m, (_, label)| {
            m.max(text_width(painter, label, FONT))
        });
        (key_w, key_w + GAP + label_w)
    };
    let cols: Vec<(f32, f32)> = groups.iter().map(|g| measure(g)).collect();
    let tall = groups.iter().map(|g| g.len()).max().unwrap_or(0);
    let size = Vec2::new(
        cols.iter().map(|(_, w)| w).sum::<f32>()
            + COL_SEP * (groups.len() - 1) as f32
            + CARD_PADDING * 2.0,
        tall as f32 * ROW + CARD_PADDING * 2.0,
    );
    let rect = Rect::from_center_size(area.center(), size);
    card(painter, rect);
    let mut left = rect.left() + CARD_PADDING;
    for (group, (key_w, col_w)) in groups.iter().zip(&cols) {
        for (i, (key, label)) in group.iter().enumerate() {
            let y = rect.top() + CARD_PADDING + i as f32 * ROW;
            painter.text(
                egui::pos2(left, y),
                Align2::LEFT_TOP,
                key,
                key_font(FONT),
                TEXT,
            );
            painter.text(
                egui::pos2(left + key_w + GAP, y),
                Align2::LEFT_TOP,
                label,
                FontId::proportional(FONT),
                TEXT_DIM,
            );
        }
        left += col_w + COL_SEP;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It draws, and two empty lists draw nothing at all — which is what a
    /// file with no save at all (a font) gets.
    #[test]
    fn the_card_draws_and_an_empty_list_is_no_card() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
            draw(ui.painter(), area, &[], &[]);
            let formats: Vec<(String, String)> = (0..5)
                .map(|i| (format!("{i}"), format!("format {i}")))
                .collect();
            let options: Vec<(String, String)> = (0..5)
                .map(|i| (format!("{i}"), format!("option {i}")))
                .collect();
            draw(ui.painter(), area, &formats, &options);
            // One empty group is a one-column card, not a crash.
            draw(ui.painter(), area, &formats, &[]);
        });
    }
}
