//! Color profiles: enough of ICC to show a Display P3 or Adobe RGB picture in
//! the sRGB the rest of the viewer assumes.
//!
//! Only **matrix/TRC RGB profiles** are read, v2 and v4: three colorants and
//! three tone curves. That is what cameras, phones and image editors embed in
//! photographs. A LUT-based profile, a CMYK or gray one, or one with a Lab
//! connection space is recognized and left alone.
//!
//! The bytes come from files and are treated as hostile: every offset and
//! length is checked against the buffer, sizes are capped, and a bad profile
//! is an `Err`, never a panic.
//!
//! The conversion is the plain colorimetric one. The colorant tags are
//! already adapted to the D50 connection space, so source RGB goes to XYZ by
//! them and comes back out through the D50-adapted sRGB matrix. Colors
//! outside sRGB clip.

use std::sync::OnceLock;

use crate::{DocError, Result};

/// The largest profile read. Real ones are a few KB; a LUT-heavy printer
/// profile is a few MB.
pub const MAX_PROFILE: usize = 16 << 20;

/// The most entries a `curv` table may have.
pub const MAX_CURVE: usize = 65_536;

/// The ICC connection space white, D50, as the header and every v4 profile
/// state it.
const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// CIE 1931 chromaticity of D65.
const D65_XY: [f64; 2] = [0.3127, 0.3290];

/// sRGB and BT.709 primaries.
const SRGB_PRIMARIES: [[f64; 2]; 3] = [[0.64, 0.33], [0.30, 0.60], [0.15, 0.06]];
/// SMPTE EG 432-1, the primaries of Display P3.
const P3_PRIMARIES: [[f64; 2]; 3] = [[0.680, 0.320], [0.265, 0.690], [0.150, 0.060]];
/// Adobe RGB (1998).
const ADOBE_PRIMARIES: [[f64; 2]; 3] = [[0.64, 0.33], [0.21, 0.71], [0.15, 0.06]];
/// ITU-R BT.2020.
const BT2020_PRIMARIES: [[f64; 2]; 3] = [[0.708, 0.292], [0.170, 0.797], [0.131, 0.046]];

/// Adobe RGB's tone curve: a pure power, 563/256 as the specification and
/// every Adobe RGB profile store it.
const ADOBE_GAMMA: f64 = 563.0 / 256.0;

/// How far a profile may sit from sRGB and still count as sRGB: the largest
/// entry of the conversion matrix off the identity...
const SRGB_MATRIX_TOLERANCE: f64 = 0.003;
/// ...and the furthest any of the 256 input levels may land from itself, in
/// 8-bit levels, through the curve and back out through sRGB's.
const SRGB_CURVE_TOLERANCE: f64 = 0.5;

/// Steps in the linear-to-sRGB table. Fine enough that the steepest part of
/// the curve, at black, moves less than a quarter of an 8-bit level a step.
const ENCODE_STEPS: usize = 1 << 14;

/// One channel's tone curve: a stored value in 0..=1 to linear light.
#[derive(Debug, Clone, PartialEq)]
pub enum Curve {
    Identity,
    Gamma(f64),
    /// Sampled at even steps across 0..=1, 0..=65535 meaning 0..=1.
    Table(Vec<u16>),
    /// ICC parametric function type 0–4, parameters `g a b c d e f` with the
    /// unused ones zero.
    Parametric {
        kind: u16,
        params: [f64; 7],
    },
}

impl Curve {
    /// The sRGB curve as a parametric function.
    fn srgb() -> Curve {
        Curve::Parametric {
            kind: 3,
            params: [
                2.4,
                1.0 / 1.055,
                0.055 / 1.055,
                1.0 / 12.92,
                0.04045,
                0.0,
                0.0,
            ],
        }
    }

    /// BT.709's camera curve, inverted.
    fn bt709() -> Curve {
        Curve::Parametric {
            kind: 3,
            params: [
                1.0 / 0.45,
                1.0 / 1.099,
                0.099 / 1.099,
                1.0 / 4.5,
                0.081,
                0.0,
                0.0,
            ],
        }
    }

