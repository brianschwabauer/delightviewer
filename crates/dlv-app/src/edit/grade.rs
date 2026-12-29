//! The colour grade (§4.5, §6 M4): the panel, and the live GPU preview.
//!
//! **The M4 spike, decided.** §4.5 left the choice open between an RGBA
//! variant of dv-playback's frame shader and "a tiny second WGSL pipeline
//! sharing `GradeParams` packing". It is the second one, and the reason is
//! that `FRAME_WGSL` is not merely NV12-flavoured — it *starts* from two
//! planes and a YCbCr matrix, and there is no still in this viewer that has
//! either. Feeding it a fake Y and UV pair to reach a grade block would be a
//! conversion in both directions to avoid writing thirty lines of WGSL.
//!
//! What must not drift is pinned instead:
//! - the parameters are `dv_core::model::GradeParams`, not a copy;
//! - the uniform block is the viewer's own [`StillUniforms`], because a still
//!   carries more than a frame does (the finish, the vignette's frame, the pop
//!   map's geometry) — but its `grade_a`/`grade_b` lanes are filled from
//!   `GradeParams::to_uniforms`, the packing dv-playback's `set_grade` uses,
//!   so the lane order cannot drift from the frame shader's;
//! - the grade body below is `FRAME_WGSL`'s, statement for statement, and
//!   `dlv_doc::grade` is the same statements again in Rust — with a tolerance
//!   test (`tests::cpu_matches_gpu`) that renders a gradient and a detailed
//!   picture through both and asserts they agree to within 2/255 (§7 risk 6,
//!   §8).
//!
//! The preview is a pass over the whole picture into an offscreen RGBA
//! texture, registered with egui exactly as `video.rs` registers a converted
//! frame — from `app.rs`'s point of view a graded still is a `TextureId` of
//! known size, which is what a decoded JPEG already was. It runs when the
//! parameters change, not per frame, and an identity grade runs nothing at all
//! and hands the picture straight back (§4.5's "free when untouched").
//!
//! **A developed RAW** is a second kind of source. Its texture is the camera
//! data itself, the `u16` samples exactly (`Rgba16Uint`, on a binding of its
//! own, since an integer texture cannot sit where a float one is declared),
//! divided by `rawdev::CAM_ONE` in the shader as the CPU divides them — so
//! the headroom above the reference white arrives intact — and the shader's
//! `develop_front` replaces the sRGB front end's `expose`: white balance on
//! the camera's own multipliers, the colour matrix, the desaturation toward
//! the ceiling, exposure, the highlight recovery and the tone curve
//! (`dlv_doc::rawdev::develop_front`), with everything after it shared. Its
//! numbers arrive as uniforms computed by `rawdev::develop_params`, the call
//! the CPU makes, so there is one place they are written down. An identity
//! look on a RAW draws the neutral develop the library holds, and the
//! tolerance test checks that this pass, run at the identity anyway, lands on
//! those same pixels — the camera-like denoise and sharpening included.
//!
//! The stages run in `dlv_doc::grade`'s order: **denoise** (taps of the
//! source, before the front end), the front end, the body, the **mixer**,
//! **pop**, **sharpen**, the vignette, the encode. Each is skipped outright at
//! strength 0: the denoise's fifty taps, the mixer's OKLab round trip.
//!
//! **Pop** needs to know each pixel's neighbourhood, so when it is on three
//! small passes run first: the graded picture's luminance boxed down into a
//! map no more than 512 texels across, then a Gaussian across it and down it.
//! The full-resolution pass reads that map. The map depends only on the
//! picture, the grade and the mixer, so moving the pop or vignette slider — or
//! the crop — does not rebuild it.
//!
//! **Sharpening** needs its neighbours *graded*, so with it on the
//! full-resolution pass is split in two: `fs_shade` renders the picture as
//! far as pop, sRGB-encoded, into an offscreen [`SHADED_FORMAT`] texture, and
//! `fs_sharpen` reads it back for the unsharp mask, the vignette and the
//! encode. That texture is allocated only while the sharpen strength is not
//! zero — which on a RAW it is by default — and with it zero the pipeline is
//! the single `fs_main` pass.
//!
//! **Clipping** ([`Look::clipping`]) is the preview's own: the final encode
//! paints red where any channel lands on 255 and blue where all three land on
//! 0. Nothing in `dlv_doc` knows about it.

use std::path::{Path, PathBuf};

use egui_wgpu::wgpu;

use dlv_doc::edit::EditDoc;
use dlv_doc::grade::{
    self, Denoise, Finish, Frame, GradeParams, MapSize, MixCoeffs, Mixer, Source as Pixels,
};
use dlv_doc::rawdev::{self, RawImage};

use super::{EditState, Media};

/// egui samples user textures as sRGB-encoded ("gamma") values and the shader
/// ends by encoding sRGB — so the target is `Unorm`, not `UnormSrgb`, and no
/// conversion happens twice. Same reasoning as `video.rs`.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// A RAW source's texture: the camera data, linear, as the sensor's own
/// sixteen-bit integers. Not half floats: those keep eleven of the sixteen
/// bits, and a strong look on a saturated shadow (the colour matrix all but
/// cancelling, then contrast, saturation and a lightening vignette on top)
/// turned that rounding into 9/255 between the preview and the saved file.
/// Not `Rgba16Unorm`, which is an optional feature; integer textures are not.
const RAW_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Uint;

/// How many rows of a RAW go up per write: about 21 MB of an 18 MP frame, and
/// enough pixels that the copy into it is split across cores.
const RAW_STRIP_ROWS: u32 = 512;

/// The pop map: one channel, and float, because it holds an average and a
/// blur of one — values an 8-bit target would round into visible steps.
const MAP_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R16Float;

/// The sharpen pass's input: the picture as far as pop, sRGB-encoded, ten
/// bits a channel — four bytes a pixel, 72 MB for an 18 MP frame. The CPU
/// holds the same picture at sixteen bits with its luma beside it; here the
/// luma is worked out again from the ten-bit colour, which keeps the texture
/// half the size of any four-channel sixteen-bit one, and the tolerance test
/// shows the difference staying inside the 2/255 the preview is held to. Any
/// three eight-bit channels would be the same four bytes and coarser.
const SHADED_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgb10a2Unorm;

/// How many blur weights the uniform block has room for: five `vec4`s. The
/// kernel's radius is three hundredths of a map at most 512 texels across, so
/// it needs seventeen.
const WEIGHT_SLOTS: usize = 20;

/// The grade block, lifted verbatim from `dv-playback`'s `FRAME_WGSL`, split at
/// the white balance into a front end and a body, followed by the still's
/// finish. The only differences from the frame shader's grade are the input
/// (a loaded RGBA texel instead of a decoded YCbCr triple), the output's
/// alpha, which a still can have and a video frame cannot, and the second
/// front end a developed RAW goes through. The finish's stages — denoise,
/// mixer, pop, sharpen, vignette — are `dlv_doc::grade`'s, statement for
/// statement, with the formulas their doc comments give.
///
/// Every source read is a `textureLoad` at an integer texel, never a filtered
/// sample, so the CPU port reads exactly the texels this does.
pub const GRADE_WGSL: &str = r#"
struct Uniforms {
    grade_a: vec4<f32>,
    // On a RAW, y is the highlights slider's positive half only: its negative
    // half is the front end's recovery.
    grade_b: vec4<f32>,
    // x = vignette, y = pop, z = sharpen and w = denoise — the strengths
    // (`grade::sharpen_amount`, `grade::denoise_amount`), not the sliders.
    finish: vec4<f32>,
    // The vignette's frame in source pixels: centre, then half extents.
    frame: vec4<f32>,
    // Its map (`grade::FrameWarp`): a 2×2 `L`, row-major — the turn
    // (c, s, −s, c) unless the picture is keystoned — and the perspective
    // row `g` in xy, zero unless it is.
    frame_turn: vec4<f32>,
    frame_warp: vec4<f32>,
    // The pop map: width, height, samples per axis, blur radius.
    map: vec4<u32>,
    weights: array<vec4<f32>, 5>,
    // x = 1 when the mixer moves anything, y = 1 to mark clipping.
    flags: vec4<u32>,
    // A RAW source (`rawdev::Develop`): the white balance in xyz, and w = 1
    // when the source is one (0 for sRGB, which ignores every RAW lane).
    raw_wb: vec4<f32>,
    // Camera RGB → linear sRGB, a row per vec4.
    raw_m0: vec4<f32>,
    raw_m1: vec4<f32>,
    raw_m2: vec4<f32>,
    // 1 / ceiling per channel, then where the desaturation starts.
    raw_ceiling: vec4<f32>,
    // 2^exposure, the recovery's strength and reciprocal reach, its knee.
    raw_develop: vec4<f32>,
    // The tone curve: BASE_GAIN, C, K^C, W.
    tone: vec4<f32>,
    // The denoise (`grade::Denoise`): the proxy's weights and the luma
    // range; the neutral direction and the chroma range; the chroma
    // weights; the noise model's a and b.
    dn_kl: vec4<f32>,
    dn_v: vec4<f32>,
    dn_cw: vec4<f32>,
    dn_noise: vec4<f32>,
    // The mixer (`grade::MixCoeffs`), eight bands each.
    mix_turn: array<vec4<f32>, 2>,
    mix_sat: array<vec4<f32>, 2>,
    mix_lum: array<vec4<f32>, 2>,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
// The source: an sRGB still in `src`, or a RAW's camera data in `raw_src`,
// with a one-texel stand-in bound in the other.
@group(0) @binding(1) var src: texture_2d<f32>;
@group(0) @binding(2) var map: texture_2d<f32>;
@group(0) @binding(3) var raw_src: texture_2d<u32>;
// The picture as far as pop, encoded — what the sharpen pass reads.
@group(0) @binding(4) var shaded_tex: texture_2d<f32>;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    var out: VsOut;
    let x = f32(i32(vi & 1u) * 4 - 1);
    let y = f32(i32(vi & 2u) * 2 - 1);
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, 1.0 - (y + 1.0) * 0.5);
    return out;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

fn linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    let lo = c * 12.92;
    let hi = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(hi, lo, c <= vec3<f32>(0.0031308));
}

// The same two transfer functions on one channel: pop works on luminance.
fn enc(c: f32) -> f32 {
    return select(1.055 * pow(c, 1.0 / 2.4) - 0.055, c * 12.92, c <= 0.0031308);
}

fn dec(c: f32) -> f32 {
    return select(pow((c + 0.055) / 1.055, 2.4), c / 12.92, c <= 0.04045);
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    return a + (b - a) * t;
}

const LUMA = vec3<f32>(0.2126, 0.7152, 0.0722);

// `rawdev::CAM_ONE`: the camera sample that is the reference white.
const CAM_ONE = 16384.0;

fn is_raw() -> bool {
    return u.raw_wb.w > 0.5;
}

fn source_size() -> vec2<u32> {
    if (is_raw()) {
        return textureDimensions(raw_src);
    }
    return textureDimensions(src);
}

// The source pixel at `p`, clamped to the picture's edge, as light before
// anything of the grade has happened to it: a RAW's camera RGB in
// reference-white units — divided here exactly as the CPU divides it — or
// an sRGB still's texel decoded.
fn source(p: vec2<i32>) -> vec3<f32> {
    let q = clamp(p, vec2<i32>(0), vec2<i32>(source_size()) - vec2<i32>(1));
    if (is_raw()) {
        return vec3<f32>(textureLoad(raw_src, q, 0).rgb) * (1.0 / CAM_ONE);
    }
    return srgb_to_linear(clamp(textureLoad(src, q, 0).rgb, vec3<f32>(0.0), vec3<f32>(1.0)));
}

// The sRGB front end's gains: exposure and white balance on linear light.
fn expose(decoded: vec3<f32>) -> vec3<f32> {
    var lin = decoded * exp2(u.grade_a.x);               // exposure (stops)
    // White balance: opposing R/B gains for temperature, G gain for tint.
    lin = lin * vec3<f32>(
        1.0 + 0.25 * u.grade_a.w,
        1.0 - 0.10 * u.grade_b.x,
        1.0 - 0.25 * u.grade_a.w,
    );
    return max(lin, vec3<f32>(0.0));
}

// How much of a RAW pixel's colour the reconstruction invented
// (`rawdev::invented`), from the alpha sample it keeps it in.
fn invented_at(p: vec2<i32>) -> f32 {
    let q = clamp(p, vec2<i32>(0), vec2<i32>(source_size()) - vec2<i32>(1));
    return 1.0 - f32(textureLoad(raw_src, q, 0).a) * (1.0 / 65535.0);
}

// `rawdev::TONE_KNEE`, `TONE_KNEE_Y`, `TONE_KNEE_D`, `TONE_SHOULDER`: where
// the tone curve leaves the fitted curve, its value and slope there, and the
// shoulder's reach.
const TONE_KNEE = 0.463509;
const TONE_KNEE_Y = 0.5225216;
const TONE_KNEE_D = 0.9143972;
const TONE_SHOULDER = 0.5686437;
// `rawdev::SCENE_WHITE`, `REVEAL_FULL`, `CLIPPED_FROM`.
const SCENE_WHITE = 1.8;
const REVEAL_FULL = 0.5;
const CLIPPED_FROM = 0.95;

// The RAW tone curve (`rawdev::tone`): the fitted `W · x^C / (x^C + K^C)` up
// to the knee, the shoulder's hyperbola above it, clamped. Black is
// answered without the `pow`, which is not defined at zero everywhere.
fn tone(x: vec3<f32>) -> vec3<f32> {
    let xc = pow(max(x, vec3<f32>(1e-20)), vec3<f32>(u.tone.y));
    let t = select(u.tone.w * xc / (xc + vec3<f32>(u.tone.z)), vec3<f32>(0.0), x <= vec3<f32>(0.0));
    let k = x - TONE_KNEE;
    let s = TONE_KNEE_Y + TONE_KNEE_D * k / (1.0 + TONE_KNEE_D * k / TONE_SHOULDER);
    return clamp(select(t, s, x > vec3<f32>(TONE_KNEE)), vec3<f32>(0.0), vec3<f32>(1.0));
}

