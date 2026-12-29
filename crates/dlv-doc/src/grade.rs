//! The colour grade (§4.5, §6 M4) — the CPU side of it.
//!
//! The parameters are **delightvideo's own** [`GradeParams`]
//! (`dv_core::model`), and the packing into shader uniforms is
//! `GradeParams::to_uniforms`, so the viewer's grade cannot drift from the
//! editor's by having its own struct.
//!
//! What *can* drift is the arithmetic, because the live preview runs on the
//! GPU (`dlv-app/src/edit/grade.rs`, WGSL) and the save runs here (§2.6: saves
//! are CPU-baked, deterministic and headless-testable). [`apply`] is therefore
//! a **line-by-line port** of the grade block in
//! `dv-playback/src/frame_shader.rs`'s `FRAME_WGSL` — same order, same
//! constants, same `f32` precision, same clamps — and the two are pinned
//! together by a tolerance test that renders a gradient through both paths
//! (§7 risk 6, §8).
//!
//! Everything happens in **linear light**: sRGB decode, grade, sRGB encode.
//!
//! **The finish.** A still gets more controls than a clip does — a vignette,
//! "pop" (a large-radius unsharp mask on luminance), sharpening, noise
//! reduction and a per-colour mixer — and they are the viewer's own
//! [`Finish`] rather than fields of `GradeParams`, because `GradeParams` is
//! shared with the video editor and none of them has a meaning there yet.
//! [`apply_still`] and [`develop_still`] are the whole still pipeline, in this
//! order, with the same statements again in the still shader:
//!
//! 1. **denoise** ([`Denoise`]) — on the *source*, before white balance: taps
//!    of camera RGB for a RAW, of decoded linear light for anything else;
//! 2. the **front end** (decode, or the RAW's white balance, matrix,
//!    exposure and tone);
//! 3. the grade's **body**;
//! 4. the **mixer** ([`Mixer`]);
//! 5. **pop**, which reads a small blurred luminance map ([`MapSize`]) that
//!    both sides build the same way from the same texels;
//! 6. **sharpen** ([`sharpen_at`]) — the one stage that needs its
//!    neighbours *graded*, so on both sides it is a second pass over the
//!    picture as far as step 5 left it;
//! 7. the **vignette**, then the sRGB encode.
//!
//! Every stage is a fixed number of taps and closed-form arithmetic, and each
//! is skipped — not merely made small — at its neutral value.
//!
//! The grade itself is split in two: a **front end** that takes a source
//! texel into display-referred linear light with exposure and white balance
//! applied, and the **body** that does everything after. There are two front
//! ends, chosen by the [`Source`]:
//!
//! - **sRGB** — every decoded still. Decode, then exposure and white balance
//!   as gains on linear light, exactly as the frame shader applies them.
//! - **A developed RAW** ([`crate::rawdev`]) — camera RGB straight off the
//!   demosaic. Here temperature and tint move the *camera's* white-balance
//!   multipliers before the colour matrix, and exposure scales the light
//!   before the tone curve, which is what makes them behave like a RAW
//!   developer's sliders rather than a filter over a finished picture: a
//!   blown highlight stays white at any temperature, and pulling exposure
//!   down brings back what the curve's shoulder had compressed. The body,
//!   pop and the vignette that follow are the same statements for both.

pub use dv_core::model::GradeParams;

use crate::edit::Rect;
use crate::rawdev::{self, RawImage};
use crate::still::Orientation;

/// Rec. 709 luma weights — the shader's `vec3(0.2126, 0.7152, 0.0722)`.
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// The contrast pivot: mid-gray in linear light.
const PIVOT: f32 = 0.18;

/// The pop map's long edge, at most. Pop is a *large*-radius effect — the
/// blur is a hundredth of the picture across — so the map loses nothing a
/// viewer could see by being small, and small is what keeps it cheap to
/// rebuild on every slider move.
const MAP_EDGE: f64 = 512.0;

/// The most source samples a map texel averages per axis. Past this a huge
/// picture is sampled rather than fully averaged, which a blur of this radius
/// cannot tell apart.
const MAP_TAPS: u32 = 16;

/// The finishing controls a still has and a clip does not. Every one of them
/// defaults to 0, and 0 is "untouched" for every source — though for
/// [`sharpen`](Self::sharpen) and [`denoise`](Self::denoise) untouched is not
/// "off" on a RAW (see [`detail_range`]).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Finish {
    /// −1…+1. Negative darkens toward the corners, positive lightens.
    pub vignette: f64,
    /// −1…+1. Local contrast: positive pushes each pixel's luminance away
    /// from its neighbourhood's, negative pulls it toward it.
    pub pop: f64,
    /// Sharpening, relative to the source's default: [`sharpen_amount`].
    pub sharpen: f64,
    /// Noise reduction, relative to the source's default:
    /// [`denoise_amount`].
    pub denoise: f64,
    /// Per-colour hue, saturation and luminance.
    pub mixer: Mixer,
}

impl Finish {
    /// Nothing moved — which on a RAW still means the camera-like detail.
    pub fn is_identity(&self) -> bool {
        *self == Finish::default()
    }
}

/// The colour mixer: one [`Band`] per colour, in [`BAND_NAMES`]' order.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Mixer {
    pub bands: [Band; 8],
}

impl Mixer {
    pub fn is_identity(&self) -> bool {
        *self == Mixer::default()
    }
}

/// One colour's three sliders, each −1…+1 and 0 neutral: `hue` turns the
/// colour by up to ±30°, `sat` scales its chroma from 0 to 2×, `lum` moves its
/// luminance by up to about a stop either way.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Band {
    pub hue: f64,
    pub sat: f64,
    pub lum: f64,
}

/// The mixer's colours, in [`Mixer::bands`]' order.
pub const BAND_NAMES: [&str; 8] = [
    "red", "orange", "yellow", "green", "aqua", "blue", "purple", "magenta",
];

/// Each band's centre, as an OKLab hue angle in degrees: the hue of the
/// fully saturated sRGB colour at the conventional HSL-panel hue — 0°, 30°,
/// 60°, 120°, 180°, 240°, 280° and 320° — so "orange" is the orange a colour
/// picker calls orange, while the weights between centres are measured in a
/// space where equal angles look equally far apart. A test recomputes them.
pub const BAND_HUES: [f32; 8] = [
    29.234, 52.776, 109.769, 142.495, 194.769, 264.052, 307.027, 349.704,
];

/// The range of [`Finish::sharpen`] and [`Finish::denoise`] for a source, as
/// `(min, max)`. On a RAW, 0 is the camera-like default and −1 is off; on an
/// sRGB source — a JPEG, already sharpened and denoised by whatever made it —
/// 0 is off, and there is nothing below it.
pub fn detail_range(source: Source<'_>) -> (f64, f64) {
    match source {
        Source::Raw(_) => RAW_DETAIL_RANGE,
        Source::Srgb(_) => SRGB_DETAIL_RANGE,
    }
}

/// [`detail_range`] on a RAW.
pub const RAW_DETAIL_RANGE: (f64, f64) = (-1.0, 2.0);
/// [`detail_range`] on anything else.
pub const SRGB_DETAIL_RANGE: (f64, f64) = (0.0, 2.0);

/// The sharpen amount that makes a neutral RAW develop as crisp as the
/// camera's own JPEG (`tests::fit_camera_detail`).
pub const CAMERA_SHARPEN: f32 = 0.15;
/// The denoise amount that leaves a neutral RAW develop as noisy in flat
/// areas as the camera's own JPEG (`tests::fit_camera_detail`).
pub const CAMERA_DENOISE: f32 = 2.75;

/// How much each step of [`Finish::sharpen`] above 0 adds to the unsharp
/// mask's strength. The camera-like amount is small, so a range that only
/// scaled it would top out at a strength nobody would call strong; above 0
/// the slider instead adds this much per unit, which at +2 is a crisp
/// picture that the halo guard ([`SHARPEN_OVERSHOOT`]) still keeps clean.
pub const SHARPEN_SPAN: f32 = 0.6;

/// The unsharp mask's strength for slider value `v`. On a RAW,
/// `CAMERA_SHARPEN · (1 + v)` for `v ≤ 0` — off at −1 — and
/// `CAMERA_SHARPEN + v · SHARPEN_SPAN` above it; on anything else
/// `max(v, 0) · SHARPEN_SPAN`. Never below 0.
pub fn sharpen_amount(raw: bool, v: f64) -> f32 {
    let v = v as f32;
    let k = if !raw {
        v.max(0.0) * SHARPEN_SPAN
    } else if v <= 0.0 {
        CAMERA_SHARPEN * (1.0 + v)
    } else {
        CAMERA_SHARPEN + v * SHARPEN_SPAN
    };
    k.max(0.0)
}

/// The noise reduction's strength for slider value `v`: `CAMERA_DENOISE ·
/// (1 + v)` on a RAW, `CAMERA_DENOISE · max(v, 0)` on anything else; never
/// below 0.
pub fn denoise_amount(raw: bool, v: f64) -> f32 {
    let v = v as f32;
    let k = if raw { 1.0 + v } else { v };
    (CAMERA_DENOISE * k).max(0.0)
}

/// The rectangle the vignette falls off toward, in **source** pixels: its
/// centre and half extents.
///
/// The vignette follows the frame that will be saved, so it is measured
/// against the crop — but the grade runs in source pixel order, before the
/// orientation is baked in, while the crop is stored in display-oriented
/// pixels. [`Frame::new`] carries the one into the other.
///
/// **A straightened crop is a turned box in source pixels**, so the frame
/// carries its turn too: `cos`/`sin` of the angle its own x axis makes with
/// the source's, kept as the pair because the vignette reads them for every
/// pixel. An upright frame is `(1, 0)`, and with those the arithmetic is the
/// unturned arithmetic exactly — `x·1 + y·0` is `x`, bit for bit.
///
/// **A keystoned crop is not a box at all** in source pixels but the
/// quadrilateral a homography makes of one, so it carries that instead
/// ([`FrameWarp`]); `cos`/`sin` are then `(1, 0)` and unused. Without a
/// keystone `warp` is `None` and nothing above changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub cx: f32,
    pub cy: f32,
    pub hw: f32,
    pub hh: f32,
    pub cos: f32,
    pub sin: f32,
    pub warp: Option<FrameWarp>,
}

/// The perspective a keystoned frame carries: with `o` a source pixel less
/// the crop centre's source pixel `(cx, cy)`, the point's place in the crop
/// is `L·o / (1 + g·o)` grid pixels from the crop's centre — the homography
/// from source pixels to the straightened grid, rewritten about that centre
/// so it is two numbers short of a matrix. A turn alone is `L` the turn and
/// `g = 0`, which is what the shader is given for one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameWarp {
    /// Row-major 2×2.
    pub l: [f32; 4],
    pub g: [f32; 2],
}

impl Frame {
    /// The whole `w × h` source picture.
    pub fn whole(w: u32, h: u32) -> Frame {
        Frame {
            cx: w as f32 / 2.0,
            cy: h as f32 / 2.0,
            hw: w.max(1) as f32 / 2.0,
            hh: h.max(1) as f32 / 2.0,
            cos: 1.0,
            sin: 0.0,
            warp: None,
        }
    }

    /// Is the frame turned (or keystoned) against the source's grid?
    pub fn is_turned(&self) -> bool {
        self.sin != 0.0 || self.warp.is_some()
    }

    /// Where the source pixel centre `(x, y)` sits in the frame: −1…1 across
    /// each half extent, along the frame's own axes.
    pub fn local(&self, x: f32, y: f32) -> (f32, f32) {
        let (dx, dy) = (x - self.cx, y - self.cy);
        if let Some(w) = &self.warp {
            let den = 1.0 + w.g[0] * dx + w.g[1] * dy;
            return (
                (w.l[0] * dx + w.l[1] * dy) / den / self.hw,
                (w.l[2] * dx + w.l[3] * dy) / den / self.hh,
            );
        }
        (
            (dx * self.cos + dy * self.sin) / self.hw,
            (dy * self.cos - dx * self.sin) / self.hh,
        )
    }

    /// The other way: the source point at `(nx, ny)` of the frame (−1…1 on
    /// each axis) — what the histogram walks a turned or keystoned frame by.
    pub fn to_source(&self, nx: f32, ny: f32) -> (f32, f32) {
        let (mx, my) = ((nx * self.hw) as f64, (ny * self.hh) as f64);
        if let Some(w) = &self.warp {
            // `m·(1 + g·o) = L·o` is linear in `o`: `(L − m·gᵀ)·o = m`.
            let l = w.l.map(|v| v as f64);
            let g = w.g.map(|v| v as f64);
            let (a, b) = (l[0] - mx * g[0], l[1] - mx * g[1]);
            let (c, d) = (l[2] - my * g[0], l[3] - my * g[1]);
            let det = a * d - b * c;
            let ox = (d * mx - b * my) / det;
            let oy = (a * my - c * mx) / det;
            return (self.cx + ox as f32, self.cy + oy as f32);
        }
        let (c, s) = (self.cos as f64, self.sin as f64);
        (
            self.cx + (c * mx - s * my) as f32,
            self.cy + (s * mx + c * my) as f32,
        )
    }

    /// The two vec4 lanes the shader reads the frame's map from: `L`, then
    /// `g` and two lanes of padding. A frame without a keystone is its turn,
    /// `L = [c, s; −s, c]` and `g = 0`.
    pub fn map_lanes(&self) -> ([f32; 4], [f32; 4]) {
        match &self.warp {
            Some(w) => (w.l, [w.g[0], w.g[1], 0.0, 0.0]),
            None => ([self.cos, self.sin, -self.sin, self.cos], [0.0; 4]),
        }
    }

    /// [`Frame::straightened`] for the whole geometry — the turn and the
    /// keystones. Without a keystone it *is* `straightened`, to the bit.
    ///
    /// With one, the crop (rounded as the save rounds it) is taken back
    /// through the straightened grid's homography and the orientation into
    /// source pixels, where the map is one 3×3 `M` from source pixels to grid
    /// pixels; [`FrameWarp`] is `M` rewritten about the crop's centre.
    pub fn corrected(
        w: u32,
        h: u32,
        orientation: Orientation,
        crop: Option<Rect>,
        geometry: crate::edit::Geometry,
    ) -> Frame {
        if !geometry.is_keystoned() {
            return Frame::straightened(w, h, orientation, crop, geometry.degrees);
        }
        use crate::edit::{mat3_inverse, mat3_mul, mat3_point};
        let (sw, sh) = (w.max(1), h.max(1));
        let (dw, dh) = orientation.apply_to_size(sw, sh);
        let turn = crate::edit::Straighten::of(geometry, dw as f32, dh as f32);
        let window = crop.unwrap_or_else(|| turn.frame());
        // Rounded in the straightened grid and not held to it, as the bake
        // rounds it: a crop of a keystoned picture can overhang the grid.
        let (x, y, cw, ch) = window.to_grid_pixels();
        // Display pixels → source pixels: the orientation, which is affine,
        // read off three points.
        let at = |dx: f64, dy: f64| {
            let (u, v) = orientation.source_uv((dx / dw as f64) as f32, (dy / dh as f64) as f32);
            (u as f64 * sw as f64, v as f64 * sh as f64)
        };
        let o = at(0.0, 0.0);
        let ex = at(dw as f64, 0.0);
        let ey = at(0.0, dh as f64);
        let (kx, ky) = (1.0 / dw as f64, 1.0 / dh as f64);
        let to_source = [
            (ex.0 - o.0) * kx,
            (ey.0 - o.0) * ky,
            o.0,
            (ex.1 - o.1) * kx,
            (ey.1 - o.1) * ky,
            o.1,
            0.0,
            0.0,
            1.0,
        ];
        let grid_to_source = mat3_mul(&to_source, &turn.to_display_matrix());
        let m = mat3_inverse(&grid_to_source);
        let (gx, gy) = (x as f64 + cw as f64 / 2.0, y as f64 + ch as f64 / 2.0);
        let (cx, cy) = mat3_point(&grid_to_source, gx, gy);
        let wc = m[6] * cx + m[7] * cy + m[8];
        let l = [
            (m[0] - gx * m[6]) / wc,
            (m[1] - gx * m[7]) / wc,
            (m[3] - gy * m[6]) / wc,
            (m[4] - gy * m[7]) / wc,
        ];
        Frame {
            cx: cx as f32,
            cy: cy as f32,
            hw: (cw.max(1) as f32) / 2.0,
            hh: (ch.max(1) as f32) / 2.0,
            cos: 1.0,
            sin: 0.0,
            warp: Some(FrameWarp {
                l: l.map(|v| v as f32),
                g: [(m[6] / wc) as f32, (m[7] / wc) as f32],
            }),
        }
    }

    /// [`Frame::new`] for a picture also straightened by `degrees` (positive
    /// clockwise on screen, `EditDoc::straighten`): `crop` is in the
    /// straightened grid, and `None` is the straightened frame rather than
    /// the whole picture. At zero this *is* [`Frame::new`].
    ///
    /// The crop is rounded the way the save rounds it, in the straightened
    /// grid (`Rect::to_grid_pixels`) — which a turned picture's crop may
    /// overhang — and its corners are carried back through the turn and then
    /// the orientation into source pixels, where they are a turned box.
    pub fn straightened(
        w: u32,
        h: u32,
        orientation: Orientation,
        crop: Option<Rect>,
        degrees: f64,
    ) -> Frame {
        if degrees == 0.0 {
            return Frame::new(w, h, orientation, crop);
        }
        let (sw, sh) = (w.max(1), h.max(1));
        let (dw, dh) = orientation.apply_to_size(sw, sh);
        let turn = crate::edit::Straighten::new(degrees, dw as f32, dh as f32);
        let window = crop.unwrap_or_else(|| turn.frame());
        let (x, y, cw, ch) = window.to_grid_pixels();
        let (cw, ch) = (cw as i64, ch as i64);
        let to_source = |px: i64, py: i64| {
            let (dx, dy) = turn.to_display_f64(px as f64, py as f64);
            let (u, v) = orientation.source_uv((dx / dw as f64) as f32, (dy / dh as f64) as f32);
            (u as f64 * sw as f64, v as f64 * sh as f64)
        };
        let a = to_source(x, y);
        let b = to_source(x + cw, y);
        let c = to_source(x + cw, y + ch);
        let d = to_source(x, y + ch);
        let (ex, ey) = (b.0 - a.0, b.1 - a.1);
        let width = (ex * ex + ey * ey).sqrt();
        let height = ((d.0 - a.0).powi(2) + (d.1 - a.1).powi(2)).sqrt();
        Frame {
            cx: ((a.0 + c.0) / 2.0) as f32,
            cy: ((a.1 + c.1) / 2.0) as f32,
            hw: (width.max(1.0) / 2.0) as f32,
            hh: (height.max(1.0) / 2.0) as f32,
            cos: (ex / width.max(1e-9)) as f32,
            sin: (ey / width.max(1e-9)) as f32,
            warp: None,
        }
    }

    /// The frame for a `w × h` source shown under `orientation` (the file's
    /// own tag with the edit's turn composed onto it) and cropped to `crop`,
    /// which is in that orientation's display pixels.
    ///
    /// The crop is rounded the way the save rounds it (`Rect::to_pixels`), so
    /// the falloff is measured against exactly the pixels that land in the
    /// file. A quarter turn or a mirror takes an axis-aligned rectangle to an
    /// axis-aligned rectangle, so mapping two opposite corners back through
    /// [`Orientation::source_uv`] is the whole transform.
    pub fn new(w: u32, h: u32, orientation: Orientation, crop: Option<Rect>) -> Frame {
        let Some(crop) = crop else {
            return Frame::whole(w, h);
        };
        let (dw, dh) = orientation.apply_to_size(w.max(1), h.max(1));
        let (x, y, cw, ch) = crop.to_pixels(dw, dh);
        // Every corner lands on a whole source pixel edge; the rounding only
        // takes back what the float division put there.
        let corner = |dx: u32, dy: u32| {
            let (u, v) = orientation.source_uv(dx as f32 / dw as f32, dy as f32 / dh as f32);
            (
                (u as f64 * w.max(1) as f64).round(),
                (v as f64 * h.max(1) as f64).round(),
            )
        };
        let a = corner(x, y);
        let b = corner(x + cw, y + ch);
        let (x0, x1) = (a.0.min(b.0), a.0.max(b.0));
        let (y0, y1) = (a.1.min(b.1), a.1.max(b.1));
        Frame {
            cx: ((x0 + x1) / 2.0) as f32,
            cy: ((y0 + y1) / 2.0) as f32,
            hw: ((x1 - x0).max(1.0) / 2.0) as f32,
            hh: ((y1 - y0).max(1.0) / 2.0) as f32,
            cos: 1.0,
            sin: 0.0,
            warp: None,
        }
    }
}

