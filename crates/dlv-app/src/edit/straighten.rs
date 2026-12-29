//! The straighten and the keystones, in the crop tool (`c`): one ruler under
//! the frame for whichever of the three is selected, a level you draw along
//! something that should be level (or two, for the guided upright), and a
//! grid over the picture while any of it is in hand.
//!
//! **What it turns.** `EditDoc::straighten` — degrees, ±45, clockwise
//! positive — and while the crop tool is out, the live copy of it on
//! `crop::CropState`, applied with the rectangle when the tool is put down
//! and dropped with it by `Esc`. The picture on screen is all of the turned
//! picture, to its own edge (`dlv_doc::edit::Straighten::outline`), with the
//! blank round it left as the stage; a crop goes anywhere on it and never
//! over the blank, and with nothing cropped it is the frame — the largest
//! rectangle of the picture's own aspect, centered, inside the turned
//! picture.
//!
//! **The selector** at the ruler's left picks what it moves: the turn
//! (a tilted horizon), the vertical keystone (a frame narrowing upward) or
//! the horizontal one (narrowing sideways), `/` cycling them. The keystones
//! are `EditDoc::keystone_v`/`_h`, −100…100 in whole steps, live on
//! `crop::CropState` beside the angle and applied with it. The picture is
//! shown whole as all three leave it, so a keystone is seen live, and the
//! crop is carried onto the new picture as it goes. `0` puts the crop back
//! to the frame, and twice the three numbers back to zero
//! (`crop::CropState::reset`). Which one is selected is view state, gone
//! with the tool.
//!
//! **The ruler** is a strip of ticks that slides under a fixed center mark,
//! the way a camera's dial does: drag it left or right and the angle under
//! the mark follows, a tenth of a degree at a time, `Shift` for a fifth of
//! the pointer's travel. Past ±45° it gives on the grade panel's rubber band
//! and springs back when let go (`ui::slider`); a double-click puts it back
//! to level. A keystone's ruler is the same strip at [`PX_PER_KEYSTONE`] a
//! step, a tick every 2 and a long one every 10, stopping at ±100. Its
//! motion and metrics are the slider's: the hover arrives at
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
//! **The guided upright.** After that first line the level stays armed for
//! [`GUIDE_WINDOW`] seconds for an optional second one. Two lines both nearer
//! plumb than level are two verticals, and the turn and the vertical keystone
//! are solved so both stand plumb; two nearer level, the turn and the
//! horizontal keystone so both lie level (`dlv_doc::edit::upright`). The
//! lines are drawn on the corrected picture and kept in the display grid —
//! the picture before any of the geometry — so the solve is absolute and
//! replaces what it solves for. A second line that is not the first's kind
//! is a level line of its own, as the first was.
//!
//! **The band** is the crop tool's, not only the ruler's: the level and the
//! ruler on the left where there is a straighten, then the aspect lock (a
//! padlock, lit while it holds) and the ratio it holds — a button that opens
//! the ratio menu upward, and turns into a field while a ratio is typed —
//! and at the far right the ×, which puts the crop tool down with the crop
//! applied. On a narrow window the selector gives way first, to one button
//! that cycles; then the ruler shrinks to [`STRIP_MIN`] and goes, and the
//! keys (`,` `.`) still move the picture without it.
//!
//! Only arithmetic, pointer handling and painting live here; `app.rs` owns
//! when any of it is on screen.

use egui::emath::easing;
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Painter, Pos2, Rect, Stroke, StrokeKind,
    Vec2,
};

use dlv_doc::edit::{
    level_correction, upright, Geometry, Point, Straighten, Upright, KEYSTONE_MAX, STRAIGHTEN_MAX,
};

use super::crop::{frame_in, Aspect};
use super::{EditState, Mapping, Pointer};
use crate::command::Command;
use crate::ui::editbar::Nib;
use crate::ui::slider::{self, Spring};
use crate::ui::tooltip::{self, Shortcut};
use crate::ui::{ACCENT, CARD_BG, CARD_EDGE, FIELD_PLATE, MARGIN, TEXT, TEXT_DIM};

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
/// The least the strip is worth drawing at: about ±7° on show. Below it the
/// strip goes, rather than becoming a dial too short to read.
pub const STRIP_MIN: f32 = 96.0;
/// The ratio button: wide enough for "Original" and its caret, and fixed, so
/// picking a ratio never moves the buttons beside it.
const RATIO_W: f32 = 92.0;
/// Between the band's groups — the straighten, the aspect, the close — with
/// a hairline in the middle of it.
const GROUP_GAP: f32 = 2.0 * INSET + 1.0;
/// The ratio menu: rows of [`MENU_ROW`] points, two ratios to a row where a
/// ratio has a turned twin, inset like the band so its corners are
/// concentric with the rows'.
const MENU_ROW: f32 = 36.0;
const MENU_COL: f32 = 76.0;
const MENU_COL_GAP: f32 = 4.0;
const MENU_W: f32 = 2.0 * MENU_COL + MENU_COL_GAP + 2.0 * INSET;
const MENU_LIFT: f32 = 8.0;
const LABEL_FONT: f32 = 13.0;
/// How far the strip slides for one degree. Seven points puts ±21° on the
/// strip at once and a tenth of a degree under a 0.7 pt nudge of the hand;
/// `Shift` makes that a fifth.
pub const PX_PER_DEGREE: f32 = 7.0;
/// How far the strip slides for one step of a keystone: ±50 on show at once,
/// a tick every 6 pt.
pub const PX_PER_KEYSTONE: f32 = 3.0;
/// One segment of the selector: a full-size target.
const SEG_W: f32 = BUTTON;
/// How long the level waits, armed, for the guided upright's second line.
pub const GUIDE_WINDOW: f64 = 4.0;
/// How long the grid stays up after a key moved the geometry.
const NUDGE_GRID: f64 = 0.8;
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

// ── The three axes ─────────────────────────────────────────────────────────

/// Which of the picture's three geometry numbers the ruler shows and the
/// keys move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Axis {
    #[default]
    Rotate,
    Vertical,
    Horizontal,
}

impl Axis {
    pub const ALL: [Axis; 3] = [Axis::Rotate, Axis::Vertical, Axis::Horizontal];

    pub fn next(self) -> Axis {
        match self {
            Axis::Rotate => Axis::Vertical,
            Axis::Vertical => Axis::Horizontal,
            Axis::Horizontal => Axis::Rotate,
        }
    }

    /// What its tip calls it.
    pub fn name(self) -> &'static str {
        match self {
            Axis::Rotate => "rotate",
            Axis::Vertical => "vertical keystone",
            Axis::Horizontal => "horizontal keystone",
        }
    }

    /// How far it goes either way.
    pub fn range(self) -> f64 {
        match self {
            Axis::Rotate => STRAIGHTEN_MAX,
            _ => KEYSTONE_MAX,
        }
    }

    pub fn px_per_unit(self) -> f32 {
        match self {
            Axis::Rotate => PX_PER_DEGREE,
            _ => PX_PER_KEYSTONE,
        }
    }

    /// A key's step: a tenth of a degree or a whole one, one keystone step
    /// or ten — the ruler's minor tick and its major one, near enough.
    pub fn step(self, coarse: bool) -> f64 {
        match (self, coarse) {
            (Axis::Rotate, false) => 0.1,
            (Axis::Rotate, true) => 1.0,
            (_, false) => 1.0,
            (_, true) => 10.0,
        }
    }

    /// The ruler's ticks: one every `.0` units, a longer one every `.1`.
    fn ticks(self) -> (i32, i32) {
        match self {
            Axis::Rotate => (1, 5),
            _ => (2, 10),
        }
    }

    /// The value as the ruler says it.
    pub fn label(self, v: f64) -> String {
        match self {
            Axis::Rotate => label(v),
            _ => keystone_label(v),
        }
    }
}

/// A keystone as the ruler says it: whole, signed, `0` at rest.
pub fn keystone_label(v: f64) -> String {
    let k = v.round() as i64;
    if k > 0 {
        format!("+{k}")
    } else {
        format!("{k}")
    }
}

// ── Layout ─────────────────────────────────────────────────────────────────

/// The stage left for the picture while the ruler is up.
pub fn stage(area: Rect) -> Rect {
    let mut out = area;
    out.max.y = (area.max.y - BAND).max(area.min.y + BAND);
    out
}

/// Where the band's parts are, under a stage that [`stage`] made. A part the
/// band does not have — the level and the strip on a clip, the strip on a
/// window too narrow for it — is [`Rect::NOTHING`], which contains nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct RulerLayout {
    pub card: Rect,
    pub level: Rect,
    /// The selector's three segments, in [`Axis::ALL`]'s order — or, on a
    /// window too narrow for them, nothing, and `cycle` instead: one button
    /// showing the axis in hand that moves on to the next.
    pub axes: [Rect; 3],
    pub cycle: Rect,
    pub strip: Rect,
    pub lock: Rect,
    pub ratio: Rect,
    pub close: Rect,
    /// The hairlines between the groups, as x positions.
    pub dividers: Vec<f32>,
    /// The ratio menu, while it is open.
    pub menu: Option<MenuLayout>,
}

