//! The crop tool (§6 M4): drag a rectangle with corner and edge handles,
//! rule-of-thirds guides while it is live, `Enter` applies, `Esc` cancels.
//!
//! The crop is **non-destructive until save** — it is a rectangle on
//! [`EditDoc`], and applying it only changes what the mapping calls "the
//! content" (`edit/mod.rs`). That is why zoom and pan keep working while
//! cropping, and why undo of a crop is one snapshot like everything else.
//!
//! The **straighten** lives here too (`straighten.rs` draws and drives it):
//! the angle in hand is part of the live crop, like the rectangle, and the
//! two are applied together — leaving the tool lands both as one undo step,
//! `Esc` drops both. The two **keystones** are in hand the same way, beside
//! the angle.
//!
//! **Where a crop may go** ([`Bounds`]) is anywhere inside the corrected
//! picture's outline — the source's rectangle as the three numbers warp it,
//! which a keystone stretches past the grid it is stored in — and nothing
//! tighter: its four corners on the picture, and so no blank pixel in it. The
//! centered frame of the picture's own aspect is only where a crop starts, and
//! what no crop means. A strong keystone zooms in and leaves a choice of what
//! to keep; the rectangle can be moved there. Every way of changing it is
//! held to the outline: a move slides along the edge it meets, a side or a
//! corner stops on it, the lock's ratio is kept exactly while it does, and a
//! change of the geometry keeps the rectangle where it was if the new
//! picture still covers it (`dlv_doc::edit::Outline::carry`). Level, the
//! outline is the grid and every one of these is the rectangle arithmetic
//! it always was.
//!
//! **`0`** puts the rectangle back to the frame; a second `0` straight after
//! the first puts the turn and both keystones back to zero as well
//! ([`CropState::reset`]). Like any other change in the tool, it lands when
//! the tool is put down and goes with `Esc`.
//!
//! **The aspect lock** ([`Aspect`]) holds the rectangle to a ratio — the
//! picture's own by default — while it is dragged and nudged. Everything it
//! does is in floating-point source pixels; only [`apply`] rounds, to the
//! whole-pixel size nearest the ratio, so a 4:5 crop is written as 4:5 and
//! not as 4:5 give or take the half pixel a drag happened to stop on. The
//! lock and the ratio are the user's, not the document's: the app keeps them
//! in `layout.json` (`layout::CropAspect`).

use std::time::{Duration, Instant};

use dlv_doc::edit::{
    clip_half, half_planes, nearest_in, Geometry, Outline, Point, Rect, Straighten, FRAME_TOLERANCE,
};

use super::straighten::{Axis, Level, RulerDrag};
use super::{EditState, Mapping, Pointer};
use crate::ui::slider::Spring;

/// How soon a second `0` has to follow the first to put the geometry back
/// too — the grade panel's own double `0`, at its own interval.
const RESET_TWICE: Duration = Duration::from_millis(600);

/// How many halvings a search along a drag takes: far under a pixel on any
/// picture this opens.
const SEARCH: usize = 32;

/// What the crop rectangle is held to: the corrected picture's outline, its
/// box, and the frame a crop starts as.
///
/// A level picture's outline is its rectangle, and then `outline` is `None`
/// and every operation is the rectangle arithmetic against `rect` that the
/// crop has always done, to the bit. With a turn or a keystone the same
/// arithmetic runs against the box first, and the outline then has the last
/// word: what the box allowed and the picture does not cover is taken back
/// to the furthest place along the same gesture that it does.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Bounds {
    /// The crop nobody has drawn — the centered frame of the picture's own
    /// aspect at the geometry in hand.
    pub frame: Rect,
    /// The box round the picture.
    pub rect: Rect,
    /// The picture's own edge, when it is not `rect`.
    pub outline: Option<Outline>,
}

impl From<Rect> for Bounds {
    /// A level picture of this size: frame, box and outline all the one
    /// rectangle.
    fn from(r: Rect) -> Bounds {
        Bounds {
            frame: r,
            rect: r,
            outline: None,
        }
    }
}

impl Bounds {
    /// The bounds of a picture whose whole grid is `full`, corrected by
    /// `geometry`.
    pub fn of(full: Rect, geometry: impl Into<Geometry>) -> Bounds {
        let g = geometry.into();
        if g.is_identity() {
            return Bounds::from(full);
        }
        let outline = Straighten::of(g, full.width(), full.height())
            .outline()
            .translated(full.x0 as f64, full.y0 as f64);
        Bounds {
            frame: frame_in(full, g),
            rect: outline.bounds(),
            outline: Some(outline),
        }
    }

    /// The outline, as one — a level picture's is its rectangle.
    pub fn outline(&self) -> Outline {
        self.outline.unwrap_or_else(|| Outline::of_rect(self.rect))
    }

    /// Is all of `r` on the picture?
    pub fn holds(&self, r: Rect) -> bool {
        self.outline().holds(r)
    }

    /// The point on the picture nearest `p`, which is already in the box.
    fn point(&self, p: Point) -> Point {
        match &self.outline {
            Some(o) => {
                let (x, y) = o.nearest(p.x as f64, p.y as f64);
                Point::new(x as f32, y as f32)
            }
            None => p,
        }
    }

    /// Where a rectangle whose top and bottom are at `y0` and `y1` may have
    /// its sides: the box's width, or the stretch both rows have on the
    /// picture. `None` when the rows have none in common.
    fn x_range(&self, y0: f32, y1: f32) -> Option<(f32, f32)> {
        let Some(o) = &self.outline else {
            return Some((self.rect.x0, self.rect.x1));
        };
        let (a, b) = (o.span_x(y0 as f64)?, o.span_x(y1 as f64)?);
        let (lo, hi) = (a.0.max(b.0), a.1.min(b.1));
        (lo <= hi).then_some((lo as f32, hi as f32))
    }

    /// The same, for a top and a bottom between sides at `x0` and `x1`.
    fn y_range(&self, x0: f32, x1: f32) -> Option<(f32, f32)> {
        let Some(o) = &self.outline else {
            return Some((self.rect.y0, self.rect.y1));
        };
        let (a, b) = (o.span_y(x0 as f64)?, o.span_y(x1 as f64)?);
        let (lo, hi) = (a.0.max(b.0), a.1.min(b.1));
        (lo <= hi).then_some((lo as f32, hi as f32))
    }

    /// Where a `w × h` rectangle may be centered, nearest `to` — `None` when
    /// it fits nowhere.
    fn center_for(&self, w: f32, h: f32, to: Point) -> Option<Point> {
        let region = self.outline().centers(w as f64 / 2.0, h as f64 / 2.0);
        let (x, y) = nearest_in(&region, (to.x as f64, to.y as f64))?;
        Some(Point::new(x as f32, y as f32))
    }

    /// Is there room to move `r` — more than a pixel's play inside the
    /// picture? The whole of a level picture never has any.
    pub fn can_move(&self, r: Rect) -> bool {
        if self.outline.is_none() {
            return r.width() < self.rect.width() || r.height() < self.rect.height();
        }
        let region = self
            .outline()
            .centers(r.width() as f64 / 2.0, r.height() as f64 / 2.0);
        let (lo, hi) = region.iter().fold(
            (
                (f64::INFINITY, f64::INFINITY),
                (f64::NEG_INFINITY, f64::NEG_INFINITY),
            ),
            |(lo, hi), &(x, y)| ((lo.0.min(x), lo.1.min(y)), (hi.0.max(x), hi.1.max(y))),
        );
        (hi.0 - lo.0).max(hi.1 - lo.1) > 1.0
    }

    /// `r` slid, at its own size, to the nearest place it is on the picture
    /// — `r` itself when it is, and when there is nowhere.
    fn slid(&self, r: Rect) -> Rect {
        if self.outline.is_none() || self.holds(r) {
            return r;
        }
        match self.center_for(r.width(), r.height(), r.center()) {
            Some(c) => at_center(c, r.width(), r.height()),
            None => r,
        }
    }
}

/// A `w × h` rectangle centered on `c`.
fn at_center(c: Point, w: f32, h: f32) -> Rect {
    Rect {
        x0: c.x - w / 2.0,
        y0: c.y - h / 2.0,
        x1: c.x + w / 2.0,
        y1: c.y + h / 2.0,
    }
}

/// `v` held to `lo..=hi`, or `keep` when there is no such range — a
/// rectangle already smaller than a floor it is being held above.
fn hold(v: f32, lo: f32, hi: f32, keep: f32) -> f32 {
    match lo <= hi {
        true => v.clamp(lo, hi),
        false => keep,
    }
}

/// Which part of the rectangle a drag has hold of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    /// The middle: move the whole rectangle.
    Inside,
}

impl Handle {
    /// The eight resize handles, in drawing order.
    pub const EDGES: &'static [Handle] = &[
        Handle::TopLeft,
        Handle::Top,
        Handle::TopRight,
        Handle::Right,
        Handle::BottomRight,
        Handle::Bottom,
        Handle::BottomLeft,
        Handle::Left,
    ];

    /// Where the handle sits on `r`.
    pub fn position(self, r: Rect) -> Point {
        let (cx, cy) = (r.center().x, r.center().y);
        match self {
            Handle::TopLeft => Point::new(r.x0, r.y0),
            Handle::Top => Point::new(cx, r.y0),
            Handle::TopRight => Point::new(r.x1, r.y0),
            Handle::Right => Point::new(r.x1, cy),
            Handle::BottomRight => Point::new(r.x1, r.y1),
            Handle::Bottom => Point::new(cx, r.y1),
            Handle::BottomLeft => Point::new(r.x0, r.y1),
            Handle::Left => Point::new(r.x0, cy),
            Handle::Inside => Point::new(cx, cy),
        }
    }

    fn moves_x0(self) -> bool {
        matches!(self, Handle::TopLeft | Handle::Left | Handle::BottomLeft)
    }
    fn moves_x1(self) -> bool {
        matches!(self, Handle::TopRight | Handle::Right | Handle::BottomRight)
    }
    fn moves_y0(self) -> bool {
        matches!(self, Handle::TopLeft | Handle::Top | Handle::TopRight)
    }
    fn moves_y1(self) -> bool {
        matches!(
            self,
            Handle::BottomLeft | Handle::Bottom | Handle::BottomRight
        )
    }

    pub fn cursor(self) -> egui::CursorIcon {
        match self {
            Handle::TopLeft | Handle::BottomRight => egui::CursorIcon::ResizeNwSe,
            Handle::TopRight | Handle::BottomLeft => egui::CursorIcon::ResizeNeSw,
            Handle::Top | Handle::Bottom => egui::CursorIcon::ResizeVertical,
            Handle::Left | Handle::Right => egui::CursorIcon::ResizeHorizontal,
            Handle::Inside => egui::CursorIcon::Move,
        }
    }
}

/// One side of the rectangle, for the keyboard nudge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

/// delightvideo's frame-mode step (§7.3 there): 10 px, `Shift` 1, `Ctrl` 100.
pub fn nudge_step(shift: bool, ctrl: bool) -> f32 {
    if shift {
        1.0
    } else if ctrl {
        100.0
    } else {
        10.0
    }
}

/// Cut `edge` in by `delta` pixels — negative grows it back out, which is what
/// `Alt` does. Never inverts, never leaves the picture, and never shrinks a
/// side below [`MIN_SIDE`]: a crop you cannot see is a crop you cannot get
/// back. Grown into the outline, the edge stops on it.
pub fn nudge(r: Rect, edge: Edge, delta: f32, bounds: impl Into<Bounds>) -> Rect {
    let b = bounds.into();
    let mut out = r;
    // The stretch the moving side has on the picture between the two sides
    // that stay — the box's, level — and never short of where the side is
    // now, so a side whose corner is on the edge to within a float stays
    // where it is rather than creeping in.
    let (y_lo, y_hi) = b.y_range(r.x0, r.x1).unwrap_or((r.y0, r.y1));
    let (x_lo, x_hi) = b.x_range(r.y0, r.y1).unwrap_or((r.x0, r.x1));
    let (y_lo, y_hi) = (y_lo.min(r.y0), y_hi.max(r.y1));
    let (x_lo, x_hi) = (x_lo.min(r.x0), x_hi.max(r.x1));
    match edge {
        Edge::Top => out.y0 = hold(r.y0 + delta, y_lo, r.y1 - MIN_SIDE, r.y0),
        Edge::Bottom => out.y1 = hold(r.y1 - delta, r.y0 + MIN_SIDE, y_hi, r.y1),
        Edge::Left => out.x0 = hold(r.x0 + delta, x_lo, r.x1 - MIN_SIDE, r.x0),
        Edge::Right => out.x1 = hold(r.x1 - delta, r.x0 + MIN_SIDE, x_hi, r.x1),
    }
    out
}

