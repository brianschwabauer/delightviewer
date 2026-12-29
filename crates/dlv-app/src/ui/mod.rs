//! The egui overlays: the info bar, toasts, the rename field, the keymap help.
//!
//! All of them are drawn as **overlays over the image** rather than as egui
//! side panels. A quick look is a picture in a small fixed window (§1,
//! 875×600); reserving a column of it for a panel would letterbox the image
//! smaller the moment `i` is pressed, which is the opposite of what the key is
//! for. They paint into the same `Ui` the image is drawn in, after it.
//!
//! The one exception is the grade panel (`gradepanel`), and only while it is
//! docked: it is a sidebar in delightvideo's style, a tool you sit in front of
//! rather than a glance at a fact, and a grade has to be judged against the
//! whole picture — so docked, it takes its column and the picture refits
//! beside it rather than going on under it. Floating, it is an overlay like
//! the rest.
//!
//! Two of them go further and give up their plate as well: the transport strip
//! along the bottom and the info bar along the top are scrims — a gradient off
//! the window edge under white type — so they read as chrome the picture is
//! *under* rather than as boxes sitting on it.

pub mod blank;
pub mod chords;
pub mod details;
pub mod dismiss;
pub mod editbar;
pub mod find;
pub mod formfill;
pub mod gradepanel;
pub mod help;
pub mod histogram;
pub mod hover;
pub mod info;
pub mod links;
pub mod loupe;
pub mod menu;
pub mod pagejump;
pub mod password;
pub mod printdialog;
pub mod rename;
pub mod saveas;
pub mod signature;
pub mod slider;
pub mod toast;
pub mod tooltip;
pub mod transport;
pub mod waveform;

use egui::{Color32, CornerRadius, Stroke, StrokeKind};

/// The overlay card look, shared by every panel here so they read as one
/// surface: a near-opaque plate over the image, a hairline edge to lift it off
/// whatever it is covering, and generous corner rounding.
pub const CARD_BG: Color32 = Color32::from_rgba_premultiplied(21, 21, 28, 238);
pub const CARD_EDGE: Color32 = Color32::from_rgb(47, 53, 73);
pub const TEXT: Color32 = Color32::from_rgb(192, 202, 245);
pub const TEXT_DIM: Color32 = Color32::from_rgb(130, 139, 184);
pub const ACCENT: Color32 = Color32::from_rgb(122, 162, 247);
pub const DANGER: Color32 = Color32::from_rgb(247, 118, 142);
/// The plate under a field that is being typed into — the dark ground the
/// accent border sits on, and the one thing on screen that says the keyboard is
/// going *there*. Shared by the page number and the form field (§6 M8), which
/// is what makes the two look like one control drawn in two places.
pub const FIELD_PLATE: Color32 = Color32::from_black_alpha(150);

pub const CARD_ROUNDING: u8 = 10;
pub const CARD_PADDING: f32 = 14.0;
/// Distance from the window edge to any overlay.
pub const MARGIN: f32 = 16.0;
/// Body text size across the overlays.
pub const FONT_SIZE: f32 = 12.0;
/// A row of a stacked key/value list. Nothing lays one out at the moment — the
/// info card that did became a single-line bar — but it is the number the
/// overlays' vertical rhythm is built on and the next one will want it.
#[allow(dead_code)]
pub const LINE_HEIGHT: f32 = 18.0;

/// Paint a card background with its hairline edge.
pub fn card(painter: &egui::Painter, rect: egui::Rect) {
    painter.rect_filled(rect, CornerRadius::same(CARD_ROUNDING), CARD_BG);
    painter.rect_stroke(
        rect,
        CornerRadius::same(CARD_ROUNDING),
        Stroke::new(1.0, CARD_EDGE),
        StrokeKind::Inside,
    );
}

