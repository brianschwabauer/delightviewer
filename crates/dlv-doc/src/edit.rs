//! The edit document (§4.5): what an edit *is*, independent of how it is drawn.
//!
//! `dlv-app` draws these interactively with an egui `Painter` in view space
//! (crisp at any zoom); `save.rs` rasterizes the same ops with tiny-skia at
//! source resolution. Both read this module, so the preview and the saved file
//! are two renderers of one description rather than two descriptions.
//!
//! **Coordinates.** §4.5 says "source-pixel coordinates"; concretely that is
//! the **display-oriented** source pixel grid — the picture as the viewer
//! shows it, at full resolution, origin top-left. For the overwhelmingly
//! common `Orientation::Normal` file the two are the same grid. For a rotated
//! one they differ, and the display grid is the right choice because it is the
//! grid the user drew on and — since `save.rs` bakes the orientation in before
//! it rasterizes anything (§6 M4: "the saved file should look as displayed") —
//! it is also the grid of the file that comes out.

use crate::grade::{Finish, GradeParams};
use crate::still::Orientation;

/// A point in display-oriented source pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub fn new(x: f32, y: f32) -> Point {
        Point { x, y }
    }
}

/// An axis-aligned rectangle in display-oriented source pixels, always stored
/// min-first.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    /// The rectangle spanned by two corners, in any order.
    pub fn from_corners(a: Point, b: Point) -> Rect {
        Rect {
            x0: a.x.min(b.x),
            y0: a.y.min(b.y),
            x1: a.x.max(b.x),
            y1: a.y.max(b.y),
        }
    }

    pub fn from_size(w: f32, h: f32) -> Rect {
        Rect {
            x0: 0.0,
            y0: 0.0,
            x1: w,
            y1: h,
        }
    }

    pub fn width(&self) -> f32 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> f32 {
        self.y1 - self.y0
    }

    pub fn min(&self) -> Point {
        Point::new(self.x0, self.y0)
    }

    pub fn center(&self) -> Point {
        Point::new((self.x0 + self.x1) / 2.0, (self.y0 + self.y1) / 2.0)
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x0 && p.x <= self.x1 && p.y >= self.y0 && p.y <= self.y1
    }

    /// Clamp to `bounds`, keeping min-first order. A rectangle dragged off the
    /// picture becomes the part of it that is on the picture.
    pub fn clamped_to(&self, bounds: Rect) -> Rect {
        Rect {
            x0: self.x0.clamp(bounds.x0, bounds.x1),
            y0: self.y0.clamp(bounds.y0, bounds.y1),
            x1: self.x1.clamp(bounds.x0, bounds.x1),
            y1: self.y1.clamp(bounds.y0, bounds.y1),
        }
    }

    /// The integer pixel rectangle this crop selects out of a `w × h` image:
    /// rounded, clamped, and never empty.
    ///
    /// Degenerate on purpose-proof: an empty rectangle, or an image claiming
    /// to be zero pixels wide, comes back as one pixel rather than as a
    /// `clamp(min > max)` panic on the way to a save.
    pub fn to_pixels(&self, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let (w, h) = (w.max(1), h.max(1));
        let x0 = (self.x0.round().max(0.0) as u32).min(w - 1);
        let y0 = (self.y0.round().max(0.0) as u32).min(h - 1);
        let x1 = (self.x1.round().max(0.0) as u32).clamp(x0 + 1, w);
        let y1 = (self.y1.round().max(0.0) as u32).clamp(y0 + 1, h);
        (x0, y0, x1 - x0, y1 - y0)
    }

    /// [`Rect::to_pixels`] in the **straightened grid**, which the crop of a
    /// corrected picture may overhang: a keystone that widens the top puts
    /// picture above and beside the grid, and a crop there starts at a
    /// negative pixel. Rounded the same way and never empty, but not clamped
    /// — a crop inside the grid comes out exactly as `to_pixels` has it.
    pub fn to_grid_pixels(&self) -> (i64, i64, u32, u32) {
        // Held to ±2³⁰, far past any picture, so the width below cannot
        // overflow on a rectangle with absurd corners.
        const FAR: f32 = (1u32 << 30) as f32;
        let finite = |v: f32| {
            if v.is_finite() {
                v.round().clamp(-FAR, FAR) as i64
            } else {
                0
            }
        };
        let (x0, y0) = (finite(self.x0), finite(self.y0));
        let x1 = finite(self.x1).max(x0 + 1);
        let y1 = finite(self.y1).max(y0 + 1);
        (x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
    }

    /// The same rectangle as `other` to within `tolerance` on every side —
    /// how a crop tells it is still the frame it started as after a trip
    /// through floating point.
    pub fn near(&self, other: Rect, tolerance: f32) -> bool {
        (self.x0 - other.x0).abs() < tolerance
            && (self.y0 - other.y0).abs() < tolerance
            && (self.x1 - other.x1).abs() < tolerance
            && (self.y1 - other.y1).abs() < tolerance
    }
}

/// One turn-or-flip of the annotation grid, ready to apply to a mark.
///
/// Built once per [`EditDoc::reorient`] and handed to every op, because the
/// arithmetic is the same for all of them and the numbers it needs — the grid
/// before, the grid after, and the inverse of the transform between them — are
/// three things nobody wants recomputed per point.
///
/// The map itself goes through UV: a point is divided by the old grid, taken
/// backwards through the transform ([`Orientation::inverse`], since
/// [`Orientation::source_uv`] runs display→source and this needs the other
/// way), and multiplied by the new grid. Both grids come from the same
/// `apply_to_size` the drawn quad uses, so a mark cannot land somewhere the
/// picture is not.
pub struct Reorient {
    delta: Orientation,
    /// The grid the marks are in now, and the one they are going to.
    from: (f32, f32),
    to: (f32, f32),
}

impl Reorient {
    pub fn new(delta: Orientation, w: f32, h: f32) -> Reorient {
        let to = match delta.swaps_axes() {
            true => (h, w),
            false => (w, h),
        };
        Reorient {
            delta,
            from: (w.max(1.0), h.max(1.0)),
            to,
        }
    }

    pub fn point(&self, p: Point) -> Point {
        let (u, v) = self
            .delta
            .inverse()
            .source_uv(p.x / self.from.0, p.y / self.from.1);
        Point::new(u * self.to.0, v * self.to.1)
    }

    /// A rectangle, by its corners. Axis-aligned in, axis-aligned out — a
    /// quarter turn and a mirror are the two transforms that keep a box a box,
    /// which is the whole reason the crop and the four rectangle ops need no
    /// more than this.
    pub fn rect(&self, r: Rect) -> Rect {
        Rect::from_corners(
            self.point(Point::new(r.x0, r.y0)),
            self.point(Point::new(r.x1, r.y1)),
        )
    }

    /// How far a shape's own rotation turns with the grid, in radians. The
    /// quarter turn adds; a mirror reverses the direction the angle is measured
    /// in, which is why it negates rather than adds.
    ///
    /// Wrapped back into a single turn, so four rotations of a box leave it at
    /// the angle it started at rather than at 2π — the same shape either way,
    /// but only one of them compares equal to where it came from, and the undo
    /// stack compares documents.
    pub fn angle(&self, a: f32) -> f32 {
        let turned = a + (self.delta.rotation_degrees() as f32).to_radians();
        let turned = match self.delta.mirrored() {
            true => -turned,
            false => turned,
        };
        let full = std::f32::consts::TAU;
        match turned.abs() >= full {
            true => turned % full,
            false => turned,
        }
    }
}

// ── Straighten ─────────────────────────────────────────────────────────────

/// The furthest a picture is straightened, either way, in degrees. Past it a
/// line is nearer plumb than level, and turning to it is a quarter turn's job
/// ([`Orientation`]), not a straighten's.
pub const STRAIGHTEN_MAX: f64 = 45.0;

/// The furthest a keystone goes, either way, on its ruler.
pub const KEYSTONE_MAX: f64 = 100.0;
/// The camera tilt a keystone of ±[`KEYSTONE_MAX`] takes out, in degrees,
/// with the focal length taken to be the half diagonal — showandtour's
/// `KEYSTONE_MAX_TILT_DEG`, so a value means the same thing in both.
pub const KEYSTONE_TILT: f64 = 30.0;

/// A keystone held to ±[`KEYSTONE_MAX`] and to whole steps — the ruler, the
/// keys and the guided level all land on the same grid of values, as the
/// angle's tenths do ([`straighten_clamped`]).
pub fn keystone_clamped(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let k = v.clamp(-KEYSTONE_MAX, KEYSTONE_MAX).round();
    // Never a negative zero, for the same reason as the angle's.
    if k == 0.0 {
        0.0
    } else {
        k
    }
}

/// The three numbers that move the picture's geometry on a still: the
/// straighten, in degrees, and the two keystones, −100…100 each.
///
/// - `degrees` + turns the picture clockwise on screen (`EditDoc::straighten`).
/// - `vertical` + makes the top of the result wider — what straightens the
///   verticals of a building shot with the camera tilted up.
/// - `horizontal` + makes the right side of the result taller.
///
/// showandtour's conventions, sign for sign. `From<f64>` is a turn alone, so
/// everything that only ever asked about an angle still can.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Geometry {
    pub degrees: f64,
    pub vertical: f64,
    pub horizontal: f64,
}

impl Geometry {
    pub fn rotation(degrees: f64) -> Geometry {
        Geometry {
            degrees,
            ..Geometry::default()
        }
    }

    pub fn is_identity(&self) -> bool {
        self.degrees == 0.0 && !self.is_keystoned()
    }

    /// Is either keystone off zero — is the map a perspective one rather than
    /// a turn?
    pub fn is_keystoned(&self) -> bool {
        self.vertical != 0.0 || self.horizontal != 0.0
    }

    /// Each number held to its control's range and step.
    pub fn clamped(self) -> Geometry {
        Geometry {
            degrees: straighten_clamped(self.degrees),
            vertical: keystone_clamped(self.vertical),
            horizontal: keystone_clamped(self.horizontal),
        }
    }
}

impl From<f64> for Geometry {
    fn from(degrees: f64) -> Geometry {
        Geometry::rotation(degrees)
    }
}

/// A 3×3, row-major.
pub type Mat3 = [f64; 9];

pub fn mat3_mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [0.0; 9];
    for r in 0..3 {
        for c in 0..3 {
            out[r * 3 + c] = a[r * 3] * b[c] + a[r * 3 + 1] * b[3 + c] + a[r * 3 + 2] * b[6 + c];
        }
    }
    out
}

/// The inverse by the adjugate. Every map here is a homography that keeps the
/// picture's center where it is, so none is anywhere near singular.
pub fn mat3_inverse(m: &Mat3) -> Mat3 {
    let [a, b, c, d, e, f, g, h, i] = *m;
    let (ca, cb, cc) = (e * i - f * h, f * g - d * i, d * h - e * g);
    let inv = 1.0 / (a * ca + b * cb + c * cc);
    [
        ca * inv,
        (c * h - b * i) * inv,
        (b * f - c * e) * inv,
        cb * inv,
        (a * i - c * g) * inv,
        (c * d - a * f) * inv,
        cc * inv,
        (b * g - a * h) * inv,
        (a * e - b * d) * inv,
    ]
}

/// `m` applied to the point `(x, y)`, with the perspective divide.
pub fn mat3_point(m: &Mat3, x: f64, y: f64) -> (f64, f64) {
    let w = m[6] * x + m[7] * y + m[8];
    (
        (m[0] * x + m[1] * y + m[2]) / w,
        (m[3] * x + m[4] * y + m[5]) / w,
    )
}

/// The homography `H = K·R` of showandtour's `buildGeometry`, in its
/// centered coordinates normalized by the half diagonal (y down): `R` the turn,
/// applied first so the keystone's axes are the straightened picture's, then
/// `K = [1, 0, 0; 0, 1, 0; b, a, 1]`, a pure projective row that keeps the
/// center fixed, with `a = tan(v/100 · 30°)` and `b = −tan(h/100 · 30°)`.
/// Source → result.
pub fn homography(g: Geometry) -> Mat3 {
    let (s, c) = g.degrees.to_radians().sin_cos();
    let tilt = KEYSTONE_TILT.to_radians();
    let a = (g.vertical / KEYSTONE_MAX * tilt).tan();
    let b = -(g.horizontal / KEYSTONE_MAX * tilt).tan();
    let r = [c, -s, 0.0, s, c, 0.0, 0.0, 0.0, 1.0];
    let k = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, b, a, 1.0];
    mat3_mul(&k, &r)
}

/// How many halvings the frame's binary search takes: 2⁻⁴⁰ of the grid, far
/// under anything an `f32` rectangle can say.
const FIT_ITERATIONS: usize = 40;

/// The largest scale `s ≤ 1` at which the centered rectangle of half extents
/// `(s·hw, s·hh)` lies inside the outline the source's own rectangle
/// `(±hw, ±hh)` makes under `h` — showandtour's `autoFit`, by binary search on
/// the scale.
///
/// A homography takes a straight edge to a straight edge, so the warped
/// outline is exactly the quadrilateral of the four warped corners: no
/// sampling along the edges is needed, and it is convex (the keystone's
/// projective row never reaches zero over the picture at these angles). A
/// rectangle lies inside a convex outline exactly when its four corners do.
pub fn fit_scale(h: &Mat3, hw: f64, hh: f64) -> f64 {
    let quad = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)].map(|(x, y)| mat3_point(h, x, y));
    // The outline's winding: the sign every corner's cross product must share.
    let mut area = 0.0;
    for i in 0..4 {
        let (a, b) = (quad[i], quad[(i + 1) % 4]);
        area += a.0 * b.1 - b.0 * a.1;
    }
    let inside = |x: f64, y: f64| {
        (0..4).all(|i| {
            let (a, b) = (quad[i], quad[(i + 1) % 4]);
            let cross = (b.0 - a.0) * (y - a.1) - (b.1 - a.1) * (x - a.0);
            cross * area >= 0.0
        })
    };
    let fits = |s: f64| {
        let (ex, ey) = (s * hw, s * hh);
        inside(-ex, -ey) && inside(ex, -ey) && inside(ex, ey) && inside(-ex, ey)
    };
    if fits(1.0) {
        return 1.0;
    }
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..FIT_ITERATIONS {
        let mid = (lo + hi) / 2.0;
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// The perspective half of a [`Straighten`]: the keystoned map in pixels,
/// both ways, and the frame's scale.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Warp {
    /// Straightened-grid pixel → display-grid pixel, and back.
    to_display: Mat3,
    to_grid: Mat3,
    scale: f64,
}

/// The straightened picture's grid, as the arithmetic needs it: the display
/// grid turned by `degrees` about its own center (positive = clockwise on
/// screen) and, when there is a keystone, put through its perspective too
/// ([`homography`]); and the **frame** — the largest rectangle with the
/// grid's own aspect, centered, that lies wholly inside the corrected picture.
///
/// **The straightened grid is the coordinate space.** It is the display grid's
/// size, its center is the display grid's center, and every mark and the crop
/// are stored in it — axis-aligned, at the source's own pixel scale (exactly
/// so at the center, where the keystone's map has no stretch). The corrected
/// picture covers the part of it inside its [`Outline`], which a turn or a
/// keystone can carry past the grid's own edges, and a crop is good wherever
/// its four corners are inside that outline. The frame is the crop nobody
/// has drawn: the centered one, at the grid's aspect. At zero the frame and
/// the outline are the whole grid and the map is the identity, which is what
/// keeps every edit made before this existed exactly what it was; a turn
/// with no keystone is the closed-form turn it always was, to the bit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Straighten {
    pub degrees: f64,
    pub vertical: f64,
    pub horizontal: f64,
    /// The display grid, which is also the straightened grid.
    pub w: f64,
    pub h: f64,
    cos: f64,
    sin: f64,
    warp: Option<Warp>,
}

impl Straighten {
    /// A turn alone.
    pub fn new(degrees: f64, w: f32, h: f32) -> Straighten {
        Straighten::of(Geometry::rotation(degrees), w, h)
    }

    /// The turn and the keystones of `g`, on a `w × h` display grid.
    pub fn of(g: Geometry, w: f32, h: f32) -> Straighten {
        let (sin, cos) = g.degrees.to_radians().sin_cos();
        let (w, h) = (w.max(1.0) as f64, h.max(1.0) as f64);
        let warp = g.is_keystoned().then(|| {
            let (cx, cy) = (w / 2.0, h / 2.0);
            let d = cx.hypot(cy);
            let hom = homography(g);
            // Pixels → the centered, normalized coordinates and back, so the
            // map in pixels is one matrix each way.
            let norm = [1.0 / d, 0.0, -cx / d, 0.0, 1.0 / d, -cy / d, 0.0, 0.0, 1.0];
            let denorm = [d, 0.0, cx, 0.0, d, cy, 0.0, 0.0, 1.0];
            let to_grid = mat3_mul(&denorm, &mat3_mul(&hom, &norm));
            let to_display = mat3_mul(&denorm, &mat3_mul(&mat3_inverse(&hom), &norm));
            Warp {
                to_display,
                to_grid,
                scale: fit_scale(&hom, cx / d, cy / d),
            }
        });
        Straighten {
            degrees: g.degrees,
            vertical: g.vertical,
            horizontal: g.horizontal,
            w,
            h,
            cos,
            sin,
            warp,
        }
    }

    pub fn geometry(&self) -> Geometry {
        Geometry {
            degrees: self.degrees,
            vertical: self.vertical,
            horizontal: self.horizontal,
        }
    }

    pub fn is_identity(&self) -> bool {
        self.degrees == 0.0 && self.warp.is_none()
    }

    /// Is there a keystone — a map a quad's two triangles cannot carry, and
    /// [`Straighten::steps`] cannot walk?
    pub fn is_projective(&self) -> bool {
        self.warp.is_some()
    }

    /// The frame's size as a fraction of the grid's. A turn alone is the
    /// closed form, `1 / cover_scale` of the grid against itself —
    /// `min(w / (w·c + h·s), h / (w·s + h·c))`, the scale at which the turned
    /// picture still covers a frame of its own aspect; with a keystone it is
    /// [`fit_scale`]'s search, which comes to the same number for a turn.
    pub fn scale(&self) -> f64 {
        if let Some(warp) = &self.warp {
            return warp.scale;
        }
        if self.is_identity() {
            return 1.0;
        }
        1.0 / dv_core::framing::cover_scale(self.w, self.h, self.w, self.h, self.degrees)
    }