/// [`nudge`] with the aspect held at `ratio` (width / height): the edge moves
/// by `delta`, and the two sides either side of it move in — or out — by
/// half the difference each, so the rectangle keeps its center on that axis.
/// Nudging the top down pulls the left and the right in equally.
///
/// Against the picture's edge: a grow that would cross it on one side slides
/// the rectangle back toward the other, and once there is no more room across
/// for the ratio the edge stops where it is.
pub fn nudge_locked(
    r: Rect,
    edge: Edge,
    delta: f32,
    bounds: impl Into<Bounds>,
    ratio: f32,
) -> Rect {
    let b = bounds.into();
    let (cx, cy) = (r.center().x, r.center().y);
    match edge {
        Edge::Top => locked_side(r.y1, r.y0 + delta, -1.0, cx, false, ratio, &b, true),
        Edge::Bottom => locked_side(r.y0, r.y1 - delta, 1.0, cx, false, ratio, &b, true),
        Edge::Left => locked_side(r.x1, r.x0 + delta, -1.0, cy, true, ratio, &b, true),
        Edge::Right => locked_side(r.x0, r.x1 - delta, 1.0, cy, true, ratio, &b, true),
    }
}

/// One side of a locked rectangle put at `to`, with the opposite side held at
/// `fixed` and the rectangle lying on the `dir` side of it (+1 toward larger
/// coordinates). `horizontal` is a left or right side, whose rectangle takes
/// its height from its width; a top or bottom takes its width from its
/// height. The other axis is centered on `center` and slid inside `bounds`.
///
/// `floor` keeps both sides at least [`MIN_SIDE`], which an adjustment wants
/// and a sweep — whose too-small answer is a click — does not.
///
/// On a corrected picture the box's answer is only the first: the other
/// axis is slid inside the stretch the picture has between the two sides
/// along this one, and a length the picture has no such stretch for is cut
/// back to the longest that has. Those lengths run from nothing up to the
/// longest without a gap — the rectangles a side and a ratio make are a
/// convex family — so the search for it is a bisection.
#[allow(clippy::too_many_arguments)]
fn locked_side(
    fixed: f32,
    to: f32,
    dir: f32,
    center: f32,
    horizontal: bool,
    ratio: f32,
    b: &Bounds,
    floor: bool,
) -> Rect {
    let bounds = b.rect;
    let ratio = ratio.max(1e-3);
    let (along_lo, along_hi, across_lo, across_hi) = match horizontal {
        true => (bounds.x0, bounds.x1, bounds.y0, bounds.y1),
        false => (bounds.y0, bounds.y1, bounds.x0, bounds.x1),
    };
    // How much of the other axis one unit along this one costs.
    let k = if horizontal { 1.0 / ratio } else { ratio };
    let room = if dir > 0.0 {
        along_hi - fixed
    } else {
        fixed - along_lo
    };
    let most = room.min((across_hi - across_lo) / k).max(0.0);
    let least = match floor {
        true => MIN_SIDE.max(MIN_SIDE / k).min(most),
        false => 0.0,
    };
    let len = ((to - fixed) * dir).clamp(least, most);
    let build = |len: f32, lo: f32, hi: f32| {
        let (a0, a1) = match dir > 0.0 {
            true => (fixed, fixed + len),
            false => (fixed - len, fixed),
        };
        let (b0, b1) = centered(center, len * k, lo, hi);
        match horizontal {
            true => Rect {
                x0: a0,
                y0: b0,
                x1: a1,
                y1: b1,
            },
            false => Rect {
                x0: b0,
                y0: a0,
                x1: b1,
                y1: a1,
            },
        }
    };
    if b.outline.is_none() {
        return build(len, across_lo, across_hi);
    }
    // The stretch across the picture has for a length along: `None` when it
    // is too narrow for the ratio.
    let across = |len: f32| {
        let (a0, a1) = match dir > 0.0 {
            true => (fixed, fixed + len),
            false => (fixed - len, fixed),
        };
        let (lo, hi) = match horizontal {
            true => b.y_range(a0, a1)?,
            false => b.x_range(a0, a1)?,
        };
        (hi - lo >= len * k).then_some((lo, hi))
    };
    if let Some((lo, hi)) = across(len) {
        return build(len, lo, hi);
    }
    let (mut ok, mut bad) = (0.0f32, len);
    for _ in 0..SEARCH {
        let mid = (ok + bad) / 2.0;
        match across(mid).is_some() {
            true => ok = mid,
            false => bad = mid,
        }
    }
    match across(ok) {
        Some((lo, hi)) => build(ok, lo, hi),
        None => build(0.0, center, center),
    }
}

/// A span of `len` centered on `center`, slid — never shrunk — to lie inside
/// `lo..hi`.
fn centered(center: f32, len: f32, lo: f32, hi: f32) -> (f32, f32) {
    let start = (center - len / 2.0).clamp(lo, (hi - len).max(lo));
    (start, start + len)
}

/// A locked rectangle with one corner at `anchor` and the opposite one
/// following `to`: the corner is the point on the ratio's diagonal nearest
/// the pointer — so pulling a corner in along either axis shrinks it, which
/// "the larger of the two" would not — and no further out than fits in
/// `bounds` on the side of the anchor the pointer is on. `toward` is that
/// side when the pointer is level with the anchor on an axis.
///
/// On a corrected picture, a corner the box allows and the picture does not
/// is pulled back along the diagonal to where it is on it: the rectangles
/// from one anchor along one diagonal are nested, so the last one on the
/// picture is a bisection away.
fn locked_corner(
    anchor: Point,
    to: Point,
    toward: (f32, f32),
    ratio: f32,
    b: &Bounds,
    floor: bool,
) -> Rect {
    let r = locked_corner_in(anchor, to, toward, ratio, b.rect, floor);
    if b.outline.is_none() || b.holds(r) {
        return r;
    }
    let (sx, sy) = (
        if r.x0 < anchor.x { -1.0 } else { 1.0 },
        if r.y0 < anchor.y { -1.0 } else { 1.0 },
    );
    let at = |w: f32| {
        Rect::from_corners(
            anchor,
            Point::new(anchor.x + sx * w, anchor.y + sy * w / ratio.max(1e-3)),
        )
    };
    let (mut ok, mut bad) = (0.0f32, r.width());
    for _ in 0..SEARCH {
        let mid = (ok + bad) / 2.0;
        match b.holds(at(mid)) {
            true => ok = mid,
            false => bad = mid,
        }
    }
    at(ok)
}

/// [`locked_corner`] against the box alone — all of it, level.
fn locked_corner_in(
    anchor: Point,
    to: Point,
    toward: (f32, f32),
    ratio: f32,
    bounds: Rect,
    floor: bool,
) -> Rect {
    let ratio = ratio.max(1e-3);
    let (dx, dy) = (to.x - anchor.x, to.y - anchor.y);
    let side = |d: f32, default: f32| match d {
        d if d > 0.0 => 1.0,
        d if d < 0.0 => -1.0,
        _ => default,
    };
    let (sx, sy) = (side(dx, toward.0), side(dy, toward.1));
    let room_x = if sx > 0.0 {
        bounds.x1 - anchor.x
    } else {
        anchor.x - bounds.x0
    };
    let room_y = if sy > 0.0 {
        bounds.y1 - anchor.y
    } else {
        anchor.y - bounds.y0
    };
    let most = room_x.min(room_y * ratio).max(0.0);
    let least = match floor {
        true => MIN_SIDE.max(MIN_SIDE * ratio).min(most),
        false => 0.0,
    };
    // (w, h) = t·(ratio, 1), with t the pointer's projection onto that.
    let t = (dx.abs() * ratio + dy.abs()) / (ratio * ratio + 1.0);
    let w = (t * ratio).clamp(least, most);
    let h = w / ratio;
    Rect::from_corners(anchor, Point::new(anchor.x + sx * w, anchor.y + sy * h))
}

/// The largest rectangle of `ratio` inside `r`, centered on it — what picking
/// a ratio does to the crop in hand.
pub fn fit_ratio(r: Rect, ratio: f32) -> Rect {
    let ratio = ratio.max(1e-3);
    let w = r.width().min(r.height() * ratio);
    let h = w / ratio;
    let c = r.center();
    Rect {
        x0: c.x - w / 2.0,
        y0: c.y - h / 2.0,
        x1: c.x + w / 2.0,
        y1: c.y + h / 2.0,
    }
}

/// `r` in whole pixels, at the integer size nearest `ratio` that fits inside
/// `bounds` — which may itself be fractional (a straightened frame) — and as
/// near `r`'s own size and center as that allows.
///
/// The candidates are the four sizes either side of `r`'s width and height
/// with the other side worked out from the ratio; the one whose ratio is
/// closest wins, and of two that are equally close, the one nearest `r`'s
/// area. A rectangle with no whole-pixel room left is returned as it was.
pub fn round_to_ratio(r: Rect, ratio: f32, bounds: Rect) -> Rect {
    let (lo_x, hi_x) = (bounds.x0.ceil(), bounds.x1.floor());
    let (lo_y, hi_y) = (bounds.y0.ceil(), bounds.y1.floor());
    let (room_w, room_h) = (hi_x - lo_x, hi_y - lo_y);
    if room_w < 1.0 || room_h < 1.0 || ratio <= 0.0 {
        return r;
    }
    let (w, h) = (r.width(), r.height());
    let mut candidates = Vec::with_capacity(4);
    for cw in [w.floor(), w.ceil()] {
        candidates.push((cw, (cw / ratio).round()));
    }
    for ch in [h.floor(), h.ceil()] {
        candidates.push(((ch * ratio).round(), ch));
    }
    let area = w * h;
    let score = |(cw, ch): (f32, f32)| ((cw / ch - ratio).abs() / ratio, (cw * ch - area).abs());
    let best = candidates
        .into_iter()
        .filter(|&(cw, ch)| cw >= 1.0 && ch >= 1.0 && cw <= room_w && ch <= room_h)
        .min_by(|a, b| {
            let (sa, sb) = (score(*a), score(*b));
            sa.0.total_cmp(&sb.0).then(sa.1.total_cmp(&sb.1))
        });
    let Some((cw, ch)) = best else {
        return r;
    };
    let c = r.center();
    let x0 = (c.x - cw / 2.0).round().clamp(lo_x, hi_x - cw);
    let y0 = (c.y - ch / 2.0).round().clamp(lo_y, hi_y - ch);
    Rect {
        x0,
        y0,
        x1: x0 + cw,
        y1: y0 + ch,
    }
}

/// What the crop can be locked to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Aspect {
    /// The frame's own: the picture as it is turned, which is what a crop
    /// that only trims keeps. A straightened frame has the picture's aspect
    /// at every angle, so this never changes under the ruler.
    Original,
    /// A width-to-height pair, as written: `4:5` is `Ratio(4.0, 5.0)`, and a
    /// typed `1.25` is `Ratio(1.25, 1.0)`.
    Ratio(f32, f32),
}

/// A ratio past this either way is a sliver, not a crop.
const RATIO_MAX: f32 = 20.0;

impl Aspect {
    /// The menu's ratios, in its order: both orientations of each, so there
    /// is nothing to swap.
    pub const PRESETS: &'static [Aspect] = &[
        Aspect::Original,
        Aspect::Ratio(1.0, 1.0),
        Aspect::Ratio(4.0, 5.0),
        Aspect::Ratio(5.0, 4.0),
        Aspect::Ratio(2.0, 3.0),
        Aspect::Ratio(3.0, 2.0),
        Aspect::Ratio(3.0, 4.0),
        Aspect::Ratio(4.0, 3.0),
        Aspect::Ratio(9.0, 16.0),
        Aspect::Ratio(16.0, 9.0),
    ];

    /// Width over height, for a frame whose own is `original`.
    pub fn value(self, original: f32) -> f32 {
        match self {
            Aspect::Original => original,
            Aspect::Ratio(w, h) => w / h.max(1e-6),
        }
    }

    /// How the band and the size label say it: `Original`, `4:5`, `1.25:1`.
    pub fn label(self) -> String {
        fn number(v: f32) -> String {
            let s = format!("{v:.2}");
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        }
        match self {
            Aspect::Original => "Original".to_string(),
            Aspect::Ratio(w, h) => format!("{}:{}", number(w), number(h)),
        }
    }

    /// What somebody typed: `4:5`, `4x5`, `4/5` or `4×5` (spaces allowed
    /// round the parts), or one number that is the width over a height of
    /// one — `1.25`. Anything else, a zero, a negative, or a sliver past
    /// 20:1 either way is `None`.
    pub fn parse(text: &str) -> Option<Aspect> {
        let text = text.trim();
        let part = |s: &str| {
            s.trim()
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0)
        };
        let mut pieces = text.split([':', 'x', 'X', '/', '×']);
        let first = pieces.next()?;
        let aspect = match (pieces.next(), pieces.next()) {
            (None, _) => Aspect::Ratio(part(first)?, 1.0),
            (Some(second), None) => Aspect::Ratio(part(first)?, part(second)?),
            (Some(_), Some(_)) => return None,
        };
        let v = aspect.value(1.0);
        (1.0 / RATIO_MAX..=RATIO_MAX).contains(&v).then_some(aspect)
    }

    /// The pair `layout.json` keeps: `None` is the original.
    pub fn to_pair(self) -> Option<[f32; 2]> {
        match self {
            Aspect::Original => None,
            Aspect::Ratio(w, h) => Some([w, h]),
        }
    }

    /// …and back, with anything a hand edit could have made unusable read as
    /// the original.
    pub fn from_pair(pair: Option<[f32; 2]>) -> Aspect {
        match pair {
            Some([w, h]) if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 => {
                let v = w / h;
                match (1.0 / RATIO_MAX..=RATIO_MAX).contains(&v) {
                    true => Aspect::Ratio(w, h),
                    false => Aspect::Original,
                }
            }
            _ => Aspect::Original,
        }
    }
}

