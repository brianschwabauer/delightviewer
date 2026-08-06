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

use super::{EditState, Mapping, Pointer, TextEntry, Tool};

/// An annotation being dragged out. `points` is only used by the pen.
pub struct Drag {
    pub tool: Tool,
    pub start: Point,
    pub current: Point,
    pub points: Vec<Point>,
    pub style: Style,
}

impl Drag {
    /// The op this drag would commit to, right now — which is also what the
    /// preview draws, so there is exactly one description of "what I am
    /// drawing".
    pub fn op(&self) -> Option<AnnotOp> {
        let rect = Rect::from_corners(self.start, self.current);
        Some(match self.tool {
            Tool::Arrow => AnnotOp::Arrow {
                from: self.start,
                to: self.current,
                style: self.style,
            },
            Tool::Box => AnnotOp::Rect {
                rect,
                style: self.style,
            },
            Tool::Ellipse => AnnotOp::Ellipse {
                rect,
                style: self.style,
            },
            Tool::Highlight => AnnotOp::Highlight {
                rect,
                color: self.style.color,
            },
            Tool::Pen => AnnotOp::Freehand {
                points: self.points.clone(),
                style: self.style,
            },
            Tool::Pixelate => AnnotOp::Pixelate {
                rect,
                block: pixelate_block_for(self.style.width),
            },
            Tool::Pan | Tool::Text | Tool::Crop => return None,
        })
    }
}

/// A freehand point closer than this to the last one is not a new point — a
/// 60 Hz drag would otherwise store a thousand points for one squiggle.
const PEN_MIN_STEP: f32 = 1.5;

