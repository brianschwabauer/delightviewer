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
//! 1. **Grade**, per pixel, in source order (`grade.rs` — the CPU port of the
//!    frame shader's WGSL, pinned to it by a tolerance test).
//! 2. **Orientation**, baked into the pixels: the file's own EXIF tag with the
//!    edit's rotation and flips composed onto it (§6 M15). This is the one
//!    place the viewer rotates a buffer (§4.2 reports orientation everywhere
//!    else) — the saved file must look like what was on screen, and the tag is
//!    not carried over, so the pixels have to carry it instead.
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
    pub fn same_as(source: &Path) -> Format {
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
    if rgba.len() < width as usize * height as usize * 4 {
        return Err(DocError::Decode("bake: short pixel buffer".into()));
    }
    // 1. Grade, in source order — it is per-pixel, so the order is free.
    let mut pixels = rgba.to_vec();
    crate::grade::apply(&mut pixels, &edit.grade);

    // 2. Orientation into the pixels — the file's own tag with the **user's**
    // rotation and flips on top of it (§6 M15). One transform, composed here
    // and nowhere else, so a rotate cannot cost a second pass over a
    // 60-megapixel buffer and cannot disagree with the drawn quad, which
    // composes the same two the same way.
    let orientation = orientation.then(edit.orient);
    let (w, h, pixels) = orient(width, height, &pixels, orientation);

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
        rgba,
        orientation,
        edit,
        &|| false,
    )
}

/// [`save`], with a way out.
///
/// A still is one bake and one encode with no loop to interrupt, so there is
/// nowhere to poll *inside* it — but an avif still is seconds of libaom, and a
/// queue of them is longer than that. `cancelled` is therefore asked at the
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
    rgba: &[u8],
    orientation: Orientation,
    edit: &EditDoc,
    cancelled: &dyn Fn() -> bool,
) -> Result<u64> {
    if cancelled() {
        return Err(DocError::Cancelled);
    }
    let baked = bake(width, height, rgba, orientation, edit)?;
    write_cancellable(dest, &baked, format, cancelled)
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
    cancelled: &dyn Fn() -> bool,
) -> Result<u64> {
    let temp = temp_sibling(dest);
    let result = match format {
        Format::Png | Format::Jpeg(_) => {
            let bytes = encode(baked, format)?;
            std::fs::write(&temp, &bytes).map_err(DocError::Io)
        }
        Format::Avif { crf, speed } => encode_avif(baked, &temp, crf, speed),
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    if cancelled() {
        let _ = std::fs::remove_file(&temp);
        return Err(DocError::Cancelled);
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
        Format::Jpeg(quality) => {
            // JPEG has no alpha; a transparent PNG composited onto white is
            // what every other tool does and what people expect to see.
            let rgb = flatten_on_white(baked);
            let img = image::RgbImage::from_raw(baked.width, baked.height, rgb)
                .ok_or_else(|| DocError::Decode("jpeg: buffer size mismatch".into()))?;
            let mut encoder =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
            encoder.encode_image(&img)?;
        }
        Format::Avif { .. } => {
            return Err(DocError::Decode(
                "avif is encoded through the ffmpeg CLI, not in memory".into(),
            ))
        }
    }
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
        for (i, out) in band.chunks_exact_mut(3).enumerate() {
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
            for (dx, px) in line.chunks_exact_mut(4).enumerate() {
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

// ── Annotation rasterization ───────────────────────────────────────────────

/// Draw every op onto the picture at source resolution.
fn rasterize(w: u32, h: u32, rgba: Vec<u8>, annots: &[&AnnotOp]) -> Result<Vec<u8>> {
    let mut pixmap = to_pixmap(w, h, &rgba)?;
    for op in annots {
        if op.is_degenerate() {
            continue;
        }
        draw_op(&mut pixmap, op);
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
    if ops.is_empty() {
        return Ok(rgba);
    }
    let moved: Vec<AnnotOp> = ops
        .iter()
        .map(|op| {
            let mut op = (*op).clone();
            op.translate(-(x as f32), -(y as f32));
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
        for (i, px) in band.chunks_exact_mut(4).enumerate() {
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

fn draw_op(pixmap: &mut tiny_skia::Pixmap, op: &AnnotOp) {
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
                crate::signature::render_typed(&mut pixmap.as_mut(), text, *rect, *angle, *color);
            }
        }
        AnnotOp::Text {
            at,
            text,
            color,
            size,
        } => draw_text(pixmap, *at, text, *color, *size),
    }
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
    // (r, g, b, a, n) per cell, summed in premultiplied space.
    let mut sums = vec![[0u64; 5]; cols * rows];

    let cell_of = |x: u32, y: u32| -> Option<usize> {
        // The pixel's centre, put back in the region's own upright frame.
        let p = rotate_about(Point::new(x as f32 + 0.5, y as f32 + 0.5), pivot, -angle);
        if !rect.contains(p) {
            return None;
        }
        let cx = (((p.x - rect.x0) / block) as usize).min(cols - 1);
        let cy = (((p.y - rect.y0) / block) as usize).min(rows - 1);
        Some(cy * cols + cx)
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
/// pixel-identical between preview and file — the position, size and colour
/// are, which is what a note on a screenshot is about.
fn draw_text(
    pixmap: &mut tiny_skia::Pixmap,
    at: Point,
    text: &str,
    color: crate::edit::Color,
    size: f32,
) {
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
    match usvg::Tree::from_str(&svg, &options) {
        Ok(tree) => resvg::render(
            &tree,
            tiny_skia::Transform::identity(),
            &mut pixmap.as_mut(),
        ),
        Err(e) => log::warn!("bake: text annotation failed to render: {e}"),
    }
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

    /// A cancelled save leaves the destination exactly as it found it — which
    /// for an overwrite means the file that is already there is untouched, and
    /// that is the whole reason the cancel is asked *before* the rename.
    #[test]
    fn a_cancelled_save_never_touches_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("new.png");
        let err = save_cancellable(
            &fresh,
            Format::Png,
            8,
            8,
            &canvas(8, 8, 90),
            Orientation::Normal,
            &EditDoc::default(),
            &|| true,
        )
        .expect_err("a cancel is an Err");
        assert!(matches!(err, DocError::Cancelled), "{err}");
        assert!(!fresh.exists(), "a cancelled save created a file");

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
            &canvas(8, 8, 250),
            Orientation::Normal,
            &EditDoc::default(),
            &|| true,
        )
        .expect_err("a cancel is an Err");
        assert!(matches!(err, DocError::Cancelled), "{err}");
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
        // turn it becomes a tall, narrow one about the same centre, so the two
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
    /// the coordinates it was given, in the colour it was given.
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
        for px in src.chunks_exact_mut(4) {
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
        for name in [
            "a.jxl", "a.exr", "a.hdr", "shot.dng", "shot.CR2", "shot.cr3", "shot.nef", "shot.arw",
            "shot.raf", "shot.orf", "shot.rw2", "shot.pef", "shot.srw",
        ] {
            assert_eq!(Format::same_as(Path::new(name)), Format::Png, "{name}");
        }
    }

    #[test]
    fn xml_escaping_survives_a_hostile_annotation() {
        assert_eq!(escape_xml("a<b&c\"d"), "a&lt;b&amp;c&quot;d");
    }
}