/// The live crop rectangle. Absent when the crop tool is not in hand.
pub struct CropState {
    pub rect: Rect,
    /// The handle being dragged, and where inside it the pointer grabbed.
    pub drag: Option<(Handle, Point)>,
    /// True while a *fresh* rectangle is being swept out, so the guides can
    /// stay out of the way until there is a rectangle to guide.
    pub sweeping: bool,
    /// The rectangle as it was when the pointer last went down. A drag is not
    /// a crop until it is let go of — keys are *not* suspended while the
    /// button is held, so `Enter` can arrive halfway through a sweep, and what
    /// it should apply is what was there before the sweep started rather than
    /// the two-pixel rectangle currently under the pointer.
    pub before: Rect,
    /// The straighten in hand, in degrees — `EditDoc::straighten` until it is
    /// applied. `rect` and `before` are in the frame at this angle and the
    /// keystones below.
    pub angle: f64,
    /// The keystones in hand — `EditDoc::keystone_v` and `keystone_h` until
    /// they are applied, with the angle.
    pub vertical: f64,
    pub horizontal: f64,
    /// Which of the three the ruler shows and the keys move. View state: it
    /// goes with the tool and is never written down.
    pub axis: Axis,
    /// When a key last moved one of the three, on egui's clock — the grid
    /// stays up a moment after, as it does under the ruler.
    pub nudged: Option<f64>,
    /// The level tool, when it is armed: one line, then it puts itself down.
    pub level: Option<Level>,
    /// A drag along the angle ruler, and the rubber band it let go of.
    pub ruler: Option<RulerDrag>,
    pub spring: Option<Spring>,
    /// The rectangle the drag in hand started from — for a sweep, the empty
    /// one at the press. Every frame of the drag is worked out from it rather
    /// than from the frame before, which is what lets a side dragged past its
    /// opposite flip and come back without losing the side that stayed put.
    pub origin: Rect,
    /// The ratio the lock holds, and whether it is holding it.
    pub aspect: Aspect,
    pub locked: bool,
    /// The frame's own aspect, which is what [`Aspect::Original`] means.
    pub original: f32,
    /// The ratio menu above the band, while it is open.
    pub menu: bool,
    /// A ratio being typed into the band, while it is.
    pub field: Option<String>,
    /// When `0` last put the rectangle back, so a second one straight after
    /// can put the geometry back too ([`CropState::reset`]).
    pub reset_at: Option<Instant>,
}

/// How close, in screen points, the pointer has to be to a handle. Kept a
/// little ahead of half of [`HANDLE_LEN`], so the target still reaches past
/// what is drawn rather than falling short of it.
pub const HANDLE_GRAB: f32 = 18.0;
/// A crop smaller than this in either axis is not a crop.
const MIN_SIDE: f32 = 8.0;

impl CropState {
    /// Start cropping. An existing crop is picked back up; otherwise the whole
    /// picture is the starting rectangle, which is what makes the first drag
    /// on a corner feel like cropping rather than like drawing.
    ///
    /// `bounds` is the frame at `geometry`, the straighten and keystones the
    /// document has — the default crop, not the limit of one.
    pub fn start(existing: Option<Rect>, bounds: Rect, geometry: impl Into<Geometry>) -> CropState {
        let rect = existing.unwrap_or(bounds);
        let g = geometry.into();
        CropState {
            rect,
            drag: None,
            sweeping: false,
            before: rect,
            angle: g.degrees,
            vertical: g.vertical,
            horizontal: g.horizontal,
            axis: Axis::Rotate,
            nudged: None,
            level: None,
            ruler: None,
            spring: None,
            origin: rect,
            aspect: Aspect::Original,
            locked: false,
            original: bounds.width() / bounds.height().max(1e-6),
            menu: false,
            field: None,
            reset_at: None,
        }
    }

    /// The same, with the lock as the user left it. Nothing is refitted: a
    /// crop that is not at the ratio stays as it is until it is touched, and
    /// a picture with no crop yet is the whole frame until the first drag —
    /// opening the tool to look is not a request to crop.
    pub fn with_aspect(mut self, aspect: Aspect, locked: bool) -> CropState {
        self.aspect = aspect;
        self.locked = locked;
        self
    }

    /// The ratio the lock is holding, if it is.
    pub fn ratio(&self) -> Option<f32> {
        self.locked.then(|| self.aspect.value(self.original))
    }

    /// Pick a ratio: the lock goes on, and the rectangle becomes the largest
    /// of that ratio inside the one in hand, on the same center — which, with
    /// no crop yet, is inside the frame. Picking the ratio already held does
    /// the same, which is what makes it a way back to the ratio after a crop
    /// was dragged freely.
    pub fn set_aspect(&mut self, aspect: Aspect) {
        self.aspect = aspect;
        self.locked = true;
        self.menu = false;
        self.field = None;
        self.drag = None;
        self.sweeping = false;
        let ratio = aspect.value(self.original);
        self.rect = fit_ratio(self.rect, ratio);
        self.before = self.rect;
    }

    /// The lock button and its key. Turning it on holds the rectangle to the
    /// ratio it names there and then, as picking that ratio would — a lock
    /// that says 4:5 over a crop that is not is a label that lies.
    pub fn toggle_lock(&mut self) {
        match self.locked {
            true => self.locked = false,
            false => self.set_aspect(self.aspect),
        }
    }

    /// Put away whichever of the ratio menu and the ratio field is open —
    /// `Esc`'s first rung while the crop tool is out. False when neither was.
    pub fn close_aspect_ui(&mut self) -> bool {
        let open = self.menu || self.field.is_some();
        self.menu = false;
        self.field = None;
        open
    }

    /// Turn to `degrees` (`dlv_doc::edit::straighten_clamped`) on a picture whose whole
    /// grid is `full`, carrying the rectangle along ([`CropState::set_geometry`]).
    /// False when the angle did not move.
    pub fn set_angle(&mut self, degrees: f64, full: Rect) -> bool {
        self.set_geometry(
            Geometry {
                degrees,
                ..self.geometry()
            },
            full,
        )
    }

    /// The straighten and the keystones in hand.
    pub fn geometry(&self) -> Geometry {
        Geometry {
            degrees: self.angle,
            vertical: self.vertical,
            horizontal: self.horizontal,
        }
    }

    /// [`CropState::set_angle`] for all three: each held to its control's
    /// range and step, and the rectangle carried onto the picture they
    /// leave. A rectangle that was the frame — nothing cropped yet — is the
    /// new frame; any other keeps its center and size where the new picture
    /// covers them, and otherwise shrinks about its center, or moves to the
    /// nearest place its shape fits, only as far as it has to
    /// (`dlv_doc::edit::Outline::carry`). The level, the guided upright and
    /// every key and ruler come through here. False when nothing moved.
    pub fn set_geometry(&mut self, g: Geometry, full: Rect) -> bool {
        let next = g.clamped();
        if next == self.geometry() {
            return false;
        }
        let from = frame_in(full, self.geometry());
        let to = Bounds::of(full, next);
        let carry = |r: Rect| match r.near(from, FRAME_TOLERANCE) {
            true => to.frame,
            false => to.outline().carry(r),
        };
        self.rect = carry(self.rect);
        self.before = carry(self.before);
        self.angle = next.degrees;
        self.vertical = next.vertical;
        self.horizontal = next.horizontal;
        true
    }

    /// `0`, at `now`, on a picture whose whole grid is `full`: the rectangle
    /// back to the frame at the geometry in hand, and nothing else; and a `0`
    /// within [`RESET_TWICE`] of the one before it the turn and both
    /// keystones back to zero as well, with the rectangle the frame of the
    /// level picture. The look, the orientation and the marks are not the
    /// crop tool's, and are never touched. True when it was the second.
    pub fn reset(&mut self, full: Rect, now: Instant) -> bool {
        let again = self
            .reset_at
            .is_some_and(|at| now.saturating_duration_since(at) <= RESET_TWICE);
        self.drag = None;
        self.sweeping = false;
        if again {
            self.reset_at = None;
            self.angle = 0.0;
            self.vertical = 0.0;
            self.horizontal = 0.0;
            self.ruler = None;
            self.spring = None;
        } else {
            self.reset_at = Some(now);
        }
        let frame = frame_in(full, self.geometry());
        self.rect = frame;
        self.before = frame;
        self.origin = frame;
        again
    }

    /// The value the selected [`Axis`] has in hand.
    pub fn axis_value(&self) -> f64 {
        match self.axis {
            Axis::Rotate => self.angle,
            Axis::Vertical => self.vertical,
            Axis::Horizontal => self.horizontal,
        }
    }

    /// Set the selected axis to `value`, the other two kept.
    pub fn set_axis_value(&mut self, value: f64, full: Rect) -> bool {
        let mut g = self.geometry();
        match self.axis {
            Axis::Rotate => g.degrees = value,
            Axis::Vertical => g.vertical = value,
            Axis::Horizontal => g.horizontal = value,
        }
        self.set_geometry(g, full)
    }
}

/// The straightened frame at `geometry` (an angle alone will do) of a picture
/// whose grid is `full` — `full` itself when level and unkeystoned, exactly,
/// so every unstraightened crop compares as it always did.
pub fn frame_in(full: Rect, geometry: impl Into<Geometry>) -> Rect {
    let g = geometry.into();
    if g.is_identity() {
        return full;
    }
    let f = Straighten::of(g, full.width(), full.height()).frame();
    Rect {
        x0: full.x0 + f.x0,
        y0: full.y0 + f.y0,
        x1: full.x0 + f.x1,
        y1: full.y0 + f.y1,
    }
}

/// Which handle `pos` (screen points) is over, if any.
pub fn hit(rect: Rect, mapping: &Mapping, pos: egui::Pos2) -> Option<Handle> {
    for &handle in Handle::EDGES {
        let at = mapping.to_screen(handle.position(rect));
        if (at - pos).length() <= HANDLE_GRAB {
            return Some(handle);
        }
    }
    let screen = mapping.rect_to_screen(rect);
    screen.contains(pos).then_some(Handle::Inside)
}

/// One frame of the crop tool. Returns true when the pointer belongs to it.
pub fn update(
    state: &mut EditState,
    mapping: &Mapping,
    pointer: &Pointer,
    bounds: impl Into<Bounds>,
) -> bool {
    let b = bounds.into();
    let Some(crop) = &mut state.crop else {
        return false;
    };
    let Some(pos) = pointer.pos else {
        crop.drag = None;
        return false;
    };
    // Held to the picture: a press past a corrected picture's edge — on the
    // blank round it — is taken as the nearest point that is picture, which
    // is where a sweep from there starts.
    let at = b.point(clamp(mapping.to_image(pos), b.rect));

    if pointer.pressed {
        // Nothing is cropped yet, so there is no "inside" to drag: the whole
        // picture is the rectangle, moving it is a no-op against its own
        // bounds, and a press in the middle can only sensibly mean "start a
        // new rectangle here". Once something *is* cropped, the middle goes
        // back to meaning move — which is when moving does something. The
        // frame of a keystoned picture is the exception that proves it: the
        // keystone left room round it, moving it does something, and the
        // middle moves it.
        let uncropped = crop.rect == b.frame && !b.can_move(crop.rect);
        crop.before = crop.rect;
        // A press anywhere on the picture puts the ratio menu and field away,
        // as a click off any menu does.
        crop.close_aspect_ui();
        match hit(crop.rect, mapping, pos) {
            Some(Handle::Inside) if uncropped => {
                crop.rect = Rect::from_corners(at, at);
                crop.drag = Some((Handle::BottomRight, Point::default()));
                crop.sweeping = true;
            }
            Some(handle) => {
                let anchor = handle.position(crop.rect);
                crop.drag = Some((handle, Point::new(at.x - anchor.x, at.y - anchor.y)));
                crop.sweeping = false;
            }
            // A press outside the rectangle sweeps a brand-new one — the same
            // gesture as every crop tool ever made.
            None => {
                crop.rect = Rect::from_corners(at, at);
                crop.drag = Some((Handle::BottomRight, Point::default()));
                crop.sweeping = true;
            }
        }
        crop.origin = crop.rect;
        return true;
    }

    let Some((handle, grab)) = crop.drag else {
        // Not dragging, but the crop tool still owns the pointer so a click
        // cannot fall through and pan the picture out from under the crop.
        return true;
    };
    let target = Point::new(at.x - grab.x, at.y - grab.y);
    crop.rect = match crop.ratio() {
        Some(ratio) => moved_locked(crop.origin, handle, target, &b, ratio, !crop.sweeping),
        None => moved(crop.origin, handle, target, &b),
    };
    if pointer.released || !pointer.down {
        let swept = crop.sweeping;
        crop.drag = None;
        crop.sweeping = false;
        if crop.rect.width() < MIN_SIDE || crop.rect.height() < MIN_SIDE {
            // A *sweep* that produced nothing is a click, and a click means
            // the whole picture rather than a 1 px crop nobody can grab. An
            // **adjustment** of a crop that already exists means no such
            // thing: dragging the right edge onto the left one is a crop that
            // went too far, not a request to throw the crop away — so it gets
            // the same [`MIN_SIDE`] floor the keyboard nudge has always had.
            //
            // A locked adjustment already kept its floor while it was dragged
            // (`moved_locked`), at the ratio; flooring it again here, one side
            // at a time, could only take the ratio away.
            crop.rect = match (swept, crop.locked) {
                (true, _) => b.frame,
                (false, false) => floored(crop.rect, handle, &b),
                (false, true) => crop.rect,
            };
        }
    }
    true
}