    /// The straightened-grid → display-grid map in pixels as one matrix,
    /// whichever kind of map it is — for the vignette's frame, which carries
    /// it into source pixels.
    pub fn to_display_matrix(&self) -> Mat3 {
        if let Some(warp) = &self.warp {
            return warp.to_display;
        }
        let (cx, cy) = (self.w / 2.0, self.h / 2.0);
        let (c, s) = (self.cos, self.sin);
        [
            c,
            s,
            cx - c * cx - s * cy,
            -s,
            c,
            cy + s * cx - c * cy,
            0.0,
            0.0,
            1.0,
        ]
    }

    /// The frame, in the straightened grid. Exactly the whole grid at zero —
    /// not a float that rounds to it — so an unstraightened crop compares
    /// equal to the bounds it was dragged out of.
    pub fn frame(&self) -> Rect {
        if self.is_identity() {
            return Rect::from_size(self.w as f32, self.h as f32);
        }
        let s = self.scale();
        let (fw, fh) = (self.w * s, self.h * s);
        let (x0, y0) = ((self.w - fw) / 2.0, (self.h - fh) / 2.0);
        Rect {
            x0: x0 as f32,
            y0: y0 as f32,
            x1: (x0 + fw) as f32,
            y1: (y0 + fh) as f32,
        }
    }

    /// The display-grid point a straightened-grid point shows — the way a
    /// sample is fetched, and the way a click is taken back to the picture.
    pub fn to_display(&self, p: Point) -> Point {
        let (x, y) = self.to_display_f64(p.x as f64, p.y as f64);
        Point::new(x as f32, y as f32)
    }

    /// [`Straighten::to_display`] in `f64`, for the resampler, which walks
    /// tens of millions of these and must not lose a pixel to `f32` across a
    /// 5000-pixel grid.
    pub fn to_display_f64(&self, x: f64, y: f64) -> (f64, f64) {
        if let Some(warp) = &self.warp {
            return mat3_point(&warp.to_display, x, y);
        }
        let (cx, cy) = (self.w / 2.0, self.h / 2.0);
        let (dx, dy) = (x - cx, y - cy);
        (
            cx + dx * self.cos + dy * self.sin,
            cy - dx * self.sin + dy * self.cos,
        )
    }

    /// Where a display-grid point lands once the picture is corrected: the
    /// inverse of [`Straighten::to_display`].
    pub fn to_straight(&self, p: Point) -> Point {
        let (x, y) = self.to_straight_f64(p.x as f64, p.y as f64);
        Point::new(x as f32, y as f32)
    }

    /// [`Straighten::to_straight`] in `f64`.
    pub fn to_straight_f64(&self, x: f64, y: f64) -> (f64, f64) {
        if let Some(warp) = &self.warp {
            return mat3_point(&warp.to_grid, x, y);
        }
        let (cx, cy) = (self.w / 2.0, self.h / 2.0);
        let (dx, dy) = (x - cx, y - cy);
        (
            cx + dx * self.cos - dy * self.sin,
            cy + dx * self.sin + dy * self.cos,
        )
    }

    /// How far one step along each axis of the straightened grid moves in the
    /// display grid: `(c, −s)` along x and `(s, c)` along y. The resampler
    /// walks a row with these rather than mapping every pixel afresh. A turn's
    /// alone: with a keystone the step changes along the row, and the
    /// resampler walks [`Straighten::to_display_matrix`] instead.
    pub fn steps(&self) -> ((f64, f64), (f64, f64)) {
        ((self.cos, -self.sin), (self.sin, self.cos))
    }

    /// The corrected picture's outline in the straightened grid: the display
    /// grid's four corners carried forward through the map. Exactly the grid
    /// at zero, so a level picture's crop is held to the rectangle it always
    /// was, not to a float that rounds to it.
    pub fn outline(&self) -> Outline {
        if self.is_identity() {
            return Outline::of_rect(Rect::from_size(self.w as f32, self.h as f32));
        }
        let (w, h) = (self.w, self.h);
        Outline {
            corners: [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)]
                .map(|(x, y)| self.to_straight_f64(x, y)),
        }
    }
}

/// How far past the outline a point may be and still count as on it, in grid
/// pixels: the `f32` a rectangle is kept in, and the frame's own search, each
/// leave a corner a few ten-thousandths out, and a hundredth is still far
/// under anything a resample at pixel centers could reach.
const OUTLINE_SLACK: f64 = 1e-2;

/// The corrected picture's edge in the straightened grid ([`Straighten::outline`]):
/// the quadrilateral of the source's four warped corners — a homography takes
/// a straight edge to a straight edge, so the four are the whole of it — and
/// convex, since the keystone's projective row never reaches zero over the
/// picture at these angles.
///
/// **What a crop may be.** A rectangle lies inside a convex outline exactly
/// when its four corners do ([`Outline::holds`]), and then every pixel of it
/// shows picture. Everything a crop does — a move, a resize, a change of
/// geometry under it — is held to that and nothing tighter, which is what
/// lets a strong keystone, which zooms in and leaves a choice of where to
/// crop, be cropped anywhere the picture reaches rather than only in the
/// middle.
///
/// The arithmetic is in half-planes: each edge is a line with the picture on
/// one side, a point is inside when it is on that side of all four, and the
/// rows and columns the outline covers ([`Outline::span_x`]) and the centers a
/// rectangle can have inside it ([`Outline::centers`]) are those four lines
/// read another way — so no two of these questions can disagree about where
/// the edge is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outline {
    /// The display grid's top-left, top-right, bottom-right and bottom-left,
    /// where the correction puts them.
    pub corners: [(f64, f64); 4],
}

impl Outline {
    /// A rectangle's own outline — a level picture's.
    pub fn of_rect(r: Rect) -> Outline {
        let (x0, y0, x1, y1) = (r.x0 as f64, r.y0 as f64, r.x1 as f64, r.y1 as f64);
        Outline {
            corners: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
        }
    }

    /// Moved by `(dx, dy)` — for a grid whose origin is not at zero.
    pub fn translated(self, dx: f64, dy: f64) -> Outline {
        Outline {
            corners: self.corners.map(|(x, y)| (x + dx, y + dy)),
        }
    }

    /// The four edges as inward half-planes ([`half_planes`]).
    fn planes(&self) -> [((f64, f64), f64); 4] {
        let planes = half_planes(&self.corners);
        std::array::from_fn(|i| planes[i])
    }

    /// Is `(x, y)` on the picture?
    pub fn contains(&self, x: f64, y: f64) -> bool {
        self.planes()
            .iter()
            .all(|&((nx, ny), k)| nx * x + ny * y - k >= -OUTLINE_SLACK)
    }

    /// Is all of `r` on the picture — its four corners inside?
    pub fn holds(&self, r: Rect) -> bool {
        let (x0, y0, x1, y1) = (r.x0 as f64, r.y0 as f64, r.x1 as f64, r.y1 as f64);
        self.contains(x0, y0)
            && self.contains(x1, y0)
            && self.contains(x1, y1)
            && self.contains(x0, y1)
    }

    /// The box round it.
    pub fn bounds(&self) -> Rect {
        let xs = self.corners.map(|c| c.0);
        let ys = self.corners.map(|c| c.1);
        let lo = |v: [f64; 4]| v.iter().copied().fold(f64::INFINITY, f64::min) as f32;
        let hi = |v: [f64; 4]| v.iter().copied().fold(f64::NEG_INFINITY, f64::max) as f32;
        Rect {
            x0: lo(xs),
            y0: lo(ys),
            x1: hi(xs),
            y1: hi(ys),
        }
    }

    /// The corners as a polygon, in order.
    pub fn polygon(&self) -> Vec<(f64, f64)> {
        self.corners.to_vec()
    }

    /// The stretch of the row at `y` that is on the picture, or `None` when
    /// the row misses it. Two rows' stretches, overlapped, are where a
    /// rectangle between them may have its sides.
    pub fn span_x(&self, y: f64) -> Option<(f64, f64)> {
        self.span(|(nx, ny)| (nx, ny * y))
    }

    /// The stretch of the column at `x` that is on the picture.
    pub fn span_y(&self, x: f64) -> Option<(f64, f64)> {
        self.span(|(nx, ny)| (ny, nx * x))
    }

    /// One line through the outline: each half-plane, with the fixed
    /// coordinate folded into its constant, bounds the free one from one side.
    ///
    /// **Exact, with no slack**, like [`Outline::centers`]: these two are
    /// where a crop is *put*, and a side put exactly on the edge is still
    /// inside the slack the predicates allow once it has been through `f32`.
    /// A side put on the slack's own edge would be outside it.
    fn span(&self, split: impl Fn((f64, f64)) -> (f64, f64)) -> Option<(f64, f64)> {
        let (mut lo, mut hi) = (f64::NEG_INFINITY, f64::INFINITY);
        for (n, k) in self.planes() {
            let (along, fixed) = split(n);
            let rest = k - fixed;
            if along > 1e-12 {
                lo = lo.max(rest / along);
            } else if along < -1e-12 {
                hi = hi.min(rest / along);
            } else if rest > 0.0 {
                return None;
            }
        }
        (lo <= hi).then_some((lo, hi))
    }

    /// Where the center of a rectangle of half extents `(hw, hh)` may be for
    /// the whole rectangle to be on the picture: each edge moved in by the
    /// rectangle's reach toward it, which leaves a convex polygon — empty when
    /// no rectangle that size fits anywhere.
    pub fn centers(&self, hw: f64, hh: f64) -> Vec<(f64, f64)> {
        let b = self.bounds();
        let mut poly = vec![
            (b.x0 as f64 - 1.0, b.y0 as f64 - 1.0),
            (b.x1 as f64 + 1.0, b.y0 as f64 - 1.0),
            (b.x1 as f64 + 1.0, b.y1 as f64 + 1.0),
            (b.x0 as f64 - 1.0, b.y1 as f64 + 1.0),
        ];
        for ((nx, ny), k) in self.planes() {
            poly = clip_half(&poly, (nx, ny), k + nx.abs() * hw + ny.abs() * hh);
        }
        poly
    }

    /// The point on the picture nearest `(x, y)` — itself when it is on it.
    pub fn nearest(&self, x: f64, y: f64) -> (f64, f64) {
        if self.contains(x, y) {
            return (x, y);
        }
        nearest_in(&self.polygon(), (x, y)).unwrap_or((x, y))
    }

