//! The edit-mode chrome (§6 M4): the mode indicator and the toolbar strip.
//!
//! Same surface as every other overlay (`ui/mod.rs`) — a near-opaque plate
//! with a hairline edge, painted over the picture rather than reserving a
//! column of an 875×600 window for itself. It sits at the **top**, where the
//! toast is not, and it is the one overlay that does not fade: which tool is
//! in your hand is a fact about the app, not an event that just happened.
//!
//! The indicator is both a chip on the strip and a hairline accent inset
//! around the whole viewport — the border is what you notice out of the corner
//! of your eye when you have forgotten which mode you are in, and the chip is
//! what you read when you look.
//!
//! **Every tool wears a picture *and* its key.** The icon is what you find by
//! looking; the letter beside it is what you use the second time, and having
//! both on the button is what turns the first use into the second. They are
//! painted, not typed: egui's default font has no tool glyphs, so [`icon`]
//! draws each one out of lines and shapes at whatever size the slot is.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};

use dlv_doc::edit::{StrokeSize, PALETTE};

use crate::edit::{EditState, Tool};

use super::{card, text_width, ACCENT, MARGIN, TEXT, TEXT_DIM};

const HEIGHT: f32 = 42.0;
/// The strip's own inner padding, and the inset the chip sits at. They are the
/// same number on purpose: the "EDIT" chip has to have as much room to its
/// left as it has above and below, or it reads as having fallen out of the
/// plate.
const PAD: f32 = 8.0;
/// A tool button: an icon and its key side by side, with room between them.
const SLOT_W: f32 = 36.0;
const SLOT_H: f32 = 30.0;
const ICON: f32 = 16.0;
/// Between the icon and the key it wears — the gap that stopped the two
/// reading as one smudge.
const ICON_KEY_GAP: f32 = 4.0;
const KEY_FONT: f32 = 9.5;
const SWATCH: f32 = 18.0;
const CARET_W: f32 = 8.0;
const SIZE_SLOT: f32 = 24.0;
/// Between buttons in the same group, and between groups.
const GAP: f32 = 4.0;
const GROUP_GAP: f32 = 14.0;
/// The palette dropdown: three columns of three, under its button. Each cell
/// is a swatch with the number key that reaches it printed *under* it — over
/// it, the digit would be invisible on white and on yellow.
const MENU_COLS: usize = 3;
const MENU_CELL: f32 = 26.0;
const MENU_CELL_H: f32 = 34.0;
const MENU_PAD: f32 = 6.0;

/// The keys a document has that are not *tools* — they do something once
/// rather than arming the pointer. §6 M5 left them as a line of text on the
/// clip's toolbar ("i o in / out · X cut · g grade"), which is a legend, not a
/// control: you could read it and not press it. They are buttons now, wearing
/// the same icon-and-key face every tool does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    SetIn,
    SetOut,
    Cut,
    Grade,
}

impl Action {
    pub fn key(self) -> &'static str {
        match self {
            Action::SetIn => "i",
            Action::SetOut => "o",
            Action::Cut => "X",
            Action::Grade => "g",
        }
    }

}

/// What a click on the strip meant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Tool(Tool),
    /// One of the one-shot keys — in/out, cut, grade.
    Action(Action),
    /// The "EDIT" chip: the way back to preview mode with the pointer, since
    /// the chip is the thing on screen that says which mode you are in.
    Chip,
    /// Pick a colour, by palette index — from the dropdown, or from the button
    /// when it is the only swatch on show.
    Color(usize),
    /// Open or close the palette dropdown.
    Palette,
    Size(StrokeSize),
}

/// The strip's geometry, computed once and used by both the painter and the
/// hit test so a click can never land somewhere the eye does not see.
pub struct Layout {
    pub rect: Rect,
    pub chip: Rect,
    pub tools: Vec<(Tool, Rect)>,
    /// The one visible swatch — the colour in hand, and the dropdown's button.
    pub palette: Option<Rect>,
    /// The dropdown's cells, empty unless it is open.
    pub menu: Vec<(usize, Rect)>,
    /// The dropdown's own plate, for hit-testing "did the click land on the
    /// menu at all".
    pub menu_rect: Option<Rect>,
    pub sizes: Vec<(StrokeSize, Rect)>,
    /// The one-shot keys — in/out, cut, grade — as buttons.
    pub actions: Vec<(Action, Rect)>,
}