/// [`moved`] with the aspect held: a corner keeps the ratio with the opposite
/// corner where it was, a side moves as the arrow keys move it — the other
/// axis in or out by half each way about the rectangle's center — and the
/// middle moves the rectangle as it always does. A sweep is a corner whose
/// opposite is the press.
///
/// `r` is the rectangle the drag started from (`CropState::origin`), so the
/// whole drag is one function of where the pointer is now.
fn moved_locked(
    r: Rect,
    handle: Handle,
    to: Point,
    bounds: &Bounds,
    ratio: f32,
    floor: bool,
) -> Rect {
    let c = r.center();
    let corner =
        |anchor: Point, toward: (f32, f32)| locked_corner(anchor, to, toward, ratio, bounds, floor);
    match handle {
        Handle::Inside => moved(r, handle, to, bounds),
        Handle::TopLeft => corner(Point::new(r.x1, r.y1), (-1.0, -1.0)),
        Handle::TopRight => corner(Point::new(r.x0, r.y1), (1.0, -1.0)),
        Handle::BottomRight => corner(Point::new(r.x0, r.y0), (1.0, 1.0)),
        Handle::BottomLeft => corner(Point::new(r.x1, r.y0), (-1.0, 1.0)),
        // A side dragged past the one opposite it carries on out the other
        // side of it, as the unlocked drag flips.
        Handle::Top | Handle::Bottom => {
            let fixed = if handle == Handle::Top { r.y1 } else { r.y0 };
            let toward = if handle == Handle::Top { -1.0 } else { 1.0 };
            let dir = match to.y - fixed {
                d if d > 0.0 => 1.0,
                d if d < 0.0 => -1.0,
                _ => toward,
            };
            locked_side(fixed, to.y, dir, c.x, false, ratio, bounds, floor)
        }
        Handle::Left | Handle::Right => {
            let fixed = if handle == Handle::Left { r.x1 } else { r.x0 };
            let toward = if handle == Handle::Left { -1.0 } else { 1.0 };
            let dir = match to.x - fixed {
                d if d > 0.0 => 1.0,
                d if d < 0.0 => -1.0,
                _ => toward,
            };
            locked_side(fixed, to.x, dir, c.y, true, ratio, bounds, floor)
        }
    }
}

/// Push a rectangle that has been dragged flat back out to [`MIN_SIDE`],
/// moving the side the drag was holding and leaving its anchor where it is
/// — and on a corrected picture, slid back onto it if that put it off.
fn floored(r: Rect, handle: Handle, b: &Bounds) -> Rect {
    b.slid(floored_in(r, handle, b.rect))
}

/// [`floored`] against the box alone.
fn floored_in(r: Rect, handle: Handle, bounds: Rect) -> Rect {
    let mut out = r;
    if out.width() < MIN_SIDE {
        if handle.moves_x0() {
            out.x0 = (out.x1 - MIN_SIDE).max(bounds.x0);
            out.x1 = (out.x0 + MIN_SIDE).min(bounds.x1);
        } else {
            out.x1 = (out.x0 + MIN_SIDE).min(bounds.x1);
            out.x0 = (out.x1 - MIN_SIDE).max(bounds.x0);
        }
    }
    if out.height() < MIN_SIDE {
        if handle.moves_y0() {
            out.y0 = (out.y1 - MIN_SIDE).max(bounds.y0);
            out.y1 = (out.y0 + MIN_SIDE).min(bounds.y1);
        } else {
            out.y1 = (out.y0 + MIN_SIDE).min(bounds.y1);
            out.y0 = (out.y1 - MIN_SIDE).max(bounds.y0);
        }
    }
    out
}

/// Apply the live rectangle to the document. A crop that is the whole picture
/// — the frame, on a corrected one — is *no* crop: otherwise `s` would
/// rewrite a file to say the same thing.
pub fn apply(state: &mut EditState, bounds: impl Into<Bounds>) -> bool {
    let b = bounds.into();
    let Some(crop) = state.crop.take() else {
        return false;
    };
    // A commit can land **mid-drag**: keys are not suspended while the pointer
    // is down, so `Enter`, `a`, `g`, `Tab` or `s` can all arrive between the
    // press and the release. A half-swept rectangle is not a crop yet — the
    // rectangle that was there before the sweep began is — and an adjustment
    // still in hand gets the floor its release would have given it.
    let live = match crop.drag {
        Some(_) if crop.sweeping => crop.before,
        Some((handle, _)) => floored(crop.rect, handle, &b),
        None => crop.rect,
    };
    let rect = live.clamped_to(b.rect);
    let whole = rect.near(b.frame, FRAME_TOLERANCE);
    // A locked crop lands in whole pixels at the ratio — but only one that
    // *is* at the ratio. A crop picked back up from before the lock, and
    // never touched, is not this lock's to reshape on the way out.
    let rect = match crop.ratio() {
        Some(ratio) if at_ratio(rect, ratio) => rounded_on(rect, ratio, &b),
        _ => rect,
    };
    let next = if whole { None } else { Some(rect) };
    if next == state.doc.crop && crop.geometry() == state.doc.geometry() {
        return false;
    }
    state.checkpoint();
    state.doc.crop = next;
    state.doc.straighten = crop.angle;
    state.doc.keystone_v = crop.vertical;
    state.doc.keystone_h = crop.horizontal;
    true
}

/// [`round_to_ratio`] inside the box, and then on the picture: whole pixels
/// can put a corner that was on the outline's edge half a pixel past it, and
/// then the rounded rectangle is tried a pixel either way, and failing that
/// the crop keeps the fractions it was dragged to rather than show a blank
/// sliver.
fn rounded_on(r: Rect, ratio: f32, b: &Bounds) -> Rect {
    let rounded = round_to_ratio(r, ratio, b.rect);
    if b.outline.is_none() || b.holds(rounded) {
        return rounded;
    }
    let mut best: Option<(f32, Rect)> = None;
    for dx in [-1.0, 0.0, 1.0] {
        for dy in [-1.0, 0.0, 1.0] {
            let shifted = Rect {
                x0: rounded.x0 + dx,
                y0: rounded.y0 + dy,
                x1: rounded.x1 + dx,
                y1: rounded.y1 + dy,
            };
            let off = dx * dx + dy * dy;
            if b.holds(shifted) && best.is_none_or(|(d, _)| off < d) {
                best = Some((off, shifted));
            }
        }
    }
    best.map_or(r, |(_, s)| s)
}

/// Is `r` at `ratio`, as near as a drag in floating point leaves it? Half a
/// percent: far finer than any two presets are apart, far coarser than a
/// float's error.
fn at_ratio(r: Rect, ratio: f32) -> bool {
    let v = r.width() / r.height().max(1e-6);
    ((v - ratio) / ratio).abs() < 0.005
}

/// Move one handle to `to`, keeping the rectangle on the picture, min-first,
/// and never inverted.
///
/// On a corrected picture each kind of drag has an exact answer, because
/// each is held to a convex set: the middle's center to the centers the
/// rectangle can have ([`dlv_doc::edit::Outline::centers`]), so a move into
/// an edge slides along it rather than stopping dead; a side to the stretch
/// the two sides beside it have in common; and a corner to the part of the
/// picture where both of its neighbors stay on it too. Each takes the point
/// of its set nearest where the pointer is.
fn moved(r: Rect, handle: Handle, to: Point, b: &Bounds) -> Rect {
    let Some(outline) = &b.outline else {
        return moved_in(r, handle, to, b.rect);
    };
    let (x0, y0, x1, y1) = (r.x0, r.y0, r.x1, r.y1);
    let flip = |a: Point, c: Point| Rect::from_corners(a, c);
    match handle {
        Handle::Inside => match b.center_for(r.width(), r.height(), to) {
            Some(c) => at_center(c, r.width(), r.height()),
            None => r,
        },
        Handle::Left | Handle::Right => {
            let Some((lo, hi)) = b.x_range(y0, y1) else {
                return r;
            };
            let x = to.x.clamp(lo, hi);
            match handle {
                Handle::Left => flip(Point::new(x, y0), Point::new(x1, y1)),
                _ => flip(Point::new(x0, y0), Point::new(x, y1)),
            }
        }
        Handle::Top | Handle::Bottom => {
            let Some((lo, hi)) = b.y_range(x0, x1) else {
                return r;
            };
            let y = to.y.clamp(lo, hi);
            match handle {
                Handle::Top => flip(Point::new(x0, y), Point::new(x1, y1)),
                _ => flip(Point::new(x0, y0), Point::new(x1, y)),
            }
        }
        corner => {
            let anchor = match corner {
                Handle::TopLeft => Point::new(x1, y1),
                Handle::TopRight => Point::new(x0, y1),
                Handle::BottomRight => Point::new(x0, y0),
                _ => Point::new(x1, y0),
            };
            let (Some(xs), Some(ys)) = (
                outline.span_x(anchor.y as f64),
                outline.span_y(anchor.x as f64),
            ) else {
                return r;
            };
            let mut room = outline.polygon();
            for (n, k) in [
                ((1.0, 0.0), xs.0),
                ((-1.0, 0.0), -xs.1),
                ((0.0, 1.0), ys.0),
                ((0.0, -1.0), -ys.1),
            ] {
                room = clip_half(&room, n, k);
            }
            match nearest_in(&room, (to.x as f64, to.y as f64)) {
                Some((x, y)) => flip(anchor, Point::new(x as f32, y as f32)),
                None => r,
            }
        }
    }
}

/// [`moved`] against the box alone — all of it, level.
fn moved_in(r: Rect, handle: Handle, to: Point, bounds: Rect) -> Rect {
    if handle == Handle::Inside {
        // Translation: slide, then push back inside rather than clipping —
        // dragging a crop into the edge should stop it, not shrink it.
        let (w, h) = (r.width(), r.height());
        let x0 = (to.x - w / 2.0).clamp(bounds.x0, (bounds.x1 - w).max(bounds.x0));
        let y0 = (to.y - h / 2.0).clamp(bounds.y0, (bounds.y1 - h).max(bounds.y0));
        return Rect {
            x0,
            y0,
            x1: x0 + w,
            y1: y0 + h,
        };
    }
    let mut out = r;
    if handle.moves_x0() {
        out.x0 = to.x.clamp(bounds.x0, bounds.x1);
    }
    if handle.moves_x1() {
        out.x1 = to.x.clamp(bounds.x0, bounds.x1);
    }
    if handle.moves_y0() {
        out.y0 = to.y.clamp(bounds.y0, bounds.y1);
    }
    if handle.moves_y1() {
        out.y1 = to.y.clamp(bounds.y0, bounds.y1);
    }
    // Dragging a side past its opposite flips the rectangle rather than
    // inverting it — again, what every crop tool does.
    Rect::from_corners(Point::new(out.x0, out.y0), Point::new(out.x1, out.y1))
}

fn clamp(p: Point, bounds: Rect) -> Point {
    Point::new(
        p.x.clamp(bounds.x0, bounds.x1),
        p.y.clamp(bounds.y0, bounds.y1),
    )
}

// ── Drawing ────────────────────────────────────────────────────────────────

const SCRIM: egui::Color32 = egui::Color32::from_rgba_premultiplied(0, 0, 0, 130);
const LINE: egui::Color32 = egui::Color32::from_rgb(240, 240, 245);
const GUIDE: egui::Color32 = egui::Color32::from_rgba_premultiplied(190, 190, 200, 110);
/// The handles' size on screen. They were 18 × 3 and were easy to miss —
/// hitting them meant aiming at the grab radius rather than at anything drawn,
/// which is the one thing a handle exists not to make you do. 26 × 4.5 is
/// roughly what every other crop UI on the machine draws.
const HANDLE_LEN: f32 = 26.0;
const HANDLE_THICK: f32 = 4.5;
/// The dark casing drawn under each bar, in points of extra width. Handles are
/// near-white, and a white bar on a white photograph is invisible however big
/// it is — the picture *inside* the rectangle is the one part of the frame the
/// scrim deliberately does not dim.
const HANDLE_CASING: f32 = 2.0;
const CASING: egui::Color32 = egui::Color32::from_rgba_premultiplied(0, 0, 0, 90);

/// The faint line round a corrected picture's edge while the crop tool shows
/// all of it: enough to tell where the picture stops on a dark one, where the
/// dimmed picture and the stage are nearly the same color, and too faint to
/// read as part of the crop.
const OUTLINE_EDGE: egui::Color32 = egui::Color32::from_rgba_premultiplied(70, 70, 76, 70);