    /// Linear light for a stored value `x` in 0..=1, clamped to 0..=1. A
    /// curve whose numbers make no sense gives 0 rather than NaN.
    pub fn eval(&self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0);
        let y = match self {
            Curve::Identity => x,
            Curve::Gamma(g) => x.powf(*g),
            Curve::Table(t) => match t.len() {
                0 => x,
                1 => t[0] as f64 / 65535.0,
                n => {
                    let pos = x * (n - 1) as f64;
                    let i = (pos.floor() as usize).min(n - 2);
                    let frac = pos - i as f64;
                    let (a, b) = (t[i] as f64, t[i + 1] as f64);
                    (a + (b - a) * frac) / 65535.0
                }
            },
            Curve::Parametric { kind, params } => {
                let [g, a, b, c, d, e, f] = *params;
                let pow = |base: f64| if base > 0.0 { base.powf(g) } else { 0.0 };
                match kind {
                    0 => pow(x),
                    1 => {
                        if a != 0.0 && x >= -b / a {
                            pow(a * x + b)
                        } else {
                            0.0
                        }
                    }
                    2 => {
                        if a != 0.0 && x >= -b / a {
                            pow(a * x + b) + c
                        } else {
                            c
                        }
                    }
                    3 => {
                        if x >= d {
                            pow(a * x + b)
                        } else {
                            c * x
                        }
                    }
                    4 => {
                        if x >= d {
                            pow(a * x + b) + e
                        } else {
                            c * x + f
                        }
                    }
                    _ => 0.0,
                }
            }
        };
        if y.is_finite() {
            y.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// A color space a file names instead of embedding a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    Srgb,
    DisplayP3,
    AdobeRgb,
    /// BT.2020 primaries with the sRGB curve.
    Bt2020Srgb,
    /// BT.2020 primaries with the BT.709 curve.
    Bt2020Bt709,
}

/// A parsed profile, or a built-in one.
#[derive(Debug, Clone)]
pub struct Profile {
    /// What to call it: the ICC description, or the built-in's name.
    pub name: String,
    shape: Shape,
}

#[derive(Debug, Clone)]
enum Shape {
    Matrix(Box<Matrix>),
    /// A profile this module does not convert from, and why.
    Unsupported(&'static str),
}

/// Source RGB to XYZ D50, `colorants[row][channel]`, and the tone curve of
/// each channel.
#[derive(Debug, Clone)]
struct Matrix {
    colorants: [[f64; 3]; 3],
    curves: [Curve; 3],
}

impl Profile {
    /// One of the built-in color spaces.
    pub fn known(known: Known) -> Profile {
        let (name, primaries, curve) = match known {
            Known::Srgb => ("sRGB", SRGB_PRIMARIES, Curve::srgb()),
            Known::DisplayP3 => ("Display P3", P3_PRIMARIES, Curve::srgb()),
            Known::AdobeRgb => (
                "Adobe RGB (1998)",
                ADOBE_PRIMARIES,
                Curve::Gamma(ADOBE_GAMMA),
            ),
            Known::Bt2020Srgb => ("BT.2020", BT2020_PRIMARIES, Curve::srgb()),
            Known::Bt2020Bt709 => ("BT.2020", BT2020_PRIMARIES, Curve::bt709()),
        };
        Profile {
            name: name.to_string(),
            shape: Shape::Matrix(Box::new(Matrix {
                colorants: colorants_d50(primaries),
                curves: [curve.clone(), curve.clone(), curve],
            })),
        }
    }

    /// Why this profile is not converted from, or `None` when it is.
    pub fn unsupported(&self) -> Option<&'static str> {
        match self.shape {
            Shape::Unsupported(why) => Some(why),
            Shape::Matrix(_) => None,
        }
    }

