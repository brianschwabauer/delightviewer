//! One slider row, delightvideo's (`ui/clip_panel.rs` there, `draw_slider`)
//! copied onto this app's colours — Brian's duplication rule: there is no
//! shared crate, so the look and the feel are copied rather than imported.
//!
//! The sizes, radii and motion are delightvideo's: a 36 pt row, a 6 pt track
//! with round ends, a 14 pt knob on a soft shadow, a 44 pt tall grab area, an
//! 88 pt label column and a 58 pt monospace value column. Hover arrives at
//! once and fades over 0.20 s, a press eases in over 0.12 s; the knob grows a
//! hair under the pointer and dips while held, and the track brightens. A
//! drag past either end pulls the knob out on a rubber band
//! ([`rubber_band`]) that springs back when it is let go ([`spring_left`]).
//!
//! Two things are this app's own. The track is one uniform fill, as
//! delightvideo's is, but keeps a 1 px tick at the row's neutral value, so
//! "back to neutral" is a place you can see. And `Shift` during a drag makes
//! it fine ([`DragMap`]): the pointer counts a fifth, from wherever the knob
//! was when `Shift` went down.
//!
//! Only painting and arithmetic live here. The panel (`gradepanel.rs`) owns
//! the pointer — this app hit-tests its own chrome rather than going through
//! `ui.interact` — and hands each row what it needs to draw itself.

use egui::emath::easing;
use egui::{
    Align2, Color32, CornerRadius, FontId, Id, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2,
};

use super::{ACCENT, TEXT, TEXT_DIM};

/// A slider row's height.
pub const ROW: f32 = 36.0;
/// The least touch target: the grab area is this tall even though the
/// track is six points.
pub const HIT: f32 = 44.0;
/// The label column and the value column.
pub const LABEL_W: f32 = 88.0;
pub const VALUE_W: f32 = 58.0;
const VALUE_H: f32 = 26.0;
/// The gap between the track's room and the value column.
const VALUE_GAP: f32 = 8.0;
const TRACK_H: f32 = 6.0;
/// The knob as drawn, and the room the track keeps for it at each end: the
/// 20 pt the track and its hit area were laid out with, so a smaller knob
/// moves neither.
const KNOB: f32 = 14.0;
const KNOB_ROOM: f32 = 20.0;
/// The rubber band past a track's ends (the delightstack `Range`'s
/// `updateOvershoot`): the knob follows at most this far past the end,
/// stiffening over about this much pull, and springs back in this long.
const ELASTIC_MAX: f32 = 24.0;
const ELASTIC_PULL: f32 = 100.0;
pub const SPRING_SECS: f64 = 0.25;
/// The spring's back-out tension: ~5% past the end before it settles.
const SPRING_TENSION: f32 = 1.2;
/// How much of the pointer's travel a fine (`Shift`) drag counts.
pub const FINE: f32 = 0.2;
/// The focus mark: how far the tint reaches past the content on each side,
/// its corners, and the accent bar's width.
const TINT_OUT: f32 = 8.0;
const TINT_RADIUS: f32 = 10.0;
const BAR: f32 = 3.0;
/// A setting's dim label.
const LABEL: f32 = 13.0;
/// The value's type, and the typed box's corners.
const VALUE_FONT: f32 = 12.0;
const BOX_RADIUS: f32 = 6.0;

/// Motion (delightvideo's `theme::motion`): hover applies at once and fades
/// out over this long; a press eases both ways over this long.
pub const HOVER_OUT: f32 = 0.20;
pub const PRESS: f32 = 0.12;

/// The track at rest — the darks are this app's (the old panel's track) —
/// and the neutral tick, a step brighter.
const TRACK: Color32 = Color32::from_rgb(47, 53, 73);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(86, 95, 137);
/// The well a number is typed into: a step under the panel's own ground.
const DEEP: Color32 = Color32::from_rgb(12, 12, 17);