/// The crop overlay: everything outside the rectangle dimmed, the rectangle
/// outlined, rule-of-thirds guides inside it, and grabbable handles on it.
///
/// On a corrected picture the mapping shows the outline's whole box, and the
/// part of it the picture does not reach is put back to the stage (`ground`)
/// over the dimming, edged with a faint line — so what is blank reads as
/// blank and what is dimmed reads as picture.
pub fn draw(
    painter: &egui::Painter,
    state: &EditState,
    mapping: &Mapping,
    bounds: &Bounds,
    ground: egui::Color32,
) {
    let Some(crop) = &state.crop else {
        return;
    };
    let painter = painter.with_clip_rect(mapping.screen);
    let r = mapping.rect_to_screen(crop.rect);
    let outer = mapping.screen;

    // Dim what is being cropped away — four bands, so the picture inside the
    // rectangle is untouched rather than drawn twice.
    for band in [
        egui::Rect::from_min_max(outer.left_top(), egui::pos2(outer.right(), r.top())),
        egui::Rect::from_min_max(egui::pos2(outer.left(), r.bottom()), outer.right_bottom()),
        egui::Rect::from_min_max(
            egui::pos2(outer.left(), r.top()),
            egui::pos2(r.left(), r.bottom()),
        ),
        egui::Rect::from_min_max(
            egui::pos2(r.right(), r.top()),
            egui::pos2(outer.right(), r.bottom()),
        ),
    ] {
        if band.is_positive() {
            painter.rect_filled(band, 0, SCRIM);
        }
    }

    if let Some(outline) = &bounds.outline {
        let quad: Vec<(f64, f64)> = outline
            .corners
            .iter()
            .map(|&(x, y)| {
                let p = mapping.to_screen(Point::new(x as f32, y as f32));
                (p.x as f64, p.y as f64)
            })
            .collect();
        let edge = |poly: &[(f64, f64)]| {
            poly.iter()
                .map(|&(x, y)| egui::pos2(x as f32, y as f32))
                .collect::<Vec<_>>()
        };
        // Beyond each edge, the part of the box past it — four convex pieces
        // that overlap at the box's corners, which an opaque fill does not
        // mind.
        let boxed = [
            (outer.left() as f64, outer.top() as f64),
            (outer.right() as f64, outer.top() as f64),
            (outer.right() as f64, outer.bottom() as f64),
            (outer.left() as f64, outer.bottom() as f64),
        ];
        for ((nx, ny), k) in half_planes(&quad) {
            let beyond = clip_half(&boxed, (-nx, -ny), -k);
            if beyond.len() >= 3 {
                painter.add(egui::Shape::convex_polygon(
                    edge(&beyond),
                    ground,
                    egui::Stroke::NONE,
                ));
            }
        }
        painter.add(egui::Shape::closed_line(
            edge(&quad),
            egui::Stroke::new(1.0, OUTLINE_EDGE),
        ));
    }

    // Rule of thirds, only once there is a rectangle worth guiding.
    if !crop.sweeping && r.width() > 40.0 && r.height() > 40.0 {
        let stroke = egui::Stroke::new(1.0, GUIDE);
        for i in 1..3 {
            let x = r.left() + r.width() * i as f32 / 3.0;
            painter.line_segment([egui::pos2(x, r.top()), egui::pos2(x, r.bottom())], stroke);
            let y = r.top() + r.height() * i as f32 / 3.0;
            painter.line_segment([egui::pos2(r.left(), y), egui::pos2(r.right(), y)], stroke);
        }
    }

    painter.rect_stroke(r, 0, egui::Stroke::new(1.0, LINE), egui::StrokeKind::Middle);

    // Handles: bars along the edges rather than dots, because a bar says which
    // way it moves and a dot does not.
    //
    // **Each handle is one polyline, and the casing is a pass of its own.** A
    // corner is an L, not two bars: drawn as two segments it has a seam where
    // they meet, and drawn casing-then-light *per segment* the second segment's
    // casing lands on top of the first segment's light bar — which is the notch
    // Brian photographed. One path per handle gives the corner a real join, and
    // painting every casing before any light bar makes the dark a **border**
    // around the whole set rather than something interleaved with it.
    let len = HANDLE_LEN
        .min(r.width() / 3.0)
        .min(r.height() / 3.0)
        .max(8.0);
    let mut handles: Vec<Vec<egui::Pos2>> = Vec::with_capacity(8);
    for corner in [
        r.left_top(),
        r.right_top(),
        r.right_bottom(),
        r.left_bottom(),
    ] {
        let sx = if corner.x <= r.center().x { 1.0 } else { -1.0 };
        let sy = if corner.y <= r.center().y { 1.0 } else { -1.0 };
        handles.push(vec![
            egui::pos2(corner.x + sx * len, corner.y),
            corner,
            egui::pos2(corner.x, corner.y + sy * len),
        ]);
    }
    for (a, b) in [
        (
            egui::pos2(r.center().x - len / 2.0, r.top()),
            egui::pos2(r.center().x + len / 2.0, r.top()),
        ),
        (
            egui::pos2(r.center().x - len / 2.0, r.bottom()),
            egui::pos2(r.center().x + len / 2.0, r.bottom()),
        ),
        (
            egui::pos2(r.left(), r.center().y - len / 2.0),
            egui::pos2(r.left(), r.center().y + len / 2.0),
        ),
        (
            egui::pos2(r.right(), r.center().y - len / 2.0),
            egui::pos2(r.right(), r.center().y + len / 2.0),
        ),
    ] {
        handles.push(vec![a, b]);
    }
    for (width, ink) in [
        (HANDLE_THICK + HANDLE_CASING * 2.0, CASING),
        (HANDLE_THICK, LINE),
    ] {
        for path in &handles {
            painter.add(egui::Shape::line(
                path.clone(),
                egui::Stroke::new(width, ink),
            ));
        }
    }

    // The size, where it does not fight the picture — and the ratio it is
    // held to, while it is.
    let mut label = format!(
        "{} × {}",
        crop.rect.width().round() as i64,
        crop.rect.height().round() as i64
    );
    if crop.locked {
        label.push_str("  ·  ");
        label.push_str(&crop.aspect.label());
    }
    let galley = painter.layout_no_wrap(label, egui::FontId::proportional(11.0), LINE);
    // The painter is already clipped to the picture and the window, so its
    // clip is what can be seen.
    let place = size_label_place(galley.size(), r, painter.clip_rect());
    if place.inside {
        // Over the picture, on the straightener's pill, so it reads on any
        // image.
        let drop = egui::vec2(0.0, 1.0);
        let round = egui::CornerRadius::same((place.backing.height() / 2.0) as u8);
        painter.rect_filled(
            place.backing.translate(drop),
            round,
            egui::Color32::from_black_alpha(50),
        );
        painter.rect_filled(
            place.backing,
            round,
            egui::Color32::from_rgba_unmultiplied(22, 22, 30, 225),
        );
    }
    painter.galley(place.text, galley, LINE);
}

/// Where the size label goes, worked out from its text's size alone.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LabelPlace {
    /// The text's top-left corner.
    text: egui::Pos2,
    /// The pill behind it, used only when it is inside the frame.
    backing: egui::Rect,
    /// True when there was no room above the frame.
    inside: bool,
}

/// How far the label sits above the frame's top edge.
const LABEL_ABOVE: f32 = 10.0;
/// The pill's padding round the text, as the straightener's pill has.
const LABEL_PAD: egui::Vec2 = egui::vec2(8.0, 4.0);
/// The least space kept between the label and the edge of what is visible.
const LABEL_MARGIN: f32 = 4.0;

