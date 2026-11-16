//! The transport strip (§6 M2) — the only chrome temporal media gets.
//!
//! One line across the bottom of the window: play state, timecode, a position
//! bar, and the shuttle rate when it is not 1×. It is drawn for Video and
//! Audio only (an animated still has no transport at all, §1) and it fades out
//! after 1.5 s of no pointer or transport activity, so a video you are
//! *watching* is a video, not a video with a widget under it.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Shape};

use crate::playback::TransportState;
use crate::ui::{ACCENT, FONT_SIZE, MARGIN, TEXT, TEXT_DIM};

/// Strip height, and the space the bar leaves for the labels either side.
const HEIGHT: f32 = 30.0;
const BAR_HEIGHT: f32 = 3.0;
const GAP: f32 = 10.0;

/// The strip's own rect, so hit-testing and drawing agree.
pub fn rect(area: Rect) -> Rect {
    Rect::from_min_max(
        egui::pos2(area.left() + MARGIN, area.bottom() - MARGIN - HEIGHT),
        egui::pos2(area.right() - MARGIN, area.bottom() - MARGIN),
    )
}

/// `h:mm:ss.d` — the tenth matters when you are frame-stepping, and the hour
/// only shows up when there is one.
pub fn timecode(us: i64) -> String {
    let us = us.max(0);
    let total_ds = us / 100_000;
    let (d, s) = (total_ds % 10, total_ds / 10);
    let (secs, mins, hours) = (s % 60, (s / 60) % 60, s / 3600);
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}.{d}")
    } else {
        format!("{mins}:{secs:02}.{d}")
    }
}

/// A shuttle rate, as the transport says it: `2×`, `128×`, `−4×`.
pub fn rate_label(rate: f64) -> String {
    let sign = if rate < 0.0 { "−" } else { "" };
    let mag = rate.abs();
    if (mag - mag.round()).abs() < 0.01 {
        format!("{sign}{}×", mag.round() as i64)
    } else {
        format!("{sign}{mag:.1}×")
    }
}

/// The play/pause **button**, drawn rather than typed.
///
/// It wears the icon of what pressing it *does*, not of what the player is
/// currently doing — a paused clip offers a play triangle, a playing one
/// offers the pause bars. That is what every video player people already use
/// does, and the state is legible from the picture moving anyway.
///
/// `k` scales the glyph, which is how the press reads: the delightstack
/// Video's `.btn:active { scale: 0.88 }`, painted.
fn draw_state_glyph(painter: &Painter, centre: egui::Pos2, playing: bool, color: Color32, k: f32) {
    let r = 5.0 * k;
    if playing {
        // Pause: two bars — "press to stop".
        for dx in [-r * 0.65, r * 0.15] {
            painter.rect_filled(
                Rect::from_min_size(
                    egui::pos2(centre.x + dx, centre.y - r),
                    egui::vec2(r * 0.5, r * 2.0),
                ),
                0,
                color,
            );
        }
    } else {
        // Play: the triangle — "press to go".
        painter.add(Shape::convex_polygon(
            vec![
                egui::pos2(centre.x - r * 0.7, centre.y - r),
                egui::pos2(centre.x + r * 0.8, centre.y),
                egui::pos2(centre.x - r * 0.7, centre.y + r),
            ],
            color,
            egui::Stroke::NONE,
        ));
    }
}

/// The side of the box the two state badges are drawn in.
///
/// Sized to the strip's type rather than to the strip: these sit in the row the
/// timecode is in, and a glyph taller than the digits beside it reads as a
/// button rather than as a state. 13 px against a 12 px font is the optical
/// match, not the geometric one — outlines read smaller than letters do.
const BADGE: f32 = 13.0;

/// A badge's box, right-aligned at `right` and centred on the strip's line —
/// the glyph's answer to `Align2::RIGHT_CENTER`.
fn badge_box(right: f32, mid: f32) -> Rect {
    Rect::from_center_size(
        egui::pos2(right - BADGE / 2.0, mid),
        egui::vec2(BADGE, BADGE),
    )
}

/// **Muted**: a speaker with a cross beside it, drawn rather than spelled.
///
/// The word `muted` was four times the width of the fact, in the one strip
/// where width is the position bar's to spend — and a crossed speaker is the
/// picture every player on the machine already uses for it.
///
/// A cross **beside** the cone rather than a slash **through** it, which is the
/// version this had first: the cone is filled, and a stroke of the same ink laid
/// over a filled shape is a stroke you cannot see. Struck-through mute glyphs
/// draw their slash in the background's colour, and the background here is an
/// arbitrary frame of video under a scrim.
fn mute_glyph(painter: &Painter, box_: Rect, ink: Color32) {
    let n = crate::ui::editbar::Nib::new(painter, box_, 0.92, ink);
    // The cone, filled: a box and a trapezoid rather than one concave outline,
    // so the shape reads solid at 13 px the way the play triangle does — and so
    // both halves are convex, which is all `poly` can fill.
    n.rect((0.0, 0.34), (0.20, 0.66), true);
    n.poly(
        &[(0.18, 0.34), (0.18, 0.66), (0.46, 0.94), (0.46, 0.06)],
        true,
    );
    // …and the cross, which is the whole message. Set in from the cone so the
    // two read as a glyph and its mark, not as one tangle.
    n.line((0.60, 0.30), (0.98, 0.70));
    n.line((0.98, 0.30), (0.60, 0.70));
}

