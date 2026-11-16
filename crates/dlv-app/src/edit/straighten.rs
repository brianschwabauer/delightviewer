//! The straighten, in the crop tool (`c`): an angle ruler under the frame, a
//! level you draw along something that should be level, and a grid over the
//! picture while either is in hand.
//!
//! **What it turns.** `EditDoc::straighten` — degrees, ±45, clockwise
//! positive — and while the crop tool is out, the live copy of it on
//! `crop::CropState`, applied with the rectangle when the tool is put down
//! and dropped with it by `Esc`. The picture on screen is the frame at that
//! angle (`dlv_doc::edit::Straighten`): the largest rectangle of the
//! picture's own aspect inside the turned picture, so there is never a blank
//! corner to look at or to crop.
//!
//! **The ruler** is a strip of ticks that slides under a fixed centre mark,
//! the way a camera's dial does: drag it left or right and the angle under
//! the mark follows, a tenth of a degree at a time, `Shift` for a fifth of
//! the pointer's travel. Past ±45° it gives on the grade panel's rubber band
//! and springs back when let go (`ui::slider`); a double-click puts it back
//! to level. Its motion and metrics are the slider's: the hover arrives at
//! once and fades over 0.2 s, the press eases over 0.12 s, and the hit area
//! is the whole 56 pt card, past the 44 pt every target here gets.
//!
//! **The level** is showandtour's straighten tool, with the one thing it got
//! wrong put right: the line is drawn on the picture *as it is now* — already
//! turned — so what it measures is a correction, and it is **added** to the
//! angle rather than put in its place. The measured angle is folded so the
//! line is taken as meant-level or meant-plumb, whichever needs the smaller
//! turn (`dlv_doc::edit::level_correction`). A drag under 8 pt is a click,
//! not a line, and leaves the level armed.
//!
//! Only arithmetic, pointer handling and painting live here; `app.rs` owns
//! when any of it is on screen.

use egui::emath::easing;
use egui::{Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};

use dlv_doc::edit::{level_correction, Point, STRAIGHTEN_MAX};

use super::crop::frame_in;
use super::{EditState, Mapping, Pointer};
use crate::ui::editbar::Nib;
use crate::ui::slider::{self, Spring};
use crate::ui::{ACCENT, CARD_BG, CARD_EDGE, MARGIN, TEXT};

/// The band the ruler takes off the bottom of the stage while it is up, so
/// the picture is fitted above it rather than under it.
pub const BAND: f32 = 80.0;
/// The card: a level button and the strip, side by side.
const CARD_H: f32 = 56.0;
/// The gap between the card's edge and the level button, the same on every
/// side the two share — and the reason the radii below are what they are.
const INSET: f32 = 6.0;
const BUTTON: f32 = CARD_H - 2.0 * INSET;
/// Concentric corners: the card's radius is the button's plus the gap, so
/// the space between the two stays the same all the way round the corner.
const BUTTON_RADIUS: f32 = 8.0;
const CARD_RADIUS: f32 = BUTTON_RADIUS + INSET;
const STRIP_W: f32 = 300.0;
const CARD_W: f32 = BUTTON + STRIP_W + 3.0 * INSET;
/// How far the strip slides for one degree. Seven points puts ±21° on the
/// strip at once and a tenth of a degree under a 0.7 pt nudge of the hand;
/// `Shift` makes that a fifth.
pub const PX_PER_DEGREE: f32 = 7.0;
/// How far in from each end of the strip the ticks fade from nothing to
/// full: an eased fade, sampled at every tick, so the strip runs out under
/// the card rather than stopping at a wall.
const FADE: f32 = 64.0;
/// The ticks: the zero, every fifth degree, every degree.
const TICK_ZERO: f32 = 16.0;
const TICK_MAJOR: f32 = 11.0;
const TICK_MINOR: f32 = 6.0;
/// Where the ticks stand, up from the card's bottom edge.
const BASELINE: f32 = 12.0;
const VALUE_FONT: f32 = 12.0;
/// A line shorter than this, on screen, is a click and not a level.
pub const LEVEL_MIN_DRAG: f32 = 8.0;
/// The grid fades in over this long, and out over the same.
const GRID_FADE: f32 = 0.15;
/// The grid: eight columns, rows for near-square cells, the thirds stronger.
const GRID_COLUMNS: usize = 8;
const GRID_ALPHA: f32 = 0.45;
const GRID_THIRDS_ALPHA: f32 = 0.85;
/// The level button's tooltip, the editbar's look.
const TIP_H: f32 = 22.0;
const TIP_PAD: f32 = 8.0;
const TIP_GAP: f32 = 10.0;
const TIP_FONT: f32 = 11.5;

