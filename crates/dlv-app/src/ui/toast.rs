//! Toasts (§6 M1): the bottom-center notice a file operation leaves behind,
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
/// A toast that is a **question** — the unsaved-edits confirm, the permanent
/// delete confirm. Long enough to read and decide, short enough that walking
/// away is an answer (the safe one: doing nothing changes nothing).
pub const CONFIRM_LIFETIME: Duration = Duration::from_secs(5);
/// The fade at the end of a toast's life.
const FADE: Duration = Duration::from_millis(250);

const HEIGHT: f32 = 34.0;
const BUTTON_GAP: f32 = 14.0;

/// What an undo would put back.
#[derive(Debug, Clone)]
pub enum Undoable {
    Trash(Trashed),
}

/// What a click on a toast button asks for. The toast only reports the click;
/// the app decides what each of these means, the way it does for a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastAction {
    Undo,
    Save,
    Discard,
    Delete,
    /// Stop the save this toast is reporting on.
    Cancel,
}

struct Button {
    label: &'static str,
    action: ToastAction,
    /// Drawn in the danger color — the button whose click cannot be undone.
    danger: bool,
    /// Where it was last drawn, for hit-testing a click.
    rect: Option<Rect>,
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
    buttons: Vec<Button>,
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
            message: shown(message.into()),
            error,
            undo: None,
            born: Instant::now(),
            lifetime: NOTICE_LIFETIME,
            sticky: false,
            buttons: Vec::new(),
        });
    }

    /// A toast that stays up until something ends the state it describes
    /// ([`STICKY_LIFETIME`]). Replacing it is what `notify` already does, so
    /// the *next* message clears it whatever kind that message is.
    pub fn notify_sticky(&mut self, message: impl Into<String>, error: bool) {
        self.notify_sticky_with(message, error, &[]);
    }

    /// A sticky toast with something to press.
    ///
    /// The running-save toast is the case this exists for: it is a *state*
    /// (`notify_sticky`) and it is also the only place the save can be called
    /// off, so it needs both halves. A question's buttons expire with the
    /// question; these do not, because the thing they act on is still running.
    pub fn notify_sticky_with(
        &mut self,
        message: impl Into<String>,
        error: bool,
        buttons: &[(&'static str, ToastAction, bool)],
    ) {
        self.current = Some(Toast {
            message: shown(message.into()),
            error,
            undo: None,
            born: Instant::now(),
            lifetime: STICKY_LIFETIME,
            sticky: true,
            buttons: buttons
                .iter()
                .map(|&(label, action, danger)| Button {
                    label,
                    action,
                    danger,
                    rect: None,
                })
                .collect(),
        });
    }

    /// A question with buttons in it ([`CONFIRM_LIFETIME`]): each `(label,
    /// action, danger)` becomes a clickable button beside the message. The
    /// toast expiring unanswered must always be the do-nothing answer — the
    /// caller's state has to expire with it.
    pub fn notify_confirm(
        &mut self,
        message: impl Into<String>,
        buttons: &[(&'static str, ToastAction, bool)],
        error: bool,
    ) {
        self.current = Some(Toast {
            message: shown(message.into()),
            error,
            undo: None,
            born: Instant::now(),
            lifetime: CONFIRM_LIFETIME,
            sticky: false,
            buttons: buttons
                .iter()
                .map(|&(label, action, danger)| Button {
                    label,
                    action,
                    danger,
                    rect: None,
                })
                .collect(),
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

    /// Take down a sticky toast only if it is still the one saying
    /// `message` — the end of a state whose notice may since have been
    /// replaced by something with its own reason to stay up, like a running
    /// save's.
    pub fn clear_sticky_if(&mut self, message: &str) -> bool {
        if self
            .current
            .as_ref()
            .is_some_and(|t| t.sticky && t.message == message)
        {
            self.current = None;
            return true;
        }
        false
    }

    /// A toast that offers to put something back.
    pub fn notify_undoable(&mut self, message: impl Into<String>, undo: Undoable) {
        self.current = Some(Toast {
            message: shown(message.into()),
            error: false,
            undo: Some(undo),
            born: Instant::now(),
            lifetime: UNDO_LIFETIME,
            sticky: false,
            buttons: vec![Button {
                label: "Undo",
                action: ToastAction::Undo,
                danger: false,
                rect: None,
            }],
        });
    }

    /// `gio` has reported where the trashed file landed. Fill the URI into the
    /// offer that is up, if it is still that file's — the toast went up before
    /// `gio` started (`fileops::trash_async`), so this is the second half of one
    /// message rather than a new one.
    pub fn bind_trash_uri(&mut self, path: &std::path::Path, uri: Option<String>) {
        if let Some(Undoable::Trash(t)) = self.current.as_mut().and_then(|t| t.undo.as_mut()) {
            if t.original == path {
                t.set_uri(uri);
            }
        }
    }

    /// The trash this toast offered to undo did not happen. Take the offer down
    /// — leaving it up would be a button that puts back a file that never left.
    pub fn drop_trash(&mut self, path: &std::path::Path) {
        let is_this_one = matches!(
            self.current.as_ref().and_then(|t| t.undo.as_ref()),
            Some(Undoable::Trash(t)) if t.original == path
        );
        if is_this_one {
            self.current = None;
        }
    }

    pub fn clear(&mut self) {
        self.current = None;
    }

    /// What the toast up now says.
    #[cfg(test)]
    pub fn message(&self) -> Option<&str> {
        self.current.as_ref().map(|t| t.message.as_str())
    }

    pub fn is_showing(&self) -> bool {
        self.current.is_some()
    }

    /// Is an undo currently on offer?
    pub fn has_undo(&self) -> bool {
        self.current.as_ref().is_some_and(|t| t.undo.is_some())
    }

    /// Take the pending undo, clearing the toast with it.
    pub fn take_undo(&mut self) -> Option<Undoable> {
        let undo = self.current.as_mut()?.undo.take()?;
        self.current = None;
        Some(undo)
    }

    /// The button `pos` lands on, as the buttons were last drawn.
    pub fn button_hit(&self, pos: egui::Pos2) -> Option<ToastAction> {
        self.current
            .as_ref()?
            .buttons
            .iter()
            .find_map(|b| b.rect.filter(|r| r.contains(pos)).map(|_| b.action))
    }

    /// When the fade of the toast that is up begins — the one instant a *still*
    /// toast needs the event loop woken for.
    ///
    /// A toast has no fade-in: it is drawn at full alpha from the frame it is
    /// born until [`FADE`] before it expires, which for an undo is nearly eight
    /// seconds of redrawing a plate that is identical every time. So the plate
    /// asks for nothing while it sits there and asks for exactly one wake-up at
    /// the moment it starts to leave; from there
    /// [`is_animating`](Toasts::is_animating) carries it at full rate.
    pub fn fade_starts_at(&self, now: Instant) -> Option<Instant> {
        let toast = self.current.as_ref()?;
        // A sticky toast has no clock to keep: it is not going to expire and
        // not going to fade. It is taken down by whatever ends the state it
        // describes, which is an event like any other.
        if toast.sticky {
            return None;
        }
        let at = toast.born + toast.lifetime.saturating_sub(FADE);
        (at > now).then_some(at)
    }

    /// Is the toast's alpha actually changing this frame? True only inside the
    /// closing [`FADE`] — the only stretch of a toast's life that is animation
    /// rather than a picture that happens to be on screen.
    pub fn is_animating(&self, now: Instant) -> bool {
        let Some(toast) = self.current.as_ref() else {
            return false;
        };
        if toast.sticky {
            return false;
        }
        let age = now.duration_since(toast.born);
        age < toast.lifetime && toast.lifetime.saturating_sub(age) <= FADE
    }

    /// Draw the toast and retire it once its life is over.
    /// `lift` is how far up to move the toast so it does not land on top of
    /// something else — the transport strip, whose position bar is now also
    /// the trim timeline, and covering a timeline with a message *about* the
    /// timeline is the one place a bottom-center toast cannot go.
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
        let buttons_w: f32 = toast
            .buttons
            .iter()
            .map(|b| BUTTON_GAP + text_width(painter, b.label, FONT_SIZE) + 16.0)
            .sum();
        let width = text_w + buttons_w + CARD_PADDING * 2.0;
        let rect = Rect::from_center_size(
            egui::pos2(
                area.center().x,
                area.bottom() - MARGIN - HEIGHT / 2.0 - lift,
            ),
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

        // The buttons, right-aligned in the order given — last one flush with
        // the card's edge, so a lone Undo lands where it always has.
        let mut right = rect.right() - CARD_PADDING;
        for b in toast.buttons.iter_mut().rev() {
            let label_w = text_width(painter, b.label, FONT_SIZE);
            let button = Rect::from_min_size(
                egui::pos2(right - label_w - 16.0, rect.center().y - 11.0),
                Vec2::new(label_w + 16.0, 22.0),
            );
            let tint = if b.danger { DANGER } else { ACCENT };
            painter.rect_stroke(
                button,
                CornerRadius::same(6),
                Stroke::new(1.0, a(tint)),
                StrokeKind::Inside,
            );
            painter.text(
                button.center(),
                Align2::CENTER_CENTER,
                b.label,
                FontId::proportional(FONT_SIZE),
                a(tint),
            );
            b.rect = Some(button);
            right = button.left() - (BUTTON_GAP - 6.0);
        }
    }
}

/// A toast's text with the userinfo out of any URL in it
/// ([`dlv_doc::without_userinfo`]): an error about a live stream can carry its
/// URL, and the URL carries the camera's password.
fn shown(message: String) -> String {
    match dlv_doc::without_userinfo(&message) {
        std::borrow::Cow::Borrowed(_) => message,
        std::borrow::Cow::Owned(clean) => clean,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever a toast is handed, a URL's password is not what it shows.
    #[test]
    fn a_toast_never_shows_a_urls_userinfo() {
        let mut toasts = Toasts::new();
        toasts.notify("Trash failed: rtsp://admin:hunter2@cam/live: no", true);
        let shown = toasts.current.as_ref().map(|t| t.message.as_str());
        assert_eq!(shown, Some("Trash failed: rtsp://cam/live: no"));
        toasts.notify_sticky("Saved me@work.png", false);
        let shown = toasts.current.as_ref().map(|t| t.message.as_str());
        assert_eq!(shown, Some("Saved me@work.png"));
    }

    /// A sticky toast outlives every clock a plain notice answers to, and asks
    /// for no repaints while it waits.
    #[test]
    fn a_sticky_toast_does_not_expire_or_spin_the_event_loop() {
        let mut toasts = Toasts::new();
        toasts.notify_sticky("Cut from 0:02.4 — ' to end it", false);
        let long_after = Instant::now() + NOTICE_LIFETIME * 4;
        assert!(toasts.fade_starts_at(long_after).is_none());
        assert!(!toasts.is_animating(long_after));

        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
            toasts.draw(ui.painter(), area, long_after, 0.0);
        });
        assert!(
            toasts.is_showing(),
            "a sticky toast must survive its own draw"
        );

        // …and the state ending takes it down.
        assert!(toasts.clear_sticky());
        assert!(!toasts.is_showing());
    }

    /// A plate that is standing still costs nothing: the eight seconds an undo
    /// is up are one scheduled wake-up, and only the fade at the end is drawn
    /// at frame rate.
    #[test]
    fn a_still_toast_asks_for_one_wake_up_and_not_a_stream() {
        let mut toasts = Toasts::new();
        toasts.notify_confirm(
            "Delete permanently?",
            &[("Delete", ToastAction::Delete, true)],
            false,
        );
        let born = Instant::now();
        // The long middle: nothing moving, one deadline, at the fade.
        for t in [Duration::ZERO, CONFIRM_LIFETIME / 2] {
            assert!(!toasts.is_animating(born + t), "static at {t:?}");
            let at = toasts.fade_starts_at(born + t).expect("a fade to wake for");
            let scheduled = at.duration_since(born);
            assert!(
                scheduled.abs_diff(CONFIRM_LIFETIME - FADE) < Duration::from_millis(20),
                "woken at {scheduled:?}"
            );
        }
        // …and inside the fade it is the frame rate that carries it.
        let fading = born + CONFIRM_LIFETIME - FADE / 2;
        assert!(toasts.is_animating(fading));
        assert!(toasts.fade_starts_at(fading).is_none());
        // Once it is over there is nothing left to ask for.
        assert!(!toasts.is_animating(born + CONFIRM_LIFETIME + Duration::from_secs(1)));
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

    /// A confirm's buttons are clickable where they were drawn, expire with
    /// the toast, and the question dies unanswered at CONFIRM_LIFETIME.
    #[test]
    fn confirm_buttons_hit_where_they_were_drawn_and_expire() {
        let mut toasts = Toasts::new();
        toasts.notify_confirm(
            "Unsaved edits",
            &[
                ("Save", ToastAction::Save, false),
                ("Discard", ToastAction::Discard, true),
            ],
            false,
        );
        // Before a draw there is nothing to hit.
        assert_eq!(toasts.button_hit(egui::pos2(400.0, 570.0)), None);
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            toasts.draw(ui.painter(), area, Instant::now(), 0.0);
        });
        let rects: Vec<(Rect, ToastAction)> = toasts
            .current
            .as_ref()
            .expect("toast up")
            .buttons
            .iter()
            .map(|b| (b.rect.expect("drawn"), b.action))
            .collect();
        assert_eq!(rects.len(), 2);
        for (rect, action) in &rects {
            assert_eq!(toasts.button_hit(rect.center()), Some(*action));
        }
        // Discard was given last, so it sits rightmost.
        assert!(rects[1].0.left() > rects[0].0.right());
        // …and the whole question fades unanswered after CONFIRM_LIFETIME.
        let _ = ctx.run_ui(Default::default(), |ui| {
            toasts.draw(ui.painter(), area, Instant::now() + CONFIRM_LIFETIME, 0.0);
        });
        assert!(!toasts.is_showing());
    }
}
