//! The audio view (§4.6): `dv_media::generate_waveform` peaks as two filled
//! bands across the content area — the loudest thing in each column behind the
//! *average* of each column — with the playhead over both.
//!
//! A bare audio file has no picture, so the waveform *is* the picture — it
//! gets the whole content rect the way an image would, letterboxed by nothing.
//! A *tagged* one does have a picture, and then the waveform steps down into a
//! band along the bottom and hands the rest to the sleeve. Which of the two it
//! is comes from the probe, not from whether the art has finished decoding, so
//! the layout is settled the moment the file opens and nothing moves under the
//! pointer when the picture lands.
//!
//! Clicking or dragging on the *waveform* seeks (§6 M2), which is the one
//! gesture this view has: arrow keys stay sibling navigation, `jkl` stay
//! transport. The sleeve is not a scrubber — a click on it does nothing, which
//! is why [`rects`] exists rather than two functions that could drift apart.

use egui::{Color32, Painter, Pos2, Rect, Shape};

use dv_media::Waveform;

use crate::ui::{ACCENT, TEXT_DIM};

/// How tall the waveform draws, as a fraction of the content rect.
const AMPLITUDE: f32 = 0.34;
/// Column budget: one polygon point per pixel is plenty, and it keeps the
/// tessellator's work proportional to the window rather than to the file.
const MAX_COLUMNS: usize = 1200;
/// How far a quiet file may be lifted so its shape is legible. A viewer is not
/// a meter: a -18 dBFS recording must not draw as a hairline just because a
/// louder file exists somewhere. Capped, so near-silence stays near-silent.
const MAX_NORMALIZE: f32 = 8.0;

/// The shape of the height curve, applied to every value both layers draw.
///
/// A loud master lives at the top of the range, and the peaks are quantised to
/// ±127, so anything at or over full scale lands on the same number: on the
/// song this was tuned against, three quarters of the columns peak at 1.0. Draw
/// that straight and the result is a block with a song hidden inside it.
///
/// An exponent above 1 is monotone — louder is never shorter, and nothing is
/// invented — but it spreads the *top* of the range, so the gap between a verse
/// at 0.8 and a chorus at 1.0 becomes a gap the eye can see. It pays for that
/// by squashing the quiet end, which is exactly what the envelope layer behind
/// the body is for: a passage the curve flattens here still draws its true
/// height there.
const CURVE: f32 = 2.0;

/// The body: the mean of each column, and the layer that carries the dynamics.
const BODY: Color32 = Color32::from_rgb(61, 74, 110);
/// The envelope behind it — the same colour, faint enough to read as the reach
/// of the loudest sample in the column rather than as the fill itself. A
/// brickwalled master still shows as brickwalled; it just no longer swallows
/// the shape in front of it.
const ENVELOPE_ALPHA: u8 = 72;

/// How much of the audio view the waveform keeps when it is sharing with a
/// sleeve. A third reads as "the picture, with its sound underneath"; the
/// clamps stop a tall window turning the band into a second picture and a
/// short one squeezing it into a line.
const BAND_FRACTION: f32 = 0.30;
const BAND_MIN: f32 = 96.0;
const BAND_MAX: f32 = 220.0;
/// Air between the sleeve and the waveform band.
const ART_GAP: f32 = 16.0;
/// Below this, the space left over is not a picture, it is a strip. The sleeve
/// is dropped entirely and the waveform takes the whole rect back — better one
/// thing at a full size than two at neither.
const ART_MIN_HEIGHT: f32 = 120.0;
/// The sleeve's corner rounding, in points.
pub const ART_CORNER: u8 = 12;

/// The audio view's two slots: `(sleeve, waveform)`.
///
/// **The single source of truth for this view's geometry.** Drawing and seek
/// hit-testing both come through here, so there is no arrangement in which a
/// click lands on a waveform that is drawn somewhere else.
///
/// `has_art` is the probe's answer — "this file has a picture in it" — not
/// "the picture is ready". The sleeve's slot is `None` when the file has no
/// art, and also when what would be left for it is too short to be worth
/// calling a picture.
pub fn rects(area: Rect, has_art: bool) -> (Option<Rect>, Rect) {
    let strip = crate::ui::transport::rect(area);
    let full = Rect::from_min_max(
        egui::pos2(area.left() + 24.0, area.top() + 24.0),
        egui::pos2(area.right() - 24.0, strip.top() - 16.0),
    );
    if !has_art {
        return (None, full);
    }
    let band = (full.height() * BAND_FRACTION).clamp(BAND_MIN, BAND_MAX);
    let art_height = full.height() - band - ART_GAP;
    if art_height < ART_MIN_HEIGHT {
        return (None, full);
    }
    (
        Some(Rect::from_min_max(
            full.left_top(),
            egui::pos2(full.right(), full.top() + art_height),
        )),
        Rect::from_min_max(
            egui::pos2(full.left(), full.bottom() - band),
            full.right_bottom(),
        ),
    )
}

