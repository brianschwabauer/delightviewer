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
/// A notice that is not a notice but a **state**: the half-typed cut, the
/// unsaved-edits question, the save that is still running. Each of those is
/// describing something that is true right now and will go on being true until
/// the user does something about it, and a message that expires while its
/// subject is still on screen is a message that lied by leaving.
///
/// Effectively forever — the toast is replaced or cleared by whatever ends the
/// state, never by the clock.
pub const STICKY_LIFETIME: Duration = Duration::from_secs(60 * 60 * 24);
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
    /// True for a toast that describes a *state* rather than an event: it does
    /// not fade, and it is taken down by whatever ends the state.
    sticky: bool,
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
            sticky: false,
            undo_rect: None,
        });
    }

    /// A toast that stays up until something ends the state it describes
    /// ([`STICKY_LIFETIME`]). Replacing it is what `notify` already does, so
    /// the *next* message clears it whatever kind that message is.
    pub fn notify_sticky(&mut self, message: impl Into<String>, error: bool) {
        self.current = Some(Toast {
            message: message.into(),
            error,
            undo: None,
            born: Instant::now(),
            lifetime: STICKY_LIFETIME,
            sticky: true,
            undo_rect: None,
        });
    }

    /// Take down a sticky toast, if that is what is up. Used where the state a
    /// sticky toast describes ends without a message of its own — `Esc` out of
    /// a half-typed cut, say, which cancels the thing the toast was about.
    pub fn clear_sticky(&mut self) -> bool {
        if self.current.as_ref().is_some_and(|t| t.sticky) {
            self.current = None;
            return true;
        }
        false
    }

    /// A toast that offers to put something back.
    pub fn notify_undoable(&mut self, message: impl Into<String>, undo: Undoable) {
        self.current = Some(Toast {
            message: message.into(),
            error: false,
            undo: Some(undo),
            born: Instant::now(),
            lifetime: UNDO_LIFETIME,
            sticky: false,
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
        // A sticky toast has no clock to keep: it is not going to expire, not
        // going to fade, and asking for a repaint every 16 ms to redraw the
        // identical plate would hold the event loop open for as long as it is
        // up — which for a half-typed cut is as long as you are thinking.
        if toast.sticky {
            return None;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A sticky toast outlives every clock a plain notice answers to, and asks
    /// for no repaints while it waits.
    #[test]
    fn a_sticky_toast_does_not_expire_or_spin_the_event_loop() {
        let mut toasts = Toasts::new();
        toasts.notify_sticky("Cut from 0:02.4 — X again to end", false);
        let long_after = Instant::now() + NOTICE_LIFETIME * 4;
        assert!(toasts.next_repaint(long_after).is_none());

        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
            toasts.draw(ui.painter(), area, long_after, 0.0);
        });
        assert!(toasts.is_showing(), "a sticky toast must survive its own draw");

        // …and the state ending takes it down.
        assert!(toasts.clear_sticky());
        assert!(!toasts.is_showing());
    }

    /// `clear_sticky` is for sticky toasts alone — a save's "Saved x.png" is
    /// not something an unrelated Esc should be able to wipe.
    #[test]
    fn clearing_sticky_leaves_a_plain_notice_alone() {
        let mut toasts = Toasts::new();
        toasts.notify("Saved shot-v1.png", false);
        assert!(!toasts.clear_sticky());
        assert!(toasts.is_showing());
    }
}
