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
}

/// The container a file's magic says it is. `still.rs` routes on this to pick
/// a decoder; `classify` uses it to decide [`DocKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Png,
    Jpeg,
    Webp,
    Gif,
    /// AVIF/HEIF — an ISO-BMFF `ftyp` box with an image brand.
    Avif,
    Bmp,
    Tiff,
    Pdf,
    Svg,
    /// Not a container we recognize from magic; ask ffmpeg.
    Unknown,
}

/// How much of the file the magic sniffers get to look at. 512 bytes decides
/// the family (§4.2); the animation markers (`acTL`, `ANIM`) sit in the header
/// chunks, comfortably inside 64 KiB.
const HEAD_LEN: usize = 64 * 1024;

/// Classify `path`. Errors only when the file cannot be read or is nothing we
/// can open at all.
pub fn classify(path: &Path) -> Result<DocKind> {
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
        Family::Jpeg | Family::Bmp | Family::Tiff => Ok(DocKind::Still),
        Family::Unknown => classify_av(path),
    }
}

/// The ffmpeg fallback: a real container with a decodable video stream is a
/// Video, audio-only is an Audio, neither is a reject.
fn classify_av(path: &Path) -> Result<DocKind> {
    let info = dv_media::probe(path)?;
    if info.video_codec.is_some() {
        Ok(DocKind::Video)
    } else if info.audio_codec.is_some() {
        Ok(DocKind::Audio)
    } else {
        Err(DocError::Unsupported(path.display().to_string()))
    }
}

/// Read up to [`HEAD_LEN`] bytes. A short file is fine — every sniffer below
/// length-checks before indexing.
fn read_head(path: &Path) -> Result<Vec<u8>> {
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
    if head.starts_with(b"II\x2a\x00") || head.starts_with(b"MM\x00\x2a") {
        return Family::Tiff;
    }
    if is_image_bmff(head) {
        return Family::Avif;
    }
    if is_svg(head, path) {
        return Family::Svg;
    }
    Family::Unknown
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
    Some(std::iter::once(&head[8..12]).chain(head[16..end].chunks_exact(4)))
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
        ] {
            let path = dir.join(name);
            assert_eq!(
                classify(&path).unwrap_or_else(|e| panic!("{name}: {e}")),
                want,
                "{name}"
            );
        }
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
