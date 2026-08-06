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

pub use dv_core::model::GradeParams;

/// Rec. 709 luma weights — the shader's `vec3(0.2126, 0.7152, 0.0722)`.
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// The contrast pivot: mid-gray in linear light.
const PIVOT: f32 = 0.18;

/// The grade, applied in place to a tightly packed RGBA8 buffer. Alpha is
/// never touched — a grade is a colour operation, not a compositing one.
///
/// An identity grade returns immediately: §4.5's "free when untouched".
pub fn apply(rgba: &mut [u8], params: &GradeParams) {
    if params.is_identity() {
        return;
    }
    let g = Coeffs::new(params);
    // 8-bit in, 8-bit out: there are only 256 possible input values per
    // channel, and the grade is a per-channel-independent chain only up to the
    // luma-dependent steps — so the sRGB decode (the expensive `powf`) is the
    // part worth tabulating, and it is exact.
    let mut lut = [0f32; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = srgb_to_linear(i as f32 / 255.0);
    }
    for px in rgba.chunks_exact_mut(4) {
        let lin = [
            lut[px[0] as usize],
            lut[px[1] as usize],
            lut[px[2] as usize],
        ];
        let out = g.apply_linear(lin);
        px[0] = encode(out[0]);
        px[1] = encode(out[1]);
        px[2] = encode(out[2]);
    }
}

/// The grade applied to one **linear-light** RGB triple. Public so the
/// CPU-vs-GPU tolerance test can drive exactly the arithmetic the shader runs,
/// without the 8-bit quantization on either end.
pub fn apply_linear(lin: [f32; 3], params: &GradeParams) -> [f32; 3] {
    Coeffs::new(params).apply_linear(lin)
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
}

impl Coeffs {
    fn new(p: &GradeParams) -> Coeffs {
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
        }
    }

    /// `FRAME_WGSL`'s grade block, statement for statement.
    fn apply_linear(&self, lin: [f32; 3]) -> [f32; 3] {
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

fn encode(linear: f32) -> u8 {
    (linear_to_srgb(linear) * 255.0 + 0.5).clamp(0.0, 255.0) as u8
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

    #[test]
    fn srgb_transfer_round_trips() {
        for i in 0..=100 {
            let v = i as f32 / 100.0;
            assert!((linear_to_srgb(srgb_to_linear(v)) - v).abs() < 1e-5);
        }
    }
}
