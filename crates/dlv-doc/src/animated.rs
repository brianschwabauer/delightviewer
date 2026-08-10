//! Animated stills (§4.2, §6 M2): gif / apng / animated webp / avif sequence
//! decoded to RGBA frames with per-frame delays, looping forever, with **no
//! transport UI** (§1). A viewer never scrubs one of these; it just watches it.
//!
//! Two decoders, because one is not enough on this machine (§7 risk 7 —
//! "ffmpeg animated-format handling varies by build", confirmed by the M2
//! fixture zoo):
//!
//! - **ffmpeg** (`dv_media::ffmpeg`) for gif, apng and AVIF sequences. The
//!   AVIF case needs care: an `ftypavis` file carries *two* video streams — a
//!   one-frame cover image and the real sequence — and ffmpeg's "best" stream
//!   picker chooses the cover, which would render a still. We pick the stream
//!   with the most frames instead.
//! - **the `image` crate** for animated WebP, because ffmpeg 8.1's webp
//!   decoder is still-image-only here: it fails the whole file with
//!   "image data not found" rather than returning frame one. `image` 0.25
//!   decodes animated WebP natively and hands back the frame delays with it.
//!
//! Frames are held in memory up to [`FRAME_BUDGET_BYTES`]; an animation bigger
//! than that is truncated (and says so through [`Animation::complete`]), which
//! the app loops over. Nothing that fits on a screen comes close: 256 MB is
//! about 1,000 frames of 1080p RGBA.

use std::path::Path;

use crate::classify::{sniff, Family};
use crate::{DocError, Result};

/// How much decoded RGBA an animation may hold (§4.2). Beyond it the decode
/// stops and the frames already in hand are looped.
pub const FRAME_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// Delay used when a container gives us nothing usable — the de facto browser
/// default for a zero-delay GIF frame.
const DEFAULT_DELAY_US: i64 = 100_000;

/// One decoded frame of an animation.
pub struct AnimFrame {
    /// RGBA8, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
    /// How long this frame is shown, in microseconds. Always > 0.
    pub delay_us: i64,
}

/// A decoded animated still: every frame, in order, looping forever.
pub struct Animation {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<AnimFrame>,
    /// False when [`FRAME_BUDGET_BYTES`] cut the decode short — the app loops
    /// what it has rather than showing nothing.
    pub complete: bool,
}

impl Animation {
    pub fn total_us(&self) -> i64 {
        self.frames.iter().map(|f| f.delay_us).sum()
    }

    /// Which frame is showing `t_us` into the loop.
    pub fn frame_at(&self, t_us: i64) -> usize {
        let total = self.total_us();
        if self.frames.is_empty() || total <= 0 {
            return 0;
        }
        let mut t = t_us.rem_euclid(total);
        for (i, f) in self.frames.iter().enumerate() {
            if t < f.delay_us {
                return i;
            }
            t -= f.delay_us;
        }
        self.frames.len() - 1
    }
}

/// Decode `path` as an animated still. The routing follows the file's magic,
/// not its extension — same rule as [`crate::classify`].
pub fn decode_animation(path: &Path) -> Result<Animation> {
    let head = {
        use std::io::Read;
        let mut f = std::fs::File::open(path)?;
        let mut buf = [0u8; 512];
        let n = f.read(&mut buf)?;
        buf[..n].to_vec()
    };
    match sniff(&head, path) {
        Family::Webp => decode_with_image(path),
        _ => decode_with_ffmpeg(path),
    }
}

/// The `image`-crate path (animated WebP). `image` hands back frames already
/// composited against their disposal method, plus each frame's delay.
fn decode_with_image(path: &Path) -> Result<Animation> {
    use image::AnimationDecoder;

    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let decoder = image::codecs::webp::WebPDecoder::new(file)?;
    let mut width = 0;
    let mut height = 0;
    let mut frames = Vec::new();
    let mut bytes = 0usize;
    let mut complete = true;
    for frame in decoder.into_frames() {
        let frame = frame?;
        let (num, den) = frame.delay().numer_denom_ms();
        let delay_us = ((num as i64) * 1000) / (den.max(1) as i64);
        let buf = frame.into_buffer();
        width = buf.width();
        height = buf.height();
        let rgba = buf.into_raw();
        bytes += rgba.len();
        frames.push(AnimFrame {
            rgba,
            delay_us: delay_us.max(1),
        });
        if bytes >= FRAME_BUDGET_BYTES {
            complete = false;
            break;
        }
    }
    finish(path, width, height, frames, complete)
}

