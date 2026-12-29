//! The loupe: a magnifier that follows the mouse over the picture while the
//! grade panel is open, and the drag that zooms to a region in the same state.
//!
//! **What it shows** is what the picture shows — the graded preview when
//! there is one, turned, straightened and cropped exactly as the picture on
//! screen is — at twice the scale on screen or at one source pixel to the
//! point, whichever is the closer look. It is a circle of the texture itself:
//! a fan of triangles whose corners carry their own UVs through the same map
//! the pipette reads the picture through (`app.rs::pick_white_at`), so the
//! loupe and the pipette can never disagree about which pixel is under the
//! hand. Every map involved is affine, so a fan is exact; past the picture's
//! edge the fan is clipped away rather than sampling the edge's smear. A
//! keystone is not affine, and a keystoned picture's fan is cut into rings
//! ([`KEYSTONE_RINGS`]) so every vertex still carries its own exact UV.
//!
//! **Where it goes.** Up and to the left of the pointer, clear of it, so the
//! hand never covers what it is looking at — and over to the other side of
//! the pointer, on either axis, when that would leave the stage.
//!
//! **When.** Only for a mouse: a finger is where the loupe would be, and a
//! touch has no hover to follow. It fades in over 120 ms when the mouse
//! moves, and out over 200 ms once the mouse has been still for 1.2 s; it is
//! gone at once off the picture, over the panel, while a slider is held,
//! while a compare with the original is held (a latched one keeps it, so
//! the before can be looked into) and while a region is being dragged out.
//!
//! **The drag.** In this state a mouse drag on the picture draws a rectangle
//! — the accent's stroke, everything outside it dimmed — and letting go
//! zooms the view so that region fills the stage, aspect kept, inside the
//! app's zoom range. Under 8 pt it is a click; a double-click goes to one
//! source pixel to the point and back to the fit. The wheel and the pinch are
//! the gesture machine's as everywhere else; zoomed in, the middle button
//! pans (`App::loupe_pointer`).
//!
//! Only arithmetic and painting live here; `app.rs` decides when.

use egui::{Color32, Mesh, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, TextureId, Vec2};

use dlv_doc::edit::{Point, Straighten};
use dlv_doc::Orientation;

use crate::gesture::{self, View};
use crate::ui::ACCENT;

/// Across, in points.
pub const DIAMETER: f32 = 168.0;
const RADIUS: f32 = DIAMETER / 2.0;
/// From the pointer to the loupe's edge, along the diagonal it sits on.
const GAP: f32 = 14.0;
/// The fade in on a move, the stillness that starts the fade out, and the
/// fade out — seconds of egui's clock.
pub const FADE_IN: f64 = 0.12;
pub const IDLE: f64 = 1.2;
pub const FADE_OUT: f64 = 0.2;
/// A drag shorter than this, in points, is a click.
pub const CLICK_SLOP: f32 = 8.0;
/// Two clicks this close in time are a double — egui's own window.
const DOUBLE_CLICK: f64 = 0.3;
/// The circle's sides. 96 is past where a 168 pt circle reads as polygonal.
const SEGMENTS: usize = 96;
/// The rings a keystoned loupe's fan is cut into, from its middle out.
const KEYSTONE_RINGS: usize = 12;
/// The shadow round the ring: how far it reaches, how dark it starts, and
/// how many rings its eased falloff is sampled at.
const SHADOW_REACH: f32 = 14.0;
const SHADOW_ALPHA: f32 = 0.42;
const SHADOW_STOPS: usize = 14;
/// How much the dimming outside the drag's rectangle takes off.
const SELECT_SCRIM: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 120);

// ── State ──────────────────────────────────────────────────────────────────

/// A drag on the picture, from its press.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Select {
    pub from: Pos2,
    pub to: Pos2,
}

impl Select {
    /// Has it traveled far enough to be a drag?
    pub fn is_drag(&self) -> bool {
        (self.to - self.from).length() >= CLICK_SLOP
    }

    pub fn rect(&self) -> Rect {
        Rect::from_two_pos(self.from, self.to)
    }
}

/// The loupe from one frame to the next.
#[derive(Debug, Clone, Default)]
pub struct Loupe {
    /// Where the mouse is over the picture this frame, when the loupe may be
    /// shown there at all. Cleared at the top of every frame, so a frame that
    /// does not say so — over the panel, a slider held — shows none.
    pub hover: Option<Pos2>,
    /// When the mouse last moved, and when the fade in that is showing now
    /// began (egui's clock).
    moved_at: Option<f64>,
    shown_at: f64,
    last: Option<Pos2>,
    /// Was the last pointer to speak a finger? Then nothing shows until a
    /// mouse moves.
    touched: bool,
    /// The drag being drawn on the picture.
    pub select: Option<Select>,
    /// The last click that was not the second of a pair: when, and where.
    last_click: Option<(f64, Pos2)>,
}