/// The palette button's width: swatch, a gap, and the caret — laid out as
/// three things in a row rather than a caret parked on top of the swatch.
const PALETTE_W: f32 = PAD + SWATCH + 5.0 + CARET_W + PAD;

/// The one-shot keys this document has, in toolbar order.
fn actions_for(media: crate::edit::Media) -> &'static [Action] {
    use crate::edit::Media;
    match media {
        // A still and an animated still have no duration to mark up; the
        // grade is the one thing on this row they do have.
        Media::Still | Media::Animated => &[Action::Grade],
        Media::Video => &[Action::SetIn, Action::SetOut, Action::Cut, Action::Grade],
        // No picture to grade — an audio edit is its in and out and nothing
        // else.
        Media::Audio => &[Action::SetIn, Action::SetOut, Action::Cut],
    }
}

pub fn layout(area: Rect, state: &EditState, painter: &Painter) -> Layout {
    let tool_list = state.media.tools();
    let action_list = actions_for(state.media);
    let annots = state.media.has_annotations();
    let row_w = |n: usize, slot: f32| match n {
        0 => 0.0,
        n => n as f32 * slot + (n - 1) as f32 * GAP,
    };
    let tools_w = row_w(tool_list.len(), SLOT_W);
    let actions_w = row_w(action_list.len(), SLOT_W);
    // One swatch, not nine: the colour you are drawing with, and a way to get
    // at the other eight. Almost every annotation anybody makes is red, and a
    // palette that is always open spends a third of the strip saying so.
    let colors_w = if annots { PALETTE_W } else { 0.0 };
    let sizes_w = if annots {
        row_w(StrokeSize::ALL.len(), SIZE_SLOT)
    } else {
        0.0
    };
    let chip_w = text_width(painter, "EDIT", 10.5) + PAD * 2.0;
    let total = PAD * 2.0
        + chip_w
        + if tools_w > 0.0 { GROUP_GAP + tools_w } else { 0.0 }
        + if colors_w > 0.0 { GROUP_GAP + colors_w } else { 0.0 }
        + if sizes_w > 0.0 { GAP + sizes_w } else { 0.0 }
        + if actions_w > 0.0 { GROUP_GAP + actions_w } else { 0.0 };
    let rect = Rect::from_center_size(
        egui::pos2(area.center().x, area.top() + MARGIN + HEIGHT / 2.0),
        Vec2::new(total.min(area.width() - MARGIN * 2.0), HEIGHT),
    );

    let mut x = rect.left() + PAD;
    // Equal margin on all four sides — the chip is inset by `PAD` from the
    // left of the plate and by `PAD` from its top and bottom.
    let chip = Rect::from_min_max(
        egui::pos2(x, rect.top() + PAD),
        egui::pos2(x + chip_w, rect.bottom() - PAD),
    );
    x += chip_w;

    let slot = |x: f32, w: f32| {
        Rect::from_center_size(egui::pos2(x + w / 2.0, rect.center().y), Vec2::new(w, SLOT_H))
    };

    let mut tools = Vec::with_capacity(tool_list.len());
    if !tool_list.is_empty() {
        x += GROUP_GAP;
        for &tool in tool_list {
            tools.push((tool, slot(x, SLOT_W)));
            x += SLOT_W + GAP;
        }
        x -= GAP;
    }

    let mut palette = None;
    let mut menu = Vec::new();
    let mut menu_rect = None;
    let mut sizes = Vec::new();
    if annots {
        x += GROUP_GAP;
        let button = slot(x, PALETTE_W);
        palette = Some(button);
        if state.palette_open {
            let rows = PALETTE.len().div_ceil(MENU_COLS);
            let plate = Rect::from_min_size(
                egui::pos2(button.center().x - (MENU_CELL * MENU_COLS as f32) / 2.0 - MENU_PAD,
                    rect.bottom() + 6.0),
                Vec2::new(
                    MENU_CELL * MENU_COLS as f32 + MENU_PAD * 2.0,
                    MENU_CELL_H * rows as f32 + MENU_PAD * 2.0,
                ),
            );
            for i in 0..PALETTE.len() {
                let (col, row) = (i % MENU_COLS, i / MENU_COLS);
                menu.push((
                    i,
                    Rect::from_min_size(
                        egui::pos2(
                            plate.left() + MENU_PAD + col as f32 * MENU_CELL,
                            plate.top() + MENU_PAD + row as f32 * MENU_CELL_H,
                        ),
                        Vec2::new(MENU_CELL, MENU_CELL_H),
                    ),
                ));
            }
            menu_rect = Some(plate);
        }
        x += PALETTE_W + GAP;

        for &size in StrokeSize::ALL {
            sizes.push((size, slot(x, SIZE_SLOT)));
            x += SIZE_SLOT + GAP;
        }
        x -= GAP;
    }

    let mut actions = Vec::with_capacity(action_list.len());
    if !action_list.is_empty() {
        x += GROUP_GAP;
        for &action in action_list {
            actions.push((action, slot(x, SLOT_W)));
            x += SLOT_W + GAP;
        }
    }

    Layout {
        rect,
        chip,
        tools,
        palette,
        menu,
        menu_rect,
        sizes,
        actions,
    }
}