    /// The largest copy of `r`, about its own center and at its own aspect,
    /// that is on the picture — `r` itself when it already is.
    pub fn fit(&self, r: Rect) -> Rect {
        if self.holds(r) {
            return r;
        }
        let c = r.center();
        let (hw, hh) = (r.width() / 2.0, r.height() / 2.0);
        let at = |s: f32| Rect {
            x0: c.x - hw * s,
            y0: c.y - hh * s,
            x1: c.x + hw * s,
            y1: c.y + hh * s,
        };
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        for _ in 0..FIT_ITERATIONS {
            let mid = (lo + hi) / 2.0;
            if self.holds(at(mid)) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        at(lo)
    }

    /// What a crop becomes when the geometry under it changes and this is
    /// the new outline: the same rectangle, if it is still on the picture;
    /// shrunk about its center at its own aspect until it is, if its center
    /// still is; and otherwise moved — the center to the nearest place a
    /// rectangle of its shape fits, at the largest size up to its own that
    /// fits anywhere — so a crop left hanging off a keystone that was taken
    /// away comes back onto the picture at the edge it was nearest, rather
    /// than as a sliver.
    pub fn carry(&self, r: Rect) -> Rect {
        if self.holds(r) {
            return r;
        }
        let c = r.center();
        if self.contains(c.x as f64, c.y as f64) {
            return self.fit(r);
        }
        let (hw, hh) = (r.width() as f64 / 2.0, r.height() as f64 / 2.0);
        let fits = |s: f64| !self.centers(hw * s, hh * s).is_empty();
        let s = match fits(1.0) {
            true => 1.0,
            false => {
                let (mut lo, mut hi) = (0.0, 1.0);
                for _ in 0..FIT_ITERATIONS {
                    let mid = (lo + hi) / 2.0;
                    if fits(mid) {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                lo
            }
        };
        let (ex, ey) = (hw * s, hh * s);
        let (cx, cy) = nearest_in(&self.centers(ex, ey), (c.x as f64, c.y as f64))
            .unwrap_or((c.x as f64, c.y as f64));
        Rect {
            x0: (cx - ex) as f32,
            y0: (cy - ey) as f32,
            x1: (cx + ex) as f32,
            y1: (cy + ey) as f32,
        }
    }
}

/// A convex polygon's edges as inward half-planes `(n, k)`, `n` a unit
/// normal: the polygon is where `n · p ≥ k` for every one. Read off the
/// winding, so a polygon wound either way — a mirrored map winds the other
/// way — is inside on the same side.
pub fn half_planes(poly: &[(f64, f64)]) -> Vec<((f64, f64), f64)> {
    let n = poly.len();
    let mut area = 0.0;
    for i in 0..n {
        let (a, b) = (poly[i], poly[(i + 1) % n]);
        area += a.0 * b.1 - b.0 * a.1;
    }
    let sign = if area < 0.0 { -1.0 } else { 1.0 };
    (0..n)
        .map(|i| {
            let (a, b) = (poly[i], poly[(i + 1) % n]);
            let (ex, ey) = (b.0 - a.0, b.1 - a.1);
            let len = ex.hypot(ey).max(1e-12);
            let normal = (-ey * sign / len, ex * sign / len);
            (normal, normal.0 * a.0 + normal.1 * a.1)
        })
        .collect()
}

/// A convex polygon cut by the half-plane `n · p ≥ k` (Sutherland–Hodgman's
/// one side). Empty when nothing of it is on that side.
pub fn clip_half(poly: &[(f64, f64)], n: (f64, f64), k: f64) -> Vec<(f64, f64)> {
    let side = |p: (f64, f64)| n.0 * p.0 + n.1 * p.1 - k;
    let mut out = Vec::with_capacity(poly.len() + 1);
    for (i, &p) in poly.iter().enumerate() {
        let prev = poly[(i + poly.len() - 1) % poly.len()];
        let (sp, sq) = (side(p), side(prev));
        let cross = |a: (f64, f64), b: (f64, f64), sa: f64, sb: f64| {
            let t = sa / (sa - sb);
            (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
        };
        match (sp >= 0.0, sq >= 0.0) {
            (true, true) => out.push(p),
            (true, false) => {
                out.push(cross(prev, p, sq, sp));
                out.push(p);
            }
            (false, true) => out.push(cross(prev, p, sq, sp)),
            (false, false) => {}
        }
    }
    out
}

/// The point of the convex polygon `poly` nearest `p`: `p` itself inside it,
/// otherwise the nearest point of its edges. `None` for an empty polygon. A
/// polygon worn down to a segment or a point by its clipping is still
/// answered, by its edges.
pub fn nearest_in(poly: &[(f64, f64)], p: (f64, f64)) -> Option<(f64, f64)> {
    let first = *poly.first()?;
    let n = poly.len();
    let mut area = 0.0;
    for i in 0..n {
        let (a, b) = (poly[i], poly[(i + 1) % n]);
        area += a.0 * b.1 - b.0 * a.1;
    }
    if area.abs() > 1e-9 {
        let inside = (0..n).all(|i| {
            let (a, b) = (poly[i], poly[(i + 1) % n]);
            ((b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0)) * area >= 0.0
        });
        if inside {
            return Some(p);
        }
    }
    let mut best = (first, f64::INFINITY);
    for i in 0..n {
        let (a, b) = (poly[i], poly[(i + 1) % n]);
        let (ex, ey) = (b.0 - a.0, b.1 - a.1);
        let len2 = ex * ex + ey * ey;
        let t = match len2 > 0.0 {
            true => (((p.0 - a.0) * ex + (p.1 - a.1) * ey) / len2).clamp(0.0, 1.0),
            false => 0.0,
        };
        let q = (a.0 + ex * t, a.1 + ey * t);
        let d = (q.0 - p.0).powi(2) + (q.1 - p.1).powi(2);
        if d < best.1 {
            best = (q, d);
        }
    }
    Some(best.0)
}

/// How near the frame, on every side, a crop has to be to still be no crop
/// — half a pixel, the same reading `crop::apply` in the app gives the
/// rectangle it was handed.
pub const FRAME_TOLERANCE: f32 = 0.5;

/// A crop carried from the geometry `from` to `to` on the same grid: one
/// that was the frame — no crop, drawn or not — stays no crop and follows the
/// new frame; any other keeps its center and size where the new outline
/// allows it ([`Outline::carry`]).
pub fn carry_crop(r: Rect, from: &Straighten, to: &Straighten) -> Option<Rect> {
    if r.near(from.frame(), FRAME_TOLERANCE) {
        return None;
    }
    Some(to.outline().carry(r))
}

/// An angle held to [`STRAIGHTEN_MAX`] either way and to the tenth of a
/// degree every control here works in — the ruler, the keys and the level all
/// land on the same grid of values, so two ways of getting to 2.9° compare
/// equal.
pub fn straighten_clamped(degrees: f64) -> f64 {
    if !degrees.is_finite() {
        return 0.0;
    }
    let d = (degrees.clamp(-STRAIGHTEN_MAX, STRAIGHTEN_MAX) * 10.0).round() / 10.0;
    // Never a negative zero: it compares equal, but it prints as "-0.0".
    if d == 0.0 {
        0.0
    } else {
        d
    }
}

/// The turn that makes a line drawn from `(0, 0)` to `(dx, dy)` level or
/// plumb, whichever is the smaller turn — showandtour's `straightenAngle`.
///
/// The line is measured on screen, y down. A line has no direction, so the
/// angle is folded into (−90°, 90°]; past 45° either way it was meant to be
/// vertical, and the correction is taken against the vertical instead. The
/// result is in this module's convention — positive turns the picture
/// clockwise — and to the tenth of a degree.
pub fn level_correction(dx: f64, dy: f64) -> f64 {
    if dx == 0.0 && dy == 0.0 {
        return 0.0;
    }
    let a = -dy.atan2(dx).to_degrees();
    let a = ((a + 90.0) % 180.0 + 180.0) % 180.0 - 90.0;
    let a = if a > 45.0 {
        a - 90.0
    } else if a < -45.0 {
        a + 90.0
    } else {
        a
    };
    let a = (a * 10.0).round() / 10.0;
    if a == 0.0 {
        0.0
    } else {
        a
    }
}

/// What two level lines are meant to become, for [`upright`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upright {
    /// Both were drawn along things that should stand plumb: the turn and
    /// the vertical keystone are solved for.
    Plumb,
    /// Both along things that should lie level: the turn and the horizontal
    /// keystone.
    Level,
}

/// The guided upright: the geometry that makes two lines — drawn along two
/// verticals, or two horizontals, of the picture — plumb or level together.
///
/// The lines are in the **display grid**, the picture before any of the
/// geometry (a line drawn on the corrected picture is taken back there
/// first), so the answer is absolute: it replaces the turn and the one
/// keystone, and keeps the other keystone `current` has.
///
/// Two lines are vertical in the result exactly when their meeting point is
/// sent to the vertical point at infinity, `H·P ∝ (0, 1, 0)`. With `H = K·R`
/// that is two conditions with a closed form: the turn puts `P` on the
/// vertical axis (`(R·P).x = 0`), and the projective row `[b, a, 1]` sends
/// what is left to infinity (`a·y + w = 0`) — and `b` drops out, which is why
/// the other keystone can stay as it is. Parallel lines meet at infinity
/// already, and need no keystone at all. Level is the same with the axes
/// swapped. `None` when the two lines are one line, or meet at the center.
pub fn upright(
    lines: [((f64, f64), (f64, f64)); 2],
    w: f64,
    h: f64,
    kind: Upright,
    current: Geometry,
) -> Option<Geometry> {
    let (cx, cy) = (w / 2.0, h / 2.0);
    let d = cx.hypot(cy).max(1e-9);
    let homog = |(x, y): (f64, f64)| [(x - cx) / d, (y - cy) / d, 1.0];
    let cross = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let unit = |v: [f64; 3]| {
        let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        (n > 1e-12).then(|| v.map(|c| c / n))
    };
    let [(a0, a1), (b0, b1)] = lines;
    let la = unit(cross(homog(a0), homog(a1)))?;
    let lb = unit(cross(homog(b0), homog(b1)))?;
    let [px, py, pw] = unit(cross(la, lb))?;
    let tilt = KEYSTONE_TILT.to_radians();
    let out = match kind {
        Upright::Plumb => {
            if py.abs() < 1e-12 {
                return None;
            }
            let theta = (px / py).atan();
            let (s, c) = theta.sin_cos();
            let yr = s * px + c * py;
            let a = -pw / yr;
            Geometry {
                degrees: theta.to_degrees(),
                vertical: a.atan() / tilt * KEYSTONE_MAX,
                horizontal: current.horizontal,
            }
        }
        Upright::Level => {
            if px.abs() < 1e-12 {
                return None;
            }
            let theta = (-py / px).atan();
            let (s, c) = theta.sin_cos();
            let xr = c * px - s * py;
            let b = -pw / xr;
            Geometry {
                degrees: theta.to_degrees(),
                vertical: current.vertical,
                horizontal: -b.atan() / tilt * KEYSTONE_MAX,
            }
        }
    };
    out.degrees.is_finite().then(|| out.clamped())
}

/// Straight (non-premultiplied) RGBA.
pub type Color = [u8; 4];

/// The color palette on the number row (§5: `1`–`9`).
///
/// Nine satty-ish swatches, but derived rather than eyeballed: each is an
/// `oklch()` color converted to sRGB, so they are perceptually even in
/// lightness and chroma instead of being even in a channel nobody looks at.
/// Black and white are the two achromatic ends; the ninth is the viewer's own
/// UI accent, so an annotation can match the chrome around it.
pub const PALETTE: [(&str, Color); 9] = [
    // oklch(0.63 0.22 25)
    ("red", [241, 56, 62, 255]),
    // oklch(0.72 0.17 55)
    ("orange", [243, 130, 29, 255]),
    // oklch(0.86 0.16 95)
    ("yellow", [242, 207, 59, 255]),
    // oklch(0.72 0.18 145)
    ("green", [76, 193, 87, 255]),
    // oklch(0.65 0.17 250)
    ("blue", [35, 147, 241, 255]),
    // oklch(0.58 0.21 300)
    ("purple", [144, 81, 225, 255]),
    // oklch(0.20 0 0)
    ("black", [22, 22, 22, 255]),
    // oklch(0.99 0 0)
    ("white", [252, 252, 252, 255]),
    // oklch(0.76 0.11 260) — the UI accent
    ("accent", [136, 178, 247, 255]),
];

/// The alpha a highlight is filled with. Semi-transparent by definition — a
/// highlight that hides what it marks is a redaction.
pub const HIGHLIGHT_ALPHA: u8 = 92;

/// Stroke width in source pixels, and the range the size presets are held to.
pub const WIDTH_MIN: f32 = 1.0;
pub const WIDTH_MAX: f32 = 120.0;
/// The width [`StrokeSize::Medium`] resolves to on a 1080p picture — the size
/// [`Style::default`] carries when nothing has told it how big the frame is.
pub const WIDTH_DEFAULT: f32 = 10.0;

/// How thick a stroke is, as one of three choices rather than a number.
///
/// **Relative to the frame, not to the resolution.** A 4 px arrow is bold on a
/// 640×480 screenshot and invisible on a 6000×4000 photograph, which makes an
/// absolute width the wrong control: what you actually mean by "medium" is a
/// fraction of the picture you are looking at. Each preset is a fraction of
/// the frame's **diagonal**, so the same choice looks the same on any picture
/// of the same shape whatever its pixel count — and three choices is the whole
/// control, because a number nobody can predict the look of is worse than a
/// default that is right almost every time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StrokeSize {
    Small,
    #[default]
    Medium,
    Large,
}

impl StrokeSize {
    pub const ALL: &'static [StrokeSize] =
        &[StrokeSize::Small, StrokeSize::Medium, StrokeSize::Large];

    /// The one-letter label the toolbar wears.
    pub fn label(self) -> &'static str {
        match self {
            StrokeSize::Small => "S",
            StrokeSize::Medium => "M",
            StrokeSize::Large => "L",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StrokeSize::Small => "small",
            StrokeSize::Medium => "medium",
            StrokeSize::Large => "large",
        }
    }

    /// Fraction of the frame diagonal — which is what makes a preset
    /// resolution-independent: the same choice draws the same *picture* on a
    /// 640×480 screenshot and on a 6000×4000 photograph.
    ///
    /// Medium is 0.0045 × 2202 px ≈ 10 px on 1080p, ≈ 20 px on 4K.
    fn fraction(self) -> f32 {
        match self {
            StrokeSize::Small => 0.0026,
            StrokeSize::Medium => 0.0045,
            StrokeSize::Large => 0.0078,
        }
    }

    /// The stroke width in source pixels for a `w × h` frame.
    pub fn width_for(self, w: f32, h: f32) -> f32 {
        let diagonal = (w.max(1.0).powi(2) + h.max(1.0).powi(2)).sqrt();
        (self.fraction() * diagonal).clamp(WIDTH_MIN, WIDTH_MAX)
    }

    /// One step along the ladder, saturating at both ends — there is no wrap,
    /// because pressing `-` at "small" should leave you at small.
    pub fn step(self, delta: i32) -> StrokeSize {
        let i = StrokeSize::ALL.iter().position(|s| *s == self).unwrap_or(1) as i32;
        let i = (i + delta).clamp(0, StrokeSize::ALL.len() as i32 - 1) as usize;
        StrokeSize::ALL[i]
    }
}

/// Text size is tied to the stroke width so one control governs "how big is
/// what I am drawing" for every tool — and, through it, to the frame's
/// diagonal, so a note is the same size on the screen whatever the picture's
/// resolution.
///
/// Medium lands at ≈ 70 px on 1080p and ≈ 140 px on 4K: a caption you can read
/// at a glance, which is what a note on a screenshot is for. The old ×5 was
/// calibrated for a label rather than a caption and read as fine print.
pub fn text_size_for(width: f32) -> f32 {
    (width * 7.0).clamp(14.0, 400.0)
}

/// How much fatter an arrow is than the same preset's other shapes.
///
/// An arrow is a *pointer* — it has to carry across a whole screenshot at a
/// glance — while a box or an ellipse is a frame around something you are
/// meant to look *inside*. One stroke width for both left the arrow reading as
/// a hairline; 1.7× overshot the other way and read as a road sign. Applied
/// when the op is built, so it is stored in the op like every other width and
/// nothing downstream has to know about it.
pub const ARROW_WIDTH_SCALE: f32 = 1.35;

/// The mosaic block a pixelate region uses, likewise tied to the width.
pub fn pixelate_block_for(width: f32) -> f32 {
    (width * 3.0).clamp(4.0, 160.0)
}

/// Color and thickness, shared by every op that has an outline.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Style {
    pub color: Color,
    /// Stroke width in source pixels.
    pub width: f32,
}

impl Default for Style {
    fn default() -> Style {
        Style {
            color: PALETTE[0].1,
            width: WIDTH_DEFAULT,
        }
    }
}

/// One annotation (§4.5). Ops are tiny by design — the undo stack is whole
/// snapshots of the document, which is only reasonable because of that.
///
/// **Rotation.** The four rectangle ops carry an `angle`, in radians, clockwise
/// on screen (the pixel grid's y runs down), about the center of their
/// rectangle ([`AnnotOp::pivot`]). The arrow and the pen stroke do **not**: an
/// arrow's angle *is* its two endpoints and a squiggle's *is* its points, so
/// rotating either one moves what it is made of and leaves nothing to store.
/// Zero is the value every op is drawn with, which is why the bake's transform
/// is skipped outright at zero rather than being a rotation by nothing.
///
/// **Text does not turn at all.** It is the one op you *edit* rather than only
/// place, and editing it means an egui text field — a widget, which cannot be
/// drawn at an angle. Turning a note therefore meant typing into an upright
/// field over a note that was lying on its side, which is a worse experience
/// than not being able to turn a note.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AnnotOp {
    Arrow {
        from: Point,
        to: Point,
        style: Style,
    },
    Rect {
        rect: Rect,
        style: Style,
        angle: f32,
    },
    Ellipse {
        rect: Rect,
        style: Style,
        angle: f32,
    },
    Freehand {
        points: Vec<Point>,
        style: Style,
    },
    Text {
        at: Point,
        text: String,
        color: Color,
        size: f32,
    },
    /// A box filled at [`HIGHLIGHT_ALPHA`] — the marker-pen variant of `Rect`.
    Highlight {
        rect: Rect,
        color: Color,
        angle: f32,
    },
    /// Mosaic the region. Previewed as a shaded rect, exact at bake (§4.5).
    Pixelate {
        rect: Rect,
        block: f32,
        angle: f32,
    },
    /// An adopted signature, placed (§6 M9).
    ///
    /// **It carries the ink, not a reference to it.** A signature lives in a
    /// small file under the data directory, but an annotation that named one
    /// would be an annotation that stopped meaning anything the moment that
    /// file was deleted — and an undo stack full of documents whose marks are
    /// only valid while a directory says so. The ink is a few hundred bytes;
    /// carrying it is what makes a placed signature the same kind of thing as
    /// every other op: self-contained, snapshot-able, and saveable by a worker
    /// that has never heard of the data directory.
    ///
    /// A rectangle op like the four above it, so selection, resize, rotation
    /// and the move all come from the machinery that already exists — the only
    /// difference is that the tool keeps its **aspect** when it places one, and
    /// the pen's width follows the box rather than being remembered beside it
    /// (`crate::signature::nib_width`).
    Signature {
        rect: Rect,
        angle: f32,
        ink: crate::signature::Ink,
        color: Color,
    },
}

impl AnnotOp {
    /// A human name, for the toolbar and the undo toast.
    pub fn label(&self) -> &'static str {
        match self {
            AnnotOp::Arrow { .. } => "arrow",
            AnnotOp::Rect { .. } => "box",
            AnnotOp::Ellipse { .. } => "ellipse",
            AnnotOp::Freehand { .. } => "pen",
            AnnotOp::Text { .. } => "text",
            AnnotOp::Highlight { .. } => "highlight",
            AnnotOp::Pixelate { .. } => "pixelate",
            AnnotOp::Signature { .. } => "signature",
        }
    }

    /// How far this op is turned, in radians. Zero for the two ops whose shape
    /// carries their own angle.
    pub fn angle(&self) -> f32 {
        match self {
            AnnotOp::Rect { angle, .. }
            | AnnotOp::Ellipse { angle, .. }
            | AnnotOp::Highlight { angle, .. }
            | AnnotOp::Pixelate { angle, .. }
            | AnnotOp::Signature { angle, .. } => *angle,
            AnnotOp::Arrow { .. } | AnnotOp::Freehand { .. } | AnnotOp::Text { .. } => 0.0,
        }
    }

    pub fn set_angle(&mut self, a: f32) {
        match self {
            AnnotOp::Rect { angle, .. }
            | AnnotOp::Ellipse { angle, .. }
            | AnnotOp::Highlight { angle, .. }
            | AnnotOp::Pixelate { angle, .. }
            | AnnotOp::Signature { angle, .. } => *angle = a,
            AnnotOp::Arrow { .. } | AnnotOp::Freehand { .. } | AnnotOp::Text { .. } => {}
        }
    }

    /// The point [`AnnotOp::angle`] turns the op about: the center of its
    /// rectangle, for the ops that have one.
    pub fn pivot(&self) -> Option<Point> {
        match self {
            AnnotOp::Rect { rect, .. }
            | AnnotOp::Ellipse { rect, .. }
            | AnnotOp::Highlight { rect, .. }
            | AnnotOp::Pixelate { rect, .. }
            | AnnotOp::Signature { rect, .. } => Some(rect.center()),
            AnnotOp::Arrow { .. } | AnnotOp::Freehand { .. } | AnnotOp::Text { .. } => None,
        }
    }

    /// The unrotated rectangle a rectangle-shaped op occupies.
    pub fn rect(&self) -> Option<Rect> {
        match self {
            AnnotOp::Rect { rect, .. }
            | AnnotOp::Ellipse { rect, .. }
            | AnnotOp::Highlight { rect, .. }
            | AnnotOp::Pixelate { rect, .. }
            | AnnotOp::Signature { rect, .. } => Some(*rect),
            _ => None,
        }
    }

    pub fn set_rect(&mut self, r: Rect) {
        match self {
            AnnotOp::Rect { rect, .. }
            | AnnotOp::Ellipse { rect, .. }
            | AnnotOp::Highlight { rect, .. }
            | AnnotOp::Pixelate { rect, .. }
            | AnnotOp::Signature { rect, .. } => *rect = r,
            _ => {}
        }
    }

    /// Move the whole annotation by `(dx, dy)` source pixels.
    ///
    /// The only mutation an op ever gets. Annotations are **non-destructive**
    /// (§4.5's selection tool): they are a list you can still pick things out
    /// of after the fact, and picking one up and putting it down somewhere
    /// else is a translation of the points it is made of — not a new op, so
    /// the undo stack sees one changed document rather than a delete and an
    /// add.
    pub fn translate(&mut self, dx: f32, dy: f32) {
        fn point(p: &mut Point, dx: f32, dy: f32) {
            p.x += dx;
            p.y += dy;
        }
        fn rect(r: &mut Rect, dx: f32, dy: f32) {
            r.x0 += dx;
            r.x1 += dx;
            r.y0 += dy;
            r.y1 += dy;
        }
        match self {
            AnnotOp::Arrow { from, to, .. } => {
                point(from, dx, dy);
                point(to, dx, dy);
            }
            AnnotOp::Rect { rect: r, .. }
            | AnnotOp::Ellipse { rect: r, .. }
            | AnnotOp::Highlight { rect: r, .. }
            | AnnotOp::Pixelate { rect: r, .. }
            | AnnotOp::Signature { rect: r, .. } => rect(r, dx, dy),
            AnnotOp::Freehand { points, .. } => {
                for p in points {
                    point(p, dx, dy);
                }
            }
            AnnotOp::Text { at, .. } => point(at, dx, dy),
        }
    }

    /// Scale the whole annotation about the origin by `k` — geometry, stroke
    /// width and type size alike.
    ///
    /// **This exists for one caller and it is worth naming.** Every other save
    /// in the app bakes at the source's own resolution, so an annotation drawn
    /// in source pixels is already the right size. A 3D model has no source
    /// pixels (§6 M11): its picture is a frame the GPU renders at whatever
    /// resolution the export asked for, and the marks were drawn on the view at
    /// window resolution. Scaling them is what makes a 4× export the same
    /// picture rather than the same picture with hairline arrows on it.
    pub fn scale(&mut self, k: f32) {
        fn point(p: &mut Point, k: f32) {
            p.x *= k;
            p.y *= k;
        }
        fn rect(r: &mut Rect, k: f32) {
            r.x0 *= k;
            r.x1 *= k;
            r.y0 *= k;
            r.y1 *= k;
        }
        match self {
            AnnotOp::Arrow { from, to, style } => {
                point(from, k);
                point(to, k);
                style.width *= k;
            }
            AnnotOp::Rect { rect: r, style, .. } | AnnotOp::Ellipse { rect: r, style, .. } => {
                rect(r, k);
                style.width *= k;
            }
            AnnotOp::Highlight { rect: r, .. } | AnnotOp::Signature { rect: r, .. } => rect(r, k),
            AnnotOp::Pixelate { rect: r, block, .. } => {
                rect(r, k);
                // The mosaic's cell grows with the picture: a 4× export whose
                // blocks stayed 12 px would be a redaction four times finer
                // than the one that was previewed, which is the direction that
                // leaks.
                *block *= k;
            }
            AnnotOp::Freehand { points, style } => {
                for p in points {
                    point(p, k);
                }
                style.width *= k;
            }
            AnnotOp::Text { at, size, .. } => {
                point(at, k);
                *size *= k;
            }
        }
    }

    /// Carry this mark into a turned or flipped grid — see [`Reorient`], and
    /// [`EditDoc::reorient`] for why the marks move at all.
    ///
    /// Every op's *geometry* goes through the map. What does not is anything
    /// measured in one axis alone and drawn upright: a stroke width, a type
    /// size, a mosaic cell. The grid is only ever rotated by a quarter turn or
    /// mirrored, so no length changes and there is nothing to scale.
    pub fn reorient(&mut self, map: &Reorient) {
        match self {
            AnnotOp::Arrow { from, to, .. } => {
                *from = map.point(*from);
                *to = map.point(*to);
            }
            // The four rectangle ops, plus the signature: the box maps, and the
            // angle it is turned by turns with it.
            AnnotOp::Rect { rect, angle, .. }
            | AnnotOp::Ellipse { rect, angle, .. }
            | AnnotOp::Highlight { rect, angle, .. }
            | AnnotOp::Pixelate { rect, angle, .. }
            | AnnotOp::Signature { rect, angle, .. } => {
                *rect = map.rect(*rect);
                *angle = map.angle(*angle);
            }
            AnnotOp::Freehand { points, .. } => {
                for p in points {
                    *p = map.point(*p);
                }
            }
            // The anchor moves; the type stays upright, which is
            // `EditDoc::reorient`'s one deliberate exception.
            AnnotOp::Text { at, .. } => *at = map.point(*at),
        }
    }

    /// Is this op too small to be anything but a slip of the hand? A click
    /// that was meant as a click should not leave a one-pixel box behind.
    pub fn is_degenerate(&self) -> bool {
        const MIN: f32 = 2.0;
        match self {
            AnnotOp::Arrow { from, to, .. } => {
                (to.x - from.x).abs() < MIN && (to.y - from.y).abs() < MIN
            }
            AnnotOp::Rect { rect, .. }
            | AnnotOp::Ellipse { rect, .. }
            | AnnotOp::Highlight { rect, .. }
            | AnnotOp::Pixelate { rect, .. } => rect.width() < MIN || rect.height() < MIN,
            AnnotOp::Signature { rect, ink, .. } => {
                rect.width() < MIN || rect.height() < MIN || ink.is_empty()
            }
            AnnotOp::Freehand { points, .. } => points.len() < 2,
            AnnotOp::Text { text, .. } => text.trim().is_empty(),
        }
    }
}

