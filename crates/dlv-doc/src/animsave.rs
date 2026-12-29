//! The animated-still bake (§4.5, §6 M6): a decoded [`Animation`] and an
//! [`EditDoc`] in, an animated file of the **same format** out.
//!
//! This is `save.rs` run once per frame. Nothing here is a second answer to
//! "what does an edit do to a picture" — every frame goes through
//! [`crate::save::bake`] itself, so an annotation on an animated still is the
//! same rasterization, in the same order (grade → orientation → annotations →
//! crop), as an annotation on a photograph. Annotations are **static
//! overlays**: the same ops, at the same source coordinates, on every frame.
//! That is what §6 M6 means by "no trim/cuts" — the time axis is not edited,
//! only the pixels on it.
//!
//! **The four encode paths, and why each one is what it is** (measured on this
//! machine's ffmpeg 8.1.2 — §7 risk 7 is about exactly this varying):
//!
//! | format | encoder | per-frame delays | alpha | loop |
//! | --- | --- | --- | --- | --- |
//! | gif | `image`'s `GifEncoder` | exact, to 10 ms | yes (1-bit) | infinite |
//! | apng | the `png` crate's APNG writer | exact, to 1 ms | yes (8-bit) | infinite |
//! | webp | ffmpeg `libwebp_anim` | **uniform** | yes, losslessly | infinite |
//! | avif | ffmpeg `libaom-av1` + `-f avif` | **uniform** | **no** | infinite |
//!
//! - **gif and apng are written in-process**, by crates already in the tree
//!   (`gif` and `png` both arrive under `image` — see Cargo.toml). Both take a
//!   delay per frame, so a variable-delay animation survives exactly.
//! - **animated webp goes out through ffmpeg even though ffmpeg cannot read
//!   one.** M2 found that this build's webp *decoder* is still-image-only
//!   ("image data not found"), which is why `animated.rs` reads webp with the
//!   `image` crate. The *encoder* is a different thing entirely: `libwebp_anim`
//!   is built in here, and `-f webp` muxes a real `VP8X`/`ANIM`/`ANMF` file
//!   with `loop_count = 0`. So §6 M6's documented fallback ("saved as .avif")
//!   is **not needed** — a webp saves as a webp. **With one measured catch:
//!   this build's `libwebp_anim` drops the alpha channel in *lossy* mode**, at
//!   `bgra` and at `yuva420p` alike (probed both ways: a transparent column
//!   comes back opaque black). Lossless mode keeps it. So the encoder picks
//!   itself — [`has_transparency`] scans the source, and an animation with any
//!   non-opaque pixel is written `-lossless 1` while an opaque one stays lossy
//!   at quality 82. `-pix_fmt bgra` either way: libwebp's RGBA path, no chroma
//!   subsampling.
//! - **animated avif is `libaom-av1` into the `avif` muxer**, which writes the
//!   two-item file M2 already taught `animated.rs` to read (a one-frame cover
//!   plus the real sequence) with `-loop 0`. AV1 has no in-band alpha and
//!   libaom offers no `yuva*` pixel format here, so **a transparent animated
//!   avif loses its transparency** — it is flattened onto white, the same
//!   answer `save.rs` gives a JPEG. `yuv444p` rather than `yuv420p`: it costs
//!   little at these sizes, keeps odd dimensions honest and does not smear a
//!   hard-edged annotation's colour across two chroma samples.
//!
//! **The two ffmpeg paths take a uniform frame rate**, because the rawvideo
//! demuxer has one. [`uniform_fps`] is the animation's own mean rate, and
//! [`delays_are_uniform`] says whether that was lossless. Every animation this
//! viewer has met is uniform; a variable-delay one is approximated and says so
//! in the log.

use std::io::Write;
use std::path::Path;

use crate::animated::Animation;
use crate::edit::EditDoc;
use crate::save::{self, Baked};
use crate::still::Orientation;
use crate::{DocError, Result};

/// What an animated still can be written back as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimFormat {
    Gif,
    Apng,
    Webp,
    /// libaom-av1 into the `avif` muxer. `crf` is quality (lower is better),
    /// `speed` is libaom's `-cpu-used`.
    Avif {
        crf: u8,
        speed: u8,
    },
}

/// crf 32 is a touch cleaner than the still default (35): an animation is
/// looked at repeatedly and its artefacts get a chance to be noticed. speed 6
/// rather than the still's 4 — a still is one frame and an animation is
/// dozens, and a quick look's save is something you stand there waiting for.
pub const ANIM_AVIF_DEFAULT_CRF: u8 = 32;
pub const ANIM_AVIF_DEFAULT_SPEED: u8 = 6;

impl AnimFormat {
    pub fn ext(self) -> &'static str {
        match self {
            AnimFormat::Gif => "gif",
            AnimFormat::Apng => "png",
            AnimFormat::Webp => "webp",
            AnimFormat::Avif { .. } => "avif",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AnimFormat::Gif => "gif",
            AnimFormat::Apng => "apng",
            AnimFormat::Webp => "webp",
            AnimFormat::Avif { .. } => "avif",
        }
    }

    /// Does this encoder carry transparency through? (§6 M6 asks the tests to
    /// skip loudly where it does not.)
    pub fn keeps_alpha(self) -> bool {
        !matches!(self, AnimFormat::Avif { .. })
    }

    /// The format that keeps `source`'s own file type — §1's "saving defaults
    /// to the same file type with the same encoding/animation/transparency",
    /// which for an animated still is all four of these. An extension the
    /// viewer does not recognize saves as GIF, the format with the widest
    /// reach and no dependency on this ffmpeg build.
    pub fn same_as(source: &Path) -> AnimFormat {
        match source
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("png") | Some("apng") => AnimFormat::Apng,
            Some("webp") => AnimFormat::Webp,
            Some("avif") | Some("avifs") => AnimFormat::Avif {
                crf: ANIM_AVIF_DEFAULT_CRF,
                speed: ANIM_AVIF_DEFAULT_SPEED,
            },
            _ => AnimFormat::Gif,
        }
    }
}