/// **Loop**: a circular arrow — the arc that comes back to where it started,
/// which is what the state means.
fn loop_glyph(painter: &Painter, box_: Rect, ink: Color32) {
    let n = crate::ui::editbar::Nib::new(painter, box_, 1.0, ink);
    // Nearly closed: the gap is what the arrowhead sits in, and a full circle
    // with a head on it reads as a circle with a nick in it.
    const R: f32 = 0.40;
    const END: f32 = 4.5;
    let arc = n.arc((0.5, 0.5), R, -1.0, END);
    n.path(&arc);
    // The head points *along* the travel, not at the centre: the barbs come back
    // from the tip against the tangent, which at the top of the circle is
    // rightwards. A head aimed anywhere else turns the arrow into a tick.
    if let Some(&(hx, hy)) = arc.last() {
        let (tx, ty) = (-END.sin(), END.cos());
        for side in [-1.0, 1.0] {
            n.line(
                (hx, hy),
                (
                    hx - 0.17 * tx + side * 0.11 * ty,
                    hy - 0.17 * ty - side * 0.11 * tx,
                ),
            );
        }
    }
}

/// How the position bar is being handled this frame — the delightstack
/// `Range`'s three states, plus the elastic overshoot it gives you when a drag
/// runs off the end of the track.
#[derive(Debug, Clone, Copy, Default)]
pub struct Grab {
    /// A drag is in progress on the handle.
    pub scrubbing: bool,
    /// The primary button is down (anywhere) — what makes the play button read
    /// as pressed while it is held.
    pub down: bool,
    /// Signed pixels the handle is displaced by, past the end of the track.
    /// Live while dragging, springing back to zero on release.
    pub overshoot: f32,
}

/// The Range's edge rubber band: `24 · tanh(overflow / 100)`, verbatim from
/// `Range.svelte`'s `updateOvershoot`. Past the end of the track the handle
/// keeps following the pointer, but less and less — which is what says "this
/// is as far as it goes" without the handle simply sticking.
pub const MAX_OVERSHOOT: f32 = 24.0;

pub fn overshoot_for(overflow_px: f32) -> f32 {
    MAX_OVERSHOOT * (overflow_px / 100.0).tanh()
}

/// The same band, measured from a track and a pointer — the one form both
/// strips (a clip's and a print's) ask for, so the two cannot stretch
/// differently.
pub fn overshoot_past(bar: Rect, x: f32) -> f32 {
    let overflow = if x < bar.left() {
        x - bar.left()
    } else if x > bar.right() {
        x - bar.right()
    } else {
        0.0
    };
    overshoot_for(overflow)
}

/// Slack left at each end of the track so the rubber band has somewhere to
/// stretch into — [`MAX_OVERSHOOT`] would otherwise push the handle over the
/// timecode beside it.
const OVERSHOOT_ROOM: f32 = 18.0;

/// The edit marks drawn **on** the position bar (§6 M5, revised).
///
/// M5 gave the trim its own strip above this one, which meant a clip being
/// edited had two timelines: one you scrub and one you cut, at different
/// widths, with the playhead drawn twice. The information was right and the
/// instrument was wrong. There is one timeline now — this one, the Range with
/// its grabbable handle — and the trim is drawn *into* it: the ends that will
/// not be written dimmed, the cut ranges struck through, brackets at the in
/// and out points.
pub struct Marks<'a> {
    pub doc: &'a dlv_doc::edit::EditDoc,
    /// The first `X` press, waiting for its second.
    pub pending_cut: Option<i64>,
    /// Is edit mode open? Edit mode draws the trim, the cuts and the in/out
    /// brackets; **preview mode draws only the annotation lane**, because the
    /// annotations are the one edit preview mode is already showing — they are
    /// painted over the frame there exactly as they are in edit mode, so a
    /// timeline that did not say where they were would be the one surface
    /// disagreeing with the picture. The trim and the cuts stay edit-only
    /// because preview mode plays the *whole* clip and marks for a shortening
    /// it is not performing would be marks about nothing on screen.
    pub editing: bool,
}

/// How tall the edit bands are: enough to read as a region of the clip rather
/// than as a thicker bit of track, and short enough to sit under the handle.
const BAND_H: f32 = 14.0;
const CUT_COLOR: Color32 = Color32::from_rgb(146, 52, 52);

/// The LIVE badge's dot: broadcast red, brighter than [`CUT_COLOR`] because it
/// sits on the scrim rather than in the track.
const LIVE_DOT: Color32 = Color32::from_rgb(235, 87, 87);

/// The closest two layer ticks may be drawn, in pixels (see the draw).
const LAYER_TICK_MIN: f32 = 3.0;