/// Which control `pos` landed on, if any.
pub fn hit(layout: &Layout, pos: Pos2) -> Option<Hit> {
    // The dropdown first: it hangs *below* the strip, so a hit test that
    // started with the strip's own rect would never reach it.
    for (i, r) in &layout.menu {
        if r.contains(pos) {
            return Some(Hit::Color(*i));
        }
    }
    if layout.menu_rect.is_some_and(|m| m.contains(pos)) {
        // Inside the plate but between cells: swallowed, not a miss that
        // closes the menu out from under the pointer.
        return Some(Hit::Palette);
    }
    if !layout.rect.contains(pos) {
        return None;
    }
    for (tool, r) in &layout.tools {
        if r.contains(pos) {
            return Some(Hit::Tool(*tool));
        }
    }
    if layout.palette.is_some_and(|r| r.contains(pos)) {
        return Some(Hit::Palette);
    }
    for (size, r) in &layout.sizes {
        if r.contains(pos) {
            return Some(Hit::Size(*size));
        }
    }
    for (action, r) in &layout.actions {
        if r.contains(pos) {
            return Some(Hit::Action(*action));
        }
    }
    // The chip last: it is the largest target on the strip and the least
    // specific, so anything sitting on it wins first.
    if layout.chip.contains(pos) {
        return Some(Hit::Chip);
    }
    None
}

/// Does the strip cover `pos` at all? A drag that starts on the toolbar — or
/// on the palette hanging off it — is not a drag on the picture.
pub fn covers(layout: &Layout, pos: Pos2) -> bool {
    layout.rect.contains(pos) || layout.menu_rect.is_some_and(|m| m.contains(pos))
}

/// The accent inset that says "edit mode" without being read.
pub fn draw_border(painter: &Painter, area: Rect) {
    painter.rect_stroke(
        area.shrink(1.0),
        CornerRadius::ZERO,
        Stroke::new(2.0, Color32::from_rgba_unmultiplied(126, 178, 255, 90)),
        StrokeKind::Inside,
    );
}

