//! Developing a camera RAW: the demosaic, the colour matrix, and the
//! per-pixel front end that takes a sensor value to display-referred linear
//! light.
//!
//! [`crate::cr2`] reads the sensor; this module turns it into a picture, in
//! three steps that are deliberately kept apart:
//!
//! 1. **[`decode`]** — black-subtract and white-normalize the mosaic, then
//!    demosaic it into *camera* RGB ([`RawImage::cam`]), and rebuild what the
//!    sensor clipped ([`reconstruct`]). No white balance and no matrix: this
//!    is the expensive step, done once per file, and everything a slider
//!    changes happens after it.
//! 2. **[`develop_front`]** — per pixel, white balance, matrix to linear
//!    sRGB, the highlight desaturation and recovery, exposure, tone. This is
//!    the function the GPU will run on every frame, so it is written the way a
//!    shader is: `f32`, closed form, no table, one `min`/`max` where a branch
//!    would be. Its numbers are a [`Develop`], worked out once per picture.
//! 3. The rest of the grade (contrast, saturation, …) is [`crate::grade`]'s,
//!    applied after the front end in display-referred linear light exactly as
//!    it is to a JPEG.
//!
//! **The demosaic is Malvar–He–Cutler** (2004, "High-quality linear
//! interpolation for demosaicing of Bayer-patterned color images"): five-by-
//! five linear kernels that add a fraction of the local Laplacian of the
//! channel that *is* present to the bilinear estimate of the one that is not.
//! It costs a little more than bilinear and removes most of bilinear's
//! zippering on edges, with none of the adaptive methods' per-pixel decisions
//! — every output pixel is a fixed weighted sum, which is what lets it run in
//! independent row bands. The picture's edges are mirrored two photosites out
//! about the edge photosite itself (`-1 → 1`, `-2 → 2`), which keeps every
//! mirrored photosite the colour it would have been.
//!
//! **The colour** is dcraw's: Adobe's XYZ → camera matrix for the body
//! ([`crate::cr2::BODIES`]), multiplied by the sRGB primaries, each row scaled
//! to sum to one, and inverted ([`cam_to_srgb`]). The row scaling is what makes
//! a white-balanced neutral land on neutral: camera (1, 1, 1) after white
//! balance is sRGB (1, 1, 1).
//!
//! **The tone curve** is a fitted one ([`tone`]): fitted, over a set of real
//! files, to the luma of the camera's own JPEG, with a shoulder above 0.75
//! encoded that rolls the light up to 1.8 times the reference white off into
//! display white rather than meeting it at a step. It is what makes a neutral
//! develop look like the picture the camera showed rather than like linear
//! data, which is darker and flatter than anyone expects.
//!
//! **Highlights.** Canon's `SpecularWhiteLevel` is not where the 60D's sensor
//! saturates: every file with blown areas piles its brightest photosites up at
//! 15197–15198 counts, about 0.15 EV above the stated 13926. The *reference
//! white* — what [`tone`]'s constants were fitted to put on display white — is
//! still the stated level, and [`RawImage::cam`] keeps that at
//! [`CAM_ONE`]; the 0.15 EV above it, and whatever [`reconstruct`] rebuilds
//! past the clip, are stored above it, up to [`CAM_MAX`]. [`sensor_clip`]
//! finds the real clip in the file's own histogram.

use std::path::Path;

use crate::cr2::{self, Area};
use crate::still::Orientation;
use crate::Result;

/// The [`RawImage::cam`] sample that is the reference white, 1.0: the level
/// the maker note calls white (`SpecularWhiteLevel`), which is what the tone
/// curve's constants were fitted against. A sample over this is light the
/// sensor recorded above that level, or that [`reconstruct`] rebuilt past the
/// clip. The GPU divides by this same number.
pub const CAM_ONE: f32 = 16384.0;

/// The brightest a [`RawImage::cam`] sample can say: 65535 / [`CAM_ONE`],
/// two stops over the reference white.
pub const CAM_MAX: f32 = 65535.0 / CAM_ONE;

/// A developed-but-not-graded RAW: demosaiced camera RGB and what is needed to
/// take it the rest of the way.
pub struct RawImage {
    /// The picture's size — the sensor's active area, after demosaic.
    pub width: u32,
    pub height: u32,
    /// Demosaiced **camera-space** linear RGB, RGBA `u16` (alpha 65535),
    /// tightly packed. 0 is the black level and [`CAM_ONE`] the reference
    /// white: `(raw − black) / (white − black) · CAM_ONE`. Samples the sensor
    /// clipped have been rebuilt by [`reconstruct`], so values above
    /// `clip · CAM_ONE` are estimates, never measurements. Not white
    /// balanced, not colour-matrixed.
    pub cam: Vec<u16>,
    /// As-shot multipliers for R, G, B, scaled so G = 1.
    pub wb_as_shot: [f32; 3],
    /// White-balanced camera RGB → linear sRGB (D65), rows normalized so
    /// camera white (1, 1, 1) maps to (1, 1, 1).
    pub cam_to_srgb: [[f32; 3]; 3],
    pub orientation: Orientation,
    /// The camera's own model string.
    pub model: String,
    /// The EXIF ISO speed, or 0 where the file does not state one.
    pub iso: u32,
    /// Where each camera channel (R, G, B) really clips, in reference-white
    /// units — [`sensor_clip`]'s answer; 1.0 where nothing in the file clipped
    /// and the maker note's level is all there is to go on.
    pub clip: [f32; 3],
    /// The noise model the denoise works from, `[a, b]`: the variance of the
    /// denoise's luminance proxy at level `L` (reference units) is
    /// `a · L + b` — shot noise and read noise. See [`noise_model`].
    pub noise: [f32; 2],
    /// The body's Adobe XYZ → camera matrix (× 10000, rows R G B), which
    /// [`kelvin`] needs to say what light a white balance is neutral for.
    pub xyz_to_cam: [i16; 9],
}

impl RawImage {
    /// The camera-space value each channel has at the brightest neutral this
    /// picture can hold: the as-shot neutral (`1 / wb_as_shot`), scaled until
    /// its *lowest* channel, relative to that channel's clip, reaches the
    /// clip. It is what [`reconstruct`] puts where every channel clipped, and
    /// what [`develop_front`] measures a pixel's nearness to the top against.
    pub fn ceiling(&self) -> [f32; 3] {
        ceiling(self.clip, self.wb_as_shot)
    }
}

/// [`RawImage::ceiling`] from its two inputs: `n = 1 / as_shot`,
/// `s = max_c(clip_c / n_c)`, ceiling `= s · n`.
pub fn ceiling(clip: [f32; 3], as_shot: [f32; 3]) -> [f32; 3] {
    let n = as_shot.map(|v| 1.0 / v.max(1e-6));
    let s = (0..3).map(|c| clip[c] / n[c]).fold(0.0f32, f32::max);
    n.map(|v| v * s)
}

/// The `Debug` of a sixty-megabyte buffer is its size.
impl std::fmt::Debug for RawImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("cam", &format_args!("{} samples", self.cam.len()))
            .field("wb_as_shot", &self.wb_as_shot)
            .field("cam_to_srgb", &self.cam_to_srgb)
            .field("orientation", &self.orientation)
            .field("model", &self.model)
            .field("iso", &self.iso)
            .field("clip", &self.clip)
            .field("noise", &self.noise)
            .finish()
    }
}

/// Decode and demosaic the RAW at `path`.
///
/// Only Canon CR2 is developed. Everything else — other makers, CR3, sRAW, a
/// body with no colour matrix here — is a [`crate::DocError::Refused`] with a
/// sentence saying so, and the caller keeps showing the embedded preview.
pub fn decode(path: &Path) -> Result<RawImage> {
    decode_cancellable(path, &|| false)
}

/// [`decode`], asking `cancelled` between its stages — once the file is
/// read, once the lossless JPEG is decoded and once the demosaic is done —
/// and stopping with [`crate::DocError::Cancelled`] at the first that says
/// yes. It is what edit mode's develop runs, so that a develop for a file the
/// viewer has already left stops within a stage instead of finishing a
/// picture nobody will look at.
pub fn decode_cancellable(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<RawImage> {
    let raw = cr2::read_cancellable(path, cancelled)?;
    let (clip, cam) = demosaiced(&raw);
    if cancelled() {
        return Err(crate::DocError::Cancelled);
    }
    Ok(finished(raw, clip, cam))
}

/// [`decode`]'s work on a CR2 already read: the clip, the demosaic, the
/// reconstruction and the noise model.
pub fn from_cr2(raw: cr2::Cr2) -> RawImage {
    let (clip, cam) = demosaiced(&raw);
    finished(raw, clip, cam)
}

/// The first half of [`from_cr2`], the long one: where the sensor clips, and
/// the mosaic demosaiced into camera RGB.
fn demosaiced(raw: &cr2::Cr2) -> ([f32; 3], Vec<u16>) {
    let clip = sensor_clip(
        &raw.raw,
        raw.raw_width as usize,
        raw.active,
        raw.cfa,
        raw.black,
        raw.white,
    );
    let cam = demosaic(
        &raw.raw,
        raw.raw_width as usize,
        raw.active,
        raw.cfa,
        raw.black,
        raw.white,
    );
    (clip, cam)
}

/// The second half: what the sensor clipped rebuilt, the noise model, and
/// the picture put together.
fn finished(raw: cr2::Cr2, clip: [f32; 3], mut cam: Vec<u16>) -> RawImage {
    let (w, h) = (raw.active.width as usize, raw.active.height as usize);
    reconstruct(&mut cam, w, h, clip, raw.wb_as_shot);
    let iso = raw.iso.unwrap_or(0);
    let noise = noise_model(iso, raw.black_sigma, raw.black, raw.white);
    RawImage {
        width: raw.active.width,
        height: raw.active.height,
        cam,
        wb_as_shot: raw.wb_as_shot,
        cam_to_srgb: cam_to_srgb(&raw.body.xyz_to_cam),
        orientation: raw.orientation,
        model: raw.model,
        iso,
        clip,
        noise,
        xyz_to_cam: raw.body.xyz_to_cam,
    }
}

// ── Colour ──────────────────────────────────────────────────────────────────

/// Linear sRGB (D65) → XYZ, the numbers dcraw's `xyz_rgb` uses.
const SRGB_TO_XYZ: [[f64; 3]; 3] = [
    [0.412453, 0.357580, 0.180423],
    [0.212671, 0.715160, 0.072169],
    [0.019334, 0.119193, 0.950227],
];

/// White-balanced camera RGB → linear sRGB, from a body's Adobe XYZ → camera
/// matrix (× 10000), the way dcraw's `cam_xyz_coeff` builds it: camera ←
/// sRGB is `xyz_to_cam · SRGB_TO_XYZ`; each of its rows is divided by the
/// row's sum, so that sRGB white (1, 1, 1) reads as camera (1, 1, 1) once
/// white balanced; and the inverse of that is the answer.
pub fn cam_to_srgb(xyz_to_cam: &[i16; 9]) -> [[f32; 3]; 3] {
    let mut cam_rgb = [[0.0f64; 3]; 3];
    for (i, row) in cam_rgb.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..3)
                .map(|k| xyz_to_cam[i * 3 + k] as f64 / 10000.0 * SRGB_TO_XYZ[k][j])
                .sum();
        }
        let sum: f64 = row.iter().sum();
        for v in row.iter_mut() {
            *v /= sum;
        }
    }
    let inv = invert3(&cam_rgb);
    inv.map(|r| r.map(|v| v as f32))
}

/// A 3 × 3 inverse by cofactors. The matrices it sees are well conditioned —
/// a camera's response to the sRGB primaries — so nothing cleverer is needed.
fn invert3(m: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let c = |r: usize, k: usize| {
        let (r1, r2) = ((r + 1) % 3, (r + 2) % 3);
        let (k1, k2) = ((k + 1) % 3, (k + 2) % 3);
        m[r1][k1] * m[r2][k2] - m[r1][k2] * m[r2][k1]
    };
    let det = m[0][0] * c(0, 0) + m[0][1] * c(0, 1) + m[0][2] * c(0, 2);
    let mut out = [[0.0; 3]; 3];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            // The inverse is the transposed cofactor matrix over the determinant.
            *v = c(j, i) / det;
        }
    }
    out
}

// ── The front end ───────────────────────────────────────────────────────────

/// The scale from linear sRGB to the tone curve's input, at exposure 0. Fitted
/// (see [`tone`]); it is also the input at which the fitted curve, without
/// its shoulder, would reach display white — the reference white at
/// exposure 0.
pub const BASE_GAIN: f32 = 2.067;
/// The tone curve's contrast exponent, constrained to 1…2 when fitted.
pub const TONE_C: f32 = 1.525;
/// The tone curve's half-point: the input at which the unscaled curve is ½.
pub const TONE_K: f32 = 0.504;
/// `TONE_K ^ TONE_C`, and the scale that puts `tone(BASE_GAIN)` on 1. Both
/// follow from the three constants above and are written out because a
/// shader wants them as literals; a test pins them to the constants.
pub const TONE_KC: f32 = 0.351_727_7;
pub const TONE_W: f32 = 1.116_228_4;

/// Where [`tone`] leaves the fitted curve for its shoulder, in the curve's
/// input units (scene × [`BASE_GAIN`]): the input at which the fitted curve
/// reaches 0.75 sRGB-encoded, 0.224 of the reference white. Below it the
/// curve is the fitted one, untouched.
pub const TONE_KNEE: f32 = 0.463_509;
/// The fitted curve's value at [`TONE_KNEE`]…
pub const TONE_KNEE_Y: f32 = 0.522_521_6;
/// …and its slope there, which the shoulder starts with.
pub const TONE_KNEE_D: f32 = 0.914_397_2;
/// The shoulder's reach above [`TONE_KNEE_Y`]: it heads for
/// `TONE_KNEE_Y + TONE_SHOULDER`, a little over 1, and so meets 1 at
/// [`TONE_WHITE`] already all but flat.
pub const TONE_SHOULDER: f32 = 0.568_643_7;
/// The input at which the shoulder reaches display white: 1.8 times the
/// reference white at exposure 0 ([`SCENE_WHITE`]). Follows from the four
/// constants above; a test pins it to them.
pub const TONE_WHITE: f32 = 3.720_6;
/// [`TONE_WHITE`] in scene units, reference white 1.0: the brightest light
/// [`tone`] still tells apart from the light above it, and where the
/// highlight recovery puts the brightest the file holds at `highlights = −1`.
pub const SCENE_WHITE: f32 = 1.8;

/// The tone curve: the fitted `W · x^C / (x^C + K^C)` up to [`TONE_KNEE`],
/// and above it a shoulder that rolls off into white, clamped to 0…1.
///
/// The fitted part is a Hill function — a smooth S in log exposure with a
/// toe set by `C` and a shoulder at `K` — scaled by `W` so that `x =
/// BASE_GAIN`, the reference white at exposure 0, would be exactly 1. Its own
/// shoulder reaches white there still climbing steeply, which draws the edge
/// of a blown area as a step; so from the knee up the curve is instead
///
/// `KNEE_Y + D·u / (1 + D·u / SHOULDER)`, `u = x − KNEE`
///
/// — a hyperbola with the fitted curve's value and slope at the knee (`D`),
/// so the join has no corner, that heads for `KNEE_Y + SHOULDER` (1.09) and
/// is clamped at 1, which it reaches at [`TONE_WHITE`], 1.8 times the
/// reference white, with a fortieth of its slope at the knee. The reference
/// white itself lands at 247 of 255 rather than on 255, and the light the
/// sensor clipped (the as-shot ceiling is 2.0–2.6 times the reference) is
/// white at exposure 0 and comes back into range on the curve's flat top when
/// exposure or the highlight recovery pull it down.
///
/// The fitted constants come from the camera's own JPEGs: over a set of
/// varied CR2s, each developed at neutral settings, sRGB-encoded and
/// box-downsampled alongside its embedded JPEG, minimizing the mean absolute
/// difference of the two pictures' sRGB luma (`tests::fit_the_tone_curve`).
/// On sixteen EOS 60D frames that difference is 6.5 steps of 255 on average,
/// and nearly all of what is left is per picture — the camera brightening a
/// dim frame or holding back a bright one — which no single curve can follow.
/// The same fit found no base saturation worth adding: the camera's chroma is
/// matched best at exactly 1. The shoulder costs the fit 0.04 of a step on
/// average over sixteen backlit frames (5.30 → 5.34), all of it in the
/// brightest cells, where the camera's JPEG clips harder.
#[inline]
pub fn tone(x: f32) -> f32 {
    if x > TONE_KNEE {
        let u = x - TONE_KNEE;
        return (TONE_KNEE_Y + TONE_KNEE_D * u / (1.0 + TONE_KNEE_D * u / TONE_SHOULDER)).min(1.0);
    }
    let xc = x.powf(TONE_C);
    (TONE_W * xc / (xc + TONE_KC)).clamp(0.0, 1.0)
}

/// The tone curve for any constants — what the fit searches over.
#[cfg(test)]
fn tone_with(x: f32, c: f32, k: f32, gain: f32) -> f32 {
    let kc = k.powf(c);
    let w = (gain.powf(c) + kc) / gain.powf(c);
    let xc = x.powf(c);
    (w * xc / (xc + kc)).clamp(0.0, 1.0)
}

/// The white balance [`front`] takes, from the as-shot multipliers and the two
/// sliders, each −3…+3 (clamped there, which also keeps every multiplier
/// positive):
///
/// `as_shot · (1 + 0.25·temperature, 1 − 0.10·tint, 1 − 0.25·temperature)`,
/// then divided by its smallest component so the smallest multiplier is 1.
///
/// The division is what makes the clip in [`front`] honest: with the smallest
/// multiplier at 1, every channel reaches 1.0 at or before its own sensor
/// white, so a blown highlight clips to (1, 1, 1) — neutral — instead of to
/// whatever tint the multipliers give a sensor-white pixel.
pub fn white_balance(as_shot: [f32; 3], temperature: f32, tint: f32) -> [f32; 3] {
    let t = temperature.clamp(-3.0, 3.0);
    let g = tint.clamp(-3.0, 3.0);
    let wb = [
        as_shot[0] * (1.0 + 0.25 * t),
        as_shot[1] * (1.0 - 0.10 * g),
        as_shot[2] * (1.0 - 0.25 * t),
    ];
    let m = wb[0].min(wb[1]).min(wb[2]);
    [wb[0] / m, wb[1] / m, wb[2] / m]
}

/// One pixel through the front end **as it was fitted**: camera RGB (0…1,
/// [`RawImage::cam`] over [`CAM_ONE`]) to display-referred linear RGB, 0…1,
/// with every white-balanced channel clipped at the reference white.
///
/// `wb` is [`white_balance`]'s, already normalized; `m` is
/// [`RawImage::cam_to_srgb`]. In order: white balance and clip at reference
/// white, matrix to linear sRGB and drop the negatives the matrix makes of
/// saturated colours, exposure (`2^exposure · BASE_GAIN`), and [`tone`] per
/// channel.
///
/// The develop itself is [`develop_front`], which keeps what is above the
/// reference white; on a pixel no channel of which reaches it the two are the
/// same arithmetic. This one stays because it is what the tone fit and the
/// LibRaw comparison measure.
#[inline]
pub fn front(cam: [f32; 3], wb: [f32; 3], m: &[[f32; 3]; 3], exposure: f32) -> [f32; 3] {
    front_gain(cam, wb, m, gain(exposure))
}

/// The scale [`front`] puts linear sRGB through before [`tone`]:
/// `2^exposure · BASE_GAIN`. Its own function because the GPU is handed this
/// number rather than the exposure, and the two sides must compute it once
/// and the same way.
#[inline]
pub fn gain(exposure: f32) -> f32 {
    exposure.exp2() * BASE_GAIN
}

/// [`front`] with its gain already computed, for the loops that run it over a
/// whole picture.
#[inline(always)]
pub fn front_gain(cam: [f32; 3], wb: [f32; 3], m: &[[f32; 3]; 3], gain: f32) -> [f32; 3] {
    let lin = linear_srgb(cam, wb, m);
    [
        tone(lin[0] * gain),
        tone(lin[1] * gain),
        tone(lin[2] * gain),
    ]
}

/// The linear half of the fitted front end: white balance, clip at reference
/// white, and the matrix. What a LibRaw linear develop with the same white
/// balance and white level should reproduce.
#[inline(always)]
pub fn linear_srgb(cam: [f32; 3], wb: [f32; 3], m: &[[f32; 3]; 3]) -> [f32; 3] {
    let c = [
        (cam[0] * wb[0]).min(1.0),
        (cam[1] * wb[1]).min(1.0),
        (cam[2] * wb[2]).min(1.0),
    ];
    let row = |r: &[f32; 3]| (r[0] * c[0] + r[1] * c[1] + r[2] * c[2]).max(0.0);
    [row(&m[0]), row(&m[1]), row(&m[2])]
}