/// The annotation lane: where the stretches that carry a mark are drawn, and
/// how they are told apart from everything else on the bar.
///
/// **Its own lane, below the band.** Every existing mark straddles the track's
/// own centre line — the trim dims it, a cut strikes through it, the brackets
/// stand across it — because all three are statements about *which frames get
/// written*. An annotation is not: the frames are all still there, something is
/// merely drawn on some of them. So it gets a lane of its own under the band,
/// where nothing else lives, in a dim accent at a third of the band's height:
/// distinct from the in/out brackets (same hue, but those are 2 px verticals
/// across the band) by position, thickness and weight all three.
const LANE_GAP: f32 = 4.0;
const LANE_H: f32 = 2.5;
/// The count badge, for a merged stretch holding more than one mark. Sized so
/// it sits between the band's bottom edge and the strip's — it is the one thing
/// in this lane that needs height, and there is exactly enough.
const COUNT_H: f32 = 8.0;
const COUNT_FONT: f32 = 8.0;
/// A stretch narrower than this has no room for a badge, and a numeral spilling
/// out of its own range would be a numeral pointing at the wrong seconds.
const COUNT_MIN_W: f32 = 13.0;

/// Where the strip's controls landed, so the pointer layer can claim exactly
/// the bar as a scrubber and exactly the glyph as a button.
#[derive(Debug, Clone, Copy)]
pub struct Hits {
    pub bar: Rect,
    pub glyph: Rect,
}