/// Where a row's parts are, for a row whose content spans `row`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RowGeom {
    pub row: Rect,
    /// The track as drawn (its round ends reach `TRACK_H / 2` past this).
    pub track: Rect,
    /// The grab area: the track's room, [`HIT`] tall.
    pub hit: Rect,
    /// The number's box, and its target: the whole value column, the row's
    /// height.
    pub value: Rect,
    pub value_hit: Rect,
}

pub fn geometry(row: Rect) -> RowGeom {
    let cy = row.center().y;
    let value = Rect::from_min_max(
        Pos2::new(row.max.x - VALUE_W, cy - VALUE_H / 2.0),
        Pos2::new(row.max.x, cy + VALUE_H / 2.0),
    );
    let left = row.min.x + LABEL_W + KNOB_ROOM / 2.0;
    let right = (value.min.x - VALUE_GAP - KNOB_ROOM / 2.0).max(left + 1.0);
    let track = Rect::from_min_max(
        Pos2::new(left, cy - TRACK_H / 2.0),
        Pos2::new(right, cy + TRACK_H / 2.0),
    );
    let hit = Rect::from_min_max(
        Pos2::new(track.min.x - KNOB_ROOM / 2.0, cy - HIT / 2.0),
        Pos2::new(track.max.x + KNOB_ROOM / 2.0, cy + HIT / 2.0),
    );
    let value_hit = Rect::from_min_max(Pos2::new(value.min.x, row.min.y), row.max);
    RowGeom {
        row,
        track,
        hit,
        value,
        value_hit,
    }
}

/// How hovered a control looks: 1 the instant the pointer arrives, then an
/// ease-out fade to 0 over [`HOVER_OUT`] after it leaves.
pub fn hover_amount(ctx: &egui::Context, id: Id, hovered: bool) -> f32 {
    let time = if hovered { 0.0 } else { HOVER_OUT };
    ctx.animate_bool_with_time_and_easing(id.with("hover"), hovered, time, easing::cubic_out)
}

/// How pressed a control looks, eased both ways over [`PRESS`].
pub fn press_amount(ctx: &egui::Context, id: Id, pressed: bool) -> f32 {
    ctx.animate_bool_with_time_and_easing(id.with("press"), pressed, PRESS, easing::cubic_out)
}

/// How far past a track's end the knob shows for `overflow` points of pull
/// past it (signed, as the pull): `24 · tanh(overflow / 100)`. It gives about
/// a quarter of the pull at first, stiffens, and never passes
/// [`ELASTIC_MAX`].
pub fn rubber_band(overflow: f32) -> f32 {
    ELASTIC_MAX * (overflow / ELASTIC_PULL).tanh()
}

/// What is left of an overshoot `t` (0–1) of the way through its spring
/// back: from 1 to 0 along a back-out ease, dipping a little below 0 (the
/// knob passes the end by ~5%) before it settles.
pub fn spring_left(t: f32) -> f32 {
    let u = t.clamp(0.0, 1.0) - 1.0;
    let eased = 1.0 + (SPRING_TENSION + 1.0) * u.powi(3) + SPRING_TENSION * u.powi(2);
    1.0 - eased
}

/// A rubber band let go: it was `from` points out at `since` (egui's clock).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring {
    pub from: f32,
    pub since: f64,
}

impl Spring {
    /// The knob's offset at `now`, or `None` once it has settled.
    pub fn offset(&self, now: f64) -> Option<f32> {
        let t = ((now - self.since) / SPRING_SECS) as f32;
        (t < 1.0 && self.from != 0.0).then(|| self.from * spring_left(t))
    }
}

/// A drag along a track, from the press on.
///
/// The press puts the knob under the pointer, and a plain drag keeps it
/// there. `Shift` makes the drag fine — the pointer's travel counts
/// [`FINE`] — measured from where the knob was when `Shift` went down, so
/// changing mode mid-drag never makes the knob jump; letting `Shift` go
/// carries on at full speed from wherever the fine drag left it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DragMap {
    anchor_x: f32,
    anchor_f: f32,
    /// The pointer last frame: `Shift` is seen a frame after it went down,
    /// so the fine drag starts from there, not from wherever the pointer
    /// has got to since.
    last_x: f32,
    pub fine: bool,
}