/// A row of the ratio menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuItem {
    /// [`Aspect::PRESETS`]`[i]`.
    Preset(usize),
    /// "Custom…": the field, empty.
    Custom,
}

/// The ratio menu above the band: its card, and each choice's rectangle.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuLayout {
    pub card: Rect,
    pub rows: Vec<(MenuItem, Rect)>,
}

/// The band under `stage`: the straighten's two parts when `straight`, and
/// the menu above the ratio button when `menu`.
pub fn layout(stage: Rect, straight: bool, menu: bool) -> RulerLayout {
    let room = stage.width() - 2.0 * MARGIN;
    let aspect_w = BUTTON + INSET + RATIO_W + GROUP_GAP + BUTTON;
    let level_w = match straight {
        true => BUTTON + GROUP_GAP,
        false => 0.0,
    };
    // The strip takes what is left, up to its own width — and none at all
    // below the least it is worth drawing at. The selector gives way first:
    // its three segments fold into one button before the strip is shortened
    // past its least.
    let fixed = 2.0 * INSET + level_w + aspect_w + INSET;
    let (full_selector, strip_w) = match straight {
        true => {
            let left = room - fixed - (3.0 * SEG_W + INSET);
            if left >= STRIP_MIN {
                (true, left.min(STRIP_W))
            } else {
                let left = room - fixed - (BUTTON + INSET);
                (
                    false,
                    if left >= STRIP_MIN {
                        left.min(STRIP_W)
                    } else {
                        0.0
                    },
                )
            }
        }
        false => (false, 0.0),
    };
    let selector_w = match (straight, full_selector) {
        (false, _) => 0.0,
        (true, true) => 3.0 * SEG_W + INSET,
        (true, false) => BUTTON + INSET,
    };
    let strip_gap = if strip_w > 0.0 { INSET } else { 0.0 };
    let width = 2.0 * INSET + level_w + selector_w + strip_w + strip_gap + aspect_w;
    let center = Pos2::new(stage.center().x, stage.max.y + BAND / 2.0);
    let card = Rect::from_center_size(center, Vec2::new(width, CARD_H));
    let square =
        |x: f32| Rect::from_min_size(Pos2::new(x, card.min.y + INSET), Vec2::splat(BUTTON));
    let mut x = card.min.x + INSET;
    let mut dividers = Vec::new();
    let mut axes = [Rect::NOTHING; 3];
    let mut cycle = Rect::NOTHING;
    let (level, strip) = match straight {
        true => {
            let level = square(x);
            x += BUTTON + INSET;
            if full_selector {
                for (i, r) in axes.iter_mut().enumerate() {
                    *r = Rect::from_min_size(
                        Pos2::new(x + i as f32 * SEG_W, card.min.y + INSET),
                        Vec2::new(SEG_W, BUTTON),
                    );
                }
                x += 3.0 * SEG_W + INSET;
            } else {
                cycle = square(x);
                x += BUTTON + INSET;
            }
            let strip = match strip_w > 0.0 {
                true => {
                    let s = Rect::from_min_max(
                        Pos2::new(x, card.min.y),
                        Pos2::new(x + strip_w, card.max.y),
                    );
                    x += strip_w + INSET;
                    s
                }
                false => Rect::NOTHING,
            };
            // The level's own gap is part of the group gap.
            x -= INSET;
            dividers.push(x + GROUP_GAP / 2.0);
            x += GROUP_GAP;
            (level, strip)
        }
        false => (Rect::NOTHING, Rect::NOTHING),
    };
    let lock = square(x);
    x += BUTTON + INSET;
    let ratio = Rect::from_min_size(Pos2::new(x, card.min.y + INSET), Vec2::new(RATIO_W, BUTTON));
    x += RATIO_W;
    dividers.push(x + GROUP_GAP / 2.0);
    x += GROUP_GAP;
    let close = square(x);
    let menu = menu.then(|| menu_layout(ratio, stage));
    RulerLayout {
        card,
        level,
        axes,
        cycle,
        strip,
        lock,
        ratio,
        close,
        dividers,
        menu,
    }
}

/// The ratio menu, opening upward from the ratio button `anchor`: the
/// original and the square on rows of their own, the four ratios that have
/// a turned twin two to a row, portrait first, and "Custom…" last.
fn menu_layout(anchor: Rect, stage: Rect) -> MenuLayout {
    const ROWS: usize = 7;
    let height = ROWS as f32 * MENU_ROW + 2.0 * INSET;
    let left = (anchor.center().x - MENU_W / 2.0).clamp(
        stage.min.x + MARGIN,
        (stage.max.x - MARGIN - MENU_W).max(stage.min.x + MARGIN),
    );
    let bottom = anchor.min.y - INSET - MENU_LIFT;
    let card = Rect::from_min_max(
        Pos2::new(left, bottom - height),
        Pos2::new(left + MENU_W, bottom),
    );
    let row = |i: usize| card.min.y + INSET + i as f32 * MENU_ROW;
    let full = |i: usize| {
        Rect::from_min_size(
            Pos2::new(card.min.x + INSET, row(i)),
            Vec2::new(MENU_W - 2.0 * INSET, MENU_ROW),
        )
    };
    let half = |i: usize, col: usize| {
        Rect::from_min_size(
            Pos2::new(
                card.min.x + INSET + col as f32 * (MENU_COL + MENU_COL_GAP),
                row(i),
            ),
            Vec2::new(MENU_COL, MENU_ROW),
        )
    };
    let mut rows = vec![
        (MenuItem::Preset(0), full(0)),
        (MenuItem::Preset(1), full(1)),
    ];
    for pair in 0..4 {
        rows.push((MenuItem::Preset(2 + 2 * pair), half(2 + pair, 0)));
        rows.push((MenuItem::Preset(3 + 2 * pair), half(2 + pair, 1)));
    }
    rows.push((MenuItem::Custom, full(6)));
    MenuLayout { card, rows }
}

/// What the pointer is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulerHit {
    Strip,
    Level,
    /// A segment of the selector.
    Axis(Axis),
    /// The folded selector: on to the next axis.
    Cycle,
    Lock,
    Ratio,
    Close,
    Menu(MenuItem),
}

pub fn hit(layout: &RulerLayout, pos: Pos2) -> Option<RulerHit> {
    if let Some(menu) = &layout.menu {
        if let Some((item, _)) = menu.rows.iter().find(|(_, r)| r.contains(pos)) {
            return Some(RulerHit::Menu(*item));
        }
    }
    for (rect, axis) in layout.axes.iter().zip(Axis::ALL) {
        if rect.contains(pos) {
            return Some(RulerHit::Axis(axis));
        }
    }
    for (rect, hit) in [
        (layout.level, RulerHit::Level),
        (layout.cycle, RulerHit::Cycle),
        (layout.strip, RulerHit::Strip),
        (layout.lock, RulerHit::Lock),
        (layout.ratio, RulerHit::Ratio),
        (layout.close, RulerHit::Close),
    ] {
        if rect.contains(pos) {
            return Some(hit);
        }
    }
    // The plate between the parts is part of the card, and a press on it is
    // not a press on the picture under it.
    None
}

/// Does `pos` land anywhere on the band — its card, or the menu over it?
pub fn covers(layout: &RulerLayout, pos: Pos2) -> bool {
    layout.card.contains(pos) || layout.menu.as_ref().is_some_and(|m| m.card.contains(pos))
}

// ── The ruler ──────────────────────────────────────────────────────────────

/// A drag along the strip, from the press on.
///
/// The value under the center mark follows the strip, so a drag to the right
/// brings smaller values under it — the ticks move with the hand. `Shift`
/// counts [`slider::FINE`] of the travel, from wherever the value was when it
/// went down, exactly as the slider's `DragMap` does, so changing mode never
/// makes it jump. A drag belongs to the axis it started on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RulerDrag {
    pub axis: Axis,
    anchor_x: f32,
    anchor: f64,
    last_x: f32,
    fine: bool,
    /// The rubber band past the axis's range, in points along the strip.
    pub stretch: f32,
}

impl RulerDrag {
    pub fn press(x: f32, axis: Axis, value: f64, fine: bool) -> RulerDrag {
        RulerDrag {
            axis,
            anchor_x: x,
            anchor: value,
            last_x: x,
            fine,
            stretch: 0.0,
        }
    }

    /// The value the pointer at `x` asks for — **not clamped**: past the
    /// range it is the pull the rubber band shows.
    pub fn at(&mut self, x: f32, fine: bool) -> f64 {
        if fine != self.fine {
            let r = self.axis.range();
            self.anchor = self.raw(self.last_x).clamp(-r, r);
            self.anchor_x = self.last_x;
            self.fine = fine;
        }
        self.last_x = x;
        self.raw(x)
    }