// ── Layout ─────────────────────────────────────────────────────────────────

/// The stage left for the picture while the ruler is up.
pub fn stage(area: Rect) -> Rect {
    let mut out = area;
    out.max.y = (area.max.y - BAND).max(area.min.y + BAND);
    out
}

/// Where the ruler's parts are, under a stage that [`stage`] made.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RulerLayout {
    pub card: Rect,
    pub level: Rect,
    pub strip: Rect,
}

pub fn layout(stage: Rect) -> RulerLayout {
    let width = CARD_W.min((stage.width() - 2.0 * MARGIN).max(BUTTON + 3.0 * INSET + 80.0));
    let centre = Pos2::new(stage.center().x, stage.max.y + BAND / 2.0);
    let card = Rect::from_center_size(centre, Vec2::new(width, CARD_H));
    let level = Rect::from_min_size(
        card.min + Vec2::new(INSET, INSET),
        Vec2::new(BUTTON, BUTTON),
    );
    let strip = Rect::from_min_max(
        Pos2::new(level.max.x + INSET, card.min.y),
        Pos2::new(card.max.x - INSET, card.max.y),
    );
    RulerLayout { card, level, strip }
}

/// What the pointer is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulerHit {
    Strip,
    Level,
}

pub fn hit(layout: &RulerLayout, pos: Pos2) -> Option<RulerHit> {
    if layout.level.contains(pos) {
        return Some(RulerHit::Level);
    }
    if layout.strip.contains(pos) {
        return Some(RulerHit::Strip);
    }
    // The plate between the two is part of the card, and a press on it is
    // not a press on the picture under it.
    None
}

/// Does `pos` land anywhere on the card?
pub fn covers(layout: &RulerLayout, pos: Pos2) -> bool {
    layout.card.contains(pos)
}

// ── The ruler ──────────────────────────────────────────────────────────────

/// A drag along the strip, from the press on.
///
/// The angle under the centre mark follows the strip, so a drag to the right
/// brings smaller angles under it — the ticks move with the hand. `Shift`
/// counts [`slider::FINE`] of the travel, from wherever the angle was when it
/// went down, exactly as the slider's `DragMap` does, so changing mode never
/// makes the angle jump.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RulerDrag {
    anchor_x: f32,
    anchor_deg: f64,
    last_x: f32,
    fine: bool,
    /// The rubber band past ±45°, in points along the strip.
    pub stretch: f32,
}

impl RulerDrag {
    pub fn press(x: f32, degrees: f64, fine: bool) -> RulerDrag {
        RulerDrag {
            anchor_x: x,
            anchor_deg: degrees,
            last_x: x,
            fine,
            stretch: 0.0,
        }
    }

    /// The angle the pointer at `x` asks for — **not clamped**: past ±45° it
    /// is the pull the rubber band shows.
    pub fn at(&mut self, x: f32, fine: bool) -> f64 {
        if fine != self.fine {
            self.anchor_deg = self.raw(self.last_x).clamp(-STRAIGHTEN_MAX, STRAIGHTEN_MAX);
            self.anchor_x = self.last_x;
            self.fine = fine;
        }
        self.last_x = x;
        self.raw(x)
    }

    fn raw(&self, x: f32) -> f64 {
        let speed = if self.fine { slider::FINE } else { 1.0 };
        self.anchor_deg - ((x - self.anchor_x) * speed / PX_PER_DEGREE) as f64
    }
}

/// What the ruler made of the pointer this frame.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RulerAnswer {
    /// The pointer is the ruler's, and nothing under it may see it.
    pub claimed: bool,
    pub hot: Option<RulerHit>,
    pub cursor: Option<CursorIcon>,
}

