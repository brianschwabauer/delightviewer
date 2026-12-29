//! Tooltips: one state for the whole app, so every control that has one
//! behaves as one family.
//!
//! **A control says it has one while it is being drawn** — [`target`], with
//! the rectangle it occupies, what it is called and the key that reaches it —
//! and once the frame is drawn [`finish`] decides which of them, if any, is
//! under the pointer and draws its card over everything. Nothing has to be
//! threaded through: the targets are kept in the egui context's own memory,
//! so anything with a `Context` (any painter has one) can register.
//!
//! **The rules** are the desktop's. A tip shows once the pointer has rested
//! on its control for [`DELAY`]. Once one has shown, the next is instant:
//! moving onto another control within [`GRACE`] of leaving the last shows its
//! tip at once, which is what lets a hand read a toolbar by sweeping across
//! it. A press, any key and leaving the control all put it away, and a
//! control pressed or typed over does not show its tip again until the
//! pointer has left it. A tip is for the mouse: a touch never shows one, and
//! the pointer a tap leaves behind is not a hover.
//!
//! **The key is read from the live keymap** when the card is drawn, so a
//! rebinding in `keymap.toml` is what the tip teaches.

use std::hash::Hash;

use egui::{
    Align2, Color32, FontId, Id, LayerId, Order, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2,
};

use crate::command::Command;
use crate::keymap::Keymap;

use super::{key_font, CARD_BG, CARD_EDGE, TEXT, TEXT_DIM};

/// How long the pointer rests on a control before its tip shows.
pub const DELAY: f64 = 0.5;
/// How soon after leaving a shown tip another one shows at once.
pub const GRACE: f64 = 0.4;
/// The card's fade in.
pub const FADE_IN: f64 = 0.12;

/// The card: its corners, its type, its padding and height. A key cap sits
/// [`CAP_INSET`] inside the card's edge, so its corners are concentric with
/// the card's.
const RADIUS: f32 = 8.0;
const FONT: f32 = 12.0;
const PAD_X: f32 = 10.0;
const HEIGHT: f32 = 26.0;
const CAP_INSET: f32 = 4.0;
const CAP_RADIUS: f32 = RADIUS - CAP_INSET;
const CAP_FONT: f32 = 11.0;
const CAP_PAD_X: f32 = 5.0;
/// Between the label and the key, and between two caps.
const GAP: f32 = 8.0;
const CAP_GAP: f32 = 3.0;
/// From the control's edge to the card, and the window's edge it keeps off.
const OFFSET: f32 = 6.0;
const EDGE: f32 = 4.0;

const CAP_FILL: Color32 = Color32::from_rgb(41, 46, 66);

/// What a tip says after its label.
#[derive(Debug, Clone, PartialEq)]
pub enum Shortcut {
    None,
    /// The key bound to this command, as the keymap has it now — drawn as
    /// key caps.
    Command(Command),
    /// The same, pressed twice.
    Twice(Command),
    /// A gesture rather than a key ("drag", "hold", "1–9") — drawn as dim
    /// text.
    Text(String),
}

impl From<Command> for Shortcut {
    fn from(c: Command) -> Shortcut {
        Shortcut::Command(c)
    }
}

