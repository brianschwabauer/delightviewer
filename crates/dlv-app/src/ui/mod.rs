//! The egui overlays: info panel, toasts, the rename field, the keymap help.
//!
//! All four are drawn as **overlays over the image** rather than as egui side
//! panels. A quick look is a picture in a small fixed window (§1, 875×600);
//! reserving a column of it for a panel would letterbox the image smaller the
//! moment `i` is pressed, which is the opposite of what the key is for. They
//! paint into the same `Ui` the image is drawn in, after it.

pub mod dismiss;
pub mod editbar;
pub mod export;
pub mod gradepanel;
pub mod help;
pub mod hover;
pub mod info;
pub mod rename;
pub mod toast;
pub mod transport;
pub mod waveform;

use egui::{Color32, CornerRadius, Stroke, StrokeKind};

/// The overlay card look, shared by every panel here so they read as one
/// surface: a near-opaque plate over the image, a hairline edge to lift it off
/// whatever it is covering, and generous corner rounding.
pub const CARD_BG: Color32 = Color32::from_rgba_premultiplied(17, 17, 21, 238);
pub const CARD_EDGE: Color32 = Color32::from_rgb(48, 48, 58);
pub const TEXT: Color32 = Color32::from_rgb(226, 226, 232);
pub const TEXT_DIM: Color32 = Color32::from_rgb(138, 138, 150);
pub const ACCENT: Color32 = Color32::from_rgb(126, 178, 255);
pub const DANGER: Color32 = Color32::from_rgb(255, 138, 128);

pub const CARD_ROUNDING: u8 = 10;
pub const CARD_PADDING: f32 = 14.0;
/// Distance from the window edge to any overlay.
pub const MARGIN: f32 = 16.0;
/// Body text size across the overlays.
pub const FONT_SIZE: f32 = 12.0;
pub const LINE_HEIGHT: f32 = 18.0;

/// Paint a card background with its hairline edge.
pub fn card(painter: &egui::Painter, rect: egui::Rect) {
    painter.rect_filled(rect, CornerRadius::same(CARD_ROUNDING), CARD_BG);
    painter.rect_stroke(
        rect,
        CornerRadius::same(CARD_ROUNDING),
        Stroke::new(1.0, CARD_EDGE),
        StrokeKind::Inside,
    );
}

/// Measure a line of text without drawing it — the overlays lay themselves out
/// by hand, so they need this before they know how big a card to paint.
pub fn text_width(painter: &egui::Painter, text: &str, size: f32) -> f32 {
    text_width_in(painter, text, egui::FontId::proportional(size))
}

/// The same, in a named font.
///
/// The distinction is not pedantry: every shortcut on the chrome is *drawn*
/// monospace and used to be *measured* proportional, and egui's monospace is
/// the wider of the two — so every box sized around a key came out too narrow
/// and the key printed over whatever was to its left.
pub fn text_width_in(painter: &egui::Painter, text: &str, font: egui::FontId) -> f32 {
    painter
        .layout_no_wrap(text.to_string(), font, Color32::WHITE)
        .rect
        .width()
}

/// The font every keyboard shortcut on the chrome is drawn in.
pub fn key_font(size: f32) -> egui::FontId {
    egui::FontId::monospace(size)
}
