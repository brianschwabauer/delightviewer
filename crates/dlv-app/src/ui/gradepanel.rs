//! The grade panel (§5 `g`, §6 M4), in delightvideo's panel style: a docked
//! sidebar or a floating window, a 32 pt header that names it ("grade", or
//! "develop" on a RAW's sensor data) and marks it "edited", and under it a
//! list of folding sections of slider rows that scrolls when it is taller
//! than the panel.
//!
//! **What it shows is data.** [`TOP`] is the custom blocks over the
//! sections — the histogram (`ui::histogram`) — and [`SECTIONS`] the
//! sections, each a title and its [`Block`]s: a slider named by its row in
//! `edit::grade::SLIDERS`, one of the colour mixer's three rows for the band
//! its chips have selected, the chips themselves, or a custom block of a
//! fixed height whose painting is [`Panel::paint_custom`]'s. A section folds
//! from its header and the fold is remembered (`layout.json`). A slider the
//! document does not have — a clip's vignette — is not shown, and a section
//! left with nothing in it is not shown either; the histogram, the mixer and
//! the detail pair are a still's alone.
//!
//! **What it knows about the picture** comes in from the app every frame
//! ([`Source`]): a developed RAW's camera data, which makes the header say
//! "develop" and the temperature read in Kelvin; the detail pair's range,
//! which is the source's; the last histogram; and two switches that are the
//! app's rather than the document's — the clipping warnings and the
//! white-balance pipette. What the panel cannot do itself (toggle those two)
//! it asks for ([`Panel::take_requests`]).
//!
//! **Five buttons.** The header's right end closes the panel (`×`, what `g`
//! does), beside it puts the grade and the finish back to neutral in one
//! undo step (the crop and the turn stay), and beside that compares — held,
//! the picture without the look; clicked, the same until it is clicked again
//! ([`Compare`]). The colour section's header carries the pipette; a click
//! on the histogram, or on either of its corner marks, turns the clipping
//! warnings on or off. Every one of them, the section headers and the
//! mixer's chips have a tip (`ui::tooltip`).
//!
//! **Where it is** is [`crate::layout`]'s: docked on the left or the right,
//! where it takes its width away from the picture (`App::frame` lays the
//! stage out beside it), or floating over the stage, anchored to its nearest
//! corner. The header moves it: past the drag threshold the panel lifts, the
//! drop places show (an eased glow at a stage edge it would dock to, the
//! outline of where it would float), and the drop settles it into place.
//! `Esc` puts it back. A docked panel's inner edge resizes the sidebar (a
//! double-click puts the width back); a floating one resizes from its
//! bottom-right grip.
//!
//! **The pointer is the panel's own.** Like the rest of this app's chrome it
//! is hit-tested by hand off the frame's raw pointer rather than through
//! `ui.interact`, and it runs before every other layer (`App::frame`): over
//! the panel nothing under it sees a press, a drag or the wheel, and a press
//! that begins on the panel is the panel's until the button comes up —
//! wherever the pointer goes. A drag that began on the picture is the
//! picture's, even when it crosses the panel.
//!
//! Keys (the router's, `Context::Grade`): `↑`/`↓` walk the rows the panel
//! shows — the mixer's row of chips is one of them — and `PgUp`/`PgDn` its
//! sections (in the last section `PgDn` is the last row, in the first `PgUp`
//! the first, and neither wraps), `Home`/`End` its ends, scrolling to keep
//! the focus in view.
//! `←`/`→` step the focused row (`Shift` a fifth of a step, `Ctrl` five), or
//! on the chips pick the colour beside. `0`, `Backspace` or `Delete` put the
//! focused row back (on the chips, the band), and a second `0` straight after
//! the first the whole look. `Enter` types a number into the focused row,
//! as a click on its number does — on a developed RAW's temperature, a
//! number from 1000 up is a colour temperature in Kelvin. `\` held shows
//! the picture without the look, and tapped keeps it so (`App::comparing`).
//! Not Space: a keyboard remapper that makes Space a layer key never sends a
//! held one, and Space stays what it is everywhere else.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dlv_doc::grade::{Finish, GradeParams, Histogram};
use dlv_doc::rawdev::{self, RawImage};
use egui::emath::easing;
use egui::{
    Align2, Color32, CursorIcon, FontId, Id, LayerId, Mesh, Order, Painter, Pos2, Rect, Shape,
    Stroke, StrokeKind, Vec2,
};

use crate::edit::grade::{self, sliders, Look, Slider};
use crate::edit::{EditState, Media};
use crate::layout::{self, Floating, Layout, Place, Side, Target};

use crate::command::Command;

use super::slider::{self, DragMap, Spring};
use super::tooltip::{self, Shortcut};
use super::{ACCENT, CARD_BG, CARD_EDGE, TEXT, TEXT_DIM};

/// The panel's header, and the inset between the panel's edge and what
/// hugs it.
pub const HEADER: f32 = 32.0;
const INSET: f32 = 6.0;
/// The header's hover fill, and the floating window's corners: concentric
/// with it, [`INSET`] outside it.
const CONTROL_RADIUS: f32 = 8.0;
const WINDOW_RADIUS: f32 = CONTROL_RADIUS + INSET;
/// The rows' inset from the panel's edges.
const PAD_X: f32 = 16.0;
/// A section's header, the room after its last row, and the content's
/// padding at its top and bottom.
const SECTION_HEAD: f32 = 30.0;
const SECTION_GAP: f32 = 6.0;
const CONTENT_TOP: f32 = 2.0;
const CONTENT_BOTTOM: f32 = 10.0;
const TITLE_INDENT: f32 = 10.0;
const TITLE_SIZE: f32 = 13.0;
const SECTION_SIZE: f32 = 12.0;
/// How far a lifted panel's shadow reaches.
const SHADOW: f32 = 16.0;
/// The floating window's resize grip.
const GRIP: f32 = 16.0;
/// How dim a docked panel stays in its place while it is being moved.
const LIFTED: f32 = 0.35;
/// How long a dropped panel takes to settle into its place.
const SETTLE_S: f32 = 0.18;
/// How far a press on the header travels before it is a move (egui's
/// click distance).
const DRAG_THRESHOLD: f32 = 6.0;
/// Half the sidebar's resize edge: it straddles the line.
const EDGE_GRAB: f32 = 4.0;
/// The lifted chip that follows the pointer while a docked panel moves.
const CHIP: Vec2 = Vec2::new(112.0, 36.0);
/// The fades at the scroll's ends: how tall, and how many stops of an eased
/// curve they are sampled at.
const FADE: f32 = 18.0;
const FADE_STOPS: usize = 14;
/// The histogram, and its block: the graph and the air under it. It spans
/// the panel's inner width — [`INSET`] from the panel's sides, as the header
/// is — so its corners are the header's, concentric with a floating
/// window's.
const HISTOGRAM_H: f32 = 96.0;
const HISTOGRAM_BLOCK: f32 = HISTOGRAM_H + 8.0;
/// A colour chip's target (the least touch target, both ways), the chip as
/// drawn, and the air above and below the row of them. Eight to a row when
/// eight fit, two rows of four when they do not.
const CHIP_CELL: f32 = 36.0;
const CHIP_R: f32 = 9.0;
const CHIPS_PAD: f32 = 4.0;
/// The header's buttons and the colour section's pipette: square, a hair
/// inside the line they sit on, with corners concentric with its wash.
const BUTTON: f32 = HEADER - 4.0;
const BUTTON_RADIUS: f32 = CONTROL_RADIUS - 2.0;
/// The least target a button answers to, whatever it is drawn at — and so
/// the pitch of the header's three, whose targets meet without overlapping.
const BUTTON_HIT: f32 = 36.0;
/// How soon a second `0` has to follow the first to reset the whole look.
const RESET_TWICE: Duration = Duration::from_millis(600);
/// A compare let go of sooner than this (seconds) was a tap, and stays on.
pub const COMPARE_TAP: f64 = 0.25;
/// The section whose header carries the pipette.
const PIPETTE_SECTION: &str = "colour";

/// The panel's ground: the overlays' card colour, opaque — a sidebar is
/// beside the picture, not over it.
const PANEL_BG: Color32 = Color32::from_rgb(22, 22, 30);
/// Washes over a flat control: hovered, and pressed.
const HOVER: Color32 = Color32::from_rgba_premultiplied(18, 18, 18, 18);
const PRESSED: Color32 = Color32::from_rgba_premultiplied(30, 30, 30, 30);

// ── What the panel shows ───────────────────────────────────────────────────

/// One thing in the panel's list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Block {
    /// A slider, by its label in `SLIDERS`.
    Slider(&'static str),
    /// The colour mixer's `k`th row (hue, saturation, luminance) of whichever
    /// band its chips have selected.
    Mix(usize),
    /// The mixer's eight colour chips.
    Chips,
    /// Something that is not a slider (the histogram), a fixed height tall,
    /// painted by [`Panel::paint_custom`] under its `id`.
    Custom { id: &'static str, height: f32 },
}

pub struct Section {
    /// Shown in its header, and what its fold is remembered by.
    pub title: &'static str,
    pub blocks: &'static [Block],
}

/// Custom blocks over the sections, never folded.
pub const TOP: &[Block] = &[Block::Custom {
    id: "histogram",
    height: HISTOGRAM_BLOCK,
}];

/// The sections, in the order the eye works through a grade: the light,
/// then the colour, the colour by colour, then what is done to the finished
/// picture — its detail, and its effects.
pub const SECTIONS: &[Section] = &[
    Section {
        title: "light",
        blocks: &[
            Block::Slider("exposure"),
            Block::Slider("contrast"),
            Block::Slider("highlights"),
            Block::Slider("shadows"),
        ],
    },
    Section {
        title: "colour",
        blocks: &[
            Block::Slider("temperature"),
            Block::Slider("tint"),
            Block::Slider("vibrance"),
            Block::Slider("saturation"),
        ],
    },
    // The mixer, the detail pair and the effects are a still's finish alone
    // (`grade::sliders`): on a clip the sections have nothing in them, and
    // go.
    Section {
        title: "colour mixer",
        blocks: &[Block::Chips, Block::Mix(0), Block::Mix(1), Block::Mix(2)],
    },
    Section {
        title: "detail",
        blocks: &[Block::Slider("sharpen"), Block::Slider("noise")],
    },
    Section {
        title: "effects",
        blocks: &[Block::Slider("pop"), Block::Slider("vignette")],
    },
];

/// The row in `SLIDERS` a block names, if this document has it.
fn slider_row(block: &Block, media: Media) -> Option<usize> {
    let Block::Slider(id) = block else {
        return None;
    };
    sliders(media).iter().position(|s| s.label == *id)
}

/// What decides the list's shape, besides the folds: the document, the
/// mixer's band, and whether the chips fit on one row.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Show {
    media: Media,
    band: usize,
    wide: bool,
}

/// A place the keyboard's focus can be: a slider, or the mixer's row of
/// chips.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stop {
    Row(usize),
    Chips,
}

/// One line of the laid-out list.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Item {
    Custom(&'static str),
    Chips,
    /// A section's header, by its index in [`SECTIONS`].
    Head(usize),
    /// A slider, by its row (`grade::slider`).
    Row(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Placed {
    item: Item,
    /// From the top of the content.
    top: f32,
    h: f32,
}

fn chips_height(wide: bool) -> f32 {
    let rows = if wide { 1.0 } else { 2.0 };
    2.0 * CHIPS_PAD + rows * CHIP_CELL
}

/// Do all eight chips fit on one row of content this wide?
fn chips_wide(content_w: f32) -> bool {
    content_w >= 8.0 * CHIP_CELL
}

/// A block as this document shows it, and its height — `None` when it does
/// not. Everything that is not a plain slider is a still's alone.
fn block_item(block: &Block, show: &Show) -> Option<(Item, f32)> {
    let still = show.media == Media::Still;
    match block {
        Block::Slider(_) => slider_row(block, show.media).map(|r| (Item::Row(r), slider::ROW)),
        Block::Mix(k) => still.then(|| (Item::Row(grade::mix_row(show.band, *k)), slider::ROW)),
        Block::Chips => still.then(|| (Item::Chips, chips_height(show.wide))),
        Block::Custom { id, height } => still.then_some((Item::Custom(id), *height)),
    }
}

/// The list as this document shows it, folds and all.
fn items(show: &Show, layout: &Layout) -> Vec<Placed> {
    let mut out = Vec::new();
    let mut y = CONTENT_TOP;
    let mut push = |item: Item, h: f32, y: &mut f32| {
        out.push(Placed { item, top: *y, h });
        *y += h;
    };
    for block in TOP {
        if let Some((item, h)) = block_item(block, show) {
            push(item, h, &mut y);
        }
    }
    for (si, section) in SECTIONS.iter().enumerate() {
        if !section.blocks.iter().any(|b| block_item(b, show).is_some()) {
            continue;
        }
        push(Item::Head(si), SECTION_HEAD, &mut y);
        if layout.is_collapsed(section.title) {
            continue;
        }
        for block in section.blocks {
            if let Some((item, h)) = block_item(block, show) {
                push(item, h, &mut y);
            }
        }
        y += SECTION_GAP;
    }
    out
}

fn content_height(items: &[Placed]) -> f32 {
    items.last().map_or(0.0, |p| p.top + p.h) + CONTENT_BOTTOM
}

/// The panel's height when nothing limits it: its content, its header and
/// the inset round both.
fn fit_height(items: &[Placed]) -> f32 {
    INSET + HEADER + content_height(items) + INSET
}

fn stop_of(item: Item) -> Option<Stop> {
    match item {
        Item::Row(r) => Some(Stop::Row(r)),
        Item::Chips => Some(Stop::Chips),
        _ => None,
    }
}

/// Every stop this document shows, in the panel's order, folded or not,
/// with the section each is in.
fn full_order(show: &Show) -> Vec<(usize, Stop)> {
    SECTIONS
        .iter()
        .enumerate()
        .flat_map(|(si, s)| s.blocks.iter().map(move |b| (si, b)))
        .filter_map(|(si, b)| Some((si, stop_of(block_item(b, show)?.0)?)))
        .collect()
}

/// The stops the arrow keys walk: the ones on show, in the panel's order.
fn focus_order(show: &Show, layout: &Layout) -> Vec<Stop> {
    items(show, layout)
        .iter()
        .filter_map(|p| stop_of(p.item))
        .collect()
}

/// The chips' targets in their block at `r`, in band order.
fn chip_cells(r: Rect, wide: bool) -> [Rect; 8] {
    let per_row = if wide { 8 } else { 4 };
    let w = r.width() / per_row as f32;
    std::array::from_fn(|i| {
        let (col, line) = (i % per_row, i / per_row);
        Rect::from_min_size(
            Pos2::new(
                r.min.x + col as f32 * w,
                r.min.y + CHIPS_PAD + line as f32 * CHIP_CELL,
            ),
            Vec2::new(w, CHIP_CELL),
        )
    })
}

/// A chip's colour: its band's centre on the colour wheel a picker draws
/// (`dlv_doc::grade::BAND_HUES` is the same centres in OKLab), as a fairly
/// saturated swatch.
fn chip_color(band: usize) -> Color32 {
    const HUES: [f32; 8] = [0.0, 30.0, 60.0, 120.0, 180.0, 240.0, 280.0, 320.0];
    let h = HUES[band.min(7)] / 60.0;
    let (s, l) = (0.72, 0.56);
    let c = (1.0 - (2.0 * l - 1.0_f32).abs()) * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let u8_of = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(u8_of(r), u8_of(g), u8_of(b))
}

/// A RAW's colour temperature as the readout says it: to the nearest 50 K,
/// which is finer than the eye can tell two white balances apart.
pub fn kelvin_text(k: f32) -> Option<String> {
    (k.is_finite() && k > 0.0).then(|| format!("{} K", ((k / 50.0).round() * 50.0) as i64))
}

/// A number typed into the temperature. On a developed RAW (`to_slider`, the
/// Kelvin-to-slider map at the current tint) one from 1000 up is a colour
/// temperature; anything smaller, and anything typed on another source, is
/// the slider's own value.
pub fn typed_temperature(v: f64, to_slider: Option<&dyn Fn(f32) -> f32>) -> f64 {
    match to_slider {
        Some(f) if v >= 1000.0 => f(v as f32) as f64,
        _ => v,
    }
}

/// What the panel knows about the picture, restated by the app every frame.
#[derive(Clone)]
pub struct Source {
    /// The camera data of a developed RAW.
    pub raw: Option<Arc<RawImage>>,
    /// The detail pair's range on this source (`dlv_doc::grade::detail_range`).
    pub detail: (f64, f64),
    pub histogram: Option<Arc<Histogram>>,
    /// Is the picture showing its clipping warnings?
    pub clipping: bool,
    /// Is the white-balance pipette armed?
    pub picking: bool,
}

impl Default for Source {
    fn default() -> Source {
        Source {
            raw: None,
            detail: dlv_doc::grade::SRGB_DETAIL_RANGE,
            histogram: None,
            clipping: false,
            picking: false,
        }
    }
}

/// What a click on the panel asked of the app, which owns the answer.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Requests {
    /// Turn the clipping warnings on or off.
    pub clipping: bool,
    /// Arm (or disarm) the white-balance pipette.
    pub pick: bool,
    /// Close the panel.
    pub close: bool,
}

// ── Where it is ────────────────────────────────────────────────────────────

/// The panel's parts this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Geometry {
    rect: Rect,
    header: Rect,
    /// The scrolled list's viewport.
    body: Rect,
    docked: Option<Side>,
    /// A docked panel's resize edge; a floating one's grip.
    edge: Option<Rect>,
    grip: Option<Rect>,
}

