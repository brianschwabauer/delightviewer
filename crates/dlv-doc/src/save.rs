//! The CPU bake (§2.6, §4.5): decoded RGBA in, a finished file out.
//!
//! Nothing here touches the GPU. §2.6 settled that annotations *render*
//! through egui's painter — crisp at any zoom, in view space — but that saves
//! are baked on the CPU: a GPU readback would make the saved file depend on
//! the window size, the surface format and the driver, and would make this
//! whole path untestable headless. Instead the same [`EditDoc`] is rasterized
//! a second time, at source resolution, by tiny-skia (which arrives with resvg
//! — §2.4 — so this costs no new dependency).
//!
//! **The order is the whole specification:**
//! 1. **Grade**, in source order (`grade.rs` — the CPU port of the frame
//!    shader's WGSL, pinned to it by a tolerance test), and with it a still's
//!    **finish**: pop, then the vignette. The vignette is measured against the
//!    crop, mapped back into source pixels, so it frames what step 4 keeps —
//!    and it comes before the annotations so they are never darkened by it.
//!    A developed RAW is graded from its camera data ([`Source::Raw`]), never
//!    from the neutral develop beside it: the RAW front end is a different
//!    computation from the sRGB one, and it is the one on screen.
//! 2. **Orientation**, baked into the pixels: the file's own EXIF tag with the
//!    edit's rotation and flips composed onto it (§6 M15). This is the one
//!    place the viewer rotates a buffer (§4.2 reports orientation everywhere
//!    else) — the saved file must look like what was on screen, and the tag is
//!    not carried over, so the pixels have to carry it instead. A JPEG saved
//!    with its source's EXIF ([`save_cancellable_with_exif`]) says
//!    Orientation 1, for the same reason.
//!    A **straighten** (`EditDoc::straighten`) comes right after it: the
//!    picture turned about its center and resampled — Catmull-Rom, straight
//!    alpha weighted — directly into the rectangle step 4 keeps, the crop or
//!    the straightened frame, in one pass. Steps 3 and 4 then happen as one:
//!    the annotations are drawn into that rectangle with its origin taken
//!    off, which is the same picture as drawing and then cropping. Level,
//!    the step is skipped outright and the bake is byte for byte what it was
//!    before the straighten existed. Its vignette is measured against the
//!    turned crop (`grade::Frame::straightened`). The **keystones**
//!    (`EditDoc::keystone_v`/`_h`) ride in the same step: with either off
//!    zero the turn becomes a homography (`edit::homography`), resampled the
//!    same way with a perspective divide per pixel, and with both at zero the
//!    step is the turn's exactly.
//! 3. **Annotations**, in display-oriented source pixels (`edit.rs`), in the
//!    order they were drawn.
//! 4. **Crop**, last, so annotations can be trimmed by it exactly as the
//!    preview shows them being trimmed.
//! 5. **Encode** — png/jpeg through the `image` crate, avif through the ffmpeg
//!    CLI (`-still-picture`), which is what §4.5 asks for and what avoids a
//!    libavif dependency.

use std::path::{Path, PathBuf};

use resvg::tiny_skia;

use crate::edit::{AnnotOp, EditDoc, Point, Rect};
pub use crate::grade::Source;
use crate::still::Orientation;
use crate::{DocError, Result};

/// What to encode as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    /// libjpeg quality, 1–100.
    Jpeg(u8),
    /// "Optimized avif" (§4.5) through the ffmpeg CLI: libaom-av1 at `crf`,
    /// `-cpu-used speed`, `-still-picture`.
    Avif {
        crf: u8,
        speed: u8,
    },
}

/// The export default (§6 M4): quality 90 is the point past which a JPEG
/// mostly grows without looking better.
pub const JPEG_DEFAULT_QUALITY: u8 = 90;
/// crf 35 / cpu-used 4 is the small-but-clean corner of libaom's curve for a
/// single still; measured on the fixtures it is ~9× smaller than the PNG.
pub const AVIF_DEFAULT_CRF: u8 = 35;
pub const AVIF_DEFAULT_SPEED: u8 = 4;

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jpeg(_) => "jpg",
            Format::Avif { .. } => "avif",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jpeg(_) => "jpeg",
            Format::Avif { .. } => "avif",
        }
    }

    /// The format that keeps `source`'s own file type — what `s` and `S` use
    /// (§4.5: "same format as source"). Anything the viewer cannot *write*
    /// (webp, gif, tiff…) saves as PNG, which is the lossless answer.
    ///
    /// A camera RAW is the exception: nothing can write one, and what is
    /// saved from it is a photograph, eighteen megapixels or more of it,
    /// which as a PNG is fifty megabytes nobody asked for. It saves as the
    /// JPEG the camera would have written beside it.
    pub fn same_as(source: &Path) -> Format {
        if crate::raw::is_raw_extension(source) {
            return Format::Jpeg(JPEG_DEFAULT_QUALITY);
        }
        match source
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("jpg") | Some("jpeg") | Some("jpe") => Format::Jpeg(JPEG_DEFAULT_QUALITY),
            Some("avif") => Format::Avif {
                crf: AVIF_DEFAULT_CRF,
                speed: AVIF_DEFAULT_SPEED,
            },
            _ => Format::Png,
        }
    }
}

/// The finished pixels: display-oriented, graded, annotated, cropped.
#[derive(Clone)]
pub struct Baked {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Steps 1–4. `width`/`height`/`rgba` are the decoder's output, in **source**
/// order; `orientation` is what the *file* asked for — the edit's own rotation
/// rides in `edit.orient` and is composed onto it in step 2.
pub fn bake(
    width: u32,
    height: u32,
    rgba: &[u8],
    orientation: Orientation,
    edit: &EditDoc,
) -> Result<Baked> {
    bake_source(width, height, Source::Srgb(rgba), orientation, edit)
}

/// [`bake`] from either kind of source. A [`Source::Raw`] must be the size
/// it is said to be: it is the same picture as the still beside it, and a
/// crop or an annotation placed on the one lands on the other.
pub fn bake_source(
    width: u32,
    height: u32,
    source: Source<'_>,
    orientation: Orientation,
    edit: &EditDoc,
) -> Result<Baked> {
    let pixels = width as usize * height as usize;
    match source {
        Source::Srgb(rgba) if rgba.len() < pixels * 4 => {
            return Err(DocError::Decode("bake: short pixel buffer".into()));
        }
        Source::Raw(raw)
            if (raw.width, raw.height) != (width, height) || raw.cam.len() < pixels * 4 =>
        {
            return Err(DocError::Decode(
                "bake: the RAW is not the size of the picture".into(),
            ));
        }
        _ => {}
    }
    // The file's own tag with the **user's** rotation and flips on top of it
    // (§6 M15). One transform, composed here and nowhere else, so a rotate
    // cannot cost a second pass over a 60-megapixel buffer and cannot
    // disagree with the drawn quad, which composes the same two the same way.
    let orientation = orientation.then(edit.orient);

    // 1. Grade and finish, in source order. The grade is per-pixel, so the
    // order is free for it; the vignette is positional, and it is measured
    // against the crop carried back into source pixels so that it falls off
    // toward the corners of the frame being saved. It belongs here rather
    // than after step 4 because the annotations go on top of it: a vignette
    // is a property of the photograph, not of the arrow drawn on it.
    let frame =
        crate::grade::Frame::corrected(width, height, orientation, edit.crop, edit.geometry());
    let pixels = crate::grade::grade_still(source, width, height, &edit.grade, &edit.finish, frame);

    // 2. Orientation into the pixels.
    let (w, h, pixels) = orient(width, height, &pixels, orientation);

    // 2½. The straighten, resampled straight into the rectangle being kept —
    // the crop, or the frame — so the turn and the crop are one pass and the
    // full turned grid is never made. Annotations go on after it, moved by
    // the rectangle's origin, which is step 3 and step 4 together: the same
    // thing `annotate_region` already is for the video walk. Level, the step
    // does not exist, and everything below is the bake it always was.
    //
    // The rectangle is rounded in the straightened grid without being held
    // to it: a keystone that widens the top puts picture past the grid's own
    // edge, a crop is anywhere inside that picture, and it can start at a
    // negative pixel. A crop inside the grid rounds as `to_pixels` would.
    let turn = edit.straightening(w as f32, h as f32);
    if !turn.is_identity() {
        // Held to the corrected picture's bounds, as `to_pixels` holds a
        // level crop to the grid: a crop from a damaged store entry must not
        // ask for a buffer larger than the picture.
        let (x, y, cw, ch) = edit
            .crop_or_full(w, h)
            .clamped_to(turn.outline().bounds())
            .to_grid_pixels();
        let out = straighten_into(w, h, &pixels, &turn, (x, y, cw, ch));
        drop(pixels);
        let out = annotate_offset(cw, ch, out, x as f32, y as f32, &edit.ops_at(None))?;
        return Ok(Baked {
            width: cw,
            height: ch,
            rgba: out,
        });
    }

    // 3. Annotations, at source resolution. Every one in the list, whatever
    // window it carries: a still has no clock to compare one against, and a
    // caller saving one frame out of something that *does* — `Alt`+`s` on a
    // clip — has already picked the moment and filtered the list to it.
    let pixels = if edit.annots.is_empty() {
        pixels
    } else {
        rasterize(w, h, pixels, &edit.ops_at(None))?
    };

    // 4. Crop.
    let Some(crop) = edit.crop else {
        return Ok(Baked {
            width: w,
            height: h,
            rgba: pixels,
        });
    };
    let (x, y, cw, ch) = crop.to_pixels(w, h);
    let mut out = Vec::with_capacity(cw as usize * ch as usize * 4);
    for row in 0..ch as usize {
        let start = ((y as usize + row) * w as usize + x as usize) * 4;
        out.extend_from_slice(&pixels[start..start + cw as usize * 4]);
    }
    Ok(Baked {
        width: cw,
        height: ch,
        rgba: out,
    })
}

/// Bake and write, atomically. Returns the size of the file that landed.
///
/// Every write is temp-then-rename (§4.5 asks for it on the overwrite path;
/// doing it everywhere means an interrupted save can never leave a truncated
/// image where a good one used to be). The temp file is a sibling of the
/// destination so the rename stays within one filesystem.
pub fn save(
    dest: &Path,
    format: Format,
    width: u32,
    height: u32,
    rgba: &[u8],
    orientation: Orientation,
    edit: &EditDoc,
) -> Result<u64> {
    save_cancellable(
        dest,
        format,
        width,
        height,
        Source::Srgb(rgba),
        orientation,
        edit,
        &|| false,
    )
}

/// [`save`], with a way out.
///
/// A still is one bake and one encode with no loop to interrupt, so there is
/// nowhere to poll *inside* it — but an avif still is seconds of libaom, and a
/// queue of them is longer than that. `canceled` is therefore asked at the
/// two moments that exist: before the expensive part starts, and again before
/// the rename that makes the file real. A cancel that arrives in between costs
/// one wasted encode and changes nothing on disk, which is the honest trade
/// for not being able to stop the encoder itself.
#[allow(clippy::too_many_arguments)]
pub fn save_cancellable(
    dest: &Path,
    format: Format,
    width: u32,
    height: u32,
    source: Source<'_>,
    orientation: Orientation,
    edit: &EditDoc,
    canceled: &dyn Fn() -> bool,
) -> Result<u64> {
    if canceled() {
        return Err(DocError::Canceled);
    }
    let baked = bake_source(width, height, source, orientation, edit)?;
    write_cancellable(dest, &baked, format, canceled)
}

/// [`save_cancellable`] for a file the user saves from a file: a JPEG takes
/// `exif_from`'s EXIF with it — the camera, the exposure, the time and the
/// place, rebuilt for the new file by `exifcarry` (Orientation 1, the saved
/// size, sRGB, no maker note and no thumbnail). PNG and avif are written
/// exactly as [`save_cancellable`] writes them, and so is a JPEG whose source
/// has no EXIF worth carrying or none that can be read.
///
/// A separate entry point rather than a flag on the others, because the
/// pixels arrive without the path they came from: whoever has the path — a
/// save from the library, not a clipboard copy or a print — is who asks.
#[allow(clippy::too_many_arguments)]
pub fn save_cancellable_with_exif(
    dest: &Path,
    format: Format,
    width: u32,
    height: u32,
    source: Source<'_>,
    orientation: Orientation,
    edit: &EditDoc,
    exif_from: &Path,
    canceled: &dyn Fn() -> bool,
) -> Result<u64> {
    if canceled() {
        return Err(DocError::Canceled);
    }
    let baked = bake_source(width, height, source, orientation, edit)?;
    write_cancellable_with_exif(dest, &baked, format, exif_from, canceled)
}

/// Encode `baked` and put it at `dest`. Returns the file size in bytes.
pub fn write(dest: &Path, baked: &Baked, format: Format) -> Result<u64> {
    write_cancellable(dest, baked, format, &|| false)
}

/// [`write`], asked once more whether it is still wanted before the rename —
/// the last moment at which nothing has happened to the destination yet.
pub fn write_cancellable(
    dest: &Path,
    baked: &Baked,
    format: Format,
    canceled: &dyn Fn() -> bool,
) -> Result<u64> {
    write_inner(dest, baked, format, None, canceled)
}

/// [`write_cancellable`], carrying `exif_from`'s EXIF into a JPEG — see
/// [`save_cancellable_with_exif`].
pub fn write_cancellable_with_exif(
    dest: &Path,
    baked: &Baked,
    format: Format,
    exif_from: &Path,
    canceled: &dyn Fn() -> bool,
) -> Result<u64> {
    write_inner(dest, baked, format, Some(exif_from), canceled)
}

fn write_inner(
    dest: &Path,
    baked: &Baked,
    format: Format,
    exif_from: Option<&Path>,
    canceled: &dyn Fn() -> bool,
) -> Result<u64> {
    let temp = temp_sibling(dest);
    let result = match format {
        Format::Png => {
            let bytes = encode(baked, format)?;
            std::fs::write(&temp, &bytes).map_err(DocError::Io)
        }
        Format::Jpeg(quality) => {
            // Read before the encode, not after: the size it records is the
            // baked one, and a source that cannot be read costs nothing but
            // the tags.
            let exif =
                exif_from.and_then(|from| crate::exifcarry::carry(from, baked.width, baked.height));
            let bytes = encode_jpeg(baked, quality, exif)?;
            std::fs::write(&temp, &bytes).map_err(DocError::Io)
        }
        Format::Avif { crf, speed } => encode_avif(baked, &temp, crf, speed),
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    if canceled() {
        let _ = std::fs::remove_file(&temp);
        return Err(DocError::Canceled);
    }
    if let Err(e) = std::fs::rename(&temp, dest) {
        let _ = std::fs::remove_file(&temp);
        return Err(DocError::Io(e));
    }
    Ok(std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0))
}

/// In-memory encode. Not available for avif, which goes through a CLI and
/// therefore through a file.
pub fn encode(baked: &Baked, format: Format) -> Result<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    match format {
        Format::Png => {
            let img = image::RgbaImage::from_raw(baked.width, baked.height, baked.rgba.clone())
                .ok_or_else(|| DocError::Decode("png: buffer size mismatch".into()))?;
            img.write_to(&mut out, image::ImageFormat::Png)?;
        }
        Format::Jpeg(quality) => return encode_jpeg(baked, quality, None),
        Format::Avif { .. } => {
            return Err(DocError::Decode(
                "avif is encoded through the ffmpeg CLI, not in memory".into(),
            ))
        }
    }
    Ok(out.into_inner())
}

