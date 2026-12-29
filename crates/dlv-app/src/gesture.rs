//! The gesture system (§4.3) — a faithful port of the delightstack Carousel's
//! state machine and physics, from
//! `~/Work/delightstack/packages/components/src/media/{Carousel.svelte,carousel.ts}`.
//!
//! Everything that decides *where the picture goes* is a pure function here,
//! taking sizes and numbers and returning sizes and numbers, so the physics
//! can be unit-tested without a window. `app.rs` feeds it egui's input and
//! draws whatever [`Gestures::view`] says.
//!
//! ## Coordinate model
//!
//! The Carousel transforms a viewport-sized container about its top-left with
//! `matrix.e = x · scale`. That is awkward to reason about in a letterboxing
//! viewer, so this port works in **screen pixels about the viewport centre**:
//! [`View::pan`] is the offset of the content's centre from the viewport's
//! centre, in physical screen points. The two are related by
//! `pan = x·scale + (scale−1)·viewport/2`, and the clamp bounds in
//! [`clamp_pan`] are that substitution applied to `calcBounds` — same numbers,
//! same 100 px overshoot, fewer terms.
//!
//! ## What is deliberately not ported
//!
//! Rotation (the Carousel derives it from multi-touch, which Wayland/winit
//! never delivers here — §7 risk 2), `pan-y-page` (that is M3's PDF page
//! navigation), and the Safari animation fallbacks.

use std::time::{Duration, Instant};

use crate::command::Command;

// ── Constants, verbatim from the Carousel (§4.3) ────────────────────────────

/// `CLAMP_PADDING` — how far past the edge a zoomed image may be dragged.
pub const CLAMP_PADDING: f32 = 100.0;
/// `DRAG_THRESHOLD` — how far a pointer must travel before the gesture commits.
pub const DRAG_THRESHOLD: f32 = 10.0;
/// Zoom ceiling, applied before any spring.
pub const MAX_SCALE: f32 = 6.0;
/// Zoom floor, applied before the rubber-band springs back to 1.
pub const MIN_SCALE: f32 = 0.5;
/// Double-click target scale.
pub const DOUBLE_CLICK_SCALE: f32 = 3.0;
/// Double-click / explicit-zoom animation length.
pub const ZOOM_DURATION: Duration = Duration::from_millis(200);
/// Wheel-zoom blend — the wheel writes a target and the view eases toward it.
pub const WHEEL_DURATION: Duration = Duration::from_millis(300);
/// The momentum fling, executed as ONE eased animation rather than a physics
/// loop (§4.3).
pub const MOMENTUM_DURATION: Duration = Duration::from_millis(600);
/// Spring-back after a rubber-banded (sub-1) scale is released.
pub const SPRING_DURATION: Duration = Duration::from_millis(400);
/// The prev/next slide transition, sized to the window like the Carousel's
/// `clamp(250, viewportW × 0.35, 600)` — a big window slides a touch longer.
pub fn slide_duration(viewport_width: f32) -> Duration {
    Duration::from_millis((viewport_width * 0.35).clamp(250.0, 600.0) as u64)
}
/// `normalizeWheel` line/page multipliers and clamp.
const DELTA_LINE_MULTIPLIER: f32 = 8.0;
const DELTA_PAGE_MULTIPLIER: f32 = 24.0;
const MAX_WHEEL_DELTA: f32 = 24.0;
/// Wheel zoom rate, as an exponent: one normalized point of wheel travel
/// multiplies the scale by `e^0.045`.
///
/// It used to be the Carousel's `1 − dy · 0.03`, which is a *linear* read of a
/// multiplicative control: at 400 % the same notch buys a smaller fraction of
/// what the eye is looking at than it did at 100 %, and the wheel feels like it
/// is running out of road. An exponential is the same *ratio* per notch at
/// every zoom, which is what "linear" means to the hand.
const WHEEL_ZOOM_RATE: f32 = 0.045;
/// Keyboard `=`/`-` step, anchored at the viewport centre (§4.3).
const KEY_ZOOM_STEP: f32 = 1.25;
/// A double-click is two clicks inside this window (Carousel: 300 ms).
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(300);
/// A press this short with (almost) no velocity is a click, not a drag.
const TAP_DURATION: Duration = Duration::from_millis(150);
const TAP_MAX_VELOCITY: f32 = 0.5;
/// `pan-y-dismiss` commits at a quarter of the window's height, or on a fast
/// enough flick.
///
/// A *fraction*, not the 60 px it used to be: 60 px on an 875×600 window is a
/// tenth of the drag's own room, which turned a hesitant scroll into a quit.
/// A quarter is far enough that you have to mean it and short enough that the
/// flick still carries.
pub const DISMISS_FRACTION: f32 = 0.25;
/// The floor, for a window too short for the fraction to be a real gesture.
pub const DISMISS_DISTANCE_MIN: f32 = 60.0;
/// The ceiling. A quarter of a 1440 px screen is 360 px of dragging to close a
/// window, which is a workout rather than a gesture — past 200 px the fraction
/// has stopped meaning "far enough that you meant it" and started meaning
/// "further than your wrist travels".
pub const DISMISS_DISTANCE_MAX: f32 = 200.0;

pub fn dismiss_distance(viewport: Vec2) -> f32 {
    (viewport.y * DISMISS_FRACTION).clamp(DISMISS_DISTANCE_MIN, DISMISS_DISTANCE_MAX)
}
const DISMISS_VELOCITY: f32 = 2.0;
/// The Carousel's `DISMISS_THRESHOLD`: the drop over which the dismiss's
/// push-back-in-Z reaches full depth.
const DISMISS_RANGE: f32 = 300.0;
/// How long a touchpad pinch may go quiet before the sub-fit spring fires —
/// the pinch has no release event to hang the spring on.
const PINCH_SPRING_IDLE: Duration = Duration::from_millis(150);
/// A vertical page handoff commits past a third of the viewport height, or on
/// a fling — the viewer's own rule for `pan-y-page` (§6 M3).
const HANDOFF_COMMIT_FRACTION: f32 = 1.0 / 3.0;
const HANDOFF_FLING_VELOCITY: f32 = 0.5;
/// The Carousel's pan-x release rule (`onInteractionEnd`): the swipe commits
/// past 150 px of travel, or on a flick over 0.5 px/ms — an absolute distance,
/// not a viewport fraction.
const COMMIT_DISTANCE: f32 = 150.0;
const FLICK_VELOCITY: f32 = 0.5;
/// Multi-item flick: skip `ceil(velocity × factor)` items, capped at 8. The
/// factor is per pointer type — touch flicks read slower than they feel.
const FLICK_FACTOR_MOUSE: f32 = 0.15;
const FLICK_FACTOR_TOUCH: f32 = 0.35;
const MAX_FLICK_ITEMS: f32 = 8.0;
/// The page slide is a touch quicker than the file slide: turning a page is a
/// smaller event than changing what you are looking at.
pub const PAGE_SLIDE_DURATION: Duration = Duration::from_millis(240);
/// Scale below which the view counts as "fitted" (Carousel's 1.01 epsilon).
pub const FIT_EPSILON: f32 = 0.01;

/// **The by-feel decision (§6 M1, §7 wheel behaviour).** With this off, a plain
/// wheel at fit zooms in, exactly like the Carousel; with it on, a plain wheel
/// at fit ticks to the prev/next file and only zooms once you are past fit.
///
/// Shipped **off**: §7 risk 2 records that winit 0.30 on Wayland emits no
/// touchpad-pinch events, so the wheel *is* the zoom gesture here. Spending it
/// on navigation would leave `Ctrl`+wheel as the only way to zoom a photo,
/// which is precisely the "wheel/ctrl+wheel zoom must feel first-class" this
/// plan warns about. Arrow keys and the pan-x flick already navigate.
pub const WHEEL_AT_FIT_NAVIGATES: bool = false;

/// One wheel tick's worth of navigation, when `WHEEL_AT_FIT_NAVIGATES` is on.
const WHEEL_NAV_THRESHOLD: f32 = 12.0;

/// What a plain wheel roll should do right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelAction {
    Zoom,
    Navigate,
}

/// The wheel-behaviour decision, as a pure function so *both* answers stay
/// tested however [`WHEEL_AT_FIT_NAVIGATES`] is set.
pub fn wheel_action(scale: f32, ctrl: bool, navigates_at_fit: bool) -> WheelAction {
    let fitted = (scale - 1.0).abs() <= FIT_EPSILON;
    if navigates_at_fit && !ctrl && fitted {
        WheelAction::Navigate
    } else {
        WheelAction::Zoom
    }
}

// ── Easing ─────────────────────────────────────────────────────────────────

/// The two curves §4.3 names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Easing {
    /// `cubic-bezier(0.22, 1, 0.36, 1)` — the Carousel's momentum/slide curve.
    OutQuint,
    /// `cubic-bezier(0.34, 1.30, 0.55, 1)` — `BACK_OUT_EASTING`, which
    /// overshoots and settles. This is the 1.30 variant the component actually
    /// ships (the 1.56 one is commented out in `carousel.ts`).
    BackOut,
}

impl Easing {
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Easing::OutQuint => cubic_bezier(0.22, 1.0, 0.36, 1.0, t),
            Easing::BackOut => cubic_bezier(0.34, 1.30, 0.55, 1.0, t),
        }
    }
}

/// CSS `cubic-bezier(x1, y1, x2, y2)` evaluated at progress `t`.
///
/// The control points define a parametric curve, so the x → parameter solve is
/// a Newton pass with a bisection fallback — the same approach every browser
/// uses, at the same precision anyone can perceive.
pub fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    fn bezier(a: f32, b: f32, u: f32) -> f32 {
        let v = 1.0 - u;
        3.0 * v * v * u * a + 3.0 * v * u * u * b + u * u * u
    }
    fn bezier_slope(a: f32, b: f32, u: f32) -> f32 {
        let v = 1.0 - u;
        3.0 * v * v * a + 6.0 * v * u * (b - a) + 3.0 * u * u * (1.0 - b)
    }
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let mut u = t;
    for _ in 0..8 {
        let x = bezier(x1, x2, u) - t;
        if x.abs() < 1e-5 {
            return bezier(y1, y2, u);
        }
        let slope = bezier_slope(x1, x2, u);
        if slope.abs() < 1e-6 {
            break;
        }
        u -= x / slope;
    }
    // Newton wandered out of range (possible with the BackOut control points);
    // bisect, which cannot.
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    let mut u = t;
    for _ in 0..24 {
        let x = bezier(x1, x2, u);
        if (x - t).abs() < 1e-5 {
            break;
        }
        if x < t {
            lo = u;
        } else {
            hi = u;
        }
        u = (lo + hi) * 0.5;
    }
    bezier(y1, y2, u)
}

/// `circIn` from the Carousel's rubber-band: the easing applied to how much
/// *further* below 1 a shrink is allowed to go.
pub fn circ_in(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t * t).max(0.0).sqrt()
}

/// `circInOut`, for the dismiss's depth push.
pub fn circ_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        (1.0 - (1.0 - (2.0 * t).powi(2)).max(0.0).sqrt()) / 2.0
    } else {
        ((1.0 - (-2.0 * t + 2.0).powi(2)).max(0.0).sqrt() + 1.0) / 2.0
    }
}

/// The scale the dismiss drop puts on the item. The Carousel pushes the item
/// back in Z — `translateZ(circInOut(|y| / 300) · −200px)` against a 100 px
/// perspective — and this is that transform's screen-space magnification:
/// `100 / (100 + 200·circInOut(p))`, reaching ⅓ at a full 300 px drop.
pub fn dismiss_scale(offset: f32) -> f32 {
    let p = (offset.abs() / DISMISS_RANGE).clamp(0.0, 1.0);
    100.0 / (100.0 + 200.0 * circ_in_out(p))
}