impl Loupe {
    /// The pointer this frame: `pos` over the picture, `touch` true while a
    /// finger is down. Returns whether the pointer is a mouse.
    pub fn track(&mut self, pos: Pos2, touch: bool, now: f64) -> bool {
        if touch {
            self.touched = true;
            self.last = Some(pos);
            self.moved_at = None;
            return false;
        }
        let moved = self.last.is_none_or(|p| (p - pos).length() > 0.0);
        self.last = Some(pos);
        if !moved {
            return !self.touched;
        }
        // A move with no finger down is a mouse's.
        self.touched = false;
        let shown = self.opacity(now);
        // A move during the fade out turns it back round from where it had
        // got to rather than starting the fade in from nothing.
        self.shown_at = now - shown as f64 * FADE_IN;
        self.moved_at = Some(now);
        true
    }

    /// A click at `pos`: true when it is the second of a double. Counted
    /// here rather than read off egui, whose count runs on to a triple — and
    /// a double-click in, a breath, and a double-click back out is two
    /// doubles, never a double and a triple.
    pub fn click(&mut self, pos: Pos2, now: f64) -> bool {
        let double = self
            .last_click
            .is_some_and(|(at, p)| now - at < DOUBLE_CLICK && (p - pos).length() < CLICK_SLOP);
        self.last_click = match double {
            true => None,
            false => Some((now, pos)),
        };
        double
    }

    /// The loupe could not be shown this frame: the next showing fades in
    /// from nothing.
    pub fn hide(&mut self) {
        self.hover = None;
        self.moved_at = None;
    }

    /// How much of the loupe shows at `now`.
    pub fn opacity(&self, now: f64) -> f32 {
        match self.moved_at {
            Some(moved) => opacity(now, self.shown_at, moved),
            None => 0.0,
        }
    }

    /// When the loupe next changes on its own, in seconds from `now`: at
    /// once while a fade runs, when the stillness runs out while it is
    /// waiting for that, and never once it has faded or is not up.
    pub fn next_change(&self, now: f64) -> Option<f64> {
        self.hover?;
        let moved = self.moved_at?;
        let still = now - moved;
        if now - self.shown_at < FADE_IN || (IDLE..IDLE + FADE_OUT).contains(&still) {
            return Some(0.0);
        }
        (still < IDLE).then_some(IDLE - still)
    }
}

/// The fade: in over [`FADE_IN`] from `shown_at`, out over [`FADE_OUT`] once
/// [`IDLE`] has passed since `moved_at` — eased both ways, so neither end
/// arrives with a corner.
pub fn opacity(now: f64, shown_at: f64, moved_at: f64) -> f32 {
    let fade_in = ((now - shown_at) / FADE_IN).clamp(0.0, 1.0);
    let fade_out = 1.0 - ((now - moved_at - IDLE) / FADE_OUT).clamp(0.0, 1.0);
    let t = fade_in.min(fade_out) as f32;
    t * t * (3.0 - 2.0 * t)
}

// ── Placement ──────────────────────────────────────────────────────────────

/// The loupe's center for a pointer at `pointer`: up and to the left of it,
/// its edge [`GAP`] clear along the diagonal, and over to the pointer's other
/// side on whichever axis that would take it out of `area` — then held
/// inside, for a stage too small to flip into.
pub fn place(pointer: Pos2, area: Rect) -> Pos2 {
    let reach = (RADIUS + GAP) / std::f32::consts::SQRT_2;
    let mut x = pointer.x - reach;
    if x - RADIUS < area.min.x {
        x = pointer.x + reach;
    }
    let mut y = pointer.y - reach;
    if y - RADIUS < area.min.y {
        y = pointer.y + reach;
    }
    let hold = |v: f32, lo: f32, hi: f32| match lo <= hi {
        true => v.clamp(lo, hi),
        false => (lo + hi) / 2.0,
    };
    Pos2::new(
        hold(x, area.min.x + RADIUS, area.max.x - RADIUS),
        hold(y, area.min.y + RADIUS, area.max.y - RADIUS),
    )
}

/// The loupe's scale, in points per source pixel, for a picture shown at
/// `screen` points per source pixel: twice that, or one to one, whichever
/// is the closer look.
pub fn magnification(screen: f32) -> f32 {
    (2.0 * screen).max(1.0)
}

// ── Sampling ───────────────────────────────────────────────────────────────