/// Turn `v` by `angle` radians, clockwise on a y-down grid.
pub fn rotate_vec(v: Point, angle: f32) -> Point {
    if angle == 0.0 {
        return v;
    }
    let (s, c) = angle.sin_cos();
    Point::new(v.x * c - v.y * s, v.x * s + v.y * c)
}

/// Turn `p` about `c` by `angle` radians.
pub fn rotate_about(p: Point, c: Point, angle: f32) -> Point {
    let v = rotate_vec(Point::new(p.x - c.x, p.y - c.y), angle);
    Point::new(c.x + v.x, c.y + v.y)
}

/// The four corners of `rect` turned by `angle` about `pivot`, in the order
/// top-left, top-right, bottom-right, bottom-left of the **unrotated**
/// rectangle — an order every corner handle, cursor and resize anchor is
/// indexed by, so "the opposite corner" is always `(i + 2) % 4`.
pub fn corners_of(rect: Rect, angle: f32, pivot: Point) -> [Point; 4] {
    let c = [
        Point::new(rect.x0, rect.y0),
        Point::new(rect.x1, rect.y0),
        Point::new(rect.x1, rect.y1),
        Point::new(rect.x0, rect.y1),
    ];
    c.map(|p| rotate_about(p, pivot, angle))
}

/// The axis-aligned box that contains `points`.
pub fn bounds_of(points: &[Point]) -> Rect {
    let mut r = Rect {
        x0: f32::MAX,
        y0: f32::MAX,
        x1: f32::MIN,
        y1: f32::MIN,
    };
    for p in points {
        r.x0 = r.x0.min(p.x);
        r.y0 = r.y0.min(p.y);
        r.x1 = r.x1.max(p.x);
        r.y1 = r.y1.max(p.y);
    }
    if points.is_empty() {
        return Rect::default();
    }
    r
}

/// The three points of an arrow head plus the point the shaft should stop at,
/// so the head is a solid triangle rather than a blob on the end of a line.
/// Shared by the egui preview and the tiny-skia bake — an arrow that changed
/// shape when it was saved would be the one thing nobody would forgive.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArrowGeometry {
    pub shaft_end: Point,
    pub head: [Point; 3],
}

pub fn arrow_geometry(from: Point, to: Point, width: f32) -> ArrowGeometry {
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    let len = dx.hypot(dy).max(1e-3);
    let (ux, uy) = (dx / len, dy / len);
    // The head is proportional to the stroke, but never longer than half the
    // arrow — a short arrow is still an arrow, not a triangle.
    let head_len = (width * 4.5).max(6.0).min(len * 0.5);
    let half = head_len * 0.45;
    let base = Point::new(to.x - ux * head_len, to.y - uy * head_len);
    // The shaft stops just inside the head so an anti-aliased join cannot show
    // a notch at the base of the triangle.
    let shaft_end = Point::new(to.x - ux * head_len * 0.75, to.y - uy * head_len * 0.75);
    ArrowGeometry {
        shaft_end,
        head: [
            to,
            Point::new(base.x - uy * half, base.y + ux * half),
            Point::new(base.x + uy * half, base.y - ux * half),
        ],
    }
}

/// The stretch of a clip an annotation is on screen for, in **source**
/// microseconds — the same clock `trim`/`cuts` are measured on, so a window
/// keeps meaning the same moment however the clip is cut down around it.
///
/// Half-open, `[start_us, end_us)`, so two windows that abut do not both claim
/// the frame where they meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Span {
    pub start_us: i64,
    pub end_us: i64,
}

/// How long a new annotation lasts, as the editbar's slider offers it.
pub const ANNOT_DURATION_MIN_US: i64 = 1_000_000;
pub const ANNOT_DURATION_MAX_US: i64 = 30_000_000;
pub const ANNOT_DURATION_DEFAULT_US: i64 = 5_000_000;

impl Span {
    /// The window a mark dropped at `start_us` gets, `duration_us` long,
    /// against a clip that ends at `clip_end_us`.
    ///
    /// The end is clamped to the clip — a five-second arrow drawn two seconds
    /// from the end is a two-second arrow — but **never back past the start**:
    /// a mark on the last frame is a short window, not an empty one, and an
    /// annotation you cannot see is one you cannot delete either.
    pub fn at(start_us: i64, duration_us: i64, clip_end_us: i64) -> Span {
        let start = start_us.max(0);
        let duration = duration_us.clamp(ANNOT_DURATION_MIN_US, ANNOT_DURATION_MAX_US);
        Span {
            start_us: start,
            end_us: (start + duration).min(clip_end_us.max(start + ANNOT_DURATION_MIN_US)),
        }
    }

    pub fn covers(self, t_us: i64) -> bool {
        t_us >= self.start_us && t_us < self.end_us
    }

    pub fn duration_us(self) -> i64 {
        (self.end_us - self.start_us).max(0)
    }
}

/// Where and when a document is being looked at, as the one question every
/// annotation is asked before it is drawn, clicked or baked.
///
/// Two axes, and a picture has neither: a clip has a playhead, a PDF has a
/// page, and a screenshot has nothing at all. `None` on an axis means "do not
/// ask about that one" — which is what makes [`Viewing::default`] the answer
/// that shows everything there is, and what every still path passes without
/// knowing the type exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Viewing {
    /// The playhead, in source microseconds.
    pub now_us: Option<i64>,
    /// The page on screen, zero-based.
    pub page: Option<usize>,
}

impl Viewing {
    /// Everything, unfiltered — a still's whole answer, and what the bake asks
    /// when it wants every mark in the document.
    pub const ALL: Viewing = Viewing {
        now_us: None,
        page: None,
    };

    pub fn at(now_us: i64) -> Viewing {
        Viewing {
            now_us: Some(now_us),
            page: None,
        }
    }

    pub fn on_page(page: usize) -> Viewing {
        Viewing {
            now_us: None,
            page: Some(page),
        }
    }
}

/// One annotation, and where and when it is on screen.
///
/// **Why a wrapper and not a field on every variant.** `AnnotOp` is what an
/// annotation *is* — seven shapes in source pixels — and it is the same seven
/// on a screenshot, a gif, a clip and a PDF page. *Where* it applies is a fact
/// about the document it lives in, not about the shape, so it rides beside the
/// op rather than inside it: the still paths keep passing `AnnotOp`s around and
/// every piece of drawing, hit-testing and baking code is untouched by either
/// axis.
///
/// `shown: None` is **always visible** and `page: None` is **on every page**,
/// which is what a still and an animated still make every one of theirs — the
/// identity, so `EditDoc::default()` and every existing test mean what they
/// always meant. Nothing carries both: a page has no clock and a clip has no
/// pages.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Annot {
    pub op: AnnotOp,
    pub shown: Option<Span>,
    /// The page this mark is on, zero-based — `None` for everything that is
    /// not paged. A PDF's ops are in **page points**, y-down from the page's
    /// top-left corner (`crate::pdfsave` flips them at the save boundary),
    /// which is why the page has to travel with them: the same coordinates
    /// mean a different place on a different page.
    pub page: Option<usize>,
}

impl Annot {
    /// Timeless and unpaged: a mark on a picture that has neither clock nor
    /// pages.
    pub fn always(op: AnnotOp) -> Annot {
        Annot {
            op,
            shown: None,
            page: None,
        }
    }

    pub fn timed(op: AnnotOp, shown: Span) -> Annot {
        Annot {
            op,
            shown: Some(shown),
            page: None,
        }
    }

    /// A mark on one page of a document, in that page's points.
    pub fn paged(op: AnnotOp, page: usize) -> Annot {
        Annot {
            op,
            shown: None,
            page: Some(page),
        }
    }

    /// Is this one on screen at `now_us`? A document with no clock (`None`)
    /// shows everything — that is what a still is.
    pub fn visible_at(&self, now_us: Option<i64>) -> bool {
        match (self.shown, now_us) {
            (Some(span), Some(t)) => span.covers(t),
            (Some(_), None) => true,
            (None, _) => true,
        }
    }

    /// Is this one on `page`? Asking without naming a page (`None`) is asking
    /// about the document rather than about one leaf of it, and every mark in
    /// it answers yes.
    pub fn on_page(&self, page: Option<usize>) -> bool {
        match (self.page, page) {
            (Some(mine), Some(shown)) => mine == shown,
            _ => true,
        }
    }

    /// Both axes at once — the question `draw`, `hit_test` and the marquee all
    /// ask, so neither of them can be forgotten in one place and asked in
    /// another.
    pub fn shows(&self, v: Viewing) -> bool {
        self.visible_at(v.now_us) && self.on_page(v.page)
    }
}

impl From<AnnotOp> for Annot {
    fn from(op: AnnotOp) -> Annot {
        Annot::always(op)
    }
}

/// The op is the thing; the span is a label on it. Dereferencing to the op is
/// what keeps `translate`, `rect`, `angle` and every other question about a
/// *shape* answerable without spelling out `.op` at each of a hundred call
/// sites — and `match`ing a variant still says `.op`, which is where the
/// distinction actually matters.
impl std::ops::Deref for Annot {
    type Target = AnnotOp;

    fn deref(&self) -> &AnnotOp {
        &self.op
    }
}

impl std::ops::DerefMut for Annot {
    fn deref_mut(&mut self) -> &mut AnnotOp {
        &mut self.op
    }
}

/// An answer typed into one of a document's own form fields (§6 M8).
///
/// **Beside the ops, not among them.** An annotation is a mark somebody made
/// *on* a document; a fill is an answer to a question the document asked, into
/// a hole its author left. They are stored the same way `page` and `shown` are
/// stored — as a second thing an [`EditDoc`] carries — and they meet nowhere
/// else: `crate::form` writes a fill into the field's own object and
/// `crate::pdfsave` paints an op into the page's content.
///
/// The field is named by `(page, index)` rather than by its name, for the
/// reason [`crate::form::Field`] gives: a radio group's buttons all share one
/// name, and the index in the page's annotation list is the only identity a
/// single widget has.
#[derive(Debug, Clone, PartialEq)]
pub struct Fill {
    pub page: usize,
    /// The widget's index in its page's annotation list.
    pub index: usize,
    pub value: FillValue,
}

/// What was answered. One variant per kind of question, so a checkbox cannot
/// be handed a string and a text field cannot be handed a boolean.
#[derive(Debug, Clone, PartialEq)]
pub enum FillValue {
    /// Typed into a text field. Newlines are kept — a multi-line field lays
    /// them out and a single-line one flattens them, which is what typing into
    /// either would have done.
    Text(String),
    /// A checkbox set or cleared, or a radio button pressed. `false` on a radio
    /// button is never written: see `crate::form::press`.
    Toggle(bool),
    /// A combo box, or a single-select list box, by the index of the option in
    /// the author's own list — two options may carry the same label, so the
    /// label is not a name.
    Choice(usize),
    /// A multi-select list box, by the indices of every option that is on. The
    /// one answer in a form that is a *set*: empty is an answer too — it is a
    /// list somebody cleared — which is why this is not `Choice` repeated.
    Choices(Vec<usize>),
}

impl Fill {
    /// The one-line form the toast and the tests read.
    pub fn describe(&self) -> String {
        match &self.value {
            FillValue::Text(t) => t.replace('\n', " "),
            FillValue::Toggle(true) => "on".into(),
            FillValue::Toggle(false) => "off".into(),
            FillValue::Choice(i) => format!("option {i}"),
            FillValue::Choices(list) if list.is_empty() => "nothing".into(),
            FillValue::Choices(list) => format!(
                "options {}",
                list.iter()
                    .map(usize::to_string)
                    .collect::<Vec<String>>()
                    .join(", ")
            ),
        }
    }
}

/// Everything an edit session holds for one document (§4.5).
///
/// The first three fields describe a *picture*; the last two describe a
/// *duration*, and a still simply never sets them. One document type covers
/// both because everything downstream — the undo stack, the dirty check, the
/// save worker — asks the same questions of an edit whatever it is an edit of.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EditDoc {
    pub annots: Vec<Annot>,
    /// Answers typed into the document's own form fields (§6 M8). Only a PDF
    /// ever has any; every other kind of file leaves it empty, exactly as it
    /// leaves `trim` and `cuts` empty.
    pub fills: Vec<Fill>,
    /// In display-oriented source pixels — the straightened grid's, once
    /// there is a straighten or a keystone, where it may overhang the grid
    /// itself as far as the corrected picture does. `None` = the whole
    /// picture, or with a straighten its frame.
    pub crop: Option<Rect>,
    /// The rotation and flips **the user asked for** (§6 M15), on top of
    /// whatever the file's own EXIF tag already said.
    ///
    /// The same eight-member group as the tag, for the reason
    /// [`Orientation::then`] gives: rotate-and-flip *is* the EXIF group, so this
    /// composes with the tag into one transform and every stage that already
    /// handled the tag — the drawn quad, the gesture map, the save's bake —
    /// handles this for free. [`Orientation::Normal`] is upright, and is what
    /// makes the whole feature cost nothing when nobody uses it.
    ///
    /// **It is the coordinate space, not a layer on top of it.** The annots and
    /// the crop above are in *this* grid — what is on screen — which is why
    /// applying a rotation rewrites them ([`EditDoc::reorient`]) rather than
    /// leaving them where they were.
    pub orient: Orientation,
    /// The free-angle turn on top of `orient`, in degrees, within
    /// ±[`STRAIGHTEN_MAX`]; positive is clockwise as seen on screen. Only a
    /// still ever sets it.
    ///
    /// Like `orient`, it is the coordinate space rather than a layer: the
    /// annots and the crop are in the **straightened** grid ([`Straighten`]),
    /// the crop sits anywhere inside the corrected picture's outline, and no
    /// crop at all means the frame.
    /// Unlike `orient` it does not rewrite the marks when it changes — the
    /// grid keeps its size and its center, so a mark stays where it was on the
    /// screen and turns with the picture under it — but it does carry the
    /// crop along ([`EditDoc::set_straighten`]).
    pub straighten: f64,
    /// The keystones on top of the straighten, ±[`KEYSTONE_MAX`] each in
    /// whole steps ([`Geometry`] has their senses). Only a still ever sets
    /// them. Part of the same coordinate space the straighten is: the crop
    /// sits in the outline they and it leave ([`EditDoc::set_geometry`]).
    pub keystone_v: f64,
    pub keystone_h: f64,
    pub grade: GradeParams,
    /// The vignette and pop — a still's two finishing controls, kept apart
    /// from `grade` because `GradeParams` is delightvideo's and a clip has no
    /// use for either. Only a still ever moves them; everything else leaves
    /// them at the identity, exactly as a still leaves `trim` empty.
    pub finish: Finish,
    /// In/out points in source microseconds (§6 M5's `i`/`o`). `None` = the
    /// whole clip. Stored as marked, not normalized: `crate::trim` sorts and
    /// clamps them against the real duration, which the document does not know.
    pub trim: Option<(i64, i64)>,
    /// Ranges removed from the middle (§6 M5's `X`), in source microseconds.
    pub cuts: Vec<(i64, i64)>,
    /// Audio gain, in decibels. `0.0` — the `Default` — is the source's own
    /// level, which is why the field is dB rather than a multiplier: the
    /// identity has to be the zero value or every `EditDoc::default()` in the
    /// app would have to know about it.
    pub gain_db: f32,
}

impl EditDoc {
    /// Nothing has been changed — the file on disk is already what is on
    /// screen, so there is nothing to warn about on the way out.
    pub fn is_clean(&self) -> bool {
        self.annots.is_empty()
            && self.fills.is_empty()
            && self.crop.is_none()
            && self.orient == Orientation::Normal
            && self.straighten == 0.0
            && self.keystone_v == 0.0
            && self.keystone_h == 0.0
            && self.grade.is_identity()
            && self.finish.is_identity()
            && self.trim.is_none()
            && self.cuts.is_empty()
            && self.gain_db == 0.0
    }

    /// Answer the field at `(page, index)`, replacing whatever was answered
    /// before. A field holds **one** answer: typing into the same box twice is
    /// correcting it, not two fills of it, and a list that grew a second entry
    /// would be a save that wrote both in an order nobody chose.
    pub fn set_fill(&mut self, page: usize, index: usize, value: FillValue) {
        match self
            .fills
            .iter_mut()
            .find(|f| f.page == page && f.index == index)
        {
            Some(existing) => existing.value = value,
            None => self.fills.push(Fill { page, index, value }),
        }
    }

    /// What has been answered for the field at `(page, index)`, if anything —
    /// what the app draws over the page while the answer is still unsaved.
    pub fn fill_for(&self, page: usize, index: usize) -> Option<&FillValue> {
        self.fills
            .iter()
            .find(|f| f.page == page && f.index == index)
            .map(|f| &f.value)
    }