/// The panel's rectangle in `window`, before any settling. `layout` is the
/// layout as shown ([`Layout::shown`]).
fn panel_rect(window: Rect, layout: &Layout, fit: f32) -> Rect {
    layout.rect_in(window, fit)
}

/// The parts of a panel drawn at `rect`.
fn parts(rect: Rect, docked: Option<Side>) -> Geometry {
    let inner = rect.shrink(INSET);
    let header = Rect::from_min_size(inner.min, Vec2::new(inner.width(), HEADER));
    let body = Rect::from_min_max(
        Pos2::new(inner.min.x, header.max.y),
        Pos2::new(inner.max.x, inner.max.y.max(header.max.y)),
    );
    let edge = docked.map(|side| {
        let x = match side {
            Side::Left => rect.max.x,
            Side::Right => rect.min.x,
        };
        Rect::from_min_max(
            Pos2::new(x - EDGE_GRAB, rect.min.y),
            Pos2::new(x + EDGE_GRAB, rect.max.y),
        )
    });
    let grip = docked
        .is_none()
        .then(|| Rect::from_min_size(rect.max - Vec2::splat(GRIP), Vec2::splat(GRIP)));
    Geometry {
        rect,
        header,
        body,
        docked,
        edge,
        grip,
    }
}

fn geometry(window: Rect, layout: &Layout, fit: f32) -> Geometry {
    parts(panel_rect(window, layout, fit), layout.place.docked())
}

/// The content's horizontal extent in a panel at `rect`.
fn content_x(rect: Rect) -> (f32, f32) {
    (rect.min.x + PAD_X, rect.max.x - PAD_X)
}

/// Where `p` is drawn this frame.
fn item_rect(g: &Geometry, p: &Placed, scroll: f32) -> Rect {
    let (l, r) = content_x(g.rect);
    let y = g.body.min.y + p.top - scroll;
    Rect::from_min_max(Pos2::new(l, y), Pos2::new(r, y + p.h))
}

/// A section header's target: its line, as wide as the focus tint.
fn head_rect(g: &Geometry, p: &Placed, scroll: f32) -> Rect {
    item_rect(g, p, scroll).expand2(Vec2::new(8.0, 0.0))
}

/// The histogram's well: the panel's inner width, its own height, at the top
/// of its block.
fn histogram_rect(g: &Geometry, p: &Placed, scroll: f32) -> Rect {
    let y = g.body.min.y + p.top - scroll;
    Rect::from_min_max(
        Pos2::new(g.body.min.x, y),
        Pos2::new(g.body.max.x, y + HISTOGRAM_H),
    )
}

/// The pipette, at the right of the colour section's header and clear of
/// its fold mark.
fn pipette_rect(g: &Geometry, p: &Placed, scroll: f32) -> Rect {
    let r = item_rect(g, p, scroll);
    Rect::from_center_size(
        Pos2::new(r.max.x - 18.0 - BUTTON / 2.0, r.center().y),
        Vec2::splat(BUTTON - 2.0),
    )
}

/// The header's close button, at its right end, two points inside it.
fn close_rect(header: Rect) -> Rect {
    Rect::from_min_size(
        Pos2::new(header.max.x - 2.0 - BUTTON, header.min.y + 2.0),
        Vec2::splat(BUTTON),
    )
}

/// The header's reset button, the close button's target to its left.
fn reset_rect(header: Rect) -> Rect {
    close_rect(header).translate(Vec2::new(-BUTTON_HIT, 0.0))
}

/// The header's compare button, the reset button's target to its left.
fn compare_rect(header: Rect) -> Rect {
    reset_rect(header).translate(Vec2::new(-BUTTON_HIT, 0.0))
}

/// What a button drawn at `r` answers to: at least [`BUTTON_HIT`] square,
/// centred on it.
fn button_hit(r: Rect) -> Rect {
    Rect::from_center_size(r.center(), r.size().max(Vec2::splat(BUTTON_HIT)))
}

/// Is section `si` the one that carries the pipette, on this document?
fn has_pipette(si: usize, media: Media) -> bool {
    media == Media::Still && SECTIONS.get(si).is_some_and(|s| s.title == PIPETTE_SECTION)
}

// ── The compare ────────────────────────────────────────────────────────────

/// What is holding the compare down: a key (`GradeCompare`, whichever key
/// that is bound to), or the header's button.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Holder {
    Key(egui::Key),
    Button,
}

/// How the picture is being shown without its look.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Before {
    /// For as long as the key or the button is down.
    Held,
    /// Tapped on: until it is asked for again.
    Latched,
}

/// **The compare**: the picture without its look, held or latched. A press
/// shows it at once and a release puts the look back — unless the release
/// came within [`COMPARE_TAP`] of the press, when it was a tap and the
/// compare stays on. A latched compare ends on the next press (which does
/// nothing else, so a tap turns it off and a hold does not flicker it back
/// on), on `Esc`, when the look changes and when the panel closes. Times are
/// egui's clock, in seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Compare {
    held: Option<(Holder, f64)>,
    /// The look it latched on: any other ends it, and coming back to this one
    /// (an undo) does not bring it back.
    latched: Option<Look>,
}

impl Compare {
    /// `by` went down.
    pub fn press(&mut self, by: Holder, time: f64) {
        if self.latched.take().is_some() {
            return;
        }
        if self.held.is_none() {
            self.held = Some((by, time));
        }
    }

    /// `by` came up, on `look`. A hold the other holder started is not its
    /// to end.
    pub fn release(&mut self, by: Holder, time: f64, look: Look) {
        match self.held {
            Some((holder, since)) if holder == by => {
                self.held = None;
                if time - since < COMPARE_TAP {
                    self.latched = Some(look);
                }
            }
            _ => {}
        }
    }

    /// `by`'s hold ends without becoming a latch: the pointer let go off the
    /// button, a number box took the keyboard, a modal took the pointer.
    pub fn drop_hold(&mut self, by: Holder) {
        if self.held.is_some_and(|(holder, _)| holder == by) {
            self.held = None;
        }
    }

    /// The key holding it down, if a key is.
    pub fn held_key(&self) -> Option<egui::Key> {
        match self.held {
            Some((Holder::Key(k), _)) => Some(k),
            _ => None,
        }
    }

    /// The look is `look` now: a latch on any other ends.
    pub fn watch(&mut self, look: Look) {
        if self.latched.is_some_and(|l| l != look) {
            self.latched = None;
        }
    }

    /// `Esc`: a latched compare off. True when there was one.
    pub fn unlatch(&mut self) -> bool {
        self.latched.take().is_some()
    }

    /// How the picture is being shown, with the look at `look` — a latch on
    /// another look is already over, whether or not it has been watched.
    pub fn before(&self, look: &Look) -> Option<Before> {
        if self.held.is_some() {
            Some(Before::Held)
        } else if self.latched.as_ref() == Some(look) {
            Some(Before::Latched)
        } else {
            None
        }
    }
}

// ── The pointer ────────────────────────────────────────────────────────────

/// The frame's pointer, as the panel needs it. `scroll` is egui's smooth
/// scroll delta (positive: the content moves down); `time` egui's clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pointer {
    pub pos: Option<Pos2>,
    pub down: bool,
    pub pressed: bool,
    pub double: bool,
    pub shift: bool,
    pub alt: bool,
    pub scroll: f32,
    pub time: f64,
}

/// What the pointer is over.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Hot {
    Track(usize),
    Value(usize),
    Head(usize),
    Header,
    Grip,
    Edge,
    /// The header's compare button.
    Compare,
    /// The header's reset button.
    Reset,
    /// The header's close button.
    Close,
    /// The colour section's pipette.
    Pipette,
    /// The histogram, or one of its corner marks.
    Histogram,
    /// A mixer chip, by band.
    Chip(usize),
    /// The panel, but nothing on it that answers.
    Body,
}

/// A panel being moved by its header.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Lift {
    press: Pos2,
    /// From the moving thing's top-left (the window, or the chip) to the
    /// pointer.
    grab: Vec2,
    lifted: bool,
    /// Where it was at the press: `Esc` puts it back there.
    origin: Place,
    origin_float: Floating,
}

/// What a press on the panel turned into; held until the button is up.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Capture {
    Slider {
        row: usize,
        map: DragMap,
        /// This drag has taken its one undo checkpoint.
        checkpointed: bool,
        /// The rubber band's offset this frame.
        stretch: f32,
    },
    Value(usize),
    Head(usize),
    /// A press on a button, which acts on a release over the same one.
    Button(Hot),
    Header(Lift),
    Grip {
        press: Pos2,
        rect: Rect,
    },
    Edge {
        press_x: f32,
        width: f32,
    },
    /// Swallowed: an Alt-reset, a press on the panel's ground, a move
    /// cancelled with the button still down.
    Body,
}

/// A number being typed into a row's value.
#[derive(Debug, Clone, PartialEq)]
struct Typing {
    row: usize,
    buffer: String,
    /// What is in the box is the value it opened on, all of it selected
    /// (`Enter` opens it so): the first key typed replaces it, and `Enter`
    /// before any changes nothing.
    selected: bool,
}

/// A drop flying into its place.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Settle {
    from: Rect,
    since: f64,
}

/// The panel's own state, from frame to frame.
#[derive(Default)]
pub struct Panel {
    /// Read from `layout.json` the first time the panel opens, not at
    /// start-up.
    layout: Option<Layout>,
    capture: Option<Capture>,
    /// A press that began off the panel: until it is let go, the pointer
    /// is not the panel's, wherever it goes.
    outside: bool,
    scroll: f32,
    /// The scroll viewport's height last frame, for keeping the focused row
    /// in view from the keyboard.
    view_h: f32,
    hot: Option<Hot>,
    typing: Option<Typing>,
    spring: Option<(usize, Spring)>,
    settle: Option<Settle>,
    /// Where the pointer was in the last frame of a move.
    drag_pos: Option<Pos2>,
    dirty: bool,
    /// The picture, as the app last described it.
    source: Source,
    /// The mixer band the chips have selected.
    band: usize,
    /// Do the chips fit on one row? As of the last frame that laid the
    /// panel out — the keys walk the list without a window to measure.
    wide: bool,
    requests: Requests,
    /// The keyboard's focus is on the mixer's chips rather than on the row
    /// `EditState::grade_row` names.
    chips_focused: bool,
    /// When the last `0` reset a row, for the second that resets the look.
    reset_at: Option<Instant>,
    /// The picture without its look, from the key or the header's button.
    compare: Compare,
}

impl Panel {
    pub fn load(&mut self) {
        if self.layout.is_none() {
            self.layout = Some(Layout::load());
        }
    }

    fn layout(&mut self) -> &mut Layout {
        self.layout.get_or_insert_with(Layout::default)
    }

    fn layout_ref(&self) -> Layout {
        self.layout.clone().unwrap_or_default()
    }

    /// The layout as it is drawn in `window` ([`Layout::shown`]), and whether
    /// that is somewhere other than where it belongs — a docked panel
    /// floating in a narrow window, which shows where it is and cannot be
    /// moved or resized from there: the place and the size it is drawn at
    /// are the window's, not the user's. `None` when the panel cannot be
    /// shown in `window` at all.
    fn shown_layout(&self, window: Rect) -> Option<(Layout, bool)> {
        let own = self.layout_ref();
        let shown = own.shown(window)?;
        let moved = shown.place != own.place;
        Some((shown, moved))
    }

    /// Is there room for the panel in `window`? Without it the app shows no
    /// panel at all, and nothing — no key, no click — may act on one.
    pub fn shown(&self, window: Rect) -> bool {
        self.shown_layout(window).is_some()
    }

    /// The app's description of the picture, for this frame.
    pub fn set_source(&mut self, source: Source) {
        self.source = source;
    }

    /// What the clicks since the last call asked the app to do.
    pub fn take_requests(&mut self) -> Requests {
        std::mem::take(&mut self.requests)
    }

    fn show(&self, media: Media) -> Show {
        Show {
            media,
            band: self.band,
            wide: self.wide,
        }
    }

    /// Measure whether the chips fit on one row in the panel as it sits in
    /// `window`. Its width does not depend on its content, so this comes
    /// before anything else is laid out.
    fn measure(&mut self, window: Rect, layout: &Layout) {
        let (l, r) = content_x(panel_rect(window, layout, 0.0));
        self.wide = chips_wide(r - l);
    }

    /// Row `row` on this document and this source.
    fn slider(&self, media: Media, row: usize) -> Option<Slider> {
        grade::row(media, row, self.source.detail)
    }

    /// A row's readout: a developed RAW's temperature in Kelvin, everything
    /// else through its own formatter.
    fn row_text(&self, s: &Slider, look: &Look) -> String {
        if s.label == "temperature" {
            if let Some(raw) = &self.source.raw {
                let k = rawdev::kelvin(raw, look.grade.temperature as f32, look.grade.tint as f32);
                if let Some(text) = kelvin_text(k) {
                    return text;
                }
            }
        }
        s.text(look)
    }

    /// Pick mixer band `band`. A focus on one of the mixer's rows follows it
    /// to the same row of the new band, so the arrows keep moving what is
    /// under the eye.
    fn select_band(&mut self, state: &mut EditState, band: usize) {
        self.band = band.min(7);
        if let Some((_, k)) = grade::mix_of(state.grade_row) {
            state.grade_row = grade::mix_row(self.band, k);
        }
    }

    /// What is left of `window` for the picture while the panel is up: all
    /// of it when the panel is floating, or cannot be shown.
    pub fn stage(&self, window: Rect) -> Rect {
        self.shown_layout(window)
            .map_or(window, |(l, _)| l.stage(window))
    }

    /// Write the layout out if it changed. Called with no button down, so a
    /// drag writes once, at its end, rather than every frame of it.
    pub fn save_if_dirty(&mut self) {
        if !self.dirty || self.capture.is_some() {
            return;
        }
        self.dirty = false;
        if let Some(l) = &self.layout {
            l.save();
        }
    }

    /// The panel is not up: nothing it was holding outlives it.
    pub fn rest(&mut self) {
        self.capture = None;
        self.typing = None;
        self.hot = None;
        self.outside = false;
        self.spring = None;
        self.settle = None;
        self.drag_pos = None;
        self.compare = Compare::default();
    }

    /// The compare's key went down (not a repeat of it).
    pub fn press_compare(&mut self, key: egui::Key, time: f64) {
        self.compare.press(Holder::Key(key), time);
    }

    /// One frame of the compare: the key holding it, up now, lets go (a tap
    /// stays on); a number box taking the keyboard lets go without staying;
    /// and a latch ends once the look is no longer the one it latched on.
    pub fn tick_compare(&mut self, state: &EditState, down: impl Fn(egui::Key) -> bool, time: f64) {
        let look = Look::of(&state.doc);
        if let Some(key) = self.compare.held_key() {
            if self.typing.is_some() {
                self.compare.drop_hold(Holder::Key(key));
            } else if !down(key) {
                self.compare.release(Holder::Key(key), time, look);
            }
        }
        self.compare.watch(look);
    }

    /// `Esc`, before it closes the panel: a latched compare off. True when
    /// there was one.
    pub fn unlatch_compare(&mut self) -> bool {
        self.compare.unlatch()
    }

    /// How the picture is being shown without its look, if it is.
    pub fn before(&self, state: &EditState) -> Option<Before> {
        self.compare.before(&Look::of(&state.doc))
    }

    /// Something else owns the pointer this frame — a modal, a menu, a
    /// press another layer has spent. Whatever the panel was holding is let
    /// go without being acted on: a slider keeps the value it last set and
    /// sets no other, a button that was armed is not pressed, a move goes
    /// back where it began. And a button that is `down` now is not the
    /// panel's when the pointer comes back: only a press that begins on the
    /// panel once it owns the pointer again is.
    pub fn yield_pointer(&mut self, down: bool) {
        if let Some(Capture::Header(lift)) = self.capture {
            let layout = self.layout();
            layout.place = lift.origin;
            layout.float = lift.origin_float;
        }
        if self.capture == Some(Capture::Button(Hot::Compare)) {
            self.compare.drop_hold(Holder::Button);
        }
        self.capture = None;
        self.drag_pos = None;
        self.hot = None;
        self.outside = down;
    }

    /// A move is in progress — the keymap leaves `Esc` to it.
    pub fn dragging(&self) -> bool {
        matches!(self.capture, Some(Capture::Header(l)) if l.lifted)
    }

