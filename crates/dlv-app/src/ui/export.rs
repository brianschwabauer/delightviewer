//! The export dialog (§5 `Ctrl+e`, §6 M4): pick a format, pick its one knob,
//! press Enter.
//!
//! Three formats and one number is the whole surface — there is deliberately
//! no directory picker (§6 M4: same directory, simple), because a quick look
//! exports next to the file it is looking at or it is not a quick look. The
//! name is the versioned one `s` would have used, with the chosen extension,
//! so the dialog can show exactly what is about to appear on disk.
//!
//! Keyboard-first: `↑`/`↓` walk the format list, `←`/`→` change the selected
//! format's one knob, `Enter` exports, `Esc` cancels. Up and down walk the
//! list because the list *is* vertical — the arrows should point the way the
//! selection moves, and the knob is the horizontal thing (more to the right).
//!
//! The pointer works too, with the same hover, press and cursor the toolbar
//! has: a modal you can only drive from the keyboard is a modal that catches
//! the hand that reached for the mouse. **Clicking a row exports it** —
//! picking a format out of a list of formats is the whole question the dialog
//! asks, and answering it and then reaching for Enter is one step too many.
//!
//! M5 gave it two more lists. A video offers mp4 and webm, an audio file its
//! own five containers, and neither has a quality knob: §6 M5 fixes the
//! encoder settings per container (crf 18 / preset medium for H.264, crf 31
//! for VP9) and a quick look that asks you to pick a crf has stopped being
//! one. The dialog is otherwise identical — same rows, same keys, same
//! preview of the exact filename.

use dlv_doc::animsave::{AnimFormat, ANIM_AVIF_DEFAULT_CRF, ANIM_AVIF_DEFAULT_SPEED};
use dlv_doc::save::{Format, AVIF_DEFAULT_CRF, AVIF_DEFAULT_SPEED, JPEG_DEFAULT_QUALITY};
use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use crate::videoexport::{AudioOnly, Container};

use super::hover::{pressed_rect, Hovers};
use super::{card, ACCENT, CARD_PADDING, CARD_ROUNDING, FONT_SIZE, TEXT, TEXT_DIM};

const WIDTH: f32 = 330.0;
const ROW_H: f32 = 30.0;
const HEADER_H: f32 = 26.0;
const FOOTER_H: f32 = 42.0;

/// What kind of document is being exported — which decides the row list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Still,
    /// An animated still (§6 M6). Its four animated formats, plus the one
    /// genuinely useful non-animated answer: the frame on screen, as a PNG.
    Animated,
    Video,
    Audio,
}

/// The row that means "not the animation — the frame I am looking at".
pub const FRAME_ROW: &str = "png frame";

impl Media {
    /// The rows, in order.
    pub fn kinds(self) -> &'static [&'static str] {
        match self {
            Media::Still => &["png", "jpeg", "avif"],
            // avif first: §6 M6 asks for "animated avif (optimized/small)" as
            // the headline export, and it is the smallest by a distance.
            Media::Animated => &["avif", "gif", "webp", "apng", FRAME_ROW],
            Media::Video => &["mp4", "webm"],
            Media::Audio => &["m4a", "mp3", "opus", "flac", "wav"],
        }
    }
}

/// The dialog's state. Absent when it is not up.
pub struct ExportDialog {
    pub media: Media,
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
            media: Media::Still,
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

    /// An animated still's dialog, opened on the format it already is.
    pub fn for_animation(suggested: AnimFormat) -> ExportDialog {
        let want = suggested.label();
        ExportDialog {
            media: Media::Animated,
            row: Media::Animated
                .kinds()
                .iter()
                .position(|k| *k == want)
                .unwrap_or(0),
            quality: JPEG_DEFAULT_QUALITY,
            crf: ANIM_AVIF_DEFAULT_CRF,
        }
    }

    /// The animated format this dialog would write, or `None` for the
    /// "current frame" row, which is a *still* save.
    pub fn anim_format(&self) -> Option<AnimFormat> {
        match self.kinds().get(self.row).copied() {
            Some("gif") => Some(AnimFormat::Gif),
            Some("apng") => Some(AnimFormat::Apng),
            Some("webp") => Some(AnimFormat::Webp),
            Some("avif") => Some(AnimFormat::Avif {
                crf: self.crf,
                speed: ANIM_AVIF_DEFAULT_SPEED,
            }),
            _ => None,
        }
    }