impl DragMap {
    /// A press at `x` on a track spanning `left..left + width`.
    pub fn press(x: f32, left: f32, width: f32) -> DragMap {
        DragMap {
            anchor_x: x,
            anchor_f: ((x - left) / width.max(1.0)).clamp(0.0, 1.0),
            last_x: x,
            fine: false,
        }
    }

    /// Where the pointer at `x` puts the knob, 0–1 along the track and **not
    /// clamped**: past an end it is the pull the rubber band shows.
    pub fn at(&mut self, x: f32, width: f32, fine: bool) -> f32 {
        if fine != self.fine {
            // Re-anchored inside the track: a fine drag that started from
            // an overshoot would have to crawl back through it first.
            self.anchor_f = self.raw(self.last_x, width).clamp(0.0, 1.0);
            self.anchor_x = self.last_x;
            self.fine = fine;
        }
        self.last_x = x;
        self.raw(x, width)
    }

    fn raw(&self, x: f32, width: f32) -> f32 {
        let speed = if self.fine { FINE } else { 1.0 };
        self.anchor_f + (x - self.anchor_x) / width.max(1.0) * speed
    }
}

/// A number typed into the value column, read leniently: a leading `+`, a
/// typographic minus and a decimal comma are all what they look like.
pub fn parse_typed(text: &str) -> Option<f64> {
    let text = text.trim().replace('−', "-").replace(',', ".");
    let text = text.strip_prefix('+').unwrap_or(&text);
    text.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Whether `c` can be part of a typed number. Anything else is dropped as it
/// is typed rather than refused at Enter.
pub fn typeable(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | '+' | '−')
}

/// Everything one row needs to draw itself.
pub struct RowLook<'a> {
    pub label: &'a str,
    pub text: String,
    /// Where the value puts the knob, and where the neutral tick is, 0–1.
    pub fraction: f32,
    pub neutral: f32,
    /// The rubber band's offset from where the value puts the knob.
    pub stretch: f32,
    pub focused: bool,
    pub hover: f32,
    pub press: f32,
    pub value_hover: f32,
    /// What is being typed into the value, when it is.
    pub typing: Option<&'a str>,
    /// …and whether all of it is selected, so the next key replaces it.
    pub selected: bool,
}

pub fn paint(painter: &Painter, g: &RowGeom, look: &RowLook) {
    let cy = g.row.center().y;
    if look.focused {
        focus_mark(painter, g.row);
    }
    painter.text(
        Pos2::new(g.row.min.x, cy),
        Align2::LEFT_CENTER,
        look.label,
        FontId::proportional(LABEL),
        TEXT_DIM,
    );

    let track = g.track;
    let fill = TRACK.lerp_to_gamma(TRACK.lerp_to_gamma(TEXT, 0.12), look.hover.clamp(0.0, 1.0));
    let knob = Pos2::new(
        track.min.x + look.fraction * track.width() + look.stretch,
        cy,
    );
    // The track stretches to keep the knob on it.
    let mut bar = track.expand2(Vec2::new(TRACK_H / 2.0, 0.0));
    bar.min.x = bar.min.x.min(knob.x - TRACK_H / 2.0);
    bar.max.x = bar.max.x.max(knob.x + TRACK_H / 2.0);
    painter.rect_filled(bar, TRACK_H / 2.0, fill);
    let nx = (track.min.x + look.neutral * track.width()).round() + 0.5;
    painter.line_segment(
        [
            Pos2::new(nx, track.min.y - 3.0),
            Pos2::new(nx, track.max.y + 3.0),
        ],
        Stroke::new(1.0, TEXT_FAINT),
    );
    // The knob's shadow (0 1 4 black 50%), then the knob: a hair larger
    // hovered, dipping while held, both scaled with the knob from the 20 pt
    // they were drawn for.
    let k = KNOB / KNOB_ROOM;
    let (h, p) = (look.hover, look.press);
    let radius = KNOB / 2.0 + (0.5 * h - 1.5 * p) * k;
    painter.circle_filled(
        knob + Vec2::new(0.0, 1.0 + p),
        radius + 1.5 * k,
        Color32::from_black_alpha(70),
    );
    painter.circle_filled(knob + Vec2::new(0.0, p), radius, TEXT);

    match look.typing {
        Some(buffer) => typed_box(painter, g.value, buffer, &look.text, look.selected),
        None => {
            let galley =
                painter.layout_no_wrap(look.text.clone(), FontId::monospace(VALUE_FONT), TEXT);
            let at = Pos2::new(g.value.max.x - galley.size().x, cy - galley.size().y / 2.0);
            // A click types it: a soft box under the number says so.
            if look.value_hover > 0.0 {
                let under = Rect::from_min_size(at, galley.size()).expand2(Vec2::new(6.0, 5.0));
                painter.rect_filled(
                    under,
                    BOX_RADIUS,
                    TEXT.gamma_multiply(0.07 * look.value_hover),
                );
            }
            painter.galley(at, galley, TEXT);
        }
    }
}