/// The geometry of the pop map for a `w × h` source: its size, and how many
/// source samples per axis each of its texels averages.
///
/// Computed here and handed to the shader as numbers, so the two sides cannot
/// disagree about it by rounding differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapSize {
    pub width: u32,
    pub height: u32,
    pub taps: u32,
}

impl MapSize {
    /// Independent of any crop: the map is of the picture, and the crop only
    /// chooses which part of the result is kept.
    pub fn of(w: u32, h: u32) -> MapSize {
        let (w, h) = (w.max(1), h.max(1));
        let s = (MAP_EDGE / w.max(h) as f64).min(1.0);
        MapSize {
            width: ((w as f64 * s).round() as u32).max(1),
            height: ((h as f64 * s).round() as u32).max(1),
            taps: ((1.0 / s).ceil() as u32).clamp(1, MAP_TAPS),
        }
    }

    /// The source column (or row) that sample `a` of map texel `i` reads:
    /// `floor((i + (a + 0.5) / taps) · src / map)`, clamped to the picture.
    ///
    /// Evaluated in integers — the same fraction with its denominators
    /// multiplied out — so the shader, which does the same in `u32`, lands on
    /// the identical texel rather than on its neighbour after a float rounds
    /// the other way.
    pub fn source_index(self, i: u32, a: u32, src: u32, map: u32) -> u32 {
        let n = self.taps as u64;
        let num = (2 * (i as u64 * n + a as u64) + 1) * src as u64;
        let den = 2 * n * map.max(1) as u64;
        ((num / den) as u32).min(src.max(1) - 1)
    }

    /// The blur's Gaussian, one side of it: `weights[k]` is the weight `k`
    /// texels out, normalized so the whole kernel sums to one. Sigma is a
    /// hundredth of the map's long edge and the kernel reaches three of them.
    pub fn blur_weights(self) -> Vec<f32> {
        let sigma = 0.01 * self.width.max(self.height) as f64;
        let radius = (3.0 * sigma).ceil().max(0.0) as usize;
        let raw: Vec<f64> = (0..=radius)
            .map(|k| (-((k * k) as f64) / (2.0 * sigma * sigma)).exp())
            .collect();
        let total: f64 = raw[0] + 2.0 * raw[1..].iter().sum::<f64>();
        raw.iter().map(|v| (v / total) as f32).collect()
    }
}

/// The grade, applied in place to a tightly packed RGBA8 buffer. Alpha is
/// never touched — a grade is a colour operation, not a compositing one.
///
/// An identity grade returns immediately: §4.5's "free when untouched".
pub fn apply(rgba: &mut [u8], params: &GradeParams) {
    if params.is_identity() {
        return;
    }
    let g = Coeffs::new(params, &Finish::default());
    let lut = decode_lut();
    // Per pixel and nothing else — no neighbour, no running state — so the
    // bands below cannot change a byte of the answer, only the wall clock.
    let pixels = rgba.len() / 4;
    crate::par::for_bands(rgba, 4, pixels, |_, band| {
        for px in band.as_chunks_mut::<4>().0 {
            let out = g.grade_body(g.front_srgb(&lut, px));
            px[0] = encode(out[0]);
            px[1] = encode(out[1]);
            px[2] = encode(out[2]);
        }
    });
}

/// What a still's grade starts from.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    /// Decoded, sRGB-encoded RGBA8, tightly packed — every still except a
    /// developed RAW.
    Srgb(&'a [u8]),
    /// A developed RAW's camera data, which goes through the RAW front end
    /// instead (see the module docs).
    Raw(&'a RawImage),
}

/// The still pipeline on either kind of source, into a new RGBA8 buffer in
/// source pixel order: [`apply_still`] on a copy of an sRGB picture, and
/// [`develop_still`] on a RAW, whose own size is the one used.
pub fn grade_still(
    source: Source<'_>,
    width: u32,
    height: u32,
    params: &GradeParams,
    finish: &Finish,
    frame: Frame,
) -> Vec<u8> {
    match source {
        Source::Srgb(rgba) => {
            let mut pixels = rgba.to_vec();
            apply_still(&mut pixels, width, height, params, finish, frame);
            pixels
        }
        Source::Raw(raw) => develop_still(raw, params, finish, frame),
    }
}

/// The still pipeline (see the module docs for its order) on a `width ×
/// height` RGBA8 buffer, in source pixel order.
///
/// With every stage at its neutral value this *is* [`apply`], byte for byte,
/// which is what keeps an untouched finish free on an sRGB source.
pub fn apply_still(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    params: &GradeParams,
    finish: &Finish,
    frame: Frame,
) {
    let (w, h) = (width as usize, height as usize);
    let g = Coeffs::new_for(params, finish, false);
    // The finish is positional; a buffer that does not match the size it is
    // said to be has no positions to speak of. `save::bake` checks the length
    // before it gets here, so this is a guard and not a path.
    if g.finish_is_free() || w == 0 || h == 0 || rgba.len() < w * h * 4 {
        apply(rgba, params);
        return;
    }
    let lut = decode_lut();
    let map = {
        let src: &[u8] = rgba;
        pop_map(width, height, &g, |i| {
            g.front_srgb(&lut, &src[i * 4..i * 4 + 4])
        })
    };
    if g.denoise > 0.0 {
        // Denoise reads its neighbours' source bytes, which the walk below
        // overwrites as it goes; it reads them from a copy instead.
        let src = rgba[..w * h * 4].to_vec();
        let dn = Denoise::srgb(g.denoise);
        finish_walk(
            &mut rgba[..w * h * 4],
            w,
            h,
            &g,
            &frame,
            map.as_ref(),
            |y0, _, lin| {
                dn.rows(w, h, y0, lin, |i| {
                    [
                        lut[src[i * 4] as usize],
                        lut[src[i * 4 + 1] as usize],
                        lut[src[i * 4 + 2] as usize],
                    ]
                });
                for c in lin.iter_mut() {
                    *c = g.expose(*c);
                }
            },
        );
    } else {
        finish_walk(
            &mut rgba[..w * h * 4],
            w,
            h,
            &g,
            &frame,
            map.as_ref(),
            |_, bytes, lin| {
                for (c, px) in lin.iter_mut().zip(bytes.as_chunks::<4>().0) {
                    *c = g.front_srgb(&lut, px);
                }
            },
        );
    }
}

/// The still pipeline on a developed RAW: denoise on the camera data, the
/// RAW front end, the grade's body, the mixer, pop, sharpen, the vignette and
/// the encode — RGBA8 in sensor orientation, alpha opaque.
///
/// At the identity this is what [`rawdev::develop_neutral`] returns, because
/// that is defined as this — the RAW's "free when untouched": the neutral
/// develop is what the library already holds as the still's pixels, and an
/// untouched grade must not be a second, slightly different answer to it.
///
/// On a RAW the highlights slider's negative half is the front end's
/// recovery ([`rawdev::develop_front`]) and *only* that: the body's own
/// highlights law would scale white toward black at −1, which on a RAW is the
/// opposite of bringing highlights back. The positive half is the body's, as
/// on any other source.
pub fn develop_still(
    raw: &RawImage,
    params: &GradeParams,
    finish: &Finish,
    frame: Frame,
) -> Vec<u8> {
    let (w, h) = (raw.width as usize, raw.height as usize);
    // A `RawImage` is only ever made by `rawdev::decode`, which sizes `cam`
    // to the picture; one that is not has no pixels to speak of.
    if raw.cam.len() < w * h * 4 {
        return Vec::new();
    }
    let g = Coeffs::new_for(params, finish, true);
    let front = RawFront::new(raw, &g);
    let g = g.for_raw();
    let map = pop_map(raw.width, raw.height, &g, |i| front.at(i));
    // Every pixel's colour is written by the walk; the alpha it leaves alone
    // is a RAW's, which is opaque.
    let mut out = vec![u8::MAX; w * h * 4];
    if g.denoise > 0.0 {
        let dn = Denoise::raw(raw, g.denoise);
        finish_walk(&mut out, w, h, &g, &frame, map.as_ref(), |y0, _, lin| {
            dn.rows(w, h, y0, lin, |i| front.cam(i));
            for (k, c) in lin.iter_mut().enumerate() {
                *c = front.develop(*c, y0 * w + k);
            }
        });
    } else {
        finish_walk(&mut out, w, h, &g, &frame, map.as_ref(), |y0, _, lin| {
            for (k, c) in lin.iter_mut().enumerate() {
                *c = front.at(y0 * w + k);
            }
        });
    }
    out
}

/// `p + d`, held inside `0..n` — the edge clamp every tap uses, a texture's
/// clamp-to-edge.
#[inline(always)]
fn clamped(p: usize, d: isize, n: usize) -> usize {
    (p as isize + d).clamp(0, n as isize - 1) as usize
}

/// [`crate::par::for_bands`] for the finish walk: `data` in chunks of
/// `chunk` elements, `f` handed each one's index and the chunk itself — but
/// on every core, and a chunk at a time to whichever thread is free, rather
/// than one band per thread and at most eight. `par`'s cap is right for the
/// byte walks it was made for, which are bound by memory; the finish is
/// bound by arithmetic (the denoise is fifty taps a pixel), and on a machine
/// whose cores run at different speeds, equal bands all wait for the
/// slowest. Each chunk depends on nothing but itself, so how they are handed
/// out cannot change a byte. `pixels` is judged against the same threshold
/// as `par`'s, below which everything stays on this thread.
fn for_chunks<T: Send>(
    data: &mut [T],
    chunk: usize,
    pixels: usize,
    f: impl Fn(usize, &mut [T]) + Sync,
) {
    let chunk = chunk.max(1);
    let threads = if pixels < 1 << 20 {
        1
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    }
    .min(data.len().div_ceil(chunk));
    if threads <= 1 {
        for (i, c) in data.chunks_mut(chunk).enumerate() {
            f(i, c);
        }
        return;
    }
    let queue = std::sync::Mutex::new(data.chunks_mut(chunk).enumerate());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                // A panic in `f` poisons nothing worth keeping: the queue is
                // only an iterator, and the scope rethrows the panic anyway.
                let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                let Some((i, c)) = next else { break };
                f(i, c);
            });
        }
    });
}

/// How many rows the finish walk takes at a time: the unit [`for_chunks`]
/// hands out, and the rows whose front end is worked out together — which
/// for the denoise means one set of the planes [`Denoise::rows`] taps, so
/// the rows they hold past the chunk's top and bottom are a quarter of it.
const WALK_ROWS: usize = 32;

/// The per-pixel half of a still's grade, after the pop map is built: front
/// end, body, mixer, pop, then — directly, or after the sharpen pass —
/// vignette and encode, written over `out`'s colour channels.
///
/// `front(y0, bytes, lin)` fills `lin` with the front end's answer for rows
/// `y0..` — as many as `lin` holds, row-major — given `out`'s current bytes
/// for those rows: the sRGB picture is graded in place, so those *are* its
/// source. A chunk of rows at once rather than a pixel, so the denoise can
/// work out what its taps read once per chunk instead of fifty times a pixel.
///
/// The map is built first and only read from here on, so this walk is per
/// pixel again and the chunks are as free as `apply`'s bands. The unit is
/// [`WALK_ROWS`] rows, so each chunk knows which rows it holds.
///
/// **Sharpening** needs its neighbours as far as pop has taken them, so with
/// it on the walk stops after pop and writes the picture, sRGB-encoded at 16
/// bits with its luma beside it ([`Shaded`]), to a buffer; a second pass then
/// sharpens, vignettes and encodes from that. On the GPU this is the same
/// split: a pass that renders steps 1–5 to an offscreen texture of encoded
/// colour, and the finishing pass that reads it (`dlv-app`'s
/// `edit/grade.rs`, which says what that texture holds).
fn finish_walk(
    out: &mut [u8],
    w: usize,
    h: usize,
    g: &Coeffs,
    frame: &Frame,
    map: Option<&PopMap>,
    front: impl Fn(usize, &[u8], &mut [[f32; 3]]) + Sync,
) {
    let cols = map.map(|m| m.axis(w, m.size.width));
    let rows = map.map(|m| m.axis(h, m.size.height));
    let shade = |x: usize, y: usize, exposed: [f32; 3]| -> [f32; 3] {
        let mut lin = g.grade_body(exposed);
        if g.mix_on {
            lin = mixer(lin, &g.mix);
        }
        if let (Some(map), Some(cols), Some(rows)) = (map, &cols, &rows) {
            lin = pop(lin, g.pop, map.bilinear(cols[x], rows[y]));
        }
        lin
    };
    if g.sharpen <= 0.0 {
        for_chunks(out, w * 4 * WALK_ROWS, w * h, |c, chunk| {
            let y0 = c * WALK_ROWS;
            let mut lin = vec![[0f32; 3]; chunk.len() / 4];
            front(y0, chunk, &mut lin);
            for (r, line) in chunk.chunks_mut(w * 4).enumerate() {
                let y = y0 + r;
                for (x, px) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let mut lin = shade(x, y, lin[r * w + x]);
                    if g.vignette != 0.0 {
                        lin = vignette(lin, g.vignette, frame, x, y);
                    }
                    px[0] = encode(lin[0]);
                    px[1] = encode(lin[1]);
                    px[2] = encode(lin[2]);
                }
            }
        });
        return;
    }

    let mut shaded = vec![[0u16; 4]; w * h];
    {
        let src: &[u8] = out;
        for_chunks(&mut shaded, w * WALK_ROWS, w * h, |c, chunk| {
            let y0 = c * WALK_ROWS;
            let mut lin = vec![[0f32; 3]; chunk.len()];
            front(y0, &src[y0 * w * 4..(y0 * w + chunk.len()) * 4], &mut lin);
            for (r, line) in chunk.chunks_mut(w).enumerate() {
                let y = y0 + r;
                for (x, q) in line.iter_mut().enumerate() {
                    *q = Shaded::pack(shade(x, y, lin[r * w + x]));
                }
            }
        });
    }
    let shaded = Shaded {
        texels: &shaded,
        w,
        h,
    };
    for_chunks(out, w * 4 * WALK_ROWS, w * h, |c, chunk| {
        let mut scratch = SharpenRow::new(w);
        for (r, line) in chunk.chunks_mut(w * 4).enumerate() {
            let y = c * WALK_ROWS + r;
            shaded.sharpen_row(y, g.sharpen, &mut scratch);
            for (x, px) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let q = scratch.out[x];
                if g.vignette != 0.0 {
                    let lin = vignette(q.map(srgb_to_linear), g.vignette, frame, x, y);
                    px[0] = encode(lin[0]);
                    px[1] = encode(lin[1]);
                    px[2] = encode(lin[2]);
                } else {
                    px[0] = quantize(q[0]);
                    px[1] = quantize(q[1]);
                    px[2] = quantize(q[2]);
                }
            }
        }
    });
}

/// The RAW front end's numbers, worked out once per picture from the grade:
/// [`rawdev::Develop`] — white balance, matrix, exposure, the highlight
/// desaturation and recovery — and the camera data they run on. The shader is
/// handed exactly these (`StillUniforms` in the app), computed by the same
/// calls.
struct RawFront<'a> {
    cam: &'a [u16],
    dev: rawdev::Develop,
}

impl<'a> RawFront<'a> {
    fn new(raw: &'a RawImage, g: &Coeffs) -> RawFront<'a> {
        RawFront {
            cam: &raw.cam,
            dev: rawdev::develop_params(raw, g.temperature, g.tint, g.exposure, g.highlights),
        }
    }

    /// Pixel `i`'s camera RGB in reference-white units.
    #[inline(always)]
    fn cam(&self, i: usize) -> [f32; 3] {
        let s = &self.cam[i * 4..i * 4 + 3];
        let k = 1.0 / rawdev::CAM_ONE;
        [s[0] as f32 * k, s[1] as f32 * k, s[2] as f32 * k]
    }

    /// Camera RGB (pixel `i`'s, or the denoise's answer for it) through
    /// [`rawdev::develop_front`], with how much of pixel `i`'s colour the
    /// reconstruction invented — its alpha sample, which the denoise leaves
    /// alone.
    #[inline(always)]
    fn develop(&self, cam: [f32; 3], i: usize) -> [f32; 3] {
        rawdev::develop_front(cam, rawdev::invented(self.cam[i * 4 + 3]), &self.dev)
    }

    /// Pixel `i` through the front end: display-referred linear light,
    /// white-balanced and exposed — the body's input, with nothing left for
    /// the sRGB front end's gains to do.
    #[inline(always)]
    fn at(&self, i: usize) -> [f32; 3] {
        self.develop(self.cam(i), i)
    }
}

/// The grade applied to one **linear-light** RGB triple. Public so the
/// CPU-vs-GPU tolerance test can drive exactly the arithmetic the shader runs,
/// without the 8-bit quantization on either end.
pub fn apply_linear(lin: [f32; 3], params: &GradeParams) -> [f32; 3] {
    let g = Coeffs::new(params, &Finish::default());
    g.grade_body(g.expose(lin))
}

/// The sRGB decode of every 8-bit level. There are only 256 possible input
/// values per channel and the decode is the expensive `powf`, so it is the
/// part worth tabulating — and it is exact.
fn decode_lut() -> [f32; 256] {
    let mut lut = [0f32; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = srgb_to_linear(i as f32 / 255.0);
    }
    lut
}

/// The parameters, once, as `f32` — the shader gets them as `f32` uniforms, so
/// the port must round them the same way before it uses them.
struct Coeffs {
    exposure: f32,
    contrast: f32,
    saturation: f32,
    temperature: f32,
    tint: f32,
    highlights: f32,
    shadows: f32,
    vibrance: f32,
    vignette: f32,
    pop: f32,
    /// [`sharpen_amount`] and [`denoise_amount`] for this source.
    sharpen: f32,
    denoise: f32,
    /// The mixer's per-band numbers ([`MixCoeffs`]), and whether any is
    /// not zero.
    mix: MixCoeffs,
    mix_on: bool,
}

impl Coeffs {
    /// The coefficients for an sRGB source.
    fn new(p: &GradeParams, finish: &Finish) -> Coeffs {
        Coeffs::new_for(p, finish, false)
    }

    /// The coefficients for a source that is a RAW (`raw`) or not — which
    /// only the detail amounts depend on.
    fn new_for(p: &GradeParams, finish: &Finish, raw: bool) -> Coeffs {
        // `to_uniforms` is the packing the shader binds; taking the values back
        // out of it is what guarantees the CPU path reads the same lanes.
        let (a, b) = p.to_uniforms();
        Coeffs {
            exposure: a[0],
            contrast: a[1],
            saturation: a[2],
            temperature: a[3],
            tint: b[0],
            highlights: b[1],
            shadows: b[2],
            vibrance: b[3],
            vignette: finish.vignette as f32,
            pop: finish.pop as f32,
            sharpen: sharpen_amount(raw, finish.sharpen),
            denoise: denoise_amount(raw, finish.denoise),
            mix: MixCoeffs::new(&finish.mixer),
            mix_on: !finish.mixer.is_identity(),
        }
    }

    /// The body's coefficients on a RAW, once the front end has taken the
    /// highlights slider's negative half for its recovery.
    fn for_raw(mut self) -> Coeffs {
        self.highlights = self.highlights.max(0.0);
        self
    }

    /// No stage after the body has anything to do, so the still pipeline is
    /// [`apply`]'s per-pixel walk.
    fn finish_is_free(&self) -> bool {
        self.vignette == 0.0
            && self.pop == 0.0
            && self.sharpen == 0.0
            && self.denoise == 0.0
            && !self.mix_on
    }