// The highlight recovery on exposed light (`rawdev`'s `recovered`).
fn recovered(e: vec3<f32>) -> vec3<f32> {
    if (u.raw_develop.y > 0.0) {
        let k = u.raw_develop.w;
        let f = k + (e - k) / (1.0 + (e - k) * u.raw_develop.z);
        return select(e, e + (f - e) * u.raw_develop.y, e > vec3<f32>(k));
    }
    return e;
}

// The RAW front end (`rawdev::develop_front`), statement by statement:
// white balance with nothing clipped, the matrix, a desaturation toward the
// ceiling measured in camera space — letting go of what was measured as far
// as the sliders pull the pixel down — clipped light brought up to white,
// exposure, the highlight recovery, and the tone curve.
fn develop_front(cam: vec3<f32>, invented: f32) -> vec3<f32> {
    let x = cam * u.raw_wb.xyz;
    var lin = vec3<f32>(dot(u.raw_m0.xyz, x), dot(u.raw_m1.xyz, x), dot(u.raw_m2.xyz, x));
    let near = cam * u.raw_ceiling.xyz;
    let t = max(near.x, max(near.y, near.z));
    if (t > u.raw_ceiling.w) {
        let y = dot(lin, LUMA);
        var q = 1.0;
        if (y > 0.0) {
            q = recovered(vec3<f32>(max(y * u.raw_develop.x, 0.0))).x / y;
        }
        let r = smoothstep(REVEAL_FULL, 1.0, q);
        let s = smoothstep(u.raw_ceiling.w, 1.0, t) * (r + (1.0 - r) * invented);
        lin = lin + (vec3<f32>(y) - lin) * s;
        let f = SCENE_WHITE * smoothstep(CLIPPED_FROM, 1.0, t);
        if (y > 0.0 && y < f) {
            lin = lin * (f / y);
        }
    }
    let e = recovered(max(lin * u.raw_develop.x, vec3<f32>(0.0)));
    return tone(e * u.tone.x);
}

// Either source's front end, on what `source` (or the denoise) gives for
// the pixel at `p`.
fn front_of(c: vec3<f32>, p: vec2<i32>) -> vec3<f32> {
    if (is_raw()) {
        return develop_front(c, invented_at(p));
    }
    return expose(c);
}

fn front(p: vec2<u32>) -> vec3<f32> {
    return front_of(source(vec2<i32>(p)), vec2<i32>(p));
}

// Everything after the front end, through the final clamp.
fn grade_body(exposed: vec3<f32>) -> vec3<f32> {
    var lin = exposed;
    // Highlights / shadows recovery: luma-weighted gains, mid-gray pivot.
    let l0 = dot(lin, vec3<f32>(0.2126, 0.7152, 0.0722));
    let wh = smoothstep(0.18, 1.0, l0);
    let ws = 1.0 - smoothstep(0.0, 0.35, l0);
    lin = lin * (1.0 + u.grade_b.y * wh) * (1.0 + u.grade_b.z * ws);
    lin = (lin - vec3<f32>(0.18)) * u.grade_a.y + vec3<f32>(0.18); // contrast @ mid-gray
    lin = max(lin, vec3<f32>(0.0));
    // Saturation, then vibrance (weighted toward less-saturated pixels).
    let luma = dot(lin, vec3<f32>(0.2126, 0.7152, 0.0722));
    lin = mix(vec3<f32>(luma), lin, u.grade_a.z);        // saturation
    let mx = max(lin.r, max(lin.g, lin.b));
    let chroma = (mx - min(lin.r, min(lin.g, lin.b))) / max(mx, 1e-4);
    lin = mix(vec3<f32>(luma), lin, 1.0 + u.grade_b.w * (1.0 - chroma));
    return clamp(lin, vec3<f32>(0.0), vec3<f32>(1.0));
}

// ── Denoise (`grade::Denoise::at`) ──────────────────────────────────────────

// Tukey's biweight.
fn bi(u2: f32) -> f32 {
    let t = 1.0 - min(u2, 1.0);
    return t * t;
}

// The source at `p`, denoised: a range-weighted 5 × 5 on the luminance
// proxy, one pixel apart, and one on chroma two pixels apart, each range
// scaled to the noise expected at the centre's level.
fn denoised(p: vec2<i32>) -> vec3<f32> {
    var lt = array<f32, 5>(0.13533528, 0.60653067, 1.0, 0.60653067, 0.13533528);
    var ct = array<f32, 5>(0.2780373, 0.726149, 1.0, 0.726149, 0.2780373);
    let c0 = source(p);
    let l0 = dot(c0, u.dn_kl.xyz);
    let c00 = c0 - l0 * u.dn_v.xyz;
    let sigma = sqrt(u.dn_noise.x * max(l0, 0.0) + u.dn_noise.y);
    let inv_hl = 1.0 / max(u.dn_kl.w * sigma, 1e-6);
    let inv_hc = 1.0 / max(u.dn_v.w * sigma, 1e-6);

    var sl = 0.0;
    var wl = 0.0;
    for (var j = 0; j < 5; j = j + 1) {
        for (var i = 0; i < 5; i = i + 1) {
            let l = dot(source(p + vec2<i32>(i - 2, j - 2)), u.dn_kl.xyz);
            let v = (l - l0) * inv_hl;
            let wt = lt[i] * lt[j] * bi(v * v);
            sl = sl + wt * l;
            wl = wl + wt;
        }
    }
    let lf = sl / wl;

    var sc = vec3<f32>(0.0);
    var wc = 0.0;
    for (var j = 0; j < 5; j = j + 1) {
        for (var i = 0; i < 5; i = i + 1) {
            let c = source(p + 2 * vec2<i32>(i - 2, j - 2));
            let l = dot(c, u.dn_kl.xyz);
            let ch = c - l * u.dn_v.xyz;
            let d = (ch - c00) * u.dn_cw.xyz;
            let d2 = (d.x * d.x + d.y * d.y + d.z * d.z) * inv_hc * inv_hc;
            let v = (l - l0) * inv_hl * 0.5;
            let wt = ct[i] * ct[j] * bi(d2) * bi(v * v);
            sc = sc + wt * ch;
            wc = wc + wt;
        }
    }
    return lf * u.dn_v.xyz + sc / wc;
}

// ── The mixer (`grade::mixer`) ──────────────────────────────────────────────

// `grade::MIX_CHROMA`.
const MIX_CHROMA = 0.06;

fn cbrt(x: f32) -> f32 {
    return sign(x) * pow(abs(x), 1.0 / 3.0);
}

fn oklab(c: vec3<f32>) -> vec3<f32> {
    let l = cbrt(0.41222147 * c.r + 0.53633255 * c.g + 0.051445995 * c.b);
    let m = cbrt(0.2119035 * c.r + 0.6806995 * c.g + 0.10739696 * c.b);
    let s = cbrt(0.08830246 * c.r + 0.28171885 * c.g + 0.6299787 * c.b);
    return vec3<f32>(
        0.21045426 * l + 0.7936178 * m - 0.004072047 * s,
        1.9779985 * l - 2.4285922 * m + 0.4505937 * s,
        0.025904037 * l + 0.78277177 * m - 0.80867577 * s,
    );
}

fn from_oklab(c: vec3<f32>) -> vec3<f32> {
    let l0 = c.x + 0.39633778 * c.y + 0.21580376 * c.z;
    let m0 = c.x - 0.105561346 * c.y - 0.06385417 * c.z;
    let s0 = c.x - 0.08948418 * c.y - 1.2914855 * c.z;
    let l = l0 * l0 * l0;
    let m = m0 * m0 * m0;
    let s = s0 * s0 * s0;
    return vec3<f32>(
        4.0767417 * l - 3.3077116 * m + 0.23096994 * s,
        -1.268438 * l + 2.6097574 * m - 0.34131938 * s,
        -0.0041960863 * l - 0.7034186 * m + 1.7076147 * s,
    );
}

fn wrap360(v: f32) -> f32 {
    return v - 360.0 * floor(v / 360.0);
}

