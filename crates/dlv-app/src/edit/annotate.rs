//! The annotation tools (§4.5, §6 M4): a drag machine that turns pointer
//! events into [`AnnotOp`]s, and the egui `Painter` renderer that draws them.
//!
//! Ops are stored in source pixels and drawn through [`Mapping`], so an
//! annotation is *vector* on screen — zoom in and the arrow gets sharper, not
//! blockier — while the file that comes out of `dlv_doc::save` is the same
//! shape rasterized once at source resolution. The two renderers share
//! `dlv_doc::edit::arrow_geometry`, because an arrow that changed shape when
//! it was saved would be the one thing nobody would forgive.

use dlv_doc::edit::{
    arrow_geometry, pixelate_block_for, text_size_for, AnnotOp, Color, Point, Rect, Style,
    HIGHLIGHT_ALPHA,
};

use super::{EditState, Mapping, Marquee, Pointer, TextEntry, Tool};

/// An annotation being dragged out. `points` is only used by the pen.
pub struct Drag {
    pub tool: Tool,
    pub start: Point,
    pub current: Point,
    pub points: Vec<Point>,
    pub style: Style,
    /// The signature the tool would place, and how tall it is when the drag
    /// turns out to be a click (§6 M9). Taken at the press, like the style
    /// beside it, so changing the selection mid-drag cannot swap the mark under
    /// the pointer.
    pub signature: Option<(dlv_doc::Signature, f32)>,
}

impl Drag {
    /// The op this drag would commit to, right now — which is also what the
    /// preview draws, so there is exactly one description of "what I am
    /// drawing".
    pub fn op(&self) -> Option<AnnotOp> {
        let rect = Rect::from_corners(self.start, self.current);
        Some(match self.tool {
            // The one tool whose width is not the preset's own: an arrow has
            // to carry across a whole screenshot (`ARROW_WIDTH_SCALE`).
            Tool::Arrow => AnnotOp::Arrow {
                from: self.start,
                to: self.current,
                style: Style {
                    width: self.style.width * dlv_doc::edit::ARROW_WIDTH_SCALE,
                    ..self.style
                },
            },
            Tool::Box => AnnotOp::Rect {
                rect,
                style: self.style,
                angle: 0.0,
            },
            Tool::Ellipse => AnnotOp::Ellipse {
                rect,
                style: self.style,
                angle: 0.0,
            },
            Tool::Highlight => AnnotOp::Highlight {
                rect,
                color: self.style.color,
                angle: 0.0,
            },
            Tool::Pen => AnnotOp::Freehand {
                points: self.points.clone(),
                style: self.style,
            },
            Tool::Pixelate => AnnotOp::Pixelate {
                rect,
                block: pixelate_block_for(self.style.width),
                angle: 0.0,
            },
            // **A signature keeps its own shape.** Every other tool draws
            // whatever rectangle the pointer describes; a signature that did
            // that would be somebody's name squashed, which is the one thing it
            // must never be. The drag says how big and where, and the signature
            // says what shape — and a *click* is a drag with nothing in it, so
            // it places one at a sensible height rather than nothing at all.
            Tool::Signature => {
                let (sig, height) = self.signature.as_ref()?;
                let box_ = Rect::from_corners(self.start, self.current);
                let rect = if box_.width() < SIGNATURE_CLICK || box_.height() < SIGNATURE_CLICK {
                    sig.rect_at(self.start, *height)
                } else {
                    sig.fit_into(box_)
                };
                AnnotOp::Signature {
                    rect,
                    angle: 0.0,
                    ink: sig.ink.clone(),
                    color: self.style.color,
                }
            }
            Tool::Pan | Tool::Text | Tool::Crop => return None,
        })
    }
}

/// A drag shorter than this in either axis, in source units, is a **click**:
/// the signature goes down at its default height rather than at the size of the
/// wobble.
const SIGNATURE_CLICK: f32 = 6.0;

/// How tall a clicked signature is, as a fraction of the picture's height. On
/// an A4 page that is a 67 pt signature — about what a person writes on a line
/// — and it scales with the picture, so it is the same *apparent* size on a
/// screenshot and on a photograph.
pub const SIGNATURE_HEIGHT: f32 = 0.08;

/// A freehand point closer than this to the last one is not a new point — a
/// 60 Hz drag would otherwise store a thousand points for one squiggle.
const PEN_MIN_STEP: f32 = 1.5;

/// How near an annotation the pointer has to be, in **screen** points, for the
/// selection tool to consider it grabbed. Generous on purpose: a one-pixel
/// stroke on a picture zoomed out to fit is a target nobody can hit
/// (`delightful-ui` §2).
const SELECT_SLOP: f32 = 8.0;

/// How far a press has to travel, in screen points, before it is a *move* and
/// not a click that happened to wobble. Below this nothing is written, so
/// selecting an annotation costs no undo step.
const MOVE_THRESHOLD: f32 = 2.0;

/// One frame of the annotation tools. Returns true when the pointer belongs to
/// the edit layer this frame, so the caller knows not to hand it to the
/// gesture machine as well.
///
/// `ctx` is only wanted for measuring text, and is `None` in the headless
/// tests — see [`text_extent`].
pub fn update(
    state: &mut EditState,
    mapping: &Mapping,
    pointer: &Pointer,
    bounds: Rect,
    ctx: Option<&egui::Context>,
    marquee_allowed: bool,
) -> bool {
    // The hand is also the **selection** tool (§the non-destructive
    // annotations): a press that lands on an annotation picks it up, and one
    // that lands anywhere else is a marquee or a pan.
    if state.tool == Tool::Pan {
        return select(state, mapping, pointer, bounds, ctx, marquee_allowed);
    }
    if !state.tool.claims_drag() || state.tool == Tool::Crop {
        return false;
    }
    // Drawing anything puts the selection down: the handles of the last thing
    // you moved have nothing to do with the arrow you are drawing now.
    state.clear_selection();
    let Some(pos) = pointer.pos else {
        // The pointer left the window mid-drag: commit what there is rather
        // than losing it.
        if let Some(drag) = state.drag.take() {
            if let Some(op) = drag.op() {
                state.push(op);
            }
        }
        return false;
    };
    let at = clamp(mapping.to_image(pos), bounds);

    if pointer.pressed {
        if state.tool == Tool::Text {
            // A click while a field is open **ends the edit** and does not
            // start another one: "click away to stop typing" is what the
            // gesture means everywhere else, and a fresh empty field appearing
            // wherever you happened to click is not what anyone asked for. The
            // next click, with nothing open, is the one that starts a note.
            if state.text.is_some() {
                commit_text(state);
                return true;
            }
            state.text = Some(TextEntry {
                at,
                text: String::new(),
                size: text_size_for(state.stroke_width(bounds)),
                color: state.color(),
                fresh: true,
                editing: None,
            });
            return true;
        }
        state.drag = Some(Drag {
            tool: state.tool,
            start: at,
            current: at,
            points: vec![at],
            style: state.style(bounds),
            signature: state
                .chosen_signature()
                .map(|s| (s.clone(), bounds.height() * SIGNATURE_HEIGHT)),
        });
        return true;
    }

    let Some(drag) = &mut state.drag else {
        return false;
    };
    drag.current = at;
    if drag.tool == Tool::Pen {
        let last = drag.points.last().copied().unwrap_or(at);
        if (at.x - last.x).hypot(at.y - last.y) >= PEN_MIN_STEP {
            drag.points.push(at);
        }
    }
    if pointer.released || !pointer.down {
        if let Some(drag) = state.drag.take() {
            if let Some(op) = drag.op() {
                state.push(op);
            }
        }
    }
    true
}

/// The selection tool (`v`), which is the hand wearing a second hat.
///
/// **Why the hand and not a tenth slot.** The hand's whole job was already
/// "the pointer means the picture, not a mark on it" — and picking a mark up
/// is the same kind of act. A press that finds nothing under it still falls
/// through to the gesture machine untouched, so the tool that pans still pans.
fn select(
    state: &mut EditState,
    m: &Mapping,
    pointer: &Pointer,
    bounds: Rect,
    ctx: Option<&egui::Context>,
    marquee_allowed: bool,
) -> bool {
    let Some(pos) = pointer.pos else {
        state.grab = None;
        // The pointer left the window mid-marquee. The rectangle has been
        // updating the selection every frame, so ending it here **finishes**
        // it — what it last crossed is what stays selected — rather than
        // leaving a rectangle drawn over the picture with nothing driving it.
        // Keeping the frame is the other half: a marquee that fell through to
        // the gesture machine would carry on as a pan under the drawn box.
        if state.marquee.take().is_some() {
            return true;
        }
        return false;
    };
    let at = m.to_image(pos);

    // Clicking anywhere with a field open lands what is in it — including on
    // another annotation, which then gets selected by the same press.
    if pointer.pressed && state.text.is_some() {
        commit_text(state);
    }

    // A double-click on a text annotation reopens it for typing — the one
    // thing about an annotation that can be *edited* rather than only moved,
    // because a typo in a note is the mistake you actually make.
    if pointer.double {
        if let Some(i) = hit_test(ctx, state, m, pos) {
            if matches!(state.doc.annots[i].op, AnnotOp::Text { .. }) {
                edit_text(state, i);
                return true;
            }
        }
    }

    if pointer.pressed {
        state.marquee = None;
        // A handle on the selection outranks everything, including the
        // annotation *under* it: handles sit outside the shape they belong to
        // precisely so they can be grabbed without hitting it.
        if let Some((index, handle)) = grab_handle(ctx, state, m, pos) {
            state.select_only(index);
            state.grab = Some(Grab::start(
                index,
                &state.doc.annots[index],
                handle,
                at,
                ctx,
            ));
            return true;
        }
        match hit_test(ctx, state, m, pos) {
            Some(i) => {
                // Shift toggles one annotation's membership: the way every
                // list on every platform adds one more to a selection, and the
                // way you take back the one the marquee caught by accident.
                if pointer.shift {
                    if state.is_selected(i) {
                        state.selected.retain(|&x| x != i);
                        state.grab = None;
                        return true;
                    }
                    state.selected.push(i);
                } else if !state.is_selected(i) {
                    // A plain press on something already in the set keeps the
                    // set: it is the start of dragging the whole group, and
                    // collapsing to one would make a group impossible to move
                    // by grabbing a member of it — which is the only way
                    // anyone would try.
                    state.select_only(i);
                }
                state.grab = Some(Grab::start_set(state, i, Handle::Body, at, ctx));
                return true;
            }
            None => {
                // Empty space. With a marquee available this is the start of
                // one; without, it is what it always was — a deselect, and
                // still the start of a pan.
                if marquee_allowed {
                    let base = if pointer.shift {
                        state.selected.clone()
                    } else {
                        Vec::new()
                    };
                    state.selected = base.clone();
                    state.marquee = Some(Marquee {
                        start: clamp(at, bounds),
                        current: clamp(at, bounds),
                        base,
                    });
                    state.grab = None;
                    return true;
                }
                state.selected.clear();
                state.grab = None;
                return false;
            }
        }
    }

    // ── A marquee in progress ───────────────────────────────────────────────
    if let Some(mut mq) = state.marquee.take() {
        mq.current = clamp(at, bounds);
        let rect = mq.rect();
        let mut picked = mq.base.clone();
        let viewing = state.viewing();
        for (i, a) in state.doc.annots.iter().enumerate() {
            // **Touched, not enclosed.** A rectangle that only takes what it
            // wholly contains is one you have to draw carefully, and the whole
            // point of dragging a box over six arrows is not having to.
            if !picked.contains(&i) && a.shows(viewing) && overlaps(op_bounds(ctx, a), rect) {
                picked.push(i);
            }
        }
        state.selected = picked;
        // A marquee changes nothing about the document, so it costs no undo
        // step and there is nothing to commit on release — it just ends.
        if !(pointer.released || !pointer.down) {
            state.marquee = Some(mq);
        }
        return true;
    }

    let Some(grab) = &state.grab else {
        return false;
    };
    let travel = (at.x - grab.start.x).hypot(at.y - grab.start.y) * m.scale();
    if !grab.moved && travel < MOVE_THRESHOLD {
        // Still a click. Nothing written, so selecting costs no undo step.
        if pointer.released || !pointer.down {
            state.grab = None;
        }
        return true;
    }
    let first = !grab.moved;
    // Every gesture is computed from the ops **as they were when the pointer
    // went down**, not as they are now: an accumulated transform drifts, and a
    // rotation that drifts is one you can watch shrink.
    let next: Vec<(usize, AnnotOp)> = match grab.handle {
        // A move applies to the whole set, with one clamp taken across all of
        // it — so a group parks against the edge keeping its own shape rather
        // than collapsing as each member hits the side in turn.
        Handle::Body => grab.moved_all(clamp(at, bounds), bounds, ctx),
        _ => match grab.applied(clamp(at, bounds), bounds, pointer.shift, ctx) {
            Some(op) => vec![(grab.index, op)],
            None => {
                state.grab = None;
                return true;
            }
        },
    };
    if next
        .iter()
        .any(|(i, op)| state.doc.annots.get(*i).map(|a| &a.op) != Some(op))
    {
        if first {
            // One checkpoint for the whole drag, taken the moment it becomes
            // one.
            state.checkpoint();
        }
        for (i, op) in next {
            if let Some(slot) = state.doc.annots.get_mut(i) {
                // The op, not the annotation: a move does not change *when* the
                // mark is on screen.
                slot.op = op;
            }
        }
        state.saved = false;
    }
    if let Some(grab) = &mut state.grab {
        grab.moved = true;
    }
    if pointer.released || !pointer.down {
        state.grab = None;
    }
    true
}

/// Do two rectangles share any area? The marquee's membership test.
fn overlaps(a: Rect, b: Rect) -> bool {
    a.x0 <= b.x1 && b.x0 <= a.x1 && a.y0 <= b.y1 && b.y0 <= a.y1
}

// ── Handles ────────────────────────────────────────────────────────────────

/// What the pointer has hold of on the selected annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    /// The shape itself: a move.
    Body,
    /// A corner of the frame, indexed as [`dlv_doc::edit::corners_of`] orders
    /// them — so the anchor a resize pivots on is always `(i + 2) % 4`.
    Corner(usize),
    /// The knob on its stalk above the frame.
    Rotate,
    /// An arrow's tail (0) or point (1).
    End(usize),
}

/// How near a handle, in screen points, counts as holding it. Larger than the
/// dot that is drawn, because the dot is a *sight* and this is a *target*
/// (`delightful-ui` §2).
const HANDLE_HIT: f32 = 11.0;
/// The radius the handle dots are drawn at, in screen points.
const HANDLE_R: f32 = 4.5;
/// How far above the frame the rotate knob floats, in screen points.
const ROTATE_ARM: f32 = 26.0;
/// A resized shape never gets smaller than this, in source pixels — a
/// zero-width box is one you can no longer find to fix.
const MIN_SIZE: f32 = 4.0;
/// The detents a turn snaps to: the eight compass points, which are the
/// angles anybody actually means when they turn a box on a screenshot.
const SNAP_DEGREES: f32 = 45.0;
/// How near a detent counts as being on it. Small enough that the free angles
/// between detents are still reachable, big enough that upright is easy to
/// come back to.
const SNAP_TOLERANCE_DEGREES: f32 = 6.0;

/// Where the selected annotation's handles are, in screen points.
pub struct Handles {
    /// The frame, turned — what the outline is drawn from. Empty for an arrow,
    /// which has no frame: a box around a line says the line can be squashed,
    /// and its two ends say what is actually true.
    pub quad: Vec<egui::Pos2>,
    pub points: Vec<(Handle, egui::Pos2)>,
}