/// The rect the waveform is drawn in — also what a seek click is measured
/// against. It leaves the bottom of the window to the transport strip, and the
/// top of it to the sleeve when there is one.
pub fn rect(area: Rect, has_art: bool) -> Rect {
    rects(area, has_art).1
}

/// Where a sleeve of `size` pixels sits inside its slot: aspect-fit, centred,
/// and never blown up past one point per pixel. A 300 px cover in a 600 pt
/// slot draws at 300 pt with air around it, which is what it looks like in
/// every music player — an upscaled 300 px JPEG is a smear, and the slot is
/// not a frame that has to be filled.
pub fn art_fit(slot: Rect, size: (u32, u32)) -> Rect {
    let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
    let scale = (slot.width() / w).min(slot.height() / h).clamp(0.0, 1.0);
    Rect::from_center_size(slot.center(), egui::vec2(w * scale, h * scale))
}

/// Draw the peaks. `progress` is the playhead, 0..=1.
pub fn draw(painter: &Painter, area: Rect, has_art: bool, waveform: &Waveform, progress: f32) {
    let rect = rect(area, has_art);
    if rect.width() < 10.0 || rect.height() < 10.0 {
        return;
    }
    let mid = rect.center().y;
    let amp = rect.height() * AMPLITUDE;

    // The zero line is always drawn: it is what an empty or silent file looks
    // like, and it is the thing the playhead crosses.
    painter.line_segment(
        [egui::pos2(rect.left(), mid), egui::pos2(rect.right(), mid)],
        egui::Stroke::new(1.0, Color32::from_rgb(47, 53, 73)),
    );

    let peaks = &waveform.peaks;
    let gain = normalize_gain(peaks);
    if !peaks.is_empty() {
        let columns = peaks.len().clamp(2, MAX_COLUMNS);
        let mut env_top: Vec<Pos2> = Vec::with_capacity(columns);
        let mut env_bottom: Vec<Pos2> = Vec::with_capacity(columns);
        let mut body_top: Vec<Pos2> = Vec::with_capacity(columns);
        let mut body_bottom: Vec<Pos2> = Vec::with_capacity(columns);
        for c in 0..columns {
            // Each column summarises the bucket range it covers, so zooming
            // the window never invents detail or drops a transient.
            let lo = c * peaks.len() / columns;
            let hi = ((c + 1) * peaks.len() / columns)
                .max(lo + 1)
                .min(peaks.len());
            let column = column_summary(peaks, lo, hi);
            let x = rect.left() + rect.width() * (c as f32 / (columns - 1) as f32);
            env_top.push(egui::pos2(x, mid - height(column.env_max, gain, amp)));
            env_bottom.push(egui::pos2(x, mid - height(column.env_min, gain, amp)));
            body_top.push(egui::pos2(x, mid - height(column.mean_max, gain, amp)));
            body_bottom.push(egui::pos2(x, mid - height(column.mean_min, gain, amp)));
        }
        // The reach goes down first and the body over it: every column's mean
        // sits inside its own extremes, so the body is always contained and the
        // pale layer only ever shows as a halo around it.
        let faint = Color32::from_rgba_unmultiplied(BODY.r(), BODY.g(), BODY.b(), ENVELOPE_ALPHA);
        // One screen pixel of ramp, in points — the width egui's own fills
        // feather by, so the two layers' edges sit as softly as everything
        // else drawn in this window.
        let feather = 0.5 / painter.ctx().pixels_per_point().max(1.0);
        painter.add(Shape::mesh(ribbon(&env_top, &env_bottom, faint, feather)));
        painter.add(Shape::mesh(ribbon(&body_top, &body_bottom, BODY, feather)));
    }

    // The played part of the waveform is tinted, and the playhead is a hairline
    // with a cap, so the position reads at a glance without any text.
    let x = rect.left() + rect.width() * progress.clamp(0.0, 1.0);
    painter.rect_filled(
        Rect::from_min_max(rect.left_top(), egui::pos2(x, rect.bottom())),
        0,
        Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), 26),
    );
    painter.line_segment(
        [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
        egui::Stroke::new(1.5, ACCENT),
    );
    painter.circle_filled(egui::pos2(x, rect.top()), 3.0, ACCENT);
}