    /// The same document with every annotation scaled about the origin by `k`
    /// — see [`AnnotOp::scale`] for the one caller and its reason.
    pub fn scaled(&self, k: f32) -> EditDoc {
        let mut out = self.clone();
        for annot in &mut out.annots {
            annot.op.scale(k);
        }
        if let Some(crop) = &mut out.crop {
            crop.x0 *= k;
            crop.x1 *= k;
            crop.y0 *= k;
            crop.y1 *= k;
        }
        out
    }

    /// Turn or flip the picture by `delta` (§6 M15), the marks going with it.
    ///
    /// `w`/`h` are the display size **before** the change — the grid the annots
    /// and the crop are in right now. Every mark is carried into the new grid,
    /// so a rotation turns the picture *and the arrow you drew on it* rather
    /// than sliding the arrow off the subject it was pointing at; that is also
    /// what keeps the crop rectangle over the same pixels it was over.
    ///
    /// The one thing that does not turn is **type**: a text annotation keeps its
    /// anchor and stays upright, because a label rotated 90° is a label nobody
    /// can read, and the reason to rotate a photograph of a receipt is to read
    /// what is on it.
    pub fn reorient(&mut self, delta: Orientation, w: f32, h: f32) {
        if delta == Orientation::Normal {
            return;
        }
        let map = Reorient::new(delta, w, h);
        self.orient = self.orient.then(delta);
        for annot in &mut self.annots {
            annot.op.reorient(&map);
        }
        if let Some(crop) = &mut self.crop {
            *crop = map.rect(*crop);
        }
        // The straighten rides through a quarter turn untouched — the turned
        // grid is the old one turned, and turns commute — and a mirror runs
        // it the other way. The outline turns with the grid (the keystones
        // below are carried so the corrected picture is the old one turned),
        // so the crop the map just carried is still on the picture, and the
        // frame's scale is the same either way.
        if delta.mirrored() && self.straighten != 0.0 {
            self.straighten = -self.straighten;
        }
        // The keystones turn with the grid. In the normalized coordinates the
        // turn or flip is an orthogonal `T` (a signed permutation), the new
        // map is `T·K·R·T⁻¹`, and that is again a keystone after a turn: the
        // projective row `g = (b, a)` becomes `T·g`. `b` runs against the
        // horizontal keystone and `a` with the vertical one, and the tangent
        // is odd, so `(−h, v)` goes through `T` as the row does — exactly,
        // since `T` is all ±1 and 0. `T` is read off the map itself, so it
        // cannot disagree with what the map does to the crop.
        if self.keystone_v != 0.0 || self.keystone_h != 0.0 {
            let (cx, cy) = (w.max(1.0) / 2.0, h.max(1.0) / 2.0);
            let o = map.point(Point::new(cx, cy));
            let axis = |p: Point| {
                let q = map.point(p);
                ((q.x - o.x).round() as f64, (q.y - o.y).round() as f64)
            };
            let (ex, ey) = (
                axis(Point::new(cx + 1.0, cy)),
                axis(Point::new(cx, cy + 1.0)),
            );
            let (gx, gy) = (-self.keystone_h, self.keystone_v);
            let (tx, ty) = (ex.0 * gx + ey.0 * gy, ex.1 * gx + ey.1 * gy);
            // `+ 0.0` so a negated zero is a zero.
            self.keystone_h = -tx + 0.0;
            self.keystone_v = ty + 0.0;
        }
    }

    /// The straighten and the keystones, as one value.
    pub fn geometry(&self) -> Geometry {
        Geometry {
            degrees: self.straighten,
            vertical: self.keystone_v,
            horizontal: self.keystone_h,
        }
    }

    /// The straightened grid for a display grid of `w × h` — see
    /// [`Straighten`].
    pub fn straightening(&self, w: f32, h: f32) -> Straighten {
        Straighten::of(self.geometry(), w, h)
    }

    /// Turn the picture to `degrees` ([`straighten_clamped`]) on a display
    /// grid of `w × h`, carrying the crop along ([`carry_crop`]): it keeps
    /// its center and its size where the turned picture still covers them,
    /// and shrinks or moves only as far as it has to, so it never points at a
    /// corner the turned picture leaves blank. No crop stays no crop — the
    /// frame at the new angle. The marks keep their coordinates, which is
    /// what makes them turn with the picture.
    pub fn set_straighten(&mut self, degrees: f64, w: f32, h: f32) {
        let g = Geometry {
            degrees,
            ..self.geometry()
        };
        self.set_geometry(g, w, h);
    }

    /// [`EditDoc::set_straighten`] for all three numbers at once: each held
    /// to its range ([`Geometry::clamped`]), and the crop carried from the
    /// picture they left to the picture they leave exactly as a change of
    /// angle alone carries it.
    pub fn set_geometry(&mut self, g: Geometry, w: f32, h: f32) {
        let next = g.clamped();
        if next == self.geometry() {
            return;
        }
        if let Some(crop) = self.crop {
            self.crop = carry_crop(crop, &self.straightening(w, h), &Straighten::of(next, w, h));
        }
        self.straighten = next.degrees;
        self.keystone_v = next.vertical;
        self.keystone_h = next.horizontal;
    }

    /// The gain as a linear multiplier — what a mixer wants, and what ffmpeg's
    /// `volume` filter takes when it is not given a `dB` suffix.
    pub fn gain_factor(&self) -> f32 {
        10.0f32.powf(self.gain_db / 20.0)
    }

    /// A one-line summary for the "unsaved edits" toast.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        match self.annots.len() {
            0 => {}
            1 => parts.push("1 annotation".to_string()),
            n => parts.push(format!("{n} annotations")),
        }
        match self.fills.len() {
            0 => {}
            1 => parts.push("1 field".to_string()),
            n => parts.push(format!("{n} fields")),
        }
        if self.crop.is_some() {
            parts.push("crop".to_string());
        }
        // Named the way the toolbar names it, and the way anybody would say it
        // out loud: a turn, a mirror, or both.
        match (self.orient.rotation_degrees(), self.orient.mirrored()) {
            (0, false) => {}
            (0, true) => parts.push("flip".to_string()),
            (deg, false) => parts.push(format!("{deg}° rotation")),
            (deg, true) => parts.push(format!("{deg}° rotation, flip")),
        }
        if self.straighten != 0.0 {
            parts.push(format!("{:+.1}° straighten", self.straighten));
        }
        if self.keystone_v != 0.0 {
            parts.push(format!("{:+} vertical keystone", self.keystone_v));
        }
        if self.keystone_h != 0.0 {
            parts.push(format!("{:+} horizontal keystone", self.keystone_h));
        }
        // The vignette and pop are rows of the grade panel, so they are the
        // grade as far as anybody reading the toast is concerned.
        if !self.grade.is_identity() || !self.finish.is_identity() {
            parts.push("grade".to_string());
        }
        if self.trim.is_some() {
            parts.push("trim".to_string());
        }
        match self.cuts.len() {
            0 => {}
            1 => parts.push("1 cut".to_string()),
            n => parts.push(format!("{n} cuts")),
        }
        if self.gain_db != 0.0 {
            parts.push(format!("{:+.1} dB", self.gain_db));
        }
        parts.join(", ")
    }

    /// The ops on screen at `now_us`, in drawing order. `None` — a document
    /// with no clock — is every one of them, which is what a still asks for.
    pub fn ops_at(&self, now_us: Option<i64>) -> Vec<&AnnotOp> {
        self.annots
            .iter()
            .filter(|a| a.visible_at(now_us))
            .map(|a| &a.op)
            .collect()
    }

    /// The ops on screen under `v`, in drawing order — the page-aware form of
    /// [`EditDoc::ops_at`], and what a paged document asks.
    pub fn ops_shown(&self, v: Viewing) -> Vec<&AnnotOp> {
        self.annots
            .iter()
            .filter(|a| a.shows(v))
            .map(|a| &a.op)
            .collect()
    }

    /// Every page that carries a mark, in ascending order. What the PDF save
    /// walks: a fifty-page document with two annotations on it is two pages of
    /// work, not fifty.
    pub fn annotated_pages(&self) -> Vec<usize> {
        let mut pages: Vec<usize> = self.annots.iter().filter_map(|a| a.page).collect();
        pages.sort_unstable();
        pages.dedup();
        pages
    }

    /// The stretches of the clip that carry at least one annotation, merged,
    /// each with how many marks fall inside it — what the transport strip's
    /// annotation lane is drawn from.
    ///
    /// Overlapping **and abutting** windows merge: `[0, 5)` and `[5, 10)` is
    /// ten unbroken seconds with something on screen, and drawing them as two
    /// touching segments would put a seam where the picture has none.
    /// Timeless annotations are not in it at all — a still has no timeline to
    /// mark, and a clip cannot make one.
    pub fn annot_ranges(&self) -> Vec<(Span, usize)> {
        let mut spans: Vec<Span> = self.annots.iter().filter_map(|a| a.shown).collect();
        spans.sort_by_key(|s| (s.start_us, s.end_us));
        let mut out: Vec<(Span, usize)> = Vec::new();
        for span in spans {
            match out.last_mut() {
                Some((run, n)) if span.start_us <= run.end_us => {
                    run.end_us = run.end_us.max(span.end_us);
                    *n += 1;
                }
                _ => out.push((span, 1)),
            }
        }
        out
    }

    /// The crop, or — when there is none — the frame of the `w × h` display
    /// grid, which is the whole picture unless it has been straightened. What
    /// a save writes, either way.
    pub fn crop_or_full(&self, w: u32, h: u32) -> Rect {
        self.crop
            .unwrap_or_else(|| self.straightening(w as f32, h as f32).frame())
    }
}

/// The snapshot undo stack (§4.5). Ops are small enough that copying the whole
/// document is cheaper than describing what changed, and a snapshot stack
/// cannot get the inverse of an operation wrong.
pub struct History {
    past: Vec<EditDoc>,
    future: Vec<EditDoc>,
}

/// Deep undo is pointless for a quick look and unbounded memory is never fine.
const HISTORY_LIMIT: usize = 64;

impl Default for History {
    fn default() -> History {
        History::new()
    }
}

impl History {
    pub fn new() -> History {
        History {
            past: Vec::new(),
            future: Vec::new(),
        }
    }

    /// Record the state *before* a change. Call this immediately before
    /// mutating the document, not after.
    pub fn checkpoint(&mut self, doc: &EditDoc) {
        if self.past.last() == Some(doc) {
            return;
        }
        self.past.push(doc.clone());
        if self.past.len() > HISTORY_LIMIT {
            self.past.remove(0);
        }
        // A new edit is a new branch: whatever was redoable is now history
        // that never happened.
        self.future.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }

    /// Step back, handing `current` to the redo stack.
    pub fn undo(&mut self, current: &EditDoc) -> Option<EditDoc> {
        let previous = self.past.pop()?;
        self.future.push(current.clone());
        Some(previous)
    }

    pub fn redo(&mut self, current: &EditDoc) -> Option<EditDoc> {
        let next = self.future.pop()?;
        self.past.push(current.clone());
        Some(next)
    }

    pub fn clear(&mut self) {
        self.past.clear();
        self.future.clear();
    }

    /// Every document undo or redo can go back to.
    pub fn snapshots(&self) -> impl Iterator<Item = &EditDoc> {
        self.past.iter().chain(&self.future)
    }

    /// The same, to change: what goes into all of them becomes a floor that
    /// no undo or redo takes away.
    pub fn snapshots_mut(&mut self) -> impl Iterator<Item = &mut EditDoc> {
        self.past.iter_mut().chain(&mut self.future)
    }
}

#[cfg(test)]
mod tests {
    /// §6 M11: a model's picture is *made* at export resolution, so the marks
    /// have to grow with it. Everything an op is made of scales — geometry,
    /// stroke width, type size and the mosaic's own cell — or a 4× export is
    /// the same picture with hairlines on it.
    #[test]
    fn scaling_a_document_grows_every_part_of_every_mark() {
        let mut doc = EditDoc {
            crop: Some(Rect::from_size(100.0, 50.0)),
            ..EditDoc::default()
        };
        let style = Style {
            color: PALETTE[0].1,
            width: 4.0,
        };
        doc.annots.push(Annot::always(AnnotOp::Arrow {
            from: Point { x: 10.0, y: 20.0 },
            to: Point { x: 30.0, y: 40.0 },
            style,
        }));
        doc.annots.push(Annot::always(AnnotOp::Rect {
            rect: Rect {
                x0: 1.0,
                y0: 2.0,
                x1: 3.0,
                y1: 4.0,
            },
            style,
            angle: 0.4,
        }));
        doc.annots.push(Annot::always(AnnotOp::Freehand {
            points: vec![Point { x: 5.0, y: 6.0 }, Point { x: 7.0, y: 8.0 }],
            style,
        }));
        doc.annots.push(Annot::always(AnnotOp::Text {
            at: Point { x: 9.0, y: 11.0 },
            text: "hi".into(),
            color: PALETTE[0].1,
            size: 18.0,
        }));
        doc.annots.push(Annot::always(AnnotOp::Pixelate {
            rect: Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0,
            },
            block: 12.0,
            angle: 0.0,
        }));