/// The size the bake will produce, without baking anything: the source through
/// its orientation, then through the crop. `save.rs` computes the same two
/// steps in the same order; a test pins them together.
pub fn output_size(anim: &Animation, orientation: Orientation, edit: &EditDoc) -> (u32, u32) {
    // The same composition `save::bake` makes, for the same reason: the edit's
    // own rotation (§6 M15) is part of the transform, so it is part of the size.
    let orientation = orientation.then(edit.orient);
    let (w, h) = orientation.apply_to_size(anim.width.max(1), anim.height.max(1));
    match edit.crop {
        Some(crop) => {
            let (_, _, cw, ch) = crop.to_pixels(w, h);
            (cw, ch)
        }
        None => (w, h),
    }
}

/// Are every frame's delays the same? The two ffmpeg paths approximate when
/// they are not, and this is how the caller finds out before it happens.
pub fn delays_are_uniform(anim: &Animation) -> bool {
    let mut delays = anim.frames.iter().map(|f| f.delay_us);
    let Some(first) = delays.next() else {
        return true;
    };
    // A tenth of a frame: gif stores centiseconds, so a re-decoded 100 ms
    // animation can carry a microsecond of rounding and still be uniform.
    let slack = (first / 10).max(1);
    delays.all(|d| (d - first).abs() <= slack)
}

/// The animation's mean frame rate as an exact rational, for ffmpeg's
/// `-framerate`. Mean rather than the modal delay: the total duration is the
/// thing a viewer notices, and the mean is what preserves it.
pub fn uniform_fps(anim: &Animation) -> (u32, u32) {
    let n = anim.frames.len().max(1) as i64;
    let total = anim.total_us().max(1);
    // n frames over `total` µs → n · 1e6 / total frames per second.
    let (mut num, mut den) = ((n * 1_000_000) as u64, total as u64);
    let g = gcd(num, den);
    num /= g;
    den /= g;
    // ffmpeg parses these as ints; anything past u32 is a pathological
    // animation and 10 fps is a better answer than a rejected argument.
    match (u32::try_from(num), u32::try_from(den)) {
        (Ok(n), Ok(d)) if n > 0 && d > 0 => (n, d),
        _ => (10, 1),
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a.max(1)
    } else {
        gcd(b, a % b)
    }
}

/// Does any frame have a pixel that is not fully opaque? The WebP path needs
/// to know before it picks an encoder mode, and the AVIF path uses it to
/// decide whether the transparency it is about to lose was ever there.
pub fn has_transparency(anim: &Animation) -> bool {
    anim.frames
        .iter()
        .any(|f| f.rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 255))
}

/// The progress callback, which is also the way out.
///
/// It is called once per frame with `0.0..=1.0`, and what it **returns** is
/// "keep going". An animated save is the one still path with a real loop in
/// it, so the frame boundary is where a cancel can be honoured promptly — and
/// a callback that already runs once per frame is the natural place to ask,
/// rather than a second channel that would have to be polled at the same rate
/// to do the same job.
pub type Progress<'a> = &'a mut dyn FnMut(f32) -> bool;

/// Bake and write the whole animation, atomically. `progress` is called with
/// `0.0..=1.0` as frames go by — §6 M6's "frame n/N" toast — and returning
/// `false` from it stops the save with [`DocError::Cancelled`], leaving the
/// destination untouched.
///
/// Every write is temp-then-rename, exactly as `save::write` does it: an
/// interrupted save must never leave a half-encoded animation where a good one
/// used to be.
pub fn save_animation(
    dest: &Path,
    format: AnimFormat,
    anim: &Animation,
    orientation: Orientation,
    edit: &EditDoc,
    progress: Progress,
) -> Result<u64> {
    if anim.frames.is_empty() {
        return Err(DocError::Decode("save: the animation has no frames".into()));
    }
    let temp = save::temp_sibling(dest);
    let result = match format {
        AnimFormat::Gif => write_gif(&temp, anim, orientation, edit, progress),
        AnimFormat::Apng => write_apng(&temp, anim, orientation, edit, progress),
        AnimFormat::Webp | AnimFormat::Avif { .. } => {
            write_ffmpeg(&temp, format, anim, orientation, edit, progress)
        }
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&temp, dest) {
        let _ = std::fs::remove_file(&temp);
        return Err(DocError::Io(e));
    }
    Ok(std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0))
}

/// One frame, through the still bake. This is the whole reason an annotation
/// on a gif and an annotation on a screenshot cannot drift apart.
fn bake_frame(
    anim: &Animation,
    index: usize,
    orientation: Orientation,
    edit: &EditDoc,
) -> Result<Baked> {
    let frame = anim
        .frames
        .get(index)
        .ok_or_else(|| DocError::Decode(format!("save: no frame {index}")))?;
    save::bake(anim.width, anim.height, &frame.rgba, orientation, edit)
}

