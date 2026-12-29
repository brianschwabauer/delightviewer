//! The find card: a field, the count, previous / next, and close. It sits in
//! the top-right corner of a PDF in view mode, under the info bar when that is
//! up.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use super::hover::{pressed_rect, Hovers};
use super::{
    card, mix, text_width, ACCENT, CARD_EDGE, FIELD_PLATE, FONT_SIZE, MARGIN, TEXT, TEXT_DIM,
};

/// The gap between the card's edge and what sits against it. The card's
/// corner (`CARD_ROUNDING`) is this plus [`INNER_ROUND`], so the curves are
/// concentric.
const INSET: f32 = 5.0;
const INNER_ROUND: u8 = super::CARD_ROUNDING - INSET as u8;
const ROW: f32 = 30.0;
const FIELD_W: f32 = 196.0;
const BUTTON: f32 = 30.0;
const GAP: f32 = 2.0;
/// The row under the controls that a "No results" goes in.
const NOTE_H: f32 = 22.0;
/// The count is measured against this so the field does not move as the
/// count grows.
const COUNT_SAMPLE: &str = "999 / 999";
const FIELD_FONT: f32 = 13.0;

/// The card's buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Prev,
    Next,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub card: Rect,
    pub field: Rect,
    pub count: Rect,
    pub prev: Rect,
    pub next: Rect,
    pub close: Rect,
    pub note: Option<Rect>,
}

/// Where the card and its parts go. `top` is the card's top edge; `count` is
/// the count it shows, and `note` whether it has a line under the controls.
pub fn layout(painter: &Painter, area: Rect, top: f32, count: &str, note: bool) -> Layout {
    let count_w =
        text_width(painter, count, FONT_SIZE).max(text_width(painter, COUNT_SAMPLE, FONT_SIZE))
            + 12.0;
    let width = INSET + FIELD_W + GAP * 2.0 + count_w + BUTTON * 3.0 + GAP * 2.0 + INSET;
    let height = INSET * 2.0 + ROW + if note { NOTE_H } else { 0.0 };
    let card = Rect::from_min_size(
        egui::pos2(area.right() - MARGIN - width, top),
        Vec2::new(width, height),
    );
    let row_top = card.top() + INSET;
    let field = Rect::from_min_size(
        egui::pos2(card.left() + INSET, row_top),
        Vec2::new(FIELD_W, ROW),
    );
    let close = Rect::from_min_size(
        egui::pos2(card.right() - INSET - BUTTON, row_top),
        Vec2::splat(BUTTON),
    );
    let next = close.translate(Vec2::new(-(BUTTON + GAP), 0.0));
    let prev = next.translate(Vec2::new(-(BUTTON + GAP), 0.0));
    let count = Rect::from_min_max(
        egui::pos2(field.right() + GAP, row_top),
        egui::pos2(prev.left() - GAP, row_top + ROW),
    );
    let note = note.then(|| {
        Rect::from_min_size(
            egui::pos2(card.left() + INSET, field.bottom()),
            Vec2::new(width - INSET * 2.0, NOTE_H),
        )
    });
    Layout {
        card,
        field,
        count,
        prev,
        next,
        close,
        note,
    }
}

/// Which button is under `pos`.
pub fn hit(layout: &Layout, pos: egui::Pos2) -> Option<Hit> {
    [
        (layout.prev, Hit::Prev),
        (layout.next, Hit::Next),
        (layout.close, Hit::Close),
    ]
    .into_iter()
    .find(|(r, _)| r.contains(pos))
    .map(|(_, h)| h)
}

/// Paint the card around the field: the plate, the count, the buttons and
/// the note. The field's letters are the widget's ([`field`]).
pub fn draw(
    painter: &Painter,
    layout: &Layout,
    count: &str,
    note: Option<&str>,
    focused: bool,
    hovers: &Hovers<Hit>,
) {
    card(painter, layout.card);
    let round = CornerRadius::same(INNER_ROUND);
    painter.rect_filled(layout.field, round, FIELD_PLATE);
    let edge = match focused {
        true => Stroke::new(1.5, ACCENT),
        false => Stroke::new(1.0, CARD_EDGE),
    };
    painter.rect_stroke(layout.field, round, edge, StrokeKind::Inside);
    painter.text(
        layout.count.center(),
        Align2::CENTER_CENTER,
        count,
        FontId::proportional(FONT_SIZE),
        TEXT_DIM,
    );
    for (rect, hit) in [
        (layout.prev, Hit::Prev),
        (layout.next, Hit::Next),
        (layout.close, Hit::Close),
    ] {
        button(painter, rect, hit, hovers);
    }
    if let (Some(rect), Some(note)) = (layout.note, note) {
        painter.text(
            egui::pos2(rect.left() + 8.0, rect.center().y - 2.0),
            Align2::LEFT_CENTER,
            note,
            FontId::proportional(FONT_SIZE),
            TEXT_DIM,
        );
    }
}