/// One frame of the ruler and the level button. `full` is the picture's
/// whole grid (`App::edit_bounds`), which the frame is worked out from;
/// `time` is egui's clock, for the spring.
pub fn ruler_pointer(
    state: &mut EditState,
    layout: &RulerLayout,
    pointer: &Pointer,
    full: dlv_doc::edit::Rect,
    time: f64,
) -> RulerAnswer {
    let Some(crop) = &mut state.crop else {
        return RulerAnswer::default();
    };
    let held = |hot| RulerAnswer {
        claimed: true,
        hot,
        cursor: Some(CursorIcon::ResizeHorizontal),
    };
    if let Some(mut drag) = crop.ruler {
        // Off the window the pointer has no position; the angle stays where
        // the last one put it.
        if let Some(pos) = pointer.pos {
            let raw = drag.at(pos.x, pointer.shift);
            let clamped = raw.clamp(-STRAIGHTEN_MAX, STRAIGHTEN_MAX);
            crop.set_angle(clamped, full);
            drag.stretch = slider::rubber_band(((raw - clamped) * PX_PER_DEGREE as f64) as f32);
        }
        if pointer.released || !pointer.down {
            crop.ruler = None;
            // The second click of a double is "put it back", the idiom every
            // slider in the app already has.
            if pointer.double {
                crop.set_angle(0.0, full);
            } else if drag.stretch != 0.0 {
                crop.spring = Some(Spring {
                    from: drag.stretch,
                    since: time,
                });
            }
            return held(pointer.pos.and_then(|p| hit(layout, p)));
        }
        crop.ruler = Some(drag);
        return held(Some(RulerHit::Strip));
    }
    let hot = pointer.pos.and_then(|p| hit(layout, p));
    if let (true, Some(pos)) = (pointer.pressed, pointer.pos) {
        match hot {
            Some(RulerHit::Strip) => {
                crop.ruler = Some(RulerDrag::press(pos.x, crop.angle, pointer.shift));
                crop.spring = None;
                // Two ways of turning at once is one too many.
                crop.level = None;
            }
            Some(RulerHit::Level) => {
                crop.level = match crop.level {
                    Some(_) => None,
                    None => Some(Level::default()),
                };
            }
            None => {}
        }
    }
    let on_card = pointer.pos.is_some_and(|p| covers(layout, p));
    RulerAnswer {
        claimed: on_card,
        hot,
        cursor: match hot {
            Some(RulerHit::Strip) => Some(CursorIcon::ResizeHorizontal),
            Some(RulerHit::Level) => Some(CursorIcon::PointingHand),
            None if on_card => Some(CursorIcon::Default),
            None => None,
        },
    }
}

/// The angle as the ruler says it: one decimal, signed, `0.0°` when level.
pub fn label(degrees: f64) -> String {
    let d = (degrees * 10.0).round() / 10.0;
    if d > 0.0 {
        format!("+{d:.1}°")
    } else if d < 0.0 {
        format!("{d:.1}°")
    } else {
        "0.0°".to_string()
    }
}

/// The ease the ticks fade by toward the strip's ends: a raised cosine, flat
/// where it leaves the strip and flat where it reaches full — no corner at
/// either end for the eye to find.
fn fade(t: f32) -> f32 {
    0.5 - 0.5 * (std::f32::consts::PI * t.clamp(0.0, 1.0)).cos()
}

