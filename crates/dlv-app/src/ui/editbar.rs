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

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use dlv_doc::edit::PALETTE;

use crate::edit::{EditState, Tool};

use super::{card, text_width, ACCENT, CARD_PADDING, MARGIN, TEXT, TEXT_DIM};

const HEIGHT: f32 = 34.0;
const CHIP_W: f32 = 44.0;
const SLOT: f32 = 24.0;
const SWATCH: f32 = 16.0;
const GAP: f32 = 6.0;
const GROUP_GAP: f32 = 12.0;

/// What a click on the strip meant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Tool(Tool),
    Color(usize),
}

/// The strip's geometry, computed once and used by both the painter and the
/// hit test so a click can never land somewhere the eye does not see.
pub struct Layout {
    pub rect: Rect,
    pub chip: Rect,
    pub tools: Vec<(Tool, Rect)>,
    pub colors: Vec<(usize, Rect)>,
    pub width_at: Rect,
}

pub fn layout(area: Rect, state: &EditState, painter: &Painter) -> Layout {
    let tool_list = state.media.tools();
    let annots = state.media.has_annotations();
    let width_label = format!("{:.0} px", state.width);
    let hint = hint_for(state);
    let width_w = if annots {
        text_width(painter, &width_label, super::FONT_SIZE).max(34.0)
    } else {
        text_width(painter, hint, super::FONT_SIZE)
    };
    let tools_w = match tool_list.len() {
        0 => 0.0,
        n => n as f32 * SLOT + (n - 1) as f32 * 2.0,
    };
    let colors_w = if annots {
        PALETTE.len() as f32 * (SWATCH + GAP) - GAP
    } else {
        0.0
    };
    let total = CARD_PADDING * 2.0
        + CHIP_W
        + GROUP_GAP
        + tools_w
        + if colors_w > 0.0 { GROUP_GAP + colors_w } else { 0.0 }
        + GROUP_GAP
        + width_w;
    let rect = Rect::from_center_size(
        egui::pos2(area.center().x, area.top() + MARGIN + HEIGHT / 2.0),
        Vec2::new(total.min(area.width() - MARGIN * 2.0), HEIGHT),
    );

    let mut x = rect.left() + CARD_PADDING;
    let chip = Rect::from_min_size(
        egui::pos2(x, rect.center().y - 9.0),
        Vec2::new(CHIP_W, 18.0),
    );
    x += CHIP_W + GROUP_GAP;

    let mut tools = Vec::with_capacity(tool_list.len());
    for &tool in tool_list {
        tools.push((
            tool,
            Rect::from_min_size(
                egui::pos2(x, rect.center().y - SLOT / 2.0),
                Vec2::splat(SLOT),
            ),
        ));
        x += SLOT + 2.0;
    }
    if !tools.is_empty() {
        x += GROUP_GAP - 2.0;
    }

    let mut colors = Vec::new();
    if annots {
        for i in 0..PALETTE.len() {
            colors.push((
                i,
                Rect::from_min_size(
                    egui::pos2(x, rect.center().y - SWATCH / 2.0),
                    Vec2::splat(SWATCH),
                ),
            ));
            x += SWATCH + GAP;
        }
        x += GROUP_GAP - GAP;
    }

    let width_at = Rect::from_min_size(
        egui::pos2(x, rect.center().y - 8.0),
        Vec2::new(width_w, 16.0),
    );

    Layout {
        rect,
        chip,
        tools,
        colors,
        width_at,
    }
}

/// Which control `pos` landed on, if any.
pub fn hit(layout: &Layout, pos: egui::Pos2) -> Option<Hit> {
    if !layout.rect.contains(pos) {
        return None;
    }
    for (tool, r) in &layout.tools {
        if r.contains(pos) {
            return Some(Hit::Tool(*tool));
        }
    }
    for (i, r) in &layout.colors {
        if r.contains(pos) {
            return Some(Hit::Color(*i));
        }
    }
    None
}

