//! Hover and press states for the hand-painted chrome — "instant in, animated
//! out" (`delightful-ui` §3, §4), implemented for a painter rather than for CSS.
//!
//! On the web those two rules are a `transition` on the base rule and an
//! override inside `:hover`. There is no cascade here: every control is a
//! rectangle somebody drew, so the fade has to be a number that lives between
//! frames. That is all this is — one 0…1 amount per control, snapped to 1 the
//! moment the pointer is over it and eased back to 0 over [`FADE`] once it is
//! not, so a quick sweep across the toolbar leaves the trail behind it that
//! makes the whole strip feel responsive.
//!
//! The press amount works the same way and for the same reason: a click is over
//! in 40 ms, and a depress that vanished with it would never be seen. It snaps
//! in on mouse-down and eases out over [`PRESS_FADE`] — the "release" half of
//! delightstack's `:active` transition.

use std::time::Instant;

use crate::ui::editbar::Hit;

/// What a control has to be for [`Hovers`] to track it: nothing but comparable
/// and cheap to copy. The toolbar's key is its [`Hit`]; the context menu's is
/// the row index, because a menu is built fresh each time it opens and a row
/// has no identity beyond where it is in the list.
pub trait Key: Copy + PartialEq {}
impl<T: Copy + PartialEq> Key for T {}

/// Hover fade-out, delightstack's 300 ms colour transition rounded to the
/// length that still reads as a trail rather than as lag.
pub const FADE: f32 = 0.24;
/// Press release. Quicker: the button is coming *back*, and a slow return
/// reads as a button that is stuck rather than one that is springing.
pub const PRESS_FADE: f32 = 0.16;

/// Below this an amount is zero — it stops the map growing without bound and
/// stops the app repainting forever for a fade nobody can see.
const EPSILON: f32 = 0.004;

pub struct Hovers<K: Key = Hit> {
    /// `(control, hover amount, press amount)`. A `Vec` rather than a map: the
    /// toolbar has a couple of dozen controls and at most a handful of them are
    /// ever warm at once.
    items: Vec<(K, f32, f32)>,
    last: Option<Instant>,
    /// What the last [`tick`](Hovers::tick) was told is under the pointer and
    /// under the button. Kept only so [`animating`](Hovers::animating) can tell
    /// a fade that is still running from an amount that has arrived and is
    /// being *held* there — a pointer resting on a button is not an animation,
    /// and asking for 60 frames a second to redraw the identical highlight is
    /// how an idle viewer ends up costing a battery.
    hot: Option<K>,
    pressed: Option<K>,
}

// Derived `Default` would demand `K: Default`, which a key never needs to be.
impl<K: Key> Default for Hovers<K> {
    fn default() -> Hovers<K> {
        Hovers {
            items: Vec::new(),
            last: None,
            hot: None,
            pressed: None,
        }
    }
}

impl<K: Key> Hovers<K> {
    pub fn new() -> Hovers<K> {
        Hovers::default()
    }

    /// Advance every amount one frame: `hot` is snapped to 1, `pressed` is
    /// snapped to 1, and everything else decays.
    pub fn tick(&mut self, hot: Option<K>, pressed: Option<K>, now: Instant) {
        let dt = self
            .last
            .map(|t| now.saturating_duration_since(t).as_secs_f32())
            .unwrap_or(0.0)
            // A frame that arrives after a long sleep must not be one enormous
            // step; a fade that has been off screen for a second is simply over.
            .min(0.25);
        self.last = Some(now);
        self.hot = hot;
        self.pressed = pressed;
        for (hit, hover, press) in &mut self.items {
            if Some(*hit) != hot {
                *hover = (*hover - dt / FADE).max(0.0);
            }
            if Some(*hit) != pressed {
                *press = (*press - dt / PRESS_FADE).max(0.0);
            }
        }
        for (hit, which) in [(hot, true), (pressed, false)] {
            let Some(hit) = hit else { continue };
            match self.items.iter_mut().find(|(h, _, _)| *h == hit) {
                Some((_, hover, press)) => {
                    // Instant in — the whole point of the rule.
                    if which {
                        *hover = 1.0;
                    } else {
                        *press = 1.0;
                    }
                }
                None => self.items.push((
                    hit,
                    if which { 1.0 } else { 0.0 },
                    if which { 0.0 } else { 1.0 },
                )),
            }
        }
        self.items
            .retain(|(_, hover, press)| *hover > EPSILON || *press > EPSILON);
    }

    pub fn hover(&self, hit: K) -> f32 {
        self.amount(hit).0
    }

    pub fn press(&self, hit: K) -> f32 {
        self.amount(hit).1
    }

    fn amount(&self, hit: K) -> (f32, f32) {
        self.items
            .iter()
            .find(|(h, _, _)| *h == hit)
            .map(|(_, hover, press)| (*hover, *press))
            .unwrap_or((0.0, 0.0))
    }