pub fn draw(painter: &Painter, layout: &Layout, state: &EditState) {
    card(painter, layout.rect);

    // The chip.
    painter.rect_filled(
        layout.chip,
        CornerRadius::same(4),
        Color32::from_rgba_unmultiplied(126, 178, 255, 38),
    );
    painter.text(
        layout.chip.center(),
        Align2::CENTER_CENTER,
        "EDIT",
        FontId::proportional(10.5),
        ACCENT,
    );

    // Tools: the picture and the key, boxed when active.
    for (tool, r) in &layout.tools {
        let active = *tool == state.tool;
        button_face(painter, *r, active, tool.key(), |p, at, ink| {
            icon(p, *tool, at, ink)
        });
    }

    // The colour in hand, as a button. A caret says there is more behind it —
    // *beside* it, not on top of it: the caret used to be drawn inside the
    // button's right inset while the swatch ran the button's whole width, and
    // the two overlapped.
    if let Some(button) = layout.palette {
        let c = PALETTE[state.color.min(PALETTE.len() - 1)].1;
        let sw = Rect::from_center_size(
            egui::pos2(button.left() + PAD + SWATCH / 2.0, button.center().y),
            Vec2::splat(SWATCH),
        );
        painter.rect_filled(
            sw,
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]),
        );
        painter.rect_stroke(
            sw,
            CornerRadius::same(4),
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 60)),
            StrokeKind::Outside,
        );
        caret(
            painter,
            egui::pos2(button.right() - PAD - CARET_W / 2.0, button.center().y),
            state.palette_open,
        );
    }

    // Small · Medium · Large, drawn as what they are — three dots at the three
    // thicknesses, so the control shows the answer rather than spelling it.
    for (size, r) in &layout.sizes {
        let active = *size == state.size;
        if active {
            painter.rect_filled(
                *r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(126, 178, 255, 46),
            );
        }
        let radius = match size {
            StrokeSize::Small => 2.0,
            StrokeSize::Medium => 3.5,
            StrokeSize::Large => 5.0,
        };
        painter.circle_filled(
            r.center(),
            radius,
            if active { ACCENT } else { TEXT_DIM },
        );
    }

    // The one-shot keys. The grade button is "on" while its panel is up; the
    // in/out and cut buttons are momentary and never latch.
    for (action, r) in &layout.actions {
        let active = *action == Action::Grade && state.grade_open
            || *action == Action::Cut && state.pending_cut.is_some();
        button_face(painter, *r, active, action.key(), |p, at, ink| {
            action_icon(p, *action, at, ink)
        });
    }

    // The tool's name and its stroke size, under the strip — the one place the
    // letters are spelled out, and it disappears with the strip.
    if !layout.tools.is_empty() {
        let mut caption = state.tool.label().to_string();
        if state.media.has_annotations() {
            caption.push_str(&format!(" · {} stroke", state.size.name()));
        }
        // The one key an animated still has that a photograph does not. It
        // lives on the caption rather than in the strip's own row because the
        // palette took that room, and it is a thing you read once.
        if state.media == crate::edit::Media::Animated {
            caption.push_str(" · Space freezes a frame");
        }
        // Drawn twice — a near-black copy one pixel down, then the real one.
        // The caption is the one bit of chrome with no plate under it, and on
        // a bright frame a flat grey 10 px line simply vanished.
        let at = egui::pos2(layout.rect.center().x, layout.rect.bottom() + 6.0);
        for (offset, ink) in [
            (1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 170)),
            (0.0, Color32::from_rgb(154, 154, 168)),
        ] {
            painter.text(
                at + Vec2::new(0.0, offset),
                Align2::CENTER_TOP,
                &caption,
                FontId::proportional(10.0),
                ink,
            );
        }
    }

    // The dropdown, last, so it lands over the caption it covers.
    if let Some(plate) = layout.menu_rect {
        card(painter, plate);
        for (i, r) in &layout.menu {
            let c = PALETTE[*i].1;
            let sw = Rect::from_min_size(
                egui::pos2(r.left() + 4.0, r.top() + 4.0),
                Vec2::splat(MENU_CELL - 8.0),
            );
            painter.rect_filled(
                sw,
                CornerRadius::same(4),
                Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]),
            );
            // Every swatch gets an edge, not just the selected one: without it
            // the black swatch is a hole in the plate rather than a colour.
            painter.rect_stroke(
                sw,
                CornerRadius::same(4),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 46)),
                StrokeKind::Outside,
            );
            if *i == state.color {
                painter.rect_stroke(
                    sw.expand(2.0),
                    CornerRadius::same(6),
                    Stroke::new(1.5, TEXT),
                    StrokeKind::Outside,
                );
            }
            // The number key that reaches it, so the menu teaches its own
            // shortcut and then stops being needed.
            painter.text(
                egui::pos2(sw.center().x, r.bottom() - 1.0),
                Align2::CENTER_BOTTOM,
                format!("{}", i + 1),
                FontId::proportional(9.0),
                Color32::from_rgb(132, 132, 144),
            );
        }
    }
}