/// The band between two edges as a mesh: each neighbouring pair of columns
/// becomes two triangles, in file order.
///
/// **Not [`Shape::convex_polygon`]**, which is what this drew before the body
/// layer existed. egui fills a closed path with a *triangle fan from its first
/// point*, and a fan is only faithful to a convex outline. A waveform is the
/// opposite of convex — every quiet passage is a dip — and each fan triangle
/// spans from the left edge of the file straight over those dips, filling them
/// in. On a single full-scale envelope that is invisible, which is why it
/// survived this long; on a layer whose whole job is the dips it draws exactly
/// the block this view exists to stop drawing. A strip only ever fills between
/// two adjacent columns, so what lands on screen is what was summarised.
///
/// What a mesh does not get for free is egui's antialiasing, so `feather` adds
/// it back where this shape needs it: a strip of vertices `feather` points
/// above the top edge and below the bottom one, fading to transparent, which is
/// the same trick epaint's own fill uses. Vertical rather than perpendicular
/// because the edge that stair-steps is the near-horizontal one — a column's
/// top against its neighbour's — and a vertical ramp is exactly the correction
/// for that. Passed in rather than assumed, so the ramp can be one screen pixel
/// wide whatever the window's scale is.
///
/// Six triangles per column gap, two of them the fill the fan would have drawn.
fn ribbon(top: &[Pos2], bottom: &[Pos2], color: Color32, feather: f32) -> egui::Mesh {
    let mut mesh = egui::Mesh::default();
    let n = top.len().min(bottom.len());
    if n < 2 {
        return mesh;
    }
    mesh.reserve_vertices(n * 4);
    mesh.reserve_triangles((n - 1) * 6);
    for i in 0..n {
        // Four per column, outside in: the two ramps and the two real edges.
        mesh.colored_vertex(top[i] - egui::vec2(0.0, feather), Color32::TRANSPARENT);
        mesh.colored_vertex(top[i], color);
        mesh.colored_vertex(bottom[i], color);
        mesh.colored_vertex(bottom[i] + egui::vec2(0.0, feather), Color32::TRANSPARENT);
    }
    for i in 0..n as u32 - 1 {
        let a = i * 4;
        // The ramp above, the fill, the ramp below — each a quad between this
        // column and the next, and never reaching past either of them.
        for (lo, hi) in [(a, a + 1), (a + 1, a + 2), (a + 2, a + 3)] {
            mesh.add_triangle(lo, hi, lo + 4);
            mesh.add_triangle(hi, hi + 4, lo + 4);
        }
    }
    mesh
}

/// What one drawn column knows about the buckets under it, in raw peak units.
///
/// Four numbers rather than two because the view draws two layers from the same
/// data: the extremes are how far the column *reached*, and the means are what
/// it mostly *did*. On a quiet recording the two nearly coincide; on a
/// brickwalled one they are the whole difference between a picture and a block.
struct Column {
    /// The loudest positive sample in the range — today's shape, drawn pale.
    env_max: f32,
    /// The loudest negative sample in the range.
    env_min: f32,
    /// The mean of the buckets' positive peaks — the body's top.
    mean_max: f32,
    /// The mean of the buckets' negative peaks — the body's bottom.
    mean_min: f32,
}

/// Summarise `peaks[lo..hi]` into the four numbers one column draws.
///
/// Pure, and separate from the painting, because this is the part with an
/// opinion in it: which arithmetic turns twenty-six buckets into one column is
/// the whole of why a loud song looks like a song.
fn column_summary(peaks: &[(i8, i8)], lo: usize, hi: usize) -> Column {
    let hi = hi.min(peaks.len());
    if lo >= hi {
        return Column {
            env_max: 0.0,
            env_min: 0.0,
            mean_max: 0.0,
            mean_min: 0.0,
        };
    }
    let slice = &peaks[lo..hi];
    let mut env_min = i32::MAX;
    let mut env_max = i32::MIN;
    let mut sum_min = 0i32;
    let mut sum_max = 0i32;
    for &(a, b) in slice {
        env_min = env_min.min(a as i32);
        env_max = env_max.max(b as i32);
        sum_min += a as i32;
        sum_max += b as i32;
    }
    let n = slice.len() as f32;
    Column {
        env_max: env_max as f32,
        env_min: env_min as f32,
        mean_max: sum_max as f32 / n,
        mean_min: sum_min as f32 / n,
    }
}