/// The handles of `op`, in screen points.
pub fn handles_of(ctx: Option<&egui::Context>, op: &AnnotOp, m: &Mapping) -> Handles {
    // An arrow is its two ends and nothing else — you cannot stretch an arrow
    // without also turning it, which is what dragging an end already does.
    if let AnnotOp::Arrow { from, to, .. } = op {
        return Handles {
            quad: Vec::new(),
            points: vec![
                (Handle::End(0), m.to_screen(*from)),
                (Handle::End(1), m.to_screen(*to)),
            ],
        };
    }
    let (rect, angle, pivot) = frame_of(ctx, op);
    let corners = dlv_doc::edit::corners_of(rect, angle, pivot).map(|p| m.to_screen(p));
    let mut points: Vec<(Handle, egui::Pos2)> = corners
        .iter()
        .enumerate()
        .map(|(i, p)| (Handle::Corner(i), *p))
        .collect();
    // A note does not turn — see `AnnotOp`'s note on why — so it is the one
    // selection without a knob. It still resizes: that is a number, not a
    // widget.
    if matches!(op, AnnotOp::Text { .. }) {
        return Handles {
            quad: corners.to_vec(),
            points,
        };
    }
    // The knob hangs off the middle of the frame's top edge, along the edge's
    // own outward normal, so it stays "above" the shape however far it is
    // turned.
    let top = egui::pos2(
        (corners[0].x + corners[1].x) / 2.0,
        (corners[0].y + corners[1].y) / 2.0,
    );
    let edge = corners[1] - corners[0];
    let normal = egui::vec2(edge.y, -edge.x);
    let normal = if normal.length() > 1e-3 {
        normal / normal.length()
    } else {
        egui::vec2(0.0, -1.0)
    };
    points.push((Handle::Rotate, top + normal * ROTATE_ARM));
    Handles {
        quad: corners.to_vec(),
        points,
    }
}

/// The handle under `pos`, and which annotation it belongs to. Only a *single*
/// selection has handles — an unselected annotation is picked by its shape,
/// and a set of them is moved and deleted rather than reshaped.
fn grab_handle(
    ctx: Option<&egui::Context>,
    state: &EditState,
    m: &Mapping,
    pos: egui::Pos2,
) -> Option<(usize, Handle)> {
    let index = state.only_selected()?;
    let op = state.doc.annots.get(index)?;
    let handles = handles_of(ctx, op, m);
    handles
        .points
        .iter()
        .filter(|(_, p)| (*p - pos).length() <= HANDLE_HIT)
        // Nearest wins, so two handles that overlap on a small shape are still
        // two handles rather than whichever came first in the list.
        .min_by(|a, b| (a.1 - pos).length().total_cmp(&(b.1 - pos).length()))
        .map(|(h, _)| (index, *h))
}

/// The op's frame: the unrotated rectangle, its angle, and the point that
/// angle turns it about. The one description every handle, hit test and
/// outline is built from.
pub fn frame_of(ctx: Option<&egui::Context>, op: &AnnotOp) -> (Rect, f32, Point) {
    match op {
        AnnotOp::Rect { rect, style, angle } | AnnotOp::Ellipse { rect, style, angle } => {
            let r = expand(*rect, style.width / 2.0);
            // The frame grows with the stroke, and so must the pivot's rect —
            // but the *op's* pivot is the unpadded centre, which is the same
            // point, since padding is symmetric.
            (r, *angle, rect.center())
        }
        AnnotOp::Highlight { rect, angle, .. }
        | AnnotOp::Pixelate { rect, angle, .. }
        | AnnotOp::Signature { rect, angle, .. } => (*rect, *angle, rect.center()),
        // The frame hugs the **letters**, not the line box they sit in — a
        // third of a line box is empty space, and a selection that included it
        // read as loose everywhere it was drawn.
        AnnotOp::Text { at, text, size, .. } => {
            let ink = text_ink(ctx, text, *size);
            let r = Rect {
                x0: at.x + ink.x0,
                y0: at.y + ink.y0,
                x1: at.x + ink.x1,
                y1: at.y + ink.y1,
            };
            (r, 0.0, r.center())
        }
        // The squiggle's frame hugs the **path**, with no half-stroke padding
        // on it. A resize scales the points and not the stroke, so a frame
        // that included the stroke would hold a corner still that the points
        // do not have — the outline would creep by half a width every drag.
        AnnotOp::Freehand { points, .. } => {
            let r = dlv_doc::edit::bounds_of(points);
            (r, 0.0, r.center())
        }
        AnnotOp::Arrow { from, to, style } => {
            let r = expand(Rect::from_corners(*from, *to), style.width);
            (r, 0.0, r.center())
        }
    }
}

/// One gesture on the selection, from the moment the pointer went down.
pub struct Grab {
    pub handle: Handle,
    /// Where the pointer went down, in source pixels.
    pub start: Point,
    /// Which annotation the gesture is *about* — the one under the pointer.
    /// Everything but a move acts on this one alone.
    pub index: usize,
    /// The op as it was then. Every frame recomputes from this.
    pub origin: AnnotOp,
    /// Every op the gesture moves, as it was at the press. One entry for a
    /// single selection; the whole set when several are selected at once.
    origins: Vec<(usize, AnnotOp)>,
    /// The corner the gesture holds still, in source pixels — the one opposite
    /// the one being dragged.
    anchor: Point,
    /// The frame at press, for the gestures that need its size or its middle.
    frame: Rect,
    pub moved: bool,
}

impl Grab {
    pub fn start(
        index: usize,
        op: &AnnotOp,
        handle: Handle,
        at: Point,
        ctx: Option<&egui::Context>,
    ) -> Grab {
        let (frame, angle, pivot) = frame_of(ctx, op);
        let anchor = match handle {
            Handle::Corner(i) => dlv_doc::edit::corners_of(frame, angle, pivot)[(i + 2) % 4],
            _ => frame.center(),
        };
        Grab {
            handle,
            start: at,
            index,
            origin: op.clone(),
            origins: vec![(index, op.clone())],
            anchor,
            frame,
            moved: false,
        }
    }

    /// The same, but carrying every currently selected op — so a move takes
    /// the whole set with it.
    pub fn start_set(
        state: &EditState,
        index: usize,
        handle: Handle,
        at: Point,
        ctx: Option<&egui::Context>,
    ) -> Grab {
        let mut grab = Grab::start(index, &state.doc.annots[index], handle, at, ctx);
        if state.selected.len() > 1 {
            grab.origins = state
                .selected
                .iter()
                .filter_map(|i| state.doc.annots.get(*i).map(|a| (*i, a.op.clone())))
                .collect();
        }
        grab
    }

    /// Every op in the gesture, translated by however far the pointer has come
    /// — with the clamp taken once, across the union of them all.
    fn moved_all(
        &self,
        at: Point,
        bounds: Rect,
        ctx: Option<&egui::Context>,
    ) -> Vec<(usize, AnnotOp)> {
        if self.origins.len() <= 1 {
            return vec![(self.index, self.moved_to(at, bounds, ctx))];
        }
        let (mut dx, mut dy) = (at.x - self.start.x, at.y - self.start.y);
        let mut union: Option<Rect> = None;
        for (_, op) in &self.origins {
            let b = op_bounds(ctx, op);
            union = Some(match union {
                Some(u) => Rect {
                    x0: u.x0.min(b.x0),
                    y0: u.y0.min(b.y0),
                    x1: u.x1.max(b.x1),
                    y1: u.y1.max(b.y1),
                },
                None => b,
            });
        }
        if let Some(u) = union {
            // A set already wider than the picture has no travel the clamp
            // could allow, and asking for a range whose ends have crossed is a
            // panic rather than a no-op — so it is left where it is.
            let (lo, hi) = (bounds.x0 - u.x0, bounds.x1 - u.x1);
            if lo <= hi {
                dx = dx.clamp(lo, hi);
            }
            let (lo, hi) = (bounds.y0 - u.y0, bounds.y1 - u.y1);
            if lo <= hi {
                dy = dy.clamp(lo, hi);
            }
        }
        self.origins
            .iter()
            .map(|(i, op)| {
                let mut op = op.clone();
                op.translate(dx, dy);
                (*i, op)
            })
            .collect()
    }

    /// The op this gesture says it should be, with the pointer at `at`.
    fn applied(
        &self,
        at: Point,
        bounds: Rect,
        shift: bool,
        ctx: Option<&egui::Context>,
    ) -> Option<AnnotOp> {
        match self.handle {
            Handle::Body => Some(self.moved_to(at, bounds, ctx)),
            // **A signature is always resized in proportion**, as if Shift
            // were held and whether or not it is. Every other op is a shape
            // you drew and may stretch; a signature is somebody's name, and a
            // name that has been squashed is the one thing it must never be —
            // the same rule the tool already follows when it *places* one
            // (`Drawing::op`), extended to the only other gesture that can
            // change its shape.
            Handle::Corner(i) => Some(self.resized_to(
                at,
                i,
                shift || matches!(self.origin, dlv_doc::edit::AnnotOp::Signature { .. }),
            )),
            Handle::Rotate => Some(self.rotated_to(at, shift)),
            Handle::End(i) => self.end_moved_to(at, i),
        }
    }

    fn moved_to(&self, at: Point, bounds: Rect, ctx: Option<&egui::Context>) -> AnnotOp {
        let (dx, dy) = (at.x - self.start.x, at.y - self.start.y);
        // The clamp is what the *annotation* can do, not the pointer: dragging
        // a box past the edge parks it against the edge, rather than pushing
        // half of it into the letterbox where the file has no pixels.
        let extent = op_bounds(ctx, &self.origin);
        let dx = dx.clamp(bounds.x0 - extent.x0, bounds.x1 - extent.x1);
        let dy = dy.clamp(bounds.y0 - extent.y0, bounds.y1 - extent.y1);
        let mut op = self.origin.clone();
        op.translate(dx, dy);
        op
    }

    /// Resize about the opposite corner, in the op's **own** turned frame.
    ///
    /// The whole gesture is three lines of vector arithmetic once it is stated
    /// that way: put the pointer in the frame's upright coordinates, and the
    /// vector from the anchor to it *is* the new diagonal.
    fn resized_to(&self, at: Point, corner: usize, keep_aspect: bool) -> AnnotOp {
        use dlv_doc::edit::{rotate_vec, AnnotOp as Op};
        let angle = self.origin.angle();
        let mut v = rotate_vec(
            Point::new(at.x - self.anchor.x, at.y - self.anchor.y),
            -angle,
        );
        let (w0, h0) = (self.frame.width().max(1e-3), self.frame.height().max(1e-3));
        if keep_aspect {
            // The longer side wins, so the shape follows the pointer rather
            // than fighting it.
            let k = (v.x.abs() / w0).max(v.y.abs() / h0);
            v = Point::new(v.x.signum() * w0 * k, v.y.signum() * h0 * k);
        }
        match &self.origin {
            // Text is scaled, not stretched: its size is one number, and a
            // stretched letter is not a letter the bake could reproduce.
            Op::Text {
                at,
                text,
                color,
                size,
            } => {
                // How far along the original diagonal the pointer is.
                let d0 = Point::new(
                    if corner.is_multiple_of(3) { -w0 } else { w0 },
                    if corner < 2 { -h0 } else { h0 },
                );
                let k = ((v.x * d0.x + v.y * d0.y) / (d0.x * d0.x + d0.y * d0.y)).max(0.05);
                let new_size = (size * k).clamp(MIN_SIZE, 4000.0);
                // …after the clamp, which is the scale that actually happened.
                let k = new_size / size.max(1e-3);
                // The corner you are *not* holding stays exactly where it is:
                // the frame's top-left moves to `A − k·(offset of A from it)`,
                // and the anchor the op stores is that corner less the ink's
                // own offset, which scales with the type.
                let off = Point::new(
                    if corner.is_multiple_of(3) { w0 } else { 0.0 },
                    if corner < 2 { h0 } else { 0.0 },
                );
                let top_left = Point::new(self.anchor.x - off.x * k, self.anchor.y - off.y * k);
                let ink = Point::new(self.frame.x0 - at.x, self.frame.y0 - at.y);
                Op::Text {
                    at: Point::new(top_left.x - ink.x * k, top_left.y - ink.y * k),
                    text: text.clone(),
                    color: *color,
                    size: new_size,
                }
            }
            // A squiggle has no rectangle to set: it is scaled point by point
            // about the corner that is staying put.
            Op::Freehand { points, style } => {
                let (kx, ky) = (
                    (v.x / signed_extent(corner, w0, true)).max(0.02),
                    (v.y / signed_extent(corner, h0, false)).max(0.02),
                );
                Op::Freehand {
                    points: points
                        .iter()
                        .map(|p| {
                            Point::new(
                                self.anchor.x + (p.x - self.anchor.x) * kx,
                                self.anchor.y + (p.y - self.anchor.y) * ky,
                            )
                        })
                        .collect(),
                    style: *style,
                }
            }
            _ => {
                let (hw, hh) = (
                    (v.x.abs() / 2.0).max(MIN_SIZE),
                    (v.y.abs() / 2.0).max(MIN_SIZE),
                );
                // The dragged corner ends up under the pointer, so the centre
                // is half a diagonal back from the anchor.
                let o = rotate_vec(Point::new(v.x.signum() * hw, v.y.signum() * hh), angle);
                let c = Point::new(self.anchor.x + o.x, self.anchor.y + o.y);
                let mut op = self.origin.clone();
                // The frame is padded by half a stroke; the stored rectangle
                // is not — and a thick stroke on a small box must not turn the
                // rectangle inside out.
                let pad = self.frame_padding();
                let (iw, ih) = (
                    (hw - pad).max(MIN_SIZE / 2.0),
                    (hh - pad).max(MIN_SIZE / 2.0),
                );
                op.set_rect(Rect {
                    x0: c.x - iw,
                    y0: c.y - ih,
                    x1: c.x + iw,
                    y1: c.y + ih,
                });
                op
            }
        }
    }

    /// Turn about the middle of the frame, by however far the pointer has
    /// swung since it went down.
    fn rotated_to(&self, at: Point, snap: bool) -> AnnotOp {
        use dlv_doc::edit::{rotate_about, AnnotOp as Op};
        let c = self.frame.center();
        let angle_at = |p: Point| (p.y - c.y).atan2(p.x - c.x);
        let mut delta = angle_at(at) - angle_at(self.start);
        // The turn snaps to 45° on its own when it lands near one, and Shift
        // snaps it *always* — one gesture that lets go of the detents for the
        // angles in between, rather than a modifier you have to remember to
        // hold to get the angle you nearly always want.
        let step = SNAP_DEGREES.to_radians();
        let total = self.origin.angle() + delta;
        let detent = (total / step).round() * step;
        if snap || (total - detent).abs() <= SNAP_TOLERANCE_DEGREES.to_radians() {
            delta = detent - self.origin.angle();
        }
        let mut op = self.origin.clone();
        match &mut op {
            // A squiggle and an arrow have no angle to set: turning one turns
            // the points it is made of, which is the same picture and one
            // fewer thing to store.
            Op::Freehand { points, .. } => {
                for p in points.iter_mut() {
                    *p = rotate_about(*p, c, delta);
                }
            }
            Op::Arrow { from, to, .. } => {
                *from = rotate_about(*from, c, delta);
                *to = rotate_about(*to, c, delta);
            }
            other => other.set_angle(other.angle() + delta),
        }
        op
    }

    /// One end of an arrow, dragged. The other end does not move, which is the
    /// whole reason an arrow gets ends instead of a box.
    fn end_moved_to(&self, at: Point, end: usize) -> Option<AnnotOp> {
        let AnnotOp::Arrow { from, to, style } = &self.origin else {
            return None;
        };
        Some(AnnotOp::Arrow {
            from: if end == 0 { at } else { *from },
            to: if end == 1 { at } else { *to },
            style: *style,
        })
    }

    /// Half the stroke width, for the ops whose frame is padded by it.
    fn frame_padding(&self) -> f32 {
        match &self.origin {
            AnnotOp::Rect { style, .. } | AnnotOp::Ellipse { style, .. } => style.width / 2.0,
            _ => 0.0,
        }
    }
}