/// The size label's place: above the frame when it fits there, otherwise
/// just inside the frame's top edge, below the top handle. Either way it is
/// centered on the frame and pushed sideways to stay within `visible`.
fn size_label_place(text: egui::Vec2, frame: egui::Rect, visible: egui::Rect) -> LabelPlace {
    let above_top = frame.top() - LABEL_ABOVE - text.y;
    let inside = above_top < visible.top() + LABEL_MARGIN;
    let size = text + LABEL_PAD * 2.0;
    let half = if inside { size.x } else { text.x } / 2.0;
    // Centered on the frame, then held inside what can be seen. A label wider
    // than the window stays centered on it.
    let (lo, hi) = (
        visible.left() + LABEL_MARGIN + half,
        visible.right() - LABEL_MARGIN - half,
    );
    let x = if lo <= hi {
        frame.center().x.clamp(lo, hi)
    } else {
        visible.center().x
    };
    if inside {
        // Clear of the top handle and its casing. A frame whose top is off
        // the window keeps the label at the window's top.
        let top = frame.top().max(visible.top()) + HANDLE_THICK / 2.0 + HANDLE_CASING + 6.0;
        let backing = egui::Rect::from_min_size(egui::pos2(x - size.x / 2.0, top), size);
        LabelPlace {
            text: backing.min + LABEL_PAD,
            backing,
            inside,
        }
    } else {
        let min = egui::pos2(x - text.x / 2.0, above_top);
        LabelPlace {
            text: min,
            backing: egui::Rect::from_min_size(min, text),
            inside,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn bounds() -> Rect {
        Rect::from_size(400.0, 300.0)
    }

    fn mapping() -> Mapping {
        Mapping {
            screen: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0)),
            content: bounds(),
        }
    }

    fn state() -> EditState {
        let mut s = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        s.tool = super::super::Tool::Crop;
        s.crop = Some(CropState::start(None, bounds(), 0.0));
        s
    }

    fn press(x: f32, y: f32) -> Pointer {
        Pointer {
            pos: Some(egui::pos2(x, y)),
            down: true,
            pressed: true,
            released: false,
            double: false,
            shift: false,
        }
    }
    fn hold(x: f32, y: f32) -> Pointer {
        Pointer {
            pos: Some(egui::pos2(x, y)),
            down: true,
            pressed: false,
            released: false,
            double: false,
            shift: false,
        }
    }
    fn release(x: f32, y: f32) -> Pointer {
        Pointer {
            pos: Some(egui::pos2(x, y)),
            down: false,
            pressed: false,
            released: true,
            double: false,
            shift: false,
        }
    }

    #[test]
    fn cropping_starts_as_the_whole_picture() {
        let s = state();
        assert_eq!(s.crop.as_ref().expect("crop").rect, bounds());
    }

    #[test]
    fn dragging_a_corner_handle_resizes_from_that_corner() {
        let mut s = state();
        let m = mapping();
        // Grab the top-left corner and pull it in.
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(100.0, 60.0), bounds());
        assert_eq!(
            s.crop.as_ref().expect("crop").rect,
            Rect {
                x0: 100.0,
                y0: 60.0,
                x1: 400.0,
                y1: 300.0
            }
        );
    }

    #[test]
    fn dragging_an_edge_handle_moves_only_that_edge() {
        let mut s = state();
        let m = mapping();
        // The right edge handle is at (400, 150).
        update(&mut s, &m, &press(400.0, 150.0), bounds());
        update(&mut s, &m, &release(250.0, 40.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        assert_eq!(
            r,
            Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 250.0,
                y1: 300.0
            }
        );
    }

    #[test]
    fn a_press_outside_sweeps_a_fresh_rectangle() {
        let mut s = state();
        let m = mapping();
        // Shrink first so there *is* an outside.
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(200.0, 150.0), bounds());
        // Now press well inside the remaining picture but outside the crop.
        update(&mut s, &m, &press(210.0, 30.0), bounds());
        assert!(s.crop.as_ref().expect("crop").sweeping);
        update(&mut s, &m, &hold(380.0, 120.0), bounds());
        update(&mut s, &m, &release(380.0, 120.0), bounds());
        assert_eq!(
            s.crop.as_ref().expect("crop").rect,
            Rect {
                x0: 210.0,
                y0: 30.0,
                x1: 380.0,
                y1: 120.0
            }
        );
    }

    /// The first drag on a fresh crop sweeps a rectangle, because there is
    /// nothing to move yet — the whole picture cannot be dragged off itself.
    #[test]
    fn the_first_drag_sweeps_rather_than_moving_the_whole_picture() {
        let mut s = state();
        let m = mapping();
        update(&mut s, &m, &press(120.0, 100.0), bounds());
        assert!(s.crop.as_ref().expect("crop").sweeping);
        update(&mut s, &m, &hold(300.0, 220.0), bounds());
        update(&mut s, &m, &release(300.0, 220.0), bounds());
        assert_eq!(
            s.crop.as_ref().expect("crop").rect,
            Rect {
                x0: 120.0,
                y0: 100.0,
                x1: 300.0,
                y1: 220.0
            }
        );
        // …and once there *is* a crop, the middle moves it again.
        let center = s.crop.as_ref().expect("crop").rect.center();
        update(&mut s, &m, &press(center.x, center.y), bounds());
        assert!(!s.crop.as_ref().expect("crop").sweeping);
    }

    #[test]
    fn dragging_the_middle_moves_the_whole_rectangle_and_stops_at_the_edge() {
        let mut s = state();
        let m = mapping();
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(100.0, 100.0), bounds());
        // A 300×200 rect at (100,100). Grab its middle and shove it right.
        let center = s.crop.as_ref().expect("crop").rect.center();
        update(&mut s, &m, &press(center.x, center.y), bounds());
        update(&mut s, &m, &release(9000.0, 9000.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        assert_eq!((r.width(), r.height()), (300.0, 200.0), "size changed");
        assert_eq!((r.x1, r.y1), (400.0, 300.0), "did not stop at the edge");
    }

    #[test]
    fn dragging_a_side_past_its_opposite_flips_rather_than_inverting() {
        let mut s = state();
        let m = mapping();
        update(&mut s, &m, &press(400.0, 150.0), bounds()); // right edge
        update(&mut s, &m, &release(0.0, 0.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        assert!(r.x1 >= r.x0, "{r:?}");
    }

    #[test]
    fn a_click_that_sweeps_nothing_goes_back_to_the_whole_picture() {
        let mut s = state();
        let m = mapping();
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(150.0, 150.0), bounds());
        // A bare click outside the crop (which now starts at 150, 150).
        update(&mut s, &m, &press(40.0, 40.0), bounds());
        update(&mut s, &m, &release(40.0, 40.0), bounds());
        assert_eq!(s.crop.as_ref().expect("crop").rect, bounds());
    }

    /// Adjusting an existing crop until the dragged edge meets its opposite is
    /// a crop that went too far, not a request to throw the crop away — the
    /// pointer gets the same [`MIN_SIDE`] floor the arrow keys have.
    #[test]
    fn dragging_an_edge_onto_its_opposite_keeps_a_crop() {
        let mut s = state();
        let m = mapping();
        // A real crop first.
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(100.0, 60.0), bounds());
        // Now pull its left edge (at x = 100) onto the right one.
        update(&mut s, &m, &press(100.0, 180.0), bounds());
        update(&mut s, &m, &hold(399.0, 180.0), bounds());
        update(&mut s, &m, &release(399.0, 180.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        assert_ne!(r, bounds(), "an adjustment threw the whole crop away");
        assert!(r.width() >= MIN_SIDE, "{r:?}");
        assert_eq!(r.y0, 60.0, "the sides nobody dragged moved");
        assert_eq!(r.x1, 400.0);
    }

    /// `Enter` (and `a`, `g`, `Tab`, `s`) are not suspended while the button is
    /// down, so a commit can land halfway through a sweep. A sweep that has not
    /// been let go of is not a crop yet.
    #[test]
    fn committing_halfway_through_a_sweep_is_not_a_crop() {
        let mut s = state();
        let m = mapping();
        // Mouse down starts a 0 × 0 rectangle…
        update(&mut s, &m, &press(120.0, 100.0), bounds());
        assert!(s.crop.as_ref().expect("crop").sweeping);
        // …and Enter arrives before the button comes up.
        assert!(!apply(&mut s, bounds()), "a 0 × 0 crop was applied");
        assert!(s.doc.crop.is_none());
        assert!(!s.is_dirty());
    }

    /// The same mid-sweep commit over a crop that already exists keeps *that*
    /// crop rather than replacing it with the rectangle under the pointer.
    #[test]
    fn committing_halfway_through_a_sweep_keeps_the_crop_that_was_there() {
        let mut s = state();
        let m = mapping();
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(100.0, 60.0), bounds());
        let existing = s.crop.as_ref().expect("crop").rect;
        // A press outside it starts a fresh sweep; Enter lands mid-drag.
        update(&mut s, &m, &press(20.0, 20.0), bounds());
        update(&mut s, &m, &hold(23.0, 22.0), bounds());
        assert!(apply(&mut s, bounds()));
        assert_eq!(s.doc.crop, Some(existing));
    }

    #[test]
    fn applying_the_whole_picture_is_no_crop_at_all() {
        let mut s = state();
        assert!(!apply(&mut s, bounds()));
        assert!(s.doc.crop.is_none());
        assert!(!s.is_dirty());
    }

    #[test]
    fn applying_a_real_crop_is_one_undo_step() {
        let mut s = state();
        let m = mapping();
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(40.0, 30.0), bounds());
        assert!(apply(&mut s, bounds()));
        assert_eq!(
            s.doc.crop,
            Some(Rect {
                x0: 40.0,
                y0: 30.0,
                x1: 400.0,
                y1: 300.0
            })
        );
        assert!(s.crop.is_none());
        assert!(s.undo());
        assert!(s.doc.crop.is_none());
    }

    /// Esc during a crop throws the live rectangle away and leaves the
    /// document alone (§5's layered Esc).
    #[test]
    fn canceling_a_crop_leaves_the_document_untouched() {
        let mut s = state();
        let m = mapping();
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(40.0, 30.0), bounds());
        assert!(s.cancel());
        assert!(s.crop.is_none());
        assert!(s.doc.crop.is_none());
        assert!(!s.is_dirty());
    }

    /// The keyboard crop, delightvideo's frame mode: an arrow cuts that edge,
    /// Alt grows it back, Shift is 1 px and Ctrl is 100.
    #[test]
    fn arrow_keys_cut_the_edge_they_point_at() {
        let b = bounds();
        assert_eq!(nudge_step(false, false), 10.0);
        assert_eq!(nudge_step(true, false), 1.0);
        assert_eq!(nudge_step(false, true), 100.0);

        let r = nudge(b, Edge::Top, 10.0, b);
        assert_eq!((r.y0, r.y1, r.x0, r.x1), (10.0, 300.0, 0.0, 400.0));
        let r = nudge(r, Edge::Bottom, 40.0, b);
        assert_eq!(r.y1, 260.0);
        let r = nudge(r, Edge::Left, 25.0, b);
        assert_eq!(r.x0, 25.0);
        let r = nudge(r, Edge::Right, 25.0, b);
        assert_eq!(r.x1, 375.0);
        // Alt is a negative delta, and it stops at the source's own edge.
        let r = nudge(r, Edge::Right, -1000.0, b);
        assert_eq!(r.x1, 400.0);
        // …and a side can never be cut past its opposite.
        let r = nudge(r, Edge::Top, 10_000.0, b);
        assert!(r.y1 - r.y0 >= MIN_SIDE, "{r:?}");
        assert!(r.y0 < r.y1);
    }

    fn ratio_of(r: Rect) -> f32 {
        r.width() / r.height()
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    fn locked(aspect: Aspect) -> EditState {
        let mut s = state();
        let c = s.crop.take().expect("crop");
        s.crop = Some(c.with_aspect(aspect, true));
        s
    }

    /// Each arrow moves its edge and takes the other axis in or out by half
    /// each way about the center, so the ratio holds.
    #[test]
    fn a_locked_nudge_holds_the_ratio_about_the_center() {
        let b = bounds();
        // 4:3 is the frame's own; start from a crop well inside it.
        let r = Rect {
            x0: 100.0,
            y0: 75.0,
            x1: 300.0,
            y1: 225.0,
        };
        let ratio = 4.0 / 3.0;
        // Top down by 15: 15 shorter, 20 narrower, 10 off each side.
        let t = nudge_locked(r, Edge::Top, 15.0, b, ratio);
        assert_eq!((t.y0, t.y1), (90.0, 225.0));
        assert!(close(t.x0, 110.0) && close(t.x1, 290.0), "{t:?}");
        assert!(close(ratio_of(t), ratio));
        // Bottom up: the top stays, the sides come in about the same center.
        let t = nudge_locked(r, Edge::Bottom, 15.0, b, ratio);
        assert_eq!((t.y0, t.y1), (75.0, 210.0));
        assert!(close(t.center().x, 200.0) && close(ratio_of(t), ratio));
        // Left in by 20: 15 shorter, 7.5 off the top and the bottom.
        let t = nudge_locked(r, Edge::Left, 20.0, b, ratio);
        assert_eq!((t.x0, t.x1), (120.0, 300.0));
        assert!(close(t.y0, 82.5) && close(t.y1, 217.5), "{t:?}");
        let t = nudge_locked(r, Edge::Right, 20.0, b, ratio);
        assert_eq!((t.x0, t.x1), (100.0, 280.0));
        assert!(close(t.center().y, 150.0) && close(ratio_of(t), ratio));
        // Alt grows: the right edge out, the height out about its center.
        let t = nudge_locked(r, Edge::Right, -40.0, b, ratio);
        assert_eq!(t.x1, 340.0);
        assert!(close(t.y0, 60.0) && close(t.y1, 240.0));
    }

    /// Growing into the frame's edge slides the rectangle back from it; once
    /// there is no room across for the ratio, the edge stops.
    #[test]
    fn a_locked_nudge_slides_off_the_frame_and_stops_at_it() {
        let b = bounds(); // 400 × 300
        let ratio = 1.0;
        // A square hard against the top.
        let r = Rect {
            x0: 150.0,
            y0: 0.0,
            x1: 250.0,
            y1: 100.0,
        };
        // Grow the left edge: 40 wider means 40 taller, which cannot go up,
        // so it all goes down.
        let t = nudge_locked(r, Edge::Left, -40.0, b, ratio);
        assert_eq!((t.x0, t.x1), (110.0, 250.0));
        assert_eq!((t.y0, t.y1), (0.0, 140.0));
        // Grow the top far past the frame: it stops where the frame's
        // height runs out, and the square is the frame's height.
        let t = nudge_locked(r, Edge::Bottom, -1000.0, b, ratio);
        assert_eq!((t.y0, t.y1), (0.0, 300.0));
        assert!(
            close(t.width(), 300.0) && t.x0 >= 0.0 && t.x1 <= 400.0,
            "{t:?}"
        );
        // …and grown wider still, a 1:1 crop of a 4:3 frame cannot get
        // wider than the frame is tall: the nudge does nothing.
        let wide = Rect {
            x0: 50.0,
            y0: 0.0,
            x1: 350.0,
            y1: 300.0,
        };
        assert_eq!(nudge_locked(wide, Edge::Left, -10.0, b, ratio), wide);
        // Cut far past the opposite side, it floors at a crop you can see.
        let t = nudge_locked(r, Edge::Top, 10_000.0, b, ratio);
        assert!(t.width() >= MIN_SIDE && t.height() >= MIN_SIDE && close(ratio_of(t), 1.0));
    }

    /// The same against a straightened frame, whose edges are not whole
    /// pixels and are not the grid's.
    #[test]
    fn a_locked_nudge_stays_inside_a_straightened_frame() {
        let full = Rect::from_size(600.0, 400.0);
        let f = frame_in(full, 10.0);
        let ratio = 3.0 / 2.0;
        let r = fit_ratio(f, ratio);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            for delta in [12.0, -12.0, -10_000.0] {
                let t = nudge_locked(r, edge, delta, f, ratio);
                assert!(
                    t.x0 >= f.x0 - 1e-3
                        && t.y0 >= f.y0 - 1e-3
                        && t.x1 <= f.x1 + 1e-3
                        && t.y1 <= f.y1 + 1e-3,
                    "{edge:?} {delta}: {t:?} outside {f:?}"
                );
                assert!(close(ratio_of(t), ratio), "{edge:?} {delta}: {t:?}");
            }
        }
    }

    /// A corner keeps the ratio with the opposite corner where it was; an
    /// edge moves as the nudge does; the middle still just moves.
    #[test]
    fn locked_drags_hold_the_ratio() {
        let m = mapping();
        let mut s = locked(Aspect::Ratio(1.0, 1.0));
        // A real square crop first, through the menu's refit.
        s.crop
            .as_mut()
            .expect("crop")
            .set_aspect(Aspect::Ratio(1.0, 1.0));
        assert_eq!(
            s.crop.as_ref().expect("crop").rect,
            Rect {
                x0: 50.0,
                y0: 0.0,
                x1: 350.0,
                y1: 300.0
            }
        );
        // The bottom-right corner pulled in, more across than up: the corner
        // is the point on the square's diagonal nearest the pointer, and the
        // top-left stays.
        update(&mut s, &m, &press(350.0, 300.0), bounds());
        update(&mut s, &m, &hold(250.0, 280.0), bounds());
        update(&mut s, &m, &release(250.0, 280.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        assert_eq!((r.x0, r.y0), (50.0, 0.0));
        assert!(close(r.width(), 240.0) && close(r.height(), 240.0), "{r:?}");
        // Straight across alone still shrinks it: half the pull, both ways.
        update(&mut s, &m, &press(290.0, 240.0), bounds());
        update(&mut s, &m, &release(250.0, 240.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        assert!(close(r.width(), 220.0) && close(r.height(), 220.0), "{r:?}");
        // The right edge pulled out: wider, and taller about the center.
        update(&mut s, &m, &press(270.0, 110.0), bounds());
        update(&mut s, &m, &release(320.0, 160.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        assert_eq!((r.x0, r.x1), (50.0, 320.0));
        assert!(
            close(r.height(), 270.0) && close(r.center().y, 135.0),
            "{r:?}"
        );
        // The middle: same size, moved.
        let c = r.center();
        update(&mut s, &m, &press(c.x, c.y), bounds());
        update(&mut s, &m, &release(c.x + 30.0, c.y), bounds());
        let moved = s.crop.as_ref().expect("crop").rect;
        assert!(close(moved.width(), r.width()) && close(moved.x0, r.x0 + 30.0));
    }

    /// A corner dragged into the frame's far side stops at the largest
    /// rectangle of the ratio that fits from its anchor.
    #[test]
    fn a_locked_corner_stops_at_the_frame() {
        let m = mapping();
        let mut s = locked(Aspect::Ratio(1.0, 1.0));
        let c = s.crop.as_mut().expect("crop");
        c.rect = Rect {
            x0: 100.0,
            y0: 100.0,
            x1: 200.0,
            y1: 200.0,
        };
        update(&mut s, &m, &press(200.0, 200.0), bounds());
        update(&mut s, &m, &release(9000.0, 9000.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        // 200 down to the frame's bottom; the square is 200 across.
        assert_eq!(
            r,
            Rect {
                x0: 100.0,
                y0: 100.0,
                x1: 300.0,
                y1: 300.0
            }
        );
    }

    /// A sweep from empty picture is held to the ratio from its first corner,
    /// whichever way it goes.
    #[test]
    fn a_locked_sweep_keeps_the_ratio_from_its_press() {
        let m = mapping();
        let mut s = locked(Aspect::Ratio(16.0, 9.0));
        update(&mut s, &m, &press(300.0, 200.0), bounds());
        assert!(s.crop.as_ref().expect("crop").sweeping);
        update(&mut s, &m, &hold(200.0, 100.0), bounds());
        update(&mut s, &m, &hold(140.0, 110.0), bounds());
        update(&mut s, &m, &release(140.0, 110.0), bounds());
        let r = s.crop.as_ref().expect("crop").rect;
        assert_eq!(
            (r.x1, r.y1),
            (300.0, 200.0),
            "the press stays a corner: {r:?}"
        );
        assert!(
            close(r.width(), 160.0) && close(ratio_of(r), 16.0 / 9.0),
            "{r:?}"
        );
    }

    /// Unlocked too, a sweep up and to the left keeps the corner it was
    /// pressed on — every frame is worked out from where the drag began.
    #[test]
    fn a_sweep_up_and_left_keeps_its_anchor() {
        let m = mapping();
        let mut s = state();
        update(&mut s, &m, &press(300.0, 200.0), bounds());
        for (x, y) in [(290.0, 190.0), (250.0, 150.0), (120.0, 60.0)] {
            update(&mut s, &m, &hold(x, y), bounds());
        }
        update(&mut s, &m, &release(120.0, 60.0), bounds());
        assert_eq!(
            s.crop.as_ref().expect("crop").rect,
            Rect {
                x0: 120.0,
                y0: 60.0,
                x1: 300.0,
                y1: 200.0
            }
        );
    }

    /// Picking a ratio refits: the largest of it inside the crop in hand, on
    /// the same center — inside the frame when nothing is cropped yet — and
    /// the lock goes on.
    #[test]
    fn picking_a_ratio_refits_the_crop() {
        let mut s = state();
        let c = s.crop.as_mut().expect("crop");
        assert!(!c.locked);
        c.set_aspect(Aspect::Ratio(4.0, 5.0));
        assert!(c.locked);
        assert_eq!(
            c.rect,
            Rect {
                x0: 80.0,
                y0: 0.0,
                x1: 320.0,
                y1: 300.0
            }
        );
        c.set_aspect(Aspect::Ratio(16.0, 9.0));
        let r = c.rect;
        assert!(
            close(r.width(), 240.0) && close(r.height(), 135.0) && close(r.center().y, 150.0),
            "{r:?}"
        );
        // The original is the frame's own, whatever the frame is.
        c.set_aspect(Aspect::Original);
        assert!(close(ratio_of(c.rect), 4.0 / 3.0));
        // The lock off and on again holds the rectangle to the ratio.
        c.rect = Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 300.0,
        };
        c.toggle_lock();
        assert!(!c.locked);
        c.toggle_lock();
        assert!(c.locked && close(ratio_of(c.rect), 4.0 / 3.0) && close(c.rect.center().x, 50.0));
        // The menu and the field go away with a pick, and with Esc's rung.
        c.menu = true;
        assert!(c.close_aspect_ui() && !c.menu && !c.close_aspect_ui());
    }

    /// The straighten keeps the rectangle's place in the frame, so the ratio
    /// survives the ruler.
    #[test]
    fn a_turn_keeps_a_locked_ratio() {
        let full = Rect::from_size(600.0, 400.0);
        let mut c = CropState::start(None, full, 0.0).with_aspect(Aspect::Ratio(4.0, 5.0), true);
        c.set_aspect(Aspect::Ratio(4.0, 5.0));
        c.set_angle(17.0, full);
        assert!((ratio_of(c.rect) - 0.8).abs() < 1e-3, "{:?}", c.rect);
    }

    #[test]
    fn ratios_parse_from_what_people_type() {
        for (text, want) in [
            ("4:5", Aspect::Ratio(4.0, 5.0)),
            ("4x5", Aspect::Ratio(4.0, 5.0)),
            ("16X9", Aspect::Ratio(16.0, 9.0)),
            ("4/5", Aspect::Ratio(4.0, 5.0)),
            (" 3 : 2 ", Aspect::Ratio(3.0, 2.0)),
            ("4×5", Aspect::Ratio(4.0, 5.0)),
            ("1.25", Aspect::Ratio(1.25, 1.0)),
            ("2.39:1", Aspect::Ratio(2.39, 1.0)),
            ("7", Aspect::Ratio(7.0, 1.0)),
        ] {
            assert_eq!(Aspect::parse(text), Some(want), "{text}");
        }
        for text in [
            "", " ", "abc", "4:", ":5", "0:5", "4:0", "-1", "-4:5", "4:5:6", "1e9", "50:1", "1:50",
            "nan", "inf", "4::5",
        ] {
            assert_eq!(Aspect::parse(text), None, "{text}");
        }
        assert_eq!(Aspect::Original.label(), "Original");
        assert_eq!(Aspect::Ratio(4.0, 5.0).label(), "4:5");
        assert_eq!(Aspect::Ratio(1.25, 1.0).label(), "1.25:1");
        assert_eq!(Aspect::Ratio(2.39, 1.0).label(), "2.39:1");
        // And through the file's pair, the unusable as the original.
        assert_eq!(
            Aspect::from_pair(Aspect::Ratio(9.0, 16.0).to_pair()),
            Aspect::Ratio(9.0, 16.0)
        );
        assert_eq!(Aspect::from_pair(None), Aspect::Original);
        assert_eq!(Aspect::from_pair(Some([0.0, 1.0])), Aspect::Original);
        assert_eq!(Aspect::from_pair(Some([f32::NAN, 1.0])), Aspect::Original);
        assert_eq!(Aspect::from_pair(Some([100.0, 1.0])), Aspect::Original);
    }

    /// Applying a locked crop lands it in whole pixels at the integer size
    /// nearest the ratio, inside the frame — fractional, when straightened.
    #[test]
    fn a_locked_crop_lands_in_whole_pixels_at_its_ratio() {
        let b = bounds();
        // 4:5 from a float rectangle a drag left a hair off.
        let r = round_to_ratio(
            Rect {
                x0: 10.3,
                y0: 20.6,
                x1: 210.1,
                y1: 270.4,
            },
            0.8,
            b,
        );
        assert_eq!((r.width(), r.height()), (200.0, 250.0));
        assert!(
            [r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.fract() == 0.0),
            "{r:?}"
        );
        // A ratio no whole size meets exactly: the nearest one.
        let r = round_to_ratio(Rect::from_size(100.0, 100.0 / 1.7), 1.7, b);
        assert!(((r.width() / r.height()) - 1.7).abs() < 0.02, "{r:?}");
        // Inside a straightened frame, whose edges are fractional.
        let f = frame_in(Rect::from_size(600.0, 400.0), 7.0);
        let r = round_to_ratio(fit_ratio(f, 1.5), 1.5, f);
        assert!(
            r.x0 >= f.x0 && r.y0 >= f.y0 && r.x1 <= f.x1 && r.y1 <= f.y1,
            "{r:?} {f:?}"
        );
        assert!(((r.width() / r.height()) - 1.5).abs() < 0.01);

        // Through apply: the document gets the whole pixels.
        let mut s = locked(Aspect::Ratio(4.0, 5.0));
        let c = s.crop.as_mut().expect("crop");
        c.rect = Rect {
            x0: 10.3,
            y0: 20.6,
            x1: 210.1,
            y1: 270.4,
        };
        assert!(apply(&mut s, bounds()));
        let got = s.doc.crop.expect("cropped");
        assert_eq!((got.width(), got.height()), (200.0, 250.0));
        // …but a crop picked up from before the lock, not at its ratio, is
        // not reshaped on the way out.
        let mut s = locked(Aspect::Ratio(1.0, 1.0));
        let odd = Rect {
            x0: 10.0,
            y0: 10.0,
            x1: 110.5,
            y1: 60.0,
        };
        s.crop.as_mut().expect("crop").rect = odd;
        assert!(apply(&mut s, bounds()));
        assert_eq!(s.doc.crop, Some(odd));
    }

    // ── On a corrected picture ──────────────────────────────────────────

    fn keyed(degrees: f64, vertical: f64) -> Geometry {
        Geometry {
            degrees,
            vertical,
            horizontal: 0.0,
        }
    }

    fn wide() -> Rect {
        Rect::from_size(600.0, 400.0)
    }

    /// The outline's whole box on screen at one point a pixel, as the crop
    /// tool shows a corrected picture.
    fn shown(b: &Bounds) -> Mapping {
        Mapping {
            screen: egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(b.rect.width(), b.rect.height()),
            ),
            content: b.rect,
        }
    }

    /// A grid point, as the screen point the mapping puts it at.
    fn at(m: &Mapping, x: f32, y: f32) -> (f32, f32) {
        let p = m.to_screen(Point::new(x, y));
        (p.x, p.y)
    }

    fn keyed_state(g: Geometry, rect: Rect) -> EditState {
        let mut s = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        s.tool = super::super::Tool::Crop;
        let mut c = CropState::start(None, frame_in(wide(), g), g);
        c.rect = rect;
        s.crop = Some(c);
        s
    }

    fn drag(s: &mut EditState, m: &Mapping, b: &Bounds, from: (f32, f32), to: (f32, f32)) -> Rect {
        update(s, m, &press(from.0, from.1), *b);
        update(s, m, &hold(to.0, to.1), *b);
        update(s, m, &release(to.0, to.1), *b);
        s.crop.as_ref().expect("crop").rect
    }

    /// Level, the bounds are the grid and nothing else — every operation is
    /// the rectangle arithmetic the tests above pin.
    #[test]
    fn a_level_picture_is_bounded_by_its_rectangle() {
        assert_eq!(Bounds::of(wide(), 0.0), Bounds::from(wide()));
        let b = Bounds::of(wide(), keyed(0.0, 60.0));
        assert!(
            b.outline.is_some() && b.rect.y0 < 0.0 && b.rect.width() > 600.0,
            "{b:?}"
        );
        assert!(b.holds(b.frame));
        assert!(
            b.can_move(b.frame),
            "a keystone leaves room round its frame"
        );
    }

    /// Shoved into the picture's edge and past it, a crop slides along the
    /// edge to where the pointer is nearest, rather than stopping where it
    /// first touched: pushed right and a little down on a keystone that
    /// narrows the bottom, it ends on the slanted side well below where the
    /// straight line of the drag first met it.
    #[test]
    fn a_moved_crop_slides_along_the_outline() {
        let g = keyed(0.0, 60.0);
        let b = Bounds::of(wide(), g);
        let m = shown(&b);
        let o = b.outline();
        let start = Rect {
            x0: 250.0,
            y0: 170.0,
            x1: 350.0,
            y1: 230.0,
        };
        let mut s = keyed_state(g, start);
        let c = start.center();
        let r = drag(
            &mut s,
            &m,
            &b,
            at(&m, c.x, c.y),
            at(&m, c.x + 3000.0, c.y + 900.0),
        );
        assert!(b.holds(r), "{r:?}");
        assert_eq!(
            (r.width(), r.height()),
            (100.0, 60.0),
            "a move keeps the size"
        );
        let right = o.span_x(r.y1 as f64).expect("a row").1;
        assert!(
            (r.x1 as f64 - right).abs() < 0.05,
            "on the slanted side: {r:?} vs {right}"
        );
        // Where stopping dead would have left it: the furthest point along
        // the drag's own line.
        let along = |t: f32| Rect {
            x0: start.x0 + 3000.0 * t,
            y0: start.y0 + 900.0 * t,
            x1: start.x1 + 3000.0 * t,
            y1: start.y1 + 900.0 * t,
        };
        let (mut ok, mut bad) = (0.0f32, 1.0f32);
        for _ in 0..40 {
            let mid = (ok + bad) / 2.0;
            if b.holds(along(mid)) {
                ok = mid;
            } else {
                bad = mid;
            }
        }
        assert!(
            r.y0 > along(ok).y0 + 20.0,
            "slid on past the first touch: {r:?} vs {:?}",
            along(ok)
        );
        // Straight up past the top: on the top edge, where the picture is
        // wider than the grid — a crop above the grid's own top.
        let c = r.center();
        let r = drag(&mut s, &m, &b, at(&m, c.x, c.y), at(&m, c.x, c.y - 5000.0));
        assert!(
            b.holds(r) && (r.y0 - b.rect.y0).abs() < 0.05 && r.y0 < 0.0,
            "{r:?}"
        );
    }

    /// A side drawn out past the picture stops on it; a corner stops where
    /// it and both its neighbors are still on it — and either is as far out
    /// as that allows.
    #[test]
    fn a_resized_crop_stops_at_the_outline() {
        let g = keyed(10.0, 60.0);
        let b = Bounds::of(wide(), g);
        let m = shown(&b);
        let o = b.outline();
        let start = Rect {
            x0: 250.0,
            y0: 170.0,
            x1: 350.0,
            y1: 230.0,
        };
        let mut s = keyed_state(g, start);
        let r = drag(&mut s, &m, &b, at(&m, 350.0, 200.0), at(&m, 5000.0, 200.0));
        let (a, c) = (
            o.span_x(170.0).expect("a row"),
            o.span_x(230.0).expect("a row"),
        );
        assert!((r.x1 as f64 - a.1.min(c.1)).abs() < 0.01, "{r:?}");
        assert_eq!(
            (r.x0, r.y0, r.y1),
            (250.0, 170.0, 230.0),
            "only the side moved"
        );
        assert!(b.holds(r));
        // The top-left corner pulled far up and out.
        let r = drag(&mut s, &m, &b, at(&m, r.x0, r.y0), at(&m, -5000.0, -5000.0));
        assert!(b.holds(r), "{r:?}");
        assert_eq!(
            (r.x1, r.y1),
            (s.crop.as_ref().expect("crop").origin.x1, 230.0),
            "the anchor stays"
        );
        let grown = |dx: f32, dy: f32| Rect {
            x0: r.x0 - dx,
            y0: r.y0 - dy,
            ..r
        };
        assert!(!b.holds(grown(0.5, 0.5)), "as far as it goes: {r:?}");
        // The arrow keys stop on the picture too.
        let n = nudge(start, Edge::Bottom, -10_000.0, b);
        assert!(
            b.holds(n)
                && n.y1 > start.y1
                && !b.holds(Rect {
                    y1: n.y1 + 0.5,
                    ..n
                }),
            "{n:?}"
        );
        // A side whose corner is already on the edge has nowhere to go.
        assert_eq!(nudge(r, Edge::Bottom, -10.0, b).y1, r.y1);
    }

    /// Locked, every stop on the outline is at the ratio exactly: a corner
    /// pulled out, a side pulled out (which slides across to make room), and
    /// the arrow keys.
    #[test]
    fn a_locked_crop_keeps_its_ratio_against_the_outline() {
        let g = keyed(-8.0, 60.0);
        let b = Bounds::of(wide(), g);
        let m = shown(&b);
        let mut s = keyed_state(
            g,
            Rect {
                x0: 260.0,
                y0: 160.0,
                x1: 340.0,
                y1: 240.0,
            },
        );
        let c = s.crop.take().expect("crop");
        s.crop = Some(c.with_aspect(Aspect::Ratio(1.0, 1.0), true));
        let r = drag(&mut s, &m, &b, at(&m, 340.0, 240.0), at(&m, 9000.0, 9000.0));
        assert!(b.holds(r) && close(ratio_of(r), 1.0), "{r:?}");
        assert_eq!((r.x0, r.y0), (260.0, 160.0), "the anchor stays");
        let bigger = Rect {
            x1: r.x1 + 0.5,
            y1: r.y1 + 0.5,
            ..r
        };
        assert!(!b.holds(bigger), "as big as it goes: {r:?}");
        let r = drag(
            &mut s,
            &m,
            &b,
            at(&m, r.center().x, r.y0),
            at(&m, r.center().x, -9000.0),
        );
        assert!(b.holds(r) && close(ratio_of(r), 1.0), "{r:?}");
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            let n = nudge_locked(r, edge, -10_000.0, b, 1.0);
            assert!(b.holds(n) && close(ratio_of(n), 1.0), "{edge:?}: {n:?}");
        }
    }

    /// A sweep pressed on the blank round the picture starts at the nearest
    /// point of the picture, and stays on it.
    #[test]
    fn a_sweep_from_the_blank_starts_on_the_picture() {
        let g = keyed(0.0, 60.0);
        let b = Bounds::of(wide(), g);
        let m = shown(&b);
        let mut s = keyed_state(g, b.frame);
        // The bottom-left of the box: the keystone narrowed the bottom, and
        // there is no picture there.
        let blank = Point::new(b.rect.x0 + 3.0, b.rect.y1 - 3.0);
        assert!(!b.outline().contains(blank.x as f64, blank.y as f64));
        let r = drag(
            &mut s,
            &m,
            &b,
            at(&m, blank.x, blank.y),
            at(&m, 300.0, 200.0),
        );
        assert!(b.holds(r), "{r:?}");
        let (nx, ny) = b.outline().nearest(blank.x as f64, blank.y as f64);
        assert!(
            (r.x0 as f64 - nx).abs() < 0.01 && (r.y1 as f64 - ny).abs() < 0.01,
            "{r:?} from ({nx}, {ny})"
        );
        assert!(apply(&mut s, b));
        assert_eq!(s.doc.crop, Some(r));
    }

    /// The live crop under a change of the geometry: kept when the new
    /// picture covers it, shrunk about its center when its center is still
    /// on it, moved onto it when not — and the frame, which is no crop,
    /// follows the frame.
    #[test]
    fn the_live_crop_follows_the_geometry() {
        let g = keyed(0.0, 60.0);
        let b = Bounds::of(wide(), g);
        let top = b.rect.y0;
        let strip = Rect {
            x0: 200.0,
            y0: top + 4.0,
            x1: 400.0,
            y1: top + 34.0,
        };
        assert!(b.holds(strip) && strip.y1 < 0.0);
        let mut c = CropState::start(Some(strip), b.frame, g);
        c.set_geometry(Geometry::default(), wide());
        let r = c.rect;
        assert_eq!((r.width(), r.height()), (200.0, 30.0), "{r:?}");
        assert!(
            r.y0.abs() < 0.05 && (r.center().x - 300.0).abs() < 0.05,
            "onto the top edge: {r:?}"
        );
        // A smaller keystone that still reaches its center: shrunk about it.
        let mut c = CropState::start(Some(strip), b.frame, g);
        c.set_geometry(keyed(0.0, 50.0), wide());
        let (r, now) = (c.rect, Bounds::of(wide(), keyed(0.0, 50.0)));
        assert!(now.holds(r) && r.width() < 200.0, "{r:?}");
        assert!(
            (r.center().y - strip.center().y).abs() < 0.01
                && (ratio_of(r) - 200.0 / 30.0).abs() < 1e-2
        );
        // Inside every picture on the way: untouched.
        let inner = Rect {
            x0: 270.0,
            y0: 185.0,
            x1: 330.0,
            y1: 215.0,
        };
        let mut c = CropState::start(Some(inner), wide(), 0.0);
        for g in [
            keyed(4.0, 0.0),
            keyed(4.0, 60.0),
            keyed(-20.0, -80.0),
            keyed(0.0, 0.0),
        ] {
            c.set_geometry(g, wide());
            assert_eq!(c.rect, inner, "{g:?}");
        }
        // Untouched, it is the frame at every geometry.
        let mut c = CropState::start(None, wide(), 0.0);
        for g in [
            keyed(4.0, 0.0),
            keyed(4.0, 60.0),
            keyed(-20.0, -80.0),
            keyed(0.0, 0.0),
        ] {
            c.set_geometry(g, wide());
            assert_eq!(c.rect, frame_in(wide(), g), "{g:?}");
        }
    }

    /// `0` puts the rectangle back to the frame and nothing else; a second
    /// within the window puts the geometry back too; a late second is a
    /// first again. All of it is the tool's: applied when it is put down,
    /// gone with `Esc`, and the look, the turn and the marks never move.
    #[test]
    fn zero_resets_the_crop_and_twice_the_straighten() {
        let g = Geometry {
            degrees: 5.0,
            vertical: 30.0,
            horizontal: -10.0,
        };
        let marked = || {
            let mut s = keyed_state(
                g,
                Rect {
                    x0: 100.0,
                    y0: 60.0,
                    x1: 300.0,
                    y1: 200.0,
                },
            );
            s.doc.grade.exposure = 0.5;
            s.doc.orient = dlv_doc::still::Orientation::Rotate90;
            s.doc.annots.push(dlv_doc::edit::Annot::always(
                dlv_doc::edit::AnnotOp::Arrow {
                    from: Point::new(1.0, 2.0),
                    to: Point::new(30.0, 40.0),
                    style: dlv_doc::edit::Style::default(),
                },
            ));
            s
        };
        let t0 = Instant::now();
        let mut s = marked();
        let c = s.crop.as_mut().expect("crop");
        assert!(!c.reset(wide(), t0), "the first is the crop's");
        assert_eq!(c.geometry(), g);
        assert_eq!(c.rect, frame_in(wide(), g));
        assert!(
            c.reset(wide(), t0 + Duration::from_millis(400)),
            "the second, the straighten's"
        );
        assert_eq!(c.geometry(), Geometry::default());
        assert_eq!(c.rect, wide());
        // A third straight after is a first again, and a late one too.
        assert!(!c.reset(wide(), t0 + Duration::from_millis(500)));
        assert!(!c.reset(wide(), t0 + Duration::from_secs(3)));
        let before = s.doc.clone();
        assert!(
            !apply(&mut s, Bounds::of(wide(), Geometry::default())),
            "nothing cropped and level is no change"
        );
        assert_eq!(s.doc, before);

        // Applied with the tool: the document's crop and geometry, nothing
        // else.
        let mut s = marked();
        s.doc.crop = Some(Rect {
            x0: 100.0,
            y0: 60.0,
            x1: 300.0,
            y1: 200.0,
        });
        s.doc.straighten = 5.0;
        s.doc.keystone_v = 30.0;
        s.doc.keystone_h = -10.0;
        let c = s.crop.as_mut().expect("crop");
        c.reset(wide(), t0);
        c.reset(wide(), t0 + Duration::from_millis(100));
        let (grade, orient, annots) = (s.doc.grade, s.doc.orient, s.doc.annots.clone());
        assert!(apply(&mut s, Bounds::of(wide(), Geometry::default())));
        assert_eq!(s.doc.crop, None);
        assert_eq!(s.doc.geometry(), Geometry::default());
        assert_eq!(
            (s.doc.grade, s.doc.orient, s.doc.annots.clone()),
            (grade, orient, annots)
        );
        // …and dropped with Esc.
        let mut s = marked();
        let before = s.doc.clone();
        let c = s.crop.as_mut().expect("crop");
        c.reset(wide(), t0);
        c.reset(wide(), t0 + Duration::from_millis(100));
        assert!(s.cancel());
        assert_eq!(s.doc, before);
    }

    #[test]
    fn handles_are_hit_within_the_grab_radius() {
        let m = mapping();
        let r = bounds();
        assert_eq!(hit(r, &m, egui::pos2(2.0, 2.0)), Some(Handle::TopLeft));
        assert_eq!(hit(r, &m, egui::pos2(200.0, 4.0)), Some(Handle::Top));
        assert_eq!(hit(r, &m, egui::pos2(200.0, 150.0)), Some(Handle::Inside));
        // A shrunken rect leaves genuine outside.
        let small = Rect {
            x0: 100.0,
            y0: 100.0,
            x1: 200.0,
            y1: 200.0,
        };
        assert_eq!(hit(small, &m, egui::pos2(20.0, 20.0)), None);
    }

    #[test]
    fn the_size_label_moves_inside_when_there_is_no_room_above() {
        let window = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0));
        let text = egui::vec2(120.0, 14.0);
        let seen = |p: LabelPlace| window.contains_rect(p.backing.expand(0.5));

        // A frame at the window's top: inside, below the handle, centered.
        let full = egui::Rect::from_min_max(egui::pos2(40.0, 0.0), egui::pos2(835.0, 560.0));
        let p = size_label_place(text, full, window);
        assert!(p.inside);
        assert!(seen(p), "{p:?}");
        assert!(p.backing.top() > full.top() + HANDLE_THICK / 2.0 + HANDLE_CASING);
        assert!((p.backing.center().x - full.center().x).abs() < 0.01);

        // Room above: above the frame, with no pill.
        let lower = full.with_min_y(150.0);
        let p = size_label_place(text, lower, window);
        assert!(!p.inside);
        assert!(seen(p), "{p:?}");
        assert!(p.backing.bottom() <= lower.top());

        // A narrow frame against either side is pushed back onto the window.
        for frame in [
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(30.0, 300.0)),
            egui::Rect::from_min_max(egui::pos2(845.0, 0.0), egui::pos2(875.0, 300.0)),
        ] {
            let p = size_label_place(text, frame, window);
            assert!(seen(p), "{p:?}");
        }
    }
}