/// One button on the strip: its box when it is on, its picture on the left,
/// and the key that reaches it on the right — with real space between the two,
/// which is the whole of what made the old strip read as clutter.
fn button_face(
    painter: &Painter,
    r: Rect,
    active: bool,
    key: &str,
    draw_icon: impl FnOnce(&Painter, Rect, Color32),
) {
    if active {
        painter.rect_filled(
            r,
            CornerRadius::same(6),
            Color32::from_rgba_unmultiplied(126, 178, 255, 46),
        );
    }
    let ink = if active { ACCENT } else { TEXT_DIM };
    // Icon left, key right — the icon is what the eye finds and the letter is
    // what the hand remembers, and they have to be one target.
    let icon_at = Rect::from_center_size(
        egui::pos2(r.left() + PAD * 0.6 + ICON / 2.0, r.center().y),
        Vec2::splat(ICON),
    );
    draw_icon(painter, icon_at, ink);
    painter.text(
        egui::pos2(icon_at.right() + ICON_KEY_GAP, r.center().y + 0.5),
        Align2::LEFT_CENTER,
        key,
        FontId::proportional(KEY_FONT),
        if active {
            ACCENT
        } else {
            Color32::from_rgb(112, 112, 124)
        },
    );
}

/// A one-shot key's picture. Same rules as [`icon`]: literal, and legible at
/// the size the slot gives it.
pub fn action_icon(painter: &Painter, action: Action, r: Rect, ink: Color32) {
    let stroke = Stroke::new(1.5, ink);
    let c = r.center();
    match action {
        // The in and out points, as the brackets a transport already uses:
        // a stem with two arms, and the kept side filled.
        Action::SetIn | Action::SetOut => {
            let inward = if action == Action::SetIn { 1.0 } else { -1.0 };
            let x = if action == Action::SetIn { r.left() + 2.0 } else { r.right() - 2.0 };
            painter.line_segment([egui::pos2(x, r.top()), egui::pos2(x, r.bottom())], stroke);
            for y in [r.top(), r.bottom()] {
                painter.line_segment([egui::pos2(x, y), egui::pos2(x + inward * 4.0, y)], stroke);
            }
            let kept = Rect::from_min_max(
                egui::pos2(x.min(x + inward * r.width() * 0.55), c.y - 2.0),
                egui::pos2(x.max(x + inward * r.width() * 0.55), c.y + 2.0),
            );
            painter.rect_filled(kept, CornerRadius::same(1), ink);
        }
        // A cut: the two blades of a pair of scissors crossing.
        Action::Cut => {
            painter.line_segment([r.left_top(), r.right_bottom()], stroke);
            painter.line_segment([r.left_bottom(), r.right_top()], stroke);
            painter.circle_stroke(egui::pos2(r.left() + 2.5, r.bottom() - 2.0), 2.0, stroke);
            painter.circle_stroke(egui::pos2(r.left() + 2.5, r.top() + 2.0), 2.0, stroke);
        }
        // The grade: the half-filled circle every contrast control on earth
        // is drawn as.
        Action::Grade => {
            let radius = r.width() / 2.0 - 1.0;
            painter.circle_stroke(c, radius, stroke);
            let mut half = Vec::with_capacity(10);
            for i in 0..=8 {
                let t = std::f32::consts::PI * (i as f32 / 8.0) - std::f32::consts::FRAC_PI_2;
                half.push(egui::pos2(c.x + radius * t.cos(), c.y + radius * t.sin()));
            }
            painter.add(egui::Shape::convex_polygon(half, ink, Stroke::NONE));
        }
    }
}