    /// Is this sRGB, within a fraction of an 8-bit level? Decided from the
    /// colorants and the curves, never from the name.
    pub fn is_srgb(&self) -> bool {
        let Shape::Matrix(matrix) = &self.shape else {
            return false;
        };
        let Matrix { colorants, curves } = matrix.as_ref();
        let m = to_srgb_matrix(colorants);
        for (r, row) in m.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                let want = if r == c { 1.0 } else { 0.0 };
                if (v - want).abs() > SRGB_MATRIX_TOLERANCE {
                    return false;
                }
            }
        }
        curves.iter().all(|curve| {
            (0..256).all(|i| {
                let back = srgb_encode(curve.eval(i as f64 / 255.0)) * 255.0;
                (back - i as f64).abs() <= SRGB_CURVE_TOLERANCE
            })
        })
    }

    /// Convert tightly packed RGBA8 from this profile to sRGB, in place.
    /// Alpha is untouched. Returns whether anything was done: an sRGB profile
    /// and an unsupported one leave the pixels as they are and cost nothing.
    pub fn to_srgb(&self, rgba: &mut [u8]) -> bool {
        let Shape::Matrix(matrix) = &self.shape else {
            return false;
        };
        let Matrix { colorants, curves } = matrix.as_ref();
        if self.is_srgb() {
            return false;
        }
        let m = to_srgb_matrix(colorants).map(|row| row.map(|v| v as f32));
        let lin: [[f32; 256]; 3] = std::array::from_fn(|ch| {
            std::array::from_fn(|i| curves[ch].eval(i as f64 / 255.0) as f32)
        });
        let encode = encode_table();
        let scale = (ENCODE_STEPS - 1) as f32;
        let at = |v: f32| -> u8 {
            // NaN casts to 0; the clamp keeps everything else in the table.
            encode[(v.clamp(0.0, 1.0) * scale + 0.5) as usize]
        };
        let pixels = rgba.len() / 4;
        crate::par::for_bands(rgba, 4, pixels, |_, band| {
            for px in band.as_chunks_mut::<4>().0 {
                let r = lin[0][px[0] as usize];
                let g = lin[1][px[1] as usize];
                let b = lin[2][px[2] as usize];
                px[0] = at(m[0][0] * r + m[0][1] * g + m[0][2] * b);
                px[1] = at(m[1][0] * r + m[1][1] * g + m[1][2] * b);
                px[2] = at(m[2][0] * r + m[2][1] * g + m[2][2] * b);
            }
        });
        true
    }
}

/// Parse an ICC profile. A well-formed profile this module cannot convert
/// from (CMYK, gray, Lab connection space, LUT-only) still parses, with its
/// name, and says why in [`Profile::unsupported`].
pub fn parse(bytes: &[u8]) -> Result<Profile> {
    let bad = |why: &str| DocError::Decode(format!("ICC profile: {why}"));
    if bytes.len() < 132 {
        return Err(bad("shorter than its header"));
    }
    let declared = be32(bytes, 0).ok_or_else(|| bad("no size"))? as usize;
    if declared > MAX_PROFILE {
        return Err(bad("larger than 16 MiB"));
    }
    if declared < 132 || declared > bytes.len() {
        return Err(bad("size does not match the data"));
    }
    let bytes = &bytes[..declared];
    if bytes.get(36..40) != Some(b"acsp") {
        return Err(bad("no profile signature"));
    }

    let count = be32(bytes, 128).ok_or_else(|| bad("no tag count"))? as usize;
    if count > (declared - 132) / 12 {
        return Err(bad("more tags than fit"));
    }
    let mut tags: Vec<([u8; 4], &[u8])> = Vec::with_capacity(count);
    for i in 0..count {
        let at = 132 + 12 * i;
        let sig = sig4(bytes, at).ok_or_else(|| bad("tag table"))?;
        let offset = be32(bytes, at + 4).ok_or_else(|| bad("tag table"))? as usize;
        let size = be32(bytes, at + 8).ok_or_else(|| bad("tag table"))? as usize;
        let data = offset
            .checked_add(size)
            .and_then(|end| bytes.get(offset..end))
            .ok_or_else(|| bad("a tag runs past the end"))?;
        if !tags.iter().any(|(s, _)| *s == sig) {
            tags.push((sig, data));
        }
    }
    let tag = |sig: &[u8; 4]| tags.iter().find(|(s, _)| s == sig).map(|(_, d)| *d);

    let name = tag(b"desc")
        .and_then(description)
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "ICC profile".to_string());

    let unsupported = |why| Profile {
        name: name.clone(),
        shape: Shape::Unsupported(why),
    };
    if bytes.get(16..20) != Some(b"RGB ") {
        return Ok(unsupported("not an RGB profile"));
    }
    if bytes.get(20..24) != Some(b"XYZ ") {
        return Ok(unsupported("the connection space is not XYZ"));
    }
    let (Some(rx), Some(gx), Some(bx), Some(rt), Some(gt), Some(bt)) = (
        tag(b"rXYZ"),
        tag(b"gXYZ"),
        tag(b"bXYZ"),
        tag(b"rTRC"),
        tag(b"gTRC"),
        tag(b"bTRC"),
    ) else {
        return Ok(unsupported("no matrix/TRC tags (a LUT-based profile)"));
    };
    let columns = [xyz(rx)?, xyz(gx)?, xyz(bx)?];
    let colorants = std::array::from_fn(|row| std::array::from_fn(|ch| columns[ch][row]));
    let curves = [curve(rt)?, curve(gt)?, curve(bt)?];
    Ok(Profile {
        name,
        shape: Shape::Matrix(Box::new(Matrix { colorants, curves })),
    })
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn sig4(b: &[u8], at: usize) -> Option<[u8; 4]> {
    b.get(at..at.checked_add(4)?)?.try_into().ok()
}