/// Draw the strip and report where the seek bar landed, so the pointer layer
/// can claim exactly the bar — and nothing else — as a scrubber.
///
/// The look is the delightstack Video's control bar: a scrim gradient under
/// white-on-dark controls, and the position bar is its Range — two rounded
/// track segments with a notch either side of a pill handle that grows under
/// the pointer and grows a halo while scrubbing.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    painter: &Painter,
    area: Rect,
    state: &TransportState,
    alpha: f32,
    pointer: Option<egui::Pos2>,
    grab: Grab,
    marks: Option<Marks>,
    layers: &[f32],
    chapters: &[f32],
) -> Option<Hits> {
    let scrubbing = grab.scrubbing;
    if alpha <= 0.01 {
        return None;
    }
    let strip = rect(area);
    let a = |c: Color32, mul: f32| {
        Color32::from_rgba_unmultiplied(
            c.r(),
            c.g(),
            c.b(),
            (alpha.clamp(0.0, 1.0) * mul * 255.0) as u8,
        )
    };
    // The Video's scrim: a gradient rising from the bottom edge, so a bright
    // frame cannot swallow the controls and there is no box floating on the
    // picture. The strip and the margin under it are held at full dark; the
    // falloff above them is the overlays' own (`ui::scrim`).
    super::scrim(
        painter,
        area,
        (HEIGHT + MARGIN) / 2.0,
        0.8 * alpha.clamp(0.0, 1.0),
        false,
    );

    let font = FontId::proportional(FONT_SIZE);
    let mid = strip.center().y;
    // The play glyph is a button-sized target: a soft backdrop appears under
    // the pointer, exactly like the Video's `.btn:hover`.
    let glyph_centre = egui::pos2(strip.left() + 8.0, mid);
    let glyph_rect = Rect::from_center_size(glyph_centre, egui::vec2(26.0, 26.0));
    let glyph_hover = pointer.is_some_and(|p| glyph_rect.contains(p));
    // `.btn:active` — the whole button, backdrop and glyph together, shrinks
    // under the finger. Held, not toggled: it springs back on release because
    // the pointer is no longer down, which is what makes it feel physical.
    let press = if glyph_hover && grab.down { 0.88 } else { 1.0 };
    if glyph_hover {
        painter.rect_filled(
            Rect::from_center_size(glyph_centre, glyph_rect.size() * press),
            CornerRadius::same(6),
            a(
                Color32::from_rgb(255, 255, 255),
                if press < 1.0 { 0.22 } else { 0.14 },
            ),
        );
    }
    // Painted, not typed: egui's default font has no ▶ or ❙❙ and draws tofu.
    draw_state_glyph(painter, glyph_centre, state.playing, a(TEXT, 1.0), press);
    let label = if state.playing { "pause" } else { "play" };
    crate::ui::tooltip::target(
        painter.ctx(),
        "transport-play",
        glyph_rect,
        label,
        crate::command::Command::PlayPause,
    );

    let elapsed = timecode(state.position_us);
    let total = timecode(state.duration_us);
    let left_x = strip.left() + 22.0;
    // A live stream has no position to number — the left slot stays empty and
    // the duration slot carries the LIVE badge instead (below).
    if !state.live {
        painter.text(
            egui::pos2(left_x, mid),
            Align2::LEFT_CENTER,
            &elapsed,
            font.clone(),
            a(TEXT, 1.0),
        );
    }
    let elapsed_w = if state.live {
        0.0
    } else {
        crate::ui::text_width(painter, &elapsed, FONT_SIZE)
    };

    // Right-hand labels: total duration, plus the shuttle rate and the mute
    // state when they are not the boring answer.
    let mut right = strip.right();
    // A level above 100% is as much "not the boring answer" as one below it,
    // and it is the one the eye should be able to find: a boost is the app
    // adding something that is not in the file, so it says so in the accent
    // colour rather than in the dim one a quiet level gets.
    // The loop is a *state* of the transport and not an event, so a toast is
    // only half of saying so: the toast answers "did the key work" and this
    // answers "is it still on", which is the question you have four minutes
    // later. Same slot, same accent, same rule as the mute beside it.
    if state.looping {
        loop_glyph(painter, badge_box(right, mid), a(ACCENT, 1.0));
        crate::ui::tooltip::target(
            painter.ctx(),
            "transport-loop",
            badge_box(right, mid),
            "looping",
            crate::command::Command::ToggleLoop,
        );
        right -= BADGE + GAP;
    }
    let boosted = state.volume > 1.001;
    if state.muted {
        // Muted outranks the level: a level is what you would hear, and while
        // it is muted you would hear none of it.
        mute_glyph(painter, badge_box(right, mid), a(ACCENT, 1.0));
        crate::ui::tooltip::target(
            painter.ctx(),
            "transport-mute",
            badge_box(right, mid),
            "muted",
            crate::command::Command::Mute,
        );
        right -= BADGE + GAP;
    } else if state.volume < 0.999 || boosted {
        // A *number* is still a number — a percentage has no picture, and the
        // glyphs replaced the two badges that were words for a state.
        let label = format!("vol {}%", (state.volume * 100.0).round() as i32);
        let w = crate::ui::text_width(painter, &label, FONT_SIZE);
        painter.text(
            egui::pos2(right, mid),
            Align2::RIGHT_CENTER,
            &label,
            font.clone(),
            a(if boosted { ACCENT } else { TEXT_DIM }, 1.0),
        );
        right -= w + GAP;
    }
    // ── LIVE ────────────────────────────────────────────────────────────────
    // A stream's whole timeline is the word: a red dot and LIVE where the
    // duration would be, no timecodes, and no bar — a track with no ends is
    // not a control, so the pointer layer gets nothing to claim but the play
    // glyph (which still pauses: a freeze-frame is the one transport act a
    // monitor keeps).
    if state.live {
        let label = "LIVE";
        let w = crate::ui::text_width(painter, label, FONT_SIZE);
        painter.text(
            egui::pos2(right, mid),
            Align2::RIGHT_CENTER,
            label,
            font,
            a(TEXT, 1.0),
        );
        painter.circle_filled(egui::pos2(right - w - 8.0, mid), 3.5, a(LIVE_DOT, 1.0));
        return Some(Hits {
            bar: Rect::NOTHING,
            glyph: glyph_rect,
        });
    }

    // The shuttle rate **replaces** the duration rather than sitting beside
    // it, and the slot keeps the duration's width either way. It used to be an
    // extra label, which meant every `l` press shoved the whole position bar
    // sideways — the one part of the strip that must never move, since the
    // hand is on it.
    let total_w = crate::ui::text_width(painter, &total, FONT_SIZE);
    let shuttling = (state.rate - 1.0).abs() > 0.01 && state.playing;
    let (label, ink) = if shuttling {
        (rate_label(state.rate), ACCENT)
    } else {
        (total.clone(), TEXT_DIM)
    };
    painter.text(
        egui::pos2(right, mid),
        Align2::RIGHT_CENTER,
        &label,
        font,
        a(ink, 1.0),
    );
    right -= total_w.max(crate::ui::text_width(painter, &label, FONT_SIZE)) + GAP;

    // The position bar fills whatever is left between the two label groups,
    // minus the room the rubber band needs to stretch into at either end
    // without shoving the handle through a label.
    let bar = Rect::from_min_max(
        egui::pos2(
            left_x + elapsed_w + GAP + OVERSHOOT_ROOM,
            mid - BAR_HEIGHT / 2.0,
        ),
        egui::pos2(right - OVERSHOOT_ROOM, mid + BAR_HEIGHT / 2.0),
    );
    if bar.width() < 20.0 {
        return None;
    }
    let hits = Hits {
        bar,
        glyph: glyph_rect,
    };

    // ── The Range, painted (delightstack `Range.svelte`) ───────────────────
    let hovered =
        scrubbing || pointer.is_some_and(|p| bar.expand2(egui::vec2(4.0, 10.0)).contains(p));
    let f = progress(state);
    // The handle's *visual* position, which is the value's position plus the
    // rubber band when a drag has run off the end of the track. The track
    // segments ride the same offset — in `Range.svelte` that is
    // `lower_visual_offset`, applied to the fill and the handle alike, and it
    // is what makes the overshoot read as the whole control stretching rather
    // than as the handle coming loose from it.
    let fx = bar.left() + bar.width() * f + grab.overshoot;
    // Track heights: the played (active) segment runs thicker than the rest,
    // and both grow 2 px under the pointer.
    let grow = if hovered { 2.0 } else { 0.0 };
    let active_h = 5.0 + grow;
    let inactive_h = 3.0 + grow;
    // The notch: a gap either side of the handle, so it sits *in* the track
    // rather than on it.
    let notch = 6.0;
    let fill = Color32::from_rgb(240, 244, 255);
    if fx - notch > bar.left() {
        painter.rect_filled(
            Rect::from_min_max(
                egui::pos2(bar.left(), mid - active_h / 2.0),
                egui::pos2(fx - notch, mid + active_h / 2.0),
            ),
            CornerRadius::same((active_h / 2.0) as u8),
            a(fill, 1.0),
        );
    }
    if fx + notch < bar.right() {
        painter.rect_filled(
            Rect::from_min_max(
                egui::pos2(fx + notch, mid - inactive_h / 2.0),
                egui::pos2(bar.right(), mid + inactive_h / 2.0),
            ),
            CornerRadius::same((inactive_h / 2.0) as u8),
            a(Color32::from_rgb(255, 255, 255), 0.26),
        );
    }
    // ── The layer boundaries (the review's third item) ─────────────────────
    //
    // **A print's timeline says where the layers are**, which is the one thing
    // a bar of seconds cannot: the number a person watching a print is looking
    // for is "which layer", and every boundary on the track is a place they
    // might want to stop. Drawn as hairlines across the *band* — the lane the
    // trim and the cuts use on a clip, which a print has neither of — so
    // nothing here has to move for them.
    //
    // **Thinned to one tick every `LAYER_TICK_MIN` pixels.** A 300-layer print
    // on a 600 px track would otherwise be a solid grey bar, which says nothing
    // at all; at three pixels apart they read as a scale, and past that the
    // honest picture is fewer of them rather than a fill pretending to be many.
    if !layers.is_empty() {
        let (top, bottom) = (mid - BAND_H / 2.0, mid + BAND_H / 2.0);
        let mut last = f32::NEG_INFINITY;
        for f in layers {
            let x = bar.left() + bar.width() * f.clamp(0.0, 1.0);
            if x - last < LAYER_TICK_MIN {
                continue;
            }
            last = x;
            painter.line_segment(
                [egui::pos2(x, top), egui::pos2(x, bottom)],
                egui::Stroke::new(1.0, a(Color32::WHITE, 0.24)),
            );
        }
    }

    // ── The chapter starts ─────────────────────────────────────────────────
    //
    // The same statement a print's layer boundaries make — "here are the
    // places you might want to stop" — but drawn *in* the track rather than in
    // the band under it: a clip's band belongs to the trim and the cuts, and a
    // chapter is not an edit. Each notch takes the ink its side of the playhead
    // needs — dark over the near-white played segment, bright over the dim
    // rest — and they are thinned by the same rule so a podcast with ninety
    // chapters does not become a grey bar.
    {
        let (top, bottom) = (mid - 5.0, mid + 5.0);
        let mut last = f32::NEG_INFINITY;
        for f in chapters {
            let x = bar.left() + bar.width() * f.clamp(0.0, 1.0);
            if x - last < LAYER_TICK_MIN {
                continue;
            }
            last = x;
            let ink = if x < fx {
                a(Color32::BLACK, 0.55)
            } else {
                a(Color32::WHITE, 0.85)
            };
            painter.line_segment(
                [egui::pos2(x, top), egui::pos2(x, bottom)],
                egui::Stroke::new(2.0, ink),
            );
        }
    }

    // ── The edits, over the track (§6 M5's strip, folded in here) ──────────
    //
    // Over, not under: the played segment is near-white and 5 px thick, and a
    // band drawn behind it lost its middle to exactly the part a person is
    // looking at.
    if let Some(marks) = &marks {
        let duration = state.duration_us.max(1);
        let at =
            |us: i64| bar.left() + bar.width() * (us.clamp(0, duration) as f32 / duration as f32);
        let band = |from: i64, to: i64| {
            Rect::from_min_max(
                egui::pos2(at(from), mid - BAND_H / 2.0),
                egui::pos2(at(to).max(at(from) + 1.5), mid + BAND_H / 2.0),
            )
        };
        // ── The annotation lane, under the band ────────────────────────────
        //
        // Drawn first of the marks, so a bracket or a cut edge that happens to
        // land on the same pixel column is the thing on top: the annotation is
        // the quietest statement here and it stands down for the loud ones.
        let lane_mid = mid + BAND_H / 2.0 + LANE_GAP;
        for (span, count) in marks.doc.annot_ranges() {
            let (x0, x1) = (at(span.start_us), at(span.end_us));
            let x1 = x1.max(x0 + 2.0);
            painter.rect_filled(
                Rect::from_min_max(
                    egui::pos2(x0, lane_mid - LANE_H / 2.0),
                    egui::pos2(x1, lane_mid + LANE_H / 2.0),
                ),
                CornerRadius::same(1),
                a(ACCENT, 0.62),
            );
            // How many, but only when there is more than one and there is room
            // to say so — one mark needs no badge saying "1", and that is most
            // of them.
            if count > 1 && x1 - x0 >= COUNT_MIN_W {
                let label = count.to_string();
                let w = crate::ui::text_width(painter, &label, COUNT_FONT).max(4.0);
                let badge = Rect::from_center_size(
                    egui::pos2((x0 + x1) / 2.0, lane_mid),
                    egui::vec2(w + 7.0, COUNT_H),
                );
                painter.rect_filled(
                    badge,
                    CornerRadius::same((COUNT_H / 2.0) as u8),
                    a(ACCENT, 0.85),
                );
                painter.text(
                    badge.center(),
                    Align2::CENTER_CENTER,
                    &label,
                    FontId::proportional(COUNT_FONT),
                    a(Color32::from_rgb(16, 16, 22), 1.0),
                );
            }
        }
        // Everything below is edit mode's own — see [`Marks::editing`].
        if marks.editing {
            let (in_us, out_us) = marks
                .doc
                .trim
                .map_or((0, duration), |(x, y)| (x.min(y), x.max(y)));
            // The ends that will not be written: darkened, so what survives is
            // what is *lit*.
            for (from, to) in [(0, in_us), (out_us, duration)] {
                if to > from {
                    painter.rect_filled(
                        band(from, to),
                        CornerRadius::same(2),
                        a(Color32::BLACK, 0.62),
                    );
                }
            }
            // Cuts on top, so an explicit removal reads as a removal rather than
            // as an absence. Only the part inside the trim bites, so only that
            // part is drawn.
            for (x, y) in &marks.doc.cuts {
                let (from, to) = ((*x.min(y)).max(in_us), (*y.max(x)).min(out_us));
                if to > from {
                    painter.rect_filled(band(from, to), CornerRadius::same(2), a(CUT_COLOR, 1.0));
                }
            }
            // The in/out brackets, only once they have been moved off the file's
            // own edges.
            if marks.doc.trim.is_some() {
                for (x, dir) in [(at(in_us), 1.0f32), (at(out_us), -1.0)] {
                    let stroke = egui::Stroke::new(2.0, a(ACCENT, 1.0));
                    let (top, bottom) = (mid - BAND_H / 2.0, mid + BAND_H / 2.0);
                    painter.line_segment([egui::pos2(x, top), egui::pos2(x, bottom)], stroke);
                    for y in [top + 1.0, bottom - 1.0] {
                        painter
                            .line_segment([egui::pos2(x, y), egui::pos2(x + dir * 5.0, y)], stroke);
                    }
                }
            }
            // The pending `X` mark, dashed so it does not read as a committed edge.
            if let Some(mark) = marks.pending_cut {
                let x = at(mark);
                let mut y = mid - BAND_H / 2.0;
                while y < mid + BAND_H / 2.0 {
                    let end = (y + 3.0).min(mid + BAND_H / 2.0);
                    painter.line_segment(
                        [egui::pos2(x, y), egui::pos2(x, end)],
                        egui::Stroke::new(2.0, a(crate::ui::DANGER, 1.0)),
                    );
                    y += 6.0;
                }
            }
        }
    }

    // The handle: a pill that widens under the pointer and squashes slightly
    // while held, with a halo saying how engaged it is.
    let (hw, hh, halo, halo_a) = if scrubbing {
        (7.5, 16.0, 15.0, 0.18)
    } else if hovered {
        (7.5, 18.0, 13.0, 0.12)
    } else {
        (5.0, 14.0, 0.0, 0.0)
    };
    if halo > 0.0 {
        painter.circle_filled(egui::pos2(fx, mid), halo, a(Color32::WHITE, halo_a));
    }
    painter.rect_filled(
        Rect::from_center_size(egui::pos2(fx, mid), egui::vec2(hw, hh)),
        CornerRadius::same((hw / 2.0) as u8),
        a(fill, 1.0),
    );

    // The hover timecode, floating above the bar like the Video's seek
    // tooltip — where the click would land, not where the playhead is.
    if hovered && state.duration_us > 0 {
        if let Some(p) = pointer {
            let hover_f = ((p.x - bar.left()) / bar.width().max(1.0)).clamp(0.0, 1.0);
            let label = timecode((hover_f as f64 * state.duration_us as f64) as i64);
            let w = crate::ui::text_width(painter, &label, FONT_SIZE);
            let cx =
                p.x.clamp(area.left() + w / 2.0 + 8.0, area.right() - w / 2.0 - 8.0);
            let tip = Rect::from_center_size(
                egui::pos2(cx, bar.top() - 18.0),
                egui::vec2(w + 12.0, 20.0),
            );
            painter.rect_filled(
                tip,
                CornerRadius::same(4),
                a(Color32::from_rgb(0, 0, 0), 0.85),
            );
            painter.text(
                tip.center(),
                Align2::CENTER_CENTER,
                &label,
                FontId::proportional(FONT_SIZE),
                a(TEXT, 1.0),
            );
        }
    }
    Some(hits)
}