    /// The sRGB front end: one 8-bit source texel into linear light, exposed
    /// and white-balanced. The shader's `front_srgb`.
    fn front_srgb(&self, lut: &[f32; 256], px: &[u8]) -> [f32; 3] {
        self.expose([
            lut[px[0] as usize],
            lut[px[1] as usize],
            lut[px[2] as usize],
        ])
    }

    /// Exposure and white balance, on light that is already linear.
    fn expose(&self, lin: [f32; 3]) -> [f32; 3] {
        let mut lin = lin;

        // exposure (stops)
        let k = exp2(self.exposure);
        for c in &mut lin {
            *c *= k;
        }

        // White balance: opposing R/B gains for temperature, G gain for tint.
        lin[0] *= 1.0 + 0.25 * self.temperature;
        lin[1] *= 1.0 - 0.10 * self.tint;
        lin[2] *= 1.0 - 0.25 * self.temperature;
        for c in &mut lin {
            *c = c.max(0.0);
        }
        lin
    }

    /// Everything after the front end — `FRAME_WGSL`'s grade block from the
    /// highlights on, statement for statement. The shader's `grade_body`.
    fn grade_body(&self, lin: [f32; 3]) -> [f32; 3] {
        let mut lin = lin;

        // Highlights / shadows recovery: luma-weighted gains, mid-gray pivot.
        let l0 = dot(lin, LUMA);
        let wh = smoothstep(0.18, 1.0, l0);
        let ws = 1.0 - smoothstep(0.0, 0.35, l0);
        let hs = (1.0 + self.highlights * wh) * (1.0 + self.shadows * ws);
        for c in &mut lin {
            *c *= hs;
        }

        // contrast @ mid-gray
        for c in &mut lin {
            *c = (*c - PIVOT) * self.contrast + PIVOT;
        }
        for c in &mut lin {
            *c = c.max(0.0);
        }

        // Saturation, then vibrance (weighted toward less-saturated pixels).
        // Note the shader computes `luma` **once**, before the saturation mix,
        // and reuses it for vibrance — porting that faithfully matters.
        let luma = dot(lin, LUMA);
        for c in &mut lin {
            *c = mix(luma, *c, self.saturation);
        }
        let mx = lin[0].max(lin[1]).max(lin[2]);
        let mn = lin[0].min(lin[1]).min(lin[2]);
        let chroma = (mx - mn) / mx.max(1e-4);
        let vib = 1.0 + self.vibrance * (1.0 - chroma);
        for c in &mut lin {
            *c = mix(luma, *c, vib);
        }

        // The shader's `* u.params.y * inside` — fade 1.0, inside 1.0 for a
        // still — then the final clamp.
        for c in &mut lin {
            *c = c.clamp(0.0, 1.0);
        }
        lin
    }
}

/// The blurred, sRGB-encoded luminance of the graded picture — what pop
/// measures each pixel against.
struct PopMap {
    size: MapSize,
    texels: Vec<f32>,
}

/// One axis of a bilinear lookup: the two texels either side, and how far
/// toward the second.
#[derive(Clone, Copy)]
struct Tap {
    i0: usize,
    i1: usize,
    t: f32,
}

/// The map pop needs, or `None` when pop is off — in which case nothing is
/// built at all, not even the small map. `front` is the source's front end on
/// pixel `i`, so the map is of the same graded pixels the walk will push
/// against it, whichever kind of source they came from: through the body and
/// the mixer, but not the denoise, which a blur a hundredth of the picture
/// across cannot see.
fn pop_map(w: u32, h: u32, g: &Coeffs, front: impl Fn(usize) -> [f32; 3] + Sync) -> Option<PopMap> {
    if g.pop == 0.0 {
        return None;
    }
    Some(pop_map_sized(MapSize::of(w, h), w, h, g, 1, front))
}

/// [`pop_map`] at a given map geometry. `cost` is how many byte-walk
/// pixels one source sample is worth, for [`for_chunks`]'s judgement of
/// whether the map is worth splitting across threads: 1 for the bake's map, whose many
/// samples per texel already make it worth it, more for a small map of
/// expensive samples.
fn pop_map_sized(
    size: MapSize,
    w: u32,
    h: u32,
    g: &Coeffs,
    cost: usize,
    front: impl Fn(usize) -> [f32; 3] + Sync,
) -> PopMap {
    let (mw, mh, n) = (
        size.width as usize,
        size.height as usize,
        size.taps as usize,
    );
    let xs: Vec<usize> = (0..mw * n)
        .map(|k| size.source_index((k / n) as u32, (k % n) as u32, w, size.width) as usize)
        .collect();
    let ys: Vec<usize> = (0..mh * n)
        .map(|k| size.source_index((k / n) as u32, (k % n) as u32, h, size.height) as usize)
        .collect();
    let wu = w as usize;

    // Each texel is the mean of `n × n` graded samples, encoded to sRGB
    // luminance — the space pop compares in. Per texel and nothing else, so
    // the chunks, a map row each, are free here too.
    let mut texels = vec![0f32; mw * mh];
    for_chunks(&mut texels, mw, mw * mh * n * n * cost, |j, row| {
        for (i, t) in row.iter_mut().enumerate() {
            let mut sum = 0f32;
            for b in 0..n {
                let y = ys[j * n + b];
                for a in 0..n {
                    let x = xs[i * n + a];
                    let mut lin = g.grade_body(front(y * wu + x));
                    if g.mix_on {
                        lin = mixer(lin, &g.mix);
                    }
                    sum += linear_to_srgb(dot(lin, LUMA));
                }
            }
            *t = sum / (n * n) as f32;
        }
    });

    blur(&mut texels, mw, mh, &size.blur_weights());
    PopMap { size, texels }
}

/// The separable Gaussian, horizontal then vertical, clamped to the edge —
/// the shader's two blur passes, summed in the same order.
fn blur(texels: &mut [f32], mw: usize, mh: usize, weights: &[f32]) {
    let r = weights.len() as isize - 1;
    let mut tmp = vec![0f32; mw * mh];
    for j in 0..mh {
        for i in 0..mw {
            let mut sum = 0f32;
            for k in -r..=r {
                let x = (i as isize + k).clamp(0, mw as isize - 1) as usize;
                sum += weights[k.unsigned_abs()] * texels[j * mw + x];
            }
            tmp[j * mw + i] = sum;
        }
    }
    for j in 0..mh {
        for i in 0..mw {
            let mut sum = 0f32;
            for k in -r..=r {
                let y = (j as isize + k).clamp(0, mh as isize - 1) as usize;
                sum += weights[k.unsigned_abs()] * tmp[y * mw + i];
            }
            texels[j * mw + i] = sum;
        }
    }
}

impl PopMap {
    /// Where each of `len` full-resolution pixel centres falls between map
    /// texel centres along one axis. Worked out once per column and once per
    /// row, rather than per pixel, with the shader's arithmetic.
    fn axis(&self, len: usize, map: u32) -> Vec<Tap> {
        let last = map as isize - 1;
        (0..len)
            .map(|p| {
                let uv = (p as f32 + 0.5) / len as f32;
                let f = uv * map as f32 - 0.5;
                let f0 = f.floor();
                Tap {
                    i0: (f0 as isize).clamp(0, last) as usize,
                    i1: (f0 as isize + 1).clamp(0, last) as usize,
                    t: f - f0,
                }
            })
            .collect()
    }

    /// [`axis`](Self::axis) for one pixel centre `p` of `len`.
    fn tap_at(&self, p: usize, len: usize, map: u32) -> Tap {
        let last = map as isize - 1;
        let uv = (p as f32 + 0.5) / len as f32;
        let f = uv * map as f32 - 0.5;
        let f0 = f.floor();
        Tap {
            i0: (f0 as isize).clamp(0, last) as usize,
            i1: (f0 as isize + 1).clamp(0, last) as usize,
            t: f - f0,
        }
    }

    fn bilinear(&self, x: Tap, y: Tap) -> f32 {
        let mw = self.size.width as usize;
        let at = |i: usize, j: usize| self.texels[j * mw + i];
        let top = mix(at(x.i0, y.i0), at(x.i1, y.i0), x.t);
        let bottom = mix(at(x.i0, y.i1), at(x.i1, y.i1), x.t);
        mix(top, bottom, y.t)
    }
}

/// Pop, on one graded pixel: its sRGB luminance pushed away from (or pulled
/// toward) the blurred neighbourhood's `b`, and the colour scaled to match.
///
/// The push fades out at both ends of the range, so the blacks do not crush
/// and the whites do not clip into halos — local contrast is a midtone thing.
///
/// A pull is half as strong as a push. At full strength the far end of the
/// slider replaced every midtone's luminance with the blur's, which is not a
/// softer picture but a smeared one; at half it is the luminance halfway to
/// the neighbourhood's, which still reads as the same photograph.
fn pop(lin: [f32; 3], amount: f32, b: f32) -> [f32; 3] {
    let y = dot(lin, LUMA);
    if y < 1e-4 {
        return lin;
    }
    let lg = linear_to_srgb(y);
    let d = lg - b;
    let m = smoothstep(0.0, 0.15, lg) * (1.0 - smoothstep(0.85, 1.0, lg));
    let k = if amount < 0.0 { 0.5 } else { 1.0 };
    let lg2 = (lg + amount * k * d * m).clamp(0.0, 1.0);
    let k = srgb_to_linear(lg2);
    lin.map(|c| (c * k / y).clamp(0.0, 1.0))
}

/// The vignette, on the pixel at `(x, y)`: an exposure change that is zero
/// out to 30 % of the way to the frame's corner and two stops at the corner,
/// eased in between.
fn vignette(lin: [f32; 3], amount: f32, frame: &Frame, x: usize, y: usize) -> [f32; 3] {
    let (nx, ny) = frame.local(x as f32 + 0.5, y as f32 + 0.5);
    let d = ((nx * nx + ny * ny) / 2.0).sqrt();
    let t = ((d - 0.3) / 0.7).clamp(0.0, 1.0);
    let f = t * t * (3.0 - 2.0 * t);
    let k = exp2(amount * 2.0 * f);
    lin.map(|c| (c * k).clamp(0.0, 1.0))
}

// ── The mixer ───────────────────────────────────────────────────────────────

/// The chroma (OKLab `√(a² + b²)`) at and above which a colour gets the
/// whole of its bands' adjustment; below it the adjustment fades out with
/// `smoothstep(0, MIX_CHROMA, C)`, so a grey is never moved and a near-grey
/// barely. Skin is about 0.05–0.08; a fully saturated sRGB primary 0.15–0.31.
pub const MIX_CHROMA: f32 = 0.06;

/// The mixer's sliders as the shader takes them: per band, the hue turn in
/// radians (`hue · 30°`), the chroma scale less one (`sat`), and the
/// luminance change in stops (`lum`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MixCoeffs {
    pub turn: [f32; 8],
    pub sat: [f32; 8],
    pub lum: [f32; 8],
}

impl MixCoeffs {
    pub fn new(m: &Mixer) -> MixCoeffs {
        let f = |k: fn(&Band) -> f64| -> [f32; 8] {
            std::array::from_fn(|i| (k(&m.bands[i]) as f32).clamp(-1.0, 1.0))
        };
        MixCoeffs {
            turn: f(|b| b.hue).map(|v| v * std::f32::consts::PI / 6.0),
            sat: f(|b| b.sat),
            lum: f(|b| b.lum),
        }
    }
}

/// How much of each band a hue `h` (OKLab, degrees, 0…360) is in: 1 at its
/// own centre ([`BAND_HUES`]), falling with a smoothstep to 0 at each
/// neighbour's, so between any two adjacent centres the two weights sum to
/// one and every other band's is zero. Eight fixed iterations for the shader:
///
/// ```text
/// for i in 0..8:
///   lo = BAND_HUES[(i + 7) % 8], c = BAND_HUES[i], hi = BAND_HUES[(i + 1) % 8]
///   up   = wrap360(c - lo); down = wrap360(hi - c)
///   d    = wrap180(h - c)                  // signed, −180…180
///   w[i] = d < 0 ? smoothstep(0, 1, 1 + d / up) : smoothstep(0, 1, 1 - d / down)
/// ```
pub fn band_weights(h: f32) -> [f32; 8] {
    let wrap360 = |v: f32| v.rem_euclid(360.0);
    let wrap180 = |v: f32| (v + 180.0).rem_euclid(360.0) - 180.0;
    std::array::from_fn(|i| {
        let (lo, c, hi) = (BAND_HUES[(i + 7) % 8], BAND_HUES[i], BAND_HUES[(i + 1) % 8]);
        let (up, down) = (wrap360(c - lo), wrap360(hi - c));
        let d = wrap180(h - c);
        if d < 0.0 {
            smoothstep(0.0, 1.0, 1.0 + d / up)
        } else {
            smoothstep(0.0, 1.0, 1.0 - d / down)
        }
    })
}

/// The mixer, on one display-referred linear pixel (0…1), in OKLab:
///
/// ```text
/// (L, a, b) = oklab(lin);  C = length(a, b);  h = degrees(atan2(b, a))
/// g   = smoothstep(0, MIX_CHROMA, C)          // greys are not moved
/// w   = band_weights(h)
/// rot = g · Σ w·turn;   k = 1 + g · Σ w·sat;   st = g · Σ w·lum
/// (a', b') = k · rotate((a, b), rot);   L' = L · 2^(st / 3)
/// out = lin + (linear(L', a', b') − linear(L, a, b))
/// ```
///
/// then held in gamut by [`into_gamut`]. `2^(st / 3)` on OKLab's L is about
/// `2^st` on luminance, OKLab being close to a cube root of it. The result is
/// written as a *change* to `lin` — the difference of two conversions back —
/// so a pixel the mixer leaves alone is exactly `lin`, not `lin` through a
/// round trip.
fn mixer(lin: [f32; 3], m: &MixCoeffs) -> [f32; 3] {
    let lab = oklab(lin);
    let c = (lab[1] * lab[1] + lab[2] * lab[2]).sqrt();
    let g = smoothstep(0.0, MIX_CHROMA, c);
    if g <= 0.0 {
        return lin;
    }
    let h = lab[2].atan2(lab[1]).to_degrees().rem_euclid(360.0);
    let w = band_weights(h);
    let (mut rot, mut k, mut st) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..8 {
        rot += w[i] * m.turn[i];
        k += w[i] * m.sat[i];
        st += w[i] * m.lum[i];
    }
    let (rot, k, st) = (g * rot, 1.0 + g * k, g * st);
    if rot == 0.0 && k == 1.0 && st == 0.0 {
        return lin;
    }
    let (sn, cs) = rot.sin_cos();
    let moved = [
        lab[0] * exp2(st / 3.0),
        k * (lab[1] * cs - lab[2] * sn),
        k * (lab[1] * sn + lab[2] * cs),
    ];
    let a = from_oklab(moved);
    let b = from_oklab(lab);
    into_gamut([
        lin[0] + (a[0] - b[0]),
        lin[1] + (a[1] - b[1]),
        lin[2] + (a[2] - b[2]),
    ])
}

/// A colour the mixer pushed outside 0…1 brought back by moving it toward
/// the grey of its own luminance (itself held to 0…1) just far enough, in
/// closed form: per channel the largest `t` that keeps
/// `grey + t·(c − grey)` inside, and the smallest of the three. A colour
/// already inside is returned unchanged.
fn into_gamut(c: [f32; 3]) -> [f32; 3] {
    if c.iter().all(|v| (0.0..=1.0).contains(v)) {
        return c;
    }
    let grey = dot(c, LUMA).clamp(0.0, 1.0);
    let mut t = 1.0f32;
    for v in c {
        if v > 1.0 {
            t = t.min((1.0 - grey) / (v - grey));
        } else if v < 0.0 {
            t = t.min(grey / (grey - v));
        }
    }
    c.map(|v| (grey + (v - grey) * t).clamp(0.0, 1.0))
}

/// Linear sRGB → OKLab (Ottosson 2020).
fn oklab(c: [f32; 3]) -> [f32; 3] {
    let l = 0.412_221_47 * c[0] + 0.536_332_55 * c[1] + 0.051_445_995 * c[2];
    let m = 0.211_903_5 * c[0] + 0.680_699_5 * c[1] + 0.107_396_96 * c[2];
    let s = 0.088_302_46 * c[0] + 0.281_718_85 * c[1] + 0.629_978_7 * c[2];
    let (l, m, s) = (l.cbrt(), m.cbrt(), s.cbrt());
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

/// OKLab → linear sRGB, unclamped.
fn from_oklab(c: [f32; 3]) -> [f32; 3] {
    let l = c[0] + 0.396_337_78 * c[1] + 0.215_803_76 * c[2];
    let m = c[0] - 0.105_561_346 * c[1] - 0.063_854_17 * c[2];
    let s = c[0] - 0.089_484_18 * c[1] - 1.291_485_5 * c[2];
    let (l, m, s) = (l * l * l, m * m * m, s * s * s);
    [
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s,
        -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
    ]
}

// ── Denoise ─────────────────────────────────────────────────────────────────

/// The luma filter's range at amount 1, in standard deviations of the noise
/// at the centre pixel's level: neighbours further than this from it in the
/// luminance proxy get no weight.
pub const DENOISE_LUMA_RANGE: f32 = 2.0;
/// The chroma filter's range at amount 1, in the same units.
pub const DENOISE_CHROMA_RANGE: f32 = 3.6;

/// The luma filter's spatial weights: a 5 × 5 Gaussian, σ = 1 px, row-major,
/// unnormalized (the filter divides by its weight sum).
pub const DN_LUMA_TAPS: [f32; 5] = [0.135_335_28, 0.606_530_66, 1.0, 0.606_530_66, 0.135_335_28];
/// The chroma filter's spatial weights: 5 × 5 taps two pixels apart (9 × 9
/// px), Gaussian, σ = 2.5 px.
pub const DN_CHROMA_TAPS: [f32; 5] = [0.278_037_3, 0.726_149, 1.0, 0.726_149, 0.278_037_3];

/// sRGB sources have no noise model of their own: the variance their
/// denoise assumes, `a · L + b` in linear light, is one that is about 1.5
/// steps of 255 at every level once encoded.
const SRGB_NOISE: [f32; 2] = [1.33e-4, 2.0e-7];

/// Noise reduction on the source, before anything else — the numbers for one
/// picture, which are also the still shader's denoise uniforms. See
/// [`Denoise::at`] for the filter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Denoise {
    /// `DENOISE_LUMA_RANGE · amount`, `DENOISE_CHROMA_RANGE · amount`.
    pub luma: f32,
    pub chroma: f32,
    /// The luminance proxy's weights: `L = dot(c, kl)`.
    pub kl: [f32; 3],
    /// The neutral direction, scaled so `dot(v, kl) = 1`: chroma is
    /// `c − L·v`.
    pub v: [f32; 3],
    /// What chroma differences are weighed in: the as-shot multipliers on a
    /// RAW (so they are differences of white-balanced light), 1 otherwise.
    pub cw: [f32; 3],
    /// The noise model, `σ² = a·L + b`.
    pub noise: [f32; 2],
}

impl Denoise {
    /// The numbers for `source` at strength `amount` ([`denoise_amount`]):
    /// [`Denoise::raw`] or [`Denoise::srgb`].
    pub fn of(source: Source<'_>, amount: f32) -> Denoise {
        match source {
            Source::Raw(raw) => Denoise::raw(raw, amount),
            Source::Srgb(_) => Denoise::srgb(amount),
        }
    }

    /// How far from the centre the farthest tap is, in pixels.
    const REACH: usize = 4;

    /// On a RAW's camera data: the proxy is Rec. 709 luma of the as-shot
    /// white-balanced channels (as if the matrix were the identity), the
    /// neutral is the as-shot neutral, and the noise is the file's
    /// ([`RawImage::noise`]).
    fn raw(raw: &RawImage, amount: f32) -> Denoise {
        let wb = rawdev::white_balance(raw.wb_as_shot, 0.0, 0.0);
        let kl = [LUMA[0] * wb[0], LUMA[1] * wb[1], LUMA[2] * wb[2]];
        let n = wb.map(|v| 1.0 / v);
        let s = dot(n, kl);
        Denoise {
            luma: DENOISE_LUMA_RANGE * amount,
            chroma: DENOISE_CHROMA_RANGE * amount,
            kl,
            v: n.map(|x| x / s),
            cw: wb,
            noise: raw.noise,
        }
    }

