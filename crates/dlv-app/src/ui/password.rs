//! The card a password-protected PDF opens with: the file's name, a masked
//! field, and Open / Cancel.
//!
//! What is typed lives only in [`Card::text`] until it is handed to the
//! library, and is never drawn, logged or put in a toast.

use std::path::PathBuf;

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use super::hover::{pressed_rect, Hovers};
use super::{
    mix, text_width, ACCENT, CARD_BG, CARD_EDGE, CARD_PADDING, DANGER, FIELD_PLATE, TEXT, TEXT_DIM,
};

const WIDTH: f32 = 360.0;
const HEIGHT: f32 = 150.0;
const NAME_SIZE: f32 = 13.0;
const FIELD_TOP: f32 = 40.0;
const FIELD_HEIGHT: f32 = 30.0;
/// The buttons' corner and their gap from the card's edge; the card's corner
/// is the two added, so the curves are concentric.
const BUTTON_ROUND: u8 = 6;
const EDGE_GAP: f32 = 10.0;
const ROUND: u8 = BUTTON_ROUND + EDGE_GAP as u8;
const BUTTON_W: f32 = 84.0;
const BUTTON_H: f32 = 30.0;

pub const WRONG: &str = "Wrong password";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Open,
    Cancel,
}

/// The card for one file.
pub struct Card {
    pub path: PathBuf,
    pub text: String,
    /// Take the focus on the next frame.
    pub fresh: bool,
    /// The last password tried did not open it.
    pub wrong: bool,
    /// A password has been handed over and the answer has not come back.
    pub trying: bool,
    pub hovers: Hovers<Hit>,
    pub hot: Option<Hit>,
    pub press: Option<Hit>,
}

impl Card {
    pub fn new(path: PathBuf) -> Card {
        Card {
            path,
            text: String::new(),
            fresh: true,
            wrong: false,
            trying: false,
            hovers: Hovers::new(),
            hot: None,
            press: None,
        }
    }
}

pub struct Layout {
    pub card: Rect,
    pub field: Rect,
    pub open: Rect,
    pub cancel: Rect,
}

pub fn layout(area: Rect) -> Layout {
    let width = WIDTH.min(area.width() - 32.0).max(240.0);
    let card = Rect::from_center_size(area.center(), Vec2::new(width, HEIGHT));
    let field = Rect::from_min_size(
        egui::pos2(card.left() + CARD_PADDING, card.top() + FIELD_TOP),
        Vec2::new(width - CARD_PADDING * 2.0, FIELD_HEIGHT),
    );
    let open = Rect::from_min_size(
        egui::pos2(
            card.right() - EDGE_GAP - BUTTON_W,
            card.bottom() - EDGE_GAP - BUTTON_H,
        ),
        Vec2::new(BUTTON_W, BUTTON_H),
    );
    let cancel = open.translate(Vec2::new(-(BUTTON_W + 8.0), 0.0));
    Layout {
        card,
        field,
        open,
        cancel,
    }
}

pub fn hit(layout: &Layout, pos: egui::Pos2) -> Option<Hit> {
    if layout.open.contains(pos) {
        Some(Hit::Open)
    } else if layout.cancel.contains(pos) {
        Some(Hit::Cancel)
    } else {
        None
    }
}

/// What one frame of the card came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Cancel,
    Submit,
}

