//! Toasts (§6 M1): the bottom-centre notice a file operation leaves behind,
//! and the undo affordance the trash needs.
//!
//! One toast at a time. A viewer that shows two stacked notices is a viewer
//! that has stopped being a quick look; the newest message replaces whatever
//! was there, which is also what the eye expects when it caused both.

use std::time::{Duration, Instant};

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use crate::fileops::Trashed;

use super::{card, text_width, ACCENT, CARD_PADDING, DANGER, FONT_SIZE, MARGIN, TEXT};

/// How long an undoable toast stays up (§6 M1: "within ~8 s").
pub const UNDO_LIFETIME: Duration = Duration::from_secs(8);
/// Plain notices go away faster — there is nothing to decide.
pub const NOTICE_LIFETIME: Duration = Duration::from_millis(2200);
/// The fade at the end of a toast's life.
const FADE: Duration = Duration::from_millis(250);

const HEIGHT: f32 = 34.0;
const UNDO_LABEL: &str = "Undo";
const UNDO_GAP: f32 = 14.0;

/// What an undo would put back.
#[derive(Debug, Clone)]
pub enum Undoable {
    Trash(Trashed),
}

/// The single live toast.
pub struct Toast {
    pub message: String,
    pub error: bool,
    pub undo: Option<Undoable>,
    born: Instant,
    lifetime: Duration,
    /// Where the Undo button was last drawn, for hit-testing a click.
    undo_rect: Option<Rect>,
}

#[derive(Default)]
pub struct Toasts {
    current: Option<Toast>,
}

impl Toasts {
    pub fn new() -> Toasts {
        Toasts::default()
    }

    pub fn notify(&mut self, message: impl Into<String>, error: bool) {
        self.current = Some(Toast {
            message: message.into(),
            error,
            undo: None,
            born: Instant::now(),
            lifetime: NOTICE_LIFETIME,
            undo_rect: None,
        });
    }

    /// A toast that offers to put something back.
    pub fn notify_undoable(&mut self, message: impl Into<String>, undo: Undoable) {
        self.current = Some(Toast {
            message: message.into(),
            error: false,
            undo: Some(undo),
            born: Instant::now(),
            lifetime: UNDO_LIFETIME,
            undo_rect: None,
        });
    }

    pub fn clear(&mut self) {
        self.current = None;
    }

    pub fn is_showing(&self) -> bool {
        self.current.is_some()
    }

    /// Take the pending undo, clearing the toast with it.
    pub fn take_undo(&mut self) -> Option<Undoable> {
        let undo = self.current.as_mut()?.undo.take()?;
        self.current = None;
        Some(undo)
    }

    /// Did `pos` land on the Undo button as it was last drawn?
    pub fn undo_hit(&self, pos: egui::Pos2) -> bool {
        self.current
            .as_ref()
            .and_then(|t| t.undo_rect)
            .is_some_and(|r| r.contains(pos))
    }

    /// When the next repaint is needed, so a toast fades and expires on time
    /// even in a viewer that otherwise only redraws on input.
    pub fn next_repaint(&self, now: Instant) -> Option<Duration> {
        let toast = self.current.as_ref()?;
        let age = now.duration_since(toast.born);
        (age < toast.lifetime).then(|| Duration::from_millis(16))
    }

    /// Draw the toast and retire it once its life is over.
    /// `lift` is how far up to move the toast so it does not land on top of
    /// something else — the transport strip, whose position bar is now also
    /// the trim timeline, and covering a timeline with a message *about* the
    /// timeline is the one place a bottom-centre toast cannot go.
    pub fn draw(&mut self, painter: &Painter, area: Rect, now: Instant, lift: f32) {
        let Some(toast) = &mut self.current else {
            return;
        };
        let age = now.duration_since(toast.born);
        if age >= toast.lifetime {
            self.current = None;
            return;
        }
        // Fade over the last FADE of the lifetime.
        let remaining = toast.lifetime.saturating_sub(age);
        let alpha = if remaining < FADE {
            remaining.as_secs_f32() / FADE.as_secs_f32()
        } else {
            1.0
        };
        let a = |c: Color32| {
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (alpha * 255.0) as u8)
        };

        let text_w = text_width(painter, &toast.message, FONT_SIZE);
        let undo_w = if toast.undo.is_some() {
            UNDO_GAP + text_width(painter, UNDO_LABEL, FONT_SIZE) + 16.0
        } else {
            0.0
        };
        let width = text_w + undo_w + CARD_PADDING * 2.0;
        let rect = Rect::from_center_size(
            egui::pos2(area.center().x, area.bottom() - MARGIN - HEIGHT / 2.0 - lift),
            Vec2::new(width, HEIGHT),
        );

        // The card is drawn at the toast's own alpha, so the whole thing fades
        // together rather than the text dissolving off a solid plate.
        if alpha >= 0.999 {
            card(painter, rect);
        } else {
            painter.rect_filled(
                rect,
                CornerRadius::same(super::CARD_ROUNDING),
                a(super::CARD_BG),
            );
            painter.rect_stroke(
                rect,
                CornerRadius::same(super::CARD_ROUNDING),
                Stroke::new(1.0, a(super::CARD_EDGE)),
                StrokeKind::Inside,
            );
        }

        let color = if toast.error { a(DANGER) } else { a(TEXT) };
        painter.text(
            egui::pos2(rect.left() + CARD_PADDING, rect.center().y),
            Align2::LEFT_CENTER,
            &toast.message,
            FontId::proportional(FONT_SIZE),
            color,
        );

        toast.undo_rect = None;
        if toast.undo.is_some() {
            let label_w = text_width(painter, UNDO_LABEL, FONT_SIZE);
            let button = Rect::from_min_size(
                egui::pos2(
                    rect.right() - CARD_PADDING - label_w - 16.0,
                    rect.center().y - 11.0,
                ),
                Vec2::new(label_w + 16.0, 22.0),
            );
            painter.rect_stroke(
                button,
                CornerRadius::same(6),
                Stroke::new(1.0, a(ACCENT)),
                StrokeKind::Inside,
            );
            painter.text(
                button.center(),
                Align2::CENTER_CENTER,
                UNDO_LABEL,
                FontId::proportional(FONT_SIZE),
                a(ACCENT),
            );
            toast.undo_rect = Some(button);
        }
    }
}
