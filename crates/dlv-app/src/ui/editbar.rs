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

use super::{card, text_width, ACCENT, CARD_PADDING, MARGIN, TEXT, TEXT_DIM};

const HEIGHT: f32 = 34.0;
const CHIP_W: f32 = 44.0;
/// A tool button: an icon and its key side by side.
const SLOT_W: f32 = 30.0;
const SLOT_H: f32 = 26.0;
const ICON: f32 = 13.0;
const SWATCH: f32 = 18.0;
const SIZE_SLOT: f32 = 20.0;
const GAP: f32 = 6.0;
const GROUP_GAP: f32 = 12.0;
/// The palette dropdown: three columns of three, under its button. Each cell
/// is a swatch with the number key that reaches it printed *under* it — over
/// it, the digit would be invisible on white and on yellow.
const MENU_COLS: usize = 3;
const MENU_CELL: f32 = 26.0;
const MENU_CELL_H: f32 = 34.0;
const MENU_PAD: f32 = 6.0;

/// What a click on the strip meant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Tool(Tool),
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
    pub hint_at: Rect,
}

pub fn layout(area: Rect, state: &EditState, painter: &Painter) -> Layout {
    let tool_list = state.media.tools();
    let annots = state.media.has_annotations();
    let hint = hint_for(state);
    let hint_w = if annots {
        0.0
    } else {
        text_width(painter, hint, super::FONT_SIZE)
    };
    let tools_w = match tool_list.len() {
        0 => 0.0,
        n => n as f32 * SLOT_W + (n - 1) as f32 * 2.0,
    };
    // One swatch, not nine: the colour you are drawing with, and a way to get
    // at the other eight. Almost every annotation anybody makes is red, and a
    // palette that is always open spends a third of the strip saying so.
    let colors_w = if annots { SWATCH + 10.0 } else { 0.0 };
    let sizes_w = if annots {
        StrokeSize::ALL.len() as f32 * SIZE_SLOT + 2.0
    } else {
        0.0
    };
    let total = CARD_PADDING * 2.0
        + CHIP_W
        + GROUP_GAP
        + tools_w
        + if colors_w > 0.0 { GROUP_GAP + colors_w } else { 0.0 }
        + if sizes_w > 0.0 { GAP + sizes_w } else { 0.0 }
        + if hint_w > 0.0 { GROUP_GAP + hint_w } else { 0.0 };
    let rect = Rect::from_center_size(
        egui::pos2(area.center().x, area.top() + MARGIN + HEIGHT / 2.0),
        Vec2::new(total.min(area.width() - MARGIN * 2.0), HEIGHT),
    );

    let mut x = rect.left() + CARD_PADDING;
    let chip = Rect::from_min_size(egui::pos2(x, rect.center().y - 9.0), Vec2::new(CHIP_W, 18.0));
    x += CHIP_W + GROUP_GAP;

    let mut tools = Vec::with_capacity(tool_list.len());
    for &tool in tool_list {
        tools.push((
            tool,
            Rect::from_center_size(
                egui::pos2(x + SLOT_W / 2.0, rect.center().y),
                Vec2::new(SLOT_W, SLOT_H),
            ),
        ));
        x += SLOT_W + 2.0;
    }
    if !tools.is_empty() {
        x += GROUP_GAP - 2.0;
    }

    let mut palette = None;
    let mut menu = Vec::new();
    let mut menu_rect = None;
    let mut sizes = Vec::new();
    if annots {
        let button = Rect::from_center_size(
            egui::pos2(x + (SWATCH + 10.0) / 2.0, rect.center().y),
            Vec2::new(SWATCH + 10.0, SLOT_H),
        );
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
        x += SWATCH + 10.0 + GAP;

        for &size in StrokeSize::ALL {
            sizes.push((
                size,
                Rect::from_center_size(
                    egui::pos2(x + SIZE_SLOT / 2.0, rect.center().y),
                    Vec2::new(SIZE_SLOT, SLOT_H),
                ),
            ));
            x += SIZE_SLOT;
        }
        x += 2.0 + GROUP_GAP;
    }

    let hint_at = Rect::from_min_size(
        egui::pos2(x, rect.center().y - 8.0),
        Vec2::new(hint_w, 16.0),
    );

    Layout {
        rect,
        chip,
        tools,
        palette,
        menu,
        menu_rect,
        sizes,
        hint_at,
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
        FontId::proportional(10.0),
        ACCENT,
    );

    // Tools: the picture and the key, boxed when active.
    for (tool, r) in &layout.tools {
        let active = *tool == state.tool;
        if active {
            painter.rect_filled(
                *r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(126, 178, 255, 46),
            );
        }
        let ink = if active { ACCENT } else { TEXT_DIM };
        // Icon left, key right — the icon is what the eye finds and the letter
        // is what the hand remembers, and they have to be one target.
        icon(
            painter,
            *tool,
            Rect::from_center_size(
                egui::pos2(r.left() + 3.0 + ICON / 2.0, r.center().y),
                Vec2::splat(ICON),
            ),
            ink,
        );
        painter.text(
            egui::pos2(r.right() - 5.0, r.center().y + 0.5),
            Align2::RIGHT_CENTER,
            tool.key(),
            FontId::proportional(10.0),
            if active {
                ACCENT
            } else {
                Color32::from_rgb(112, 112, 124)
            },
        );
    }

    // The colour in hand, as a button. A caret says there is more behind it.
    if let Some(button) = layout.palette {
        let c = PALETTE[state.color.min(PALETTE.len() - 1)].1;
        let sw = Rect::from_center_size(
            egui::pos2(button.left() + 3.0 + SWATCH / 2.0, button.center().y),
            Vec2::splat(SWATCH - 4.0),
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
        caret(painter, egui::pos2(button.right() - 5.0, button.center().y), state.palette_open);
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

    // The keys a clip has that a photograph does not — a toolbar with a gap
    // where its controls would be should say what it does have instead.
    if layout.hint_at.width() > 0.0 {
        painter.text(
            layout.hint_at.left_center(),
            Align2::LEFT_CENTER,
            hint_for(state),
            FontId::proportional(super::FONT_SIZE),
            TEXT_DIM,
        );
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
        painter.text(
            egui::pos2(layout.rect.center().x, layout.rect.bottom() + 6.0),
            Align2::CENTER_TOP,
            caption,
            FontId::proportional(10.0),
            Color32::from_rgb(104, 104, 116),
        );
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

/// The caption a clip's toolbar wears where a still's palette goes.
fn hint_for(state: &EditState) -> &'static str {
    match state.media {
        // A still's row is full — its own hint is on the caption below.
        crate::edit::Media::Still | crate::edit::Media::Animated => "",
        crate::edit::Media::Video => "i o  in / out · X  cut · g  grade",
        crate::edit::Media::Audio => "i o  in / out · s  save",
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
        let palette = layout.palette.expect("palette button");
        assert_eq!(hit(&layout, palette.center()), Some(Hit::Palette));
        // The chip is decoration, not a control.
        assert_eq!(hit(&layout, layout.chip.center()), None);
        // …and nothing outside the strip is a hit.
        assert_eq!(hit(&layout, egui::pos2(600.0, 400.0)), None);
        assert!(covers(&layout, layout.rect.center()));
        assert!(!covers(&layout, egui::pos2(600.0, 400.0)));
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
    /// neither — but both still lay out and still hit-test cleanly.
    #[test]
    fn a_clip_gets_a_shorter_toolbar() {
        for (media, tools, has_palette) in [
            (crate::edit::Media::Video, 2, false),
            (crate::edit::Media::Audio, 0, false),
            (crate::edit::Media::Still, Tool::ALL.len(), true),
        ] {
            let state = EditState::new(Path::new("/tmp/x.mp4"), media);
            let layout = laid_out(&state);
            assert_eq!(layout.tools.len(), tools, "{media:?}");
            assert_eq!(layout.palette.is_some(), has_palette, "{media:?}");
            assert_eq!(layout.sizes.len(), if has_palette { 3 } else { 0 });
            for (tool, r) in &layout.tools {
                assert_eq!(hit(&layout, r.center()), Some(Hit::Tool(*tool)), "{tool:?}");
            }
            // The strip still fits inside the window it is centred in.
            assert!(layout.rect.width() <= 1200.0);
            assert!(layout.hint_at.right() <= layout.rect.right() + 1.0);
        }
    }

    /// Every tool has an icon that draws without panicking, at the size the
    /// strip actually gives it.
    #[test]
    fn every_tool_has_a_picture() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            for &tool in Tool::ALL {
                icon(
                    ui.painter(),
                    tool,
                    Rect::from_min_size(egui::pos2(10.0, 10.0), Vec2::splat(ICON)),
                    TEXT,
                );
            }
        });
    }
}