/// How a point of the loupe finds its pixel: a point `offset` from the
/// loupe's center is the straightened-grid point `offset / zoom` from the
/// one under the pointer, which the turn takes into the display grid and
/// the orientation into the texture.
#[derive(Debug, Clone, Copy)]
pub struct Sampler {
    /// The point under the pointer, in the straightened grid (the space
    /// `edit::Mapping::to_image` answers in).
    pub at: Point,
    /// Loupe points per grid pixel.
    pub zoom: f32,
    /// The straighten the picture is shown at, over a display grid of
    /// `full` pixels.
    pub turn: Straighten,
    pub full: (f32, f32),
    /// The file's tag and the edit's rotation together (`Texture::effective`).
    pub orientation: Orientation,
}

impl Sampler {
    /// The grid point a loupe point `offset` from the center shows.
    pub fn grid(&self, offset: Vec2) -> Point {
        let k = self.zoom.max(1e-6);
        Point::new(self.at.x + offset.x / k, self.at.y + offset.y / k)
    }

    /// The texture UV it samples.
    pub fn uv(&self, offset: Vec2) -> Pos2 {
        let g = self.grid(offset);
        let p = match self.turn.is_identity() {
            true => g,
            false => self.turn.to_display(g),
        };
        let (u, v) = (p.x / self.full.0.max(1.0), p.y / self.full.1.max(1.0));
        let (su, sv) = crate::edit::display_uv_to_source(u, v, self.orientation);
        Pos2::new(su, sv)
    }

    /// The grid rectangle `window` (what the picture on screen shows) where
    /// it lands in a loupe centered at `center`.
    pub fn window_on_screen(&self, window: dlv_doc::edit::Rect, center: Pos2) -> Rect {
        let k = self.zoom;
        Rect::from_min_max(
            Pos2::new(
                center.x + (window.x0 - self.at.x) * k,
                center.y + (window.y0 - self.at.y) * k,
            ),
            Pos2::new(
                center.x + (window.x1 - self.at.x) * k,
                center.y + (window.y1 - self.at.y) * k,
            ),
        )
    }
}

/// A convex polygon clipped to `r` (Sutherland–Hodgman, one side at a time).
/// Empty when they do not meet.
pub fn clip(points: &[Pos2], r: Rect) -> Vec<Pos2> {
    type Inside = fn(Pos2, Rect) -> bool;
    type Cross = fn(Pos2, Pos2, Rect) -> Pos2;
    let sides: [(Inside, Cross); 4] = [
        (|p, r| p.x >= r.min.x, |a, b, r| at_x(a, b, r.min.x)),
        (|p, r| p.x <= r.max.x, |a, b, r| at_x(a, b, r.max.x)),
        (|p, r| p.y >= r.min.y, |a, b, r| at_y(a, b, r.min.y)),
        (|p, r| p.y <= r.max.y, |a, b, r| at_y(a, b, r.max.y)),
    ];
    fn at_x(a: Pos2, b: Pos2, x: f32) -> Pos2 {
        let t = (x - a.x) / (b.x - a.x);
        Pos2::new(x, a.y + (b.y - a.y) * t)
    }
    fn at_y(a: Pos2, b: Pos2, y: f32) -> Pos2 {
        let t = (y - a.y) / (b.y - a.y);
        Pos2::new(a.x + (b.x - a.x) * t, y)
    }
    let mut out: Vec<Pos2> = points.to_vec();
    for (inside, cross) in sides {
        if out.is_empty() {
            break;
        }
        let input = std::mem::take(&mut out);
        for (i, &p) in input.iter().enumerate() {
            let prev = input[(i + input.len() - 1) % input.len()];
            match (inside(p, r), inside(prev, r)) {
                (true, true) => out.push(p),
                (true, false) => {
                    out.push(cross(prev, p, r));
                    out.push(p);
                }
                (false, true) => out.push(cross(prev, p, r)),
                (false, false) => {}
            }
        }
    }
    out
}

/// The circle's outline, `SEGMENTS` points round `center`.
fn ring(center: Pos2, radius: f32) -> Vec<Pos2> {
    (0..SEGMENTS)
        .map(|i| {
            let a = i as f32 / SEGMENTS as f32 * std::f32::consts::TAU;
            center + Vec2::new(a.cos(), a.sin()) * radius
        })
        .collect()
}

// ── Drawing ────────────────────────────────────────────────────────────────