fn s15f16(b: &[u8], at: usize) -> Option<f64> {
    Some(be32(b, at)? as i32 as f64 / 65536.0)
}

/// An `XYZ ` tag's first value.
fn xyz(data: &[u8]) -> Result<[f64; 3]> {
    let bad = || DocError::Decode("ICC profile: a colorant tag is malformed".into());
    if data.get(0..4) != Some(b"XYZ ") {
        return Err(bad());
    }
    Ok([
        s15f16(data, 8).ok_or_else(bad)?,
        s15f16(data, 12).ok_or_else(bad)?,
        s15f16(data, 16).ok_or_else(bad)?,
    ])
}

/// A `curv` or `para` tag.
fn curve(data: &[u8]) -> Result<Curve> {
    let bad = |why: &str| DocError::Decode(format!("ICC profile: {why}"));
    match data.get(0..4) {
        Some(b"curv") => {
            let n = be32(data, 8).ok_or_else(|| bad("curve has no count"))? as usize;
            if n > MAX_CURVE {
                return Err(bad("curve table is too long"));
            }
            match n {
                0 => Ok(Curve::Identity),
                1 => {
                    let g = be16(data, 12).ok_or_else(|| bad("curve is cut short"))?;
                    Ok(Curve::Gamma(g as f64 / 256.0))
                }
                _ => {
                    let table = data
                        .get(12..12 + 2 * n)
                        .ok_or_else(|| bad("curve is cut short"))?
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| u16::from_be_bytes(*b))
                        .collect();
                    Ok(Curve::Table(table))
                }
            }
        }
        Some(b"para") => {
            let kind = be16(data, 8).ok_or_else(|| bad("parametric curve has no type"))?;
            let used = match kind {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return Err(bad("unknown parametric curve type")),
            };
            let mut params = [0.0; 7];
            for (i, p) in params.iter_mut().take(used).enumerate() {
                *p =
                    s15f16(data, 12 + 4 * i).ok_or_else(|| bad("parametric curve is cut short"))?;
            }
            Ok(Curve::Parametric { kind, params })
        }
        _ => Err(bad("a tone curve is neither curv nor para")),
    }
}

/// The longest name kept, in characters.
const MAX_NAME: usize = 120;

/// The profile's description: a v2 `desc` or a v4 `mluc`, English when
/// there is a choice.
fn description(data: &[u8]) -> Option<String> {
    let text = match data.get(0..4)? {
        b"desc" => {
            let n = be32(data, 8)? as usize;
            let ascii = data.get(12..12usize.checked_add(n)?)?;
            ascii
                .iter()
                .take_while(|&&b| b != 0)
                .map(|&b| if b.is_ascii() { b as char } else { '?' })
                .collect::<String>()
        }
        b"mluc" => {
            let records = be32(data, 8)? as usize;
            let size = be32(data, 12)? as usize;
            if size < 12 {
                return None;
            }
            let record = |i: usize| -> Option<(&[u8], usize, usize)> {
                let at = 16usize.checked_add(i.checked_mul(size)?)?;
                Some((
                    data.get(at..at + 4)?,
                    be32(data, at + 4)? as usize,
                    be32(data, at + 8)? as usize,
                ))
            };
            let pick = (0..records.min(64))
                .filter_map(record)
                .find(|(lang, _, _)| *lang == b"enUS")
                .or_else(|| record(0))?;
            let (_, len, offset) = pick;
            let units = data.get(offset..offset.checked_add(len)?)?;
            let utf16 = units
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_be_bytes(*b));
            char::decode_utf16(utf16)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .take_while(|&c| c != '\0')
                .collect::<String>()
        }
        _ => return None,
    };
    let text: String = text.trim().chars().take(MAX_NAME).collect();
    Some(text)
}

