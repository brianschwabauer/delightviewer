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
/// Padding, the "Rename" label, the field, the footnote, padding — laid out in
/// that order below, and this is their sum. The field and the footnote each
/// get their own row: a hint that sits on top of the name it is a hint about
/// is worse than no hint.
const HEIGHT: f32 = 108.0;
const FIELD_TOP: f32 = 36.0;
const FIELD_HEIGHT: f32 = 30.0;

/// The rename field's state. Absent when not renaming.
#[derive(Debug, Clone)]
pub struct Rename {
    pub original: PathBuf,
    pub text: String,
    /// Set for one frame after opening, so the field takes focus and puts the
    /// caret where the name is actually going to be edited.
    fresh: bool,
    /// Where that caret goes, in characters from the start.
    caret: usize,
    pub error: Option<String>,
}

/// What the rename field wants the app to do when the frame is over.
pub enum RenameOutcome {
    /// Still editing.
    Pending,
    Cancelled,
    Commit(String),
}

/// Split a file name into its stem and the extension *including* the dot, the
/// way the rename field wants it: `photo.jpg` → `("photo", ".jpg")`, and a
/// dotfile with no extension keeps its whole name as the stem.
///
/// `Path::extension` is not enough on its own — it says nothing about where the
/// dot is, and the caret has to land exactly there.
fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        // A leading dot is the start of a dotfile's name, not an extension.
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

impl Rename {
    /// Start renaming `path` with its current name intact and the caret at the
    /// **end of the stem**, just before the dot (§5's `r`). That is the edit
    /// people actually make: tweak a word, or add a `-v2`, without having to
    /// step back over `.png` first.
    pub fn start(path: &Path) -> Rename {
        let name = file_name(path);
        let caret = split_name(&name).0.chars().count();
        Rename {
            original: path.to_path_buf(),
            text: name,
            fresh: true,
            caret,
            error: None,
        }
    }

    /// Start renaming with the stem **cleared** and the caret at the very
    /// beginning, the extension left behind (§5's `R`) — for when the name is
    /// not worth editing and you want to type a fresh one.
    pub fn start_fresh(path: &Path) -> Rename {
        let name = file_name(path);
        let ext = split_name(&name).1.to_string();
        Rename {
            original: path.to_path_buf(),
            text: ext,
            fresh: true,
            caret: 0,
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
            egui::pos2(rect.left() + CARD_PADDING, rect.top() + FIELD_TOP),
            Vec2::new(WIDTH - CARD_PADDING * 2.0, FIELD_HEIGHT),
        );
        let response = ui.put(
            field,
            egui::TextEdit::singleline(&mut self.text)
                .font(egui::FontId::proportional(13.0))
                // `ui::put` justifies the widget into the rect it is given, so
                // without this the text sits against the top of a box that is
                // taller than one line. Centring it is what makes the field
                // read as a field rather than as a slab with a label in it.
                .vertical_align(egui::Align::Center)
                .margin(egui::Margin::symmetric(6, 0))
                .desired_width(f32::INFINITY),
        );
        if self.fresh {
            response.request_focus();
            // `request_focus` takes effect on the *next* frame, and a field
            // that is not focused yet has no cursor to move — egui would place
            // its own the moment it gained focus and overwrite ours. So the
            // caret is set on the first frame the field actually has focus,
            // through the widget's stored state.
            if response.has_focus() {
                self.fresh = false;
                if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
                    let at = egui::text::CCursor::new(self.caret.min(self.text.chars().count()));
                    state
                        .cursor
                        .set_char_range(Some(egui::text::CCursorRange::one(at)));
                    state.store(ui.ctx(), response.id);
                    ui.ctx().request_repaint();
                }
            }
        }

        // The footnote gets its own row under the field — the reason the card
        // is two rows taller than the field it holds.
        let footnote = egui::pos2(rect.left() + CARD_PADDING, field.bottom() + 8.0);
        match &self.error {
            Some(err) => painter.text(
                footnote,
                Align2::LEFT_TOP,
                err,
                FontId::proportional(11.0),
                super::DANGER,
            ),
            None => painter.text(
                footnote,
                Align2::LEFT_TOP,
                "Enter to rename · Esc to cancel",
                FontId::proportional(11.0),
                Color32::from_rgb(104, 104, 116),
            ),
        };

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

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_splits_at_its_last_dot() {
        assert_eq!(split_name("photo.jpg"), ("photo", ".jpg"));
        assert_eq!(split_name("shot-v2.tar.gz"), ("shot-v2.tar", ".gz"));
        assert_eq!(split_name("README"), ("README", ""));
        // A dotfile's leading dot is its name, not an extension to keep.
        assert_eq!(split_name(".bashrc"), (".bashrc", ""));
    }

    /// `r` keeps the name and parks the caret where an edit starts: at the end
    /// of the stem, so typing `-v2` lands before the dot.
    #[test]
    fn r_opens_on_the_end_of_the_stem() {
        let r = Rename::start(Path::new("/tmp/holiday.jpeg"));
        assert_eq!(r.text, "holiday.jpeg");
        assert_eq!(r.caret, "holiday".len());
    }

    /// `R` throws the stem away and leaves the extension, caret at the front.
    #[test]
    fn shift_r_opens_on_an_empty_name_that_keeps_its_extension() {
        let r = Rename::start_fresh(Path::new("/tmp/DSC_0194.jpeg"));
        assert_eq!(r.text, ".jpeg");
        assert_eq!(r.caret, 0);
        // A file with no extension has nothing to keep, and no caret to move.
        let r = Rename::start_fresh(Path::new("/tmp/notes"));
        assert_eq!(r.text, "");
        assert_eq!(r.caret, 0);
    }

    /// The card is tall enough that the footnote row starts below the field —
    /// the overlap this layout exists to fix.
    #[test]
    fn the_footnote_clears_the_field() {
        let field_bottom = FIELD_TOP + FIELD_HEIGHT;
        assert!(field_bottom + 8.0 + 11.0 <= HEIGHT - 4.0, "{field_bottom}");
    }
}