    /// `Esc` during a move: back where it was. The button is still down, so
    /// the panel keeps the pointer until it comes up.
    pub fn cancel_drag(&mut self) {
        if let Some(Capture::Header(lift)) = self.capture {
            let layout = self.layout();
            layout.place = lift.origin;
            layout.float = lift.origin_float;
            self.capture = Some(Capture::Body);
            self.drag_pos = None;
        }
    }

    /// This frame's pointer. `Some(cursor)` when the panel took it — nothing
    /// under the panel may then see it.
    pub fn pointer(
        &mut self,
        window: Rect,
        state: &mut EditState,
        p: &Pointer,
    ) -> Option<CursorIcon> {
        let Some((layout, moved)) = self.shown_layout(window) else {
            // Nowhere to be: nothing it held outlives that.
            self.rest();
            return None;
        };
        self.measure(window, &layout);
        let show = self.show(state.media);
        let list = items(&show, &layout);
        let fit = fit_height(&list);
        let mut g = geometry(window, &layout, fit);
        if moved {
            g.grip = None;
        }
        self.view_h = g.body.height();
        let max = (content_height(&list) - g.body.height()).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max);

        if let Some(capture) = self.capture.take() {
            return Some(self.captured(capture, window, &g, &list, fit, state, p));
        }
        if !p.down {
            self.outside = false;
        }
        if self.outside {
            self.hot = None;
            return None;
        }
        let Some(pos) = p.pos else {
            self.hot = None;
            return None;
        };
        // Moved out of its dock by a narrow window, the header is not a
        // handle: there is nowhere in a window that narrow to move it to.
        let hot = hit(&g, &list, &show, self.scroll, pos).map(|h| {
            if moved && h == Hot::Header {
                Hot::Body
            } else {
                h
            }
        });
        self.hot = hot;
        let Some(hot) = hot else {
            if p.pressed {
                self.outside = true;
                self.commit_typing(state);
            }
            return None;
        };
        if p.scroll != 0.0 {
            self.scroll = (self.scroll - p.scroll).clamp(0.0, max);
        }
        if !p.pressed {
            return Some(cursor(hot));
        }
        // A press on the box being typed into keeps the typing; one
        // anywhere else lands it.
        let on_box = matches!((hot, &self.typing), (Hot::Value(r), Some(t)) if t.row == r);
        if !on_box {
            self.commit_typing(state);
        }
        let capture = match hot {
            Hot::Track(row) if p.alt => {
                state.grade_row = row;
                self.chips_focused = false;
                reset_row(state, row, false);
                Capture::Body
            }
            Hot::Track(row) => {
                state.grade_row = row;
                self.chips_focused = false;
                let track = row_geom(&g, &list, self.scroll, row).map_or(g.body, |r| r.track);
                Capture::Slider {
                    row,
                    map: DragMap::press(pos.x, track.min.x, track.width()),
                    checkpointed: false,
                    stretch: 0.0,
                }
            }
            Hot::Value(row) => Capture::Value(row),
            Hot::Head(si) => Capture::Head(si),
            // The compare is on from the press, not the click: holding it
            // is the whole of one way of using it.
            Hot::Compare => {
                self.compare.press(Holder::Button, p.time);
                Capture::Button(hot)
            }
            Hot::Reset | Hot::Close | Hot::Pipette | Hot::Histogram | Hot::Chip(_) => {
                Capture::Button(hot)
            }
            Hot::Header => {
                let grab = match layout.place {
                    Place::Float(_) => pos - g.rect.min,
                    // A docked panel lifts its header as a chip, held
                    // where it was grabbed, within the chip.
                    _ => {
                        let off = pos - g.header.min;
                        Vec2::new(
                            off.x.clamp(4.0, CHIP.x - 4.0),
                            off.y.clamp(4.0, CHIP.y - 4.0),
                        )
                    }
                };
                Capture::Header(Lift {
                    press: pos,
                    grab,
                    lifted: false,
                    origin: layout.place,
                    origin_float: layout.float,
                })
            }
            Hot::Grip => Capture::Grip {
                press: pos,
                rect: g.rect,
            },
            Hot::Edge => Capture::Edge {
                press_x: pos.x,
                width: layout.sidebar_width_in(window),
            },
            Hot::Body => Capture::Body,
        };
        // The press itself is the first frame of the gesture: a slider's
        // knob jumps to it now, and a press and release inside one frame
        // still ends.
        Some(self.captured(capture, window, &g, &list, fit, state, p))
    }

    /// One frame of a press the panel holds.
    #[allow(clippy::too_many_arguments)]
    fn captured(
        &mut self,
        capture: Capture,
        window: Rect,
        g: &Geometry,
        list: &[Placed],
        fit: f32,
        state: &mut EditState,
        p: &Pointer,
    ) -> CursorIcon {
        let up = !p.down;
        let pos = p.pos;
        let show = self.show(state.media);
        let over = pos.and_then(|pos| hit(g, list, &show, self.scroll, pos));
        match capture {
            Capture::Slider {
                row,
                mut map,
                mut checkpointed,
                mut stretch,
            } => {
                // Off the window the pointer has no position; the knob stays
                // where the last one put it.
                let s = self.slider(state.media, row);
                if let (Some(pos), Some(rg), Some(s)) =
                    (pos, row_geom(g, list, self.scroll, row), s)
                {
                    let w = rg.track.width();
                    let f = map.at(pos.x, w, p.shift);
                    let clamped = f.clamp(0.0, 1.0);
                    let before = Look::of(&state.doc);
                    let mut next = before;
                    s.set_fraction_fine(&mut next, clamped, map.fine);
                    if next != before {
                        if !checkpointed {
                            state.checkpoint();
                            checkpointed = true;
                        }
                        next.store(&mut state.doc);
                        state.saved = false;
                    }
                    stretch = slider::rubber_band((f - clamped) * w);
                }
                if up {
                    if p.double {
                        reset_row(state, row, checkpointed);
                    }
                    if stretch != 0.0 {
                        self.spring = Some((
                            row,
                            Spring {
                                from: stretch,
                                since: p.time,
                            },
                        ));
                    }
                    return CursorIcon::Grab;
                }
                self.capture = Some(Capture::Slider {
                    row,
                    map,
                    checkpointed,
                    stretch,
                });
                CursorIcon::Grabbing
            }
            Capture::Value(row) => {
                if !up {
                    self.capture = Some(capture);
                } else if over == Some(Hot::Value(row)) {
                    state.grade_row = row;
                    self.chips_focused = false;
                    // A click on the box already being typed into keeps
                    // what is in it.
                    if self.typing.as_ref().is_none_or(|t| t.row != row) {
                        self.typing = Some(Typing {
                            row,
                            buffer: String::new(),
                            selected: false,
                        });
                    }
                }
                CursorIcon::Text
            }
            Capture::Head(si) => {
                if !up {
                    self.capture = Some(capture);
                } else if over == Some(Hot::Head(si)) {
                    self.fold(state, si);
                }
                CursorIcon::PointingHand
            }
            // Let go over the button, a click stays on; let go anywhere else,
            // it was only ever a hold.
            Capture::Button(Hot::Compare) => {
                if !up {
                    self.capture = Some(capture);
                } else if over == Some(Hot::Compare) {
                    self.compare
                        .release(Holder::Button, p.time, Look::of(&state.doc));
                } else {
                    self.compare.drop_hold(Holder::Button);
                }
                CursorIcon::PointingHand
            }
            Capture::Button(hot) => {
                if !up {
                    self.capture = Some(capture);
                } else if over == Some(hot) {
                    match hot {
                        Hot::Reset => {
                            reset_look(state);
                        }
                        Hot::Close => self.requests.close = true,
                        Hot::Pipette => self.requests.pick = true,
                        Hot::Histogram => self.requests.clipping = true,
                        Hot::Chip(band) => {
                            self.select_band(state, band);
                            // The second click of a double puts the band
                            // back, the idiom every row here has.
                            if p.double {
                                reset_band(state, band);
                            }
                        }
                        _ => {}
                    }
                }
                CursorIcon::PointingHand
            }
            Capture::Header(mut lift) => {
                if let Some(pos) = pos {
                    if !lift.lifted && pos.distance(lift.press) >= DRAG_THRESHOLD {
                        lift.lifted = true;
                    }
                    if lift.lifted {
                        self.drag_pos = Some(pos);
                        // A floating window moves itself, live.
                        if let Place::Float(f) = self.layout().place {
                            let r = layout::clamp_inside(
                                Rect::from_min_size(pos - lift.grab, g.rect.size()),
                                window,
                            );
                            let at = layout::anchored(r, window, f);
                            let l = self.layout();
                            l.place = Place::Float(at);
                            l.float = at;
                        }
                    }
                }
                if !up {
                    self.capture = Some(Capture::Header(lift));
                    return if lift.lifted {
                        CursorIcon::Grabbing
                    } else {
                        CursorIcon::Grab
                    };
                }
                if lift.lifted {
                    if let Some(pos) = self.drag_pos.take() {
                        self.drop(window, lift, pos, fit, g.rect, p.time);
                    }
                }
                CursorIcon::Grab
            }
            Capture::Grip { press, rect } => {
                if let Some(pos) = pos {
                    let want = rect.size() + (pos - press);
                    let w = want
                        .x
                        .clamp(*layout::FLOAT_WIDTH.start(), *layout::FLOAT_WIDTH.end());
                    let h = want
                        .y
                        .clamp(*layout::FLOAT_HEIGHT.start(), *layout::FLOAT_HEIGHT.end());
                    // Pulled past its content, the window goes back to
                    // fitting it — so a section unfolded later grows it.
                    let h = if h >= fit - 0.5 { layout::FLOAT_FIT } else { h };
                    let l = self.layout();
                    let mut f = l.float;
                    if let Place::Float(now) = l.place {
                        f = now;
                    }
                    f.size = [w, h];
                    // Its top-left stays where it is.
                    let open = Rect::from_min_size(rect.min, layout::float_size(&f, window, fit));
                    let at = layout::anchored(open, window, f);
                    l.place = Place::Float(at);
                    l.float = at;
                    self.dirty = true;
                }
                if !up {
                    self.capture = Some(capture);
                }
                CursorIcon::ResizeNwSe
            }
            Capture::Edge { press_x, width } => {
                let side = g.docked.unwrap_or(Side::Right);
                let l = self.layout();
                if let Some(pos) = pos {
                    let dx = pos.x - press_x;
                    let w = match side {
                        Side::Left => width + dx,
                        Side::Right => width - dx,
                    };
                    l.sidebar_width = w.clamp(*layout::SIDEBAR.start(), *layout::SIDEBAR.end());
                }
                if up && p.double {
                    l.sidebar_width = layout::SIDEBAR_W;
                }
                self.dirty = true;
                if !up {
                    self.capture = Some(capture);
                }
                CursorIcon::ResizeHorizontal
            }
            Capture::Body => {
                if !up {
                    self.capture = Some(capture);
                }
                CursorIcon::Default
            }
        }
    }

    /// Where a move would put the panel with the pointer at `pos`.
    fn target(&self, window: Rect, lift: &Lift, pos: Pos2, fit: f32, now: Rect) -> Target {
        let layout = self.layout_ref();
        let float_at = match lift.origin {
            // The window is already under the pointer, wherever it moved to.
            Place::Float(_) => now,
            _ => layout::clamp_inside(
                Rect::from_min_size(
                    pos - lift.grab - Vec2::splat(INSET),
                    layout::float_size(&layout.float, window, fit),
                ),
                window,
            ),
        };
        let origin = Layout {
            place: lift.origin,
            ..layout
        };
        layout::target(
            pos,
            lift.origin,
            window,
            origin.sidebar_width_in(window),
            float_at,
        )
    }

    /// The drop at the end of a move.
    fn drop(&mut self, window: Rect, lift: Lift, pos: Pos2, fit: f32, now: Rect, time: f64) {
        let from = match lift.origin {
            Place::Float(_) => now,
            _ => chip_rect(pos, lift.grab),
        };
        match self.target(window, &lift, pos, fit, now) {
            Target::Dock(side) => {
                self.layout().place = Place::dock(side);
                self.settle = Some(Settle { from, since: time });
            }
            Target::Float(rect) => {
                if lift.origin.docked().is_some() {
                    let base = self.layout().float;
                    let at = layout::anchored(rect, window, base);
                    let l = self.layout();
                    l.place = Place::Float(at);
                    l.float = at;
                    self.settle = Some(Settle { from, since: time });
                }
            }
            Target::Stay => {}
        }
        self.dirty = true;
    }

    /// Fold or unfold section `si`. A focus left inside a folded section
    /// moves on to the next row still showing, so the arrows never move a
    /// slider nobody can see.
    fn fold(&mut self, state: &mut EditState, si: usize) {
        let Some(section) = SECTIONS.get(si) else {
            return;
        };
        self.layout().toggle_collapsed(section.title);
        self.dirty = true;
        let show = self.show(state.media);
        let order = focus_order(&show, &self.layout_ref());
        let now = self.stop(state);
        if !order.contains(&now) {
            let full: Vec<Stop> = full_order(&show).into_iter().map(|(_, s)| s).collect();
            let at = full.iter().position(|s| *s == now).unwrap_or(0);
            if let Some(next) = (1..=full.len())
                .map(|k| full[(at + k) % full.len()])
                .find(|s| order.contains(s))
            {
                self.set_stop(state, next);
            }
        }
    }

    /// Where the keyboard's focus is. The chips only count on a document
    /// that shows them.
    fn stop(&self, state: &EditState) -> Stop {
        if self.chips_focused && state.media == Media::Still {
            Stop::Chips
        } else {
            Stop::Row(state.grade_row)
        }
    }

    /// Put the focus on `stop`. On the chips the row it leaves stays named,
    /// so the arrows that step off the chips land on its band's rows.
    fn set_stop(&mut self, state: &mut EditState, stop: Stop) {
        match stop {
            Stop::Chips => self.chips_focused = true,
            Stop::Row(r) => {
                self.chips_focused = false;
                state.grade_row = r;
            }
        }
    }

    /// The order the keys walk, and where the focus is in it — the first stop
    /// when it is on none of them.
    fn walk(&self, state: &EditState) -> (Vec<Stop>, usize) {
        let order = focus_order(&self.show(state.media), &self.layout_ref());
        let now = self.stop(state);
        let at = order.iter().position(|s| *s == now).unwrap_or(0);
        (order, at)
    }

    /// `↑`/`↓`: the next stop the panel shows, wrapping, kept in view.
    pub fn focus(&mut self, state: &mut EditState, delta: i32) {
        let (order, at) = self.walk(state);
        if order.is_empty() {
            return;
        }
        let n = order.len() as i32;
        let next = order[(at as i32 + delta).rem_euclid(n) as usize];
        self.set_stop(state, next);
        self.reveal(state.media, next);
    }

    /// `Home`/`End`: the first or the last stop on show.
    pub fn focus_end(&mut self, state: &mut EditState, last: bool) {
        let (order, _) = self.walk(state);
        let next = if last { order.last() } else { order.first() };
        if let Some(next) = next.copied() {
            self.set_stop(state, next);
            self.reveal(state.media, next);
        }
    }

    /// `PgUp`/`PgDn`: the first stop of the section before or after the
    /// focus's, unfolding it if it is folded. From the last section `PgDn`
    /// is the panel's last stop, and from the first `PgUp` its first — never
    /// a wrap, which the page keys would make a jump the length of the panel.
    /// The sections a document does not show are passed over.
    pub fn focus_section(&mut self, state: &mut EditState, delta: i32) {
        let show = self.show(state.media);
        let full = full_order(&show);
        let mut sections: Vec<usize> = full.iter().map(|(si, _)| *si).collect();
        sections.dedup();
        if sections.is_empty() {
            return;
        }
        let now = self.stop(state);
        let here = full
            .iter()
            .find(|(_, s)| *s == now)
            .and_then(|(si, _)| sections.iter().position(|x| x == si))
            .unwrap_or(0);
        let last = sections.len() - 1;
        let to = (here as i32 + delta).clamp(0, last as i32) as usize;
        let si = sections[to];
        let title = SECTIONS[si].title;
        if self.layout_ref().is_collapsed(title) {
            self.layout().toggle_collapsed(title);
            self.dirty = true;
        }
        // Already in the last section, the next one down is the end.
        let mut stops = full.iter().filter(|(s, _)| *s == si).map(|(_, stop)| *stop);
        let next = if here == last && delta > 0 {
            stops.next_back()
        } else {
            stops.next()
        };
        if let Some(next) = next {
            self.set_stop(state, next);
            self.reveal(state.media, next);
        }
    }

    /// Scroll so `stop` is in view — with its section's header, when it is
    /// the first thing under one, and with everything above it (the
    /// histogram) when it is the first stop of all.
    fn reveal(&mut self, media: Media, stop: Stop) {
        let list = items(&self.show(media), &self.layout_ref());
        let Some(i) = list.iter().position(|p| stop_of(p.item) == Some(stop)) else {
            return;
        };
        let p = list[i];
        let first = list[..i].iter().all(|q| stop_of(q.item).is_none());
        let top = match i.checked_sub(1).map(|j| list[j]) {
            _ if first => 0.0,
            Some(head) if matches!(head.item, Item::Head(_)) => head.top,
            _ => p.top,
        };
        if top < self.scroll {
            self.scroll = (top - CONTENT_TOP).max(0.0);
        } else if p.top + p.h > self.scroll + self.view_h {
            self.scroll = p.top + p.h + SECTION_GAP - self.view_h;
        }
        let max = (content_height(&list) - self.view_h).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max);
    }

    /// `←`/`→` (`steps` of them, signed): the focused row's value, or on the
    /// chips the colour beside — stopping at the ends, never wrapping.
    pub fn step(&mut self, state: &mut EditState, steps: f64, detail: (f64, f64)) {
        match self.stop(state) {
            Stop::Chips => {
                let band = (self.band as i64 + steps.signum() as i64).clamp(0, 7) as usize;
                self.select_band(state, band);
            }
            Stop::Row(_) => {
                grade::nudge(state, steps, detail);
            }
        }
    }

    /// The focused stop back to neutral, as one undo step: a slider, or on
    /// the chips the selected band's three.
    pub fn reset_focused(&mut self, state: &mut EditState) {
        match self.stop(state) {
            Stop::Chips => {
                reset_band(state, self.band);
            }
            Stop::Row(row) => {
                if self.slider(state.media, row).is_some() {
                    reset_row(state, row, false);
                }
            }
        }
    }

    /// `0` (`twice`) or `Backspace`: the focused stop back — and a `0` within
    /// [`RESET_TWICE`] of the one before it, the whole look, as one more
    /// undo step. True when it was the look.
    pub fn reset_key(&mut self, state: &mut EditState, twice: bool, now: Instant) -> bool {
        let again = twice
            && self
                .reset_at
                .is_some_and(|at| now.saturating_duration_since(at) <= RESET_TWICE);
        if again {
            self.reset_at = None;
            reset_look(state);
            return true;
        }
        self.reset_focused(state);
        self.reset_at = twice.then_some(now);
        false
    }

    pub fn is_typing(&self) -> bool {
        self.typing.is_some()
    }

    /// `Enter` on a row: its number box, opened on the value it has, all of
    /// it selected — so a number typed replaces it.
    pub fn begin_typing(&mut self, state: &EditState) {
        let Stop::Row(row) = self.stop(state) else {
            return;
        };
        let Some(s) = self.slider(state.media, row) else {
            return;
        };
        let text = self.row_text(&s, &Look::of(&state.doc));
        self.typing = Some(Typing {
            row,
            buffer: text,
            selected: true,
        });
        self.reveal(state.media, Stop::Row(row));
    }

    pub fn type_text(&mut self, text: &str) {
        if let Some(t) = &mut self.typing {
            let typed: String = text.chars().filter(|c| slider::typeable(*c)).collect();
            if typed.is_empty() {
                return;
            }
            if std::mem::take(&mut t.selected) {
                t.buffer.clear();
            }
            t.buffer.push_str(&typed);
        }
    }

    pub fn backspace(&mut self) {
        if let Some(t) = &mut self.typing {
            if std::mem::take(&mut t.selected) {
                t.buffer.clear();
            } else {
                t.buffer.pop();
            }
        }
    }

    pub fn cancel_typing(&mut self) {
        self.typing = None;
    }

    /// Enter, or a press anywhere else: the typed number, if it is one,
    /// becomes the row's value in one undo step. Nothing typed, or nothing
    /// that reads as a number, changes nothing.
    pub fn commit_typing(&mut self, state: &mut EditState) {
        let Some(t) = self.typing.take() else { return };
        // Opened by `Enter` and landed untouched: the value it showed, which
        // is the value it has — read back, a rounded readout (a temperature
        // to the nearest 50 K) would move it.
        if t.selected {
            return;
        }
        let (Some(v), Some(s)) = (
            slider::parse_typed(&t.buffer),
            self.slider(state.media, t.row),
        ) else {
            return;
        };
        let v = match &self.source.raw {
            Some(raw) if s.label == "temperature" => {
                let tint = state.doc.grade.tint as f32;
                typed_temperature(v, Some(&|k| rawdev::temperature_for_kelvin(raw, k, tint)))
            }
            _ => v,
        };
        let before = Look::of(&state.doc);
        let mut next = before;
        s.set_value(&mut next, v);
        if next != before {
            state.checkpoint();
            next.store(&mut state.doc);
            state.saved = false;
        }
    }

    // ── Painting ───────────────────────────────────────────────────────────

    /// A still graded from a RAW's sensor data (`Source::raw`) is a develop
    /// rather than a grade over a finished picture — and the header says
    /// which one is in hand.
    pub fn draw(
        &mut self,
        ctx: &egui::Context,
        painter: &Painter,
        window: Rect,
        state: &EditState,
    ) {
        let developed = self.source.raw.is_some();
        let Some((layout, moved)) = self.shown_layout(window) else {
            return;
        };
        self.measure(window, &layout);
        let list = items(&self.show(state.media), &layout);
        let fit = fit_height(&list);
        let at_rest = geometry(window, &layout, fit);
        let time = ctx.input(|i| i.time);
        let rect = self.settled(ctx, at_rest.rect, time);
        let mut g = parts(rect, at_rest.docked);
        if moved {
            g.grip = None;
        }
        let ppp = ctx.pixels_per_point();
        let lift = match self.capture {
            Some(Capture::Header(l)) if l.lifted => Some(l),
            _ => None,
        };
        // A docked panel being moved stays dim in its place; a floating one
        // is what moves, and wears the lifted shadow while it does.
        let mut pp = painter.clone();
        if lift.is_some_and(|l| l.origin.docked().is_some()) {
            pp.multiply_opacity(LIFTED);
        }
        match g.docked {
            Some(side) => {
                pp.rect_filled(rect, 0.0, PANEL_BG);
                let x = match side {
                    Side::Left => rect.max.x - 0.5 / ppp,
                    Side::Right => rect.min.x + 0.5 / ppp,
                };
                pp.line_segment(
                    [Pos2::new(x, rect.min.y), Pos2::new(x, rect.max.y)],
                    Stroke::new(1.0 / ppp, CARD_EDGE),
                );
            }
            None => {
                if lift.is_some() {
                    shadow(&pp, rect, WINDOW_RADIUS);
                }
                pp.rect_filled(rect, WINDOW_RADIUS, PANEL_BG);
                // No shadow at rest: a 1 px border, one physical pixel,
                // inside the window.
                pp.rect_stroke(
                    rect,
                    WINDOW_RADIUS,
                    Stroke::new(1.0 / ppp, CARD_EDGE),
                    StrokeKind::Inside,
                );
            }
        }
        self.draw_header(ctx, &pp, &g, state, developed, lift.is_some());
        self.draw_body(ctx, &pp, &g, &list, state, time);

        if let Some(edge) = g.edge {
            tooltip::target(
                ctx,
                "grade-edge",
                edge,
                "drag to resize · double-click for the default",
                Shortcut::None,
            );
        }
        if let Some(grip) = g.grip {
            tooltip::target(
                ctx,
                "grade-grip",
                grip,
                "resize",
                Shortcut::Text("drag".into()),
            );
            let hot =
                self.hot == Some(Hot::Grip) || matches!(self.capture, Some(Capture::Grip { .. }));
            let ink = if hot { TEXT_DIM } else { slider::TEXT_FAINT };
            let c = grip.max - Vec2::splat(4.0);
            for k in [4.0, 8.0] {
                pp.line_segment(
                    [c - Vec2::new(k, 0.0), c - Vec2::new(0.0, k)],
                    Stroke::new(1.25, ink),
                );
            }
        }
        if let (Some(edge), Some(side)) = (g.edge, g.docked) {
            let on =
                self.hot == Some(Hot::Edge) || matches!(self.capture, Some(Capture::Edge { .. }));
            let h = slider::hover_amount(ctx, Id::new("dlv-grade-edge"), on);
            if h > 0.0 {
                let x = match side {
                    Side::Left => rect.max.x - 1.0,
                    Side::Right => rect.min.x + 1.0,
                };
                pp.line_segment(
                    [Pos2::new(x, edge.min.y), Pos2::new(x, edge.max.y)],
                    Stroke::new(2.0, ACCENT.gamma_multiply(0.6 * h)),
                );
            }
        }

        match (lift, self.drag_pos) {
            (Some(lift), Some(pos)) => {
                self.draw_move(ctx, window, &lift, pos, fit, at_rest.rect, developed);
            }
            // The next lift starts from the ground.
            _ => {
                ctx.animate_bool_with_time(Id::new("dlv-grade-lift"), false, 0.0);
            }
        }
        if let Some((_, s)) = self.spring {
            if s.offset(time).is_some() {
                ctx.request_repaint();
            } else {
                self.spring = None;
            }
        }
    }

    /// The rectangle a dropped panel is drawn at while it settles.
    fn settled(&mut self, ctx: &egui::Context, rect: Rect, now: f64) -> Rect {
        let Some(s) = self.settle else { return rect };
        let k = ((now - s.since) as f32 / SETTLE_S).clamp(0.0, 1.0);
        if k >= 1.0 {
            self.settle = None;
            return rect;
        }
        ctx.request_repaint();
        let e = easing::cubic_out(k);
        Rect::from_min_size(
            s.from.min + (rect.min - s.from.min) * e,
            s.from.size() + (rect.size() - s.from.size()) * e,
        )
    }

    fn draw_header(
        &self,
        ctx: &egui::Context,
        painter: &Painter,
        g: &Geometry,
        state: &EditState,
        developed: bool,
        moving: bool,
    ) {
        let id = Id::new("dlv-grade-header");
        let held = matches!(self.capture, Some(Capture::Header(_)));
        let h = slider::hover_amount(ctx, id, self.hot == Some(Hot::Header) && !moving);
        let p = slider::press_amount(ctx, id, held && !moving);
        let shape = depressed(g.header, p);
        let fill = Color32::TRANSPARENT
            .lerp_to_gamma(HOVER, h)
            .lerp_to_gamma(PRESSED, p);
        painter.rect_filled(shape, CONTROL_RADIUS, fill);
        let cy = shape.center().y;
        painter.text(
            Pos2::new(shape.min.x + TITLE_INDENT, cy),
            Align2::LEFT_CENTER,
            title(developed),
            FontId::proportional(TITLE_SIZE),
            TEXT,
        );
        // The header is the panel's handle — the buttons on it, registered
        // after, win where they sit. Moved out of its dock by a narrow
        // window it is not a handle, and says nothing.
        if g.grip.is_some() || g.docked.is_some() {
            tooltip::target(ctx, id, g.header, "drag to move or dock", Shortcut::None);
        }
        // The compare, lit while it is latched on. Reset all: the grade and
        // the finish back to neutral. It stands at rest, quiet, when there is
        // nothing to put back. Then, at the very end, the way out.
        let look = Look::of(&state.doc);
        let edited = !look.is_identity();
        let latched = self.compare.before(&look) == Some(Before::Latched);
        let compare = compare_rect(g.header);
        let button = reset_rect(g.header);
        for (hot, rect) in [
            (Hot::Compare, compare),
            (Hot::Reset, button),
            (Hot::Close, close_rect(g.header)),
        ] {
            let bid = id.with(match hot {
                Hot::Compare => "compare",
                Hot::Reset => "reset",
                _ => "close",
            });
            let held = self.capture == Some(Capture::Button(hot));
            let bh = slider::hover_amount(ctx, bid, (self.hot == Some(hot) || held) && !moving);
            let bp = slider::press_amount(ctx, bid, held && !moving);
            let wash = depressed(rect, bp);
            let lit = hot == Hot::Compare && latched;
            let ground = if lit {
                ACCENT.gamma_multiply(0.18)
            } else {
                Color32::TRANSPARENT
            };
            painter.rect_filled(
                wash,
                BUTTON_RADIUS,
                ground.lerp_to_gamma(HOVER, bh).lerp_to_gamma(PRESSED, bp),
            );
            super::hover::ripple_in(ctx, painter, bid, held && !moving, wash, BUTTON_RADIUS);
            if hot == Hot::Compare {
                let ink = if lit {
                    ACCENT
                } else {
                    TEXT_DIM.lerp_to_gamma(TEXT, bh)
                };
                compare_glyph(painter, wash.center(), ink);
                tooltip::target(
                    ctx,
                    bid,
                    button_hit(rect),
                    "compare with the original",
                    Command::GradeCompare,
                );
            } else if hot == Hot::Reset {
                let ink = if edited {
                    TEXT_DIM.lerp_to_gamma(TEXT, bh)
                } else {
                    slider::TEXT_FAINT
                };
                reset_glyph(painter, wash.center(), ink);
                tooltip::target(
                    ctx,
                    bid,
                    button_hit(rect),
                    "reset the look",
                    Shortcut::Twice(Command::GradeReset),
                );
            } else {
                close_glyph(painter, wash.center(), TEXT_DIM.lerp_to_gamma(TEXT, bh));
                tooltip::target(ctx, bid, button_hit(rect), "close", Command::GradePanel);
            }
        }
        if edited {
            painter.text(
                Pos2::new(compare.min.x - 6.0, cy),
                Align2::RIGHT_CENTER,
                "edited",
                FontId::proportional(11.0),
                ACCENT,
            );
        }
    }

    fn draw_body(
        &self,
        ctx: &egui::Context,
        painter: &Painter,
        g: &Geometry,
        list: &[Placed],
        state: &EditState,
        time: f64,
    ) {
        let clip = painter.with_clip_rect(g.body.intersect(painter.clip_rect()));
        let layout = self.layout_ref();
        for p in list {
            let r = item_rect(g, p, self.scroll);
            if r.max.y < g.body.min.y || r.min.y > g.body.max.y {
                continue;
            }
            match p.item {
                Item::Custom(id) => {
                    self.paint_custom(ctx, id, &clip, histogram_rect(g, p, self.scroll))
                }
                Item::Chips => self.paint_chips(ctx, &clip, r, state),
                Item::Head(si) => {
                    let section = &SECTIONS[si];
                    let id = Id::new(("dlv-grade-section", si));
                    let held = self.capture == Some(Capture::Head(si));
                    let h = slider::hover_amount(ctx, id, self.hot == Some(Hot::Head(si)) || held);
                    let pr = slider::press_amount(ctx, id, held);
                    let wash = depressed(head_rect(g, p, self.scroll), pr);
                    clip.rect_filled(
                        wash,
                        CONTROL_RADIUS,
                        Color32::TRANSPARENT
                            .lerp_to_gamma(HOVER, h)
                            .lerp_to_gamma(PRESSED, pr),
                    );
                    super::hover::ripple_in(ctx, &clip, id, held, wash, CONTROL_RADIUS);
                    let cy = r.center().y;
                    let ink = TEXT_DIM.lerp_to_gamma(TEXT, 0.5 * h);
                    clip.text(
                        Pos2::new(r.min.x, cy),
                        Align2::LEFT_CENTER,
                        section.title,
                        FontId::proportional(SECTION_SIZE),
                        ink,
                    );
                    let folded = ctx.animate_bool_with_time_and_easing(
                        id.with("fold"),
                        layout.is_collapsed(section.title),
                        slider::HOVER_OUT,
                        easing::cubic_out,
                    );
                    chevron(&clip, Pos2::new(r.max.x - 6.0, cy), folded, ink);
                    let open = !layout.is_collapsed(section.title);
                    tooltip::target(
                        ctx,
                        ("grade-section", si),
                        head_rect(g, p, self.scroll).intersect(g.body),
                        if open { "fold" } else { "unfold" },
                        Shortcut::None,
                    );
                    if has_pipette(si, state.media) {
                        self.paint_pipette(ctx, &clip, pipette_rect(g, p, self.scroll));
                    }
                }
                Item::Row(row) => {
                    let Some(s) = self.slider(state.media, row) else {
                        continue;
                    };
                    let rg = slider::geometry(r);
                    let id = Id::new(("dlv-grade-row", row));
                    let held =
                        matches!(self.capture, Some(Capture::Slider { row: r, .. }) if r == row);
                    let typing = self
                        .typing
                        .as_ref()
                        .filter(|t| t.row == row)
                        .map(|t| t.buffer.as_str());
                    let stretch = match self.capture {
                        Some(Capture::Slider {
                            row: r, stretch, ..
                        }) if r == row => stretch,
                        _ => self
                            .spring
                            .filter(|(r, _)| *r == row)
                            .and_then(|(_, s)| s.offset(time))
                            .unwrap_or(0.0),
                    };
                    let look = Look::of(&state.doc);
                    let value_hot = typing.is_none()
                        && (self.hot == Some(Hot::Value(row))
                            || self.capture == Some(Capture::Value(row)));
                    slider::paint(
                        &clip,
                        &rg,
                        &slider::RowLook {
                            label: s.label,
                            text: self.row_text(&s, &look),
                            fraction: s.fraction(&look),
                            neutral: s.neutral_fraction(),
                            stretch,
                            // One mark at a time: while a number is being
                            // typed, the box is the only thing outlined.
                            focused: self.stop(state) == Stop::Row(row) && self.typing.is_none(),
                            hover: slider::hover_amount(
                                ctx,
                                id,
                                held || self.hot == Some(Hot::Track(row)),
                            ),
                            press: slider::press_amount(ctx, id, held),
                            value_hover: slider::hover_amount(ctx, id.with("value"), value_hot),
                            typing,
                            selected: self.typing.as_ref().is_some_and(|t| t.selected),
                        },
                    );
                }
            }
        }
        // The list's ends fade into the panel where there is more of it.
        let max = content_height(list) - g.body.height();
        if self.scroll > 0.5 {
            fade(painter, g.body, true);
        }
        if self.scroll < max - 0.5 {
            fade(painter, g.body, false);
        }
    }

    /// A custom block's contents, by its id.
    fn paint_custom(&self, ctx: &egui::Context, id: &str, painter: &Painter, rect: Rect) {
        if id == "histogram" {
            let held = self.capture == Some(Capture::Button(Hot::Histogram));
            let h = slider::hover_amount(
                ctx,
                Id::new("dlv-grade-histogram"),
                self.hot == Some(Hot::Histogram) || held,
            );
            let hist = self.source.histogram.as_deref();
            super::histogram::paint(painter, rect, CONTROL_RADIUS, hist, self.source.clipping, h);
            let clip = painter.clip_rect();
            let label = match self.source.clipping {
                true => "hide the clipping warnings",
                false => "show the clipping warnings",
            };
            tooltip::target(
                ctx,
                "histogram",
                rect.intersect(clip),
                label,
                Command::ToggleClipping,
            );
            for (high, r) in [false, true]
                .into_iter()
                .zip(super::histogram::corner_targets(rect))
            {
                tooltip::target(
                    ctx,
                    ("histogram-corner", high),
                    r.intersect(clip),
                    super::histogram::corner_label(hist, high),
                    Command::ToggleClipping,
                );
            }
        }
    }

    /// The mixer's eight chips: the selected one ringed, and a dot on every
    /// band that is not at neutral.
    fn paint_chips(&self, ctx: &egui::Context, painter: &Painter, r: Rect, state: &EditState) {
        let bands = state.doc.finish.mixer.bands;
        // The keyboard's focus on the row of them, marked as a slider's is.
        if self.stop(state) == Stop::Chips && self.typing.is_none() {
            slider::focus_mark(painter, r);
        }
        for (band, cell) in chip_cells(r, self.wide).into_iter().enumerate() {
            let edited = match bands[band] != dlv_doc::grade::Band::default() {
                true => " · edited",
                false => "",
            };
            tooltip::target(
                ctx,
                ("grade-chip", band),
                cell.intersect(painter.clip_rect()),
                format!("{}{edited}", dlv_doc::grade::BAND_NAMES[band]),
                Shortcut::None,
            );
            let c = cell.center();
            let id = Id::new(("dlv-grade-chip", band));
            let held = self.capture == Some(Capture::Button(Hot::Chip(band)));
            let h = slider::hover_amount(ctx, id, self.hot == Some(Hot::Chip(band)) || held);
            let pr = slider::press_amount(ctx, id, held);
            if h > 0.0 {
                painter.circle_filled(c, CHIP_CELL / 2.0 - 2.0, HOVER.gamma_multiply(h * 2.0));
            }
            super::hover::ripple_in(
                ctx,
                painter,
                id,
                held,
                Rect::from_center_size(c, Vec2::splat(CHIP_CELL - 4.0)),
                CHIP_CELL / 2.0 - 2.0,
            );
            let radius = CHIP_R - 1.0 * pr;
            painter.circle_filled(c, radius, chip_color(band));
            if band == self.band {
                painter.circle_stroke(c, CHIP_R + 3.5, Stroke::new(1.5, TEXT));
            }
            if bands[band] != dlv_doc::grade::Band::default() {
                let dot = c + Vec2::new(CHIP_R * 0.75, -CHIP_R * 0.75);
                painter.circle_filled(dot, 3.5, PANEL_BG);
                painter.circle_filled(dot, 2.25, TEXT);
            }
        }
    }

    /// The white-balance pipette, lit while it is armed.
    fn paint_pipette(&self, ctx: &egui::Context, painter: &Painter, rect: Rect) {
        let id = Id::new("dlv-grade-pipette");
        let held = self.capture == Some(Capture::Button(Hot::Pipette));
        let h = slider::hover_amount(ctx, id, self.hot == Some(Hot::Pipette) || held);
        let pr = slider::press_amount(ctx, id, held);
        let wash = depressed(rect, pr);
        let armed = self.source.picking;
        let fill = if armed {
            ACCENT.gamma_multiply(0.18)
        } else {
            Color32::TRANSPARENT
        };
        painter.rect_filled(
            wash,
            BUTTON_RADIUS,
            fill.lerp_to_gamma(HOVER, h * 0.6)
                .lerp_to_gamma(PRESSED, pr),
        );
        super::hover::ripple_in(ctx, painter, id, held, wash, BUTTON_RADIUS);
        let ink = if armed {
            ACCENT
        } else {
            TEXT_DIM.lerp_to_gamma(TEXT, h)
        };
        pipette_glyph(painter, wash.center(), ink);
        let label = match armed {
            true => "click a neutral in the picture",
            false => "white balance from a point",
        };
        tooltip::target(
            ctx,
            id,
            button_hit(rect).intersect(painter.clip_rect()),
            label,
            Command::PickWhite,
        );
    }

    /// A move's frame: the drop places, and the lifted chip of a docked
    /// panel, over everything.
    #[allow(clippy::too_many_arguments)]
    fn draw_move(
        &self,
        ctx: &egui::Context,
        window: Rect,
        lift: &Lift,
        pos: Pos2,
        fit: f32,
        now: Rect,
        developed: bool,
    ) {
        let painter = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::new("dlv-grade-drop")));
        let target = self.target(window, lift, pos, fit, now);
        let sidebar_w = Layout {
            place: lift.origin,
            ..self.layout_ref()
        }
        .sidebar_width_in(window);
        // Every side it could dock to, quiet; the one under the pointer,
        // strong, with a bar on the edge it would take.
        for side in [Side::Left, Side::Right] {
            if lift.origin.docked() == Some(side) {
                continue;
            }
            let zone = layout::zone(side, lift.origin, window, sidebar_w);
            let here = target == Target::Dock(side);
            eased_strip(&painter, zone, side, ACCENT, if here { 0.5 } else { 0.18 });
            if here {
                let edge = match side {
                    Side::Left => {
                        Rect::from_min_max(zone.min, Pos2::new(zone.min.x + 3.0, zone.max.y))
                    }
                    Side::Right => {
                        Rect::from_min_max(Pos2::new(zone.max.x - 3.0, zone.min.y), zone.max)
                    }
                };
                painter.rect_filled(edge, 1.5, ACCENT);
            }
        }
        let docked = lift.origin.docked().is_some();
        if let (Target::Float(rect), true) = (target, docked) {
            painter.rect_filled(rect, WINDOW_RADIUS, ACCENT.gamma_multiply(0.08));
            painter.rect_stroke(
                rect,
                WINDOW_RADIUS,
                Stroke::new(1.5, ACCENT.gamma_multiply(0.7)),
                StrokeKind::Inside,
            );
        }
        // The docked panel's header, lifted: a touch larger, with a shadow.
        if docked {
            let t = ctx.animate_bool_with_time_and_easing(
                Id::new("dlv-grade-lift"),
                true,
                slider::PRESS,
                easing::cubic_out,
            );
            let r = chip_rect(pos, lift.grab);
            let scale = 1.0 + 0.025 * t;
            let chip = Rect::from_center_size(pos + (r.center() - pos) * scale, r.size() * scale);
            shadow(&painter, chip, CONTROL_RADIUS);
            painter.rect_filled(chip, CONTROL_RADIUS, PANEL_BG);
            painter.text(
                Pos2::new(chip.min.x + TITLE_INDENT, chip.center().y),
                Align2::LEFT_CENTER,
                title(developed),
                FontId::proportional(TITLE_SIZE),
                TEXT,
            );
            painter.rect_stroke(
                chip,
                CONTROL_RADIUS,
                Stroke::new(1.0, CARD_EDGE),
                StrokeKind::Inside,
            );
        }
        ctx.request_repaint();
    }
}