// Back inside 0…1 along the line to the colour's own grey (`into_gamut`).
fn into_gamut(c: vec3<f32>) -> vec3<f32> {
    if (all(c >= vec3<f32>(0.0)) && all(c <= vec3<f32>(1.0))) {
        return c;
    }
    let grey = clamp(dot(c, LUMA), 0.0, 1.0);
    var t = 1.0;
    for (var k = 0; k < 3; k = k + 1) {
        let v = c[k];
        if (v > 1.0) {
            t = min(t, (1.0 - grey) / (v - grey));
        } else if (v < 0.0) {
            t = min(t, grey / (grey - v));
        }
    }
    return clamp(vec3<f32>(grey) + (c - vec3<f32>(grey)) * t, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn mixer(lin: vec3<f32>) -> vec3<f32> {
    // `grade::BAND_HUES`.
    var hues = array<f32, 8>(29.234, 52.776, 109.769, 142.495, 194.769, 264.052, 307.027, 349.704);
    let lab = oklab(lin);
    let c = sqrt(lab.y * lab.y + lab.z * lab.z);
    let g = smoothstep(0.0, MIX_CHROMA, c);
    if (g <= 0.0) {
        return lin;
    }
    let h = wrap360(degrees(atan2(lab.z, lab.y)));
    var rot = 0.0;
    var k = 0.0;
    var st = 0.0;
    for (var i = 0u; i < 8u; i = i + 1u) {
        // `band_weights`: a smoothstep from each neighbour's centre to this one's.
        let lo = hues[(i + 7u) % 8u];
        let ce = hues[i];
        let hi = hues[(i + 1u) % 8u];
        let up = wrap360(ce - lo);
        let down = wrap360(hi - ce);
        let d = wrap360(h - ce + 180.0) - 180.0;
        let w = select(
            smoothstep(0.0, 1.0, 1.0 - d / down),
            smoothstep(0.0, 1.0, 1.0 + d / up),
            d < 0.0,
        );
        rot = rot + w * u.mix_turn[i / 4u][i % 4u];
        k = k + w * u.mix_sat[i / 4u][i % 4u];
        st = st + w * u.mix_lum[i / 4u][i % 4u];
    }
    rot = g * rot;
    k = 1.0 + g * k;
    st = g * st;
    if (rot == 0.0 && k == 1.0 && st == 0.0) {
        return lin;
    }
    let sn = sin(rot);
    let cs = cos(rot);
    let moved = vec3<f32>(
        lab.x * exp2(st / 3.0),
        k * (lab.y * cs - lab.z * sn),
        k * (lab.y * sn + lab.z * cs),
    );
    return into_gamut(lin + (from_oklab(moved) - from_oklab(lab)));
}

fn mixer_on() -> bool {
    return u.flags.x != 0u;
}

// The graded pixel as far as the mixer, without the denoise — what the pop
// map averages, as the CPU's map does.
fn graded(p: vec2<u32>) -> vec3<f32> {
    let lin = grade_body(front(p));
    if (mixer_on()) {
        return mixer(lin);
    }
    return lin;
}

// Which source column (or row) sample `a` of map texel `i` reads — the
// integer form of floor((i + (a + 0.5) / n) * size / map_size).
fn source_index(i: u32, a: u32, n: u32, size: u32, map_size: u32) -> u32 {
    return min(size - 1u, ((2u * (i * n + a) + 1u) * size) / (2u * n * map_size));
}

// Pass 1 of the pop map: the mean sRGB luminance of the graded picture over
// each map texel's n × n samples.
@fragment
fn fs_map(in: VsOut) -> @location(0) vec4<f32> {
    let i = u32(in.pos.x);
    let j = u32(in.pos.y);
    let size = source_size();
    let n = u.map.z;
    var sum = 0.0;
    for (var b = 0u; b < n; b = b + 1u) {
        let y = source_index(j, b, n, size.y, u.map.y);
        for (var a = 0u; a < n; a = a + 1u) {
            let x = source_index(i, a, n, size.x, u.map.x);
            sum = sum + enc(dot(graded(vec2<u32>(x, y)), LUMA));
        }
    }
    return vec4<f32>(sum / f32(n * n), 0.0, 0.0, 1.0);
}

fn weight(k: u32) -> f32 {
    return u.weights[k / 4u][k % 4u];
}

// Passes 2 and 3: the Gaussian, across and then down, clamped to the edge.
@fragment
fn fs_blur_h(in: VsOut) -> @location(0) vec4<f32> {
    let p = vec2<i32>(in.pos.xy);
    let r = i32(u.map.w);
    let last = i32(u.map.x) - 1;
    var sum = 0.0;
    for (var k = -r; k <= r; k = k + 1) {
        let x = clamp(p.x + k, 0, last);
        sum = sum + weight(u32(abs(k))) * textureLoad(map, vec2<i32>(x, p.y), 0).r;
    }
    return vec4<f32>(sum, 0.0, 0.0, 1.0);
}

@fragment
fn fs_blur_v(in: VsOut) -> @location(0) vec4<f32> {
    let p = vec2<i32>(in.pos.xy);
    let r = i32(u.map.w);
    let last = i32(u.map.y) - 1;
    var sum = 0.0;
    for (var k = -r; k <= r; k = k + 1) {
        let y = clamp(p.y + k, 0, last);
        sum = sum + weight(u32(abs(k))) * textureLoad(map, vec2<i32>(p.x, y), 0).r;
    }
    return vec4<f32>(sum, 0.0, 0.0, 1.0);
}

fn map_at(i: i32, j: i32) -> f32 {
    return textureLoad(map, vec2<i32>(i, j), 0).r;
}

// Pop: the pixel's sRGB luminance pushed away from the blurred map's (or, at
// half the strength, pulled toward it), faded out at both ends of the range,
// and the colour scaled to match.
fn pop(lin: vec3<f32>, pos: vec2<f32>) -> vec3<f32> {
    let y = dot(lin, LUMA);
    if (y < 1e-4) {
        return lin;
    }
    // Bilinear by hand, between texel centres, clamped to the edge.
    let size = vec2<f32>(source_size());
    let f = (pos / size) * vec2<f32>(f32(u.map.x), f32(u.map.y)) - vec2<f32>(0.5);
    let f0 = floor(f);
    let t = f - f0;
    let last = vec2<i32>(i32(u.map.x) - 1, i32(u.map.y) - 1);
    let i0 = clamp(vec2<i32>(f0), vec2<i32>(0), last);
    let i1 = clamp(vec2<i32>(f0) + vec2<i32>(1), vec2<i32>(0), last);
    let top = lerp(map_at(i0.x, i0.y), map_at(i1.x, i0.y), t.x);
    let bottom = lerp(map_at(i0.x, i1.y), map_at(i1.x, i1.y), t.x);
    let blurred = lerp(top, bottom, t.y);

    let lg = enc(y);
    let d = lg - blurred;
    let m = smoothstep(0.0, 0.15, lg) * (1.0 - smoothstep(0.85, 1.0, lg));
    let k = select(1.0, 0.5, u.finish.y < 0.0);
    let lg2 = clamp(lg + u.finish.y * k * d * m, 0.0, 1.0);
    return clamp(lin * dec(lg2) / y, vec3<f32>(0.0), vec3<f32>(1.0));
}

// The vignette: nothing out to 30 % of the way to the frame's corner, two
// stops at the corner, eased in between.
fn vignette(lin: vec3<f32>, pos: vec2<f32>) -> vec3<f32> {
    let o = pos - u.frame.xy;
    let l = u.frame_turn;
    let den = 1.0 + u.frame_warp.x * o.x + u.frame_warp.y * o.y;
    let n = vec2<f32>(o.x * l.x + o.y * l.y, o.x * l.z + o.y * l.w) / den / u.frame.zw;
    let d = sqrt((n.x * n.x + n.y * n.y) / 2.0);
    let t = clamp((d - 0.3) / 0.7, 0.0, 1.0);
    let f = t * t * (3.0 - 2.0 * t);
    return clamp(lin * exp2(u.finish.x * 2.0 * f), vec3<f32>(0.0), vec3<f32>(1.0));
}

// The still as far as pop, in the CPU's order: denoise (its taps skipped
// entirely at strength 0), front end, body, mixer, pop.
fn shaded(p: vec2<u32>, pos: vec2<f32>) -> vec3<f32> {
    var c: vec3<f32>;
    if (u.finish.w > 0.0) {
        c = denoised(vec2<i32>(p));
    } else {
        c = source(vec2<i32>(p));
    }
    var lin = grade_body(front_of(c, vec2<i32>(p)));
    if (mixer_on()) {
        lin = mixer(lin);
    }
    if (u.finish.y != 0.0) {
        lin = pop(lin, pos);
    }
    return lin;
}

// The encoded output, rounded to the byte it is stored as — here, half up,
// as the CPU's `quantize` rounds, because the conversion into the 8-bit
// target may round a near tie either way — and with the clipping warning:
// solid red where any channel is 255/255, solid blue where every channel is
// 0. The marks are the preview's alone; nothing a save writes has them.
fn output(e: vec3<f32>) -> vec3<f32> {
    let b = floor(clamp(e, vec3<f32>(0.0), vec3<f32>(1.0)) * 255.0 + 0.5);
    if (u.flags.y != 0u) {
        if (any(b >= vec3<f32>(255.0))) {
            return vec3<f32>(1.0, 0.15, 0.15);
        }
        if (all(b <= vec3<f32>(0.0))) {
            return vec3<f32>(0.2, 0.35, 1.0);
        }
    }
    return b / 255.0;
}

// A RAW is opaque; a still's alpha is passed through, never graded.
fn alpha_at(p: vec2<u32>) -> f32 {
    if (is_raw()) {
        return 1.0;
    }
    return textureLoad(src, p, 0).a;
}

// The still with no sharpening: everything, then the vignette and the
// encode, in one pass at the source's own resolution, so the fragment's
// position is the pixel's centre.
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let p = vec2<u32>(in.pos.xy);
    var lin = shaded(p, in.pos.xy);
    if (u.finish.x != 0.0) {
        lin = vignette(lin, in.pos.xy);
    }
    return vec4<f32>(output(linear_to_srgb(lin)), alpha_at(p));
}

// Sharpening, pass 1: the picture as far as pop, sRGB-encoded, into the
// offscreen texture the second pass reads its neighbours from.
@fragment
fn fs_shade(in: VsOut) -> @location(0) vec4<f32> {
    let p = vec2<u32>(in.pos.xy);
    return vec4<f32>(linear_to_srgb(shaded(p, in.pos.xy)), 1.0);
}

// The encoded colour pass 1 left at `p`, clamped to the edge, and its luma.
fn shaded_at(p: vec2<i32>) -> vec3<f32> {
    let q = clamp(p, vec2<i32>(0), vec2<i32>(textureDimensions(shaded_tex)) - vec2<i32>(1));
    return textureLoad(shaded_tex, q, 0).rgb;
}

// Sharpening, pass 2 (`grade::sharpen_at`): an unsharp mask on encoded luma
// with a threshold and a halo guard, the same step added to all three
// channels; then the vignette and the encode.
@fragment
fn fs_sharpen(in: VsOut) -> @location(0) vec4<f32> {
    // `grade::SHARPEN_TAPS`.
    var st = array<f32, 5>(0.05448868, 0.24420135, 0.40261996, 0.24420135, 0.05448868);
    let p = vec2<i32>(in.pos.xy);
    var blur = 0.0;
    var lo = 1e30;
    var hi = -1e30;
    for (var j = 0; j < 5; j = j + 1) {
        for (var i = 0; i < 5; i = i + 1) {
            let l = dot(shaded_at(p + vec2<i32>(i - 2, j - 2)), LUMA);
            blur = blur + st[i] * st[j] * l;
            if (i >= 1 && i <= 3 && j >= 1 && j <= 3) {
                lo = min(lo, l);
                hi = max(hi, l);
            }
        }
    }
    let q = shaded_at(p);
    let y0 = dot(q, LUMA);
    var d = y0 - blur;
    // `grade::SHARPEN_THRESHOLD`, `SHARPEN_FULL`, `SHARPEN_OVERSHOOT`.
    d = d * smoothstep(1.0 / 255.0, 4.0 / 255.0, abs(d));
    let y1 = clamp(y0 + u.finish.z * d, lo - 4.0 / 255.0, hi + 4.0 / 255.0);
    var e = clamp(q + vec3<f32>(y1 - y0), vec3<f32>(0.0), vec3<f32>(1.0));
    if (u.finish.x != 0.0) {
        e = linear_to_srgb(vignette(srgb_to_linear(e), in.pos.xy));
    }
    return vec4<f32>(output(e), alpha_at(vec2<u32>(p)));
}
"#;

/// The still pipeline's uniform block, laid out as `GRADE_WGSL`'s `Uniforms`.
///
/// The viewer's own rather than dv-playback's `FrameUniforms`: a still needs
/// the finish, the vignette's frame, the pop map's geometry and the RAW
/// front end, and none of those has a meaning in the frame shader. The two
/// grade lanes are still `GradeParams::to_uniforms`, which is the part that
/// has to agree — on a RAW with the highlights lane held at or above 0, as
/// the CPU holds it, since the front end's recovery is its negative half.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StillUniforms {
    pub grade_a: [f32; 4],
    pub grade_b: [f32; 4],
    /// Vignette, pop, and the sharpen and denoise strengths.
    pub finish: [f32; 4],
    pub frame: [f32; 4],
    /// The frame's map: `L` row-major, then the perspective row `g` and two
    /// lanes of padding (`grade::Frame::map_lanes`).
    pub frame_turn: [f32; 4],
    pub frame_warp: [f32; 4],
    pub map: [u32; 4],
    pub weights: [f32; WEIGHT_SLOTS],
    /// Mixer on, clipping marks on.
    pub flags: [u32; 4],
    pub raw_wb: [f32; 4],
    pub raw_m: [[f32; 4]; 3],
    /// `1 / ceiling` per channel, then `desat_from`.
    pub raw_ceiling: [f32; 4],
    /// `2^exposure`, `recover`, `recover_inv_reach`, `RECOVERY_KNEE`.
    pub raw_develop: [f32; 4],
    pub tone: [f32; 4],
    /// The denoise: `kl` and the luma range, `v` and the chroma range,
    /// `cw`, then the noise model.
    pub dn: [[f32; 4]; 4],
    /// The mixer's turn, saturation and luminance, eight bands each.
    pub mix: [[f32; 8]; 3],
}

impl StillUniforms {
    /// `raw` is the source's camera data when it is a developed RAW. Every
    /// number is worked out from the same `f32` lanes the rest of the grade
    /// reads, by the functions the CPU's still pipeline calls —
    /// `rawdev::develop_params`, `grade::sharpen_amount`, `grade::Denoise`,
    /// `grade::MixCoeffs` — so the two cannot round them differently.
    pub fn new(look: &Look, frame: Frame, map: MapSize, raw: Option<&RawImage>) -> StillUniforms {
        let (grade_a, mut grade_b) = look.grade.to_uniforms();
        let kernel = map.blur_weights();
        let mut weights = [0f32; WEIGHT_SLOTS];
        let taken = kernel.len().min(WEIGHT_SLOTS);
        weights[..taken].copy_from_slice(&kernel[..taken]);
        let is_raw = raw.is_some();
        let sharpen = grade::sharpen_amount(is_raw, look.finish.sharpen);
        let denoise = grade::denoise_amount(is_raw, look.finish.denoise);
        let dn = match raw {
            Some(raw) => Denoise::of(Pixels::Raw(raw), denoise),
            None => Denoise::of(Pixels::Srgb(&[]), denoise),
        };
        let (raw_wb, raw_m, raw_ceiling, raw_develop) = match raw {
            Some(raw) => {
                let d = rawdev::develop_params(raw, grade_a[3], grade_b[0], grade_a[0], grade_b[1]);
                grade_b[1] = grade_b[1].max(0.0);
                (
                    [d.wb[0], d.wb[1], d.wb[2], 1.0],
                    d.m.map(|row| [row[0], row[1], row[2], 0.0]),
                    [
                        d.inv_ceiling[0],
                        d.inv_ceiling[1],
                        d.inv_ceiling[2],
                        d.desat_from,
                    ],
                    [
                        d.exposure,
                        d.recover,
                        d.recover_inv_reach,
                        rawdev::RECOVERY_KNEE,
                    ],
                )
            }
            None => (
                [1.0, 1.0, 1.0, 0.0],
                [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                ],
                [1.0, 1.0, 1.0, 1.0],
                [1.0, 0.0, 0.0, rawdev::RECOVERY_KNEE],
            ),
        };
        let mix = MixCoeffs::new(&look.finish.mixer);
        let (frame_turn, frame_warp) = frame.map_lanes();
        StillUniforms {
            grade_a,
            grade_b,
            finish: [
                look.finish.vignette as f32,
                look.finish.pop as f32,
                sharpen,
                denoise,
            ],
            frame: [frame.cx, frame.cy, frame.hw, frame.hh],
            frame_turn,
            frame_warp,
            map: [map.width, map.height, map.taps, taken as u32 - 1],
            weights,
            flags: [
                !look.finish.mixer.is_identity() as u32,
                look.clipping as u32,
                0,
                0,
            ],
            raw_wb,
            raw_m,
            raw_ceiling,
            raw_develop,
            tone: [
                rawdev::BASE_GAIN,
                rawdev::TONE_C,
                rawdev::TONE_KC,
                rawdev::TONE_W,
            ],
            dn: [
                [dn.kl[0], dn.kl[1], dn.kl[2], dn.luma],
                [dn.v[0], dn.v[1], dn.v[2], dn.chroma],
                [dn.cw[0], dn.cw[1], dn.cw[2], 0.0],
                [dn.noise[0], dn.noise[1], 0.0, 0.0],
            ],
            mix: [mix.turn, mix.sat, mix.lum],
        }
    }

    /// Little-endian, field by field: every member is a 16-byte multiple, so
    /// there is no padding to write.
    pub fn to_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(UNIFORM_BYTES);
        let f32s = |out: &mut Vec<u8>, v: &[f32]| {
            for x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        };
        for lane in [
            self.grade_a,
            self.grade_b,
            self.finish,
            self.frame,
            self.frame_turn,
            self.frame_warp,
        ] {
            f32s(&mut out, &lane);
        }
        for v in self.map {
            out.extend_from_slice(&v.to_le_bytes());
        }
        f32s(&mut out, &self.weights);
        for v in self.flags {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for lane in [
            self.raw_wb,
            self.raw_m[0],
            self.raw_m[1],
            self.raw_m[2],
            self.raw_ceiling,
            self.raw_develop,
            self.tone,
        ] {
            f32s(&mut out, &lane);
        }
        for lane in self.dn {
            f32s(&mut out, &lane);
        }
        for bands in self.mix {
            f32s(&mut out, &bands);
        }
        out
    }
}

/// The size of `GRADE_WGSL`'s `Uniforms`: 30 `vec4`s.
const UNIFORM_BYTES: usize = 30 * 16;

/// A graded picture ready to draw.
#[derive(Clone, Copy)]
pub struct GradedTex {
    pub id: egui::TextureId,
    pub width: u32,
    pub height: u32,
}

struct Source {
    path: PathBuf,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    /// Whether this is a RAW's camera data rather than sRGB pixels. Part of
    /// what makes the source *this* source: a RAW that has been developed
    /// replaces the camera's preview under the same path and at the same size.
    raw: bool,
}

struct Target {
    /// Held to keep the texture alive behind `view`, which is what egui
    /// samples. Read only by the tolerance test.
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    id: egui::TextureId,
    width: u32,
    height: u32,
}

/// The pop map, twice: the blur goes across into `b` and back down into `a`,
/// so `a` holds the finished map.
struct Maps {
    size: MapSize,
    a: wgpu::TextureView,
    b: wgpu::TextureView,
}

/// The sharpen pass's input ([`SHADED_FORMAT`]), at the source's size.
struct Shaded {
    view: wgpu::TextureView,
    width: u32,
    height: u32,
}