/// The signed distance from the anchor to the dragged corner along one axis of
/// the original frame — the denominator a freehand's scale factor divides by.
fn signed_extent(corner: usize, size: f32, horizontal: bool) -> f32 {
    let positive = if horizontal {
        !corner.is_multiple_of(3)
    } else {
        corner >= 2
    };
    if positive {
        size
    } else {
        -size
    }
}

/// Open the text field on an annotation that already exists (a double-click
/// with the hand). The op stays in the list while it is being typed — `draw`
/// skips it, `commit_text` writes over it and `Esc` leaves it exactly as it
/// was, which is the only reading under which cancelling cancels.
pub fn edit_text(state: &mut EditState, index: usize) {
    // Whatever was already being typed lands first — and only then is the
    // index read, since committing can remove an op and shift the list.
    commit_text(state);
    let Some(AnnotOp::Text {
        at,
        text,
        color,
        size,
    }) = state.doc.annots.get(index).map(|a| a.op.clone())
    else {
        return;
    };
    state.select_only(index);
    state.grab = None;
    state.text = Some(TextEntry {
        at,
        text,
        size,
        color,
        fresh: true,
        editing: Some(index),
    });
}

/// Commit whatever is in the text field and close it. Empty text just closes —
/// or, when it is an existing annotation that has been emptied, removes it,
/// because a note you deleted every character of is a note you deleted.
pub fn commit_text(state: &mut EditState) {
    let Some(entry) = state.text.take() else {
        return;
    };
    let op = AnnotOp::Text {
        at: entry.at,
        text: entry.text,
        color: entry.color,
        size: entry.size,
    };
    match entry.editing {
        Some(i) if i < state.doc.annots.len() => {
            // Typing nothing new is not an edit, and must not cost an undo
            // step that puts nothing back.
            if state.doc.annots[i].op == op {
                return;
            }
            state.checkpoint();
            if op.is_degenerate() {
                state.doc.annots.remove(i);
                state.selected.clear();
            } else {
                // Retyping a note leaves its window alone: it is the same
                // annotation, corrected.
                state.doc.annots[i].op = op;
            }
        }
        _ => state.push(op),
    }
}

// ── Picking ────────────────────────────────────────────────────────────────

/// The topmost annotation under `pos`, if any. Topmost because that is the one
/// drawn last, which is the one the eye says is under the pointer.
pub fn hit_test(
    ctx: Option<&egui::Context>,
    state: &EditState,
    m: &Mapping,
    pos: egui::Pos2,
) -> Option<usize> {
    let at = m.to_image(pos);
    // The slop is a constant number of *screen* points, so the target is the
    // same size whether the picture is fitted or at 6×.
    let tol = SELECT_SLOP / m.scale().max(1e-6);
    let viewing = state.viewing();
    state
        .doc
        .annots
        .iter()
        .enumerate()
        .rev()
        // An annotation whose window has passed — or whose page has been
        // turned — is not on the picture, so the pointer cannot be on it
        // either.
        .find(|(_, a)| a.shows(viewing) && hits(ctx, a, at, tol))
        .map(|(i, _)| i)
}

/// Is `p` on this op?
///
/// **Outlined shapes are picked by their outline**, not by the space they
/// enclose — the rule every vector editor has, and the only one that leaves a
/// box drawn around the whole picture still possible to click *through*.
/// Shapes that are filled (the highlight, the mosaic, a word of text) are
/// picked anywhere inside, because inside is what they are.
fn hits(ctx: Option<&egui::Context>, op: &AnnotOp, p: Point, tol: f32) -> bool {
    // A turned op is tested by turning the *pointer* back instead — every
    // shape below stays the axis-aligned test it always was.
    let p = match (op.angle(), op.pivot()) {
        (a, Some(c)) if a != 0.0 => dlv_doc::edit::rotate_about(p, c, -a),
        _ => p,
    };
    match op {
        AnnotOp::Arrow { from, to, style } => {
            distance_to_segment(p, *from, *to) <= tol + style.width
        }
        AnnotOp::Rect { rect, style, .. } => near_edge(*rect, p, tol + style.width),
        AnnotOp::Ellipse { rect, style, .. } => near_ellipse(*rect, p, tol + style.width),
        AnnotOp::Freehand { points, style } => points
            .windows(2)
            .any(|w| distance_to_segment(p, w[0], w[1]) <= tol + style.width),
        // Picked anywhere inside: a signature is a picture of a name, and
        // hunting for the one pixel a descender happens to be on is not a
        // selection anybody could make.
        AnnotOp::Highlight { rect, .. }
        | AnnotOp::Pixelate { rect, .. }
        | AnnotOp::Signature { rect, .. } => expand(*rect, tol).contains(p),
        // Picked where the letters are, which is the same box the frame draws.
        AnnotOp::Text { .. } => expand(frame_of(ctx, op).0, tol).contains(p),
    }
}

/// The axis-aligned box an op occupies **after** it is turned — what keeps a
/// move on the picture. The *outline* is the turned frame itself
/// ([`handles_of`]); this is the box around that.
pub fn op_bounds(ctx: Option<&egui::Context>, op: &AnnotOp) -> Rect {
    let (rect, angle, pivot) = frame_of(ctx, op);
    if angle == 0.0 {
        return rect;
    }
    dlv_doc::edit::bounds_of(&dlv_doc::edit::corners_of(rect, angle, pivot))
}

/// The size a string occupies, in the units `size` is given in.
///
/// Measured at a fixed reference size and scaled rather than laid out at the
/// real one: an annotation on a 4K picture is a 200-px font, and asking the
/// atlas to rasterize that just to find out how wide it is would cost more
/// than the drawing does. Font metrics are linear in the size, so the answer
/// is the same one.
///
/// Without a context — the headless tests — it falls back to an average
/// advance. Nothing on screen depends on that path.
pub fn text_extent(ctx: Option<&egui::Context>, text: &str, size: f32) -> (f32, f32) {
    match ctx {
        Some(ctx) => {
            let galley = ctx.fonts_mut(|f| {
                f.layout_no_wrap(
                    text.to_string(),
                    text_font(MEASURE_AT),
                    egui::Color32::WHITE,
                )
            });
            let k = size / MEASURE_AT;
            (galley.rect.width() * k, galley.rect.height() * k)
        }
        None => (text.chars().count() as f32 * size * 0.55, size * 1.25),
    }
}

/// The box the *ink* of a string occupies, relative to its anchor.
///
/// Not the same thing as [`text_extent`], which is the **line box** — a line
/// box is roughly 1.36 em tall for a face whose capitals are 0.72 em, so a
/// frame drawn around it has a third of its height in empty space above the
/// words and below them. This is the web's `text-box: trim-both` by another
/// route: epaint hands back, per glyph, the rectangle its bitmap actually
/// covers (`uv_rect`), and the union of those is where the letters are.
///
/// Measured at [`MEASURE_AT`] and scaled, for the reason [`text_extent`] gives.
pub fn text_ink(ctx: Option<&egui::Context>, text: &str, size: f32) -> Rect {
    let Some(ctx) = ctx else {
        // Headless: a plausible cap-height box, so the tests are testing the
        // arithmetic around this and not this.
        let (w, h) = text_extent(None, text, size);
        return Rect {
            x0: 0.0,
            y0: h * 0.18,
            x1: w,
            y1: h * 0.94,
        };
    };
    let galley = ctx.fonts_mut(|f| {
        f.layout_no_wrap(
            text.to_string(),
            text_font(MEASURE_AT),
            egui::Color32::WHITE,
        )
    });
    let mut ink: Option<Rect> = None;
    for row in &galley.rows {
        for glyph in &row.row.glyphs {
            if glyph.uv_rect.is_nothing() {
                continue;
            }
            let min = row.pos + glyph.pos.to_vec2() + glyph.uv_rect.offset;
            let r = Rect {
                x0: min.x,
                y0: min.y,
                x1: min.x + glyph.uv_rect.size.x,
                y1: min.y + glyph.uv_rect.size.y,
            };
            ink = Some(match ink {
                None => r,
                Some(a) => Rect {
                    x0: a.x0.min(r.x0),
                    y0: a.y0.min(r.y0),
                    x1: a.x1.max(r.x1),
                    y1: a.y1.max(r.y1),
                },
            });
        }
    }
    // Nothing but spaces has no ink; the line box is the only answer left.
    let ink = ink.unwrap_or(Rect {
        x0: 0.0,
        y0: 0.0,
        x1: galley.rect.width(),
        y1: galley.rect.height(),
    });
    let k = size / MEASURE_AT;
    Rect {
        x0: ink.x0 * k,
        y0: ink.y0 * k,
        x1: ink.x1 * k,
        y1: ink.y1 * k,
    }
}

fn expand(r: Rect, d: f32) -> Rect {
    Rect {
        x0: r.x0 - d,
        y0: r.y0 - d,
        x1: r.x1 + d,
        y1: r.y1 + d,
    }
}

/// Within `band` of the rectangle's outline, from either side.
fn near_edge(r: Rect, p: Point, band: f32) -> bool {
    if !expand(r, band).contains(p) {
        return false;
    }
    let inner = Rect {
        x0: r.x0 + band,
        y0: r.y0 + band,
        x1: r.x1 - band,
        y1: r.y1 - band,
    };
    // A rectangle thinner than the band is all outline.
    inner.width() <= 0.0 || inner.height() <= 0.0 || !inner.contains(p)
}

/// Within `band` of the ellipse's outline. The radial form of the same test:
/// the squared normalized radius is 1 on the curve, and the band is how much
/// of a radius `band` is worth.
fn near_ellipse(r: Rect, p: Point, band: f32) -> bool {
    let (rx, ry) = (r.width() / 2.0, r.height() / 2.0);
    if rx <= 0.0 || ry <= 0.0 {
        return false;
    }
    let c = r.center();
    let radius = (((p.x - c.x) / rx).powi(2) + ((p.y - c.y) / ry).powi(2)).sqrt();
    let slack = band / rx.min(ry);
    radius <= 1.0 + slack && radius >= (1.0 - slack).max(0.0)
}

fn distance_to_segment(p: Point, a: Point, b: Point) -> f32 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let len2 = dx * dx + dy * dy;
    if len2 <= f32::EPSILON {
        return (p.x - a.x).hypot(p.y - a.y);
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0.0, 1.0);
    (p.x - (a.x + t * dx)).hypot(p.y - (a.y + t * dy))
}

fn clamp(p: Point, bounds: Rect) -> Point {
    Point::new(
        p.x.clamp(bounds.x0, bounds.x1),
        p.y.clamp(bounds.y0, bounds.y1),
    )
}

// ── Drawing ────────────────────────────────────────────────────────────────

fn color32(c: Color) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3])
}

/// The family the text tool draws with, once [`install_bold_font`] has found
/// one. Not an egui default: egui ships one weight of one proportional face.
const BOLD: &str = "annot-bold";

/// The family name the **vendored handwriting face** is bound to (§6 M9).
/// `dlv-doc` owns the bytes — the bake is what genuinely needs them — and this
/// is the name egui knows them by.
pub const HAND: &str = "signature-hand";

/// Is the bold face on the context yet? Process-global because the font atlas
/// is: one context, one set of fonts, and every caller of [`text_font`] is
/// asking about the same one.
static BOLD_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The same, for the handwriting face. Two flags rather than one because the
/// bold is a *system* face that may not exist and the hand is vendored and
/// always does — they are installed together and fall back separately.
static HAND_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Is the handwriting face on the context yet? A typed signature falls back to
/// the proportional face until it is, because asking egui for a family it has
/// not built is a panic rather than a fallback.
pub fn hand_ready() -> bool {
    HAND_READY.load(std::sync::atomic::Ordering::Relaxed)
}

/// The face a typed signature is previewed in, at `size` points.
pub fn hand_font(size: f32) -> egui::FontId {
    match hand_ready() {
        true => egui::FontId::new(size.max(1.0), egui::FontFamily::Name(HAND.into())),
        false => egui::FontId::proportional(size.max(1.0)),
    }
}

/// The font a text annotation is drawn in, at `size` points.
///
/// **Bold, deliberately.** A note lands on a screenshot, over whatever the
/// screenshot happens to be of, and the light weight egui ships was hard to
/// read against half of them. Falls back to the default proportional face when
/// the system has no bold sans at all — asking egui for a family it does not
/// have is a panic, not a fallback.
pub fn text_font(size: f32) -> egui::FontId {
    if BOLD_READY.load(std::sync::atomic::Ordering::Relaxed) {
        egui::FontId::new(size, egui::FontFamily::Name(BOLD.into()))
    } else {
        egui::FontId::proportional(size)
    }
}

/// Bind the two faces the edit layer draws with: a bold sans off the system for
/// a text annotation, and the vendored hand for a typed signature.
///
/// Called once, when edit mode first opens on something that can be drawn on —
/// the font-database walk costs tens of milliseconds and the cold-start path
/// (§4.1) cannot afford it, while `Tab` comfortably can. **Both go in one
/// call**: `set_fonts` replaces the whole definition, so a second one built
/// from `FontDefinitions::default()` would take the first face back out again.
pub fn install_fonts(ctx: &egui::Context) {
    use std::sync::atomic::Ordering::Relaxed;
    static ONCE: std::sync::Once = std::sync::Once::new();
    /// Handed to the context, but not yet in the atlas — and which of the two
    /// actually went in.
    static PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static HAS_BOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // `set_fonts` lands at the start of the *next* pass, and asking egui for a
    // family it has not built yet is a panic rather than a fallback — so the
    // switch is thrown one frame later, by the next call.
    if PENDING.load(Relaxed) && !HAND_READY.load(Relaxed) {
        BOLD_READY.store(HAS_BOLD.load(Relaxed), Relaxed);
        HAND_READY.store(true, Relaxed);
        return;
    }
    ONCE.call_once(|| {
        let mut fonts = egui::FontDefinitions::default();
        match dlv_doc::vector::svg::bold_sans() {
            Some((bytes, index)) => {
                // A `.ttc` holds several faces; `index` says which one was
                // picked.
                let mut data = egui::FontData::from_owned(bytes);
                data.index = index;
                fonts
                    .font_data
                    .insert(BOLD.to_string(), std::sync::Arc::new(data));
                // Its own family, not a replacement for the UI's: the chrome is
                // not bold, and this is the one thing that is.
                fonts
                    .families
                    .insert(egui::FontFamily::Name(BOLD.into()), vec![BOLD.to_string()]);
                HAS_BOLD.store(true, Relaxed);
            }
            None => log::info!("no bold sans on this system: text annotations stay light"),
        }
        fonts.font_data.insert(
            HAND.to_string(),
            std::sync::Arc::new(egui::FontData::from_static(dlv_doc::signature::HAND_FONT)),
        );
        fonts
            .families
            .insert(egui::FontFamily::Name(HAND.into()), vec![HAND.to_string()]);
        ctx.set_fonts(fonts);
        PENDING.store(true, Relaxed);
    });
}