/// The loupe at `center`, showing texture `texture` through `sampler`, at
/// `alpha`. `window` is the grid rectangle the picture on screen shows —
/// the crop, or the frame — which is all the loupe may show too; `ground`
/// is what is behind the picture on the stage.
pub fn draw(
    painter: &Painter,
    center: Pos2,
    alpha: f32,
    texture: TextureId,
    sampler: &Sampler,
    window: dlv_doc::edit::Rect,
    ground: Color32,
) {
    if alpha <= 0.0 {
        return;
    }
    let fade = |c: Color32| c.gamma_multiply(alpha);

    // The shadow: rings outward from the edge, their alpha sampled along an
    // ease so it thins into the picture with no line where it stops, and
    // dropped a point so it reads as under the glass rather than round it.
    let drop = Vec2::new(0.0, 1.5);
    let mut shadow = Mesh::default();
    let rings: Vec<(f32, Color32)> = (0..=SHADOW_STOPS)
        .map(|i| {
            let t = i as f32 / SHADOW_STOPS as f32;
            let eased = (1.0 - t).powi(3);
            let a = (SHADOW_ALPHA * eased * alpha * 255.0).round() as u8;
            (
                RADIUS - 1.0 + SHADOW_REACH * t,
                Color32::from_black_alpha(a),
            )
        })
        .collect();
    for pair in rings.windows(2) {
        let (r0, c0) = pair[0];
        let (r1, c1) = pair[1];
        let base = shadow.vertices.len() as u32;
        for i in 0..SEGMENTS {
            let a = i as f32 / SEGMENTS as f32 * std::f32::consts::TAU;
            let d = Vec2::new(a.cos(), a.sin());
            shadow.colored_vertex(center + drop + d * r0, c0);
            shadow.colored_vertex(center + drop + d * r1, c1);
        }
        for i in 0..SEGMENTS as u32 {
            let j = (i + 1) % SEGMENTS as u32;
            let (a0, a1, b0, b1) = (
                base + 2 * i,
                base + 2 * i + 1,
                base + 2 * j,
                base + 2 * j + 1,
            );
            shadow.add_triangle(a0, a1, b1);
            shadow.add_triangle(a0, b1, b0);
        }
    }
    painter.add(Shape::mesh(shadow));

    // The ground, for whatever part of the loupe is past the picture's edge.
    painter.circle_filled(center, RADIUS, fade(ground));

    // The picture: the circle clipped to the window, fanned from its first
    // corner — a convex polygon is a fan from any of its corners.
    let shown = clip(
        &ring(center, RADIUS),
        sampler.window_on_screen(window, center),
    );
    if shown.len() >= 3 {
        let tint = Color32::from_white_alpha((alpha * 255.0).round() as u8);
        let mut mesh = Mesh::with_texture(texture);
        let vertex = |p: Pos2| egui::epaint::Vertex {
            pos: p,
            uv: sampler.uv(p - center),
            color: tint,
        };
        if sampler.turn.is_projective() {
            // Rings about the polygon's centroid: a convex polygon is a fan
            // from any point inside it, and each spoke cut in steps keeps the
            // cells small enough for straight lines between exact corners.
            let n = shown.len();
            let mid = shown.iter().fold(Vec2::ZERO, |a, p| a + p.to_vec2()) / n as f32;
            let mid = mid.to_pos2();
            mesh.vertices.push(vertex(mid));
            for k in 1..=KEYSTONE_RINGS {
                let t = k as f32 / KEYSTONE_RINGS as f32;
                for &p in &shown {
                    mesh.vertices.push(vertex(mid + (p - mid) * t));
                }
            }
            let ring = |k: usize, i: usize| (1 + (k - 1) * n + i % n) as u32;
            for i in 0..n {
                mesh.add_triangle(0, ring(1, i), ring(1, i + 1));
                for k in 1..KEYSTONE_RINGS {
                    let (a, b) = (ring(k, i), ring(k, i + 1));
                    let (c, d) = (ring(k + 1, i), ring(k + 1, i + 1));
                    mesh.add_triangle(a, c, d);
                    mesh.add_triangle(a, d, b);
                }
            }
        } else {
            for &p in &shown {
                mesh.vertices.push(vertex(p));
            }
            for i in 1..shown.len() as u32 - 1 {
                mesh.add_triangle(0, i, i + 1);
            }
        }
        painter.add(Shape::mesh(mesh));
    }

    // The rim, a point inside the edge, and the mark at the middle: a short
    // cross with a gap at its heart so the pixel under the pointer stays
    // visible, white on a dark casing so it reads on any picture.
    painter.circle_stroke(
        center,
        RADIUS - 0.5,
        Stroke::new(1.0, fade(Color32::from_white_alpha(150))),
    );
    let c = Pos2::new(
        painter.round_to_pixel_center(center.x),
        painter.round_to_pixel_center(center.y),
    );
    for (width, ink) in [
        (3.0, Color32::from_black_alpha(130)),
        (1.0, Color32::from_white_alpha(230)),
    ] {
        let stroke = Stroke::new(width, fade(ink));
        for (d, n) in [
            (Vec2::X, 1.0),
            (Vec2::X, -1.0),
            (Vec2::Y, 1.0),
            (Vec2::Y, -1.0),
        ] {
            painter.line_segment([c + d * n * 3.0, c + d * n * 8.0], stroke);
        }
    }
}