// ── The view transform ─────────────────────────────────────────────────────

/// Where the content sits. `scale` is relative to the fitted (letterboxed)
/// size, so 1.0 is always "the whole thing, as large as it goes".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    pub scale: f32,
    /// Content-centre offset from viewport centre, in screen points.
    pub pan: Vec2,
}

impl Default for View {
    fn default() -> View {
        View::FIT
    }
}

impl View {
    pub const FIT: View = View {
        scale: 1.0,
        pan: Vec2::ZERO,
    };

    /// Linear interpolation of both components — animations ease `t`, not this.
    pub fn lerp(self, to: View, t: f32) -> View {
        View {
            scale: self.scale + (to.scale - self.scale) * t,
            pan: Vec2 {
                x: self.pan.x + (to.pan.x - self.pan.x) * t,
                y: self.pan.y + (to.pan.y - self.pan.y) * t,
            },
        }
    }
}

/// A 2-component vector. egui has one, but the physics here is unit-tested
/// headlessly and must not need a `Context` to exist.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Vec2 {
    pub x: f32,
    pub y: f32,
}

impl Vec2 {
    pub const ZERO: Vec2 = Vec2 { x: 0.0, y: 0.0 };

    pub fn new(x: f32, y: f32) -> Vec2 {
        Vec2 { x, y }
    }

    pub fn length(self) -> f32 {
        self.x.hypot(self.y)
    }
}

impl std::ops::Add for Vec2 {
    type Output = Vec2;
    fn add(self, o: Vec2) -> Vec2 {
        Vec2::new(self.x + o.x, self.y + o.y)
    }
}

impl std::ops::Sub for Vec2 {
    type Output = Vec2;
    fn sub(self, o: Vec2) -> Vec2 {
        Vec2::new(self.x - o.x, self.y - o.y)
    }
}

impl std::ops::Mul<f32> for Vec2 {
    type Output = Vec2;
    fn mul(self, k: f32) -> Vec2 {
        Vec2::new(self.x * k, self.y * k)
    }
}

// ── Pure physics ───────────────────────────────────────────────────────────

/// The letterboxed content size at scale 1 — `imageW`/`imageH` in `calcBounds`.
pub fn fit_size(content: Vec2, viewport: Vec2) -> Vec2 {
    if content.x <= 0.0 || content.y <= 0.0 {
        return Vec2::ZERO;
    }
    let k = (viewport.x / content.x).min(viewport.y / content.y);
    Vec2::new(content.x * k, content.y * k)
}

/// `clampMatrix`/`calcBounds`, in centre-relative screen points.
///
/// Below fit the content is pinned to the centre. Above it, the content may be
/// dragged until its far edge reaches the viewport edge, plus
/// [`CLAMP_PADDING`] of overshoot — and an axis whose content is narrower than
/// the viewport *minus* both paddings is pinned, exactly like the Carousel's
/// `imageW * scale < viewportW - padding * 2` branch.
pub fn clamp_pan(pan: Vec2, fitted: Vec2, viewport: Vec2, scale: f32) -> Vec2 {
    Vec2::new(
        clamp_axis(pan.x, fitted.x * scale, viewport.x),
        clamp_axis(pan.y, fitted.y * scale, viewport.y),
    )
}

fn clamp_axis(pan: f32, content: f32, viewport: f32) -> f32 {
    if content < viewport - CLAMP_PADDING * 2.0 {
        return 0.0;
    }
    let limit = (content - viewport) / 2.0 + CLAMP_PADDING;
    pan.clamp(-limit, limit)
}

/// The Carousel's rubber band on *scale*: above 1 it is a plain clamp to
/// [`MAX_SCALE`]; below 1 a shrink is progressively resisted by `circIn`, with
/// [`MIN_SCALE`] as the hard floor before the spring takes over.
pub fn rubber_band_scale(scale: f32, factor: f32) -> f32 {
    let mut target = (scale * factor).min(MAX_SCALE);
    if factor < 1.0 && scale <= 1.0 {
        target = scale * (factor + circ_in(1.0 - scale) * (1.0 - factor));
    }
    target.max(MIN_SCALE)
}

/// Zoom to `target_scale` while keeping the content point under `anchor`
/// (viewport-centre-relative screen coords) under `anchor`.
pub fn zoom_about(view: View, target_scale: f32, anchor: Vec2) -> View {
    let k = target_scale / view.scale.max(1e-6);
    View {
        scale: target_scale,
        // The content point under the anchor is (anchor − pan) / scale; keeping
        // it fixed after scaling by k means pan' = anchor − k·(anchor − pan).
        pan: anchor - (anchor - view.pan) * k,
    }
}

/// `normalizeWheel`: line/page units become points, and one tick is clamped so
/// a chunky mouse wheel and a smooth trackpad land in the same range.
pub fn normalize_wheel(delta: Vec2, unit: WheelUnit) -> Vec2 {
    let k = match unit {
        WheelUnit::Point => 1.0,
        WheelUnit::Line => DELTA_LINE_MULTIPLIER,
        WheelUnit::Page => DELTA_PAGE_MULTIPLIER,
    };
    let limit = |v: f32| v.signum() * (MAX_WHEEL_DELTA.min(v.abs()));
    Vec2::new(limit(delta.x * k), limit(delta.y * k))
}

/// What a wheel delta's units mean — egui's `MouseWheelUnit`, mirrored so the
/// physics stays egui-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelUnit {
    Point,
    Line,
    Page,
}

/// The wheel's zoom factor for a normalized `dy`.
///
/// `e^(−dy · rate)`, so the factor is a pure ratio: two notches are exactly one
/// notch squared, whichever zoom they are pressed at, and a notch back out
/// undoes a notch in to the pixel.
pub fn wheel_zoom_factor(dy: f32) -> f32 {
    (-dy * WHEEL_ZOOM_RATE).exp()
}

/// The momentum fling: `min(3000, |v| · 300) · sign(v)`, in screen points.
///
/// The Carousel writes this as `… / scale` and then applies it through a
/// matrix that multiplies by `scale` again, so the scale cancels and the fling
/// is the same physical distance whatever the zoom. `v` is points per
/// millisecond.
pub fn momentum_offset(velocity: Vec2) -> Vec2 {
    let axis = |v: f32| 3000.0f32.min((v * 300.0).abs()) * v.signum();
    Vec2::new(axis(velocity.x), axis(velocity.y))
}

// ── Animation ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct Anim {
    from: View,
    to: View,
    t0: Instant,
    duration: Duration,
    easing: Easing,
}

impl Anim {
    fn sample(&self, now: Instant) -> (View, bool) {
        let elapsed = now.duration_since(self.t0).as_secs_f32();
        let total = self.duration.as_secs_f32().max(1e-6);
        let t = (elapsed / total).clamp(0.0, 1.0);
        (self.from.lerp(self.to, self.easing.apply(t)), t >= 1.0)
    }
}

/// A released drag offset settling back to zero — the Carousel's snap-back
/// when a drag is let go before it commits.
#[derive(Debug, Clone, Copy)]
struct Settle {
    from: f32,
    t0: Instant,
    duration: Duration,
    easing: Easing,
}

impl Settle {
    fn new(from: f32, now: Instant) -> Settle {
        // The Carousel's `animateContainer('reset')`: 300 ms, back-out — the
        // slight overshoot is what makes the snap read as elastic.
        Settle {
            from,
            t0: now,
            duration: Duration::from_millis(300),
            easing: Easing::BackOut,
        }
    }

    fn value(&self, now: Instant) -> f32 {
        let t = now.duration_since(self.t0).as_secs_f32() / self.duration.as_secs_f32().max(1e-6);
        self.from * (1.0 - self.easing.apply(t.clamp(0.0, 1.0)))
    }

    fn finished(&self, now: Instant) -> bool {
        now.duration_since(self.t0) >= self.duration
    }
}

/// The prev/next slide transition — the outgoing file leaves and the incoming
/// one arrives, both driven off one progress value.
#[derive(Debug, Clone, Copy)]
pub struct Slide {
    /// −1 when moving to the previous file (content slides right), +1 for next.
    pub direction: f32,
    /// The incoming item's start offset in screen points — a full viewport
    /// away, less however far a drag had already carried it. Starting the
    /// slide from the drag's own position is what keeps a committed swipe
    /// continuous instead of jumping back to the far edge first.
    from: f32,
    t0: Instant,
    duration: Duration,
}

impl Slide {
    /// 0 → 1, eased. 1 means the transition is over.
    pub fn progress(&self, now: Instant) -> f32 {
        let t = now.duration_since(self.t0).as_secs_f32() / self.duration.as_secs_f32().max(1e-6);
        Easing::OutQuint.apply(t.clamp(0.0, 1.0))
    }

    /// The incoming item's current offset: `from` easing down to zero.
    pub fn offset(&self, now: Instant) -> f32 {
        self.from * (1.0 - self.progress(now))
    }

    pub fn finished(&self, now: Instant) -> bool {
        now.duration_since(self.t0) >= self.duration
    }
}

// ── The state machine ──────────────────────────────────────────────────────

/// The committed gesture. A gesture **never reclassifies after commit**
/// (§4.3) — that is the whole point of the machine, and it is what stops a
/// slightly-diagonal swipe from turning into a zoom halfway through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// Pressed, but under the 10 px threshold — nothing decided yet.
    Indeterminate,
    /// Horizontal: pans a zoomed image, and hands off to prev/next at the edge.
    PanX,
    /// Vertical at fit: the quick-look dismiss.
    PanYDismiss,
    /// Two-finger pinch, or its `Ctrl`+drag stand-in.
    PinchZoom,
}

/// What the gesture layer wants the app to do, beyond moving the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureEvent {
    /// A committed edge handoff, or a wheel/keyboard navigation tick. A flick
    /// can carry more than one item at a time (the Carousel's multi-item skip).
    Navigate(i32),
    /// A press that stayed a click: under 150 ms, no travel, no velocity. The
    /// app decides what a click on the content means (play/pause a video).
    Tap,
    /// `pan-y-dismiss` past its threshold at scale 1 — the quick-look dismiss.
    Dismiss,
    /// A committed vertical handoff on a paged document: turn the page (§4.3's
    /// `pan-y-page`). +1 is the next page.
    PageStep(i32),
}