/// Draw every committed annotation, plus the one being dragged out.
pub fn draw(painter: &egui::Painter, state: &EditState, mapping: &Mapping) {
    let painter = painter.with_clip_rect(mapping.screen);
    // The annotation the text field is open on is drawn by the field itself:
    // painting both would double every stroke of every letter.
    let editing = state.text.as_ref().and_then(|t| t.editing);
    // On a clip, only the annotations whose window covers the playhead — which
    // is the whole feature: an arrow points at a moment and then goes — and on
    // a document, only the ones on the page that is open.
    let viewing = state.viewing();
    for (i, a) in state.doc.annots.iter().enumerate() {
        if editing == Some(i) || !a.shows(viewing) {
            continue;
        }
        draw_op(&painter, a, mapping);
    }
    // The selection, last, so it sits over what it is pointing at.
    if editing.is_none() {
        let single = state.only_selected();
        for &i in &state.selected {
            let Some(op) = state.doc.annots.get(i).filter(|a| a.shows(viewing)) else {
                continue;
            };
            match single {
                Some(_) => draw_selection(&painter, op, mapping),
                // A member of a set gets an outline and no handles: there is
                // nothing on it to grab that would mean anything, and eight
                // dots per shape over a dozen shapes is a picture of confetti.
                None => draw_member(&painter, op, mapping),
            }
        }
        if state.selected.len() > 1 {
            draw_set_bounds(&painter, state, mapping);
        }
    }
    if let Some(mq) = &state.marquee {
        draw_marquee(&painter, mq, mapping);
    }
    if let Some(op) = state.drag.as_ref().and_then(Drag::op) {
        draw_op(&painter, &op, mapping);
    }
    if let Some(entry) = &state.text {
        // **Being in a text field has to look like being in a text field.**
        // The field is frameless so that what is typed already looks like the
        // annotation, which left no sign at all that the keyboard was going
        // somewhere. A plate and an accent border around the words is that
        // sign: it hugs the letters as they are typed, so it reads as a
        // caption box rather than a dialog parked on the picture.
        //
        // The words themselves are drawn by the **field**, and only by it
        // (`App::draw_text_field`). Painting them here as well used to put two
        // copies on screen, and the moment the string outgrew the widget the
        // widget scrolled and this one did not: two overlapping strings and a
        // caret that belonged to neither.
        let at = mapping.to_screen(entry.at);
        let size = entry.size * mapping.scale();
        let ink = text_ink(Some(painter.ctx()), &entry.text, size);
        let field = egui::Rect::from_min_max(
            egui::pos2(at.x + ink.x0, at.y + ink.y0),
            egui::pos2(at.x + ink.x1, at.y + ink.y1),
        );
        // An empty field is still a field, and has to be visible before there
        // is a single letter in it.
        let field = egui::Rect::from_min_size(
            field.min,
            egui::vec2(
                field.width().max(size * 0.4),
                field.height().max(size * 0.7),
            ),
        )
        .expand(6.0);
        painter.rect_filled(field, 5.0, egui::Color32::from_black_alpha(130));
        painter.rect_stroke(
            field,
            5.0,
            egui::Stroke::new(1.5, color32(dlv_doc::edit::PALETTE[8].1)),
            egui::StrokeKind::Middle,
        );
    }
}

/// What "this one is selected" looks like: a thin accent outline around the
/// annotation with a handle on each corner and a knob on a stalk above it —
/// or, for an arrow, just the two ends, since an arrow's "frame" would promise
/// a squash that is really a turn.
///
/// Drawn over a dark halo, because a light outline on a white picture is an
/// outline nobody can see.
fn draw_selection(painter: &egui::Painter, op: &AnnotOp, m: &Mapping) {
    let accent = color32(dlv_doc::edit::PALETTE[8].1);
    let halo = egui::Color32::from_rgba_unmultiplied(0, 0, 0, 90);
    let h = handles_of(Some(painter.ctx()), op, m);
    if h.quad.len() == 4 {
        let outline: Vec<egui::Pos2> = h.quad.clone();
        painter.add(egui::Shape::closed_line(
            outline.clone(),
            egui::Stroke::new(3.0, halo),
        ));
        painter.add(egui::Shape::closed_line(
            outline,
            egui::Stroke::new(1.5, accent),
        ));
        // The stalk the rotate knob sits on, so the knob reads as belonging to
        // this shape rather than floating near it.
        if let Some((_, knob)) = h.points.iter().find(|(k, _)| *k == Handle::Rotate) {
            let top = egui::pos2(
                (h.quad[0].x + h.quad[1].x) / 2.0,
                (h.quad[0].y + h.quad[1].y) / 2.0,
            );
            painter.line_segment([top, *knob], egui::Stroke::new(3.0, halo));
            painter.line_segment([top, *knob], egui::Stroke::new(1.5, accent));
        }
    }
    for (kind, p) in &h.points {
        let r = match kind {
            // The knob is round and a touch smaller: a different shape for a
            // different verb, which is cheaper to learn than a legend.
            Handle::Rotate => HANDLE_R - 0.5,
            _ => HANDLE_R,
        };
        painter.circle_filled(*p, r + 1.5, halo);
        painter.circle(*p, r, egui::Color32::WHITE, egui::Stroke::new(1.5, accent));
    }
}

/// One annotation in a *set*: its turned frame, outlined, and nothing else.
fn draw_member(painter: &egui::Painter, op: &AnnotOp, m: &Mapping) {
    let accent = color32(dlv_doc::edit::PALETTE[8].1);
    let halo = egui::Color32::from_rgba_unmultiplied(0, 0, 0, 90);
    // An arrow has no frame ([`handles_of`]), so the box around it is the one
    // thing that can say "this one too" — here it is a *marker*, not a promise
    // that the arrow can be squashed, because a set has no resize.
    let quad = match handles_of(Some(painter.ctx()), op, m) {
        h if h.quad.len() == 4 => h.quad,
        _ => rect_quad(op_bounds(Some(painter.ctx()), op), m),
    };
    painter.add(egui::Shape::closed_line(
        quad.clone(),
        egui::Stroke::new(3.0, halo),
    ));
    painter.add(egui::Shape::closed_line(
        quad,
        egui::Stroke::new(1.25, accent),
    ));
}

/// The box around a whole set: the one thing that says the six outlines under
/// it are *one* selection and will move as one.
fn draw_set_bounds(painter: &egui::Painter, state: &EditState, m: &Mapping) {
    let ctx = Some(painter.ctx());
    let mut union: Option<Rect> = None;
    for &i in &state.selected {
        let Some(op) = state.doc.annots.get(i) else {
            continue;
        };
        let b = op_bounds(ctx, op);
        union = Some(match union {
            Some(u) => Rect {
                x0: u.x0.min(b.x0),
                y0: u.y0.min(b.y0),
                x1: u.x1.max(b.x1),
                y1: u.y1.max(b.y1),
            },
            None => b,
        });
    }
    let Some(u) = union else { return };
    let r = egui::Rect::from_min_max(
        m.to_screen(Point::new(u.x0, u.y0)),
        m.to_screen(Point::new(u.x1, u.y1)),
    )
    .expand(6.0);
    painter.rect_stroke(
        r,
        egui::CornerRadius::same(3),
        egui::Stroke::new(
            1.0,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 70),
        ),
        egui::StrokeKind::Middle,
    );
}

/// The selection rectangle being dragged out: a wash with a dashed edge, which
/// is what a marquee has looked like since 1984 and is instantly legible as
/// "this is not a shape I am drawing".
fn draw_marquee(painter: &egui::Painter, mq: &Marquee, m: &Mapping) {
    let accent = color32(dlv_doc::edit::PALETTE[8].1);
    let r = mq.rect();
    let screen = egui::Rect::from_min_max(
        m.to_screen(Point::new(r.x0, r.y0)),
        m.to_screen(Point::new(r.x1, r.y1)),
    );
    painter.rect_filled(
        screen,
        0,
        egui::Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 26),
    );
    let corners = [
        screen.left_top(),
        screen.right_top(),
        screen.right_bottom(),
        screen.left_bottom(),
    ];
    for i in 0..4 {
        // A dark twin under each dash, for the same reason the selection
        // outline has one: a light hairline on a white picture is invisible.
        painter.add(egui::Shape::dashed_line(
            &[corners[i], corners[(i + 1) % 4]],
            egui::Stroke::new(2.5, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 80)),
            5.0,
            4.0,
        ));
        painter.add(egui::Shape::dashed_line(
            &[corners[i], corners[(i + 1) % 4]],
            egui::Stroke::new(1.0, accent),
            5.0,
            4.0,
        ));
    }
}

/// The four screen corners of an upright rectangle.
fn rect_quad(r: Rect, m: &Mapping) -> Vec<egui::Pos2> {
    vec![
        m.to_screen(Point::new(r.x0, r.y0)),
        m.to_screen(Point::new(r.x1, r.y0)),
        m.to_screen(Point::new(r.x1, r.y1)),
        m.to_screen(Point::new(r.x0, r.y1)),
    ]
}

/// What the pointer should look like over the picture with the hand in hand:
/// a handle's own cursor, then the move cursor over an annotation, then
/// nothing — which leaves the gesture layer to say whether there is a pan.
pub fn pointer_cursor(
    ctx: Option<&egui::Context>,
    state: &EditState,
    m: &Mapping,
    pos: egui::Pos2,
) -> Option<egui::CursorIcon> {
    // A live marquee owns the cursor for the whole drag: whatever it sweeps
    // over, the pointer is still drawing a rectangle.
    if state.marquee.is_some() {
        return Some(egui::CursorIcon::Crosshair);
    }
    if let Some(grab) = &state.grab {
        return Some(match grab.handle {
            Handle::Rotate => egui::CursorIcon::Grabbing,
            other => selection_cursor(ctx, state, m, other),
        });
    }
    if let Some((index, handle)) = grab_handle(ctx, state, m, pos) {
        let _ = index;
        return Some(selection_cursor(ctx, state, m, handle));
    }
    hit_test(ctx, state, m, pos).map(|_| egui::CursorIcon::Move)
}

/// The cursor for a handle of whatever is selected right now.
fn selection_cursor(
    ctx: Option<&egui::Context>,
    state: &EditState,
    m: &Mapping,
    handle: Handle,
) -> egui::CursorIcon {
    state
        .only_selected()
        .and_then(|i| state.doc.annots.get(i))
        .map(|op| handle_cursor(handle, &handles_of(ctx, op, m)))
        .unwrap_or(egui::CursorIcon::Move)
}

/// The cursor a handle asks for.
///
/// A corner's arrow is picked from where the handle actually **is on screen**,
/// relative to the middle of the selection — which is what makes a turned shape
/// point the way it looks rather than the way it was stored, and it costs
/// nothing to get right because the position is already known. A corner is
/// always one of the two *diagonals*: it moves in both axes at once, and
/// `ResizeHorizontal` on a corner is a promise the drag does not keep.
pub fn handle_cursor(handle: Handle, h: &Handles) -> egui::CursorIcon {
    match handle {
        Handle::Body => egui::CursorIcon::Move,
        // No rotate cursor exists in egui's set; the grab pair is what every
        // other draggable here wears.
        Handle::Rotate => egui::CursorIcon::Grab,
        // An arrow's two ends and a rectangle's four corners take the same
        // rule, which on an arrow reads as the arrow's own direction: the ends
        // sit either side of its middle, so the diagonal they get is the one
        // the shaft lies along.
        Handle::Corner(_) | Handle::End(_) => {
            let Some(at) = h.points.iter().find(|(k, _)| *k == handle).map(|(_, p)| *p) else {
                return egui::CursorIcon::Move;
            };
            diagonal(at - middle_of(h))
        }
    }
}

/// The middle of the selection in screen points: the average of the handles
/// that sit *on* it, which is the quad's centre for a frame and the shaft's
/// midpoint for an arrow. The knob is left out — it floats off the shape, and
/// counting it would tug the centre upwards.
fn middle_of(h: &Handles) -> egui::Pos2 {
    let on_shape = h.points.iter().filter(|(k, _)| *k != Handle::Rotate);
    let (sum, n) = on_shape.fold((egui::Vec2::ZERO, 0.0f32), |(s, n), (_, p)| {
        (s + p.to_vec2(), n + 1.0)
    });
    match n > 0.0 {
        true => (sum / n).to_pos2(),
        false => egui::Pos2::ZERO,
    }
}

/// Which diagonal a handle lying `v` from the middle drags along: north-west to
/// south-east when it is out along `╲`, north-east to south-west along `╱`.
/// Screen coordinates, so `y` grows downwards and the two are told apart by
/// nothing more than the sign of `x · y`.
fn diagonal(v: egui::Vec2) -> egui::CursorIcon {
    match v.x * v.y >= 0.0 {
        true => egui::CursorIcon::ResizeNwSe,
        false => egui::CursorIcon::ResizeNeSw,
    }
}

/// The four screen corners of a turned rectangle.
fn quad_of(rect: Rect, angle: f32, pivot: Point, m: &Mapping) -> Vec<egui::Pos2> {
    dlv_doc::edit::corners_of(rect, angle, pivot)
        .iter()
        .map(|p| m.to_screen(*p))
        .collect()
}

pub fn draw_op(painter: &egui::Painter, op: &AnnotOp, m: &Mapping) {
    let k = m.scale();
    match op {
        AnnotOp::Arrow { from, to, style } => {
            let g = arrow_geometry(*from, *to, style.width);
            let stroke = egui::Stroke::new((style.width * k).max(1.0), color32(style.color));
            painter.line_segment([m.to_screen(*from), m.to_screen(g.shaft_end)], stroke);
            painter.add(egui::Shape::convex_polygon(
                g.head.iter().map(|p| m.to_screen(*p)).collect(),
                color32(style.color),
                egui::Stroke::NONE,
            ));
        }
        AnnotOp::Rect { rect, style, angle } => {
            let stroke = egui::Stroke::new((style.width * k).max(1.0), color32(style.color));
            if *angle == 0.0 {
                painter.rect_stroke(m.rect_to_screen(*rect), 0, stroke, egui::StrokeKind::Middle);
            } else {
                painter.add(egui::Shape::closed_line(
                    quad_of(*rect, *angle, rect.center(), m),
                    stroke,
                ));
            }
        }
        AnnotOp::Ellipse { rect, style, angle } => {
            let stroke = egui::Stroke::new((style.width * k).max(1.0), color32(style.color));
            if *angle == 0.0 {
                let r = m.rect_to_screen(*rect);
                painter.add(egui::Shape::Ellipse(egui::epaint::EllipseShape::stroke(
                    r.center(),
                    r.size() / 2.0,
                    stroke,
                )));
            } else {
                // epaint's ellipse cannot be turned, so a turned one is the
                // same curve walked as a polygon. At `ELLIPSE_STEPS` the
                // chord error is well under a pixel at any zoom this viewer
                // reaches, and the bake still writes a true oval.
                painter.add(egui::Shape::closed_line(
                    ellipse_points(*rect, *angle)
                        .into_iter()
                        .map(|p| m.to_screen(p))
                        .collect(),
                    stroke,
                ));
            }
        }
        AnnotOp::Freehand { points, style } => {
            painter.add(egui::Shape::line(
                points.iter().map(|p| m.to_screen(*p)).collect(),
                egui::Stroke::new((style.width * k).max(1.0), color32(style.color)),
            ));
        }
        AnnotOp::Highlight { rect, color, angle } => {
            let mut c = *color;
            c[3] = HIGHLIGHT_ALPHA;
            if *angle == 0.0 {
                painter.rect_filled(m.rect_to_screen(*rect), 0, color32(c));
            } else {
                painter.add(egui::Shape::convex_polygon(
                    quad_of(*rect, *angle, rect.center(), m),
                    color32(c),
                    egui::Stroke::NONE,
                ));
            }
        }
        AnnotOp::Text {
            at,
            text,
            color,
            size,
        } => {
            painter.text(
                m.to_screen(*at),
                egui::Align2::LEFT_TOP,
                text,
                text_font((size * k).max(6.0)),
                color32(*color),
            );
        }
        // A signature draws as what it is: a drawn one is its own strokes,
        // re-stroked at this zoom, which is why it is stored as strokes and not
        // as a picture; a typed one is the name, set in the vendored
        // handwriting face the app registered with egui at startup.
        //
        // The typed preview is a *preview*: egui lays a string out in its own
        // way and the bake lays it out through resvg, so the two are the same
        // face at the same size in the same box rather than the same pixels —
        // the divergence the text annotation has always had, for the same
        // reason.
        AnnotOp::Signature {
            rect,
            angle,
            ink,
            color,
        } => {
            let stroke = egui::Stroke::new(
                (dlv_doc::signature::nib_width(*rect) * k).max(1.0),
                color32(*color),
            );
            for line in ink.strokes_in(*rect, *angle) {
                painter.add(egui::Shape::line(
                    line.iter().map(|p| m.to_screen(*p)).collect(),
                    stroke,
                ));
            }
            if let dlv_doc::signature::Ink::Typed { text, .. } = ink {
                let r = m.rect_to_screen(*rect);
                draw_hand(painter, text, r, *angle, color32(*color));
            }
        }
        // §4.5: previewed as a shaded rect, exact at bake. Mosaicking the
        // *texture* would mean a readback or a second pipeline for something
        // the eye only needs to be told the shape of.
        AnnotOp::Pixelate { rect, block, angle } => {
            let shade = egui::Color32::from_rgba_unmultiplied(20, 20, 24, 190);
            let grid =
                egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(90, 90, 100, 140));
            let step = (block * k).max(4.0);
            let pivot = rect.center();
            painter.add(egui::Shape::convex_polygon(
                quad_of(*rect, *angle, pivot, m),
                shade,
                egui::Stroke::NONE,
            ));
            // The cells are laid out in the region's own frame and turned with
            // it, which is what the bake does to decide where they fall.
            let turned = |x: f32, y: f32| {
                m.to_screen(dlv_doc::edit::rotate_about(Point::new(x, y), pivot, *angle))
            };
            let mut x = rect.x0;
            while x < rect.x1 {
                painter.line_segment([turned(x, rect.y0), turned(x, rect.y1)], grid);
                x += step / k.max(1e-6);
            }
            let mut y = rect.y0;
            while y < rect.y1 {
                painter.line_segment([turned(rect.x0, y), turned(rect.x1, y)], grid);
                y += step / k.max(1e-6);
            }
        }
    }
}