/// The drag's rectangle: the rest of `area` dimmed, the rectangle stroked in
/// the accent.
pub fn draw_select(painter: &Painter, area: Rect, select: &Select) {
    if !select.is_drag() {
        return;
    }
    let r = select.rect().intersect(area);
    let painter = painter.with_clip_rect(area);
    for band in [
        Rect::from_min_max(area.left_top(), Pos2::new(area.right(), r.top())),
        Rect::from_min_max(Pos2::new(area.left(), r.bottom()), area.right_bottom()),
        Rect::from_min_max(
            Pos2::new(area.left(), r.top()),
            Pos2::new(r.left(), r.bottom()),
        ),
        Rect::from_min_max(
            Pos2::new(r.right(), r.top()),
            Pos2::new(area.right(), r.bottom()),
        ),
    ] {
        if band.is_positive() {
            painter.rect_filled(band, 0, SELECT_SCRIM);
        }
    }
    painter.rect_stroke(r, 0, Stroke::new(1.5, ACCENT), StrokeKind::Middle);
}

// ── Zoom ───────────────────────────────────────────────────────────────────

/// The view that makes `sel` (screen points) fill `area`: the scale that fits
/// its longer side, aspect kept, held to the app's range — the fit to
/// [`gesture::MAX_SCALE`] — and the pan that puts its middle at the stage's,
/// clamped the way every pan is. `fitted` is the picture's size at the fit.
pub fn zoom_to_rect(view: View, sel: Rect, area: Rect, fitted: gesture::Vec2) -> View {
    let viewport = gesture::Vec2::new(area.width(), area.height());
    let k = (area.width() / sel.width().max(1.0)).min(area.height() / sel.height().max(1.0));
    let scale = (view.scale * k).clamp(1.0, gesture::MAX_SCALE);
    let middle = sel.center() - area.center();
    let middle = gesture::Vec2::new(middle.x, middle.y);
    // The picture point under the rectangle's middle, as a fraction of the
    // picture's size on screen: it has to land at the stage's middle.
    let under = (middle - view.pan) * (1.0 / view.scale.max(1e-6));
    let pan = under * -scale;
    View {
        scale,
        pan: gesture::clamp_pan(pan, fitted, viewport, scale),
    }
}