/// What the app must feed in each frame.
pub struct Input {
    pub viewport: Vec2,
    /// Any live touches this frame — a touch flick skips more items per px/ms
    /// than a mouse one (the Carousel's `pointerType === 'touch'` factor).
    pub touch: bool,
    /// Source content size (already orientation-corrected).
    pub content: Vec2,
    /// Pointer position, viewport-centre-relative, if it is over the window.
    pub pointer: Option<Vec2>,
    pub pointer_down: bool,
    pub pointer_pressed: bool,
    pub pointer_released: bool,
    /// A second click inside egui's double-click window, on the same spot.
    /// The gesture layer has its own double-tap detection for zoom (which is
    /// tuned to touch); this is egui's, and it is what the *chrome* uses —
    /// double-clicking a slider is a mouse idiom and wants the mouse's timing.
    pub pointer_double: bool,
    /// Is Shift held? Read by the edit layer, where it keeps a resize's
    /// proportions and snaps a rotation to 15°.
    pub shift: bool,
    /// The right button, this frame. Nothing in the gesture machine reads it —
    /// it belongs to the context menu (`ui::menu`) — but every pointer fact
    /// the app acts on arrives through this struct, and a second channel for
    /// one button would be one more thing to keep in step.
    pub secondary_pressed: bool,
    /// Is the right button down, and did it go up this frame? On a model the
    /// right drag is the camera's (§6 M11), so the menu can no longer open on
    /// the press — it opens on a release that did not travel, and that needs
    /// both halves of the button here.
    pub secondary_down: bool,
    pub secondary_released: bool,
    /// Is the **middle** button down? Nothing in the gesture machine reads it
    /// either — it belongs to the orbit camera (§6 M11), where middle-drag
    /// orbits the model — and it rides here for `secondary_pressed`'s reason:
    /// one struct carries every pointer fact the frame acted on.
    pub middle_down: bool,
    pub pointer_delta: Vec2,
    /// Points per millisecond, from egui's pointer velocity.
    pub velocity: Vec2,
    pub ctrl: bool,
    /// Raw wheel events this frame, in their own units.
    pub wheel: Vec<(WheelUnit, Vec2, bool)>,
    /// egui's normalized pinch factor. Only consulted when there were no wheel
    /// events, since egui synthesizes this *from* ctrl+wheel and it would
    /// otherwise double-apply (§4.3 builds on egui's input layer, not instead
    /// of it).
    pub zoom_delta: f32,
    pub now: Instant,
}

/// The live gesture state for the current item.
pub struct Gestures {
    view: View,
    anim: Option<Anim>,
    phase: Phase,
    /// Pointer travel since press, for the 10 px commit threshold.
    press_travel: Vec2,
    press_at: Option<Instant>,
    last_click: Option<Instant>,
    last_click_pos: Vec2,
    /// Accumulated pan-x offset past the content edge, in screen points.
    handoff: f32,
    /// The current pan-y-dismiss drop, in screen points.
    dismiss: f32,
    /// Accumulated pan-y offset past the page edge, for a paged document
    /// (§4.3's `pan-y-page`, which M1 deferred to here).
    page_handoff: f32,
    /// Decided once, at commit: this vertical drag turns pages rather than
    /// dismissing. Commit-once applies to *what a drag means*, not just to
    /// which axis it is on.
    page_drag: bool,
    /// `(index, count)` when a paged document is open. `None` — or a count of
    /// one — means vertical drags dismiss, exactly as they did in M1.
    pages: Option<(usize, usize)>,
    slide: Option<Slide>,
    /// The page turn's own slide, on the vertical axis.
    page_slide: Option<Slide>,
    /// Released-but-uncommitted drag offsets, snapping back to zero.
    handoff_settle: Option<Settle>,
    dismiss_settle: Option<Settle>,
    page_settle: Option<Settle>,
    /// The handoff at the moment a swipe committed, waiting for the app to
    /// navigate so the slide can start from it.
    pending_slide_from: Option<f32>,
    /// The same, on the vertical axis: the page offset a committed swipe let go
    /// at, waiting for the page's raster so the turn can carry on from there
    /// rather than starting the journey over.
    pending_page_slide_from: Option<f32>,
    /// When the sub-fit spring-back is due. The Carousel springs only after
    /// the *last* wheel event's blend has finished — springing on every tick
    /// is what made zooming out feel like a fight.
    spring_at: Option<Instant>,
    last_viewport_height: f32,
    /// Wheel accumulator for the `WHEEL_AT_FIT_NAVIGATES` experiment.
    wheel_nav: f32,
    /// Last viewport width seen, so a slide that starts on the frame the file
    /// changes still knows how far "one screen away" is.
    last_viewport_width: f32,
    /// The live value of the by-feel flag. Defaults to
    /// [`WHEEL_AT_FIT_NAVIGATES`]; `DLV_WHEEL_NAV=1` flips it for a session, so
    /// both behaviours can be felt without a rebuild.
    pub wheel_navigates: bool,
    /// May a *gesture* leave this file? Set false by edit mode — see
    /// [`Gestures::set_swipe_navigates`].
    swipe_navigates: bool,
}

impl Default for Gestures {
    fn default() -> Gestures {
        Gestures::new()
    }
}

impl Gestures {
    pub fn new() -> Gestures {
        Gestures {
            view: View::FIT,
            anim: None,
            phase: Phase::Idle,
            press_travel: Vec2::ZERO,
            press_at: None,
            last_click: None,
            last_click_pos: Vec2::ZERO,
            handoff: 0.0,
            dismiss: 0.0,
            page_handoff: 0.0,
            page_drag: false,
            pages: None,
            slide: None,
            page_slide: None,
            handoff_settle: None,
            dismiss_settle: None,
            page_settle: None,
            pending_slide_from: None,
            pending_page_slide_from: None,
            spring_at: None,
            last_viewport_height: 600.0,
            wheel_nav: 0.0,
            last_viewport_width: 875.0,
            wheel_navigates: match std::env::var("DLV_WHEEL_NAV").as_deref() {
                Ok("1") | Ok("true") => true,
                Ok("0") | Ok("false") => false,
                _ => WHEEL_AT_FIT_NAVIGATES,
            },
            swipe_navigates: true,
        }
    }

    /// Whether a swipe or a wheel roll may step to the previous or next file.
    ///
    /// **Edit mode turns this off.** A drag in edit mode is a drawing gesture,
    /// a pan, or — with the hand — a marquee, and the one thing it must never
    /// be is "leave, taking the picture you were marking up off the screen".
    /// The confusion is not hypothetical: a pen stroke that started a hair off
    /// the picture, a pan on a photograph that turned out to be already fitted,
    /// or a marquee that ran past the left edge would all carry you to the next
    /// file, and the edits go with it. `←`/`→` still navigate — the keys are
    /// deliberate in a way a drag is not — so nothing is unreachable, only
    /// un-*swipeable*.
    ///
    /// Only the *navigation* is off. Zoom, the pan that goes with it, and the
    /// dismiss drag are untouched: they act on the picture in front of you
    /// rather than replacing it.
    pub fn set_swipe_navigates(&mut self, yes: bool) {
        if self.swipe_navigates == yes {
            return;
        }
        self.swipe_navigates = yes;
        if !yes {
            // Anything already accumulated belongs to the mode that is ending.
            // Zeroed rather than sprung back: the offset it would spring from
            // is one the picture is no longer drawn at.
            self.handoff = 0.0;
            self.handoff_settle = None;
            self.wheel_nav = 0.0;
        }
    }