/// The ruler card: the level button, the ticks, the centre mark and the angle.
pub fn draw_ruler(
    painter: &Painter,
    layout: &RulerLayout,
    state: &EditState,
    hot: Option<RulerHit>,
    level_key: &str,
) {
    let Some(crop) = &state.crop else { return };
    let ctx = painter.ctx().clone();
    let time = ctx.input(|i| i.time);
    let card = layout.card;
    painter.rect_filled(card, CornerRadius::same(CARD_RADIUS as u8), CARD_BG);
    painter.rect_stroke(
        card,
        CornerRadius::same(CARD_RADIUS as u8),
        Stroke::new(1.0, CARD_EDGE),
        StrokeKind::Inside,
    );

    // The level button: the accent box while it is armed, a wash under the
    // pointer, nothing at rest — the editbar's plate.
    let armed = crop.level.is_some();
    let lh = slider::hover_amount(&ctx, Id::new("dlv-ruler-level"), hot == Some(RulerHit::Level));
    let round = CornerRadius::same(BUTTON_RADIUS as u8);
    if armed {
        painter.rect_filled(
            layout.level,
            round,
            Color32::from_rgba_unmultiplied(126, 178, 255, 46 + (26.0 * lh) as u8),
        );
    } else if lh > 0.0 {
        painter.rect_filled(
            layout.level,
            round,
            Color32::from_rgba_unmultiplied(255, 255, 255, (20.0 * lh) as u8),
        );
    }
    let ink = if armed { ACCENT } else { TEXT };
    level_icon(
        painter,
        Rect::from_center_size(layout.level.center(), Vec2::splat(20.0)),
        ink,
    );

    // The strip.
    let strip = layout.strip;
    let dragging = crop.ruler.is_some();
    let id = Id::new("dlv-ruler-strip");
    let sh = slider::hover_amount(&ctx, id, hot == Some(RulerHit::Strip) || dragging);
    let sp = slider::press_amount(&ctx, id, dragging);
    let spring = crop.spring.and_then(|s| s.offset(time));
    if spring.is_some() {
        ctx.request_repaint();
    }
    let stretch = crop.ruler.map(|d| d.stretch).or(spring).unwrap_or(0.0);
    let shown = crop.angle as f32 + stretch / PX_PER_DEGREE;
    let cx = painter.round_to_pixel_center(strip.center().x);
    let base = card.max.y - BASELINE;
    let ticks = painter.with_clip_rect(strip);
    let reach = (STRAIGHTEN_MAX as i32).max(1);
    for deg in -reach..=reach {
        let x = cx + (deg as f32 - shown) * PX_PER_DEGREE;
        if x < strip.min.x - 1.0 || x > strip.max.x + 1.0 {
            continue;
        }
        let edge = (x - strip.min.x).min(strip.max.x - x);
        let (len, weight) = match deg {
            0 => (TICK_ZERO, 1.0),
            d if d % 5 == 0 => (TICK_MAJOR, 0.8),
            _ => (TICK_MINOR, 0.5),
        };
        let alpha = fade(edge / FADE) * weight * (0.7 + 0.3 * sh);
        if alpha <= 0.004 {
            continue;
        }
        let x = painter.round_to_pixel_center(x);
        ticks.line_segment(
            [Pos2::new(x, base), Pos2::new(x, base - len)],
            Stroke::new(1.0, TEXT.gamma_multiply(alpha)),
        );
    }
    // The mark the angle is read against, fixed, a little heavier held.
    painter.line_segment(
        [Pos2::new(cx, base + 3.0), Pos2::new(cx, base - TICK_ZERO - 4.0)],
        Stroke::new(2.0 + sp, ACCENT),
    );
    painter.text(
        Pos2::new(cx, card.min.y + 14.0),
        Align2::CENTER_CENTER,
        label(crop.angle),
        FontId::monospace(VALUE_FONT),
        TEXT,
    );

    if lh > 0.02 && !armed {
        tooltip(painter, card, layout.level, "Level", level_key, lh);
    }
}

/// A spirit level: the long body, the vial's window in the middle of it, and
/// the bubble sitting dead centre between its two marks. Same pen and rules
/// as the editbar's icons (`ui::editbar::icon`).
pub fn level_icon(painter: &Painter, r: Rect, ink: Color32) {
    let n = Nib::new(painter, r, 1.0, ink);
    n.rect((0.0, 0.30), (1.0, 0.70), false);
    n.line((0.36, 0.30), (0.36, 0.70));
    n.line((0.64, 0.30), (0.64, 0.70));
    n.circle((0.5, 0.5), 0.07, true);
}

/// The level button's name and key, above the card, fading with its hover.
fn tooltip(painter: &Painter, card: Rect, anchor: Rect, name: &str, key: &str, warmth: f32) {
    let alpha = warmth.clamp(0.0, 1.0);
    let measure = |text: &str, font: FontId| {
        painter
            .layout_no_wrap(text.to_string(), font, Color32::WHITE)
            .rect
            .width()
    };
    let name_w = measure(name, FontId::proportional(TIP_FONT));
    let key_w = match key.is_empty() {
        true => 0.0,
        false => measure(key, FontId::monospace(TIP_FONT)) + TIP_GAP,
    };
    let width = name_w + key_w + TIP_PAD * 2.0;
    let rect = Rect::from_min_size(
        Pos2::new(anchor.center().x - width / 2.0, card.min.y - 6.0 - TIP_H),
        Vec2::new(width, TIP_H),
    );
    let fade = |c: Color32| Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (c.a() as f32 * alpha) as u8);
    painter.rect_filled(rect, CornerRadius::same(5), fade(Color32::from_rgba_unmultiplied(24, 24, 30, 244)));
    painter.rect_stroke(
        rect,
        CornerRadius::same(5),
        Stroke::new(1.0, fade(Color32::from_rgb(58, 58, 70))),
        StrokeKind::Inside,
    );
    painter.text(
        Pos2::new(rect.min.x + TIP_PAD, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(TIP_FONT),
        fade(TEXT),
    );
    if !key.is_empty() {
        painter.text(
            Pos2::new(rect.max.x - TIP_PAD, rect.center().y),
            Align2::RIGHT_CENTER,
            key,
            FontId::monospace(TIP_FONT),
            fade(Color32::from_rgb(140, 168, 210)),
        );
    }
}