/// RGB to XYZ D50 for primaries on a D65 white, Bradford-adapted the way an
/// ICC profile's colorant tags are.
fn colorants_d50(primaries: [[f64; 2]; 3]) -> [[f64; 3]; 3] {
    let to_xyz = |[x, y]: [f64; 2]| [x / y, 1.0, (1.0 - x - y) / y];
    let p = primaries.map(to_xyz);
    // Columns are the primaries' XYZ, each scaled so the three sum to white.
    let cols = [
        [p[0][0], p[1][0], p[2][0]],
        [p[0][1], p[1][1], p[2][1]],
        [p[0][2], p[1][2], p[2][2]],
    ];
    let white = to_xyz(D65_XY);
    let s = mul_vec(&invert(&cols), white);
    let rgb_to_xyz = std::array::from_fn(|r| std::array::from_fn(|c| cols[r][c] * s[c]));
    mul(&bradford(white, D50), &rgb_to_xyz)
}

/// The Bradford chromatic adaptation from white `from` to white `to`.
fn bradford(from: [f64; 3], to: [f64; 3]) -> [[f64; 3]; 3] {
    const MA: [[f64; 3]; 3] = [
        [0.8951, 0.2664, -0.1614],
        [-0.7502, 1.7135, 0.0367],
        [0.0389, -0.0685, 1.0296],
    ];
    let a = mul_vec(&MA, from);
    let b = mul_vec(&MA, to);
    let scale =
        std::array::from_fn(|r| std::array::from_fn(|c| if r == c { b[r] / a[r] } else { 0.0 }));
    mul(&invert(&MA), &mul(&scale, &MA))
}

/// Source RGB, linear, to linear sRGB: through XYZ D50 by the colorants, and
/// out by the D50-adapted sRGB matrix inverted.
fn to_srgb_matrix(colorants: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    static FROM_XYZ: OnceLock<[[f64; 3]; 3]> = OnceLock::new();
    let from_xyz = FROM_XYZ.get_or_init(|| invert(&colorants_d50(SRGB_PRIMARIES)));
    mul(from_xyz, colorants)
}

/// Linear 0..=1 to sRGB 8-bit, sampled at [`ENCODE_STEPS`].
fn encode_table() -> &'static [u8] {
    static TABLE: OnceLock<Vec<u8>> = OnceLock::new();
    TABLE.get_or_init(|| {
        (0..ENCODE_STEPS)
            .map(|i| {
                let v = srgb_encode(i as f64 / (ENCODE_STEPS - 1) as f64);
                (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
            })
            .collect()
    })
}

/// The exact sRGB curve, linear to encoded.
fn srgb_encode(v: f64) -> f64 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
}

fn mul_vec(a: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| (0..3).map(|k| a[r][k] * v[k]).sum())
}