/// What the compare's pill says: what is on screen, and latched, the key
/// that puts the look back (`key`, the keymap's, when it has one).
pub fn compare_label(before: Before, key: Option<&str>) -> String {
    match (before, key) {
        (Before::Latched, Some(key)) => format!("before · {key} to return"),
        _ => "before".to_string(),
    }
}

/// The compare's label while it is on: a small pill, top-centre of the
/// picture's stage, saying what is on screen ([`compare_label`]).
pub fn draw_compare_pill(painter: &Painter, stage: Rect, label: String) {
    const H: f32 = 24.0;
    const PAD: f32 = 12.0;
    let galley = painter.layout_no_wrap(label, FontId::proportional(12.0), TEXT);
    let size = Vec2::new(galley.size().x + 2.0 * PAD, H);
    let pill = Rect::from_center_size(
        Pos2::new(stage.center().x, stage.min.y + super::MARGIN + H / 2.0),
        size,
    );
    painter.rect_filled(pill, H / 2.0, CARD_BG);
    painter.rect_stroke(
        pill,
        H / 2.0,
        Stroke::new(1.0, CARD_EDGE),
        StrokeKind::Inside,
    );
    painter.galley(pill.center() - galley.size() / 2.0, galley, TEXT);
}

fn title(developed: bool) -> &'static str {
    if developed {
        "develop"
    } else {
        "grade"
    }
}