// ── The level ──────────────────────────────────────────────────────────────

/// The armed level tool, and the line being drawn with it, in the
/// straightened grid — so the line stays on the picture if the view moves
/// under it, and its angle is the angle on screen (the mapping between the
/// two is a scale and a shift).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Level {
    pub line: Option<(Point, Point)>,
}

/// One frame of the armed level. True while it is armed, which is the whole
/// time it owns the pointer: a press on the picture draws a line rather than
/// a crop.
pub fn level_pointer(
    state: &mut EditState,
    mapping: &Mapping,
    pointer: &Pointer,
    full: dlv_doc::edit::Rect,
) -> bool {
    let Some(crop) = &mut state.crop else {
        return false;
    };
    let Some(level) = &mut crop.level else {
        return false;
    };
    let Some(pos) = pointer.pos else {
        return true;
    };
    let at = mapping.to_image(pos);
    if pointer.pressed {
        level.line = Some((at, at));
        return true;
    }
    let Some((from, _)) = level.line else {
        return true;
    };
    level.line = Some((from, at));
    if pointer.released || !pointer.down {
        let travel = (mapping.to_screen(at) - mapping.to_screen(from)).length();
        if travel < LEVEL_MIN_DRAG {
            // A click, not a line: still armed, nothing turned.
            level.line = None;
            return true;
        }
        let turn = level_correction((at.x - from.x) as f64, (at.y - from.y) as f64);
        crop.level = None;
        crop.set_angle(crop.angle + turn, full);
    }
    true
}

/// The correction a line from `from` to `to` would add, for its readout.
pub fn line_correction(from: Point, to: Point) -> f64 {
    level_correction((to.x - from.x) as f64, (to.y - from.y) as f64)
}

// ── The overlay ────────────────────────────────────────────────────────────

/// Over the picture, under the chrome: the grid while the ruler is held or
/// the level is armed, and the line being drawn with the level.
pub fn draw_overlay(painter: &Painter, state: &EditState, mapping: &Mapping) {
    let Some(crop) = &state.crop else { return };
    let ctx = painter.ctx().clone();
    let on = crop.ruler.is_some() || crop.level.is_some();
    let t = ctx.animate_bool_with_time_and_easing(
        Id::new("dlv-straighten-grid"),
        on,
        GRID_FADE,
        easing::cubic_out,
    );
    if t > 0.0 {
        draw_grid(&painter.with_clip_rect(mapping.screen), mapping.screen, t);
    }
    if let Some(Level {
        line: Some((from, to)),
    }) = crop.level
    {
        draw_line(painter, mapping.to_screen(from), mapping.to_screen(to), line_correction(from, to));
    }
}

/// How many rows the grid has over a frame of `aspect` (width / height): as
/// many as keep its eight columns' cells nearest square, and never fewer than
/// two.
pub fn grid_rows(aspect: f32) -> usize {
    ((GRID_COLUMNS as f32 / aspect.max(0.05)).round() as usize).max(2)
}

fn draw_grid(painter: &Painter, r: Rect, t: f32) {
    let line = |alpha: f32| Stroke::new(1.0, Color32::WHITE.gamma_multiply(alpha * t));
    let rows = grid_rows(r.width() / r.height().max(1.0));
    let x = |f: f32| painter.round_to_pixel_center(r.min.x + r.width() * f);
    let y = |f: f32| painter.round_to_pixel_center(r.min.y + r.height() * f);
    for i in 1..GRID_COLUMNS {
        let xi = x(i as f32 / GRID_COLUMNS as f32);
        painter.line_segment([Pos2::new(xi, r.min.y), Pos2::new(xi, r.max.y)], line(GRID_ALPHA));
    }
    for j in 1..rows {
        let yj = y(j as f32 / rows as f32);
        painter.line_segment([Pos2::new(r.min.x, yj), Pos2::new(r.max.x, yj)], line(GRID_ALPHA));
    }
    for third in [1.0 / 3.0, 2.0 / 3.0] {
        let (xt, yt) = (x(third), y(third));
        painter.line_segment([Pos2::new(xt, r.min.y), Pos2::new(xt, r.max.y)], line(GRID_THIRDS_ALPHA));
        painter.line_segment([Pos2::new(r.min.x, yt), Pos2::new(r.max.x, yt)], line(GRID_THIRDS_ALPHA));
    }
}