/// The preview pipeline. One per app; it holds at most one source picture and
/// one graded copy of it, both freed when edit mode ends.
pub struct GradePreview {
    pipeline: wgpu::RenderPipeline,
    map_pipeline: wgpu::RenderPipeline,
    blur_h_pipeline: wgpu::RenderPipeline,
    blur_v_pipeline: wgpu::RenderPipeline,
    shade_pipeline: wgpu::RenderPipeline,
    sharpen_pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    /// A one-texel stand-in bound where the map goes when pop is off, so the
    /// final pass has one layout whether or not there is a map — and where an
    /// sRGB source would go when the source is a RAW, and the sharpen pass's
    /// input when there is none.
    blank: wgpu::TextureView,
    /// The same for the RAW source's binding, when the source is sRGB.
    blank_raw: wgpu::TextureView,
    source: Option<Source>,
    maps: Option<Maps>,
    /// Only while the sharpen strength is not zero.
    shaded: Option<Shaded>,
    target: Option<Target>,
    /// The grade and the mixer the maps were built from. The pop amount is
    /// not part of it: the map is of the graded picture, and pop only decides
    /// how hard to push against it.
    map_grade: Option<(GradeParams, Mixer)>,
    /// What is already rendered into `target`.
    current: Option<(Look, Frame)>,
}

impl GradePreview {
    pub fn new(device: &wgpu::Device) -> GradePreview {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dlv-grade"),
            source: wgpu::ShaderSource::Wgsl(GRADE_WGSL.into()),
        });
        // Unfilterable on purpose: every read is a `textureLoad`, and saying
        // so lets one layout take both the RGBA source and the float map.
        let texture_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dlv-grade-bind"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                texture_entry(1),
                texture_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                texture_entry(4),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dlv-grade-pipeline"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let make = |entry: &str, format: wgpu::TextureFormat| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let one_texel = |label: &str, format: wgpu::TextureFormat| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        let blank = one_texel("dlv-grade-blank", MAP_FORMAT);
        let blank_raw = one_texel("dlv-grade-blank-raw", RAW_FORMAT);
        GradePreview {
            pipeline: make("fs_main", FORMAT),
            map_pipeline: make("fs_map", MAP_FORMAT),
            blur_h_pipeline: make("fs_blur_h", MAP_FORMAT),
            blur_v_pipeline: make("fs_blur_v", MAP_FORMAT),
            shade_pipeline: make("fs_shade", SHADED_FORMAT),
            sharpen_pipeline: make("fs_sharpen", FORMAT),
            layout,
            blank,
            blank_raw,
            source: None,
            maps: None,
            shaded: None,
            target: None,
            map_grade: None,
            current: None,
        }
    }

    /// The graded picture for `look`, rendering it if the look, the vignette's
    /// `frame` (in source pixels) or the picture have changed. `None` means
    /// "identity — draw the original", the fast path §4.5 asks to keep free:
    /// for a developed RAW the original is its neutral develop, which is what
    /// this pass makes of it at the identity anyway. With the clipping marks
    /// on there is no such shortcut: the original has no marks to draw.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        path: &Path,
        width: u32,
        height: u32,
        pixels: Pixels<'_>,
        look: &Look,
        frame: Frame,
    ) -> Option<GradedTex> {
        if look.is_identity() && !look.clipping {
            return None;
        }
        self.render(
            device, queue, renderer, path, width, height, pixels, look, frame,
        )
    }

    /// [`Self::update`] without the identity shortcut — which the tolerance
    /// test needs, to check that the shortcut and the pass agree.
    #[allow(clippy::too_many_arguments)]
    fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        path: &Path,
        width: u32,
        height: u32,
        pixels: Pixels<'_>,
        look: &Look,
        frame: Frame,
    ) -> Option<GradedTex> {
        let (width, height) = (width.max(1), height.max(1));
        self.ensure_source(device, queue, path, width, height, pixels);
        self.ensure_target(device, renderer, width, height);
        let pop_on = look.finish.pop != 0.0;
        let map_size = MapSize::of(width, height);
        if pop_on {
            self.ensure_maps(device, map_size);
        }
        let raw = match pixels {
            Pixels::Raw(raw) => Some(raw),
            Pixels::Srgb(_) => None,
        };
        // The second pass, and the texture between the two, only while
        // there is something to sharpen.
        let sharpen_on = grade::sharpen_amount(raw.is_some(), look.finish.sharpen) > 0.0;
        if sharpen_on {
            self.ensure_shaded(device, width, height);
        } else {
            self.shaded = None;
        }
        let (Some(source), Some(target)) = (&self.source, &self.target) else {
            return None;
        };
        let tex = GradedTex {
            id: target.id,
            width: target.width,
            height: target.height,
        };
        if self.current == Some((*look, frame)) {
            return Some(tex);
        }

        let bytes = StillUniforms::new(look, frame, map_size, raw).to_bytes();
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlv-grade-uniforms"),
            size: bytes.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&buffer, 0, &bytes);
        // The source in its own binding, and a stand-in in the other kind's.
        let (srgb_view, raw_view) = if source.raw {
            (&self.blank, &source.view)
        } else {
            (&source.view, &self.blank_raw)
        };
        let bind_with = |map: &wgpu::TextureView, shaded: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("dlv-grade-bind"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(srgb_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(map),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(raw_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(shaded),
                    },
                ],
            })
        };
        let bind = |map: &wgpu::TextureView| bind_with(map, &self.blank);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("dlv-grade"),
        });
        let maps = self.maps.as_ref().filter(|_| pop_on);
        let map_grade = (look.grade, look.finish.mixer);
        let mut rebuilt = false;
        if let Some(maps) = maps {
            if self.map_grade != Some(map_grade) {
                // The map pass reads only the source; `b` sits in the map slot
                // because a texture cannot be read and rendered in one pass.
                run_pass(&mut encoder, &self.map_pipeline, &bind(&maps.b), &maps.a);
                run_pass(&mut encoder, &self.blur_h_pipeline, &bind(&maps.a), &maps.b);
                run_pass(&mut encoder, &self.blur_v_pipeline, &bind(&maps.b), &maps.a);
                rebuilt = true;
            }
        }
        let final_map = maps.map_or(&self.blank, |m| &m.a);
        match &self.shaded {
            Some(shaded) if sharpen_on => {
                run_pass(
                    &mut encoder,
                    &self.shade_pipeline,
                    &bind(final_map),
                    &shaded.view,
                );
                let sharpen = bind_with(&self.blank, &shaded.view);
                run_pass(&mut encoder, &self.sharpen_pipeline, &sharpen, &target.view);
            }
            _ => run_pass(&mut encoder, &self.pipeline, &bind(final_map), &target.view),
        }
        queue.submit([encoder.finish()]);
        if rebuilt {
            self.map_grade = Some(map_grade);
        }
        self.current = Some((*look, frame));
        Some(tex)
    }

    /// Upload the picture the grade starts from, unless it is already up.
    /// An sRGB still goes up as its own bytes; a RAW goes up as its camera
    /// data, the `u16` samples unchanged, eight bytes a pixel.
    fn ensure_source(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        path: &Path,
        width: u32,
        height: u32,
        pixels: Pixels<'_>,
    ) {
        let raw = matches!(pixels, Pixels::Raw(_));
        if let Some(s) = &self.source {
            if s.path == path && s.width == width && s.height == height && s.raw == raw {
                return;
            }
        }
        let format = if raw { RAW_FORMAT } else { FORMAT };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-grade-source"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        match pixels {
            Pixels::Srgb(rgba) => queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                extent,
            ),
            // The camera data goes up a strip of rows at a time through one
            // small buffer, so the upload never holds a second copy of the
            // whole picture beside the one the library already has.
            Pixels::Raw(r) => {
                let stride = width as usize * 8;
                let mut strip = vec![0u8; stride * RAW_STRIP_ROWS as usize];
                for y in (0..height).step_by(RAW_STRIP_ROWS as usize) {
                    let rows = RAW_STRIP_ROWS.min(height - y);
                    let bytes = &mut strip[..stride * rows as usize];
                    rawdev::write_cam_le(r, y as usize, bytes, stride);
                    queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d { x: 0, y, z: 0 },
                            aspect: wgpu::TextureAspect::All,
                        },
                        bytes,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(stride as u32),
                            rows_per_image: Some(rows),
                        },
                        wgpu::Extent3d {
                            width,
                            height: rows,
                            depth_or_array_layers: 1,
                        },
                    );
                }
            }
        }
        self.source = Some(Source {
            path: path.to_path_buf(),
            view: texture.create_view(&wgpu::TextureViewDescriptor::default()),
            width,
            height,
            raw,
        });
        // A new picture invalidates whatever was graded, and the map of it.
        self.current = None;
        self.map_grade = None;
    }

    fn ensure_maps(&mut self, device: &wgpu::Device, size: MapSize) {
        if self.maps.as_ref().is_some_and(|m| m.size == size) {
            return;
        }
        let make = |label: &str| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: size.width,
                        height: size.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: MAP_FORMAT,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        self.maps = Some(Maps {
            size,
            a: make("dlv-grade-map-a"),
            b: make("dlv-grade-map-b"),
        });
        self.map_grade = None;
    }

    fn ensure_shaded(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        if self
            .shaded
            .as_ref()
            .is_some_and(|s| s.width == width && s.height == height)
        {
            return;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-grade-shaded"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: SHADED_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        self.shaded = Some(Shaded {
            view: texture.create_view(&wgpu::TextureViewDescriptor::default()),
            width,
            height,
        });
    }

    fn ensure_target(
        &mut self,
        device: &wgpu::Device,
        renderer: &mut egui_wgpu::Renderer,
        width: u32,
        height: u32,
    ) {
        if let Some(t) = &self.target {
            if t.width == width && t.height == height {
                return;
            }
        }
        self.free_target(renderer);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-grade-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            // COPY_SRC costs nothing when nothing reads it, and it is what
            // lets `tests::cpu_matches_gpu` compare this exact pipeline's
            // output against `dlv_doc::grade` (§7 risk 6).
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let id = renderer.register_native_texture(device, &view, wgpu::FilterMode::Linear);
        self.target = Some(Target {
            _texture: texture,
            view,
            id,
            width,
            height,
        });
    }

    fn free_target(&mut self, renderer: &mut egui_wgpu::Renderer) {
        if let Some(t) = self.target.take() {
            renderer.free_texture(&t.id);
        }
        self.current = None;
    }

    /// The graded texture, for the CPU-vs-GPU tolerance test only.
    #[cfg(test)]
    fn target_texture(&self) -> Option<&wgpu::Texture> {
        self.target.as_ref().map(|t| &t._texture)
    }

    /// Is it holding anything on the GPU — a source upload, a target, a map?
    pub fn is_holding(&self) -> bool {
        self.source.is_some()
            || self.target.is_some()
            || self.maps.is_some()
            || self.shaded.is_some()
    }

    /// Drop every texture and the egui registration — on leaving edit mode,
    /// on navigating away, and on quit. Anything still holding the target's id
    /// must stop drawing it in the same breath (`app.rs::close_grade`).
    pub fn clear(&mut self, renderer: &mut egui_wgpu::Renderer) {
        self.free_target(renderer);
        self.source = None;
        self.maps = None;
        self.shaded = None;
        self.map_grade = None;
    }
}

/// One full-screen triangle into `view`.
fn run_pass(
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::RenderPipeline,
    bind_group: &wgpu::BindGroup,
    view: &wgpu::TextureView,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("dlv-grade"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        depth_stencil_attachment: None,
        ..Default::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    pass.draw(0..3, 0..1);
}

// ── The panel ──────────────────────────────────────────────────────────────

/// Everything the grade panel's sliders move: delightvideo's grade and the
/// viewer's finish, side by side. Small and `Copy`, so a slider move reads it
/// out of the document, changes one field and writes it back, without
/// touching the rest of the document.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Look {
    pub grade: GradeParams,
    pub finish: Finish,
    /// Mark clipped output in the preview: red where any channel lands on
    /// 255, blue where all three land on 0. A way of looking, not part of
    /// the grade — the document never holds it, [`Look::of`] reads it as
    /// off, and nothing a save writes is marked.
    pub clipping: bool,
}

impl Look {
    pub fn of(doc: &EditDoc) -> Look {
        Look {
            grade: doc.grade,
            finish: doc.finish,
            clipping: false,
        }
    }

    pub fn store(self, doc: &mut EditDoc) {
        doc.grade = self.grade;
        doc.finish = self.finish;
    }

    /// The grade and the finish leave the picture as it is. The clipping
    /// marks are not part of that question: a look with them on and nothing
    /// else moved is still the identity, and only the preview, which has
    /// marks to draw, treats it otherwise.
    pub fn is_identity(&self) -> bool {
        self.grade.is_identity() && self.finish.is_identity()
    }
}

/// One slider: what it is called, how to read and write it, its range, and
/// how its number reads.
///
/// `label` doubles as the row's id: the panel's section table names rows by
/// it (`ui::gradepanel::SECTIONS`), so the table and this list cannot drift
/// apart by an index.
#[derive(Clone, Copy)]
pub struct Slider {
    pub label: &'static str,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    get: fn(&Look) -> f64,
    set: fn(&mut Look, f64),
    /// The value column's text. A field rather than a match on the label,
    /// because the same row can read in different units on different
    /// pictures — a RAW's temperature is a colour temperature in Kelvin, a
    /// finished picture's is a shift.
    pub format: fn(f64) -> String,
}

/// Stops read as stops, with their sign — "+1.00" is a photographic
/// instruction and "1.00" is a number. Two places, not one: a fine drag or
/// `Shift`+arrow moves exposure by a fiftieth of a stop, and a readout that
/// rounded it away would show nothing happening.
fn fmt_stops(v: f64) -> String {
    format!("{:+.2}", clean_zero(v))
}

/// A gain around 1, which has no sign to show.
fn fmt_plain(v: f64) -> String {
    format!("{:.2}", clean_zero(v))
}

/// A shift either way from 0.
fn fmt_signed(v: f64) -> String {
    format!("{:+.2}", clean_zero(v))
}

/// `-0.004` rounds to "-0.00", which reads as a value that is not neutral.
fn clean_zero(v: f64) -> f64 {
    if v.abs() < 0.005 {
        0.0
    } else {
        v
    }
}