// ── Scrims ─────────────────────────────────────────────────────────────────
//
// The wash of black that lifts white chrome off an arbitrary picture. Both the
// info bar and the transport strip wear one, so both come from here.
//
// **Why it is not a linear ramp.** A straight interpolation from opaque to
// clear has a corner at each end — the alpha is falling at a constant rate and
// then, abruptly, is not — and the eye is extremely good at finding exactly
// that discontinuity. On a flat sky or a plain wall it shows up as a visible
// line across the picture where the scrim "ends", plus a second one where it
// leaves the chrome, and no amount of shortening the ramp removes them: they
// are the corners, not the length.
//
// So the falloff is a **raised cosine, biased toward the edge**. A raised
// cosine has zero slope at *both* ends, so the scrim leaves the chrome and
// arrives at the picture with nothing for the eye to catch; the exponent
// pushes the mass of the darkness back toward the window edge, which is what
// keeps a curve that fades this gently from washing out the middle of the
// frame. And because a gentle curve needs further to get to nothing, the fade
// is roughly three times the length the linear ramp was — the tail is longer
// but the *visible* extent is about the same, since the last quarter of it is
// under three units of alpha.

/// How far past the chrome the scrim keeps fading. Long on purpose — see above.
pub const SCRIM_FADE: f32 = 132.0;
/// Bias on the falloff. 1 is a plain raised cosine; higher pulls the darkness
/// toward the edge, so the ramp can be long without graying the picture.
const SCRIM_BIAS: f32 = 2.5;
/// How many quads the ramp is built from. Each one interpolates linearly
/// between its two ends, so this is how finely the curve is sampled — high
/// enough that the per-band corners are far below one step of alpha.
const SCRIM_BANDS: usize = 40;

/// The falloff curve: 1 at the chrome, 0 at the far end of the fade, flat at
/// both.
fn scrim_falloff(t: f32) -> f32 {
    let raised = 0.5 + 0.5 * (std::f32::consts::PI * t.clamp(0.0, 1.0)).cos();
    raised.powf(SCRIM_BIAS)
}

/// The scrim as bands of `(y0, y1, alpha at y0, alpha at y1)`, running from
/// `edge` in direction `dir` (+1 down, −1 up).
///
/// Separate from the painting so the one property that matters can be tested
/// without a GPU: **the bands are contiguous**. Each band's far edge is the
/// next band's near edge, bit for bit, and the flat part under the chrome is
/// the first band rather than a separate shape.
///
/// That last point is the fix for a real bug. The flat part used to be a
/// `rect_filled` and only the ramp was a mesh — and epaint *feathers* a rect's
/// edge over about a pixel while a mesh's edge is hard. Where the two met, one
/// row of pixels could end up covered by neither, and the picture showed
/// through it: a bright hairline ruled across the frame just above the video
/// controls, at whatever height the strip happened to put it. It came and went
/// with the window size, because whether that row falls in the gap depends on
/// where the boundary lands between two device pixels. With one mesh there is
/// no boundary to fall between.
fn scrim_bands(edge: f32, dir: f32, hold: f32) -> Vec<(f32, f32, f32, f32)> {
    let mut out = Vec::with_capacity(SCRIM_BANDS + 1);
    let start = edge + dir * hold;
    if hold > 0.0 {
        out.push((edge, start, 1.0, 1.0));
    }
    let step = SCRIM_FADE / SCRIM_BANDS as f32;
    let mut y = start;
    for i in 0..SCRIM_BANDS {
        let (t0, t1) = (
            i as f32 / SCRIM_BANDS as f32,
            (i + 1) as f32 / SCRIM_BANDS as f32,
        );
        // The next edge is carried forward rather than recomputed, so
        // consecutive bands share a coordinate exactly and not merely to
        // within float error.
        let next = start + dir * (i + 1) as f32 * step;
        out.push((y, next, scrim_falloff(t0), scrim_falloff(t1)));
        y = next;
    }
    out
}