/// The level's line: two points of white on a soft shadow, a dot at each
/// end, and the correction it would make in a pill at its middle.
fn draw_line(painter: &Painter, a: Pos2, b: Pos2, correction: f64) {
    let shadow = Color32::from_black_alpha(70);
    let drop = Vec2::new(0.0, 1.0);
    painter.line_segment([a + drop, b + drop], Stroke::new(4.0, shadow));
    for p in [a, b] {
        painter.circle_filled(p + drop, 5.5, shadow);
    }
    painter.line_segment([a, b], Stroke::new(2.0, Color32::WHITE));
    for p in [a, b] {
        painter.circle_filled(p, 4.0, Color32::WHITE);
    }
    if (b - a).length() < LEVEL_MIN_DRAG {
        return;
    }
    let galley = painter.layout_no_wrap(label(correction), FontId::monospace(VALUE_FONT), Color32::WHITE);
    let size = galley.size() + Vec2::new(16.0, 8.0);
    // Above the line's middle, so the pill never sits on what is being lined up.
    let centre = Pos2::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0 - size.y / 2.0 - 10.0);
    let pill = Rect::from_center_size(centre, size);
    painter.rect_filled(
        pill.translate(drop),
        CornerRadius::same((size.y / 2.0) as u8),
        Color32::from_black_alpha(50),
    );
    painter.rect_filled(
        pill,
        CornerRadius::same((size.y / 2.0) as u8),
        Color32::from_rgba_unmultiplied(17, 17, 21, 225),
    );
    painter.galley(pill.center() - galley.size() / 2.0, galley, Color32::WHITE);
}

/// `,` / `.` (`Shift` for a whole degree): turn the angle in hand by `delta`.
/// False when the crop tool is not in hand on something that straightens,
/// which is what lets the keys keep their frame-step meanings.
pub fn nudge(state: &mut EditState, delta: f64, full: dlv_doc::edit::Rect) -> bool {
    if !state.media.has_straighten() {
        return false;
    }
    let Some(crop) = &mut state.crop else {
        return false;
    };
    crop.spring = None;
    crop.set_angle(crop.angle + delta, full);
    true
}