/// The ffmpeg path (gif, apng, AVIF sequence). Delays come from the frame
/// timestamps, which is the only place a per-frame duration survives the
/// demuxer for every one of these formats.
fn decode_with_ffmpeg(path: &Path) -> Result<Animation> {
    use dv_media::ffmpeg;
    use ffmpeg::software::scaling::{Context as Scaler, Flags as ScaleFlags};
    use ffmpeg::util::frame::video::Video as VideoFrame;

    let mut ictx = ffmpeg::format::input(&path).map_err(media)?;
    let index = animation_stream(&ictx)
        .ok_or_else(|| DocError::Unsupported(path.display().to_string()))?;
    let stream = ictx
        .stream(index)
        .ok_or_else(|| DocError::Unsupported(path.display().to_string()))?;
    let tb = stream.time_base();
    let tb_us = tb.numerator() as f64 * 1e6 / tb.denominator().max(1) as f64;
    let ctx = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
        .map_err(media)?;
    let mut decoder = ctx.decoder().video().map_err(media)?;
    let nominal_us = decoder
        .frame_rate()
        .map(|r| r.numerator() as f64 / r.denominator().max(1) as f64)
        .filter(|f| *f > 0.0)
        .map(|fps| (1e6 / fps) as i64)
        .unwrap_or(DEFAULT_DELAY_US);

    let mut scaler: Option<Scaler> = None;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut frames: Vec<AnimFrame> = Vec::new();
    // Presentation timestamps, in µs, parallel to `frames` — turned into
    // delays once the whole animation is in (a delay is a *difference*).
    let mut pts_us: Vec<i64> = Vec::new();
    let mut bytes = 0usize;
    let mut complete = true;

    let take = |decoder: &mut ffmpeg::decoder::Video,
                    scaler: &mut Option<Scaler>,
                    frames: &mut Vec<AnimFrame>,
                    pts_us: &mut Vec<i64>,
                    bytes: &mut usize,
                    width: &mut u32,
                    height: &mut u32|
     -> Result<bool> {
        let mut decoded = VideoFrame::empty();
        while decoder.receive_frame(&mut decoded).is_ok() {
            let (w, h) = (decoded.width().max(1), decoded.height().max(1));
            let scaler = match scaler {
                Some(s) => s,
                None => {
                    *width = w;
                    *height = h;
                    *scaler = Some(
                        Scaler::get(
                            decoded.format(),
                            w,
                            h,
                            ffmpeg::format::Pixel::RGBA,
                            w,
                            h,
                            ScaleFlags::BILINEAR,
                        )
                        .map_err(media)?,
                    );
                    scaler.as_mut().ok_or_else(|| decode("scaler"))?
                }
            };
            let mut rgba = VideoFrame::empty();
            scaler.run(&decoded, &mut rgba).map_err(media)?;
            let out = pack_rgba(&rgba, *width, *height);
            *bytes += out.len();
            pts_us.push(
                decoded
                    .pts()
                    .or_else(|| decoded.timestamp())
                    .map(|p| (p as f64 * tb_us) as i64)
                    .unwrap_or(i64::MIN),
            );
            frames.push(AnimFrame {
                rgba: out,
                delay_us: nominal_us.max(1),
            });
            if *bytes >= FRAME_BUDGET_BYTES {
                return Ok(false);
            }
        }
        Ok(true)
    };

    'packets: for (stream, packet) in ictx.packets() {
        if stream.index() != index {
            continue;
        }
        decoder.send_packet(&packet).map_err(media)?;
        if !take(
            &mut decoder,
            &mut scaler,
            &mut frames,
            &mut pts_us,
            &mut bytes,
            &mut width,
            &mut height,
        )? {
            complete = false;
            break 'packets;
        }
    }
    if complete {
        decoder.send_eof().map_err(media)?;
        if !take(
            &mut decoder,
            &mut scaler,
            &mut frames,
            &mut pts_us,
            &mut bytes,
            &mut width,
            &mut height,
        )? {
            complete = false;
        }
    }

    apply_pts_delays(&mut frames, &pts_us, nominal_us);
    finish(path, width, height, frames, complete)
}