    fn raw(&self, x: f32) -> f64 {
        let speed = if self.fine { slider::FINE } else { 1.0 };
        self.anchor - ((x - self.anchor_x) * speed / self.axis.px_per_unit()) as f64
    }
}

/// What the ruler made of the pointer this frame.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RulerAnswer {
    /// The pointer is the ruler's, and nothing under it may see it.
    pub claimed: bool,
    pub hot: Option<RulerHit>,
    pub cursor: Option<CursorIcon>,
    /// A press on one of the band's buttons the app answers — the lock and
    /// a ratio are remembered past the session, and the × puts the tool
    /// down, neither of which is this module's to do.
    pub clicked: Option<RulerHit>,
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
        clicked: None,
    };
    if let Some(mut drag) = crop.ruler {
        // Off the window the pointer has no position; the angle stays where
        // the last one put it.
        crop.axis = drag.axis;
        if let Some(pos) = pointer.pos {
            let raw = drag.at(pos.x, pointer.shift);
            let range = drag.axis.range();
            let clamped = raw.clamp(-range, range);
            crop.set_axis_value(clamped, full);
            drag.stretch =
                slider::rubber_band(((raw - clamped) * drag.axis.px_per_unit() as f64) as f32);
        }
        if pointer.released || !pointer.down {
            crop.ruler = None;
            // The second click of a double is "put it back", the idiom every
            // slider in the app already has — the value in hand, alone.
            if pointer.double {
                crop.set_axis_value(0.0, full);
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
    let mut clicked = None;
    if let (true, Some(pos)) = (pointer.pressed, pointer.pos) {
        // A press anywhere but on the menu or the button it hangs from puts
        // the menu away, the way a click off any menu does — and a press off
        // the field leaves it, as Esc does: only Enter picks what was typed.
        if !matches!(hot, Some(RulerHit::Menu(_)) | Some(RulerHit::Ratio)) {
            crop.menu = false;
        }
        if hot != Some(RulerHit::Ratio) {
            crop.field = None;
        }
        match hot {
            Some(RulerHit::Strip) => {
                crop.ruler = Some(RulerDrag::press(
                    pos.x,
                    crop.axis,
                    crop.axis_value(),
                    pointer.shift,
                ));
                crop.spring = None;
                // Two ways of turning at once is one too many.
                crop.level = None;
            }
            Some(RulerHit::Axis(axis)) => {
                crop.axis = axis;
                crop.spring = None;
            }
            Some(RulerHit::Cycle) => {
                crop.axis = crop.axis.next();
                crop.spring = None;
            }
            Some(RulerHit::Level) => {
                crop.level = match crop.level {
                    Some(_) => None,
                    None => Some(Level::default()),
                };
            }
            // The button opens the menu and closes it again; a press on it
            // while a ratio is being typed is a press in the field.
            Some(RulerHit::Ratio) if crop.field.is_none() => crop.menu = !crop.menu,
            Some(h @ (RulerHit::Lock | RulerHit::Close | RulerHit::Menu(_))) => clicked = Some(h),
            Some(RulerHit::Ratio) | None => {}
        }
    }
    let on_card = pointer.pos.is_some_and(|p| covers(layout, p));
    RulerAnswer {
        claimed: on_card,
        hot,
        cursor: match hot {
            Some(RulerHit::Strip) => Some(CursorIcon::ResizeHorizontal),
            Some(RulerHit::Ratio) if crop.field.is_some() => Some(CursorIcon::Text),
            Some(_) => Some(CursorIcon::PointingHand),
            None if on_card => Some(CursorIcon::Default),
            None => None,
        },
        clicked,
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

/// The band: the level button, the ticks, the center mark and the angle; the
/// lock, the ratio and the ×; and the ratio menu over it all when it is open.
pub fn draw_ruler(
    painter: &Painter,
    layout: &RulerLayout,
    state: &EditState,
    hot: Option<RulerHit>,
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
    // The hairlines between the groups, short of the card's edges.
    for &x in &layout.dividers {
        let x = painter.round_to_pixel_center(x);
        painter.line_segment(
            [
                Pos2::new(x, card.min.y + 14.0),
                Pos2::new(x, card.max.y - 14.0),
            ],
            Stroke::new(1.0, CARD_EDGE),
        );
    }

    // The level button: the accent box while it is armed, a wash under the
    // pointer, nothing at rest — the editbar's plate.
    let armed = crop.level.is_some();
    let lh = slider::hover_amount(
        &ctx,
        Id::new("dlv-ruler-level"),
        hot == Some(RulerHit::Level),
    );
    if layout.level.is_positive() {
        plate(painter, layout.level, armed, lh);
        let ink = if armed { ACCENT } else { TEXT };
        level_icon(
            painter,
            Rect::from_center_size(layout.level.center(), Vec2::splat(20.0)),
            ink,
        );
    }

    // The selector: a track under its three segments, the one in hand lit
    // as an armed button is — or, folded, one button with that one's glyph.
    if layout.axes[0].is_positive() {
        let track = layout.axes[0].union(layout.axes[2]);
        painter.rect_filled(
            track,
            CornerRadius::same(BUTTON_RADIUS as u8),
            Color32::from_white_alpha(8),
        );
        for (r, axis) in layout.axes.iter().zip(Axis::ALL) {
            let warm = slider::hover_amount(
                &ctx,
                Id::new(("dlv-ruler-axis", axis)),
                hot == Some(RulerHit::Axis(axis)),
            );
            let on = crop.axis == axis;
            plate(painter, *r, on, warm);
            axis_icon(
                painter,
                Rect::from_center_size(r.center(), Vec2::splat(20.0)),
                axis,
                if on { ACCENT } else { TEXT },
            );
        }
    }
    if layout.cycle.is_positive() {
        let warm = slider::hover_amount(
            &ctx,
            Id::new("dlv-ruler-cycle"),
            hot == Some(RulerHit::Cycle),
        );
        plate(painter, layout.cycle, false, warm);
        axis_icon(
            painter,
            Rect::from_center_size(layout.cycle.center(), Vec2::splat(20.0)),
            crop.axis,
            ACCENT,
        );
    }

    // The strip.
    if layout.strip.is_positive() {
        draw_strip(painter, layout, crop, hot, time);
    }

    // The lock: lit while it holds, like the level while it is armed.
    let kh = slider::hover_amount(&ctx, Id::new("dlv-crop-lock"), hot == Some(RulerHit::Lock));
    plate(painter, layout.lock, crop.locked, kh);
    lock_icon(
        painter,
        Rect::from_center_size(layout.lock.center(), Vec2::splat(20.0)),
        crop.locked,
        if crop.locked { ACCENT } else { TEXT },
    );

    // The ratio: what the lock holds, and a caret saying the menu is above;
    // a field instead while one is being typed.
    let rh = slider::hover_amount(
        &ctx,
        Id::new("dlv-crop-ratio"),
        hot == Some(RulerHit::Ratio),
    );
    match &crop.field {
        Some(text) => draw_field(painter, layout.ratio, text, time),
        None => {
            plate(painter, layout.ratio, crop.menu, rh);
            let ink = match crop.locked {
                true => TEXT,
                false => TEXT_DIM,
            };
            let caret = Pos2::new(layout.ratio.max.x - 14.0, layout.ratio.center().y);
            painter.text(
                Pos2::new(layout.ratio.min.x + 12.0, layout.ratio.center().y),
                Align2::LEFT_CENTER,
                crop.aspect.label(),
                FontId::proportional(LABEL_FONT),
                ink,
            );
            // Up, because that is where the menu opens.
            let up = if crop.menu { 1.0 } else { -1.0 };
            painter.add(egui::Shape::line(
                vec![
                    caret + Vec2::new(-3.5, -1.75 * up),
                    caret + Vec2::new(0.0, 1.75 * up),
                    caret + Vec2::new(3.5, -1.75 * up),
                ],
                Stroke::new(1.4, TEXT_DIM),
            ));
        }
    }

    // The ×.
    let ch = slider::hover_amount(
        &ctx,
        Id::new("dlv-crop-close"),
        hot == Some(RulerHit::Close),
    );
    plate(painter, layout.close, false, ch);
    let c = layout.close.center();
    for (a, b) in [
        (Vec2::new(-5.5, -5.5), Vec2::new(5.5, 5.5)),
        (Vec2::new(5.5, -5.5), Vec2::new(-5.5, 5.5)),
    ] {
        painter.line_segment([c + a, c + b], Stroke::new(1.6, TEXT));
    }

    if let Some(menu) = &layout.menu {
        draw_menu(painter, menu, crop.aspect, crop.locked, hot);
    }

    // Every button's tip, through the app's one tooltip (`ui::tooltip`) — and
    // none while the menu is open, which is already spelling the ratios out
    // where a tip would land, or for the field, which is being typed in.
    if layout.menu.is_none() {
        let tips: [(Rect, &str, Shortcut); 4] = [
            (layout.level, "level along a line", Command::Level.into()),
            (
                layout.lock,
                if crop.locked {
                    "unlock the aspect"
                } else {
                    "lock the aspect"
                },
                Command::CropLock.into(),
            ),
            (
                layout.ratio,
                "aspect ratio",
                Shortcut::Text("1–9 types one".into()),
            ),
            (
                layout.close,
                "done — apply the crop",
                Command::Confirm.into(),
            ),
        ];
        for (i, (rect, name, key)) in tips.into_iter().enumerate() {
            if rect.is_positive() && !(rect == layout.ratio && crop.field.is_some()) {
                tooltip::target(&ctx, ("crop-band", i), rect, name, key);
            }
        }
        for (r, axis) in layout.axes.iter().zip(Axis::ALL) {
            if r.is_positive() {
                tooltip::target(
                    &ctx,
                    ("crop-band-axis", axis),
                    *r,
                    axis.name(),
                    Command::StraightenAxis,
                );
            }
        }
        if layout.cycle.is_positive() {
            let name = format!("{} — next: {}", crop.axis.name(), crop.axis.next().name());
            tooltip::target(
                &ctx,
                "crop-band-cycle",
                layout.cycle,
                name,
                Command::StraightenAxis,
            );
        }
    }
}

/// The selector's glyphs, in the editbar's pen: the turn is a horizon
/// tilted under a sun; the vertical keystone a frame narrowing upward,
/// as converging verticals do; the horizontal keystone one narrowing toward
/// the right.
pub fn axis_icon(painter: &Painter, r: Rect, axis: Axis, ink: Color32) {
    let n = Nib::new(painter, r, 0.92, ink);
    match axis {
        Axis::Rotate => {
            n.line((0.0, 0.78), (1.0, 0.42));
            n.circle((0.68, 0.24), 0.11, true);
        }
        Axis::Vertical => n.poly(
            &[(0.30, 0.10), (0.70, 0.10), (0.92, 0.90), (0.08, 0.90)],
            false,
        ),
        Axis::Horizontal => n.poly(
            &[(0.10, 0.08), (0.90, 0.30), (0.90, 0.70), (0.10, 0.92)],
            false,
        ),
    }
}

/// A button's plate: the accent box while it is on, a wash under the
/// pointer, nothing at rest — the editbar's.
fn plate(painter: &Painter, r: Rect, on: bool, hover: f32) {
    let round = CornerRadius::same(BUTTON_RADIUS as u8);
    if on {
        painter.rect_filled(
            r,
            round,
            Color32::from_rgba_unmultiplied(122, 162, 247, 46 + (26.0 * hover) as u8),
        );
    } else if hover > 0.0 {
        painter.rect_filled(
            r,
            round,
            Color32::from_rgba_unmultiplied(255, 255, 255, (20.0 * hover) as u8),
        );
    }
}

/// The ticks under the fixed mark, and the angle above it.
fn draw_strip(
    painter: &Painter,
    layout: &RulerLayout,
    crop: &super::crop::CropState,
    hot: Option<RulerHit>,
    time: f64,
) {
    let ctx = painter.ctx();
    let card = layout.card;
    let strip = layout.strip;
    let dragging = crop.ruler.is_some();
    let id = Id::new("dlv-ruler-strip");
    let sh = slider::hover_amount(ctx, id, hot == Some(RulerHit::Strip) || dragging);
    let sp = slider::press_amount(ctx, id, dragging);
    let spring = crop.spring.and_then(|s| s.offset(time));
    if spring.is_some() {
        ctx.request_repaint();
    }
    let stretch = crop.ruler.map(|d| d.stretch).or(spring).unwrap_or(0.0);
    let axis = crop.axis;
    let unit = axis.px_per_unit();
    let shown = crop.axis_value() as f32 + stretch / unit;
    let cx = painter.round_to_pixel_center(strip.center().x);
    let base = card.max.y - BASELINE;
    let ticks = painter.with_clip_rect(strip);
    let reach = (axis.range() as i32).max(1);
    let (minor, major) = axis.ticks();
    // A shortened strip fades over less of itself, so its middle stays lit.
    let fade_len = FADE.min(strip.width() / 3.0);
    for v in (-reach..=reach).filter(|v| v % minor == 0) {
        let x = cx + (v as f32 - shown) * unit;
        if x < strip.min.x - 1.0 || x > strip.max.x + 1.0 {
            continue;
        }
        let edge = (x - strip.min.x).min(strip.max.x - x);
        let (len, weight) = match v {
            0 => (TICK_ZERO, 1.0),
            d if d % major == 0 => (TICK_MAJOR, 0.8),
            _ => (TICK_MINOR, 0.5),
        };
        let alpha = fade(edge / fade_len) * weight * (0.7 + 0.3 * sh);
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
        [
            Pos2::new(cx, base + 3.0),
            Pos2::new(cx, base - TICK_ZERO - 4.0),
        ],
        Stroke::new(2.0 + sp, ACCENT),
    );
    painter.text(
        Pos2::new(cx, card.min.y + 14.0),
        Align2::CENTER_CENTER,
        axis.label(crop.axis_value()),
        FontId::monospace(VALUE_FONT),
        TEXT,
    );
}

/// The ratio being typed: the field's plate, an accent rim, the text and a
/// caret that blinks the way every caret on the machine does.
fn draw_field(painter: &Painter, r: Rect, text: &str, time: f64) {
    let round = CornerRadius::same(BUTTON_RADIUS as u8);
    painter.rect_filled(r, round, FIELD_PLATE);
    painter.rect_stroke(r, round, Stroke::new(1.0, ACCENT), StrokeKind::Inside);
    let font = FontId::monospace(LABEL_FONT);
    let galley = painter.layout_no_wrap(text.to_string(), font, TEXT);
    let at = Pos2::new(r.min.x + 12.0, r.center().y - galley.size().y / 2.0);
    let end = at.x + galley.size().x;
    painter.galley(at, galley, TEXT);
    // Half a second on, half off; the frame after the next change is asked
    // for, so it blinks without the pointer moving.
    if (time * 2.0).floor() as i64 % 2 == 0 {
        let x = painter.round_to_pixel_center(end + 1.5);
        painter.line_segment(
            [
                Pos2::new(x, r.center().y - 8.0),
                Pos2::new(x, r.center().y + 8.0),
            ],
            Stroke::new(1.0, TEXT),
        );
    }
    painter
        .ctx()
        .request_repaint_after(std::time::Duration::from_millis(500));
}

/// The ratio menu: a card of rows, the ratio the lock holds lit.
fn draw_menu(
    painter: &Painter,
    menu: &MenuLayout,
    aspect: Aspect,
    locked: bool,
    hot: Option<RulerHit>,
) {
    let ctx = painter.ctx().clone();
    let round = CornerRadius::same(CARD_RADIUS as u8);
    // A soft drop under the card, a few eased rings deep, so it reads as over
    // the picture rather than printed on it.
    for i in 0..6 {
        let t = i as f32 / 6.0;
        let a = (36.0 * (1.0 - t).powi(2)) as u8;
        painter.rect_filled(
            menu.card
                .expand(1.0 + 2.0 * i as f32)
                .translate(Vec2::new(0.0, 2.0)),
            CornerRadius::same((CARD_RADIUS + 1.0 + 2.0 * i as f32) as u8),
            Color32::from_black_alpha(a / 6),
        );
    }
    // Opaque, unlike the band: the menu stands over the crop's guides, and
    // a thirds line showing through between its rows reads as a divider.
    painter.rect_filled(menu.card, round, CARD_BG.to_opaque());
    painter.rect_stroke(
        menu.card,
        round,
        Stroke::new(1.0, CARD_EDGE),
        StrokeKind::Inside,
    );
    for (item, r) in &menu.rows {
        let warm = slider::hover_amount(
            &ctx,
            Id::new(("dlv-crop-menu", *item)),
            hot == Some(RulerHit::Menu(*item)),
        );
        let (label, on) = match item {
            MenuItem::Preset(i) => {
                let a = Aspect::PRESETS.get(*i).copied().unwrap_or(Aspect::Original);
                (a.label(), locked && a == aspect)
            }
            MenuItem::Custom => {
                let custom = !Aspect::PRESETS.contains(&aspect);
                ("Custom…".to_string(), locked && custom)
            }
        };
        plate(painter, *r, on, warm);
        painter.text(
            Pos2::new(r.min.x + 12.0, r.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(LABEL_FONT),
            if on { ACCENT } else { TEXT },
        );
    }
}

/// A padlock: the body, a keyhole in it, and the shackle — down into the body
/// on both legs when it is locked, lifted clear of it on one when it is not.
/// The editbar's pen (`ui::editbar::Nib`).
pub fn lock_icon(painter: &Painter, r: Rect, locked: bool, ink: Color32) {
    let n = Nib::new(painter, r, 0.92, ink);
    n.rect((0.16, 0.46), (0.84, 0.98), false);
    n.circle((0.5, 0.70), 0.06, true);
    let top = if locked { 0.30 } else { 0.20 };
    let mut path = vec![(0.30, 0.46), (0.30, top)];
    path.extend(
        n.arc(
            (0.5, top),
            0.20,
            std::f32::consts::PI,
            2.0 * std::f32::consts::PI,
        )
        .into_iter()
        .skip(1),
    );
    path.push((0.70, if locked { 0.46 } else { top + 0.08 }));
    n.path(&path);
}

/// A spirit level: the long body, the vial's window in the middle of it, and
/// the bubble sitting dead center between its two marks. Same pen and rules
/// as the editbar's icons (`ui::editbar::icon`).
pub fn level_icon(painter: &Painter, r: Rect, ink: Color32) {
    let n = Nib::new(painter, r, 1.0, ink);
    n.rect((0.0, 0.30), (1.0, 0.70), false);
    n.line((0.36, 0.30), (0.36, 0.70));
    n.line((0.64, 0.30), (0.64, 0.70));
    n.circle((0.5, 0.5), 0.07, true);
}

// ── The level ──────────────────────────────────────────────────────────────

/// The armed level tool, and the line being drawn with it, in the
/// straightened grid — so the line stays on the picture if the view moves
/// under it, and its angle is the angle on screen (the mapping between the
/// two is a scale and a shift).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Level {
    pub line: Option<(Point, Point)>,
    /// The guided upright's first line, once one is drawn: its ends in the
    /// display grid (the picture before any of the geometry), and when it
    /// was let go of, on egui's clock.
    pub first: Option<Guide>,
}

/// A level line kept for the guided upright.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Guide {
    pub from: (f64, f64),
    pub to: (f64, f64),
    /// Drawn nearer plumb than level, on screen.
    pub plumb: bool,
    pub at: f64,
}

/// Was the screen line `from`→`to` drawn nearer plumb than level?
fn is_plumb(from: Point, to: Point) -> bool {
    (to.y - from.y).abs() > (to.x - from.x).abs()
}

/// The display-grid point under the straightened-grid point `p`, through
/// `g` on the picture whose whole grid is `full`.
fn to_display(g: Geometry, full: dlv_doc::edit::Rect, p: Point) -> (f64, f64) {
    let t = Straighten::of(g, full.width(), full.height());
    let (x, y) = t.to_display_f64((p.x - full.x0) as f64, (p.y - full.y0) as f64);
    (x + full.x0 as f64, y + full.y0 as f64)
}

/// The other way: where a display-grid point shows, through `g`.
fn to_grid(g: Geometry, full: dlv_doc::edit::Rect, (x, y): (f64, f64)) -> Point {
    let t = Straighten::of(g, full.width(), full.height());
    let (gx, gy) = t.to_straight_f64(x - full.x0 as f64, y - full.y0 as f64);
    Point::new(gx as f32 + full.x0, gy as f32 + full.y0)
}

/// What a second line `from`→`to` would make of the picture with `first`
/// kept, under the geometry `g` in hand: the guided upright's answer when
/// both lines are of one kind, `None` otherwise (and then the second line is
/// a level line of its own).
pub fn guided(
    first: &Guide,
    from: Point,
    to: Point,
    g: Geometry,
    full: dlv_doc::edit::Rect,
) -> Option<Geometry> {
    let plumb = is_plumb(from, to);
    if plumb != first.plumb {
        return None;
    }
    let shift = |(x, y): (f64, f64)| (x - full.x0 as f64, y - full.y0 as f64);
    let lines = [
        (shift(first.from), shift(first.to)),
        (
            shift(to_display(g, full, from)),
            shift(to_display(g, full, to)),
        ),
    ];
    let kind = if plumb {
        Upright::Plumb
    } else {
        Upright::Level
    };
    upright(lines, full.width() as f64, full.height() as f64, kind, g)
}

/// Is the level only waiting out the guided upright's window, and is that
/// window over at `time`?
fn guide_expired(level: &Level, time: f64) -> bool {
    level.line.is_none() && level.first.is_some_and(|f| time - f.at > GUIDE_WINDOW)
}

/// Put the level down once the guided upright's window has passed with no
/// second line. True when it did.
pub fn expire_guide(state: &mut EditState, time: f64) -> bool {
    let Some(crop) = &mut state.crop else {
        return false;
    };
    if crop.level.as_ref().is_some_and(|l| guide_expired(l, time)) {
        crop.level = None;
        return true;
    }
    false
}

/// When the guided upright's window closes, for the repaint that closes it.
pub fn guide_deadline(state: &EditState) -> Option<f64> {
    let level = state.crop.as_ref()?.level.as_ref()?;
    level
        .first
        .filter(|_| level.line.is_none())
        .map(|f| f.at + GUIDE_WINDOW)
}

/// One frame of the armed level. True while it is armed, which is the whole
/// time it owns the pointer: a press on the picture draws a line rather than
/// a crop. `time` is egui's clock, for the guided upright's window.
pub fn level_pointer(
    state: &mut EditState,
    mapping: &Mapping,
    pointer: &Pointer,
    full: dlv_doc::edit::Rect,
    time: f64,
) -> bool {
    let Some(crop) = &mut state.crop else {
        return false;
    };
    let g = crop.geometry();
    let Some(level) = &mut crop.level else {
        return false;
    };
    if guide_expired(level, time) {
        crop.level = None;
        return false;
    }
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
        let solved = level
            .first
            .as_ref()
            .and_then(|first| guided(first, from, at, g, full));
        if let Some(next) = solved {
            // Two lines of a kind: the guided upright, which puts the level
            // down.
            crop.level = None;
            crop.set_geometry(next, full);
            return true;
        }
        let turn = level_correction((at.x - from.x) as f64, (at.y - from.y) as f64);
        let second = level.first.is_some();
        // The first line is kept where it is on the picture — in the display
        // grid, under the geometry it was drawn on — for a second.
        level.line = None;
        level.first = (!second).then(|| Guide {
            from: to_display(g, full, from),
            to: to_display(g, full, at),
            plumb: is_plumb(from, at),
            at: time,
        });
        if second {
            crop.level = None;
        }
        crop.set_angle(crop.angle + turn, full);
    }
    true
}

/// The correction a line from `from` to `to` would add, for its readout.
pub fn line_correction(from: Point, to: Point) -> f64 {
    level_correction((to.x - from.x) as f64, (to.y - from.y) as f64)
}

// ── The overlay ────────────────────────────────────────────────────────────

/// Is the grid up: the ruler held, the level armed, or a key having just
/// moved the geometry?
pub fn grid_wanted(crop: &super::crop::CropState, time: f64) -> bool {
    crop.ruler.is_some()
        || crop.level.is_some()
        || crop.nudged.is_some_and(|t| time - t < NUDGE_GRID)
}

/// Over the picture, under the chrome: the grid while the geometry is being
/// adjusted, the line being drawn with the level and, for the guided upright,
/// the first line it keeps. `full` is the picture's whole grid.
pub fn draw_overlay(
    painter: &Painter,
    state: &EditState,
    mapping: &Mapping,
    full: dlv_doc::edit::Rect,
) {
    let Some(crop) = &state.crop else { return };
    let ctx = painter.ctx().clone();
    let time = ctx.input(|i| i.time);
    let on = grid_wanted(crop, time);
    if let Some(t) = crop.nudged.filter(|t| time - t < NUDGE_GRID) {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(NUDGE_GRID - (time - t)));
    }
    let t = ctx.animate_bool_with_time_and_easing(
        Id::new("dlv-straighten-grid"),
        on,
        GRID_FADE,
        easing::cubic_out,
    );
    // On the rectangle being kept: on a corrected picture the stage shows
    // all of it, blank round its edge included, and what is being lined up
    // is the crop.
    if t > 0.0 {
        let r = mapping.rect_to_screen(crop.rect).intersect(mapping.screen);
        if r.is_positive() {
            draw_grid(&painter.with_clip_rect(r), r, t);
        }
    }
    let Some(level) = &crop.level else { return };
    let g = crop.geometry();
    if let Some(first) = &level.first {
        // Kept on the picture as the picture moves: back from the display
        // grid through the geometry in hand.
        let a = mapping.to_screen(to_grid(g, full, first.from));
        let b = mapping.to_screen(to_grid(g, full, first.to));
        let fading = level.line.is_none();
        let left = (first.at + GUIDE_WINDOW - time).max(0.0);
        // The kept line fades over the last second of its window, and stays
        // on the picture: the turn it made can carry an end past the frame.
        let alpha = if fading { left.min(1.0) as f32 } else { 1.0 };
        draw_line(
            &painter.with_clip_rect(mapping.screen.expand(6.0)),
            a,
            b,
            None,
            alpha,
        );
        if fading {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(left.min(1.0 / 30.0)));
        }
    }
    if let Some((from, to)) = level.line {
        let pill = match level
            .first
            .as_ref()
            .and_then(|f| guided(f, from, to, g, full))
        {
            Some(next) => guided_label(next, level.first.is_some_and(|f| f.plumb)),
            None => label(line_correction(from, to)),
        };
        draw_line(
            painter,
            mapping.to_screen(from),
            mapping.to_screen(to),
            Some(pill),
            1.0,
        );
    }
}