/// A 3×3 inverse. A singular matrix comes back as zeros, which converts
/// everything to black rather than to NaN.
fn invert(m: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let c =
        |r0: usize, c0: usize, r1: usize, c1: usize| m[r0][c0] * m[r1][c1] - m[r0][c1] * m[r1][c0];
    let cof = [
        [c(1, 1, 2, 2), -c(0, 1, 2, 2), c(0, 1, 1, 2)],
        [-c(1, 0, 2, 2), c(0, 0, 2, 2), -c(0, 0, 1, 2)],
        [c(1, 0, 2, 1), -c(0, 0, 2, 1), c(0, 0, 1, 1)],
    ];
    let det = m[0][0] * cof[0][0] + m[0][1] * cof[1][0] + m[0][2] * cof[2][0];
    if det.abs() < 1e-12 || !det.is_finite() {
        return [[0.0; 3]; 3];
    }
    cof.map(|row| row.map(|v| v / det))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// How a synthetic profile spells its tone curves.
    #[derive(Clone, Copy)]
    pub(crate) enum TestCurve {
        /// v2: a `curv` gamma, u8Fixed8.
        Gamma(f64),
        /// v2: a 1024-entry `curv` table of the sRGB curve.
        SrgbTable,
        /// v4: a `para` type 3 of the sRGB curve.
        SrgbPara,
    }

    fn s15(v: f64) -> [u8; 4] {
        ((v * 65536.0).round() as i32).to_be_bytes()
    }

    fn xyz_tag(v: [f64; 3]) -> Vec<u8> {
        let mut out = b"XYZ \0\0\0\0".to_vec();
        for c in v {
            out.extend_from_slice(&s15(c));
        }
        out
    }

    /// A matrix/TRC RGB profile with these colorants (columns r, g, b), curve
    /// and description. v4 with an `mluc` description when the curve is
    /// parametric, v2 with a `desc` otherwise.
    pub(crate) fn profile(colorants: [[f64; 3]; 3], curve: TestCurve, name: &str) -> Vec<u8> {
        let v4 = matches!(curve, TestCurve::SrgbPara);
        let trc = match curve {
            TestCurve::Gamma(g) => {
                let mut out = b"curv\0\0\0\0".to_vec();
                out.extend_from_slice(&1u32.to_be_bytes());
                out.extend_from_slice(&((g * 256.0).round() as u16).to_be_bytes());
                out
            }
            TestCurve::SrgbTable => {
                let mut out = b"curv\0\0\0\0".to_vec();
                out.extend_from_slice(&1024u32.to_be_bytes());
                for i in 0..1024 {
                    let v = i as f64 / 1023.0;
                    let lin = Curve::srgb().eval(v);
                    out.extend_from_slice(&((lin * 65535.0).round() as u16).to_be_bytes());
                }
                out
            }
            TestCurve::SrgbPara => {
                let mut out = b"para\0\0\0\0".to_vec();
                out.extend_from_slice(&[0, 3, 0, 0]);
                for p in [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045] {
                    out.extend_from_slice(&s15(p));
                }
                out
            }
        };
        let desc = if v4 {
            let text: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
            let mut out = b"mluc\0\0\0\0".to_vec();
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(&12u32.to_be_bytes());
            out.extend_from_slice(b"enUS");
            out.extend_from_slice(&(text.len() as u32).to_be_bytes());
            out.extend_from_slice(&28u32.to_be_bytes());
            out.extend_from_slice(&text);
            out
        } else {
            let mut out = b"desc\0\0\0\0".to_vec();
            out.extend_from_slice(&(name.len() as u32 + 1).to_be_bytes());
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            out.extend_from_slice(&[0; 8 + 3 + 67]);
            out
        };
        let column = |c: usize| [colorants[0][c], colorants[1][c], colorants[2][c]];
        let tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"desc", desc),
            (b"wtpt", xyz_tag(D50)),
            (b"rXYZ", xyz_tag(column(0))),
            (b"gXYZ", xyz_tag(column(1))),
            (b"bXYZ", xyz_tag(column(2))),
            (b"rTRC", trc.clone()),
            (b"gTRC", trc.clone()),
            (b"bTRC", trc),
        ];
        let mut table = (tags.len() as u32).to_be_bytes().to_vec();
        let mut data = Vec::new();
        let base = 128 + 4 + 12 * tags.len();
        for (sig, body) in &tags {
            while !(base + data.len()).is_multiple_of(4) {
                data.push(0);
            }
            table.extend_from_slice(*sig);
            table.extend_from_slice(&((base + data.len()) as u32).to_be_bytes());
            table.extend_from_slice(&(body.len() as u32).to_be_bytes());
            data.extend_from_slice(body);
        }
        let size = base + data.len();
        let mut out = Vec::with_capacity(size);
        out.extend_from_slice(&(size as u32).to_be_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(if v4 {
            &[4, 0x30, 0, 0]
        } else {
            &[2, 0x10, 0, 0]
        });
        out.extend_from_slice(b"mntrRGB XYZ ");
        out.extend_from_slice(&[0; 12]);
        out.extend_from_slice(b"acsp");
        out.extend_from_slice(&[0; 24]);
        out.extend_from_slice(&[0; 4]);
        for c in D50 {
            out.extend_from_slice(&s15(c));
        }
        out.extend_from_slice(&[0; 48]);
        assert_eq!(out.len(), 128);
        out.extend_from_slice(&table);
        out.extend_from_slice(&data);
        out
    }

    /// A Display P3 profile, v4 with `para` curves.
    pub(crate) fn p3_profile() -> Vec<u8> {
        profile(
            colorants_d50(P3_PRIMARIES),
            TestCurve::SrgbPara,
            "Display P3",
        )
    }

    fn convert(profile: &Profile, rgb: [u8; 3]) -> [u8; 3] {
        let mut px = [rgb[0], rgb[1], rgb[2], 77];
        profile.to_srgb(&mut px);
        assert_eq!(px[3], 77, "alpha moved");
        [px[0], px[1], px[2]]
    }

    fn close(got: [u8; 3], want: [u8; 3], levels: u8) -> bool {
        (0..3).all(|c| got[c].abs_diff(want[c]) <= levels)
    }

    #[test]
    fn a_v2_matrix_profile_parses() {
        let bytes = profile(
            colorants_d50(ADOBE_PRIMARIES),
            TestCurve::Gamma(ADOBE_GAMMA),
            "Adobe RGB (1998)",
        );
        let p = parse(&bytes).expect("parse");
        assert_eq!(p.name, "Adobe RGB (1998)");
        assert_eq!(p.unsupported(), None);
        let Shape::Matrix(matrix) = &p.shape else {
            panic!("not a matrix profile");
        };
        let Matrix { colorants, curves } = matrix.as_ref();
        assert!((colorants[1][0] - 0.3111).abs() < 1e-3, "{colorants:?}");
        assert_eq!(curves[0], Curve::Gamma(563.0 / 256.0));
        assert!(!p.is_srgb());
    }

    #[test]
    fn a_v4_para_profile_parses() {
        let p = parse(&p3_profile()).expect("parse");
        assert_eq!(p.name, "Display P3");
        let Shape::Matrix(matrix) = &p.shape else {
            panic!("not a matrix profile");
        };
        let curves = &matrix.curves;
        assert!(
            matches!(curves[2], Curve::Parametric { kind: 3, .. }),
            "{curves:?}"
        );
        assert!(!p.is_srgb());
    }

    /// sRGB written three ways is sRGB, whatever it calls itself, and
    /// converting from it touches nothing.
    #[test]
    fn an_srgb_profile_is_a_no_op() {
        let srgb = colorants_d50(SRGB_PRIMARIES);
        for curve in [TestCurve::SrgbPara, TestCurve::SrgbTable] {
            let p = parse(&profile(srgb, curve, "Not called sRGB")).expect("parse");
            assert!(p.is_srgb());
            let mut px: Vec<u8> = (0..=255u8).flat_map(|v| [v, 255 - v, v / 2, 9]).collect();
            let before = px.clone();
            assert!(!p.to_srgb(&mut px));
            assert_eq!(px, before);
        }
        assert!(Profile::known(Known::Srgb).is_srgb());
        // Gamma 2.2 is not sRGB: the shadows differ by several levels.
        assert!(!parse(&profile(srgb, TestCurve::Gamma(2.2), "sRGB"))
            .expect("parse")
            .is_srgb());
    }

    #[test]
    fn neutral_grays_stay_neutral() {
        for known in [Known::DisplayP3, Known::AdobeRgb, Known::Bt2020Srgb] {
            let p = Profile::known(known);
            for v in (0..=255u8).step_by(5) {
                let [r, g, b] = convert(&p, [v, v, v]);
                let (lo, hi) = (r.min(g).min(b), r.max(g).max(b));
                assert!(hi - lo <= 1, "{known:?} {v}: {r} {g} {b}");
            }
            // White is white and black is black.
            assert_eq!(convert(&p, [255, 255, 255]), [255, 255, 255], "{known:?}");
            assert_eq!(convert(&p, [0, 0, 0]), [0, 0, 0], "{known:?}");
        }
        // Display P3 shares sRGB's curve, so its grays do not move at all.
        let p3 = Profile::known(Known::DisplayP3);
        for v in 0..=255u8 {
            assert!(close(convert(&p3, [v, v, v]), [v, v, v], 1), "{v}");
        }
    }

    /// Reference values from ImageMagick 7 (lcms) converting with a Display
    /// P3 profile and Ghostscript's `a98.icc` to Ghostscript's `srgb.icc`.
    #[test]
    fn colors_convert_to_the_reference() {
        let p3 = Profile::known(Known::DisplayP3);
        for (src, want) in [
            ([200, 60, 40], [217, 42, 23]),
            ([120, 160, 100], [108, 161, 93]),
            ([60, 80, 200], [54, 81, 207]),
            ([180, 170, 60], [182, 170, 24]),
            ([200, 150, 120], [209, 147, 115]),
        ] {
            let got = convert(&p3, src);
            assert!(close(got, want, 2), "P3 {src:?}: {got:?}, want {want:?}");
        }
        let adobe = Profile::known(Known::AdobeRgb);
        for (src, want) in [
            ([200, 60, 40], [231, 57, 34]),
            ([120, 160, 100], [99, 161, 96]),
            ([60, 80, 200], [46, 79, 205]),
            ([180, 170, 60], [185, 172, 44]),
            ([200, 150, 120], [217, 151, 119]),
        ] {
            let got = convert(&adobe, src);
            assert!(close(got, want, 2), "Adobe {src:?}: {got:?}, want {want:?}");
        }
    }

    /// The built-ins agree with profiles that spell the same space.
    #[test]
    fn a_parsed_profile_matches_its_built_in() {
        let parsed = parse(&p3_profile()).expect("parse");
        let known = Profile::known(Known::DisplayP3);
        for rgb in [
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [10, 200, 120],
            [250, 250, 5],
        ] {
            assert!(
                close(convert(&parsed, rgb), convert(&known, rgb), 1),
                "{rgb:?}"
            );
        }
    }

    #[test]
    fn unsupported_profiles_keep_their_name_and_leave_the_pixels() {
        let mut bytes = p3_profile();
        bytes[16..20].copy_from_slice(b"CMYK");
        let p = parse(&bytes).expect("parse");
        assert_eq!(p.name, "Display P3");
        assert!(p.unsupported().is_some());
        let mut px = [10, 20, 30, 40];
        assert!(!p.to_srgb(&mut px));
        assert_eq!(px, [10, 20, 30, 40]);

        let mut bytes = p3_profile();
        bytes[20..24].copy_from_slice(b"Lab ");
        assert!(parse(&bytes).expect("parse").unsupported().is_some());
    }

    #[test]
    fn hostile_profiles_are_errors() {
        let good = p3_profile();
        // Truncated anywhere.
        for len in [0, 10, 131, 132, 140, good.len() - 1] {
            assert!(parse(&good[..len]).is_err(), "truncated to {len}");
        }
        // A size past the data, or past the cap.
        let mut b = good.clone();
        b[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse(&b).is_err());
        // A tag count that cannot fit.
        let mut b = good.clone();
        b[128..132].copy_from_slice(&0x1000_0000u32.to_be_bytes());
        assert!(parse(&b).is_err());
        // A tag offset past the end.
        let mut b = good.clone();
        b[136..140].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse(&b).is_err());
        // A curve table longer than the cap.
        let mut b = profile(colorants_d50(P3_PRIMARIES), TestCurve::SrgbTable, "x");
        let at = b.windows(4).position(|w| w == b"curv").expect("curv");
        b[at + 8..at + 12].copy_from_slice(&(MAX_CURVE as u32 + 1).to_be_bytes());
        assert!(parse(&b).is_err());
        // An unknown parametric type.
        let mut b = good.clone();
        let at = b.windows(4).position(|w| w == b"para").expect("para");
        b[at + 9] = 9;
        assert!(parse(&b).is_err());
    }

    #[test]
    fn every_parametric_type_evaluates_inside_the_range() {
        for kind in 0..=4u16 {
            for params in [
                [2.2, 1.1, -0.1, 0.3, 0.05, 0.01, 0.02],
                [-3.0, -2.0, 5.0, -7.0, 2.0, -1.0, 9.0],
                [0.0; 7],
            ] {
                let c = Curve::Parametric { kind, params };
                for i in 0..=255 {
                    let y = c.eval(i as f64 / 255.0);
                    assert!((0.0..=1.0).contains(&y), "type {kind} at {i}: {y}");
                }
            }
        }
        // The sRGB curve, spelled as type 3, is the sRGB curve.
        let srgb = Curve::srgb();
        assert!((srgb.eval(0.5) - 0.214_041).abs() < 1e-5);
        assert!((srgb.eval(0.02) - 0.02 / 12.92).abs() < 1e-9);
        // Nonsense parameters give numbers, not NaN.
        let c = Curve::Parametric {
            kind: 0,
            params: [f64::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        };
        assert_eq!(c.eval(0.5), 0.0);
    }

    /// The encode table is within one 8-bit level of the exact curve
    /// everywhere, and exact at the 256 levels themselves.
    #[test]
    fn the_encode_table_tracks_the_curve() {
        let table = encode_table();
        for i in 0..20_000 {
            let v = i as f64 / 19_999.0;
            let exact = srgb_encode(v) * 255.0;
            let got = table[(v * (ENCODE_STEPS - 1) as f64 + 0.5) as usize] as f64;
            assert!((got - exact).abs() <= 1.0, "{v}: {got} vs {exact}");
        }
        for level in 0..=255u8 {
            let lin = Curve::srgb().eval(level as f64 / 255.0);
            let got = table[(lin * (ENCODE_STEPS - 1) as f64 + 0.5) as usize];
            assert_eq!(got, level);
        }
    }
}