// ── gif ────────────────────────────────────────────────────────────────────

/// GIF through `image`'s encoder, which owns the two things that make a GIF
/// hard: NeuQuant palette selection per frame, and the transparent index.
fn write_gif(
    temp: &Path,
    anim: &Animation,
    orientation: Orientation,
    edit: &EditDoc,
    progress: Progress,
) -> Result<()> {
    use image::codecs::gif::{GifEncoder, Repeat};

    let file = std::io::BufWriter::new(std::fs::File::create(temp)?);
    // Speed 10 of 30: `image`'s default of 1 is "quality at any cost" and runs
    // NeuQuant to convergence on every frame, which on a 30-frame animation is
    // a save you would notice. 10 is the `gif` crate's own middle and is
    // visually indistinguishable on the fixtures.
    let mut encoder = GifEncoder::new_with_speed(file, 10);
    encoder
        .set_repeat(Repeat::Infinite)
        .map_err(|e| DocError::Decode(format!("gif: {e}")))?;

    let n = anim.frames.len();
    for i in 0..n {
        let baked = bake_frame(anim, i, orientation, edit)?;
        let delay = anim.frames[i].delay_us.max(1);
        let buffer = image::RgbaImage::from_raw(baked.width, baked.height, baked.rgba)
            .ok_or_else(|| DocError::Decode("gif: buffer size mismatch".into()))?;
        let frame = image::Frame::from_parts(
            buffer,
            0,
            0,
            // µs → ms as a ratio, so the encoder's own centisecond rounding is
            // the only rounding there is.
            // Saturating, not truncating: a frame claiming a delay longer than
            // a `u32` of microseconds — seventy-one minutes — would otherwise
            // come out as a short one rather than as the long one it asked for.
            image::Delay::from_numer_denom_ms(delay.min(u32::MAX as i64) as u32, 1000),
        );
        encoder
            .encode_frame(frame)
            .map_err(|e| DocError::Decode(format!("gif: {e}")))?;
        if !progress((i + 1) as f32 / n as f32) {
            return Err(DocError::Cancelled);
        }
    }
    Ok(())
}

// ── apng ───────────────────────────────────────────────────────────────────

/// APNG through the `png` crate's animation support: `acTL` with
/// `num_plays = 0` (infinite), then an `fcTL` delay per frame. 8-bit RGBA
/// throughout, so alpha survives at full depth — the one format here that
/// keeps a soft edge soft.
fn write_apng(
    temp: &Path,
    anim: &Animation,
    orientation: Orientation,
    edit: &EditDoc,
    progress: Progress,
) -> Result<()> {
    let n = anim.frames.len();
    let first = bake_frame(anim, 0, orientation, edit)?;
    let (width, height) = (first.width, first.height);

    let file = std::io::BufWriter::new(std::fs::File::create(temp)?);
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .set_animated(n as u32, 0)
        .map_err(|e| DocError::Decode(format!("apng: {e}")))?;
    let mut writer = encoder
        .write_header()
        .map_err(|e| DocError::Decode(format!("apng: {e}")))?;

    for i in 0..n {
        let baked = match i {
            0 => first.clone(),
            _ => bake_frame(anim, i, orientation, edit)?,
        };
        if baked.width != width || baked.height != height {
            return Err(DocError::Decode(
                "apng: frames are not all the same size".into(),
            ));
        }
        // APNG delays are a rational in seconds; a denominator of 1000 makes
        // the numerator milliseconds, which is finer than any of these
        // containers records.
        let ms = (anim.frames[i].delay_us.max(1) as f64 / 1000.0).round();
        writer
            .set_frame_delay(ms.clamp(1.0, u16::MAX as f64) as u16, 1000)
            .map_err(|e| DocError::Decode(format!("apng: {e}")))?;
        writer
            .write_image_data(&baked.rgba)
            .map_err(|e| DocError::Decode(format!("apng: {e}")))?;
        if !progress((i + 1) as f32 / n as f32) {
            return Err(DocError::Cancelled);
        }
    }
    writer
        .finish()
        .map_err(|e| DocError::Decode(format!("apng: {e}")))?;
    Ok(())
}

// ── webp / avif, through the ffmpeg CLI ────────────────────────────────────

/// The argument list, split out so it can be asserted without spawning
/// anything — the shape `videoexport.rs` uses for the same reason.
pub fn ffmpeg_args(
    format: AnimFormat,
    width: u32,
    height: u32,
    fps: (u32, u32),
    lossless: bool,
    dest: &Path,
) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    for s in ["-y", "-v", "error", "-nostats"] {
        a.push(s.into());
    }
    for s in ["-f", "rawvideo", "-pix_fmt", "rgba"] {
        a.push(s.into());
    }
    a.push("-s".into());
    a.push(format!("{width}x{height}"));
    a.push("-framerate".into());
    a.push(format!("{}/{}", fps.0.max(1), fps.1.max(1)));
    for s in ["-i", "pipe:0"] {
        a.push(s.into());
    }
    match format {
        AnimFormat::Webp => {
            for s in ["-c:v", "libwebp_anim"] {
                a.push(s.into());
            }
            // Lossless is not a quality preference here, it is the only mode
            // that keeps the alpha channel — see the module header.
            if lossless {
                for s in ["-lossless", "1"] {
                    a.push(s.into());
                }
            } else {
                for s in ["-lossless", "0", "-quality", "82"] {
                    a.push(s.into());
                }
            }
            for s in ["-pix_fmt", "bgra", "-loop", "0", "-f", "webp"] {
                a.push(s.into());
            }
        }
        AnimFormat::Avif { crf, speed } => {
            a.push("-c:v".into());
            a.push("libaom-av1".into());
            a.push("-crf".into());
            a.push(crf.clamp(0, 63).to_string());
            a.push("-cpu-used".into());
            a.push(speed.clamp(0, 8).to_string());
            // yuv444p keeps an annotation's edge where it was drawn; `-loop 0`
            // is the avif muxer's own infinite-loop flag.
            for s in ["-pix_fmt", "yuv444p", "-loop", "0", "-f", "avif"] {
                a.push(s.into());
            }
        }
        // The in-process encoders never reach here.
        AnimFormat::Gif | AnimFormat::Apng => {}
    }
    a.push(dest.to_string_lossy().into_owned());
    a
}