/// The guided upright's readout: the turn and the keystone it solves for.
pub fn guided_label(g: Geometry, plumb: bool) -> String {
    match plumb {
        true => format!("{} · V {}", label(g.degrees), keystone_label(g.vertical)),
        false => format!("{} · H {}", label(g.degrees), keystone_label(g.horizontal)),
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
        painter.line_segment(
            [Pos2::new(xi, r.min.y), Pos2::new(xi, r.max.y)],
            line(GRID_ALPHA),
        );
    }
    for j in 1..rows {
        let yj = y(j as f32 / rows as f32);
        painter.line_segment(
            [Pos2::new(r.min.x, yj), Pos2::new(r.max.x, yj)],
            line(GRID_ALPHA),
        );
    }
    for third in [1.0 / 3.0, 2.0 / 3.0] {
        let (xt, yt) = (x(third), y(third));
        painter.line_segment(
            [Pos2::new(xt, r.min.y), Pos2::new(xt, r.max.y)],
            line(GRID_THIRDS_ALPHA),
        );
        painter.line_segment(
            [Pos2::new(r.min.x, yt), Pos2::new(r.max.x, yt)],
            line(GRID_THIRDS_ALPHA),
        );
    }
}

/// A level line: two points of white on a soft shadow, a dot at each end,
/// and — when it has one — what it would make in a pill at its middle.
fn draw_line(painter: &Painter, a: Pos2, b: Pos2, pill: Option<String>, alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let ink = |c: Color32| c.gamma_multiply(alpha);
    let shadow = ink(Color32::from_black_alpha(70));
    let drop = Vec2::new(0.0, 1.0);
    painter.line_segment([a + drop, b + drop], Stroke::new(4.0, shadow));
    for p in [a, b] {
        painter.circle_filled(p + drop, 5.5, shadow);
    }
    painter.line_segment([a, b], Stroke::new(2.0, ink(Color32::WHITE)));
    for p in [a, b] {
        painter.circle_filled(p, 4.0, ink(Color32::WHITE));
    }
    let Some(text) = pill else { return };
    if (b - a).length() < LEVEL_MIN_DRAG {
        return;
    }
    let galley = painter.layout_no_wrap(text, FontId::monospace(VALUE_FONT), Color32::WHITE);
    let size = galley.size() + Vec2::new(16.0, 8.0);
    // Above the line's middle, so the pill never sits on what is being lined up.
    let center = Pos2::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0 - size.y / 2.0 - 10.0);
    let pill = Rect::from_center_size(center, size);
    painter.rect_filled(
        pill.translate(drop),
        CornerRadius::same((size.y / 2.0) as u8),
        Color32::from_black_alpha(50),
    );
    painter.rect_filled(
        pill,
        CornerRadius::same((size.y / 2.0) as u8),
        Color32::from_rgba_unmultiplied(22, 22, 30, 225),
    );
    painter.galley(pill.center() - galley.size() / 2.0, galley, Color32::WHITE);
}