// ── The develop's front end ─────────────────────────────────────────────────

/// Where highlight recovery starts compressing, in exposed linear sRGB
/// (reference white is 1.0). Below this, recovery never touches a pixel.
pub const RECOVERY_KNEE: f32 = 0.5;

/// How far the sliders must pull a bright pixel down — its luminance after
/// exposure and recovery over its luminance at neutral — before the
/// desaturation toward the ceiling lets go of what was measured entirely. At
/// 1 (nothing pulled down) it holds as it always has; see [`develop_front`].
pub const REVEAL_FULL: f32 = 0.5;

/// The nearness to the ceiling from which light counts as clipped and is
/// brought up, by 1 ([`develop_front`]), to at least [`SCENE_WHITE`] before
/// exposure. A pixel's nearness is its binding channel's — the one the
/// ceiling holds at its clip — over that clip, so 1 is that channel clipped,
/// and nothing the sensor measured whole is past it.
pub const CLIPPED_FROM: f32 = 0.95;

/// Everything [`develop_front`] needs, worked out once per picture from the
/// file and the four sliders that reach into the front end. These are the RAW
/// front end's uniforms, as the shader is handed them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Develop {
    /// [`white_balance`]'s multipliers.
    pub wb: [f32; 3],
    /// [`RawImage::cam_to_srgb`].
    pub m: [[f32; 3]; 3],
    /// `2^exposure`.
    pub exposure: f32,
    /// `1 / ceiling` per channel ([`RawImage::ceiling`]).
    pub inv_ceiling: [f32; 3],
    /// The nearness to the ceiling at which the desaturation starts:
    /// the reference white's own nearness at the as-shot balance,
    /// `min(as_shot) / max_c(clip_c · as_shot_c)`. No pixel whose
    /// white-balanced channels are all under the reference white at the
    /// as-shot balance is nearer than this, so none of them is touched.
    pub desat_from: f32,
    /// How much of the recovery curve to use: `max(−highlights, 0)`.
    pub recover: f32,
    /// `1 / d`, the recovery curve's reciprocal reach (see
    /// [`develop_front`]); 0 when there is nothing above white to recover.
    pub recover_inv_reach: f32,
}

/// The numbers [`develop_front`] runs on for `raw` at these slider values
/// (temperature and tint −3…+3, exposure in stops, highlights −1…+1 — only
/// its negative half reaches the front end).
///
/// The recovery reach `d` is chosen so that the brightest the reconstruction
/// makes of a blown area — the ceiling, desaturated, lifted by
/// [`FILL_LIFT`], and no dimmer than [`SCENE_WHITE`] — lands exactly on
/// [`SCENE_WHITE`], where the tone curve reaches display white, at
/// `highlights = −1`: with `k` = [`RECOVERY_KNEE`], `W` = [`SCENE_WHITE`] and
/// `L` that lifted ceiling's luminance at this white balance and exposure,
/// `d = (W − k)(L − k) / (L − W)`. Everything the file holds then sits under
/// white, on the tone curve's shoulder.
pub fn develop_params(
    raw: &RawImage,
    temperature: f32,
    tint: f32,
    exposure: f32,
    highlights: f32,
) -> Develop {
    develop_params_for(
        raw.wb_as_shot,
        raw.clip,
        raw.cam_to_srgb,
        temperature,
        tint,
        exposure,
        highlights,
    )
}

/// [`develop_params`] from the three facts about the file it uses.
pub fn develop_params_for(
    as_shot: [f32; 3],
    clip: [f32; 3],
    m: [[f32; 3]; 3],
    temperature: f32,
    tint: f32,
    exposure: f32,
    highlights: f32,
) -> Develop {
    let wb = white_balance(as_shot, temperature, tint);
    let top = ceiling(clip, as_shot);
    let lowest = as_shot.iter().cloned().fold(f32::MAX, f32::min);
    let s = (0..3).map(|c| clip[c] * as_shot[c]).fold(0.0f32, f32::max);
    let e = exposure.exp2();
    let x = [top[0] * wb[0], top[1] * wb[1], top[2] * wb[2]];
    let lin = m.map(|r| r[0] * x[0] + r[1] * x[1] + r[2] * x[2]);
    let le0 = lin[0] * LUMA[0] + lin[1] * LUMA[1] + lin[2] * LUMA[2];
    let le = (le0 * (1.0 + FILL_LIFT)).max(SCENE_WHITE) * e;
    let k = RECOVERY_KNEE;
    let white = SCENE_WHITE;
    let inv_reach = if le > white + 1e-4 {
        (le - white) / ((white - k) * (le - k))
    } else {
        0.0
    };
    Develop {
        wb,
        m,
        exposure: e,
        inv_ceiling: top.map(|v| 1.0 / v.max(1e-6)),
        desat_from: (lowest / s.max(1e-6)).min(0.999),
        recover: (-highlights).clamp(0.0, 1.0),
        recover_inv_reach: inv_reach,
    }
}

/// Rec. 709 luma weights, as `grade` has them.
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// How much of a [`RawImage::cam`] pixel's colour [`reconstruct`] made up
/// rather than measured, 0…1, from the alpha sample it keeps it in: 0 for
/// anything the sensor measured (alpha 65535, as the demosaic leaves it).
#[inline(always)]
pub fn invented(alpha: u16) -> f32 {
    1.0 - alpha as f32 * (1.0 / 65535.0)
}

/// One pixel through the develop's front end: camera RGB in reference-white
/// units ([`RawImage::cam`] over [`CAM_ONE`], so up to [`CAM_MAX`]), and how
/// much of its colour was invented ([`invented`] of its alpha), to
/// display-referred linear RGB, 0…1. For WGSL, statement by statement:
///
/// ```text
/// x    = cam * wb                                  // white balance, no clip
/// lin  = m * x                                     // to linear sRGB
/// t    = max3(cam * inv_ceiling)                   // nearness to the top, camera space
/// if t > desat_from:
///   y  = dot(lin, LUMA)
///   q  = recovered(max(y * exposure, 0)) / y       // how far the sliders pull it down
///   r  = smoothstep(REVEAL_FULL, 1, q)             // 1 when they do not
///   s  = smoothstep(desat_from, 1, t) * mix(invented, 1, r)
///   lin = mix(lin, vec3(y), s)                     // desaturate toward the top
///   f  = SCENE_WHITE * smoothstep(CLIPPED_FROM, 1, t)
///   lin = select(lin, lin * f / y, 0 < y < f)      // clipped light is white
/// e    = max(lin * exposure, 0)
/// e    = recovered(e)                              // per channel
/// out  = tone(e * BASE_GAIN)                       // per channel
/// ```
///
/// with `recovered(v) = v > k ? mix(v, k + (v − k) / (1 + (v − k) ·
/// inv_reach), recover) : v` and `k` = [`RECOVERY_KNEE`]; with `y` at or
/// under 0, `q` is 1. Nothing clips before the tone curve, so light above the
/// reference white survives as far as the shoulder — which a negative
/// exposure or the recovery bring back into range.
///
/// **The desaturation** is measured in camera space, against the ceiling, so
/// it does not depend on the white balance. Its job is at the top of the
/// range: where the light outran the sensor, whatever temperature and tint
/// then do to what was rebuilt there, its nearness to the ceiling is the
/// same, and at neutral settings it is drawn to the same white, never to
/// magenta or cyan. When exposure or the recovery pull a pixel down, though,
/// its colour is in range again and the desaturation lets go — by `r`, which
/// is exactly 1 when nothing is pulled down — of everything but what
/// [`reconstruct`] invented: a measured pixel shows its own colour, a blown
/// area the colour diffused in from its edge, and the deep middle of one,
/// whose colour is the as-shot neutral and nothing more, stays as grey as it
/// always was at every white balance.
///
/// **Clipped light is white** at exposure 0. A pixel whose binding channel
/// reached its clip is light the sensor could not measure, and however the
/// white balance weighs its channels it is brought up to at least
/// [`SCENE_WHITE`], where the tone curve is white. At the as-shot balance
/// the ceiling is 2.0–2.6 times the reference and this does nothing; it is
/// for the far corners of the temperature and tint sliders, where the
/// multipliers leave the ceiling as dim as 1.4 times the reference and a
/// blown sky's blue edge dimmer still — grey under the shoulder without it.
///
/// On a pixel whose white-balanced channels are all below the reference
/// white at the as-shot balance, with exposure 0 and recovery 0, every step
/// but the matrix and the tone is the identity, bit for bit — and those two
/// are [`front`]'s own statements, so the two agree exactly there. At
/// exposure 0 and recovery 0, `r` is 1 bit for bit and the desaturation is
/// the one this front end always had.
#[inline(always)]
pub fn develop_front(cam: [f32; 3], invented: f32, p: &Develop) -> [f32; 3] {
    let x = [cam[0] * p.wb[0], cam[1] * p.wb[1], cam[2] * p.wb[2]];
    let row = |r: &[f32; 3]| r[0] * x[0] + r[1] * x[1] + r[2] * x[2];
    let mut lin = [row(&p.m[0]), row(&p.m[1]), row(&p.m[2])];
    let t = (cam[0] * p.inv_ceiling[0])
        .max(cam[1] * p.inv_ceiling[1])
        .max(cam[2] * p.inv_ceiling[2]);
    if t > p.desat_from {
        let y = lin[0] * LUMA[0] + lin[1] * LUMA[1] + lin[2] * LUMA[2];
        let q = if y > 0.0 {
            recovered((y * p.exposure).max(0.0), p) / y
        } else {
            1.0
        };
        let r = smoothstep(REVEAL_FULL, 1.0, q);
        let s = smoothstep(p.desat_from, 1.0, t) * (r + (1.0 - r) * invented);
        lin = lin.map(|c| c + (y - c) * s);
        let floor = SCENE_WHITE * smoothstep(CLIPPED_FROM, 1.0, t);
        if y > 0.0 && y < floor {
            lin = lin.map(|c| c * (floor / y));
        }
    }
    let e = lin.map(|c| recovered((c * p.exposure).max(0.0), p));
    [
        tone(e[0] * BASE_GAIN),
        tone(e[1] * BASE_GAIN),
        tone(e[2] * BASE_GAIN),
    ]
}

/// The highlight recovery on one exposed value: above [`RECOVERY_KNEE`], a
/// hyperbola that bends the light above it toward a ceiling, mixed in by
/// `recover`; the identity at `recover = 0` and under the knee.
#[inline(always)]
fn recovered(v: f32, p: &Develop) -> f32 {
    let k = RECOVERY_KNEE;
    if p.recover > 0.0 && v > k {
        let f = k + (v - k) / (1.0 + (v - k) * p.recover_inv_reach);
        v + (f - v) * p.recover
    } else {
        v
    }
}

/// WGSL `smoothstep`.
#[inline(always)]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The whole picture at neutral settings — every slider at its default,
/// which for a RAW includes the camera-like denoise and sharpen — through the
/// still pipeline: RGBA8, sensor orientation. Exactly
/// [`crate::grade::develop_still`] at the identity, which is what makes it
/// the RAW's "free when untouched".
pub fn develop_neutral(raw: &RawImage) -> Vec<u8> {
    crate::grade::develop_still(
        raw,
        &crate::grade::GradeParams::default(),
        &crate::grade::Finish::default(),
        crate::grade::Frame::whole(raw.width, raw.height),
    )
}

// ── The GPU's copy ──────────────────────────────────────────────────────────

/// Write rows of [`RawImage::cam`], from `first_row` on, into `out` as the
/// bytes of an `Rgba16Uint` texture: each sample little-endian and unchanged,
/// one picture row per `stride` bytes (at least `width × 8`; anything past
/// that in a row is left alone), as many rows as `out` has whole room for.
///
/// The samples go up exactly as they are, rather than as floats of any width,
/// because the shader's RAW front end then divides by [`CAM_ONE`] just as
/// [`develop_front`]'s callers do, and the two read the same numbers —
/// headroom above the reference white included. It is a copy and
/// nothing more, in row bands, and taking a row range is what lets the
/// upload send the picture a strip at a time through one small buffer rather
/// than hold a second copy of all of it.
pub fn write_cam_le(raw: &RawImage, first_row: usize, out: &mut [u8], stride: usize) {
    let w = raw.width as usize;
    let row = w * 8;
    if stride < row || first_row >= raw.height as usize {
        return;
    }
    let rows = (out.len() / stride).min(raw.height as usize - first_row);
    let out = &mut out[..rows * stride];
    let cam = &raw.cam[first_row * w * 4..];
    crate::par::for_bands(out, stride, rows * w, |start, band| {
        for (r, line) in band.chunks_mut(stride).enumerate() {
            let src = &cam[(start + r) * w * 4..][..w * 4];
            for (o, s) in line[..row].as_chunks_mut::<2>().0.iter_mut().zip(src) {
                *o = s.to_le_bytes();
            }
        }
    });
}

// ── Demosaic ────────────────────────────────────────────────────────────────

/// Reflect `i` into `0..n` about the edge samples themselves, so `-1` is `1`
/// and `n` is `n - 2`: a mirror that never changes a coordinate's parity, and
/// so never changes which colour of the Bayer pattern it lands on. `n ≥ 3`,
/// and `i` is at most two outside.
#[inline(always)]
fn mirror(i: isize, n: usize) -> usize {
    let n = n as isize;
    let r = if i < 0 {
        -i
    } else if i >= n {
        2 * (n - 1) - i
    } else {
        i
    };
    r as usize
}

/// How far the kernels reach.
const PAD: usize = 2;

/// Malvar–He–Cutler demosaic of `raw`'s `active` area into RGBA `u16` camera
/// RGB, with each photosite black-subtracted and white-normalized first — to
/// `(raw − black) / (white − black) · CAM_ONE`, so `white` is [`CAM_ONE`] and
/// what the sensor recorded above it is kept, up to [`CAM_MAX`].
///
/// `cfa` and `black` are indexed by full-sensor parity, `(row & 1) * 2 +
/// (col & 1)` — the picture's own phase is wherever `active` puts it.
///
/// Two passes, both in independent row bands: the normalized mosaic with a
/// two-photosite mirrored border (so the kernel loop has no edge cases), then
/// the kernels.
pub fn demosaic(
    raw: &[u16],
    raw_width: usize,
    active: Area,
    cfa: [u8; 4],
    black: [f32; 4],
    white: u16,
) -> Vec<u16> {
    let (w, h) = (active.width as usize, active.height as usize);
    let (left, top) = (active.left as usize, active.top as usize);
    let pw = w + 2 * PAD;
    let ph = h + 2 * PAD;
    let scale: [f32; 4] = black.map(|b| CAM_ONE / (white as f32 - b));

    let mut mosaic = vec![0u16; pw * ph];
    crate::par::for_bands(&mut mosaic, pw, pw * ph, |start, band| {
        for (r, line) in band.chunks_mut(pw).enumerate() {
            let sy = top + mirror((start + r) as isize - PAD as isize, h);
            let src = &raw[sy * raw_width..][..raw_width];
            for (px, v) in line.iter_mut().enumerate() {
                let sx = left + mirror(px as isize - PAD as isize, w);
                let pos = (sy & 1) * 2 + (sx & 1);
                let f = (src[sx] as f32 - black[pos]) * scale[pos];
                *v = (f.clamp(0.0, 65535.0) + 0.5) as u16;
            }
        }
    });

    let mut out = vec![0u16; w * h * 4];
    let mosaic = &mosaic;
    crate::par::for_bands(&mut out, w * 4, w * h, |start, band| {
        for (r, line) in band.chunks_mut(w * 4).enumerate() {
            let y = start + r;
            let sy = top + y;
            let row_cfa = [cfa[(sy & 1) * 2], cfa[(sy & 1) * 2 + 1]];
            let base = (y + PAD) * pw + PAD;
            for (x, px) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let sx = left + x;
                let here = row_cfa[sx & 1];
                let beside = row_cfa[(sx + 1) & 1];
                let rgb = mhc(mosaic, base + x, pw, here, beside);
                px[0] = rgb[0];
                px[1] = rgb[1];
                px[2] = rgb[2];
                px[3] = u16::MAX;
            }
        }
    });
    out
}

/// One photosite's three channels by Malvar–He–Cutler, all weights × 16 so
/// the halves in the paper's kernels are integers. `here` is the photosite's
/// colour and `beside` its horizontal neighbours'.
#[inline(always)]
fn mhc(m: &[u16], c: usize, pw: usize, here: u8, beside: u8) -> [u16; 3] {
    let p = |i: usize| m[i] as i32;
    let v = p(c);
    let (n1, s1, w1, e1) = (p(c - pw), p(c + pw), p(c - 1), p(c + 1));
    let (n2, s2, w2, e2) = (p(c - 2 * pw), p(c + 2 * pw), p(c - 2), p(c + 2));
    let diag = p(c - pw - 1) + p(c - pw + 1) + p(c + pw - 1) + p(c + pw + 1);
    let done = |x: i32| ((x + 8) >> 4).clamp(0, 65535) as u16;
    let v16 = v as u16;

    match here {
        1 => {
            // A green photosite: the colour beside it is interpolated along
            // the row, the other along the column.
            let along_row = done(10 * v + 8 * (w1 + e1) - 2 * (w2 + e2) - 2 * diag + (n2 + s2));
            let along_col = done(10 * v + 8 * (n1 + s1) - 2 * (n2 + s2) - 2 * diag + (w2 + e2));
            if beside == 0 {
                [along_row, v16, along_col]
            } else {
                [along_col, v16, along_row]
            }
        }
        _ => {
            let g = done(8 * v + 4 * (n1 + s1 + w1 + e1) - 2 * (n2 + s2 + w2 + e2));
            let other = done(12 * v + 4 * diag - 3 * (n2 + s2 + w2 + e2));
            if here == 0 {
                [v16, g, other]
            } else {
                [other, g, v16]
            }
        }
    }
}

// ── The real clip ───────────────────────────────────────────────────────────

/// How many photosites at the very top of a channel's histogram make a pile —
/// the sign that the sensor, not the scene, set the value.
const CLIP_PILE: u64 = 16;

/// Where the sensor really clips, per camera channel (R, G, B), in reference
/// units — `(saturation − black) / (white − black)`, so 1.0 is the stated
/// white level and a 60D's real clip is about 1.107.
///
/// Read off the active area's own histogram, one per 2 × 2 position: a sensor
/// that clips piles its brightest photosites up on one or two adjacent
/// values (15197–15198 on every blown 60D frame), with almost nothing in the
/// thirty counts below. Where a position has such a pile — at least
/// [`CLIP_PILE`] photosites within two counts of its maximum, and more there
/// than in the 32 counts under them — its clip is two counts under the
/// maximum, so the pile itself reads as clipped. A channel is the lower of
/// its positions.
///
/// A position with no pile clipped nothing, but it shares an ADC with the
/// ones that did: it takes the lowest clip found anywhere. Only when no
/// position piles up at all does the maker note's level stand — raised to
/// just above the brightest photosite if any is brighter than it, since a
/// level that real data exceeds is not a clip.
pub fn sensor_clip(
    raw: &[u16],
    raw_width: usize,
    active: Area,
    cfa: [u8; 4],
    black: [f32; 4],
    white: u16,
) -> [f32; 3] {
    // Only the top of each histogram matters: count from 256 under the
    // stated white up, where anything piled near the top will be.
    let base = white.saturating_sub(256) as usize;
    let span = 65536 - base;
    let mut hist = vec![[0u64; 4]; span];
    let mut top = [0usize; 4];
    for row in active.top..active.top + active.height {
        let line = &raw[row as usize * raw_width..][..raw_width];
        let r = (row as usize & 1) * 2;
        for col in active.left..active.left + active.width {
            let v = line[col as usize] as usize;
            if v >= base {
                let pos = r + (col as usize & 1);
                hist[v - base][pos] += 1;
                top[pos] = top[pos].max(v);
            }
        }
    }
    let pile: [Option<f32>; 4] = std::array::from_fn(|pos| {
        let m = top[pos];
        if m < base + 40 {
            return None;
        }
        let at = |v: usize| hist[v - base][pos];
        let near: u64 = (m - 2..=m).map(at).sum();
        let under: u64 = (m - 34..m - 2).map(at).sum();
        (near >= CLIP_PILE && near > under).then_some((m - 2) as f32)
    });
    let found = pile.iter().flatten().cloned().fold(f32::MAX, f32::min);
    let brightest = top.iter().cloned().max().unwrap_or(0) as f32;
    let sat: [f32; 4] = std::array::from_fn(|pos| match pile[pos] {
        Some(v) => v,
        None if found < f32::MAX => found,
        None => (white as f32).max(brightest + 1.0),
    });
    let mut clip = [f32::MAX; 3];
    for pos in 0..4 {
        let c = cfa[pos] as usize;
        let v = (sat[pos] - black[pos]) / (white as f32 - black[pos]);
        clip[c] = clip[c].min(v);
    }
    clip.map(|v| {
        if v.is_finite() && v > 0.0 {
            v.min(CAM_MAX)
        } else {
            1.0
        }
    })
}