    /// A temporal document's dialog, opened on the container it already is.
    pub fn for_container(media: Media, suggested: Container) -> ExportDialog {
        let want = suggested.label();
        ExportDialog {
            media,
            row: media.kinds().iter().position(|k| *k == want).unwrap_or(0),
            quality: JPEG_DEFAULT_QUALITY,
            crf: AVIF_DEFAULT_CRF,
        }
    }

    fn kinds(&self) -> &'static [&'static str] {
        self.media.kinds()
    }

    /// Select by name — what the `DLV_DEBUG_CMDS` `export=avif` step uses (§8).
    pub fn select(&mut self, name: &str) -> bool {
        match self.kinds().iter().position(|k| *k == name) {
            Some(i) => {
                self.row = i;
                true
            }
            None => false,
        }
    }

    /// The container a temporal export writes. Meaningless for a still, where
    /// [`ExportDialog::format`] is the answer instead.
    pub fn container(&self) -> Container {
        match (self.media, self.kinds().get(self.row).copied()) {
            (Media::Video, Some("webm")) => Container::Webm,
            (Media::Video, _) => Container::Mp4,
            (Media::Audio, Some("mp3")) => Container::Audio(AudioOnly::Mp3),
            (Media::Audio, Some("opus")) => Container::Audio(AudioOnly::Opus),
            (Media::Audio, Some("flac")) => Container::Audio(AudioOnly::Flac),
            (Media::Audio, Some("wav")) => Container::Audio(AudioOnly::Wav),
            _ => Container::Audio(AudioOnly::M4a),
        }
    }

    /// The extension the preview filename should wear.
    pub fn ext(&self) -> &'static str {
        match self.media {
            Media::Still => self.format().ext(),
            Media::Animated => match self.anim_format() {
                Some(f) => f.ext(),
                None => "png",
            },
            _ => self.container().ext(),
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

    /// `↑`/`↓` — walk the list, wrapping at both ends.
    pub fn step_row(&mut self, delta: i32) {
        self.row = (self.row as i32 + delta).rem_euclid(self.kinds().len() as i32) as usize;
    }

    /// `←`/`→`. "More" always means "better looking, bigger file", which for
    /// avif means a *lower* crf — the dialog owns that inversion so nobody
    /// has to remember it.
    pub fn step_value(&mut self, delta: i32) {
        match self.media {
            Media::Still => match self.row {
                1 => self.quality = (self.quality as i32 + delta * 5).clamp(10, 100) as u8,
                2 => self.crf = (self.crf as i32 - delta * 2).clamp(10, 55) as u8,
                _ => {}
            },
            // The animated dialog has exactly one knob, and it is avif's crf —
            // the gif, apng and webp encoders take their settings from what
            // the picture *is* (`animsave` picks webp's mode from whether the
            // animation has transparency at all), not from a slider.
            Media::Animated => {
                if matches!(self.anim_format(), Some(AnimFormat::Avif { .. })) {
                    self.crf = (self.crf as i32 - delta * 2).clamp(10, 55) as u8;
                }
            }
            _ => {}
        }
    }

    /// The label for the knob, or `None` for a format that has none.
    pub fn value_label(&self) -> Option<String> {
        match self.media {
            Media::Still => match self.row {
                1 => Some(format!("quality {}", self.quality)),
                2 => Some(format!("crf {} · speed {AVIF_DEFAULT_SPEED}", self.crf)),
                _ => None,
            },
            Media::Animated => match self.kinds().get(self.row).copied() {
                Some("avif") => Some(format!("crf {} · no alpha", self.crf)),
                Some("gif") => Some("256 colours".to_string()),
                Some("apng") => Some("lossless".to_string()),
                Some("webp") => Some("keeps alpha".to_string()),
                Some(FRAME_ROW) => Some("the frame on screen".to_string()),
                _ => None,
            },
            _ => None,
        }
    }
}

