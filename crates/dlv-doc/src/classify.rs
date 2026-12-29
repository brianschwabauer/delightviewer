//! What kind of document is this? (§4.2)
//!
//! The rule is magic-first: `%PDF` and `<svg` are decided from the file's own
//! bytes and never touch ffmpeg. Image families are decided from their
//! container magic too — cheap, and it means a mislabeled `.png` that is
//! really a JPEG still classifies correctly. Only when nothing matches does
//! `dv_media::probe` get involved, which is the expensive path.
//!
//! Animation is detected from container markers (APNG's `acTL` chunk, WebP's
//! `ANIM` chunk, an AVIF sequence brand, a GIF with a second image
//! descriptor) rather than a full ffmpeg frame count. It is the same answer
//! for a fraction of the work, and it keeps classification off ffmpeg for
//! every format the viewer opens most.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::{DocError, Result};

/// The six things delightviewer knows how to be (§4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    /// One frame of pixels. The M0 slice.
    Still,
    /// gif / apng / animated webp / avif sequence — loops forever, no
    /// transport UI (§1).
    AnimatedStill,
    Video,
    Audio,
    Pdf,
    Svg,
    /// A 3D model — STL, OBJ, PLY or 3MF (§6 M11). Geometry only; the app
    /// orbits it and shades it in the shader.
    Model,
    /// A typeface — ttf, otf or ttc (§6 M13). Shown as a **specimen sheet**,
    /// which is a vector document like a PDF or a drawing, and view-only.
    Font,
}

/// The container a file's magic says it is. `still.rs` routes on this to pick
/// a decoder; `classify` uses it to decide [`DocKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Family {
    Png,
    Jpeg,
    Webp,
    Gif,
    /// AVIF/HEIF — an ISO-BMFF `ftyp` box with an image brand.
    Avif,
    Bmp,
    Tiff,
    /// Quite OK Image.
    Qoi,
    /// A Windows icon: one file holding several sizes of one picture.
    Ico,
    /// DirectDraw Surface, the texture format games ship.
    Dds,
    /// Netpbm's three binary and three plain spellings: PBM, PGM, PPM.
    Pnm,
    /// JPEG XL, in either of its two spellings — a bare codestream or the
    /// ISO-BMFF container (§6 M10).
    Jxl,
    /// OpenEXR (§6 M10).
    Exr,
    /// Radiance RGBE, the `.hdr` of a light probe (§6 M10).
    Hdr,
    /// A camera RAW, of which the viewer shows the **embedded preview** and
    /// nothing else (§6 M10, [`crate::raw`]).
    Raw,
    Pdf,
    Svg,
    /// A mesh (§6 M11). Which of the four spellings it is comes from
    /// [`crate::model::sniff`], which is also where the routing rule is
    /// written down — two of them announce themselves and two are decided by
    /// their extension, and that is deliberate.
    Model,
    /// A sliced print (§6 M14): the G-code a printer is handed, drawn as the
    /// lines it will extrude. Its own family rather than a spelling of
    /// [`Family::Model`], because everything that matches on a family — the
    /// format the `i` bar prints, the decoder that opens it — has a different
    /// answer for it.
    Gcode,
    /// A font file (§6 M13), in one of the three spellings
    /// [`crate::vector::font`] knows: TrueType, OpenType, or a collection of
    /// either.
    Font,
    /// Not a container we recognize from magic; ask ffmpeg.
    ///
    /// The default, so a `Meta` that has not read anything yet says "no idea"
    /// rather than claiming to be a PNG.
    #[default]
    Unknown,
}

impl Family {
    /// The still families whose pixels come from ffmpeg rather than a parser
    /// of our own. `still.rs` routes on this, and the corruption harness keeps
    /// mutated files away from these decoders with it.
    pub fn decoded_by_ffmpeg(self) -> bool {
        matches!(
            self,
            Family::Avif
                | Family::Jxl
                | Family::Exr
                | Family::Hdr
                | Family::Bmp
                | Family::Tiff
                | Family::Qoi
                | Family::Ico
                | Family::Dds
                | Family::Pnm
        )
    }
}

/// How much of the file the magic sniffers get to look at. 512 bytes decides
/// the family (§4.2); the animation markers (`acTL`, `ANIM`) sit in the header
/// chunks, comfortably inside 64 KiB.
const HEAD_LEN: usize = 64 * 1024;

/// Classify `path`. Errors only when the file cannot be read or is nothing we
/// can open at all.
pub fn classify(path: &Path) -> Result<DocKind> {
    // A stream URL has no head to read — and no probe here either: answering
    // "what is it" with an RTSP session costs a DESCRIBE/SETUP/PLAY round to a
    // slow camera, and the probe that builds `TemporalInfo` runs right after
    // this and opens its own. Call it Video; if the stream turns out to carry
    // no video, that probe's `has_video` is what the player actually obeys.
    if dv_media::is_stream_url(path) {
        return Ok(DocKind::Video);
    }
    let head = read_head(path)?;
    match sniff(&head, path) {
        Family::Pdf => Ok(DocKind::Pdf),
        Family::Svg => Ok(DocKind::Svg),
        Family::Png => Ok(if png_is_animated(&head) {
            DocKind::AnimatedStill
        } else {
            DocKind::Still
        }),
        Family::Webp => Ok(if webp_is_animated(&head) {
            DocKind::AnimatedStill
        } else {
            DocKind::Still
        }),
        Family::Avif => Ok(if avif_is_sequence(&head) {
            DocKind::AnimatedStill
        } else {
            DocKind::Still
        }),
        // A one-frame GIF is a still; anything else loops. The frame walk
        // stops at the second frame, so this stays cheap.
        Family::Gif => Ok(if gif_frame_count_at_least_2(path) {
            DocKind::AnimatedStill
        } else {
            DocKind::Still
        }),
        // A jxl says nothing about animation in its first bytes; ffmpeg's two
        // demuxers do (see `jxl_is_animated`).
        Family::Jxl => Ok(if jxl_is_animated(path) {
            DocKind::AnimatedStill
        } else {
            DocKind::Still
        }),
        // A multi-page TIFF or a many-sized icon is still one picture here:
        // the decoder shows the first page, or the largest icon.
        Family::Jpeg
        | Family::Bmp
        | Family::Tiff
        | Family::Qoi
        | Family::Ico
        | Family::Dds
        | Family::Pnm
        | Family::Exr
        | Family::Hdr
        | Family::Raw => Ok(DocKind::Still),
        // A toolpath is a model as far as the app is concerned (§6 M14): the
        // same orbit camera, the same edit mode, the same picture export. What
        // it is *made of* is `model::Scene`'s question, not this one's.
        Family::Model | Family::Gcode => Ok(DocKind::Model),
        Family::Font => Ok(DocKind::Font),
        Family::Unknown => {
            // A PostScript-era `.ai` is the one file this milestone opens the
            // door for and then turns away, so it is turned away by name
            // (§6 M10): a modern `.ai` *is* a PDF and was decided three
            // matches ago, and what is left is a language that would need
            // Ghostscript — which §6 declines for EPS in the same breath.
            if is_postscript(&head) {
                return Err(DocError::Refused(format!(
                    "{}: PostScript, not PDF — a modern .ai file is a PDF and opens, \
                     but this one predates that and delightviewer has no interpreter for it",
                    path.display()
                )));
            }
            classify_av(path)
        }
    }
}