/// What the pointer at `pos` is over, if it is over the panel at all.
fn hit(g: &Geometry, list: &[Placed], show: &Show, scroll: f32, pos: Pos2) -> Option<Hot> {
    if g.edge.is_some_and(|e| e.contains(pos)) {
        return Some(Hot::Edge);
    }
    if !g.rect.contains(pos) {
        return None;
    }
    if g.grip.is_some_and(|r| r.contains(pos)) {
        return Some(Hot::Grip);
    }
    // The buttons answer past the line they are drawn on, to a full target.
    if button_hit(close_rect(g.header)).contains(pos) {
        return Some(Hot::Close);
    }
    if button_hit(reset_rect(g.header)).contains(pos) {
        return Some(Hot::Reset);
    }
    if button_hit(compare_rect(g.header)).contains(pos) {
        return Some(Hot::Compare);
    }
    if g.header.contains(pos) {
        return Some(Hot::Header);
    }
    if !g.body.contains(pos) {
        return Some(Hot::Body);
    }
    for p in list {
        if let Item::Head(si) = p.item {
            if has_pipette(si, show.media) && button_hit(pipette_rect(g, p, scroll)).contains(pos) {
                return Some(Hot::Pipette);
            }
        }
    }
    // The grab area is taller than the row, so two can overlap: the nearer
    // track wins.
    let mut track: Option<(f32, usize)> = None;
    for p in list {
        match p.item {
            Item::Row(row) => {
                let rg = slider::geometry(item_rect(g, p, scroll));
                if rg.value_hit.contains(pos) {
                    return Some(Hot::Value(row));
                }
                if rg.hit.contains(pos) {
                    let d = (pos.y - rg.row.center().y).abs();
                    if track.is_none_or(|(best, _)| d < best) {
                        track = Some((d, row));
                    }
                }
            }
            Item::Head(si) if head_rect(g, p, scroll).contains(pos) => {
                return Some(Hot::Head(si));
            }
            Item::Custom("histogram") if histogram_rect(g, p, scroll).contains(pos) => {
                return Some(Hot::Histogram);
            }
            Item::Chips => {
                let cells = chip_cells(item_rect(g, p, scroll), show.wide);
                if let Some(band) = cells.iter().position(|c| c.contains(pos)) {
                    return Some(Hot::Chip(band));
                }
            }
            _ => {}
        }
    }
    Some(track.map_or(Hot::Body, |(_, row)| Hot::Track(row)))
}

fn row_geom(g: &Geometry, list: &[Placed], scroll: f32, row: usize) -> Option<slider::RowGeom> {
    list.iter()
        .find(|p| p.item == Item::Row(row))
        .map(|p| slider::geometry(item_rect(g, p, scroll)))
}

fn cursor(hot: Hot) -> CursorIcon {
    match hot {
        Hot::Track(_) | Hot::Header => CursorIcon::Grab,
        Hot::Value(_) => CursorIcon::Text,
        Hot::Head(_)
        | Hot::Compare
        | Hot::Reset
        | Hot::Close
        | Hot::Pipette
        | Hot::Histogram
        | Hot::Chip(_) => CursorIcon::PointingHand,
        Hot::Grip => CursorIcon::ResizeNwSe,
        Hot::Edge => CursorIcon::ResizeHorizontal,
        Hot::Body => CursorIcon::Default,
    }
}

/// Put one slider back. Tried on a copy first: a reset of a slider already
/// at neutral is a miss, and a miss must not cost an undo step. A drag that
/// already took its checkpoint does not take a second.
fn reset_row(state: &mut EditState, row: usize, checkpointed: bool) {
    let Some(s) = grade::slider(row) else { return };
    let mut next = Look::of(&state.doc);
    if s.reset(&mut next) {
        if !checkpointed {
            state.checkpoint();
        }
        next.store(&mut state.doc);
        state.saved = false;
    }
}

/// `next` into the document as one undo step, when it is a change at all.
fn commit_look(state: &mut EditState, next: Look) -> bool {
    if next == Look::of(&state.doc) {
        return false;
    }
    state.checkpoint();
    next.store(&mut state.doc);
    state.saved = false;
    true
}

/// The header's button: the grade and the finish back to neutral, in one
/// undo step. The crop and the turn are not a look, and stay.
pub fn reset_look(state: &mut EditState) -> bool {
    let mut next = Look::of(&state.doc);
    next.grade = GradeParams::default();
    next.finish = Finish::default();
    commit_look(state, next)
}

/// A double-click on a chip: that band's three sliders back, in one step.
fn reset_band(state: &mut EditState, band: usize) -> bool {
    let mut next = Look::of(&state.doc);
    next.finish.mixer.bands[band.min(7)] = dlv_doc::grade::Band::default();
    commit_look(state, next)
}

/// Reset all's mark: an open circle turning back on itself, with its
/// arrowhead at the open end.
fn reset_glyph(painter: &Painter, c: Pos2, ink: Color32) {
    let r = 6.0;
    let (from, to) = (-0.9f32, 4.2f32);
    let pts: Vec<Pos2> = (0..=16)
        .map(|i| {
            let a = from + (to - from) * i as f32 / 16.0;
            c + Vec2::new(a.cos(), a.sin()) * r
        })
        .collect();
    let stroke = Stroke::new(1.5, ink);
    painter.add(Shape::line(pts, stroke));
    // The head, on the start of the arc, pointing back along it.
    let tip = c + Vec2::new(from.cos(), from.sin()) * r;
    let back = Vec2::new(-from.sin(), from.cos());
    let out = Vec2::new(from.cos(), from.sin());
    painter.line_segment([tip, tip + (back * -1.0 + out) * 2.6], stroke);
    painter.line_segment([tip, tip + (back * -1.0 - out) * 2.6], stroke);
}

/// The compare's mark: a square split down the middle, the left half
/// filled — the picture as it was beside the picture as it is.
fn compare_glyph(painter: &Painter, c: Pos2, ink: Color32) {
    let r = 5.5;
    let square = Rect::from_center_size(c, Vec2::splat(2.0 * r));
    let stroke = Stroke::new(1.5, ink);
    painter.rect_filled(
        Rect::from_min_max(square.min, Pos2::new(c.x, square.max.y)),
        0.0,
        ink,
    );
    painter.rect_stroke(square, 1.5, stroke, StrokeKind::Middle);
    painter.line_segment(
        [Pos2::new(c.x, square.min.y), Pos2::new(c.x, square.max.y)],
        stroke,
    );
}

/// Close's mark: an ×, at the reset mark's size and weight.
fn close_glyph(painter: &Painter, c: Pos2, ink: Color32) {
    let r = 4.5;
    let stroke = Stroke::new(1.5, ink);
    painter.line_segment([c + Vec2::new(-r, -r), c + Vec2::new(r, r)], stroke);
    painter.line_segment([c + Vec2::new(-r, r), c + Vec2::new(r, -r)], stroke);
}

/// The pipette's mark: a dropper held at a slant, bulb up and right.
fn pipette_glyph(painter: &Painter, c: Pos2, ink: Color32) {
    let along = Vec2::new(1.0, -1.0) / std::f32::consts::SQRT_2;
    let tip = c - along * 6.5;
    let neck = c + along * 2.5;
    painter.line_segment([tip, neck], Stroke::new(2.0, ink));
    painter.line_segment(
        [
            neck + Vec2::new(-along.y, along.x) * 3.0,
            neck - Vec2::new(-along.y, along.x) * 3.0,
        ],
        Stroke::new(1.5, ink),
    );
    painter.circle_filled(c + along * 5.0, 2.6, ink);
}

/// The lifted chip under the pointer.
fn chip_rect(pos: Pos2, grab: Vec2) -> Rect {
    Rect::from_min_size(pos - grab, CHIP)
}