fn button(painter: &Painter, rect: Rect, hit: Hit, hovers: &Hovers<Hit>) {
    let hover = hovers.hover(hit);
    let rect = pressed_rect(rect, hovers.press(hit));
    let round = CornerRadius::same(INNER_ROUND);
    if hover > 0.0 {
        painter.rect_filled(rect, round, Color32::from_white_alpha((18.0 * hover) as u8));
    }
    hovers.ripple(painter, hit, rect, round);
    let ink = Stroke::new(1.5, mix(TEXT_DIM, TEXT, hover));
    let c = rect.center();
    let s = 4.5;
    match hit {
        Hit::Prev => {
            painter.line(
                vec![
                    c + Vec2::new(-s, s * 0.5),
                    c + Vec2::new(0.0, -s * 0.5),
                    c + Vec2::new(s, s * 0.5),
                ],
                ink,
            );
        }
        Hit::Next => {
            painter.line(
                vec![
                    c + Vec2::new(-s, -s * 0.5),
                    c + Vec2::new(0.0, s * 0.5),
                    c + Vec2::new(s, -s * 0.5),
                ],
                ink,
            );
        }
        Hit::Close => {
            let s = 4.0;
            painter.line_segment([c + Vec2::new(-s, -s), c + Vec2::new(s, s)], ink);
            painter.line_segment([c + Vec2::new(-s, s), c + Vec2::new(s, -s)], ink);
        }
    }
}

/// The tips for the three buttons.
pub fn tooltips(ctx: &egui::Context, layout: &Layout) {
    super::tooltip::target(
        ctx,
        "find-prev",
        layout.prev,
        "Previous match",
        "Shift+Enter",
    );
    super::tooltip::target(ctx, "find-next", layout.next, "Next match", "Enter");
    super::tooltip::target(ctx, "find-close", layout.close, "Close", "Esc");
}

/// What one frame of the field came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    /// Still open.
    Open,
    /// Enter: the next match.
    Next,
    /// Shift+Enter: the previous one.
    Prev,
    /// Esc, with the field focused.
    Escape,
}

/// One frame of the field: the query and its caret. The second value is
/// whether the field has the keyboard, which is what lets it take every key.
///
/// Enter and Esc each make egui's single-line field give up its focus; the
/// field takes it straight back, so the next key still lands here. A click
/// somewhere else is let go: the page can be read and selected with the card
/// still up.
pub fn field(ui: &mut egui::Ui, rect: Rect, text: &mut String, fresh: &mut bool) -> (Typed, bool) {
    let response = ui.put(
        rect.shrink2(Vec2::new(8.0, 0.0)),
        egui::TextEdit::singleline(text)
            .font(FontId::proportional(FIELD_FONT))
            .hint_text("Find")
            .vertical_align(egui::Align::Center)
            .margin(egui::Margin::ZERO)
            .frame(egui::Frame::NONE)
            .desired_width(f32::INFINITY),
    );
    if *fresh {
        *fresh = false;
        response.request_focus();
        // Opened with what was there selected, so typing replaces it.
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
            let n = text.chars().count();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(n),
                )));
            state.store(ui.ctx(), response.id);
        }
        return (Typed::Open, true);
    }
    let had_focus = response.has_focus() || response.lost_focus();
    if had_focus && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        response.request_focus();
        return (Typed::Escape, true);
    }
    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        response.request_focus();
        let back = ui.input(|i| i.modifiers.shift);
        return (if back { Typed::Prev } else { Typed::Next }, true);
    }
    (Typed::Open, response.has_focus())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The card sits inside the window's right margin, its buttons are inset
    /// equally from its edge, and the field does not move when the count
    /// changes.
    #[test]
    fn the_card_hugs_the_corner_and_the_field_stays_put() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
            let a = layout(ui.painter(), area, 16.0, "", false);
            let b = layout(ui.painter(), area, 16.0, "12 / 340", false);
            assert_eq!(a.field, b.field, "the field moved with the count");
            assert!((a.card.right() - (area.right() - MARGIN)).abs() < 0.01);
            assert!((a.card.right() - a.close.right() - INSET).abs() < 0.01);
            assert!((a.close.top() - a.card.top() - INSET).abs() < 0.01);
            assert!((a.card.bottom() - a.close.bottom() - INSET).abs() < 0.01);
            assert!((a.field.left() - a.card.left() - INSET).abs() < 0.01);
            assert_eq!(
                INNER_ROUND as f32 + INSET,
                super::super::CARD_ROUNDING as f32
            );
            assert_eq!(hit(&a, a.next.center()), Some(Hit::Next));
            assert_eq!(hit(&a, a.field.center()), None);
            let with_note = layout(ui.painter(), area, 16.0, "", true);
            assert!(with_note.note.is_some() && with_note.card.height() > a.card.height());
            assert!(a.card.left() > area.left());
        });
    }
}