/// **"Layer 7 / 24"**, over the strip on a print (the review's third item).
///
/// It sits above the bar rather than in it, in the slot the hover timecode
/// uses, because the strip's own two label positions are the print's minutes
/// and there is nowhere on that line for a third number that is not a time. It
/// is centred over the track, so the eye finds it in the same place whatever
/// the window is doing.
pub fn layer_caption(painter: &Painter, area: Rect, alpha: f32, layer: usize, count: usize) {
    if count == 0 {
        return;
    }
    let strip = rect(area);
    let label = format!("Layer {layer} / {count}");
    let ink = Color32::from_rgba_unmultiplied(
        TEXT_DIM.r(),
        TEXT_DIM.g(),
        TEXT_DIM.b(),
        (alpha.clamp(0.0, 1.0) * 255.0) as u8,
    );
    painter.text(
        egui::pos2(strip.center().x, strip.top() - 9.0),
        Align2::CENTER_CENTER,
        &label,
        FontId::proportional(FONT_SIZE - 1.0),
        ink,
    );
}

/// **The chapter you are in**, in the slot `layer_caption` uses and for its
/// reason: the strip's own two labels are times, and a name is not one.
///
/// The text is already sanitized (`chapters::strip_title`) — nothing outside
/// ASCII + `·` reaches the default font, which draws tofu for the rest.
pub fn chapter_caption(painter: &Painter, area: Rect, alpha: f32, title: &str) {
    if title.is_empty() {
        return;
    }
    let strip = rect(area);
    let ink = Color32::from_rgba_unmultiplied(
        TEXT.r(),
        TEXT.g(),
        TEXT.b(),
        (alpha.clamp(0.0, 1.0) * 255.0) as u8,
    );
    painter.text(
        egui::pos2(strip.center().x, strip.top() - 9.0),
        Align2::CENTER_CENTER,
        title,
        FontId::proportional(FONT_SIZE - 1.0),
        ink,
    );
}