/// The ffmpeg fallback: a real container with a decodable video stream is a
/// Video, audio-only is an Audio, neither is a reject.
///
/// One picture is a Still, not a one-frame Video: a TGA has no magic, so it
/// reaches the probe the way a clip does (see [`is_one_image`]).
fn classify_av(path: &Path) -> Result<DocKind> {
    let info = dv_media::probe(path)?;
    if is_one_image(&info, path) {
        Ok(DocKind::Still)
    } else if info.video_codec.is_some() {
        Ok(DocKind::Video)
    } else if info.audio_codec.is_some() {
        Ok(DocKind::Audio)
    } else {
        Err(DocError::Unsupported(path.display().to_string()))
    }
}

/// ffmpeg's decoders for single pictures, by the names the probe reports.
/// `mjpeg` is left out on purpose: it is also a video codec, and a JPEG file
/// is decided by its magic long before the probe.
const IMAGE_CODECS: &[&str] = &[
    "bmp", "dds", "exr", "hdr", "pam", "pbm", "pcx", "pfm", "pgm", "pgmyuv", "phm", "png", "ppm",
    "qoi", "sgi", "sunrast", "targa", "tiff", "xbm", "xwd",
];

/// Did the probe find one picture rather than a clip? That is one video
/// stream from an image codec, no audio, and at most one frame. The frame
/// count comes from the duration and the rate; an image demuxer often reports
/// no duration at all, which is one picture too.
fn is_one_image(info: &dv_media::ProbeInfo, path: &Path) -> bool {
    let Some(codec) = info.video_codec.as_deref() else {
        return false;
    };
    if info.has_audio || !IMAGE_CODECS.contains(&codec) {
        return false;
    }
    let frames = match (info.duration_us, info.fps_num, info.fps_den) {
        (Some(us), Some(num), Some(den)) if den > 0 => {
            (us as f64 * num as f64 / (den as f64 * 1e6)).round()
        }
        _ => 1.0,
    };
    frames <= 1.0 && video_streams(path) == 1
}

/// How many video streams `path` has, cover art aside. The probe reports only
/// the best one, so this opens the file once more; it runs only for a file
/// that already looks like one picture.
fn video_streams(path: &Path) -> usize {
    use dv_media::ffmpeg;
    if ffmpeg::init().is_err() {
        return 0;
    }
    let Ok(input) = ffmpeg::format::input(&path) else {
        return 0;
    };
    let streams = input.streams();
    streams
        .filter(|s| {
            s.parameters().medium() == ffmpeg::media::Type::Video
                && !s
                    .disposition()
                    .contains(ffmpeg::format::stream::Disposition::ATTACHED_PIC)
        })
        .count()
}

/// The decoder's question for a file no magic named: is it the one picture
/// [`classify`] called a Still?
pub(crate) fn probe_says_one_image(path: &Path) -> bool {
    dv_media::probe(path).is_ok_and(|info| is_one_image(&info, path))
}

/// The same head [`classify`] decides from, for a caller that only wants to
/// know the family and has nothing to do about a file it cannot read (the info
/// panel — see `meta::head_of`).
///
/// It exists so there is exactly **one** answer to "how much of this file does
/// a sniff get to see": a second, shorter head somewhere else is a second
/// opinion that will eventually differ from this one, and on a real sliced
/// `.gcode` it did.
pub fn head(path: &Path) -> Vec<u8> {
    read_head(path).unwrap_or_default()
}

/// Read up to [`HEAD_LEN`] bytes. A short file is fine — every sniffer below
/// length-checks before indexing.
///
/// Only a regular file, after symlinks are followed: opening a FIFO blocks
/// until something writes to it, and a device can read without end, so a
/// `x.png` that is either would hold a worker for good.
fn read_head(path: &Path) -> Result<Vec<u8>> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(DocError::Refused(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; HEAD_LEN];
    let mut filled = 0;
    while filled < buf.len() {
        match f.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

/// Decide the container family from magic bytes (plus the extension, which is
/// the only reliable signal for gzipped SVG).
pub fn sniff(head: &[u8], path: &Path) -> Family {
    if head.starts_with(b"%PDF") {
        return Family::Pdf;
    }
    if head.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Family::Png;
    }
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return Family::Jpeg;
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Family::Gif;
    }
    if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        return Family::Webp;
    }
    if head.starts_with(b"BM") {
        return Family::Bmp;
    }
    if head.starts_with(b"qoif") {
        return Family::Qoi;
    }
    // `DDS ` and the header's own size, which is always 124.
    if head.starts_with(b"DDS \x7c\x00\x00\x00") {
        return Family::Dds;
    }
    if head.starts_with(JXL_CODESTREAM) || head.starts_with(JXL_CONTAINER) {
        return Family::Jxl;
    }
    if head.starts_with(EXR_MAGIC) {
        return Family::Exr;
    }
    if is_radiance(head) {
        return Family::Hdr;
    }
    // Before Tiff, because every TIFF-based RAW is also a TIFF and the RAW
    // answer is the more specific one.
    if is_raw(head, path) {
        return Family::Raw;
    }
    if head.starts_with(b"II\x2a\x00") || head.starts_with(b"MM\x00\x2a") {
        return Family::Tiff;
    }
    if is_image_bmff(head) {
        return Family::Avif;
    }
    // A font announces itself in four bytes, so it is decided with the other
    // magics and never by its extension (§6 M13). A `.ttc` collection is one
    // of the three; woff/woff2 are deliberately not, being web-delivery
    // wrappers that are rarely sat on disk.
    if crate::vector::font::is_font(head) {
        return Family::Font;
    }
    if is_ico(head) {
        return Family::Ico;
    }
    if is_pnm(head) {
        return Family::Pnm;
    }
    if is_svg(head, path) {
        return Family::Svg;
    }
    // Last of the positive answers, and the only one that is allowed to be
    // decided by a name alone (`model::sniff` says why): every format with real
    // magic has already had its turn, so a `.stl` full of PNG bytes is a PNG
    // and a `.obj` is a mesh because nothing else claimed it.
    if crate::model::sniff(head, path).is_some() {
        return Family::Model;
    }
    // Last of all, and the only family whose name is checked *and* whose
    // content is (§6 M14, `gcode::sniff`): `.g` is three characters of nothing
    // in particular, so a toolpath has to also contain a G-code command near
    // the top before the extension is believed.
    if crate::gcode::sniff(head, path) {
        return Family::Gcode;
    }
    Family::Unknown
}