/// The dropdown caret: pointing down when the menu is shut, up when it is open.
fn caret(painter: &Painter, at: Pos2, open: bool) {
    let sy = if open { -1.0 } else { 1.0 };
    let (w, h) = (3.0, 2.0);
    let ink = Color32::from_rgb(140, 140, 152);
    for arm in [-1.0f32, 1.0] {
        painter.line_segment(
            [
                egui::pos2(at.x + arm * w, at.y - sy * h),
                egui::pos2(at.x, at.y + sy * h),
            ],
            Stroke::new(1.4, ink),
        );
    }
}

/// One tool's picture, drawn to fill `r`.
///
/// Deliberately literal — an arrow is an arrow, a pen is a nib, the crop is
/// two overlapping corners. At 13 px there is no room for cleverness, and a
/// glyph nobody can name is worse than the letter it replaced.
pub fn icon(painter: &Painter, tool: Tool, r: Rect, ink: Color32) {
    let stroke = Stroke::new(1.4, ink);
    let c = r.center();
    match tool {
        // A hand's job here is "no tool" — an open cross of arrows says
        // "this drag moves the picture" more plainly than a hand does.
        Tool::Pan => {
            painter.line_segment([egui::pos2(c.x, r.top()), egui::pos2(c.x, r.bottom())], stroke);
            painter.line_segment([egui::pos2(r.left(), c.y), egui::pos2(r.right(), c.y)], stroke);
            for (dx, dy) in [(0.0, 1.0), (0.0, -1.0), (1.0, 0.0), (-1.0, 0.0)] {
                let tip = egui::pos2(c.x + dx * r.width() / 2.0, c.y + dy * r.height() / 2.0);
                let back = egui::pos2(tip.x - dx * 3.0, tip.y - dy * 3.0);
                painter.line_segment([tip, egui::pos2(back.x - dy * 2.5, back.y - dx * 2.5)], stroke);
                painter.line_segment([tip, egui::pos2(back.x + dy * 2.5, back.y + dx * 2.5)], stroke);
            }
        }
        Tool::Arrow => {
            let from = r.left_bottom();
            let to = r.right_top();
            painter.line_segment([from, to], stroke);
            // The head, as two barbs off the tip — a filled triangle at this
            // size is a smudge.
            painter.line_segment([to, egui::pos2(to.x - 5.0, to.y)], stroke);
            painter.line_segment([to, egui::pos2(to.x, to.y + 5.0)], stroke);
        }
        Tool::Box => {
            painter.rect_stroke(r.shrink(1.0), CornerRadius::same(1), stroke, StrokeKind::Middle);
        }
        Tool::Ellipse => {
            painter.circle_stroke(c, r.width() / 2.0 - 1.0, stroke);
        }
        // A marker stroke: a fat translucent bar under a thin baseline.
        Tool::Highlight => {
            painter.rect_filled(
                Rect::from_min_max(
                    egui::pos2(r.left(), c.y - 3.0),
                    egui::pos2(r.right(), c.y + 2.0),
                ),
                CornerRadius::same(1),
                Color32::from_rgba_unmultiplied(ink.r(), ink.g(), ink.b(), 110),
            );
            painter.line_segment(
                [egui::pos2(r.left(), r.bottom()), egui::pos2(r.right(), r.bottom())],
                stroke,
            );
        }
        // A squiggle — the one tool whose output *is* its icon.
        Tool::Pen => {
            let pts: Vec<Pos2> = (0..=8)
                .map(|i| {
                    let t = i as f32 / 8.0;
                    egui::pos2(
                        r.left() + r.width() * t,
                        c.y - (t * std::f32::consts::TAU).sin() * r.height() * 0.34,
                    )
                })
                .collect();
            painter.add(egui::Shape::line(pts, stroke));
        }
        // A serif T: the letter, drawn, so it cannot be mistaken for the key
        // beside it.
        Tool::Text => {
            painter.line_segment([r.left_top(), r.right_top()], stroke);
            painter.line_segment([egui::pos2(c.x, r.top()), egui::pos2(c.x, r.bottom())], stroke);
            painter.line_segment(
                [egui::pos2(c.x - 3.0, r.bottom()), egui::pos2(c.x + 3.0, r.bottom())],
                stroke,
            );
        }
        // A checkerboard: mosaic, at the smallest size that still reads as one.
        Tool::Pixelate => {
            let n = 3;
            let cell = r.width() / n as f32;
            for row in 0..n {
                for col in 0..n {
                    if (row + col) % 2 == 0 {
                        painter.rect_filled(
                            Rect::from_min_size(
                                egui::pos2(r.left() + col as f32 * cell, r.top() + row as f32 * cell),
                                Vec2::splat(cell),
                            ),
                            0,
                            ink,
                        );
                    }
                }
            }
        }
        // The photographer's two Ls.
        Tool::Crop => {
            let (a, b) = (r.shrink(0.5), r.shrink(0.5));
            painter.line_segment(
                [egui::pos2(a.left() + 3.0, a.top()), egui::pos2(a.left() + 3.0, a.bottom() - 3.0)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(a.left() + 3.0, a.bottom() - 3.0), egui::pos2(a.right(), a.bottom() - 3.0)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(b.left(), b.top() + 3.0), egui::pos2(b.right() - 3.0, b.top() + 3.0)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(b.right() - 3.0, b.top() + 3.0), egui::pos2(b.right() - 3.0, b.bottom())],
                stroke,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn laid_out(state: &EditState) -> Layout {
        let ctx = egui::Context::default();
        let mut out = None;
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1200.0, 700.0));
            out = Some(super::layout(area, state, ui.painter()));
        });
        out.expect("layout")
    }

    /// Every control the strip draws has to be clickable, and no two of them
    /// may overlap — the layout is shared by the painter and the hit test, so
    /// this is really a check that the layout is self-consistent.
    #[test]
    fn every_slot_is_hit_at_its_own_centre() {
        let state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        let layout = laid_out(&state);
        for (tool, r) in &layout.tools {
            assert_eq!(hit(&layout, r.center()), Some(Hit::Tool(*tool)), "{tool:?}");
        }
        for (size, r) in &layout.sizes {
            assert_eq!(hit(&layout, r.center()), Some(Hit::Size(*size)), "{size:?}");
        }
        for (action, r) in &layout.actions {
            assert_eq!(hit(&layout, r.center()), Some(Hit::Action(*action)), "{action:?}");
        }
        let palette = layout.palette.expect("palette button");
        assert_eq!(hit(&layout, palette.center()), Some(Hit::Palette));
        // The chip is the way out of edit mode with the pointer.
        assert_eq!(hit(&layout, layout.chip.center()), Some(Hit::Chip));
        // …and nothing outside the strip is a hit.
        assert_eq!(hit(&layout, egui::pos2(600.0, 400.0)), None);
        assert!(covers(&layout, layout.rect.center()));
        assert!(!covers(&layout, egui::pos2(600.0, 400.0)));
    }

    /// Every control on the strip is inside the plate, and no two of them
    /// overlap — the crowding fix is only a fix if the boxes really are apart.
    #[test]
    fn no_two_controls_overlap_and_all_of_them_fit() {
        for media in [
            crate::edit::Media::Still,
            crate::edit::Media::Animated,
            crate::edit::Media::Video,
            crate::edit::Media::Audio,
        ] {
            let state = EditState::new(Path::new("/tmp/x"), media);
            let layout = laid_out(&state);
            let mut boxes = vec![layout.chip];
            boxes.extend(layout.tools.iter().map(|(_, r)| *r));
            boxes.extend(layout.palette);
            boxes.extend(layout.sizes.iter().map(|(_, r)| *r));
            boxes.extend(layout.actions.iter().map(|(_, r)| *r));
            for (i, a) in boxes.iter().enumerate() {
                assert!(
                    layout.rect.contains_rect(*a),
                    "{media:?}: control {i} {a:?} escapes {:?}",
                    layout.rect
                );
                for b in &boxes[i + 1..] {
                    assert!(
                        !a.intersects(*b),
                        "{media:?}: {a:?} overlaps {b:?}"
                    );
                }
            }
            // The chip is inset by the same amount on all three sides it
            // touches — the equal-margin fix.
            assert!((layout.chip.left() - layout.rect.left() - PAD).abs() < 0.01);
            assert!((layout.chip.top() - layout.rect.top() - PAD).abs() < 0.01);
            assert!((layout.rect.bottom() - layout.chip.bottom() - PAD).abs() < 0.01);
        }
    }

    /// The palette is one swatch until it is asked for, and then it is all
    /// nine — laid out *below* the strip, where the hit test still finds them.
    #[test]
    fn the_palette_opens_into_nine_swatches_below_the_strip() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        let shut = laid_out(&state);
        assert!(shut.menu.is_empty());
        assert!(shut.menu_rect.is_none());

        state.palette_open = true;
        let open = laid_out(&state);
        assert_eq!(open.menu.len(), PALETTE.len());
        let plate = open.menu_rect.expect("plate");
        assert!(plate.top() >= open.rect.bottom(), "menu overlaps the strip");
        for (i, r) in &open.menu {
            assert_eq!(hit(&open, r.center()), Some(Hit::Color(*i)), "swatch {i}");
            assert!(covers(&open, r.center()));
        }
        // The strip does not grow when the menu opens — the menu hangs off it.
        assert!((open.rect.width() - shut.rect.width()).abs() < 0.01);
    }

    /// A clip's toolbar is two tools and no palette, and an audio file's is
    /// neither — but both still lay out and still hit-test cleanly. A clip's
    /// one-shot keys are *buttons*, which is what §6 M5's line of hint text
    /// became.
    #[test]
    fn a_clip_gets_a_shorter_toolbar_and_its_own_buttons() {
        for (media, tools, has_palette, actions) in [
            (
                crate::edit::Media::Video,
                2,
                false,
                vec![Action::SetIn, Action::SetOut, Action::Cut, Action::Grade],
            ),
            (
                crate::edit::Media::Audio,
                0,
                false,
                vec![Action::SetIn, Action::SetOut, Action::Cut],
            ),
            (
                crate::edit::Media::Still,
                Tool::ALL.len(),
                true,
                vec![Action::Grade],
            ),
        ] {
            let state = EditState::new(Path::new("/tmp/x.mp4"), media);
            let layout = laid_out(&state);
            assert_eq!(layout.tools.len(), tools, "{media:?}");
            assert_eq!(layout.palette.is_some(), has_palette, "{media:?}");
            assert_eq!(layout.sizes.len(), if has_palette { 3 } else { 0 });
            assert_eq!(
                layout.actions.iter().map(|(a, _)| *a).collect::<Vec<_>>(),
                actions,
                "{media:?}"
            );
            for (tool, r) in &layout.tools {
                assert_eq!(hit(&layout, r.center()), Some(Hit::Tool(*tool)), "{tool:?}");
            }
            // The strip still fits inside the window it is centred in — and,
            // more to the point, inside the real 875 px one.
            assert!(layout.rect.width() <= 875.0 - MARGIN * 2.0, "{media:?}");
        }
    }

    /// Every tool has an icon that draws without panicking, at the size the
    /// strip actually gives it.
    #[test]
    fn every_tool_has_a_picture() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let at = Rect::from_min_size(egui::pos2(10.0, 10.0), Vec2::splat(ICON));
            for &tool in Tool::ALL {
                icon(ui.painter(), tool, at, TEXT);
            }
            for action in [Action::SetIn, Action::SetOut, Action::Cut, Action::Grade] {
                action_icon(ui.painter(), action, at, TEXT);
            }
        });
    }
}
