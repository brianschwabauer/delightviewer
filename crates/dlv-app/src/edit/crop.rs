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
//! `Esc` drops both. The rectangle's bounds are the straightened frame at
//! that angle, so a crop can never be dragged onto a blank corner.

use dlv_doc::edit::{refit, straighten_clamped, Point, Rect, Straighten};

use super::straighten::{Level, RulerDrag};
use super::{EditState, Mapping, Pointer};
use crate::ui::slider::Spring;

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
/// `Alt` does. Never inverts, never leaves `bounds`, and never shrinks a side
/// below [`MIN_SIDE`]: a crop you cannot see is a crop you cannot get back.
pub fn nudge(r: Rect, edge: Edge, delta: f32, bounds: Rect) -> Rect {
    let mut out = r;
    match edge {
        Edge::Top => out.y0 = (r.y0 + delta).clamp(bounds.y0, r.y1 - MIN_SIDE),
        Edge::Bottom => out.y1 = (r.y1 - delta).clamp(r.y0 + MIN_SIDE, bounds.y1),
        Edge::Left => out.x0 = (r.x0 + delta).clamp(bounds.x0, r.x1 - MIN_SIDE),
        Edge::Right => out.x1 = (r.x1 - delta).clamp(r.x0 + MIN_SIDE, bounds.x1),
    }
    out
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
    /// applied. `rect` and `before` are in the frame at this angle.
    pub angle: f64,
    /// The level tool, when it is armed: one line, then it puts itself down.
    pub level: Option<Level>,
    /// A drag along the angle ruler, and the rubber band it let go of.
    pub ruler: Option<RulerDrag>,
    pub spring: Option<Spring>,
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
    /// `bounds` is the frame at `angle`, the straighten the document has.
    pub fn start(existing: Option<Rect>, bounds: Rect, angle: f64) -> CropState {
        let rect = existing.unwrap_or(bounds);
        CropState {
            rect,
            drag: None,
            sweeping: false,
            before: rect,
            angle,
            level: None,
            ruler: None,
            spring: None,
        }
    }

    /// Turn to `degrees` ([`straighten_clamped`]) on a picture whose whole
    /// grid is `full`, carrying the rectangle along: it keeps its place and
    /// its size within the frame, which grows or shrinks under it
    /// ([`refit`]). False when the angle did not move.
    pub fn set_angle(&mut self, degrees: f64, full: Rect) -> bool {
        let next = straighten_clamped(degrees);
        if next == self.angle {
            return false;
        }
        let from = frame_in(full, self.angle);
        let to = frame_in(full, next);
        self.rect = refit(self.rect, from, to);
        self.before = refit(self.before, from, to);
        self.angle = next;
        true
    }
}

/// The straightened frame at `degrees` of a picture whose grid is `full` —
/// `full` itself when level, exactly, so every unstraightened crop compares
/// as it always did.
pub fn frame_in(full: Rect, degrees: f64) -> Rect {
    if degrees == 0.0 {
        return full;
    }
    let f = Straighten::new(degrees, full.width(), full.height()).frame();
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
pub fn update(state: &mut EditState, mapping: &Mapping, pointer: &Pointer, bounds: Rect) -> bool {
    let Some(crop) = &mut state.crop else {
        return false;
    };
    let Some(pos) = pointer.pos else {
        crop.drag = None;
        return false;
    };
    let at = clamp(mapping.to_image(pos), bounds);

    if pointer.pressed {
        // Nothing is cropped yet, so there is no "inside" to drag: the whole
        // picture is the rectangle, moving it is a no-op against its own
        // bounds, and a press in the middle can only sensibly mean "start a
        // new rectangle here". Once something *is* cropped, the middle goes
        // back to meaning move — which is when moving does something.
        let uncropped = crop.rect == bounds;
        crop.before = crop.rect;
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
        return true;
    }

    let Some((handle, grab)) = crop.drag else {
        // Not dragging, but the crop tool still owns the pointer so a click
        // cannot fall through and pan the picture out from under the crop.
        return true;
    };
    let target = Point::new(at.x - grab.x, at.y - grab.y);
    crop.rect = moved(crop.rect, handle, target, bounds);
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
            crop.rect = if swept {
                bounds
            } else {
                floored(crop.rect, handle, bounds)
            };
        }
    }
    true
}

/// Push a rectangle that has been dragged flat back out to [`MIN_SIDE`],
/// moving the side the drag was holding and leaving its anchor where it is.
fn floored(r: Rect, handle: Handle, bounds: Rect) -> Rect {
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
/// is *no* crop — otherwise `s` would rewrite a file to say the same thing.
pub fn apply(state: &mut EditState, bounds: Rect) -> bool {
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
        Some((handle, _)) => floored(crop.rect, handle, bounds),
        None => crop.rect,
    };
    let rect = live.clamped_to(bounds);
    let whole = (rect.x0 - bounds.x0).abs() < 0.5
        && (rect.y0 - bounds.y0).abs() < 0.5
        && (rect.x1 - bounds.x1).abs() < 0.5
        && (rect.y1 - bounds.y1).abs() < 0.5;
    let next = if whole { None } else { Some(rect) };
    if next == state.doc.crop && crop.angle == state.doc.straighten {
        return false;
    }
    state.checkpoint();
    state.doc.crop = next;
    state.doc.straighten = crop.angle;
    true
}

/// Move one handle to `to`, keeping the rectangle inside `bounds`, min-first,
/// and never inverted.
fn moved(r: Rect, handle: Handle, to: Point, bounds: Rect) -> Rect {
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

/// The crop overlay: everything outside the rectangle dimmed, the rectangle
/// outlined, rule-of-thirds guides inside it, and grabbable handles on it.
pub fn draw(painter: &egui::Painter, state: &EditState, mapping: &Mapping) {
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

    // The size, where it does not fight the picture.
    let label = format!(
        "{} × {}",
        crop.rect.width().round() as i64,
        crop.rect.height().round() as i64
    );
    let at = egui::pos2(r.center().x, (r.top() - 10.0).max(outer.top() + 12.0));
    painter.text(
        at,
        egui::Align2::CENTER_BOTTOM,
        label,
        egui::FontId::proportional(11.0),
        LINE,
    );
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
        let centre = s.crop.as_ref().expect("crop").rect.center();
        update(&mut s, &m, &press(centre.x, centre.y), bounds());
        assert!(!s.crop.as_ref().expect("crop").sweeping);
    }

    #[test]
    fn dragging_the_middle_moves_the_whole_rectangle_and_stops_at_the_edge() {
        let mut s = state();
        let m = mapping();
        update(&mut s, &m, &press(0.0, 0.0), bounds());
        update(&mut s, &m, &release(100.0, 100.0), bounds());
        // A 300×200 rect at (100,100). Grab its middle and shove it right.
        let centre = s.crop.as_ref().expect("crop").rect.center();
        update(&mut s, &m, &press(centre.x, centre.y), bounds());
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
    fn cancelling_a_crop_leaves_the_document_untouched() {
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
}