/// A bare JPEG XL codestream. Two bytes is short for a magic number, but it is
/// the one the format defines and it is not a prefix anything else here uses.
const JXL_CODESTREAM: &[u8] = &[0xff, 0x0a];
/// The ISO-BMFF spelling: a 12-byte `JXL ` signature box, which is the whole
/// of the file's first box and therefore a full-length magic number.
const JXL_CONTAINER: &[u8] = &[
    0, 0, 0, 0x0c, b'J', b'X', b'L', b' ', 0x0d, 0x0a, 0x87, 0x0a,
];
/// OpenEXR: `v/1` and a version byte.
const EXR_MAGIC: &[u8] = &[0x76, 0x2f, 0x31, 0x01];

/// Radiance RGBE. The format's own header line is `#?RADIANCE`, but the
/// original tools wrote `#?RGBE` and files from them are still about — both
/// are the same bytes after the line, and ffmpeg's decoder takes either.
fn is_radiance(head: &[u8]) -> bool {
    head.starts_with(b"#?RADIANCE") || head.starts_with(b"#?RGBE")
}

/// A Windows icon: `00 00 01 00`, then a nonzero image count. Four bytes is a
/// short magic, so the first directory entry is checked too: its reserved
/// byte is zero and its plane count is 0 or 1.
fn is_ico(head: &[u8]) -> bool {
    head.len() >= 22
        && head.starts_with(&[0, 0, 1, 0])
        && u16::from_le_bytes([head[4], head[5]]) > 0
        && head[9] == 0
        && u16::from_le_bytes([head[10], head[11]]) <= 1
}

/// Netpbm: `P1` to `P6`, then whitespace. 1 and 4 are PBM, 2 and 5 PGM, 3 and
/// 6 PPM; the low three are the plain-text spellings.
fn is_pnm(head: &[u8]) -> bool {
    matches!(head, [b'P', b'1'..=b'6', ws, ..] if ws.is_ascii_whitespace())
}

/// PostScript, in either of the two ways a file announces it. This is only
/// ever asked *after* every other magic has missed, so `%!PS` here means a
/// file that is genuinely PostScript and not, say, a PDF that mentions it.
fn is_postscript(head: &[u8]) -> bool {
    head.starts_with(b"%!PS") || head.starts_with(b"\x04%!")
}

/// Is this a camera RAW?
///
/// Five of the families name themselves in their first bytes and are decided
/// from them alone. The rest are TIFF — a NEF, an ARW, a PEF and a plain
/// scanner TIFF have byte-for-byte identical headers — and for those the
/// **extension** is the tiebreak, which is the `.svgz` precedent two functions
/// down: magic first, and the name only where the bytes genuinely cannot say.
fn is_raw(head: &[u8], path: &Path) -> bool {
    // Fujifilm names the format outright.
    if head.starts_with(b"FUJIFILMCCD-RAW") {
        return true;
    }
    // Olympus (`IIRO`/`IIRS`/`MMOR`) and Panasonic (`II` + 85) put their own
    // number where TIFF's 42 goes.
    if head.starts_with(b"IIRO") || head.starts_with(b"IIRS") || head.starts_with(b"MMOR") {
        return true;
    }
    if head.starts_with(b"II\x55\x00") {
        return true;
    }
    // Canon CR2 is a TIFF with `CR` and a version at byte 8.
    if head.len() >= 10 && head.starts_with(b"II\x2a\x00") && &head[8..10] == b"CR" {
        return true;
    }
    // Canon CR3 is ISO-BMFF with its own brand.
    if bmff_brands(head).is_some_and(|mut b| b.any(|brand| brand == b"crx ")) {
        return true;
    }
    (head.starts_with(b"II\x2a\x00") || head.starts_with(b"MM\x00\x2a"))
        && crate::raw::is_raw_extension(path)
}

/// Animated JPEG XL.
///
/// Nothing in the first bytes answers this: the animation flag lives inside
/// the codestream's bit-packed image metadata, behind two variable-length
/// fields, and a hand-rolled bit reader for one boolean would be a worse bet
/// than the demuxer already in the build. ffmpeg has **two** of them for this
/// format — `jpegxl_pipe` for a single image and `jpegxl_anim` for a sequence
/// — so which one claims the file is the answer, at the cost of a probe and no
/// decode at all. A file ffmpeg will not open is a still as far as this is
/// concerned; the decode is where that gets reported.
fn jxl_is_animated(path: &Path) -> bool {
    use dv_media::ffmpeg;
    if ffmpeg::init().is_err() {
        return false;
    }
    let Ok(input) = ffmpeg::format::input(&path) else {
        return false;
    };
    input.format().name().contains("anim")
}

/// SVG is XML, so there is no magic number — look for the root element in the
/// leading bytes, and trust the extension for `.svg`/`.svgz`.
fn is_svg(head: &[u8], path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "svg" || ext == "svgz" {
        return true;
    }
    let probe = &head[..head.len().min(512)];
    contains(probe, b"<svg")
}

/// An ISO-BMFF file whose `ftyp` brand is one of the still-image ones. This is
/// AVIF, HEIF and their sequence variants — everything the `mp4`/`mov` brands
/// are deliberately not.
fn is_image_bmff(head: &[u8]) -> bool {
    let Some(mut brands) = bmff_brands(head) else {
        return false;
    };
    const IMAGE_BRANDS: [&[u8; 4]; 8] = [
        b"avif", b"avis", b"heic", b"heix", b"heim", b"heis", b"mif1", b"msf1",
    ];
    brands.any(|b| IMAGE_BRANDS.iter().any(|w| w.as_slice() == b))
}

/// An AVIF/HEIF *sequence* (`avis`/`msf1`) is an animated still.
fn avif_is_sequence(head: &[u8]) -> bool {
    let Some(mut brands) = bmff_brands(head) else {
        return false;
    };
    brands.any(|b| b == b"avis" || b == b"msf1")
}

/// The major brand plus every compatible brand of an ISO-BMFF `ftyp` box. The
/// minor version between them is skipped — it is a number, and a number that
/// happened to spell `avis` would be a very silly false positive.
fn bmff_brands(head: &[u8]) -> Option<impl Iterator<Item = &[u8]>> {
    if head.len() < 16 || &head[4..8] != b"ftyp" {
        return None;
    }
    let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let end = size.clamp(16, head.len());
    Some(
        std::iter::once(&head[8..12]).chain(
            head[16..end]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| b.as_slice()),
        ),
    )
}

/// APNG: an `acTL` chunk, which the spec requires before the first `IDAT`.
fn png_is_animated(head: &[u8]) -> bool {
    for (id, _) in png_chunks(head) {
        match &id {
            b"acTL" => return true,
            b"IDAT" => return false,
            _ => {}
        }
    }
    false
}