/// The frame the crop is held inside at `degrees`, for a picture whose whole
/// grid is `full` — re-exported here for the app, which asks it of whichever
/// angle is on screen.
pub fn frame(full: dlv_doc::edit::Rect, degrees: f64) -> dlv_doc::edit::Rect {
    frame_in(full, degrees)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::edit::crop::CropState;
    use crate::edit::{Media, Tool};
    use dlv_doc::edit::Rect as DocRect;
    use std::path::Path;

    fn full() -> DocRect {
        DocRect::from_size(600.0, 400.0)
    }

    fn cropping() -> EditState {
        let mut s = EditState::new(Path::new("/tmp/x.jpg"), Media::Still);
        s.tool = Tool::Crop;
        s.crop = Some(CropState::start(None, full(), 0.0));
        s
    }

    fn pointer(x: f32, y: f32, pressed: bool, down: bool, released: bool) -> Pointer {
        Pointer {
            pos: Some(egui::pos2(x, y)),
            down,
            pressed,
            released,
            double: false,
            shift: false,
        }
    }

    fn area() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))
    }

    /// The ruler sits under the stage, inside the window, and every target
    /// on it is at least 44 pt tall — the button square, the strip the
    /// card's height. The button's corners are concentric with the card's.
    #[test]
    fn the_ruler_sits_under_the_frame_with_full_size_targets() {
        let s = stage(area());
        assert_eq!(s.max.y, 600.0 - BAND);
        let l = layout(s);
        assert!(l.card.min.y >= s.max.y && l.card.max.y <= 600.0);
        assert!(l.level.height() >= 44.0 && l.strip.height() >= 44.0);
        assert_eq!(l.level.min.x - l.card.min.x, INSET);
        assert_eq!(l.level.min.y - l.card.min.y, INSET);
        assert_eq!(l.card.max.y - l.level.max.y, INSET);
        assert_eq!(CARD_RADIUS, BUTTON_RADIUS + INSET);
        assert_eq!(hit(&l, l.level.center()), Some(RulerHit::Level));
        assert_eq!(hit(&l, l.strip.center()), Some(RulerHit::Strip));
    }

    /// Dragging the strip right brings smaller angles under the mark, at a
    /// tenth of a degree; `Shift` counts a fifth; past 45° it stretches and
    /// stops; a double-click is level again.
    #[test]
    fn the_ruler_turns_the_picture_and_stops_at_45() {
        let mut s = cropping();
        let l = layout(stage(area()));
        let y = l.strip.center().y;
        let x0 = l.strip.center().x;
        let a = ruler_pointer(&mut s, &l, &pointer(x0, y, true, true, false), full(), 0.0);
        assert!(a.claimed && s.crop.as_ref().unwrap().ruler.is_some());
        ruler_pointer(&mut s, &l, &pointer(x0 + 7.0 * 3.0, y, false, true, false), full(), 0.0);
        assert_eq!(s.crop.as_ref().unwrap().angle, -3.0);
        // A fine drag: 35 pt of hand is 1° rather than 5°.
        let fine = Pointer {
            shift: true,
            ..pointer(x0 + 21.0, y, false, true, false)
        };
        ruler_pointer(&mut s, &l, &fine, full(), 0.0);
        let fine = Pointer {
            shift: true,
            ..pointer(x0 + 56.0, y, false, true, false)
        };
        ruler_pointer(&mut s, &l, &fine, full(), 0.0);
        assert_eq!(s.crop.as_ref().unwrap().angle, -4.0);
        // Far past the end: clamped, and the band shows the pull.
        ruler_pointer(&mut s, &l, &pointer(x0 + 2000.0, y, false, true, false), full(), 0.0);
        let c = s.crop.as_ref().unwrap();
        assert_eq!(c.angle, -45.0);
        assert!(c.ruler.unwrap().stretch < 0.0);
        ruler_pointer(&mut s, &l, &pointer(x0 + 2000.0, y, false, false, true), full(), 1.0);
        let c = s.crop.as_ref().unwrap();
        assert!(c.ruler.is_none() && c.spring.is_some(), "let go, it springs back");
        // The rectangle stayed the frame all the way.
        assert_eq!(c.rect, frame(full(), -45.0));
        // A double-click puts it back.
        ruler_pointer(&mut s, &l, &pointer(x0, y, true, true, false), full(), 2.0);
        let double = Pointer {
            double: true,
            ..pointer(x0, y, false, false, true)
        };
        ruler_pointer(&mut s, &l, &double, full(), 2.0);
        assert_eq!(s.crop.as_ref().unwrap().angle, 0.0);
        assert_eq!(s.crop.as_ref().unwrap().rect, full());
        // Nothing reached the document: the crop tool applies on the way out.
        assert_eq!(s.doc.straighten, 0.0);
    }

    /// The level button arms the tool, a line drawn with it adds its
    /// correction to the angle already there, and puts the tool down; a
    /// click leaves it armed; Esc disarms it and keeps the crop in hand.
    #[test]
    fn the_level_adds_what_it_measures() {
        let mut s = cropping();
        let l = layout(stage(area()));
        ruler_pointer(&mut s, &l, &pointer(l.level.center().x, l.level.center().y, true, true, false), full(), 0.0);
        assert!(s.crop.as_ref().unwrap().level.is_some());
        s.crop.as_mut().unwrap().set_angle(3.0, full());
        let frame3 = frame(full(), 3.0);
        let m = Mapping {
            screen: Rect::from_min_size(Pos2::ZERO, Vec2::new(frame3.width(), frame3.height())),
            content: frame3,
        };
        // A click is not a line.
        assert!(level_pointer(&mut s, &m, &pointer(100.0, 100.0, true, true, false), full()));
        assert!(level_pointer(&mut s, &m, &pointer(103.0, 100.0, false, false, true), full()));
        assert!(s.crop.as_ref().unwrap().level.is_some());
        assert_eq!(s.crop.as_ref().unwrap().angle, 3.0);
        // A line falling 5 in 100: −2.9°, on top of the 3° already there.
        level_pointer(&mut s, &m, &pointer(100.0, 100.0, true, true, false), full());
        level_pointer(&mut s, &m, &pointer(150.0, 102.5, false, true, false), full());
        level_pointer(&mut s, &m, &pointer(200.0, 105.0, false, false, true), full());
        let c = s.crop.as_ref().unwrap();
        assert_eq!(c.angle, 0.1);
        assert!(c.level.is_none(), "one line, then it puts itself down");
        // Armed again, then Esc: the level goes, the crop stays.
        s.crop.as_mut().unwrap().level = Some(Level::default());
        assert!(s.cancel());
        assert!(s.crop.is_some() && s.crop.as_ref().unwrap().level.is_none());
    }

    /// Leaving the crop tool lands the angle and the rectangle as one undo
    /// step; Esc drops both.
    #[test]
    fn the_angle_is_applied_with_the_crop_and_cancelled_with_it() {
        let mut s = cropping();
        s.crop.as_mut().unwrap().set_angle(-6.5, full());
        let bounds = frame(full(), -6.5);
        assert!(crate::edit::crop::apply(&mut s, bounds));
        assert_eq!(s.doc.straighten, -6.5);
        assert_eq!(s.doc.crop, None, "the whole frame is no crop");
        assert!(s.undo());
        assert_eq!(s.doc.straighten, 0.0);

        let mut s = cropping();
        s.crop.as_mut().unwrap().set_angle(12.0, full());
        assert!(s.cancel());
        assert!(s.crop.is_none() && s.doc.straighten == 0.0);
    }

    /// The keys turn the angle in hand, only with the crop tool out on a
    /// still.
    #[test]
    fn the_keys_nudge_only_with_the_crop_tool_on_a_still() {
        let mut s = cropping();
        assert!(nudge(&mut s, 0.1, full()));
        assert!(nudge(&mut s, 1.0, full()));
        assert_eq!(s.crop.as_ref().unwrap().angle, 1.1);
        assert!(nudge(&mut s, -0.1, full()));
        assert_eq!(s.crop.as_ref().unwrap().angle, 1.0);
        s.crop = None;
        assert!(!nudge(&mut s, 0.1, full()));
        let mut clip = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        clip.crop = Some(CropState::start(None, full(), 0.0));
        assert!(!nudge(&mut clip, 0.1, full()));
    }

    /// A crop moved by the angle stays the same part of the frame, and so
    /// never reaches a corner the turn left blank.
    #[test]
    fn a_live_crop_scales_with_the_frame() {
        let mut s = cropping();
        let c = s.crop.as_mut().unwrap();
        c.rect = DocRect {
            x0: 300.0,
            y0: 200.0,
            x1: 600.0,
            y1: 400.0,
        };
        c.set_angle(20.0, full());
        let f = frame(full(), 20.0);
        let r = c.rect;
        assert!((r.x1 - f.x1).abs() < 0.01 && (r.y1 - f.y1).abs() < 0.01, "{r:?} {f:?}");
        assert!((r.width() - f.width() / 2.0).abs() < 0.01);
    }

    #[test]
    fn the_grid_has_near_square_cells_and_the_label_is_signed() {
        assert_eq!(grid_rows(1.5), 5);
        assert_eq!(grid_rows(1.0), 8);
        assert_eq!(grid_rows(16.0), 2);
        assert_eq!(grid_rows(2.0 / 3.0), 12);
        assert_eq!(label(1.3), "+1.3°");
        assert_eq!(label(-2.94), "-2.9°");
        assert_eq!(label(-0.01), "0.0°");
        assert_eq!(label(0.0), "0.0°");
    }

    /// Each tick fades by the eased curve: nothing at the very end, all of it
    /// past the fade, and no step anywhere in between.
    #[test]
    fn the_ticks_fade_out_eased_toward_the_ends() {
        assert_eq!(fade(0.0), 0.0);
        assert!((fade(1.0) - 1.0).abs() < 1e-6);
        let steps: Vec<f32> = (0..16).map(|i| fade((i + 1) as f32 / 16.0) - fade(i as f32 / 16.0)).collect();
        assert!(steps.iter().all(|s| *s >= 0.0));
        assert!(steps[0] < steps[7] / 4.0 && steps[15] < steps[7] / 4.0, "flat at both ends");
    }
}
