//! Inline rename (§5 `r`, §6 M1): a text field over the image, Enter commits,
//! Esc cancels.
//!
//! This is the one overlay that uses a real egui widget rather than the
//! painter — text entry wants a cursor, selection and IME, and none of that is
//! worth hand-rolling. While it is up the keymap is bypassed entirely (the
//! router checks for a live `Rename` first), so typing `q` types a `q`.

use std::path::{Path, PathBuf};

use egui::{Align2, Color32, FontId, Rect, Vec2};

use super::{card, CARD_PADDING, FONT_SIZE, TEXT_DIM};

const WIDTH: f32 = 420.0;
const HEIGHT: f32 = 74.0;

/// The rename field's state. Absent when not renaming.
#[derive(Debug, Clone)]
pub struct Rename {
    pub original: PathBuf,
    pub text: String,
    /// Set for one frame after opening, so the field takes focus and selects
    /// the stem the way every rename field people already use does.
    fresh: bool,
    pub error: Option<String>,
}

/// What the rename field wants the app to do when the frame is over.
pub enum RenameOutcome {
    /// Still editing.
    Pending,
    Cancelled,
    Commit(String),
}

impl Rename {
    /// Start renaming `path`, pre-filled with its current name.
    pub fn start(path: &Path) -> Rename {
        Rename {
            original: path.to_path_buf(),
            text: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            fresh: true,
            error: None,
        }
    }

    /// Draw the field. Enter commits, Esc cancels; both are read from the
    /// widget's own response so they cannot fight the keymap.
    pub fn draw(&mut self, ui: &mut egui::Ui, area: Rect) -> RenameOutcome {
        let rect = Rect::from_center_size(area.center(), Vec2::new(WIDTH, HEIGHT));
        let painter = ui.painter().clone();
        card(&painter, rect);
        painter.text(
            egui::pos2(rect.left() + CARD_PADDING, rect.top() + CARD_PADDING),
            Align2::LEFT_TOP,
            "Rename",
            FontId::proportional(FONT_SIZE),
            TEXT_DIM,
        );

        let field = Rect::from_min_size(
            egui::pos2(rect.left() + CARD_PADDING, rect.top() + 34.0),
            Vec2::new(WIDTH - CARD_PADDING * 2.0, 26.0),
        );
        let response = ui.put(
            field,
            egui::TextEdit::singleline(&mut self.text)
                .font(egui::FontId::proportional(13.0))
                .desired_width(f32::INFINITY),
        );
        if self.fresh {
            self.fresh = false;
            response.request_focus();
        }

        if let Some(err) = &self.error {
            painter.text(
                egui::pos2(rect.left() + CARD_PADDING, rect.bottom() - CARD_PADDING),
                Align2::LEFT_BOTTOM,
                err,
                FontId::proportional(11.0),
                super::DANGER,
            );
        } else {
            painter.text(
                egui::pos2(rect.right() - CARD_PADDING, rect.bottom() - CARD_PADDING),
                Align2::RIGHT_BOTTOM,
                "Enter to rename · Esc to cancel",
                FontId::proportional(11.0),
                Color32::from_rgb(104, 104, 116),
            );
        }

        // `lost_focus` + Enter is egui's idiom for "the user committed"; the
        // key check alone would also fire while the field is not focused.
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            return RenameOutcome::Commit(self.text.clone());
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            return RenameOutcome::Cancelled;
        }
        // Focus lost to a click elsewhere: keep editing rather than silently
        // discarding what was typed, but take the focus back so keys still land.
        if response.lost_focus() {
            response.request_focus();
        }
        RenameOutcome::Pending
    }

    /// Dim the image behind the field so the eye goes to the text.
    pub fn draw_scrim(painter: &egui::Painter, area: Rect) {
        painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
    }
}