    /// On decoded linear sRGB: Rec. 709 luma, grey neutral, [`SRGB_NOISE`].
    fn srgb(amount: f32) -> Denoise {
        Denoise {
            luma: DENOISE_LUMA_RANGE * amount,
            chroma: DENOISE_CHROMA_RANGE * amount,
            kl: LUMA,
            v: [1.0; 3],
            cw: [1.0; 3],
            noise: SRGB_NOISE,
        }
    }

    /// The filtered value of the pixel whose neighbours `tap(dx, dy)` reads
    /// (edge-clamped source values, linear). For WGSL:
    ///
    /// ```text
    /// c0 = tap(0, 0);  L0 = dot(c0, kl);  C0 = c0 − L0·v
    /// σ  = sqrt(a·max(L0, 0) + b)
    /// hl = max(luma · σ, 1e-6);  hc = max(chroma · σ, 1e-6)
    /// bi(u²) = (1 − min(u², 1))²                      // Tukey's biweight
    /// // luma: 5 × 5, one pixel apart
    /// for dy, dx in −2..=2:
    ///   L  = dot(tap(dx, dy), kl)
    ///   wt = LT[dx]·LT[dy] · bi(((L − L0) / hl)²)
    /// Lf = Σ wt·L / Σ wt
    /// // chroma: 5 × 5, two pixels apart
    /// for dy, dx in −2..=2:
    ///   c = tap(2dx, 2dy);  L = dot(c, kl);  C = c − L·v
    ///   d² = Σ_k ((C − C0)_k · cw_k)²
    ///   wt = CT[dx]·CT[dy] · bi(d² / hc²) · bi(((L − L0) / (2·hl))²)
    /// Cf = Σ wt·C / Σ wt
    /// out = Lf·v + Cf
    /// ```
    ///
    /// `LT` and `CT` are `DN_LUMA_TAPS` and `DN_CHROMA_TAPS`. The centre tap
    /// always has weight 1 × its spatial weight, so neither sum is ever 0.
    /// The range scales with the noise expected *at this pixel's level*, so
    /// the filter is as strong in the shadows as the highlights relative to
    /// what is noise there, and an edge many σ high is left alone.
    ///
    /// This is the filter's statement, pixel by pixel; the bake runs
    /// [`Denoise::rows`], which the tests hold to it bit for bit.
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline(always)]
    fn at(&self, tap: impl Fn(isize, isize) -> [f32; 3]) -> [f32; 3] {
        let c0 = tap(0, 0);
        let l0 = dot(c0, self.kl);
        let sigma = (self.noise[0] * l0.max(0.0) + self.noise[1]).sqrt();
        let inv_hl = 1.0 / (self.luma * sigma).max(1e-6);
        let inv_hc = 1.0 / (self.chroma * sigma).max(1e-6);
        let bi = |u2: f32| {
            let t = 1.0 - u2.min(1.0);
            t * t
        };
        let chroma = |c: [f32; 3], l: f32| {
            [
                c[0] - l * self.v[0],
                c[1] - l * self.v[1],
                c[2] - l * self.v[2],
            ]
        };
        let c00 = chroma(c0, l0);

        let (mut sl, mut wl) = (0f32, 0f32);
        for (j, wy) in DN_LUMA_TAPS.iter().enumerate() {
            for (i, wx) in DN_LUMA_TAPS.iter().enumerate() {
                let l = dot(tap(i as isize - 2, j as isize - 2), self.kl);
                let u = (l - l0) * inv_hl;
                let wt = wx * wy * bi(u * u);
                sl += wt * l;
                wl += wt;
            }
        }
        let lf = sl / wl;

        let mut sc = [0f32; 3];
        let mut wc = 0f32;
        for (j, wy) in DN_CHROMA_TAPS.iter().enumerate() {
            for (i, wx) in DN_CHROMA_TAPS.iter().enumerate() {
                let c = tap(2 * (i as isize - 2), 2 * (j as isize - 2));
                let l = dot(c, self.kl);
                let ch = chroma(c, l);
                let d = [
                    (ch[0] - c00[0]) * self.cw[0],
                    (ch[1] - c00[1]) * self.cw[1],
                    (ch[2] - c00[2]) * self.cw[2],
                ];
                let d2 = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]) * inv_hc * inv_hc;
                let u = (l - l0) * inv_hl * 0.5;
                let wt = wx * wy * bi(d2) * bi(u * u);
                for k in 0..3 {
                    sc[k] += wt * ch[k];
                }
                wc += wt;
            }
        }
        [
            lf * self.v[0] + sc[0] / wc,
            lf * self.v[1] + sc[1] / wc,
            lf * self.v[2] + sc[2] / wc,
        ]
    }

    /// [`Denoise::at`] for every pixel of rows `y0..` of a `w × h` picture —
    /// as many rows as `out` holds — where `src(i)` is pixel `i`'s source
    /// value. The same arithmetic in the same order, so the same bits; only
    /// the bookkeeping differs.
    ///
    /// Each tap of `at` works out its neighbour's proxy `L` and chroma `C`,
    /// and every pixel is a neighbour fifty times over. Here they are worked
    /// out once per chunk, into planes [`Denoise::REACH`] pixels wider than
    /// the rows on every side and filled edge-clamped — so no tap needs a
    /// clamp — and each tap is then one row of the planes against one row of
    /// accumulators, a loop over `x` with nothing in it but arithmetic, which
    /// the compiler turns into vector instructions.
    fn rows(
        &self,
        w: usize,
        h: usize,
        y0: usize,
        out: &mut [[f32; 3]],
        src: impl Fn(usize) -> [f32; 3],
    ) {
        const R: usize = Denoise::REACH;
        let n = out.len() / w.max(1);
        if n == 0 {
            return;
        }
        let (pw, ph) = (w + 2 * R, n + 2 * R);
        let mut planes = vec![0f32; 4 * pw * ph];
        let (pl, rest) = planes.split_at_mut(pw * ph);
        let (pc0, rest) = rest.split_at_mut(pw * ph);
        let (pc1, pc2) = rest.split_at_mut(pw * ph);
        for j in 0..ph {
            let sy = clamped(y0, j as isize - R as isize, h);
            for i in 0..pw {
                let c = src(sy * w + clamped(0, i as isize - R as isize, w));
                let l = dot(c, self.kl);
                let k = j * pw + i;
                pl[k] = l;
                pc0[k] = c[0] - l * self.v[0];
                pc1[k] = c[1] - l * self.v[1];
                pc2[k] = c[2] - l * self.v[2];
            }
        }
        let bi = |u2: f32| {
            let t = 1.0 - u2.min(1.0);
            t * t
        };
        // The per-pixel numbers of one row, and its running sums.
        let mut inv_hl = vec![0f32; w];
        let mut inv_hc = vec![0f32; w];
        let (mut sl, mut wl) = (vec![0f32; w], vec![0f32; w]);
        let (mut s0, mut s1, mut s2, mut wc) =
            (vec![0f32; w], vec![0f32; w], vec![0f32; w], vec![0f32; w]);
        for (r, line) in out.chunks_mut(w).enumerate() {
            let centre = (r + R) * pw + R;
            let l0 = &pl[centre..centre + w];
            let c0 = [
                &pc0[centre..centre + w],
                &pc1[centre..centre + w],
                &pc2[centre..centre + w],
            ];
            for x in 0..w {
                let sigma = (self.noise[0] * l0[x].max(0.0) + self.noise[1]).sqrt();
                inv_hl[x] = 1.0 / (self.luma * sigma).max(1e-6);
                inv_hc[x] = 1.0 / (self.chroma * sigma).max(1e-6);
            }
            sl.fill(0.0);
            wl.fill(0.0);
            for (j, wy) in DN_LUMA_TAPS.iter().enumerate() {
                for (i, wx) in DN_LUMA_TAPS.iter().enumerate() {
                    let wxy = wx * wy;
                    let at = (r + R + j - 2) * pw + R + i - 2;
                    let taps = &pl[at..at + w];
                    for x in 0..w {
                        let l = taps[x];
                        let u = (l - l0[x]) * inv_hl[x];
                        let wt = wxy * bi(u * u);
                        sl[x] += wt * l;
                        wl[x] += wt;
                    }
                }
            }
            s0.fill(0.0);
            s1.fill(0.0);
            s2.fill(0.0);
            wc.fill(0.0);
            for (j, wy) in DN_CHROMA_TAPS.iter().enumerate() {
                for (i, wx) in DN_CHROMA_TAPS.iter().enumerate() {
                    let wxy = wx * wy;
                    let at = (r + R + 2 * j - 4) * pw + R + 2 * i - 4;
                    let (tl, t0, t1, t2) = (
                        &pl[at..at + w],
                        &pc0[at..at + w],
                        &pc1[at..at + w],
                        &pc2[at..at + w],
                    );
                    for x in 0..w {
                        let l = tl[x];
                        let ch = [t0[x], t1[x], t2[x]];
                        let d = [
                            (ch[0] - c0[0][x]) * self.cw[0],
                            (ch[1] - c0[1][x]) * self.cw[1],
                            (ch[2] - c0[2][x]) * self.cw[2],
                        ];
                        let d2 = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]) * inv_hc[x] * inv_hc[x];
                        let u = (l - l0[x]) * inv_hl[x] * 0.5;
                        let wt = wxy * bi(d2) * bi(u * u);
                        s0[x] += wt * ch[0];
                        s1[x] += wt * ch[1];
                        s2[x] += wt * ch[2];
                        wc[x] += wt;
                    }
                }
            }
            for (x, o) in line.iter_mut().enumerate() {
                let lf = sl[x] / wl[x];
                *o = [
                    lf * self.v[0] + s0[x] / wc[x],
                    lf * self.v[1] + s1[x] / wc[x],
                    lf * self.v[2] + s2[x] / wc[x],
                ];
            }
        }
    }
}

// ── Sharpen ─────────────────────────────────────────────────────────────────

/// The unsharp mask's blur: a 5 × 5 Gaussian, σ = 1 px, one side of it,
/// normalized so the whole kernel sums to one.
pub const SHARPEN_TAPS: [f32; 5] = [
    0.054_488_68,
    0.244_201_34,
    0.402_619_95,
    0.244_201_34,
    0.054_488_68,
];
/// Detail smaller than this (sRGB-encoded luma, 0…1) is not sharpened at
/// all, and from here to [`SHARPEN_FULL`] the mask fades in — what keeps
/// the noise in a flat sky from being amplified with the edges.
pub const SHARPEN_THRESHOLD: f32 = 1.0 / 255.0;
/// Detail at or above this is sharpened at full strength.
pub const SHARPEN_FULL: f32 = 4.0 / 255.0;
/// How far past its 3 × 3 neighbourhood's darkest and brightest a sharpened
/// pixel may go — the halo guard.
pub const SHARPEN_OVERSHOOT: f32 = 4.0 / 255.0;

/// The picture as far as pop, held for the sharpen pass: per pixel the
/// sRGB-encoded colour and its luma, each × 65535.
struct Shaded<'a> {
    texels: &'a [[u16; 4]],
    w: usize,
    h: usize,
}

impl Shaded<'_> {
    fn pack(lin: [f32; 3]) -> [u16; 4] {
        let q = lin.map(linear_to_srgb);
        let y = dot(q, LUMA);
        let p = |v: f32| (v.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
        [p(q[0]), p(q[1]), p(q[2]), p(y)]
    }

    /// The 5 × 5 lumas around `(x, y)`, edge-clamped, row by row.
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline(always)]
    fn lumas(&self, x: usize, y: usize) -> [[f32; 5]; 5] {
        let k = 1.0 / 65535.0;
        if x >= 2 && y >= 2 && x + 2 < self.w && y + 2 < self.h {
            // Away from the edges, the same texels without the clamping.
            std::array::from_fn(|j| {
                let row = &self.texels[(y + j - 2) * self.w + x - 2..][..5];
                std::array::from_fn(|i| row[i][3] as f32 * k)
            })
        } else {
            std::array::from_fn(|j| {
                let r = clamped(y, j as isize - 2, self.h) * self.w;
                std::array::from_fn(|i| {
                    self.texels[r + clamped(x, i as isize - 2, self.w)][3] as f32 * k
                })
            })
        }
    }
}

/// One row's worth of room for [`Shaded::sharpen_row`]: the five lumas rows
/// its taps read, edge-clamped and two pixels wider on each side, the row's
/// running sums, and its answer.
struct SharpenRow {
    lumas: [Vec<f32>; 5],
    blur: Vec<f32>,
    lo: Vec<f32>,
    hi: Vec<f32>,
    out: Vec<[f32; 3]>,
}

impl SharpenRow {
    fn new(w: usize) -> SharpenRow {
        SharpenRow {
            lumas: std::array::from_fn(|_| vec![0f32; w + 4]),
            blur: vec![0f32; w],
            lo: vec![0f32; w],
            hi: vec![0f32; w],
            out: vec![[0f32; 3]; w],
        }
    }
}

impl Shaded<'_> {
    /// [`sharpen_at`] for every pixel of row `y`, into `row.out`: the same
    /// arithmetic in the same order, so the same bits, but each tap a loop
    /// along the row over lumas converted once — which the compiler can turn
    /// into vector instructions, where the per-pixel form clamps every tap.
    fn sharpen_row(&self, y: usize, amount: f32, row: &mut SharpenRow) {
        let (w, h) = (self.w, self.h);
        let k = 1.0 / 65535.0;
        for (j, line) in row.lumas.iter_mut().enumerate() {
            let sy = clamped(y, j as isize - 2, h) * w;
            for (i, v) in line.iter_mut().enumerate() {
                *v = self.texels[sy + clamped(0, i as isize - 2, w)][3] as f32 * k;
            }
        }
        row.blur.fill(0.0);
        for (j, wy) in SHARPEN_TAPS.iter().enumerate() {
            for (i, wx) in SHARPEN_TAPS.iter().enumerate() {
                let wxy = wx * wy;
                let taps = &row.lumas[j][i..i + w];
                for (b, l) in row.blur.iter_mut().zip(taps) {
                    *b += wxy * l;
                }
            }
        }
        row.lo.fill(f32::MAX);
        row.hi.fill(f32::MIN);
        for line in &row.lumas[1..4] {
            for i in 1..4 {
                let taps = &line[i..i + w];
                for x in 0..w {
                    row.lo[x] = row.lo[x].min(taps[x]);
                    row.hi[x] = row.hi[x].max(taps[x]);
                }
            }
        }
        let texels = &self.texels[y * w..(y + 1) * w];
        for (x, o) in row.out.iter_mut().enumerate() {
            let t = texels[x];
            let y0 = row.lumas[2][x + 2];
            let mut d = y0 - row.blur[x];
            d *= smoothstep(SHARPEN_THRESHOLD, SHARPEN_FULL, d.abs());
            let y1 = (y0 + amount * d)
                .clamp(row.lo[x] - SHARPEN_OVERSHOOT, row.hi[x] + SHARPEN_OVERSHOOT);
            let step = y1 - y0;
            *o = [0, 1, 2].map(|c| (t[c] as f32 * k + step).clamp(0.0, 1.0));
        }
    }
}