/// How many of [`SLIDERS`] are the grade every picture has; the rest are a
/// still's finish.
pub const GRADE_ROWS: usize = 8;

/// The grade panel's rows.
///
/// dv-core calls this "the seven sliders" and then lists eight fields;
/// highlights and shadows are one control in the writing and two in the
/// struct. The panel shows what the struct has, in the order the eye works
/// through a grade: light, then colour, then the ends of the range — and on a
/// still, the finish after it.
///
/// Temperature and tint reach ±3, three times as far as dv-core's doc comment
/// says: the arithmetic is the same gains, and a picture shot under the wrong
/// white balance needs more than a third of a correction.
pub const SLIDERS: &[Slider] = &[
    Slider {
        label: "exposure",
        min: -3.0,
        max: 3.0,
        step: 0.1,
        get: |l| l.grade.exposure,
        set: |l, v| l.grade.exposure = v,
        format: fmt_stops,
    },
    Slider {
        label: "contrast",
        min: 0.5,
        max: 1.5,
        step: 0.02,
        get: |l| l.grade.contrast,
        set: |l, v| l.grade.contrast = v,
        format: fmt_plain,
    },
    Slider {
        label: "temperature",
        min: -3.0,
        max: 3.0,
        step: 0.05,
        get: |l| l.grade.temperature,
        set: |l, v| l.grade.temperature = v,
        format: fmt_signed,
    },
    Slider {
        label: "tint",
        min: -3.0,
        max: 3.0,
        step: 0.05,
        get: |l| l.grade.tint,
        set: |l, v| l.grade.tint = v,
        format: fmt_signed,
    },
    Slider {
        label: "saturation",
        min: 0.0,
        max: 2.0,
        step: 0.02,
        get: |l| l.grade.saturation,
        set: |l, v| l.grade.saturation = v,
        format: fmt_plain,
    },
    Slider {
        label: "vibrance",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |l| l.grade.vibrance,
        set: |l, v| l.grade.vibrance = v,
        format: fmt_signed,
    },
    Slider {
        label: "highlights",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |l| l.grade.highlights,
        set: |l, v| l.grade.highlights = v,
        format: fmt_signed,
    },
    Slider {
        label: "shadows",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |l| l.grade.shadows,
        set: |l, v| l.grade.shadows = v,
        format: fmt_signed,
    },
    Slider {
        label: "vignette",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |l| l.finish.vignette,
        set: |l, v| l.finish.vignette = v,
        format: fmt_signed,
    },
    Slider {
        label: "pop",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |l| l.finish.pop,
        set: |l, v| l.finish.pop = v,
        format: fmt_signed,
    },
    // The detail pair. Written with a RAW's range, the wider of the two:
    // on any other source the panel narrows it to start at 0 ([`row`]),
    // because a JPEG has no sharpening of its own left to take away.
    Slider {
        label: "sharpen",
        min: dlv_doc::grade::RAW_DETAIL_RANGE.0,
        max: dlv_doc::grade::RAW_DETAIL_RANGE.1,
        step: 0.05,
        get: |l| l.finish.sharpen,
        set: |l, v| l.finish.sharpen = v,
        format: fmt_signed,
    },
    Slider {
        label: "noise",
        min: dlv_doc::grade::RAW_DETAIL_RANGE.0,
        max: dlv_doc::grade::RAW_DETAIL_RANGE.1,
        step: 0.05,
        get: |l| l.finish.denoise,
        set: |l, v| l.finish.denoise = v,
        format: fmt_signed,
    },
];

/// One band's three rows. A macro because each row's reader and writer is a
/// plain `fn`, and a plain `fn` cannot capture which band it is.
macro_rules! mixer_rows {
    ($($band:literal)*) => {
        [$(
            Slider {
                label: "hue",
                min: -1.0,
                max: 1.0,
                step: 0.02,
                get: |l| l.finish.mixer.bands[$band].hue,
                set: |l, v| l.finish.mixer.bands[$band].hue = v,
                format: fmt_signed,
            },
            Slider {
                label: "saturation",
                min: -1.0,
                max: 1.0,
                step: 0.02,
                get: |l| l.finish.mixer.bands[$band].sat,
                set: |l, v| l.finish.mixer.bands[$band].sat = v,
                format: fmt_signed,
            },
            Slider {
                label: "luminance",
                min: -1.0,
                max: 1.0,
                step: 0.02,
                get: |l| l.finish.mixer.bands[$band].lum,
                set: |l, v| l.finish.mixer.bands[$band].lum = v,
                format: fmt_signed,
            },
        )*]
    };
}

/// The colour mixer's rows: hue, saturation and luminance for each of the
/// eight bands, band after band (`dlv_doc::grade::BAND_NAMES`' order). The
/// panel shows the three of the band its chips have selected, so the labels
/// repeat — a mixer row is found by [`mix_row`], never by its label.
pub const MIXER: [Slider; MIX_ROWS] = mixer_rows!(0 1 2 3 4 5 6 7);

/// The mixer's rows come after [`SLIDERS`]: a row index below this is one of
/// those, and one at or above it is `MIX_BASE + band · 3 + k`, `k` being hue,
/// saturation and luminance in that order.
pub const MIX_BASE: usize = SLIDERS.len();
pub const MIX_ROWS: usize = 3 * 8;
/// Every row there is.
pub const ROWS: usize = MIX_BASE + MIX_ROWS;

/// The row of band `band`'s `k`th slider (0 hue, 1 saturation, 2 luminance).
pub fn mix_row(band: usize, k: usize) -> usize {
    MIX_BASE + band.min(7) * 3 + k.min(2)
}

/// Which band and which of its three a row is, when it is a mixer row.
pub fn mix_of(row: usize) -> Option<(usize, usize)> {
    (MIX_BASE..ROWS)
        .contains(&row)
        .then(|| ((row - MIX_BASE) / 3, (row - MIX_BASE) % 3))
}

/// Row `row`, whichever table it is in.
pub fn slider(row: usize) -> Option<&'static Slider> {
    match row.checked_sub(MIX_BASE) {
        Some(m) => MIXER.get(m),
        None => SLIDERS.get(row),
    }
}

/// Is this one of the detail pair, whose range is the source's?
pub fn is_detail(s: &Slider) -> bool {
    matches!(s.label, "sharpen" | "noise")
}

/// The rows this document shows. The finish is a still's alone: a clip and
/// an animation grade per frame through paths that have no map and no frame
/// to measure a vignette against, so on those the panel is the eight grade
/// rows and nothing that would silently do nothing.
pub fn sliders(media: Media) -> &'static [Slider] {
    if media == Media::Still {
        SLIDERS
    } else {
        &SLIDERS[..GRADE_ROWS]
    }
}

/// Row `row` as this document has it: `None` for a row it does not show (a
/// clip's finish, its mixer), and the detail pair held to `detail` — the
/// source's own range (`dlv_doc::grade::detail_range`).
pub fn row(media: Media, i: usize, detail: (f64, f64)) -> Option<Slider> {
    if media != Media::Still && i >= GRADE_ROWS {
        return None;
    }
    let s = *slider(i)?;
    Some(if is_detail(&s) {
        s.with_range(detail)
    } else {
        s
    })
}

impl Slider {
    pub fn value(&self, l: &Look) -> f64 {
        (self.get)(l)
    }

    /// The same slider over `(min, max)`.
    pub fn with_range(self, (min, max): (f64, f64)) -> Slider {
        Slider { min, max, ..self }
    }

    /// Where the knob sits, 0–1.
    pub fn fraction(&self, l: &Look) -> f32 {
        (((self.get)(l) - self.min) / (self.max - self.min)).clamp(0.0, 1.0) as f32
    }

    /// Move by `steps` steps. A fraction of a step (`Shift`+arrow's fifth)
    /// snaps to a grid that fine, so it is not rounded straight back to
    /// where it started; whole steps snap to the step grid.
    pub fn nudge(&self, l: &mut Look, steps: f64) {
        let v = ((self.get)(l) + steps * self.step).clamp(self.min, self.max);
        // Snap to the step grid so a slider walked up and down lands back on
        // its identity value exactly, rather than at 1.0000001.
        let grid = self.step * steps.abs().clamp(f64::EPSILON, 1.0);
        (self.set)(l, self.snap(v, grid));
    }

    /// `v` on the grid of `grid`, inside the range, and **exactly** the
    /// identity when it is within a hair of it: `0.004 × 250` is not always
    /// `1.0` in binary, and a contrast left at 1.0000000000000002 would keep
    /// the grade's fast path switched off for good.
    fn snap(&self, v: f64, grid: f64) -> f64 {
        let snapped = ((v / grid).round() * grid).clamp(self.min, self.max);
        let neutral = (self.get)(&Look::default());
        if (snapped - neutral).abs() < grid * 1e-6 {
            neutral
        } else {
            snapped
        }
    }

    /// The identity's place on the track, 0–1: where the panel draws its
    /// neutral tick.
    pub fn neutral_fraction(&self) -> f32 {
        self.fraction(&Look::default())
    }

    /// The value as `format` reads it.
    pub fn text(&self, l: &Look) -> String {
        (self.format)(self.value(l))
    }

    /// A number typed into the value column, as it is: clamped into the
    /// range, but not snapped — typing "0.37" is asking for 0.37, not for
    /// the nearest step to it.
    pub fn set_value(&self, l: &mut Look, v: f64) {
        if v.is_finite() {
            (self.set)(l, v.clamp(self.min, self.max));
        }
    }

    /// Put this one slider back where it started. `false` when it was already
    /// there, so a double-click on an untouched row costs no undo step.
    pub fn reset(&self, l: &mut Look) -> bool {
        let neutral = (self.get)(&Look::default());
        if (self.get)(l) == neutral {
            return false;
        }
        (self.set)(l, neutral);
        true
    }

    pub fn set_fraction(&self, l: &mut Look, f: f32) {
        (self.set)(l, self.snap(self.at_fraction(f), self.step));
    }

    /// [`Slider::set_fraction`] for a drag, which `Shift` makes fine: the
    /// pointer then counts a fifth, and the value snaps to a fifth of a step
    /// so the extra precision is not rounded away again.
    pub fn set_fraction_fine(&self, l: &mut Look, f: f32, fine: bool) {
        if !fine {
            return self.set_fraction(l, f);
        }
        (self.set)(l, self.snap(self.at_fraction(f), self.step / 5.0));
    }

    fn at_fraction(&self, f: f32) -> f64 {
        self.min + (self.max - self.min) * f.clamp(0.0, 1.0) as f64
    }
}