/// A JPEG, with `exif` (a TIFF block, `exifcarry`'s) as its APP1 when there
/// is one. The encoder writes it straight after the JFIF APP0, where readers
/// look for it; without one, not a byte differs from a JPEG with no EXIF.
fn encode_jpeg(baked: &Baked, quality: u8, exif: Option<Vec<u8>>) -> Result<Vec<u8>> {
    use image::ImageEncoder;
    // JPEG has no alpha; a transparent PNG composited onto white is what
    // every other tool does and what people expect to see.
    let rgb = flatten_on_white(baked);
    let img = image::RgbImage::from_raw(baked.width, baked.height, rgb)
        .ok_or_else(|| DocError::Decode("jpeg: buffer size mismatch".into()))?;
    let mut out = std::io::Cursor::new(Vec::new());
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
    if let Some(exif) = exif.filter(|e| !e.is_empty() && e.len() <= crate::exifcarry::MAX_TIFF) {
        // Infallible for this encoder; a refusal would only mean no tags.
        let _ = encoder.set_exif_metadata(exif);
    }
    encoder.encode_image(&img)?;
    Ok(out.into_inner())
}

/// avif via the ffmpeg CLI (§4.5): a lossless PNG goes in on a pipe, an
/// AV1 still comes out. No libavif dependency, and the same encoder
/// delightvideo would use.
fn encode_avif(baked: &Baked, dest: &Path, crf: u8, speed: u8) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let png = encode(baked, Format::Png)?;
    let mut child = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "image2pipe",
            "-i",
            "-",
            "-c:v",
            "libaom-av1",
            "-still-picture",
            "1",
            "-crf",
            &crf.clamp(0, 63).to_string(),
            "-cpu-used",
            &speed.clamp(0, 8).to_string(),
            "-pix_fmt",
            "yuv420p",
            "-f",
            "avif",
        ])
        .arg(dest)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| DocError::Decode(format!("ffmpeg: {e}")))?;
    // **Drained on a thread, before a byte of the PNG goes in** — the same
    // shape as `animsave::write_ffmpeg`, for the same reason: stderr is a pipe
    // with a fixed buffer, and an ffmpeg with more than that to say would stop
    // writing and wait while we are still filling its stdin, with each process
    // blocked on the other. A large still is more than enough to reach that.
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

    let piped = (|| -> Result<()> {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| DocError::Decode("ffmpeg: no stdin".into()))?;
        stdin
            .write_all(&png)
            .map_err(|e| DocError::Decode(format!("ffmpeg: {e}")))?;
        stdin.flush().ok();
        Ok(()) // stdin drops here → EOF → ffmpeg finalizes
    })();

    let status = child
        .wait()
        .map_err(|e| DocError::Decode(format!("ffmpeg: {e}")))?;
    let tail = tail.join().unwrap_or_default();
    // What ffmpeg said about why it failed beats what the broken pipe said
    // about the write that failed because of it.
    if !status.success() {
        let line = tail.lines().next_back().unwrap_or("encode failed");
        return Err(DocError::Decode(format!("avif: {line}")));
    }
    piped?;
    Ok(())
}

fn flatten_on_white(baked: &Baked) -> Vec<u8> {
    let pixels = baked.rgba.len() / 4;
    let mut rgb = vec![0u8; pixels * 3];
    crate::par::for_bands(&mut rgb, 3, pixels, |start, band| {
        for (i, out) in band.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let px = &baked.rgba[(start + i) * 4..(start + i) * 4 + 4];
            let a = px[3] as u32;
            for (c, o) in px[..3].iter().zip(out.iter_mut()) {
                *o = ((*c as u32 * a + 255 * (255 - a)) / 255) as u8;
            }
        }
    });
    rgb
}

/// A hidden working file beside `dest`, **different on every call**.
///
/// The destination and the process id are not enough to tell two writes apart:
/// a re-save while the first one is still encoding, an export whose fill pass
/// is alive beside its save, or two jobs on the save worker aimed at one name
/// would all be handed the same path — and would interleave their bytes into it
/// and rename the mixture into place, or delete each other's file on the way
/// out. The counter is what makes each call's temporary its own.
pub(crate) fn temp_sibling(dest: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let dir = dest.parent().unwrap_or_else(|| Path::new("."));
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{name}.dlv-{}-{serial}.tmp", std::process::id()))
}

// ── Orientation ────────────────────────────────────────────────────────────

/// Apply an EXIF orientation to the pixels, returning the display-oriented
/// buffer and its size.
///
/// `pub` for the **video** walk, which cannot use `bake`: its frames are graded
/// and cropped on the GPU and its annotations are drawn into the cropped frame,
/// so the one stage it still needs from here is this one
/// (`dlv_app::videoexport::walk`).
///
/// Walked from the **destination** side — for every output pixel, where it
/// came from — rather than scattering the source into it. The two are the same
/// permutation written the other way round and land the same bytes, but only
/// this direction gives each thread a contiguous, disjoint slice of what it
/// writes: a source row of a transposed image is a destination *column*, which
/// no band of `chunks_mut` can own.
pub fn orient(w: u32, h: u32, rgba: &[u8], orientation: Orientation) -> (u32, u32, Vec<u8>) {
    use Orientation as O;
    if orientation == O::Normal {
        return (w, h, rgba.to_vec());
    }
    let (dw, dh) = orientation.apply_to_size(w, h);
    let (dwu, dhu) = (dw as usize, dh as usize);
    let mut out = vec![0u8; dwu * dhu * 4];
    if out.is_empty() {
        return (dw, dh, out);
    }
    let (wu, hu) = (w as usize, h as usize);
    // The band unit is one destination row, so `start` is its row index.
    crate::par::for_bands(&mut out, dwu * 4, dwu * dhu, |start, band| {
        for (row, line) in band.chunks_mut(dwu * 4).enumerate() {
            let dy = start + row;
            for (dx, px) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                // Where display (dx, dy) came from — the inverse of the table
                // in `dlv-app/fileops.rs::orient_pixels`, the clipboard's copy
                // of this problem, and of `app.rs`'s UV permutation.
                let (x, y) = match orientation {
                    O::Normal => (dx, dy),
                    O::FlipH => (wu - 1 - dx, dy),
                    O::Rotate180 => (wu - 1 - dx, hu - 1 - dy),
                    O::FlipV => (dx, hu - 1 - dy),
                    O::Transpose => (dy, dx),
                    O::Rotate90 => (dy, hu - 1 - dx),
                    O::Transverse => (wu - 1 - dy, hu - 1 - dx),
                    O::Rotate270 => (wu - 1 - dy, dx),
                };
                let src = (y * wu + x) * 4;
                px.copy_from_slice(&rgba[src..src + 4]);
            }
        }
    });
    (dw, dh, out)
}

// ── Straighten ─────────────────────────────────────────────────────────────

/// The `cw × ch` rectangle at `(x, y)` of the straightened grid, resampled
/// out of the display-oriented `w × h` picture.
///
/// Walked from the destination side, like [`orient`]: every output pixel
/// center is taken back through the turn to the point of the picture it
/// shows, and that point is read with a **Catmull-Rom** bicubic — sixteen
/// taps, edge-clamped, sharper than bilinear without ringing the way a
/// windowed sinc does on a hard edge. Rows are independent, so the bands are
/// free.
///
/// **Alpha is straight in the buffer and premultiplied in the filter.** A
/// transparent pixel's color is whatever the encoder left there, and
/// averaging it in at full weight bleeds that color into the edge of every
/// opaque neighbor; weighted by its own alpha it contributes nothing, which
/// is what transparent means. The sum is divided back out at the end. On an
/// opaque picture the alpha is 255 at every tap and the weights sum to one,
/// so the division takes back exactly what the multiplication put in.
fn straighten_into(
    w: u32,
    h: u32,
    rgba: &[u8],
    turn: &crate::edit::Straighten,
    (x, y, cw, ch): (i64, i64, u32, u32),
) -> Vec<u8> {
    let (cwu, chu) = (cw as usize, ch as usize);
    let mut out = vec![0u8; cwu * chu * 4];
    if out.is_empty() || w == 0 || h == 0 {
        return out;
    }
    let (wu, hu) = (w as usize, h as usize);
    if turn.is_projective() {
        return keystone_into(rgba, (wu, hu), turn, (x, y, cwu, chu), out);
    }
    let ((ax, ay), _) = turn.steps();
    crate::par::for_bands(&mut out, cwu * 4, cwu * chu, |start, band| {
        for (row, line) in band.chunks_mut(cwu * 4).enumerate() {
            let oy = start + row;
            // The row's first pixel center, in the display grid, less the
            // half pixel that turns a position into a sample coordinate; the
            // rest of the row is steps along the turned x axis.
            let (dx, dy) = turn.to_display_f64(x as f64 + 0.5, (y + oy as i64) as f64 + 0.5);
            let (mut fx, mut fy) = (dx - 0.5, dy - 0.5);
            for px in line.as_chunks_mut::<4>().0 {
                *px = catmull_rom(rgba, wu, hu, fx, fy);
                fx += ax;
                fy += ay;
            }
        }
    });
    out
}

/// [`straighten_into`] through a keystone: the same walk, the same
/// Catmull-Rom, but a homography rather than a turn, so every pixel center
/// gets its own perspective divide. The row is still walked by steps — of the
/// homogeneous point, `(X, Y, W)` moving by the matrix's first column per
/// pixel — and divided out per pixel, which is the exact map and costs one
/// division more than the turn's walk.
fn keystone_into(
    rgba: &[u8],
    (wu, hu): (usize, usize),
    turn: &crate::edit::Straighten,
    (x, y, cwu, chu): (i64, i64, usize, usize),
    mut out: Vec<u8>,
) -> Vec<u8> {
    let m = turn.to_display_matrix();
    crate::par::for_bands(&mut out, cwu * 4, cwu * chu, |start, band| {
        for (row, line) in band.chunks_mut(cwu * 4).enumerate() {
            let gy = (y + (start + row) as i64) as f64 + 0.5;
            let gx = x as f64 + 0.5;
            let mut hx = m[0] * gx + m[1] * gy + m[2];
            let mut hy = m[3] * gx + m[4] * gy + m[5];
            let mut hw = m[6] * gx + m[7] * gy + m[8];
            for px in line.as_chunks_mut::<4>().0 {
                let (fx, fy) = (hx / hw - 0.5, hy / hw - 0.5);
                *px = catmull_rom(rgba, wu, hu, fx, fy);
                hx += m[0];
                hy += m[3];
                hw += m[6];
            }
        }
    });
    out
}

/// The Catmull-Rom weights for the four taps around a sample `t` (0–1) past
/// the second of them.
fn catmull_rom_weights(t: f32) -> [f32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    [
        0.5 * (-t3 + 2.0 * t2 - t),
        0.5 * (3.0 * t3 - 5.0 * t2 + 2.0),
        0.5 * (-3.0 * t3 + 4.0 * t2 + t),
        0.5 * (t3 - t2),
    ]
}

/// One sample of the straight-alpha `w × h` buffer at `(fx, fy)`, in pixel
/// coordinates whose integers are pixel centers.
fn catmull_rom(rgba: &[u8], w: usize, h: usize, fx: f64, fy: f64) -> [u8; 4] {
    let (ix, iy) = (fx.floor(), fy.floor());
    let wx = catmull_rom_weights((fx - ix) as f32);
    let wy = catmull_rom_weights((fy - iy) as f32);
    let (ix, iy) = (ix as i64, iy as i64);
    let clamp = |v: i64, n: usize| v.clamp(0, n as i64 - 1) as usize;
    let cols = [0, 1, 2, 3].map(|i| clamp(ix - 1 + i, w));
    let mut acc = [0f32; 4];
    for (j, wyj) in wy.iter().enumerate() {
        let row = clamp(iy - 1 + j as i64, h) * w;
        // The row's four taps, alpha-weighted, then the row into the sum.
        let mut line = [0f32; 4];
        for (i, wxi) in wx.iter().enumerate() {
            let p = &rgba[(row + cols[i]) * 4..(row + cols[i]) * 4 + 4];
            let a = p[3] as f32 * wxi;
            line[0] += p[0] as f32 * a;
            line[1] += p[1] as f32 * a;
            line[2] += p[2] as f32 * a;
            line[3] += a;
        }
        for (s, l) in acc.iter_mut().zip(line) {
            *s += l * wyj;
        }
    }
    let alpha = acc[3];
    if alpha <= 0.0 {
        return [0, 0, 0, 0];
    }
    let channel = |v: f32| (v / alpha).round().clamp(0.0, 255.0) as u8;
    [
        channel(acc[0]),
        channel(acc[1]),
        channel(acc[2]),
        alpha.round().clamp(0.0, 255.0) as u8,
    ]
}

// ── Annotation rasterization ───────────────────────────────────────────────