fn rect(area: Rect, rows: usize) -> Rect {
    let height = CARD_PADDING * 2.0 + HEADER_H + rows as f32 * ROW_H + FOOTER_H;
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
pub fn hit(area: Rect, dialog: &ExportDialog, pos: egui::Pos2) -> Option<usize> {
    let rows = dialog.kinds().len();
    let panel = rect(area, rows);
    (0..rows).find(|&i| row_rect(panel, i).contains(pos))
}

pub fn covers(area: Rect, dialog: &ExportDialog, pos: egui::Pos2) -> bool {
    rect(area, dialog.kinds().len()).contains(pos)
}

/// `filename` is what would be written if Enter were pressed now.
pub fn draw(
    painter: &Painter,
    area: Rect,
    dialog: &ExportDialog,
    filename: &str,
    hovers: &Hovers,
) {
    // A scrim: this is a modal, and the picture behind it is not what the eye
    // should be on.
    painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
    let panel = rect(area, dialog.kinds().len());
    // Opaque under the usual card, like the help sheet: a modal asking a
    // question should not have the answer's own picture showing through it.
    painter.rect_filled(
        panel,
        CornerRadius::same(CARD_ROUNDING),
        Color32::from_rgb(16, 16, 20),
    );
    card(painter, panel);

    painter.text(
        egui::pos2(panel.left() + CARD_PADDING, panel.top() + CARD_PADDING),
        Align2::LEFT_TOP,
        "Export",
        FontId::proportional(13.0),
        TEXT,
    );

    for (i, kind) in dialog.kinds().iter().enumerate() {
        let selected = i == dialog.row;
        let key = crate::ui::editbar::Hit::ExportRow(i);
        let (hover, press) = (hovers.hover(key), hovers.press(key));
        // The same press the toolbar's buttons wear: a fixed-pixel squeeze and
        // a nudge down, snapped in and eased out (`ui::hover`).
        let r = pressed_rect(row_rect(panel, i), press);
        if selected {
            painter.rect_filled(
                r,
                CornerRadius::same(6),
                Color32::from_rgba_unmultiplied(126, 178, 255, 34 + (24.0 * hover) as u8),
            );
        } else if hover > 0.0 {
            painter.rect_filled(
                r,
                CornerRadius::same(6),
                Color32::from_rgba_unmultiplied(255, 255, 255, (20.0 * hover) as u8),
            );
        }
        let dim = Color32::from_rgb(
            (TEXT_DIM.r() as f32 + (TEXT.r() - TEXT_DIM.r()) as f32 * hover) as u8,
            (TEXT_DIM.g() as f32 + (TEXT.g() - TEXT_DIM.g()) as f32 * hover) as u8,
            (TEXT_DIM.b() as f32 + (TEXT.b() - TEXT_DIM.b()) as f32 * hover) as u8,
        );
        painter.text(
            egui::pos2(r.left() + CARD_PADDING / 2.0, r.center().y),
            Align2::LEFT_CENTER,
            *kind,
            FontId::proportional(FONT_SIZE),
            if selected { TEXT } else { dim },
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
        // Clear of the hint line below it: the two were 1–2 px apart at the
        // 11 pt/10 pt sizes and touched on the five-row lists (M6's animated
        // dialog and M5's audio one).
        egui::pos2(panel.center().x, panel.bottom() - CARD_PADDING - 22.0),
        Align2::CENTER_CENTER,
        filename,
        FontId::proportional(11.0),
        TEXT_DIM,
    );
    painter.text(
        egui::pos2(panel.center().x, panel.bottom() - CARD_PADDING),
        Align2::CENTER_BOTTOM,
        if dialog.value_label().is_some() {
            "⏶⏷ format · ⏴⏵ quality · Enter or click to export · Esc cancel"
        } else {
            "⏶⏷ format · Enter or click to export · Esc cancel"
        },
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

    /// The arrows point the way the thing they move goes: the list is vertical,
    /// so `↑`/`↓` walk it, and the knob is "more to the right".
    #[test]
    fn up_and_down_walk_the_list_and_left_and_right_turn_the_knob() {
        let mut d = ExportDialog::new(Format::Jpeg(JPEG_DEFAULT_QUALITY));
        let before = d.quality;
        // `step_row` is what the vertical arrows call, `step_value` the
        // horizontal pair — the router wires them that way round, and swapping
        // them is exactly the bug this test exists to catch.
        d.step_row(1);
        assert_eq!(d.row, 2, "down moves to the next format");
        assert_eq!(d.quality, before, "walking the list must not touch a knob");
        d.step_row(-1);
        assert_eq!(d.row, 1);
        d.step_value(1);
        assert!(d.quality > before, "right is more");
        assert_eq!(d.row, 1, "turning the knob must not move the list");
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
        let d = ExportDialog::new(Format::Png);
        for i in 0..d.kinds().len() {
            let r = row_rect(rect(area(), d.kinds().len()), i);
            assert_eq!(hit(area(), &d, r.center()), Some(i));
        }
        assert_eq!(hit(area(), &d, egui::pos2(10.0, 10.0)), None);
        assert!(covers(area(), &d, area().center()));
        assert!(!covers(area(), &d, egui::pos2(2.0, 2.0)));
    }

    /// A video's dialog is two rows, opens on the container the file already
    /// is, and has no quality knob to press.
    #[test]
    fn a_video_gets_mp4_and_webm() {
        let mut d = ExportDialog::for_container(Media::Video, Container::Webm);
        assert_eq!(d.kinds(), &["mp4", "webm"]);
        assert_eq!(d.row, 1);
        assert_eq!(d.container(), Container::Webm);
        assert_eq!(d.ext(), "webm");
        assert!(d.value_label().is_none());
        d.step_value(1);
        assert_eq!(d.container(), Container::Webm); // nothing to step
        d.step_row(1);
        assert_eq!(d.container(), Container::Mp4);
        // …and it wraps over two rows, not three.
        d.step_row(1);
        assert_eq!(d.container(), Container::Webm);
    }

    #[test]
    fn an_audio_file_gets_its_five_containers() {
        let d = ExportDialog::for_container(Media::Audio, Container::Audio(AudioOnly::Mp3));
        assert_eq!(d.kinds().len(), 5);
        assert_eq!(d.container(), Container::Audio(AudioOnly::Mp3));
        assert_eq!(d.ext(), "mp3");
        // Every row maps to a container whose extension is its own name.
        let mut d = d;
        for i in 0..5 {
            d.row = i;
            assert_eq!(d.ext(), d.kinds()[i]);
        }
    }

    /// §6 M6: the animated dialog offers the four animated formats plus the
    /// one still answer, opens on the format the file already is, and its
    /// only knob is avif's.
    #[test]
    fn an_animated_still_gets_its_four_formats_and_a_frame() {
        let mut d = ExportDialog::for_animation(AnimFormat::Gif);
        assert_eq!(d.kinds(), &["avif", "gif", "webp", "apng", FRAME_ROW]);
        assert_eq!(d.row, 1);
        assert_eq!(d.anim_format(), Some(AnimFormat::Gif));
        assert_eq!(d.ext(), "gif");
        // The last row is not an animation at all; it writes a png.
        d.row = 4;
        assert_eq!(d.anim_format(), None);
        assert_eq!(d.ext(), "png");
        // …and a webp source opens on webp.
        let d = ExportDialog::for_animation(AnimFormat::Webp);
        assert_eq!(d.anim_format(), Some(AnimFormat::Webp));
        assert_eq!(d.ext(), "webp");
    }

    /// Only avif has a number to press, and up still means better.
    #[test]
    fn the_animated_dialog_has_exactly_one_knob() {
        let mut d = ExportDialog::for_animation(AnimFormat::Avif {
            crf: ANIM_AVIF_DEFAULT_CRF,
            speed: ANIM_AVIF_DEFAULT_SPEED,
        });
        assert_eq!(d.row, 0);
        d.step_value(1);
        assert!(
            matches!(d.anim_format(), Some(AnimFormat::Avif { crf, .. }) if crf < ANIM_AVIF_DEFAULT_CRF)
        );
        // gif does not move.
        d.row = 1;
        let before = d.crf;
        d.step_value(1);
        assert_eq!(d.crf, before);
        assert_eq!(d.value_label().as_deref(), Some("256 colours"));
        // Every row has something to say about what it costs.
        for i in 0..d.kinds().len() {
            d.row = i;
            assert!(d.value_label().is_some(), "row {i} says nothing");
        }
    }

    /// The panel grows a row when the list does, and the hit test grows with
    /// it — a five-row audio dialog must not be clickable only three deep.
    #[test]
    fn the_panel_is_sized_by_its_own_list() {
        let audio = ExportDialog::for_container(Media::Audio, Container::Audio(AudioOnly::Wav));
        let video = ExportDialog::for_container(Media::Video, Container::Mp4);
        assert!(rect(area(), audio.kinds().len()).height() > rect(area(), video.kinds().len()).height());
        let r = row_rect(rect(area(), 5), 4);
        assert_eq!(hit(area(), &audio, r.center()), Some(4));
    }
}