        let big = doc.scaled(2.0);
        match (&doc.annots[0].op, &big.annots[0].op) {
            (
                AnnotOp::Arrow { from, to, style },
                AnnotOp::Arrow {
                    from: f2,
                    to: t2,
                    style: s2,
                },
            ) => {
                assert_eq!((f2.x, f2.y), (from.x * 2.0, from.y * 2.0));
                assert_eq!((t2.x, t2.y), (to.x * 2.0, to.y * 2.0));
                assert_eq!(s2.width, style.width * 2.0);
                assert_eq!(s2.color, style.color, "color is not a length");
            }
            other => panic!("{other:?}"),
        }
        match &big.annots[1].op {
            AnnotOp::Rect { rect, style, angle } => {
                assert_eq!((rect.x0, rect.y0, rect.x1, rect.y1), (2.0, 4.0, 6.0, 8.0));
                assert_eq!(style.width, 8.0);
                assert_eq!(*angle, 0.4, "an angle is not a length either");
            }
            other => panic!("{other:?}"),
        }
        match &big.annots[2].op {
            AnnotOp::Freehand { points, style } => {
                assert_eq!((points[0].x, points[0].y), (10.0, 12.0));
                assert_eq!((points[1].x, points[1].y), (14.0, 16.0));
                assert_eq!(style.width, 8.0);
            }
            other => panic!("{other:?}"),
        }
        match &big.annots[3].op {
            AnnotOp::Text { at, size, text, .. } => {
                assert_eq!((at.x, at.y), (18.0, 22.0));
                assert_eq!(*size, 36.0);
                assert_eq!(text, "hi");
            }
            other => panic!("{other:?}"),
        }
        match &big.annots[4].op {
            // The mosaic's cell grows too: a redaction four times finer than
            // the one that was previewed is the direction that leaks.
            AnnotOp::Pixelate { rect, block, .. } => {
                assert_eq!((rect.x1, rect.y1), (20.0, 20.0));
                assert_eq!(*block, 24.0);
            }
            other => panic!("{other:?}"),
        }
        let crop = big.crop.expect("a crop");
        assert_eq!((crop.width(), crop.height()), (200.0, 100.0));
        // …and scaling by one is the identity, which is what a 1× export is.
        assert_eq!(doc.scaled(1.0), doc);
    }

    use super::*;

    fn style() -> Style {
        Style::default()
    }

    #[test]
    fn rect_from_corners_is_always_min_first() {
        let r = Rect::from_corners(Point::new(30.0, 40.0), Point::new(10.0, 5.0));
        assert_eq!(
            r,
            Rect {
                x0: 10.0,
                y0: 5.0,
                x1: 30.0,
                y1: 40.0
            }
        );
        assert_eq!(r.width(), 20.0);
        assert_eq!(r.height(), 35.0);
    }

    #[test]
    fn crop_pixels_are_clamped_and_never_empty() {
        // Off the left/top edge and past the right/bottom one.
        let r = Rect {
            x0: -20.0,
            y0: -5.0,
            x1: 500.0,
            y1: 500.0,
        };
        assert_eq!(r.to_pixels(100, 80), (0, 0, 100, 80));
        // A zero-area rect still selects one pixel rather than nothing.
        let r = Rect {
            x0: 10.4,
            y0: 10.4,
            x1: 10.4,
            y1: 10.4,
        };
        let (x, y, w, h) = r.to_pixels(100, 80);
        assert_eq!((x, y), (10, 10));
        assert!(w >= 1 && h >= 1);
        // An ordinary crop rounds to the nearest pixel.
        let r = Rect {
            x0: 10.4,
            y0: 20.6,
            x1: 60.4,
            y1: 70.6,
        };
        assert_eq!(r.to_pixels(100, 80), (10, 21, 50, 50));
        // An image claiming no pixels at all is one pixel, not a panic on the
        // way to a save — the answer has to be *some* rectangle whatever it is
        // handed.
        assert_eq!(Rect::default().to_pixels(0, 0), (0, 0, 1, 1));
        assert_eq!(Rect::from_size(0.0, 0.0).to_pixels(100, 0), (0, 0, 1, 1));
    }

    #[test]
    fn clamping_a_rect_keeps_it_inside() {
        let bounds = Rect::from_size(100.0, 100.0);
        let r = Rect {
            x0: -10.0,
            y0: 50.0,
            x1: 140.0,
            y1: 90.0,
        }
        .clamped_to(bounds);
        assert_eq!(
            r,
            Rect {
                x0: 0.0,
                y0: 50.0,
                x1: 100.0,
                y1: 90.0
            }
        );
    }

    #[test]
    fn arrow_head_points_at_the_target_and_is_symmetric() {
        let g = arrow_geometry(Point::new(0.0, 0.0), Point::new(100.0, 0.0), 4.0);
        assert_eq!(g.head[0], Point::new(100.0, 0.0));
        // The two base corners straddle the axis symmetrically.
        assert!((g.head[1].y + g.head[2].y).abs() < 1e-4);
        assert!((g.head[1].x - g.head[2].x).abs() < 1e-4);
        // The shaft stops short of the tip, inside the head.
        assert!(g.shaft_end.x < 100.0 && g.shaft_end.x > g.head[1].x - 1.0);
    }

    /// A very short arrow must not grow a head longer than itself.
    #[test]
    fn arrow_head_never_exceeds_half_the_arrow() {
        let g = arrow_geometry(Point::new(0.0, 0.0), Point::new(8.0, 0.0), 30.0);
        assert!(g.head[1].x >= 4.0 - 1e-3, "{:?}", g.head);
    }

    #[test]
    fn degenerate_ops_are_recognized() {
        let tiny = Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 1.0,
            y1: 1.0,
        };
        assert!(AnnotOp::Rect {
            rect: tiny,
            style: style(),
            angle: 0.0
        }
        .is_degenerate());
        assert!(AnnotOp::Freehand {
            points: vec![Point::default()],
            style: style()
        }
        .is_degenerate());
        assert!(AnnotOp::Text {
            at: Point::default(),
            text: "  ".into(),
            color: PALETTE[0].1,
            size: 20.0,
        }
        .is_degenerate());
        let real = Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 40.0,
            y1: 30.0,
        };
        assert!(!AnnotOp::Ellipse {
            rect: real,
            style: style(),
            angle: 0.0
        }
        .is_degenerate());
    }

    /// Every op moves as one piece, whatever it is made of — that is what
    /// makes an annotation something you can pick up after you drew it.
    #[test]
    fn translating_an_op_moves_every_point_of_it() {
        let r = Rect {
            x0: 10.0,
            y0: 20.0,
            x1: 40.0,
            y1: 60.0,
        };
        let mut ops = vec![
            AnnotOp::Arrow {
                from: Point::new(0.0, 0.0),
                to: Point::new(10.0, 5.0),
                style: style(),
            },
            AnnotOp::Rect {
                rect: r,
                style: style(),
                angle: 0.0,
            },
            AnnotOp::Ellipse {
                rect: r,
                style: style(),
                angle: 0.0,
            },
            AnnotOp::Highlight {
                rect: r,
                color: PALETTE[0].1,
                angle: 0.0,
            },
            AnnotOp::Pixelate {
                rect: r,
                block: 8.0,
                angle: 0.0,
            },
            AnnotOp::Freehand {
                points: vec![Point::new(1.0, 2.0), Point::new(3.0, 4.0)],
                style: style(),
            },
            AnnotOp::Text {
                at: Point::new(5.0, 6.0),
                text: "hi".into(),
                color: PALETTE[0].1,
                size: 20.0,
            },
        ];
        for op in &mut ops {
            let before = op.clone();
            op.translate(7.0, -3.0);
            assert_ne!(*op, before, "{} did not move", op.label());
            // …and back again, exactly: a move is reversible arithmetic, not a
            // rebuild that rounds.
            op.translate(-7.0, 3.0);
            assert_eq!(*op, before, "{} did not come back", op.label());
        }
    }

    /// The window a mark gets is the playhead plus the setting, clipped to the
    /// clip — and never clipped away to nothing, however near the end it lands.
    #[test]
    fn a_span_starts_at_the_playhead_and_is_clamped_to_the_clip() {
        let end = 10_000_000;
        let s = Span::at(2_000_000, 5_000_000, end);
        assert_eq!((s.start_us, s.end_us), (2_000_000, 7_000_000));
        assert_eq!(s.duration_us(), 5_000_000);
        // Two seconds from the end, a five-second window is a two-second one.
        let s = Span::at(8_000_000, 5_000_000, end);
        assert_eq!((s.start_us, s.end_us), (8_000_000, end));
        // …and on the very last frame it is the minimum rather than empty: an
        // annotation you cannot see is one you cannot delete either.
        let s = Span::at(end, 5_000_000, end);
        assert_eq!(s.start_us, end);
        assert_eq!(s.duration_us(), ANNOT_DURATION_MIN_US);
        // A negative playhead cannot exist, and a duration off either end of
        // the slider is held to it.
        assert_eq!(Span::at(-5, 5_000_000, end).start_us, 0);
        assert_eq!(Span::at(0, 1, end).duration_us(), ANNOT_DURATION_MIN_US);
        assert_eq!(
            Span::at(0, 999_000_000, 999_000_000).duration_us(),
            ANNOT_DURATION_MAX_US
        );
    }

    /// Half-open: the frame a window starts on is inside it, the frame it ends
    /// on is not — so two windows that abut do not both claim the join.
    #[test]
    fn a_span_covers_its_start_and_not_its_end() {
        let s = Span {
            start_us: 1_000_000,
            end_us: 3_000_000,
        };
        assert!(!s.covers(999_999));
        assert!(s.covers(1_000_000));
        assert!(s.covers(2_999_999));
        assert!(!s.covers(3_000_000));
    }

    /// `shown: None` is the identity — a still's annotations are on every frame
    /// there is, which is what keeps every image path untouched by time.
    #[test]
    fn a_timeless_annotation_is_visible_whenever_it_is_asked() {
        let op = AnnotOp::Rect {
            rect: Rect::from_size(10.0, 10.0),
            style: style(),
            angle: 0.0,
        };
        let timeless = Annot::always(op.clone());
        assert!(timeless.visible_at(None));
        assert!(timeless.visible_at(Some(0)));
        assert!(timeless.visible_at(Some(999_000_000)));
        // …and a timed one on a document with no clock is shown rather than
        // hidden: nothing that reaches that path has a moment to compare with.
        let timed = Annot::timed(op, Span::at(1_000_000, 2_000_000, 60_000_000));
        assert!(timed.visible_at(None));
        assert!(!timed.visible_at(Some(500_000)));
        assert!(timed.visible_at(Some(1_500_000)));
        assert!(!timed.visible_at(Some(3_500_000)));
        // The op is reachable through the wrapper without spelling it out.
        assert_eq!(timed.label(), "box");
    }

    /// `ops_at` is what both the preview and the bake ask, and it hands back
    /// the ops in drawing order with the ones that are not on yet — or not on
    /// any more — left out.
    #[test]
    fn ops_at_picks_the_annotations_the_playhead_is_inside() {
        let rect = |x: f32| AnnotOp::Rect {
            rect: Rect {
                x0: x,
                y0: 0.0,
                x1: x + 10.0,
                y1: 10.0,
            },
            style: style(),
            angle: 0.0,
        };
        let doc = EditDoc {
            annots: vec![
                Annot::timed(
                    rect(0.0),
                    Span {
                        start_us: 0,
                        end_us: 2_000_000,
                    },
                ),
                Annot::timed(
                    rect(100.0),
                    Span {
                        start_us: 1_000_000,
                        end_us: 5_000_000,
                    },
                ),
                Annot::timed(
                    rect(200.0),
                    Span {
                        start_us: 9_000_000,
                        end_us: 12_000_000,
                    },
                ),
            ],
            ..Default::default()
        };
        let first = |t| {
            doc.ops_at(Some(t))
                .first()
                .and_then(|op| op.rect())
                .map(|r| r.x0)
        };
        assert_eq!(doc.ops_at(Some(500_000)).len(), 1);
        assert_eq!(first(500_000), Some(0.0));
        assert_eq!(doc.ops_at(Some(1_500_000)).len(), 2);
        assert_eq!(first(1_500_000), Some(0.0)); // drawing order, not time order
        assert_eq!(doc.ops_at(Some(3_000_000)).len(), 1);
        assert_eq!(first(3_000_000), Some(100.0));
        assert!(doc.ops_at(Some(6_000_000)).is_empty());
        assert_eq!(first(10_000_000), Some(200.0));
        // No clock at all is every one of them — what a still asks.
        assert_eq!(doc.ops_at(None).len(), 3);
    }

    /// The second axis, which is the first one's shape exactly: a mark that
    /// names a page is on that page and nowhere else, one that names none is
    /// on the whole document, and asking without naming a page is asking about
    /// the document.
    #[test]
    fn a_paged_annotation_belongs_to_its_own_page() {
        let op = AnnotOp::Rect {
            rect: Rect::from_size(10.0, 10.0),
            style: style(),
            angle: 0.0,
        };
        let third = Annot::paged(op.clone(), 2);
        assert!(third.on_page(Some(2)));
        assert!(!third.on_page(Some(0)));
        assert!(third.on_page(None), "the document holds it wherever it is");
        assert!(third.shown.is_none(), "a page has no clock to be on");

        let unpaged = Annot::always(op);
        for page in [None, Some(0), Some(99)] {
            assert!(unpaged.on_page(page), "{page:?}");
        }
        // Both axes at once, through the one question everything else asks.
        assert!(third.shows(Viewing::on_page(2)));
        assert!(!third.shows(Viewing::on_page(1)));
        assert!(third.shows(Viewing::ALL));
        assert_eq!(Viewing::default(), Viewing::ALL);
        assert_eq!(Viewing::at(7).now_us, Some(7));
    }

    /// What the PDF save walks — the pages that actually carry something, once
    /// each and in order.
    #[test]
    fn a_document_lists_the_pages_it_has_marks_on() {
        let op = || AnnotOp::Rect {
            rect: Rect::from_size(10.0, 10.0),
            style: style(),
            angle: 0.0,
        };
        let doc = EditDoc {
            annots: vec![
                Annot::paged(op(), 2),
                Annot::paged(op(), 0),
                Annot::paged(op(), 2),
                Annot::always(op()),
            ],
            ..Default::default()
        };
        assert_eq!(doc.annotated_pages(), vec![0, 2]);
        assert_eq!(doc.ops_shown(Viewing::on_page(2)).len(), 3);
        assert_eq!(doc.ops_shown(Viewing::on_page(1)).len(), 1);
        assert_eq!(doc.ops_shown(Viewing::ALL).len(), 4);
        assert!(EditDoc::default().annotated_pages().is_empty());
    }

    /// The transport lane's arithmetic: overlapping and abutting windows are
    /// one stretch, and the count is how many marks are inside it.
    #[test]
    fn annotation_ranges_merge_and_carry_their_count() {
        let op = || AnnotOp::Rect {
            rect: Rect::from_size(10.0, 10.0),
            style: style(),
            angle: 0.0,
        };
        let timed = |a, b| {
            Annot::timed(
                op(),
                Span {
                    start_us: a,
                    end_us: b,
                },
            )
        };
        let ranges = |annots: Vec<Annot>| -> Vec<(i64, i64, usize)> {
            EditDoc {
                annots,
                ..Default::default()
            }
            .annot_ranges()
            .into_iter()
            .map(|(s, n)| (s.start_us, s.end_us, n))
            .collect()
        };

        assert!(ranges(Vec::new()).is_empty());
        assert_eq!(ranges(vec![timed(0, 5)]), vec![(0, 5, 1)]);
        // Overlapping.
        assert_eq!(ranges(vec![timed(0, 5), timed(3, 9)]), vec![(0, 9, 2)]);
        // Abutting — half-open, so this is one unbroken stretch of picture.
        assert_eq!(ranges(vec![timed(0, 5), timed(5, 9)]), vec![(0, 9, 2)]);
        // Apart.
        assert_eq!(
            ranges(vec![timed(0, 5), timed(6, 9)]),
            vec![(0, 5, 1), (6, 9, 1)]
        );
        // Out of order in the document is in order on the timeline.
        assert_eq!(
            ranges(vec![timed(20, 25), timed(0, 5)]),
            vec![(0, 5, 1), (20, 25, 1)]
        );
        // One that swallows another whole does not shorten the run.
        assert_eq!(
            ranges(vec![timed(0, 30), timed(5, 9), timed(6, 8)]),
            vec![(0, 30, 3)]
        );
        // A still's timeless marks have no timeline to be on.
        assert!(ranges(vec![Annot::always(op()), Annot::always(op())]).is_empty());
        // …and a document holding both only reports the timed ones.
        assert_eq!(
            ranges(vec![Annot::always(op()), timed(2, 4)]),
            vec![(2, 4, 1)]
        );
    }

    #[test]
    fn a_fresh_document_is_clean() {
        let mut doc = EditDoc::default();
        assert!(doc.is_clean());
        doc.grade.exposure = 0.5;
        assert!(!doc.is_clean());
        assert_eq!(doc.summary(), "grade");
        // A vignette alone is an edit too, and the toast calls it the grade it
        // sits in the panel of.
        let mut finished = EditDoc::default();
        finished.finish.vignette = -0.4;
        assert!(!finished.is_clean());
        assert_eq!(finished.summary(), "grade");
        // So is one band of the mixer, or the detail moved off its default.
        let mut mixed = EditDoc::default();
        mixed.finish.mixer.bands[3].sat = 0.2;
        assert!(!mixed.is_clean());
        assert_eq!(mixed.summary(), "grade");
        let mut sharper = EditDoc::default();
        sharper.finish.sharpen = 0.5;
        assert!(!sharper.is_clean());
        assert_eq!(sharper.summary(), "grade");
        doc.crop = Some(Rect::from_size(10.0, 10.0));
        doc.annots.push(
            AnnotOp::Rect {
                rect: Rect::from_size(10.0, 10.0),
                style: style(),
                angle: 0.0,
            }
            .into(),
        );
        assert_eq!(doc.summary(), "1 annotation, crop, grade");
    }

    /// A form fill is an edit like any other: it makes the document dirty, the
    /// navigation guard counts it, and answering the same field twice is one
    /// answer rather than two (§6 M8).
    #[test]
    fn a_filled_field_is_an_unsaved_edit() {
        let mut doc = EditDoc::default();
        doc.set_fill(0, 3, FillValue::Text("Brian".into()));
        assert!(!doc.is_clean());
        assert_eq!(doc.summary(), "1 field");
        assert_eq!(
            doc.fill_for(0, 3),
            Some(&FillValue::Text("Brian".into())),
            "the answer is not where it was put"
        );
        // Correcting one is not a second answer to it.
        doc.set_fill(0, 3, FillValue::Text("Brian S".into()));
        assert_eq!(doc.fills.len(), 1);
        assert_eq!(doc.fill_for(0, 3), Some(&FillValue::Text("Brian S".into())));
        // The same index on another page is another field entirely — the page
        // is half of a field's identity.
        doc.set_fill(1, 3, FillValue::Toggle(true));
        assert_eq!(doc.fills.len(), 2);
        assert_eq!(doc.summary(), "2 fields");
        assert_eq!(doc.fill_for(2, 3), None);
        assert_eq!(doc.fills[1].describe(), "on");
        // …and it says so alongside everything else an edit can be.
        doc.crop = Some(Rect::from_size(10.0, 10.0));
        assert_eq!(doc.summary(), "2 fields, crop");
        // A list box's answer is a set, and an *empty* set is an answer too —
        // it is a list somebody cleared, which is why it is still one fill.
        doc.set_fill(0, 6, FillValue::Choices(vec![0, 2]));
        assert_eq!(doc.fills[2].describe(), "options 0, 2");
        doc.set_fill(0, 6, FillValue::Choices(Vec::new()));
        assert_eq!(doc.fills.len(), 3);
        assert_eq!(doc.fills[2].describe(), "nothing");
    }

    #[test]
    fn undo_and_redo_walk_the_snapshot_stack() {
        let mut history = History::new();
        let mut doc = EditDoc::default();
        assert!(!history.can_undo());

        history.checkpoint(&doc);
        doc.annots.push(
            AnnotOp::Rect {
                rect: Rect::from_size(10.0, 10.0),
                style: style(),
                angle: 0.0,
            }
            .into(),
        );
        history.checkpoint(&doc);
        doc.grade.exposure = 1.0;

        let back = history.undo(&doc).expect("undo");
        assert_eq!(back.annots.len(), 1);
        assert!(back.grade.is_identity());
        let back2 = history.undo(&back).expect("undo");
        assert!(back2.is_clean());
        assert!(!history.can_undo());

        let forward = history.redo(&back2).expect("redo");
        assert_eq!(forward.annots.len(), 1);
        let forward2 = history.redo(&forward).expect("redo");
        assert_eq!(forward2.grade.exposure, 1.0);
        assert!(!history.can_redo());
    }

    /// A new edit after an undo throws the redo branch away — the rule every
    /// editor has, and the one a snapshot stack makes trivial to get right.
    #[test]
    fn a_new_edit_clears_the_redo_branch() {
        let mut history = History::new();
        let mut doc = EditDoc::default();
        history.checkpoint(&doc);
        doc.grade.exposure = 1.0;
        let doc = history.undo(&doc).expect("undo");
        assert!(history.can_redo());
        let mut doc = doc;
        history.checkpoint(&doc);
        doc.grade.contrast = 1.2;
        assert!(!history.can_redo());
    }

    #[test]
    fn the_history_is_bounded() {
        let mut history = History::new();
        let mut doc = EditDoc::default();
        for i in 0..(HISTORY_LIMIT + 20) {
            history.checkpoint(&doc);
            doc.grade.exposure = i as f64 / 100.0;
        }
        assert_eq!(history.past.len(), HISTORY_LIMIT);
    }

    /// The point of the whole preset: two pictures of the same shape get the
    /// same *visual* stroke however many pixels they are made of.
    #[test]
    fn a_size_is_a_fraction_of_the_frame_not_of_the_resolution() {
        let hd = StrokeSize::Medium.width_for(1920.0, 1080.0);
        let uhd = StrokeSize::Medium.width_for(3840.0, 2160.0);
        assert!((uhd / hd - 2.0).abs() < 1e-3, "{hd} vs {uhd}");
        // …and the same picture at the same size gets a bigger stroke for a
        // bigger preset, in order.
        let small = StrokeSize::Small.width_for(1920.0, 1080.0);
        let large = StrokeSize::Large.width_for(1920.0, 1080.0);
        assert!(small < hd && hd < large, "{small} {hd} {large}");
        // Medium on 1080p is the width `Style::default` carries.
        assert!((hd - WIDTH_DEFAULT).abs() < 0.5, "{hd}");
        // A tiny picture still gets a stroke you can see, and an enormous one
        // does not get one you cannot draw with.
        assert!(StrokeSize::Small.width_for(16.0, 16.0) >= WIDTH_MIN);
        assert!(StrokeSize::Large.width_for(60000.0, 40000.0) <= WIDTH_MAX);
    }

    #[test]
    fn stepping_the_size_saturates_at_both_ends() {
        assert_eq!(StrokeSize::Medium.step(-1), StrokeSize::Small);
        assert_eq!(StrokeSize::Small.step(-1), StrokeSize::Small);
        assert_eq!(StrokeSize::Medium.step(1), StrokeSize::Large);
        assert_eq!(StrokeSize::Large.step(1), StrokeSize::Large);
        assert_eq!(StrokeSize::default(), StrokeSize::Medium);
    }

    #[test]
    fn the_palette_is_nine_named_swatches() {
        assert_eq!(PALETTE.len(), 9);
        let mut names: Vec<&str> = PALETTE.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 9);
        for (name, c) in PALETTE {
            assert_eq!(c[3], 255, "{name} is not opaque");
        }
    }

    /// §6 M15: a rotation carries the marks with it. The arrow that pointed at
    /// the top-left corner of the picture has to point at the corner it *is*
    /// after the turn, not at the pixels that used to be there.
    #[test]
    fn a_rotation_carries_every_mark_into_the_new_grid() {
        let style = Style {
            color: PALETTE[0].1,
            width: 4.0,
        };
        let mut doc = EditDoc {
            crop: Some(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 40.0,
                y1: 25.0,
            }),
            ..EditDoc::default()
        };
        doc.annots.push(Annot::always(AnnotOp::Arrow {
            from: Point::new(0.0, 0.0),
            to: Point::new(200.0, 100.0),
            style,
        }));
        doc.annots.push(Annot::always(AnnotOp::Text {
            at: Point::new(0.0, 100.0),
            text: "corner".into(),
            color: PALETTE[0].1,
            size: 12.0,
        }));
        // A quarter turn clockwise of a 200×100 picture: the grid becomes
        // 100×200, the top-left corner goes to the top-right, and the
        // bottom-left corner becomes the top-left.
        doc.reorient(Orientation::Rotate90, 200.0, 100.0);
        assert_eq!(doc.orient, Orientation::Rotate90);
        let AnnotOp::Arrow { from, to, .. } = &doc.annots[0].op else {
            panic!("not an arrow");
        };
        assert_eq!(*from, Point::new(100.0, 0.0));
        assert_eq!(*to, Point::new(0.0, 200.0));
        let AnnotOp::Text { at, size, .. } = &doc.annots[1].op else {
            panic!("not text");
        };
        assert_eq!(*at, Point::new(0.0, 0.0));
        // Type does not grow or shrink on a turn — no length does.
        assert_eq!(*size, 12.0);
        // The crop is still min-first, and still over the same pixels: the
        // 40×25 box in the corner is a 25×40 box in the corner it turned into.
        let crop = doc.crop.expect("crop");
        assert_eq!(
            (crop.x0, crop.y0, crop.x1, crop.y1),
            (75.0, 0.0, 100.0, 40.0)
        );
    }

    /// Four turns is no turn, and the marks have to come back to exactly where
    /// they started — `r r r r` is a keystroke anybody will try.
    #[test]
    fn four_quarter_turns_put_every_mark_back() {
        let style = Style {
            color: PALETTE[4].1,
            width: 3.0,
        };
        let mut doc = EditDoc::default();
        doc.annots.push(Annot::always(AnnotOp::Rect {
            rect: Rect {
                x0: 13.0,
                y0: 29.0,
                x1: 91.0,
                y1: 47.0,
            },
            style,
            angle: 0.0,
        }));
        doc.crop = Some(Rect {
            x0: 5.0,
            y0: 7.0,
            x1: 300.0,
            y1: 150.0,
        });
        let before = doc.clone();
        let (mut w, mut h) = (320.0f32, 200.0f32);
        for _ in 0..4 {
            doc.reorient(Orientation::Rotate90, w, h);
            (w, h) = (h, w);
        }
        assert_eq!(doc.orient, Orientation::Normal);
        // To within the rounding four divisions and four multiplications cost:
        // the map is exact in the *grid*, not in f32.
        let AnnotOp::Rect { rect, angle, .. } = &doc.annots[0].op else {
            panic!("not a box");
        };
        let AnnotOp::Rect { rect: was, .. } = &before.annots[0].op else {
            panic!("not a box");
        };
        for (got, want) in [
            (rect.x0, was.x0),
            (rect.y0, was.y0),
            (rect.x1, was.x1),
            (rect.y1, was.y1),
        ] {
            assert!((got - want).abs() < 0.01, "{got} vs {want}");
        }
        assert!(angle.abs() < 1e-4, "four turns left the box at {angle} rad");
        let (crop, was) = (doc.crop.expect("crop"), before.crop.expect("crop"));
        assert!((crop.x0 - was.x0).abs() < 0.01 && (crop.y1 - was.y1).abs() < 0.01);
    }

    /// A flip twice is a flip undone, and a flip of a rotation is one member of
    /// the group rather than two transforms stacked up.
    #[test]
    fn flipping_twice_is_the_identity_and_composes_with_a_turn() {
        let mut doc = EditDoc::default();
        doc.reorient(Orientation::FlipH, 100.0, 50.0);
        assert_eq!(doc.orient, Orientation::FlipH);
        assert!(!doc.is_clean());
        doc.reorient(Orientation::FlipH, 100.0, 50.0);
        assert_eq!(doc.orient, Orientation::Normal);
        assert!(
            doc.is_clean(),
            "a flip and its undo is not a clean document"
        );
        doc.reorient(Orientation::Rotate90, 100.0, 50.0);
        doc.reorient(Orientation::FlipH, 50.0, 100.0);
        assert_eq!(doc.orient, Orientation::Rotate90.then(Orientation::FlipH));
        assert!(doc.orient.mirrored() && doc.orient.swaps_axes());
    }

    /// The unsaved-edits toast has to mention it, or a rotation is an edit the
    /// navigation guard warns about without saying what it is.
    #[test]
    fn a_rotation_is_named_in_the_summary() {
        let mut doc = EditDoc::default();
        doc.reorient(Orientation::Rotate90, 10.0, 10.0);
        assert_eq!(doc.summary(), "90° rotation");
        doc.reorient(Orientation::FlipH, 10.0, 10.0);
        assert!(doc.summary().contains("flip"), "{}", doc.summary());
    }

    // ── Straighten ──────────────────────────────────────────────────────────

    fn close(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    /// The frame is the closed form — `min(w / (w·c + h·s), h / (w·s + h·c))`
    /// of the grid, centered — for either aspect and either sign, and exactly
    /// the whole grid at zero.
    #[test]
    fn the_frame_is_the_largest_same_aspect_rectangle_inside_the_turn() {
        for (w, h) in [
            (6000.0f32, 4000.0f32),
            (4000.0, 6000.0),
            (500.0, 500.0),
            (1920.0, 300.0),
        ] {
            assert_eq!(Straighten::new(0.0, w, h).frame(), Rect::from_size(w, h));
            for deg in [0.1f64, 3.0, -7.5, 20.0, 45.0, -45.0] {
                let t = Straighten::new(deg, w, h);
                let (s, c) = deg.abs().to_radians().sin_cos();
                let (wd, hd) = (w as f64, h as f64);
                let want = (wd / (wd * c + hd * s)).min(hd / (wd * s + hd * c));
                assert!((t.scale() - want).abs() < 1e-9, "{w}×{h} at {deg}°");
                let f = t.frame();
                assert!(close(f.width(), (wd * want) as f32, 0.01));
                assert!(close(f.height(), (hd * want) as f32, 0.01));
                assert!(close(f.center().x, w / 2.0, 0.01) && close(f.center().y, h / 2.0, 0.01));
                // Inside the turned picture: every corner of the frame, taken
                // back to the display grid, is on the picture.
                for p in [
                    Point::new(f.x0, f.y0),
                    Point::new(f.x1, f.y0),
                    Point::new(f.x1, f.y1),
                    Point::new(f.x0, f.y1),
                ] {
                    let d = t.to_display(p);
                    let slack = 0.01;
                    assert!(
                        d.x >= -slack && d.y >= -slack && d.x <= w + slack && d.y <= h + slack,
                        "{w}×{h} at {deg}°: {p:?} shows {d:?}"
                    );
                }
            }
        }
    }

    /// The two maps are each other's inverse, at any angle; and positive is
    /// clockwise on screen: the top-right of the picture moves down.
    #[test]
    fn the_straightened_grid_and_the_display_grid_map_both_ways() {
        for deg in [0.0, 1.3, -7.5, 45.0, -33.3] {
            let t = Straighten::new(deg, 600.0, 400.0);
            for p in [
                Point::new(0.0, 0.0),
                Point::new(600.0, 400.0),
                Point::new(123.4, 321.0),
            ] {
                let back = t.to_display(t.to_straight(p));
                assert!(
                    close(back.x, p.x, 1e-3) && close(back.y, p.y, 1e-3),
                    "{deg}: {p:?}"
                );
            }
        }
        let t = Straighten::new(10.0, 600.0, 400.0);
        let corner = t.to_straight(Point::new(600.0, 0.0));
        assert!(
            corner.y > 0.0,
            "a clockwise turn lifts the top-right corner: {corner:?}"
        );
        assert_eq!(
            t.to_straight(Point::new(300.0, 200.0)),
            Point::new(300.0, 200.0)
        );
    }

    /// A crop the turned picture still covers is left exactly where it was,
    /// at every angle, and is exactly where it was when the angle comes back.
    /// One it no longer covers shrinks about its own center at its own aspect
    /// until it is covered. Marks keep their coordinates.
    #[test]
    fn a_crop_keeps_its_center_and_size_across_an_angle_change() {
        let (w, h) = (600.0f32, 400.0f32);
        let crop = Rect {
            x0: 200.0,
            y0: 140.0,
            x1: 400.0,
            y1: 260.0,
        };
        let arrow = AnnotOp::Arrow {
            from: Point::new(10.0, 20.0),
            to: Point::new(300.0, 200.0),
            style: Style::default(),
        };
        let mut doc = EditDoc {
            crop: Some(crop),
            annots: vec![Annot::always(arrow.clone())],
            ..EditDoc::default()
        };
        for deg in [5.0, -12.3, 45.0] {
            doc.set_straighten(deg, w, h);
            assert_eq!(doc.straighten, deg);
            assert_eq!(
                doc.crop,
                Some(crop),
                "{deg}°: still on the picture, so untouched"
            );
        }
        assert_eq!(doc.annots[0].op, arrow, "a mark is not moved by an angle");
        doc.set_straighten(0.0, w, h);
        assert_eq!(doc.crop, Some(crop));

        // Up in the corner, a turn takes the corner away from under it.
        let corner = Rect {
            x0: 60.0,
            y0: 40.0,
            x1: 360.0,
            y1: 240.0,
        };
        let mut doc = EditDoc {
            crop: Some(corner),
            ..EditDoc::default()
        };
        doc.set_straighten(-12.3, w, h);
        let c = doc.crop.expect("still a crop");
        assert!(doc.straightening(w, h).outline().holds(c), "{c:?}");
        assert!(
            close(c.center().x, corner.center().x, 1e-3)
                && close(c.center().y, corner.center().y, 1e-3)
        );
        assert!(
            close(c.width() / c.height(), 1.5, 1e-3),
            "its aspect: {c:?}"
        );
        assert!(c.width() < corner.width());
        // …and the largest such: a hair bigger is off the picture.
        let grown = Rect {
            x0: c.x0 - 0.5,
            y0: c.y0 - 0.5 / 1.5,
            x1: c.x1 + 0.5,
            y1: c.y1 + 0.5 / 1.5,
        };
        assert!(!doc.straightening(w, h).outline().holds(grown));
    }

    /// The outline is the source's own rectangle, warped: a rectangle it
    /// holds shows picture at every point of its border, one it does not has
    /// a corner off the source; and the rows it covers say the same thing.
    #[test]
    fn the_outline_holds_exactly_the_rectangles_that_show_only_picture() {
        let (w, h) = (600.0f32, 400.0f32);
        for degrees in [0.0, 3.0, -12.5, 45.0] {
            for vertical in [0.0, 60.0, -100.0] {
                for horizontal in [0.0, -30.0, 100.0] {
                    let g = Geometry {
                        degrees,
                        vertical,
                        horizontal,
                    };
                    let t = Straighten::of(g, w, h);
                    let o = t.outline();
                    let on = |x: f32, y: f32, slack: f64| {
                        let (dx, dy) = t.to_display_f64(x as f64, y as f64);
                        dx >= -slack
                            && dy >= -slack
                            && dx <= w as f64 + slack
                            && dy <= h as f64 + slack
                    };
                    let b = o.bounds();
                    let (mut held, mut refused) = (0, 0);
                    for i in 0..9 {
                        for j in 0..9 {
                            for (sw, sh) in [(0.15f32, 0.2f32), (0.4, 0.25), (0.6, 0.5)] {
                                // Off the tenths, so no side lands exactly on
                                // a corner of the outline, where either answer
                                // is the right one.
                                let x0 = b.x0 + b.width() * (i as f32 + 0.37) / 10.0;
                                let y0 = b.y0 + b.height() * (j as f32 + 0.29) / 10.0;
                                let r = Rect {
                                    x0,
                                    y0,
                                    x1: x0 + b.width() * sw,
                                    y1: y0 + b.height() * sh,
                                };
                                let corners =
                                    [(r.x0, r.y0), (r.x1, r.y0), (r.x1, r.y1), (r.x0, r.y1)];
                                // The rows: the same answer, read as spans.
                                let spans = o
                                    .span_x(r.y0 as f64)
                                    .zip(o.span_x(r.y1 as f64))
                                    .is_some_and(|(a, c)| {
                                        a.0.max(c.0) <= r.x0 as f64 && r.x1 as f64 <= a.1.min(c.1)
                                    });
                                assert_eq!(o.holds(r), spans, "{g:?} {r:?}");
                                if o.holds(r) {
                                    held += 1;
                                    for k in 0..=32 {
                                        let f = k as f32 / 32.0;
                                        for (x, y) in [
                                            (r.x0 + f * r.width(), r.y0),
                                            (r.x0 + f * r.width(), r.y1),
                                            (r.x0, r.y0 + f * r.height()),
                                            (r.x1, r.y0 + f * r.height()),
                                        ] {
                                            assert!(
                                                on(x, y, 0.05),
                                                "{g:?}: {r:?} shows blank at ({x}, {y})"
                                            );
                                        }
                                    }
                                } else {
                                    refused += 1;
                                    assert!(
                                        corners.iter().any(|&(x, y)| !on(x, y, 0.0)),
                                        "{g:?}: {r:?} refused with every corner on the picture"
                                    );
                                }
                            }
                        }
                    }
                    assert!(
                        held > 0 && refused > 0,
                        "{g:?}: {held} held, {refused} refused"
                    );
                    // The frame is always held; level, the outline is the grid.
                    assert!(o.holds(t.frame()), "{g:?}");
                    if g.is_identity() {
                        assert_eq!(o.bounds(), Rect::from_size(w, h));
                    }
                }
            }
        }
    }

    /// Where a rectangle's center may go is where its four corners are all
    /// on the picture, and the nearest of those to anywhere is on its edge.
    #[test]
    fn the_centers_a_rectangle_can_have_are_where_it_fits() {
        let (w, h) = (600.0f32, 400.0f32);
        let t = Straighten::of(
            Geometry {
                degrees: 10.0,
                vertical: 60.0,
                horizontal: 0.0,
            },
            w,
            h,
        );
        let o = t.outline();
        let (hw, hh) = (90.0f64, 50.0f64);
        let region = o.centers(hw, hh);
        assert!(region.len() >= 3);
        let at = |(x, y): (f64, f64)| Rect {
            x0: (x - hw) as f32,
            y0: (y - hh) as f32,
            x1: (x + hw) as f32,
            y1: (y + hh) as f32,
        };
        for &p in &region {
            assert!(o.holds(at(p)), "{p:?}");
        }
        for far in [
            (-5000.0, -5000.0),
            (300.0, -900.0),
            (2000.0, 200.0),
            (300.0, 200.0),
        ] {
            let near = nearest_in(&region, far).expect("a place");
            assert!(o.holds(at(near)), "{far:?} → {near:?}");
        }
        assert!(
            o.centers(5000.0, 10.0).is_empty(),
            "no picture is that wide"
        );
    }

    /// A crop off the new outline altogether — hanging off a keystone that
    /// was taken away — comes back onto the picture at the edge it was
    /// nearest, its own size where that fits; a crop that was the frame is no
    /// crop, before and after.
    #[test]
    fn a_crop_off_the_new_picture_moves_onto_it_and_no_crop_stays_no_crop() {
        let (w, h) = (600.0f32, 400.0f32);
        let keyed = Geometry {
            vertical: 60.0,
            ..Geometry::default()
        };
        let t = Straighten::of(keyed, w, h);
        assert!(
            t.outline().bounds().y0 < -10.0,
            "a widened top reaches above the grid"
        );
        // A strip along the top of the widened picture, above the grid.
        let top = t.outline().bounds().y0;
        let strip = Rect {
            x0: 200.0,
            y0: top + 4.0,
            x1: 400.0,
            y1: top + 34.0,
        };
        assert!(t.outline().holds(strip) && strip.y1 < 0.0, "{strip:?}");
        let mut doc = EditDoc {
            crop: Some(strip),
            keystone_v: 60.0,
            ..EditDoc::default()
        };
        doc.set_geometry(Geometry::default(), w, h);
        let c = doc.crop.expect("still a crop");
        assert_eq!(
            (c.width(), c.height()),
            (strip.width(), strip.height()),
            "its own size fits"
        );
        assert!(
            close(c.y0, 0.0, 0.05) && close(c.center().x, 300.0, 0.05),
            "{c:?}: on the top edge"
        );

        // No crop, and a crop that is the frame, follow the frame.
        let mut doc = EditDoc::default();
        doc.set_geometry(keyed, w, h);
        assert_eq!(doc.crop, None);
        let mut doc = EditDoc {
            keystone_v: 60.0,
            crop: Some(t.frame()),
            ..EditDoc::default()
        };
        doc.set_geometry(Geometry::rotation(4.0), w, h);
        assert_eq!(doc.crop, None, "the frame was no crop");
        // A level crop inside the grid is a crop inside any picture that
        // still covers it, untouched.
        let inner = Rect {
            x0: 250.0,
            y0: 180.0,
            x1: 350.0,
            y1: 230.0,
        };
        let mut doc = EditDoc {
            crop: Some(inner),
            ..EditDoc::default()
        };
        doc.set_geometry(keyed, w, h);
        assert_eq!(doc.crop, Some(inner));
    }

    /// A turn or a flip carries the crop with the outline: what was on the
    /// picture is on the turned picture, over the same pixels.
    #[test]
    fn a_turn_or_flip_keeps_a_crop_on_the_picture() {
        let (w, h) = (600.0f32, 400.0f32);
        let g = Geometry {
            degrees: 6.0,
            vertical: 60.0,
            horizontal: -20.0,
        };
        let t = Straighten::of(g, w, h);
        let o = t.outline();
        let top = o.bounds().y0;
        let r = o.carry(Rect {
            x0: 120.0,
            y0: top,
            x1: 420.0,
            y1: top + 90.0,
        });
        assert!(o.holds(r));
        for delta in Orientation::ALL {
            let mut doc = EditDoc {
                crop: Some(r),
                straighten: g.degrees,
                keystone_v: g.vertical,
                keystone_h: g.horizontal,
                ..EditDoc::default()
            };
            doc.reorient(delta, w, h);
            let (nw, nh) = if delta.swaps_axes() { (h, w) } else { (w, h) };
            let c = doc.crop.expect("crop");
            // A hair of float either way: the corners were on the edge.
            let shrunk = Rect {
                x0: c.x0 + 0.01,
                y0: c.y0 + 0.01,
                x1: c.x1 - 0.01,
                y1: c.y1 - 0.01,
            };
            assert!(
                doc.straightening(nw, nh).outline().holds(shrunk),
                "{delta:?}: {c:?}"
            );
        }
    }

    /// Inside the grid, the straightened grid's rounding is `to_pixels`'s.
    #[test]
    fn grid_pixels_are_the_pixels_inside_the_grid() {
        let (w, h) = (600u32, 400u32);
        for (x0, y0, x1, y1) in [
            (0.0, 0.0, 600.0, 400.0),
            (10.4, 20.6, 300.5, 399.6),
            (0.2, 0.0, 1.0, 1.0),
            (123.456, 7.89, 543.21, 310.0),
        ] {
            let r = Rect { x0, y0, x1, y1 };
            let (x, y, cw, ch) = r.to_grid_pixels();
            assert_eq!((x as u32, y as u32, cw, ch), r.to_pixels(w, h), "{r:?}");
        }
        let over = Rect {
            x0: -40.4,
            y0: -12.6,
            x1: 700.0,
            y1: 20.0,
        };
        assert_eq!(over.to_grid_pixels(), (-40, -13, 740, 33));
    }

    /// Held to ±45° and to tenths; a straighten is an edit, named as one, and
    /// a straighten taken back to zero is a clean document again.
    #[test]
    fn a_straighten_is_clamped_counted_and_named() {
        let mut doc = EditDoc::default();
        doc.set_straighten(60.0, 100.0, 100.0);
        assert_eq!(doc.straighten, 45.0);
        doc.set_straighten(-2.94, 100.0, 100.0);
        assert_eq!(doc.straighten, -2.9);
        assert!(!doc.is_clean());
        assert_eq!(doc.summary(), "-2.9° straighten");
        doc.set_straighten(0.04, 100.0, 100.0);
        assert!(doc.is_clean());
        assert_eq!(straighten_clamped(f64::NAN), 0.0);
        assert!(
            straighten_clamped(-0.01).is_sign_positive(),
            "no negative zero"
        );
        assert_eq!(doc.crop_or_full(100, 50), Rect::from_size(100.0, 50.0));
        doc.set_straighten(10.0, 100.0, 50.0);
        assert_eq!(
            doc.crop_or_full(100, 50),
            doc.straightening(100.0, 50.0).frame()
        );
    }

    /// A quarter turn leaves the angle alone and a mirror runs it the other
    /// way; the crop maps the way it always has and stays inside the frame.
    #[test]
    fn a_mirror_negates_the_straighten_and_a_turn_keeps_it() {
        let (w, h) = (600.0f32, 400.0f32);
        let mut doc = EditDoc::default();
        doc.set_straighten(4.5, w, h);
        doc.crop = Some(doc.straightening(w, h).frame());
        doc.reorient(Orientation::Rotate90, w, h);
        assert_eq!(doc.straighten, 4.5);
        let f = doc.straightening(h, w).frame();
        let c = doc.crop.expect("crop");
        for (a, b) in [(c.x0, f.x0), (c.y0, f.y0), (c.x1, f.x1), (c.y1, f.y1)] {
            assert!(
                close(a, b, 0.01),
                "the frame turned into another frame: {c:?} vs {f:?}"
            );
        }
        doc.reorient(Orientation::FlipH, h, w);
        assert_eq!(doc.straighten, -4.5);
        doc.reorient(Orientation::Transpose, h, w);
        assert_eq!(doc.straighten, 4.5);
    }

    /// A display point under a turn and a mirror shows the same picture
    /// point after the mirror as before it: straightening by `θ` and then
    /// mirroring is mirroring and then straightening by `−θ`.
    #[test]
    fn a_mirrored_straighten_shows_the_same_picture() {
        let (w, h) = (300.0f32, 200.0f32);
        let a = Straighten::new(7.0, w, h);
        let b = Straighten::new(-7.0, w, h);
        let mirror = |p: Point| Point::new(w - p.x, p.y);
        let p = Point::new(40.0, 150.0);
        let before = a.to_display(p);
        let after = b.to_display(mirror(p));
        assert!(close(mirror(before).x, after.x, 1e-3) && close(before.y, after.y, 1e-3));
    }

    /// showandtour's cases: a line that falls 5 in 100 to the right wants a
    /// turn of 2.9° counterclockwise, and a nearly vertical one leaning the other
    /// way wants 2.9° clockwise — it was meant to be plumb.
    #[test]
    fn a_drawn_line_folds_to_the_smaller_of_level_and_plumb() {
        assert_eq!(level_correction(100.0, 5.0), -2.9);
        assert_eq!(level_correction(5.0, 100.0), 2.9);
        // Direction does not matter: a line is the same line drawn backwards.
        assert_eq!(level_correction(-100.0, -5.0), -2.9);
        assert_eq!(level_correction(-5.0, -100.0), 2.9);
        assert_eq!(level_correction(100.0, 0.0), 0.0);
        assert_eq!(level_correction(0.0, 100.0), 0.0);
        assert_eq!(level_correction(0.0, 0.0), 0.0);
        // 45° is the edge: it is taken as level, and the turn is the most
        // there is.
        assert_eq!(level_correction(100.0, -100.0).abs(), 45.0);
        // The level is drawn on a picture that is already turned, so its
        // correction is **added** to the angle, not put in its place.
        let mut doc = EditDoc::default();
        doc.set_straighten(3.0, 600.0, 400.0);
        let next = doc.straighten + level_correction(100.0, 5.0);
        doc.set_straighten(next, 600.0, 400.0);
        assert_eq!(doc.straighten, 0.1);
        doc.set_straighten(40.0, 600.0, 400.0);
        doc.set_straighten(
            doc.straighten + level_correction(5.0, 100.0) * 3.0,
            600.0,
            400.0,
        );
        assert_eq!(doc.straighten, 45.0, "clamped");
    }

    // ── Keystone ────────────────────────────────────────────────────────────

    fn geometries() -> Vec<Geometry> {
        let mut out = Vec::new();
        for degrees in [0.0, 3.0, -12.5, 45.0] {
            for vertical in [0.0, 40.0, -100.0, 25.0] {
                for horizontal in [0.0, -30.0, 100.0] {
                    out.push(Geometry {
                        degrees,
                        vertical,
                        horizontal,
                    });
                }
            }
        }
        out
    }

    /// For a turn alone the search lands on the closed form the turn has
    /// always used — so the two ways of asking agree, and the turn keeps the
    /// closed form.
    #[test]
    fn the_fit_search_is_the_closed_form_for_a_turn() {
        for (w, h) in [
            (6000.0f64, 4000.0f64),
            (4000.0, 6000.0),
            (500.0, 500.0),
            (1920.0, 300.0),
        ] {
            let d = (w / 2.0).hypot(h / 2.0);
            for deg in [0.0, 0.1, 3.0, -7.5, 20.0, 45.0, -45.0] {
                let searched = fit_scale(
                    &homography(Geometry::rotation(deg)),
                    w / 2.0 / d,
                    h / 2.0 / d,
                );
                let closed = Straighten::new(deg, w as f32, h as f32).scale();
                assert!(
                    (searched - closed).abs() < 1e-9,
                    "{w}×{h} at {deg}°: {searched} vs {closed}"
                );
            }
        }
    }

    /// The frame is inside the corrected picture whatever the three numbers
    /// are: every point round its border, taken back through the inverse
    /// map, is on the source. And it is the largest such: grown by a hair,
    /// some point is not.
    #[test]
    fn a_keystoned_frame_has_no_blank_corner() {
        for (w, h) in [(5184.0f32, 3456.0f32), (3456.0, 5184.0), (800.0, 800.0)] {
            for g in geometries() {
                let t = Straighten::of(g, w, h);
                let f = t.frame();
                assert!(
                    f.width() <= w && f.height() <= h,
                    "{g:?}: never more than the source"
                );
                assert!(
                    close(f.width() / f.height(), w / h, 1e-3),
                    "{g:?}: the grid's aspect"
                );
                let outside = |r: Rect, slack: f64| {
                    let n = 64;
                    (0..=n).any(|i| {
                        let k = i as f32 / n as f32;
                        [
                            (r.x0 + k * r.width(), r.y0),
                            (r.x0 + k * r.width(), r.y1),
                            (r.x0, r.y0 + k * r.height()),
                            (r.x1, r.y0 + k * r.height()),
                        ]
                        .iter()
                        .any(|&(x, y)| {
                            let (dx, dy) = t.to_display_f64(x as f64, y as f64);
                            dx < -slack
                                || dy < -slack
                                || dx > w as f64 + slack
                                || dy > h as f64 + slack
                        })
                    })
                };
                assert!(!outside(f, 1e-2), "{w}×{h} {g:?}: {f:?}");
                if !g.is_identity() {
                    let c = f.center();
                    let grown = Rect {
                        x0: c.x - f.width() * 0.505,
                        y0: c.y - f.height() * 0.505,
                        x1: c.x + f.width() * 0.505,
                        y1: c.y + f.height() * 0.505,
                    };
                    assert!(outside(grown, 0.0), "{w}×{h} {g:?}: not the largest");
                }
            }
        }
    }

    /// The forward and the inverse map undo each other, keystone or not; the
    /// center stays put; and the senses are showandtour's: a positive
    /// vertical widens the top, a positive horizontal enlarges the right.
    #[test]
    fn the_keystone_maps_both_ways_with_showandtours_senses() {
        let (w, h) = (600.0f32, 400.0f32);
        for g in geometries() {
            let t = Straighten::of(g, w, h);
            for (x, y) in [(0.0, 0.0), (600.0, 400.0), (123.4, 321.0), (590.0, 7.0)] {
                let (sx, sy) = t.to_straight_f64(x, y);
                let (bx, by) = t.to_display_f64(sx, sy);
                assert!(
                    (bx - x).abs() < 1e-6 && (by - y).abs() < 1e-6,
                    "{g:?}: ({x}, {y})"
                );
            }
            let c = t.to_straight_f64(300.0, 200.0);
            assert!(
                (c.0 - 300.0).abs() < 1e-9 && (c.1 - 200.0).abs() < 1e-9,
                "{g:?}"
            );
        }
        let up = Straighten::of(
            Geometry {
                vertical: 40.0,
                ..Geometry::default()
            },
            w,
            h,
        );
        let top = up.to_straight_f64(600.0, 0.0).0 - up.to_straight_f64(0.0, 0.0).0;
        let bottom = up.to_straight_f64(600.0, 400.0).0 - up.to_straight_f64(0.0, 400.0).0;
        assert!(
            top > bottom,
            "a positive vertical widens the top: {top} vs {bottom}"
        );
        let right = Straighten::of(
            Geometry {
                horizontal: 40.0,
                ..Geometry::default()
            },
            w,
            h,
        );
        let r = right.to_straight_f64(600.0, 400.0).1 - right.to_straight_f64(600.0, 0.0).1;
        let l = right.to_straight_f64(0.0, 400.0).1 - right.to_straight_f64(0.0, 0.0).1;
        assert!(
            r > l,
            "a positive horizontal enlarges the right: {r} vs {l}"
        );
    }

    /// Through any run of the three numbers a crop stays on the picture —
    /// kept, shrunk about its center or moved, never past the outline — and
    /// keeps its aspect; a keystone is clamped to whole steps, counted and
    /// named.
    #[test]
    fn a_crop_stays_on_the_picture_across_a_keystone() {
        let (w, h) = (600.0f32, 400.0f32);
        let crop = Rect {
            x0: 60.0,
            y0: 40.0,
            x1: 360.0,
            y1: 240.0,
        };
        let mut doc = EditDoc {
            crop: Some(crop),
            ..EditDoc::default()
        };
        for g in geometries() {
            doc.set_geometry(g, w, h);
            assert_eq!(doc.geometry(), g);
            let c = doc.crop.expect("crop");
            assert!(doc.straightening(w, h).outline().holds(c), "{g:?}: {c:?}");
            assert!(close(c.width() / c.height(), 1.5, 1e-2), "{g:?}: {c:?}");
        }

        let mut doc = EditDoc::default();
        doc.set_geometry(
            Geometry {
                vertical: 12.4,
                horizontal: -250.0,
                ..Geometry::default()
            },
            100.0,
            100.0,
        );
        assert_eq!((doc.keystone_v, doc.keystone_h), (12.0, -100.0));
        assert!(!doc.is_clean());
        assert_eq!(
            doc.summary(),
            "+12 vertical keystone, -100 horizontal keystone"
        );
        doc.set_geometry(Geometry::rotation(1.5), 100.0, 100.0);
        assert_eq!(doc.summary(), "+1.5° straighten");
        doc.set_straighten(0.0, 100.0, 100.0);
        assert!(doc.is_clean());
        assert_eq!(keystone_clamped(f64::NAN), 0.0);
        assert!(
            keystone_clamped(-0.3).is_sign_positive(),
            "no negative zero"
        );
    }

    /// A turn or a flip carries the keystones into the new grid so the
    /// corrected picture is the old one turned: the grid point of a display
    /// point, turned, is the new grid point of the turned display point. Four
    /// quarter turns, and two flips, are the identity.
    #[test]
    fn a_turn_or_flip_carries_the_keystones_with_the_picture() {
        let (w, h) = (320.0f32, 200.0f32);
        for o in Orientation::ALL {
            if o == Orientation::Normal {
                continue;
            }
            let mut doc = EditDoc {
                straighten: 4.5,
                keystone_v: 30.0,
                keystone_h: -18.0,
                ..EditDoc::default()
            };
            let old = doc.straightening(w, h);
            doc.reorient(o, w, h);
            let map = Reorient::new(o, w, h);
            let (nw, nh) = if o.swaps_axes() { (h, w) } else { (w, h) };
            let new = doc.straightening(nw, nh);
            for (x, y) in [(10.0, 20.0), (300.0, 190.0), (160.0, 100.0), (250.0, 30.0)] {
                let q = old.to_straight(Point::new(x, y));
                let want = map.point(q);
                let got = new.to_straight(map.point(Point::new(x, y)));
                assert!(
                    close(got.x, want.x, 1e-2) && close(got.y, want.y, 1e-2),
                    "{o:?}: {got:?} vs {want:?}"
                );
            }
            assert!(
                close(new.scale() as f32, old.scale() as f32, 1e-6),
                "{o:?}: the frame's scale"
            );
        }

        let start = EditDoc {
            straighten: -3.2,
            keystone_v: 40.0,
            keystone_h: -30.0,
            ..EditDoc::default()
        };
        let mut doc = start.clone();
        let (mut w, mut h) = (320.0f32, 200.0f32);
        for _ in 0..4 {
            doc.reorient(Orientation::Rotate90, w, h);
            (w, h) = (h, w);
        }
        assert_eq!(doc.geometry(), start.geometry());
        for flip in [Orientation::FlipH, Orientation::FlipV] {
            let mut doc = start.clone();
            doc.reorient(flip, w, h);
            assert_ne!(doc.geometry(), start.geometry(), "{flip:?} moves it");
            doc.reorient(flip, w, h);
            assert_eq!(doc.geometry(), start.geometry(), "{flip:?} twice");
        }
    }

    /// The guided upright on lines drawn along two verticals of a picture
    /// taken with a known tilt and turn: it finds that turn and that
    /// keystone, and keeps the other keystone. Two horizontals, the same for
    /// the horizontal keystone. One line twice is no answer.
    #[test]
    fn two_lines_solve_the_turn_and_the_keystone() {
        let (w, h) = (6000.0f32, 4000.0f32);
        let truth = Geometry {
            degrees: 2.5,
            vertical: 22.0,
            horizontal: -10.0,
        };
        let t = Straighten::of(truth, w, h);
        // Two verticals of the corrected picture, taken back to the photo.
        let back = |x: f64, y: f64| t.to_display_f64(x, y);
        let plumb = [
            (back(1500.0, 900.0), back(1500.0, 3100.0)),
            (back(4300.0, 700.0), back(4300.0, 3300.0)),
        ];
        let current = Geometry {
            horizontal: -10.0,
            ..Geometry::default()
        };
        let got = upright(plumb, w as f64, h as f64, Upright::Plumb, current).expect("solved");
        assert_eq!(got, truth);
        let level = [
            (back(900.0, 1200.0), back(5100.0, 1200.0)),
            (back(700.0, 3000.0), back(5300.0, 3000.0)),
        ];
        let current = Geometry {
            vertical: 22.0,
            ..Geometry::default()
        };
        let got = upright(level, w as f64, h as f64, Upright::Level, current).expect("solved");
        assert_eq!(got, truth);
        // Parallel verticals that lean: the turn alone.
        let lean = Straighten::new(-4.0, w, h);
        let back = |x: f64, y: f64| lean.to_display_f64(x, y);
        let parallel = [
            (back(1000.0, 500.0), back(1000.0, 3500.0)),
            (back(5000.0, 500.0), back(5000.0, 3500.0)),
        ];
        let got = upright(
            parallel,
            w as f64,
            h as f64,
            Upright::Plumb,
            Geometry::default(),
        );
        assert_eq!(got, Some(Geometry::rotation(-4.0)));
        let one = (back(1000.0, 500.0), back(1000.0, 3500.0));
        assert_eq!(
            upright(
                [one, one],
                w as f64,
                h as f64,
                Upright::Plumb,
                Geometry::default()
            ),
            None
        );
    }
}