/// A name set in the vendored handwriting face, laid into `rect` and turned
/// with it — the preview half of a typed signature.
///
/// Laid out **twice**: once at a nominal size to find out how wide the name is
/// in this face, and once at the size that makes it fill the box. A font size
/// guessed from the rectangle's height alone would be right only for names of
/// one particular length.
pub fn draw_hand(
    painter: &egui::Painter,
    text: &str,
    rect: egui::Rect,
    angle: f32,
    color: egui::Color32,
) {
    let font = hand_font;
    let measured = painter.layout_no_wrap(text.to_string(), font(HAND_MEASURE_AT), color);
    let (mw, mh) = (measured.size().x.max(1.0), measured.size().y.max(1.0));
    let size = HAND_MEASURE_AT * (rect.width() / mw).min(rect.height() / mh);
    let galley = painter.layout_no_wrap(text.to_string(), font(size), color);
    let at = rect.center() - galley.size() / 2.0;
    // `TextShape`'s angle turns the text about its own anchor, so the anchor is
    // where the upright top-left lands once the whole box has been turned.
    let anchor = match angle == 0.0 {
        true => at,
        false => {
            let p = dlv_doc::edit::rotate_about(
                Point::new(at.x, at.y),
                Point::new(rect.center().x, rect.center().y),
                angle,
            );
            egui::pos2(p.x, p.y)
        }
    };
    painter.add(egui::epaint::TextShape::new(anchor, galley, color).with_angle(angle));
}

/// The size a handwritten name is measured at before being scaled to the size
/// it is drawn at.
const HAND_MEASURE_AT: f32 = 64.0;

/// The size text is measured at before being scaled to the size it is drawn
/// at — see [`text_extent`].
const MEASURE_AT: f32 = 16.0;

/// How many segments a turned ellipse is walked as.
const ELLIPSE_STEPS: usize = 96;