/// Sharpening at `(x, y)`: an unsharp mask on sRGB-encoded luma with a
/// threshold and a halo guard, returning the encoded colour, 0…1. For WGSL
/// (`q` is a texel's encoded colour, `Y` its luma):
///
/// ```text
/// blur = Σ_{dy,dx ∈ −2..=2} ST[dx]·ST[dy] · Y(dx, dy)
/// lo, hi = min, max of Y over the 3 × 3 around the pixel
/// d  = Y(0, 0) − blur
/// d *= smoothstep(SHARPEN_THRESHOLD, SHARPEN_FULL, abs(d))
/// Y1 = clamp(Y(0, 0) + amount·d, lo − SHARPEN_OVERSHOOT, hi + SHARPEN_OVERSHOOT)
/// out = clamp(q(0, 0) + (Y1 − Y(0, 0)), 0, 1)
/// ```
///
/// with `ST` = [`SHARPEN_TAPS`]. Adding the same step to all three encoded
/// channels changes the luma by exactly that step and leaves `R′ − Y′` and
/// `B′ − Y′` alone, so sharpening never shifts a colour.
///
/// This is the mask's statement, pixel by pixel; the bake runs
/// [`Shaded::sharpen_row`], which the tests hold to it bit for bit.
#[cfg_attr(not(test), allow(dead_code))]
fn sharpen_at(s: &Shaded, x: usize, y: usize, amount: f32) -> [f32; 3] {
    let l = s.lumas(x, y);
    let mut blur = 0f32;
    for (j, wy) in SHARPEN_TAPS.iter().enumerate() {
        for (i, wx) in SHARPEN_TAPS.iter().enumerate() {
            blur += wx * wy * l[j][i];
        }
    }
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for row in &l[1..4] {
        for &v in &row[1..4] {
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    let t = s.texels[y * s.w + x];
    let y0 = t[3] as f32 * (1.0 / 65535.0);
    let mut d = y0 - blur;
    d *= smoothstep(SHARPEN_THRESHOLD, SHARPEN_FULL, d.abs());
    let y1 = (y0 + amount * d).clamp(lo - SHARPEN_OVERSHOOT, hi + SHARPEN_OVERSHOOT);
    let step = y1 - y0;
    [0, 1, 2].map(|k| (t[k] as f32 * (1.0 / 65535.0) + step).clamp(0.0, 1.0))
}

// ── The white-balance pick ──────────────────────────────────────────────────

/// The temperature and tint (each held to ±3) that make the mean of the
/// patch `radius` pixels around source pixel `(x, y)` neutral, or `None` when
/// the patch is clipped or too dark to say. `width` and `height` are an sRGB
/// source's size; a RAW knows its own.
///
/// Under either white-balance law the three channels are scaled
/// `(1 + 0.25·t, 1 − 0.10·tint, 1 − 0.25·t)` — on linear light for an sRGB
/// source, on the camera's as-shot-balanced channels for a RAW
/// ([`rawdev::white_balance`]; its division by the smallest multiplier
/// scales all three alike, and so changes nothing about neutrality). With
/// `R, G, B` the patch's mean in those terms, red and blue meet at
/// `t = 4(B − R) / (R + B)`; then green meets their common value `V` at
/// `tint = 10(1 − V / G)` — `V` recomputed after `t` is held to ±3, so the
/// tint is still the right one for the temperature that can be reached.
pub fn pick_white_balance(
    source: Source<'_>,
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    radius: u32,
) -> Option<(f32, f32)> {
    let (w, h) = match source {
        Source::Raw(raw) => (raw.width, raw.height),
        Source::Srgb(rgba) => {
            if rgba.len() < width as usize * height as usize * 4 {
                return None;
            }
            (width, height)
        }
    };
    if x >= w || y >= h {
        return None;
    }
    let (x0, x1) = (x.saturating_sub(radius), (x + radius).min(w - 1));
    let (y0, y1) = (y.saturating_sub(radius), (y + radius).min(h - 1));
    let mut sum = [0f64; 3];
    let mut clipped = 0u32;
    let mut n = 0u32;
    let lut = decode_lut();
    for py in y0..=y1 {
        for px in x0..=x1 {
            let i = (py * w + px) as usize * 4;
            let (c, hot) = match source {
                Source::Raw(raw) => {
                    let k = 1.0 / rawdev::CAM_ONE;
                    let c = [0, 1, 2].map(|j| raw.cam[i + j] as f32 * k);
                    (c, (0..3).any(|j| c[j] >= 0.97 * raw.clip[j]))
                }
                Source::Srgb(rgba) => (
                    [0, 1, 2].map(|j| lut[rgba[i + j] as usize]),
                    (0..3).any(|j| rgba[i + j] == 255),
                ),
            };
            for j in 0..3 {
                sum[j] += c[j] as f64;
            }
            clipped += hot as u32;
            n += 1;
        }
    }
    if clipped * 100 > n {
        return None;
    }
    let mean = sum.map(|v| (v / n as f64) as f32);
    let scale = match source {
        Source::Raw(raw) => raw.wb_as_shot,
        Source::Srgb(_) => [1.0; 3],
    };
    let [r, g, b] = [0, 1, 2].map(|j| mean[j] * scale[j]);
    // Near black: the brightest balanced channel under a fiftieth of a
    // stop above nothing, where noise is most of what is measured.
    if r.max(g).max(b) < 0.004 || r <= 0.0 || g <= 0.0 || b <= 0.0 {
        return None;
    }
    let t = (4.0 * (b - r) / (r + b)).clamp(-3.0, 3.0);
    let v = 0.5 * (r * (1.0 + 0.25 * t) + b * (1.0 - 0.25 * t));
    let tint = (10.0 * (1.0 - v / g)).clamp(-3.0, 3.0);
    Some((t, tint))
}

// ── The histogram ───────────────────────────────────────────────────────────

/// What [`histogram`] counts: 256 bins per channel and of luma, over the
/// final 8-bit output, and how much of it is clipped.
#[derive(Debug, Clone, PartialEq)]
pub struct Histogram {
    pub red: [u32; 256],
    pub green: [u32; 256],
    pub blue: [u32; 256],
    /// Rec. 709 luma of the three bytes, rounded.
    pub luma: [u32; 256],
    /// How many pixels were counted.
    pub samples: u32,
    /// The fraction of them with any channel at 255…
    pub clipped_high: f32,
    /// …and with every channel at 0.
    pub clipped_low: f32,
}

/// The histogram of what the still pipeline would write, inside the crop
/// `frame`, measured on a proxy: a grid of source pixels no more than
/// `max_side` across the crop's long edge, each put through the front end,
/// the body, the mixer, pop and the vignette exactly as the bake does. The
/// proxy skips denoise and sharpen, which move single pixels and not the
/// shape of a histogram; pop reads a map built from a grid half `max_side`
/// across over the whole picture rather than from every pixel. `width` and `height` are
/// an sRGB source's size; a RAW knows its own.
pub fn histogram(
    source: Source<'_>,
    width: u32,
    height: u32,
    look: (&GradeParams, &Finish),
    frame: &Frame,
    max_side: u32,
) -> Histogram {
    let mut out = Histogram {
        red: [0; 256],
        green: [0; 256],
        blue: [0; 256],
        luma: [0; 256],
        samples: 0,
        clipped_high: 0.0,
        clipped_low: 0.0,
    };
    let (w, h) = match source {
        Source::Raw(raw) => (raw.width, raw.height),
        Source::Srgb(rgba) => {
            if rgba.len() < width as usize * height as usize * 4 {
                return out;
            }
            (width, height)
        }
    };
    if w == 0 || h == 0 {
        return out;
    }
    let raw = matches!(source, Source::Raw(_));
    let g = Coeffs::new_for(look.0, look.1, raw);
    let lut = decode_lut();
    let front_raw = match source {
        Source::Raw(r) => Some(RawFront::new(r, &g)),
        Source::Srgb(_) => None,
    };
    let g = if raw { g.for_raw() } else { g };
    let front = |i: usize| -> [f32; 3] {
        match (&front_raw, source) {
            (Some(f), _) => f.at(i),
            (None, Source::Srgb(rgba)) => g.front_srgb(&lut, &rgba[i * 4..i * 4 + 4]),
            (None, Source::Raw(_)) => [0.0; 3],
        }
    };

    // Pop's blur is a hundredth of the picture across, so a map half the
    // proxy's size still has it 2.5 texels wide at a 512 proxy.
    let map = (g.pop != 0.0).then(|| {
        let full = MapSize::of(w, h);
        let long = full.width.max(full.height).min((max_side / 2).max(1));
        let s = long as f64 / full.width.max(full.height) as f64;
        let size = MapSize {
            width: ((full.width as f64 * s).round() as u32).max(1),
            height: ((full.height as f64 * s).round() as u32).max(1),
            taps: 1,
        };
        pop_map_sized(size, w, h, &g, 64, front)
    });

    if frame.is_turned() {
        return turned_histogram(out, (w, h), &g, frame, max_side, map.as_ref(), front);
    }

    // The grid: the crop, rounded out to whole pixels, sampled every `step`.
    let x0 = (frame.cx - frame.hw).floor().clamp(0.0, (w - 1) as f32) as u32;
    let y0 = (frame.cy - frame.hh).floor().clamp(0.0, (h - 1) as f32) as u32;
    let x1 = (frame.cx + frame.hw)
        .ceil()
        .clamp(x0 as f32 + 1.0, w as f32) as u32;
    let y1 = (frame.cy + frame.hh)
        .ceil()
        .clamp(y0 as f32 + 1.0, h as f32) as u32;
    let long = (x1 - x0).max(y1 - y0);
    let step = long.div_ceil(max_side.max(1)).max(1);
    let (gw, gh) = ((x1 - x0).div_ceil(step), (y1 - y0).div_ceil(step));
    let at = |i: u32, n: u32, lo: u32, hi: u32| {
        (lo + i * step + step / 2).min(hi - 1).min(lo + n * step)
    };

    // One row of counts per grid row, summed afterwards: rows are
    // independent, so the bands are free.
    const ROW: usize = 256 * 4 + 2;
    let mut rows = vec![0u32; gh as usize * ROW];
    crate::par::for_bands(&mut rows, ROW, (gw * gh) as usize * 64, |start, band| {
        for (r, counts) in band.chunks_mut(ROW).enumerate() {
            let sy = at((start + r) as u32, gh, y0, y1) as usize;
            let row_tap = map
                .as_ref()
                .map(|m| m.tap_at(sy, h as usize, m.size.height));
            for i in 0..gw {
                let sx = at(i, gw, x0, x1) as usize;
                let mut lin = g.grade_body(front(sy * w as usize + sx));
                if g.mix_on {
                    lin = mixer(lin, &g.mix);
                }
                if let (Some(m), Some(ty)) = (&map, row_tap) {
                    let tx = m.tap_at(sx, w as usize, m.size.width);
                    lin = pop(lin, g.pop, m.bilinear(tx, ty));
                }
                if g.vignette != 0.0 {
                    lin = vignette(lin, g.vignette, frame, sx, sy);
                }
                let px = lin.map(encode);
                counts[px[0] as usize] += 1;
                counts[256 + px[1] as usize] += 1;
                counts[512 + px[2] as usize] += 1;
                let y =
                    (0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32 + 0.5)
                        as usize;
                counts[768 + y.min(255)] += 1;
                counts[1024] += (px[0] == 255 || px[1] == 255 || px[2] == 255) as u32;
                counts[1025] += (px == [0, 0, 0]) as u32;
            }
        }
    });
    let (mut high, mut low) = (0u64, 0u64);
    for counts in rows.chunks(ROW) {
        for k in 0..256 {
            out.red[k] += counts[k];
            out.green[k] += counts[256 + k];
            out.blue[k] += counts[512 + k];
            out.luma[k] += counts[768 + k];
        }
        high += counts[1024] as u64;
        low += counts[1025] as u64;
    }
    out.samples = gw * gh;
    let n = out.samples.max(1) as f32;
    out.clipped_high = high as f32 / n;
    out.clipped_low = low as f32 / n;
    out
}

/// [`histogram`]'s count over a **turned** frame — a straightened crop, which
/// in source pixels is a box at an angle, or a keystoned one, which is a
/// quadrilateral. The grid is laid out along the
/// frame's own axes, `step` source pixels apart as the upright grid is, and
/// each sample is the source pixel under that point; so the count is of what
/// the bake keeps, and of nothing outside it.
fn turned_histogram(
    mut out: Histogram,
    (w, h): (u32, u32),
    g: &Coeffs,
    frame: &Frame,
    max_side: u32,
    map: Option<&PopMap>,
    front: impl Fn(usize) -> [f32; 3] + Sync,
) -> Histogram {
    let (fw, fh) = (frame.hw * 2.0, frame.hh * 2.0);
    let long = fw.max(fh).ceil().max(1.0) as u32;
    let step = long.div_ceil(max_side.max(1)).max(1) as f32;
    let gw = ((fw / step).ceil() as u32).max(1);
    let gh = ((fh / step).ceil() as u32).max(1);
    let (kx, ky) = (fw / gw as f32, fh / gh as f32);
    // The frame's axes in source pixels, and its top-left corner.
    let (ux, uy) = (frame.cos, frame.sin);
    let (vx, vy) = (-frame.sin, frame.cos);
    let ox = frame.cx - ux * frame.hw - vx * frame.hh;
    let oy = frame.cy - uy * frame.hw - vy * frame.hh;

    const ROW: usize = 256 * 4 + 2;
    let mut rows = vec![0u32; gh as usize * ROW];
    crate::par::for_bands(&mut rows, ROW, (gw * gh) as usize * 64, |start, band| {
        for (r, counts) in band.chunks_mut(ROW).enumerate() {
            let ly = ((start + r) as f32 + 0.5) * ky;
            for i in 0..gw {
                let lx = (i as f32 + 0.5) * kx;
                let (px, py) = match frame.warp {
                    // A keystoned frame's grid is even in the straightened
                    // grid, which is where the bake's pixels are even.
                    Some(_) => frame.to_source(lx / frame.hw - 1.0, ly / frame.hh - 1.0),
                    None => (ox + ux * lx + vx * ly, oy + uy * lx + vy * ly),
                };
                let sx = (px.floor().max(0.0) as usize).min(w as usize - 1);
                let sy = (py.floor().max(0.0) as usize).min(h as usize - 1);
                let mut lin = g.grade_body(front(sy * w as usize + sx));
                if g.mix_on {
                    lin = mixer(lin, &g.mix);
                }
                if let Some(m) = map {
                    let tx = m.tap_at(sx, w as usize, m.size.width);
                    let ty = m.tap_at(sy, h as usize, m.size.height);
                    lin = pop(lin, g.pop, m.bilinear(tx, ty));
                }
                if g.vignette != 0.0 {
                    lin = vignette(lin, g.vignette, frame, sx, sy);
                }
                let px = lin.map(encode);
                counts[px[0] as usize] += 1;
                counts[256 + px[1] as usize] += 1;
                counts[512 + px[2] as usize] += 1;
                let y =
                    (0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32 + 0.5)
                        as usize;
                counts[768 + y.min(255)] += 1;
                counts[1024] += (px[0] == 255 || px[1] == 255 || px[2] == 255) as u32;
                counts[1025] += (px == [0, 0, 0]) as u32;
            }
        }
    });
    let (mut high, mut low) = (0u64, 0u64);
    for counts in rows.chunks(ROW) {
        for k in 0..256 {
            out.red[k] += counts[k];
            out.green[k] += counts[256 + k];
            out.blue[k] += counts[512 + k];
            out.luma[k] += counts[768 + k];
        }
        high += counts[1024] as u64;
        low += counts[1025] as u64;
    }
    out.samples = gw * gh;
    let n = out.samples.max(1) as f32;
    out.clipped_high = high as f32 / n;
    out.clipped_low = low as f32 / n;
    out
}

fn encode(linear: f32) -> u8 {
    quantize(linear_to_srgb(linear))
}

/// An sRGB-encoded value, 0…1, to its byte.
fn quantize(encoded: f32) -> u8 {
    (encoded * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

fn dot(v: [f32; 3], w: [f32; 3]) -> f32 {
    v[0] * w[0] + v[1] * w[1] + v[2] * w[2]
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn exp2(x: f32) -> f32 {
    x.exp2()
}

/// WGSL `smoothstep`.
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The shader's `srgb_to_linear`, on one channel.
pub fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// The shader's `linear_to_srgb`, on one channel.
pub fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> GradeParams {
        GradeParams::default()
    }

    #[test]
    fn identity_leaves_every_byte_alone() {
        let mut rgba: Vec<u8> = (0u8..=255).flat_map(|v| [v, 255 - v, v / 2, 200]).collect();
        let before = rgba.clone();
        apply(&mut rgba, &params());
        assert_eq!(rgba, before);
    }

    /// The identity is not merely "unchanged because we returned early": the
    /// arithmetic itself has to be a no-op, or the fast path would be hiding a
    /// bug that shows up the moment one slider moves.
    #[test]
    fn identity_arithmetic_round_trips_within_one_count() {
        let mut worst = 0i32;
        for v in 0u8..=255 {
            let lin = srgb_to_linear(v as f32 / 255.0);
            let out = apply_linear([lin, lin, lin], &params());
            let back = encode(out[0]) as i32;
            worst = worst.max((back - v as i32).abs());
        }
        assert!(worst <= 1, "identity drifts by {worst} counts");
    }

    #[test]
    fn one_stop_of_exposure_doubles_linear_light() {
        let mut p = params();
        p.exposure = 1.0;
        let out = apply_linear([0.1, 0.2, 0.3], &p);
        assert!((out[0] - 0.2).abs() < 1e-5, "{out:?}");
        assert!((out[1] - 0.4).abs() < 1e-5, "{out:?}");
        // 0.6 survives the clamp.
        assert!((out[2] - 0.6).abs() < 1e-5, "{out:?}");
    }

    #[test]
    fn exposure_brightens_every_byte() {
        let mut p = params();
        p.exposure = 1.0;
        let mut rgba = vec![80u8, 80, 80, 255, 10, 10, 10, 255];
        apply(&mut rgba, &p);
        assert!(rgba[0] > 80, "{}", rgba[0]);
        assert!(rgba[4] > 10, "{}", rgba[4]);
        // Alpha is never a colour operation's business.
        assert_eq!(rgba[3], 255);
        assert_eq!(rgba[7], 255);
    }

    #[test]
    fn zero_saturation_is_gray() {
        let mut p = params();
        p.saturation = 0.0;
        let out = apply_linear([0.4, 0.1, 0.05], &p);
        assert!((out[0] - out[1]).abs() < 1e-6);
        assert!((out[1] - out[2]).abs() < 1e-6);
    }

    #[test]
    fn contrast_pivots_at_mid_gray() {
        let mut p = params();
        p.contrast = 1.5;
        // 0.18 is the fixed point of the contrast step, and nothing else in an
        // otherwise-identity grade moves it.
        let out = apply_linear([PIVOT, PIVOT, PIVOT], &p);
        for c in out {
            assert!((c - PIVOT).abs() < 1e-5, "{out:?}");
        }
        let dark = apply_linear([0.05, 0.05, 0.05], &p);
        assert!(dark[0] < 0.05);
    }

    #[test]
    fn temperature_opposes_red_and_blue() {
        let mut p = params();
        p.temperature = 1.0;
        let out = apply_linear([0.2, 0.2, 0.2], &p);
        assert!(out[0] > out[1], "{out:?}");
        assert!(out[2] < out[1], "{out:?}");
    }

    /// The slider now reaches ±3, and the white balance is still the same two
    /// gains at the far end: red up three quarters, blue down three quarters.
    #[test]
    fn temperature_at_the_end_of_its_range_is_still_the_same_gains() {
        let mut p = params();
        p.temperature = 3.0;
        let out = apply_linear([0.1, 0.1, 0.1], &p);
        assert!((out[0] - 0.175).abs() < 1e-5, "{out:?}");
        assert!((out[2] - 0.025).abs() < 1e-5, "{out:?}");
        p.temperature = -3.0;
        let out = apply_linear([0.1, 0.1, 0.1], &p);
        assert!((out[0] - 0.025).abs() < 1e-5, "{out:?}");
        assert!((out[2] - 0.175).abs() < 1e-5, "{out:?}");
    }

    /// A cheap deterministic scramble — a real photograph's point is only
    /// that neighbouring pixels differ, and this differs everywhere.
    fn noise(n: usize) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(n * 4);
        let mut s = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..n {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            rgba.extend_from_slice(&s.to_le_bytes()[..4]);
        }
        rgba
    }

    /// A picture with structure at the scale pop works on — soft blobs of
    /// light and colour with a fine texture laid over them — so a local
    /// contrast change has something to find.
    fn scene(w: u32, h: u32) -> Vec<u8> {
        let grain = noise(w as usize * h as usize);
        let mut out = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            for x in 0..w {
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let blob = 0.5 + 0.35 * (u * 9.0).sin() * (v * 7.0).cos();
                let i = (y * w + x) as usize * 4;
                let fine = (grain[i] as f32 / 255.0 - 0.5) * 0.15;
                let l = (blob + fine).clamp(0.0, 1.0);
                out.extend_from_slice(&[
                    (l * 255.0) as u8,
                    (l * 0.8 * 255.0 + 20.0 * v) as u8,
                    ((1.0 - l) * 200.0) as u8,
                    255,
                ]);
            }
        }
        out
    }

    fn gray(w: u32, h: u32, v: u8) -> Vec<u8> {
        [v, v, v, 255].repeat(w as usize * h as usize)
    }

    fn px(rgba: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = (y * w + x) as usize * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    }

    fn graded() -> GradeParams {
        let mut p = params();
        p.exposure = 0.7;
        p.contrast = 1.3;
        p.saturation = 1.4;
        p.temperature = -0.35;
        p.tint = 0.2;
        p.highlights = -0.5;
        p.shadows = 0.6;
        p.vibrance = 0.45;
        p
    }

    /// The banded walk is an optimization and nothing else: on a buffer big
    /// enough to be split across threads it has to agree with the plain
    /// per-pixel loop **byte for byte**, or a save would depend on how many
    /// cores the machine has.
    #[test]
    fn the_banded_walk_matches_the_sequential_one_byte_for_byte() {
        let p = graded();
        let n = (1usize << 20) + 777;
        let mut rgba = noise(n);

        let sequential: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| {
                let lin = [
                    srgb_to_linear(px[0] as f32 / 255.0),
                    srgb_to_linear(px[1] as f32 / 255.0),
                    srgb_to_linear(px[2] as f32 / 255.0),
                ];
                let out = apply_linear(lin, &p);
                [encode(out[0]), encode(out[1]), encode(out[2]), px[3]]
            })
            .collect();

        apply(&mut rgba, &p);
        assert_eq!(rgba, sequential);
    }

    /// …and the same with the finish on, which is where the walk carries
    /// positions (the vignette) and reads a map built by a banded walk of its
    /// own (pop). Both have to be the plain loop's bytes.
    #[test]
    fn the_banded_finish_matches_the_sequential_one_byte_for_byte() {
        let p = graded();
        let finish = Finish {
            vignette: -0.6,
            pop: 0.8,
            ..Finish::default()
        };
        // Past `par`'s threshold, and not a multiple of anything convenient.
        let (w, h) = (1301u32, 811u32);
        let src = scene(w, h);
        let frame = Frame::new(
            w,
            h,
            Orientation::Rotate90,
            Some(Rect {
                x0: 100.0,
                y0: 50.0,
                x1: 700.0,
                y1: 1000.0,
            }),
        );

        let g = Coeffs::new(&p, &finish);
        let lut = decode_lut();
        let map =
            pop_map(w, h, &g, |i| g.front_srgb(&lut, &src[i * 4..i * 4 + 4])).expect("pop is on");
        let cols = map.axis(w as usize, map.size.width);
        let rows = map.axis(h as usize, map.size.height);
        let mut sequential = src.clone();
        for (y, row) in rows.iter().enumerate() {
            for (x, col) in cols.iter().enumerate() {
                let i = (y * w as usize + x) * 4;
                let px = &mut sequential[i..i + 4];
                let lin = g.grade_body(g.front_srgb(&lut, px));
                let lin = pop(lin, g.pop, map.bilinear(*col, *row));
                let lin = vignette(lin, g.vignette, &frame, x, y);
                px[0] = encode(lin[0]);
                px[1] = encode(lin[1]);
                px[2] = encode(lin[2]);
            }
        }

        let mut banded = src.clone();
        apply_still(&mut banded, w, h, &p, &finish, frame);
        assert_eq!(banded, sequential);
    }

    /// An untouched finish is not "nearly the grade": it is the grade's own
    /// bytes, so moving neither new slider costs nothing and changes nothing.
    #[test]
    fn an_identity_finish_is_the_grade_byte_for_byte() {
        let (w, h) = (97u32, 61u32);
        let src = scene(w, h);
        for p in [params(), graded()] {
            let mut plain = src.clone();
            apply(&mut plain, &p);
            let mut still = src.clone();
            apply_still(&mut still, w, h, &p, &Finish::default(), Frame::whole(w, h));
            assert_eq!(still, plain);
        }
    }

    #[test]
    fn no_pop_builds_no_map() {
        let (w, h) = (64u32, 48u32);
        let src = scene(w, h);
        let lut = decode_lut();
        let off = Coeffs::new(
            &graded(),
            &Finish {
                vignette: -1.0,
                pop: 0.0,
                ..Finish::default()
            },
        );
        assert!(pop_map(w, h, &off, |i| off.front_srgb(&lut, &src[i * 4..i * 4 + 4])).is_none());
        let on = Coeffs::new(
            &graded(),
            &Finish {
                vignette: 0.0,
                pop: 0.5,
                ..Finish::default()
            },
        );
        assert!(pop_map(w, h, &on, |i| on.front_srgb(&lut, &src[i * 4..i * 4 + 4])).is_some());
    }

    /// The vignette's centre is the frame's centre, and nothing near it moves;
    /// the four corners move by the same amount, darker for a negative amount
    /// and lighter for a positive one.
    #[test]
    fn the_vignette_spares_the_centre_and_treats_the_corners_alike() {
        let (w, h) = (64u32, 40u32);
        let src = gray(w, h, 120);
        let p = graded();
        let mut plain = src.clone();
        apply(&mut plain, &p);
        let base = px(&plain, w, 0, 0)[0];

        for amount in [-1.0, 1.0] {
            let mut out = src.clone();
            let finish = Finish {
                vignette: amount,
                pop: 0.0,
                ..Finish::default()
            };
            apply_still(&mut out, w, h, &p, &finish, Frame::whole(w, h));
            assert_eq!(px(&out, w, w / 2, h / 2), px(&plain, w, w / 2, h / 2));
            let corners = [
                px(&out, w, 0, 0),
                px(&out, w, w - 1, 0),
                px(&out, w, 0, h - 1),
                px(&out, w, w - 1, h - 1),
            ];
            for c in corners {
                assert_eq!(c, corners[0], "corners differ at {amount}");
            }
            if amount < 0.0 {
                assert!(corners[0][0] < base, "{} vs {base}", corners[0][0]);
            } else {
                assert!(corners[0][0] > base, "{} vs {base}", corners[0][0]);
            }
            // Alpha is still nobody's business.
            assert_eq!(corners[0][3], 255);
        }
    }

    /// The falloff is measured against the crop, not the picture: the crop's
    /// centre is untouched even when it is nowhere near the picture's, and the
    /// picture's own centre — outside a small corner crop — is not.
    #[test]
    fn the_vignette_is_relative_to_the_crop() {
        let (w, h) = (200u32, 100u32);
        let src = gray(w, h, 140);
        let p = graded();
        let mut plain = src.clone();
        apply(&mut plain, &p);
        let crop = Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 40.0,
            y1: 20.0,
        };
        let frame = Frame::new(w, h, Orientation::Normal, Some(crop));
        assert_eq!(
            frame,
            Frame {
                cx: 20.0,
                cy: 10.0,
                hw: 20.0,
                hh: 10.0,
                cos: 1.0,
                sin: 0.0,
                warp: None,
            }
        );
        let mut out = src.clone();
        let finish = Finish {
            vignette: -1.0,
            pop: 0.0,
            ..Finish::default()
        };
        apply_still(&mut out, w, h, &p, &finish, frame);
        assert_eq!(px(&out, w, 20, 10), px(&plain, w, 20, 10));
        assert!(px(&out, w, 100, 50)[0] < px(&plain, w, 100, 50)[0]);
    }

    /// A crop on a turned picture is drawn in the turned grid; the vignette
    /// has to find the same pixels in the source grid the grade walks.
    #[test]
    fn the_frame_follows_the_crop_back_through_the_orientation() {
        // 4 × 2 source, a quarter turn clockwise: display is 2 × 4, and
        // display (dx, dy) came from source (dy, 1 - dx).
        let crop = Rect {
            x0: 0.0,
            y0: 1.0,
            x1: 1.0,
            y1: 4.0,
        };
        let frame = Frame::new(4, 2, Orientation::Rotate90, Some(crop));
        // Display column 0 is source row 1; display rows 1..4 are source
        // columns 1..4.
        assert_eq!(
            frame,
            Frame {
                cx: 2.5,
                cy: 1.5,
                hw: 1.5,
                hh: 0.5,
                cos: 1.0,
                sin: 0.0,
                warp: None,
            }
        );
        for o in Orientation::ALL {
            let (dw, dh) = o.apply_to_size(30, 20);
            let whole = Rect {
                x0: 0.0,
                y0: 0.0,
                x1: dw as f32,
                y1: dh as f32,
            };
            assert_eq!(
                Frame::new(30, 20, o, Some(whole)),
                Frame::whole(30, 20),
                "{o:?}"
            );
        }
    }

    /// A straightened crop is a turned box in source pixels. Its centre is
    /// where the crop's centre came from, its size is the crop's, and its
    /// axes are the turn — through a quarter turn and a mirror as well — so
    /// the falloff is centred on what the bake keeps, whatever the angle.
    #[test]
    fn a_straightened_frame_is_the_crop_turned_back_into_the_source() {
        let (w, h) = (300u32, 200u32);
        assert_eq!(
            Frame::straightened(w, h, Orientation::Normal, None, 0.0),
            Frame::whole(w, h)
        );
        for o in [
            Orientation::Normal,
            Orientation::Rotate90,
            Orientation::FlipH,
            Orientation::Transverse,
        ] {
            let (dw, dh) = o.apply_to_size(w, h);
            let deg = 6.0;
            let turn = crate::edit::Straighten::new(deg, dw as f32, dh as f32);
            let crop = Rect {
                x0: 60.0,
                y0: 50.0,
                x1: 160.0,
                y1: 110.0,
            };
            let f = Frame::straightened(w, h, o, Some(crop), deg);
            assert!(
                (f.hw - 50.0).abs() < 0.01 && (f.hh - 30.0).abs() < 0.01,
                "{o:?}: {f:?}"
            );
            assert!((f.cos * f.cos + f.sin * f.sin - 1.0).abs() < 1e-5);
            assert!(f.is_turned());
            // The crop's centre, back through the turn and the orientation.
            let d = turn.to_display(crop.center());
            let (u, v) = o.source_uv(d.x / dw as f32, d.y / dh as f32);
            assert!(
                (f.cx - u * w as f32).abs() < 0.01 && (f.cy - v * h as f32).abs() < 0.01,
                "{o:?}"
            );
            // The crop's corners are the frame's corners: ±1 in its own axes.
            let corner = turn.to_display(crate::edit::Point::new(crop.x1, crop.y0));
            let (u, v) = o.source_uv(corner.x / dw as f32, corner.y / dh as f32);
            let (nx, ny) = f.local(u * w as f32, v * h as f32);
            assert!(
                (nx.abs() - 1.0).abs() < 1e-3 && (ny.abs() - 1.0).abs() < 1e-3,
                "{o:?}: {nx} {ny}"
            );
            // No crop is the frame.
            let whole = Frame::straightened(w, h, o, None, deg);
            let s = turn.scale() as f32;
            assert!(
                (whole.hw * 2.0 - (dw as f32 * s).round()).abs() <= 1.0,
                "{o:?}: {whole:?}"
            );
        }
    }

    /// The histogram of a straightened crop counts what the crop keeps: a
    /// picture whose left half is black and right half white, cropped at an
    /// angle to a box wholly inside the white half, has no black in it — and
    /// as many samples as an upright crop of the same size would.
    #[test]
    fn a_turned_histogram_counts_only_the_turned_crop() {
        let (w, h) = (400u32, 300u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let v = if x >= w / 2 { 255 } else { 0 };
                src[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let crop = Rect {
            x0: 250.0,
            y0: 100.0,
            x1: 350.0,
            y1: 200.0,
        };
        let look = (&GradeParams::default(), &Finish::default());
        let turned = Frame::straightened(w, h, Orientation::Normal, Some(crop), 10.0);
        let upright = Frame::new(w, h, Orientation::Normal, Some(crop));
        let a = histogram(Source::Srgb(&src), w, h, look, &turned, 64);
        let b = histogram(Source::Srgb(&src), w, h, look, &upright, 64);
        assert_eq!(a.luma[0], 0, "a black sample from outside the crop");
        assert_eq!(a.luma[255], a.samples);
        assert!(
            (a.samples as i64 - b.samples as i64).abs() <= 2 * 64,
            "{} vs {}",
            a.samples,
            b.samples
        );
    }

    /// A keystoned crop is a quadrilateral in source pixels. Its centre is
    /// the frame's centre, every corner of it is a corner of the frame (±1),
    /// a point anywhere in it comes back through `to_source`, and without a
    /// keystone `corrected` is `straightened` exactly.
    #[test]
    fn a_keystoned_frame_is_the_crop_carried_back_into_the_source() {
        use crate::edit::{Geometry, Point, Straighten};
        let (w, h) = (300u32, 200u32);
        assert_eq!(
            Frame::corrected(w, h, Orientation::Rotate90, None, Geometry::rotation(7.0)),
            Frame::straightened(w, h, Orientation::Rotate90, None, 7.0)
        );
        let g = Geometry {
            degrees: -4.0,
            vertical: 35.0,
            horizontal: -25.0,
        };
        for o in [
            Orientation::Normal,
            Orientation::Rotate90,
            Orientation::FlipH,
            Orientation::Transverse,
        ] {
            let (dw, dh) = o.apply_to_size(w, h);
            let turn = Straighten::of(g, dw as f32, dh as f32);
            let f0 = turn.frame();
            let crop = Rect {
                x0: f0.x0.ceil() + 4.0,
                y0: f0.y0.ceil() + 6.0,
                x1: f0.x0.ceil() + 84.0,
                y1: f0.y0.ceil() + 56.0,
            };
            let f = Frame::corrected(w, h, o, Some(crop), g);
            assert!(f.is_turned() && f.warp.is_some());
            assert_eq!((f.hw, f.hh), (40.0, 25.0), "{o:?}");
            let source = |p: Point| {
                let d = turn.to_display(p);
                let (u, v) = o.source_uv(d.x / dw as f32, d.y / dh as f32);
                (u * w as f32, v * h as f32)
            };
            let c = source(crop.center());
            assert!(
                (f.cx - c.0).abs() < 0.01 && (f.cy - c.1).abs() < 0.01,
                "{o:?}: {f:?} vs {c:?}"
            );
            for (p, want) in [
                (Point::new(crop.x0, crop.y0), (-1.0, -1.0)),
                (Point::new(crop.x1, crop.y0), (1.0, -1.0)),
                (Point::new(crop.x1, crop.y1), (1.0, 1.0)),
                (Point::new(crop.x0, crop.y1), (-1.0, 1.0)),
                (Point::new(crop.x0 + 20.0, crop.y0 + 25.0), (-0.5, 0.0)),
            ] {
                let s = source(p);
                let (nx, ny) = f.local(s.0, s.1);
                assert!(
                    (nx - want.0).abs() < 1e-3 && (ny - want.1).abs() < 1e-3,
                    "{o:?} {p:?}: {nx} {ny}"
                );
                let back = f.to_source(want.0, want.1);
                assert!(
                    (back.0 - s.0).abs() < 0.01 && (back.1 - s.1).abs() < 0.01,
                    "{o:?} {p:?}"
                );
            }
        }
    }

    /// The histogram of a keystoned crop counts what the crop keeps, as the
    /// turned one does.
    #[test]
    fn a_keystoned_histogram_counts_only_the_crop() {
        let (w, h) = (400u32, 300u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let v = if x >= w / 2 { 255 } else { 0 };
                src[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let crop = Rect {
            x0: 250.0,
            y0: 100.0,
            x1: 330.0,
            y1: 180.0,
        };
        let g = crate::edit::Geometry {
            vertical: 40.0,
            horizontal: 20.0,
            ..Default::default()
        };
        let look = (&GradeParams::default(), &Finish::default());
        let keyed = Frame::corrected(w, h, Orientation::Normal, Some(crop), g);
        let a = histogram(Source::Srgb(&src), w, h, look, &keyed, 64);
        assert_eq!(a.luma[0], 0, "a black sample from outside the crop");
        assert_eq!(a.luma[255], a.samples);
        // 80 grid pixels across at a 64 proxy: every other pixel, 40 × 40.
        assert_eq!(a.samples, 40 * 40);
    }

    #[test]
    fn pop_pushes_a_bright_patch_away_from_its_dark_surroundings() {
        // A mid-bright square on a darker field: positive pop lifts the
        // square, negative flattens it toward the field.
        let (w, h) = (300u32, 200u32);
        let mut src = gray(w, h, 70);
        // Small against the blur, so its centre sees the dark field too.
        for y in 96..104 {
            for x in 146..154 {
                let i = (y * w + x) as usize * 4;
                src[i..i + 3].copy_from_slice(&[170, 170, 170]);
            }
        }
        let p = params();
        let mut plain = src.clone();
        apply(&mut plain, &p);
        let centre = px(&plain, w, 150, 100)[0];
        for (amount, brighter) in [(1.0, true), (-1.0, false)] {
            let mut out = src.clone();
            let finish = Finish {
                vignette: 0.0,
                pop: amount,
                ..Finish::default()
            };
            apply_still(&mut out, w, h, &p, &finish, Frame::whole(w, h));
            let got = px(&out, w, 150, 100)[0];
            assert_eq!(got > centre, brighter, "pop {amount}: {got} vs {centre}");
        }
    }

    /// Pop's two directions are not mirror images: a pull is half a push.
    /// On a midtone (where the fade is 1), `+1` doubles the distance to the
    /// neighbourhood and `−1` halves it — rather than landing on the blur.
    #[test]
    fn a_pull_is_half_as_strong_as_a_push() {
        let gray = |lg: f32| [srgb_to_linear(lg); 3];
        let luma = |lin: [f32; 3]| linear_to_srgb(dot(lin, LUMA));
        let (lg, b) = (0.5f32, 0.3f32);
        assert!((luma(pop(gray(lg), 1.0, b)) - 0.7).abs() < 1e-4);
        assert!((luma(pop(gray(lg), -1.0, b)) - 0.4).abs() < 1e-4);
        assert!((luma(pop(gray(lg), -0.5, b)) - 0.45).abs() < 1e-4);
        assert!((luma(pop(gray(lg), 0.5, b)) - 0.6).abs() < 1e-4);
    }

    // ── A developed RAW ─────────────────────────────────────────────────────

    use crate::rawdev::tests::synthetic;

    /// An untouched grade on a RAW is the neutral develop the library holds,
    /// to the byte — whatever the frame says, since nothing positional runs.
    #[test]
    fn an_identity_grade_on_a_raw_is_the_neutral_develop() {
        let raw = synthetic(97, 61, Orientation::Rotate90);
        let neutral = rawdev::develop_neutral(&raw);
        let out = grade_still(
            Source::Raw(&raw),
            raw.width,
            raw.height,
            &params(),
            &Finish::default(),
            Frame::whole(raw.width, raw.height),
        );
        assert_eq!(out, neutral);
    }

    /// Temperature on a RAW moves the **camera's** multipliers, and a blown
    /// area — rebuilt at decode as the as-shot neutral at the clip — is
    /// drawn back to neutral by the front end's desaturation however they
    /// move, so it is display white at any temperature or tint: the honest
    /// answer for a blown highlight. The same slider over an sRGB picture can
    /// only scale the finished white, which is what tints it. Midtones still
    /// move.
    #[test]
    fn a_blown_highlight_stays_white_at_any_temperature() {
        let raw = synthetic(64, 48, Orientation::Normal);
        let (w, h) = (raw.width, raw.height);
        let neutral = rawdev::develop_neutral(&raw);
        let blown = px(&neutral, w, 30, 1);
        assert_eq!(blown, [255, 255, 255, 255], "the blown band");
        let mid = (32, 30);
        for (t, g) in [
            (2.0, 0.0),
            (-2.0, 0.0),
            (0.0, 1.0),
            (0.0, -1.0),
            (3.0, -3.0),
        ] {
            let p = GradeParams {
                temperature: t,
                tint: g,
                ..params()
            };
            let out = develop_still(&raw, &p, &Finish::default(), Frame::whole(w, h));
            assert_eq!(px(&out, w, 30, 1), blown, "temperature {t} tint {g}");
            assert_ne!(
                px(&out, w, mid.0, mid.1),
                px(&neutral, w, mid.0, mid.1),
                "temperature {t} tint {g} moved nothing"
            );
            // The sRGB path on the same white cannot keep it neutral: any
            // gain under one tints it. (A tint toward green only lifts green
            // past a white that is already at the top, so that one alone
            // changes nothing there either.)
            if t != 0.0 || g > 0.0 {
                let mut srgb = blown.to_vec();
                apply(&mut srgb, &p);
                assert!(
                    srgb[0] != srgb[1] || srgb[1] != srgb[2],
                    "{t} {g}: {srgb:?}"
                );
            }
        }
        // Warmer is warmer in the midtones: more red than blue than before.
        let warm = develop_still(
            &raw,
            &GradeParams {
                temperature: 1.5,
                ..params()
            },
            &Finish::default(),
            Frame::whole(w, h),
        );
        let (a, b) = (px(&warm, w, mid.0, mid.1), px(&neutral, w, mid.0, mid.1));
        assert!(
            a[0] as i32 - a[2] as i32 > b[0] as i32 - b[2] as i32,
            "{a:?} vs {b:?}"
        );
        // Exposure on a RAW goes in before the tone curve, and the blown band
        // is held above the reference white rather than at it: at the as-shot
        // balance one stop down (it is 2.1× the reference) brings it just off
        // display white, onto the tone curve's flat top, and two well under
        // it — and it stays neutral, at any temperature.
        for t in [0.0, 1.5, -1.5] {
            let at = |exposure: f64| {
                let out = develop_still(
                    &raw,
                    &GradeParams {
                        exposure,
                        temperature: t,
                        ..params()
                    },
                    &Finish::default(),
                    Frame::whole(w, h),
                );
                px(&out, w, 30, 1)
            };
            if t == 0.0 {
                let d = at(-1.0);
                assert!(
                    (240..255).contains(&d[0]) && d[0] == d[1] && d[1] == d[2],
                    "{d:?}"
                );
            }
            let d = at(-2.0);
            assert!(d[0] < 250 && d[0] == d[1] && d[1] == d[2], "{t}: {d:?}");
        }
    }

    /// The RAW still pipeline as a plain per-pixel loop, every stage in
    /// order, with the sharpen pass after: what the banded walk must equal.
    fn sequential_raw(raw: &RawImage, p: &GradeParams, finish: &Finish, frame: &Frame) -> Vec<u8> {
        let (w, h) = (raw.width as usize, raw.height as usize);
        let g = Coeffs::new_for(p, finish, true);
        let front = RawFront::new(raw, &g);
        let g = g.for_raw();
        let map = pop_map(raw.width, raw.height, &g, |i| front.at(i));
        let cols = map.as_ref().map(|m| m.axis(w, m.size.width));
        let rows = map.as_ref().map(|m| m.axis(h, m.size.height));
        let dn = Denoise::raw(raw, g.denoise);
        let mut shaded = vec![[0u16; 4]; w * h];
        let mut out = vec![255u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let cam = if g.denoise > 0.0 {
                    dn.at(|dx, dy| front.cam(clamped(x, dx, w) + clamped(y, dy, h) * w))
                } else {
                    front.cam(y * w + x)
                };
                let mut lin = g.grade_body(front.develop(cam, y * w + x));
                if g.mix_on {
                    lin = mixer(lin, &g.mix);
                }
                if let (Some(m), Some(c), Some(r)) = (&map, &cols, &rows) {
                    lin = pop(lin, g.pop, m.bilinear(c[x], r[y]));
                }
                if g.sharpen > 0.0 {
                    shaded[y * w + x] = Shaded::pack(lin);
                } else {
                    let lin = vignette(lin, g.vignette, frame, x, y);
                    let i = (y * w + x) * 4;
                    out[i..i + 3].copy_from_slice(&lin.map(encode));
                }
            }
        }
        if g.sharpen > 0.0 {
            let s = Shaded {
                texels: &shaded,
                w,
                h,
            };
            for y in 0..h {
                for x in 0..w {
                    let q = sharpen_at(&s, x, y, g.sharpen);
                    let lin = vignette(q.map(srgb_to_linear), g.vignette, frame, x, y);
                    let i = (y * w + x) * 4;
                    out[i..i + 3].copy_from_slice(&lin.map(encode));
                }
            }
        }
        out
    }

    /// A mixer with every band doing something different.
    fn busy_mixer() -> Mixer {
        let mut m = Mixer::default();
        for (i, b) in m.bands.iter_mut().enumerate() {
            let k = i as f64 / 7.0;
            *b = Band {
                hue: 0.8 - 1.6 * k,
                sat: (k * 6.0).sin() * 0.9,
                lum: (k * 4.0).cos() * 0.7,
            };
        }
        m
    }

    /// The RAW walk is banded like the sRGB one, and has to be the plain
    /// per-pixel loop's bytes with the finish on — the denoise's taps, the
    /// mixer, the map read, the sharpen pass, the vignette's positions — or a
    /// save would depend on the core count.
    #[test]
    fn the_banded_raw_walk_matches_the_sequential_one_byte_for_byte() {
        let raw = synthetic(1301, 811, Orientation::Rotate90);
        let (w, h) = (raw.width, raw.height);
        let frame = Frame::new(
            w,
            h,
            Orientation::Rotate90,
            Some(Rect {
                x0: 100.0,
                y0: 50.0,
                x1: 700.0,
                y1: 1000.0,
            }),
        );
        let finishes = [
            Finish {
                vignette: -0.6,
                pop: -0.7,
                sharpen: -1.0,
                denoise: -1.0,
                ..Finish::default()
            },
            Finish {
                vignette: 0.4,
                pop: 0.5,
                sharpen: 0.5,
                denoise: 1.0,
                mixer: busy_mixer(),
            },
        ];
        for finish in finishes {
            for p in [graded(), params()] {
                assert_eq!(
                    develop_still(&raw, &p, &finish, frame),
                    sequential_raw(&raw, &p, &finish, &frame),
                    "{finish:?}"
                );
            }
        }
    }

    // ── The mixer ───────────────────────────────────────────────────────────

    /// The band centres are what they say they are: the OKLab hue of the
    /// fully saturated sRGB colour at each conventional panel hue.
    #[test]
    fn the_band_centres_are_the_panel_colours() {
        let hsv = |h: f32| -> [f32; 3] {
            let h = h / 60.0;
            let f = h - h.floor();
            match h.floor() as i32 % 6 {
                0 => [1.0, f, 0.0],
                1 => [1.0 - f, 1.0, 0.0],
                2 => [0.0, 1.0, f],
                3 => [0.0, 1.0 - f, 1.0],
                4 => [f, 0.0, 1.0],
                _ => [1.0, 0.0, 1.0 - f],
            }
        };
        for (i, h) in [0.0, 30.0, 60.0, 120.0, 180.0, 240.0, 280.0, 320.0]
            .iter()
            .enumerate()
        {
            let lab = oklab(hsv(*h).map(srgb_to_linear));
            let got = lab[2].atan2(lab[1]).to_degrees().rem_euclid(360.0);
            assert!(
                (got - BAND_HUES[i]).abs() < 0.01,
                "{}: {got}",
                BAND_NAMES[i]
            );
        }
        assert!(BAND_HUES.windows(2).all(|w| w[0] < w[1]));
    }

    /// The weights are a partition of unity: they sum to one at every hue,
    /// each is one at its own centre, and at most two are ever non-zero.
    #[test]
    fn the_band_weights_sum_to_one() {
        for k in 0..3600 {
            let h = k as f32 / 10.0;
            let w = band_weights(h);
            let sum: f32 = w.iter().sum();
            assert!((sum - 1.0).abs() < 1e-5, "{h}: {w:?}");
            assert!(w.iter().filter(|&&v| v > 0.0).count() <= 2, "{h}: {w:?}");
        }
        for (i, c) in BAND_HUES.iter().enumerate() {
            assert!((band_weights(*c)[i] - 1.0).abs() < 1e-5);
        }
    }

    /// A colour of OKLab lightness `l`, chroma `c` and hue `h` degrees, as
    /// linear sRGB.
    fn lch(l: f32, c: f32, h: f32) -> [f32; 3] {
        let r = h.to_radians();
        from_oklab([l, c * r.cos(), c * r.sin()])
    }

    fn hue_of(lin: [f32; 3]) -> f32 {
        let lab = oklab(lin);
        lab[2].atan2(lab[1]).to_degrees().rem_euclid(360.0)
    }

    fn one_band(i: usize, b: Band) -> MixCoeffs {
        let mut m = Mixer::default();
        m.bands[i] = b;
        MixCoeffs::new(&m)
    }

    /// A neutral mixer is no mixer, bit for bit, on the pipeline's output —
    /// and the function itself returns its input untouched.
    #[test]
    fn a_neutral_mixer_is_bit_identical_to_none() {
        let (w, h) = (97u32, 61u32);
        let src = scene(w, h);
        let finish = Finish {
            vignette: -0.4,
            pop: 0.3,
            ..Finish::default()
        };
        let mut a = src.clone();
        apply_still(&mut a, w, h, &graded(), &finish, Frame::whole(w, h));
        let zeroed = Finish {
            mixer: Mixer {
                bands: [Band {
                    hue: 0.0,
                    sat: -0.0,
                    lum: 0.0,
                }; 8],
            },
            ..finish
        };
        let mut b = src.clone();
        apply_still(&mut b, w, h, &graded(), &zeroed, Frame::whole(w, h));
        assert_eq!(a, b);
        let m = MixCoeffs::new(&Mixer::default());
        for px in src.as_chunks::<4>().0.iter().take(2000) {
            let lin = [0, 1, 2].map(|k| srgb_to_linear(px[k] as f32 / 255.0));
            assert_eq!(mixer(lin, &m), lin);
        }
    }

    /// Greys are never moved, however far every band is pushed.
    #[test]
    fn the_mixer_never_moves_a_grey() {
        for b in [
            Band {
                hue: 1.0,
                sat: 1.0,
                lum: 1.0,
            },
            Band {
                hue: -1.0,
                sat: -1.0,
                lum: -1.0,
            },
        ] {
            let m = MixCoeffs::new(&Mixer { bands: [b; 8] });
            for v in 0..=255u8 {
                let g = srgb_to_linear(v as f32 / 255.0);
                assert_eq!(mixer([g; 3], &m), [g; 3], "{v}");
            }
        }
    }

    /// Each band turns, saturates and brightens the colour at its own centre
    /// and leaves the colour opposite it exactly alone.
    #[test]
    fn each_band_moves_its_own_hue_and_not_the_opposite_one() {
        for (i, &c) in BAND_HUES.iter().enumerate() {
            let here = lch(0.65, 0.09, c);
            let there = lch(0.65, 0.09, c + 180.0);
            let turn = one_band(
                i,
                Band {
                    hue: 1.0,
                    ..Band::default()
                },
            );
            let turned = hue_of(mixer(here, &turn));
            let d = (turned - c + 540.0).rem_euclid(360.0) - 180.0;
            assert!((d - 30.0).abs() < 1.0, "{}: turned {d}°", BAND_NAMES[i]);
            assert_eq!(mixer(there, &turn), there, "{}", BAND_NAMES[i]);

            let flat = one_band(
                i,
                Band {
                    sat: -1.0,
                    ..Band::default()
                },
            );
            let lab = oklab(mixer(here, &flat));
            assert!(lab[1].hypot(lab[2]) < 1e-3, "{}: {lab:?}", BAND_NAMES[i]);
            assert_eq!(mixer(there, &flat), there);

            let up = one_band(
                i,
                Band {
                    lum: 1.0,
                    ..Band::default()
                },
            );
            let dark = lch(0.45, 0.06, c);
            let ratio = dot(mixer(dark, &up), LUMA) / dot(dark, LUMA);
            assert!(ratio > 1.7 && ratio < 2.3, "{}: ×{ratio}", BAND_NAMES[i]);
        }
    }

    /// Pushed hard, a saturated colour stays inside 0…1 and keeps its hue
    /// side of grey rather than clipping one channel into another colour.
    #[test]
    fn the_mixer_keeps_colours_in_gamut() {
        let m = MixCoeffs::new(&Mixer {
            bands: [Band {
                hue: 0.0,
                sat: 1.0,
                lum: 1.0,
            }; 8],
        });
        for h in (0..360).step_by(5) {
            let c = lch(0.7, 0.12, h as f32).map(|v| v.clamp(0.0, 1.0));
            let out = mixer(c, &m);
            assert!(out.iter().all(|v| (0.0..=1.0).contains(v)), "{h}: {out:?}");
        }
    }

    // ── Denoise and sharpen ─────────────────────────────────────────────────

    #[test]
    fn the_detail_amounts_follow_the_source() {
        assert_eq!(detail_range(Source::Srgb(&[])), (0.0, 2.0));
        let raw = synthetic(4, 4, Orientation::Normal);
        assert_eq!(detail_range(Source::Raw(&raw)), (-1.0, 2.0));
        assert_eq!(sharpen_amount(true, 0.0), CAMERA_SHARPEN);
        assert_eq!(sharpen_amount(true, -1.0), 0.0);
        assert_eq!(sharpen_amount(true, -0.5), 0.5 * CAMERA_SHARPEN);
        assert_eq!(
            sharpen_amount(true, 2.0),
            CAMERA_SHARPEN + 2.0 * SHARPEN_SPAN
        );
        assert_eq!(sharpen_amount(false, 0.0), 0.0);
        assert_eq!(sharpen_amount(false, -1.0), 0.0);
        assert_eq!(sharpen_amount(false, 2.0), 2.0 * SHARPEN_SPAN);
        // Continuous at 0 on a RAW, where the two halves of the law meet.
        assert!((sharpen_amount(true, 1e-4) - CAMERA_SHARPEN).abs() < 1e-3);
        assert_eq!(denoise_amount(false, 0.0), 0.0);
        assert_eq!(denoise_amount(false, -1.0), 0.0);
        assert_eq!(denoise_amount(false, 1.5), 1.5 * CAMERA_DENOISE);
    }

    /// On an sRGB source, sharpen and denoise at zero — or below it, where
    /// the slider cannot go — are the plain grade's bytes.
    #[test]
    fn an_srgb_source_at_zero_detail_is_untouched() {
        let (w, h) = (97u32, 61u32);
        let src = scene(w, h);
        let mut plain = src.clone();
        apply(&mut plain, &graded());
        for v in [0.0, -1.0] {
            let mut out = src.clone();
            let finish = Finish {
                sharpen: v,
                denoise: v,
                ..Finish::default()
            };
            apply_still(&mut out, w, h, &graded(), &finish, Frame::whole(w, h));
            assert_eq!(out, plain);
        }
    }

    /// Spread of a channel over a square in the middle of a picture.
    fn spread(rgba: &[u8], w: u32, x0: u32, x1: u32, y0: u32, y1: u32) -> f32 {
        let vals: Vec<f32> = (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| (y, x)))
            .map(|(y, x)| rgba[((y * w + x) * 4 + 1) as usize] as f32)
            .collect();
        let m = vals.iter().sum::<f32>() / vals.len() as f32;
        (vals.iter().map(|v| (v - m).powi(2)).sum::<f32>() / vals.len() as f32).sqrt()
    }

    /// Denoise quiets grain on a flat field, and leaves a step many times
    /// the grain high exactly as steep as it was.
    #[test]
    fn denoise_smooths_grain_and_keeps_edges() {
        let (w, h) = (80u32, 60u32);
        let grain = noise((w * h) as usize);
        let mut src = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let base: f32 = if x < 40 { 90.0 } else { 170.0 };
                let i = ((y * w + x) * 4) as usize;
                let g = (grain[i] as f32 / 255.0 - 0.5) * 6.0;
                let v = (base + g).round() as u8;
                src.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let mut plain = src.clone();
        apply(&mut plain, &params());
        let mut out = src.clone();
        let finish = Finish {
            denoise: 2.0,
            ..Finish::default()
        };
        apply_still(&mut out, w, h, &params(), &finish, Frame::whole(w, h));
        let before = spread(&plain, w, 5, 35, 5, 55);
        let after = spread(&out, w, 5, 35, 5, 55);
        assert!(after < before * 0.6, "{before} → {after}");
        for y in 5..55 {
            let i = |x: u32| out[((y * w + x) * 4 + 1) as usize] as i32;
            assert!(i(41) - i(38) > 70, "row {y}: {} → {}", i(38), i(41));
        }
    }

    /// Sharpening steepens an edge, leaves grain below its threshold and a
    /// flat field alone, and never moves a colour off its hue.
    #[test]
    fn sharpen_steepens_edges_and_leaves_flat_grain() {
        let (w, h) = (80u32, 40u32);
        let mut src = Vec::new();
        for _ in 0..h {
            for x in 0..w {
                // A soft edge, a reddish colour on both sides.
                let t = ((x as f32 - 40.0) / 3.0).clamp(-1.0, 1.0) * 0.5 + 0.5;
                let v = 80.0 + 100.0 * t;
                src.extend_from_slice(&[(v * 1.1) as u8, v as u8, (v * 0.8) as u8, 255]);
            }
        }
        let mut plain = src.clone();
        apply(&mut plain, &params());
        let mut out = src.clone();
        let finish = Finish {
            sharpen: 2.0,
            ..Finish::default()
        };
        apply_still(&mut out, w, h, &params(), &finish, Frame::whole(w, h));
        // The ramp's two knees are pushed apart: the dark one darker, the
        // bright one brighter. (Inside a straight ramp a blur is the pixel
        // itself, so there is nothing to sharpen there.)
        let g = |b: &[u8], x: u32| b[((20 * w + x) * 4 + 1) as usize] as i32;
        assert!(
            g(&out, 37) < g(&plain, 37),
            "{} vs {}",
            g(&out, 37),
            g(&plain, 37)
        );
        assert!(
            g(&out, 43) > g(&plain, 43),
            "{} vs {}",
            g(&out, 43),
            g(&plain, 43)
        );
        // Far from the edge nothing changes.
        assert_eq!(px(&out, w, 5, 20), px(&plain, w, 5, 20));
        assert_eq!(px(&out, w, 75, 20), px(&plain, w, 75, 20));
        // R′ − G′ is kept to within the rounding.
        for x in 30..50 {
            let (a, b) = (px(&out, w, x, 20), px(&plain, w, x, 20));
            let d = (a[0] as i32 - a[1] as i32) - (b[0] as i32 - b[1] as i32);
            assert!(d.abs() <= 1, "{x}: {a:?} vs {b:?}");
        }
        // Grain of a step or two of 255 is under the threshold.
        let mut grainy = gray(w, h, 120);
        for (i, v) in noise((w * h) as usize).iter().step_by(4).enumerate() {
            let d = (*v % 3) as i32 - 1;
            for k in 0..3 {
                grainy[i * 4 + k] = (120 + d) as u8;
            }
        }
        let mut plain = grainy.clone();
        apply(&mut plain, &params());
        let mut out = grainy;
        apply_still(&mut out, w, h, &params(), &finish, Frame::whole(w, h));
        assert_eq!(out, plain);
    }

    /// The banded sRGB walk with every stage on is the plain loop's bytes.
    #[test]
    fn the_banded_srgb_walk_with_every_stage_is_the_sequential_one() {
        let (w, h) = (1301u32, 811u32);
        let src = scene(w, h);
        let p = graded();
        let finish = Finish {
            vignette: -0.3,
            pop: 0.6,
            sharpen: 1.5,
            denoise: 1.0,
            mixer: busy_mixer(),
        };
        let frame = Frame::whole(w, h);
        let g = Coeffs::new(&p, &finish);
        let lut = decode_lut();
        let map = pop_map(w, h, &g, |i| g.front_srgb(&lut, &src[i * 4..i * 4 + 4])).expect("pop");
        let dn = Denoise::srgb(g.denoise);
        let (wu, hu) = (w as usize, h as usize);
        let cols = map.axis(wu, map.size.width);
        let rows = map.axis(hu, map.size.height);
        let mut shaded = vec![[0u16; 4]; wu * hu];
        for y in 0..hu {
            for x in 0..wu {
                let c = dn.at(|dx, dy| {
                    let i = clamped(x, dx, wu) + clamped(y, dy, hu) * wu;
                    [0, 1, 2].map(|k| lut[src[i * 4 + k] as usize])
                });
                let lin = mixer(g.grade_body(g.expose(c)), &g.mix);
                let lin = pop(lin, g.pop, map.bilinear(cols[x], rows[y]));
                shaded[y * wu + x] = Shaded::pack(lin);
            }
        }
        let s = Shaded {
            texels: &shaded,
            w: wu,
            h: hu,
        };
        let mut sequential = src.clone();
        for y in 0..hu {
            for x in 0..wu {
                let q = sharpen_at(&s, x, y, g.sharpen);
                let lin = vignette(q.map(srgb_to_linear), g.vignette, &frame, x, y);
                let i = (y * wu + x) * 4;
                sequential[i..i + 3].copy_from_slice(&lin.map(encode));
            }
        }
        let mut banded = src.clone();
        apply_still(&mut banded, w, h, &p, &finish, frame);
        assert_eq!(banded, sequential);
    }

    // ── The white-balance pick and the histogram ────────────────────────────

    /// A grey card shot under a cast: picking it gives the sliders that make
    /// it grey again under the sRGB law, and they do.
    #[test]
    fn picking_a_grey_card_neutralizes_it() {
        let (w, h) = (40u32, 30u32);
        for (r, g, b) in [(0.30f32, 0.25, 0.18), (0.12, 0.2, 0.3), (0.2, 0.25, 0.21)] {
            let px = [r, g, b].map(|v| (linear_to_srgb(v) * 255.0 + 0.5) as u8);
            let src = [px[0], px[1], px[2], 255].repeat((w * h) as usize);
            let (t, tint) =
                pick_white_balance(Source::Srgb(&src), w, h, 20, 15, 5).expect("a grey card");
            let p = GradeParams {
                temperature: t as f64,
                tint: tint as f64,
                ..params()
            };
            let lin = [0, 1, 2].map(|k| srgb_to_linear(px[k] as f32 / 255.0));
            let out = apply_linear(lin, &p);
            assert!(
                (out[0] - out[1]).abs() < 1e-4 && (out[1] - out[2]).abs() < 1e-4,
                "{r} {g} {b}: {t} {tint} → {out:?}"
            );
        }
        // Clipped, black, or off the picture: no answer.
        let white = [255u8, 250, 240, 255].repeat((w * h) as usize);
        assert_eq!(
            pick_white_balance(Source::Srgb(&white), w, h, 5, 5, 3),
            None
        );
        let black = [1u8, 1, 2, 255].repeat((w * h) as usize);
        assert_eq!(
            pick_white_balance(Source::Srgb(&black), w, h, 5, 5, 3),
            None
        );
        assert_eq!(
            pick_white_balance(Source::Srgb(&black), w, h, 50, 5, 3),
            None
        );
    }

    /// On a RAW the pick works in camera space, and the develop with the
    /// answer renders the patch grey.
    #[test]
    fn picking_on_a_raw_neutralizes_the_develop() {
        let mut raw = synthetic(40, 30, Orientation::Normal);
        let card = [0.15f32, 0.30, 0.20];
        for p in raw.cam.as_chunks_mut::<4>().0 {
            for k in 0..3 {
                p[k] = (card[k] * rawdev::CAM_ONE) as u16;
            }
        }
        let (t, tint) = pick_white_balance(Source::Raw(&raw), 0, 0, 20, 15, 4).expect("a card");
        let p = GradeParams {
            temperature: t as f64,
            tint: tint as f64,
            ..params()
        };
        let finish = Finish {
            sharpen: -1.0,
            denoise: -1.0,
            ..Finish::default()
        };
        let out = develop_still(&raw, &p, &finish, Frame::whole(40, 30));
        let c = px(&out, 40, 20, 15);
        assert!(
            (c[0] as i32 - c[1] as i32).abs() <= 1 && (c[1] as i32 - c[2] as i32).abs() <= 1,
            "{t} {tint}: {c:?}"
        );
    }

    fn histogram_of(rgba: &[u8], keep: impl Fn(usize) -> bool) -> [[u32; 256]; 4] {
        let mut out = [[0u32; 256]; 4];
        for (i, p) in rgba.as_chunks::<4>().0.iter().enumerate() {
            if !keep(i) {
                continue;
            }
            for k in 0..3 {
                out[k][p[k] as usize] += 1;
            }
            let y =
                (0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32 + 0.5) as usize;
            out[3][y.min(255)] += 1;
        }
        out
    }

    /// With the proxy as large as the picture and no stage the proxy skips,
    /// the histogram is the histogram of the bake's own bytes — whole, and
    /// inside a crop.
    #[test]
    fn a_full_size_histogram_is_the_bakes() {
        let (w, h) = (97u32, 61u32);
        let src = scene(w, h);
        let finish = Finish {
            vignette: -0.5,
            mixer: busy_mixer(),
            ..Finish::default()
        };
        let crop = Rect {
            x0: 10.0,
            y0: 5.0,
            x1: 60.0,
            y1: 50.0,
        };
        for frame in [
            Frame::whole(w, h),
            Frame::new(w, h, Orientation::Normal, Some(crop)),
        ] {
            let mut baked = src.clone();
            apply_still(&mut baked, w, h, &graded(), &finish, frame);
            let (x0, y0) = (
                (frame.cx - frame.hw) as usize,
                (frame.cy - frame.hh) as usize,
            );
            let (x1, y1) = (
                (frame.cx + frame.hw) as usize,
                (frame.cy + frame.hh) as usize,
            );
            let want = histogram_of(&baked, |i| {
                let (x, y) = (i % w as usize, i / w as usize);
                x >= x0 && x < x1 && y >= y0 && y < y1
            });
            let got = histogram(Source::Srgb(&src), w, h, (&graded(), &finish), &frame, 1000);
            assert_eq!(got.red, want[0]);
            assert_eq!(got.green, want[1]);
            assert_eq!(got.blue, want[2]);
            assert_eq!(got.luma, want[3]);
            assert_eq!(got.samples as usize, (x1 - x0) * (y1 - y0));
        }
    }

    /// A proxy is no more than `max_side` across, and the clip fractions
    /// count what they say.
    #[test]
    fn the_histogram_proxy_is_small_and_counts_clipping() {
        let (w, h) = (1200u32, 800u32);
        let mut src = gray(w, h, 128);
        for y in 0..h {
            for x in 0..w / 4 {
                let i = ((y * w + x) * 4) as usize;
                src[i..i + 3].copy_from_slice(&[255, 200, 100]);
            }
            for x in w / 4..w / 2 {
                let i = ((y * w + x) * 4) as usize;
                src[i..i + 3].copy_from_slice(&[0, 0, 0]);
            }
        }
        let hist = histogram(
            Source::Srgb(&src),
            w,
            h,
            (&params(), &Finish::default()),
            &Frame::whole(w, h),
            256,
        );
        assert!(hist.samples <= 256 * 256, "{}", hist.samples);
        assert!(
            (hist.clipped_high - 0.25).abs() < 0.01,
            "{}",
            hist.clipped_high
        );
        assert!(
            (hist.clipped_low - 0.25).abs() < 0.01,
            "{}",
            hist.clipped_low
        );
        assert_eq!(hist.red.iter().sum::<u32>(), hist.samples);
        assert_eq!(
            hist.green[128] + hist.green[200] + hist.green[0],
            hist.samples
        );
    }

    /// The histogram of a RAW, with pop on, is close to the bake's own —
    /// the proxy's pop map and the skipped detail stages move single
    /// pixels, not the shape.
    #[test]
    fn a_raw_histogram_is_close_to_the_bakes() {
        let raw = synthetic(640, 480, Orientation::Normal);
        let finish = Finish {
            pop: 0.6,
            vignette: -0.4,
            ..Finish::default()
        };
        let frame = Frame::whole(640, 480);
        let baked = develop_still(&raw, &graded(), &finish, frame);
        let want = histogram_of(&baked, |_| true);
        let got = histogram(Source::Raw(&raw), 0, 0, (&graded(), &finish), &frame, 160);
        let n = got.samples as f32;
        let total = (640 * 480) as f32;
        // Compare as cumulative distributions: the largest gap between them.
        let mut worst = 0f32;
        let (mut a, mut b) = (0f32, 0f32);
        for k in 0..256 {
            a += got.luma[k] as f32 / n;
            b += want[3][k] as f32 / total;
            worst = worst.max((a - b).abs());
        }
        assert!(worst < 0.03, "largest CDF gap {worst}");
    }

    // ── Calibrating the camera-like detail (`DLV_RAW_DIR`) ──────────────────

    /// The middle `w × h` of a RAW, as a RAW of its own.
    fn crop_raw(raw: &RawImage, x0: usize, y0: usize, w: usize, h: usize) -> RawImage {
        let full = raw.width as usize;
        let mut cam = Vec::with_capacity(w * h * 4);
        for y in y0..y0 + h {
            cam.extend_from_slice(&raw.cam[(y * full + x0) * 4..(y * full + x0 + w) * 4]);
        }
        RawImage {
            width: w as u32,
            height: h as u32,
            cam,
            wb_as_shot: raw.wb_as_shot,
            cam_to_srgb: raw.cam_to_srgb,
            orientation: raw.orientation,
            model: raw.model.clone(),
            iso: raw.iso,
            clip: raw.clip,
            noise: raw.noise,
            xyz_to_cam: raw.xyz_to_cam,
        }
    }

    /// A picture's sRGB luma and two colour differences, 0…255.
    fn planes(rgba: &[u8]) -> [Vec<f32>; 3] {
        let mut y = Vec::with_capacity(rgba.len() / 4);
        let mut cb = Vec::with_capacity(rgba.len() / 4);
        let mut cr = Vec::with_capacity(rgba.len() / 4);
        for p in rgba.as_chunks::<4>().0 {
            let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            y.push(l);
            cb.push(b - l);
            cr.push(r - l);
        }
        [y, cb, cr]
    }

    /// The RMS of `v` less its `k × k` box mean over the 16 × 16 block at
    /// `(bx, by)`, corrected (× √(k² / (k² − 1))) for the share of white
    /// noise the mean itself holds.
    fn block_hp(v: &[f32], w: usize, h: usize, bx: usize, by: usize, k: usize) -> f64 {
        let r = k / 2;
        let mut sum = 0f64;
        let mut n = 0f64;
        for y in (by * 16).max(r)..((by + 1) * 16).min(h - r) {
            for x in (bx * 16).max(r)..((bx + 1) * 16).min(w - r) {
                let mut m = 0f32;
                for dy in 0..k {
                    for dx in 0..k {
                        m += v[(y + dy - r) * w + x + dx - r];
                    }
                }
                let d = (v[y * w + x] - m / (k * k) as f32) as f64;
                sum += d * d;
                n += 1.0;
            }
        }
        (sum / n.max(1.0) * (k * k) as f64 / (k * k - 1) as f64).sqrt()
    }

    /// Per 16 × 16 block: its mean luma and how much structure it has (the
    /// spread of its 4 × 4 means).
    fn block_structure(y: &[f32], w: usize, h: usize) -> Vec<(usize, usize, f32, f32)> {
        let mut out = Vec::new();
        for by in 0..h / 16 {
            for bx in 0..w / 16 {
                let mut means = [0f32; 16];
                for (c, m) in means.iter_mut().enumerate() {
                    let (cx, cy) = (bx * 16 + (c % 4) * 4, by * 16 + (c / 4) * 4);
                    for yy in 0..4 {
                        for xx in 0..4 {
                            *m += y[(cy + yy) * w + cx + xx] / 16.0;
                        }
                    }
                }
                let mean = means.iter().sum::<f32>() / 16.0;
                let spread = (means.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / 16.0).sqrt();
                out.push((bx, by, mean, spread));
            }
        }
        out
    }

    fn median(mut v: Vec<f64>) -> f64 {
        v.sort_by(|a, b| a.total_cmp(b));
        v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
    }

    /// One file, cropped to its middle quarter, with the blocks the metrics
    /// read: the flattest sixth and the most structured twentieth of the
    /// mid-tone blocks of the develop with no detail at all. (Most of these
    /// frames are shot wide open, so a looser cut for texture is mostly
    /// out-of-focus blur, where the finest scale is noise and not detail.)
    struct DetailFile {
        name: String,
        raw: RawImage,
        jpeg: [Vec<f32>; 3],
        flat: Vec<(usize, usize)>,
        texture: Vec<(usize, usize)>,
    }

    fn load_detail_file(path: &std::path::Path) -> DetailFile {
        let full = rawdev::decode(path).expect("decode");
        let (fw, fh) = (full.width as usize, full.height as usize);
        let (w, h) = (fw / 2 / 16 * 16, fh / 2 / 16 * 16);
        let (x0, y0) = (fw / 4, fh / 4);
        let raw = crop_raw(&full, x0, y0, w, h);
        let jpeg = crate::raw::preview(path).expect("preview").jpeg;
        let img = image::load_from_memory(&jpeg).expect("jpeg").to_rgba8();
        assert_eq!((img.width() as usize, img.height() as usize), (fw, fh));
        let mut cut = Vec::with_capacity(w * h * 4);
        for y in y0..y0 + h {
            cut.extend_from_slice(&img.as_raw()[(y * fw + x0) * 4..(y * fw + x0 + w) * 4]);
        }
        let bare = develop_still(
            &raw,
            &params(),
            &detail(0.0, 0.0),
            Frame::whole(w as u32, h as u32),
        );
        let mut blocks: Vec<_> = block_structure(&planes(&bare)[0], w, h)
            .into_iter()
            .filter(|b| b.2 > 30.0 && b.2 < 225.0)
            .collect();
        blocks.sort_by(|a, b| a.3.total_cmp(&b.3));
        let n = blocks.len();
        DetailFile {
            name: path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("?")
                .to_string(),
            raw,
            jpeg: planes(&cut),
            flat: blocks[..n / 6].iter().map(|b| (b.0, b.1)).collect(),
            texture: blocks[n * 19 / 20..].iter().map(|b| (b.0, b.1)).collect(),
        }
    }

    /// A finish asking for these *amounts* of sharpen and denoise on a RAW:
    /// [`sharpen_amount`] and [`denoise_amount`] inverted.
    fn detail(sharpen: f32, denoise: f32) -> Finish {
        let s = if sharpen <= CAMERA_SHARPEN {
            sharpen / CAMERA_SHARPEN - 1.0
        } else {
            (sharpen - CAMERA_SHARPEN) / SHARPEN_SPAN
        };
        Finish {
            sharpen: s as f64,
            denoise: (denoise / CAMERA_DENOISE - 1.0) as f64,
            ..Finish::default()
        }
    }

    /// (flat luma noise, flat chroma noise, texture high-frequency RMS) of
    /// a develop, each as a ratio to the camera JPEG's on the same blocks:
    /// the median of the per-block ratios.
    fn detail_ratios(f: &DetailFile, rgba: &[u8]) -> [f64; 3] {
        let (w, h) = (f.raw.width as usize, f.raw.height as usize);
        let ours = planes(rgba);
        let ratio = |blocks: &[(usize, usize)], plane: usize, k: usize| {
            median(
                blocks
                    .iter()
                    .map(|&(bx, by)| {
                        block_hp(&ours[plane], w, h, bx, by, k)
                            / block_hp(&f.jpeg[plane], w, h, bx, by, k).max(1e-3)
                    })
                    .collect(),
            )
        };
        let chroma = (ratio(&f.flat, 1, 5) * ratio(&f.flat, 2, 5)).sqrt();
        [ratio(&f.flat, 0, 3), chroma, ratio(&f.texture, 0, 3)]
    }

    /// Calibrate [`CAMERA_DENOISE`], [`DENOISE_CHROMA_RANGE`] and
    /// [`CAMERA_SHARPEN`] against the camera's own JPEGs, at the same
    /// resolution, on the middle quarter of 16 files: flat-block luma and
    /// chroma noise, and textured-block high-frequency RMS, each as the
    /// geometric mean over files of the median per-block ratio to the JPEG.
    /// A ratio of 1 is "the same as the camera".
    ///
    /// `cargo test --release -p dlv-doc --lib fit_camera_detail -- --ignored --nocapture`
    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn fit_camera_detail() {
        let files: Vec<DetailFile> = rawdev::tests::chosen(16)
            .iter()
            .map(|p| load_detail_file(p))
            .collect();
        let gmean = |v: &[f64]| (v.iter().map(|x| x.ln()).sum::<f64>() / v.len() as f64).exp();
        let measure = |s: f32, d: f32| -> [f64; 3] {
            let per: Vec<[f64; 3]> = files
                .iter()
                .map(|f| {
                    let out = develop_still(
                        &f.raw,
                        &params(),
                        &detail(s, d),
                        Frame::whole(f.raw.width, f.raw.height),
                    );
                    detail_ratios(f, &out)
                })
                .collect();
            std::array::from_fn(|k| gmean(&per.iter().map(|r| r[k]).collect::<Vec<_>>()))
        };
        let list = |var: &str, default: &[f32]| -> Vec<f32> {
            std::env::var(var)
                .map(|g| g.split(',').filter_map(|v| v.parse().ok()).collect())
                .unwrap_or_else(|_| default.to_vec())
        };
        let sharpens = list("DLV_SHARPEN_GRID", &[0.0, 0.5, 1.0, 1.5, 2.0]);
        let denoises = list("DLV_DENOISE_GRID", &[0.0, 1.0, 2.0, 3.0]);
        for &d in &denoises {
            for &s in &sharpens {
                let [l, c, t] = measure(s, d);
                println!(
                    "sharpen {s:.2} denoise {d:.2}: flat luma noise ×{l:.3}, flat chroma noise ×{c:.3}, texture HF ×{t:.3}"
                );
            }
        }
        let at = |s: f32, d: f32| {
            for f in &files {
                let out = develop_still(
                    &f.raw,
                    &params(),
                    &detail(s, d),
                    Frame::whole(f.raw.width, f.raw.height),
                );
                let r = detail_ratios(f, &out);
                println!(
                    "  {} (sharpen {s} denoise {d}): luma ×{:.3} chroma ×{:.3} HF ×{:.3} ({} flat, {} textured blocks)",
                    f.name,
                    r[0],
                    r[1],
                    r[2],
                    f.flat.len(),
                    f.texture.len()
                );
            }
        };
        if std::env::var_os("DLV_DETAIL_PER_FILE").is_some() {
            at(0.0, 0.0);
            at(CAMERA_SHARPEN, CAMERA_DENOISE);
        }
    }

    /// The histogram's cost on a real 18 MP RAW at a 512 proxy, with the
    /// busiest look (pop on, so its map is built too).
    /// `cargo test --release -p dlv-doc --lib histogram_timing -- --ignored --nocapture`
    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn histogram_timing() {
        let path = &rawdev::tests::chosen(1)[0];
        let raw = rawdev::decode(path).expect("decode");
        let frame = Frame::whole(raw.width, raw.height);
        for (label, finish) in [
            ("plain", Finish::default()),
            (
                "mixer",
                Finish {
                    mixer: busy_mixer(),
                    ..Finish::default()
                },
            ),
            (
                "pop",
                Finish {
                    pop: 0.5,
                    ..Finish::default()
                },
            ),
            (
                "pop, vignette, mixer",
                Finish {
                    pop: 0.5,
                    vignette: -0.3,
                    mixer: busy_mixer(),
                    ..Finish::default()
                },
            ),
        ] {
            let mut times = Vec::new();
            for _ in 0..9 {
                let t = std::time::Instant::now();
                let h = histogram(Source::Raw(&raw), 0, 0, (&graded(), &finish), &frame, 512);
                times.push(t.elapsed());
                assert!(h.samples > 0);
            }
            times.sort();
            println!(
                "{}×{} RAW, {label}: histogram at 512 in {:?} (median of 9; fastest {:?})",
                raw.width, raw.height, times[4], times[0]
            );
        }
    }

    /// The bake's cost on a real 18 MP RAW: neutral with the detail off,
    /// neutral at its defaults, and with pop.
    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn bake_timing() {
        let path = &rawdev::tests::chosen(1)[0];
        let raw = rawdev::decode(path).expect("decode");
        let frame = Frame::whole(raw.width, raw.height);
        let off = Finish {
            sharpen: -1.0,
            denoise: -1.0,
            ..Finish::default()
        };
        for (label, finish) in [
            ("neutral, detail off", off),
            ("neutral (camera-like detail)", Finish::default()),
            (
                "camera-like denoise alone",
                Finish {
                    sharpen: -1.0,
                    ..Finish::default()
                },
            ),
            (
                "camera-like sharpen alone",
                Finish {
                    denoise: -1.0,
                    ..Finish::default()
                },
            ),
            ("pop 0.5, detail off", Finish { pop: 0.5, ..off }),
            (
                "pop 0.5 (camera-like detail)",
                Finish {
                    pop: 0.5,
                    ..Finish::default()
                },
            ),
            (
                "mixer, detail off",
                Finish {
                    mixer: busy_mixer(),
                    ..off
                },
            ),
        ] {
            let mut times = Vec::new();
            for _ in 0..5 {
                let t = std::time::Instant::now();
                let _ = develop_still(&raw, &params(), &finish, frame);
                times.push(t.elapsed());
            }
            times.sort();
            println!(
                "{}×{}: {label}: {:?} (median of 5)",
                raw.width, raw.height, times[2]
            );
        }
    }

    #[test]
    fn the_map_is_small_and_samples_the_whole_picture() {
        let m = MapSize::of(1200, 800);
        assert_eq!(
            m,
            MapSize {
                width: 512,
                height: 341,
                taps: 3
            }
        );
        // Small pictures are their own map.
        assert_eq!(
            MapSize::of(300, 200),
            MapSize {
                width: 300,
                height: 200,
                taps: 1
            }
        );
        // The first sample is near the first column and the last near the last.
        assert_eq!(m.source_index(0, 0, 1200, 512), 0);
        assert_eq!(m.source_index(511, 2, 1200, 512), 1199);
        let wts = m.blur_weights();
        let total = wts[0] + 2.0 * wts[1..].iter().sum::<f32>();
        assert!((total - 1.0).abs() < 1e-5, "{total}");
        assert_eq!(wts.len(), 17);
    }

    /// What the bands are *for*, on a 50 MP photograph — the size §4.5's save
    /// path actually meets. Ignored: it is a stopwatch, not an assertion.
    /// `cargo test -p dlv-doc -- --ignored --nocapture grade_speedup`
    #[test]
    #[ignore]
    fn grade_speedup() {
        let mut p = params();
        p.exposure = 0.7;
        p.saturation = 1.4;
        p.vibrance = 0.45;
        let g = Coeffs::new(&p, &Finish::default());
        let lut = decode_lut();
        let mut rgba = vec![137u8; 50_000_000 * 4];

        let t = std::time::Instant::now();
        for px in rgba.as_chunks_mut::<4>().0 {
            let out = g.grade_body(g.front_srgb(&lut, px));
            px[0] = encode(out[0]);
            px[1] = encode(out[1]);
            px[2] = encode(out[2]);
        }
        let sequential = t.elapsed();

        let t = std::time::Instant::now();
        apply(&mut rgba, &p);
        let parallel = t.elapsed();
        println!(
            "50 MP grade: {sequential:?} sequential, {parallel:?} banded — {:.2}x",
            sequential.as_secs_f64() / parallel.as_secs_f64()
        );
    }

    #[test]
    fn srgb_transfer_round_trips() {
        for i in 0..=100 {
            let v = i as f32 / 100.0;
            assert!((linear_to_srgb(srgb_to_linear(v)) - v).abs() < 1e-5);
        }
    }
}