/// The stream an animation actually lives in: the video stream with the most
/// frames. An AVIF sequence has a one-frame cover image alongside the real
/// thing, and `streams().best()` picks the cover.
fn animation_stream(ictx: &dv_media::ffmpeg::format::context::Input) -> Option<usize> {
    use dv_media::ffmpeg::media::Type;
    let mut best: Option<(usize, i64)> = None;
    for stream in ictx.streams() {
        if stream.parameters().medium() != Type::Video {
            continue;
        }
        let frames = stream.frames();
        let better = match best {
            Some((_, n)) => frames > n,
            None => true,
        };
        if better {
            best = Some((stream.index(), frames));
        }
    }
    best.map(|(i, _)| i)
}

/// Turn presentation timestamps into per-frame delays. A frame's delay is the
/// gap to the next frame; the last one reuses the previous gap (there is no
/// "next" to measure against, and every one of these formats loops).
fn apply_pts_delays(frames: &mut [AnimFrame], pts_us: &[i64], nominal_us: i64) {
    if frames.len() < 2 {
        return;
    }
    let mut last_good = nominal_us.max(1);
    for (i, frame) in frames.iter_mut().enumerate() {
        let delay = match (pts_us.get(i), pts_us.get(i + 1)) {
            (Some(&a), Some(&b)) if a != i64::MIN && b != i64::MIN && b > a => b - a,
            _ => last_good,
        };
        last_good = delay.max(1);
        frame.delay_us = last_good;
    }
}

/// Copy a scaled RGBA frame out of ffmpeg's padded rows into a tight buffer.
///
/// In row bands when the whole source is demonstrably in bounds
/// (`crate::par`): a row's copy depends on nothing but its own index, so this is
/// the pass's shape exactly, and a 1080p sequence is 8 MB of memcpy per frame
/// against a memory bus that has more than one channel. Below `par`'s own size
/// threshold — which most gifs are — it stays on this thread and costs nothing.
///
/// The unchecked case keeps the old row-at-a-time walk. Its out-of-bounds branch
/// resizes the *whole* buffer, which is not something a band can do, and a
/// truncated frame is not the case to be clever about.
fn pack_rgba(frame: &dv_media::ffmpeg::util::frame::video::Video, w: u32, h: u32) -> Vec<u8> {
    let stride = frame.stride(0);
    let row = w as usize * 4;
    let h = h as usize;
    let data = frame.data(0);
    let whole = h > 0 && row > 0 && (h - 1).saturating_mul(stride) + row <= data.len();
    if whole {
        let mut out = vec![0u8; row * h];
        crate::par::for_bands(&mut out, row, w as usize * h, |first, band| {
            for (i, dst) in band.chunks_mut(row).enumerate() {
                let start = (first + i) * stride;
                dst.copy_from_slice(&data[start..start + row]);
            }
        });
        return out;
    }
    let mut out = Vec::with_capacity(row * h);
    for y in 0..h {
        let start = y * stride;
        match data.get(start..start + row) {
            Some(s) => out.extend_from_slice(s),
            None => out.resize(row * h, 0),
        }
    }
    out
}

fn finish(
    path: &Path,
    width: u32,
    height: u32,
    frames: Vec<AnimFrame>,
    complete: bool,
) -> Result<Animation> {
    if frames.is_empty() || width == 0 || height == 0 {
        return Err(DocError::Decode(format!(
            "{}: no animation frames",
            path.display()
        )));
    }
    if !complete {
        log::warn!(
            "{}: animation truncated at {} frames ({} MB budget)",
            path.display(),
            frames.len(),
            FRAME_BUDGET_BYTES / (1024 * 1024)
        );
    }
    Ok(Animation {
        width,
        height,
        frames,
        complete,
    })
}

fn media(e: dv_media::ffmpeg::Error) -> DocError {
    DocError::Decode(e.to_string())
}