fn write_ffmpeg(
    temp: &Path,
    format: AnimFormat,
    anim: &Animation,
    orientation: Orientation,
    edit: &EditDoc,
    progress: Progress,
) -> Result<()> {
    use std::process::{Command, Stdio};

    let (width, height) = output_size(anim, orientation, edit);
    let fps = uniform_fps(anim);
    if !delays_are_uniform(anim) {
        log::warn!(
            "save: {} has variable frame delays; {} is written at a uniform {}/{} fps",
            format.label(),
            format.label(),
            fps.0,
            fps.1
        );
    }
    let lossless = format == AnimFormat::Webp && has_transparency(anim);
    let args = ffmpeg_args(format, width, height, fps, lossless, temp);
    log::info!("save: ffmpeg {}", args.join(" "));
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| DocError::Decode(format!("ffmpeg (is it on PATH?): {e}")))?;

    // Drained on a thread: a long stderr would otherwise fill its pipe and
    // deadlock behind our frame writes.
    let stderr = child.stderr.take();
    let tail = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let mut lines: Vec<String> = Vec::new();
        if let Some(err) = stderr {
            for line in BufReader::new(err)
                .lines()
                .map_while(std::result::Result::ok)
            {
                lines.push(line);
                if lines.len() > 8 {
                    lines.remove(0);
                }
            }
        }
        lines.join("\n")
    });

    let n = anim.frames.len();
    let piped = (|| -> Result<()> {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| DocError::Decode("ffmpeg: no stdin".into()))?;
        for i in 0..n {
            let baked = bake_frame(anim, i, orientation, edit)?;
            let rgba = match format.keeps_alpha() {
                true => baked.rgba,
                // AV1 has no alpha here, so a transparent animation is
                // flattened onto white rather than onto black — the same
                // answer `save.rs` gives a JPEG.
                false => flatten_on_white(&baked),
            };
            stdin
                .write_all(&rgba)
                .map_err(|e| DocError::Decode(format!("piping a frame to ffmpeg: {e}")))?;
            if !progress((i + 1) as f32 / n as f32) {
                return Err(DocError::Cancelled);
            }
        }
        stdin.flush().ok();
        Ok(()) // stdin drops here → EOF → ffmpeg finalizes
    })();

    let status = child
        .wait()
        .map_err(|e| DocError::Decode(format!("waiting for ffmpeg: {e}")))?;
    let tail = tail.join().unwrap_or_default();
    piped?;
    if !status.success() {
        let line = tail.lines().next_back().unwrap_or("encode failed");
        return Err(DocError::Decode(format!("{}: {line}", format.label())));
    }
    Ok(())
}