fn ellipse_points(rect: Rect, angle: f32) -> Vec<Point> {
    let c = rect.center();
    let (rx, ry) = (rect.width() / 2.0, rect.height() / 2.0);
    (0..ELLIPSE_STEPS)
        .map(|i| {
            let t = i as f32 / ELLIPSE_STEPS as f32 * std::f32::consts::TAU;
            let p = Point::new(c.x + rx * t.cos(), c.y + ry * t.sin());
            dlv_doc::edit::rotate_about(p, c, angle)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlv_doc::edit::StrokeSize;
    use std::path::Path;

    fn state(tool: Tool) -> EditState {
        let mut s = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        s.tool = tool;
        s
    }

    /// The tools, driven with the marquee **off** — which is the zoomed-in
    /// case, and is what every test written before the marquee existed meant
    /// by a press on empty picture. Deliberately shadows [`super::update`], so
    /// the marquee's own tests are the ones that have to say so
    /// ([`marquee`]).
    fn update(
        s: &mut EditState,
        m: &Mapping,
        p: &Pointer,
        b: Rect,
        ctx: Option<&egui::Context>,
    ) -> bool {
        super::update(s, m, p, b, ctx, false)
    }

    /// The same, with the marquee available.
    fn marquee(s: &mut EditState, m: &Mapping, p: &Pointer, b: Rect) -> bool {
        super::update(s, m, p, b, None, true)
    }

    fn mapping() -> Mapping {
        // 1:1, picture at the origin — so screen points *are* source pixels
        // and the assertions are about the drag machine, not about arithmetic
        // that has its own tests.
        Mapping {
            screen: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0)),
            content: Rect::from_size(400.0, 300.0),
        }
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

    fn drag(s: &mut EditState, from: (f32, f32), to: (f32, f32)) {
        let m = mapping();
        let bounds = m.content;
        update(s, &m, &press(from.0, from.1), bounds, None);
        update(
            s,
            &m,
            &hold((from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0),
            bounds,
            None,
        );
        update(s, &m, &release(to.0, to.1), bounds, None);
    }

    /// The signature tool: a drag places one at the size of the drag but at
    /// the *signature's* own shape, and a click places one at a sensible height
    /// rather than leaving nothing behind. With none adopted the tool draws
    /// nothing at all — the toolbar's job is to ask which one first.
    #[test]
    fn the_signature_tool_places_one_by_drag_and_by_click() {
        let sig = dlv_doc::Signature {
            label: "7 Aug 2026".into(),
            ink: dlv_doc::signature::Ink::Drawn(vec![vec![
                Point::new(0.0, 1.0),
                Point::new(1.0, 0.0),
            ]]),
            aspect: 4.0,
            path: None,
        };
        let mut s = state(Tool::Signature);
        // Nothing adopted: a drag commits nothing.
        drag(&mut s, (20.0, 30.0), (220.0, 90.0));
        assert!(s.doc.annots.is_empty(), "a tool with no signature drew one");

        s.set_signatures(vec![sig.clone()]);
        assert_eq!(s.signature, Some(0));
        drag(&mut s, (20.0, 30.0), (220.0, 90.0));
        assert_eq!(s.doc.annots.len(), 1);
        let rect = match &s.doc.annots[0].op {
            AnnotOp::Signature { rect, ink, .. } => {
                assert_eq!(*ink, sig.ink, "the ink travels with the mark");
                *rect
            }
            other => panic!("{other:?}"),
        };
        // Anchored where the drag started, at the signature's own shape rather
        // than at the box the pointer described.
        assert_eq!((rect.x0, rect.y0), (20.0, 30.0));
        assert!(
            (rect.width() / rect.height() - 4.0).abs() < 1e-3,
            "{rect:?}"
        );
        assert!(
            rect.width() <= 200.0 + 1e-3 && rect.height() <= 60.0 + 1e-3,
            "{rect:?}"
        );

        // A click — a press that never travelled — places one at the default
        // height rather than nothing at all.
        let mut s = state(Tool::Signature);
        s.set_signatures(vec![sig]);
        drag(&mut s, (100.0, 100.0), (101.0, 101.0));
        assert_eq!(s.doc.annots.len(), 1);
        match &s.doc.annots[0].op {
            AnnotOp::Signature { rect, .. } => {
                assert_eq!((rect.x0, rect.y0), (100.0, 100.0));
                // 8 % of a 300 px picture's height.
                assert!((rect.height() - 24.0).abs() < 1e-3, "{rect:?}");
                assert!((rect.width() - 96.0).abs() < 1e-3, "{rect:?}");
            }
            other => panic!("{other:?}"),
        }
        // …and it is selectable, movable and turnable like every other
        // rectangle op, because that is all it is.
        let op = s.doc.annots[0].op.clone();
        assert!(op.rect().is_some() && op.pivot().is_some());
        let (frame, angle, _) = frame_of(None, &op);
        assert_eq!(angle, 0.0);
        assert!(
            hits(None, &op, frame.center(), 0.0),
            "the middle is not on it"
        );
        assert!(!hits(None, &op, Point::new(10.0, 10.0), 0.0));
    }

    #[test]
    fn a_drag_with_the_arrow_tool_commits_one_arrow() {
        let mut s = state(Tool::Arrow);
        drag(&mut s, (20.0, 30.0), (200.0, 130.0));
        assert_eq!(s.doc.annots.len(), 1);
        match &s.doc.annots[0].op {
            AnnotOp::Arrow { from, to, style } => {
                assert_eq!(*from, Point::new(20.0, 30.0));
                assert_eq!(*to, Point::new(200.0, 130.0));
                // The arrow is the one tool that draws fatter than its
                // preset — a pointer has to carry.
                assert_eq!(
                    style.width,
                    StrokeSize::Medium.width_for(400.0, 300.0) * dlv_doc::edit::ARROW_WIDTH_SCALE
                );
            }
            other => panic!("{other:?}"),
        }
        // …and exactly one undo step.
        assert!(s.undo());
        assert!(s.doc.annots.is_empty());
    }

    #[test]
    fn every_shape_tool_commits_its_own_op() {
        for (tool, name) in [
            (Tool::Box, "box"),
            (Tool::Ellipse, "ellipse"),
            (Tool::Highlight, "highlight"),
            (Tool::Pixelate, "pixelate"),
            (Tool::Pen, "pen"),
        ] {
            let mut s = state(tool);
            drag(&mut s, (10.0, 10.0), (110.0, 90.0));
            assert_eq!(s.doc.annots.len(), 1, "{name}");
            assert_eq!(s.doc.annots[0].label(), name);
        }
    }

    /// A box dragged from bottom-right to top-left is the same box.
    #[test]
    fn a_backwards_drag_is_the_same_rectangle() {
        let mut s = state(Tool::Box);
        drag(&mut s, (200.0, 150.0), (40.0, 20.0));
        match &s.doc.annots[0].op {
            AnnotOp::Rect { rect, .. } => {
                assert_eq!(
                    *rect,
                    Rect {
                        x0: 40.0,
                        y0: 20.0,
                        x1: 200.0,
                        y1: 150.0
                    }
                )
            }
            other => panic!("{other:?}"),
        }
    }

    /// A drag that leaves the picture is clamped to it — an annotation cannot
    /// live in the letterbox, because the letterbox is not in the file.
    #[test]
    fn a_drag_off_the_picture_is_clamped_to_it() {
        let mut s = state(Tool::Box);
        drag(&mut s, (-500.0, -500.0), (9000.0, 9000.0));
        match &s.doc.annots[0].op {
            AnnotOp::Rect { rect, .. } => assert_eq!(*rect, Rect::from_size(400.0, 300.0)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_pen_collects_points_and_skips_the_ones_that_did_not_move() {
        let mut s = state(Tool::Pen);
        let m = mapping();
        let b = m.content;
        update(&mut s, &m, &press(10.0, 10.0), b, None);
        for i in 0..20 {
            // Half of these are sub-threshold repeats of the previous point.
            update(
                &mut s,
                &m,
                &hold(10.0 + (i / 2) as f32 * 4.0, 10.0),
                b,
                None,
            );
        }
        update(&mut s, &m, &release(50.0, 10.0), b, None);
        match &s.doc.annots[0].op {
            AnnotOp::Freehand { points, .. } => {
                assert!(points.len() >= 8 && points.len() <= 12, "{}", points.len())
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_click_with_the_text_tool_opens_a_field_and_commits_on_close() {
        let mut s = state(Tool::Text);
        let m = mapping();
        assert!(update(&mut s, &m, &press(60.0, 40.0), m.content, None));
        let entry = s.text.as_mut().expect("field");
        assert_eq!(entry.at, Point::new(60.0, 40.0));
        entry.text = "note".into();
        commit_text(&mut s);
        match &s.doc.annots[0].op {
            AnnotOp::Text { at, text, size, .. } => {
                assert_eq!(*at, Point::new(60.0, 40.0));
                assert_eq!(text, "note");
                assert_eq!(
                    *size,
                    text_size_for(StrokeSize::Medium.width_for(400.0, 300.0))
                );
            }
            other => panic!("{other:?}"),
        }
        // A second click opens a new field rather than stacking two.
        update(&mut s, &m, &press(10.0, 10.0), m.content, None);
        assert!(s.text.is_some());
        assert_eq!(s.doc.annots.len(), 1);
    }

    #[test]
    fn an_empty_text_field_leaves_nothing_behind() {
        let mut s = state(Tool::Text);
        let m = mapping();
        update(&mut s, &m, &press(60.0, 40.0), m.content, None);
        commit_text(&mut s);
        assert!(s.doc.annots.is_empty());
        assert!(!s.is_dirty());
    }

    /// The pan tool is the escape hatch: it never claims the drag, so the
    /// gesture machine gets it and edit mode still pans and zooms.
    #[test]
    fn the_pan_tool_leaves_the_pointer_to_the_gesture_layer() {
        let mut s = state(Tool::Pan);
        let m = mapping();
        assert!(!update(&mut s, &m, &press(10.0, 10.0), m.content, None));
        assert!(s.drag.is_none());
        assert!(s.doc.annots.is_empty());
    }

    // ── The selection tool ─────────────────────────────────────────────────

    fn double_click(x: f32, y: f32) -> Pointer {
        Pointer {
            pos: Some(egui::pos2(x, y)),
            down: true,
            pressed: true,
            released: false,
            double: true,
            shift: false,
        }
    }

    /// A picture with one box on it, and the hand in hand.
    fn with_a_box() -> EditState {
        let mut s = state(Tool::Box);
        drag(&mut s, (100.0, 100.0), (200.0, 180.0));
        s.tool = Tool::Pan;
        s.history.clear();
        // As if it had just been saved, so the tests below can ask whether
        // *this* gesture wrote anything.
        s.saved = true;
        s
    }

    /// The whole point: an annotation is still there to be picked up after it
    /// has been drawn — and a press that finds nothing still belongs to the
    /// gesture machine, so the hand still pans.
    #[test]
    fn the_hand_picks_up_an_annotation_and_lets_everything_else_through() {
        let mut s = with_a_box();
        let m = mapping();
        // On the outline.
        assert!(update(&mut s, &m, &press(100.0, 140.0), m.content, None));
        assert_eq!(s.only_selected(), Some(0));
        // Inside it, away from the edge: a box is picked by its outline, so
        // this is a miss and a pan.
        assert!(!update(&mut s, &m, &press(150.0, 140.0), m.content, None));
        assert_eq!(s.only_selected(), None);
        // Nowhere near it.
        assert!(!update(&mut s, &m, &press(10.0, 10.0), m.content, None));
        assert_eq!(s.only_selected(), None);
        assert!(!s.is_dirty(), "picking things up is not an edit");
    }

    /// Dragging the selection moves it, in one undo step that puts it back
    /// exactly where it was.
    #[test]
    fn dragging_the_selection_moves_it_in_one_undo_step() {
        let mut s = with_a_box();
        let m = mapping();
        let before = s.doc.annots[0].clone();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        update(&mut s, &m, &hold(120.0, 150.0), m.content, None);
        update(&mut s, &m, &hold(140.0, 160.0), m.content, None);
        assert!(update(&mut s, &m, &release(140.0, 160.0), m.content, None));
        match &s.doc.annots[0].op {
            AnnotOp::Rect { rect, .. } => {
                assert_eq!(
                    *rect,
                    Rect {
                        x0: 140.0,
                        y0: 120.0,
                        x1: 240.0,
                        y1: 200.0
                    }
                )
            }
            other => panic!("{other:?}"),
        }
        assert!(s.grab.is_none());
        assert!(s.undo());
        assert_eq!(s.doc.annots[0], before);
        assert!(!s.undo(), "one drag is one step");
    }

    /// A click that wobbles is still a click: nothing is written, so selecting
    /// an annotation never costs an undo step you did not ask for.
    #[test]
    fn a_click_that_barely_moves_is_not_a_move() {
        let mut s = with_a_box();
        let m = mapping();
        let before = s.doc.annots[0].clone();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        update(&mut s, &m, &hold(101.0, 140.5), m.content, None);
        update(&mut s, &m, &release(101.0, 140.5), m.content, None);
        assert_eq!(s.doc.annots[0], before);
        assert!(!s.history.can_undo());
        assert!(!s.is_dirty());
    }

    /// An annotation cannot be dragged off the picture — the letterbox is not
    /// in the file, so nothing can be parked there.
    #[test]
    fn a_move_is_clamped_to_the_picture() {
        let mut s = with_a_box();
        let m = mapping();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        update(&mut s, &m, &hold(-900.0, -900.0), m.content, None);
        update(&mut s, &m, &release(-900.0, -900.0), m.content, None);
        match &s.doc.annots[0].op {
            // Flush against the top-left corner, still its own size — the
            // stroke's half-width is what the bounds include.
            AnnotOp::Rect { rect, style, .. } => {
                assert!((rect.x0 - style.width / 2.0).abs() < 0.01, "{rect:?}");
                assert!((rect.y0 - style.width / 2.0).abs() < 0.01, "{rect:?}");
                assert!((rect.width() - 100.0).abs() < 0.01, "{rect:?}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The selected annotation, deleted — and undo brings it back.
    #[test]
    fn delete_removes_the_selection_and_undo_puts_it_back() {
        let mut s = with_a_box();
        let m = mapping();
        assert!(!s.delete_selected(), "nothing selected, nothing deleted");
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        assert!(s.delete_selected());
        assert!(s.doc.annots.is_empty());
        assert_eq!(s.only_selected(), None);
        assert!(s.undo());
        assert_eq!(s.doc.annots.len(), 1);
    }

    /// A typo in a note is the mistake people actually make: double-clicking a
    /// text annotation reopens it, and committing writes over it **in place**
    /// so it keeps its position in the stacking order.
    #[test]
    fn double_clicking_text_retypes_it_in_place() {
        let mut s = state(Tool::Text);
        let m = mapping();
        update(&mut s, &m, &press(40.0, 40.0), m.content, None);
        s.text.as_mut().expect("field").text = "helo".into();
        commit_text(&mut s);
        // A second annotation on top, so "in place" means something.
        s.tool = Tool::Box;
        drag(&mut s, (200.0, 200.0), (260.0, 250.0));
        s.tool = Tool::Pan;

        assert!(update(
            &mut s,
            &m,
            &double_click(45.0, 45.0),
            m.content,
            None
        ));
        let entry = s.text.as_mut().expect("reopened");
        assert_eq!(entry.editing, Some(0));
        assert_eq!(entry.text, "helo");
        entry.text = "hello".into();
        commit_text(&mut s);
        assert_eq!(s.doc.annots.len(), 2);
        match &s.doc.annots[0].op {
            AnnotOp::Text { text, at, .. } => {
                assert_eq!(text, "hello");
                assert_eq!(*at, Point::new(40.0, 40.0));
            }
            other => panic!("{other:?} — the note moved out of its place"),
        }
        // …and it is one undo step back to the typo.
        assert!(s.undo());
        assert_eq!(s.doc.annots[0].label(), "text");
        match &s.doc.annots[0].op {
            AnnotOp::Text { text, .. } => assert_eq!(text, "helo"),
            other => panic!("{other:?}"),
        }
    }

    /// Esc out of a reopened field **lands** what was typed. The key people
    /// reach for to stop typing must not be the one that loses the sentence —
    /// `u` is the key that takes an edit back.
    #[test]
    fn escape_lands_a_retype_rather_than_dropping_it() {
        let mut s = state(Tool::Text);
        let m = mapping();
        update(&mut s, &m, &press(40.0, 40.0), m.content, None);
        s.text.as_mut().expect("field").text = "note".into();
        commit_text(&mut s);
        s.tool = Tool::Pan;
        s.history.clear();

        update(&mut s, &m, &double_click(45.0, 45.0), m.content, None);
        s.text.as_mut().expect("reopened").text = "better".into();
        assert!(s.cancel());
        assert!(s.text.is_none());
        match &s.doc.annots[0].op {
            AnnotOp::Text { text, .. } => assert_eq!(text, "better"),
            other => panic!("{other:?}"),
        }
        // …and it is one step back to what it said before, for the one press
        // that really does mean "take that back".
        assert!(s.undo());
        match &s.doc.annots[0].op {
            AnnotOp::Text { text, .. } => assert_eq!(text, "note"),
            other => panic!("{other:?}"),
        }
    }

    /// A click away from the field ends the edit — and does not open another
    /// field wherever the click landed.
    #[test]
    fn clicking_away_ends_the_edit() {
        let mut s = state(Tool::Text);
        let m = mapping();
        update(&mut s, &m, &press(40.0, 40.0), m.content, None);
        s.text.as_mut().expect("field").text = "note".into();
        update(&mut s, &m, &release(40.0, 40.0), m.content, None);
        // Somewhere else entirely.
        assert!(update(&mut s, &m, &press(300.0, 200.0), m.content, None));
        assert!(s.text.is_none(), "the field stayed open");
        assert_eq!(s.doc.annots.len(), 1, "the note did not land");
        // The *next* click is the one that starts a new note.
        update(&mut s, &m, &release(300.0, 200.0), m.content, None);
        update(&mut s, &m, &press(300.0, 200.0), m.content, None);
        assert!(s.text.is_some());
        assert_eq!(s.doc.annots.len(), 1);
    }

    /// The same, with the hand: a press anywhere lands what is being typed.
    #[test]
    fn a_press_with_the_hand_lands_the_open_field() {
        let mut s = state(Tool::Text);
        let m = mapping();
        update(&mut s, &m, &press(40.0, 40.0), m.content, None);
        s.text.as_mut().expect("field").text = "note".into();
        s.tool = Tool::Pan;
        update(&mut s, &m, &press(300.0, 220.0), m.content, None);
        assert!(s.text.is_none());
        assert_eq!(s.doc.annots.len(), 1);
    }

    /// Emptying a note is how you delete it with the keyboard already under
    /// your hands.
    #[test]
    fn emptying_a_reopened_note_removes_it() {
        let mut s = state(Tool::Text);
        let m = mapping();
        update(&mut s, &m, &press(40.0, 40.0), m.content, None);
        s.text.as_mut().expect("field").text = "note".into();
        commit_text(&mut s);
        s.tool = Tool::Pan;

        update(&mut s, &m, &double_click(45.0, 45.0), m.content, None);
        s.text.as_mut().expect("reopened").text = String::new();
        commit_text(&mut s);
        assert!(s.doc.annots.is_empty());
        assert_eq!(s.only_selected(), None);
        assert!(s.undo());
        assert_eq!(s.doc.annots.len(), 1);
    }

    /// Every kind of annotation can be picked up, and each by the part of it
    /// you would point at.
    #[test]
    fn every_op_is_pickable_by_the_shape_it_looks_like() {
        let m = mapping();
        let style = Style {
            color: dlv_doc::edit::PALETTE[0].1,
            width: 4.0,
        };
        let rect = Rect {
            x0: 100.0,
            y0: 100.0,
            x1: 200.0,
            y1: 180.0,
        };
        for (op, on, off) in [
            (
                AnnotOp::Arrow {
                    from: Point::new(100.0, 100.0),
                    to: Point::new(200.0, 100.0),
                    style,
                },
                (150.0, 101.0),
                (150.0, 160.0),
            ),
            (
                AnnotOp::Rect {
                    rect,
                    style,
                    angle: 0.0,
                },
                (100.0, 140.0),
                (150.0, 140.0),
            ),
            (
                AnnotOp::Ellipse {
                    rect,
                    style,
                    angle: 0.0,
                },
                (150.0, 100.0),
                (150.0, 140.0),
            ),
            (
                AnnotOp::Highlight {
                    rect,
                    color: style.color,
                    angle: 0.0,
                },
                // Filled, so anywhere inside it is on it.
                (150.0, 140.0),
                (250.0, 250.0),
            ),
            (
                AnnotOp::Pixelate {
                    rect,
                    block: 12.0,
                    angle: 0.0,
                },
                (150.0, 140.0),
                (250.0, 250.0),
            ),
            (
                AnnotOp::Freehand {
                    points: vec![
                        Point::new(100.0, 100.0),
                        Point::new(140.0, 140.0),
                        Point::new(180.0, 100.0),
                    ],
                    style,
                },
                (140.0, 140.0),
                (140.0, 100.0),
            ),
            (
                AnnotOp::Text {
                    at: Point::new(100.0, 100.0),
                    text: "note".into(),
                    color: style.color,
                    size: 24.0,
                },
                (104.0, 106.0),
                (100.0, 250.0),
            ),
        ] {
            let mut s = state(Tool::Pan);
            let label = op.label();
            s.doc.annots.push(op.into());
            assert!(
                update(&mut s, &m, &press(on.0, on.1), m.content, None),
                "{label} could not be picked up at {on:?}"
            );
            assert_eq!(s.only_selected(), Some(0), "{label}");
            assert!(
                !update(&mut s, &m, &press(off.0, off.1), m.content, None),
                "{label} swallowed a click at {off:?} that was not on it"
            );
            assert_eq!(s.only_selected(), None, "{label}");
        }
    }

    // ── Handles ────────────────────────────────────────────────────────────

    fn shift_press(x: f32, y: f32) -> Pointer {
        Pointer {
            shift: true,
            ..press(x, y)
        }
    }
    fn shift_hold(x: f32, y: f32) -> Pointer {
        Pointer {
            shift: true,
            ..hold(x, y)
        }
    }

    /// Press at `from`, drag to `to`, let go — with the hand in hand, which is
    /// what makes it a handle gesture rather than a drawing one.
    fn handle_drag(s: &mut EditState, from: (f32, f32), to: (f32, f32)) {
        let m = mapping();
        update(s, &m, &press(from.0, from.1), m.content, None);
        update(s, &m, &hold(to.0, to.1), m.content, None);
        update(s, &m, &release(to.0, to.1), m.content, None);
    }

    fn corner_at(s: &EditState, i: usize) -> egui::Pos2 {
        let op = &s.doc.annots[s.only_selected().expect("a selection")];
        handles_of(None, op, &mapping())
            .points
            .iter()
            .find(|(h, _)| *h == Handle::Corner(i))
            .expect("a corner")
            .1
    }

    fn knob_at(s: &EditState) -> egui::Pos2 {
        let op = &s.doc.annots[s.only_selected().expect("a selection")];
        handles_of(None, op, &mapping())
            .points
            .iter()
            .find(|(h, _)| *h == Handle::Rotate)
            .expect("the knob")
            .1
    }

    fn rect_of(s: &EditState) -> Rect {
        s.doc.annots[0].rect().expect("a rectangle")
    }

    /// **A corner points along the diagonal it is on**, whatever shape the
    /// selection is and whichever way it is turned.
    ///
    /// The bug this pins: the arrows were picked by the *angle* to the corner,
    /// which on a wide, short selection — a signature, a line of text, most
    /// highlights — is near enough horizontal at all four corners, so every
    /// handle wore `ResizeHorizontal` and promised a drag that only ever went
    /// sideways.
    #[test]
    fn a_corner_wears_the_diagonal_it_sits_on() {
        use egui::CursorIcon::{Grab, Move, ResizeNeSw, ResizeNwSe};
        let m = mapping();
        let cursor_of = |op: &AnnotOp, h: Handle| handle_cursor(h, &handles_of(None, op, &m));
        let style = Style {
            color: dlv_doc::edit::PALETTE[0].1,
            width: 4.0,
        };
        // Corners run top-left, top-right, bottom-right, bottom-left, so the
        // two diagonals alternate — and a wide box is no different from a tall
        // one.
        for rect in [
            Rect {
                x0: 40.0,
                y0: 40.0,
                x1: 340.0,
                y1: 120.0,
            }, // wide and short
            Rect {
                x0: 40.0,
                y0: 40.0,
                x1: 90.0,
                y1: 280.0,
            }, // tall and thin
            Rect {
                x0: 40.0,
                y0: 40.0,
                x1: 140.0,
                y1: 140.0,
            }, // square
        ] {
            let op = AnnotOp::Rect {
                rect,
                style,
                angle: 0.0,
            };
            for (i, want) in [
                (0, ResizeNwSe),
                (1, ResizeNeSw),
                (2, ResizeNwSe),
                (3, ResizeNeSw),
            ] {
                assert_eq!(
                    cursor_of(&op, Handle::Corner(i)),
                    want,
                    "corner {i} of {rect:?}"
                );
            }
            // The knob and the body keep what they always wore.
            assert_eq!(cursor_of(&op, Handle::Rotate), Grab);
            assert_eq!(cursor_of(&op, Handle::Body), Move);
        }
        // Turned a quarter turn, the corner that *looks* top-left is the one
        // that reads north-west — which is what taking the direction off the
        // screen position buys, and what a nominal corner could never say.
        let turned = AnnotOp::Rect {
            rect: Rect {
                x0: 40.0,
                y0: 40.0,
                x1: 340.0,
                y1: 120.0,
            },
            style,
            angle: std::f32::consts::FRAC_PI_2,
        };
        for (i, want) in [
            (0, ResizeNeSw),
            (1, ResizeNwSe),
            (2, ResizeNeSw),
            (3, ResizeNwSe),
        ] {
            assert_eq!(
                cursor_of(&turned, Handle::Corner(i)),
                want,
                "turned corner {i}"
            );
        }
        // An arrow's two ends read as the shaft they are on: one diagonal
        // pointing down-right, the other pointing up-right.
        for (to, want) in [
            (Point::new(300.0, 200.0), ResizeNwSe),
            (Point::new(300.0, 20.0), ResizeNeSw),
        ] {
            let arrow = AnnotOp::Arrow {
                from: Point::new(100.0, 100.0),
                to,
                style,
            };
            assert_eq!(cursor_of(&arrow, Handle::End(0)), want);
            assert_eq!(
                cursor_of(&arrow, Handle::End(1)),
                want,
                "both ends, one shaft"
            );
        }
        // Nothing anywhere on a selection asks for the sideways arrows any
        // more: a corner moves in both axes, always.
        let op = AnnotOp::Rect {
            rect: Rect {
                x0: 40.0,
                y0: 40.0,
                x1: 340.0,
                y1: 120.0,
            },
            style,
            angle: 0.3,
        };
        for i in 0..4 {
            let c = cursor_of(&op, Handle::Corner(i));
            assert!(c == ResizeNwSe || c == ResizeNeSw, "corner {i} wore {c:?}");
        }
    }

    /// Dragging a corner moves that corner and holds the opposite one still —
    /// which is the whole definition of a resize.
    #[test]
    fn a_corner_resizes_about_the_opposite_corner() {
        let mut s = with_a_box();
        let m = mapping();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        let before = rect_of(&s);
        // The bottom-right corner, out to (260, 240).
        let corner = corner_at(&s, 2);
        handle_drag(&mut s, (corner.x, corner.y), (260.0, 240.0));
        let after = rect_of(&s);
        // The top-left is where it was…
        assert!((after.x0 - before.x0).abs() < 0.01, "{after:?}");
        assert!((after.y0 - before.y0).abs() < 0.01, "{after:?}");
        // …and the bottom-right followed the pointer, less the half-stroke the
        // frame is padded by.
        let pad = match &s.doc.annots[0].op {
            AnnotOp::Rect { style, .. } => style.width / 2.0,
            other => panic!("{other:?}"),
        };
        assert!((after.x1 - (260.0 - pad)).abs() < 0.5, "{after:?}");
        assert!((after.y1 - (240.0 - pad)).abs() < 0.5, "{after:?}");
        // One drag, one undo step, all the way back.
        assert!(s.undo());
        assert_eq!(rect_of(&s), before);
    }

    /// Shift keeps the proportions.
    #[test]
    fn shift_resizes_a_box_in_proportion() {
        let mut s = with_a_box();
        let m = mapping();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        let before = rect_of(&s);
        let aspect = before.width() / before.height();
        let corner = corner_at(&s, 2);
        update(
            &mut s,
            &m,
            &shift_press(corner.x, corner.y),
            m.content,
            None,
        );
        // Far more x than y: without the constraint this would be a much wider
        // box than it is tall.
        update(&mut s, &m, &shift_hold(340.0, 200.0), m.content, None);
        let after = rect_of(&s);
        assert!(
            ((after.width() / after.height()) - aspect).abs() < 0.02,
            "{after:?} is not {aspect}"
        );
        assert!(after.width() > before.width());
    }

    /// A **signature** keeps its proportions with no Shift and against one:
    /// it is a name, and a squashed name is not a signature. Shift changes
    /// nothing, which is the point — there is no way to ask for the other
    /// behaviour because there is no other behaviour to ask for.
    #[test]
    fn a_signature_always_resizes_in_proportion() {
        let sig = dlv_doc::Signature {
            label: "7 Aug 2026".into(),
            ink: dlv_doc::signature::Ink::Drawn(vec![vec![
                Point::new(0.0, 1.0),
                Point::new(1.0, 0.0),
            ]]),
            aspect: 4.0,
            path: None,
        };
        let m = mapping();
        for held in [false, true] {
            let mut s = state(Tool::Signature);
            s.set_signatures(vec![sig.clone()]);
            drag(&mut s, (40.0, 60.0), (240.0, 110.0));
            let before = rect_of(&s);
            let aspect = before.width() / before.height();
            assert!((aspect - 4.0).abs() < 1e-3, "{before:?}");
            s.tool = Tool::Pan;
            update(
                &mut s,
                &m,
                &press(before.center().x, before.center().y),
                m.content,
                None,
            );
            let corner = corner_at(&s, 2);
            type At = fn(f32, f32) -> Pointer;
            let (down, moved): (At, At) = match held {
                true => (shift_press, shift_hold),
                false => (press, hold),
            };
            update(&mut s, &m, &down(corner.x, corner.y), m.content, None);
            // Far more x than y: a freeform resize would come out much wider
            // than it is tall.
            update(&mut s, &m, &moved(390.0, 140.0), m.content, None);
            let after = rect_of(&s);
            assert!(after.width() > before.width(), "{after:?} (shift {held})");
            assert!(
                ((after.width() / after.height()) - aspect).abs() < 0.02,
                "{after:?} is not {aspect} (shift {held})"
            );
        }
    }

    /// The knob turns the shape by however far the pointer has swung about the
    /// middle of it — and the rectangle it is stored as does not move.
    #[test]
    fn the_knob_turns_the_shape_about_its_middle() {
        let mut s = with_a_box();
        let m = mapping();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        let before = rect_of(&s);
        let knob = knob_at(&s);
        let c = before.center();
        // Swing the knob a quarter turn clockwise: from above the middle to
        // the right of it.
        let radius = (knob.y - c.y).abs();
        handle_drag(&mut s, (knob.x, knob.y), (c.x + radius, c.y));
        let angle = s.doc.annots[0].angle();
        assert!(
            (angle - std::f32::consts::FRAC_PI_2).abs() < 0.02,
            "{angle} is not a quarter turn"
        );
        // The stored rectangle is untouched: a turn is an angle, not new
        // coordinates.
        assert_eq!(rect_of(&s), before);
        assert!(s.undo());
        assert_eq!(s.doc.annots[0].angle(), 0.0);
    }

    /// The turn finds the eight compass points on its own — you do not have
    /// to hold anything to get a box that is square to the picture, or at a
    /// clean 45°.
    #[test]
    fn a_turn_snaps_to_the_nearest_45_on_its_own() {
        // Just short of a detent snaps onto it; halfway between two is left
        // exactly where it was put.
        for (asked, want) in [(43.0f32, 45.0f32), (2.0, 0.0), (30.0, 30.0), (88.0, 90.0)] {
            let mut s = with_a_box();
            let m = mapping();
            update(&mut s, &m, &press(100.0, 140.0), m.content, None);
            let c = rect_of(&s).center();
            let knob = knob_at(&s);
            let radius = (knob.y - c.y).abs();
            update(&mut s, &m, &press(knob.x, knob.y), m.content, None);
            let a = (-90.0 + asked).to_radians();
            update(
                &mut s,
                &m,
                &hold(c.x + radius * a.cos(), c.y + radius * a.sin()),
                m.content,
                None,
            );
            let got = s.doc.annots[0].angle().to_degrees();
            assert!((got - want).abs() < 0.5, "asked for {asked}, got {got}");
        }
    }

    /// Shift snaps the turn to 45° from anywhere.
    #[test]
    fn shift_snaps_the_turn() {
        let mut s = with_a_box();
        let m = mapping();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        let c = rect_of(&s).center();
        let knob = knob_at(&s);
        let radius = (knob.y - c.y).abs();
        update(&mut s, &m, &shift_press(knob.x, knob.y), m.content, None);
        // 40° is well outside the detent's own pull, and Shift lands it on
        // 45° anyway.
        let a = (-90.0f32 + 40.0).to_radians();
        update(
            &mut s,
            &m,
            &shift_hold(c.x + radius * a.cos(), c.y + radius * a.sin()),
            m.content,
            None,
        );
        let degrees = s.doc.annots[0].angle().to_degrees();
        assert!((degrees - 45.0).abs() < 0.01, "{degrees}");
    }

    /// A turned shape resizes in its **own** frame: the corner you are not
    /// holding stays exactly where it is on the picture, however far round the
    /// shape has been swung.
    #[test]
    fn a_turned_box_resizes_about_its_own_anchor() {
        let mut s = with_a_box();
        s.doc.annots[0].set_angle(0.7);
        s.select_only(0);
        let anchor_before = dlv_doc::edit::corners_of(
            frame_of(None, &s.doc.annots[0]).0,
            0.7,
            rect_of(&s).center(),
        )[0];
        let corner = corner_at(&s, 2);
        handle_drag(
            &mut s,
            (corner.x, corner.y),
            (corner.x + 40.0, corner.y + 25.0),
        );
        let after = &s.doc.annots[0];
        let pivot = after.pivot().expect("a rectangle has a pivot");
        let anchor_after =
            dlv_doc::edit::corners_of(frame_of(None, after).0, after.angle(), pivot)[0];
        assert!(
            (anchor_after.x - anchor_before.x).abs() < 0.5
                && (anchor_after.y - anchor_before.y).abs() < 0.5,
            "{anchor_after:?} vs {anchor_before:?}"
        );
        assert_eq!(after.angle(), 0.7, "a resize is not a turn");
    }

    /// An arrow gets its two ends and no frame — dragging one moves it and
    /// leaves the other exactly where it is.
    #[test]
    fn an_arrow_has_two_ends_and_no_box() {
        let mut s = state(Tool::Arrow);
        drag(&mut s, (40.0, 40.0), (200.0, 120.0));
        s.tool = Tool::Pan;
        let m = mapping();
        update(&mut s, &m, &press(120.0, 80.0), m.content, None);
        assert_eq!(s.only_selected(), Some(0));
        let h = handles_of(None, &s.doc.annots[0], &m);
        assert!(h.quad.is_empty(), "an arrow must not wear a frame");
        assert_eq!(h.points.len(), 2);
        // Drag the point.
        handle_drag(&mut s, (200.0, 120.0), (300.0, 60.0));
        match &s.doc.annots[0].op {
            AnnotOp::Arrow { from, to, .. } => {
                assert_eq!(*from, Point::new(40.0, 40.0), "the tail moved");
                assert_eq!(*to, Point::new(300.0, 60.0));
            }
            other => panic!("{other:?}"),
        }
    }

    /// Text is scaled, never stretched: one number is its size, and the corner
    /// you are not holding stays put.
    #[test]
    fn a_text_corner_scales_the_type() {
        let mut s = state(Tool::Text);
        let m = mapping();
        update(&mut s, &m, &press(60.0, 60.0), m.content, None);
        s.text.as_mut().expect("field").text = "note".into();
        commit_text(&mut s);
        s.tool = Tool::Pan;
        update(&mut s, &m, &press(64.0, 66.0), m.content, None);
        assert_eq!(s.only_selected(), Some(0));
        let size_before = match &s.doc.annots[0].op {
            AnnotOp::Text { size, .. } => *size,
            other => panic!("{other:?}"),
        };
        let frame_before = frame_of(None, &s.doc.annots[0]).0;
        // Drag the bottom-right corner out and away.
        let corner = corner_at(&s, 2);
        handle_drag(
            &mut s,
            (corner.x, corner.y),
            (corner.x + 60.0, corner.y + 40.0),
        );
        match &s.doc.annots[0].op {
            AnnotOp::Text { size, .. } => {
                assert!(*size > size_before * 1.2, "{size} vs {size_before}");
            }
            other => panic!("{other:?}"),
        }
        // The corner opposite the one that was dragged did not move. It is the
        // **frame's** corner that is anchored, not the op's `at` — the anchor
        // the document stores sits a little above and left of the letters, and
        // that offset scales with the type like everything else.
        let frame_after = frame_of(None, &s.doc.annots[0]).0;
        assert!(
            (frame_after.x0 - frame_before.x0).abs() < 0.5,
            "{frame_after:?}"
        );
        assert!(
            (frame_after.y0 - frame_before.y0).abs() < 0.5,
            "{frame_after:?}"
        );
    }

    /// A squiggle has no rectangle and no angle of its own, so both gestures
    /// land on the points it is made of — and both have to keep it a squiggle.
    #[test]
    fn a_squiggle_scales_and_turns_by_its_points() {
        let mut s = state(Tool::Pen);
        let m = mapping();
        update(&mut s, &m, &press(100.0, 100.0), m.content, None);
        for i in 1..=10 {
            update(
                &mut s,
                &m,
                &hold(100.0 + i as f32 * 8.0, 100.0 + i as f32 * 4.0),
                m.content,
                None,
            );
        }
        update(&mut s, &m, &release(180.0, 140.0), m.content, None);
        s.tool = Tool::Pan;
        update(&mut s, &m, &press(140.0, 120.0), m.content, None);
        assert_eq!(s.only_selected(), Some(0));
        let count = match &s.doc.annots[0].op {
            AnnotOp::Freehand { points, .. } => points.len(),
            other => panic!("{other:?}"),
        };
        let before = op_bounds(None, &s.doc.annots[0]);

        // Wider, by the bottom-right corner.
        let corner = corner_at(&s, 2);
        handle_drag(&mut s, (corner.x, corner.y), (corner.x + 80.0, corner.y));
        let after = op_bounds(None, &s.doc.annots[0]);
        assert!(after.width() > before.width() * 1.5, "{after:?}");
        assert!((after.height() - before.height()).abs() < 1.0, "{after:?}");
        assert!((after.x0 - before.x0).abs() < 0.5, "the left edge moved");

        // …and turned a quarter turn, which for a squiggle is new points and
        // still no angle.
        let c = op_bounds(None, &s.doc.annots[0]).center();
        let knob = knob_at(&s);
        let radius = (knob.y - c.y).abs();
        handle_drag(&mut s, (knob.x, knob.y), (c.x + radius, c.y));
        match &s.doc.annots[0].op {
            AnnotOp::Freehand { points, .. } => {
                assert_eq!(points.len(), count, "the squiggle lost points");
                let turned = op_bounds(None, &s.doc.annots[0]);
                // The quarter turn swapped which way it runs.
                assert!(turned.height() > turned.width(), "{turned:?}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(s.doc.annots[0].angle(), 0.0);
    }

    /// The frame around a note hugs the **letters**, not the line box they sit
    /// in — the web's `text-box: trim-both`, by measuring the ink.
    #[test]
    fn the_text_frame_is_tighter_than_the_line_box() {
        let op = AnnotOp::Text {
            at: Point::new(50.0, 50.0),
            text: "note".into(),
            color: dlv_doc::edit::PALETTE[0].1,
            size: 40.0,
        };
        let (frame, angle, _) = frame_of(None, &op);
        let (_, line_height) = text_extent(None, "note", 40.0);
        assert!(
            frame.height() < line_height * 0.9,
            "{frame:?} is the whole line box"
        );
        // …and it still starts where the letters start, not above them.
        assert!(frame.y0 > 50.0, "{frame:?}");
        assert!(frame.y1 <= 50.0 + line_height, "{frame:?}");
        // A note does not turn, and that is now a property of the op itself.
        assert_eq!(angle, 0.0);
        assert_eq!(op.angle(), 0.0);
        assert!(op.pivot().is_none());
    }

    /// A handle is grabbed in preference to whatever is under it, including
    /// the annotation it belongs to — that is what lets a corner be caught at
    /// all on a shape that fills the picture.
    #[test]
    fn a_handle_outranks_the_shape_under_it() {
        let mut s = with_a_box();
        let m = mapping();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        let corner = corner_at(&s, 0);
        update(&mut s, &m, &press(corner.x, corner.y), m.content, None);
        assert!(matches!(
            s.grab.as_ref().map(|g| g.handle),
            Some(Handle::Corner(0))
        ));
    }

    /// Turning a shape turns what you can click on, too.
    #[test]
    fn a_turned_shape_is_picked_where_it_is_drawn() {
        let mut s = with_a_box();
        let m = mapping();
        // A wide, short box, turned a quarter turn about its middle.
        s.doc.annots[0].set_rect(Rect {
            x0: 100.0,
            y0: 140.0,
            x1: 220.0,
            y1: 160.0,
        });
        s.doc.annots[0].set_angle(std::f32::consts::FRAC_PI_2);
        // The left edge of the upright box is no longer under the pointer…
        assert!(!update(&mut s, &m, &press(100.0, 150.0), m.content, None));
        // …it is where the quarter turn put it: the top edge of a tall box.
        assert!(update(&mut s, &m, &press(160.0, 90.0), m.content, None));
        assert_eq!(s.only_selected(), Some(0));
    }

    /// Two annotations under one point: the one drawn last is the one on top,
    /// and the one on top is the one you get.
    #[test]
    fn the_topmost_annotation_wins() {
        let mut s = state(Tool::Box);
        drag(&mut s, (100.0, 100.0), (200.0, 180.0));
        drag(&mut s, (100.0, 100.0), (200.0, 180.0));
        s.tool = Tool::Pan;
        let m = mapping();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        assert_eq!(s.only_selected(), Some(1));
    }

    /// Reaching for a drawing tool puts the selection down: the outline
    /// belongs to the hand and to nothing else.
    #[test]
    fn drawing_something_new_drops_the_selection() {
        let mut s = with_a_box();
        let m = mapping();
        update(&mut s, &m, &press(100.0, 140.0), m.content, None);
        assert_eq!(s.only_selected(), Some(0));
        s.tool = Tool::Arrow;
        drag(&mut s, (10.0, 10.0), (60.0, 60.0));
        assert_eq!(s.only_selected(), None);
    }

    /// The op the preview draws and the op that gets committed are the same
    /// object — there is no second description of "what I am drawing".
    #[test]
    fn the_live_preview_is_the_op_that_commits() {
        let mut s = state(Tool::Ellipse);
        let m = mapping();
        update(&mut s, &m, &press(10.0, 20.0), m.content, None);
        update(&mut s, &m, &hold(90.0, 70.0), m.content, None);
        let live = s.drag.as_ref().and_then(Drag::op).expect("live op");
        update(&mut s, &m, &release(90.0, 70.0), m.content, None);
        assert_eq!(s.doc.annots[0].op, live);
    }

    // ── The marquee ────────────────────────────────────────────────────────

    /// Three boxes in a row along the top, well clear of each other, and the
    /// hand in hand.
    fn with_three_boxes() -> EditState {
        let mut s = state(Tool::Box);
        drag(&mut s, (10.0, 10.0), (60.0, 60.0));
        drag(&mut s, (100.0, 10.0), (150.0, 60.0));
        drag(&mut s, (300.0, 200.0), (360.0, 260.0));
        s.tool = Tool::Pan;
        s.history.clear();
        s.saved = true;
        s
    }

    /// A drag across empty picture sweeps up everything it touched, and
    /// touches nothing it did not.
    #[test]
    fn a_marquee_selects_everything_it_crosses() {
        let mut s = with_three_boxes();
        let m = mapping();
        assert!(marquee(&mut s, &m, &press(5.0, 90.0), m.content));
        marquee(&mut s, &m, &hold(120.0, 70.0), m.content);
        // Still empty: the rectangle is below both of the top boxes.
        assert!(s.selected.is_empty());
        marquee(&mut s, &m, &hold(120.0, 5.0), m.content);
        assert_eq!(s.selected, vec![0, 1]);
        marquee(&mut s, &m, &release(120.0, 5.0), m.content);
        assert!(s.marquee.is_none(), "the rectangle ends with the drag");
        assert_eq!(s.selected, vec![0, 1]);
        assert!(!s.is_dirty(), "selecting is not an edit");
    }

    /// Shift keeps what was already selected; a plain drag replaces it.
    #[test]
    fn shift_adds_to_the_selection_and_a_plain_drag_replaces_it() {
        let mut s = with_three_boxes();
        let m = mapping();
        // The lone box in the corner, on its own.
        marquee(&mut s, &m, &press(250.0, 150.0), m.content);
        marquee(&mut s, &m, &hold(390.0, 290.0), m.content);
        marquee(&mut s, &m, &release(390.0, 290.0), m.content);
        assert_eq!(s.selected, vec![2]);
        // …plus the two along the top.
        marquee(&mut s, &m, &shift_press(200.0, 150.0), m.content);
        marquee(&mut s, &m, &shift_hold(5.0, 5.0), m.content);
        assert_eq!(s.selected, vec![2, 0, 1]);
        marquee(&mut s, &m, &release(5.0, 5.0), m.content);
        // A plain one starts over.
        marquee(&mut s, &m, &press(90.0, 90.0), m.content);
        marquee(&mut s, &m, &hold(5.0, 5.0), m.content);
        assert_eq!(s.selected, vec![0]);
    }

    /// A marquee let go of **outside the window** ends with the drag like any
    /// other: the rectangle goes away, what it crossed stays selected, and the
    /// frame is not handed to the gesture machine to pan with.
    #[test]
    fn a_marquee_that_leaves_the_window_ends_rather_than_hanging() {
        let mut s = with_three_boxes();
        let m = mapping();
        marquee(&mut s, &m, &press(5.0, 90.0), m.content);
        marquee(&mut s, &m, &hold(120.0, 5.0), m.content);
        assert_eq!(s.selected, vec![0, 1]);
        // The pointer is gone: no position, and the button never came up here.
        let lost = Pointer {
            pos: None,
            down: true,
            pressed: false,
            released: false,
            double: false,
            shift: false,
        };
        assert!(
            marquee(&mut s, &m, &lost, m.content),
            "the drag fell through to the gesture machine"
        );
        assert!(s.marquee.is_none(), "the rectangle outlived the drag");
        assert_eq!(s.selected, vec![0, 1], "what it caught was thrown away");
        assert!(!s.is_dirty(), "selecting is not an edit");
        // …and with nothing in hand it is still the gesture machine's frame.
        assert!(!marquee(&mut s, &m, &lost, m.content));
    }

    /// Zoomed in, a drag on empty picture is a pan — so it is handed straight
    /// back to the gesture machine, exactly as it was before the marquee
    /// existed.
    #[test]
    fn no_marquee_while_the_picture_can_be_panned() {
        let mut s = with_three_boxes();
        let m = mapping();
        assert!(!update(&mut s, &m, &press(200.0, 150.0), m.content, None));
        assert!(s.marquee.is_none());
    }

    /// The whole set moves together, in one undo step, and keeps its shape.
    #[test]
    fn a_set_moves_as_one_in_one_undo_step() {
        let mut s = with_three_boxes();
        let m = mapping();
        let before: Vec<AnnotOp> = s.doc.annots.iter().map(|a| a.op.clone()).collect();
        marquee(&mut s, &m, &press(200.0, 150.0), m.content);
        marquee(&mut s, &m, &hold(5.0, 5.0), m.content);
        marquee(&mut s, &m, &release(5.0, 5.0), m.content);
        assert_eq!(s.selected, vec![0, 1]);
        // Grab one member and drag: the other comes with it.
        marquee(&mut s, &m, &press(10.0, 35.0), m.content);
        marquee(&mut s, &m, &hold(30.0, 55.0), m.content);
        marquee(&mut s, &m, &release(30.0, 55.0), m.content);
        for i in [0, 1] {
            let (a, b) = (
                op_bounds(None, &before[i]),
                op_bounds(None, &s.doc.annots[i]),
            );
            assert!(
                (b.x0 - a.x0 - 20.0).abs() < 0.01 && (b.y0 - a.y0 - 20.0).abs() < 0.01,
                "annotation {i} did not travel with the set"
            );
            assert!((b.width() - a.width()).abs() < 0.01, "{i} changed shape");
        }
        // The one that was not selected stayed put.
        assert_eq!(s.doc.annots[2].op, before[2]);
        assert!(s.undo(), "one step puts the whole move back");
        let after: Vec<AnnotOp> = s.doc.annots.iter().map(|a| a.op.clone()).collect();
        assert_eq!(after, before);
    }

    /// Several selected, all deleted, in one step.
    #[test]
    fn delete_takes_the_whole_set() {
        let mut s = with_three_boxes();
        let m = mapping();
        marquee(&mut s, &m, &press(200.0, 150.0), m.content);
        marquee(&mut s, &m, &hold(5.0, 5.0), m.content);
        marquee(&mut s, &m, &release(5.0, 5.0), m.content);
        assert!(s.delete_selected());
        assert_eq!(s.doc.annots.len(), 1, "only the untouched one is left");
        assert!(s.undo());
        assert_eq!(s.doc.annots.len(), 3);
    }

    /// A set has no handles: a corner and a rotate knob describe one shape,
    /// and there is no answer to what they would mean for six.
    #[test]
    fn a_set_wears_no_handles() {
        let mut s = with_three_boxes();
        let m = mapping();
        marquee(&mut s, &m, &press(200.0, 150.0), m.content);
        marquee(&mut s, &m, &hold(5.0, 5.0), m.content);
        marquee(&mut s, &m, &release(5.0, 5.0), m.content);
        assert!(s.selected.len() > 1);
        assert!(grab_handle(None, &s, &m, egui::pos2(10.0, 10.0)).is_none());
        // …and one selected still does.
        s.select_only(0);
        let corner = handles_of(None, &s.doc.annots[0], &m).points[0].1;
        assert!(grab_handle(None, &s, &m, corner).is_some());
    }

    /// Shift-clicking a member takes it back out — the way you undo the one
    /// the rectangle caught by accident.
    #[test]
    fn shift_clicking_a_member_removes_it() {
        let mut s = with_three_boxes();
        let m = mapping();
        marquee(&mut s, &m, &press(200.0, 150.0), m.content);
        marquee(&mut s, &m, &hold(5.0, 5.0), m.content);
        marquee(&mut s, &m, &release(5.0, 5.0), m.content);
        assert_eq!(s.selected, vec![0, 1]);
        // On the second box's outline.
        marquee(&mut s, &m, &shift_press(100.0, 35.0), m.content);
        assert_eq!(s.selected, vec![0]);
        assert!(!s.is_dirty());
    }

    /// Esc puts a half-drawn rectangle down before it puts the selection down.
    #[test]
    fn escape_cancels_the_marquee_before_the_selection() {
        let mut s = with_three_boxes();
        let m = mapping();
        s.select_only(2);
        // Shift, so there is still a selection under the rectangle to put down
        // second — a plain press starts the rectangle *from* nothing, which is
        // what makes it replace rather than add.
        marquee(&mut s, &m, &shift_press(200.0, 150.0), m.content);
        assert!(s.marquee.is_some());
        assert_eq!(s.selected, vec![2]);
        assert!(s.cancel());
        assert!(s.marquee.is_none());
        assert!(s.cancel(), "and then the selection");
        assert!(s.selected.is_empty());
    }

    // ── Annotations on a clip ──────────────────────────────────────────────

    /// The same tools, the same drag machine — and a window on each mark that
    /// says which frames it is over.
    fn clip_state(tool: Tool, now_us: i64) -> EditState {
        let mut s = EditState::new(
            std::path::Path::new("/tmp/x.mp4"),
            crate::edit::Media::Video,
        );
        s.tool = tool;
        s.clock = Some(crate::edit::Clock {
            now_us,
            end_us: 30_000_000,
        });
        s
    }

    /// Drawing on a clip commits the same op a still would get, plus the
    /// window the playhead and the slider decide between them.
    #[test]
    fn a_drag_on_a_clip_commits_an_op_with_a_window() {
        let mut s = clip_state(Tool::Arrow, 4_000_000);
        drag(&mut s, (20.0, 30.0), (200.0, 130.0));
        assert_eq!(s.doc.annots.len(), 1);
        assert!(matches!(s.doc.annots[0].op, AnnotOp::Arrow { .. }));
        let span = s.doc.annots[0].shown.expect("a window");
        assert_eq!((span.start_us, span.end_us), (4_000_000, 9_000_000));
    }

    /// A mark the playhead is not inside is not on the picture: it cannot be
    /// clicked, and a rectangle dragged straight over it does not catch it.
    #[test]
    fn a_mark_outside_its_window_cannot_be_picked_up() {
        let mut s = clip_state(Tool::Box, 1_000_000);
        drag(&mut s, (20.0, 20.0), (120.0, 100.0));
        s.tool = Tool::Pan;
        let m = mapping();

        // Inside the window: the outline is a target, and the marquee finds it.
        assert_eq!(hit_test(None, &s, &m, egui::pos2(20.0, 60.0)), Some(0));
        marquee(&mut s, &m, &press(300.0, 250.0), m.content);
        marquee(&mut s, &m, &hold(5.0, 5.0), m.content);
        marquee(&mut s, &m, &release(5.0, 5.0), m.content);
        assert_eq!(s.selected, vec![0]);
        s.selected.clear();

        // Past it: neither.
        s.clock = Some(crate::edit::Clock {
            now_us: 20_000_000,
            end_us: 30_000_000,
        });
        assert_eq!(hit_test(None, &s, &m, egui::pos2(20.0, 60.0)), None);
        marquee(&mut s, &m, &press(300.0, 250.0), m.content);
        marquee(&mut s, &m, &hold(5.0, 5.0), m.content);
        marquee(&mut s, &m, &release(5.0, 5.0), m.content);
        assert!(s.selected.is_empty(), "a marquee caught an invisible mark");
    }

    /// Only the marks whose window covers the playhead are painted — the whole
    /// point of the feature, checked where it is decided.
    #[test]
    fn the_painter_draws_only_the_marks_the_playhead_is_inside() {
        let mut s = clip_state(Tool::Box, 0);
        drag(&mut s, (20.0, 20.0), (120.0, 100.0));
        s.clock = Some(crate::edit::Clock {
            now_us: 10_000_000,
            end_us: 30_000_000,
        });
        drag(&mut s, (200.0, 20.0), (300.0, 100.0));
        assert_eq!(s.doc.annots.len(), 2);
        let m = mapping();
        let ctx = egui::Context::default();
        for (now, want) in [
            (0i64, 1usize),
            (4_999_999, 1),
            (6_000_000, 0),
            (12_000_000, 1),
        ] {
            s.clock = Some(crate::edit::Clock {
                now_us: now,
                end_us: 30_000_000,
            });
            let visible = s
                .doc
                .annots
                .iter()
                .filter(|a| a.visible_at(s.now_us()))
                .count();
            assert_eq!(visible, want, "at {now} µs");
            // …and the painter runs over exactly that set without panicking.
            let _ = ctx.run_ui(Default::default(), |ui| draw(ui.painter(), &s, &m));
        }
    }

    /// §6 M7's other axis, checked exactly where the clip's is: a mark drawn
    /// on one page is drawn, hit-tested and swept up on that page and on no
    /// other — the same rule, through the same one question.
    #[test]
    fn a_page_shows_only_its_own_marks() {
        let mut s = EditState::new(
            std::path::Path::new("/tmp/x.pdf"),
            crate::edit::Media::Document,
        );
        s.tool = Tool::Box;
        s.set_page(Some(0));
        drag(&mut s, (20.0, 20.0), (120.0, 100.0));
        s.set_page(Some(2));
        drag(&mut s, (200.0, 20.0), (300.0, 100.0));
        assert_eq!(s.doc.annots.len(), 2);
        assert_eq!(s.doc.annots[0].page, Some(0));
        assert_eq!(s.doc.annots[1].page, Some(2));

        let m = mapping();
        let ctx = egui::Context::default();
        for (page, want, at) in [(0usize, 1usize, (20.0f32, 60.0f32)), (2, 1, (200.0, 60.0))] {
            s.set_page(Some(page));
            let visible = s.doc.annots.iter().filter(|a| a.shows(s.viewing())).count();
            assert_eq!(visible, want, "page {page}");
            // The pointer finds this page's mark…
            assert!(
                hit_test(None, &s, &m, egui::pos2(at.0, at.1)).is_some(),
                "page {page} cannot be clicked"
            );
            // …and never the other page's, wherever it is.
            let other = if page == 0 {
                (200.0, 60.0)
            } else {
                (20.0, 60.0)
            };
            assert!(
                hit_test(None, &s, &m, egui::pos2(other.0, other.1)).is_none(),
                "page {page} answered for another page's mark"
            );
            let _ = ctx.run_ui(Default::default(), |ui| draw(ui.painter(), &s, &m));
        }

        // A marquee over the whole page takes this page's mark and leaves the
        // other one where it is.
        s.set_page(Some(0));
        s.tool = Tool::Pan;
        marquee(&mut s, &m, &press(2.0, 2.0), m.content);
        marquee(&mut s, &m, &hold(390.0, 290.0), m.content);
        marquee(&mut s, &m, &release(390.0, 290.0), m.content);
        assert_eq!(s.selected, vec![0], "the marquee crossed a page");
    }

    /// Retyping a note leaves its window where it was: it is the same
    /// annotation, corrected, not a new one placed at the current playhead.
    #[test]
    fn retyping_a_note_on_a_clip_keeps_its_window() {
        let mut s = clip_state(Tool::Text, 2_000_000);
        let m = mapping();
        update(&mut s, &m, &press(50.0, 50.0), m.content, None);
        s.text.as_mut().expect("field").text = "one".into();
        commit_text(&mut s);
        let before = s.doc.annots[0].shown.expect("a window");

        s.clock = Some(crate::edit::Clock {
            now_us: 20_000_000,
            end_us: 30_000_000,
        });
        edit_text(&mut s, 0);
        s.text.as_mut().expect("field").text = "two".into();
        commit_text(&mut s);
        assert_eq!(s.doc.annots.len(), 1);
        assert_eq!(s.doc.annots[0].shown, Some(before));
        match &s.doc.annots[0].op {
            AnnotOp::Text { text, .. } => assert_eq!(text, "two"),
            other => panic!("{other:?}"),
        }
    }
}