// ── Reconstruction ──────────────────────────────────────────────────────────

/// A channel's value, as a fraction of its clip, at which reconstruction
/// starts to take over from the measurement…
const RECON_FROM: f32 = 0.90;
/// …and at which it has taken over completely.
const RECON_TO: f32 = 0.98;
/// The side of the cells the colour map is gathered in, in pixels.
const RECON_CELL: usize = 16;
/// How much weight a cell needs before its own colour wins over what its
/// parent cell says, at the finest level — about four bright unclipped
/// pixels' worth. Each level up needs four times as much.
const RECON_CONFIDENT: f32 = 4.0;

/// Rebuild what the sensor clipped, in place, in camera space and independent
/// of any white balance.
///
/// Each channel is *clipped* by a weight `w = smoothstep(RECON_FROM,
/// RECON_TO, value / clip)` — soft, so there is no contour where a gradient
/// crosses the clip — and *unclipped* by `u = 1 − w`.
///
/// 1. **A colour map.** Every pixel with nothing clipped (`min u = 1`, and a
///    little below by the same smoothstep) adds its chromaticity
///    `x / (x_r + x_g + x_b)` to its [`RECON_CELL`]-pixel cell, weighted by
///    its nearness to the clip squared — so the colour a highlight is
///    rebuilt with comes from the brightest unclipped light around it, not
///    from the shadows beside it. A push–pull pyramid then fills every cell
///    that had nothing (the middle of a blown sky) from the nearest cells
///    that did.
/// 2. **Partly clipped pixels.** The map's colour `e` at the pixel
///    (bilinear between cell centres) is scaled to fit the channels that are
///    still measured, `k = Σ u_c x_c / Σ u_c e_c`, and `k · e` is the estimate
///    for the clipped ones.
/// 3. **Wholly clipped pixels.** As the unclipped weight left, `U = Σ u_c`,
///    runs out the estimate gives way, by `a = 1 − smoothstep(0, 1, U)`, to
///    the **fill** ([`fill_field`]): the colour of the blown area's edge
///    diffused in across it, fading to the as-shot neutral with distance from
///    the edge, at a level at or above the clip that rises gently toward the
///    middle. How much of that colour is made up rather than carried in from
///    the edge — `a · (1 − ν)`, `ν` the fill's nearness to the edge — goes in
///    the pixel's alpha sample ([`invented`]), which the develop's
///    desaturation reads.
///
/// Each channel ends at `mix(x_c, max(rebuilt_c, x_c), w_c)`: a measured
/// channel is never moved, and a clipped one is never lowered below what the
/// sensor said. Nothing is rebuilt past [`CAM_MAX`]. A pixel with `a = 0`
/// comes out exactly as the estimate alone makes it, its alpha untouched, so
/// everything away from the wholly clipped areas is what it would be without
/// the fill, sample for sample.
///
/// A picture with no channel anywhere near its clip is left alone without
/// building the map.
pub fn reconstruct(cam: &mut [u16], w: usize, h: usize, clip: [f32; 3], as_shot: [f32; 3]) {
    rebuild(cam, w, h, clip, as_shot, true);
}

/// [`reconstruct`], or with `fill` false what it was before the fill: the
/// wholly clipped part rebuilt as the as-shot neutral at the clip,
/// [`ceiling`], and no alpha written — kept so the tests can hold everything
/// the fill should not touch to that, sample for sample.
fn rebuild(cam: &mut [u16], w: usize, h: usize, clip: [f32; 3], as_shot: [f32; 3], fill: bool) {
    if w == 0 || h == 0 || cam.len() < w * h * 4 {
        return;
    }
    let from = clip.map(|c| c * RECON_FROM * CAM_ONE);
    let any = cam
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| (0..3).any(|c| p[c] as f32 >= from[c]));
    if !any {
        return;
    }
    let inv_clip = clip.map(|c| 1.0 / (c * CAM_ONE));
    let clipped = |v: u16, c: usize| smoothstep(RECON_FROM, RECON_TO, v as f32 * inv_clip[c]);

    // 1. Cell sums: weighted chromaticity (three) and the weight — and, for
    // the fill, whether anything in the cell is wholly clipped.
    let (cw, ch) = (w.div_ceil(RECON_CELL), h.div_ceil(RECON_CELL));
    let mut cells = vec![[0f32; 5]; cw * ch];
    {
        let cam: &[u16] = cam;
        crate::par::for_bands(&mut cells, cw, w * h, |start, band| {
            for (r, row) in band.chunks_mut(cw).enumerate() {
                let cy = start + r;
                for y in cy * RECON_CELL..((cy + 1) * RECON_CELL).min(h) {
                    for x in 0..w {
                        let p = &cam[(y * w + x) * 4..][..3];
                        let near = (0..3)
                            .map(|c| p[c] as f32 * inv_clip[c])
                            .fold(0.0f32, f32::max);
                        if near < 0.1 {
                            continue;
                        }
                        let wc = [clipped(p[0], 0), clipped(p[1], 1), clipped(p[2], 2)];
                        if 3.0 - wc[0] - wc[1] - wc[2] < 1.0 {
                            row[x / RECON_CELL][4] = 1.0;
                        }
                        let u = 1.0 - wc[0].max(wc[1]).max(wc[2]);
                        let wt = u * near * near;
                        let sum = p[0] as f32 + p[1] as f32 + p[2] as f32;
                        if wt <= 0.0 || sum <= 0.0 {
                            continue;
                        }
                        let cell = &mut row[x / RECON_CELL];
                        for c in 0..3 {
                            cell[c] += wt * p[c] as f32 / sum;
                        }
                        cell[3] += wt;
                    }
                }
            }
        });
    }
    // The cells within two of one with anything wholly clipped: where the
    // fill's sources can be.
    let near_blown: Vec<bool> = (0..cw * ch)
        .map(|i| {
            let (x, y) = ((i % cw) as isize, (i / cw) as isize);
            (-2..=2).any(|dy| {
                (-2..=2).any(|dx| {
                    let (u, v) = (x + dx, y + dy);
                    u >= 0
                        && v >= 0
                        && (u as usize) < cw
                        && (v as usize) < ch
                        && cells[v as usize * cw + u as usize][4] > 0.0
                })
            })
        })
        .collect();
    let blown_anywhere = cells.iter().any(|c| c[4] > 0.0);
    let cells = cells
        .into_iter()
        .map(|c| [c[0], c[1], c[2], c[3]])
        .collect();
    let map = push_pull(cells, cw, ch, neutral_chroma(as_shot));

    // 2, per pixel: each channel's clipped weight, the estimate from the
    // map, and how wholly clipped the pixel is. `None` where nothing is.
    let top = ceiling(clip, as_shot).map(|v| v * CAM_ONE);
    let estimate = |p: &[u16], x: usize, y: usize| -> Option<([f32; 3], [f32; 3], f32)> {
        let wc = [clipped(p[0], 0), clipped(p[1], 1), clipped(p[2], 2)];
        if wc[0] <= 0.0 && wc[1] <= 0.0 && wc[2] <= 0.0 {
            return None;
        }
        let v = [p[0] as f32, p[1] as f32, p[2] as f32];
        let e = map.at(x, y);
        let u = wc.map(|w| 1.0 - w);
        let num = u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
        let den = u[0] * e[0] + u[1] * e[1] + u[2] * e[2];
        let total = u[0] + u[1] + u[2];
        let a = 1.0 - smoothstep(0.0, 1.0, total);
        let est = std::array::from_fn(|c| if den > 1e-6 { num / den * e[c] } else { top[c] });
        Some((wc, est, a))
    };

    // 3. The fill, where anything is wholly clipped.
    let field = if fill && blown_anywhere {
        let sources = |x: usize, y: usize| near_blown[(y / RECON_CELL) * cw + x / RECON_CELL];
        fill_field(cam, w, h, clip, as_shot, &sources, &estimate)
    } else {
        None
    };
    let lam_top = (top[0] + top[1] + top[2]) / CAM_ONE * (1.0 + FILL_LIFT);
    let neutral = neutral_chroma(as_shot);
    let fill = |x: usize, y: usize, a: f32| -> ([f32; 3], u16) {
        let Some(field) = &field else {
            return (top, u16::MAX);
        };
        let f = field.at(x, y);
        let nu = f[3].clamp(0.0, 1.0);
        let e = [0, 1, 2].map(|c| (neutral[c] + f[c]).max(1e-3));
        let sum = e[0] + e[1] + e[2];
        let e = e.map(|v| v / sum);
        let lowest = (0..3).map(|c| clip[c] / e[c]).fold(0.0f32, f32::max);
        // The larger of the dimmest level this colour can be wholly clipped
        // at and the edge's level lifted, the lift held under the top —
        // each a smooth max or min, never on the wrong side of the hard one,
        // so the level has no crease where one gives way to the other.
        let soft = 0.05 * lam_top;
        let smooth = |a: f32, b: f32| ((a - b) * (a - b) + soft * soft).sqrt();
        let lifted = f[4] * (1.0 + FILL_LIFT * (1.0 - nu));
        let held = 0.5 * (lifted + lam_top - smooth(lifted, lam_top));
        let lam = 0.5 * (lowest + held + smooth(lowest, held));
        let mut out = e.map(|v| v * lam * CAM_ONE);
        let big = out[0].max(out[1]).max(out[2]);
        if big > 65535.0 {
            out = out.map(|v| v * (65535.0 / big));
        }
        let made_up = a * (1.0 - nu);
        (out, ((1.0 - made_up) * 65535.0 + 0.5) as u16)
    };

    // The pixels, each reading only its own samples, the map and the field.
    for_rows(cam, w * 4, w * h, |start, band| {
        for (r, line) in band.chunks_mut(w * 4).enumerate() {
            let y = start + r;
            for (x, p) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let Some((wc, est, a)) = estimate(&p[..], x, y) else {
                    continue;
                };
                let v = [p[0] as f32, p[1] as f32, p[2] as f32];
                let rebuilt = if a > 0.0 {
                    let (f, alpha) = fill(x, y, a);
                    if alpha < u16::MAX {
                        p[3] = alpha;
                    }
                    std::array::from_fn(|c| est[c] + (f[c] - est[c]) * a)
                } else {
                    est
                };
                for c in 0..3 {
                    let target = rebuilt[c].max(v[c]);
                    let out = v[c] + (target - v[c]) * wc[c];
                    p[c] = (out.clamp(0.0, 65535.0) + 0.5) as u16;
                }
            }
        }
    });
}

// ── The fill ────────────────────────────────────────────────────────────────

/// The side of the cells the fill is solved on, in pixels.
const FILL_CELL: usize = 4;
/// How far the colour of a blown area's edge carries into it before it has
/// faded most of the way to the as-shot neutral — the fill's screening
/// length — as a fraction of the picture's long edge: 104 pixels on a
/// 5184-pixel frame.
pub const FILL_REACH: f32 = 0.02;
/// How much the fill lifts a blown area's level, at most, deep inside it,
/// over the level at its edge: so that pulling the highlights down shows a
/// blown sun as a soft rise rather than a flat plateau. Never past the
/// ceiling lifted by as much — the recovery's top ([`develop_params`]).
pub const FILL_LIFT: f32 = 0.4;
/// A pixel starts to count as a source of colour for the fill at this
/// nearness to the clip (its brightest channel over that channel's clip)…
const FILL_SRC_FROM: f32 = 0.6;
/// …and counts fully from this one.
const FILL_SRC_TO: f32 = 0.95;
/// The steepness of the picture, per pixel in nearness to the clip, at which
/// a source counts half: a blown sky's edge rises over tens of pixels, and the
/// edge of hair or a branch against it in one or two.
const FILL_EDGE: f32 = 0.03;
/// Relaxation sweeps per level of the pyramid.
const FILL_SWEEPS: usize = 8;

/// One level of the fill's pyramid: per cell the sums — weighted chroma
/// offset from the neutral (three), weighted edge level, source weight, and
/// how much of it is wholly clipped (Σ `a`) — and whether anything in it is
/// wholly clipped (a *hole*) or the cell takes part at all (a hole, or
/// holding sources).
struct FillLevel {
    w: usize,
    h: usize,
    src: Vec<[f32; 6]>,
    hole: Vec<bool>,
    dom: Vec<bool>,
}

impl FillLevel {
    /// The cell's sources as values `[δ_r, δ_g, δ_b, ν = 1, Λ]`, or `None`.
    fn source(&self, i: usize) -> Option<[f32; 5]> {
        let s = self.src[i];
        (s[4] > 0.0).then(|| [s[0] / s[4], s[1] / s[4], s[2] / s[4], 1.0, s[3] / s[4]])
    }

    /// The values `v` (one per cell of this level) read bilinearly between
    /// cell centres at `(fx, fy)`, in cells, from the cells that take part;
    /// `fallback` where none of the four does.
    fn bilinear(&self, v: &[[f32; 5]], fx: f32, fy: f32, fallback: [f32; 5]) -> [f32; 5] {
        let fx = fx.clamp(0.0, (self.w - 1) as f32);
        let fy = fy.clamp(0.0, (self.h - 1) as f32);
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let mut acc = [0f32; 5];
        let mut wsum = 0f32;
        for (x, y, wt) in [
            (x0, y0, (1.0 - tx) * (1.0 - ty)),
            (x1, y0, tx * (1.0 - ty)),
            (x0, y1, (1.0 - tx) * ty),
            (x1, y1, tx * ty),
        ] {
            let i = y * self.w + x;
            if wt > 0.0 && self.dom[i] {
                for k in 0..5 {
                    acc[k] += wt * v[i][k];
                }
                wsum += wt;
            }
        }
        if wsum <= 0.0 {
            return fallback;
        }
        acc.map(|a| a / wsum)
    }

    /// The next level up: 2 × 2 blocks summed.
    fn coarser(&self) -> FillLevel {
        let (w, h) = (self.w.div_ceil(2), self.h.div_ceil(2));
        let mut out = FillLevel {
            w,
            h,
            src: vec![[0.0; 6]; w * h],
            hole: vec![false; w * h],
            dom: vec![false; w * h],
        };
        for y in 0..self.h {
            for x in 0..self.w {
                let (i, o) = (y * self.w + x, (y / 2) * w + x / 2);
                for k in 0..6 {
                    out.src[o][k] += self.src[i][k];
                }
                out.hole[o] |= self.hole[i];
                out.dom[o] |= self.dom[i];
            }
        }
        out
    }
}

/// The fill's solved field, at the finest level: per cell `[δ_r, δ_g, δ_b,
/// ν, Λ]` — the chroma's offset from the as-shot neutral, the nearness to the
/// edge (1 at it, falling toward 0 inside), and the edge's blown level.
struct FillField {
    level: FillLevel,
    val: Vec<[f32; 5]>,
    fallback: [f32; 5],
}

impl FillField {
    /// The field at pixel `(x, y)`: a cubic B-spline over the 4 × 4 cells
    /// round it, from the cells that take part — smooth to its second
    /// derivative, so the grid leaves no crease in a gradient that bilinear
    /// reading would bend at every cell centre.
    fn at(&self, x: usize, y: usize) -> [f32; 5] {
        let l = &self.level;
        let taps = |p: usize, n: usize| {
            let f = (p as f32 + 0.5) / FILL_CELL as f32 - 0.5;
            let i = f.floor();
            let t = f - i;
            let (t2, t3) = (t * t, t * t * t);
            let wt = [
                (1.0 - t) * (1.0 - t) * (1.0 - t) / 6.0,
                (3.0 * t3 - 6.0 * t2 + 4.0) / 6.0,
                (-3.0 * t3 + 3.0 * t2 + 3.0 * t + 1.0) / 6.0,
                t3 / 6.0,
            ];
            let at = |k: isize| (i as isize + k - 1).clamp(0, n as isize - 1) as usize;
            [
                (at(0), wt[0]),
                (at(1), wt[1]),
                (at(2), wt[2]),
                (at(3), wt[3]),
            ]
        };
        let (xs, ys) = (taps(x, l.w), taps(y, l.h));
        let mut acc = [0f32; 5];
        let mut wsum = 0f32;
        for &(j, wy) in &ys {
            for &(i, wx) in &xs {
                let c = j * l.w + i;
                if l.dom[c] {
                    let wt = wx * wy;
                    for k in 0..5 {
                        acc[k] += wt * self.val[c][k];
                    }
                    wsum += wt;
                }
            }
        }
        if wsum <= 0.0 {
            return self.fallback;
        }
        acc.map(|a| a / wsum)
    }
}

/// Work out the fill for the wholly clipped areas of `cam` — `None` when
/// there are none. All in camera space, at the as-shot neutral, so nothing
/// here depends on the white balance a develop later asks for.
///
/// **Sources.** Every pixel that is not wholly clipped (`1 − a`), weighted by
/// its nearness to the clip (`smoothstep(FILL_SRC_FROM, FILL_SRC_TO, …)`) and
/// by how gently the picture changes around it (`1 / (1 + (g /
/// FILL_EDGE)²)`, `g` the central-difference gradient of its mean nearness),
/// gives its chromaticity — as the reconstruction leaves it, partly clipped
/// channels rebuilt from the map — and the level `Λ = max_c(clip_c / e_c)`
/// at which that chromaticity has every channel at its clip: the dimmest a
/// wholly clipped pixel of that colour can be. The weighting is what keeps a
/// strand of hair or a branch in front of a blown sky from colouring it: the
/// sky's own edge is bright and smooth, the strand's is neither.
///
/// **The solve.** On a grid of [`FILL_CELL`]-pixel cells, coarse to fine
/// over a pyramid, a few Gauss–Seidel sweeps a level of a screened Laplace
/// equation over the hole cells, with the sources held where they are: the
/// chroma offset and a nearness `ν` (1 at the sources) each decay toward 0 —
/// the as-shot neutral, and "far from any edge" — with a screening length of
/// [`FILL_REACH`] of the long edge, and `Λ` relaxes without decay, so the
/// edge's level carries across. Cells that are neither holes nor sources —
/// anything dark or busy next to a blown area — are walls the relaxation
/// neither reads nor writes (zero flux), so colour does not leak around them
/// either. Each level starts from the one above it read bilinearly, so the
/// pyramid leaves no blocks.
fn fill_field(
    cam: &[u16],
    w: usize,
    h: usize,
    clip: [f32; 3],
    as_shot: [f32; 3],
    sources: &(impl Fn(usize, usize) -> bool + Sync),
    estimate: &(impl Fn(&[u16], usize, usize) -> Option<([f32; 3], [f32; 3], f32)> + Sync),
) -> Option<FillField> {
    let inv_clip = clip.map(|c| 1.0 / (c * CAM_ONE));
    let neutral = neutral_chroma(as_shot);
    let (gw, gh) = (w.div_ceil(FILL_CELL), h.div_ceil(FILL_CELL));
    // Per cell: the five source sums and the wholly clipped weight.
    let mut grid = vec![[0f32; 6]; gw * gh];
    let mean_near = |i: usize| {
        let p = &cam[i * 4..][..3];
        (p[0] as f32 * inv_clip[0] + p[1] as f32 * inv_clip[1] + p[2] as f32 * inv_clip[2]) / 3.0
    };
    for_rows(&mut grid, gw, w * h, |start, band| {
        for (r, row) in band.chunks_mut(gw).enumerate() {
            let cy = start + r;
            for y in cy * FILL_CELL..((cy + 1) * FILL_CELL).min(h) {
                for x in 0..w {
                    if !sources(x, y) {
                        continue;
                    }
                    let p = &cam[(y * w + x) * 4..][..3];
                    let near = (0..3)
                        .map(|c| p[c] as f32 * inv_clip[c])
                        .fold(0.0f32, f32::max);
                    if near < FILL_SRC_FROM {
                        continue;
                    }
                    let v = [p[0] as f32, p[1] as f32, p[2] as f32];
                    let cell = &mut row[x / FILL_CELL];
                    let (got, a) = match estimate(p, x, y) {
                        None => (v, 0.0),
                        Some((wc, est, a)) => {
                            cell[5] += a;
                            (
                                std::array::from_fn(|c| v[c] + (est[c].max(v[c]) - v[c]) * wc[c]),
                                a,
                            )
                        }
                    };
                    let bright = smoothstep(FILL_SRC_FROM, FILL_SRC_TO, near) * (1.0 - a);
                    let sum = got[0] + got[1] + got[2];
                    if bright <= 0.0 || sum <= 0.0 {
                        continue;
                    }
                    let gx = mean_near(y * w + (x + 1).min(w - 1))
                        - mean_near(y * w + x.saturating_sub(1));
                    let gy = mean_near((y + 1).min(h - 1) * w + x)
                        - mean_near(y.saturating_sub(1) * w + x);
                    let g2 = (gx * gx + gy * gy) * 0.25;
                    let wt = bright / (1.0 + g2 / (FILL_EDGE * FILL_EDGE));
                    let e = got.map(|c| (c / sum).max(1e-3));
                    let lowest = (0..3).map(|c| clip[c] / e[c]).fold(0.0f32, f32::max);
                    for c in 0..3 {
                        cell[c] += wt * (e[c] - neutral[c]);
                    }
                    cell[3] += wt * lowest;
                    cell[4] += wt;
                }
            }
        }
    });
    if !grid.iter().any(|c| c[5] > 0.0) {
        return None;
    }

    let lam_neutral = (0..3).map(|c| clip[c] / neutral[c]).fold(0.0f32, f32::max);
    let fallback = [0.0, 0.0, 0.0, 0.0, lam_neutral];
    let mut levels = vec![FillLevel {
        w: gw,
        h: gh,
        hole: grid.iter().map(|c| c[5] > 0.0).collect(),
        dom: grid.iter().map(|c| c[5] > 0.0 || c[4] > 0.0).collect(),
        src: grid,
    }];
    while levels.last().is_some_and(|l| l.w > 1 || l.h > 1) {
        let next = levels.last().expect("a level").coarser();
        levels.push(next);
    }
    let reach = FILL_REACH * w.max(h) as f32;

    let mut val: Vec<[f32; 5]> = Vec::new();
    for depth in (0..levels.len()).rev() {
        let level = &levels[depth];
        let n = level.w * level.h;
        let mut v = vec![fallback; n];
        for (i, out) in v.iter_mut().enumerate() {
            if !level.dom[i] {
                continue;
            }
            let fixed = if level.hole[i] { None } else { level.source(i) };
            *out = match fixed {
                Some(s) => s,
                None if depth + 1 < levels.len() => {
                    let (x, y) = (i % level.w, i / level.w);
                    let f = |p: usize| (p as f32 + 0.5) / 2.0 - 0.5;
                    levels[depth + 1].bilinear(&val, f(x), f(y), fallback)
                }
                None => level.source(i).unwrap_or(fallback),
            };
        }
        relax(level, &mut v, depth, reach);
        val = v;
    }
    let level = levels.swap_remove(0);
    Some(FillField {
        level,
        val,
        fallback,
    })
}