/// A raw peak value, in ±127 units, as a signed height in points from the zero
/// line: normalised, clamped to full scale, bent by [`CURVE`] and scaled.
///
/// Sign is carried around the curve rather than through it, so the two halves
/// of the ribbon are mirror images and a silent column is a flat line.
fn height(peak: f32, gain: f32, amp: f32) -> f32 {
    let v = (peak * gain / 127.0).clamp(-1.0, 1.0);
    v.abs().powf(CURVE) * amp * if v.is_sign_negative() { -1.0 } else { 1.0 }
}

/// Display gain for a set of peaks: enough to fill the ribbon, never more than
/// [`MAX_NORMALIZE`], and never applied to something that is essentially
/// silent (which would draw dither as a waveform).
fn normalize_gain(peaks: &[(i8, i8)]) -> f32 {
    let loudest = peaks
        .iter()
        .map(|&(lo, hi)| (lo as i32).abs().max((hi as i32).abs()))
        .max()
        .unwrap_or(0) as f32;
    if loudest < 4.0 {
        return 1.0;
    }
    (127.0 / loudest).clamp(1.0, MAX_NORMALIZE)
}

/// Nothing decoded yet — say so where the waveform will be, rather than
/// leaving the window empty while the decode pass runs.
pub fn draw_pending(painter: &Painter, area: Rect, has_art: bool) {
    let rect = rect(area, has_art);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "reading waveform…",
        egui::FontId::proportional(crate::ui::FONT_SIZE),
        TEXT_DIM,
    );
}