fn decode(what: &str) -> DocError {
    DocError::Decode(what.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    /// The fixture zoo (§8): every animated format the viewer claims to open,
    /// decoded, with the frame count ffmpeg's CLI generated it with. This is
    /// the §7 risk-7 check — it is why the WebP fixture goes through `image`
    /// and the AVIF one picks its stream by frame count.
    #[test]
    fn every_animated_fixture_decodes_all_its_frames() {
        for (name, want) in [
            ("f-anim-10f.gif", 10),
            ("g-anim-8f.png", 8),
            ("h-anim-12f.webp", 12),
            ("i-anim-6f.avif", 6),
        ] {
            let anim = decode_animation(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(anim.frames.len(), want, "{name} frame count");
            assert!(anim.complete, "{name} should fit the budget");
            assert_eq!(anim.width, 160, "{name} width");
            assert_eq!(anim.height, 120, "{name} height");
            for (i, f) in anim.frames.iter().enumerate() {
                assert_eq!(
                    f.rgba.len(),
                    (anim.width * anim.height * 4) as usize,
                    "{name} frame {i} size"
                );
                assert!(f.delay_us > 0, "{name} frame {i} delay");
            }
        }
    }

    /// M10's animated JPEG XL, which goes down the same ffmpeg path the gif
    /// and the apng take — `libjxl_anim` is in this build and the `jpegxl_anim`
    /// demuxer hands the frames over one at a time like any other sequence.
    /// The fixture is `f-anim-10f.gif` re-encoded by `cjxl`, so the frame count
    /// and the picture are the gif's and the only new thing is the container.
    #[test]
    fn an_animated_jxl_decodes_all_its_frames() {
        let anim = decode_animation(&fixture("x-anim-10f.jxl")).expect("animated jxl");
        assert_eq!(anim.frames.len(), 10);
        assert!(anim.complete);
        assert_eq!((anim.width, anim.height), (160, 120));
        assert_ne!(anim.frames[0].rgba, anim.frames[5].rgba, "it is walking");
        for f in &anim.frames {
            assert_eq!(f.rgba.len(), (anim.width * anim.height * 4) as usize);
            assert!(f.delay_us > 0);
        }
    }

    /// M6's transparent pair (§6 M6): both decode with their alpha intact,
    /// which is what makes them usable as the bake's transparency fixtures.
    #[test]
    fn the_transparent_fixtures_decode_with_their_alpha() {
        for (name, want) in [("p-anim-alpha-6f.png", 6), ("p-anim-alpha-6f.gif", 6)] {
            let anim = decode_animation(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(anim.frames.len(), want, "{name} frame count");
            assert_eq!((anim.width, anim.height), (100, 80), "{name} size");
            for (i, f) in anim.frames.iter().enumerate() {
                // The left third is transparent, the right two thirds are not.
                let at = |x: u32, y: u32| f.rgba[((y * anim.width + x) * 4 + 3) as usize];
                assert_eq!(at(5, 40), 0, "{name} frame {i} lost its transparency");
                assert_eq!(at(80, 40), 255, "{name} frame {i} went clear");
            }
        }
    }

    /// Delays must add up to something like the source duration — all four
    /// fixtures are one second long.
    #[test]
    fn frame_delays_sum_to_about_a_second() {
        for name in [
            "f-anim-10f.gif",
            "g-anim-8f.png",
            "h-anim-12f.webp",
            "i-anim-6f.avif",
        ] {
            let anim = decode_animation(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            let total = anim.total_us();
            assert!(
                (900_000..=1_100_000).contains(&total),
                "{name}: total {total}us"
            );
        }
    }

    /// Successive frames of `testsrc` differ — proof the decoder is walking
    /// the animation and not handing back frame one N times.
    #[test]
    fn successive_frames_differ() {
        let anim = decode_animation(&fixture("f-anim-10f.gif")).expect("gif");
        assert_ne!(anim.frames[0].rgba, anim.frames[5].rgba);
    }

    #[test]
    fn frame_at_walks_the_delay_table() {
        let anim = Animation {
            width: 1,
            height: 1,
            frames: vec![
                AnimFrame {
                    rgba: vec![0; 4],
                    delay_us: 100,
                },
                AnimFrame {
                    rgba: vec![0; 4],
                    delay_us: 200,
                },
            ],
            complete: true,
        };
        assert_eq!(anim.frame_at(0), 0);
        assert_eq!(anim.frame_at(99), 0);
        assert_eq!(anim.frame_at(100), 1);
        assert_eq!(anim.frame_at(299), 1);
        // …and it loops.
        assert_eq!(anim.frame_at(300), 0);
        assert_eq!(anim.frame_at(-1), 1);
    }
}