/// The soft accent tint and the 3 pt accent bar on the focused row's left
/// edge — the one focus mark the panel draws.
pub fn focus_mark(painter: &Painter, r: Rect) {
    let tint = r.expand2(Vec2::new(TINT_OUT, 0.0));
    painter.rect_filled(tint, TINT_RADIUS, ACCENT.gamma_multiply(0.08));
    // On the tint's straight edge, clear of its rounded corners.
    let bar = Rect::from_min_max(
        Pos2::new(tint.min.x, tint.min.y + TINT_RADIUS * 0.6),
        Pos2::new(tint.min.x + BAR, tint.max.y - TINT_RADIUS * 0.6),
    );
    painter.rect_filled(bar, BAR / 2.0, ACCENT);
}

/// The box a number is typed into. While typing, it is the only thing in
/// the panel with an outline. Empty, it shows the current value faintly
/// behind the caret: what is typed replaces it. `selected`, the whole of
/// `buffer` sits on the selection's wash with no caret, the way a field
/// opened on its value looks everywhere else.
pub fn typed_box(painter: &Painter, rect: Rect, buffer: &str, current: &str, selected: bool) {
    painter.rect_filled(rect, BOX_RADIUS, DEEP);
    painter.rect_stroke(
        rect,
        CornerRadius::same(BOX_RADIUS as u8),
        Stroke::new(1.5, ACCENT),
        StrokeKind::Inside,
    );
    let font = FontId::monospace(VALUE_FONT);
    let (text, ink) = if buffer.is_empty() {
        (current.to_string(), TEXT_FAINT)
    } else {
        (buffer.to_string(), TEXT)
    };
    let galley = painter.layout_no_wrap(text, font, ink);
    let x = rect.max.x - 8.0 - galley.size().x;
    let y = rect.center().y - galley.size().y / 2.0;
    let caret_x = if buffer.is_empty() {
        x - 2.0
    } else {
        x + galley.size().x + 1.0
    };
    if selected && !buffer.is_empty() {
        let wash = Rect::from_min_size(Pos2::new(x, y), galley.size()).expand2(Vec2::new(2.0, 1.0));
        painter.rect_filled(wash, 2.0, ACCENT.gamma_multiply(0.35));
        painter.galley(Pos2::new(x, y), galley, ink);
        return;
    }
    painter.galley(Pos2::new(x, y), galley, ink);
    painter.line_segment(
        [
            Pos2::new(caret_x, rect.center().y - 7.0),
            Pos2::new(caret_x, rect.center().y + 7.0),
        ],
        Stroke::new(1.5, ACCENT),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Rect {
        Rect::from_min_size(Pos2::new(16.0, 100.0), Vec2::new(288.0, ROW))
    }

    #[test]
    fn the_columns_are_delightvideos() {
        let g = geometry(row());
        assert_eq!(g.value.width(), VALUE_W);
        assert_eq!(g.value.max.x, row().max.x);
        assert_eq!(g.track.min.x, row().min.x + LABEL_W + KNOB_ROOM / 2.0);
        assert_eq!(g.track.height(), TRACK_H);
        assert_eq!(g.hit.height(), HIT);
        assert!(g.hit.contains(g.track.left_center()) && g.hit.contains(g.track.right_center()));
        assert!(
            !g.hit.intersects(g.value_hit),
            "the number is not the track"
        );
    }

    /// A plain drag keeps the knob under the pointer; a fine one moves it a
    /// fifth as far, from where the knob was when `Shift` went down, and
    /// letting go of `Shift` carries on from there without a jump.
    #[test]
    fn a_fine_drag_counts_a_fifth_of_the_pointer() {
        let (left, w) = (100.0, 200.0);
        let mut d = DragMap::press(150.0, left, w);
        assert!(
            (d.at(150.0, w, false) - 0.25).abs() < 1e-6,
            "the press jumps"
        );
        assert!((d.at(250.0, w, false) - 0.75).abs() < 1e-6, "and follows");
        // Shift down at 250: the next 100 pt are 0.1 of the track, not 0.5.
        assert!((d.at(250.0, w, true) - 0.75).abs() < 1e-6, "no jump");
        assert!((d.at(350.0, w, true) - 0.85).abs() < 1e-6);
        // Shift up: full speed again, from 0.85.
        assert!((d.at(350.0, w, false) - 0.85).abs() < 1e-6, "no jump back");
        assert!((d.at(330.0, w, false) - 0.75).abs() < 1e-6);
        // A press pinned at an end still reads as that end.
        assert_eq!(DragMap::press(0.0, left, w).at(0.0, w, false), 0.0);
    }

    /// Past an end, the knob gives at first and then stiffens, and never
    /// goes further than [`ELASTIC_MAX`]; it pulls the way it is pulled.
    #[test]
    fn the_rubber_band_stiffens_and_is_bounded() {
        assert_eq!(rubber_band(0.0), 0.0);
        let near = rubber_band(10.0);
        assert!(near > 0.0 && near < 10.0);
        assert!(rubber_band(-10.0) < 0.0, "it pulls left as well");
        assert!(rubber_band(1e6) <= ELASTIC_MAX);
        assert!(rubber_band(200.0) - rubber_band(100.0) < rubber_band(100.0) - rubber_band(0.0));
        // Let go, it springs back: all of it at first, none of it at the end,
        // a little past the end on the way.
        assert!((spring_left(0.0) - 1.0).abs() < 1e-6);
        assert!(spring_left(1.0).abs() < 1e-6);
        assert!((0..100).any(|i| spring_left(i as f32 / 100.0) < 0.0));
        let s = Spring {
            from: 12.0,
            since: 1.0,
        };
        assert_eq!(s.offset(1.0), Some(12.0));
        assert_eq!(s.offset(1.0 + SPRING_SECS), None);
    }

    #[test]
    fn a_typed_number_is_read_the_way_it_looks() {
        assert_eq!(parse_typed("1.5"), Some(1.5));
        assert_eq!(parse_typed(" +0.25 "), Some(0.25));
        assert_eq!(parse_typed("−0.3"), Some(-0.3));
        assert_eq!(parse_typed("-1,5"), Some(-1.5));
        assert_eq!(parse_typed(""), None);
        assert_eq!(parse_typed("-"), None);
        assert_eq!(parse_typed("1.2.3"), None);
        assert_eq!(
            parse_typed("inf"),
            None,
            "not a number anybody typed on purpose"
        );
        assert!("0123456789.,-+−".chars().all(typeable));
        assert!(!"ae q".chars().any(typeable));
    }
}