/// Draw every op onto the picture at source resolution.
fn rasterize(w: u32, h: u32, rgba: Vec<u8>, annots: &[&AnnotOp]) -> Result<Vec<u8>> {
    let mut pixmap = to_pixmap(w, h, &rgba)?;
    for op in annots {
        if op.is_degenerate() {
            continue;
        }
        // A mark read back from a damaged edit store can hold numbers that
        // reach an assertion inside tiny-skia (a stroke 10¹⁹ pixels wide).
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| draw_op(&mut pixmap, op)))
            .map_err(|_| DocError::Decode("bake: the renderer crashed on a mark".into()))??;
    }
    Ok(from_pixmap(&pixmap))
}

/// Draw `ops` onto a buffer that is only **part** of the picture: the `w × h`
/// region whose top-left source pixel is `(x, y)`.
///
/// This is the video bake's entry point (§6 M5's frame walk), where the grade
/// and the crop have already happened on the GPU. Step 4 of the order at the
/// top of this file — crop last — is not broken by it: a crop selects a
/// sub-rectangle of the pixel grid and resamples nothing, so annotating and
/// then cropping and cropping and then annotating with the origin subtracted
/// are the same picture, down to the pixel. The frame shader's window samples
/// exactly `w × h` source pixels (`videoexport::Plan::window`), so the map is a
/// translation and not a scale.
pub fn annotate_region(
    w: u32,
    h: u32,
    rgba: Vec<u8>,
    x: u32,
    y: u32,
    ops: &[&AnnotOp],
) -> Result<Vec<u8>> {
    annotate_offset(w, h, rgba, x as f32, y as f32, ops)
}

/// [`annotate_region`] for a region whose origin may be anywhere — a crop
/// of a corrected picture can start left of the grid or above it.
fn annotate_offset(
    w: u32,
    h: u32,
    rgba: Vec<u8>,
    x: f32,
    y: f32,
    ops: &[&AnnotOp],
) -> Result<Vec<u8>> {
    if ops.is_empty() {
        return Ok(rgba);
    }
    let moved: Vec<AnnotOp> = ops
        .iter()
        .map(|op| {
            let mut op = (*op).clone();
            op.translate(-x, -y);
            op
        })
        .collect();
    rasterize(w, h, rgba, &moved.iter().collect::<Vec<_>>())
}

fn to_pixmap(w: u32, h: u32, rgba: &[u8]) -> Result<tiny_skia::Pixmap> {
    let mut pixmap = tiny_skia::Pixmap::new(w.max(1), h.max(1))
        .ok_or_else(|| DocError::Decode(format!("bake: cannot allocate {w}x{h}")))?;
    let dst = pixmap.pixels_mut();
    let n = dst.len();
    // `get` rather than an index: the pixmap is `max(1)`-sized, so a degenerate
    // picture leaves pixels with no source byte behind them — as the `zip` this
    // replaces did, they stay the transparent black they were allocated as.
    crate::par::for_bands(dst, 1, n, |start, band| {
        for (i, out) in band.iter_mut().enumerate() {
            let o = (start + i) * 4;
            if let Some(src) = rgba.get(o..o + 4) {
                *out = tiny_skia::ColorU8::from_rgba(src[0], src[1], src[2], src[3]).premultiply();
            }
        }
    });
    Ok(pixmap)
}

fn from_pixmap(pixmap: &tiny_skia::Pixmap) -> Vec<u8> {
    let src = pixmap.pixels();
    let mut out = vec![0u8; src.len() * 4];
    crate::par::for_bands(&mut out, 4, src.len(), |start, band| {
        for (i, px) in band.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let c = src[start + i].demultiply();
            px.copy_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
        }
    });
    out
}

fn paint(color: crate::edit::Color) -> tiny_skia::Paint<'static> {
    tiny_skia::Paint {
        shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        )),
        anti_alias: true,
        ..Default::default()
    }
}

fn stroke(width: f32) -> tiny_skia::Stroke {
    tiny_skia::Stroke {
        width: width.max(0.5),
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    }
}

/// One op onto the picture. An op that cannot be drawn fails the bake: a
/// save that left out something the user drew would be a save that lied.
fn draw_op(pixmap: &mut tiny_skia::Pixmap, op: &AnnotOp) -> Result<()> {
    use tiny_skia::{FillRule, PathBuilder, Transform};
    let id = Transform::identity();
    // A turned op is the same path drawn through a rotation about its own
    // pivot — the one place the angle enters the bake at all, which is why
    // every arm below is the arm it was before the ops could turn.
    let turn = match (op.angle(), op.pivot()) {
        (a, Some(p)) if a != 0.0 => Transform::from_rotate_at(a.to_degrees(), p.x, p.y),
        _ => id,
    };
    match op {
        AnnotOp::Arrow { from, to, style } => {
            let g = crate::edit::arrow_geometry(*from, *to, style.width);
            let mut pb = PathBuilder::new();
            pb.move_to(from.x, from.y);
            pb.line_to(g.shaft_end.x, g.shaft_end.y);
            if let Some(path) = pb.finish() {
                pixmap.stroke_path(&path, &paint(style.color), &stroke(style.width), id, None);
            }
            let mut pb = PathBuilder::new();
            pb.move_to(g.head[0].x, g.head[0].y);
            pb.line_to(g.head[1].x, g.head[1].y);
            pb.line_to(g.head[2].x, g.head[2].y);
            pb.close();
            if let Some(path) = pb.finish() {
                pixmap.fill_path(&path, &paint(style.color), FillRule::Winding, id, None);
            }
        }
        AnnotOp::Rect { rect, style, .. } => {
            if let Some(r) = sk_rect(rect) {
                if let Some(path) = PathBuilder::from_rect(r).stroke(&stroke(style.width), 1.0) {
                    pixmap.fill_path(&path, &paint(style.color), FillRule::Winding, turn, None);
                }
            }
        }
        AnnotOp::Ellipse { rect, style, .. } => {
            if let Some(r) = sk_rect(rect) {
                if let Some(oval) = PathBuilder::from_oval(r) {
                    pixmap.stroke_path(
                        &oval,
                        &paint(style.color),
                        &stroke(style.width),
                        turn,
                        None,
                    );
                }
            }
        }
        AnnotOp::Freehand { points, style } => {
            let mut pb = PathBuilder::new();
            pb.move_to(points[0].x, points[0].y);
            for p in &points[1..] {
                pb.line_to(p.x, p.y);
            }
            if let Some(path) = pb.finish() {
                pixmap.stroke_path(&path, &paint(style.color), &stroke(style.width), id, None);
            }
        }
        AnnotOp::Highlight { rect, color, .. } => {
            if let Some(r) = sk_rect(rect) {
                let mut c = *color;
                c[3] = crate::edit::HIGHLIGHT_ALPHA;
                pixmap.fill_rect(r, &paint(c), turn, None);
            }
        }
        AnnotOp::Pixelate { rect, block, angle } => pixelate(pixmap, *rect, *block, *angle),
        // A signature is ink, and which ink depends on how it was adopted: a
        // drawn one is re-stroked at this size (which is why it is stored as
        // strokes at all — it is crisp on a 6000 px photograph and on a 200 px
        // thumbnail alike), and a typed one goes through the same resvg path
        // the text annotation does, mapped onto its own box.
        AnnotOp::Signature {
            rect,
            angle,
            ink,
            color,
        } => {
            let nib = stroke(crate::signature::nib_width(*rect));
            let ink_paint = paint(*color);
            for line in ink.strokes_in(*rect, *angle) {
                let mut pb = PathBuilder::new();
                pb.move_to(line[0].x, line[0].y);
                for p in &line[1..] {
                    pb.line_to(p.x, p.y);
                }
                if let Some(path) = pb.finish() {
                    pixmap.stroke_path(&path, &ink_paint, &nib, id, None);
                }
            }
            if let crate::signature::Ink::Typed { text, .. } = ink {
                crate::signature::render_typed(&mut pixmap.as_mut(), text, *rect, *angle, *color)
                    .map_err(|e| DocError::Decode(format!("could not draw the signature: {e}")))?;
            }
        }
        AnnotOp::Text {
            at,
            text,
            color,
            size,
        } => draw_text(pixmap, *at, text, *color, *size)?,
    }
    Ok(())
}

fn sk_rect(r: &Rect) -> Option<tiny_skia::Rect> {
    tiny_skia::Rect::from_ltrb(r.x0, r.y0, r.x1, r.y1)
}

/// Mosaic: replace each `block × block` cell with its own average. Done on the
/// premultiplied buffer, which is exactly where averaging is correct.
///
/// A **turned** region cannot walk the buffer in rows the way an upright one
/// can, so it takes the other route: every pixel of the region's bounding box
/// is mapped back into the region's own upright frame, which says both whether
/// it is inside at all and which cell it belongs to. Two passes — sum, then
/// paint — over the bounding box, which is at most twice the area of the
/// region itself.
fn pixelate(pixmap: &mut tiny_skia::Pixmap, rect: Rect, block: f32, angle: f32) {
    if angle != 0.0 {
        return pixelate_turned(pixmap, rect, block, angle);
    }
    let (w, h) = (pixmap.width(), pixmap.height());
    let (x0, y0, rw, rh) = rect.to_pixels(w, h);
    let block = (block.round().max(2.0)) as u32;
    let pixels = pixmap.pixels_mut();
    for by in (y0..y0 + rh).step_by(block as usize) {
        for bx in (x0..x0 + rw).step_by(block as usize) {
            let (bw, bh) = ((x0 + rw - bx).min(block), (y0 + rh - by).min(block));
            let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
            for y in by..by + bh {
                for x in bx..bx + bw {
                    let p = pixels[(y * w + x) as usize];
                    r += p.red() as u32;
                    g += p.green() as u32;
                    b += p.blue() as u32;
                    a += p.alpha() as u32;
                }
            }
            let n = (bw * bh).max(1);
            let avg = tiny_skia::PremultipliedColorU8::from_rgba(
                (r / n) as u8,
                (g / n) as u8,
                (b / n) as u8,
                (a / n) as u8,
            );
            let Some(avg) = avg else { continue };
            for y in by..by + bh {
                for x in bx..bx + bw {
                    pixels[(y * w + x) as usize] = avg;
                }
            }
        }
    }
}

fn pixelate_turned(pixmap: &mut tiny_skia::Pixmap, rect: Rect, block: f32, angle: f32) {
    use crate::edit::{bounds_of, corners_of, rotate_about};
    let (w, h) = (pixmap.width(), pixmap.height());
    let pivot = rect.center();
    let corners = corners_of(rect, angle, pivot);
    let (bx, by, bw, bh) = bounds_of(&corners).to_pixels(w, h);
    let block = block.round().max(2.0);
    let cols = ((rect.width() / block).ceil() as usize).max(1);
    let rows = ((rect.height() / block).ceil() as usize).max(1);
    let cell_x = |x: f32| (((x - rect.x0) / block) as usize).min(cols - 1);
    let cell_y = |y: f32| (((y - rect.y0) / block) as usize).min(rows - 1);
    // Only the cells the picture's pixels can land in are kept: the corners
    // of the box being walked, taken into the upright frame, bound every
    // pixel center inside it. A region far larger than the picture would
    // otherwise ask for a cell per block of all of it.
    let (mut cx0, mut cx1, mut cy0, mut cy1) = (usize::MAX, 0, usize::MAX, 0);
    for (x, y) in [(bx, by), (bx + bw, by), (bx, by + bh), (bx + bw, by + bh)] {
        let p = rotate_about(Point::new(x as f32, y as f32), pivot, -angle);
        let (cx, cy) = (cell_x(p.x), cell_y(p.y));
        (cx0, cx1, cy0, cy1) = (cx0.min(cx), cx1.max(cx), cy0.min(cy), cy1.max(cy));
    }
    let span = cx1 - cx0 + 1;
    // (r, g, b, a, n) per cell, summed in premultiplied space.
    let mut sums = vec![[0u64; 5]; span * (cy1 - cy0 + 1)];

    let cell_of = |x: u32, y: u32| -> Option<usize> {
        // The pixel's center, put back in the region's own upright frame.
        let p = rotate_about(Point::new(x as f32 + 0.5, y as f32 + 0.5), pivot, -angle);
        if !rect.contains(p) {
            return None;
        }
        let cx = cell_x(p.x).clamp(cx0, cx1);
        let cy = cell_y(p.y).clamp(cy0, cy1);
        Some((cy - cy0) * span + (cx - cx0))
    };

    let pixels = pixmap.pixels_mut();
    for y in by..by + bh {
        for x in bx..bx + bw {
            let Some(cell) = cell_of(x, y) else { continue };
            let p = pixels[(y * w + x) as usize];
            let s = &mut sums[cell];
            s[0] += p.red() as u64;
            s[1] += p.green() as u64;
            s[2] += p.blue() as u64;
            s[3] += p.alpha() as u64;
            s[4] += 1;
        }
    }
    for y in by..by + bh {
        for x in bx..bx + bw {
            let Some(cell) = cell_of(x, y) else { continue };
            let s = sums[cell];
            let n = s[4].max(1);
            let Some(avg) = tiny_skia::PremultipliedColorU8::from_rgba(
                (s[0] / n) as u8,
                (s[1] / n) as u8,
                (s[2] / n) as u8,
                (s[3] / n) as u8,
            ) else {
                continue;
            };
            pixels[(y * w + x) as usize] = avg;
        }
    }
}