/// Draw the card and run its field. Enter submits, Esc cancels.
pub fn draw(ui: &mut egui::Ui, area: Rect, card: &mut Card) -> Outcome {
    let painter = ui.painter().clone();
    painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
    let l = layout(area);
    painter.rect_filled(l.card, CornerRadius::same(ROUND), CARD_BG);
    painter.rect_stroke(
        l.card,
        CornerRadius::same(ROUND),
        Stroke::new(1.0, CARD_EDGE),
        StrokeKind::Inside,
    );
    let name = elide(
        &painter,
        &dlv_doc::shown_name(&card.path),
        l.field.width(),
        NAME_SIZE,
    );
    painter.text(
        egui::pos2(l.card.left() + CARD_PADDING, l.card.top() + CARD_PADDING),
        Align2::LEFT_TOP,
        name,
        FontId::proportional(NAME_SIZE),
        TEXT,
    );
    // The find field's plate. The field keeps the keyboard while the card
    // is up, so its edge is always the accent.
    let field_round = CornerRadius::same(BUTTON_ROUND);
    painter.rect_filled(l.field, field_round, FIELD_PLATE);
    painter.rect_stroke(
        l.field,
        field_round,
        Stroke::new(1.5, ACCENT),
        StrokeKind::Inside,
    );
    let response = ui.put(
        l.field.shrink2(Vec2::new(8.0, 0.0)),
        egui::TextEdit::singleline(&mut card.text)
            .password(true)
            .hint_text("Password")
            .font(FontId::proportional(13.0))
            .vertical_align(egui::Align::Center)
            .margin(egui::Margin::ZERO)
            .frame(egui::Frame::NONE)
            .desired_width(f32::INFINITY),
    );
    if card.fresh {
        card.fresh = false;
        response.request_focus();
    }
    if card.wrong {
        painter.text(
            egui::pos2(l.card.left() + CARD_PADDING, l.field.bottom() + 8.0),
            Align2::LEFT_TOP,
            WRONG,
            FontId::proportional(11.0),
            DANGER,
        );
    }
    button(
        &painter,
        l.cancel,
        "Cancel",
        false,
        &card.hovers,
        Hit::Cancel,
    );
    button(&painter, l.open, "Open", true, &card.hovers, Hit::Open);

    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        response.request_focus();
        return Outcome::Submit;
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        return Outcome::Cancel;
    }
    if response.lost_focus() {
        response.request_focus();
    }
    Outcome::Pending
}

fn button(
    painter: &Painter,
    rect: Rect,
    label: &str,
    primary: bool,
    hovers: &Hovers<Hit>,
    hit: Hit,
) {
    let hover = hovers.hover(hit);
    let rect = pressed_rect(rect, hovers.press(hit));
    let round = CornerRadius::same(BUTTON_ROUND);
    let accent = |a: u8| Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), a);
    let (rest, hot) = match primary {
        true => (accent(34), accent(64)),
        false => (
            Color32::from_rgba_unmultiplied(255, 255, 255, 8),
            Color32::from_rgba_unmultiplied(255, 255, 255, 22),
        ),
    };
    let fill = Color32::from_rgba_unmultiplied(
        lerp(rest.r(), hot.r(), hover),
        lerp(rest.g(), hot.g(), hover),
        lerp(rest.b(), hot.b(), hover),
        lerp(rest.a(), hot.a(), hover),
    );
    painter.rect_filled(rect, round, fill);
    hovers.ripple(painter, hit, rect, round);
    let edge = match primary {
        true => mix(accent(150), ACCENT, hover),
        false => mix(CARD_EDGE, Color32::from_rgb(86, 95, 137), hover),
    };
    painter.rect_stroke(rect, round, Stroke::new(1.0, edge), StrokeKind::Inside);
    let ink = match primary {
        true => mix(TEXT, Color32::WHITE, hover),
        false => mix(TEXT_DIM, TEXT, hover),
    };
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(13.0),
        ink,
    );
}

fn lerp(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t.clamp(0.0, 1.0)).round() as u8
}

/// `text` cut down with an ellipsis until it fits `width`.
fn elide(painter: &Painter, text: &str, width: f32, size: f32) -> String {
    if text_width(painter, text, size) <= width {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let cut: String = chars.iter().collect::<String>() + "…";
        if text_width(painter, &cut, size) <= width {
            return cut;
        }
    }
    "…".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The buttons sit an equal gap from the card's bottom and right edges,
    /// with corners concentric with the card's.
    #[test]
    fn the_buttons_are_inset_evenly_and_concentric() {
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
        let l = layout(area);
        assert!((l.card.right() - l.open.right() - EDGE_GAP).abs() < 0.01);
        assert!((l.card.bottom() - l.open.bottom() - EDGE_GAP).abs() < 0.01);
        assert_eq!(ROUND, BUTTON_ROUND + EDGE_GAP as u8);
        assert!(l.cancel.right() < l.open.left());
        assert!(
            l.field.bottom() + 8.0 + 14.0 < l.open.top(),
            "the note row fits"
        );
        assert_eq!(hit(&l, l.open.center()), Some(Hit::Open));
        assert_eq!(hit(&l, l.field.center()), None);
    }
}