/// Walk PNG chunks: `(length: u32be, type: [u8; 4], data, crc: u32)`.
fn png_chunks(head: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut pos = 8usize; // past the signature
    std::iter::from_fn(move || {
        if pos + 8 > head.len() {
            return None;
        }
        let len = u32::from_be_bytes([head[pos], head[pos + 1], head[pos + 2], head[pos + 3]]);
        let id = [head[pos + 4], head[pos + 5], head[pos + 6], head[pos + 7]];
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len as usize)?;
        // Truncated (we only read the head) — stop rather than guess.
        let data = head.get(data_start..data_end.min(head.len()))?;
        pos = data_end.checked_add(4)?;
        Some((id, data))
    })
}

/// Animated WebP: an extended (`VP8X`) file carrying an `ANIM` chunk.
fn webp_is_animated(head: &[u8]) -> bool {
    let mut pos = 12usize; // past "RIFF" + size + "WEBP"
    while pos + 8 <= head.len() {
        let id = &head[pos..pos + 4];
        if id == b"ANIM" || id == b"ANMF" {
            return true;
        }
        let len = u32::from_le_bytes([head[pos + 4], head[pos + 5], head[pos + 6], head[pos + 7]])
            as usize;
        // RIFF chunks are padded to even length.
        let Some(next) = pos.checked_add(8 + len + (len & 1)) else {
            return false;
        };
        pos = next;
    }
    false
}

/// Does this GIF have a second frame? Decoding stops as soon as the answer is
/// known, so a big animation costs two frames, not all of them.
fn gif_frame_count_at_least_2(path: &Path) -> bool {
    use image::AnimationDecoder;
    let Ok(file) = File::open(path) else {
        return false;
    };
    let reader = std::io::BufReader::new(file);
    let Ok(decoder) = image::codecs::gif::GifDecoder::new(reader) else {
        return false;
    };
    decoder.into_frames().take(2).count() >= 2
}