/// Move `steps` along the focused slider. Returns true when something changed,
/// so the caller knows whether to take an undo checkpoint. `detail` is the
/// source's range for the detail pair ([`row`]).
pub fn nudge(state: &mut EditState, steps: f64, detail: (f64, f64)) -> bool {
    let Some(slider) = row(state.media, state.grade_row, detail) else {
        return false;
    };
    let before = Look::of(&state.doc);
    let mut next = before;
    slider.nudge(&mut next, steps);
    if next == before {
        return false;
    }
    // One checkpoint per *gesture* would be nicer than one per keypress, but
    // a snapshot is a struct of ten doubles and the history is bounded.
    state.checkpoint();
    next.store(&mut state.doc);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlv_doc::edit::Rect;
    use dlv_doc::Orientation;
    use std::path::Path;

    /// The detail pair's range on a RAW, where 0 is the camera's own and the
    /// slider reaches below it.
    const RAW: (f64, f64) = dlv_doc::grade::RAW_DETAIL_RANGE;
    const SRGB: (f64, f64) = dlv_doc::grade::SRGB_DETAIL_RANGE;

    #[test]
    fn every_slider_has_the_identity_inside_its_range() {
        let l = Look::default();
        for s in SLIDERS.iter().chain(MIXER.iter()) {
            let v = s.value(&l);
            assert!(v >= s.min && v <= s.max, "{}: {v}", s.label);
        }
        assert_eq!(SLIDERS.len(), 12);
        assert_eq!(ROWS, 12 + 24);
    }

    /// The detail pair spans the source's range — below 0 on a RAW, from 0 on
    /// anything else — and every other row is the same on both.
    #[test]
    fn the_detail_rows_take_the_sources_range() {
        for label in ["sharpen", "noise"] {
            let i = SLIDERS
                .iter()
                .position(|s| s.label == label)
                .expect("a row");
            let raw = row(Media::Still, i, RAW).expect("a still has it");
            let srgb = row(Media::Still, i, SRGB).expect("a still has it");
            assert_eq!((raw.min, raw.max), (-1.0, 2.0), "{label}");
            assert_eq!((srgb.min, srgb.max), (0.0, 2.0), "{label}");
            assert_eq!(raw.step, 0.05);
            assert_eq!(srgb.neutral_fraction(), 0.0, "neutral is the left end");
            let mut state = EditState::new(Path::new("/tmp/x.png"), Media::Still);
            state.grade_row = i;
            assert!(!nudge(&mut state, -1.0, SRGB), "nothing below off");
            assert!(nudge(&mut state, -1.0, RAW), "a RAW goes below its default");
            assert!(row(Media::Video, i, RAW).is_none(), "a clip has no detail");
        }
        let exposure = row(Media::Still, 0, SRGB).expect("exposure");
        assert_eq!(
            (exposure.min, exposure.max),
            (SLIDERS[0].min, SLIDERS[0].max)
        );
    }

    /// Each mixer row reads and writes its own band's own field, and a clip
    /// has none of them.
    #[test]
    fn the_mixer_rows_are_band_by_band() {
        for band in 0..8 {
            for k in 0..3 {
                let i = mix_row(band, k);
                assert_eq!(mix_of(i), Some((band, k)));
                let s = row(Media::Still, i, SRGB).expect("a mixer row");
                assert_eq!(s.label, ["hue", "saturation", "luminance"][k]);
                let mut l = Look::default();
                s.set_value(&mut l, 0.5);
                let b = l.finish.mixer.bands[band];
                assert_eq!([b.hue, b.sat, b.lum][k], 0.5, "band {band} row {k}");
                let others = l
                    .finish
                    .mixer
                    .bands
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != band)
                    .all(|(_, b)| *b == dlv_doc::grade::Band::default());
                assert!(others, "band {band} row {k} touched another band");
                assert!(row(Media::Video, i, SRGB).is_none());
                assert!(row(Media::Animated, i, SRGB).is_none());
            }
        }
        assert_eq!(mix_of(MIX_BASE - 1), None);
        assert_eq!(mix_of(ROWS), None);
        assert!(slider(ROWS).is_none());
    }

    /// A still has the finish; nothing else does, and what is left is the
    /// eight rows every grade has, in the same order.
    #[test]
    fn only_a_still_shows_the_finish() {
        assert_eq!(sliders(Media::Still).len(), 12);
        for media in [Media::Animated, Media::Video] {
            let rows: Vec<&str> = sliders(media).iter().map(|s| s.label).collect();
            assert_eq!(rows.len(), GRADE_ROWS, "{media:?}");
            assert!(!rows.contains(&"vignette") && !rows.contains(&"pop"));
        }
        assert_eq!(SLIDERS[GRADE_ROWS - 1].label, "shadows");
        assert_eq!(SLIDERS[GRADE_ROWS].label, "vignette");
        assert_eq!(SLIDERS[GRADE_ROWS + 1].label, "pop");
    }

    /// Walking a slider up and back has to return to the *identity*, or a
    /// grade nobody wanted would keep the fast path switched off forever.
    #[test]
    fn a_slider_walked_up_and_back_is_the_identity_again() {
        for i in 0..ROWS {
            let s = slider(i).expect("a row");
            let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
            state.grade_row = i;
            for _ in 0..5 {
                nudge(&mut state, 1.0, RAW);
            }
            assert!(!Look::of(&state.doc).is_identity(), "{}", s.label);
            for _ in 0..5 {
                nudge(&mut state, -1.0, RAW);
            }
            assert!(
                Look::of(&state.doc).is_identity(),
                "{} did not come back: {:?}",
                s.label,
                Look::of(&state.doc)
            );
        }
    }

    #[test]
    fn a_slider_clamps_at_both_ends_and_stops_reporting_change() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        state.grade_row = 0; // exposure, ±3
        for _ in 0..200 {
            nudge(&mut state, 1.0, RAW);
        }
        assert!((state.doc.grade.exposure - 3.0).abs() < 1e-9);
        assert!(
            !nudge(&mut state, 1.0, RAW),
            "a pinned slider still reports change"
        );
    }

    #[test]
    fn temperature_and_tint_reach_three() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        for (row, get) in [
            (
                2,
                (|d: &EditDoc| d.grade.temperature) as fn(&EditDoc) -> f64,
            ),
            (3, |d: &EditDoc| d.grade.tint),
        ] {
            state.grade_row = row;
            for _ in 0..200 {
                nudge(&mut state, 1.0, RAW);
            }
            assert!((get(&state.doc) - 3.0).abs() < 1e-9, "row {row}");
            for _ in 0..400 {
                nudge(&mut state, -1.0, RAW);
            }
            assert!((get(&state.doc) + 3.0).abs() < 1e-9, "row {row}");
        }
    }

    /// A clip has no finish: a row past its eight grade rows has nothing to
    /// nudge. (The arrows' walk is the panel's, `ui::gradepanel`.)
    #[test]
    fn a_clip_has_no_finish_row_to_nudge() {
        let mut clip = EditState::new(Path::new("/tmp/x.mp4"), crate::edit::Media::Video);
        clip.grade_row = GRADE_ROWS + 1;
        assert!(!nudge(&mut clip, 1.0, RAW), "a clip has no pop to nudge");
        assert!(Look::of(&clip.doc).is_identity());
    }

    /// A fifth of a step (`Shift`+arrow, a fine drag) is a real move, and
    /// walking it back lands on the identity exactly, on every row.
    #[test]
    fn a_fine_step_moves_and_walks_back_to_the_identity() {
        for s in SLIDERS.iter().chain(MIXER.iter()) {
            let mut l = Look::default();
            for _ in 0..7 {
                s.nudge(&mut l, 0.2);
            }
            let moved = s.value(&l) - s.value(&Look::default());
            assert!(
                (moved - 7.0 * s.step / 5.0).abs() < 1e-9,
                "{}: {moved}",
                s.label
            );
            for _ in 0..7 {
                s.nudge(&mut l, -0.2);
            }
            assert!(l.is_identity(), "{} did not come back: {l:?}", s.label);
            // Ctrl's five steps are five steps.
            s.nudge(&mut l, 5.0);
            assert!((s.value(&l) - s.value(&Look::default()) - 5.0 * s.step).abs() < 1e-9);
        }
    }

    /// A fine drag lands between steps; a plain one only on them; a typed
    /// number lands where it was typed, inside the range.
    #[test]
    fn fine_drags_and_typed_values_are_as_precise_as_they_say() {
        let exposure = &SLIDERS[0];
        let mut l = Look::default();
        // 0.5 + 0.0033 of a −3…3 track is 0.02 stops: a fifth of a step.
        exposure.set_fraction_fine(&mut l, 0.5 + 0.02 / 6.0, true);
        assert!((l.grade.exposure - 0.02).abs() < 1e-9);
        exposure.set_fraction_fine(&mut l, 0.5 + 0.02 / 6.0, false);
        assert_eq!(l.grade.exposure, 0.0, "a plain drag snaps to the step");
        exposure.set_value(&mut l, 0.37);
        assert!((l.grade.exposure - 0.37).abs() < 1e-12);
        exposure.set_value(&mut l, 99.0);
        assert_eq!(l.grade.exposure, 3.0);
        exposure.set_value(&mut l, f64::NAN);
        assert_eq!(l.grade.exposure, 3.0, "nothing typed that is not a number");
    }

    #[test]
    fn every_row_formats_through_its_own_formatter() {
        let l = Look::default();
        assert_eq!(SLIDERS[0].text(&l), "+0.00");
        assert_eq!(SLIDERS[1].text(&l), "1.00");
        assert_eq!(fmt_signed(-0.001), "+0.00", "no negative zero");
        assert_eq!(fmt_signed(-0.5), "-0.50");
    }

    #[test]
    fn the_fraction_is_zero_at_min_and_one_at_max() {
        let mut l = Look::default();
        for s in SLIDERS {
            (s.set)(&mut l, s.min);
            assert!(s.fraction(&l).abs() < 1e-6, "{}", s.label);
            (s.set)(&mut l, s.max);
            assert!((s.fraction(&l) - 1.0).abs() < 1e-6, "{}", s.label);
        }
    }

    #[test]
    fn the_uniform_block_is_the_size_the_shader_declares() {
        let u = StillUniforms::new(
            &Look::default(),
            Frame::whole(1200, 800),
            MapSize::of(1200, 800),
            None,
        );
        // Seven vec4s (the frame's map the sixth and seventh), five for the
        // weights, the flags, seven for a RAW, four for the denoise and six
        // for the mixer.
        assert_eq!(u.to_bytes().len(), 480);
        assert_eq!(u.to_bytes().len(), UNIFORM_BYTES);
        assert_eq!(u.map, [512, 341, 3, 16]);
        let (a, b) = GradeParams::default().to_uniforms();
        assert_eq!((u.grade_a, u.grade_b), (a, b));
        assert_eq!(u.raw_wb[3], 0.0, "an sRGB source says so");
        assert_eq!(u.finish[2..], [0.0, 0.0], "an sRGB source's detail is off");
        assert_eq!(u.flags, [0, 0, 0, 0]);

        // A RAW's lanes are `rawdev`'s and `grade`'s own numbers for the same
        // sliders — the highlights lane held at 0 and above, its negative half
        // being the front end's.
        let raw = raw_scene(8, 6);
        let look = Look {
            grade: GradeParams {
                temperature: 1.0,
                tint: -0.5,
                exposure: 0.5,
                highlights: -0.7,
                ..GradeParams::default()
            },
            finish: Finish {
                mixer: mixers()[0],
                ..Finish::default()
            },
            clipping: true,
        };
        let u = StillUniforms::new(&look, Frame::whole(8, 6), MapSize::of(8, 6), Some(&raw));
        let (a, b) = look.grade.to_uniforms();
        let d = rawdev::develop_params(&raw, a[3], b[0], a[0], b[1]);
        assert_eq!(u.raw_wb, [d.wb[0], d.wb[1], d.wb[2], 1.0]);
        assert_eq!(u.raw_m[1][..3], raw.cam_to_srgb[1]);
        assert_eq!(u.raw_ceiling[..3], d.inv_ceiling);
        assert_eq!(
            u.raw_develop,
            [
                d.exposure,
                d.recover,
                d.recover_inv_reach,
                rawdev::RECOVERY_KNEE
            ]
        );
        assert!(d.recover > 0.0 && d.recover_inv_reach > 0.0, "{d:?}");
        assert_eq!(u.grade_b[1], 0.0);
        assert_eq!(
            u.tone,
            [
                rawdev::BASE_GAIN,
                rawdev::TONE_C,
                rawdev::TONE_KC,
                rawdev::TONE_W
            ]
        );
        assert_eq!(u.finish[2], grade::CAMERA_SHARPEN);
        assert_eq!(u.finish[3], grade::CAMERA_DENOISE);
        let dn = Denoise::of(Pixels::Raw(&raw), grade::CAMERA_DENOISE);
        assert_eq!(u.dn[3][..2], dn.noise);
        assert_eq!(u.flags, [1, 1, 0, 0]);
        let mix = MixCoeffs::new(&look.finish.mixer);
        assert_eq!(u.mix, [mix.turn, mix.sat, mix.lum]);
    }

    /// **§7 risk 6, and the test M4 exists to pass.** The live preview is
    /// WGSL on the GPU; the saved file is `dlv_doc::grade` on the CPU. If they
    /// disagree, the file is not what was on screen and non-destructive
    /// editing is a lie.
    ///
    /// A gradient fixture — every 8-bit level on the diagonal, plus saturated
    /// and desaturated colour, so every branch of the grade (the smoothsteps,
    /// the chroma divide, the clamps) is exercised — goes through **this
    /// module's real pipeline** and through the CPU port, and the maximum
    /// per-channel difference must be ≤ 2/255 (§8). The finish then gets the
    /// same treatment on a picture big enough that the pop map is a real
    /// downsample, with detail for pop to find, uncropped and cropped on a
    /// turned picture. Then all of it again on a developed RAW, through the
    /// RAW front end on both sides, starting at the identity. Then each of
    /// the finish's later stages — denoise, sharpen, the mixer, and on a RAW
    /// the highlight recovery over light the sensor clipped — alone and all
    /// at once, on both kinds of source. The worst case is reported per
    /// stage.
    ///
    /// Skipped, loudly, on a machine with no usable adapter: the test is about
    /// the maths agreeing, not about CI having a GPU.
    #[test]
    fn cpu_matches_gpu() {
        let Some((device, queue)) = headless() else {
            eprintln!("cpu_matches_gpu: no wgpu adapter — skipped");
            return;
        };
        let mut renderer =
            egui_wgpu::Renderer::new(&device, FORMAT, egui_wgpu::RendererOptions::default());
        let mut preview = GradePreview::new(&device);
        let mut worst = Worst::default();
        let mut run = |stage: &'static str,
                       (w, h, source): (u32, u32, Pixels<'_>),
                       grade: GradeParams,
                       finish: Finish,
                       frame: Frame| {
            let look = Look {
                grade,
                finish,
                clipping: false,
            };
            compare(
                &device,
                &queue,
                &mut renderer,
                &mut preview,
                (w, h, source),
                &look,
                frame,
                stage,
                &mut worst,
            );
        };

        // Identity plus one grade per slider a few steps out both ways and at
        // both ends, plus two that move everything at once — the interactions
        // are where a port drifts.
        let mut grades: Vec<GradeParams> = Vec::new();
        for slider in &SLIDERS[..GRADE_ROWS] {
            for steps in [-8.0, 8.0] {
                let mut l = Look::default();
                slider.nudge(&mut l, steps);
                grades.push(l.grade);
            }
            for f in [0.0, 1.0] {
                let mut l = Look::default();
                slider.set_fraction(&mut l, f);
                grades.push(l.grade);
            }
        }
        let busy = GradeParams {
            exposure: 1.0,
            contrast: 1.3,
            temperature: 0.4,
            tint: -0.3,
            saturation: 1.4,
            vibrance: 0.5,
            highlights: -0.4,
            shadows: 0.6,
        };
        grades.push(busy);
        grades.push(GradeParams {
            exposure: -1.5,
            contrast: 0.7,
            temperature: -0.8,
            tint: 0.5,
            saturation: 0.3,
            vibrance: -0.7,
            highlights: 0.9,
            shadows: -0.8,
        });

        let (w, h, source) = gradient();
        let ramp = (w, h, Pixels::Srgb(&source));
        for grade in grades {
            run("grade", ramp, grade, Finish::default(), Frame::whole(w, h));
        }

        // The finish, on a 1200 × 800 picture: a 512 × 341 map of 3 × 3
        // samples each.
        let (w, h, source) = scene(1200, 800);
        let srgb = (w, h, Pixels::Srgb(&source));
        let turned = Orientation::Rotate90.then(Orientation::FlipH);
        let (dw, dh) = turned.apply_to_size(w, h);
        let crop = Rect {
            x0: dw as f32 * 0.1,
            y0: dh as f32 * 0.3,
            x1: dw as f32 * 0.65,
            y1: dh as f32 * 0.9,
        };
        let frames = [Frame::whole(w, h), Frame::new(w, h, turned, Some(crop))];
        let whole = frames[0];
        let finishes = [
            (1.0, 0.0),
            (-1.0, 0.0),
            (0.0, -1.0),
            (0.0, 1.0),
            (0.5, -0.5),
        ]
        .map(|(pop, vignette)| Finish {
            pop,
            vignette,
            ..Finish::default()
        });
        for frame in frames {
            for grade in [GradeParams::default(), busy] {
                for finish in finishes {
                    run("vignette & pop", srgb, grade, finish, frame);
                }
            }
        }

        // **A developed RAW**, through `develop_front` and the integer source
        // against `develop_still` on the same `u16` camera data. First the
        // identity, which the app never renders — it draws the neutral
        // develop instead — and which is only a fast path if this pass, run
        // anyway, agrees with that develop: the camera-like denoise and
        // sharpening included.
        let raw = raw_scene(1200, 800);
        let raw_src = (raw.width, raw.height, Pixels::Raw(&raw));
        run(
            "raw identity",
            raw_src,
            GradeParams::default(),
            Finish::default(),
            whole,
        );
        // The rest with the detail off, so each stage is measured alone.
        let off = Finish {
            sharpen: -1.0,
            denoise: -1.0,
            ..Finish::default()
        };
        let raw_grades = [
            GradeParams {
                temperature: 2.0,
                ..GradeParams::default()
            },
            GradeParams {
                temperature: -2.0,
                ..GradeParams::default()
            },
            GradeParams {
                tint: 1.0,
                ..GradeParams::default()
            },
            GradeParams {
                tint: -1.0,
                ..GradeParams::default()
            },
            GradeParams {
                exposure: 1.5,
                ..GradeParams::default()
            },
            GradeParams {
                exposure: -1.5,
                ..GradeParams::default()
            },
            GradeParams {
                contrast: 1.4,
                saturation: 1.6,
                ..GradeParams::default()
            },
            GradeParams {
                contrast: 0.6,
                saturation: 0.2,
                vibrance: -0.6,
                ..GradeParams::default()
            },
            busy,
        ];
        for grade in raw_grades {
            run("raw grade", raw_src, grade, off, whole);
        }
        // The finish on a RAW, uncropped and cropped on a turned picture.
        for frame in frames {
            for grade in [GradeParams::default(), raw_grades[0], busy] {
                for finish in finishes {
                    run("raw vignette & pop", raw_src, grade, finish, frame);
                }
            }
        }

        // **Highlights** on a RAW whose top is above the reference white:
        // the negative half is the front end's recovery, the positive half
        // the body's, at several exposures.
        for highlights in [-1.0, -0.5, 1.0] {
            for exposure in [0.0, 1.0, -1.0] {
                let grade = GradeParams {
                    highlights,
                    exposure,
                    ..GradeParams::default()
                };
                run("raw highlights", raw_src, grade, off, whole);
            }
        }

        // **The shoulder and the pull-down**: exposures that walk the
        // ramp band and the blown band across the tone curve's knee, its
        // shoulder and past white; the recovery at full with the exposure
        // pulled, where the desaturation lets measured colour back and the
        // fill's shows; and the corners of the white balance, where clipped
        // light is brought up to white.
        for exposure in [-2.5, -1.75, -0.7, -0.35, 0.5] {
            for highlights in [0.0, -1.0] {
                let grade = GradeParams {
                    highlights,
                    exposure,
                    ..GradeParams::default()
                };
                run("raw shoulder", raw_src, grade, off, whole);
            }
        }
        for (temperature, tint) in [(-3.0, 3.0), (3.0, -3.0), (-2.5, 3.0)] {
            for exposure in [0.0, -1.0] {
                let grade = GradeParams {
                    temperature,
                    tint,
                    exposure,
                    highlights: -0.5,
                    ..GradeParams::default()
                };
                run("raw shoulder", raw_src, grade, off, whole);
            }
        }

        // **Denoise** at −1, 0 and +1 — off, the source's default and twice
        // it — on both sources, with sharpening off so it is measured alone.
        for denoise in [-1.0, 0.0, 1.0] {
            for grade in [GradeParams::default(), busy] {
                let finish = Finish {
                    denoise,
                    sharpen: -1.0,
                    ..Finish::default()
                };
                run("denoise", srgb, grade, finish, whole);
                run("raw denoise", raw_src, grade, finish, whole);
            }
        }

        // **Sharpen** at −1, 0 and +2, denoise off, and at +2 through the
        // vignette in the second pass, cropped and turned.
        for sharpen in [-1.0, 0.0, 2.0] {
            for grade in [GradeParams::default(), busy] {
                let finish = Finish {
                    sharpen,
                    denoise: -1.0,
                    ..Finish::default()
                };
                run("sharpen", srgb, grade, finish, whole);
                run("raw sharpen", raw_src, grade, finish, whole);
            }
        }
        for frame in frames {
            let finish = Finish {
                sharpen: 2.0,
                denoise: -1.0,
                vignette: -0.7,
                ..Finish::default()
            };
            run("sharpen", srgb, busy, finish, frame);
            run("raw sharpen", raw_src, busy, finish, frame);
        }

        // **The mixer**, alone and feeding pop's map.
        for mixer in mixers() {
            for grade in [GradeParams::default(), busy] {
                for pop in [0.0, 0.7] {
                    let finish = Finish { mixer, pop, ..off };
                    run("mixer", srgb, grade, finish, whole);
                    run("raw mixer", raw_src, grade, finish, whole);
                }
            }
        }

        // **Everything at once.**
        let raw_busy = GradeParams {
            highlights: -1.0,
            exposure: 0.6,
            ..busy
        };
        let all = [
            Finish {
                vignette: -0.5,
                pop: 0.6,
                sharpen: 2.0,
                denoise: 1.0,
                mixer: mixers()[0],
            },
            Finish {
                vignette: 0.4,
                pop: -0.6,
                sharpen: 0.7,
                denoise: 0.3,
                mixer: mixers()[2],
            },
        ];
        for frame in frames {
            for finish in all {
                run("everything", srgb, busy, finish, frame);
                run("raw everything", raw_src, raw_busy, finish, frame);
            }
        }

        // **A straightened crop**, whose frame is a turned box in the source:
        // a crop at a small angle through a turn and a mirror, the frame
        // itself at a steep one, and the frame of a level picture written the
        // straightened way — every vignette, with pop and with everything.
        let straightened = [
            Frame::straightened(w, h, turned, Some(crop), 7.5),
            Frame::straightened(w, h, Orientation::Normal, None, -31.0),
            Frame::straightened(w, h, Orientation::Rotate270, None, 44.9),
        ];
        for frame in straightened {
            assert!(frame.is_turned());
            for finish in finishes {
                run("straightened", srgb, busy, finish, frame);
            }
            for finish in all {
                run("straightened everything", srgb, busy, finish, frame);
                run("raw straightened", raw_src, raw_busy, finish, frame);
            }
        }

        // **A keystoned crop**, whose frame is a quadrilateral in the source:
        // a crop through a turn, keystones both ways with a straighten, and
        // the frames of steep keystones alone and under a quarter turn.
        let keyed = |degrees: f64, vertical: f64, horizontal: f64| dlv_doc::edit::Geometry {
            degrees,
            vertical,
            horizontal,
        };
        let keystoned = [
            Frame::corrected(w, h, turned, Some(crop), keyed(3.0, 40.0, -30.0)),
            Frame::corrected(w, h, Orientation::Normal, None, keyed(0.0, -60.0, 0.0)),
            Frame::corrected(w, h, Orientation::Rotate270, None, keyed(-10.0, 25.0, 70.0)),
            Frame::corrected(w, h, Orientation::Normal, None, keyed(0.0, 0.0, 100.0)),
        ];
        for frame in keystoned {
            assert!(frame.is_turned() && frame.warp.is_some());
            for finish in finishes {
                run("keystoned", srgb, busy, finish, frame);
            }
            for finish in all {
                run("keystoned everything", srgb, busy, finish, frame);
                run("raw keystoned", raw_src, raw_busy, finish, frame);
            }
        }

        let mut report = String::new();
        let mut over = Vec::new();
        for (stage, s) in &worst.stages {
            report += &format!(
                "\n  {stage:<20} {:>3} cases, worst {}/255",
                s.cases, s.delta
            );
            if s.delta > 2 {
                over.push(format!("{stage}: {}/255 — {}", s.delta, s.case));
            }
        }
        eprintln!("cpu_matches_gpu:{report}");
        assert!(over.is_empty(), "the grade drifted:\n{}", over.join("\n"));
    }

    /// The clipping marks: red exactly where the unmarked preview has a
    /// channel at 255, blue exactly where it has all three at 0, the
    /// preview's own bytes everywhere else — on a look that clips both ends,
    /// through one pass and through two, and on an untouched RAW, which with
    /// the marks on is rendered rather than handed back.
    #[test]
    fn clipping_marks_exactly_the_clipped_pixels() {
        let Some((device, queue)) = headless() else {
            eprintln!("clipping_marks_exactly_the_clipped_pixels: no wgpu adapter — skipped");
            return;
        };
        let mut renderer =
            egui_wgpu::Renderer::new(&device, FORMAT, egui_wgpu::RendererOptions::default());
        let mut preview = GradePreview::new(&device);
        let (w, h, source) = scene(600, 400);
        let raw = raw_scene(600, 400);
        let harsh = Look {
            grade: GradeParams {
                contrast: 1.5,
                exposure: 0.4,
                shadows: -0.8,
                ..GradeParams::default()
            },
            ..Look::default()
        };
        // Dark enough, with the shadows pulled all the way down, that whole
        // pixels go to black.
        let dark = Look {
            grade: GradeParams {
                contrast: 1.5,
                exposure: -1.5,
                shadows: -1.0,
                ..GradeParams::default()
            },
            ..Look::default()
        };
        for (kind, pixels, look) in [
            ("srgb", Pixels::Srgb(&source), harsh),
            ("srgb", Pixels::Srgb(&source), dark),
            ("raw", Pixels::Raw(&raw), harsh),
            ("raw", Pixels::Raw(&raw), dark),
            ("raw", Pixels::Raw(&raw), Look::default()),
            (
                "srgb sharpened",
                Pixels::Srgb(&source),
                Look {
                    finish: Finish {
                        sharpen: 1.0,
                        ..Finish::default()
                    },
                    ..dark
                },
            ),
        ] {
            let path = PathBuf::from(format!("/fixture-clip-{kind}"));
            let frame = Frame::whole(w, h);
            // Through `update`, with its identity shortcut, or through the
            // pass whatever the look; the target's bytes when one was drawn.
            let mut draw = |look: &Look, shortcut: bool| {
                let tex = if shortcut {
                    preview.update(
                        &device,
                        &queue,
                        &mut renderer,
                        &path,
                        w,
                        h,
                        pixels,
                        look,
                        frame,
                    )
                } else {
                    preview.render(
                        &device,
                        &queue,
                        &mut renderer,
                        &path,
                        w,
                        h,
                        pixels,
                        look,
                        frame,
                    )
                };
                let target = preview.target_texture().expect("target");
                tex.map(|_| read_back(&device, &queue, target, w, h))
            };
            let marked_look = Look {
                clipping: true,
                ..look
            };
            let marked = draw(&marked_look, true).expect("the marks are always rendered");
            if look.is_identity() {
                assert!(
                    draw(&look, true).is_none(),
                    "an identity without marks is free"
                );
            }
            // The unmarked pass, rendered even at the identity.
            let plain = draw(&look, false).expect("a look renders");
            let (mut red, mut blue, mut wrong) = (0, 0, 0);
            for (m, p) in marked
                .as_chunks::<4>()
                .0
                .iter()
                .zip(plain.as_chunks::<4>().0)
            {
                let rgb = [p[0], p[1], p[2]];
                let want = if rgb.contains(&255) {
                    red += 1;
                    [255, 38, 38]
                } else if rgb == [0, 0, 0] {
                    blue += 1;
                    [51, 89, 255]
                } else {
                    rgb
                };
                let near = (0..3).all(|c| (m[c] as i32 - want[c] as i32).abs() <= 1);
                wrong += !near as u32;
            }
            eprintln!("clipping {kind}: {red} red, {blue} blue, {wrong} wrong");
            assert_eq!(wrong, 0, "{kind}: pixels marked wrongly");
            if look.grade == dark.grade {
                assert!(blue > 0, "{kind}: the fixture clips nothing low");
            } else {
                assert!(red > 0, "{kind}: the fixture clips nothing high");
            }
        }
    }

    /// The worst difference seen, per stage.
    #[derive(Default)]
    struct Worst {
        stages: std::collections::BTreeMap<&'static str, StageWorst>,
    }

    #[derive(Default)]
    struct StageWorst {
        cases: usize,
        delta: i32,
        case: String,
    }

    /// One look through both paths, folded into the running worst case for
    /// `stage`.
    ///
    /// An identity look on an sRGB source is skipped — it is the source's own
    /// bytes on both sides — but on a RAW it is rendered: the CPU's answer
    /// there is the neutral develop, which the app draws in place of this
    /// pass, so the two have to agree.
    #[allow(clippy::too_many_arguments)]
    fn compare(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        preview: &mut GradePreview,
        (w, h, source): (u32, u32, Pixels<'_>),
        look: &Look,
        frame: Frame,
        stage: &'static str,
        worst: &mut Worst,
    ) {
        let raw = matches!(source, Pixels::Raw(_));
        if look.is_identity() && !raw {
            return;
        }
        let kind = if raw { "raw" } else { "srgb" };
        preview
            .render(
                device,
                queue,
                renderer,
                Path::new(&format!("/fixture-{kind}-{w}x{h}")),
                w,
                h,
                source,
                look,
                frame,
            )
            .expect("a look renders");
        let gpu = read_back(
            device,
            queue,
            preview.target_texture().expect("target"),
            w,
            h,
        );

        let cpu = dlv_doc::grade::grade_still(source, w, h, &look.grade, &look.finish, frame);

        let s = worst.stages.entry(stage).or_default();
        s.cases += 1;
        for (i, (a, b)) in gpu.iter().zip(cpu.iter()).enumerate() {
            // Alpha is passed through by both and is not part of the grade.
            if i % 4 == 3 {
                assert_eq!(a, b, "alpha changed");
                continue;
            }
            let delta = (*a as i32 - *b as i32).abs();
            if delta > s.delta {
                s.delta = delta;
                s.case = format!(
                    "{kind} {look:?} {frame:?} at px ({}, {}) ch {}: gpu {a} vs cpu {b}",
                    (i / 4) as u32 % w,
                    (i / 4) as u32 / w,
                    i % 4
                );
            }
        }
    }

    /// Mixers to grade with: every band doing something different; one band
    /// pushed to all three ends; everything desaturated; everything turned
    /// and brightened.
    fn mixers() -> [Mixer; 4] {
        let mut busy = Mixer::default();
        for (i, b) in busy.bands.iter_mut().enumerate() {
            let k = i as f64 / 7.0;
            *b = grade::Band {
                hue: 0.8 - 1.6 * k,
                sat: (k * 6.0).sin() * 0.9,
                lum: (k * 4.0).cos() * 0.7,
            };
        }
        let mut red = Mixer::default();
        red.bands[0] = grade::Band {
            hue: 1.0,
            sat: 1.0,
            lum: -1.0,
        };
        let grey = Mixer {
            bands: [grade::Band {
                hue: 0.0,
                sat: -1.0,
                lum: 0.0,
            }; 8],
        };
        let turned = Mixer {
            bands: [grade::Band {
                hue: -1.0,
                sat: 0.5,
                lum: 1.0,
            }; 8],
        };
        [busy, red, grey, turned]
    }

    /// A device with no surface. `None` when this machine has no adapter.
    fn headless() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .ok()?;
        // Named, because a software rasterizer agreeing with the CPU proves
        // less than a real GPU doing so.
        let info = adapter.get_info();
        eprintln!("headless adapter: {} ({:?})", info.name, info.backend);
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    /// 256 × 4: a full-range gray ramp, a full-range red ramp, a cyan-ish ramp
    /// and a row of half-transparent mid-tones.
    fn gradient() -> (u32, u32, Vec<u8>) {
        let mut out = Vec::with_capacity(256 * 4 * 4);
        for v in 0..256u32 {
            out.extend_from_slice(&[v as u8, v as u8, v as u8, 255]);
        }
        for v in 0..256u32 {
            out.extend_from_slice(&[v as u8, (255 - v) as u8, 30, 255]);
        }
        for v in 0..256u32 {
            out.extend_from_slice(&[20, v as u8, 255 - v as u8, 255]);
        }
        for v in 0..256u32 {
            out.extend_from_slice(&[128, v as u8, 200, 128]);
        }
        (256, 4, out)
    }

    /// A picture with something for pop to find at every scale: broad soft
    /// blobs of light and colour, hard-edged squares, and a per-pixel grain,
    /// over the whole range from black to white.
    fn scene(w: u32, h: u32) -> (u32, u32, Vec<u8>) {
        let mut out = Vec::with_capacity(w as usize * h as usize * 4);
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        for y in 0..h {
            for x in 0..w {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let blob = 0.5 + 0.45 * (u * 11.0).sin() * (v * 7.0 + u * 3.0).cos();
                let block = if (x / 37 + y / 23) % 5 == 0 {
                    0.25
                } else {
                    0.0
                };
                let grain = ((s & 0xff) as f32 / 255.0 - 0.5) * 0.2;
                let l = (blob + block + grain).clamp(0.0, 1.0);
                out.extend_from_slice(&[
                    (l * 255.0) as u8,
                    ((l * 0.7 + 0.3 * v) * 255.0) as u8,
                    ((1.0 - l) * 230.0 + 20.0 * u) as u8,
                    if (x + y) % 97 == 0 { 128 } else { 255 },
                ]);
            }
        }
        (w, h, out)
    }

    /// A developed RAW to grade: the 60D's real matrix and a real 60D clip,
    /// as-shot multipliers well away from one, smooth light and colour with
    /// grain, a blown band as `rawdev::reconstruct` leaves one (the ceiling,
    /// and an edge's colour filled in and lifted, above the reference white,
    /// with every degree of invented in its alpha), a band ramping from the
    /// midtones up into it, a band whose red alone clips once
    /// white-balanced, and a dark corner down in the tone curve's toe — the
    /// front end's every branch, and pop's and the vignette's something to
    /// find. Its noise model is a high ISO's, so the grain is a few σ and
    /// the denoise has work to do.
    fn raw_scene(w: u32, h: u32) -> RawImage {
        let body = dlv_doc::cr2::find_body(0x8000_0287, "Canon EOS 60D").expect("60D");
        let as_shot = [2.1, 1.0, 1.6];
        let clip = [1.107; 3];
        let top = rawdev::ceiling(clip, as_shot);
        let mut cam = Vec::with_capacity(w as usize * h as usize * 4);
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        for y in 0..h {
            for x in 0..w {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let grain = ((s & 0xff) as f32 / 255.0 - 0.5) * 0.05;
                let blob = 0.22 + 0.2 * (u * 11.0).sin() * (v * 7.0 + u * 3.0).cos();
                let block = if (x / 37 + y / 23) % 5 == 0 {
                    0.15
                } else {
                    0.0
                };
                let l = (blob + block + grain).clamp(0.0, 1.0);
                // The blown band as the reconstruction leaves one: on the
                // left the ceiling, on the right an edge's colour from a low
                // sun's to a blue sky's at the level it is wholly clipped
                // at, lifted further down the band; both marked from wholly
                // measured to wholly invented across the picture.
                let mut alpha = u16::MAX;
                let px = if y < h / 12 {
                    alpha = (u * 65535.0) as u16;
                    if x < w / 2 {
                        top
                    } else {
                        let k = 2.0 * u - 1.0;
                        let e = [0.32 - 0.12 * k, 0.49 - 0.05 * k, 0.18 + 0.17 * k];
                        let lowest = (0..3).map(|c| clip[c] / e[c]).fold(0.0f32, f32::max);
                        let lift = 1.0 + 0.4 * (y as f32 / (h / 12) as f32);
                        e.map(|c| c * lowest * lift)
                    }
                } else if y < h / 6 {
                    let k = 0.3 + 0.8 * u + grain;
                    [0, 1, 2].map(|c| (top[c] * k).min(top[c]))
                } else if x < w / 10 {
                    [0.7, l * 0.6, l * 0.5]
                } else if x > w * 9 / 10 && y > h * 9 / 10 {
                    [l * 0.02, l * 0.03, l * 0.02]
                } else {
                    [l * (0.6 + 0.4 * u), l, l * (0.5 + 0.5 * v)]
                };
                for c in px {
                    cam.push((c.max(0.0) * rawdev::CAM_ONE + 0.5) as u16);
                }
                cam.push(alpha);
            }
        }
        let iso = 6400;
        let gain = iso as f32 / 100.0;
        RawImage {
            width: w,
            height: h,
            cam,
            wb_as_shot: as_shot,
            cam_to_srgb: rawdev::cam_to_srgb(&body.xyz_to_cam),
            orientation: Orientation::Rotate90,
            model: "Canon EOS 60D".to_string(),
            iso,
            clip,
            noise: [
                rawdev::NOISE_SHOT_100 * gain,
                rawdev::NOISE_READ_100 * gain * gain,
            ],
            xyz_to_cam: body.xyz_to_cam,
        }
    }

    fn read_back(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        w: u32,
        h: u32,
    ) -> Vec<u8> {
        let unpadded = w as usize * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
        let padded = unpadded.div_ceil(align) * align;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("grade-readback"),
            size: (padded * h as usize) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded as u32),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .expect("poll");
        rx.recv().expect("map").expect("map");
        let data = slice.get_mapped_range();
        let mut out = Vec::with_capacity(unpadded * h as usize);
        for row in 0..h as usize {
            out.extend_from_slice(&data[row * padded..row * padded + unpadded]);
        }
        drop(data);
        buffer.unmap();
        out
    }

    /// The WGSL and the Rust port must be the same statements. This is a crude
    /// but load-bearing check that the shader source still *contains* each of
    /// the grade's steps, and the constants `dlv_doc::grade` names — the
    /// numeric proof is `cpu_matches_gpu`, which needs a GPU.
    #[test]
    fn the_shader_still_carries_every_step_of_the_grade() {
        for needle in [
            "exp2(u.grade_a.x)",
            "1.0 + 0.25 * u.grade_a.w",
            "1.0 - 0.10 * u.grade_b.x",
            "smoothstep(0.18, 1.0, l0)",
            "1.0 - smoothstep(0.0, 0.35, l0)",
            "vec3<f32>(0.18)) * u.grade_a.y",
            "mix(vec3<f32>(luma), lin, u.grade_a.z)",
            "1.0 + u.grade_b.w * (1.0 - chroma)",
            // The finish, in the order the CPU runs it.
            "smoothstep(0.0, 0.15, lg) * (1.0 - smoothstep(0.85, 1.0, lg))",
            "lin * dec(lg2) / y",
            "sqrt((n.x * n.x + n.y * n.y) / 2.0)",
            "exp2(u.finish.x * 2.0 * f)",
            // A pull is half a push.
            "select(1.0, 0.5, u.finish.y < 0.0)",
            "lg + u.finish.y * k * d * m",
            // The RAW front end, in `rawdev::develop_front`'s order.
            "let x = cam * u.raw_wb.xyz;",
            "dot(u.raw_m0.xyz, x), dot(u.raw_m1.xyz, x), dot(u.raw_m2.xyz, x)",
            "smoothstep(u.raw_ceiling.w, 1.0, t)",
            "max(lin * u.raw_develop.x, vec3<f32>(0.0))",
            "k + (e - k) / (1.0 + (e - k) * u.raw_develop.z)",
            "tone(e * u.tone.x)",
            "u.tone.w * xc / (xc + vec3<f32>(u.tone.z))",
            "TONE_KNEE_Y + TONE_KNEE_D * k / (1.0 + TONE_KNEE_D * k / TONE_SHOULDER)",
            "select(t, s, x > vec3<f32>(TONE_KNEE))",
            "q = recovered(vec3<f32>(max(y * u.raw_develop.x, 0.0))).x / y;",
            "let r = smoothstep(REVEAL_FULL, 1.0, q);",
            "smoothstep(u.raw_ceiling.w, 1.0, t) * (r + (1.0 - r) * invented)",
            "let f = SCENE_WHITE * smoothstep(CLIPPED_FROM, 1.0, t);",
            "lin = lin * (f / y);",
            "1.0 - f32(textureLoad(raw_src, q, 0).a) * (1.0 / 65535.0)",
            // The denoise, the mixer and the sharpen, by their docs' formulas.
            "sqrt(u.dn_noise.x * max(l0, 0.0) + u.dn_noise.y)",
            "lt[i] * lt[j] * bi(v * v)",
            "ct[i] * ct[j] * bi(d2) * bi(v * v)",
            "lf * u.dn_v.xyz + sc / wc",
            "lab.x * exp2(st / 3.0)",
            "into_gamut(lin + (from_oklab(moved) - from_oklab(lab)))",
            "st[i] * st[j] * l",
            "clamp(q + vec3<f32>(y1 - y0), vec3<f32>(0.0), vec3<f32>(1.0))",
        ] {
            assert!(GRADE_WGSL.contains(needle), "missing: {needle}");
        }
        // The constants, as `dlv_doc` has them.
        let taps = |t: &[f32]| {
            let list: Vec<String> = t.iter().map(|v| format!("{v:?}")).collect();
            format!("array<f32, {}>({})", t.len(), list.join(", "))
        };
        for (name, t) in [
            ("DN_LUMA_TAPS", &grade::DN_LUMA_TAPS[..]),
            ("DN_CHROMA_TAPS", &grade::DN_CHROMA_TAPS[..]),
            ("SHARPEN_TAPS", &grade::SHARPEN_TAPS[..]),
            ("BAND_HUES", &grade::BAND_HUES[..]),
        ] {
            assert!(GRADE_WGSL.contains(&taps(t)), "{name}: {}", taps(t));
        }
        assert!(GRADE_WGSL.contains(&format!("const CAM_ONE = {:?};", rawdev::CAM_ONE)));
        for (name, v) in [
            ("TONE_KNEE", rawdev::TONE_KNEE),
            ("TONE_KNEE_Y", rawdev::TONE_KNEE_Y),
            ("TONE_KNEE_D", rawdev::TONE_KNEE_D),
            ("TONE_SHOULDER", rawdev::TONE_SHOULDER),
            ("SCENE_WHITE", rawdev::SCENE_WHITE),
            ("REVEAL_FULL", rawdev::REVEAL_FULL),
            ("CLIPPED_FROM", rawdev::CLIPPED_FROM),
        ] {
            let line = format!("const {name} = {v:?};");
            assert!(GRADE_WGSL.contains(&line), "{line}");
        }
        assert!(GRADE_WGSL.contains(&format!("const MIX_CHROMA = {:?};", grade::MIX_CHROMA)));
        assert_eq!(grade::SHARPEN_THRESHOLD, 1.0 / 255.0);
        assert_eq!(grade::SHARPEN_FULL, 4.0 / 255.0);
        assert_eq!(grade::SHARPEN_OVERSHOOT, 4.0 / 255.0);
        assert!(GRADE_WGSL.contains("smoothstep(1.0 / 255.0, 4.0 / 255.0, abs(d))"));
        assert!(GRADE_WGSL.contains("lo - 4.0 / 255.0, hi + 4.0 / 255.0"));
        // A RAW's samples are scaled the way the CPU scales them.
        assert!(GRADE_WGSL.contains("vec3<f32>(textureLoad(raw_src, q, 0).rgb) * (1.0 / CAM_ONE)"));
        // The order: denoise, front end and body, mixer, pop; then vignette.
        let at = |s: &str| GRADE_WGSL.find(s).unwrap_or_else(|| panic!("missing: {s}"));
        let order = [
            "c = denoised(vec2<i32>(p));",
            "var lin = grade_body(front_of(c, vec2<i32>(p)));",
            "lin = mixer(lin);",
            "lin = pop(lin, pos);",
            "lin = vignette(lin, in.pos.xy);",
        ];
        for pair in order.windows(2) {
            assert!(at(pair[0]) < at(pair[1]), "{} before {}", pair[0], pair[1]);
        }
        // Each stage is skipped outright at strength 0.
        assert!(GRADE_WGSL.contains("if (u.finish.w > 0.0) {\n        c = denoised("));
        assert!(GRADE_WGSL.contains("if (mixer_on()) {\n        lin = mixer(lin);"));
    }
}
