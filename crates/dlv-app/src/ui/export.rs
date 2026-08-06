//! The export dialog (§5 `Ctrl+e`, §6 M4): pick a format, pick its one knob,
//! press Enter.
//!
//! Three formats and one number is the whole surface — there is deliberately
//! no directory picker (§6 M4: same directory, simple), because a quick look
//! exports next to the file it is looking at or it is not a quick look. The
//! name is the versioned one `s` would have used, with the chosen extension,
//! so the dialog can show exactly what is about to appear on disk.
//!
//! Keyboard-first: `←`/`→` change the format, `↑`/`↓` its quality, `Enter`
//! exports, `Esc` cancels. Clicking a format row picks it too.

use dlv_doc::save::{Format, AVIF_DEFAULT_CRF, AVIF_DEFAULT_SPEED, JPEG_DEFAULT_QUALITY};
use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use super::{card, ACCENT, CARD_PADDING, CARD_ROUNDING, FONT_SIZE, TEXT, TEXT_DIM};

const WIDTH: f32 = 330.0;
const ROW_H: f32 = 30.0;
const HEADER_H: f32 = 26.0;
const FOOTER_H: f32 = 34.0;

/// The three rows, in order.
const KINDS: [&str; 3] = ["png", "jpeg", "avif"];

/// The dialog's state. Absent when it is not up.
pub struct ExportDialog {
    pub row: usize,
    pub quality: u8,
    pub crf: u8,
}

impl Default for ExportDialog {
    fn default() -> ExportDialog {
        ExportDialog::new(Format::Png)
    }
}

impl ExportDialog {
    /// Opened on the format the file already is, so `Ctrl+e` on a JPEG starts
    /// where `s` would have.
    pub fn new(suggested: Format) -> ExportDialog {
        ExportDialog {
            row: match suggested {
                Format::Png => 0,
                Format::Jpeg(_) => 1,
                Format::Avif { .. } => 2,
            },
            quality: match suggested {
                Format::Jpeg(q) => q,
                _ => JPEG_DEFAULT_QUALITY,
            },
            crf: match suggested {
                Format::Avif { crf, .. } => crf,
                _ => AVIF_DEFAULT_CRF,
            },
        }
    }

    /// Select by name — what the `DLV_DEBUG_CMDS` `export=avif` step uses (§8).
    pub fn select(&mut self, name: &str) -> bool {
        match KINDS.iter().position(|k| *k == name) {
            Some(i) => {
                self.row = i;
                true
            }
            None => false,
        }
    }

    pub fn format(&self) -> Format {
        match self.row {
            1 => Format::Jpeg(self.quality),
            2 => Format::Avif {
                crf: self.crf,
                speed: AVIF_DEFAULT_SPEED,
            },
            _ => Format::Png,
        }
    }

    pub fn step_row(&mut self, delta: i32) {
        self.row = (self.row as i32 + delta).rem_euclid(KINDS.len() as i32) as usize;
    }

    /// `↑`/`↓`. "More" always means "better looking, bigger file", which for
    /// avif means a *lower* crf — the dialog owns that inversion so nobody
    /// has to remember it.
    pub fn step_value(&mut self, delta: i32) {
        match self.row {
            1 => self.quality = (self.quality as i32 + delta * 5).clamp(10, 100) as u8,
            2 => self.crf = (self.crf as i32 - delta * 2).clamp(10, 55) as u8,
            _ => {}
        }
    }

    /// The label for the knob, or `None` for a format that has none.
    pub fn value_label(&self) -> Option<String> {
        match self.row {
            1 => Some(format!("quality {}", self.quality)),
            2 => Some(format!("crf {} · speed {AVIF_DEFAULT_SPEED}", self.crf)),
            _ => None,
        }
    }
}

fn rect(area: Rect) -> Rect {
    let height = CARD_PADDING * 2.0 + HEADER_H + KINDS.len() as f32 * ROW_H + FOOTER_H;
    Rect::from_center_size(area.center(), Vec2::new(WIDTH, height))
}

fn row_rect(panel: Rect, i: usize) -> Rect {
    Rect::from_min_size(
        egui::pos2(
            panel.left() + CARD_PADDING / 2.0,
            panel.top() + CARD_PADDING + HEADER_H + i as f32 * ROW_H,
        ),
        Vec2::new(panel.width() - CARD_PADDING, ROW_H),
    )
}

/// Which format row `pos` landed on.
pub fn hit(area: Rect, pos: egui::Pos2) -> Option<usize> {
    let panel = rect(area);
    (0..KINDS.len()).find(|&i| row_rect(panel, i).contains(pos))
}

pub fn covers(area: Rect, pos: egui::Pos2) -> bool {
    rect(area).contains(pos)
}