/// `,` / `.` (`Shift` for the coarse step): move the selected value in hand
/// by a step of its own ([`Axis::step`]) in the direction `sign`. False when
/// the crop tool is not in hand on something that straightens, which is
/// what lets the keys keep their frame-step meanings. `time` starts the
/// grid's moment.
pub fn nudge(
    state: &mut EditState,
    sign: f64,
    coarse: bool,
    full: dlv_doc::edit::Rect,
    time: f64,
) -> bool {
    if !state.media.has_straighten() {
        return false;
    }
    let Some(crop) = &mut state.crop else {
        return false;
    };
    crop.spring = None;
    let next = crop.axis_value() + sign * crop.axis.step(coarse);
    crop.set_axis_value(next, full);
    crop.nudged = Some(time);
    true
}

/// `/`: on to the next of the three. False when the crop tool is not in
/// hand on something that straightens.
pub fn cycle_axis(state: &mut EditState) -> bool {
    if !state.media.has_straighten() {
        return false;
    }
    let Some(crop) = &mut state.crop else {
        return false;
    };
    crop.axis = crop.axis.next();
    crop.spring = None;
    true
}

/// The frame the crop is held inside at `geometry`, for a picture whose whole
/// grid is `full` — re-exported here for the app, which asks it of whatever
/// is on screen.
pub fn frame(full: dlv_doc::edit::Rect, geometry: impl Into<Geometry>) -> dlv_doc::edit::Rect {
    frame_in(full, geometry)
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
        let l = layout(s, true, false);
        assert!(l.card.min.y >= s.max.y && l.card.max.y <= 600.0);
        assert!(l.level.height() >= 44.0 && l.strip.height() >= 44.0);
        assert_eq!(l.level.min.x - l.card.min.x, INSET);
        assert_eq!(l.level.min.y - l.card.min.y, INSET);
        assert_eq!(l.card.max.y - l.level.max.y, INSET);
        assert_eq!(CARD_RADIUS, BUTTON_RADIUS + INSET);
        assert_eq!(hit(&l, l.level.center()), Some(RulerHit::Level));
        assert_eq!(hit(&l, l.strip.center()), Some(RulerHit::Strip));
    }

    /// The whole band fits a default window with the strip at full width,
    /// left to right — level, strip, lock, ratio, × — with every button a
    /// 44 pt square inset the same on every side it shares with the card, so
    /// the corners are concentric; the × is last.
    #[test]
    fn the_band_lays_out_its_buttons_in_order() {
        // The default window, 875 wide (`layout::tests`).
        let window = Rect::from_min_size(Pos2::ZERO, Vec2::new(875.0, 600.0));
        let l = layout(stage(window), true, false);
        assert_eq!(l.strip.width(), STRIP_W);
        assert!(window.contains_rect(l.card));
        let order = [l.level, l.strip, l.lock, l.ratio, l.close];
        for pair in order.windows(2) {
            assert!(pair[0].max.x <= pair[1].min.x, "{order:?}");
        }
        for b in [l.level, l.lock, l.close] {
            assert_eq!(b.size(), Vec2::splat(44.0));
            assert_eq!(b.min.y - l.card.min.y, INSET);
            assert_eq!(l.card.max.y - b.max.y, INSET);
        }
        assert!(l.ratio.height() >= 44.0 && l.ratio.width() >= 44.0);
        assert_eq!(
            l.card.max.x - l.close.max.x,
            INSET,
            "the × is at the far right"
        );
        assert_eq!(l.dividers.len(), 2);
        for (p, want) in [
            (l.lock.center(), RulerHit::Lock),
            (l.ratio.center(), RulerHit::Ratio),
            (l.close.center(), RulerHit::Close),
        ] {
            assert_eq!(hit(&l, p), Some(want));
        }
        // On a clip there is no straighten: the aspect group and the × alone.
        let clip = layout(stage(window), false, false);
        assert!(!clip.level.is_positive() && !clip.strip.is_positive());
        assert_eq!(clip.lock.min.x - clip.card.min.x, INSET);
        assert_eq!(hit(&clip, clip.lock.center()), Some(RulerHit::Lock));
    }

    /// Narrower, the strip gives way first — shorter, then gone — and the
    /// buttons keep their size and stay on the window.
    #[test]
    fn the_band_gives_the_strip_up_first_on_a_narrow_window() {
        let at = |w: f32| {
            layout(
                stage(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 600.0))),
                true,
                false,
            )
        };
        let mid = at(480.0);
        assert!(
            mid.strip.width() >= STRIP_MIN && mid.strip.width() < STRIP_W,
            "{:?}",
            mid.strip
        );
        let narrow = at(360.0);
        assert!(!narrow.strip.is_positive(), "{:?}", narrow.strip);
        for l in [&mid, &narrow] {
            assert_eq!(l.lock.size(), Vec2::splat(44.0));
            assert_eq!(l.close.size(), Vec2::splat(44.0));
            assert!(l.card.min.x >= 0.0 && l.card.max.x <= l.card.min.x + l.card.width());
        }
        assert!(narrow.card.min.x >= MARGIN && narrow.card.max.x <= 360.0 - MARGIN);
    }

    /// The menu opens upward from the ratio button, on the stage, with every
    /// preset and "Custom…" on it at a full row's height; a press on a row is
    /// the app's to answer, a press anywhere else closes it.
    #[test]
    fn the_ratio_menu_opens_upward_with_every_ratio() {
        let window = Rect::from_min_size(Pos2::ZERO, Vec2::new(875.0, 600.0));
        let l = layout(stage(window), true, true);
        let menu = l.menu.as_ref().expect("open");
        assert!(
            menu.card.max.y < l.card.min.y && menu.card.min.y >= 0.0,
            "{:?}",
            menu.card
        );
        assert_eq!(menu.rows.len(), Aspect::PRESETS.len() + 1);
        for (item, r) in &menu.rows {
            assert!(
                r.height() >= 36.0 && menu.card.contains_rect(*r),
                "{item:?}"
            );
            assert_eq!(hit(&l, r.center()), Some(RulerHit::Menu(*item)));
        }
        assert!(covers(&l, menu.card.center()));

        let mut s = cropping();
        s.crop.as_mut().unwrap().menu = true;
        let row = menu.rows[3].1.center();
        let a = ruler_pointer(
            &mut s,
            &l,
            &pointer(row.x, row.y, true, true, false),
            full(),
            0.0,
        );
        assert_eq!(a.clicked, Some(RulerHit::Menu(MenuItem::Preset(3))));
        assert!(a.claimed);
        // The ratio button toggles it; a press on the strip puts it away.
        let r = l.ratio.center();
        ruler_pointer(
            &mut s,
            &l,
            &pointer(r.x, r.y, true, true, false),
            full(),
            0.0,
        );
        assert!(!s.crop.as_ref().unwrap().menu);
        ruler_pointer(
            &mut s,
            &l,
            &pointer(r.x, r.y, true, true, false),
            full(),
            0.0,
        );
        assert!(s.crop.as_ref().unwrap().menu);
        let st = l.strip.center();
        ruler_pointer(
            &mut s,
            &l,
            &pointer(st.x, st.y, true, true, false),
            full(),
            0.0,
        );
        assert!(!s.crop.as_ref().unwrap().menu);
        ruler_pointer(
            &mut s,
            &l,
            &pointer(st.x, st.y, false, false, true),
            full(),
            0.0,
        );
        // The lock and the × are the app's to answer.
        let k = l.lock.center();
        let a = ruler_pointer(
            &mut s,
            &l,
            &pointer(k.x, k.y, true, true, false),
            full(),
            1.0,
        );
        assert_eq!(a.clicked, Some(RulerHit::Lock));
    }

    /// Dragging the strip right brings smaller angles under the mark, at a
    /// tenth of a degree; `Shift` counts a fifth; past 45° it stretches and
    /// stops; a double-click is level again.
    #[test]
    fn the_ruler_turns_the_picture_and_stops_at_45() {
        let mut s = cropping();
        let l = layout(stage(area()), true, false);
        let y = l.strip.center().y;
        let x0 = l.strip.center().x;
        let a = ruler_pointer(&mut s, &l, &pointer(x0, y, true, true, false), full(), 0.0);
        assert!(a.claimed && s.crop.as_ref().unwrap().ruler.is_some());
        ruler_pointer(
            &mut s,
            &l,
            &pointer(x0 + 7.0 * 3.0, y, false, true, false),
            full(),
            0.0,
        );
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
        ruler_pointer(
            &mut s,
            &l,
            &pointer(x0 + 2000.0, y, false, true, false),
            full(),
            0.0,
        );
        let c = s.crop.as_ref().unwrap();
        assert_eq!(c.angle, -45.0);
        assert!(c.ruler.unwrap().stretch < 0.0);
        ruler_pointer(
            &mut s,
            &l,
            &pointer(x0 + 2000.0, y, false, false, true),
            full(),
            1.0,
        );
        let c = s.crop.as_ref().unwrap();
        assert!(
            c.ruler.is_none() && c.spring.is_some(),
            "let go, it springs back"
        );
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
        let l = layout(stage(area()), true, false);
        ruler_pointer(
            &mut s,
            &l,
            &pointer(l.level.center().x, l.level.center().y, true, true, false),
            full(),
            0.0,
        );
        assert!(s.crop.as_ref().unwrap().level.is_some());
        s.crop.as_mut().unwrap().set_angle(3.0, full());
        let frame3 = frame(full(), 3.0);
        let m = Mapping {
            screen: Rect::from_min_size(Pos2::ZERO, Vec2::new(frame3.width(), frame3.height())),
            content: frame3,
        };
        // A click is not a line.
        assert!(level_pointer(
            &mut s,
            &m,
            &pointer(100.0, 100.0, true, true, false),
            full(),
            0.0
        ));
        assert!(level_pointer(
            &mut s,
            &m,
            &pointer(103.0, 100.0, false, false, true),
            full(),
            0.0
        ));
        assert!(s.crop.as_ref().unwrap().level.is_some());
        assert_eq!(s.crop.as_ref().unwrap().angle, 3.0);
        // A line falling 5 in 100: −2.9°, on top of the 3° already there.
        level_pointer(
            &mut s,
            &m,
            &pointer(100.0, 100.0, true, true, false),
            full(),
            0.0,
        );
        level_pointer(
            &mut s,
            &m,
            &pointer(150.0, 102.5, false, true, false),
            full(),
            0.0,
        );
        level_pointer(
            &mut s,
            &m,
            &pointer(200.0, 105.0, false, false, true),
            full(),
            1.0,
        );
        let c = s.crop.as_ref().unwrap();
        assert_eq!(c.angle, 0.1);
        // Armed a while longer for the guided upright's second line, which
        // does not come: past the window it puts itself down.
        assert!(c.level.is_some_and(|l| l.first.is_some()));
        assert!(!expire_guide(&mut s, 1.0 + GUIDE_WINDOW - 0.1));
        assert!(expire_guide(&mut s, 1.0 + GUIDE_WINDOW + 0.1));
        assert!(
            s.crop.as_ref().unwrap().level.is_none(),
            "one line, then it puts itself down"
        );
        // Armed again, then Esc: the level goes, the crop stays.
        s.crop.as_mut().unwrap().level = Some(Level::default());
        assert!(s.cancel());
        assert!(s.crop.is_some() && s.crop.as_ref().unwrap().level.is_none());
    }

    /// Leaving the crop tool lands the angle and the rectangle as one undo
    /// step; Esc drops both.
    #[test]
    fn the_angle_is_applied_with_the_crop_and_canceled_with_it() {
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
        assert!(nudge(&mut s, 1.0, false, full(), 0.0));
        assert!(nudge(&mut s, 1.0, true, full(), 0.0));
        assert_eq!(s.crop.as_ref().unwrap().angle, 1.1);
        assert!(nudge(&mut s, -1.0, false, full(), 0.0));
        assert_eq!(s.crop.as_ref().unwrap().angle, 1.0);
        // The grid comes up for a moment after a key.
        assert!(grid_wanted(s.crop.as_ref().unwrap(), 0.5));
        assert!(!grid_wanted(s.crop.as_ref().unwrap(), 2.0));
        // `/` moves the keys on to the vertical keystone, a whole step at a
        // time and ten with Shift; the angle stays.
        assert!(cycle_axis(&mut s));
        assert!(nudge(&mut s, 1.0, false, full(), 0.0));
        assert!(nudge(&mut s, 1.0, true, full(), 0.0));
        let c = s.crop.as_ref().unwrap();
        assert_eq!((c.angle, c.vertical, c.horizontal), (1.0, 11.0, 0.0));
        assert!(cycle_axis(&mut s));
        assert!(nudge(&mut s, -1.0, true, full(), 0.0));
        assert_eq!(s.crop.as_ref().unwrap().horizontal, -10.0);
        assert!(cycle_axis(&mut s));
        assert_eq!(s.crop.as_ref().unwrap().axis, Axis::Rotate, "round again");
        s.crop = None;
        assert!(!nudge(&mut s, 1.0, false, full(), 0.0));
        assert!(!cycle_axis(&mut s));
        let mut clip = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        clip.crop = Some(CropState::start(None, full(), 0.0));
        assert!(!nudge(&mut clip, 1.0, false, full(), 0.0));
        assert!(!cycle_axis(&mut clip));
    }

    /// A live crop the turn takes a corner from shrinks about its own
    /// center, at its own aspect, until the turned picture covers it — never
    /// reaching a corner the turn left blank — and one it still covers stays
    /// put; an untouched one is the frame at every angle.
    #[test]
    fn a_live_crop_stays_on_the_turned_picture() {
        let mut s = cropping();
        let c = s.crop.as_mut().unwrap();
        c.set_angle(20.0, full());
        assert_eq!(c.rect, frame(full(), 20.0), "nothing cropped is the frame");
        c.rect = DocRect {
            x0: 300.0,
            y0: 200.0,
            x1: 600.0,
            y1: 400.0,
        };
        c.set_angle(25.0, full());
        let r = c.rect;
        let b = crate::edit::crop::Bounds::of(full(), 25.0);
        assert!(b.holds(r), "{r:?}");
        assert!(
            (r.center().x - 450.0).abs() < 0.01 && (r.center().y - 300.0).abs() < 0.01,
            "{r:?}"
        );
        assert!(
            (r.width() / r.height() - 1.5).abs() < 1e-3 && r.width() < 300.0,
            "{r:?}"
        );
        let kept = r;
        c.set_angle(24.0, full());
        assert_eq!(c.rect, kept, "a gentler turn still covers it");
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
        let steps: Vec<f32> = (0..16)
            .map(|i| fade((i + 1) as f32 / 16.0) - fade(i as f32 / 16.0))
            .collect();
        assert!(steps.iter().all(|s| *s >= 0.0));
        assert!(
            steps[0] < steps[7] / 4.0 && steps[15] < steps[7] / 4.0,
            "flat at both ends"
        );
    }

    /// The selector sits between the level and the strip, three full-size
    /// segments in rotate–vertical–horizontal order, each answering for its
    /// axis. Narrower, it folds to one button before the strip shortens past
    /// its least, and the strip goes after it.
    #[test]
    fn the_selector_folds_before_the_ruler_goes() {
        let at = |w: f32| {
            layout(
                stage(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 600.0))),
                true,
                false,
            )
        };
        let wide = at(900.0);
        assert_eq!(wide.strip.width(), STRIP_W);
        assert!(!wide.cycle.is_positive());
        let order = [
            wide.level,
            wide.axes[0],
            wide.axes[1],
            wide.axes[2],
            wide.strip,
            wide.lock,
        ];
        for pair in order.windows(2) {
            assert!(pair[0].max.x <= pair[1].min.x, "{order:?}");
        }
        for (r, axis) in wide.axes.iter().zip(Axis::ALL) {
            assert!(r.width() >= 44.0 && r.height() >= 44.0);
            assert_eq!(r.min.y - wide.card.min.y, INSET);
            assert_eq!(hit(&wide, r.center()), Some(RulerHit::Axis(axis)));
        }
        let mid = at(600.0);
        assert!(
            mid.axes[0].is_positive() && mid.strip.width() >= STRIP_MIN,
            "{mid:?}"
        );
        let narrow = at(480.0);
        assert!(
            !narrow.axes[0].is_positive() && narrow.cycle.is_positive(),
            "{narrow:?}"
        );
        assert!(narrow.strip.width() >= STRIP_MIN, "{narrow:?}");
        assert_eq!(hit(&narrow, narrow.cycle.center()), Some(RulerHit::Cycle));
        let tight = at(360.0);
        assert!(
            tight.cycle.is_positive() && !tight.strip.is_positive(),
            "{tight:?}"
        );
        assert!(tight.card.min.x >= MARGIN && tight.card.max.x <= 360.0 - MARGIN);
        for l in [&wide, &mid, &narrow, &tight] {
            assert!(l.card.min.x >= 0.0);
            for b in [l.level, l.lock, l.close] {
                assert_eq!(b.size(), Vec2::splat(44.0));
            }
        }
        // A clip has none of it.
        let clip = layout(stage(area()), false, false);
        assert!(!clip.axes[0].is_positive() && !clip.cycle.is_positive());
    }

    /// A press on a segment picks its axis; the folded button moves on; the
    /// strip then drags the keystone at 3 pt a step, stops at ±100 with the
    /// band showing the pull, and a double-click puts that keystone — and
    /// only it — back to zero.
    #[test]
    fn the_ruler_drags_the_selected_keystone() {
        let mut s = cropping();
        let l = layout(stage(area()), true, false);
        let v = l.axes[1].center();
        ruler_pointer(
            &mut s,
            &l,
            &pointer(v.x, v.y, true, true, false),
            full(),
            0.0,
        );
        ruler_pointer(
            &mut s,
            &l,
            &pointer(v.x, v.y, false, false, true),
            full(),
            0.0,
        );
        assert_eq!(s.crop.as_ref().unwrap().axis, Axis::Vertical);
        s.crop.as_mut().unwrap().set_angle(2.0, full());
        let (x0, y) = (l.strip.center().x, l.strip.center().y);
        ruler_pointer(&mut s, &l, &pointer(x0, y, true, true, false), full(), 0.0);
        ruler_pointer(
            &mut s,
            &l,
            &pointer(x0 - 3.0 * 12.0, y, false, true, false),
            full(),
            0.0,
        );
        let c = s.crop.as_ref().unwrap();
        assert_eq!((c.angle, c.vertical, c.horizontal), (2.0, 12.0, 0.0));
        // The rectangle is the frame all three leave.
        assert_eq!(c.rect, frame(full(), c.geometry()));
        ruler_pointer(
            &mut s,
            &l,
            &pointer(x0 - 3000.0, y, false, true, false),
            full(),
            0.0,
        );
        let c = s.crop.as_ref().unwrap();
        assert_eq!(c.vertical, 100.0);
        assert!(c.ruler.unwrap().stretch > 0.0);
        ruler_pointer(
            &mut s,
            &l,
            &pointer(x0 - 3000.0, y, false, false, true),
            full(),
            1.0,
        );
        ruler_pointer(&mut s, &l, &pointer(x0, y, true, true, false), full(), 2.0);
        let double = Pointer {
            double: true,
            ..pointer(x0, y, false, false, true)
        };
        ruler_pointer(&mut s, &l, &double, full(), 2.0);
        let c = s.crop.as_ref().unwrap();
        assert_eq!(
            (c.angle, c.vertical),
            (2.0, 0.0),
            "only the keystone went back"
        );
        assert_eq!(s.doc.keystone_v, 0.0, "nothing reached the document yet");

        // Folded, the one button moves on.
        let narrow = layout(
            stage(Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, 600.0))),
            true,
            false,
        );
        let b = narrow.cycle.center();
        ruler_pointer(
            &mut s,
            &narrow,
            &pointer(b.x, b.y, true, true, false),
            full(),
            3.0,
        );
        assert_eq!(s.crop.as_ref().unwrap().axis, Axis::Horizontal);
        assert_eq!(keystone_label(12.0), "+12");
        assert_eq!(keystone_label(-7.0), "-7");
        assert_eq!(keystone_label(0.0), "0");
    }

    /// The guided upright: two lines drawn along two verticals of a picture
    /// taken with a tilt and a lean — the first on the picture as it is, the
    /// second on the picture the first one turned — solve the turn and the
    /// vertical keystone it was taken with, as one value in hand, and put
    /// the level down. Applying the crop lands all of it as one undo step.
    #[test]
    fn two_level_lines_stand_the_verticals_up() {
        let mut s = cropping();
        s.crop.as_mut().unwrap().level = Some(Level::default());
        let truth = Geometry {
            degrees: 2.0,
            vertical: 22.0,
            horizontal: 0.0,
        };
        let taken = Straighten::of(truth, 600.0, 400.0);
        // Two verticals of the scene, where they are in the photo.
        let photo = |x: f64, y: f64| taken.to_display_f64(x, y);
        let lines = [
            (photo(150.0, 80.0), photo(150.0, 330.0)),
            (photo(470.0, 70.0), photo(470.0, 340.0)),
        ];
        let draw = |s: &mut EditState, line: ((f64, f64), (f64, f64)), time: f64| {
            // On the picture as it is shown now: through the geometry in hand,
            // on a stage that is the frame at one point to the pixel.
            let g = s.crop.as_ref().unwrap().geometry();
            let shown = Straighten::of(g, 600.0, 400.0);
            let f = frame(full(), g);
            let m = Mapping {
                screen: Rect::from_min_size(
                    Pos2::new(-f.x0, -f.y0),
                    Vec2::new(f.width(), f.height()),
                ),
                content: f,
            };
            let at = |(x, y): (f64, f64)| {
                let p = shown.to_straight_f64(x, y);
                m.to_screen(Point::new(p.0 as f32, p.1 as f32))
            };
            let (a, b) = (at(line.0), at(line.1));
            level_pointer(s, &m, &pointer(a.x, a.y, true, true, false), full(), time);
            level_pointer(s, &m, &pointer(b.x, b.y, false, true, false), full(), time);
            level_pointer(s, &m, &pointer(b.x, b.y, false, false, true), full(), time);
        };
        draw(&mut s, lines[0], 1.0);
        let c = s.crop.as_ref().unwrap();
        assert!(
            c.angle != 0.0 && c.vertical == 0.0,
            "one line is a turn: {:?}",
            c.geometry()
        );
        assert!(
            c.level.is_some_and(|l| l.first.is_some()),
            "and it waits for a second"
        );
        draw(&mut s, lines[1], 3.0);
        let c = s.crop.as_ref().unwrap();
        assert_eq!(c.geometry(), truth);
        assert!(c.level.is_none());
        let bounds = frame(full(), truth);
        assert!(crate::edit::crop::apply(&mut s, bounds));
        assert_eq!(s.doc.geometry(), truth);
        assert!(s.undo());
        assert_eq!(s.doc.geometry(), Geometry::default());

        // A second line of the other kind is a level line of its own.
        let mut s = cropping();
        s.crop.as_mut().unwrap().level = Some(Level::default());
        draw(&mut s, lines[0], 0.0);
        let after_one = s.crop.as_ref().unwrap().angle;
        draw(&mut s, ((100.0, 200.0), (500.0, 210.0)), 1.0);
        let c = s.crop.as_ref().unwrap();
        assert_eq!(c.vertical, 0.0);
        assert!(c.angle != after_one && c.level.is_none());
        assert_eq!(guided_label(truth, true), "+2.0° · V +22");
    }
}