    pub fn view(&self) -> View {
        self.view
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The horizontal offset the whole item is drawn at: the live pan-x
    /// handoff, or the tail of a committed slide.
    pub fn handoff_offset(&self, now: Instant) -> f32 {
        match self.slide {
            // Moving to the *next* file (direction +1), the incoming item
            // starts one viewport to the right — less any distance the drag
            // already covered — and arrives at 0.
            Some(s) => s.offset(now),
            None => match self.handoff_settle {
                Some(s) => s.value(now),
                None => self.handoff,
            },
        }
    }

    /// The dismiss drop, for the app's fade/shrink feedback.
    pub fn dismiss_offset(&self, now: Instant) -> f32 {
        match self.dismiss_settle {
            Some(s) => s.value(now),
            None => self.dismiss,
        }
    }

    /// Hold the dismiss at a given drop, for the `DLV_DEBUG_CMDS` `dismiss=`
    /// step (§8). A drag is the only thing that normally sets this, and there
    /// is no way to synthesize one that the edit layer will not eat first.
    pub fn hold_dismiss(&mut self, drop: f32) {
        self.dismiss_settle = None;
        self.dismiss = drop;
    }

    /// Hold the **sibling** handoff at a given offset, for the `DLV_DEBUG_CMDS`
    /// `swipe=` step (§8) — the horizontal member of the same family as
    /// [`Gestures::hold_dismiss`] and [`Gestures::hold_page_handoff`], and for
    /// the same reason: a swipe in flight draws two files as one strip, and a
    /// synthetic press is through the whole gesture in four frames.
    pub fn hold_handoff(&mut self, offset: f32) {
        self.handoff_settle = None;
        self.slide = None;
        self.handoff = offset;
    }

    /// Hold the **page** handoff at a given offset, for the `DLV_DEBUG_CMDS`
    /// `pagedrag=` step (§8). Its sibling's reason: what a page turn in flight
    /// draws is two pages at once, and there is no keyboard spelling of a
    /// half-finished swipe to photograph it with.
    pub fn hold_page_handoff(&mut self, offset: f32) {
        self.page_settle = None;
        self.page_slide = None;
        self.page_handoff = offset;
    }

    /// Let a held page handoff go, for the `DLV_DEBUG_CMDS` `pagedrop=` step
    /// (§8) — the release itself, which decides between turning the page and
    /// springing back, and which seeds whichever of the two happens **from the
    /// offset the drag was let go at**. That continuity is the one thing a held
    /// gesture cannot show.
    pub fn drop_page_handoff(&mut self, input: &Input) -> Vec<GestureEvent> {
        let mut events = Vec::new();
        if self.page_handoff != 0.0 {
            self.settle_page_handoff(input, &mut events);
        }
        events
    }

    /// The vertical offset the item is drawn at: a live page handoff, or the
    /// tail of a committed page turn. Added to the dismiss drop by the caller —
    /// the two can never be non-zero at once (a drag is one or the other).
    pub fn page_offset(&self, now: Instant) -> f32 {
        match self.page_slide {
            Some(s) => s.offset(now),
            None => match self.page_settle {
                Some(s) => s.value(now),
                None => self.page_handoff,
            },
        }
    }

    pub fn slide(&self) -> Option<Slide> {
        self.slide
    }

    /// Tell the gesture layer whether the open document has pages, and which
    /// one is showing. `None` restores M1's behaviour exactly.
    pub fn set_pages(&mut self, pages: Option<(usize, usize)>) {
        self.pages = pages;
        if pages.is_none() {
            self.page_handoff = 0.0;
            self.page_drag = false;
            self.page_settle = None;
        }
    }

    /// Is there a page to reach by dragging the content `dy` (positive = down,
    /// revealing what is above, i.e. the *previous* page)?
    fn can_page(&self, dy: f32) -> bool {
        let Some((index, count)) = self.pages else {
            return false;
        };
        if count <= 1 || dy == 0.0 {
            return false;
        }
        if dy > 0.0 {
            index > 0
        } else {
            index + 1 < count
        }
    }

    /// Start the page-turn slide, and land on the edge of the new page the
    /// reader is arriving from: going forward puts you at the top, going back
    /// at the bottom. A page turn that dropped you mid-page would be the one
    /// place this viewer made you hunt for the text.
    pub fn start_page_slide(&mut self, direction: i32, input: &Input, now: Instant) {
        // Taken before `land_on_page`, which clears it along with everything
        // else the finished gesture left behind.
        let carried = self.pending_page_slide_from.take();
        self.land_on_page(direction, input);
        self.page_slide = Some(Slide {
            direction: direction as f32,
            // **A turn continues from where the swipe let go**, exactly as the
            // horizontal sibling's slide does (`Gestures::begin`): the pages
            // are already part-way across the window and the transition is the
            // rest of that motion, not a second one starting from the edge.
            // Anything that *names* a page has nothing carried and travels the
            // full viewport.
            from: direction as f32 * input.viewport.y + carried.unwrap_or(0.0),
            t0: now,
            duration: PAGE_SLIDE_DURATION,
        });
    }

    /// Arrive on the new page with **no transition at all** — what a key, a
    /// typed page number and a drag on the page control all ask for.
    ///
    /// Everything [`Gestures::start_page_slide`] does except the travelling:
    /// the reading position still lands on the edge the reader is arriving
    /// from, because that is a fact about where you are, not about how you got
    /// there.
    pub fn land_on_page(&mut self, direction: i32, input: &Input) {
        let fitted = fit_size(input.content, input.viewport);
        self.page_handoff = 0.0;
        self.page_drag = false;
        self.page_settle = None;
        self.pending_page_slide_from = None;
        self.last_viewport_height = input.viewport.y;
        self.anim = None;
        // Forward → show the top of the new page (pan pushes the content down),
        // backward → its bottom. Only when there is more page than window: at
        // fit the whole page is already visible, and "the top" would just be
        // the clamp's 100 px of overshoot applied for no reason.
        if self.view.scale > 1.0 + FIT_EPSILON {
            let extreme = Vec2::new(self.view.pan.x, direction as f32 * f32::INFINITY);
            self.view.pan = clamp_pan(extreme, fitted, input.viewport, self.view.scale);
        }
    }

    pub fn is_animating(&self, now: Instant) -> bool {
        self.anim.is_some()
            || self.slide.map(|s| !s.finished(now)).unwrap_or(false)
            || self.page_slide.map(|s| !s.finished(now)).unwrap_or(false)
            || self
                .handoff_settle
                .map(|s| !s.finished(now))
                .unwrap_or(false)
            || self
                .dismiss_settle
                .map(|s| !s.finished(now))
                .unwrap_or(false)
            || self.page_settle.map(|s| !s.finished(now)).unwrap_or(false)
            || self.spring_at.is_some()
            || self.handoff != 0.0
            || self.dismiss != 0.0
            || self.page_handoff != 0.0
    }

    /// Reset for a newly opened file, keeping any slide in flight.
    pub fn reset_for_new_item(
        &mut self,
        direction: Option<i32>,
        now: Instant,
        viewport_width: f32,
    ) {
        self.view = View::FIT;
        self.anim = None;
        self.phase = Phase::Idle;
        self.press_at = None;
        self.handoff = 0.0;
        self.dismiss = 0.0;
        self.page_handoff = 0.0;
        self.page_drag = false;
        self.page_slide = None;
        self.pending_page_slide_from = None;
        self.handoff_settle = None;
        self.dismiss_settle = None;
        self.page_settle = None;
        self.pages = None;
        self.wheel_nav = 0.0;
        self.spring_at = None;
        self.last_viewport_width = viewport_width;
        let carried = self.pending_slide_from.take();
        self.slide = direction.map(|d| Slide {
            direction: d as f32,
            // A slide committed by a drag continues from wherever the drag
            // left the strip; anything else starts a full viewport away.
            from: d as f32 * viewport_width + carried.unwrap_or(0.0),
            t0: now,
            duration: slide_duration(viewport_width),
        });
    }

    /// Run one frame of input. Returns whatever the app has to act on.
    pub fn update(&mut self, input: &Input) -> Vec<GestureEvent> {
        let mut events = Vec::new();
        self.last_viewport_width = input.viewport.x;
        self.last_viewport_height = input.viewport.y;
        let fitted = fit_size(input.content, input.viewport);
        if fitted.x <= 0.0 {
            return events;
        }

        if let Some(s) = self.slide {
            if s.finished(input.now) {
                self.slide = None;
            }
        }
        if let Some(s) = self.page_slide {
            if s.finished(input.now) {
                self.page_slide = None;
            }
        }
        if self.handoff_settle.is_some_and(|s| s.finished(input.now)) {
            self.handoff_settle = None;
        }
        if self.dismiss_settle.is_some_and(|s| s.finished(input.now)) {
            self.dismiss_settle = None;
        }
        if self.page_settle.is_some_and(|s| s.finished(input.now)) {
            self.page_settle = None;
        }

        // A running animation owns the view until a pointer or wheel takes it
        // back — the Carousel commits styles and cancels for the same reason.
        if let Some(anim) = self.anim {
            let (view, done) = anim.sample(input.now);
            self.view = view;
            if done {
                self.anim = None;
            }
        }

        // The scheduled sub-fit spring: due, nothing else animating, nothing
        // held — go home with the 400 ms back-out chaser.
        if let Some(at) = self.spring_at {
            if input.now >= at && self.anim.is_none() && !input.pointer_down {
                self.spring_at = None;
                if self.view.scale < 1.0 - 1e-3 {
                    self.animate(View::FIT, SPRING_DURATION, Easing::BackOut, input.now);
                }
            }
        }

        self.handle_wheel(input, fitted, &mut events);
        self.handle_pointer(input, fitted, &mut events);
        events
    }

    // ── Wheel ──────────────────────────────────────────────────────────────

    fn handle_wheel(&mut self, input: &Input, fitted: Vec2, events: &mut Vec<GestureEvent>) {
        let mut dy = 0.0;
        for (unit, delta, _ctrl) in &input.wheel {
            dy += normalize_wheel(*delta, *unit).y;
        }
        if input.wheel.is_empty() {
            // No wheel this frame: a real pinch (touchscreen) may still have
            // produced a zoom factor.
            if (input.zoom_delta - 1.0).abs() > 1e-3 {
                let anchor = input.pointer.unwrap_or(Vec2::ZERO);
                let target = rubber_band_scale(self.view.scale, input.zoom_delta);
                self.set_zoom(target, anchor, fitted, input, Duration::ZERO);
            }
            return;
        }
        if dy == 0.0 {
            return;
        }

        // The by-feel flag (§6 M1): tick between files instead of zooming, but
        // only while fitted and only when the wheel is not being used as an
        // explicit ctrl+wheel zoom.
        if self.anim.is_none()
            && self.swipe_navigates
            && wheel_action(self.view.scale, input.ctrl, self.wheel_navigates)
                == WheelAction::Navigate
        {
            self.wheel_nav += dy;
            while self.wheel_nav.abs() >= WHEEL_NAV_THRESHOLD {
                let step = self.wheel_nav.signum();
                self.wheel_nav -= step * WHEEL_NAV_THRESHOLD;
                events.push(GestureEvent::Navigate(step as i32));
            }
            return;
        }
        self.wheel_nav = 0.0;

        let anchor = input.pointer.unwrap_or(Vec2::ZERO);
        // Compound against where the *last* notch was headed, not against where
        // the blend has got to so far. Rolling the wheel faster than the 300 ms
        // ease can keep up used to lose most of the travel — every event read a
        // scale that was still catching up to the one before it, so ten fast
        // notches zoomed less than ten slow ones. The animation is presentation;
        // the target is the state.
        let base = self.anim.map(|a| a.to).unwrap_or(self.view);
        let target = rubber_band_scale(base.scale, wheel_zoom_factor(dy));
        self.set_zoom_from(base, target, anchor, fitted, input, WHEEL_DURATION);
    }

    /// Animate toward `target_scale` anchored at `anchor`, then spring back if
    /// the rubber band left us under 1 (Carousel: the 400 ms back-out chaser).
    fn set_zoom(
        &mut self,
        target_scale: f32,
        anchor: Vec2,
        fitted: Vec2,
        input: &Input,
        duration: Duration,
    ) {
        self.set_zoom_from(self.view, target_scale, anchor, fitted, input, duration);
    }

    /// The same, but anchored on a view that is not necessarily the one on
    /// screen — the wheel compounds against its own pending target.
    fn set_zoom_from(
        &mut self,
        from: View,
        target_scale: f32,
        anchor: Vec2,
        fitted: Vec2,
        input: &Input,
        duration: Duration,
    ) {
        let mut to = zoom_about(from, target_scale, anchor);
        to.pan = clamp_pan(to.pan, fitted, input.viewport, to.scale);
        if to.scale < 1.0 {
            // Under fit: ease toward the rubber-banded target like any other
            // wheel step, and *schedule* the spring for when that blend ends.
            // Every further tick pushes the deadline out, so the spring never
            // fights a wheel that is still rolling — it fires once, after the
            // last event, exactly like the Carousel's `lastWheelEvent` guard.
            if duration.is_zero() {
                self.view = to;
                self.anim = None;
                self.spring_at = Some(input.now + PINCH_SPRING_IDLE);
            } else {
                self.animate(to, duration, Easing::OutQuint, input.now);
                self.spring_at = Some(input.now + duration);
            }
            return;
        }
        self.spring_at = None;
        if duration.is_zero() {
            self.view = to;
            self.anim = None;
        } else {
            self.animate(to, duration, Easing::OutQuint, input.now);
        }
    }

    fn animate(&mut self, to: View, duration: Duration, easing: Easing, now: Instant) {
        self.anim = Some(Anim {
            from: self.view,
            to,
            t0: now,
            duration,
            easing,
        });
    }

    // ── Pointer ────────────────────────────────────────────────────────────

    fn handle_pointer(&mut self, input: &Input, fitted: Vec2, events: &mut Vec<GestureEvent>) {
        if input.pointer_pressed {
            self.phase = Phase::Indeterminate;
            self.press_travel = Vec2::ZERO;
            self.press_at = Some(input.now);
            // Taking the view back from a running animation, at wherever it
            // had got to — the Carousel's `commitStyles(); cancel()`. A
            // mid-snap-back offset is caught the same way: the new drag picks
            // the item up wherever the settle has carried it. The release
            // path owns any sub-fit spring from here.
            self.anim = None;
            self.spring_at = None;
            if let Some(s) = self.handoff_settle.take() {
                self.handoff = s.value(input.now);
            }
            if let Some(s) = self.dismiss_settle.take() {
                self.dismiss = s.value(input.now);
            }
            if let Some(s) = self.page_settle.take() {
                self.page_handoff = s.value(input.now);
            }
        }

        if input.pointer_down && self.phase != Phase::Idle {
            self.press_travel = self.press_travel + input.pointer_delta;
            if self.phase == Phase::Indeterminate {
                self.commit_phase(input);
            }
            self.drag(input, fitted);
        }

        if input.pointer_released {
            self.release(input, fitted, events);
        }
    }

    /// The commit: 10 px of travel, then the dominant axis decides (§4.3).
    fn commit_phase(&mut self, input: &Input) {
        // Ctrl+drag is the pinch stand-in — there is no touchpad pinch on
        // Wayland (§7 risk 2), and vertical drag is the gesture people already
        // make for "zoom" in every other app that offers this.
        if input.ctrl {
            self.phase = Phase::PinchZoom;
            return;
        }
        if self.press_travel.length() < DRAG_THRESHOLD {
            return;
        }
        let horizontal = self.press_travel.x.abs() >= self.press_travel.y.abs();
        let zoomed = self.view.scale > 1.0 + FIT_EPSILON;
        // A vertical drag on a paged document turns pages instead of
        // dismissing — unless there is no page that way, in which case the
        // quick-look dismiss is still what a downward flick means (§6 M3).
        self.page_drag = !horizontal && !zoomed && self.can_page(self.press_travel.y);
        self.phase = match (horizontal, zoomed) {
            // Zoomed in, any direction: pan the picture. Horizontal pans still
            // hand off once they run out of picture, which `drag` handles.
            (_, true) => Phase::PinchZoom,
            (true, false) => Phase::PanX,
            (false, false) => Phase::PanYDismiss,
        };
    }

    fn drag(&mut self, input: &Input, fitted: Vec2) {
        let d = input.pointer_delta;
        match self.phase {
            Phase::Indeterminate | Phase::Idle => {}
            Phase::PinchZoom => {
                if input.ctrl {
                    // Ctrl+drag: vertical travel is a zoom about the press point.
                    let anchor = input.pointer.unwrap_or(Vec2::ZERO);
                    let factor = 1.0 - d.y * 0.01;
                    let target = rubber_band_scale(self.view.scale, factor);
                    let mut to = zoom_about(self.view, target, anchor);
                    to.pan = clamp_pan(to.pan, fitted, input.viewport, to.scale);
                    self.view = to;
                    return;
                }
                // A plain drag while zoomed pans, and any horizontal travel the
                // clamp refuses becomes handoff — the Carousel's "near the
                // edge and still moving that way" branch, expressed as the
                // leftover rather than as a separate edge test.
                let wanted = self.view.pan + d;
                let clamped = clamp_pan(wanted, fitted, input.viewport, self.view.scale);
                let leftover = wanted - clamped;
                self.view.pan = clamped;
                if leftover.x != 0.0 && self.swipe_navigates {
                    self.handoff += leftover.x;
                }
                // The vertical leftover is the page edge: panning past the top
                // of a page is how you reach the previous one (§6 M3). It only
                // accumulates while there *is* a page that way; otherwise the
                // clamp's 100 px of overshoot is the whole answer, as before.
                if leftover.y != 0.0 && (self.page_handoff != 0.0 || self.can_page(leftover.y)) {
                    self.page_handoff += leftover.y;
                }
            }
            Phase::PanX => {
                // With navigation locked there is nothing for a horizontal
                // drag at fit to *do*: the picture already fits, so it cannot
                // pan, and the file it would have handed off to is not
                // reachable this way. The drag is inert rather than springy —
                // sliding the picture and then putting it back would promise a
                // handoff that never comes.
                if self.swipe_navigates {
                    self.handoff += d.x;
                }
            }
            Phase::PanYDismiss => {
                if self.page_drag {
                    self.page_handoff += d.y;
                } else {
                    self.dismiss += d.y;
                }
            }
        }
    }

    fn release(&mut self, input: &Input, fitted: Vec2, events: &mut Vec<GestureEvent>) {
        let phase = self.phase;
        self.phase = Phase::Idle;

        // A press that neither travelled nor lingered is a click.
        let held = self
            .press_at
            .map(|t| input.now.duration_since(t))
            .unwrap_or(Duration::MAX);
        let is_click = held < TAP_DURATION
            && input.velocity.length() < TAP_MAX_VELOCITY
            && self.press_travel.length() < DRAG_THRESHOLD;
        self.press_at = None;

        if is_click {
            events.push(GestureEvent::Tap);
            self.handle_click(input, fitted);
            self.spring_handoff_back(input.now);
            return;
        }

        match phase {
            Phase::PanX => {
                self.settle_handoff(input, events);
            }
            Phase::PanYDismiss if self.page_drag => {
                self.settle_page_handoff(input, events);
            }
            Phase::PanYDismiss => {
                if input.velocity.y.abs() > DISMISS_VELOCITY
                    || self.dismiss.abs() > dismiss_distance(input.viewport)
                {
                    events.push(GestureEvent::Dismiss);
                } else {
                    self.spring_handoff_back(input.now);
                }
            }
            Phase::PinchZoom => {
                if self.page_handoff != 0.0 {
                    // `settle_page_handoff` springs the rest back itself.
                    self.settle_page_handoff(input, events);
                } else if self.handoff != 0.0 {
                    self.settle_handoff(input, events);
                } else if self.view.scale <= 1.0 + FIT_EPSILON {
                    self.animate(View::FIT, SPRING_DURATION, Easing::BackOut, input.now);
                } else {
                    // Momentum: ONE eased animation, not a physics loop (§4.3).
                    let offset = momentum_offset(input.velocity);
                    let to = View {
                        scale: self.view.scale,
                        pan: clamp_pan(
                            self.view.pan + offset,
                            fitted,
                            input.viewport,
                            self.view.scale,
                        ),
                    };
                    self.animate(to, MOMENTUM_DURATION, Easing::OutQuint, input.now);
                }
            }
            Phase::Idle | Phase::Indeterminate => self.spring_handoff_back(input.now),
        }
    }

    /// The Carousel's release rule: past 150 px, or a >0.5 px/ms flick,
    /// commits — a fast flick can carry several items. Otherwise the handoff
    /// snaps back. While zoomed, velocity counts half, distance a quarter, and
    /// a flick never skips more than one.
    fn settle_handoff(&mut self, input: &Input, events: &mut Vec<GestureEvent>) {
        let zoomed = self.view.scale > 1.0 + FIT_EPSILON;
        let mut velocity = input.velocity.x.abs();
        let mut distance = self.handoff.abs();
        if zoomed {
            velocity *= 0.5;
            distance *= 0.25;
        }
        let moved_fast = velocity > FLICK_VELOCITY;
        let moved_far = distance > COMMIT_DISTANCE;
        if (moved_far || moved_fast) && self.handoff != 0.0 {
            let factor = if input.touch {
                FLICK_FACTOR_TOUCH
            } else {
                FLICK_FACTOR_MOUSE
            };
            let mut amount = (velocity * factor).ceil().clamp(1.0, MAX_FLICK_ITEMS) as i32;
            if zoomed {
                amount = 1;
            }
            // Dragging the content right reveals what is to its left.
            let step = if self.handoff > 0.0 { -amount } else { amount };
            // The committed slide continues from where the drag let go.
            self.pending_slide_from = Some(self.handoff);
            events.push(GestureEvent::Navigate(step));
        }
        self.spring_handoff_back(input.now);
    }

    /// The vertical twin of [`settle_handoff`](Self::settle_handoff): a third
    /// of the viewport *height*, or a fling, turns the page.
    fn settle_page_handoff(&mut self, input: &Input, events: &mut Vec<GestureEvent>) {
        let moved_far = self.page_handoff.abs() > input.viewport.y * HANDOFF_COMMIT_FRACTION;
        let moved_fast = input.velocity.y.abs() > HANDOFF_FLING_VELOCITY;
        if (moved_far || moved_fast) && self.page_handoff != 0.0 {
            // The committed turn continues from where the drag let go — the
            // horizontal twin's line, for the horizontal twin's reason.
            self.pending_page_slide_from = Some(self.page_handoff);
            // Dragging the page down reveals the page above it.
            events.push(GestureEvent::PageStep(if self.page_handoff > 0.0 {
                -1
            } else {
                1
            }));
        }
        // …and an *uncommitted* one springs back from there rather than
        // vanishing: zeroing the offset here is what made a dropped page snap
        // to nothing before either animation could be seeded from it.
        self.spring_handoff_back(input.now);
    }

    /// A released, uncommitted drag animates back into place — the Carousel's
    /// snap-back — rather than teleporting.
    fn spring_handoff_back(&mut self, now: Instant) {
        if self.handoff != 0.0 {
            self.handoff_settle = Some(Settle::new(self.handoff, now));
        }
        if self.dismiss != 0.0 {
            self.dismiss_settle = Some(Settle::new(self.dismiss, now));
        }
        if self.page_handoff != 0.0 {
            self.page_settle = Some(Settle::new(self.page_handoff, now));
        }
        self.handoff = 0.0;
        self.dismiss = 0.0;
        self.page_handoff = 0.0;
        self.page_drag = false;
    }

    fn handle_click(&mut self, input: &Input, fitted: Vec2) {
        let pos = input.pointer.unwrap_or(Vec2::ZERO);
        let double = self
            .last_click
            .map(|t| input.now.duration_since(t) < DOUBLE_CLICK_WINDOW)
            .unwrap_or(false)
            // A "double click" whose two halves are 200 px apart is two clicks.
            && (pos - self.last_click_pos).length() < 32.0;
        self.last_click = Some(input.now);
        self.last_click_pos = pos;
        if !double {
            return;
        }
        self.last_click = None;
        if (self.view.scale - 1.0).abs() <= FIT_EPSILON {
            self.zoom_to(DOUBLE_CLICK_SCALE, pos, fitted, input);
        } else {
            self.animate(View::FIT, ZOOM_DURATION, Easing::OutQuint, input.now);
        }
    }

    // ── Keyboard-driven zoom (§4.3, §5) ────────────────────────────────────

    /// Handle a zoom/fit command. Keyboard zoom is anchored at the viewport
    /// centre, which is what makes `=` `=` `=` feel like a telescope rather
    /// than like a drag.
    pub fn command(&mut self, cmd: Command, input: &Input) -> bool {
        let fitted = fit_size(input.content, input.viewport);
        if fitted.x <= 0.0 {
            return false;
        }
        // 100% / 200% are in *source* pixels, so they are only meaningful
        // relative to how much the fit already scaled the image.
        let fit_scale = fitted.x / input.content.x.max(1.0);
        match cmd {
            Command::ZoomIn => {
                let target = (self.view.scale * KEY_ZOOM_STEP).min(MAX_SCALE);
                self.zoom_to(target, Vec2::ZERO, fitted, input);
            }
            Command::ZoomOut => {
                let target = (self.view.scale / KEY_ZOOM_STEP).max(1.0);
                self.zoom_to(target, Vec2::ZERO, fitted, input);
            }
            Command::ZoomFit => {
                self.animate(View::FIT, ZOOM_DURATION, Easing::OutQuint, input.now);
            }
            Command::ZoomActual => {
                let target = (1.0 / fit_scale).clamp(1.0, MAX_SCALE);
                self.zoom_to(target, Vec2::ZERO, fitted, input);
            }
            // One arm for the whole number row: which multiple of source it is
            // is the only thing that differs.
            Command::ZoomDouble | Command::ZoomTriple | Command::ZoomQuadruple => {
                let multiple = match cmd {
                    Command::ZoomTriple => 3.0,
                    Command::ZoomQuadruple => 4.0,
                    _ => 2.0,
                };
                let target = (multiple / fit_scale).clamp(1.0, MAX_SCALE);
                self.zoom_to(target, Vec2::ZERO, fitted, input);
            }
            _ => return false,
        }
        true
    }

    fn zoom_to(&mut self, target_scale: f32, anchor: Vec2, fitted: Vec2, input: &Input) {
        let mut to = zoom_about(self.view, target_scale, anchor);
        to.pan = clamp_pan(to.pan, fitted, input.viewport, to.scale);
        self.animate(to, ZOOM_DURATION, Easing::OutQuint, input.now);
    }

    /// Ease to `to`, the way a key's zoom eases — for the zooms the app works
    /// out itself (the loupe's dragged region and double-click,
    /// `ui::loupe`). `to` is taken as already clamped.
    pub fn animate_to(&mut self, to: View, now: Instant) {
        self.spring_at = None;
        self.animate(to, ZOOM_DURATION, Easing::OutQuint, now);
    }

    /// Carry a running zoom on in a frame the pointer is not the machine's —
    /// over the grade panel, say. [`Gestures::update`] samples the animation
    /// only in the frames it is fed, and a zoom the app started (the loupe's,
    /// a key's) must not stop where the hand happens to be resting.
    pub fn tick(&mut self, now: Instant) {
        if let Some(anim) = self.anim {
            let (view, done) = anim.sample(now);
            self.view = view;
            if done {
                self.anim = None;
            }
        }
    }

    /// Slide a zoomed view by `delta` screen points, clamped as a drag's pan
    /// is — the loupe's middle-button pan, where the primary drag is busy
    /// drawing a region. Nothing at the fit, where there is nothing to pan.
    pub fn pan_by(&mut self, delta: Vec2, input: &Input) {
        if !self.is_zoomed() {
            return;
        }
        let fitted = fit_size(input.content, input.viewport);
        self.anim = None;
        self.view.pan = clamp_pan(
            self.view.pan + delta,
            fitted,
            input.viewport,
            self.view.scale,
        );
    }

    /// Is the view zoomed past fit? `Esc`'s layering asks this (§5).
    pub fn is_zoomed(&self) -> bool {
        self.view.scale > 1.0 + FIT_EPSILON
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEWPORT: Vec2 = Vec2 { x: 800.0, y: 600.0 };

    #[test]
    fn easing_curves_start_at_zero_and_end_at_one() {
        for e in [Easing::OutQuint, Easing::BackOut] {
            assert!((e.apply(0.0)).abs() < 1e-4, "{e:?} at 0");
            assert!((e.apply(1.0) - 1.0).abs() < 1e-4, "{e:?} at 1");
            // Out of range is clamped, never extrapolated.
            assert_eq!(e.apply(-1.0), 0.0);
            assert_eq!(e.apply(2.0), 1.0);
        }
    }

    /// `cubic-bezier(0.22, 1, 0.36, 1)` is front-loaded: most of the distance
    /// is covered in the first third. That is what makes the fling read as
    /// deceleration rather than as a slide.
    #[test]
    fn out_quint_is_front_loaded() {
        let a = Easing::OutQuint.apply(0.25);
        let b = Easing::OutQuint.apply(0.5);
        assert!(
            a > 0.6,
            "quarter of the time should cover most of it, got {a}"
        );
        assert!(b > 0.9, "half the time should be nearly done, got {b}");
        // Monotonic — no wobble on the way.
        let mut prev = 0.0;
        for i in 0..=20 {
            let v = Easing::OutQuint.apply(i as f32 / 20.0);
            assert!(v >= prev - 1e-4, "not monotonic at {i}");
            prev = v;
        }
    }

    /// back-out(1.30) must actually overshoot — that is the whole reason it is
    /// the spring curve rather than another ease-out.
    #[test]
    fn back_out_overshoots_past_one_then_settles() {
        let peak = (0..=40)
            .map(|i| Easing::BackOut.apply(i as f32 / 40.0))
            .fold(0.0f32, f32::max);
        assert!(peak > 1.0, "back-out never overshot (peak {peak})");
        assert!(peak < 1.2, "back-out overshot absurdly (peak {peak})");
        assert!((Easing::BackOut.apply(1.0) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn a_wide_image_fits_by_width() {
        let fitted = fit_size(Vec2::new(4000.0, 1000.0), VIEWPORT);
        assert!((fitted.x - 800.0).abs() < 1e-3);
        assert!((fitted.y - 200.0).abs() < 1e-3);
        // A tall one fits by height.
        let fitted = fit_size(Vec2::new(1000.0, 4000.0), VIEWPORT);
        assert!((fitted.y - 600.0).abs() < 1e-3);
        assert!((fitted.x - 150.0).abs() < 1e-3);
        // Degenerate input must not divide by zero.
        assert_eq!(fit_size(Vec2::ZERO, VIEWPORT), Vec2::ZERO);
    }

    /// The clamp is the ported `calcBounds`: the far edge may pass the viewport
    /// edge by exactly CLAMP_PADDING, and no further.
    #[test]
    fn pan_clamp_allows_exactly_one_hundred_pixels_of_overshoot() {
        // A full-bleed image at 2×: content 1600×1200 in an 800×600 viewport.
        let fitted = VIEWPORT;
        let limit = (1600.0 - 800.0) / 2.0 + CLAMP_PADDING; // 500
        let p = clamp_pan(Vec2::new(9999.0, 0.0), fitted, VIEWPORT, 2.0);
        assert!((p.x - limit).abs() < 1e-3, "got {}", p.x);
        let p = clamp_pan(Vec2::new(-9999.0, 0.0), fitted, VIEWPORT, 2.0);
        assert!((p.x + limit).abs() < 1e-3);
        // Inside the bounds, the pan is untouched.
        let p = clamp_pan(Vec2::new(120.0, -30.0), fitted, VIEWPORT, 2.0);
        assert_eq!(p, Vec2::new(120.0, -30.0));
    }

    /// An axis whose content is narrower than the viewport less both paddings
    /// is pinned dead centre — the Carousel's `imageW*scale < viewportW - 2p`.
    #[test]
    fn a_narrow_axis_is_pinned_to_the_centre() {
        // A 200-wide letterboxed strip in an 800 viewport at scale 1.
        let fitted = Vec2::new(200.0, 600.0);
        let p = clamp_pan(Vec2::new(300.0, 0.0), fitted, VIEWPORT, 1.0);
        assert_eq!(p.x, 0.0);
        // At scale 4 the content is 800 wide — no longer narrow, so it moves.
        let p = clamp_pan(Vec2::new(300.0, 0.0), fitted, VIEWPORT, 4.0);
        assert!(p.x > 0.0);
    }

    #[test]
    fn zoom_keeps_the_anchored_point_under_the_cursor() {
        let view = View::FIT;
        let anchor = Vec2::new(200.0, -100.0);
        let zoomed = zoom_about(view, 3.0, anchor);
        // The content point under the anchor is unchanged by the zoom.
        let before = (anchor - view.pan) * (1.0 / view.scale);
        let after = (anchor - zoomed.pan) * (1.0 / zoomed.scale);
        assert!((before.x - after.x).abs() < 1e-3, "{before:?} vs {after:?}");
        assert!((before.y - after.y).abs() < 1e-3);
        // Zooming about the centre never introduces a pan.
        assert_eq!(zoom_about(View::FIT, 3.0, Vec2::ZERO).pan, Vec2::ZERO);
    }

    #[test]
    fn the_rubber_band_resists_below_fit_and_clamps_above_the_ceiling() {
        // Above 1, it is a plain multiply up to the ceiling.
        assert!((rubber_band_scale(1.0, 2.0) - 2.0).abs() < 1e-4);
        assert!((rubber_band_scale(5.0, 4.0) - MAX_SCALE).abs() < 1e-4);
        // Below 1 the shrink is resisted: the result is *larger* than the
        // naive product, and increasingly so the further down you go.
        let naive = 1.0 * 0.5;
        let banded = rubber_band_scale(1.0, 0.5);
        assert!(banded >= naive, "{banded} should resist past {naive}");
        let deep = rubber_band_scale(0.6, 0.5);
        assert!(deep > 0.6 * 0.5, "resistance must grow with depth");
        // …and never past the floor.
        assert!(rubber_band_scale(0.51, 0.1) >= MIN_SCALE - 1e-6);
    }

    #[test]
    fn circ_in_is_the_carousel_curve() {
        assert!((circ_in(0.0)).abs() < 1e-6);
        assert!((circ_in(1.0) - 1.0).abs() < 1e-6);
        // 1 - sqrt(1 - 0.5²) = 1 - sqrt(0.75)
        assert!((circ_in(0.5) - (1.0 - 0.75f32.sqrt())).abs() < 1e-6);
    }

    #[test]
    fn wheel_normalization_scales_lines_and_clamps_the_tick() {
        // Points pass through, up to the clamp.
        assert_eq!(
            normalize_wheel(Vec2::new(0.0, 10.0), WheelUnit::Point).y,
            10.0
        );
        assert_eq!(
            normalize_wheel(Vec2::new(0.0, 400.0), WheelUnit::Point).y,
            24.0
        );
        assert_eq!(
            normalize_wheel(Vec2::new(0.0, -400.0), WheelUnit::Point).y,
            -24.0
        );
        // One line is 8 points; three lines saturate the 24-point clamp.
        assert_eq!(normalize_wheel(Vec2::new(0.0, 1.0), WheelUnit::Line).y, 8.0);
        assert_eq!(
            normalize_wheel(Vec2::new(0.0, 9.0), WheelUnit::Line).y,
            24.0
        );
        assert_eq!(
            normalize_wheel(Vec2::new(0.0, 1.0), WheelUnit::Page).y,
            24.0
        );
    }

    /// Both sides of the by-feel flag, so flipping the const cannot silently
    /// ship an untested behaviour.
    #[test]
    fn the_wheel_behaviour_flag_decides_only_the_fitted_case() {
        // Flag off (the shipped default): the wheel always zooms.
        assert_eq!(wheel_action(1.0, false, false), WheelAction::Zoom);
        assert_eq!(wheel_action(2.5, false, false), WheelAction::Zoom);
        // Flag on: it navigates *only* at fit, and never when Ctrl is held —
        // ctrl+wheel stays an explicit zoom either way.
        assert_eq!(wheel_action(1.0, false, true), WheelAction::Navigate);
        assert_eq!(wheel_action(1.0, true, true), WheelAction::Zoom);
        assert_eq!(wheel_action(2.5, false, true), WheelAction::Zoom);
        // The fit epsilon is the Carousel's, not exact equality.
        assert_eq!(wheel_action(1.005, false, true), WheelAction::Navigate);
        assert_eq!(wheel_action(1.05, false, true), WheelAction::Zoom);
    }

    /// End to end with the flag on: three wheel notches at fit tick forward,
    /// and once zoomed the same wheel goes back to zooming.
    #[test]
    fn with_the_flag_on_a_wheel_at_fit_navigates() {
        let mut g = Gestures::new();
        g.wheel_navigates = true;
        let t0 = Instant::now();
        let mut i = input(t0);
        // Two lines = 16 points, past the 12-point notch threshold, once.
        i.wheel = vec![(WheelUnit::Line, Vec2::new(0.0, 2.0), false)];
        assert_eq!(g.update(&i), vec![GestureEvent::Navigate(1)]);
        assert_eq!(g.view().scale, 1.0, "navigating must not also zoom");

        // Ctrl+wheel is still an explicit zoom even with the flag on.
        let mut i = input(t0 + Duration::from_millis(50));
        i.ctrl = true;
        i.wheel = vec![(WheelUnit::Point, Vec2::new(0.0, -10.0), true)];
        assert!(g.update(&i).is_empty());
        g.update(&input(t0 + Duration::from_millis(500)));
        assert!(g.view().scale > 1.0);
    }

    #[test]
    fn wheel_up_zooms_in_and_down_zooms_out() {
        // deltaY is negative when scrolling up on every device here.
        assert!(wheel_zoom_factor(-8.0) > 1.0);
        assert!(wheel_zoom_factor(8.0) < 1.0);
        // e^(−dy · rate), which is what makes the ratio the same at every zoom:
        // two notches are one notch squared…
        let one = wheel_zoom_factor(-8.0);
        assert!((wheel_zoom_factor(-16.0) - one * one).abs() < 1e-4);
        // …and a notch back out is exactly the inverse of a notch in.
        assert!((wheel_zoom_factor(8.0) * one - 1.0).abs() < 1e-5);
        // And it is a bigger step than the old linear rule's 1.24 per notch.
        assert!(one > 1.35, "got {one}");
    }

    /// A quarter of the window, floored for a short one and capped for a tall
    /// one — 25 % of a 1440 px screen is further than a dismiss should ever ask.
    #[test]
    fn the_dismiss_distance_is_a_quarter_of_the_window_within_bounds() {
        assert!((dismiss_distance(Vec2::new(875.0, 600.0)) - 150.0).abs() < 0.01);
        assert_eq!(
            dismiss_distance(Vec2::new(875.0, 200.0)),
            DISMISS_DISTANCE_MIN
        );
        assert_eq!(
            dismiss_distance(Vec2::new(2560.0, 1440.0)),
            DISMISS_DISTANCE_MAX
        );
    }

    #[test]
    fn momentum_is_three_hundred_milliseconds_of_travel_capped_at_three_thousand() {
        // 0.5 px/ms → 150 px.
        let m = momentum_offset(Vec2::new(0.5, 0.0));
        assert!((m.x - 150.0).abs() < 1e-3, "got {}", m.x);
        // Sign is preserved.
        assert!((momentum_offset(Vec2::new(-0.5, 0.0)).x + 150.0).abs() < 1e-3);
        // …and it saturates rather than launching the image into orbit.
        assert!((momentum_offset(Vec2::new(50.0, 0.0)).x - 3000.0).abs() < 1e-3);
        assert!((momentum_offset(Vec2::new(0.0, -50.0)).y + 3000.0).abs() < 1e-3);
        // A dead stop flings nowhere.
        assert_eq!(momentum_offset(Vec2::ZERO).x.abs(), 0.0);
    }

    /// A momentum target is a *clamped* pan, so a hard fling at the edge stops
    /// at the edge rather than sailing off it.
    #[test]
    fn a_momentum_target_still_respects_the_clamp() {
        let fitted = VIEWPORT;
        let from = View {
            scale: 2.0,
            pan: Vec2::new(400.0, 0.0),
        };
        let offset = momentum_offset(Vec2::new(5.0, 0.0)); // 1500 px
        let to = clamp_pan(from.pan + offset, fitted, VIEWPORT, from.scale);
        assert!((to.x - 500.0).abs() < 1e-3, "got {}", to.x);
    }

    fn input(now: Instant) -> Input {
        Input {
            viewport: VIEWPORT,
            touch: false,
            content: Vec2::new(1600.0, 1200.0),
            pointer: Some(Vec2::ZERO),
            pointer_down: false,
            pointer_pressed: false,
            pointer_released: false,
            pointer_double: false,
            shift: false,
            secondary_pressed: false,
            secondary_down: false,
            secondary_released: false,
            middle_down: false,
            pointer_delta: Vec2::ZERO,
            velocity: Vec2::ZERO,
            ctrl: false,
            wheel: Vec::new(),
            zoom_delta: 1.0,
            now,
        }
    }

    /// The commit-once rule: a gesture that started horizontally stays PanX
    /// even when the pointer later moves mostly vertically.
    #[test]
    fn a_committed_gesture_never_reclassifies() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        assert_eq!(g.phase(), Phase::Indeterminate);

        let mut i = input(t0 + Duration::from_millis(20));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(20.0, 2.0);
        g.update(&i);
        assert_eq!(g.phase(), Phase::PanX);

        // Now drag hard downward — it must still be PanX.
        let mut i = input(t0 + Duration::from_millis(40));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, 200.0);
        g.update(&i);
        assert_eq!(g.phase(), Phase::PanX);
    }

    /// Under the 10 px threshold nothing commits at all.
    #[test]
    fn a_gesture_under_the_threshold_stays_indeterminate() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(20));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(6.0, 4.0);
        g.update(&i);
        assert_eq!(g.phase(), Phase::Indeterminate);
    }

    #[test]
    fn a_vertical_drag_at_fit_dismisses() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);