/// `rect` depressed by `t`: a fixed few points narrower, squashed a little
/// in height, and nudged down.
fn depressed(rect: Rect, t: f32) -> Rect {
    let dx = (rect.width() * 0.04).min(3.0) * t;
    let dy = rect.height() * 0.06 * t;
    rect.shrink2(Vec2::new(dx, dy)).translate(Vec2::new(0.0, t))
}

/// A section's fold mark: pointing down when open, turning to point right
/// as it folds (`folded` 0–1).
fn chevron(painter: &Painter, c: Pos2, folded: f32, ink: Color32) {
    let angle = -std::f32::consts::FRAC_PI_2 * folded;
    let (s, co) = angle.sin_cos();
    let rot = |v: Vec2| c + Vec2::new(v.x * co - v.y * s, v.x * s + v.y * co);
    let pts = [
        rot(Vec2::new(-4.0, -2.0)),
        rot(Vec2::new(0.0, 2.0)),
        rot(Vec2::new(4.0, -2.0)),
    ];
    painter.line_segment([pts[0], pts[1]], Stroke::new(1.5, ink));
    painter.line_segment([pts[1], pts[2]], Stroke::new(1.5, ink));
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The eased alpha of a fade [`FADE_STOPS`] stops long, from 1 at the edge
/// it starts on to 0: a smoothstep, flat at both ends, so the fade has no
/// line where it begins or ends.
fn fade_alphas() -> [f32; FADE_STOPS] {
    std::array::from_fn(|i| 1.0 - smoothstep(i as f32 / (FADE_STOPS - 1) as f32))
}

/// The panel's ground fading over the list's top or bottom edge, where the
/// list carries on past it.
fn fade(painter: &Painter, body: Rect, top: bool) {
    let mut mesh = Mesh::default();
    for (i, a) in fade_alphas().into_iter().enumerate() {
        let t = i as f32 / (FADE_STOPS - 1) as f32;
        let y = if top {
            body.min.y + FADE * t
        } else {
            body.max.y - FADE * t
        };
        let c = PANEL_BG.gamma_multiply(a);
        mesh.colored_vertex(Pos2::new(body.min.x, y), c);
        mesh.colored_vertex(Pos2::new(body.max.x, y), c);
        if i > 0 {
            let b = (2 * i) as u32;
            mesh.add_triangle(b - 2, b - 1, b);
            mesh.add_triangle(b - 1, b, b + 1);
        }
    }
    painter.add(Shape::mesh(mesh));
}

/// An eased drop shadow around `rect`, a little below it: rings from the
/// outside in, each adding what an ease curve gains toward the edge, so the
/// shadow dissolves rather than ending in a band — every ring concentric
/// with the shape.
fn shadow(painter: &Painter, rect: Rect, radius: f32) {
    const STEPS: usize = 14;
    let strongest = 0.42;
    let mut below = 0.0f32;
    for k in 1..=STEPS {
        let t = k as f32 / STEPS as f32;
        let reach = smoothstep(t) * strongest;
        // Over what is already there, so the rings composite to `reach`.
        let alpha = ((reach - below) / (1.0 - below)).clamp(0.0, 1.0);
        below = reach;
        let spread = SHADOW * (1.0 - t);
        let ring = rect.expand(spread).translate(Vec2::new(0.0, 3.0));
        painter.rect_filled(ring, radius + spread, Color32::BLACK.gamma_multiply(alpha));
    }
}

/// A glow at a stage edge the panel would dock to, `color` fading to
/// transparent away from the edge along an eased curve sampled at 16 stops.
fn eased_strip(painter: &Painter, rect: Rect, side: Side, color: Color32, strongest: f32) {
    const STOPS: usize = 16;
    let mut mesh = Mesh::default();
    for i in 0..STOPS {
        let t = i as f32 / (STOPS - 1) as f32;
        let x = match side {
            Side::Left => rect.min.x + rect.width() * t,
            Side::Right => rect.max.x - rect.width() * t,
        };
        let c = color.gamma_multiply(strongest * smoothstep(1.0 - t));
        mesh.colored_vertex(Pos2::new(x, rect.min.y), c);
        mesh.colored_vertex(Pos2::new(x, rect.max.y), c);
        if i > 0 {
            let b = (2 * i) as u32;
            mesh.add_triangle(b - 2, b - 1, b);
            mesh.add_triangle(b - 1, b, b + 1);
        }
    }
    painter.add(Shape::mesh(mesh));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::grade::{GRADE_ROWS, SLIDERS};
    use std::path::Path;

    fn window() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(875.0, 600.0))
    }

    fn still() -> EditState {
        EditState::new(Path::new("/tmp/x.png"), Media::Still)
    }

    /// A panel with the default layout, never read from disk.
    fn panel() -> Panel {
        Panel {
            layout: Some(Layout::default()),
            ..Panel::default()
        }
    }

    fn at(pos: Pos2) -> Pointer {
        Pointer {
            pos: Some(pos),
            ..Pointer::default()
        }
    }

    fn press(pos: Pos2) -> Pointer {
        Pointer {
            pos: Some(pos),
            down: true,
            pressed: true,
            ..Pointer::default()
        }
    }

    fn drag(pos: Pos2) -> Pointer {
        Pointer {
            pos: Some(pos),
            down: true,
            ..Pointer::default()
        }
    }

    fn track(panel: &Panel, state: &EditState, row: usize) -> slider::RowGeom {
        let (g, list) = laid_out(panel, state, window());
        row_geom(&g, &list, panel.scroll, row).expect("the row is shown")
    }

    /// The panel as `pointer` lays it out in `w`.
    fn laid_out(panel: &Panel, state: &EditState, w: Rect) -> (Geometry, Vec<Placed>) {
        let layout = panel
            .shown_layout(w)
            .map_or_else(|| panel.layout_ref(), |(l, _)| l);
        let (l, r) = content_x(panel_rect(w, &layout, 0.0));
        let show = Show {
            media: state.media,
            band: panel.band,
            wide: chips_wide(r - l),
        };
        let list = items(&show, &layout);
        (geometry(w, &layout, fit_height(&list)), list)
    }

    fn find(list: &[Placed], item: Item) -> Placed {
        *list.iter().find(|p| p.item == item).expect("on the list")
    }

    fn row_of(label: &str) -> usize {
        SLIDERS
            .iter()
            .position(|s| s.label == label)
            .expect("a slider")
    }

    /// The sliders the keys walk, the chips left out.
    fn row_order(show: &Show, layout: &Layout) -> Vec<usize> {
        focus_order(show, layout)
            .into_iter()
            .filter_map(|s| match s {
                Stop::Row(r) => Some(r),
                Stop::Chips => None,
            })
            .collect()
    }

    fn show(media: Media) -> Show {
        Show {
            media,
            band: 0,
            wide: true,
        }
    }

    fn heads(media: Media) -> Vec<&'static str> {
        items(&show(media), &Layout::default())
            .iter()
            .filter_map(|p| match p.item {
                Item::Head(si) => Some(SECTIONS[si].title),
                _ => None,
            })
            .collect()
    }

    /// Every slider block names a slider, a still shows every slider exactly
    /// once and the selected band's three mixer rows; a clip the eight grade
    /// rows, and no histogram, mixer, detail or effects.
    #[test]
    fn the_section_table_shows_each_slider_once() {
        for section in SECTIONS {
            for b in section.blocks {
                if let Block::Slider(id) = b {
                    assert!(SLIDERS.iter().any(|s| s.label == *id), "{id}");
                }
            }
        }
        let d = Layout::default();
        let mut rows = row_order(&show(Media::Still), &d);
        assert_eq!(rows.len(), SLIDERS.len() + 3);
        rows.sort_unstable();
        rows.dedup();
        assert_eq!(rows.len(), SLIDERS.len() + 3, "a slider shown twice");
        for media in [Media::Video, Media::Animated] {
            let rows = row_order(&show(media), &d);
            assert_eq!(rows.len(), GRADE_ROWS, "{media:?}");
            assert_eq!(heads(media), ["light", "colour"], "{media:?}");
            let list = items(&show(media), &d);
            assert!(
                !list
                    .iter()
                    .any(|p| matches!(p.item, Item::Custom(_) | Item::Chips)),
                "{media:?}: no histogram, no chips"
            );
        }
        // The panel's order, not the list's.
        let names: Vec<&str> = row_order(&show(Media::Still), &d)
            .into_iter()
            .map(|r| grade::slider(r).expect("a row").label)
            .collect();
        assert_eq!(
            names,
            [
                "exposure",
                "contrast",
                "highlights",
                "shadows",
                "temperature",
                "tint",
                "vibrance",
                "saturation",
                "hue",
                "saturation",
                "luminance",
                "sharpen",
                "noise",
                "pop",
                "vignette"
            ]
        );
    }

    /// A still — RAW or not — has the histogram on top and the five sections
    /// under it in the order the eye works; the two differ only in the
    /// detail pair's range, which is the source's.
    #[test]
    fn a_still_shows_the_histogram_mixer_and_detail() {
        let list = items(&show(Media::Still), &Layout::default());
        assert_eq!(list[0].item, Item::Custom("histogram"));
        assert!((list[0].h - HISTOGRAM_BLOCK).abs() < 1e-3);
        assert_eq!(
            heads(Media::Still),
            ["light", "colour", "colour mixer", "detail", "effects"]
        );
        let mixer = list
            .iter()
            .position(|p| p.item == Item::Head(2))
            .expect("the mixer");
        assert_eq!(list[mixer + 1].item, Item::Chips);

        let sharpen = row_of("sharpen");
        for (detail, low) in [
            (dlv_doc::grade::RAW_DETAIL_RANGE, -1.0),
            (dlv_doc::grade::SRGB_DETAIL_RANGE, 0.0),
        ] {
            let mut p = panel();
            p.set_source(Source {
                detail,
                ..Source::default()
            });
            let mut s = still();
            // Below the fold of a 600 pt window: scrolled to, as the arrows
            // would.
            p.pointer(window(), &mut s, &at(Pos2::ZERO));
            p.reveal(Media::Still, Stop::Row(sharpen));
            let t = track(&p, &s, sharpen).track;
            p.pointer(window(), &mut s, &press(t.left_center()));
            p.pointer(window(), &mut s, &at(t.left_center()));
            assert_eq!(s.doc.finish.sharpen, low, "{detail:?}");
            p.pointer(window(), &mut s, &press(t.right_center()));
            p.pointer(window(), &mut s, &at(t.right_center()));
            assert_eq!(s.doc.finish.sharpen, 2.0);
        }
    }

    /// Folding a section takes its rows out of the list and out of the
    /// arrows' walk; its header stays.
    #[test]
    fn a_folded_section_keeps_its_header_and_loses_its_rows() {
        let mut l = Layout::default();
        let still = show(Media::Still);
        let all = focus_order(&still, &l).len();
        let open = content_height(&items(&still, &l));
        l.toggle_collapsed("colour");
        let list = items(&still, &l);
        let folded = content_height(&list);
        assert!((open - folded - 4.0 * slider::ROW - SECTION_GAP).abs() < 1e-3);
        assert!(list.iter().any(|p| p.item == Item::Head(1)));
        assert!(!row_order(&still, &l).contains(&row_of("tint")));
        assert_eq!(focus_order(&still, &l).len(), all - 4);
    }

    /// A chip picks its band, and the three rows under it are that band's —
    /// a focus on one of them follows to the new band. A double-click puts
    /// the band back in one undo step, and the chips never shrink under a
    /// touch target, wrapping to two rows when eight do not fit.
    #[test]
    fn the_chips_pick_the_band_the_mixer_rows_edit() {
        let mut p = panel();
        let mut s = still();
        // One frame laid out, so the panel has measured its chips.
        p.pointer(window(), &mut s, &at(Pos2::ZERO));
        assert!(p.wide, "eight fit in the default sidebar");
        let (g, list) = laid_out(&p, &s, window());
        let chips = find(&list, Item::Chips);
        let cells = chip_cells(item_rect(&g, &chips, p.scroll), p.wide);
        assert!(cells
            .iter()
            .all(|c| c.width() >= CHIP_CELL - 1e-3 && c.height() >= CHIP_CELL));
        s.grade_row = grade::mix_row(0, 1);
        let blue = cells[5].center();
        p.pointer(window(), &mut s, &press(blue));
        p.pointer(window(), &mut s, &at(blue));
        assert_eq!(p.band, 5);
        assert_eq!(s.grade_row, grade::mix_row(5, 1), "the focus followed");
        p.reveal(Media::Still, Stop::Row(grade::mix_row(5, 1)));
        let (g, list) = laid_out(&p, &s, window());
        let sat = find(&list, Item::Row(grade::mix_row(5, 1)));
        let t = slider::geometry(item_rect(&g, &sat, p.scroll)).track;
        p.pointer(window(), &mut s, &press(t.right_center()));
        p.pointer(window(), &mut s, &at(t.right_center()));
        assert_eq!(s.doc.finish.mixer.bands[5].sat, 1.0, "blue's saturation");
        assert_eq!(s.doc.finish.mixer.bands[0].sat, 0.0);
        // A double-click on the chip: the band goes back, as one step.
        let chips = find(&list, Item::Chips);
        let blue = chip_cells(item_rect(&g, &chips, p.scroll), p.wide)[5].center();
        p.pointer(window(), &mut s, &press(blue));
        let double = Pointer {
            double: true,
            ..at(blue)
        };
        p.pointer(window(), &mut s, &double);
        assert_eq!(s.doc.finish.mixer.bands[5], dlv_doc::grade::Band::default());
        assert!(s.undo());
        assert_eq!(s.doc.finish.mixer.bands[5].sat, 1.0);

        // A narrow sidebar: two rows of four, every one still a full target.
        let mut narrow = panel();
        narrow.layout().sidebar_width = *layout::SIDEBAR.start();
        let (g, list) = laid_out(&narrow, &s, window());
        narrow.pointer(window(), &mut s, &at(Pos2::ZERO));
        assert!(!narrow.wide);
        let chips = find(&list, Item::Chips);
        assert!((chips.h - chips_height(false)).abs() < 1e-3);
        let cells = chip_cells(item_rect(&g, &chips, 0.0), false);
        assert!(cells
            .iter()
            .all(|c| c.width() >= CHIP_CELL && c.height() >= CHIP_CELL));
        assert!(cells[4].min.y > cells[3].min.y, "a second row");
    }

    /// The header's button puts the grade and the finish back as one undo
    /// step and leaves the crop alone; the histogram and the pipette are
    /// requests the app answers.
    #[test]
    fn the_panels_buttons_reset_and_ask() {
        let mut p = panel();
        let mut s = still();
        s.doc.grade.exposure = 1.0;
        s.doc.finish.mixer.bands[2].hue = 0.4;
        s.doc.crop = Some(dlv_doc::edit::Rect::from_size(10.0, 10.0));
        let (g, list) = laid_out(&p, &s, window());
        let reset = reset_rect(g.header).center();
        p.pointer(window(), &mut s, &press(reset));
        p.pointer(window(), &mut s, &at(reset));
        assert!(Look::of(&s.doc).is_identity());
        assert!(s.doc.crop.is_some(), "the crop is not a look");
        assert!(s.undo(), "one step");
        assert_eq!(s.doc.grade.exposure, 1.0);
        assert_eq!(s.doc.finish.mixer.bands[2].hue, 0.4);
        assert!(!s.undo());

        let hist = histogram_rect(&g, &find(&list, Item::Custom("histogram")), p.scroll).center();
        p.pointer(window(), &mut s, &press(hist));
        p.pointer(window(), &mut s, &at(hist));
        assert_eq!(
            p.take_requests(),
            Requests {
                clipping: true,
                pick: false,
                close: false,
            }
        );
        assert_eq!(p.take_requests(), Requests::default(), "asked once");
        let colour = list
            .iter()
            .find(|q| q.item == Item::Head(1))
            .expect("the colour header");
        let pipette = pipette_rect(&g, colour, p.scroll).center();
        p.pointer(window(), &mut s, &press(pipette));
        p.pointer(window(), &mut s, &at(pipette));
        assert!(p.take_requests().pick);
        assert!(
            !p.layout_ref().is_collapsed("colour"),
            "the pipette is not the fold"
        );
    }

    /// A RAW's temperature reads in Kelvin to the nearest 50; typed, a number
    /// from 1000 up is Kelvin there and the slider's own value below it, and
    /// on any other source it is always the slider's own.
    #[test]
    fn a_raws_temperature_reads_and_types_in_kelvin() {
        assert_eq!(kelvin_text(5212.0).as_deref(), Some("5200 K"));
        assert_eq!(kelvin_text(5226.0).as_deref(), Some("5250 K"));
        assert_eq!(kelvin_text(3000.0).as_deref(), Some("3000 K"));
        assert_eq!(kelvin_text(f32::NAN), None);
        assert_eq!(kelvin_text(0.0), None);
        let to_slider = |k: f32| (k - 5000.0) / 1000.0;
        assert!((typed_temperature(6000.0, Some(&to_slider)) - 1.0).abs() < 1e-9);
        assert!((typed_temperature(1000.0, Some(&to_slider)) + 4.0).abs() < 1e-9);
        assert_eq!(
            typed_temperature(0.5, Some(&to_slider)),
            0.5,
            "a slider value"
        );
        assert_eq!(typed_temperature(-2.0, Some(&to_slider)), -2.0);
        assert_eq!(typed_temperature(6000.0, None), 6000.0, "not a RAW");
        // Not a RAW: the plain number, and a big one clamps.
        let mut p = panel();
        let mut s = still();
        let v = track(&p, &s, row_of("temperature")).value_hit.center();
        p.pointer(window(), &mut s, &press(v));
        p.pointer(window(), &mut s, &at(v));
        p.type_text("5200");
        p.commit_typing(&mut s);
        assert_eq!(s.doc.grade.temperature, 3.0);
        let row = grade::slider(row_of("temperature")).expect("a row");
        assert_eq!(p.row_text(row, &Look::of(&s.doc)), "+3.00");
    }

    /// A press anywhere on the track jumps the knob there; the drag keeps
    /// following off the row, off the panel and off the end — never moving
    /// a different row — and the whole drag is one undo step.
    #[test]
    fn a_drag_is_captured_from_press_to_release() {
        let mut p = panel();
        let mut s = still();
        let exposure = row_of("exposure");
        let t = track(&p, &s, exposure).track;
        assert!(p.pointer(window(), &mut s, &press(t.center())).is_some());
        assert_eq!(s.doc.grade.exposure, 0.0, "the middle of −3…3");
        // Down onto the contrast row, and on over the picture.
        let below = Pos2::new(t.left() + t.width() * 0.75, t.center().y + slider::ROW);
        assert_eq!(
            p.pointer(window(), &mut s, &drag(below)),
            Some(CursorIcon::Grabbing)
        );
        assert!((s.doc.grade.exposure - 1.5).abs() < 1e-9);
        assert_eq!(s.doc.grade.contrast, 1.0, "contrast never moved");
        let far = Pos2::new(t.right() + 300.0, 500.0);
        assert!(p.pointer(window(), &mut s, &drag(far)).is_some());
        assert_eq!(s.doc.grade.exposure, 3.0);
        let Some(Capture::Slider { stretch, .. }) = p.capture else {
            panic!("the drag let go");
        };
        assert!(
            stretch > 0.0 && stretch <= 24.0,
            "the rubber band: {stretch}"
        );
        // Let go out there: the spring takes over and the drag is over.
        assert!(p.pointer(window(), &mut s, &at(far)).is_some());
        assert!(p.capture.is_none() && p.spring.is_some());
        // One undo step for the whole drag.
        assert!(s.undo());
        assert_eq!(s.doc.grade.exposure, 0.0);
        assert!(!s.undo());
        // Over the picture now, the panel does not want the pointer.
        assert_eq!(
            p.pointer(window(), &mut s, &at(Pos2::new(100.0, 100.0))),
            None
        );
    }

    /// A drag that begins on the picture is the picture's, even across
    /// the panel.
    #[test]
    fn a_press_on_the_picture_is_never_the_panels() {
        let mut p = panel();
        let mut s = still();
        let t = track(&p, &s, 0).track;
        assert_eq!(
            p.pointer(window(), &mut s, &press(Pos2::new(100.0, 100.0))),
            None
        );
        assert_eq!(p.pointer(window(), &mut s, &drag(t.center())), None);
        assert_eq!(s.doc.grade.exposure, 0.0);
        assert_eq!(
            p.pointer(window(), &mut s, &at(t.center())),
            Some(CursorIcon::Grab)
        );
    }

    #[test]
    fn shift_makes_a_drag_fine() {
        let mut p = panel();
        let mut s = still();
        let t = track(&p, &s, 0).track;
        p.pointer(window(), &mut s, &press(t.center()));
        let fine = Pointer {
            shift: true,
            ..drag(t.center() + Vec2::new(t.width() / 2.0, 0.0))
        };
        p.pointer(window(), &mut s, &fine);
        // Half the track is 3 stops; fine, it is a fifth of that.
        assert!(
            (s.doc.grade.exposure - 0.6).abs() < 1e-9,
            "{}",
            s.doc.grade.exposure
        );
    }

    #[test]
    fn alt_or_a_double_click_puts_one_row_back() {
        let mut p = panel();
        let mut s = still();
        let t = track(&p, &s, 0).track;
        p.pointer(window(), &mut s, &press(t.right_center()));
        p.pointer(window(), &mut s, &at(t.right_center()));
        assert_eq!(s.doc.grade.exposure, 3.0);
        let alt = Pointer {
            alt: true,
            ..press(t.left_center())
        };
        p.pointer(window(), &mut s, &alt);
        assert_eq!(s.doc.grade.exposure, 0.0, "Alt resets, it does not move");
        p.pointer(window(), &mut s, &at(t.left_center()));
        // A double-click: the second release resets.
        p.pointer(window(), &mut s, &press(t.right_center()));
        let double = Pointer {
            double: true,
            ..at(t.right_center())
        };
        p.pointer(window(), &mut s, &double);
        assert_eq!(s.doc.grade.exposure, 0.0);
    }

    #[test]
    fn a_click_on_the_number_types_one() {
        let mut p = panel();
        let mut s = still();
        let v = track(&p, &s, row_of("tint")).value_hit.center();
        p.pointer(window(), &mut s, &press(v));
        p.pointer(window(), &mut s, &at(v));
        assert!(p.is_typing());
        assert_eq!(s.grade_row, row_of("tint"));
        p.type_text("−1,25x");
        p.commit_typing(&mut s);
        assert!((s.doc.grade.tint + 1.25).abs() < 1e-12);
        // Esc: nothing changes.
        p.pointer(window(), &mut s, &press(v));
        p.pointer(window(), &mut s, &at(v));
        p.type_text("2");
        p.cancel_typing();
        p.commit_typing(&mut s);
        assert!((s.doc.grade.tint + 1.25).abs() < 1e-12);
        // A press elsewhere lands what was typed.
        p.pointer(window(), &mut s, &press(v));
        p.pointer(window(), &mut s, &at(v));
        p.type_text("0.5");
        p.pointer(window(), &mut s, &press(Pos2::new(100.0, 100.0)));
        assert!(!p.is_typing());
        assert!((s.doc.grade.tint - 0.5).abs() < 1e-12);
    }

    /// The wheel over the panel scrolls it (and nothing else), inside its
    /// ends; a click on a section's header folds it.
    #[test]
    fn the_wheel_scrolls_the_list_and_a_header_folds_its_section() {
        let mut p = panel();
        let mut s = still();
        let short = Rect::from_min_size(Pos2::ZERO, Vec2::new(875.0, 260.0));
        let (g, list) = laid_out(&p, &s, short);
        let wheel = Pointer {
            scroll: -10_000.0,
            ..at(g.body.center())
        };
        assert!(p.pointer(short, &mut s, &wheel).is_some());
        let max = content_height(&list) - g.body.height();
        assert!(
            max > 0.0 && (p.scroll - max).abs() < 1e-3,
            "{} / {max}",
            p.scroll
        );
        p.scroll = 0.0;
        let head = list
            .iter()
            .find(|q| q.item == Item::Head(0))
            .map(|q| head_rect(&g, q, 0.0).center())
            .expect("the light header");
        s.grade_row = row_of("contrast");
        p.pointer(short, &mut s, &press(head));
        p.pointer(short, &mut s, &at(head));
        assert!(p.layout_ref().is_collapsed("light"));
        assert_eq!(
            s.grade_row,
            row_of("temperature"),
            "the focus left the fold"
        );
        assert!(p.dirty);
    }

    #[test]
    fn the_arrows_walk_the_panels_order() {
        let mut p = panel();
        let mut s = still();
        p.focus(&mut s, 1);
        assert_eq!(SLIDERS[s.grade_row].label, "contrast");
        p.focus(&mut s, 1);
        assert_eq!(SLIDERS[s.grade_row].label, "highlights");
        p.focus(&mut s, -3);
        assert_eq!(SLIDERS[s.grade_row].label, "vignette", "it wraps");
    }

    /// Past the threshold the header lifts the panel; a drop at the left
    /// edge docks it there, `Esc` puts it back.
    #[test]
    fn the_header_moves_the_panel() {
        let mut p = panel();
        let mut s = still();
        let (g, list) = laid_out(&p, &s, window());
        let h = g.header.center();
        p.pointer(window(), &mut s, &press(h));
        p.pointer(window(), &mut s, &drag(h + Vec2::new(-3.0, 0.0)));
        assert!(!p.dragging(), "a twitch is not a move");
        p.pointer(window(), &mut s, &drag(Pos2::new(10.0, 300.0)));
        assert!(p.dragging());
        p.pointer(window(), &mut s, &at(Pos2::new(10.0, 300.0)));
        assert_eq!(p.layout_ref().place, Place::DockLeft);
        assert!(p.settle.is_some() && p.dirty);

        // Into the middle: it floats there.
        let g = geometry(window(), &p.layout_ref(), fit_height(&list));
        let h = g.header.center();
        p.pointer(window(), &mut s, &press(h));
        p.pointer(window(), &mut s, &drag(Pos2::new(450.0, 200.0)));
        p.pointer(window(), &mut s, &at(Pos2::new(450.0, 200.0)));
        let Place::Float(f) = p.layout_ref().place else {
            panic!("it did not float");
        };
        let r = layout::open_rect(&f, window(), fit_height(&list));
        assert!(window().contains_rect(r));
        assert!(r.contains(Pos2::new(450.0, 200.0)), "under the pointer");
        assert_eq!(p.stage(window()), window(), "a window takes nothing");

        // Moved again and cancelled: back where it was.
        let before = p.layout_ref().place;
        let g = geometry(window(), &p.layout_ref(), fit_height(&list));
        p.pointer(window(), &mut s, &press(g.header.center()));
        p.pointer(window(), &mut s, &drag(Pos2::new(860.0, 300.0)));
        assert!(p.dragging());
        p.cancel_drag();
        assert_eq!(p.layout_ref().place, before);
        assert!(!p.dragging());
        assert!(p
            .pointer(window(), &mut s, &drag(Pos2::new(860.0, 300.0)))
            .is_some());
        p.pointer(window(), &mut s, &at(Pos2::new(860.0, 300.0)));
        assert_eq!(
            p.layout_ref().place,
            before,
            "the release after Esc drops nothing"
        );
    }

    /// A docked panel's edge resizes it within its range, and a
    /// double-click on it puts the default back.
    #[test]
    fn the_sidebar_edge_resizes_it() {
        let mut p = panel();
        let mut s = still();
        let edge_x = 875.0 - layout::SIDEBAR_W;
        let e = Pos2::new(edge_x, 300.0);
        p.pointer(window(), &mut s, &press(e));
        p.pointer(window(), &mut s, &drag(e + Vec2::new(-80.0, 0.0)));
        assert_eq!(p.layout_ref().sidebar_width, layout::SIDEBAR_W + 80.0);
        p.pointer(window(), &mut s, &drag(e + Vec2::new(-900.0, 0.0)));
        assert_eq!(p.layout_ref().sidebar_width, *layout::SIDEBAR.end());
        p.pointer(window(), &mut s, &at(e + Vec2::new(-900.0, 0.0)));
        assert!(p.capture.is_none());
        assert_eq!(p.layout_ref().sidebar_width, *layout::SIDEBAR.end());
        assert_eq!(p.stage(window()).width(), 875.0 - *layout::SIDEBAR.end());
        let e = Pos2::new(875.0 - p.layout_ref().sidebar_width, 300.0);
        p.pointer(window(), &mut s, &press(e));
        let double = Pointer {
            double: true,
            ..at(e)
        };
        p.pointer(window(), &mut s, &double);
        assert_eq!(p.layout_ref().sidebar_width, layout::SIDEBAR_W);
    }

    /// Whatever the panel holds when something else takes the pointer is
    /// let go without being acted on — a slider sets nothing more, an armed
    /// button is not pressed — and a button still down when the pointer
    /// comes back is not the panel's. A press that begins on it then is.
    #[test]
    fn a_held_press_does_not_survive_a_modal() {
        let mut p = panel();
        let mut s = still();
        let t = track(&p, &s, row_of("exposure")).track;
        p.pointer(window(), &mut s, &press(t.center()));
        p.pointer(
            window(),
            &mut s,
            &drag(t.center() + Vec2::new(t.width() / 4.0, 0.0)),
        );
        let held = s.doc.grade.exposure;
        assert!((held - 1.5).abs() < 1e-9, "{held}");
        // A menu goes up over the drag, the button still down.
        p.yield_pointer(true);
        assert!(p.capture.is_none());
        // Back, still down, further along the track: nothing moves.
        assert_eq!(p.pointer(window(), &mut s, &drag(t.right_center())), None);
        assert_eq!(s.doc.grade.exposure, held);
        // …and the release over the panel is no release of anything.
        assert_eq!(
            p.pointer(window(), &mut s, &at(t.right_center())),
            Some(CursorIcon::Grab)
        );
        assert_eq!(s.doc.grade.exposure, held);
        // A press that starts on the panel now is its own.
        p.pointer(window(), &mut s, &press(t.right_center()));
        p.pointer(window(), &mut s, &at(t.right_center()));
        assert_eq!(s.doc.grade.exposure, 3.0);

        // The reset, armed by a press and let go of over itself once the
        // modal has come and gone: not pressed.
        let (g, _) = laid_out(&p, &s, window());
        let reset = reset_rect(g.header).center();
        p.pointer(window(), &mut s, &press(reset));
        assert_eq!(p.capture, Some(Capture::Button(Hot::Reset)));
        p.yield_pointer(true);
        p.yield_pointer(true);
        p.pointer(window(), &mut s, &at(reset));
        assert_eq!(s.doc.grade.exposure, 3.0, "the armed reset was not pressed");
        // A press made while the modal had the pointer, and held as it went:
        // not the panel's either.
        p.yield_pointer(false);
        p.yield_pointer(true);
        assert_eq!(p.pointer(window(), &mut s, &drag(reset)), None);
        p.pointer(window(), &mut s, &at(reset));
        assert_eq!(s.doc.grade.exposure, 3.0);

        // A move under way goes back where it began.
        let before = p.layout_ref().place;
        let h = g.header.center();
        p.pointer(window(), &mut s, &press(h));
        p.pointer(window(), &mut s, &drag(Pos2::new(450.0, 200.0)));
        assert!(p.dragging());
        p.yield_pointer(true);
        assert!(!p.dragging());
        p.pointer(window(), &mut s, &at(Pos2::new(450.0, 200.0)));
        assert_eq!(p.layout_ref().place, before, "nothing dropped");
    }

    /// In a window narrower than NARROW the docked panel floats inside it
    /// and still works — its sliders move — but its header and its grip are
    /// not handles, and the place it belongs stays the dock. Too small for
    /// the panel, it is not shown and takes no pointer.
    #[test]
    fn a_narrow_window_shows_the_docked_panel_floating() {
        let mut p = panel();
        let mut s = still();
        let narrow = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 600.0));
        assert!(p.shown(narrow));
        assert_eq!(p.stage(narrow), narrow, "the picture keeps the window");
        let saved = p.layout_ref();
        let (g, list) = laid_out(&p, &s, narrow);
        assert!(g.docked.is_none());
        assert!(narrow.contains_rect(g.rect));
        let row = find(&list, Item::Row(row_of("exposure")));
        let t = slider::geometry(item_rect(&g, &row, 0.0)).track;
        p.pointer(narrow, &mut s, &press(t.right_center()));
        p.pointer(narrow, &mut s, &at(t.right_center()));
        assert_eq!(s.doc.grade.exposure, 3.0);
        // The header does not lift it.
        let h = g.header.center();
        p.pointer(narrow, &mut s, &press(h));
        p.pointer(narrow, &mut s, &drag(Pos2::new(10.0, 300.0)));
        assert!(!p.dragging());
        p.pointer(narrow, &mut s, &at(Pos2::new(10.0, 300.0)));
        // Nor does the corner where a floating window's grip would be
        // resize it.
        let corner = g.grip.expect("a floating window's corner").center();
        p.pointer(narrow, &mut s, &press(corner));
        p.pointer(narrow, &mut s, &drag(corner + Vec2::new(-80.0, -200.0)));
        p.pointer(narrow, &mut s, &at(corner + Vec2::new(-80.0, -200.0)));
        assert_eq!(p.layout_ref(), saved, "nothing it was saved with moved");
        // Wide again: docked, and the stage gives up the sidebar.
        assert_eq!(p.stage(window()).width(), 875.0 - layout::SIDEBAR_W);

        let tiny = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 600.0));
        assert!(!p.shown(tiny));
        assert_eq!(p.stage(tiny), tiny);
        assert_eq!(
            p.pointer(tiny, &mut s, &press(Pos2::new(100.0, 100.0))),
            None
        );
    }

    #[test]
    fn the_scroll_fades_are_eased_not_two_stop() {
        let a = fade_alphas();
        assert!(a.len() >= 12 && a.len() <= 16);
        assert_eq!(a[0], 1.0);
        assert!(a[a.len() - 1].abs() < 1e-6);
        // Flat at both ends: the first and last steps are the smallest.
        let steps: Vec<f32> = a.windows(2).map(|w| w[0] - w[1]).collect();
        let steepest = steps.iter().cloned().fold(0.0f32, f32::max);
        assert!(steps[0] < steepest / 2.0 && steps[steps.len() - 1] < steepest / 2.0);
    }

    /// The chips are a stop of their own, between the colour section's last
    /// row and the mixer's hue; on them ←/→ pick the colour beside, stopping
    /// at the ends, and the reset keys put the band back in one step.
    #[test]
    fn the_chips_take_the_focus_and_the_side_arrows_pick_a_colour() {
        let mut p = panel();
        let mut s = still();
        s.grade_row = row_of("saturation");
        p.focus(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Chips);
        p.focus(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(grade::mix_row(0, 0)), "on to the hue");
        p.focus(&mut s, -1);
        assert_eq!(p.stop(&s), Stop::Chips, "and back");
        p.step(&mut s, -1.0, dlv_doc::grade::SRGB_DETAIL_RANGE);
        assert_eq!(p.band, 0, "clamped, not wrapped");
        for _ in 0..10 {
            p.step(&mut s, 1.0, dlv_doc::grade::SRGB_DETAIL_RANGE);
        }
        assert_eq!(p.band, 7, "clamped at the far end too");
        p.step(&mut s, -5.0, dlv_doc::grade::SRGB_DETAIL_RANGE);
        assert_eq!(p.band, 6, "a coarse step is still one colour");
        assert!(Look::of(&s.doc).is_identity(), "no value moved");
        // Off the chips, the rows are the band the chips picked.
        p.focus(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(grade::mix_row(6, 0)));
        p.step(&mut s, 1.0, dlv_doc::grade::SRGB_DETAIL_RANGE);
        assert!(s.doc.finish.mixer.bands[6].hue > 0.0);
        s.doc.finish.mixer.bands[6].sat = 0.5;
        p.focus(&mut s, -1);
        assert!(!p.reset_key(&mut s, false, Instant::now()));
        assert_eq!(s.doc.finish.mixer.bands[6], dlv_doc::grade::Band::default());
        assert!(s.undo(), "one step");
        assert_eq!(s.doc.finish.mixer.bands[6].sat, 0.5);
        // A click on a track takes the focus off the chips.
        p.scroll = 0.0;
        let t = track(&p, &s, row_of("exposure")).track;
        p.pointer(window(), &mut s, &press(t.center()));
        p.pointer(window(), &mut s, &at(t.center()));
        assert_eq!(p.stop(&s), Stop::Row(row_of("exposure")));
        // A clip has no chips, and the walk passes them by.
        let mut clip = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        p.chips_focused = true;
        assert_eq!(p.stop(&clip), Stop::Row(clip.grade_row));
        p.focus(&mut clip, 1);
        assert!(!focus_order(&show(Media::Video), &Layout::default()).contains(&Stop::Chips));
    }

    /// `0` resets the focused row; a second `0` straight after it, the whole
    /// look as one more step; slower, it is the row again. `Backspace` is
    /// only ever the row.
    #[test]
    fn zero_twice_resets_the_look() {
        let mut p = panel();
        let mut s = still();
        s.doc.grade.exposure = 1.0;
        s.doc.grade.contrast = 1.4;
        s.doc.finish.sharpen = 0.5;
        let t0 = Instant::now();
        assert!(!p.reset_key(&mut s, true, t0));
        assert_eq!(s.doc.grade.exposure, 0.0, "the focused row");
        assert_eq!(s.doc.grade.contrast, 1.4);
        assert!(p.reset_key(&mut s, true, t0 + Duration::from_millis(400)));
        assert!(Look::of(&s.doc).is_identity(), "the whole look");
        assert!(s.undo());
        assert_eq!(s.doc.grade.contrast, 1.4, "one step for the look");
        assert_eq!(s.doc.finish.sharpen, 0.5);
        assert!(s.undo());
        assert_eq!(s.doc.grade.exposure, 1.0, "and one for the row");
        // Too slow: the row again, and nothing else.
        assert!(!p.reset_key(&mut s, true, t0 + Duration::from_secs(2)));
        assert!(!p.reset_key(&mut s, true, t0 + Duration::from_secs(4)));
        assert_eq!(s.doc.grade.contrast, 1.4);
        // Backspace twice is the row twice.
        s.grade_row = row_of("contrast");
        assert!(!p.reset_key(&mut s, false, t0));
        assert!(!p.reset_key(&mut s, false, t0 + Duration::from_millis(100)));
        assert_eq!(s.doc.finish.sharpen, 0.5);
    }

    /// `PgDn`/`PgUp` land on the first stop of the next or previous section,
    /// unfolding a folded one; `Home`/`End` on the ends; each keeps the
    /// focus in view of a short panel.
    #[test]
    fn the_page_keys_walk_the_sections() {
        let mut p = panel();
        let mut s = still();
        let short = Rect::from_min_size(Pos2::ZERO, Vec2::new(875.0, 300.0));
        p.pointer(short, &mut s, &at(Pos2::ZERO));
        p.layout().toggle_collapsed("colour mixer");
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("temperature")));
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Chips, "into the mixer");
        assert!(!p.layout_ref().is_collapsed("colour mixer"), "unfolded");
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("sharpen")));
        p.focus_section(&mut s, 5);
        assert_eq!(
            p.stop(&s),
            Stop::Row(row_of("pop")),
            "the last section, no further"
        );
        p.focus_section(&mut s, -1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("sharpen")));
        p.focus_end(&mut s, true);
        assert_eq!(p.stop(&s), Stop::Row(row_of("vignette")));
        let (g, list) = laid_out(&p, &s, short);
        let r = item_rect(&g, &find(&list, Item::Row(row_of("vignette"))), p.scroll);
        assert!(g.body.contains_rect(r), "scrolled into view");
        p.focus_end(&mut s, false);
        assert_eq!(p.stop(&s), Stop::Row(row_of("exposure")));
        assert_eq!(p.scroll, 0.0);
    }

    /// `Enter` opens the focused row's box on its value, all of it selected:
    /// the first key replaces it, `Enter` lands it, and an untouched box
    /// changes nothing — a rounded readout read back would.
    #[test]
    fn enter_types_into_the_focused_row() {
        let mut p = panel();
        let mut s = still();
        s.grade_row = row_of("tint");
        s.doc.grade.tint = 0.123;
        p.begin_typing(&s);
        assert!(p.is_typing());
        assert_eq!(p.typing.as_ref().map(|t| t.buffer.as_str()), Some("+0.12"));
        p.commit_typing(&mut s);
        assert_eq!(s.doc.grade.tint, 0.123, "untouched: nothing moved");
        p.begin_typing(&s);
        p.type_text("1");
        p.type_text(".5");
        assert_eq!(
            p.typing.as_ref().map(|t| t.buffer.as_str()),
            Some("1.5"),
            "replaced"
        );
        p.commit_typing(&mut s);
        assert_eq!(s.doc.grade.tint, 1.5);
        // Backspace on the selection clears it; Esc leaves the value alone.
        p.begin_typing(&s);
        p.backspace();
        assert_eq!(p.typing.as_ref().map(|t| t.buffer.as_str()), Some(""));
        p.type_text("2");
        p.cancel_typing();
        assert_eq!(s.doc.grade.tint, 1.5);
        assert_eq!(
            p.stop(&s),
            Stop::Row(row_of("tint")),
            "the focus is the row's"
        );
        // The chips have no number.
        p.chips_focused = true;
        p.begin_typing(&s);
        assert!(!p.is_typing());
    }

    /// The header's `×` asks the app to close the panel, and both header
    /// buttons answer a full 36 pt target without overlapping.
    #[test]
    fn the_close_button_asks_to_close() {
        let mut p = panel();
        let mut s = still();
        let (g, _) = laid_out(&p, &s, window());
        let close = close_rect(g.header);
        let reset = reset_rect(g.header);
        assert!(button_hit(close).width() >= 36.0 && button_hit(close).height() >= 36.0);
        assert!(!button_hit(close).intersects(button_hit(reset).shrink(0.01)));
        assert!(close.min.x > reset.max.x, "close at the far right");
        // Just under the header, still the button.
        let edge = Pos2::new(close.center().x, g.header.max.y + 1.0);
        p.pointer(window(), &mut s, &press(edge));
        p.pointer(window(), &mut s, &at(edge));
        assert!(p.take_requests().close);
    }

    /// `PgDn` anywhere in the last section is the panel's last row and
    /// `PgUp` anywhere in the first its first row; neither goes further, or
    /// wraps.
    #[test]
    fn the_page_keys_stop_at_the_panels_ends() {
        let mut p = panel();
        let mut s = still();
        s.grade_row = row_of("pop");
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("vignette")), "the last row");
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("vignette")), "and no further");
        s.grade_row = row_of("contrast");
        p.focus_section(&mut s, -1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("exposure")), "the first row");
        p.focus_section(&mut s, -1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("exposure")), "and no further");
        // Further in from the end, the page keys still walk the sections.
        s.grade_row = row_of("noise");
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("pop")));
        s.grade_row = row_of("tint");
        p.focus_section(&mut s, -1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("exposure")));
        // A clip's last section is the colour.
        let mut clip = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        clip.grade_row = row_of("tint");
        p.focus_section(&mut clip, 1);
        assert_eq!(p.stop(&clip), Stop::Row(row_of("saturation")));
    }

    /// Folded sections on the way to an end unfold as the page keys reach
    /// them, and the end is still the end.
    #[test]
    fn the_page_keys_unfold_on_the_way_to_the_ends() {
        let mut p = panel();
        let mut s = still();
        p.layout().toggle_collapsed("effects");
        p.layout().toggle_collapsed("light");
        s.grade_row = row_of("sharpen");
        p.focus_section(&mut s, 1);
        assert_eq!(
            p.stop(&s),
            Stop::Row(row_of("pop")),
            "into the folded last section"
        );
        assert!(!p.layout_ref().is_collapsed("effects"), "unfolded");
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("vignette")));
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("vignette")));
        s.grade_row = row_of("saturation");
        p.focus_section(&mut s, -1);
        assert_eq!(
            p.stop(&s),
            Stop::Row(row_of("exposure")),
            "into the folded first section"
        );
        assert!(!p.layout_ref().is_collapsed("light"), "unfolded");
        p.focus_section(&mut s, -1);
        assert_eq!(p.stop(&s), Stop::Row(row_of("exposure")));
        // The folded mixer between the colour and the detail is unfolded on
        // the way past it, one section at a time.
        p.layout().toggle_collapsed("colour mixer");
        s.grade_row = row_of("vibrance");
        p.focus_section(&mut s, 1);
        assert_eq!(p.stop(&s), Stop::Chips);
        assert!(!p.layout_ref().is_collapsed("colour mixer"));
    }

    /// Held, the compare is on for as long as it is held; let go of within
    /// [`COMPARE_TAP`] it stays on, until the next press — which turns it
    /// off and starts nothing, however long it is held.
    #[test]
    fn a_held_compare_ends_with_the_hold_and_a_tapped_one_stays() {
        let look = Look::default();
        let key = Holder::Key(egui::Key::Backslash);
        let mut c = Compare::default();
        assert_eq!(c.before(&look), None);
        c.press(key, 1.0);
        assert_eq!(c.before(&look), Some(Before::Held));
        c.release(key, 1.0 + COMPARE_TAP + 0.05, look);
        assert_eq!(c.before(&look), None, "a hold ends with it");

        c.press(key, 3.0);
        c.release(key, 3.0 + COMPARE_TAP - 0.05, look);
        assert_eq!(c.before(&look), Some(Before::Latched), "a tap stays");
        c.press(key, 5.0);
        assert_eq!(c.before(&look), None, "the next press ends it");
        c.release(key, 5.05, look);
        assert_eq!(c.before(&look), None, "and that press was not a tap");
        c.press(key, 6.0);
        c.release(key, 7.0, look);
        assert_eq!(c.before(&look), None);

        // The button lets go of its own hold, not the key's.
        c.press(key, 8.0);
        c.release(Holder::Button, 8.05, look);
        c.drop_hold(Holder::Button);
        assert_eq!(c.before(&look), Some(Before::Held));
        c.drop_hold(key);
        assert_eq!(c.before(&look), None, "dropped, not latched");
    }

    /// A latched compare ends when the look changes — a slider, a reset, a
    /// paste — and an undo back to the look it latched on does not bring it
    /// back.
    #[test]
    fn a_latched_compare_ends_when_the_look_changes() {
        let mut p = panel();
        let mut s = still();
        let key = egui::Key::Backslash;
        p.press_compare(key, 0.0);
        p.tick_compare(&s, |_| true, 0.1);
        assert_eq!(p.before(&s), Some(Before::Held), "still down");
        p.tick_compare(&s, |_| false, 0.2);
        assert_eq!(p.before(&s), Some(Before::Latched), "up within the tap");
        p.tick_compare(&s, |_| false, 2.0);
        assert_eq!(p.before(&s), Some(Before::Latched), "and it stays");
        s.checkpoint();
        s.doc.grade.exposure = 0.5;
        assert_eq!(p.before(&s), None, "off the moment the look moves");
        p.tick_compare(&s, |_| false, 2.1);
        assert!(s.undo());
        p.tick_compare(&s, |_| false, 2.2);
        assert_eq!(p.before(&s), None, "an undo does not latch it again");

        // Held past the tap, it ends with the key.
        p.press_compare(key, 3.0);
        p.tick_compare(&s, |_| true, 3.5);
        p.tick_compare(&s, |_| false, 3.6);
        assert_eq!(p.before(&s), None);
        // A number box taking the keyboard lets go without latching.
        p.press_compare(key, 4.0);
        s.grade_row = row_of("tint");
        p.begin_typing(&s);
        p.tick_compare(&s, |_| true, 4.05);
        p.cancel_typing();
        p.tick_compare(&s, |_| false, 4.1);
        assert_eq!(p.before(&s), None);
        // `Esc` turns a latch off, once; the panel closing turns it all off.
        p.press_compare(key, 5.0);
        p.tick_compare(&s, |_| false, 5.1);
        assert!(p.unlatch_compare());
        assert!(!p.unlatch_compare());
        p.press_compare(key, 6.0);
        p.tick_compare(&s, |_| false, 6.1);
        p.rest();
        assert_eq!(p.before(&s), None);
    }

    /// The header's compare button, left of reset with a full target: held
    /// it shows the before; clicked it latches, lit, until the next click;
    /// let go of off the button it was only a hold.
    #[test]
    fn the_compare_button_holds_and_latches() {
        let mut p = panel();
        let mut s = still();
        let (g, _) = laid_out(&p, &s, window());
        let compare = compare_rect(g.header);
        let reset = reset_rect(g.header);
        assert!(reset.min.x > compare.max.x, "left of reset");
        assert!((compare.width() - BUTTON).abs() < 1e-3);
        assert!(button_hit(compare).width() >= 36.0 && button_hit(compare).height() >= 36.0);
        assert!(!button_hit(compare).intersects(button_hit(reset).shrink(0.01)));
        let c = compare.center();
        let timed = |p: Pointer, time: f64| Pointer { time, ..p };

        p.pointer(window(), &mut s, &timed(press(c), 1.0));
        assert_eq!(p.before(&s), Some(Before::Held), "on from the press");
        p.pointer(window(), &mut s, &timed(drag(c), 1.5));
        assert_eq!(p.before(&s), Some(Before::Held));
        p.pointer(window(), &mut s, &timed(at(c), 1.6));
        assert_eq!(p.before(&s), None, "a hold ends with it");

        p.pointer(window(), &mut s, &timed(press(c), 2.0));
        p.pointer(window(), &mut s, &timed(at(c), 2.1));
        assert_eq!(p.before(&s), Some(Before::Latched), "a click stays");
        p.pointer(window(), &mut s, &timed(press(c), 3.0));
        assert_eq!(p.before(&s), None, "the next click ends it");
        p.pointer(window(), &mut s, &timed(at(c), 3.1));
        assert_eq!(p.before(&s), None);

        let off = Pos2::new(window().center().x, window().max.y - 10.0);
        p.pointer(window(), &mut s, &timed(press(c), 4.0));
        p.pointer(window(), &mut s, &timed(drag(off), 4.05));
        p.pointer(window(), &mut s, &timed(at(off), 4.1));
        assert_eq!(p.before(&s), None, "let go elsewhere, only a hold");
        // A modal taking the pointer mid-hold lets go of it too.
        p.pointer(window(), &mut s, &timed(press(c), 5.0));
        p.yield_pointer(true);
        assert_eq!(p.before(&s), None);
    }

    /// The pill says what is on screen, and latched, how to put the look
    /// back with the key the keymap has.
    #[test]
    fn the_compare_pill_names_the_way_back() {
        assert_eq!(compare_label(Before::Held, Some("\\")), "before");
        assert_eq!(
            compare_label(Before::Latched, Some("\\")),
            "before · \\ to return"
        );
        assert_eq!(compare_label(Before::Latched, None), "before");
    }
}