    /// The warmest control and how warm it is — what a tooltip hangs off.
    ///
    /// Reading it back out of the fade rather than taking "what is hovered
    /// *now*" is what makes the tooltip leave the way it arrived: it belongs to
    /// the button whose hover is still on its way down, and it dims with it.
    pub fn hottest(&self) -> Option<(K, f32)> {
        self.items
            .iter()
            .filter(|(_, hover, _)| *hover > 0.0)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(hit, hover, _)| (*hit, *hover))
    }

    /// Is anything still *moving*? The app repaints on events, so a fade that
    /// nobody asks to be drawn would freeze halfway.
    ///
    /// "Moving" is the whole point of the question. The in-half of the rule is
    /// a snap, so the only amount that ever changes between frames is one on
    /// its way *down*: an amount whose control is no longer hot, or no longer
    /// held, and has not yet reached zero (a finished fade is dropped by
    /// `tick`'s retain). A pointer parked on a button holds a 1.0 that will be
    /// exactly 1.0 next frame too — nothing to draw, so nothing to ask for.
    pub fn animating(&self) -> bool {
        self.items.iter().any(|(hit, hover, press)| {
            (*hover > 0.0 && Some(*hit) != self.hot) || (*press > 0.0 && Some(*hit) != self.pressed)
        })
    }
}

/// A pressed control's rectangle: shrunk and nudged down, which is the painter's
/// version of delightstack's `scale: 0.98; translate: 0 2px`.
///
/// Shrunk by a fixed number of *pixels* rather than by a ratio, for the reason
/// `ListItem.svelte` gives: a uniform scale on a wide control moves its edges
/// much further than it moves a narrow one's, and the wide one then reads as
/// collapsing rather than as being pressed.
pub fn pressed_rect(r: egui::Rect, press: f32) -> egui::Rect {
    if press <= 0.0 {
        return r;
    }
    let squeeze = 1.5 * press;
    egui::Rect::from_min_max(
        egui::pos2(r.left() + squeeze, r.top() + squeeze * 0.8),
        egui::pos2(r.right() - squeeze, r.bottom() - squeeze * 0.8),
    )
    .translate(egui::vec2(0.0, press))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::Tool;
    use std::time::Duration;

    /// The rule, as a test: hover arrives in one frame and leaves over a
    /// quarter of a second.
    #[test]
    fn hover_snaps_in_and_eases_out() {
        let mut h = Hovers::new();
        let t0 = Instant::now();
        let hit = Hit::Tool(Tool::Arrow);
        h.tick(Some(hit), None, t0);
        assert_eq!(h.hover(hit), 1.0);
        // Still fully on a frame later — a pointer that has not moved has not
        // left.
        h.tick(Some(hit), None, t0 + Duration::from_millis(16));
        assert_eq!(h.hover(hit), 1.0);
        // …and a pointer that has not moved is not an animation: a highlight
        // held at 1.0 must not keep the repaint clock running.
        assert!(
            !h.animating(),
            "a hover parked under the pointer must not ask for frames"
        );

        h.tick(None, None, t0 + Duration::from_millis(16 + 120));
        let half = h.hover(hit);
        assert!(half > 0.3 && half < 0.7, "got {half}");
        assert!(h.animating());
        h.tick(None, None, t0 + Duration::from_millis(16 + 400));
        assert_eq!(h.hover(hit), 0.0);
        assert!(
            !h.animating(),
            "a finished fade must stop the repaint clock"
        );
    }

    /// A press outlives the click that made it, or it would never be seen.
    #[test]
    fn a_press_releases_over_its_own_fade() {
        let mut h = Hovers::new();
        let t0 = Instant::now();
        let hit = Hit::Save;
        h.tick(Some(hit), Some(hit), t0);
        assert_eq!(h.press(hit), 1.0);
        // A button held down is as static as one merely hovered.
        assert!(!h.animating());
        h.tick(Some(hit), None, t0 + Duration::from_millis(40));
        assert!(h.press(hit) > 0.0 && h.press(hit) < 1.0);
        // …and the hover it is under is untouched by the release.
        assert_eq!(h.hover(hit), 1.0);
        // The release *is* moving, even though the pointer has not: the
        // depress is on its way back up under a hover that is staying put.
        assert!(h.animating());
        h.tick(Some(hit), None, t0 + Duration::from_millis(400));
        assert_eq!(h.press(hit), 0.0);
        assert!(!h.animating(), "a spent release stops the clock too");
    }

    /// The depress is a fixed pixel squeeze, not a ratio — a wide control and a
    /// narrow one move their edges by the same amount.
    #[test]
    fn the_press_rect_shrinks_by_pixels_and_sinks() {
        let wide = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(200.0, 30.0));
        let narrow = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(30.0, 30.0));
        let dw = wide.width() - pressed_rect(wide, 1.0).width();
        let dn = narrow.width() - pressed_rect(narrow, 1.0).width();
        assert!((dw - dn).abs() < 1e-4);
        assert!(pressed_rect(wide, 1.0).center().y > wide.center().y);
        assert_eq!(pressed_rect(wide, 0.0), wide);
    }
}