/// Paint a scrim along one edge of `area`: `hold` points at full `peak` alpha
/// — the strip the chrome itself sits in — and then [`SCRIM_FADE`] points of
/// falloff into the picture. `from_top` flips it for the info bar.
pub fn scrim(painter: &egui::Painter, area: egui::Rect, hold: f32, peak: f32, from_top: bool) {
    let peak = peak.clamp(0.0, 1.0);
    if peak <= 0.004 {
        return;
    }
    let black = |a: f32| Color32::from_rgba_unmultiplied(0, 0, 0, (a * peak * 255.0).round() as u8);
    // Where the scrim starts, and which way it runs.
    let (edge, dir) = match from_top {
        true => (area.top(), 1.0),
        false => (area.bottom(), -1.0),
    };
    let mut mesh = egui::Mesh::default();
    for (y0, y1, a0, a1) in scrim_bands(edge, dir, hold) {
        let (c0, c1) = (black(a0), black(a1));
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(egui::pos2(area.left(), y0), c0);
        mesh.colored_vertex(egui::pos2(area.right(), y0), c0);
        mesh.colored_vertex(egui::pos2(area.right(), y1), c1);
        mesh.colored_vertex(egui::pos2(area.left(), y1), c1);
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// Blend two colors — the hover ramp, in the absence of a cascade.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

/// Measure a line of text without drawing it — the overlays lay themselves out
/// by hand, so they need this before they know how big a card to paint.
pub fn text_width(painter: &egui::Painter, text: &str, size: f32) -> f32 {
    text_width_in(painter, text, egui::FontId::proportional(size))
}

/// The same, in a named font.
///
/// The distinction is not pedantry: every shortcut on the chrome is *drawn*
/// monospace and used to be *measured* proportional, and egui's monospace is
/// the wider of the two — so every box sized around a key came out too narrow
/// and the key printed over whatever was to its left.
pub fn text_width_in(painter: &egui::Painter, text: &str, font: egui::FontId) -> f32 {
    painter
        .layout_no_wrap(text.to_string(), font, Color32::WHITE)
        .rect
        .width()
}

/// The font every keyboard shortcut on the chrome is drawn in.
pub fn key_font(size: f32) -> egui::FontId {
    egui::FontId::monospace(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bug that put a hairline across the picture above the video
    /// controls: two shapes meeting at a boundary that could fall between two
    /// device pixels. There is one shape now, and its bands are contiguous —
    /// each band's far edge **is** the next one's near edge, bit for bit.
    #[test]
    fn the_scrim_is_one_contiguous_strip_with_no_join_in_it() {
        // Both directions, and a boundary deliberately on a fractional pixel —
        // the case that made the seam appear and disappear with window size.
        for (edge, dir) in [(600.0f32, -1.0f32), (0.0, 1.0)] {
            let bands = scrim_bands(edge, dir, 46.0 * 1.28);
            assert_eq!(bands.len(), SCRIM_BANDS + 1);
            assert_eq!(bands[0].0, edge, "the strip starts at the window edge");
            for pair in bands.windows(2) {
                assert_eq!(pair[0].1, pair[1].0, "a gap the picture could show through");
            }
        }
    }

    /// The curve: full under the chrome, nothing at the far end, and never
    /// getting darker on the way — a scrim that brightened anywhere in the
    /// middle would read as a band of its own.
    #[test]
    fn the_falloff_runs_from_full_to_nothing_and_only_downwards() {
        let bands = scrim_bands(600.0, -1.0, 46.0);
        assert_eq!(bands[0].2, 1.0);
        assert_eq!(bands[0].3, 1.0, "the hold is flat");
        let last = bands.last().expect("bands");
        assert!(
            last.3.abs() < 1e-6,
            "the tail reaches nothing, got {}",
            last.3
        );
        for (i, b) in bands.iter().enumerate() {
            assert!(b.3 <= b.2 + 1e-6, "band {i} brightens: {b:?}");
        }
        // Flat at both ends is what keeps the eye off the two joins with what
        // is either side of it: the first and last steps are far smaller than
        // the steepest one in the middle.
        let steps: Vec<f32> = bands[1..].iter().map(|b| b.2 - b.3).collect();
        let steepest = steps.iter().cloned().fold(0.0f32, f32::max);
        assert!(
            steps[0] < steepest / 4.0,
            "a corner where it leaves the chrome"
        );
        assert!(
            steps[steps.len() - 1] < steepest / 4.0,
            "a corner where it meets the picture"
        );
    }
}