/// [`FILL_SWEEPS`] Gauss–Seidel sweeps over `level`'s hole cells, alternately
/// forward and backward: each takes the mean of its neighbours that take
/// part, with the chroma offset and `ν` screened by `1 / (1 + μ/4)`, `μ =
/// (cell / reach)²`, and blends its own sources back in by their weight
/// against its wholly clipped weight — the share of the cell each stands
/// for, so that a coarse cell across a blown area's edge is the edge's value
/// only as far as the edge is what it holds.
fn relax(level: &FillLevel, v: &mut [[f32; 5]], depth: usize, reach: f32) {
    let cell = (FILL_CELL << depth) as f32;
    let mu = (cell / reach) * (cell / reach);
    let decay = 1.0 / (1.0 + 0.25 * mu);
    let holes: Vec<usize> = (0..level.w * level.h).filter(|&i| level.hole[i]).collect();
    let (w, h) = (level.w, level.h);
    for sweep in 0..FILL_SWEEPS {
        let mut step = |i: usize| {
            let (x, y) = (i % w, i / w);
            let mut acc = [0f32; 5];
            let mut n = 0.0f32;
            let mut take = |j: usize| {
                if level.dom[j] {
                    for k in 0..5 {
                        acc[k] += v[j][k];
                    }
                    n += 1.0;
                }
            };
            if x > 0 {
                take(i - 1);
            }
            if x + 1 < w {
                take(i + 1);
            }
            if y > 0 {
                take(i - w);
            }
            if y + 1 < h {
                take(i + w);
            }
            if n == 0.0 {
                return;
            }
            let mut rel = acc.map(|a| a / n);
            for r in &mut rel[..4] {
                *r *= decay;
            }
            v[i] = match level.source(i) {
                Some(s) => {
                    let (wt, blown) = (level.src[i][4], level.src[i][5]);
                    std::array::from_fn(|k| (wt * s[k] + blown * rel[k]) / (wt + blown))
                }
                None => rel,
            };
        };
        if sweep % 2 == 0 {
            holes.iter().for_each(|&i| step(i));
        } else {
            holes.iter().rev().for_each(|&i| step(i));
        }
    }
}

/// [`crate::par::for_bands`] with every core taking a few rows at a time
/// from a queue rather than one band each: a picture's blown areas are
/// bunched — a sky at the top — and equal bands would leave most cores
/// waiting on the ones that hold them. `f` is handed each chunk and the
/// index of its first `unit` (a row); small pictures stay on this thread.
fn for_rows<T: Send>(
    data: &mut [T],
    unit: usize,
    pixels: usize,
    f: impl Fn(usize, &mut [T]) + Sync,
) {
    const ROWS: usize = 16;
    let chunk = (unit * ROWS).max(1);
    let threads = if pixels < 1 << 20 {
        1
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    }
    .min(data.len().div_ceil(chunk));
    if threads <= 1 {
        for (i, c) in data.chunks_mut(chunk).enumerate() {
            f(i * ROWS, c);
        }
        return;
    }
    let queue = std::sync::Mutex::new(data.chunks_mut(chunk).enumerate());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                // Nothing in the queue is worth keeping past a panic in `f`,
                // which the scope rethrows anyway.
                let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                let Some((i, c)) = next else { break };
                f(i * ROWS, c);
            });
        }
    });
}

/// The chromaticity of the as-shot neutral, `n / Σ n` with `n = 1 / as_shot`:
/// what the colour map says where nothing at all is known.
fn neutral_chroma(as_shot: [f32; 3]) -> [f32; 3] {
    let n = as_shot.map(|v| 1.0 / v.max(1e-6));
    let s = n[0] + n[1] + n[2];
    n.map(|v| v / s)
}

/// The finished colour map: one chromaticity per cell, read bilinearly
/// between cell centres.
struct ChromaMap {
    w: usize,
    h: usize,
    cells: Vec<[f32; 3]>,
}

impl ChromaMap {
    fn at(&self, x: usize, y: usize) -> [f32; 3] {
        let f = |p: usize, n: usize| {
            let t = (p as f32 + 0.5) / RECON_CELL as f32 - 0.5;
            let t = t.clamp(0.0, (n - 1) as f32);
            let i = (t as usize).min(n.saturating_sub(2));
            (i, (i + 1).min(n - 1), t - i as f32)
        };
        let (x0, x1, tx) = f(x, self.w);
        let (y0, y1, ty) = f(y, self.h);
        let c = |i: usize, j: usize| self.cells[j * self.w + i];
        std::array::from_fn(|k| {
            let top = c(x0, y0)[k] + (c(x1, y0)[k] - c(x0, y0)[k]) * tx;
            let bottom = c(x0, y1)[k] + (c(x1, y1)[k] - c(x0, y1)[k]) * tx;
            top + (bottom - top) * ty
        })
    }
}

/// Fill the cells that had no unclipped light from the ones that did: sum
/// 2 × 2 blocks up a pyramid to a single cell, then come back down, each cell
/// keeping its own colour in proportion to how much weight it has
/// ([`RECON_CONFIDENT`] times four per level is "enough") and taking the rest
/// from its parent. `fallback` is the answer where the whole picture had
/// nothing.
fn push_pull(cells: Vec<[f32; 4]>, w: usize, h: usize, fallback: [f32; 3]) -> ChromaMap {
    let mut levels = vec![(w, h, cells)];
    while levels.last().is_some_and(|l| l.0 > 1 || l.1 > 1) {
        let (lw, lh, ref fine) = *levels.last().expect("a level");
        let (nw, nh) = (lw.div_ceil(2), lh.div_ceil(2));
        let mut coarse = vec![[0f32; 4]; nw * nh];
        for y in 0..lh {
            for x in 0..lw {
                let f = fine[y * lw + x];
                let c = &mut coarse[(y / 2) * nw + x / 2];
                for k in 0..4 {
                    c[k] += f[k];
                }
            }
        }
        levels.push((nw, nh, coarse));
    }
    let mean = |c: [f32; 4]| [c[0] / c[3], c[1] / c[3], c[2] / c[3]];
    let root = levels.last().expect("a root").2[0];
    let mut above: Vec<[f32; 3]> = vec![if root[3] > 0.0 { mean(root) } else { fallback }];
    let mut above_w = 1usize;
    for depth in (0..levels.len() - 1).rev() {
        let (lw, lh, ref sums) = levels[depth];
        let enough = RECON_CONFIDENT * 4f32.powi(depth as i32);
        let mut out = vec![[0f32; 3]; lw * lh];
        for y in 0..lh {
            for x in 0..lw {
                let s = sums[y * lw + x];
                let parent = above[(y / 2) * above_w + x / 2];
                let alpha = (s[3] / enough).min(1.0);
                out[y * lw + x] = if alpha > 0.0 {
                    let own = mean(s);
                    std::array::from_fn(|k| parent[k] + (own[k] - parent[k]) * alpha)
                } else {
                    parent
                };
            }
        }
        above = out;
        above_w = lw;
    }
    ChromaMap { w, h, cells: above }
}

// ── Noise ───────────────────────────────────────────────────────────────────

/// The denoise's luminance proxy's shot-noise coefficient at ISO 100, in
/// reference units: variance per unit of level. Fitted on the 60D's own flat
/// patches (`tests::fit_the_noise_model`: 16 files, 223 000 flat blocks,
/// the model within 8 % of the measured σ from L = 0.018 to 0.5). Every file
/// to hand was ISO 100, so the ISO scaling below is the physics and not a
/// fit.
pub const NOISE_SHOT_100: f32 = 3.59e-5;
/// The proxy's read-noise variance at ISO 100, reference units², fitted with
/// [`NOISE_SHOT_100`].
pub const NOISE_READ_100: f32 = 1.14e-7;
/// The masked columns' standard deviation at ISO 100, as a fraction of
/// `white − black` — the read noise [`NOISE_READ_100`] was fitted alongside,
/// and what a file's own mask is measured against.
pub const MASK_SIGMA_100: f32 = 5.76e-4;

/// `[a, b]` for a file: the variance of the denoise's luminance proxy at
/// level `L` (reference units) is `a · L + b`.
///
/// Shot noise scales with the analogue gain, so `a` is [`NOISE_SHOT_100`]
/// times ISO / 100. Read noise does not follow ISO so simply, and the file
/// measures its own: `b` is [`NOISE_READ_100`] scaled by the square of the
/// masked columns' deviation (`black_sigma`, counts) against
/// [`MASK_SIGMA_100`]. A file with no ISO is taken as ISO 100, and one whose
/// mask reads no noise at all as having ISO 100's read noise scaled by
/// (ISO / 100)².
pub fn noise_model(iso: u32, black_sigma: [f32; 4], black: [f32; 4], white: u16) -> [f32; 2] {
    let gain = if iso > 0 { iso as f32 / 100.0 } else { 1.0 };
    let a = NOISE_SHOT_100 * gain;
    let range = white as f32 - black.iter().sum::<f32>() / 4.0;
    let sigma = black_sigma.iter().sum::<f32>() / 4.0 / range.max(1.0);
    let b = if sigma > 0.0 {
        NOISE_READ_100 * (sigma / MASK_SIGMA_100).powi(2)
    } else {
        NOISE_READ_100 * gain * gain
    };
    [a, b]
}

// ── Colour temperature ──────────────────────────────────────────────────────

/// The correlated colour temperature, in kelvin, of the light that the white
/// balance `temperature`/`tint` makes neutral: the camera neutral `1 / wb`
/// ([`white_balance`]'s multipliers) taken to XYZ through the inverse of the
/// body's Adobe matrix, its chromaticity, and the nearest point on the
/// Planckian locus ([`cct_from_xy`]).
///
/// The matrix is Adobe's D65 one, the only one the table carries, so the
/// answer is exact near daylight and drifts a little toward tungsten, where a
/// second, illuminant-A matrix would be needed to do better.
pub fn kelvin(raw: &RawImage, temperature: f32, tint: f32) -> f32 {
    neutral_kelvin(
        &raw.xyz_to_cam,
        white_balance(raw.wb_as_shot, temperature, tint),
    )
}

/// [`kelvin`] for any multipliers and matrix.
pub fn neutral_kelvin(xyz_to_cam: &[i16; 9], wb: [f32; 3]) -> f32 {
    let c: [[f64; 3]; 3] =
        std::array::from_fn(|i| std::array::from_fn(|j| xyz_to_cam[i * 3 + j] as f64 / 10000.0));
    let inv = invert3(&c);
    let n = wb.map(|v| 1.0 / v.max(1e-6) as f64);
    let xyz: [f64; 3] = std::array::from_fn(|i| (0..3).map(|j| inv[i][j] * n[j]).sum());
    let sum = xyz[0] + xyz[1] + xyz[2];
    if sum.is_nan() || sum <= 0.0 {
        return 6500.0;
    }
    cct_from_xy(xyz[0] / sum, xyz[1] / sum) as f32
}