/// Text, through resvg.
///
/// The alternative was a second text stack (cosmic-text, as `dv-graphic` uses
/// for §17 titles) for what a quick look needs text for: a word or two on a
/// screenshot. resvg is already here, already has `text` and `system-fonts`
/// on (§M3's feature choice), and brings shaping, fallback and hinting with
/// it for the cost of building a forty-character SVG string.
///
/// The preview draws the same string with egui's font, so the shapes are not
/// pixel-identical between preview and file — the position, size and color
/// are, which is what a note on a screenshot is about.
fn draw_text(
    pixmap: &mut tiny_skia::Pixmap,
    at: Point,
    text: &str,
    color: crate::edit::Color,
    size: f32,
) -> Result<()> {
    use resvg::usvg;
    // `at` is the top-left of the text box (egui's `LEFT_TOP` anchor); SVG
    // places a baseline, so drop by the ascent.
    let baseline = at.y + size * ASCENT;
    // The face the preview is drawing with, by name — `sans-serif` is fontdb's
    // own alias, which on a Linux box resolves to a font nobody installed.
    let family = crate::vector::svg::bold_sans_family().unwrap_or_else(|| "sans-serif".to_string());
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}"><text x="{x}" y="{y}" font-family="{family}" font-weight="bold" font-size="{size}" fill="#{r:02x}{g:02x}{b:02x}" fill-opacity="{a}">{text}</text></svg>"##,
        w = pixmap.width(),
        h = pixmap.height(),
        x = at.x,
        y = baseline,
        r = color[0],
        g = color[1],
        b = color[2],
        a = color[3] as f32 / 255.0,
        family = escape_xml(&family),
        text = escape_xml(text),
    );
    let options = usvg::Options {
        fontdb: crate::vector::svg::fonts(),
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(&svg, &options)
        .map_err(|e| DocError::Decode(format!("could not draw the text annotation: {e}")))?;
    if draws_nothing(&tree, text) {
        return Err(DocError::Decode(
            "could not draw the text annotation: no font draws it".to_string(),
        ));
    }
    resvg::render(
        &tree,
        tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
    );
    Ok(())
}

/// Does `tree`, laid out from a note saying `text`, put no ink down although
/// the note has something to show? usvg drops a text no font resolves for
/// and reports no error, so an empty tree is how a missing font shows.
fn draws_nothing(tree: &resvg::usvg::Tree, text: &str) -> bool {
    if text.chars().all(char::is_whitespace) {
        return false;
    }
    let ink = tree.root().abs_bounding_box();
    !tree.root().has_children() || ink.width() <= 0.0 || ink.height() <= 0.0
}