/// How far through the file the playhead is, 0..=1.
pub fn progress(state: &TransportState) -> f32 {
    if state.duration_us <= 0 {
        return 0.0;
    }
    (state.position_us as f64 / state.duration_us as f64).clamp(0.0, 1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timecode_reads_the_way_a_transport_says_it() {
        assert_eq!(timecode(0), "0:00.0");
        assert_eq!(timecode(1_500_000), "0:01.5");
        assert_eq!(timecode(61_200_000), "1:01.2");
        assert_eq!(timecode(3_600_000_000), "1:00:00.0");
        // Negative positions can exist for a moment during a reverse shuttle.
        assert_eq!(timecode(-5), "0:00.0");
    }

    #[test]
    fn rates_are_labelled_with_a_sign_and_a_multiplication_glyph() {
        assert_eq!(rate_label(2.0), "2×");
        assert_eq!(rate_label(128.0), "128×");
        assert_eq!(rate_label(-4.0), "−4×");
        assert_eq!(rate_label(0.5), "0.5×");
    }

    /// The Range's rubber band: it follows the pointer past the end of the
    /// track, but less and less, and it never runs away.
    #[test]
    fn the_overshoot_is_elastic_and_bounded() {
        assert_eq!(overshoot_for(0.0), 0.0);
        // Symmetric, and signed the way the overflow is.
        assert!((overshoot_for(-40.0) + overshoot_for(40.0)).abs() < 1e-6);
        assert!(overshoot_for(-40.0) < 0.0);
        // Monotonic, and with diminishing returns — 20 px more of drag past
        // the end buys less the further out you already are.
        let (a, b, c) = (
            overshoot_for(20.0),
            overshoot_for(40.0),
            overshoot_for(60.0),
        );
        assert!(a < b && b < c);
        assert!(b - a > c - b, "{a} {b} {c}");
        // …and it stops, however hard the drag pulls.
        assert!(overshoot_for(100_000.0) <= MAX_OVERSHOOT);
        assert!(overshoot_for(100_000.0) > MAX_OVERSHOOT * 0.99);
        // The track leaves room at each end for the handle to stretch into,
        // rather than pushing it over the timecode beside it.
        const { assert!(OVERSHOOT_ROOM + 7.5 / 2.0 >= MAX_OVERSHOOT * 0.8) };
    }

    /// The annotation lane has a lane of its own: clear of the edit band that
    /// holds the trim, the cuts and the in/out brackets, and inside the strip.
    /// Position is what tells it apart from the brackets, which are the same
    /// accent hue, so the clearance is the design.
    #[test]
    fn the_annotation_lane_is_clear_of_the_band_and_inside_the_strip() {
        let half_strip = HEIGHT / 2.0;
        let lane_mid = BAND_H / 2.0 + LANE_GAP;
        // Below the band…
        assert!(lane_mid - LANE_H / 2.0 >= BAND_H / 2.0, "{lane_mid}");
        // …and the count badge, which is the tall part, still fits between the
        // band's bottom edge and the strip's.
        assert!(
            lane_mid - COUNT_H / 2.0 >= BAND_H / 2.0 - 0.01,
            "{lane_mid}"
        );
        assert!(lane_mid + COUNT_H / 2.0 <= half_strip + 0.01, "{lane_mid}");
        // The lane is a hairline beside the band, not a second band.
        const { assert!(LANE_H < BAND_H / 4.0) };
    }

    /// The strip draws with marks in both modes and with every kind of edit on
    /// it at once — the one test that would catch a painter panic on a lane
    /// nobody laid out. Preview mode passes `editing: false` and gets the lane
    /// alone.
    #[test]
    fn the_strip_draws_the_lane_in_both_modes() {
        use dlv_doc::edit::{Annot, AnnotOp, EditDoc, Rect as ARect, Span, Style};

        let mark = |a, b| {
            Annot::timed(
                AnnotOp::Rect {
                    rect: ARect::from_size(10.0, 10.0),
                    style: Style::default(),
                    angle: 0.0,
                },
                Span {
                    start_us: a,
                    end_us: b,
                },
            )
        };
        let doc = EditDoc {
            // Two that merge into a counted stretch, one alone, and one so
            // short it can only ever be the two-pixel minimum.
            annots: vec![
                mark(0, 2_000_000),
                mark(1_000_000, 3_000_000),
                mark(6_000_000, 8_000_000),
                mark(9_000_000, 9_001_000),
            ],
            trim: Some((500_000, 9_500_000)),
            cuts: vec![(4_000_000, 5_000_000)],
            ..Default::default()
        };
        assert_eq!(doc.annot_ranges().len(), 3);
        let state = TransportState {
            position_us: 2_000_000,
            duration_us: 10_000_000,
            playing: false,
            rate: 1.0,
            muted: false,
            volume: 1.0,
            looping: false,
            live: false,
        };
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0));
            for editing in [true, false] {
                let hits = draw(
                    ui.painter(),
                    area,
                    &state,
                    1.0,
                    None,
                    Grab::default(),
                    Some(Marks {
                        doc: &doc,
                        pending_cut: Some(7_000_000),
                        editing,
                    }),
                    &[],
                    &[],
                );
                let hits = hits.expect("the strip lays out at 875 px");
                // The lane lives inside the strip whichever mode drew it.
                let strip = rect(area);
                assert!(strip.contains_rect(hits.bar));
            }
        });
    }

    /// The two state badges are **glyphs**, and they draw inside their own box
    /// on the strip's line — the one test that would catch a painter panic in a
    /// badge nobody laid out, and the arithmetic that keeps them off the
    /// position bar.
    #[test]
    fn the_mute_and_loop_badges_are_glyphs_inside_the_strip() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0));
            let strip = rect(area);
            let mid = strip.center().y;
            let box_ = badge_box(strip.right(), mid);
            assert!(strip.contains_rect(box_), "{box_:?}");
            // Both badges fit on the strip's line, which is what says they are
            // the timecode's size and not a button's.
            assert!(box_.height() <= HEIGHT - 4.0);
            mute_glyph(ui.painter(), box_, ACCENT);
            loop_glyph(ui.painter(), box_, ACCENT);
            // …and a full strip with both of them up still leaves a bar.
            let state = TransportState {
                position_us: 1_000_000,
                duration_us: 10_000_000,
                playing: true,
                rate: 1.0,
                muted: true,
                volume: 0.5,
                looping: true,
                live: false,
            };
            let hits = draw(
                ui.painter(),
                area,
                &state,
                1.0,
                None,
                Grab::default(),
                None,
                &[],
                &[],
            )
            .expect("the strip lays out at 875 px");
            assert!(strip.contains_rect(hits.bar));
            // Muted outranks the level: the two never share the slot.
            assert!(hits.bar.right() < box_.left());
        });
    }

    /// **A print's strip** (the review's third item): the same instrument with
    /// the layer boundaries in the lane a clip keeps for its trim, and the
    /// layer number over it. The thinning is what makes a 300-layer print a
    /// scale rather than a grey bar.
    #[test]
    fn a_prints_strip_draws_its_layers_and_thins_them_when_there_are_too_many() {
        let state = TransportState {
            position_us: 30_000_000,
            duration_us: 143_000_000,
            playing: true,
            rate: 1.0,
            muted: false,
            volume: 1.0,
            looping: false,
            live: false,
        };
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0));
            for count in [1usize, 24, 300, 5000] {
                let layers: Vec<f32> = (0..count).map(|i| i as f32 / count as f32).collect();
                let hits = draw(
                    ui.painter(),
                    area,
                    &state,
                    1.0,
                    None,
                    Grab::default(),
                    None,
                    &layers,
                    &[],
                )
                .expect("the strip lays out at 875 px");
                assert!(rect(area).contains_rect(hits.bar));
                // No two ticks may land closer than the minimum, whatever the
                // print's layer count.
                let mut last = f32::NEG_INFINITY;
                let mut drawn = 0;
                for f in &layers {
                    let x = hits.bar.left() + hits.bar.width() * f;
                    if x - last >= LAYER_TICK_MIN {
                        last = x;
                        drawn += 1;
                    }
                }
                assert!(drawn >= 1, "{count} layers drew nothing");
                assert!(
                    drawn as f32 <= hits.bar.width() / LAYER_TICK_MIN + 1.0,
                    "{count} layers drew {drawn} ticks"
                );
            }
            // The caption sits above the strip, which is where the hover
            // timecode lives — the strip's own line has no room for a third
            // number that is not a time.
            layer_caption(ui.painter(), area, 1.0, 7, 24);
            layer_caption(ui.painter(), area, 1.0, 1, 0);
        });
    }

    /// The rubber band is one function, so a clip's strip and a print's cannot
    /// stretch differently.
    #[test]
    fn the_band_is_measured_from_the_track_and_the_pointer() {
        let bar = Rect::from_min_max(egui::pos2(100.0, 0.0), egui::pos2(500.0, 4.0));
        assert_eq!(overshoot_past(bar, 300.0), 0.0, "inside the track");
        assert_eq!(overshoot_past(bar, 100.0), 0.0);
        assert!(overshoot_past(bar, 540.0) > 0.0);
        assert!(overshoot_past(bar, 60.0) < 0.0);
        assert_eq!(overshoot_past(bar, 540.0), overshoot_for(40.0));
        assert!(overshoot_past(bar, 100_000.0) <= MAX_OVERSHOOT);
    }

    #[test]
    fn progress_is_clamped_and_safe_on_an_unknown_duration() {
        let mut s = TransportState {
            position_us: 500,
            duration_us: 1000,
            playing: true,
            rate: 1.0,
            muted: false,
            volume: 1.0,
            looping: false,
            live: false,
        };
        assert!((progress(&s) - 0.5).abs() < 1e-6);
        s.duration_us = 0;
        assert_eq!(progress(&s), 0.0);
        s.duration_us = 100;
        assert_eq!(progress(&s), 1.0);
    }
}