/// The temperature slider value (−3…+3) that makes [`kelvin`] `k` at this
/// `tint`, by bisection — [`kelvin`] rises with the slider, since a warmer
/// rendering is the neutral for bluer light. Outside what ±3 reaches, the
/// nearer end.
pub fn temperature_for_kelvin(raw: &RawImage, k: f32, tint: f32) -> f32 {
    let (mut lo, mut hi) = (-3.0f32, 3.0f32);
    if kelvin(raw, lo, tint) >= k {
        return lo;
    }
    if kelvin(raw, hi, tint) <= k {
        return hi;
    }
    for _ in 0..40 {
        let mid = 0.5 * (lo + hi);
        if kelvin(raw, mid, tint) < k {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

/// The Planckian locus in CIE 1931 xy, Kim et al.'s cubic splines (2002),
/// good to about 10⁻⁴ from 1667 K to 25000 K.
pub fn planck_xy(t: f64) -> (f64, f64) {
    let t = t.clamp(1667.0, 25000.0);
    let (t2, t3) = (t * t, t * t * t);
    let x = if t <= 4000.0 {
        -0.2661239e9 / t3 - 0.2343589e6 / t2 + 0.8776956e3 / t + 0.179910
    } else {
        -3.0258469e9 / t3 + 2.1070379e6 / t2 + 0.2226347e3 / t + 0.240390
    };
    let (x2, x3) = (x * x, x * x * x);
    let y = if t <= 2222.0 {
        -1.1063814 * x3 - 1.34811020 * x2 + 2.18555832 * x - 0.20219683
    } else if t <= 4000.0 {
        -0.9549476 * x3 - 1.37418593 * x2 + 2.09137015 * x - 0.16748867
    } else {
        3.0817580 * x3 - 5.87338670 * x2 + 3.75112997 * x - 0.37001483
    };
    (x, y)
}

/// CIE 1960 (u, v) of a chromaticity — the plane correlated colour
/// temperature is defined in.
fn uv(x: f64, y: f64) -> (f64, f64) {
    let d = -2.0 * x + 12.0 * y + 3.0;
    (4.0 * x / d, 6.0 * y / d)
}

/// Correlated colour temperature of a chromaticity: the temperature whose
/// point on the Planckian locus ([`planck_xy`]) is nearest in CIE 1960 (u, v)
/// — the definition, found by a scan in mired (1667–25000 K, every 2 mired)
/// and a golden-section search about the best step.
pub fn cct_from_xy(x: f64, y: f64) -> f64 {
    let (u0, v0) = uv(x, y);
    let dist = |mired: f64| {
        let (px, py) = planck_xy(1e6 / mired);
        let (u, v) = uv(px, py);
        (u - u0).powi(2) + (v - v0).powi(2)
    };
    let (lo_m, hi_m) = (1e6 / 25000.0, 1e6 / 1667.0);
    let mut best = lo_m;
    let mut m = lo_m;
    while m <= hi_m {
        if dist(m) < dist(best) {
            best = m;
        }
        m += 2.0;
    }
    let (mut a, mut b) = ((best - 2.0).max(lo_m), (best + 2.0).min(hi_m));
    let g = 0.618_033_988_749_895;
    for _ in 0..60 {
        let c = b - g * (b - a);
        let d = a + g * (b - a);
        if dist(c) < dist(d) {
            b = d;
        } else {
            a = c;
        }
    }
    1e6 / (0.5 * (a + b))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cr2::{GBRG, RGGB};
    use std::path::PathBuf;

    /// A developed-looking RAW made up for tests elsewhere: the 60D's real
    /// matrix, as-shot multipliers well away from one, soft blobs of light
    /// and colour with a per-pixel grain, a band that is blown — rebuilt, as
    /// `reconstruct` leaves the middle of a large one, at the ceiling and
    /// marked wholly invented — and a band bright enough in red alone that
    /// the white balance takes it past the reference white, so every branch
    /// of the front end has something to do.
    pub(crate) fn synthetic(w: u32, h: u32, orientation: Orientation) -> RawImage {
        let body = crate::cr2::find_body(0x8000_0287, "Canon EOS 60D").expect("60D");
        let as_shot = [2.1, 1.0, 1.6];
        let clip = [1.0; 3];
        let top = ceiling(clip, as_shot);
        let mut cam = Vec::with_capacity(w as usize * h as usize * 4);
        let mut s = 0x2545_F491_4F6C_DD1Du64;
        for y in 0..h {
            for x in 0..w {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let grain = ((s & 0xff) as f32 / 255.0 - 0.5) * 0.04;
                let blob = (0.25 + 0.22 * (u * 9.0).sin() * (v * 7.0 + u * 2.0).cos() + grain)
                    .clamp(0.0, 1.0);
                let px = if y < h / 12 {
                    // Blown: rebuilt as the as-shot neutral at the clip.
                    top
                } else if x < w / 10 {
                    // Red bright enough that 2.1 × it is past white.
                    [0.7, blob * 0.6, blob * 0.5]
                } else {
                    [blob * (0.6 + 0.4 * u), blob, blob * (0.5 + 0.5 * v)]
                };
                for c in px {
                    cam.push((c * CAM_ONE + 0.5) as u16);
                }
                cam.push(if y < h / 12 { 0 } else { u16::MAX });
            }
        }
        RawImage {
            width: w,
            height: h,
            cam,
            wb_as_shot: as_shot,
            cam_to_srgb: cam_to_srgb(&body.xyz_to_cam),
            orientation,
            model: "Canon EOS 60D".to_string(),
            iso: 100,
            clip,
            noise: [NOISE_SHOT_100, NOISE_READ_100],
            xyz_to_cam: body.xyz_to_cam,
        }
    }

    /// The texture bytes are the camera data, sample for sample, laid out a
    /// row per stride with the padding left as it was.
    #[test]
    fn the_texture_bytes_are_the_samples() {
        let raw = synthetic(5, 3, Orientation::Normal);
        let stride = 5 * 8 + 6;
        let samples = |line: &[u8]| -> Vec<u16> {
            line[..40]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes(*b))
                .collect()
        };
        let mut out = vec![0xeeu8; stride * 3];
        write_cam_le(&raw, 0, &mut out, stride);
        for y in 0..3 {
            let line = &out[y * stride..(y + 1) * stride];
            assert_eq!(samples(line), raw.cam[y * 20..(y + 1) * 20]);
            assert!(
                line[40..].iter().all(|&b| b == 0xee),
                "padding is untouched"
            );
        }
        // A strip from row 1, in a buffer with room for two rows and a bit:
        // two whole rows, and the bit left alone.
        let mut strip = vec![0xeeu8; stride * 2 + 7];
        write_cam_le(&raw, 1, &mut strip, stride);
        assert_eq!(samples(&strip), raw.cam[20..40]);
        assert_eq!(samples(&strip[stride..]), raw.cam[40..60]);
        assert!(strip[stride * 2..].iter().all(|&b| b == 0xee));
        // Past the end, or with a stride too short for a row, nothing.
        let mut none = vec![0u8; stride];
        write_cam_le(&raw, 3, &mut none, stride);
        write_cam_le(&raw, 0, &mut none, 10);
        assert!(none.iter().all(|&b| b == 0));
    }

    /// The 60D's matrix, built here, against the `Camera2RGB matrix` LibRaw's
    /// `raw-identify -v` prints for a 60D file — the same table entry put
    /// through the same construction, so it should agree to the four places
    /// LibRaw prints.
    #[test]
    fn the_60d_matrix_is_the_one_libraw_builds() {
        let body = crate::cr2::find_body(0x8000_0287, "Canon EOS 60D").expect("60D");
        let m = cam_to_srgb(&body.xyz_to_cam);
        let libraw = [
            [1.8578, -0.9855, 0.1276],
            [-0.2145, 1.6710, -0.4565],
            [0.0060, -0.5255, 1.5195],
        ];
        for i in 0..3 {
            for j in 0..3 {
                assert!((m[i][j] - libraw[i][j]).abs() < 1e-4, "{m:?}");
            }
            let sum: f32 = m[i].iter().sum();
            assert!((sum - 1.0).abs() < 1e-5, "row {i} sums to {sum}");
        }
    }

    /// Every body's matrix is invertible and maps white to white.
    #[test]
    fn every_bodys_matrix_maps_white_to_white() {
        for body in crate::cr2::BODIES {
            let m = cam_to_srgb(&body.xyz_to_cam);
            for row in &m {
                assert!(row.iter().all(|v| v.is_finite()), "{}", body.name);
                assert!(
                    (row.iter().sum::<f32>() - 1.0).abs() < 1e-4,
                    "{}",
                    body.name
                );
            }
        }
    }

    #[test]
    fn the_tone_constants_agree_with_each_other() {
        assert!((TONE_KC - TONE_K.powf(TONE_C)).abs() < 1e-6, "TONE_KC");
        let w = (BASE_GAIN.powf(TONE_C) + TONE_KC) / BASE_GAIN.powf(TONE_C);
        assert!((TONE_W - w).abs() < 1e-5, "TONE_W should be {w}");
        assert!((tone_with(BASE_GAIN, TONE_C, TONE_K, BASE_GAIN) - 1.0).abs() < 1e-5);
        assert_eq!(tone(0.0), 0.0);
        assert_eq!(tone(BASE_GAIN * 4.0), 1.0, "brighter than white clamps");
        // Monotonic over the range a pixel can reach.
        let mut last = 0.0;
        for i in 1..=4000 {
            let v = tone(BASE_GAIN * i as f32 / 1000.0);
            assert!(v >= last);
            last = v;
        }
    }

    /// The fitted curve in `f64`, and its slope.
    fn hill(x: f64) -> f64 {
        let (c, kc, w) = (TONE_C as f64, TONE_KC as f64, TONE_W as f64);
        let xc = x.powf(c);
        w * xc / (xc + kc)
    }

    fn hill_slope(x: f64) -> f64 {
        let (c, kc, w) = (TONE_C as f64, TONE_KC as f64, TONE_W as f64);
        let xc = x.powf(c);
        w * c * x.powf(c - 1.0) * kc / ((xc + kc) * (xc + kc))
    }

    /// The shoulder: the fitted curve exactly below the knee, which is where
    /// that curve reaches 0.75 encoded; the fitted curve's value and slope at
    /// the knee; display white at `TONE_WHITE` = `SCENE_WHITE · BASE_GAIN`,
    /// reached nearly flat; and the constants the shader is handed agree
    /// with each other.
    #[test]
    fn the_shoulder_joins_the_fitted_curve_and_reaches_white_flat() {
        let k = TONE_KNEE as f64;
        assert!((crate::grade::linear_to_srgb(TONE_KNEE_Y) - 0.75).abs() < 1e-4);
        assert!((hill(k) - TONE_KNEE_Y as f64).abs() < 1e-6, "{}", hill(k));
        assert!(
            (hill_slope(k) - TONE_KNEE_D as f64).abs() < 1e-5,
            "{}",
            hill_slope(k)
        );
        // Where the hyperbola meets 1: D·u / (1 + D·u/A) = 1 − Y.
        let (y, d, a) = (TONE_KNEE_Y as f64, TONE_KNEE_D as f64, TONE_SHOULDER as f64);
        let white = k + (1.0 - y) * a / (d * (a - (1.0 - y)));
        assert!(
            (white - TONE_WHITE as f64).abs() < 1e-4,
            "TONE_WHITE should be {white}"
        );
        assert!((TONE_WHITE - SCENE_WHITE * BASE_GAIN).abs() < 1e-4);
        assert_eq!(tone(TONE_WHITE + 1e-3), 1.0);
        assert!(tone(TONE_WHITE * 0.99) < 1.0);
        // Under the knee, the fitted curve exactly.
        for i in 0..=1000 {
            let x = TONE_KNEE * i as f32 / 1000.0;
            let fitted = (TONE_W * x.powf(TONE_C) / (x.powf(TONE_C) + TONE_KC)).clamp(0.0, 1.0);
            assert_eq!(tone(x), fitted, "{x}");
        }
        // No step and no corner at the knee: the slopes either side agree.
        let h = 1e-3f32;
        let below = (tone(TONE_KNEE) - tone(TONE_KNEE - h)) / h;
        let above = (tone(TONE_KNEE + h) - tone(TONE_KNEE)) / h;
        assert!((tone(TONE_KNEE + 1e-6) - tone(TONE_KNEE)).abs() < 1e-5);
        assert!((below - above).abs() < 0.01, "{below} vs {above}");
        // Flat at white: under a fortieth of the knee's slope just before it.
        let end = (tone(TONE_WHITE - h) - tone(TONE_WHITE - 2.0 * h)) / h;
        assert!(end < TONE_KNEE_D / 30.0, "{end}");
        // The reference white is a little under display white now: 247 of
        // 255 encoded.
        let r = crate::grade::linear_to_srgb(tone(BASE_GAIN)) * 255.0;
        assert!((246.5..247.5).contains(&r), "{r}");
    }

    /// The fitted front end's clip: a reference-white pixel is the same
    /// neutral at exposure 0 whatever the white balance — the tone curve's
    /// value at the reference white, a little under display white since the
    /// shoulder.
    #[test]
    fn reference_white_is_neutral_in_the_fitted_front_end() {
        let m = matrix_60d();
        for (t, g) in [(0.0, 0.0), (-3.0, 0.0), (3.0, 2.0), (1.0, -3.0)] {
            let wb = white_balance([2.0, 1.0, 1.7], t, g);
            let out = front([1.0, 1.0, 1.0], wb, &m, 0.0);
            for v in out {
                assert!((v - tone(BASE_GAIN)).abs() < 1e-5, "{t} {g}: {out:?}");
            }
        }
        // Black is black.
        assert_eq!(
            front([0.0; 3], white_balance([2.0, 1.0, 1.7], 0.0, 0.0), &m, 0.0),
            [0.0; 3]
        );
    }

    #[test]
    fn the_smallest_multiplier_is_one() {
        let wb = white_balance([2.0, 1.0, 1.5], 0.0, 0.0);
        assert_eq!(wb, [2.0, 1.0, 1.5]);
        let wb = white_balance([2.0, 1.0, 1.5], -3.0, 0.0);
        assert!(wb.iter().cloned().fold(f32::MAX, f32::min) == 1.0);
        assert!(wb[0] == 1.0, "cooler: red is now the smallest, {wb:?}");
        // Out-of-range sliders are held at ±3, so no multiplier goes negative.
        assert_eq!(
            white_balance([2.0, 1.0, 1.5], 9.0, 9.0),
            white_balance([2.0, 1.0, 1.5], 3.0, 3.0)
        );
    }

    fn matrix_60d() -> [[f32; 3]; 3] {
        let body = crate::cr2::find_body(0x8000_0287, "Canon EOS 60D").expect("60D");
        cam_to_srgb(&body.xyz_to_cam)
    }

    /// A cheap deterministic stream in 0…1.
    fn rng(seed: u64) -> impl FnMut() -> f32 {
        let mut s = seed;
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 40) as f32 / (1u64 << 24) as f32
        }
    }

    /// Below the reference white the develop's front end is the fitted one,
    /// bit for bit: no desaturation, no recovery, the same matrix and tone.
    #[test]
    fn under_reference_white_the_develop_is_the_fitted_front_end() {
        let m = matrix_60d();
        let as_shot = [2.1, 1.0, 1.6];
        let clip = [1.1068; 3];
        let dev = develop_params_for(as_shot, clip, m, 0.0, 0.0, 0.0, 0.0);
        let wb = white_balance(as_shot, 0.0, 0.0);
        let mut r = rng(7);
        let mut checked = 0;
        for _ in 0..200_000 {
            let cam = [r() * 0.6, r(), r() * 0.7];
            if (0..3).any(|c| cam[c] * wb[c] >= 1.0) {
                continue;
            }
            assert_eq!(
                develop_front(cam, 0.0, &dev),
                front(cam, wb, &m, 0.0),
                "{cam:?}"
            );
            checked += 1;
        }
        assert!(checked > 100_000);
    }

    /// The ceiling is the as-shot neutral, and its lowest channel relative to
    /// its clip is exactly at the clip.
    #[test]
    fn the_ceiling_is_the_as_shot_neutral_at_the_clip() {
        let as_shot = [2.1, 1.0, 1.6];
        let clip = [1.1, 1.05, 1.2];
        let top = ceiling(clip, as_shot);
        let balanced = [0, 1, 2].map(|c| top[c] * as_shot[c]);
        assert!(
            (balanced[0] - balanced[1]).abs() < 1e-5 && (balanced[1] - balanced[2]).abs() < 1e-5
        );
        let nearest = (0..3).map(|c| top[c] / clip[c]).fold(f32::MAX, f32::min);
        assert!((nearest - 1.0).abs() < 1e-6, "{top:?}");
        assert!((0..3).all(|c| top[c] >= clip[c] - 1e-6));
    }

    /// A blown pixel is neutral at every white balance in the sliders' range
    /// and white at exposure 0 — rebuilt at the ceiling, and also rebuilt
    /// with an edge's colour (a pale sky, a low sun) at the dimmest level
    /// that colour can be wholly clipped at, however little of that colour
    /// was invented. At highlights −1 the ceiling lifted by `FILL_LIFT` lands
    /// on display white exactly and the ceiling itself just under it. Far
    /// enough down the invented middle of a blown area is grey, and pixels
    /// climbing to it never turn magenta or cyan: their colour only ever
    /// closes on grey.
    #[test]
    fn a_blown_pixel_is_neutral_at_any_white_balance() {
        let m = matrix_60d();
        let as_shot = [2.1, 1.0, 1.6];
        let clip = [1.1068; 3];
        let top = ceiling(clip, as_shot);
        let lifted = top.map(|v| v * (1.0 + FILL_LIFT));
        let at_level = |e: [f32; 3]| {
            let s = e[0] + e[1] + e[2];
            let e = e.map(|v| v / s);
            let lowest = (0..3).map(|c| clip[c] / e[c]).fold(0.0f32, f32::max);
            e.map(|v| v * lowest)
        };
        // Chromaticities read off real 60D frames: a blue sky and the warm
        // ring around a low sun.
        let edges = [at_level([0.20, 0.44, 0.36]), at_level([0.32, 0.49, 0.18])];
        let steps = [-3.0, -1.5, 0.0, 1.5, 3.0];
        for t in steps {
            for g in steps {
                let dev = develop_params_for(as_shot, clip, m, t, g, 0.0, 0.0);
                for invented in [0.0, 0.5, 1.0] {
                    for cam in [top, lifted, edges[0], edges[1]] {
                        let out = develop_front(cam, invented, &dev);
                        assert!(out.iter().all(|&v| v == 1.0), "{t} {g} {cam:?}: {out:?}");
                    }
                }
                let rec = develop_params_for(as_shot, clip, m, t, g, 0.0, -1.0);
                let lin = {
                    let x = [0, 1, 2].map(|c| lifted[c] * rec.wb[c]);
                    let l = rec.m.map(|r| r[0] * x[0] + r[1] * x[1] + r[2] * x[2]);
                    l[0] * LUMA[0] + l[1] * LUMA[1] + l[2] * LUMA[2]
                };
                let out = develop_front(lifted, 1.0, &rec);
                assert!(
                    (out[0] - out[1]).abs() < 1e-5 && (out[1] - out[2]).abs() < 1e-5,
                    "{t} {g}: {out:?}"
                );
                // Recovery puts the lifted ceiling on the tone curve's white.
                if lin > SCENE_WHITE {
                    assert!((out[0] - 1.0).abs() < 1e-4, "{t} {g}: {out:?}");
                }
                let out = develop_front(top, 1.0, &rec);
                assert!(out[0] < 1.0 && out[0] > 0.97, "{t} {g}: {out:?}");
                assert!(
                    (out[0] - out[1]).abs() < 1e-5 && (out[1] - out[2]).abs() < 1e-5,
                    "{t} {g}: {out:?}"
                );
                // Far enough down, the invented ceiling is grey, not tinted.
                // (At three on both sliders it is six times the reference.)
                let dark = develop_params_for(as_shot, clip, m, t, g, -4.0, 0.0);
                let out = develop_front(top, 1.0, &dark);
                assert!(out[0] < 1.0, "{t} {g}: {out:?}");
                assert!(
                    (out[0] - out[1]).abs() < 1e-5 && (out[1] - out[2]).abs() < 1e-5,
                    "{t} {g}: {out:?}"
                );
                // A pixel climbing from a pale colour to the invented
                // ceiling: its spread between channels never grows on the
                // way.
                let pale = [top[0] * 0.5, top[1] * 0.45, top[2] * 0.5];
                let mut last = f32::MAX;
                for k in 0..=20 {
                    let f = k as f32 / 20.0;
                    let cam = [0, 1, 2].map(|c| pale[c] + (top[c] - pale[c]) * f);
                    let out = develop_front(cam, 1.0, &dark);
                    let spread = out[0].max(out[1]).max(out[2]) - out[0].min(out[1]).min(out[2]);
                    if f > 0.6 {
                        assert!(
                            spread <= last + 1e-4,
                            "{t} {g} at {f}: {spread} after {last}"
                        );
                    }
                    last = spread;
                }
            }
        }
    }

    /// Highlights −1 compresses only above the knee, keeps the order of
    /// everything, and leaves the shadows exactly alone.
    #[test]
    fn recovery_only_touches_the_highlights_and_keeps_their_order() {
        let m = matrix_60d();
        let as_shot = [2.1, 1.0, 1.6];
        let clip = [1.1068; 3];
        let plain = develop_params_for(as_shot, clip, m, 0.0, 0.0, 0.0, 0.0);
        let rec = develop_params_for(as_shot, clip, m, 0.0, 0.0, 0.0, -1.0);
        let n = as_shot.map(|v| 1.0 / v);
        let mut last = -1.0;
        for k in 0..=400 {
            let l = k as f32 / 400.0 * 2.4;
            let cam = n.map(|v| v * l);
            let a = develop_front(cam, 0.0, &plain);
            let b = develop_front(cam, 0.0, &rec);
            if l * as_shot[0] / 1.0 <= RECOVERY_KNEE * 0.99 {
                assert_eq!(a, b, "{l}");
            }
            assert!(b[1] >= last, "{l}: {} < {last}", b[1]);
            assert!(b[1] <= a[1] + 1e-6);
            last = b[1];
        }
    }

    /// With nothing pulled down — exposure 0 or above, no recovery — how much
    /// of a pixel was invented changes nothing, bit for bit: the
    /// desaturation is the one the front end always had. Pulled down, a
    /// measured pixel near the top gets its own colour back, and an invented
    /// one stays as grey as it was.
    #[test]
    fn pulling_down_lets_measured_colour_back() {
        let m = matrix_60d();
        let as_shot = [2.1, 1.0, 1.6];
        let clip = [1.1068; 3];
        let top = ceiling(clip, as_shot);
        let spread = |o: [f32; 3]| o[0].max(o[1]).max(o[2]) - o[0].min(o[1]).min(o[2]);
        let mut r = rng(11);
        let mut near_top = 0;
        for (t, g) in [(0.0, 0.0), (-2.0, 1.0), (2.5, -3.0)] {
            for exposure in [0.0, 0.5, 1.5] {
                let dev = develop_params_for(as_shot, clip, m, t, g, exposure, 0.0);
                for _ in 0..20_000 {
                    let cam = top.map(|v| v * (0.3 + 0.9 * r()));
                    let a = develop_front(cam, 0.0, &dev);
                    assert_eq!(a, develop_front(cam, 1.0, &dev), "{cam:?}");
                    assert_eq!(a, develop_front(cam, 0.37, &dev), "{cam:?}");
                    if (0..3).any(|c| cam[c] / top[c] > dev.desat_from) {
                        near_top += 1;
                    }
                }
            }
        }
        assert!(near_top > 10_000);
        // A warm pixel the sensor measured, bright enough to be desaturated
        // at neutral: pulled down a stop and a half, the measured one keeps
        // its colour and the invented one does not.
        let warm = [top[0] * 0.95, top[1] * 0.4, top[2] * 0.3];
        let neutral = develop_params_for(as_shot, clip, m, 0.0, 0.0, 0.0, 0.0);
        let down = develop_params_for(as_shot, clip, m, 0.0, 0.0, -1.5, -1.0);
        let at_neutral = develop_front(warm, 0.0, &neutral);
        let measured = develop_front(warm, 0.0, &down);
        let invented = develop_front(warm, 1.0, &down);
        let undesaturated = develop_front(
            warm,
            0.0,
            &Develop {
                desat_from: 0.999,
                ..down
            },
        );
        assert!(
            (spread(measured) - spread(undesaturated)).abs() < 1e-5,
            "{measured:?} vs {undesaturated:?}"
        );
        assert!(
            spread(invented) < spread(measured) * 0.5,
            "{invented:?} vs {measured:?}"
        );
        assert!(
            spread(measured) > spread(at_neutral),
            "{measured:?} vs {at_neutral:?}"
        );
    }

    /// A pile of photosites at the top of each channel's histogram is the
    /// clip; a file without one keeps the maker note's level, raised past
    /// anything brighter than it.
    #[test]
    fn the_clip_is_the_pile_at_the_top_of_the_histogram() {
        let (rw, rh) = (64usize, 48usize);
        let area = Area {
            left: 0,
            top: 0,
            width: rw as u32,
            height: rh as u32,
        };
        let black = [2048.0; 4];
        let white = 13926u16;
        let mut r = rng(3);
        let mut raw: Vec<u16> = (0..rw * rh)
            .map(|_| 2048 + (r() * 10000.0) as u16)
            .collect();
        assert_eq!(sensor_clip(&raw, rw, area, RGGB, black, white), [1.0; 3]);
        // One photosite above the stated white, alone: a level the data
        // exceeds is not a clip.
        raw[5] = 14100;
        let c = sensor_clip(&raw, rw, area, RGGB, black, white);
        assert!(
            (c[1] - (14101.0 - 2048.0) / (13926.0 - 2048.0)).abs() < 1e-5,
            "{c:?}"
        );
        // A pile at 15197 in the greens alone: every channel shares it.
        for i in (0..rw * rh).step_by(7) {
            let (x, y) = (i % rw, i / rw);
            if RGGB[(y & 1) * 2 + (x & 1)] == 1 {
                raw[i] = 15197;
            }
        }
        let c = sensor_clip(&raw, rw, area, RGGB, black, white);
        let want = (15195.0 - 2048.0) / (13926.0 - 2048.0);
        for v in c {
            assert!((v - want).abs() < 1e-5, "{c:?}");
        }
    }

    /// Reconstruction: a green channel clipped across the middle of a smooth
    /// pale-blue gradient is rebuilt from red and blue at the gradient's own
    /// colour; a wholly clipped patch is filled at or above the clip, with
    /// the gradient's colour at its edge fading to the as-shot neutral at
    /// the ceiling or above inside it; nothing measured moves, and nothing
    /// clipped goes down.
    #[test]
    fn clipped_channels_are_rebuilt_from_the_ones_that_were_not() {
        let (w, h) = (96usize, 64usize);
        let as_shot = [2.0, 1.0, 1.5];
        let clip = [1.1; 3];
        let colour = [0.55, 1.0, 0.8]; // a pale sky, in camera terms
        let mut cam = vec![0u16; w * h * 4];
        let mut truth = vec![[0f32; 3]; w * h];
        for y in 0..h {
            for x in 0..w {
                let l = 0.4 + 1.2 * x as f32 / w as f32; // 0.4 … 1.6
                let mut v = colour.map(|c| c * l);
                if y >= 48 && x >= 72 {
                    v = [2.0; 3]; // everything clipped
                }
                truth[y * w + x] = v;
                for c in 0..3 {
                    let m = v[c].min(clip[c]);
                    cam[(y * w + x) * 4 + c] = (m * CAM_ONE + 0.5) as u16;
                }
                cam[(y * w + x) * 4 + 3] = u16::MAX;
            }
        }
        let before = cam.clone();
        reconstruct(&mut cam, w, h, clip, as_shot);
        let top = ceiling(clip, as_shot);
        let neutral = neutral_chroma(as_shot);
        let chroma = |v: [f32; 3]| {
            let s = v[0] + v[1] + v[2];
            v.map(|c| c / s)
        };
        let sky = chroma(colour);
        let off = |v: [f32; 3], from: [f32; 3]| {
            let q = chroma(v);
            (0..3)
                .map(|c| (q[c] - from[c]).abs())
                .fold(0.0f32, f32::max)
        };
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let got = [0, 1, 2].map(|c| cam[i + c] as f32 / CAM_ONE);
                let was = [0, 1, 2].map(|c| before[i + c] as f32 / CAM_ONE);
                for c in 0..3 {
                    assert!(
                        got[c] >= was[c] - 1.0 / CAM_ONE,
                        "({x},{y}) {c}: {got:?} < {was:?}"
                    );
                    if was[c] < clip[c] * RECON_FROM {
                        assert_eq!(cam[i + c], before[i + c], "({x},{y}) {c} was measured");
                    }
                }
                let t = truth[y * w + x];
                if y >= 48 && x >= 72 {
                    // Inside the blown patch: every channel at its clip or
                    // above, and no brighter than the ceiling lifted.
                    for c in 0..3 {
                        assert!(got[c] >= clip[c] - 2e-3, "({x},{y}): {got:?}");
                        assert!(
                            got[c] <= top[c] * (1.0 + FILL_LIFT) * 1.3,
                            "({x},{y}): {got:?}"
                        );
                    }
                    let from_neutral = off(got, neutral);
                    if x >= 86 && y >= 58 {
                        // Far from the edge: the as-shot neutral, at the
                        // ceiling or above, and almost all made up.
                        assert!(from_neutral < 0.01, "({x},{y}): {got:?}");
                        assert!(got[1] >= top[1] - 2e-3, "({x},{y}): {got:?} vs {top:?}");
                        assert!(cam[i + 3] < 16384, "({x},{y}): alpha {}", cam[i + 3]);
                    } else if y >= 54 && x < 80 {
                        // From the edge in, the sky's colour fades: each
                        // pixel at least as near the neutral as the one
                        // before it, and the edge itself well off it, toward
                        // the sky.
                        let before = [0, 1, 2].map(|c| cam[i - 4 + c] as f32 / CAM_ONE);
                        if x > 72 {
                            assert!(from_neutral <= off(before, neutral) + 1e-3, "({x},{y})");
                        } else {
                            let q = chroma(got);
                            let toward: f32 = (0..3)
                                .map(|c| (q[c] - neutral[c]) * (sky[c] - neutral[c]))
                                .sum();
                            assert!(from_neutral > 0.008 && toward > 0.0, "({x},{y}): {got:?}");
                        }
                    }
                } else if y < 46 || x < 70 {
                    assert_eq!(cam[i + 3], u16::MAX, "({x},{y}) is not blown");
                }
                if y < 40 && t[1] > clip[1] && t[0] < clip[0] * RECON_FROM {
                    // Only green clipped: rebuilt close to the truth.
                    assert!(
                        (got[1] - t[1]).abs() / t[1] < 0.03,
                        "({x},{y}): {got:?} vs {t:?}"
                    );
                }
            }
        }
    }

    /// A made-up backlit scene, `w × h`: a sky rising smoothly to a blown sun
    /// in the upper middle (a disc of radius about `sun` where every channel
    /// clips, with a warm ring round it a fifth as wide where red and green
    /// have and blue has not), and a dark, saturated red-brown head of hair
    /// across the bottom left whose top edge cuts into the blown disc.
    /// Camera space, clipped at `clip`, alpha 65535 — what the demosaic hands
    /// over.
    fn backlit(w: usize, h: usize, sun: f32, clip: f32) -> Vec<u16> {
        let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.4);
        let mut cam = vec![0u16; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                // Sky: light that rises like 1/d toward the sun, warm near it.
                let l = 0.35 + 2.4 * sun / (d + sun * 0.5);
                let warm = (1.0 - d / (sun * 4.0)).clamp(0.0, 1.0);
                let mut v = [
                    l * (0.45 + 0.25 * warm),
                    l * (0.95 + 0.05 * warm),
                    l * (0.75 - 0.25 * warm),
                ];
                // The hair: below a line through the sun's lower edge, left
                // of the middle.
                if (y as f32) > cy + sun * 0.9 && (x as f32) < cx {
                    v = [0.22, 0.12, 0.06];
                }
                let i = (y * w + x) * 4;
                for c in 0..3 {
                    cam[i + c] = (v[c].min(clip) * CAM_ONE + 0.5) as u16;
                }
                cam[i + 3] = u16::MAX;
            }
        }
        cam
    }

    /// The fill changes nothing it should not: every pixel whose clipped
    /// weights leave it not wholly clipped comes out sample for sample —
    /// alpha included — as the reconstruction before the fill made it; and
    /// a wholly clipped one is never made dimmer than the clip.
    #[test]
    fn the_fill_touches_only_what_clipped_everywhere() {
        let (w, h) = (240usize, 160usize);
        let clip = [1.1068; 3];
        let as_shot = [2.1, 1.0, 1.6];
        let cam = backlit(w, h, 24.0, clip[0]);
        let mut with = cam.clone();
        let mut without = cam.clone();
        rebuild(&mut with, w, h, clip, as_shot, true);
        rebuild(&mut without, w, h, clip, as_shot, false);
        let inv_clip = clip.map(|c| 1.0 / (c * CAM_ONE));
        let (mut kept, mut filled) = (0, 0);
        for i in 0..w * h {
            let p = &cam[i * 4..][..3];
            let total: f32 = (0..3)
                .map(|c| 1.0 - smoothstep(RECON_FROM, RECON_TO, p[c] as f32 * inv_clip[c]))
                .sum();
            if smoothstep(0.0, 1.0, total) >= 1.0 {
                assert_eq!(with[i * 4..][..4], without[i * 4..][..4], "pixel {i}");
                kept += 1;
            } else {
                for c in 0..3 {
                    assert!(with[i * 4 + c] as f32 >= p[c] as f32 - 1.0, "pixel {i}");
                }
                filled += 1;
            }
        }
        assert!(kept > 1000 && filled > 500, "{kept} {filled}");
    }

    /// The blown sun is filled with the warm ring's colour at its edge and
    /// the as-shot neutral in its middle, smoothly — no step between
    /// neighbouring pixels anywhere in it bigger than a slow gradient makes
    /// — and the dark hair hard against it lends it none of its colour.
    #[test]
    fn a_blown_sun_takes_the_colour_of_its_edge_and_not_of_the_hair() {
        let (w, h) = (480usize, 320usize);
        let clip = [1.1068; 3];
        let as_shot = [2.1, 1.0, 1.6];
        let sun = 60.0;
        let mut cam = backlit(w, h, sun, clip[0]);
        let before = cam.clone();
        reconstruct(&mut cam, w, h, clip, as_shot);
        let neutral = neutral_chroma(as_shot);
        let chroma = |i: usize| {
            let p = [0, 1, 2].map(|c| cam[i * 4 + c] as f32);
            let s = p[0] + p[1] + p[2];
            p.map(|c| c / s)
        };
        let blown = |i: usize| (0..3).all(|c| before[i * 4 + c] as f32 >= clip[c] * CAM_ONE - 1.0);
        let (cx, cy) = (w / 2, (h as f32 * 0.4) as usize);
        // The middle of the sun is the neutral.
        let mid = chroma(cy * w + cx);
        assert!(
            (0..3).all(|c| (mid[c] - neutral[c]).abs() < 0.01),
            "{mid:?} vs {neutral:?}"
        );
        // Just inside its upper edge, the colour of the ring just outside it
        // as the reconstruction rebuilt it — warm, more red than the
        // neutral — or more than half the way there from the neutral.
        let mut y = cy;
        while y > 0 && blown((y - 1) * w + cx) {
            y -= 1;
        }
        let (edge, ring) = (chroma((y + 2) * w + cx), chroma((y - 3) * w + cx));
        let off =
            |a: [f32; 3], b: [f32; 3]| (0..3).map(|c| (a[c] - b[c]).abs()).fold(0.0, f32::max);
        assert!(edge[0] > neutral[0] + 0.01, "{edge:?}");
        assert!(
            off(edge, ring) < off(ring, neutral) * 0.5,
            "{edge:?} {ring:?}"
        );
        // Along the hair's top edge, the blown sky just above it is no
        // redder than the sun's own edge at the same height on the right,
        // away from the hair.
        let hair_top = (cy as f32 + sun * 0.9) as usize + 1;
        for x in (cx - 40..cx - 4).step_by(6) {
            let above = (hair_top - 2) * w + x;
            if !blown(above) {
                continue;
            }
            let mirror = (hair_top - 2) * w + (2 * cx - x);
            let (a, b) = (chroma(above), chroma(mirror));
            assert!(a[0] <= b[0] + 0.01, "({x}): {a:?} vs {b:?}");
        }
        // Smooth: neighbouring blown pixels differ by little in chroma and
        // level — past the pixel or two at the edge where the estimate hands
        // over to the fill.
        for y in 3..h - 3 {
            for x in 3..w - 3 {
                let i = y * w + x;
                if ![i, i - 3, i + 3, i - 3 * w, i + 3 * w]
                    .iter()
                    .all(|&j| blown(j))
                {
                    continue;
                }
                // Slopes no steeper than the fade and the lift over the
                // reach make them (the chroma here is at most 0.1 off the
                // neutral), and no kink: the pyramid's cells would show as a
                // jump in the second difference at their edges.
                // (The kinks are looked for only out of reach of the walls,
                // two cells, where the spline reads nothing but the field.)
                let reach = FILL_REACH * w as f32;
                let inside = x >= 8 && y >= 8 && x + 8 < w && y + 8 < h && {
                    let k = 8 * w;
                    [
                        i - 8,
                        i + 8,
                        i - k,
                        i + k,
                        i - k - 8,
                        i - k + 8,
                        i + k - 8,
                        i + k + 8,
                    ]
                    .iter()
                    .all(|&j| blown(j))
                };
                for step in [1, w] {
                    let (a, b, n) = (chroma(i), chroma(i - step), chroma(i + step));
                    for c in 0..3 {
                        assert!(
                            (a[c] - b[c]).abs() < 0.15 / reach,
                            "({x},{y}): {a:?} vs {b:?}"
                        );
                        let at = |j: usize| cam[j * 4 + c] as f32;
                        let (p, q, m) = (at(i), at(i - step), at(i + step));
                        assert!(
                            (p - q).abs() / p < FILL_LIFT / reach,
                            "({x},{y}) {c}: {p} vs {q}"
                        );
                        if inside {
                            let bend = b[c] - 2.0 * a[c] + n[c];
                            assert!(bend.abs() < 0.002, "({x},{y}): {b:?} {a:?} {n:?}");
                            assert!(
                                (q - 2.0 * p + m).abs() / p < 0.004,
                                "({x},{y}) {c}: {q} {p} {m}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_picture_with_nothing_near_the_clip_is_not_touched() {
        let raw = synthetic(40, 30, Orientation::Normal);
        let mut cam: Vec<u16> = raw.cam.iter().map(|&v| v.min(10000)).collect();
        let before = cam.clone();
        reconstruct(&mut cam, 40, 30, [1.0; 3], raw.wb_as_shot);
        assert_eq!(cam, before);
    }

    /// The locus and its inverse agree, and the correlated colour
    /// temperature of D65's white point is D65's.
    #[test]
    fn the_planckian_locus_round_trips() {
        for t in [
            2000.0, 2856.0, 3200.0, 4000.0, 5000.0, 6500.0, 9000.0, 15000.0,
        ] {
            let (x, y) = planck_xy(t);
            let back = cct_from_xy(x, y);
            assert!((back - t).abs() / t < 1e-3, "{t}: {back}");
        }
        let d65 = cct_from_xy(0.31271, 0.32902);
        assert!((d65 - 6504.0).abs() < 15.0, "{d65}");
        // McCamy's approximation, as a second opinion near daylight.
        let (x, y) = (0.31271, 0.32902);
        let n = (x - 0.3320) / (0.1858 - y);
        let mccamy = 449.0 * n * n * n + 3525.0 * n * n + 6823.3 * n + 5520.33;
        assert!((d65 - mccamy).abs() < 10.0, "{d65} vs {mccamy}");
    }

    /// A white balance whose neutral is the camera's response to D65 white
    /// reads as 6504 K; the temperature slider raises the reading; and
    /// `temperature_for_kelvin` finds the slider for any kelvin in reach.
    #[test]
    fn kelvin_follows_the_white_balance() {
        let body = crate::cr2::find_body(0x8000_0287, "Canon EOS 60D").expect("60D");
        let c = body.xyz_to_cam.map(|v| v as f64 / 10000.0);
        let d65 = [0.95047, 1.0, 1.08883];
        let n: [f64; 3] = std::array::from_fn(|i| (0..3).map(|j| c[i * 3 + j] * d65[j]).sum());
        let wb = [n[1] / n[0], 1.0, n[1] / n[2]].map(|v| v as f32);
        let k = neutral_kelvin(&body.xyz_to_cam, wb);
        assert!((k - 6504.0).abs() < 20.0, "{k}");

        let mut raw = synthetic(8, 8, Orientation::Normal);
        raw.wb_as_shot = wb;
        let mut last = 0.0;
        for i in -12..=12 {
            let t = i as f32 / 4.0;
            let k = kelvin(&raw, t, 0.0);
            // Strictly rising, except where it is held at the locus's ends:
            // the slider's gains reach far past both — the cool end asks for
            // redder light than 1667 K, and the warm end, from this neutral,
            // for bluer than 25000 K by t = 1.5.
            assert!(
                k > last || k <= 1667.5 || k >= 24999.0,
                "{t}: {k} after {last}"
            );
            last = k;
        }
        for k in [3500.0, 5000.0, 6504.0, 8000.0] {
            for tint in [-1.0, 0.0, 1.0] {
                let t = temperature_for_kelvin(&raw, k, tint);
                let back = kelvin(&raw, t, tint);
                assert!((back - k).abs() < 2.0, "{k} {tint}: {t} → {back}");
            }
        }
        assert_eq!(temperature_for_kelvin(&raw, 100_000.0, 0.0), 3.0);
        assert_eq!(temperature_for_kelvin(&raw, 500.0, 0.0), -3.0);
    }

    #[test]
    fn the_noise_model_scales_with_iso_and_the_mask() {
        let black = [2048.0; 4];
        let range = 13926.0 - 2048.0;
        let at100 = noise_model(100, [MASK_SIGMA_100 * range; 4], black, 13926);
        assert!((at100[0] - NOISE_SHOT_100).abs() < 1e-12);
        assert!((at100[1] - NOISE_READ_100).abs() / NOISE_READ_100 < 1e-3);
        let at1600 = noise_model(1600, [MASK_SIGMA_100 * range * 3.0; 4], black, 13926);
        assert!((at1600[0] - 16.0 * NOISE_SHOT_100).abs() < 1e-9);
        assert!((at1600[1] - 9.0 * NOISE_READ_100).abs() / NOISE_READ_100 < 1e-2);
        // No ISO is ISO 100; a silent mask falls back to the square law.
        assert_eq!(
            noise_model(0, [0.0; 4], black, 13926),
            [NOISE_SHOT_100, NOISE_READ_100]
        );
        let quiet = noise_model(400, [0.0; 4], black, 13926);
        assert!((quiet[1] - 16.0 * NOISE_READ_100).abs() < 1e-12);
    }

    #[test]
    fn the_mirror_never_changes_parity() {
        for n in [3usize, 4, 5, 10] {
            for i in -2..n as isize + 2 {
                let m = mirror(i, n);
                assert!(m < n);
                assert_eq!(m as isize & 1, i & 1, "n {n} i {i}");
            }
        }
    }

    /// A sensor whose every red photosite reads R, every green G and every
    /// blue B. Demosaiced, every output pixel must be exactly (R, G, B) — at
    /// every picture offset, edges included. A wrong phase swaps channels,
    /// and a mirror that changed parity would smear them at the border.
    #[test]
    fn a_flat_colour_demosaics_flat_at_every_phase() {
        let (rw, rh) = (24usize, 16usize);
        for cfa in [RGGB, GBRG] {
            let raw: Vec<u16> = (0..rw * rh)
                .map(|i| [1000u16, 2000, 3000][cfa[((i / rw) & 1) * 2 + ((i % rw) & 1)] as usize])
                .collect();
            for (left, top) in [(2, 2), (3, 2), (2, 3), (3, 3)] {
                let area = Area {
                    left,
                    top,
                    width: 11,
                    height: 9,
                };
                let out = demosaic(&raw, rw, area, cfa, [0.0; 4], CAM_ONE as u16);
                for (i, px) in out.as_chunks::<4>().0.iter().enumerate() {
                    assert_eq!(
                        *px,
                        [1000, 2000, 3000, u16::MAX],
                        "cfa {cfa:?} at ({left},{top}) pixel {i}"
                    );
                }
            }
        }
    }

    /// Malvar–He–Cutler reproduces a linear ramp exactly away from the
    /// edges: the bilinear part is exact on a plane, and the Laplacian
    /// correction is zero on one. Run for both sensor patterns at all four
    /// picture offsets, so the picture starts on each of the four phases
    /// (red, green in red's row, green in blue's row, blue) twice.
    #[test]
    fn a_linear_ramp_is_reproduced_exactly() {
        let (rw, rh) = (22usize, 16usize);
        // In full-sensor coordinates, so a picture offset moves the ramp
        // under the picture rather than with it.
        let plane = |c: usize, x: usize, y: usize| -> u16 {
            (1000 + 3000 * c + 37 * x + 53 * y * (c + 1)) as u16
        };
        for cfa in [RGGB, GBRG] {
            let raw: Vec<u16> = (0..rw * rh)
                .map(|i| {
                    let (x, y) = (i % rw, i / rw);
                    plane(cfa[(y & 1) * 2 + (x & 1)] as usize, x, y)
                })
                .collect();
            for (left, top) in [(0usize, 0usize), (1, 0), (0, 1), (1, 1)] {
                let (w, h) = (rw - 2, rh - 2);
                let area = Area {
                    left: left as u32,
                    top: top as u32,
                    width: w as u32,
                    height: h as u32,
                };
                let out = demosaic(&raw, rw, area, cfa, [0.0; 4], CAM_ONE as u16);
                for y in 2..h - 2 {
                    for x in 2..w - 2 {
                        let px = &out[(y * w + x) * 4..][..3];
                        for (c, &v) in px.iter().enumerate() {
                            assert_eq!(
                                v,
                                plane(c, left + x, top + y),
                                "cfa {cfa:?} at ({left},{top}): ({x},{y}) channel {c}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Black subtraction and white normalization: black is 0, white is
    /// `CAM_ONE`, and each 2 × 2 position uses its own black.
    #[test]
    fn levels_normalize_each_position_separately() {
        let (w, h) = (8usize, 8usize);
        let black = [100.0, 110.0, 120.0, 130.0];
        let raw: Vec<u16> = (0..w * h)
            .map(|i| black[((i / w) & 1) * 2 + ((i % w) & 1)] as u16)
            .collect();
        let area = Area {
            left: 0,
            top: 0,
            width: 8,
            height: 8,
        };
        let out = demosaic(&raw, w, area, RGGB, black, 4000);
        assert!(out.as_chunks::<4>().0.iter().all(|p| p[..3] == [0, 0, 0]));
        let white = vec![4000u16; w * h];
        let out = demosaic(&white, w, area, RGGB, black, 4000);
        let one = CAM_ONE as u16;
        assert!(out.as_chunks::<4>().0.iter().all(|p| p[..3] == [one; 3]));
    }

    /// The synthetic CR2 in `cr2::tests`, written to disk and taken all the
    /// way through `decode` and `develop_neutral`.
    #[test]
    fn a_synthetic_cr2_develops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("shot.cr2");
        std::fs::write(
            &path,
            crate::cr2::tests::cr2_file(&crate::cr2::tests::Spec::default()),
        )
        .expect("write");
        let raw = decode(&path).expect("decode");
        assert_eq!((raw.width, raw.height), (36, 20));
        assert_eq!(raw.cam.len(), 36 * 20 * 4);
        assert_eq!(raw.orientation, Orientation::Rotate270);
        // The synthetic sensor reads 3000 / 6000 / 9000 above black for R, G
        // and B, plus a ramp of at most 35 along the row.
        let white = (crate::cr2::tests::WHITE - crate::cr2::tests::BLACK) as f32;
        for px in raw.cam.as_chunks::<4>().0 {
            for (c, &v) in px[..3].iter().enumerate() {
                let want = 3000.0 * (c as f32 + 1.0) / white * CAM_ONE;
                assert!(
                    (v as f32 - want).abs() <= 36.0 / white * CAM_ONE + 1.0,
                    "{px:?}"
                );
            }
        }
        let rgba = develop_neutral(&raw);
        assert_eq!(rgba.len(), 36 * 20 * 4);
        assert!(rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }

    /// A develop asked to stop stops at the next stage it reaches — after
    /// the read, after the lossless decode, after the demosaic — with
    /// `Cancelled` rather than a refusal, and one never asked runs to the
    /// end having asked at each of the three.
    #[test]
    fn a_cancelled_develop_stops_between_stages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("shot.cr2");
        std::fs::write(
            &path,
            crate::cr2::tests::cr2_file(&crate::cr2::tests::Spec::default()),
        )
        .expect("write");
        for stop_at in 1..=3 {
            let asked = std::cell::Cell::new(0);
            let cancelled = || {
                asked.set(asked.get() + 1);
                asked.get() >= stop_at
            };
            let got = decode_cancellable(&path, &cancelled);
            assert!(
                matches!(got, Err(crate::DocError::Cancelled)),
                "{stop_at}: {got:?}"
            );
            assert_eq!(asked.get(), stop_at, "stopped at the first yes");
        }
        let asked = std::cell::Cell::new(0);
        let never = || {
            asked.set(asked.get() + 1);
            false
        };
        let raw = decode_cancellable(&path, &never).expect("decode");
        assert_eq!(asked.get(), 3);
        assert_eq!((raw.width, raw.height), (36, 20));
        assert_eq!(
            raw.cam,
            decode(&path).expect("decode").cam,
            "the same develop"
        );
        // A file that is no CR2 is still refused, not cancelled, when nobody
        // asked it to stop.
        let jpeg = dir.path().join("not.cr2");
        std::fs::write(&jpeg, b"\xff\xd8 not a tiff at all").expect("write");
        assert!(!matches!(
            decode_cancellable(&jpeg, &|| false),
            Err(crate::DocError::Cancelled)
        ));
    }

    // ── Real files (`DLV_RAW_DIR`) ──────────────────────────────────────────

    /// The files a real-file test uses: `DLV_RAW_FILES` (comma-separated
    /// names inside `DLV_RAW_DIR`) when set, else `n` spread evenly over the
    /// directory.
    pub(crate) fn chosen(n: usize) -> Vec<PathBuf> {
        let all = crate::cr2::tests::real_files();
        if let Ok(names) = std::env::var("DLV_RAW_FILES") {
            let dir = PathBuf::from(std::env::var_os("DLV_RAW_DIR").expect("DLV_RAW_DIR"));
            return names.split(',').map(|n| dir.join(n.trim())).collect();
        }
        let step = (all.len() / n.max(1)).max(1);
        all.into_iter().step_by(step).take(n).collect()
    }

    fn name(p: &Path) -> String {
        p.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string()
    }

    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn every_cr2_decodes() {
        let files = crate::cr2::tests::real_files();
        assert!(!files.is_empty());
        let mut times = Vec::new();
        for path in &files {
            let t = std::time::Instant::now();
            let raw = decode(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            times.push((t.elapsed(), name(path)));
            assert_eq!(raw.cam.len(), raw.width as usize * raw.height as usize * 4);
        }
        times.sort();
        let total: std::time::Duration = times.iter().map(|t| t.0).sum();
        println!(
            "{} files decoded; min {:?} ({}), max {:?} ({}), mean {:?}",
            times.len(),
            times[0].0,
            times[0].1,
            times[times.len() - 1].0,
            times[times.len() - 1].1,
            total / times.len() as u32
        );
    }

    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn timings() {
        let path = &chosen(1)[0];
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let raw = crate::cr2::read(path).expect("read");
            let read = t.elapsed();
            let t = std::time::Instant::now();
            let cam = demosaic(
                &raw.raw,
                raw.raw_width as usize,
                raw.active,
                raw.cfa,
                raw.black,
                raw.white,
            );
            let mosaic = t.elapsed();
            drop(cam);
            let t = std::time::Instant::now();
            let img = from_cr2(raw);
            let decode = t.elapsed();
            let t = std::time::Instant::now();
            let out = develop_neutral(&img);
            let dev = t.elapsed();
            let flat = crate::grade::Finish {
                sharpen: -1.0,
                denoise: -1.0,
                ..Default::default()
            };
            let t = std::time::Instant::now();
            let _ = crate::grade::develop_still(
                &img,
                &crate::grade::GradeParams::default(),
                &flat,
                crate::grade::Frame::whole(img.width, img.height),
            );
            let bare = t.elapsed();
            // The neutral develop as it was before the detail stages and the
            // headroom: the fitted front end and the encode, per pixel.
            let t = std::time::Instant::now();
            let mut old = vec![0u8; img.cam.len()];
            let wb = white_balance(img.wb_as_shot, 0.0, 0.0);
            let pixels = img.cam.len() / 4;
            crate::par::for_bands(&mut old, 4, pixels, |start, band| {
                for (i, px) in band.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let s = &img.cam[(start + i) * 4..][..3];
                    let c = [s[0] as f32, s[1] as f32, s[2] as f32].map(|v| v / CAM_ONE);
                    let rgb = front_gain(c, wb, &img.cam_to_srgb, BASE_GAIN);
                    for k in 0..3 {
                        px[k] = (crate::grade::linear_to_srgb(rgb[k]) * 255.0 + 0.5) as u16 as u8;
                    }
                }
            });
            let legacy = t.elapsed();
            println!(
                "  the fitted front end and encode alone, as the old neutral develop: {legacy:?}"
            );
            println!(
                "{}: clip {:?}, demosaic alone {mosaic:?}, clip + demosaic + reconstruct {decode:?}, \
                 develop without detail {bare:?}",
                name(path),
                img.clip
            );
            println!(
                "{}: cr2::read {read:?} · demosaic {mosaic:?} · develop_neutral {dev:?} ({} bytes)",
                name(path),
                out.len()
            );
        }
    }

    /// Pixels the sensor did not clip develop as they did before the
    /// headroom: the develop at neutral (detail off) against the fitted front
    /// end and the encode on the same camera data, over every pixel whose
    /// white-balanced channels are all under the reference white — the
    /// fitted front end's clip being the one thing the change removes. Also
    /// reported: what the new, coarser `CAM_ONE` quantization could move
    /// (the fitted front end a half step of `CAM_ONE` apart), and how many
    /// pixels sit above the reference white and so develop differently by
    /// design.
    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn unclipped_pixels_develop_as_before() {
        let flat = crate::grade::Finish {
            sharpen: -1.0,
            denoise: -1.0,
            ..Default::default()
        };
        let mut checked = 0;
        for path in crate::cr2::tests::real_files().iter().step_by(4) {
            let raw = decode(path).expect("decode");
            let unclipped = raw.clip == [1.0; 3];
            let out = crate::grade::develop_still(
                &raw,
                &crate::grade::GradeParams::default(),
                &flat,
                crate::grade::Frame::whole(raw.width, raw.height),
            );
            let wb = white_balance(raw.wb_as_shot, 0.0, 0.0);
            let enc =
                |rgb: [f32; 3]| rgb.map(|v| (crate::grade::linear_to_srgb(v) * 255.0 + 0.5) as i32);
            let (mut worst, mut quant, mut above) = (0i32, 0i32, 0usize);
            for (i, p) in raw.cam.as_chunks::<4>().0.iter().enumerate() {
                let c = [p[0], p[1], p[2]].map(|v| v as f32 / CAM_ONE);
                if (0..3).any(|k| c[k] * wb[k] >= 1.0) {
                    above += 1;
                    continue;
                }
                let old = enc(front(c, wb, &raw.cam_to_srgb, 0.0));
                for k in 0..3 {
                    worst = worst.max((out[i * 4 + k] as i32 - old[k]).abs());
                }
                if i % 7 == 0 {
                    let nudged = enc(front(
                        c.map(|v| v + 0.5 / CAM_ONE),
                        wb,
                        &raw.cam_to_srgb,
                        0.0,
                    ));
                    for k in 0..3 {
                        quant = quant.max((nudged[k] - old[k]).abs());
                    }
                }
            }
            println!(
                "{}: {} clip {:.4?}: largest difference {worst}/255 under the reference white; \
                 a half quantization step moves it at most {quant}/255; {above} pixels ({:.3}%) above it",
                name(path),
                if unclipped { "no clipping," } else { "clipped," },
                raw.clip,
                above as f64 * 100.0 / (raw.width * raw.height) as f64
            );
            assert!(worst <= 1, "{}", name(path));
            checked += 1;
        }
        assert!(checked > 0);
    }

    /// On real frames, the fill touches only what clipped everywhere: every
    /// pixel the clipped weights leave not wholly clipped comes out of the
    /// reconstruction, alpha included, as it did before the fill; and how
    /// long the reconstruction takes with the fill and without it.
    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn the_fill_touches_only_what_clipped_everywhere_in_real_files() {
        for path in chosen(8) {
            let raw = crate::cr2::read(&path).expect("read");
            let (clip, cam) = demosaiced(&raw);
            let (w, h) = (raw.active.width as usize, raw.active.height as usize);
            let (mut with, mut without) = (cam.clone(), cam.clone());
            let t = std::time::Instant::now();
            rebuild(&mut with, w, h, clip, raw.wb_as_shot, true);
            let filled = t.elapsed();
            let t = std::time::Instant::now();
            rebuild(&mut without, w, h, clip, raw.wb_as_shot, false);
            let plain = t.elapsed();
            let inv_clip = clip.map(|c| 1.0 / (c * CAM_ONE));
            let (mut kept, mut changed) = (0usize, 0usize);
            for i in 0..w * h {
                let p = &cam[i * 4..][..3];
                let total: f32 = (0..3)
                    .map(|c| 1.0 - smoothstep(RECON_FROM, RECON_TO, p[c] as f32 * inv_clip[c]))
                    .sum();
                if smoothstep(0.0, 1.0, total) >= 1.0 {
                    assert_eq!(
                        with[i * 4..][..4],
                        without[i * 4..][..4],
                        "{} pixel {i}",
                        name(&path)
                    );
                    kept += 1;
                } else {
                    changed += 1;
                }
            }
            println!(
                "{}: {kept} pixels as before, {changed} ({:.2}%) wholly clipped and filled; \
                 reconstruct {filled:.1?} with the fill, {plain:.1?} without",
                name(&path),
                changed as f64 * 100.0 / (w * h) as f64
            );
        }
    }

    /// `exiftool -s3 -n` of one tag, as numbers.
    fn exif_numbers(path: &Path, tag: &str) -> Vec<f64> {
        let out = std::process::Command::new("exiftool")
            .args(["-s3", "-n", &format!("-{tag}")])
            .arg(path)
            .output()
            .expect("run exiftool");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect()
    }

    /// `kelvin` at the as-shot balance against Canon's own `ColorTempAsShot`
    /// on ten files, and against the colour temperature Canon gives each of
    /// its white-balance presets, read with the preset's own multipliers.
    #[test]
    #[ignore = "needs DLV_RAW_DIR and exiftool"]
    fn kelvin_agrees_with_the_camera() {
        let mut errs = Vec::new();
        for path in chosen(10) {
            let raw = decode(&path).expect("decode");
            let ours = kelvin(&raw, 0.0, 0.0);
            let canon = exif_numbers(&path, "ColorTempAsShot")[0] as f32;
            println!(
                "{}: as shot {ours:.0} K, Canon says {canon:.0} K ({:+.0})",
                name(&path),
                ours - canon
            );
            errs.push((ours - canon).abs());
        }
        let path = &chosen(1)[0];
        let raw = decode(path).expect("decode");
        for preset in [
            "Daylight",
            "Shade",
            "Cloudy",
            "Tungsten",
            "Fluorescent",
            "Flash",
            "Kelvin",
        ] {
            let levels = exif_numbers(path, &format!("WB_RGGBLevels{preset}"));
            let canon = exif_numbers(path, &format!("ColorTemp{preset}"));
            if levels.len() < 4 || canon.is_empty() {
                continue;
            }
            let g = (levels[1] + levels[2]) / 2.0;
            let wb = [levels[0] / g, 1.0, levels[3] / g].map(|v| v as f32);
            let ours = neutral_kelvin(&raw.xyz_to_cam, wb);
            println!(
                "  preset {preset}: {ours:.0} K, Canon says {:.0} K ({:+.0})",
                canon[0],
                ours - canon[0] as f32
            );
        }
        let mean = errs.iter().sum::<f32>() / errs.len() as f32;
        println!("mean |error| as shot: {mean:.0} K");
        assert!(mean < 300.0);
    }

    /// A 16-bit binary PPM, as `dcraw_emu` writes one without `-T`.
    fn read_ppm16(path: &Path) -> (usize, usize, Vec<u16>) {
        let bytes = std::fs::read(path).expect("read ppm");
        let mut fields = Vec::new();
        let mut at = 0;
        while fields.len() < 4 {
            while bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            let start = at;
            while !bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            fields.push(String::from_utf8_lossy(&bytes[start..at]).to_string());
        }
        at += 1;
        assert_eq!(fields[0], "P6");
        let (w, h): (usize, usize) = (fields[1].parse().expect("w"), fields[2].parse().expect("h"));
        let data = bytes[at..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_be_bytes(*b))
            .collect();
        (w, h, data)
    }

    /// The linear stage — white balance, clip, matrix — against LibRaw's
    /// linear develop of the same file with the same as-shot white balance,
    /// the same white level and no brightening. The demosaics differ
    /// (LibRaw's bilinear, `-q 0`, against Malvar–He–Cutler), so the two are
    /// compared on a box-downsampled grid, after finding the offset between
    /// LibRaw's crop and `SensorInfo`'s.
    #[test]
    #[ignore = "needs DLV_RAW_DIR, DLV_SCRATCH and dcraw_emu"]
    fn the_linear_stage_matches_libraw() {
        let scratch = PathBuf::from(
            std::env::var_os("DLV_SCRATCH").expect("DLV_SCRATCH: where dcraw_emu may write"),
        );
        for path in chosen(3) {
            let cr2 = crate::cr2::read(&path).expect("read");
            let out = scratch.join(format!("{}.ppm", name(&path)));
            let status = std::process::Command::new("dcraw_emu")
                .args([
                    "-w", "-o", "1", "-4", "-q", "0", "-c", "0", "-H", "0", "-t", "0", "-S",
                ])
                // LibRaw applies `-S` after subtracting black, so it is the
                // white level's height above black.
                .arg(
                    ((cr2.white as f32 - cr2.black.iter().sum::<f32>() / 4.0).round() as u32)
                        .to_string(),
                )
                .arg("-Z")
                .arg(&out)
                .arg(&path)
                .status()
                .expect("run dcraw_emu");
            assert!(status.success());
            let (lw, lh, lib) = read_ppm16(&out);
            let _ = std::fs::remove_file(&out);

            let raw = decode(&path).expect("decode");
            let wb = white_balance(raw.wb_as_shot, 0.0, 0.0);
            let (w, h) = (raw.width as usize, raw.height as usize);
            let ours = |x: usize, y: usize| {
                let s = &raw.cam[(y * w + x) * 4..][..3];
                let lin = linear_srgb(
                    [
                        s[0] as f32 / CAM_ONE,
                        s[1] as f32 / CAM_ONE,
                        s[2] as f32 / CAM_ONE,
                    ],
                    wb,
                    &raw.cam_to_srgb,
                );
                lin.map(|v| v.min(1.0))
            };
            let theirs = |x: usize, y: usize| {
                let s = &lib[(y * lw + x) * 3..][..3];
                [
                    s[0] as f32 / 65535.0,
                    s[1] as f32 / 65535.0,
                    s[2] as f32 / 65535.0,
                ]
            };

            // The offset of our picture inside LibRaw's: the one that makes
            // the two agree best on a sparse grid of green values.
            let mut best = (f64::MAX, 0usize, 0usize);
            for dy in 0..=12usize {
                for dx in 0..=24usize {
                    let mut err = 0.0;
                    let mut n = 0.0;
                    for y in (200..h.min(lh - dy) - 200).step_by(37) {
                        for x in (200..w.min(lw - dx) - 200).step_by(41) {
                            err += (ours(x, y)[1] - theirs(x + dx, y + dy)[1]).abs() as f64;
                            n += 1.0;
                        }
                    }
                    if err / n < best.0 {
                        best = (err / n, dx, dy);
                    }
                }
            }
            let (_, dx, dy) = best;

            // 16 × 16 boxes over the overlap.
            const B: usize = 16;
            let (cw, ch) = (w.min(lw - dx) / B, h.min(lh - dy) / B);
            let mut sum_ours = [0f64; 3];
            let mut sum_theirs = [0f64; 3];
            let mut abs = [0f64; 3];
            for by in 0..ch {
                for bx in 0..cw {
                    let mut a = [0f64; 3];
                    let mut b = [0f64; 3];
                    for y in by * B..(by + 1) * B {
                        for x in bx * B..(bx + 1) * B {
                            let (o, t) = (ours(x, y), theirs(x + dx, y + dy));
                            for c in 0..3 {
                                a[c] += o[c] as f64;
                                b[c] += t[c] as f64;
                            }
                        }
                    }
                    for c in 0..3 {
                        let (a, b) = (a[c] / (B * B) as f64, b[c] / (B * B) as f64);
                        sum_ours[c] += a;
                        sum_theirs[c] += b;
                        abs[c] += (a - b).abs();
                    }
                }
            }
            let cells = (cw * ch) as f64;
            let ratio: Vec<f64> = (0..3).map(|c| sum_ours[c] / sum_theirs[c]).collect();
            let mae: Vec<f64> = abs.iter().map(|a| a / cells).collect();
            let rel: Vec<f64> = (0..3).map(|c| abs[c] / sum_theirs[c]).collect();
            println!(
                "{}: ours {w}×{h}, LibRaw {lw}×{lh}, ours at LibRaw ({dx}, {dy}); \
                 mean ratio R {:.4} G {:.4} B {:.4}; MAE {:.5} {:.5} {:.5} (of 1.0) = {:.2}% {:.2}% {:.2}% of the mean",
                name(&path),
                ratio[0],
                ratio[1],
                ratio[2],
                mae[0],
                mae[1],
                mae[2],
                rel[0] * 100.0,
                rel[1] * 100.0,
                rel[2] * 100.0
            );
            for c in 0..3 {
                assert!(
                    (ratio[c] - 1.0).abs() < 0.01,
                    "channel {c} ratio {}",
                    ratio[c]
                );
                assert!(rel[c] < 0.01, "channel {c} relative error {}", rel[c]);
            }
        }
    }

    // ── The noise model ─────────────────────────────────────────────────────

    /// Fit [`NOISE_SHOT_100`], [`NOISE_READ_100`] and [`MASK_SIGMA_100`] on
    /// real files: the denoise's luminance proxy (`grade::Denoise::raw`'s,
    /// Rec. 709 luma of the as-shot-balanced channels) in 16 × 16 blocks; per
    /// block its mean and the variance of its 3 × 3 high-pass (`L` less the
    /// mean of its 3 × 3, × 9/8 for the part of the noise that mean holds);
    /// the flattest fifth of the blocks by the spread of their 4 × 4 means;
    /// and per level bin the 20th percentile of the variance — a lower
    /// envelope, since texture that survives the flatness test only adds —
    /// fitted to `a · L + b` by least squares.
    ///
    /// `cargo test --release -p dlv-doc --lib fit_the_noise_model -- --ignored --nocapture`
    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn fit_the_noise_model() {
        const B: usize = 16;
        let mut points: Vec<(f64, f64, f64)> = Vec::new(); // (L, var, structure)
        let mut masks = Vec::new();
        let mut isos = std::collections::BTreeMap::new();
        for path in chosen(16) {
            let cr2 = crate::cr2::read(&path).expect("read");
            let range = cr2.white as f32 - cr2.black.iter().sum::<f32>() / 4.0;
            masks.push(cr2.black_sigma.iter().sum::<f32>() / 4.0 / range);
            *isos.entry(cr2.iso.unwrap_or(0)).or_insert(0) += 1;
            let raw = from_cr2(cr2);
            let (w, h) = (raw.width as usize, raw.height as usize);
            let wb = white_balance(raw.wb_as_shot, 0.0, 0.0);
            let kl = [LUMA[0] * wb[0], LUMA[1] * wb[1], LUMA[2] * wb[2]];
            let l: Vec<f32> = raw
                .cam
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| {
                    (p[0] as f32 * kl[0] + p[1] as f32 * kl[1] + p[2] as f32 * kl[2]) / CAM_ONE
                })
                .collect();
            let mut file_points = Vec::new();
            for by in 0..h / B {
                for bx in 0..w / B {
                    let (x0, y0) = (bx * B, by * B);
                    let mut sum = 0f64;
                    let mut hp = 0f64;
                    let mut n = 0f64;
                    for y in y0.max(1)..(y0 + B).min(h - 1) {
                        for x in x0.max(1)..(x0 + B).min(w - 1) {
                            let mut m = 0f32;
                            for dy in 0..3 {
                                for dx in 0..3 {
                                    m += l[(y + dy - 1) * w + x + dx - 1];
                                }
                            }
                            let r = (l[y * w + x] - m / 9.0) as f64;
                            hp += r * r;
                            sum += l[y * w + x] as f64;
                            n += 1.0;
                        }
                    }
                    let mut means = Vec::new();
                    for cy in 0..B / 4 {
                        for cx in 0..B / 4 {
                            let mut m = 0f64;
                            for y in 0..4 {
                                for x in 0..4 {
                                    m += l[(y0 + cy * 4 + y) * w + x0 + cx * 4 + x] as f64;
                                }
                            }
                            means.push(m / 16.0);
                        }
                    }
                    let mm = means.iter().sum::<f64>() / means.len() as f64;
                    let spread = (means.iter().map(|v| (v - mm).powi(2)).sum::<f64>()
                        / means.len() as f64)
                        .sqrt();
                    let mean = sum / n;
                    if mean < 0.98 && mean > 0.002 {
                        file_points.push((mean, hp / n * 9.0 / 8.0, spread / mean.max(1e-3)));
                    }
                }
            }
            file_points.sort_by(|a, b| a.2.total_cmp(&b.2));
            file_points.truncate(file_points.len() / 5);
            points.extend(file_points);
        }
        println!("ISOs: {isos:?}; {} flat blocks", points.len());
        // Log-spaced level bins, the 20th percentile of the variance in each.
        let mut bins: Vec<(f64, f64, usize)> = Vec::new();
        let edges: Vec<f64> = (0..=16)
            .map(|i| 0.002 * 2f64.powf(i as f64 * 0.55))
            .collect();
        for e in edges.windows(2) {
            let mut v: Vec<(f64, f64)> = points
                .iter()
                .filter(|p| p.0 >= e[0] && p.0 < e[1])
                .map(|p| (p.0, p.1))
                .collect();
            if v.len() < 30 {
                continue;
            }
            v.sort_by(|a, b| a.1.total_cmp(&b.1));
            let q = v[v.len() / 5];
            let lm = v.iter().map(|p| p.0).sum::<f64>() / v.len() as f64;
            bins.push((lm, q.1, v.len()));
        }
        // Least squares of var = a·L + b, each bin weighted by 1/var² so the
        // dark bins count as much as the bright ones.
        let (mut sxx, mut sx, mut s1, mut sxy, mut sy) = (0f64, 0f64, 0f64, 0f64, 0f64);
        for &(l, v, _) in &bins {
            let wt = 1.0 / (v * v);
            sxx += wt * l * l;
            sx += wt * l;
            s1 += wt;
            sxy += wt * l * v;
            sy += wt * v;
        }
        let det = sxx * s1 - sx * sx;
        let a = (sxy * s1 - sx * sy) / det;
        let b = (sxx * sy - sx * sxy) / det;
        for &(l, v, n) in &bins {
            println!(
                "  L {l:.4}: σ {:.5} (model {:.5}), {n} blocks",
                v.sqrt(),
                (a * l + b).max(0.0).sqrt()
            );
        }
        let mask = masks.iter().sum::<f32>() / masks.len() as f32;
        println!("fitted: NOISE_SHOT_100 {a:.4e} NOISE_READ_100 {b:.4e} MASK_SIGMA_100 {mask:.4e}");
    }

    // ── The tone fit ────────────────────────────────────────────────────────

    const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];
    /// The box the fit compares on: 20 × 20 photosites, so a 5184-wide
    /// picture is 259 cells across.
    const CELL: usize = 20;
    /// The box the linear picture is pre-averaged to for the search. The
    /// tone curve is then applied to 4 × 4 means rather than to photosites —
    /// a small approximation the final residuals do not make.
    const PRE: usize = 4;

    struct FitFile {
        name: String,
        /// Linear sRGB, white balanced and clipped, averaged over PRE × PRE.
        pre: Vec<[f32; 3]>,
        pre_w: usize,
        /// The camera JPEG, sRGB-encoded 0…1, averaged over CELL × CELL.
        jpeg: Vec<[f32; 3]>,
        cells_w: usize,
        cells_h: usize,
        /// Where it came from, to decode again for the exact residuals
        /// rather than hold sixteen full-size pictures at once.
        path: PathBuf,
    }

    fn load_fit_file(path: &Path) -> FitFile {
        let raw = decode(path).expect("decode");
        let (w, h) = (raw.width as usize, raw.height as usize);
        let jpeg = crate::raw::preview(path).expect("camera JPEG").jpeg;
        let img = image::load_from_memory(&jpeg).expect("jpeg").to_rgb8();
        assert_eq!(
            (img.width() as usize, img.height() as usize),
            (w, h),
            "the camera JPEG is the picture's size"
        );
        let wb = white_balance(raw.wb_as_shot, 0.0, 0.0);
        let (pw, ph) = (w / PRE, h / PRE);
        let mut pre = vec![[0f32; 3]; pw * ph];
        for (i, cell) in pre.iter_mut().enumerate() {
            let (px, py) = (i % pw, i / pw);
            let mut s = [0f32; 3];
            for y in py * PRE..(py + 1) * PRE {
                for x in px * PRE..(px + 1) * PRE {
                    let c = &raw.cam[(y * w + x) * 4..][..3];
                    let lin = linear_srgb(
                        [
                            c[0] as f32 / CAM_ONE,
                            c[1] as f32 / CAM_ONE,
                            c[2] as f32 / CAM_ONE,
                        ],
                        wb,
                        &raw.cam_to_srgb,
                    );
                    for k in 0..3 {
                        s[k] += lin[k];
                    }
                }
            }
            *cell = s.map(|v| v / (PRE * PRE) as f32);
        }
        let (cells_w, cells_h) = (w / CELL, h / CELL);
        let mut jpeg = vec![[0f32; 3]; cells_w * cells_h];
        let rgb = img.as_raw();
        for (i, cell) in jpeg.iter_mut().enumerate() {
            let (cx, cy) = (i % cells_w, i / cells_w);
            let mut s = [0f32; 3];
            for y in cy * CELL..(cy + 1) * CELL {
                for x in cx * CELL..(cx + 1) * CELL {
                    for k in 0..3 {
                        s[k] += rgb[(y * w + x) * 3 + k] as f32 / 255.0;
                    }
                }
            }
            *cell = s.map(|v| v / (CELL * CELL) as f32);
        }
        FitFile {
            name: name(path),
            pre,
            pre_w: pw,
            jpeg,
            cells_w,
            cells_h,
            path: path.to_path_buf(),
        }
    }

    /// Our develop of one file, sRGB-encoded and averaged into the fit's
    /// cells, from the pre-averaged linear picture. `sat` mixes each toned
    /// pixel away from its luma (1 = unchanged).
    fn cells_from_pre(f: &FitFile, c: f32, k: f32, gain: f32, sat: f32) -> Vec<[f32; 3]> {
        let per = CELL / PRE;
        let mut out = vec![[0f32; 3]; f.cells_w * f.cells_h];
        for (i, cell) in out.iter_mut().enumerate() {
            let (cx, cy) = (i % f.cells_w, i / f.cells_w);
            let mut s = [0f32; 3];
            for y in cy * per..(cy + 1) * per {
                for x in cx * per..(cx + 1) * per {
                    let lin = f.pre[y * f.pre_w + x];
                    let toned = lin.map(|v| tone_with(v * gain, c, k, gain));
                    let shown = saturate(toned, sat);
                    for k in 0..3 {
                        s[k] += crate::grade::linear_to_srgb(shown[k]);
                    }
                }
            }
            *cell = s.map(|v| v / (per * per) as f32);
        }
        out
    }

    fn saturate(rgb: [f32; 3], sat: f32) -> [f32; 3] {
        let y = rgb[0] * LUMA[0] + rgb[1] * LUMA[1] + rgb[2] * LUMA[2];
        rgb.map(|v| (y + sat * (v - y)).clamp(0.0, 1.0))
    }

    /// The same cells, exactly: every photosite toned and encoded, then
    /// averaged. What the reported residuals use.
    fn cells_exact(f: &FitFile, c: f32, k: f32, gain: f32) -> Vec<[f32; 3]> {
        let raw = &decode(&f.path).expect("decode");
        let w = raw.width as usize;
        let wb = white_balance(raw.wb_as_shot, 0.0, 0.0);
        let mut out = vec![[0f32; 3]; f.cells_w * f.cells_h];
        for (i, cell) in out.iter_mut().enumerate() {
            let (cx, cy) = (i % f.cells_w, i / f.cells_w);
            let mut s = [0f32; 3];
            for y in cy * CELL..(cy + 1) * CELL {
                for x in cx * CELL..(cx + 1) * CELL {
                    let p = &raw.cam[(y * w + x) * 4..][..3];
                    let lin = linear_srgb(
                        [
                            p[0] as f32 / CAM_ONE,
                            p[1] as f32 / CAM_ONE,
                            p[2] as f32 / CAM_ONE,
                        ],
                        wb,
                        &raw.cam_to_srgb,
                    );
                    for k2 in 0..3 {
                        s[k2] +=
                            crate::grade::linear_to_srgb(tone_with(lin[k2] * gain, c, k, gain));
                    }
                }
            }
            *cell = s.map(|v| v / (CELL * CELL) as f32);
        }
        out
    }

    /// The fit's cells of the develop itself — `develop_still` at neutral,
    /// sharpen and denoise off — sRGB-encoded as it writes them.
    fn cells_developed(f: &FitFile) -> Vec<[f32; 3]> {
        let raw = &decode(&f.path).expect("decode");
        let w = raw.width as usize;
        let flat = crate::grade::Finish {
            sharpen: -1.0,
            denoise: -1.0,
            ..Default::default()
        };
        let out = crate::grade::develop_still(
            raw,
            &crate::grade::GradeParams::default(),
            &flat,
            crate::grade::Frame::whole(raw.width, raw.height),
        );
        let mut cells = vec![[0f32; 3]; f.cells_w * f.cells_h];
        for (i, cell) in cells.iter_mut().enumerate() {
            let (cx, cy) = (i % f.cells_w, i / f.cells_w);
            let mut s = [0f32; 3];
            for y in cy * CELL..(cy + 1) * CELL {
                for x in cx * CELL..(cx + 1) * CELL {
                    for k in 0..3 {
                        s[k] += out[(y * w + x) * 4 + k] as f32 / 255.0;
                    }
                }
            }
            *cell = s.map(|v| v / (CELL * CELL) as f32);
        }
        cells
    }

    /// Mean absolute difference of sRGB luma, in 8-bit steps.
    fn luma_mad(a: &[[f32; 3]], b: &[[f32; 3]]) -> f64 {
        let l = |p: &[f32; 3]| (p[0] * LUMA[0] + p[1] * LUMA[1] + p[2] * LUMA[2]) as f64;
        a.iter()
            .zip(b)
            .map(|(p, q)| (l(p) - l(q)).abs())
            .sum::<f64>()
            / a.len() as f64
            * 255.0
    }

    /// Mean absolute difference of sRGB chroma (R′ − Y′ and B′ − Y′,
    /// averaged), in 8-bit steps.
    fn chroma_mad(a: &[[f32; 3]], b: &[[f32; 3]]) -> f64 {
        let l = |p: &[f32; 3]| p[0] * LUMA[0] + p[1] * LUMA[1] + p[2] * LUMA[2];
        a.iter()
            .zip(b)
            .map(|(p, q)| {
                let (lp, lq) = (l(p), l(q));
                (((p[0] - lp) - (q[0] - lq)).abs() + ((p[2] - lp) - (q[2] - lq)).abs()) as f64 / 2.0
            })
            .sum::<f64>()
            / a.len() as f64
            * 255.0
    }

    /// Run `f` over every file in parallel bands and collect the answers.
    fn per_file(files: &[FitFile], f: impl Fn(&FitFile) -> f64 + Sync) -> Vec<f64> {
        let mut out = vec![0f64; files.len()];
        crate::par::for_bands(&mut out, 1, usize::MAX, |start, band| {
            for (i, v) in band.iter_mut().enumerate() {
                *v = f(&files[start + i]);
            }
        });
        out
    }

    /// Nelder–Mead on `p` (3 parameters), minimizing `cost`.
    fn nelder_mead(
        cost: &dyn Fn([f64; 3]) -> f64,
        start: [f64; 3],
        step: [f64; 3],
        iterations: usize,
    ) -> ([f64; 3], f64) {
        let mut simplex: Vec<([f64; 3], f64)> = Vec::new();
        simplex.push((start, cost(start)));
        for i in 0..3 {
            let mut p = start;
            p[i] += step[i];
            simplex.push((p, cost(p)));
        }
        for _ in 0..iterations {
            simplex.sort_by(|a, b| a.1.total_cmp(&b.1));
            let centroid: [f64; 3] =
                std::array::from_fn(|i| simplex[..3].iter().map(|s| s.0[i]).sum::<f64>() / 3.0);
            let worst = simplex[3];
            let along = |t: f64| -> [f64; 3] {
                std::array::from_fn(|i| centroid[i] + t * (worst.0[i] - centroid[i]))
            };
            let r = along(-1.0);
            let fr = cost(r);
            if fr < simplex[0].1 {
                let e = along(-2.0);
                let fe = cost(e);
                simplex[3] = if fe < fr { (e, fe) } else { (r, fr) };
            } else if fr < simplex[2].1 {
                simplex[3] = (r, fr);
            } else {
                let c = along(0.5);
                let fc = cost(c);
                if fc < worst.1 {
                    simplex[3] = (c, fc);
                } else {
                    let best = simplex[0].0;
                    for s in simplex.iter_mut().skip(1) {
                        s.0 = std::array::from_fn(|i| best[i] + 0.5 * (s.0[i] - best[i]));
                        s.1 = cost(s.0);
                    }
                }
            }
        }
        simplex.sort_by(|a, b| a.1.total_cmp(&b.1));
        simplex[0]
    }

    /// Fit `BASE_GAIN`, `TONE_C` and `TONE_K` to the camera's own JPEGs, and
    /// report whether a single base saturation would close the chroma gap.
    ///
    /// Run with `DLV_RAW_DIR` (and optionally `DLV_RAW_FILES`) in release:
    /// `cargo test --release -p dlv-doc --lib fit_the_tone_curve -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn fit_the_tone_curve() {
        let paths = chosen(16);
        let mut files: Vec<FitFile> = Vec::new();
        for p in &paths {
            files.push(load_fit_file(p));
        }
        println!("{} files loaded", files.len());

        // Parameters searched as (ln gain, C, ln K); C is held to 1…2 by a
        // penalty rather than a clamp so the simplex sees the wall.
        let cost = |p: [f64; 3]| -> f64 {
            let (gain, c, k) = (p[0].exp() as f32, p[1] as f32, p[2].exp() as f32);
            let wall = if c < 1.0 {
                (1.0 - c) * 100.0
            } else if c > 2.0 {
                (c - 2.0) * 100.0
            } else {
                0.0
            } as f64;
            let c = c.clamp(1.0, 2.0);
            let per = per_file(&files, |f| {
                luma_mad(&cells_from_pre(f, c, k, gain, 1.0), &f.jpeg)
            });
            per.iter().sum::<f64>() / per.len() as f64 + wall
        };

        // A coarse grid for the starting point, then the simplex.
        let mut best = ([0.0; 3], f64::MAX);
        for gain in [1.0f64, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0] {
            for c in [1.0f64, 1.25, 1.5, 1.75, 2.0] {
                for k in [0.1f64, 0.2, 0.35, 0.5, 0.8, 1.2] {
                    let p = [gain.ln(), c, k.ln()];
                    let v = cost(p);
                    if v < best.1 {
                        best = (p, v);
                    }
                }
            }
        }
        println!(
            "grid best: gain {:.3} C {:.3} K {:.3} → {:.3}",
            best.0[0].exp(),
            best.0[1],
            best.0[2].exp(),
            best.1
        );
        let (p, v) = nelder_mead(&cost, best.0, [0.2, 0.15, 0.2], 120);
        let (gain, c, k) = (
            p[0].exp() as f32,
            (p[1] as f32).clamp(1.0, 2.0),
            p[2].exp() as f32,
        );
        let kc = k.powf(c);
        let w = (gain.powf(c) + kc) / gain.powf(c);
        println!("fitted: BASE_GAIN {gain:.4} TONE_C {c:.4} TONE_K {k:.4} (TONE_KC {kc:.6} TONE_W {w:.6}); search cost {v:.3}");

        // Exact residuals per file, at the fitted constants, and the current
        // constants for comparison; and the develop as it ships — the
        // shoulder, the headroom, the reconstruction — at neutral with the
        // detail off.
        let exact = per_file(&files, |f| luma_mad(&cells_exact(f, c, k, gain), &f.jpeg));
        let shipped = per_file(&files, |f| {
            luma_mad(&cells_exact(f, TONE_C, TONE_K, BASE_GAIN), &f.jpeg)
        });
        let developed = per_file(&files, |f| luma_mad(&cells_developed(f), &f.jpeg));
        for (i, f) in files.iter().enumerate() {
            println!(
                "  {}: luma MAD {:.2} (shipped constants {:.2}, the develop {:.2})",
                f.name, exact[i], shipped[i], developed[i]
            );
        }
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        println!(
            "  mean luma MAD {:.3} (shipped constants {:.3}, the develop with its shoulder {:.3}) \
             in 8-bit steps",
            mean(&exact),
            mean(&shipped),
            mean(&developed)
        );

        // Base saturation: the one scalar that minimizes the chroma error.
        let chroma = |sat: f32| -> f64 {
            let per = per_file(&files, |f| {
                chroma_mad(&cells_from_pre(f, c, k, gain, sat), &f.jpeg)
            });
            per.iter().sum::<f64>() / per.len() as f64
        };
        let mut sbest = (1.0f32, chroma(1.0));
        let neutral = sbest.1;
        for i in 0..=60 {
            let s = 0.8 + i as f32 * 0.02;
            let v = chroma(s);
            if v < sbest.1 {
                sbest = (s, v);
            }
        }
        for s in [0.9f32, 0.95, 1.05, 1.1, 1.2] {
            println!("  chroma MAD at saturation {s:.2}: {:.3}", chroma(s));
        }
        let luma_at = per_file(&files, |f| {
            luma_mad(&cells_from_pre(f, c, k, gain, sbest.0), &f.jpeg)
        });
        println!(
            "chroma MAD at saturation 1.00: {neutral:.3}; best saturation {:.2}: {:.3} (luma MAD there {:.3})",
            sbest.0,
            sbest.1,
            luma_at.iter().sum::<f64>() / luma_at.len() as f64
        );
        let per_sat = per_file(&files, |f| {
            chroma_mad(&cells_from_pre(f, c, k, gain, sbest.0), &f.jpeg)
        });
        let per_one = per_file(&files, |f| {
            chroma_mad(&cells_from_pre(f, c, k, gain, 1.0), &f.jpeg)
        });
        for (i, f) in files.iter().enumerate() {
            println!(
                "  {}: chroma MAD {:.2} → {:.2}",
                f.name, per_one[i], per_sat[i]
            );
        }
    }
}