impl From<&str> for Shortcut {
    fn from(s: &str) -> Shortcut {
        Shortcut::Text(s.to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Target {
    id: Id,
    rect: Rect,
    label: String,
    shortcut: Shortcut,
}

/// The timing, kept from frame to frame — everything but the egui clock and
/// the pointer, so it can be tested without a context.
#[derive(Debug, Clone, Default, PartialEq)]
struct Clock {
    /// The control under the pointer, and since when.
    hover: Option<(Id, f64)>,
    /// The tip on screen, and since when (for its fade).
    shown: Option<(Id, f64)>,
    /// When the last tip on screen was left, for the instant next one.
    left_at: Option<f64>,
    /// A control pressed or typed over: no tip until the pointer leaves it.
    quiet: Option<Id>,
}

/// One frame's input, as the clock needs it.
#[derive(Debug, Clone, Copy, Default)]
struct Frame {
    now: f64,
    under: Option<Id>,
    /// A button went down, or a key.
    dismiss: bool,
}

impl Clock {
    /// Advance one frame. Returns how long until something changes on its
    /// own, when something is waiting (a delay running out, a fade).
    fn step(&mut self, f: Frame) -> Option<f64> {
        if self.hover.map(|(id, _)| id) != f.under {
            self.hover = f.under.map(|id| (id, f.now));
        }
        if self.quiet.is_some() && self.quiet != f.under {
            self.quiet = None;
        }
        if let Some((id, _)) = self.shown {
            if Some(id) != f.under {
                self.shown = None;
                self.left_at = Some(f.now);
            }
        }
        if f.dismiss {
            if self.shown.take().is_some() {
                self.left_at = None;
            }
            self.quiet = f.under;
            return None;
        }
        let (id, since) = self.hover?;
        if self.quiet == Some(id) {
            return None;
        }
        if let Some((_, at)) = self.shown {
            return (f.now - at < FADE_IN).then_some(0.0);
        }
        let warm = self.left_at.is_some_and(|at| f.now - at <= GRACE);
        if warm {
            // Straight in, at full strength: the hand is sweeping, and a
            // fade on every control it crosses would read as lag.
            self.shown = Some((id, f.now - FADE_IN));
            return None;
        }
        if f.now - since >= DELAY {
            self.shown = Some((id, f.now));
            return Some(0.0);
        }
        Some(DELAY - (f.now - since))
    }

    /// The tip's opacity now, if one is up.
    fn alpha(&self, now: f64) -> Option<(Id, f32)> {
        self.shown
            .map(|(id, at)| (id, (((now - at) / FADE_IN) as f32).clamp(0.0, 1.0)))
    }
}

#[derive(Debug, Clone, Default)]
struct State {
    targets: Vec<Target>,
    clock: Clock,
    /// The last pointer was a finger.
    touch: bool,
}

fn state_id() -> Id {
    Id::new("dlv-tooltip")
}

/// Say that the control drawn at `rect` has a tip: `label`, then
/// `shortcut`. Call it while drawing, every frame the control is on screen;
/// one drawn later wins where two overlap, as it does for the eye.
pub fn target(
    ctx: &egui::Context,
    id: impl Hash + std::fmt::Debug,
    rect: Rect,
    label: impl Into<String>,
    shortcut: impl Into<Shortcut>,
) {
    let t = Target {
        id: Id::new(("dlv-tip", id)),
        rect,
        label: label.into(),
        shortcut: shortcut.into(),
    };
    ctx.data_mut(|d| {
        d.get_temp_mut_or_default::<State>(state_id())
            .targets
            .push(t)
    });
}

/// The frame's end: pick the target under the pointer, run the clock, and
/// draw the tip that is up. `enabled` is false while something modal has the
/// pointer — a control under a scrim has no tip to give.
pub fn finish(ctx: &egui::Context, window: Rect, keymap: &Keymap, enabled: bool) {
    let mut state =
        ctx.data_mut(|d| std::mem::take(d.get_temp_mut_or_default::<State>(state_id())));
    let targets = std::mem::take(&mut state.targets);
    let (now, pos, dismiss, touched, moved) = ctx.input(|i| {
        let touched = i
            .events
            .iter()
            .any(|e| matches!(e, egui::Event::Touch { .. }));
        let moved = i
            .events
            .iter()
            .any(|e| matches!(e, egui::Event::PointerMoved(_)));
        let key = i
            .events
            .iter()
            .any(|e| matches!(e, egui::Event::Key { pressed: true, .. }));
        (
            i.time,
            i.pointer.hover_pos(),
            i.pointer.any_pressed() || key,
            touched,
            moved,
        )
    });
    if touched || ctx.input(|i| i.any_touches()) {
        state.touch = true;
    } else if moved {
        state.touch = false;
    }
    let under = match (enabled && !state.touch, pos) {
        (true, Some(pos)) => targets.iter().rev().find(|t| t.rect.contains(pos)),
        _ => None,
    };
    let wait = state.clock.step(Frame {
        now,
        under: under.map(|t| t.id),
        dismiss,
    });
    match wait {
        Some(w) if w <= 0.0 => ctx.request_repaint(),
        Some(w) => ctx.request_repaint_after(std::time::Duration::from_secs_f64(w)),
        None => {}
    }
    if let (Some((id, alpha)), Some(t)) = (state.clock.alpha(now), under) {
        if t.id == id && alpha > 0.0 {
            if alpha < 1.0 {
                ctx.request_repaint();
            }
            let painter = ctx.layer_painter(LayerId::new(Order::Tooltip, state_id()));
            let keys = match &t.shortcut {
                Shortcut::Command(c) => keymap.binding_label(*c).map(Keys::Caps),
                Shortcut::Twice(c) => keymap
                    .binding_label(*c)
                    .map(|k| Keys::Caps(format!("{k} {k}"))),
                Shortcut::Text(s) => Some(Keys::Text(s.clone())),
                Shortcut::None => None,
            };
            draw(&painter, window, t.rect, &t.label, keys.as_ref(), alpha);
        }
    }
    ctx.data_mut(|d| *d.get_temp_mut_or_default::<State>(state_id()) = state);
}

/// What follows the label on the card.
enum Keys {
    /// A binding as `Keymap::binding_label` writes it: a cap per chord.
    Caps(String),
    Text(String),
}

/// Where the card goes for a control at `anchor`: centered under it, kept
/// [`EDGE`] inside the window, and above the control when there is no room
/// below.
fn place(window: Rect, anchor: Rect, size: Vec2) -> Rect {
    let mut y = anchor.max.y + OFFSET;
    if y + size.y > window.max.y - EDGE {
        y = anchor.min.y - OFFSET - size.y;
    }
    let x = (anchor.center().x - size.x / 2.0)
        .min(window.max.x - EDGE - size.x)
        .max(window.min.x + EDGE);
    let y = y.min(window.max.y - EDGE - size.y).max(window.min.y + EDGE);
    Rect::from_min_size(Pos2::new(x, y), size)
}

fn draw(
    painter: &Painter,
    window: Rect,
    anchor: Rect,
    label: &str,
    keys: Option<&Keys>,
    alpha: f32,
) {
    let fade = |c: Color32| c.gamma_multiply(alpha);
    let text = painter.layout_no_wrap(label.to_string(), FontId::proportional(FONT), TEXT);
    let caps: Vec<_> = match keys {
        Some(Keys::Caps(binding)) => binding
            .split(' ')
            .filter(|c| !c.is_empty())
            .map(|c| painter.layout_no_wrap(c.to_string(), key_font(CAP_FONT), TEXT_DIM))
            .collect(),
        _ => Vec::new(),
    };
    let dim = match keys {
        Some(Keys::Text(s)) => {
            Some(painter.layout_no_wrap(s.clone(), FontId::proportional(FONT), TEXT_DIM))
        }
        _ => None,
    };
    let caps_w: f32 = caps
        .iter()
        .map(|g| g.size().x + 2.0 * CAP_PAD_X)
        .sum::<f32>()
        + CAP_GAP * caps.len().saturating_sub(1) as f32;
    let after = match (&dim, caps.is_empty()) {
        (Some(g), _) => GAP + g.size().x,
        (None, false) => GAP + caps_w,
        (None, true) => 0.0,
    };
    // A card that ends in a cap keeps the cap's inset on its right too, so
    // the cap sits concentric in the corner.
    let right_pad = if caps.is_empty() { PAD_X } else { CAP_INSET };
    let size = Vec2::new(PAD_X + text.size().x + after + right_pad, HEIGHT);
    let card = place(window, anchor, size);
    painter.rect_filled(card, RADIUS, fade(CARD_BG));
    painter.rect_stroke(
        card,
        RADIUS,
        Stroke::new(1.0, fade(CARD_EDGE)),
        StrokeKind::Inside,
    );
    let cy = card.center().y;
    let x = card.min.x + PAD_X;
    painter.galley(
        Pos2::new(x, cy - text.size().y / 2.0),
        text.clone(),
        fade(TEXT),
    );
    let mut x = x + text.size().x + GAP;
    if let Some(g) = dim {
        painter.galley(Pos2::new(x, cy - g.size().y / 2.0), g, fade(TEXT_DIM));
        return;
    }
    for g in caps {
        let cap = Rect::from_min_size(
            Pos2::new(x, card.min.y + CAP_INSET),
            Vec2::new(g.size().x + 2.0 * CAP_PAD_X, HEIGHT - 2.0 * CAP_INSET),
        );
        painter.rect_filled(cap, CAP_RADIUS, fade(CAP_FILL));
        painter.text(
            cap.center(),
            Align2::CENTER_CENTER,
            g.text(),
            key_font(CAP_FONT),
            fade(TEXT_DIM.lerp_to_gamma(TEXT, 0.4)),
        );
        x = cap.max.x + CAP_GAP;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(now: f64, under: Option<u64>) -> Frame {
        Frame {
            now,
            under: under.map(Id::new),
            dismiss: false,
        }
    }

    fn shown(c: &Clock) -> Option<Id> {
        c.shown.map(|(id, _)| id)
    }

    /// Half a second's rest shows a tip, fading in; leaving puts it away.
    #[test]
    fn a_tip_waits_for_the_pointer_to_rest() {
        let mut c = Clock::default();
        assert_eq!(c.step(at(0.0, Some(1))), Some(DELAY));
        assert_eq!(
            c.step(at(0.3, Some(1))).map(|w| (w * 10.0).round()),
            Some(2.0)
        );
        assert_eq!(shown(&c), None);
        c.step(at(0.5, Some(1)));
        assert_eq!(shown(&c), Some(Id::new(1u64)));
        assert_eq!(c.alpha(0.5).map(|(_, a)| a), Some(0.0), "it fades in");
        assert_eq!(c.alpha(0.5 + FADE_IN).map(|(_, a)| a), Some(1.0));
        c.step(at(0.8, None));
        assert_eq!(shown(&c), None, "gone on leave");
    }

    /// Once a tip has shown, the next control's shows at once — but only
    /// soon after leaving the last.
    #[test]
    fn the_next_tip_is_instant_after_one_has_shown() {
        let mut c = Clock::default();
        c.step(at(0.0, Some(1)));
        c.step(at(0.6, Some(1)));
        c.step(at(0.7, None));
        c.step(at(0.9, Some(2)));
        assert_eq!(shown(&c), Some(Id::new(2u64)), "within the grace: at once");
        assert_eq!(c.alpha(0.9).map(|(_, a)| a), Some(1.0), "and no fade");
        // Straight from one control onto the next works the same way.
        c.step(at(1.0, Some(3)));
        assert_eq!(shown(&c), Some(Id::new(3u64)));
        // Too long between them: the delay again.
        c.step(at(1.1, None));
        c.step(at(1.6, Some(4)));
        assert_eq!(shown(&c), None);
        c.step(at(2.1, Some(4)));
        assert_eq!(shown(&c), Some(Id::new(4u64)));
    }

    /// A press or a key puts the tip away, and the control keeps quiet until
    /// the pointer has left it; the press also ends the instant run.
    #[test]
    fn a_press_or_a_key_puts_it_away_until_the_pointer_leaves() {
        let mut c = Clock::default();
        c.step(at(0.0, Some(1)));
        c.step(at(0.6, Some(1)));
        assert!(shown(&c).is_some());
        c.step(Frame {
            dismiss: true,
            ..at(0.7, Some(1))
        });
        assert_eq!(shown(&c), None);
        c.step(at(2.0, Some(1)));
        assert_eq!(shown(&c), None, "quiet while the pointer stays");
        c.step(at(2.1, Some(2)));
        assert_eq!(shown(&c), None, "a press ends the instant run");
        c.step(at(2.6, Some(2)));
        assert_eq!(shown(&c), Some(Id::new(2u64)));
        c.step(at(2.7, None));
        c.step(at(2.8, Some(1)));
        assert_eq!(
            shown(&c),
            Some(Id::new(1u64)),
            "left, and back: its own again"
        );
    }

    /// The card goes under its control and stays inside the window, flipping
    /// above when there is no room below.
    #[test]
    fn the_card_is_kept_inside_the_window() {
        let window = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let size = Vec2::new(120.0, HEIGHT);
        let under = place(
            window,
            Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::splat(30.0)),
            size,
        );
        assert_eq!(under.min.y, 130.0 + OFFSET);
        assert!((under.center().x - 115.0).abs() < 1e-3);
        let corner = place(
            window,
            Rect::from_min_size(Pos2::new(780.0, 590.0), Vec2::splat(10.0)),
            size,
        );
        assert!(window.shrink(EDGE - 1e-3).contains_rect(corner));
        assert!(corner.max.y <= 590.0, "above it, at the bottom edge");
    }
}