/// `filename` is what would be written if Enter were pressed now.
pub fn draw(painter: &Painter, area: Rect, dialog: &ExportDialog, filename: &str) {
    // A scrim: this is a modal, and the picture behind it is not what the eye
    // should be on.
    painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 110));
    let panel = rect(area);
    card(painter, panel);

    painter.text(
        egui::pos2(panel.left() + CARD_PADDING, panel.top() + CARD_PADDING),
        Align2::LEFT_TOP,
        "Export",
        FontId::proportional(13.0),
        TEXT,
    );

    for (i, kind) in KINDS.iter().enumerate() {
        let r = row_rect(panel, i);
        let selected = i == dialog.row;
        if selected {
            painter.rect_filled(
                r,
                CornerRadius::same(6),
                Color32::from_rgba_unmultiplied(126, 178, 255, 34),
            );
        }
        painter.text(
            egui::pos2(r.left() + CARD_PADDING / 2.0, r.center().y),
            Align2::LEFT_CENTER,
            *kind,
            FontId::proportional(FONT_SIZE),
            if selected { TEXT } else { TEXT_DIM },
        );
        if selected {
            if let Some(label) = dialog.value_label() {
                painter.text(
                    egui::pos2(r.right() - CARD_PADDING / 2.0, r.center().y),
                    Align2::RIGHT_CENTER,
                    label,
                    FontId::proportional(FONT_SIZE),
                    ACCENT,
                );
            }
        }
    }

    // The file that is about to exist.
    painter.text(
        egui::pos2(panel.center().x, panel.bottom() - CARD_PADDING - 14.0),
        Align2::CENTER_CENTER,
        filename,
        FontId::proportional(11.0),
        TEXT_DIM,
    );
    painter.text(
        egui::pos2(panel.center().x, panel.bottom() - CARD_PADDING),
        Align2::CENTER_BOTTOM,
        "⏴⏵ format · ⏶⏷ quality · Enter export · Esc cancel",
        FontId::proportional(10.0),
        Color32::from_rgb(104, 104, 116),
    );
    painter.rect_stroke(
        panel,
        CornerRadius::same(CARD_ROUNDING),
        Stroke::new(1.0, Color32::from_rgb(48, 48, 58)),
        StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0))
    }

    #[test]
    fn the_dialog_opens_on_the_source_format() {
        assert_eq!(ExportDialog::new(Format::Png).row, 0);
        assert_eq!(ExportDialog::new(Format::Jpeg(72)).row, 1);
        assert_eq!(ExportDialog::new(Format::Jpeg(72)).quality, 72);
        assert_eq!(
            ExportDialog::new(Format::Avif { crf: 40, speed: 4 }).row,
            2
        );
    }

    #[test]
    fn the_row_wraps_and_the_format_follows_it() {
        let mut d = ExportDialog::new(Format::Png);
        d.step_row(-1);
        assert!(matches!(d.format(), Format::Avif { .. }));
        d.step_row(1);
        assert_eq!(d.format(), Format::Png);
        d.step_row(1);
        assert!(matches!(d.format(), Format::Jpeg(_)));
    }

    /// Up always means "better", including for the format whose number runs
    /// the other way.
    #[test]
    fn up_means_better_for_both_lossy_formats() {
        let mut d = ExportDialog::new(Format::Jpeg(JPEG_DEFAULT_QUALITY));
        d.step_value(1);
        assert!(matches!(d.format(), Format::Jpeg(q) if q > JPEG_DEFAULT_QUALITY));
        let mut d = ExportDialog::new(Format::Avif {
            crf: AVIF_DEFAULT_CRF,
            speed: 4,
        });
        d.step_value(1);
        assert!(matches!(d.format(), Format::Avif { crf, .. } if crf < AVIF_DEFAULT_CRF));
        // PNG has no knob and does not pretend to.
        let mut d = ExportDialog::new(Format::Png);
        d.step_value(1);
        assert_eq!(d.format(), Format::Png);
        assert!(d.value_label().is_none());
    }

    #[test]
    fn the_values_clamp() {
        let mut d = ExportDialog::new(Format::Jpeg(90));
        for _ in 0..50 {
            d.step_value(1);
        }
        assert_eq!(d.quality, 100);
        for _ in 0..100 {
            d.step_value(-1);
        }
        assert_eq!(d.quality, 10);
    }

    #[test]
    fn selecting_by_name_is_what_the_debug_script_uses() {
        let mut d = ExportDialog::new(Format::Png);
        assert!(d.select("avif"));
        assert!(matches!(d.format(), Format::Avif { .. }));
        assert!(!d.select("tiff"));
        assert!(matches!(d.format(), Format::Avif { .. }));
    }

    #[test]
    fn every_row_is_clickable_and_nothing_else_is() {
        for i in 0..KINDS.len() {
            let r = row_rect(rect(area()), i);
            assert_eq!(hit(area(), r.center()), Some(i));
        }
        assert_eq!(hit(area(), egui::pos2(10.0, 10.0)), None);
        assert!(covers(area(), area().center()));
        assert!(!covers(area(), egui::pos2(2.0, 2.0)));
    }
}