/// One frame of the annotation tools. Returns true when the pointer belongs to
/// the edit layer this frame, so the caller knows not to hand it to the
/// gesture machine as well.
pub fn update(state: &mut EditState, mapping: &Mapping, pointer: &Pointer, bounds: Rect) -> bool {
    if !state.tool.claims_drag() || state.tool == Tool::Crop {
        return false;
    }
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
            // Committing the field that is open, then opening a new one where
            // the click landed, is what every annotator does.
            commit_text(state);
            state.text = Some(TextEntry {
                at,
                text: String::new(),
                size: text_size_for(state.stroke_width(bounds)),
                color: state.color(),
                fresh: true,
            });
            return true;
        }
        state.drag = Some(Drag {
            tool: state.tool,
            start: at,
            current: at,
            points: vec![at],
            style: state.style(bounds),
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

/// Commit whatever is in the text field and close it. Empty text just closes.
pub fn commit_text(state: &mut EditState) {
    let Some(entry) = state.text.take() else {
        return;
    };
    state.push(AnnotOp::Text {
        at: entry.at,
        text: entry.text,
        color: entry.color,
        size: entry.size,
    });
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

/// Draw every committed annotation, plus the one being dragged out.
pub fn draw(painter: &egui::Painter, state: &EditState, mapping: &Mapping) {
    let painter = painter.with_clip_rect(mapping.screen);
    for op in &state.doc.annots {
        draw_op(&painter, op, mapping);
    }
    if let Some(op) = state.drag.as_ref().and_then(Drag::op) {
        draw_op(&painter, &op, mapping);
    }
    if let Some(entry) = &state.text {
        // The caret is what says "type here" before there is any text to see.
        let at = mapping.to_screen(entry.at);
        let size = entry.size * mapping.scale();
        painter.text(
            at,
            egui::Align2::LEFT_TOP,
            &entry.text,
            egui::FontId::proportional(size.max(6.0)),
            color32(entry.color),
        );
        let x = at.x + painter.layout_no_wrap(
            entry.text.clone(),
            egui::FontId::proportional(size.max(6.0)),
            egui::Color32::WHITE,
        )
        .rect
        .width();
        painter.line_segment(
            [egui::pos2(x + 1.0, at.y), egui::pos2(x + 1.0, at.y + size)],
            egui::Stroke::new(1.5, color32(entry.color)),
        );
    }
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
        AnnotOp::Rect { rect, style } => {
            painter.rect_stroke(
                m.rect_to_screen(*rect),
                0,
                egui::Stroke::new((style.width * k).max(1.0), color32(style.color)),
                egui::StrokeKind::Middle,
            );
        }
        AnnotOp::Ellipse { rect, style } => {
            let r = m.rect_to_screen(*rect);
            painter.add(egui::Shape::Ellipse(egui::epaint::EllipseShape::stroke(
                r.center(),
                r.size() / 2.0,
                egui::Stroke::new((style.width * k).max(1.0), color32(style.color)),
            )));
        }
        AnnotOp::Freehand { points, style } => {
            painter.add(egui::Shape::line(
                points.iter().map(|p| m.to_screen(*p)).collect(),
                egui::Stroke::new((style.width * k).max(1.0), color32(style.color)),
            ));
        }
        AnnotOp::Highlight { rect, color } => {
            let mut c = *color;
            c[3] = HIGHLIGHT_ALPHA;
            painter.rect_filled(m.rect_to_screen(*rect), 0, color32(c));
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
                egui::FontId::proportional((size * k).max(6.0)),
                color32(*color),
            );
        }
        // §4.5: previewed as a shaded rect, exact at bake. Mosaicking the
        // *texture* would mean a readback or a second pipeline for something
        // the eye only needs to be told the shape of.
        AnnotOp::Pixelate { rect, block } => {
            let r = m.rect_to_screen(*rect);
            painter.rect_filled(r, 0, egui::Color32::from_rgba_unmultiplied(20, 20, 24, 190));
            let step = (block * k).max(4.0);
            let grid = egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(90, 90, 100, 140));
            let mut x = r.left();
            while x < r.right() {
                painter.line_segment([egui::pos2(x, r.top()), egui::pos2(x, r.bottom())], grid);
                x += step;
            }
            let mut y = r.top();
            while y < r.bottom() {
                painter.line_segment([egui::pos2(r.left(), y), egui::pos2(r.right(), y)], grid);
                y += step;
            }
        }
    }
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
        }
    }
    fn hold(x: f32, y: f32) -> Pointer {
        Pointer {
            pos: Some(egui::pos2(x, y)),
            down: true,
            pressed: false,
            released: false,
            double: false,
        }
    }
    fn release(x: f32, y: f32) -> Pointer {
        Pointer {
            pos: Some(egui::pos2(x, y)),
            down: false,
            pressed: false,
            released: true,
            double: false,
        }
    }

    fn drag(s: &mut EditState, from: (f32, f32), to: (f32, f32)) {
        let m = mapping();
        let bounds = m.content;
        update(s, &m, &press(from.0, from.1), bounds);
        update(s, &m, &hold((from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0), bounds);
        update(s, &m, &release(to.0, to.1), bounds);
    }

    #[test]
    fn a_drag_with_the_arrow_tool_commits_one_arrow() {
        let mut s = state(Tool::Arrow);
        drag(&mut s, (20.0, 30.0), (200.0, 130.0));
        assert_eq!(s.doc.annots.len(), 1);
        match &s.doc.annots[0] {
            AnnotOp::Arrow { from, to, style } => {
                assert_eq!(*from, Point::new(20.0, 30.0));
                assert_eq!(*to, Point::new(200.0, 130.0));
                assert_eq!(style.width, StrokeSize::Medium.width_for(400.0, 300.0));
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
        match &s.doc.annots[0] {
            AnnotOp::Rect { rect, .. } => {
                assert_eq!(*rect, Rect { x0: 40.0, y0: 20.0, x1: 200.0, y1: 150.0 })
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
        match &s.doc.annots[0] {
            AnnotOp::Rect { rect, .. } => assert_eq!(*rect, Rect::from_size(400.0, 300.0)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_pen_collects_points_and_skips_the_ones_that_did_not_move() {
        let mut s = state(Tool::Pen);
        let m = mapping();
        let b = m.content;
        update(&mut s, &m, &press(10.0, 10.0), b);
        for i in 0..20 {
            // Half of these are sub-threshold repeats of the previous point.
            update(&mut s, &m, &hold(10.0 + (i / 2) as f32 * 4.0, 10.0), b);
        }
        update(&mut s, &m, &release(50.0, 10.0), b);
        match &s.doc.annots[0] {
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
        assert!(update(&mut s, &m, &press(60.0, 40.0), m.content));
        let entry = s.text.as_mut().expect("field");
        assert_eq!(entry.at, Point::new(60.0, 40.0));
        entry.text = "note".into();
        commit_text(&mut s);
        match &s.doc.annots[0] {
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
        update(&mut s, &m, &press(10.0, 10.0), m.content);
        assert!(s.text.is_some());
        assert_eq!(s.doc.annots.len(), 1);
    }

    #[test]
    fn an_empty_text_field_leaves_nothing_behind() {
        let mut s = state(Tool::Text);
        let m = mapping();
        update(&mut s, &m, &press(60.0, 40.0), m.content);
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
        assert!(!update(&mut s, &m, &press(10.0, 10.0), m.content));
        assert!(s.drag.is_none());
        assert!(s.doc.annots.is_empty());
    }

    /// The op the preview draws and the op that gets committed are the same
    /// object — there is no second description of "what I am drawing".
    #[test]
    fn the_live_preview_is_the_op_that_commits() {
        let mut s = state(Tool::Ellipse);
        let m = mapping();
        update(&mut s, &m, &press(10.0, 20.0), m.content);
        update(&mut s, &m, &hold(90.0, 70.0), m.content);
        let live = s.drag.as_ref().and_then(Drag::op).expect("live op");
        update(&mut s, &m, &release(90.0, 70.0), m.content);
        assert_eq!(s.doc.annots[0], live);
    }
}