/// RGBA with the alpha composited onto white, still four channels wide (the
/// pipe is `-pix_fmt rgba`; ffmpeg drops the channel, we decide what is under
/// it).
fn flatten_on_white(baked: &Baked) -> Vec<u8> {
    let mut out = Vec::with_capacity(baked.rgba.len());
    for px in baked.rgba.as_chunks::<4>().0 {
        let a = px[3] as u32;
        for c in &px[..3] {
            out.push(((*c as u32 * a + 255 * (255 - a)) / 255) as u8);
        }
        out.push(255);
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::animated::{decode_animation, AnimFrame};
    use crate::edit::{AnnotOp, Rect, Style, PALETTE};
    use crate::grade::GradeParams;
    use std::path::PathBuf;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    fn anim(n: usize, delay_us: i64) -> Animation {
        Animation {
            width: 40,
            height: 30,
            frames: (0..n)
                .map(|_| AnimFrame {
                    rgba: [120u8, 120, 120, 255].repeat(40 * 30),
                    delay_us,
                })
                .collect(),
            complete: true,
        }
    }

    #[test]
    fn the_format_follows_the_source_extension() {
        assert_eq!(AnimFormat::same_as(Path::new("a.gif")), AnimFormat::Gif);
        assert_eq!(AnimFormat::same_as(Path::new("a.PNG")), AnimFormat::Apng);
        assert_eq!(AnimFormat::same_as(Path::new("a.webp")), AnimFormat::Webp);
        assert!(matches!(
            AnimFormat::same_as(Path::new("a.avif")),
            AnimFormat::Avif { .. }
        ));
        // Anything unrecognized is a gif, which every viewer on earth reads.
        assert_eq!(AnimFormat::same_as(Path::new("noext")), AnimFormat::Gif);
        assert_eq!(AnimFormat::same_as(Path::new("a.tiff")), AnimFormat::Gif);
    }

    /// Only the AV1 path drops transparency, and it says so rather than being
    /// found out by a test that skips.
    #[test]
    fn only_avif_gives_up_alpha() {
        assert!(AnimFormat::Gif.keeps_alpha());
        assert!(AnimFormat::Apng.keeps_alpha());
        assert!(AnimFormat::Webp.keeps_alpha());
        assert!(!AnimFormat::Avif { crf: 32, speed: 6 }.keeps_alpha());
    }

    #[test]
    fn the_mean_rate_reproduces_the_duration() {
        // 10 frames of 100 ms = 10 fps exactly.
        assert_eq!(uniform_fps(&anim(10, 100_000)), (10, 1));
        // 12 frames of 1/12 s, reduced to lowest terms.
        assert_eq!(uniform_fps(&anim(12, 83_333)), (1_000_000, 83_333));
        // …and it is still 12.0 fps to five figures.
        let (n, d) = uniform_fps(&anim(12, 83_333));
        assert!((n as f64 / d as f64 - 12.0).abs() < 1e-4);
        assert!(delays_are_uniform(&anim(6, 40_000)));
    }

    #[test]
    fn a_variable_animation_is_not_uniform() {
        let mut a = anim(3, 100_000);
        a.frames[1].delay_us = 500_000;
        assert!(!delays_are_uniform(&a));
        // …and the mean rate still spans the same total duration.
        let (n, d) = uniform_fps(&a);
        let per_frame = d as f64 / n as f64 * 1e6;
        assert!((per_frame * 3.0 - a.total_us() as f64).abs() < 1.0);
    }

    /// The predicted output size has to be the size the bake actually
    /// produces, for every combination of orientation and crop — the ffmpeg
    /// paths declare `-s` before a single frame has been baked, and a
    /// disagreement there is a garbled file, not an error.
    #[test]
    fn the_predicted_size_is_the_baked_size() {
        let a = anim(2, 100_000);
        for orientation in [
            Orientation::Normal,
            Orientation::Rotate90,
            Orientation::FlipH,
            Orientation::Transverse,
        ] {
            for crop in [
                None,
                Some(Rect {
                    x0: 2.0,
                    y0: 3.0,
                    x1: 20.0,
                    y1: 18.0,
                }),
            ] {
                let edit = EditDoc {
                    crop,
                    ..Default::default()
                };
                let want = output_size(&a, orientation, &edit);
                let baked = bake_frame(&a, 0, orientation, &edit).unwrap();
                assert_eq!(
                    (baked.width, baked.height),
                    want,
                    "{orientation:?} {crop:?}"
                );
            }
        }
    }

    #[test]
    fn the_ffmpeg_arguments_say_what_they_mean() {
        let webp = ffmpeg_args(
            AnimFormat::Webp,
            100,
            80,
            (10, 1),
            false,
            Path::new("/tmp/o.webp"),
        );
        let joined = webp.join(" ");
        assert!(joined.contains("-c:v libwebp_anim"), "{joined}");
        assert!(joined.contains("-lossless 0"), "{joined}");
        assert!(joined.contains("-loop 0"), "{joined}");
        assert!(joined.contains("-pix_fmt bgra"), "{joined}");
        assert!(joined.contains("-s 100x80"), "{joined}");
        assert!(joined.contains("-framerate 10/1"), "{joined}");
        assert!(joined.ends_with("/tmp/o.webp"), "{joined}");

        // A transparent animation switches the encoder, not the container.
        let lossless = ffmpeg_args(
            AnimFormat::Webp,
            100,
            80,
            (10, 1),
            true,
            Path::new("/tmp/o.webp"),
        )
        .join(" ");
        assert!(lossless.contains("-lossless 1"), "{lossless}");
        assert!(!lossless.contains("-quality"), "{lossless}");

        let avif = ffmpeg_args(
            AnimFormat::Avif { crf: 30, speed: 6 },
            64,
            64,
            (25, 2),
            false,
            Path::new("/tmp/o.avif"),
        )
        .join(" ");
        assert!(avif.contains("-c:v libaom-av1"), "{avif}");
        assert!(avif.contains("-crf 30"), "{avif}");
        assert!(avif.contains("-cpu-used 6"), "{avif}");
        assert!(avif.contains("-f avif"), "{avif}");
        assert!(avif.contains("-loop 0"), "{avif}");
        assert!(avif.contains("-framerate 25/2"), "{avif}");
    }

    /// The bake is `save.rs`'s bake, once per frame — so the annotation is on
    /// **every** frame, at the same place, and the grade is on every frame too.
    #[test]
    fn every_frame_gets_the_same_annotation_and_grade() {
        let mut a = anim(4, 100_000);
        // Make the frames distinguishable, so "the same annotation" is a real
        // claim about four different pictures.
        for (i, f) in a.frames.iter_mut().enumerate() {
            f.rgba = [(60 + i as u8 * 20), 120, 120, 255].repeat(40 * 30);
        }
        let edit = EditDoc {
            annots: vec![AnnotOp::Rect {
                rect: Rect {
                    x0: 4.0,
                    y0: 4.0,
                    x1: 20.0,
                    y1: 16.0,
                },
                style: Style {
                    color: PALETTE[4].1,
                    width: 3.0,
                },
                angle: 0.0,
            }
            .into()],
            ..Default::default()
        };
        let mut edge: Option<[u8; 4]> = None;
        for i in 0..a.frames.len() {
            let b = bake_frame(&a, i, Orientation::Normal, &edit).unwrap();
            let at = |x: u32, y: u32| {
                let o = ((y * b.width + x) * 4) as usize;
                [b.rgba[o], b.rgba[o + 1], b.rgba[o + 2], b.rgba[o + 3]]
            };
            // On the box's top edge, identically on every frame.
            let px = at(12, 4);
            match edge {
                None => edge = Some(px),
                Some(want) => assert_eq!(px, want, "frame {i} edge"),
            }
            // …and off it, still this frame's own colour.
            assert_eq!(at(30, 25)[0], 60 + i as u8 * 20, "frame {i} background");
        }
    }

    // ── Round trips (§6 M6) ────────────────────────────────────────────────

    /// The edit every round-trip applies: a grade, a box that has to appear on
    /// every frame, and a crop.
    fn round_trip_edit() -> EditDoc {
        EditDoc {
            grade: GradeParams {
                exposure: 1.0,
                ..Default::default()
            },
            annots: vec![AnnotOp::Rect {
                rect: Rect {
                    x0: 24.0,
                    y0: 20.0,
                    x1: 96.0,
                    y1: 68.0,
                },
                style: Style {
                    color: PALETTE[0].1, // red
                    width: 6.0,
                },
                angle: 0.0,
            }
            .into()],
            crop: Some(Rect {
                x0: 10.0,
                y0: 8.0,
                x1: 130.0,
                y1: 100.0,
            }),
            ..Default::default()
        }
    }

    /// Decode whatever came out and hand back (size, per-frame RGBA, delays).
    fn read_back(path: &Path) -> Animation {
        decode_animation(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    fn probe(a: &Animation, i: usize, x: u32, y: u32) -> [u8; 4] {
        let f = &a.frames[i];
        let o = ((y * a.width + x) * 4) as usize;
        [f.rgba[o], f.rgba[o + 1], f.rgba[o + 2], f.rgba[o + 3]]
    }

    /// §6 M6's headline test, for the two in-process encoders: frame count,
    /// delays, dimensions, the annotation on the first/middle/last frame, and
    /// the grade.
    #[test]
    fn gif_and_apng_round_trip_a_whole_edit() {
        let dir = tempfile::tempdir().unwrap();
        let source = read_back(&fixture("f-anim-10f.gif"));
        assert_eq!(source.frames.len(), 10);
        let edit = round_trip_edit();

        for (format, name) in [(AnimFormat::Gif, "out.gif"), (AnimFormat::Apng, "out.png")] {
            let dest = dir.path().join(name);
            let mut seen = Vec::new();
            let bytes = save_animation(
                &dest,
                format,
                &source,
                Orientation::Normal,
                &edit,
                &mut |f| {
                    seen.push(f);
                    true
                },
            )
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(bytes > 0, "{name} is empty");
            // The progress callback ran once per frame and finished at 1.
            assert_eq!(seen.len(), 10, "{name} progress steps");
            assert!((seen[9] - 1.0).abs() < 1e-6, "{name} progress end");

            let out = read_back(&dest);
            assert_eq!(out.frames.len(), 10, "{name} frame count");
            // The crop is 120×92.
            assert_eq!((out.width, out.height), (120, 92), "{name} size");
            // Delays within ±10 % of the source's, frame by frame.
            for (i, (a, b)) in source.frames.iter().zip(&out.frames).enumerate() {
                let drift = (b.delay_us - a.delay_us).abs() as f64 / a.delay_us as f64;
                assert!(
                    drift <= 0.10,
                    "{name} frame {i}: {} vs {}",
                    b.delay_us,
                    a.delay_us
                );
            }
            // The box's top edge is red on the first, middle and last frame.
            // In crop space the annotation's (24, 20) is at (14, 12).
            for i in [0usize, 5, 9] {
                let px = probe(&out, i, 60, 12);
                assert!(
                    px[0] > 170 && px[1] < 110,
                    "{name} frame {i}: annotation missing, got {px:?}"
                );
            }
            // No temp file left behind.
            let leftovers: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
                .collect();
            assert!(leftovers.is_empty(), "{name} left a temp file");
        }
    }

    /// An **annotation-only** edit — no grade, no crop — bakes into a real
    /// file, on every frame, in every format that does not need ffmpeg.
    ///
    /// The M6 round trips above all carry a grade *and* a crop *and* an
    /// annotation, which is exactly why a bug that dropped the whole document
    /// on the way to the encoder was invisible to them: the orchestrator's
    /// repro was an arrow and nothing else. This is that case, pinned.
    #[test]
    fn an_annotation_alone_reaches_every_frame_of_a_real_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = read_back(&fixture("f-anim-10f.gif"));
        let edit = EditDoc {
            annots: vec![AnnotOp::Rect {
                rect: Rect {
                    x0: 30.0,
                    y0: 24.0,
                    x1: 130.0,
                    y1: 96.0,
                },
                style: Style {
                    color: PALETTE[0].1, // red
                    width: 7.0,
                },
                angle: 0.0,
            }
            .into()],
            ..Default::default()
        };
        // The premise: this is a document with nothing else in it.
        assert!(edit.grade.is_identity());
        assert!(edit.crop.is_none());
        assert!(
            !edit.is_clean(),
            "an annotation alone is not a clean document"
        );

        for (format, name) in [(AnimFormat::Gif, "a.gif"), (AnimFormat::Apng, "a.png")] {
            let dest = dir.path().join(name);
            let bytes = save_animation(
                &dest,
                format,
                &source,
                Orientation::Normal,
                &edit,
                &mut |_| true,
            )
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(bytes > 0, "{name} is empty");

            let out = read_back(&dest);
            assert_eq!(out.frames.len(), 10, "{name} frame count");
            // Uncropped, so the box sits where it was drawn.
            assert_eq!((out.width, out.height), (160, 120), "{name} size");
            for i in [0usize, 5, 9] {
                let px = probe(&out, i, 80, 24);
                assert!(
                    px[0] > 170 && px[1] < 110,
                    "{name} frame {i}: the annotation is missing, got {px:?}"
                );
                // …and away from the box the source still shows through
                // unaltered, because nothing else was asked for.
                assert_eq!(
                    probe(&out, i, 5, 5),
                    probe(&source, i, 5, 5),
                    "{name} frame {i}: an annotation-only edit changed the picture"
                );
            }
        }
    }

    /// The grade is in the file, not only in the preview: a `testsrc` frame
    /// lifted a stop is measurably brighter than the same frame unlifted.
    #[test]
    fn the_grade_reaches_every_frame_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = read_back(&fixture("g-anim-8f.png"));
        let plain = dir.path().join("plain.png");
        let lifted = dir.path().join("lifted.png");
        save_animation(
            &plain,
            AnimFormat::Apng,
            &source,
            Orientation::Normal,
            &EditDoc::default(),
            &mut |_| true,
        )
        .unwrap();
        save_animation(
            &lifted,
            AnimFormat::Apng,
            &source,
            Orientation::Normal,
            &EditDoc {
                grade: GradeParams {
                    exposure: 1.0,
                    ..Default::default()
                },
                ..Default::default()
            },
            &mut |_| true,
        )
        .unwrap();

        let a = read_back(&plain);
        let b = read_back(&lifted);
        assert_eq!(a.frames.len(), b.frames.len());
        for i in 0..a.frames.len() {
            let mean = |anim: &Animation, i: usize| -> f64 {
                anim.frames[i]
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|p| p[0] as f64)
                    .sum::<f64>()
                    / (anim.width * anim.height) as f64
            };
            assert!(
                // The fixture is a `testsrc` pattern whose saturated primaries
                // are already near clipping, so a stop of exposure moves the
                // mean by single figures rather than by the 144 → 197 a flat
                // mid-grey gives (M4's number).
                mean(&b, i) > mean(&a, i) + 4.0,
                "frame {i}: {} vs {}",
                mean(&b, i),
                mean(&a, i)
            );
        }
    }

    /// §6 M6: transparency survives the encoders that support it. APNG keeps
    /// 8-bit alpha; GIF keeps one transparent index, which is all GIF has.
    #[test]
    fn transparency_survives_gif_and_apng() {
        let dir = tempfile::tempdir().unwrap();
        let source = read_back(&fixture("p-anim-alpha-6f.png"));
        assert_eq!(source.frames.len(), 6);
        // The fixture's left third is fully transparent.
        assert_eq!(probe(&source, 0, 5, 40)[3], 0, "fixture is not transparent");

        for (format, name) in [(AnimFormat::Apng, "t.png"), (AnimFormat::Gif, "t.gif")] {
            let dest = dir.path().join(name);
            save_animation(
                &dest,
                format,
                &source,
                Orientation::Normal,
                &EditDoc::default(),
                &mut |_| true,
            )
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            let out = read_back(&dest);
            assert_eq!(out.frames.len(), 6, "{name}");
            for i in [0usize, 3, 5] {
                assert_eq!(probe(&out, i, 5, 40)[3], 0, "{name} frame {i} lost alpha");
                // …and the opaque part is still opaque.
                assert_eq!(
                    probe(&out, i, 80, 40)[3],
                    255,
                    "{name} frame {i} went clear"
                );
            }
        }
    }

    /// GIF's loop count has to be infinite (§6 M6), which is a `NETSCAPE2.0`
    /// application extension with a zero loop count. Read out of the bytes,
    /// because no decoder in this tree reports it.
    #[test]
    fn a_saved_gif_loops_forever() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("loop.gif");
        save_animation(
            &dest,
            AnimFormat::Gif,
            &anim(3, 100_000),
            Orientation::Normal,
            &EditDoc::default(),
            &mut |_| true,
        )
        .unwrap();
        let bytes = std::fs::read(&dest).unwrap();
        let at = bytes
            .windows(11)
            .position(|w| w == b"NETSCAPE2.0")
            .expect("no NETSCAPE loop extension");
        // …followed by a 3-byte sub-block: 0x01, then the little-endian count.
        assert_eq!(&bytes[at + 11..at + 15], &[3, 1, 0, 0], "loop count not 0");
    }

    /// APNG's `acTL` carries the frame count and `num_plays`; 0 is forever.
    #[test]
    fn a_saved_apng_declares_its_frames_and_loops_forever() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("loop.png");
        save_animation(
            &dest,
            AnimFormat::Apng,
            &anim(5, 120_000),
            Orientation::Normal,
            &EditDoc::default(),
            &mut |_| true,
        )
        .unwrap();
        let bytes = std::fs::read(&dest).unwrap();
        let at = bytes
            .windows(4)
            .position(|w| w == b"acTL")
            .expect("no acTL chunk — this is not an APNG");
        let frames =
            u32::from_be_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]]);
        let plays =
            u32::from_be_bytes([bytes[at + 8], bytes[at + 9], bytes[at + 10], bytes[at + 11]]);
        assert_eq!(frames, 5);
        assert_eq!(plays, 0, "num_plays is not infinite");
    }

    // ── The two ffmpeg round trips ─────────────────────────────────────────

    fn have_ffmpeg() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Animated WebP, out through `libwebp_anim` and back in through the
    /// `image` crate — which is the only pair that works on this machine, and
    /// is precisely §7 risk 7 pinned down.
    #[test]
    fn animated_webp_round_trips() {
        if !have_ffmpeg() {
            eprintln!("SKIPPING animated_webp_round_trips: no ffmpeg on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = read_back(&fixture("h-anim-12f.webp"));
        assert_eq!(source.frames.len(), 12);
        let dest = dir.path().join("out.webp");
        save_animation(
            &dest,
            AnimFormat::Webp,
            &source,
            Orientation::Normal,
            &round_trip_edit(),
            &mut |_| true,
        )
        .expect("webp save");

        let out = read_back(&dest);
        assert_eq!(out.frames.len(), 12, "frame count");
        assert_eq!((out.width, out.height), (120, 92), "size");
        // A uniform source keeps its delays exactly.
        for (i, f) in out.frames.iter().enumerate() {
            let want = source.frames[i].delay_us;
            let drift = (f.delay_us - want).abs() as f64 / want as f64;
            assert!(drift <= 0.10, "frame {i}: {} vs {want}", f.delay_us);
        }
        for i in [0usize, 6, 11] {
            let px = probe(&out, i, 60, 12);
            assert!(px[0] > 170 && px[1] < 110, "frame {i}: {px:?}");
        }
    }

    /// Transparency through the WebP encoder — the `bgra` pixel format is the
    /// whole reason this holds.
    #[test]
    fn animated_webp_keeps_transparency() {
        if !have_ffmpeg() {
            eprintln!("SKIPPING animated_webp_keeps_transparency: no ffmpeg on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = read_back(&fixture("p-anim-alpha-6f.png"));
        // …which is what makes the encoder pick its lossless mode.
        assert!(has_transparency(&source));
        let dest = dir.path().join("alpha.webp");
        save_animation(
            &dest,
            AnimFormat::Webp,
            &source,
            Orientation::Normal,
            &EditDoc::default(),
            &mut |_| true,
        )
        .expect("webp save");
        let out = read_back(&dest);
        assert_eq!(out.frames.len(), 6);
        for i in [0usize, 3, 5] {
            assert!(probe(&out, i, 5, 40)[3] < 32, "frame {i} lost alpha");
            assert_eq!(probe(&out, i, 80, 40)[3], 255, "frame {i} went clear");
        }
    }

    /// Animated AVIF, out through libaom and back in through ffmpeg's
    /// most-frames stream picker (`animated.rs`). Transparency is **not**
    /// asserted: libaom has no alpha pixel format here and the module says so.
    #[test]
    fn animated_avif_round_trips() {
        if !have_ffmpeg() {
            eprintln!("SKIPPING animated_avif_round_trips: no ffmpeg on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = read_back(&fixture("i-anim-6f.avif"));
        assert_eq!(source.frames.len(), 6);
        let dest = dir.path().join("out.avif");
        save_animation(
            &dest,
            AnimFormat::Avif { crf: 32, speed: 8 },
            &source,
            Orientation::Normal,
            &round_trip_edit(),
            &mut |_| true,
        )
        .expect("avif save");

        let out = read_back(&dest);
        assert_eq!(out.frames.len(), 6, "frame count");
        assert_eq!((out.width, out.height), (120, 92), "size");
        for (i, f) in out.frames.iter().enumerate() {
            let want = source.frames[i].delay_us;
            let drift = (f.delay_us - want).abs() as f64 / want as f64;
            assert!(drift <= 0.10, "frame {i}: {} vs {want}", f.delay_us);
        }
        // The annotation is lossy-coded here, so the threshold is a colour
        // judgement rather than an exact palette entry.
        for i in [0usize, 3, 5] {
            let px = probe(&out, i, 60, 12);
            assert!(
                px[0] > 140 && px[0] > px[1] + 60,
                "frame {i}: annotation missing, got {px:?}"
            );
        }
    }

    /// The one documented loss (§6 M6 asks for it to be recorded, not hidden):
    /// an avif comes back opaque, composited onto white rather than onto black.
    #[test]
    fn animated_avif_flattens_transparency_onto_white() {
        if !have_ffmpeg() {
            eprintln!("SKIPPING animated_avif_flattens_transparency_onto_white: no ffmpeg");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = read_back(&fixture("p-anim-alpha-6f.png"));
        let dest = dir.path().join("alpha.avif");
        save_animation(
            &dest,
            AnimFormat::Avif { crf: 20, speed: 8 },
            &source,
            Orientation::Normal,
            &EditDoc::default(),
            &mut |_| true,
        )
        .expect("avif save");
        let out = read_back(&dest);
        let px = probe(&out, 2, 5, 40);
        assert_eq!(
            px[3], 255,
            "avif came back with alpha after all — update the docs"
        );
        assert!(
            px[0] > 220 && px[1] > 220 && px[2] > 220,
            "not white: {px:?}"
        );
    }
}