/// Naive substring search — the haystack here is at most 512 bytes.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Write `bytes` to a fresh temp dir under `name` and hand back both (the
    /// dir must outlive the path).
    fn fixture(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write fixture");
        (dir, path)
    }

    /// A real (tiny) PNG, generated rather than checked in.
    fn tiny_png() -> Vec<u8> {
        let img = image::RgbaImage::from_fn(8, 4, |x, y| {
            image::Rgba([x as u8 * 30, y as u8 * 60, 200, 255])
        });
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    }

    /// A FIFO named like a picture: opening it would block until a writer
    /// came, so it is refused before it is opened.
    #[test]
    fn a_fifo_named_like_a_png_is_refused_without_blocking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.png");
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo");
        assert!(made.success());
        let (tx, rx) = std::sync::mpsc::channel();
        let asked = path.clone();
        std::thread::spawn(move || {
            let _ = tx.send((classify(&asked).map_err(|e| e.to_string()), head(&asked)));
        });
        let (kind, head) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("classify blocked on a FIFO");
        assert!(kind.expect_err("refused").contains("not a regular file"));
        assert!(head.is_empty());
    }

    #[test]
    fn a_generated_png_classifies_as_a_still() {
        let (_dir, path) = fixture("tiny.png", &tiny_png());
        assert_eq!(classify(&path).expect("classify"), DocKind::Still);
        assert_eq!(sniff(&tiny_png(), &path), Family::Png);
    }

    /// The extension must not be able to override the bytes.
    #[test]
    fn magic_beats_a_lying_extension() {
        let (_dir, path) = fixture("actually-a-png.jpg", &tiny_png());
        assert_eq!(sniff(&tiny_png(), &path), Family::Png);
        assert_eq!(classify(&path).expect("classify"), DocKind::Still);
    }

    #[test]
    fn pdf_and_svg_are_decided_from_bytes_alone() {
        let (_dir, pdf) = fixture("doc.pdf", b"%PDF-1.7\n% junk");
        assert_eq!(classify(&pdf).expect("classify"), DocKind::Pdf);

        let svg = br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"/>"#;
        let (_dir2, s) = fixture("drawing.txt", svg);
        assert_eq!(classify(&s).expect("classify"), DocKind::Svg);
    }

    #[test]
    fn an_apng_actl_chunk_makes_it_an_animated_still() {
        let mut png = tiny_png();
        // Splice an acTL chunk in right after the 8-byte signature + IHDR.
        let ihdr_end = 8 + 8 + 13 + 4;
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&8u32.to_be_bytes());
        chunk.extend_from_slice(b"acTL");
        chunk.extend_from_slice(&2u32.to_be_bytes()); // num_frames
        chunk.extend_from_slice(&0u32.to_be_bytes()); // num_plays
        chunk.extend_from_slice(&0u32.to_be_bytes()); // crc (unchecked here)
        png.splice(ihdr_end..ihdr_end, chunk);

        assert!(png_is_animated(&png));
        assert!(!png_is_animated(&tiny_png()));
    }

    #[test]
    fn webp_anim_chunk_is_detected() {
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&0u32.to_le_bytes());
        w.extend_from_slice(b"WEBP");
        w.extend_from_slice(b"VP8X");
        w.extend_from_slice(&10u32.to_le_bytes());
        w.extend_from_slice(&[0u8; 10]);
        w.extend_from_slice(b"ANIM");
        w.extend_from_slice(&6u32.to_le_bytes());
        w.extend_from_slice(&[0u8; 6]);
        assert!(webp_is_animated(&w));

        // The same file without the ANIM chunk is a plain still.
        let still = &w[..w.len() - 14];
        assert!(!webp_is_animated(still));
    }

    /// The M2 fixture zoo (§8): every generated file must land in the DocKind
    /// the viewer routes on. These are real ffmpeg-produced containers, which
    /// is the point — §7 risk 7 is about builds disagreeing about them.
    #[test]
    fn the_fixture_zoo_classifies() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        for (name, want) in [
            ("a-red-800x600.png", DocKind::Still),
            ("d-testsrc-4000x3000.jpg", DocKind::Still),
            ("f-anim-10f.gif", DocKind::AnimatedStill),
            ("g-anim-8f.png", DocKind::AnimatedStill),
            ("h-anim-12f.webp", DocKind::AnimatedStill),
            ("i-anim-6f.avif", DocKind::AnimatedStill),
            ("j-still.avif", DocKind::Still),
            ("k-clip-3s.mp4", DocKind::Video),
            ("l-tone-3s.mp3", DocKind::Audio),
            ("m-tone-2s.wav", DocKind::Audio),
            ("n-doc-3p.pdf", DocKind::Pdf),
            ("o-detail.svg", DocKind::Svg),
            // M6's transparent pair, for the bake's alpha round trips.
            ("p-anim-alpha-6f.png", DocKind::AnimatedStill),
            ("p-anim-alpha-6f.gif", DocKind::AnimatedStill),
            // M10's format free wins. The `.ai` is a renamed copy of a
            // one-page PDF, which is what a modern `.ai` *is*; the two jxls
            // are the whole reason `jxl_is_animated` exists, since their first
            // bytes are indistinguishable.
            ("t-still.jxl", DocKind::Still),
            ("x-anim-10f.jxl", DocKind::AnimatedStill),
            ("u-still.exr", DocKind::Still),
            ("v-still.hdr", DocKind::Still),
            ("w-art-1p.ai", DocKind::Pdf),
            // M11's meshes. Two of them are decided by magic (`ply`, the
            // 3MF's zip plus its part name) and two by their extension alone,
            // which is `model::sniff`'s recorded rule.
            ("y-cube-20mm.stl", DocKind::Model),
            ("z-tetra.obj", DocKind::Model),
            ("za-pyramid.ply", DocKind::Model),
            ("zb-plate.3mf", DocKind::Model),
            // M14's sliced print, which is a Model to the app and a `Gcode` to
            // the sniff — the one family decided by its name *and* its content.
            ("zc-print-24l.gcode", DocKind::Model),
            // …and the same thing behind a real slicer's header, which is what
            // the review pass's "unknown" bug was made of.
            ("zd-orca-3l.gcode", DocKind::Model),
            // A song with a sleeve. Its cover art is a one-frame video stream
            // by the letter of the container, so `classify_av` used to call it
            // a Video, the player opened a decoder on the picture, and the
            // timeline jumped to the end before a note played. Audio, and the
            // sleeve is something the audio view draws.
            ("ze-tone-cover-3s.mp3", DocKind::Audio),
        ] {
            let path = dir.join(name);
            assert_eq!(
                classify(&path).unwrap_or_else(|e| panic!("{name}: {e}")),
                want,
                "{name}"
            );
        }
    }

    /// **How long a head is, is a decision, and there is one of it.**
    ///
    /// This is the review pass's "unknown on a real gcode file" bug, pinned
    /// from the inside: a slicer writes kilobytes of comments before its first
    /// command, so a 512-byte look at `zd-orca-3l.gcode` genuinely cannot tell
    /// it is a toolpath, and `meta` used to take exactly that look while
    /// `classify` took a 64 KiB one. The two halves of this test are the two
    /// answers — and the second one is now the *only* head anybody reads
    /// (`classify::head`, `meta::head_of`).
    #[test]
    fn a_short_head_cannot_see_a_slicers_first_command_and_a_long_one_can() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        let path = dir.join("zd-orca-3l.gcode");
        let full = head(&path);
        assert!(full.len() > 2_000, "the fixture lost its header");
        // What the old 512-byte head saw: nothing it could name.
        assert_eq!(sniff(&full[..512], &path), Family::Unknown);
        // What `classify` saw, and what the info bar sees now.
        assert_eq!(sniff(&full, &path), Family::Gcode);
        assert_eq!(crate::meta::sniff_path(&path), Family::Gcode);
    }

    /// M13's fixture is the vendored hand (§6 M13): a real font already in
    /// the tree, classified from its first four bytes like every other magic
    /// family — and a `.woff`, which is the same file wrapped for the web and
    /// is deliberately not one of ours.
    #[test]
    fn a_font_is_decided_from_its_first_four_bytes() {
        let caveat =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/fonts/caveat/Caveat.ttf");
        assert_eq!(classify(&caveat).expect("classify"), DocKind::Font);
        assert_eq!(crate::meta::sniff_path(&caveat), Family::Font);

        let named = |bytes: &[u8], name: &str| sniff(bytes, Path::new(name));
        assert_eq!(named(&[0, 1, 0, 0, 0, 9], "face.bin"), Family::Font);
        assert_eq!(named(b"OTTO 	", "face.bin"), Family::Font);
        assert_eq!(named(b"ttcf ", "face.bin"), Family::Font);
        // The name never makes one, and never unmakes one either.
        assert_eq!(named(b"wOFF ", "face.ttf"), Family::Unknown);
        assert_eq!(named(&tiny_png(), "face.ttf"), Family::Png);
    }

    /// The four M10 families, decided from bytes the test writes itself — the
    /// zoo above proves the real files land, and this proves *why* they do.
    #[test]
    fn the_m10_magic_numbers_are_read_from_the_first_bytes() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        // Both spellings of jxl. Only the bare codestream is a real file here;
        // the container is twelve bytes of signature box and nothing else,
        // which is exactly what the sniffer is allowed to see.
        assert_eq!(
            sniff(&[0xff, 0x0a, 0x00, 0x00], Path::new("a.jxl")),
            Family::Jxl
        );
        assert_eq!(sniff(JXL_CONTAINER, Path::new("a.jxl")), Family::Jxl);
        assert_eq!(sniff(EXR_MAGIC, Path::new("a.exr")), Family::Exr);
        assert_eq!(sniff(b"#?RADIANCE\n", Path::new("a.hdr")), Family::Hdr);
        assert_eq!(sniff(b"#?RGBE\n", Path::new("a.hdr")), Family::Hdr);

        // …and the extension cannot invent one of them.
        assert_eq!(sniff(&tiny_png(), Path::new("liar.jxl")), Family::Png);

        // The real files agree with the hand-written bytes.
        for (name, want) in [
            ("t-still.jxl", Family::Jxl),
            ("x-anim-10f.jxl", Family::Jxl),
            ("u-still.exr", Family::Exr),
            ("v-still.hdr", Family::Hdr),
            ("w-art-1p.ai", Family::Pdf),
        ] {
            assert_eq!(crate::meta::sniff_path(&dir.join(name)), want, "{name}");
        }
    }

    /// A RAW is a TIFF plus a name, except for the five families that say so
    /// outright — and those five must be recognized whatever they are called.
    #[test]
    fn raw_magic_beats_the_name_and_the_name_settles_the_rest() {
        let named = |bytes: &[u8], name: &str| sniff(bytes, Path::new(name));

        // Self-naming families, under a deliberately wrong extension.
        assert_eq!(named(b"FUJIFILMCCD-RAW0201", "shot.tif"), Family::Raw);
        assert_eq!(named(b"IIRO\x08\x00\x00\x00", "shot.tif"), Family::Raw);
        assert_eq!(
            named(b"II\x55\x00\x18\x00\x00\x00", "shot.tif"),
            Family::Raw
        );
        assert_eq!(
            named(b"II\x2a\x00\x10\x00\x00\x00CR\x02\x00", "shot.tif"),
            Family::Raw
        );
        let mut cr3 = Vec::new();
        cr3.extend_from_slice(&24u32.to_be_bytes());
        cr3.extend_from_slice(b"ftypcrx ");
        cr3.extend_from_slice(&0u32.to_be_bytes());
        cr3.extend_from_slice(b"crx isom");
        assert_eq!(named(&cr3, "shot.mp4"), Family::Raw);

        // A plain TIFF header is a TIFF or a RAW depending only on the name,
        // which is the whole reason the extension is consulted at all.
        let tiff = b"II\x2a\x00\x08\x00\x00\x00";
        assert_eq!(named(tiff, "scan.tif"), Family::Tiff);
        assert_eq!(named(tiff, "shot.nef"), Family::Raw);
        assert_eq!(named(tiff, "shot.ARW"), Family::Raw);
        assert_eq!(
            named(b"MM\x00\x2a\x00\x00\x00\x08", "shot.pef"),
            Family::Raw
        );

        // And a RAW-named file whose bytes are something else stays what its
        // bytes say.
        assert_eq!(named(&tiny_png(), "shot.dng"), Family::Png);
    }

    /// A RAW written by the `raw` module's own test helpers classifies as a
    /// Still, which is the whole promise: a preview is a picture.
    #[test]
    fn a_test_written_raw_classifies_as_a_still() {
        use crate::raw::tests as raw;
        for (name, bytes) in [
            (
                "shot.nef",
                raw::tiff_raw(1, &raw::jpeg(64, 48), &raw::jpeg(8, 6)),
            ),
            ("shot.cr3", raw::cr3(&raw::jpeg(64, 48), &raw::jpeg(8, 6))),
            ("shot.raf", raw::raf(&raw::jpeg(64, 48))),
        ] {
            let (_dir, path) = fixture(name, &bytes);
            assert_eq!(classify(&path).expect(name), DocKind::Still, "{name}");
            assert_eq!(sniff(&bytes, &path), Family::Raw, "{name}");
        }
    }

    /// The one file this milestone deliberately turns away, and it says why.
    #[test]
    fn a_postscript_era_ai_is_refused_in_words() {
        let (_dir, path) = fixture("logo.ai", b"%!PS-Adobe-3.0 EPSF-3.0\n%%Creator: Adobe");
        let err = classify(&path).expect_err("refused");
        assert!(matches!(err, DocError::Refused(_)), "{err:?}");
        assert!(err.to_string().contains("PostScript"), "{err}");

        // The modern spelling opens, because it is a PDF and nothing else.
        let (_dir, path) = fixture("modern.ai", b"%PDF-1.5\n% art");
        assert_eq!(classify(&path).expect("classify"), DocKind::Pdf);
    }

    /// A mesh is the **last** thing `sniff` will call a file, which is what
    /// keeps an extension from ever outvoting real magic (§6 M11).
    #[test]
    fn a_mesh_is_the_last_answer_sniff_gives() {
        // A `.stl` full of PNG bytes is a PNG, because PNG says so and STL
        // has nothing to say at all.
        assert_eq!(sniff(&tiny_png(), Path::new("part.stl")), Family::Png);
        assert_eq!(sniff(&tiny_png(), Path::new("part.3mf")), Family::Png);
        // A `.obj` that nothing else claimed is a mesh.
        assert_eq!(sniff(b"v 0 0 0\n", Path::new("part.obj")), Family::Model);
        // And a text file that happens to begin with `solid` — the word an
        // ASCII STL opens with — is not one, because it is not called one.
        assert_eq!(
            sniff(b"solid state physics\n", Path::new("notes.txt")),
            Family::Unknown
        );
    }

    /// The magic of each raster family `still.rs` hands to ffmpeg, from bytes
    /// the test writes, and the near misses that must not count.
    #[test]
    fn the_raster_magic_numbers_are_read_from_the_first_bytes() {
        let named = |bytes: &[u8]| sniff(bytes, Path::new("a.bin"));
        assert_eq!(named(b"BM6\x24\0\0"), Family::Bmp);
        assert_eq!(named(b"II\x2a\0\x08\0\0\0"), Family::Tiff);
        assert_eq!(named(b"MM\0\x2a\0\0\0\x08"), Family::Tiff);
        assert_eq!(named(b"qoif\0\0\0\x40"), Family::Qoi);
        assert_eq!(named(b"DDS \x7c\0\0\0\x0f\x10"), Family::Dds);
        assert_eq!(named(b"DDS \x00\0\0\0"), Family::Unknown);
        for magic in [b"P1\n", b"P2 ", b"P3\t", b"P4\n", b"P5\r", b"P6\n"] {
            assert_eq!(named(magic), Family::Pnm, "{magic:?}");
        }
        assert_eq!(named(b"P7\n"), Family::Unknown);
        assert_eq!(named(b"P6x"), Family::Unknown);

        // An icon directory with one 16×16 entry, and the same bytes with a
        // nonzero reserved byte, which is not an icon.
        let mut ico = vec![0, 0, 1, 0, 1, 0, 16, 16, 0, 0, 1, 0, 32, 0];
        ico.extend_from_slice(&[0; 8]);
        assert_eq!(named(&ico), Family::Ico);
        ico[9] = 7;
        assert_eq!(named(&ico), Family::Unknown);
    }

    /// The probe's half of the rule: one picture is a Still, several frames
    /// of the same image codec are a Video.
    #[test]
    fn the_probe_tells_one_picture_from_a_clip() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        assert_eq!(
            classify(&dir.join("zj-still.tga")).expect("tga"),
            DocKind::Still
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        let clip = tmp.path().join("frames.mkv");
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc=size=32x24:rate=10:duration=0.3")
            .args(["-c:v", "png"])
            .arg(&clip)
            .status()
            .expect("ffmpeg");
        assert!(made.success());
        assert_eq!(classify(&clip).expect("clip"), DocKind::Video);
    }

    /// Where a walk sample comes from.
    enum Sample {
        /// A file in `fixtures/`.
        Fixture(&'static str),
        /// Bytes the test builds.
        Bytes(Vec<u8>),
        /// Arguments to the ffmpeg CLI, before the output path.
        Ffmpeg(Vec<&'static str>),
    }

    /// A minimal Monkey's Audio file (version 3.99): descriptor, header, one
    /// seek entry and a frame of silence. ffmpeg reads APE but cannot write it.
    fn ape() -> Vec<u8> {
        let frame = [0u8; 64];
        let (descriptor, header, seek) = (52u32, 24u32, 4u32);
        let mut out = b"MAC ".to_vec();
        out.extend_from_slice(&3990u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        for v in [descriptor, header, seek, 0, frame.len() as u32, 0, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&[0; 16]); // md5
                                         // Compression level, flags, blocks per frame, final frame blocks,
                                         // frame count, bits, channels, sample rate.
        out.extend_from_slice(&2000u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        for v in [73_728u32, 16, 1] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&8000u32.to_le_bytes());
        out.extend_from_slice(&(descriptor + header + seek).to_le_bytes());
        out.extend_from_slice(&frame);
        out
    }

    /// A minimal TAK file: the magic, a STREAMINFO block (8 kHz mono 16-bit,
    /// 800 samples) and the end block. ffmpeg reads TAK but cannot write it.
    fn tak() -> Vec<u8> {
        // STREAMINFO is a little-endian bit stream of (value, width) fields:
        // codec, profile, frame size, samples, data type, rate - 6000,
        // bits - 8, channels - 1, no channel layout.
        let fields: [(u64, u32); 9] = [
            (0, 6),
            (0, 4),
            (0, 4),
            (800, 35),
            (0, 3),
            (2000, 18),
            (8, 5),
            (0, 4),
            (0, 1),
        ];
        let mut info = vec![0u8; 16];
        let mut bit = 0usize;
        for (value, width) in fields {
            for i in 0..width {
                if value >> i & 1 == 1 {
                    info[bit / 8] |= 1 << (bit % 8);
                }
                bit += 1;
            }
        }
        let mut out = b"tBaK".to_vec();
        out.push(1);
        out.extend_from_slice(&((info.len() + 3) as u32).to_le_bytes()[..3]);
        out.extend_from_slice(&info);
        out.extend_from_slice(&tak_crc(&info).to_le_bytes()[..3]);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out
    }

    /// TAK's metadata checksum: CRC-24 with the OpenPGP polynomial. ffmpeg
    /// seeds it with `0xCE04B7` in its byte-swapped table form, which is a
    /// register of `0xB704CE`, and the result is stored low byte first.
    fn tak_crc(data: &[u8]) -> u32 {
        let mut crc = 0xb704ceu32;
        for &b in data {
            crc ^= (b as u32) << 16;
            for _ in 0..8 {
                crc <<= 1;
                if crc & 0x100_0000 != 0 {
                    crc ^= 0x864cfb;
                }
            }
        }
        crc & 0xff_ffff
    }

    /// **Every extension the viewer claims opens as the kind it is listed as.**
    ///
    /// One sample per entry in `OPENABLE_EXTENSIONS`, saved under that
    /// extension and classified. The table must name exactly the list's
    /// extensions, so a format added to the list without a decoder, or a
    /// decoder change that turns a still into a video, fails here.
    #[test]
    fn every_openable_extension_classifies_as_its_kind() {
        use crate::raw::tests::{cr3, jpeg, raf, tiff_raw};
        use DocKind::*;
        use Sample::*;

        let encoded = |format: image::ImageFormat| {
            let img = image::RgbaImage::from_pixel(8, 6, image::Rgba([200, 40, 40, 255]));
            let mut out = std::io::Cursor::new(Vec::new());
            img.write_to(&mut out, format).expect("encode");
            out.into_inner()
        };
        let tiff_shaped_raw = || tiff_raw(1, &jpeg(64, 48), &jpeg(8, 6));
        const V: &[&str] = &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x48:rate=25:duration=0.12",
        ];
        const A: &[&str] = &["-f", "lavfi", "-i", "sine=frequency=440:duration=0.3"];
        let av = |source: &[&'static str], args: &[&'static str]| Ffmpeg([source, args].concat());

        let table: Vec<(&str, DocKind, Sample)> = vec![
            // stills
            ("png", Still, Fixture("a-red-800x600.png")),
            ("jpg", Still, Bytes(jpeg(16, 12))),
            ("jpeg", Still, Bytes(jpeg(16, 12))),
            ("jpe", Still, Bytes(jpeg(16, 12))),
            ("jfif", Still, Bytes(jpeg(16, 12))),
            ("webp", Still, Bytes(encoded(image::ImageFormat::WebP))),
            ("gif", Still, Bytes(encoded(image::ImageFormat::Gif))),
            ("bmp", Still, Fixture("zf-still.bmp")),
            ("tif", Still, Fixture("zg-still.tiff")),
            ("tiff", Still, Fixture("zg-still.tiff")),
            ("avif", Still, Fixture("j-still.avif")),
            ("heic", Still, Fixture("zn-still.heic")),
            ("heif", Still, Fixture("zn-still.heic")),
            ("ico", Still, Fixture("zi-icon-3i.ico")),
            ("qoi", Still, Fixture("zh-still.qoi")),
            ("tga", Still, Fixture("zj-still.tga")),
            ("pnm", Still, Fixture("zk-still.ppm")),
            ("ppm", Still, Fixture("zk-still.ppm")),
            ("pgm", Still, Fixture("zl-still.pgm")),
            ("pbm", Still, Fixture("zm-still.pbm")),
            ("dds", Still, Bytes(crate::still::tests::dds(8, 6))),
            ("jxl", Still, Fixture("t-still.jxl")),
            ("exr", Still, Fixture("u-still.exr")),
            ("hdr", Still, Fixture("v-still.hdr")),
            // vector / documents. An `.svgz` is decided by its name.
            ("svg", Svg, Fixture("o-detail.svg")),
            ("svgz", Svg, Fixture("o-detail.svg")),
            ("pdf", Pdf, Fixture("n-doc-3p.pdf")),
            ("ai", Pdf, Fixture("w-art-1p.ai")),
            // video
            ("mp4", Video, av(V, &["-c:v", "mpeg4", "-f", "mp4"])),
            ("m4v", Video, av(V, &["-c:v", "mpeg4", "-f", "mp4"])),
            ("mov", Video, av(V, &["-c:v", "mpeg4", "-f", "mov"])),
            ("mkv", Video, av(V, &["-c:v", "mpeg4", "-f", "matroska"])),
            ("webm", Video, av(V, &["-c:v", "libvpx", "-f", "webm"])),
            ("avi", Video, av(V, &["-c:v", "mpeg4", "-f", "avi"])),
            ("wmv", Video, av(V, &["-c:v", "wmv2", "-f", "asf"])),
            ("flv", Video, av(V, &["-c:v", "flv", "-f", "flv"])),
            ("mpg", Video, av(V, &["-c:v", "mpeg2video", "-f", "mpeg"])),
            ("mpeg", Video, av(V, &["-c:v", "mpeg2video", "-f", "mpeg"])),
            (
                "m2ts",
                Video,
                av(V, &["-c:v", "mpeg2video", "-f", "mpegts"]),
            ),
            ("ts", Video, av(V, &["-c:v", "mpeg2video", "-f", "mpegts"])),
            ("ogv", Video, av(V, &["-c:v", "libtheora", "-f", "ogg"])),
            ("3gp", Video, av(V, &["-c:v", "mpeg4", "-f", "3gp"])),
            ("mts", Video, av(V, &["-c:v", "mpeg2video", "-f", "mpegts"])),
            ("m2t", Video, av(V, &["-c:v", "mpeg2video", "-f", "mpegts"])),
            ("mxf", Video, av(V, &["-c:v", "mpeg2video", "-f", "mxf"])),
            ("vob", Video, av(V, &["-c:v", "mpeg2video", "-f", "vob"])),
            ("asf", Video, av(V, &["-c:v", "wmv2", "-f", "asf"])),
            ("rm", Video, av(V, &["-c:v", "rv10", "-f", "rm"])),
            ("rmvb", Video, av(V, &["-c:v", "rv20", "-f", "rm"])),
            ("3g2", Video, av(V, &["-c:v", "mpeg4", "-f", "3g2"])),
            ("f4v", Video, av(V, &["-c:v", "libx264", "-f", "f4v"])),
            (
                "y4m",
                Video,
                av(V, &["-pix_fmt", "yuv420p", "-f", "yuv4mpegpipe"]),
            ),
            ("divx", Video, av(V, &["-c:v", "mpeg4", "-f", "avi"])),
            // audio
            ("mp3", Audio, av(A, &["-c:a", "libmp3lame", "-f", "mp3"])),
            ("flac", Audio, av(A, &["-f", "flac"])),
            ("wav", Audio, av(A, &["-f", "wav"])),
            ("ogg", Audio, av(A, &["-c:a", "libvorbis", "-f", "ogg"])),
            ("oga", Audio, av(A, &["-c:a", "flac", "-f", "oga"])),
            ("opus", Audio, av(A, &["-c:a", "libopus", "-f", "opus"])),
            ("m4a", Audio, av(A, &["-c:a", "aac", "-f", "ipod"])),
            ("aac", Audio, av(A, &["-c:a", "aac", "-f", "adts"])),
            ("wma", Audio, av(A, &["-c:a", "wmav2", "-f", "asf"])),
            ("aiff", Audio, av(A, &["-f", "aiff"])),
            ("aif", Audio, av(A, &["-f", "aiff"])),
            ("ape", Audio, Bytes(ape())),
            ("mka", Audio, av(A, &["-c:a", "flac", "-f", "matroska"])),
            ("ac3", Audio, av(A, &["-c:a", "ac3", "-f", "ac3"])),
            (
                "dts",
                Audio,
                av(
                    A,
                    &[
                        "-ar", "48000", "-ac", "2", "-c:a", "dca", "-strict", "-2", "-f", "dts",
                    ],
                ),
            ),
            // Written out: not every ffmpeg build has an AMR encoder. The magic
            // and ten 12.2 kbit/s frames, each a header byte and 31 of speech.
            (
                "amr",
                Audio,
                Bytes(
                    [
                        b"#!AMR\n".to_vec(),
                        [&[0x3c][..], &[0; 31]].concat().repeat(10),
                    ]
                    .concat(),
                ),
            ),
            ("au", Audio, av(A, &["-f", "au"])),
            (
                "ra",
                Audio,
                av(
                    A,
                    &["-ar", "8000", "-ac", "1", "-c:a", "real_144", "-f", "rm"],
                ),
            ),
            ("caf", Audio, av(A, &["-f", "caf"])),
            ("w64", Audio, av(A, &["-f", "w64"])),
            ("tak", Audio, Bytes(tak())),
            // camera raw: the embedded preview is the picture
            ("dng", Still, Bytes(tiff_shaped_raw())),
            ("cr2", Still, Bytes(tiff_shaped_raw())),
            ("cr3", Still, Bytes(cr3(&jpeg(64, 48), &jpeg(8, 6)))),
            ("nef", Still, Bytes(tiff_shaped_raw())),
            ("arw", Still, Bytes(tiff_shaped_raw())),
            ("raf", Still, Bytes(raf(&jpeg(64, 48)))),
            ("orf", Still, Bytes(tiff_shaped_raw())),
            ("rw2", Still, Bytes(tiff_shaped_raw())),
            ("pef", Still, Bytes(tiff_shaped_raw())),
            ("srw", Still, Bytes(tiff_shaped_raw())),
            // 3D models and sliced prints
            ("stl", Model, Fixture("y-cube-20mm.stl")),
            ("obj", Model, Fixture("z-tetra.obj")),
            ("ply", Model, Fixture("za-pyramid.ply")),
            ("3mf", Model, Fixture("zb-plate.3mf")),
            ("gcode", Model, Fixture("zc-print-24l.gcode")),
            ("gco", Model, Fixture("zc-print-24l.gcode")),
            ("g", Model, Fixture("zc-print-24l.gcode")),
            // fonts: decided from their first four bytes
            (
                "ttf",
                Font,
                Bytes(
                    std::fs::read(
                        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                            .join("assets/fonts/caveat/Caveat.ttf"),
                    )
                    .expect("caveat"),
                ),
            ),
            ("otf", Font, Bytes(b"OTTO\0\x0a\0\x80".to_vec())),
            ("ttc", Font, Bytes(b"ttcf\0\x01\0\0".to_vec())),
        ];

        // The table and the list name the same extensions, each once.
        let mut listed: Vec<&str> = crate::siblings::OPENABLE_EXTENSIONS.to_vec();
        let mut sampled: Vec<&str> = table.iter().map(|(ext, _, _)| *ext).collect();
        listed.sort_unstable();
        sampled.sort_unstable();
        assert_eq!(sampled, listed, "the table and OPENABLE_EXTENSIONS differ");

        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        let dir = tempfile::tempdir().expect("tempdir");
        // Four at a time: each ffmpeg run is short, and there are forty-odd.
        let failures: Vec<String> = std::thread::scope(|scope| {
            let workers: Vec<_> = table
                .chunks(table.len().div_ceil(4))
                .map(|chunk| {
                    let (fixtures, dir) = (&fixtures, dir.path());
                    scope.spawn(move || {
                        let mut failures = Vec::new();
                        for (ext, want, sample) in chunk {
                            let path = dir.join(format!("sample.{ext}"));
                            match sample {
                                Fixture(name) => {
                                    std::fs::copy(fixtures.join(name), &path).expect(name);
                                }
                                Bytes(bytes) => std::fs::write(&path, bytes).expect("write"),
                                Ffmpeg(args) => {
                                    let made = std::process::Command::new("ffmpeg")
                                        .args(["-v", "error", "-y"])
                                        .args(args)
                                        .arg(&path)
                                        .status()
                                        .expect("ffmpeg");
                                    assert!(made.success(), "{ext}: ffmpeg could not write it");
                                }
                            }
                            match classify(&path) {
                                Ok(kind) if kind == *want => {}
                                got => failures.push(format!("{ext}: {got:?}, want {want:?}")),
                            }
                        }
                        failures
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().expect("worker"))
                .collect()
        });
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn bmff_image_brands_are_avif_not_video() {
        let mut avif = Vec::new();
        avif.extend_from_slice(&24u32.to_be_bytes());
        avif.extend_from_slice(b"ftypavif");
        avif.extend_from_slice(&0u32.to_be_bytes());
        avif.extend_from_slice(b"avifmif1");
        assert!(is_image_bmff(&avif));
        assert!(!avif_is_sequence(&avif));

        let mut avis = Vec::new();
        avis.extend_from_slice(&24u32.to_be_bytes());
        avis.extend_from_slice(b"ftypavis");
        avis.extend_from_slice(&0u32.to_be_bytes());
        avis.extend_from_slice(b"avisavif");
        assert!(avif_is_sequence(&avis));

        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&24u32.to_be_bytes());
        mp4.extend_from_slice(b"ftypisom");
        mp4.extend_from_slice(&512u32.to_be_bytes());
        mp4.extend_from_slice(b"isomiso2");
        assert!(!is_image_bmff(&mp4));
    }
}