/// The view a double-click at `anchor` (center-relative screen points) asks
/// for, on a picture shown at `screen` points per source pixel: one to one
/// from the fit or from anything closer to the fit than that, and the fit
/// from anywhere else. A picture already past one to one at the fit goes to
/// [`gesture::DOUBLE_CLICK_SCALE`] instead, and a zoom the range stops short
/// of is the fit — so a second double-click always comes back out.
pub fn double_click_view(
    view: View,
    screen: f32,
    anchor: gesture::Vec2,
    area: Rect,
    fitted: gesture::Vec2,
) -> View {
    let viewport = gesture::Vec2::new(area.width(), area.height());
    let zoomed = view.scale > 1.0 + gesture::FIT_EPSILON;
    let below_actual = screen < 1.0 - 1e-3;
    if zoomed && !below_actual {
        return View::FIT;
    }
    // The scale, relative to the fit, at which one source pixel is a point.
    let actual = view.scale / screen.max(1e-6);
    let mut target = actual;
    if target <= 1.0 + gesture::FIT_EPSILON {
        target = gesture::DOUBLE_CLICK_SCALE;
    }
    let target = target.clamp(1.0, gesture::MAX_SCALE);
    if zoomed && (target - view.scale).abs() <= gesture::FIT_EPSILON {
        return View::FIT;
    }
    let mut to = gesture::zoom_about(view, target, anchor);
    to.pan = gesture::clamp_pan(to.pan, fitted, viewport, to.scale);
    to
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlv_doc::edit::Rect as DocRect;

    fn area() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))
    }

    /// Up and to the left by default, clear of the pointer; over to the other
    /// side near the top or the left; and inside the stage whatever happens.
    #[test]
    fn the_loupe_sits_up_left_and_flips_to_stay_on_the_stage() {
        let a = area();
        let p = Pos2::new(450.0, 300.0);
        let c = place(p, a);
        assert!(c.x < p.x && c.y < p.y, "{c:?}");
        let clear = (c - p).length() - RADIUS;
        assert!((clear - GAP).abs() < 0.01, "{clear}");
        // Near the left edge it goes right; near the top, down.
        let c = place(Pos2::new(60.0, 300.0), a);
        assert!(c.x > 60.0 && c.y < 300.0, "{c:?}");
        let c = place(Pos2::new(450.0, 40.0), a);
        assert!(c.x < 450.0 && c.y > 40.0, "{c:?}");
        let c = place(Pos2::new(20.0, 20.0), a);
        assert!(c.x > 20.0 && c.y > 20.0, "{c:?}");
        // Always inside, corners included.
        for p in [
            Pos2::new(899.0, 599.0),
            Pos2::new(0.0, 599.0),
            Pos2::new(899.0, 0.0),
        ] {
            let c = place(p, a);
            assert!(a.shrink(RADIUS - 0.01).contains(c), "{p:?} → {c:?}");
        }
        // A stage too small for it: centered, not thrown off it.
        let tiny = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 600.0));
        assert_eq!(place(Pos2::new(50.0, 300.0), tiny).x, 50.0);
    }

    #[test]
    fn the_loupe_is_twice_the_screen_or_one_to_one() {
        assert_eq!(magnification(0.2), 1.0);
        assert_eq!(magnification(0.5), 1.0);
        assert_eq!(magnification(0.8), 1.6);
        assert_eq!(magnification(3.0), 6.0);
    }

    fn sampler(
        at: Point,
        zoom: f32,
        degrees: f64,
        orientation: Orientation,
        full: (f32, f32),
    ) -> Sampler {
        Sampler {
            at,
            zoom,
            turn: Straighten::new(degrees, full.0, full.1),
            full,
            orientation,
        }
    }

    fn near(a: Pos2, b: Pos2) -> bool {
        (a - b).length() < 1e-4
    }

    /// The middle of the loupe samples the pixel under the pointer, and its
    /// edge the pixels a radius away at the loupe's zoom — upright, turned a
    /// quarter, flipped, and straightened, the same UVs the picture's own
    /// quad samples (`edit::display_uv_to_source`).
    #[test]
    fn the_loupe_samples_what_is_under_the_pointer() {
        let full = (400.0, 200.0);
        let at = Point::new(100.0, 50.0);
        // Upright, at 2 pt a pixel: the edge is 42 px away.
        let s = sampler(at, 2.0, 0.0, Orientation::Normal, full);
        assert!(near(s.uv(Vec2::ZERO), Pos2::new(0.25, 0.25)));
        assert!(near(
            s.uv(Vec2::new(RADIUS, 0.0)),
            Pos2::new(142.0 / 400.0, 0.25)
        ));
        assert_eq!(s.grid(Vec2::new(0.0, -RADIUS)), Point::new(100.0, 8.0));
        // At 1:1 the radius is 84 px.
        let s = sampler(at, 1.0, 0.0, Orientation::Normal, full);
        assert_eq!(s.grid(Vec2::new(RADIUS, 0.0)), Point::new(184.0, 50.0));
        // Turned: every corner is the orientation's own map of the display UV.
        for o in [
            Orientation::Rotate90,
            Orientation::Rotate270,
            Orientation::FlipH,
            Orientation::Rotate180,
        ] {
            let s = sampler(at, 3.0, 0.0, o, full);
            for off in [Vec2::ZERO, Vec2::new(30.0, -12.0)] {
                let g = s.grid(off);
                let (u, v) = crate::edit::display_uv_to_source(g.x / full.0, g.y / full.1, o);
                assert!(near(s.uv(off), Pos2::new(u, v)), "{o:?} {off:?}");
            }
        }
        // Straightened: the point goes back through the turn first, exactly
        // as the pipette's click does.
        for degrees in [3.5, -12.0, 45.0] {
            let s = sampler(at, 2.0, degrees, Orientation::Normal, full);
            let d = Straighten::new(degrees, full.0, full.1).to_display(at);
            assert!(
                near(s.uv(Vec2::ZERO), Pos2::new(d.x / full.0, d.y / full.1)),
                "{degrees}"
            );
            // …and its scale is the grid's, the turn being a rotation.
            let a =
                Straighten::new(degrees, full.0, full.1).to_display(s.grid(Vec2::new(RADIUS, 0.0)));
            assert!(((a.x - d.x).hypot(a.y - d.y) - 42.0).abs() < 1e-3);
        }
    }

    /// Past the window's edge the loupe is clipped, so it never samples the
    /// smear at the texture's border.
    #[test]
    fn the_loupe_is_clipped_to_what_the_picture_shows() {
        let full = (400.0, 200.0);
        // The pointer on the window's left edge: half the loupe is past it.
        let s = sampler(Point::new(0.0, 100.0), 2.0, 0.0, Orientation::Normal, full);
        let center = Pos2::new(300.0, 300.0);
        let window = s.window_on_screen(DocRect::from_size(400.0, 200.0), center);
        assert_eq!(window.min.x, center.x);
        let shown = clip(&ring(center, RADIUS), window);
        assert!(shown.iter().all(|p| p.x >= center.x - 1e-3), "{shown:?}");
        assert!(shown.iter().all(|p| s.uv(*p - center).x >= -1e-6));
        // Nowhere near: nothing.
        let off = Rect::from_min_size(Pos2::new(1000.0, 1000.0), Vec2::splat(10.0));
        assert!(clip(&ring(center, RADIUS), off).is_empty());
        // Wholly inside: the circle as it was.
        let big = Rect::from_center_size(center, Vec2::splat(1000.0));
        assert_eq!(clip(&ring(center, RADIUS), big).len(), SEGMENTS);
    }

    /// The region fills the stage — its longer side to the stage's — on the
    /// stage's middle, within the app's zoom range.
    #[test]
    fn a_dragged_region_fills_the_stage() {
        let a = area();
        let fitted = gesture::fit_size(
            gesture::Vec2::new(3000.0, 2000.0),
            gesture::Vec2::new(900.0, 600.0),
        );
        // A region a third of the stage's width around its middle: 3×.
        let sel = Rect::from_center_size(a.center(), Vec2::new(300.0, 100.0));
        let v = zoom_to_rect(View::FIT, sel, a, fitted);
        assert!((v.scale - 3.0).abs() < 1e-5, "{v:?}");
        assert_eq!(v.pan, gesture::Vec2::ZERO);
        // Off to the right: the pan brings its middle to the stage's middle.
        let sel = Rect::from_center_size(Pos2::new(600.0, 300.0), Vec2::new(300.0, 200.0));
        let v = zoom_to_rect(View::FIT, sel, a, fitted);
        assert!((v.scale - 3.0).abs() < 1e-5);
        assert!((v.pan.x + 450.0).abs() < 1e-3, "{v:?}");
        // From a view already zoomed and panned, the same arithmetic.
        let from = View {
            scale: 2.0,
            pan: gesture::Vec2::new(-100.0, 0.0),
        };
        let sel = Rect::from_center_size(Pos2::new(550.0, 300.0), Vec2::new(450.0, 300.0));
        let v = zoom_to_rect(from, sel, a, fitted);
        assert!((v.scale - 4.0).abs() < 1e-5);
        // The point under the region's middle was 200 pt right of the
        // picture's middle at 2×; at 4× it is 400, and the pan undoes it.
        assert!((v.pan.x + 400.0).abs() < 1e-3, "{v:?}");
        // A tiny region stops at the range's top; a huge one at the fit.
        let tiny = Rect::from_center_size(a.center(), Vec2::splat(9.0));
        assert_eq!(
            zoom_to_rect(View::FIT, tiny, a, fitted).scale,
            gesture::MAX_SCALE
        );
        let huge = Rect::from_center_size(a.center(), Vec2::new(2000.0, 2000.0));
        assert_eq!(zoom_to_rect(View::FIT, huge, a, fitted).scale, 1.0);
        // A region at the picture's corner pans no further than the clamp.
        let corner = Rect::from_center_size(Pos2::new(890.0, 590.0), Vec2::splat(30.0));
        let v = zoom_to_rect(View::FIT, corner, a, fitted);
        assert_eq!(
            v.pan,
            gesture::clamp_pan(v.pan, fitted, gesture::Vec2::new(900.0, 600.0), v.scale)
        );
    }

    /// From the fit a double-click is one to one at the point; from one to
    /// one or past it, the fit; below one to one but zoomed, one to one.
    #[test]
    fn a_double_click_goes_to_one_to_one_and_back() {
        let a = area();
        let fitted = gesture::fit_size(
            gesture::Vec2::new(3000.0, 2000.0),
            gesture::Vec2::new(900.0, 600.0),
        );
        // At the fit the picture is 0.3 pt a pixel, so one to one is 3.33×.
        let v = double_click_view(View::FIT, 0.3, gesture::Vec2::ZERO, a, fitted);
        assert!((v.scale - 1.0 / 0.3).abs() < 1e-4, "{v:?}");
        // At one to one: the fit.
        assert_eq!(
            double_click_view(v, 1.0, gesture::Vec2::ZERO, a, fitted),
            View::FIT
        );
        // Zoomed, but not to one to one yet: one to one.
        let half = View {
            scale: 1.5,
            pan: gesture::Vec2::ZERO,
        };
        let v = double_click_view(half, 0.45, gesture::Vec2::ZERO, a, fitted);
        assert!((v.scale - 1.0 / 0.3).abs() < 1e-3);
        // The anchor stays under the pointer.
        let anchor = gesture::Vec2::new(150.0, 60.0);
        let v = double_click_view(View::FIT, 0.3, anchor, a, fitted);
        assert_eq!(v, {
            let mut to = gesture::zoom_about(View::FIT, 1.0 / 0.3, anchor);
            to.pan = gesture::clamp_pan(to.pan, fitted, gesture::Vec2::new(900.0, 600.0), to.scale);
            to
        });
        // A picture past one to one at the fit goes to the double-click zoom.
        let v = double_click_view(View::FIT, 2.0, gesture::Vec2::ZERO, a, fitted);
        assert_eq!(v.scale, gesture::DOUBLE_CLICK_SCALE);
        // One to one beyond the range: clamped there, and the next one out.
        let v = double_click_view(View::FIT, 0.05, gesture::Vec2::ZERO, a, fitted);
        assert_eq!(v.scale, gesture::MAX_SCALE);
        assert_eq!(
            double_click_view(v, 0.3, gesture::Vec2::ZERO, a, fitted),
            View::FIT
        );
    }

    /// Two clicks close in time and place are a double; a third straight
    /// after is the first of the next pair, not a triple.
    #[test]
    fn clicks_pair_up_into_doubles() {
        let mut l = Loupe::default();
        let p = Pos2::new(100.0, 100.0);
        assert!(!l.click(p, 0.0));
        assert!(l.click(p, 0.2));
        assert!(!l.click(p, 0.4), "a third click starts a new pair");
        assert!(l.click(p, 0.5));
        // Too slow, or too far apart: two singles.
        assert!(!l.click(p, 2.0));
        assert!(!l.click(p, 2.5));
        assert!(!l.click(Pos2::new(140.0, 100.0), 2.6));
    }

    /// In over 120 ms from a move, out over 200 ms after 1.2 s of stillness,
    /// and a move during the fade out turns it round from where it was.
    #[test]
    fn the_loupe_fades_in_on_a_move_and_out_when_still() {
        assert_eq!(opacity(0.0, 0.0, 0.0), 0.0);
        assert!((opacity(FADE_IN, 0.0, 0.0) - 1.0).abs() < 1e-6);
        let half = opacity(FADE_IN / 2.0, 0.0, 0.0);
        assert!(half > 0.3 && half < 0.7, "{half}");
        // Still: full until the idle is up, gone a fade later.
        assert_eq!(opacity(IDLE, 0.0, 0.0), 1.0);
        let going = opacity(IDLE + FADE_OUT / 2.0, 0.0, 0.0);
        assert!(going > 0.3 && going < 0.7, "{going}");
        assert!(opacity(IDLE + FADE_OUT, 0.0, 0.0) < 1e-6);

        let mut l = Loupe::default();
        let p = Pos2::new(10.0, 10.0);
        assert!(l.track(p, false, 0.0));
        assert_eq!(l.opacity(0.0), 0.0);
        assert_eq!(l.opacity(0.2), 1.0);
        // Not moving: the clock runs out.
        assert!(l.track(p, false, 0.5));
        assert!(l.opacity(IDLE + FADE_OUT) < 1e-6);
        // A move halfway through the fade out comes back from there.
        let mid = IDLE + FADE_OUT / 2.0;
        let was = l.opacity(mid);
        l.track(Pos2::new(11.0, 10.0), false, mid);
        assert!(
            (l.opacity(mid) - was).abs() < 0.02,
            "{was} {}",
            l.opacity(mid)
        );
        assert_eq!(l.opacity(mid + FADE_IN), 1.0);
        // A finger: nothing, and nothing until a mouse moves again.
        assert!(!l.track(p, true, 5.0));
        assert_eq!(l.opacity(5.0), 0.0);
        assert!(
            !l.track(p, false, 5.1),
            "the finger lifted, no mouse has moved"
        );
        assert!(l.track(Pos2::new(12.0, 10.0), false, 5.2));
        // The frames it asks for: every one while it fades in, one when the
        // stillness runs out, every one while it fades out, none after.
        l.hover = Some(Pos2::new(12.0, 10.0));
        assert_eq!(l.next_change(5.25), Some(0.0));
        let wait = l.next_change(5.5).unwrap_or_default();
        assert!((wait - (5.2 + IDLE - 5.5)).abs() < 1e-9, "{wait}");
        assert_eq!(l.next_change(5.2 + IDLE + 0.1), Some(0.0));
        assert_eq!(l.next_change(5.2 + IDLE + FADE_OUT + 0.01), None);
        // Hidden: the next showing fades in from nothing.
        l.hide();
        assert_eq!(l.opacity(5.3), 0.0);
        assert_eq!(l.next_change(5.3), None);
    }
}