/// Where in the file a click at `x` points, 0..=1. `None` when the pointer is
/// nowhere near the waveform.
pub fn seek_fraction(area: Rect, has_art: bool, pos: Pos2) -> Option<f32> {
    let rect = rect(area, has_art);
    // Generous vertically (the waveform is a thin ribbon in a tall rect) but
    // measured against the real rect, so its left edge is 0.0 exactly.
    if !rect.expand(12.0).contains(pos) || rect.width() <= 0.0 {
        return None;
    }
    Some(((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0))
    }

    #[test]
    fn the_waveform_leaves_room_for_the_transport_strip() {
        let r = rect(area(), false);
        assert!(r.bottom() < crate::ui::transport::rect(area()).top());
        assert!(r.width() > 700.0);
    }

    #[test]
    fn a_sleeve_pushes_the_waveform_into_a_band_at_the_bottom() {
        let (art, wave) = rects(area(), true);
        let full = rect(area(), false);
        let art = art.expect("800×600 has room for a sleeve");
        // The band is the fraction, and it still ends where the full rect did.
        assert!((wave.height() - full.height() * BAND_FRACTION).abs() < 0.01);
        assert_eq!(wave.bottom(), full.bottom());
        // The sleeve takes the rest, with the gap between them and nothing
        // spilling outside what the waveform used to own.
        assert_eq!(art.top(), full.top());
        assert!((wave.top() - art.bottom() - ART_GAP).abs() < 0.01);
        assert_eq!(art.width(), full.width());
        // Both slots span the same column, so nothing is off-centre.
        assert_eq!(art.left(), wave.left());
        assert_eq!(art.right(), wave.right());
    }

    #[test]
    fn a_window_too_short_for_a_picture_gives_the_waveform_everything_back() {
        // 300 px tall: the band clamps to its 96 pt minimum, which leaves the
        // sleeve under 120 pt and so leaves it nothing.
        let short = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 300.0));
        let (art, wave) = rects(short, true);
        assert!(art.is_none());
        assert_eq!(wave, rect(short, false));
        // …and a file with no art never gets a slot however tall the window is.
        assert!(rects(area(), false).0.is_none());
    }

    #[test]
    fn a_sleeve_is_fitted_and_centred_but_never_enlarged() {
        let slot = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        // Square art is bounded by the short side and centred across the long.
        let r = art_fit(slot, (1000, 1000));
        assert_eq!(r.size(), egui::vec2(300.0, 300.0));
        assert_eq!(r.center(), slot.center());
        // A wide cover is bounded by the width instead.
        assert_eq!(art_fit(slot, (2000, 1000)).size(), egui::vec2(400.0, 200.0));
        // A small cover is left at its own size rather than blown up.
        assert_eq!(art_fit(slot, (120, 90)).size(), egui::vec2(120.0, 90.0));
        // A degenerate size is a degenerate rect, not a divide by zero.
        assert!(art_fit(slot, (0, 0)).size().x.is_finite());
    }

    #[test]
    fn a_quiet_file_is_lifted_but_silence_is_not() {
        // A full-scale file is drawn as it is.
        assert_eq!(normalize_gain(&[(-127, 127), (-10, 10)]), 1.0);
        // A −12 dBFS file is lifted to exactly fill the ribbon.
        assert!((normalize_gain(&[(-32, 32)]) - 127.0 / 32.0).abs() < 1e-4);
        // The −18 dBFS mp3 fixture wants 8.5× and gets the 8× ceiling.
        assert_eq!(normalize_gain(&[(-15, 15)]), MAX_NORMALIZE);
        // …and dither is left alone.
        assert_eq!(normalize_gain(&[(-1, 1)]), 1.0);
        assert_eq!(normalize_gain(&[]), 1.0);
    }

    /// A column that is full scale the whole way through has nothing to say
    /// about dynamics, and both layers agree: the ribbon is simply full.
    #[test]
    fn a_column_pinned_at_full_scale_draws_both_layers_full() {
        let peaks = vec![(-127i8, 127i8); 26];
        let c = column_summary(&peaks, 0, peaks.len());
        assert_eq!((c.env_max, c.mean_max), (127.0, 127.0));
        assert_eq!((c.env_min, c.mean_min), (-127.0, -127.0));
        let amp = 100.0;
        for v in [c.env_max, c.mean_max] {
            assert!((height(v, 1.0, amp) - amp).abs() < 1e-3);
        }
        for v in [c.env_min, c.mean_min] {
            assert!((height(v, 1.0, amp) + amp).abs() < 1e-3);
        }
    }

    /// The case the two layers exist for: a column that is loud *some* of the
    /// time. The envelope still reaches full scale — the transient is real and
    /// is not hidden — but the body draws the average, well inside it.
    #[test]
    fn a_column_that_is_only_sometimes_loud_draws_a_body_inside_its_envelope() {
        let mut peaks = vec![(0i8, 0i8); 13];
        peaks.extend(std::iter::repeat_n((-127i8, 127i8), 13));
        let c = column_summary(&peaks, 0, peaks.len());
        assert_eq!((c.env_max, c.env_min), (127.0, -127.0));
        assert!((c.mean_max - 63.5).abs() < 1e-3, "{}", c.mean_max);
        assert!((c.mean_min + 63.5).abs() < 1e-3, "{}", c.mean_min);
        let amp = 100.0;
        let (env, body) = (height(c.env_max, 1.0, amp), height(c.mean_max, 1.0, amp));
        assert!(body < env, "body {body} should sit inside envelope {env}");
        assert!(body > 0.0, "and still be visible: {body}");
        // Mirrored below the line, so the ribbon is symmetric.
        assert!((height(c.mean_min, 1.0, amp) + body).abs() < 1e-3);
        // And a column is summarised from its own slice, not the whole file.
        let quiet = column_summary(&peaks, 0, 13);
        assert_eq!((quiet.env_max, quiet.mean_max), (0.0, 0.0));
        // A degenerate range is flat, not a panic.
        let none = column_summary(&peaks, 5, 5);
        assert_eq!((none.env_max, none.env_min), (0.0, 0.0));
    }

    /// The fill is a strip and not a fan, which is the difference between a
    /// dip being drawn and a dip being paved over. Two triangles per column
    /// gap, every index pointing at a vertex that exists, and a quiet column
    /// in the middle left as a gap in the band rather than spanned by a
    /// triangle reaching from the first point.
    #[test]
    fn the_fill_spans_neighbours_and_nothing_further() {
        let top = [
            egui::pos2(0.0, 0.0),
            egui::pos2(10.0, 8.0),
            egui::pos2(20.0, 0.0),
        ];
        let bottom = [
            egui::pos2(0.0, 20.0),
            egui::pos2(10.0, 12.0),
            egui::pos2(20.0, 20.0),
        ];
        let mesh = ribbon(&top, &bottom, BODY, 0.5);
        assert!(mesh.is_valid());
        // Four vertices a column — two ramps, two edges — and six triangles a
        // gap, of which two are the fill and four are the antialiasing.
        assert_eq!(mesh.vertices.len(), 3 * 4);
        assert_eq!(mesh.indices.len(), 2 * 6 * 3);
        // Every triangle is built from two adjacent columns — the widest span
        // any of them covers is one gap, so the dip at x=10 stays a dip.
        for tri in mesh.indices.chunks(3) {
            let columns: Vec<u32> = tri.iter().map(|i| i / 4).collect();
            let (lo, hi) = (
                columns.iter().min().copied().expect("a triangle"),
                columns.iter().max().copied().expect("a triangle"),
            );
            assert_eq!(hi - lo, 1, "triangle {tri:?} spans {lo}..{hi}");
        }
        // The ramps hang outside the edges they soften and fade out there,
        // and the edges themselves are where the summary put them.
        let v = &mesh.vertices;
        assert_eq!(v[0].pos, egui::pos2(0.0, -0.5));
        assert_eq!(v[0].color, Color32::TRANSPARENT);
        assert_eq!((v[1].pos, v[1].color), (top[0], BODY));
        assert_eq!((v[2].pos, v[2].color), (bottom[0], BODY));
        assert_eq!(v[3].pos, egui::pos2(0.0, 20.5));
        assert_eq!(v[3].color, Color32::TRANSPARENT);
        // A ribbon with no ramp is the bare fill, and still valid.
        let hard = ribbon(&top, &bottom, BODY, 0.0);
        assert!(hard.is_valid());
        assert_eq!(hard.vertices[0].pos, top[0]);
        // Too little to fill is an empty mesh, not a panic or a stray triangle.
        assert!(ribbon(&top[..1], &bottom[..1], BODY, 0.5)
            .indices
            .is_empty());
        assert!(ribbon(&[], &[], BODY, 0.5).indices.is_empty());
    }

    /// The curve is allowed to redistribute height; it is not allowed to lie.
    /// Louder is never shorter, silence is the zero line and full scale is the
    /// full ribbon — everything it does happens strictly between those ends.
    #[test]
    fn the_curve_is_monotone_and_keeps_both_ends_where_they_are() {
        let amp = 100.0;
        assert_eq!(height(0.0, 1.0, amp), 0.0);
        assert!((height(127.0, 1.0, amp) - amp).abs() < 1e-3);
        assert!((height(-127.0, 1.0, amp) + amp).abs() < 1e-3);
        let mut last = f32::NEG_INFINITY;
        for step in 0..=254 {
            let peak = step as f32 - 127.0;
            let h = height(peak, 1.0, amp);
            assert!(h >= last, "{peak} drew {h}, below {last}");
            assert!(h.abs() <= amp + 1e-3, "{peak} drew past the ribbon: {h}");
            last = h;
        }
        // Over full scale is clamped, not extrapolated, and the gain is applied
        // before the bend so a lifted quiet file uses the same curve.
        assert!((height(200.0, 1.0, amp) - amp).abs() < 1e-3);
        assert!((height(16.0, 8.0, amp) - amp).abs() < 1e-3);
        // Between the ends it is the bend, not a straight line: half scale
        // draws at a quarter of the height, which is what buys the top room.
        assert!((height(63.5, 1.0, amp) - amp * 0.25).abs() < 1e-3);
    }

    #[test]
    fn a_click_maps_to_a_fraction_of_the_file() {
        let r = rect(area(), false);
        assert_eq!(
            seek_fraction(area(), false, egui::pos2(r.left(), r.center().y)),
            Some(0.0)
        );
        let mid = seek_fraction(area(), false, r.center()).expect("inside");
        assert!((mid - 0.5).abs() < 0.05, "{mid}");
        // Well outside is not a seek — it is a click on something else.
        assert_eq!(seek_fraction(area(), false, egui::pos2(400.0, 595.0)), None);
    }

    /// The sleeve is a picture, not a scrubber: a click on it must not seek,
    /// and the band underneath must still measure from its own left edge.
    #[test]
    fn a_click_on_the_sleeve_is_not_a_seek() {
        let (art, wave) = rects(area(), true);
        let art = art.expect("room for a sleeve");
        assert_eq!(seek_fraction(area(), true, art.center()), None);
        assert_eq!(
            seek_fraction(area(), true, egui::pos2(wave.left(), wave.center().y)),
            Some(0.0)
        );
        let mid = seek_fraction(area(), true, wave.center()).expect("inside");
        assert!((mid - 0.5).abs() < 0.05, "{mid}");
    }
}