        let viewport = input(t0).viewport;
        let mut i = input(t0 + Duration::from_millis(30));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(2.0, dismiss_distance(viewport) + 10.0);
        g.update(&i);
        assert_eq!(g.phase(), Phase::PanYDismiss);

        let mut i = input(t0 + Duration::from_millis(60));
        i.pointer_released = true;
        let events = g.update(&i);
        assert_eq!(events, vec![GestureEvent::Dismiss]);
    }

    /// The drop has to be a quarter of the window, not the 60 px it was: a
    /// hesitant scroll must not close the thing you are looking at.
    #[test]
    fn a_short_vertical_drag_springs_back_instead_of_dismissing() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let viewport = input(t0).viewport;
        assert!((dismiss_distance(viewport) - viewport.y * 0.25).abs() < 0.01);

        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);

        let mut i = input(t0 + Duration::from_millis(30));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, dismiss_distance(viewport) - 20.0);
        g.update(&i);
        assert_eq!(g.phase(), Phase::PanYDismiss);

        let mut i = input(t0 + Duration::from_millis(400));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![], "it quit on a half-hearted drag");
    }

    /// §6 M3's `pan-y-page`: on a paged document a vertical drag turns pages
    /// instead of dismissing — and the direction is the Carousel's, dragging
    /// the page *down* to reveal the one above it.
    #[test]
    fn a_vertical_drag_on_a_paged_document_turns_the_page() {
        let mut g = Gestures::new();
        g.set_pages(Some((1, 3))); // page 2 of 3: pages both ways
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);

        let mut i = input(t0 + Duration::from_millis(30));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, -300.0); // dragged up → next page
        g.update(&i);
        assert_eq!(g.phase(), Phase::PanYDismiss);
        assert!(
            g.page_offset(i.now) < 0.0,
            "the page should follow the drag"
        );

        let mut i = input(t0 + Duration::from_millis(60));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![GestureEvent::PageStep(1)]);
        // The pages are still where the drag left them: the release seeds what
        // happens next *from* the drop, and does not put them back first.
        assert!(
            (g.page_offset(i.now) + 300.0).abs() < 0.5,
            "{}",
            g.page_offset(i.now)
        );
        // The app answers the event by turning the page, which is what takes
        // the finished gesture's offset off the table.
        g.set_pages(Some((2, 3)));
        g.land_on_page(1, &i);
        assert_eq!(g.page_offset(i.now), 0.0);

        // Downward is the previous page.
        let mut i = input(t0 + Duration::from_millis(100));
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(130));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, 300.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(160));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![GestureEvent::PageStep(-1)]);
    }

    /// **A dropped page carries on from where it was dropped**, committed or
    /// not — the horizontal edge handoff's rule, on the vertical axis.
    ///
    /// The bug this pins: the release zeroed the offset before either animation
    /// could be seeded from it, so a page dragged half-way across the window
    /// snapped back to nothing and then began its journey again from the edge.
    #[test]
    fn a_released_page_drag_carries_on_from_the_drop() {
        let t0 = Instant::now();
        let drag = -300.0;

        // Committed: the turn starts from the drop and finishes at home.
        let mut g = Gestures::new();
        g.set_pages(Some((1, 3)));
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(30));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, drag);
        g.update(&i);
        let held = g.page_offset(i.now);
        assert!((held - drag).abs() < 0.5, "{held}");

        let mut i = input(t0 + Duration::from_millis(60));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![GestureEvent::PageStep(1)]);
        // The app turns the page and starts the slide. The new page picks up
        // exactly where the old one was let go — a viewport away *less* the
        // distance the hand already covered — and never jumps back to the edge.
        let at = i.now;
        g.start_page_slide(1, &i, at);
        let from = g.page_offset(at);
        assert!(
            (from - (i.viewport.y + drag)).abs() < 0.5,
            "the slide restarted from the origin: {from}"
        );
        assert!(from < i.viewport.y - 100.0);
        assert!(g.page_offset(at + PAGE_SLIDE_DURATION / 2).abs() < from.abs());
        assert_eq!(g.page_offset(at + PAGE_SLIDE_DURATION), 0.0);

        // …and the *next* turn, which nothing carried into, travels the whole
        // viewport as it always did.
        let later = at + PAGE_SLIDE_DURATION;
        g.start_page_slide(1, &i, later);
        assert_eq!(g.page_offset(later), i.viewport.y);

        // Uncommitted: too short to turn a page, so it springs back — from the
        // drop, over the settle's own 300 ms, rather than vanishing on release.
        let mut g = Gestures::new();
        g.set_pages(Some((1, 3)));
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(30));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, -40.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(600));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![], "40 px is not a page turn");
        assert!(
            (g.page_offset(i.now) + 40.0).abs() < 0.5,
            "it snapped instead of springing"
        );
        assert!(g.page_offset(i.now + Duration::from_millis(150)).abs() < 40.0);
        assert_eq!(g.page_offset(i.now + Duration::from_millis(400)), 0.0);
    }

    /// **A swipe travels; a key arrives.** The committed swipe hands over to a
    /// slide that starts a viewport away and eases in, and everything else —
    /// `↑`/`↓`, a typed page number, a drag on the page control — lands with
    /// no transition at all, which is what `←`/`→` between files have always
    /// done.
    #[test]
    fn only_a_swipe_slides_a_page_in() {
        let t0 = Instant::now();
        let i = input(t0);

        let mut swiped = Gestures::new();
        swiped.set_pages(Some((1, 3)));
        swiped.start_page_slide(1, &i, t0);
        assert!(
            swiped.is_animating(t0),
            "a committed swipe has a slide to run"
        );
        assert_eq!(
            swiped.page_offset(t0),
            i.viewport.y,
            "it starts a page away"
        );
        assert!(swiped.page_offset(t0 + PAGE_SLIDE_DURATION / 2) < i.viewport.y);
        assert_eq!(swiped.page_offset(t0 + PAGE_SLIDE_DURATION), 0.0);

        let mut keyed = Gestures::new();
        keyed.set_pages(Some((1, 3)));
        keyed.land_on_page(1, &i);
        assert_eq!(
            keyed.page_offset(t0),
            0.0,
            "a key has nowhere to travel from"
        );
        assert!(!keyed.is_animating(t0), "and nothing to animate");

        // Either way the live handoff a drag left behind is cleared, so a page
        // turn never inherits the offset of the gesture before it.
        for g in [&mut swiped, &mut keyed] {
            g.page_handoff = 40.0;
            g.land_on_page(-1, &i);
            assert_eq!(g.page_handoff, 0.0);
        }
    }

    /// …but the quick-look dismiss is not lost: on the first page there is no
    /// previous page, so dragging down means what it always meant. Same for a
    /// single-page document, and for a file with no pages at all.
    #[test]
    fn the_dismiss_survives_at_the_edges_of_a_document() {
        for pages in [None, Some((0usize, 1usize)), Some((0, 3))] {
            let mut g = Gestures::new();
            g.set_pages(pages);
            let t0 = Instant::now();
            let mut i = input(t0);
            i.pointer_pressed = true;
            i.pointer_down = true;
            g.update(&i);
            let mut i = input(t0 + Duration::from_millis(30));
            i.pointer_down = true;
            i.pointer_delta = Vec2::new(0.0, 300.0); // down, off the first page
            g.update(&i);
            let mut i = input(t0 + Duration::from_millis(60));
            i.pointer_released = true;
            assert_eq!(
                g.update(&i),
                vec![GestureEvent::Dismiss],
                "pages = {pages:?}"
            );
        }
        // And on the *last* page, dragging up has nowhere to go either.
        let mut g = Gestures::new();
        g.set_pages(Some((2, 3)));
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(30));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, -300.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(60));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![GestureEvent::Dismiss]);
    }

    /// Zoomed in, the page turn is an *edge* handoff: panning within the page
    /// just pans, and only the travel the clamp refuses becomes a page turn —
    /// the vertical twin of M1's pan-x handoff.
    #[test]
    fn a_zoomed_pan_turns_the_page_only_past_the_edge() {
        let mut g = Gestures::new();
        g.set_pages(Some((0, 3)));
        let t0 = Instant::now();
        // Zoom to 3× so there is page to pan through.
        let i = input(t0);
        g.command(Command::ZoomDouble, &i);
        g.update(&input(t0 + Duration::from_millis(300)));
        assert!(g.view().scale > 2.0);

        let mut i = input(t0 + Duration::from_millis(400));
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        // A small drag pans and hands nothing off.
        let mut i = input(t0 + Duration::from_millis(430));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, -40.0);
        g.update(&i);
        assert_eq!(g.phase(), Phase::PinchZoom);
        assert_eq!(g.page_offset(i.now), 0.0, "panning is not a page turn");

        // Now drag far past the bottom of the page.
        let mut i = input(t0 + Duration::from_millis(460));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, -4000.0);
        g.update(&i);
        assert!(g.page_offset(i.now) < 0.0, "the edge should hand off");
        let mut i = input(t0 + Duration::from_millis(500));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![GestureEvent::PageStep(1)]);
    }

    /// A short vertical nudge that is released early springs back instead.
    #[test]
    fn a_small_vertical_drag_springs_back_without_dismissing() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(200));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, 20.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(400));
        i.pointer_released = true;
        let events = g.update(&i);
        assert!(events.is_empty(), "{events:?}");
        // The snap-back is an animation now: full offset at release, gone
        // (within back-out's settling wobble) after its 300 ms.
        let at_release = g.dismiss_offset(t0 + Duration::from_millis(400));
        assert!((at_release - 20.0).abs() < 1e-3, "got {at_release}");
        let settled = g.dismiss_offset(t0 + Duration::from_millis(750));
        assert!(settled.abs() < 1e-3, "got {settled}");
    }

    #[test]
    fn a_long_horizontal_drag_hands_off_to_the_next_file() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        // Past a third of 800 px, dragging left → the next file.
        let mut i = input(t0 + Duration::from_millis(200));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(-400.0, 0.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(400));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![GestureEvent::Navigate(1)]);
    }

    /// …unless navigation is locked, which is what edit mode does. The same
    /// drag, and the same flick, produce nothing at all — and the picture does
    /// not slide under the finger either, so nothing promises a handoff that
    /// is not coming.
    #[test]
    fn a_locked_swipe_navigates_nowhere_and_does_not_slide() {
        for velocity in [0.0f32, -10.0] {
            let mut g = Gestures::new();
            g.set_swipe_navigates(false);
            let t0 = Instant::now();
            let mut i = input(t0);
            i.pointer_pressed = true;
            i.pointer_down = true;
            g.update(&i);
            let mut i = input(t0 + Duration::from_millis(200));
            i.pointer_down = true;
            i.pointer_delta = Vec2::new(-400.0, 0.0);
            g.update(&i);
            assert_eq!(g.handoff_offset(i.now), 0.0, "the picture moved");
            let mut i = input(t0 + Duration::from_millis(400));
            i.pointer_released = true;
            i.velocity = Vec2::new(velocity, 0.0);
            assert!(g.update(&i).is_empty(), "at v={velocity}");
        }
    }

    /// The keys are untouched: `←`/`→` navigate in edit mode, which is what
    /// makes taking the swipe away costless.
    #[test]
    fn a_lock_leaves_the_zoom_and_the_dismiss_alone() {
        let mut g = Gestures::new();
        g.set_swipe_navigates(false);
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        // Straight down at fit is still the quick-look dismiss.
        let mut i = input(t0 + Duration::from_millis(100));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(0.0, 300.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(200));
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![GestureEvent::Dismiss]);
    }

    /// A short drag with a fast flick commits too, even well under a third.
    #[test]
    fn a_flick_commits_the_handoff() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(60));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(40.0, 0.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(200));
        i.pointer_released = true;
        i.velocity = Vec2::new(1.5, 0.0);
        assert_eq!(g.update(&i), vec![GestureEvent::Navigate(-1)]);
    }

    /// A hard mouse flick skips several files: `ceil(v × 0.15)`, the
    /// Carousel's multi-item skip.
    #[test]
    fn a_fast_flick_skips_several_items() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(40));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(-60.0, 0.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(60));
        i.pointer_released = true;
        i.velocity = Vec2::new(-10.0, 0.0); // ceil(10 × 0.15) = 2
        assert_eq!(g.update(&i), vec![GestureEvent::Navigate(2)]);
    }

    /// A committed swipe's slide continues from where the drag let go, not
    /// from a full viewport away.
    #[test]
    fn a_committed_slide_starts_from_the_drag_position() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(100));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(-300.0, 0.0);
        g.update(&i);
        let release_at = t0 + Duration::from_millis(200);
        let mut i = input(release_at);
        i.pointer_released = true;
        assert_eq!(g.update(&i), vec![GestureEvent::Navigate(1)]);
        // The app navigates and resets; the incoming item starts at
        // 800 (one viewport) − 300 (already dragged) = 500.
        g.reset_for_new_item(Some(1), release_at, VIEWPORT.x);
        let start = g.handoff_offset(release_at);
        assert!((start - 500.0).abs() < 1e-3, "got {start}");
    }

    /// …and a slow, short one does not.
    #[test]
    fn a_short_slow_drag_springs_back_without_navigating() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer_pressed = true;
        i.pointer_down = true;
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(300));
        i.pointer_down = true;
        i.pointer_delta = Vec2::new(50.0, 0.0);
        g.update(&i);
        let mut i = input(t0 + Duration::from_millis(600));
        i.pointer_released = true;
        assert!(g.update(&i).is_empty());
        // Snapping back: the offset animates to zero rather than teleporting.
        let at_release = g.handoff_offset(t0 + Duration::from_millis(600));
        assert!((at_release - 50.0).abs() < 1e-3, "got {at_release}");
        let settled = g.handoff_offset(t0 + Duration::from_millis(950));
        assert!(settled.abs() < 1e-3, "got {settled}");
    }

    #[test]
    fn a_double_click_zooms_to_three_times_and_back() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let click = |g: &mut Gestures, at: Instant| {
            let mut i = input(at);
            i.pointer_pressed = true;
            i.pointer_down = true;
            g.update(&i);
            let mut i = input(at + Duration::from_millis(30));
            i.pointer_released = true;
            g.update(&i);
        };
        click(&mut g, t0);
        click(&mut g, t0 + Duration::from_millis(150));
        // Let the 200 ms animation finish.
        let mut i = input(t0 + Duration::from_millis(600));
        g.update(&i);
        i.now = t0 + Duration::from_millis(600);
        assert!(
            (g.view().scale - DOUBLE_CLICK_SCALE).abs() < 0.01,
            "got {}",
            g.view().scale
        );

        // A second double-click goes back to fit.
        click(&mut g, t0 + Duration::from_millis(700));
        click(&mut g, t0 + Duration::from_millis(850));
        let i = input(t0 + Duration::from_millis(1400));
        g.update(&i);
        assert!(
            (g.view().scale - 1.0).abs() < 0.01,
            "got {}",
            g.view().scale
        );
    }

    /// Two clicks a long way apart in time are two clicks, not a double.
    #[test]
    fn slow_clicks_do_not_zoom() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        for offset in [0u64, 900] {
            let at = t0 + Duration::from_millis(offset);
            let mut i = input(at);
            i.pointer_pressed = true;
            i.pointer_down = true;
            g.update(&i);
            let mut i = input(at + Duration::from_millis(30));
            i.pointer_released = true;
            g.update(&i);
        }
        let i = input(t0 + Duration::from_millis(1500));
        g.update(&i);
        assert!((g.view().scale - 1.0).abs() < 1e-4);
    }

    #[test]
    fn the_wheel_zooms_about_the_cursor() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.pointer = Some(Vec2::new(200.0, 0.0));
        i.wheel = vec![(WheelUnit::Point, Vec2::new(0.0, -10.0), false)];
        g.update(&i);
        // The blend is a 300 ms animation; sample past its end.
        let i = input(t0 + Duration::from_millis(400));
        g.update(&i);
        assert!(g.view().scale > 1.0, "got {}", g.view().scale);
        // Zooming about a point right of centre pushes the content left.
        assert!(g.view().pan.x < 0.0, "got {}", g.view().pan.x);
    }

    /// Wheeling *out* from fit rubber-bands — eased, like every wheel step —
    /// and springs back to exactly 1 only after the blend has finished, never
    /// while the wheel is still rolling.
    #[test]
    fn wheeling_out_from_fit_springs_back() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.wheel = vec![(WheelUnit::Point, Vec2::new(0.0, 10.0), false)];
        g.update(&i);
        // Mid-blend: giving way, smoothly.
        g.update(&input(t0 + Duration::from_millis(150)));
        assert!(
            g.view().scale < 1.0,
            "the band must give: {}",
            g.view().scale
        );
        // A second tick keeps pushing the spring out; still under fit well
        // after the first tick's blend would have ended.
        let mut i = input(t0 + Duration::from_millis(200));
        i.wheel = vec![(WheelUnit::Point, Vec2::new(0.0, 10.0), false)];
        g.update(&i);
        g.update(&input(t0 + Duration::from_millis(450)));
        assert!(g.view().scale < 1.0, "still held down: {}", g.view().scale);
        // Quiet: the blend ends at 500 ms, the 400 ms spring follows.
        g.update(&input(t0 + Duration::from_millis(600)));
        g.update(&input(t0 + Duration::from_millis(1100)));
        assert!(
            (g.view().scale - 1.0).abs() < 1e-3,
            "got {}",
            g.view().scale
        );
    }

    /// The dismiss depth: no drop is full size, a full 300 px drop is a third.
    #[test]
    fn the_dismiss_scale_is_the_perspective_push() {
        assert!((dismiss_scale(0.0) - 1.0).abs() < 1e-6);
        assert!((dismiss_scale(300.0) - 1.0 / 3.0).abs() < 1e-4);
        assert!((dismiss_scale(-300.0) - 1.0 / 3.0).abs() < 1e-4);
        // Past the range it saturates rather than vanishing.
        assert!((dismiss_scale(900.0) - 1.0 / 3.0).abs() < 1e-4);
        // Monotonically shrinking on the way down.
        let mut prev = 1.0;
        for i in 0..=30 {
            let k = dismiss_scale(i as f32 * 10.0);
            assert!(k <= prev + 1e-6, "not monotonic at {i}");
            prev = k;
        }
    }

    #[test]
    fn keyboard_zoom_is_anchored_at_the_centre_and_zero_fits() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let i = input(t0);
        assert!(g.command(Command::ZoomIn, &i));
        let i2 = input(t0 + Duration::from_millis(300));
        g.update(&i2);
        assert!((g.view().scale - KEY_ZOOM_STEP).abs() < 0.01);
        assert_eq!(g.view().pan, Vec2::ZERO, "centre zoom must not pan");

        assert!(g.command(Command::ZoomFit, &i2));
        let i3 = input(t0 + Duration::from_millis(700));
        g.update(&i3);
        assert!((g.view().scale - 1.0).abs() < 1e-3);
        assert!(g.view().pan.length() < 0.5);
        // Zoom out never goes below fit from the keyboard.
        assert!(g.command(Command::ZoomOut, &i3));
        let i4 = input(t0 + Duration::from_millis(1100));
        g.update(&i4);
        assert!((g.view().scale - 1.0).abs() < 1e-3);
    }

    /// `1` is 100% of *source* pixels: a 1600-wide image fitted into 800 is at
    /// half size, so 100% is scale 2.
    #[test]
    fn one_and_two_are_source_pixel_zooms() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let i = input(t0);
        g.command(Command::ZoomActual, &i);
        g.update(&input(t0 + Duration::from_millis(300)));
        assert!(
            (g.view().scale - 2.0).abs() < 0.01,
            "got {}",
            g.view().scale
        );

        g.command(Command::ZoomDouble, &input(t0 + Duration::from_millis(300)));
        g.update(&input(t0 + Duration::from_millis(700)));
        assert!(
            (g.view().scale - 4.0).abs() < 0.01,
            "got {}",
            g.view().scale
        );
    }

    /// An image already smaller than the window is at 100% when fitted, so `1`
    /// must not zoom *out* below fit.
    #[test]
    fn one_never_shrinks_a_small_image_below_fit() {
        let mut g = Gestures::new();
        let t0 = Instant::now();
        let mut i = input(t0);
        i.content = Vec2::new(100.0, 100.0);
        g.command(Command::ZoomActual, &i);
        let mut i2 = input(t0 + Duration::from_millis(300));
        i2.content = Vec2::new(100.0, 100.0);
        g.update(&i2);
        assert!(
            (g.view().scale - 1.0).abs() < 1e-3,
            "got {}",
            g.view().scale
        );
    }
}