/// Where a line's baseline sits below its top, as a fraction of the font size.
/// egui's proportional font puts it at about this, and matching it is what
/// keeps the preview and the file in the same place.
const ASCENT: f32 = 0.80;

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::edit::{AnnotOp, Point, Style, PALETTE};
    use crate::grade::GradeParams;

    /// Two saves aimed at one name must not be handed one working file: they
    /// would write into it at the same time and rename the mixture into place.
    #[test]
    fn two_temporaries_for_one_destination_are_two_files() {
        let dest = Path::new("/pictures/shot.png");
        let a = temp_sibling(dest);
        let b = temp_sibling(dest);
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(Path::new("/pictures")));
        for temp in [&a, &b] {
            let name = temp.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.starts_with(".shot.png.dlv-"), "{name}");
            assert!(name.ends_with(".tmp"), "{name}");
        }
    }

    /// A flat mid-gray canvas.
    fn canvas(w: u32, h: u32, v: u8) -> Vec<u8> {
        [v, v, v, 255].repeat(w as usize * h as usize)
    }

    fn px(baked: &Baked, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * baked.width + x) * 4) as usize;
        [
            baked.rgba[i],
            baked.rgba[i + 1],
            baked.rgba[i + 2],
            baked.rgba[i + 3],
        ]
    }

    /// A canceled save leaves the destination exactly as it found it — which
    /// for an overwrite means the file that is already there is untouched, and
    /// that is the whole reason the cancel is asked *before* the rename.
    #[test]
    fn a_canceled_save_never_touches_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("new.png");
        let err = save_cancellable(
            &fresh,
            Format::Png,
            8,
            8,
            Source::Srgb(&canvas(8, 8, 90)),
            Orientation::Normal,
            &EditDoc::default(),
            &|| true,
        )
        .expect_err("a cancel is an Err");
        assert!(matches!(err, DocError::Canceled), "{err}");
        assert!(!fresh.exists(), "a canceled save created a file");

        // The same, over a file that already exists.
        let existing = dir.path().join("old.png");
        save(
            &existing,
            Format::Png,
            8,
            8,
            &canvas(8, 8, 10),
            Orientation::Normal,
            &EditDoc::default(),
        )
        .unwrap();
        let before = std::fs::read(&existing).unwrap();
        let err = save_cancellable(
            &existing,
            Format::Png,
            8,
            8,
            Source::Srgb(&canvas(8, 8, 250)),
            Orientation::Normal,
            &EditDoc::default(),
            &|| true,
        )
        .expect_err("a cancel is an Err");
        assert!(matches!(err, DocError::Canceled), "{err}");
        assert_eq!(std::fs::read(&existing).unwrap(), before);
        // …and no sibling temp file was left lying beside it.
        let strays: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "old.png")
            .collect();
        assert!(strays.is_empty(), "left behind: {strays:?}");
    }

    /// A signature bakes onto a picture — both kinds — inside the box it was
    /// placed in and nowhere else, which is what makes signing a scanned JPEG
    /// the same act as signing a page (§6 M9).
    #[test]
    fn a_signature_bakes_into_the_box_it_was_placed_in() {
        use crate::signature::Ink;

        let rect = Rect {
            x0: 40.0,
            y0: 60.0,
            x1: 200.0,
            y1: 100.0,
        };
        let bake_ink = |ink: Ink| {
            let doc = EditDoc {
                annots: vec![AnnotOp::Signature {
                    rect,
                    angle: 0.0,
                    ink,
                    color: PALETTE[6].1,
                }
                .into()],
                ..Default::default()
            };
            bake(240, 160, &canvas(240, 160, 220), Orientation::Normal, &doc).unwrap()
        };
        // A drawn one: a caret and a bar, in the unit box.
        let drawn = bake_ink(Ink::Drawn(vec![
            vec![
                Point::new(0.0, 1.0),
                Point::new(0.5, 0.0),
                Point::new(1.0, 1.0),
            ],
            vec![Point::new(0.0, 0.6), Point::new(1.0, 0.6)],
        ]));
        let typed = bake_ink(Ink::Typed {
            text: "Brian".into(),
            font: crate::signature::HAND_TAG.into(),
        });

        let inked = |b: &Baked, x0: u32, y0: u32, x1: u32, y1: u32| {
            (y0..y1)
                .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                .filter(|(x, y)| px(b, *x, *y)[0] < 120)
                .count()
        };
        for (what, baked) in [("drawn", &drawn), ("typed", &typed)] {
            assert_eq!(baked.width, 240);
            // Ink inside the box…
            assert!(
                inked(baked, 40, 60, 200, 100) > 40,
                "{what}: nothing was written"
            );
            // …and paper everywhere else. A signature that bled outside its own
            // rectangle would be one the handles lie about.
            assert_eq!(inked(baked, 0, 0, 240, 58), 0, "{what}: ink above the box");
            assert_eq!(inked(baked, 0, 103, 240, 160), 0, "{what}: ink below");
            assert_eq!(inked(baked, 0, 0, 37, 160), 0, "{what}: ink to the left");
            assert_eq!(
                inked(baked, 203, 0, 240, 160),
                0,
                "{what}: ink to the right"
            );
        }
        // The drawn one's apex is the top of the caret, in the middle of the
        // box's top edge — the unit box really is mapped onto the rectangle.
        assert!(
            inked(&drawn, 110, 60, 130, 68) > 0,
            "the apex is not at the top"
        );

        // …and a signature with nothing in it is a slip of the hand, not an op.
        assert!(AnnotOp::Signature {
            rect,
            angle: 0.0,
            ink: Ink::Drawn(Vec::new()),
            color: PALETTE[6].1,
        }
        .is_degenerate());
    }

    /// A turned rectangle lands where it is turned to, and not where it was
    /// drawn — the bake's half of "the file is what the screen showed".
    #[test]
    fn a_turned_box_bakes_turned() {
        use std::f32::consts::FRAC_PI_2;
        // A wide, short box in the middle of a square canvas. Turned a quarter
        // turn it becomes a tall, narrow one about the same center, so the two
        // orientations swap which pixels they cover.
        let rect = Rect {
            x0: 20.0,
            y0: 45.0,
            x1: 80.0,
            y1: 55.0,
        };
        let style = Style {
            color: PALETTE[0].1,
            width: 3.0,
        };
        let bake_at = |angle: f32| {
            let doc = EditDoc {
                annots: vec![AnnotOp::Rect { rect, style, angle }.into()],
                ..Default::default()
            };
            bake(100, 100, &canvas(100, 100, 130), Orientation::Normal, &doc).unwrap()
        };
        let flat = bake_at(0.0);
        let turned = bake_at(FRAC_PI_2);
        let red = PALETTE[0].1;
        // The left edge of the upright box is red; after a quarter turn that
        // point is inside nothing at all.
        assert_eq!(px(&flat, 20, 50), red);
        assert_eq!(px(&turned, 20, 50)[0], 130);
        // …and the top edge of the *turned* box is where the left edge went.
        assert_eq!(px(&turned, 50, 20), red);
        assert_eq!(px(&flat, 50, 20)[0], 130);
    }

    /// The mosaic follows the turn too — and only mosaics what is inside it,
    /// which is the part a rotated region makes easy to get wrong.
    #[test]
    fn a_turned_mosaic_covers_only_the_turned_region() {
        use std::f32::consts::FRAC_PI_4;
        // A canvas of vertical stripes, so any averaging is visible.
        let mut src = Vec::new();
        for _ in 0..100 {
            for x in 0..100u32 {
                let v = if x % 2 == 0 { 40 } else { 220 };
                src.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let rect = Rect {
            x0: 30.0,
            y0: 30.0,
            x1: 70.0,
            y1: 70.0,
        };
        let doc = EditDoc {
            annots: vec![AnnotOp::Pixelate {
                rect,
                block: 8.0,
                angle: FRAC_PI_4,
            }
            .into()],
            ..Default::default()
        };
        let baked = bake(100, 100, &src, Orientation::Normal, &doc).unwrap();
        // The middle is inside the region however it is turned: averaged, so
        // neither of the two stripe values.
        let mid = px(&baked, 50, 50)[0];
        assert!(mid > 60 && mid < 200, "{mid} is not an average");
        // A corner of the *upright* rectangle is outside the turned one, and
        // has to be untouched.
        assert_eq!(px(&baked, 32, 32)[0], 40);
        // …as is everything outside both. (Even columns are the dark stripe.)
        assert_eq!(px(&baked, 6, 6)[0], 40);
    }

    /// A note no font can draw lays out as an empty tree, with no error from
    /// usvg: that is what `draw_text` checks for.
    #[test]
    fn text_no_font_draws_is_noticed() {
        use resvg::usvg;
        let svg = |text: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><text x="2" y="20" font-size="16">{text}</text></svg>"#
            )
        };
        // No fonts at all: usvg drops the text and reports nothing.
        let bare = usvg::Options::default();
        let tree = usvg::Tree::from_str(&svg("note"), &bare).expect("parses");
        assert!(draws_nothing(&tree, "note"));
        // Nothing to show is not a missing font.
        let tree = usvg::Tree::from_str(&svg(" "), &bare).expect("parses");
        assert!(!draws_nothing(&tree, " "));
        // With the app's fonts the same note puts ink down.
        let fonts = usvg::Options {
            fontdb: crate::vector::svg::fonts(),
            ..Default::default()
        };
        let family = crate::vector::svg::bold_sans_family().unwrap_or_else(|| "sans-serif".into());
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><text x="2" y="20" font-family="{family}" font-size="16">note</text></svg>"#
        );
        let tree = usvg::Tree::from_str(&svg, &fonts).expect("parses");
        assert!(!draws_nothing(&tree, "note"));
    }

    /// A text annotation that cannot be drawn fails the save, and nothing is
    /// written: a file without the note would be a save that lied. A control
    /// character is one that no XML parser takes. An empty note has nothing
    /// to draw and is still skipped.
    #[test]
    fn a_note_that_cannot_be_drawn_fails_the_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("shot-v1.png");
        let src = vec![128u8; 40 * 40 * 4];
        let note = |text: &str| EditDoc {
            annots: vec![AnnotOp::Text {
                at: Point::new(4.0, 4.0),
                text: text.into(),
                color: PALETTE[0].1,
                size: 16.0,
            }
            .into()],
            ..Default::default()
        };
        let err = save(
            &dest,
            Format::Png,
            40,
            40,
            &src,
            Orientation::Normal,
            &note("bad \u{1} note"),
        )
        .expect_err("the note cannot be drawn");
        assert!(
            err.to_string()
                .contains("could not draw the text annotation"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("list").count(),
            0,
            "a failed save wrote something"
        );
        save(
            &dest,
            Format::Png,
            40,
            40,
            &src,
            Orientation::Normal,
            &note("   "),
        )
        .expect("an empty note is nothing to draw");
    }

    /// The finish is step 1: the vignette frames the **crop** — found back in
    /// source pixels through the file's tag and the edit's turn — and the
    /// annotations are drawn over it afterwards, untouched by it.
    #[test]
    fn the_vignette_frames_the_crop_and_never_the_annotations() {
        let (w, h) = (160u32, 100u32);
        let src = canvas(w, h, 150);
        // On screen: the tag's quarter turn with a mirror on top — 100 × 160.
        let crop = Rect {
            x0: 10.0,
            y0: 20.0,
            x1: 70.0,
            y1: 140.0,
        };
        let ink = [0, 0, 255, 255];
        let mark = AnnotOp::Rect {
            rect: Rect {
                x0: 20.0,
                y0: 30.0,
                x1: 40.0,
                y1: 50.0,
            },
            style: Style {
                color: ink,
                width: 4.0,
            },
            angle: 0.0,
        };
        let doc = |vignette: f64| EditDoc {
            annots: vec![mark.clone().into()],
            crop: Some(crop),
            orient: Orientation::FlipH,
            grade: GradeParams {
                exposure: 0.3,
                ..GradeParams::default()
            },
            finish: crate::grade::Finish {
                vignette,
                pop: 0.0,
                ..Default::default()
            },
            ..EditDoc::default()
        };
        let plain = bake(w, h, &src, Orientation::Rotate90, &doc(0.0)).unwrap();
        let dark = bake(w, h, &src, Orientation::Rotate90, &doc(-1.0)).unwrap();
        assert_eq!((dark.width, dark.height), (60, 120));

        // The crop's center is the vignette's center.
        assert_eq!(px(&dark, 30, 60), px(&plain, 30, 60));
        // Its four corners are the frame's corners: alike, and darker.
        let corners = [(0, 0), (59, 0), (0, 119), (59, 119)].map(|(x, y)| px(&dark, x, y));
        for c in corners {
            assert_eq!(c, corners[0]);
        }
        assert!(corners[0][0] < px(&plain, 0, 0)[0]);
        // The rectangle's left edge is well into the falloff — two thirds of
        // the way to the corner — and is still exactly the ink it was drawn in.
        assert_eq!(px(&dark, 10, 20), ink);
        assert_eq!(px(&plain, 10, 20), ink);
        assert!(
            px(&dark, 6, 20)[0] < px(&plain, 6, 20)[0],
            "beside it is darker"
        );
    }

    // ── Straighten ──────────────────────────────────────────────────────────

    /// A picture with something in every pixel: a gradient both ways, a hard
    /// edge, and some alpha, so a resample that moved anything would show.
    fn busy(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let edge = if x * 3 > w { 200 } else { 30 };
                out.extend_from_slice(&[
                    (x * 255 / w.max(1)) as u8,
                    (y * 255 / h.max(1)) as u8,
                    edge,
                    if (x + y) % 7 == 0 { 128 } else { 255 },
                ]);
            }
        }
        out
    }

    /// **Level, the bake is what it always was.** The pipeline before the
    /// straighten existed, spelled out step by step — upright frame, grade,
    /// orient, annotate, crop — and the bake of a document whose straighten
    /// is zero agree to the byte, through a crop, a turn, a vignette and a
    /// mark.
    #[test]
    fn a_level_bake_is_byte_identical_to_the_bake_before_the_straighten() {
        let (w, h) = (90u32, 70u32);
        let src = busy(w, h);
        let doc = EditDoc {
            annots: vec![AnnotOp::Rect {
                rect: Rect {
                    x0: 12.0,
                    y0: 9.0,
                    x1: 40.0,
                    y1: 33.0,
                },
                style: Style {
                    color: PALETTE[0].1,
                    width: 3.0,
                },
                angle: 0.3,
            }
            .into()],
            crop: Some(Rect {
                x0: 5.4,
                y0: 7.0,
                x1: 61.0,
                y1: 80.6,
            }),
            orient: Orientation::Rotate90,
            grade: GradeParams {
                exposure: 0.4,
                contrast: 1.2,
                ..GradeParams::default()
            },
            finish: crate::grade::Finish {
                vignette: -0.6,
                ..Default::default()
            },
            ..EditDoc::default()
        };
        let o = Orientation::FlipV.then(doc.orient);
        let frame = crate::grade::Frame::new(w, h, o, doc.crop);
        let graded =
            crate::grade::grade_still(Source::Srgb(&src), w, h, &doc.grade, &doc.finish, frame);
        let (dw, dh, turned) = orient(w, h, &graded, o);
        let drawn = rasterize(dw, dh, turned, &doc.ops_at(None)).unwrap();
        let (x, y, cw, ch) = doc.crop.unwrap().to_pixels(dw, dh);
        let mut want = Vec::new();
        for row in y..y + ch {
            let start = ((row * dw + x) * 4) as usize;
            want.extend_from_slice(&drawn[start..start + cw as usize * 4]);
        }
        let got = bake(w, h, &src, Orientation::FlipV, &doc).unwrap();
        assert_eq!((got.width, got.height), (cw, ch));
        assert!(got.rgba == want, "a level bake moved a byte");
        // And with no crop, the whole picture, untouched by any resample.
        let plain = EditDoc::default();
        assert_eq!(
            bake(w, h, &src, Orientation::Normal, &plain).unwrap().rgba,
            src
        );
    }

    /// The darkest row of `baked` in each column, to a fraction of a pixel —
    /// where a dark line crosses that column.
    fn line_through(baked: &Baked) -> Vec<(f64, f64)> {
        let (w, h) = (baked.width, baked.height);
        (w / 8..w - w / 8)
            .filter_map(|x| {
                let (mut sum, mut weight) = (0.0f64, 0.0f64);
                for y in 0..h {
                    let ink = 255.0 - px(baked, x, y)[0] as f64;
                    if ink > 40.0 {
                        sum += y as f64 * ink;
                        weight += ink;
                    }
                }
                (weight > 0.0).then(|| (x as f64, sum / weight))
            })
            .collect()
    }

    /// The least-squares slope of a set of points, as an angle in degrees.
    fn slope_degrees(points: &[(f64, f64)]) -> f64 {
        let n = points.len() as f64;
        let (mx, my) = points
            .iter()
            .fold((0.0, 0.0), |(a, b), (x, y)| (a + x / n, b + y / n));
        let (num, den) = points.iter().fold((0.0, 0.0), |(a, b), (x, y)| {
            (a + (x - mx) * (y - my), b + (x - mx) * (x - mx))
        });
        (num / den).atan().to_degrees()
    }

    /// A horizon photographed at a tilt, drawn as an anti-aliased dark line
    /// on white: measured with the level, straightened by what it measures,
    /// and baked — it comes out level to a tenth of a degree, through a
    /// quarter turn of the file's own as well.
    #[test]
    fn a_tilted_line_bakes_level() {
        let (w, h) = (600u32, 400u32);
        for tilt in [4.0f64, -6.5, 17.2] {
            for file in [Orientation::Normal, Orientation::Rotate270] {
                let (dw, dh) = file.apply_to_size(w, h);
                // The line, on screen: through the center, falling `tilt`
                // degrees to the right.
                let (s, c) = tilt.to_radians().sin_cos();
                let mut shown = vec![0u8; (dw * dh * 4) as usize];
                for y in 0..dh {
                    for x in 0..dw {
                        let (px_, py_) = (
                            x as f64 + 0.5 - dw as f64 / 2.0,
                            y as f64 + 0.5 - dh as f64 / 2.0,
                        );
                        let d = (py_ * c - px_ * s).abs();
                        let v = (255.0 * (1.0 - (-(d * d) / 4.0).exp())).round() as u8;
                        let i = ((y * dw + x) * 4) as usize;
                        shown[i..i + 4].copy_from_slice(&[v, v, v, 255]);
                    }
                }
                // The file holds it un-turned: the inverse of the tag.
                let (sw, sh, stored) = orient(dw, dh, &shown, file.inverse());
                assert_eq!((sw, sh), (w, h));
                let correction = crate::edit::level_correction(c * 100.0, s * 100.0);
                assert!((correction + tilt).abs() <= 0.05, "{tilt}: {correction}");
                let mut doc = EditDoc::default();
                doc.set_straighten(correction, dw as f32, dh as f32);
                let baked = bake(w, h, &stored, file, &doc).unwrap();
                let angle = slope_degrees(&line_through(&baked));
                // The level reads to a tenth, so the line is level to the
                // rounding of the tilt to a tenth plus the measurement.
                assert!(
                    (angle - (tilt + correction)).abs() < 0.1,
                    "{tilt}° {file:?}: the line baked at {angle}°"
                );
                assert!(angle.abs() < 0.1, "{tilt}° {file:?}: {angle}°");
            }
        }
    }

    /// The output is the frame — the largest rectangle of the picture's own
    /// aspect inside the turn — and no corner of it is blank; with a crop it
    /// is the crop, at one source pixel to one output pixel.
    #[test]
    fn a_straightened_bake_is_the_frame_or_the_crop_with_no_blank_corners() {
        let (w, h) = (300u32, 200u32);
        for deg in [3.0, -7.5, 45.0] {
            let mut doc = EditDoc::default();
            doc.set_straighten(deg, w as f32, h as f32);
            let baked = bake(w, h, &canvas(w, h, 90), Orientation::Normal, &doc).unwrap();
            let f = doc.straightening(w as f32, h as f32).frame();
            let (_, _, fw, fh) = f.to_pixels(w, h);
            assert_eq!((baked.width, baked.height), (fw, fh), "{deg}°");
            // The aspect survives, to the rounding of a pixel.
            let aspect = baked.width as f64 / baked.height as f64;
            assert!(
                (aspect - 1.5).abs() < 1.5 * 2.0 / baked.height as f64,
                "{deg}°: {aspect}"
            );
            for (x, y) in [(0, 0), (fw - 1, 0), (0, fh - 1), (fw - 1, fh - 1)] {
                assert_eq!(
                    px(&baked, x, y),
                    [90, 90, 90, 255],
                    "{deg}°: a blank corner at {x},{y}"
                );
            }
            let crop = Rect {
                x0: f.x0 + 10.0,
                y0: f.y0 + 5.0,
                x1: f.x0 + 110.0,
                y1: f.y0 + 65.0,
            };
            doc.crop = Some(crop);
            let cropped = bake(w, h, &canvas(w, h, 90), Orientation::Normal, &doc).unwrap();
            assert_eq!((cropped.width, cropped.height), (100, 60), "{deg}°");
        }
    }

    /// A transparent pixel's color is not the picture's: it must not bleed
    /// into the opaque edge next to it when the two are resampled together.
    #[test]
    fn a_straighten_does_not_bleed_the_color_of_transparent_pixels() {
        let (w, h) = (120u32, 80u32);
        let mut src = Vec::new();
        for _ in 0..h {
            for x in 0..w {
                // Left: invisible red. Right: opaque blue.
                src.extend_from_slice(&if x < w / 2 {
                    [255, 0, 0, 0]
                } else {
                    [0, 0, 255, 255]
                });
            }
        }
        let mut doc = EditDoc::default();
        doc.set_straighten(9.0, w as f32, h as f32);
        let baked = bake(w, h, &src, Orientation::Normal, &doc).unwrap();
        let mut edge = 0;
        for p in baked.rgba.as_chunks::<4>().0 {
            if p[3] > 0 {
                assert!(p[0] <= 1, "red bled into {p:?}");
            }
            edge += (p[3] > 0 && p[3] < 255) as usize;
        }
        assert!(edge > 0, "the edge was resampled");
    }

    /// Catmull-Rom overshoots a hard edge — by up to 9/32 of the step in two
    /// dimensions, past white on the bright side and past black on the dark —
    /// and the overshoot is **clamped**, never wrapped: a bright edge that
    /// came out as a black speck beside it (or a dark one as a white speck)
    /// is what a byte cast without the clamp would make, and a JPEG's own
    /// ringing would hide it in the file while a lossless preview showed it.
    ///
    /// The source is all edges: blocks of 20 and 250 with lone bright pixels
    /// in the dark ones, and green the inverse of red. Every output pixel is
    /// checked against an independent sum of its sixteen taps — the same
    /// mapping, weights written out again here — and against the bounds of
    /// those taps.
    #[test]
    fn a_hard_edge_resampled_at_an_angle_is_clamped_not_wrapped() {
        let (w, h) = (160u32, 120u32);
        let mut src = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let block = (x / 7 + y / 5) % 2 == 0;
                let dot = x % 11 == 5 && y % 9 == 4;
                let v: u8 = if block || dot { 250 } else { 20 };
                src.extend_from_slice(&[v, 255 - v + 15, 128, 255]);
            }
        }
        let weights = |t: f64| {
            [
                (-t * t * t + 2.0 * t * t - t) / 2.0,
                (3.0 * t * t * t - 5.0 * t * t + 2.0) / 2.0,
                (-3.0 * t * t * t + 4.0 * t * t + t) / 2.0,
                (t * t * t - t * t) / 2.0,
            ]
        };
        let (mut over, mut under) = (0, 0);
        for g in [
            crate::edit::Geometry {
                degrees: 7.3,
                ..Default::default()
            },
            crate::edit::Geometry {
                degrees: -2.0,
                vertical: 60.0,
                horizontal: 0.0,
            },
        ] {
            let mut doc = EditDoc::default();
            doc.set_geometry(g, w as f32, h as f32);
            let baked = bake(w, h, &src, Orientation::Normal, &doc).unwrap();
            let m = doc.straightening(w as f32, h as f32).to_display_matrix();
            let (x0, y0, cw, ch) = doc.crop_or_full(w, h).to_grid_pixels();
            assert_eq!((baked.width, baked.height), (cw, ch), "{g:?}");
            for oy in 0..ch {
                for ox in 0..cw {
                    let (gx, gy) = ((x0 + ox as i64) as f64 + 0.5, (y0 + oy as i64) as f64 + 0.5);
                    let hw = m[6] * gx + m[7] * gy + m[8];
                    let fx = (m[0] * gx + m[1] * gy + m[2]) / hw - 0.5;
                    let fy = (m[3] * gx + m[4] * gy + m[5]) / hw - 0.5;
                    let (wx, wy) = (weights(fx - fx.floor()), weights(fy - fy.floor()));
                    let tap = |i: usize, j: usize| {
                        let x = (fx.floor() as i64 - 1 + i as i64).clamp(0, w as i64 - 1);
                        let y = (fy.floor() as i64 - 1 + j as i64).clamp(0, h as i64 - 1);
                        ((y * w as i64 + x) * 4) as usize
                    };
                    let got = px(&baked, ox, oy);
                    for c in 0..3 {
                        let (mut sum, mut lo, mut hi) = (0.0, 255.0f64, 0.0f64);
                        for j in 0..4 {
                            for i in 0..4 {
                                let v = src[tap(i, j) + c] as f64;
                                sum += wx[i] * wy[j] * v;
                                lo = lo.min(v);
                                hi = hi.max(v);
                            }
                        }
                        let v = got[c] as f64;
                        let at = format!(
                            "{g:?} at {ox},{oy} channel {c}: {got:?}, the taps sum to {sum:.1}"
                        );
                        // The overshoot is the filter's, never more.
                        let slack = (hi - lo) * 9.0 / 32.0 + 1.0;
                        assert!(v >= lo - slack && v <= hi + slack, "{at}");
                        // …and past either end it is the end.
                        assert!((v - sum.round().clamp(0.0, 255.0)).abs() <= 1.0, "{at}");
                        over += (sum > 255.5) as usize;
                        under += (sum < -0.5) as usize;
                    }
                }
            }
        }
        // The edges really were hard enough to overshoot both ends.
        assert!(
            over > 0 && under > 0,
            "{over} past white, {under} past black"
        );
    }

    /// A mark is drawn in the straightened grid and lands in the output at
    /// its place less the frame's origin — upright, over the turned picture.
    #[test]
    fn a_mark_on_a_straightened_picture_lands_where_it_was_drawn() {
        let (w, h) = (300u32, 200u32);
        let mut doc = EditDoc::default();
        doc.set_straighten(-5.0, w as f32, h as f32);
        let f = doc.straightening(w as f32, h as f32).frame();
        let ink = [0, 0, 255, 255];
        doc.annots.push(
            AnnotOp::Highlight {
                rect: Rect {
                    x0: 100.0,
                    y0: 80.0,
                    x1: 140.0,
                    y1: 120.0,
                },
                color: ink,
                angle: 0.0,
            }
            .into(),
        );
        let baked = bake(w, h, &canvas(w, h, 255), Orientation::Normal, &doc).unwrap();
        let (x0, y0, _, _) = f.to_pixels(w, h);
        let inside = px(&baked, 120 - x0, 100 - y0);
        let outside = px(&baked, 90 - x0, 100 - y0);
        assert!(
            inside[2] > inside[0],
            "the mark is not where it was drawn: {inside:?}"
        );
        assert_eq!(outside, [255, 255, 255, 255]);
    }

    // ── Keystone ────────────────────────────────────────────────────────────

    /// A smooth picture — two gradients and a slow ripple — that a resample
    /// reproduces to within its rounding wherever its samples fall the same.
    fn smooth(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let (u, v) = (x as f64 / w as f64, y as f64 / h as f64);
                let r = 128.0 + 100.0 * (u * 7.0).sin() * (v * 5.0).cos();
                out.extend_from_slice(&[r as u8, (u * 255.0) as u8, (v * 255.0) as u8, 255]);
            }
        }
        out
    }

    /// The perspective walk is the turn's walk when it is handed a turn: the
    /// same samples, to the rounding — so the general path cannot have
    /// drifted from the one every straightened bake has gone through.
    #[test]
    fn the_keystone_resample_of_a_turn_is_the_turns() {
        let (w, h) = (240u32, 160u32);
        let src = busy(w, h);
        for deg in [3.0, -17.5, 45.0] {
            let turn = crate::edit::Straighten::new(deg, w as f32, h as f32);
            let (x, y, cw, ch) = turn.frame().to_grid_pixels();
            let walked = straighten_into(w, h, &src, &turn, (x, y, cw, ch));
            let general = keystone_into(
                &src,
                (w as usize, h as usize),
                &turn,
                (x, y, cw as usize, ch as usize),
                vec![0u8; (cw * ch * 4) as usize],
            );
            let worst = walked
                .iter()
                .zip(&general)
                .map(|(a, b)| a.abs_diff(*b))
                .max();
            assert!(worst <= Some(1), "{deg}°: {worst:?}");
        }
    }

    /// Converging verticals — a facade photographed with the camera tilted
    /// up, drawn as anti-aliased dark lines that are vertical in the corrected
    /// picture — come out of the bake parallel and plumb, to 0.2°, at the
    /// keystone they were photographed with; the frame has no blank corner.
    #[test]
    fn converging_verticals_bake_plumb() {
        let (w, h) = (600u32, 400u32);
        for truth in [
            crate::edit::Geometry {
                vertical: 35.0,
                ..Default::default()
            },
            crate::edit::Geometry {
                degrees: 2.0,
                vertical: -20.0,
                horizontal: 15.0,
            },
        ] {
            let t = crate::edit::Straighten::of(truth, w as f32, h as f32);
            let lines = [150.0f64, 300.0, 450.0];
            let mut photo = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    let (qx, _) = t.to_straight_f64(x as f64 + 0.5, y as f64 + 0.5);
                    let d = lines
                        .iter()
                        .map(|l| (qx - l).abs())
                        .fold(f64::MAX, f64::min);
                    let v = (255.0 * (1.0 - (-(d * d) / 4.0).exp())).round() as u8;
                    let i = ((y * w + x) * 4) as usize;
                    photo[i..i + 4].copy_from_slice(&[v, v, v, 255]);
                }
            }
            // Measured on the photo, the outer lines lean, and not alike.
            let lean = |img: &Baked, at: f64| {
                let points: Vec<(f64, f64)> = (img.height / 10..img.height - img.height / 10)
                    .filter_map(|y| {
                        let (mut sum, mut weight) = (0.0, 0.0);
                        let lo = (at - 40.0).max(0.0) as u32;
                        let hi = ((at + 40.0) as u32).min(img.width);
                        for x in lo..hi {
                            let ink = 255.0 - px(img, x, y)[0] as f64;
                            if ink > 40.0 {
                                sum += x as f64 * ink;
                                weight += ink;
                            }
                        }
                        (weight > 0.0).then(|| (y as f64, sum / weight))
                    })
                    .collect();
                slope_degrees(&points)
            };
            let raw = Baked {
                width: w,
                height: h,
                rgba: photo.clone(),
            };
            assert!(
                (lean(&raw, 150.0) - lean(&raw, 450.0)).abs() > 1.0,
                "{truth:?}"
            );
            let mut doc = EditDoc::default();
            doc.set_geometry(truth, w as f32, h as f32);
            let baked = bake(w, h, &photo, Orientation::Normal, &doc).unwrap();
            let f = doc.straightening(w as f32, h as f32).frame();
            let (x0, _, fw, fh) = f.to_pixels(w, h);
            assert_eq!((baked.width, baked.height), (fw, fh));
            for l in lines {
                let angle = lean(&baked, l - x0 as f64);
                assert!(
                    angle.abs() < 0.2,
                    "{truth:?}: the line at {l} leans {angle}°"
                );
            }
            assert!(baked.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        }
    }

    /// The bake of a keystoned picture is the frame, at the frame's size, with
    /// no blank corner — and a crop in it is the crop, at its own size.
    #[test]
    fn a_keystoned_bake_is_the_frame_or_the_crop_with_no_blank_corners() {
        let (w, h) = (300u32, 200u32);
        for (deg, v, k) in [
            (0.0, 40.0, 0.0),
            (0.0, 0.0, -30.0),
            (3.0, 25.0, 0.0),
            (-8.0, -60.0, 45.0),
        ] {
            let mut doc = EditDoc::default();
            let g = crate::edit::Geometry {
                degrees: deg,
                vertical: v,
                horizontal: k,
            };
            doc.set_geometry(g, w as f32, h as f32);
            let baked = bake(w, h, &canvas(w, h, 90), Orientation::Normal, &doc).unwrap();
            let f = doc.straightening(w as f32, h as f32).frame();
            let (_, _, fw, fh) = f.to_pixels(w, h);
            assert_eq!((baked.width, baked.height), (fw, fh), "{g:?}");
            assert!(fw < w && fh < h, "{g:?}: never more pixels than the source");
            for p in baked.rgba.as_chunks::<4>().0 {
                assert_eq!(*p, [90, 90, 90, 255], "{g:?}: a blank pixel");
            }
            doc.crop = Some(Rect {
                x0: f.x0 + 10.0,
                y0: f.y0 + 5.0,
                x1: f.x0 + 110.0,
                y1: f.y0 + 65.0,
            });
            let cropped = bake(w, h, &canvas(w, h, 90), Orientation::Normal, &doc).unwrap();
            assert_eq!((cropped.width, cropped.height), (100, 60), "{g:?}");
        }
    }

    /// A crop pushed off the center of a strongly keystoned picture — into
    /// a corner of the outline, and along its top past the grid's own edge —
    /// bakes the part of the source the outline says it covers: every output
    /// pixel center goes back to a point on the source, and reads what is
    /// there. The source is a ramp whose red is its column and whose green is
    /// its row, which Catmull-Rom reproduces exactly, so each pixel names
    /// where it was read from.
    #[test]
    fn an_off_center_crop_of_a_keystoned_picture_bakes_what_it_covers() {
        let (w, h) = (256u32, 192u32);
        let mut ramp = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                ramp.extend_from_slice(&[x as u8, y as u8, 128, 255]);
            }
        }
        for g in [
            crate::edit::Geometry {
                vertical: 60.0,
                ..Default::default()
            },
            crate::edit::Geometry {
                degrees: 10.0,
                vertical: 60.0,
                horizontal: -25.0,
            },
        ] {
            let t = crate::edit::Straighten::of(g, w as f32, h as f32);
            let o = t.outline();
            // Pushed as far as it goes toward the top left, and a wide strip
            // along the top.
            let (hw, hh) = (40.0, 22.0);
            let corner = crate::edit::nearest_in(&o.centers(hw, hh), (-1e4, -1e4)).unwrap();
            let top = o.bounds().y0 as f64;
            let strip = crate::edit::nearest_in(&o.centers(110.0, 12.0), (128.0, top)).unwrap();
            for ((cx, cy), (ex, ey)) in [(corner, (hw, hh)), (strip, (110.0, 12.0))] {
                let crop = Rect {
                    x0: (cx - ex) as f32,
                    y0: (cy - ey) as f32,
                    x1: (cx + ex) as f32,
                    y1: (cy + ey) as f32,
                };
                assert!(o.holds(crop), "{g:?}: {crop:?}");
                let doc = EditDoc {
                    crop: Some(crop),
                    straighten: g.degrees,
                    keystone_v: g.vertical,
                    keystone_h: g.horizontal,
                    ..EditDoc::default()
                };
                let baked = bake(w, h, &ramp, Orientation::Normal, &doc).unwrap();
                let (x0, y0, cw, ch) = crop.to_grid_pixels();
                assert_eq!((baked.width, baked.height), (cw, ch), "{g:?}");
                for j in 0..ch {
                    for i in 0..cw {
                        let (gx, gy) = ((x0 + i as i64) as f64 + 0.5, (y0 + j as i64) as f64 + 0.5);
                        let (sx, sy) = t.to_display_f64(gx, gy);
                        let slack = 0.05;
                        assert!(
                            sx >= -slack
                                && sy >= -slack
                                && sx <= w as f64 + slack
                                && sy <= h as f64 + slack,
                            "{g:?}: output ({i}, {j}) reads ({sx}, {sy}), off the source"
                        );
                        let p = px(&baked, i, j);
                        assert_eq!(p[3], 255, "{g:?}: a blank pixel at ({i}, {j})");
                        // Away from the source's edge, where the taps are
                        // clamped, the ramp says where the sample was.
                        let (fx, fy) = (sx - 0.5, sy - 0.5);
                        if fx > 2.0 && fy > 2.0 && fx < w as f64 - 3.0 && fy < h as f64 - 3.0 {
                            assert!(
                                (p[0] as f64 - fx).abs() <= 1.0,
                                "{g:?}: ({i}, {j}) red {} for {fx}",
                                p[0]
                            );
                            assert!(
                                (p[1] as f64 - fy).abs() <= 1.0,
                                "{g:?}: ({i}, {j}) green {} for {fy}",
                                p[1]
                            );
                        }
                    }
                }
            }
            // Unturned, the strip is above the grid: the crop overhangs it,
            // as it may.
            if g.degrees == 0.0 {
                assert!(strip.1 - 12.0 < 0.0, "{g:?}: {strip:?}");
            }
        }
    }

    /// Level, the bake of a crop is the pixels under it, copied — the path a
    /// crop has always taken, which nothing about the outline touches.
    #[test]
    fn a_level_crop_bakes_the_pixels_under_it() {
        let (w, h) = (120u32, 80u32);
        let src = busy(w, h);
        let crop = Rect {
            x0: 13.0,
            y0: 7.0,
            x1: 101.0,
            y1: 66.0,
        };
        let doc = EditDoc {
            crop: Some(crop),
            ..EditDoc::default()
        };
        let baked = bake(w, h, &src, Orientation::Normal, &doc).unwrap();
        let mut want = Vec::new();
        for y in 7..66u32 {
            let start = ((y * w + 13) * 4) as usize;
            want.extend_from_slice(&src[start..start + 88 * 4]);
        }
        assert_eq!((baked.width, baked.height), (88, 59));
        assert_eq!(baked.rgba, want);
    }

    /// A picture keystoned and then turned or flipped bakes to the picture
    /// baked and then turned or flipped, to the resample's rounding.
    #[test]
    fn a_keystoned_picture_turned_then_baked_is_baked_then_turned() {
        let (w, h) = (180u32, 120u32);
        let src = smooth(w, h);
        let start = EditDoc {
            straighten: 3.0,
            keystone_v: 30.0,
            keystone_h: -20.0,
            ..EditDoc::default()
        };
        let first = bake(w, h, &src, Orientation::Normal, &start).unwrap();
        for o in [
            Orientation::Rotate90,
            Orientation::Rotate180,
            Orientation::FlipH,
            Orientation::Transpose,
        ] {
            let (tw, th, want) = orient(first.width, first.height, &first.rgba, o);
            let mut doc = start.clone();
            doc.reorient(o, w as f32, h as f32);
            let got = bake(w, h, &src, Orientation::Normal, &doc).unwrap();
            assert_eq!((got.width, got.height), (tw, th), "{o:?}");
            let worst = got
                .rgba
                .iter()
                .zip(&want)
                .map(|(a, b)| a.abs_diff(*b))
                .max();
            assert!(worst <= Some(2), "{o:?}: {worst:?}");
        }
    }

    /// Keystones set and taken back to zero leave a document whose bake is
    /// the bake it had before, to the byte.
    #[test]
    fn a_keystone_taken_back_to_zero_bakes_as_before() {
        let (w, h) = (90u32, 70u32);
        let src = busy(w, h);
        let mut doc = EditDoc::default();
        doc.set_straighten(6.0, w as f32, h as f32);
        let before = bake(w, h, &src, Orientation::Normal, &doc).unwrap();
        let mut keyed = doc.clone();
        keyed.set_geometry(
            crate::edit::Geometry {
                degrees: 6.0,
                vertical: 50.0,
                horizontal: -10.0,
            },
            w as f32,
            h as f32,
        );
        assert_ne!(
            bake(w, h, &src, Orientation::Normal, &keyed).unwrap().rgba,
            before.rgba
        );
        keyed.set_geometry(crate::edit::Geometry::rotation(6.0), w as f32, h as f32);
        assert!(bake(w, h, &src, Orientation::Normal, &keyed).unwrap().rgba == before.rgba);
    }

    /// The video bake's entry point: annotating a *region* of the picture must
    /// land the same pixels as annotating the whole of it and then cropping —
    /// the invariant that lets the frame walk crop on the GPU and annotate on
    /// the CPU without the two orders disagreeing.
    #[test]
    fn annotating_a_region_matches_annotating_and_then_cropping() {
        let crop = Rect {
            x0: 20.0,
            y0: 10.0,
            x1: 80.0,
            y1: 70.0,
        };
        let op = AnnotOp::Rect {
            rect: Rect {
                x0: 30.0,
                y0: 20.0,
                x1: 70.0,
                y1: 50.0,
            },
            style: Style {
                color: [0, 0, 255, 255],
                width: 4.0,
            },
            angle: 0.0,
        };
        let mut edit = EditDoc::default();
        edit.annots.push(op.clone().into());
        edit.crop = Some(crop);
        let whole = bake(100, 100, &canvas(100, 100, 130), Orientation::Normal, &edit).unwrap();
        assert_eq!((whole.width, whole.height), (60, 60));

        // The same picture, cropped first: the region the frame shader would
        // have handed back, then annotated with the origin subtracted.
        let mut region = Vec::with_capacity(60 * 60 * 4);
        let src = canvas(100, 100, 130);
        for y in 10..70usize {
            let start = (y * 100 + 20) * 4;
            region.extend_from_slice(&src[start..start + 60 * 4]);
        }
        let region = annotate_region(60, 60, region, 20, 10, &[&op]).unwrap();
        assert_eq!(region, whole.rgba);
        // …and it really drew something: the box's top edge is in there.
        assert!(region[((10 * 60 + 30) * 4) + 2] > 200);
    }

    /// Nothing to draw is the buffer back, untouched and uncopied.
    #[test]
    fn annotating_a_region_with_no_ops_is_the_identity() {
        let src = canvas(8, 4, 77);
        assert_eq!(annotate_region(8, 4, src.clone(), 3, 1, &[]).unwrap(), src);
    }

    #[test]
    fn an_empty_edit_is_the_source_buffer() {
        let src = canvas(8, 4, 130);
        let baked = bake(8, 4, &src, Orientation::Normal, &EditDoc::default()).unwrap();
        assert_eq!((baked.width, baked.height), (8, 4));
        assert_eq!(baked.rgba, src);
    }

    /// The headline annotation test (§6 M4): an arrow has to *be there*, at
    /// the coordinates it was given, in the color it was given.
    #[test]
    fn an_arrow_renders_non_blank_at_its_coordinates() {
        let mut edit = EditDoc::default();
        edit.annots.push(
            AnnotOp::Arrow {
                from: Point::new(10.0, 50.0),
                to: Point::new(90.0, 50.0),
                style: Style {
                    color: PALETTE[0].1, // red
                    width: 6.0,
                },
            }
            .into(),
        );
        let baked = bake(100, 100, &canvas(100, 100, 130), Orientation::Normal, &edit).unwrap();

        // The shaft, at its midpoint.
        let mid = px(&baked, 50, 50);
        assert!(mid[0] > 200 && mid[1] < 90, "shaft not red: {mid:?}");
        // The head, just behind the tip.
        let head = px(&baked, 86, 50);
        assert!(head[0] > 200 && head[1] < 90, "head not red: {head:?}");
        // The head is *wide* where the shaft is not: 6 px off-axis near the
        // base of the head is inside the triangle, and well off the shaft.
        let flare = px(&baked, 68, 56);
        assert!(flare[0] > 150, "head is not flared: {flare:?}");
        let off_shaft = px(&baked, 40, 56);
        assert_eq!(off_shaft, [130, 130, 130, 255], "shaft is too fat");
        // Untouched corner.
        assert_eq!(px(&baked, 2, 2), [130, 130, 130, 255]);
    }

    #[test]
    fn a_box_is_an_outline_and_a_highlight_is_a_wash() {
        let mut edit = EditDoc::default();
        edit.annots.push(
            AnnotOp::Rect {
                rect: Rect {
                    x0: 20.0,
                    y0: 20.0,
                    x1: 80.0,
                    y1: 60.0,
                },
                style: Style {
                    color: [0, 0, 255, 255],
                    width: 4.0,
                },
                angle: 0.0,
            }
            .into(),
        );
        let baked = bake(100, 100, &canvas(100, 100, 130), Orientation::Normal, &edit).unwrap();
        // On the edge: blue. Inside: untouched.
        assert!(px(&baked, 50, 20)[2] > 200, "{:?}", px(&baked, 50, 20));
        assert_eq!(px(&baked, 50, 40), [130, 130, 130, 255]);

        let mut edit = EditDoc::default();
        edit.annots.push(
            AnnotOp::Highlight {
                rect: Rect {
                    x0: 20.0,
                    y0: 20.0,
                    x1: 80.0,
                    y1: 60.0,
                },
                color: [255, 255, 0, 255],
                angle: 0.0,
            }
            .into(),
        );
        let baked = bake(100, 100, &canvas(100, 100, 130), Orientation::Normal, &edit).unwrap();
        let inside = px(&baked, 50, 40);
        // Tinted, but the picture still shows through.
        assert!(inside[0] > 140 && inside[2] < 120, "{inside:?}");
        assert_eq!(px(&baked, 50, 80), [130, 130, 130, 255]);
    }

    #[test]
    fn pixelate_flattens_its_region_and_nothing_else() {
        // A per-pixel gradient, so "flattened" is visible as "equal".
        let mut src = Vec::new();
        for y in 0..40u32 {
            for x in 0..40u32 {
                src.extend_from_slice(&[(x * 6) as u8, (y * 6) as u8, 40, 255]);
            }
        }
        let mut edit = EditDoc::default();
        edit.annots.push(
            AnnotOp::Pixelate {
                rect: Rect {
                    x0: 8.0,
                    y0: 8.0,
                    x1: 24.0,
                    y1: 24.0,
                },
                block: 8.0,
                angle: 0.0,
            }
            .into(),
        );
        let baked = bake(40, 40, &src, Orientation::Normal, &edit).unwrap();
        // Inside one block, every pixel is the same.
        let a = px(&baked, 9, 9);
        let b = px(&baked, 14, 14);
        assert_eq!(a, b, "block is not flat");
        // …and the next block over is different.
        assert_ne!(a, px(&baked, 20, 9));
        // Outside the region the gradient survives.
        assert_ne!(px(&baked, 30, 30), px(&baked, 31, 30));
    }

    #[test]
    fn crop_takes_the_rectangle_and_moves_the_origin() {
        let mut src = Vec::new();
        for y in 0..20u32 {
            for x in 0..20u32 {
                src.extend_from_slice(&[x as u8, y as u8, 0, 255]);
            }
        }
        let edit = EditDoc {
            crop: Some(Rect {
                x0: 5.0,
                y0: 4.0,
                x1: 15.0,
                y1: 12.0,
            }),
            ..Default::default()
        };
        let baked = bake(20, 20, &src, Orientation::Normal, &edit).unwrap();
        assert_eq!((baked.width, baked.height), (10, 8));
        assert_eq!(px(&baked, 0, 0), [5, 4, 0, 255]);
        assert_eq!(px(&baked, 9, 7), [14, 11, 0, 255]);
    }

    /// Annotations are drawn *before* the crop, so a crop trims them exactly
    /// as the preview shows it trimming them.
    #[test]
    fn a_crop_trims_annotations_rather_than_moving_them() {
        let edit = EditDoc {
            annots: vec![AnnotOp::Highlight {
                rect: Rect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 60.0,
                    y1: 100.0,
                },
                color: [255, 0, 0, 255],
                angle: 0.0,
            }
            .into()],
            crop: Some(Rect {
                x0: 40.0,
                y0: 0.0,
                x1: 100.0,
                y1: 100.0,
            }),
            ..Default::default()
        };
        let baked = bake(100, 100, &canvas(100, 100, 130), Orientation::Normal, &edit).unwrap();
        assert_eq!(baked.width, 60);
        // The first 20 columns of the crop are inside the highlight.
        assert!(px(&baked, 5, 50)[0] > 140);
        // …and the rest are not.
        assert_eq!(px(&baked, 40, 50), [130, 130, 130, 255]);
    }

    /// §6 M4: the saved file looks as displayed, so the orientation is in the
    /// pixels and the tag is gone.
    #[test]
    fn orientation_is_baked_into_the_pixels() {
        // A 4×2 image with a distinctive top-left pixel.
        let mut src = Vec::new();
        for y in 0..2u32 {
            for x in 0..4u32 {
                src.extend_from_slice(&[(x * 60) as u8, (y * 120) as u8, 7, 255]);
            }
        }
        let baked = bake(4, 2, &src, Orientation::Rotate90, &EditDoc::default()).unwrap();
        // A quarter turn clockwise swaps the axes.
        assert_eq!((baked.width, baked.height), (2, 4));
        // Source (0,0) — the black corner — lands top-right.
        assert_eq!(px(&baked, 1, 0), [0, 0, 7, 255]);
        // Source (3,0) lands bottom-right.
        assert_eq!(px(&baked, 1, 3), [180, 0, 7, 255]);
    }

    /// §6 M15: the **user's** rotation is the same kind of thing as the file's
    /// tag, so a rotate on top of a rotated file is one composed transform —
    /// and the bake is the only place that composition happens for a still.
    #[test]
    fn the_edits_rotation_composes_with_the_files_own() {
        let mut src = Vec::new();
        for y in 0..2u32 {
            for x in 0..4u32 {
                src.extend_from_slice(&[(x * 60) as u8, (y * 120) as u8, 7, 255]);
            }
        }
        let turned = EditDoc {
            orient: Orientation::Rotate90,
            ..EditDoc::default()
        };
        // A file already tagged 90° cw, turned another 90° by hand: a half turn,
        // which does not swap the axes.
        let baked = bake(4, 2, &src, Orientation::Rotate90, &turned).unwrap();
        assert_eq!((baked.width, baked.height), (4, 2));
        let half = bake(4, 2, &src, Orientation::Rotate180, &EditDoc::default()).unwrap();
        assert_eq!(baked.rgba, half.rgba, "90° + 90° is not a half turn");
        // …and a hand rotation on an untagged file is the tag's own answer.
        let plain = bake(4, 2, &src, Orientation::Normal, &turned).unwrap();
        let tagged = bake(4, 2, &src, Orientation::Rotate90, &EditDoc::default()).unwrap();
        assert_eq!(plain.rgba, tagged.rgba);
        assert_eq!((plain.width, plain.height), (2, 4));
    }

    /// **What you see is what you crop** (§6 M15). The crop rectangle is in the
    /// grid on screen — the *rotated* one — so a crop of a turned picture has
    /// to bake the pixels the screen was showing inside that rectangle, which
    /// is the same thing as turning the picture and then cutting the rectangle
    /// out of it.
    #[test]
    fn a_crop_of_a_rotated_picture_bakes_what_the_screen_showed() {
        // 6×4, every pixel identifiable.
        let (w, h) = (6u32, 4u32);
        let mut src = Vec::new();
        for y in 0..h {
            for x in 0..w {
                src.extend_from_slice(&[(x * 40) as u8, (y * 60) as u8, 9, 255]);
            }
        }
        // The picture on screen is 4×6 after the turn; the crop is a 2×3 box
        // inside it, off the origin so a swapped axis cannot pass by accident.
        let crop = Rect {
            x0: 1.0,
            y0: 2.0,
            x1: 3.0,
            y1: 5.0,
        };
        let edit = EditDoc {
            orient: Orientation::Rotate90,
            crop: Some(crop),
            ..EditDoc::default()
        };
        let baked = bake(w, h, &src, Orientation::Normal, &edit).unwrap();
        assert_eq!((baked.width, baked.height), (2, 3));
        // The reference: turn the whole thing, *then* cut — the two operations
        // in the order the screen does them.
        let turned = bake(w, h, &src, Orientation::Rotate90, &EditDoc::default()).unwrap();
        for y in 0..3u32 {
            for x in 0..2u32 {
                assert_eq!(
                    px(&baked, x, y),
                    px(&turned, x + 1, y + 2),
                    "({x}, {y}) is not the pixel that was on screen"
                );
            }
        }
    }

    /// The orientation pass is walked destination-first and in bands; both are
    /// rewrites of the same permutation, so it has to land byte for byte what
    /// the plain source-first scatter lands — for every one of the eight, on a
    /// picture big enough to actually be split across threads.
    #[test]
    fn orienting_in_bands_matches_the_source_first_scatter() {
        use Orientation as O;
        // Over a megapixel, and neither side a multiple of the band count.
        let (w, h) = (1290u32, 816u32);
        let (wu, hu) = (w as usize, h as usize);
        let mut src = vec![0u8; wu * hu * 4];
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        for px in src.as_chunks_mut::<4>().0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            px.copy_from_slice(&s.to_le_bytes()[..4]);
        }

        for orientation in [
            O::Normal,
            O::FlipH,
            O::FlipV,
            O::Rotate90,
            O::Rotate180,
            O::Rotate270,
            O::Transpose,
            O::Transverse,
        ] {
            let (dw, dh) = orientation.apply_to_size(w, h);
            let mut want = vec![0u8; dw as usize * dh as usize * 4];
            for y in 0..hu {
                for x in 0..wu {
                    let (dx, dy) = match orientation {
                        O::Normal => (x, y),
                        O::FlipH => (wu - 1 - x, y),
                        O::Rotate180 => (wu - 1 - x, hu - 1 - y),
                        O::FlipV => (x, hu - 1 - y),
                        O::Transpose => (y, x),
                        O::Rotate90 => (hu - 1 - y, x),
                        O::Transverse => (hu - 1 - y, wu - 1 - x),
                        O::Rotate270 => (y, wu - 1 - x),
                    };
                    let from = (y * wu + x) * 4;
                    let to = (dy * dw as usize + dx) * 4;
                    want[to..to + 4].copy_from_slice(&src[from..from + 4]);
                }
            }
            let (gw, gh, got) = orient(w, h, &src, orientation);
            assert_eq!((gw, gh), (dw, dh), "{orientation:?}");
            assert!(got == want, "{orientation:?} does not match the scatter");
        }
    }

    /// The full pipeline through a real file, read back off disk.
    #[test]
    fn saving_a_png_writes_the_baked_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.png");
        let mut edit = EditDoc {
            grade: GradeParams {
                exposure: 1.0,
                ..Default::default()
            },
            ..Default::default()
        };
        edit.annots.push(
            AnnotOp::Highlight {
                rect: Rect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 20.0,
                    y1: 20.0,
                },
                color: [0, 0, 255, 255],
                angle: 0.0,
            }
            .into(),
        );
        edit.crop = Some(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 30.0,
            y1: 25.0,
        });

        let size = save(
            &dest,
            Format::Png,
            40,
            40,
            &canvas(40, 40, 100),
            Orientation::Normal,
            &edit,
        )
        .unwrap();
        assert!(size > 0);

        let img = image::open(&dest).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (30, 25));
        // Exposure +1 brightened everything.
        assert!(
            img.get_pixel(25, 22)[0] > 130,
            "{:?}",
            img.get_pixel(25, 22)
        );
        // The highlight is in the corner.
        assert!(img.get_pixel(5, 5)[2] > img.get_pixel(25, 22)[2]);
        // No temp file left behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    /// §6 M4's EXIF requirement, end to end: a rotated source saves to a file
    /// whose *pixels* are upright and which carries no orientation tag at all,
    /// read back with the same `kamadak-exif` the decoder uses. Re-encoding
    /// through the `image` crate is what strips it — there is no EXIF block in
    /// the output to disagree with the pixels.
    #[test]
    fn a_saved_file_is_upright_and_has_no_orientation_tag() {
        let dir = tempfile::tempdir().unwrap();
        // 4 wide, 2 tall, with a red top-left pixel and a green top-right one.
        let mut src = canvas(4, 2, 60);
        src[0..4].copy_from_slice(&[255, 0, 0, 255]);
        src[12..16].copy_from_slice(&[0, 255, 0, 255]);

        for (ext, format) in [
            ("png", Format::Png),
            ("jpg", Format::Jpeg(JPEG_DEFAULT_QUALITY)),
        ] {
            let dest = dir.path().join(format!("upright.{ext}"));
            save(
                &dest,
                format,
                4,
                2,
                &src,
                Orientation::Rotate90,
                &EditDoc::default(),
            )
            .unwrap();

            // No orientation field: the tag is gone, not merely set to 1.
            assert_eq!(
                crate::still::read_orientation(&dest),
                None,
                "{ext} still carries an orientation tag"
            );
            // …and the pixels are the ones that were on screen: a quarter turn
            // clockwise puts the red corner top-right.
            let img = image::open(&dest).unwrap().to_rgba8();
            assert_eq!(img.dimensions(), (2, 4), "{ext}");
            let red = img.get_pixel(1, 0);
            assert!(red[0] > 200 && red[1] < 90, "{ext}: {red:?}");
            let green = img.get_pixel(1, 3);
            assert!(green[1] > 200 && green[0] < 90, "{ext}: {green:?}");
        }
    }

    /// The save `s` makes of a camera's file, from either kind of source the
    /// camera writes: its JPEG (an APP1 to rebuild) and its RAW (an IFD0 that
    /// points at sensor data). Either way the new JPEG says what took the
    /// picture and where, says it is upright and the size it is, and has no
    /// maker note or thumbnail — read back off disk by the decoder's reader.
    #[test]
    fn a_jpeg_saved_from_a_camera_file_carries_its_exif() {
        use crate::exifcarry::tests::{camera_jpeg, camera_tiff};
        let dir = tempfile::tempdir().unwrap();
        let edit = EditDoc {
            crop: Some(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 20.0,
                y1: 10.0,
            }),
            ..EditDoc::default()
        };
        for (name, bytes) in [
            ("camera.jpg", camera_jpeg(40, 30)),
            ("camera.nef", camera_tiff()),
        ] {
            let source = dir.path().join(name);
            std::fs::write(&source, &bytes).unwrap();
            let dest = dir.path().join(format!("{name}-v1.jpg"));
            save_cancellable_with_exif(
                &dest,
                Format::Jpeg(JPEG_DEFAULT_QUALITY),
                40,
                30,
                Source::Srgb(&canvas(40, 30, 90)),
                Orientation::Rotate90,
                &edit,
                &source,
                &|| false,
            )
            .unwrap();

            let out = std::fs::read(&dest).unwrap();
            // SOI, the encoder's JFIF APP0, then the Exif APP1.
            assert_eq!(&out[..4], b"\xFF\xD8\xFF\xE0", "{name}");
            let app1 = 4 + u16::from_be_bytes([out[4], out[5]]) as usize;
            assert_eq!(&out[app1..app1 + 2], b"\xFF\xE1", "{name}");
            assert_eq!(&out[app1 + 4..app1 + 10], b"Exif\0\0", "{name}");

            let exif = exif::Reader::new()
                .read_from_container(&mut std::io::BufReader::new(
                    std::fs::File::open(&dest).unwrap(),
                ))
                .unwrap();
            let get = |tag| exif.get_field(tag, exif::In::PRIMARY).map(|f| &f.value);
            let text = |tag| match get(tag) {
                Some(exif::Value::Ascii(v)) => Some(v[0].clone()),
                _ => None,
            };
            let uint = |tag| get(tag).and_then(|v| v.get_uint(0));
            assert_eq!(
                text(exif::Tag::Model).as_deref(),
                Some(&b"Canon EOS 60D"[..]),
                "{name}"
            );
            assert_eq!(
                text(exif::Tag::LensModel).as_deref(),
                Some(&b"EF50mm f/1.8 II"[..])
            );
            assert_eq!(
                text(exif::Tag::Software).as_deref(),
                Some(&b"delightviewer"[..])
            );
            assert_eq!(
                uint(exif::Tag::PhotographicSensitivity),
                Some(100),
                "{name}"
            );
            assert!(get(exif::Tag::FNumber).is_some(), "{name}");
            assert!(get(exif::Tag::GPSLatitude).is_some(), "{name}");
            assert_eq!(uint(exif::Tag::Orientation), Some(1), "{name}");
            assert_eq!(uint(exif::Tag::ColorSpace), Some(1), "{name}");
            // The saved size: the crop of the turned picture.
            assert_eq!(uint(exif::Tag::PixelXDimension), Some(20), "{name}");
            assert_eq!(uint(exif::Tag::PixelYDimension), Some(10), "{name}");
            assert!(get(exif::Tag::MakerNote).is_none(), "{name}");
            assert!(get(exif::Tag::BodySerialNumber).is_none(), "{name}");
            assert!(
                exif.fields().all(|f| f.ifd_num == exif::In::PRIMARY),
                "{name}: IFD1"
            );
            assert_eq!(
                crate::still::read_orientation(&dest),
                Some(Orientation::Normal),
                "{name}"
            );
            let img = image::open(&dest).unwrap();
            assert_eq!((img.width(), img.height()), (20, 10), "{name}");
        }
    }

    /// Where there is nothing to carry, nothing changes: a source with no
    /// EXIF, one that is not there at all, and any PNG save land the very
    /// bytes the save without a source path writes.
    #[test]
    fn a_save_with_nothing_to_carry_is_byte_identical() {
        use crate::exifcarry::tests::camera_jpeg;
        let dir = tempfile::tempdir().unwrap();
        let baked = Baked {
            width: 12,
            height: 9,
            rgba: canvas(12, 9, 140),
        };
        let plain_png = dir.path().join("plain.png");
        std::fs::write(&plain_png, encode(&baked, Format::Png).unwrap()).unwrap();
        let plain_jpg = dir.path().join("plain.jpg");
        std::fs::write(&plain_jpg, encode(&baked, Format::Jpeg(80)).unwrap()).unwrap();
        let camera = dir.path().join("camera.jpg");
        std::fs::write(&camera, camera_jpeg(12, 9)).unwrap();
        let missing = dir.path().join("gone.jpg");

        let jpeg = Format::Jpeg(JPEG_DEFAULT_QUALITY);
        for (source, format) in [
            (&plain_png, jpeg),
            (&plain_jpg, jpeg),
            (&missing, jpeg),
            (&camera, Format::Png),
        ] {
            let without = dir.path().join("without");
            let with = dir.path().join("with");
            write(&without, &baked, format).unwrap();
            write_cancellable_with_exif(&with, &baked, format, source, &|| false).unwrap();
            assert!(
                std::fs::read(&without).unwrap() == std::fs::read(&with).unwrap(),
                "{} as {format:?} changed the file",
                source.display()
            );
        }
    }

    /// A source whose EXIF is broken — cut off inside its APP1, garbage
    /// behind a TIFF header, an empty file — saves anyway.
    #[test]
    fn a_broken_source_exif_never_blocks_the_save() {
        use crate::exifcarry::tests::camera_jpeg;
        let dir = tempfile::tempdir().unwrap();
        let camera = camera_jpeg(12, 9);
        let mut garbage = b"II*\0\x08\0\0\0\xFF\xFF".to_vec();
        garbage.extend([0xEE; 64]);
        for (name, bytes) in [
            ("cut.jpg", camera[..200].to_vec()),
            ("garbage.tif", garbage),
            ("empty.jpg", Vec::new()),
        ] {
            let source = dir.path().join(name);
            std::fs::write(&source, &bytes).unwrap();
            let dest = dir.path().join(format!("{name}-v1.jpg"));
            let baked = Baked {
                width: 12,
                height: 9,
                rgba: canvas(12, 9, 140),
            };
            write_cancellable_with_exif(
                &dest,
                &baked,
                Format::Jpeg(JPEG_DEFAULT_QUALITY),
                &source,
                &|| false,
            )
            .unwrap();
            let img = image::open(&dest).unwrap();
            assert_eq!((img.width(), img.height()), (12, 9), "{name}");
        }
    }

    #[test]
    fn jpeg_encodes_at_its_quality_and_flattens_alpha() {
        let baked = Baked {
            width: 16,
            height: 16,
            rgba: [10, 20, 30, 0].repeat(256),
        };
        let big = encode(&baked, Format::Jpeg(95)).unwrap();
        let small = encode(&baked, Format::Jpeg(20)).unwrap();
        assert!(big.len() > small.len(), "{} vs {}", big.len(), small.len());
        // Fully transparent input flattens to white, not to black.
        let img = image::load_from_memory(&big).unwrap().to_rgb8();
        assert!(img.get_pixel(8, 8)[0] > 240, "{:?}", img.get_pixel(8, 8));
    }

    #[test]
    fn format_follows_the_source_extension() {
        assert_eq!(Format::same_as(Path::new("a.png")), Format::Png);
        assert!(matches!(
            Format::same_as(Path::new("a.JPG")),
            Format::Jpeg(_)
        ));
        assert!(matches!(
            Format::same_as(Path::new("a.avif")),
            Format::Avif { .. }
        ));
        // Formats the viewer reads but cannot write fall back to PNG.
        assert_eq!(Format::same_as(Path::new("a.webp")), Format::Png);
        assert_eq!(Format::same_as(Path::new("noext")), Format::Png);

        // §6 M10 settled this for the formats it added: they are **view-only
        // additions, no new encoders**, and `s` on one of them writes a png —
        // the lossless answer, and the one every one of these files can be
        // turned into without asking a question. Save-as still offers jpeg and
        // avif, because that is a question somebody asked for.
        for name in ["a.jxl", "a.exr", "a.hdr"] {
            assert_eq!(Format::same_as(Path::new(name)), Format::Png, "{name}");
        }
        // A camera RAW is a photograph, and saves as the JPEG the camera
        // would have written — in any case of extension.
        for name in [
            "shot.dng", "shot.CR2", "shot.cr2", "shot.cr3", "shot.nef", "shot.arw", "shot.raf",
            "shot.orf", "shot.rw2", "shot.pef", "shot.SRW",
        ] {
            assert_eq!(
                Format::same_as(Path::new(name)),
                Format::Jpeg(JPEG_DEFAULT_QUALITY),
                "{name}"
            );
        }
    }

    /// A developed RAW bakes from its camera data. Untouched, that is the
    /// neutral develop turned upright; graded, it is the RAW pipeline's
    /// answer, not the sRGB one's over the neutral develop — the two differ,
    /// and only the first is what the preview shows.
    #[test]
    fn a_raw_bakes_from_its_camera_data() {
        use crate::rawdev::{self, tests::synthetic};
        let raw = synthetic(40, 30, Orientation::Rotate90);
        let neutral = rawdev::develop_neutral(&raw);
        let (w, h) = (raw.width, raw.height);

        let plain = bake_source(
            w,
            h,
            Source::Raw(&raw),
            raw.orientation,
            &EditDoc::default(),
        )
        .unwrap();
        let (ow, oh, upright) = orient(w, h, &neutral, raw.orientation);
        assert_eq!((plain.width, plain.height, &plain.rgba), (ow, oh, &upright));

        let edit = EditDoc {
            grade: GradeParams {
                temperature: 1.5,
                exposure: 0.4,
                ..GradeParams::default()
            },
            ..EditDoc::default()
        };
        let developed = bake_source(w, h, Source::Raw(&raw), raw.orientation, &edit).unwrap();
        let over_neutral = bake(w, h, &neutral, raw.orientation, &edit).unwrap();
        assert_eq!((developed.width, developed.height), (ow, oh));
        assert_ne!(developed.rgba, over_neutral.rgba);

        // The RAW is the picture the caller says it is, or nothing is baked.
        assert!(bake_source(w + 1, h, Source::Raw(&raw), raw.orientation, &edit).is_err());
    }

    /// What `s` writes from a camera's CR2 when the camera's own JPEG sits
    /// beside it under the same name, in either case: a versioned name, which
    /// neither of them can ever be.
    #[test]
    fn saving_a_raw_never_lands_on_the_cameras_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["IMG_1.CR2", "IMG_1.jpg", "IMG_1.JPG"] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let source = dir.path().join("IMG_1.CR2");
        let format = Format::same_as(&source);
        let dest = crate::naming::next_versioned_for(&source, format.ext(), &[]);
        assert_eq!(dest, dir.path().join("IMG_1-v1.jpg"));
        assert!(!dest.exists());
    }

    #[test]
    fn xml_escaping_survives_a_hostile_annotation() {
        assert_eq!(escape_xml("a<b&c\"d"), "a&lt;b&amp;c&quot;d");
    }
}