/// Does the strip cover `pos` at all? A drag that starts on the toolbar is not
/// a drag on the picture.
pub fn covers(layout: &Layout, pos: egui::Pos2) -> bool {
    layout.rect.contains(pos)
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

    // Tools: the key that selects them, boxed when active. Letters rather than
    // icons — egui's default font has no tool glyphs, and a made-up glyph that
    // does not say which key it is on would be worse than the key itself.
    for (tool, r) in &layout.tools {
        let active = *tool == state.tool;
        if active {
            painter.rect_filled(
                *r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(126, 178, 255, 46),
            );
        }
        painter.text(
            r.center(),
            Align2::CENTER_CENTER,
            tool.key(),
            FontId::proportional(12.0),
            if active { ACCENT } else { TEXT_DIM },
        );
    }

    // Swatches. The selected one gets a ring, not a bigger square: sizes
    // shifting under the pointer is how a palette becomes hard to click.
    for (i, r) in &layout.colors {
        let c = PALETTE[*i].1;
        painter.rect_filled(
            *r,
            CornerRadius::same(3),
            Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]),
        );
        if *i == state.color {
            painter.rect_stroke(
                r.expand(2.5),
                CornerRadius::same(5),
                Stroke::new(1.5, TEXT),
                StrokeKind::Outside,
            );
        }
    }

    // The last slot is the stroke width on a still, and on a clip the two
    // keys that only exist there — a toolbar with a gap where its controls
    // would be should say what it does have instead.
    painter.text(
        layout.width_at.left_center(),
        Align2::LEFT_CENTER,
        if state.media.has_annotations() {
            format!("{:.0} px", state.width)
        } else {
            hint_for(state).to_string()
        },
        FontId::proportional(super::FONT_SIZE),
        TEXT_DIM,
    );

    // The tool's name, under the strip — the one place the letters are spelled
    // out, and it disappears with the strip.
    if !layout.tools.is_empty() {
        painter.text(
            egui::pos2(layout.rect.center().x, layout.rect.bottom() + 6.0),
            Align2::CENTER_TOP,
            state.tool.label(),
            FontId::proportional(10.0),
            Color32::from_rgb(104, 104, 116),
        );
    }
}

/// The caption a clip's toolbar wears where a still's stroke width goes.
fn hint_for(state: &EditState) -> &'static str {
    match state.media {
        crate::edit::Media::Still => "",
        // The one key an animated still has that a photograph does not.
        crate::edit::Media::Animated => "Space  freeze a frame",
        crate::edit::Media::Video => "i o  in / out · X  cut · g  grade",
        crate::edit::Media::Audio => "i o  in / out · s  save",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Every control the strip draws has to be clickable, and no two of them
    /// may overlap — the layout is shared by the painter and the hit test, so
    /// this is really a check that the layout is self-consistent.
    #[test]
    fn every_slot_is_hit_at_its_own_centre() {
        let ctx = egui::Context::default();
        let mut layout = None;
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1200.0, 700.0));
            let state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
            layout = Some(super::layout(area, &state, ui.painter()));
        });
        let layout = layout.expect("layout");
        for (tool, r) in &layout.tools {
            assert_eq!(hit(&layout, r.center()), Some(Hit::Tool(*tool)), "{tool:?}");
        }
        for (i, r) in &layout.colors {
            assert_eq!(hit(&layout, r.center()), Some(Hit::Color(*i)), "swatch {i}");
        }
        // The chip is decoration, not a control.
        assert_eq!(hit(&layout, layout.chip.center()), None);
        // …and nothing outside the strip is a hit.
        assert_eq!(hit(&layout, egui::pos2(600.0, 400.0)), None);
        assert!(covers(&layout, layout.rect.center()));
        assert!(!covers(&layout, egui::pos2(600.0, 400.0)));
    }

    /// A clip's toolbar is two tools and no palette, and an audio file's is
    /// neither — but both still lay out and still hit-test cleanly.
    #[test]
    fn a_clip_gets_a_shorter_toolbar() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1200.0, 700.0));
        for (media, tools, colors) in [
            (crate::edit::Media::Video, 2, 0),
            (crate::edit::Media::Audio, 0, 0),
            (crate::edit::Media::Still, Tool::ALL.len(), PALETTE.len()),
        ] {
            let mut layout = None;
            let _ = ctx.run_ui(Default::default(), |ui| {
                let state = EditState::new(Path::new("/tmp/x.mp4"), media);
                layout = Some(super::layout(area, &state, ui.painter()));
            });
            let layout = layout.expect("layout");
            assert_eq!(layout.tools.len(), tools, "{media:?}");
            assert_eq!(layout.colors.len(), colors, "{media:?}");
            for (tool, r) in &layout.tools {
                assert_eq!(hit(&layout, r.center()), Some(Hit::Tool(*tool)), "{tool:?}");
            }
            // The strip still fits inside the window it is centred in.
            assert!(layout.rect.width() <= area.width());
            assert!(layout.width_at.right() <= layout.rect.right() + 1.0);
        }
    }
}
