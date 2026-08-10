//! Still decode (§4.2): jpeg/png/webp/gif/bmp/tiff through the `image` crate,
//! avif/heif through ffmpeg (dav1d — no libavif dependency), and EXIF
//! orientation read with `kamadak-exif`.
//!
//! **Orientation is never baked into the pixels.** [`Still::orientation`] is
//! reported to the app layer, which applies it as a display transform (a UV
//! permutation on the quad it draws). Rotating a 60-megapixel buffer on the
//! cold-start path to achieve exactly what the GPU does for free would be
//! silly, and a later crop/save wants the source pixels in source order.

use std::path::Path;

use crate::classify::{sniff, Family};
use crate::{DocError, Result};

/// A decoded still: tightly packed RGBA8, `width * height * 4` bytes.
pub struct Still {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// How the pixels must be transformed for display. Already-upright files
    /// report [`Orientation::Normal`].
    pub orientation: Orientation,
}

/// The eight EXIF orientations (EXIF 2.3 tag 0x0112), named for what the
/// *viewer* must do, not for what the camera did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Orientation {
    /// 1 — already upright.
    #[default]
    Normal,
    /// 2 — mirrored left-to-right.
    FlipH,
    /// 3 — half turn.
    Rotate180,
    /// 4 — mirrored top-to-bottom.
    FlipV,
    /// 5 — mirrored, then a quarter turn clockwise.
    Transpose,
    /// 6 — a quarter turn clockwise.
    Rotate90,
    /// 7 — mirrored, then three quarter turns clockwise.
    Transverse,
    /// 8 — three quarter turns clockwise.
    Rotate270,
}

impl Orientation {
    /// Map an EXIF tag value. Anything outside 1..=8 (including the 0 some
    /// broken writers emit) means "no idea" — show the pixels as they are.
    pub fn from_exif(value: u16) -> Orientation {
        match value {
            2 => Orientation::FlipH,
            3 => Orientation::Rotate180,
            4 => Orientation::FlipV,
            5 => Orientation::Transpose,
            6 => Orientation::Rotate90,
            7 => Orientation::Transverse,
            8 => Orientation::Rotate270,
            _ => Orientation::Normal,
        }
    }

    /// The EXIF value this orientation came from — the inverse of
    /// [`Orientation::from_exif`] over its valid range.
    pub fn to_exif(self) -> u16 {
        match self {
            Orientation::Normal => 1,
            Orientation::FlipH => 2,
            Orientation::Rotate180 => 3,
            Orientation::FlipV => 4,
            Orientation::Transpose => 5,
            Orientation::Rotate90 => 6,
            Orientation::Transverse => 7,
            Orientation::Rotate270 => 8,
        }
    }

    /// Does displaying this swap width and height? True for the four quarter
    /// turns.
    pub fn swaps_axes(self) -> bool {
        matches!(
            self,
            Orientation::Transpose
                | Orientation::Rotate90
                | Orientation::Transverse
                | Orientation::Rotate270
        )
    }

    /// Is the transform mirrored (an odd number of reflections)?
    pub fn mirrored(self) -> bool {
        matches!(
            self,
            Orientation::FlipH
                | Orientation::FlipV
                | Orientation::Transpose
                | Orientation::Transverse
        )
    }

    /// Clockwise rotation in degrees, applied *after* any mirroring.
    pub fn rotation_degrees(self) -> u32 {
        match self {
            Orientation::Normal | Orientation::FlipH => 0,
            Orientation::Rotate90 | Orientation::Transpose => 90,
            Orientation::Rotate180 | Orientation::FlipV => 180,
            Orientation::Rotate270 | Orientation::Transverse => 270,
        }
    }

    /// The display size of a `w × h` source under this orientation.
    pub fn apply_to_size(self, w: u32, h: u32) -> (u32, u32) {
        if self.swaps_axes() {
            (h, w)
        } else {
            (w, h)
        }
    }
}

/// Decode `path` to RGBA. Errors if the file is not a still-image format this
/// milestone handles.
pub fn decode_still(path: &Path) -> Result<Still> {
    let head = read_head(path)?;
    let family = sniff(&head, path);

    // A RAW is the one family whose orientation does not come from the file
    // the viewer was handed: the pixels are the *preview's*, so the tag that
    // governs them is the preview's own (`raw::Preview::orientation`, which is
    // where the double-apply this could have been is settled).
    let (width, height, rgba, orientation) = match family {
        Family::Png | Family::Jpeg | Family::Webp | Family::Gif | Family::Bmp | Family::Tiff => {
            with(decode_with_image_crate(path)?, read_orientation(path))
        }
        // Everything ffmpeg decodes for us: avif/heif through dav1d, and
        // M10's three additions — jxl through libjxl, exr and hdr through
        // ffmpeg's own decoders. One frame, swscaled to RGBA.
        Family::Avif | Family::Jxl | Family::Exr | Family::Hdr => {
            with(decode_with_ffmpeg(path)?, read_orientation(path))
        }
        Family::Raw => {
            let preview = crate::raw::preview(path)?;
            let orientation = preview.orientation();
            let img = image::load_from_memory(&preview.jpeg)?.to_rgba8();
            let (w, h) = (img.width(), img.height());
            (w, h, img.into_raw(), orientation)
        }
        Family::Pdf => return Err(DocError::NotYetImplemented("PDF")),
        Family::Svg => return Err(DocError::NotYetImplemented("SVG")),
        // A mesh has no pixels to decode — it is drawn, not decoded (§6 M11),
        // and neither has the toolpath a slicer wrote from one (§6 M14).
        Family::Model => return Err(DocError::NotYetImplemented("3D model")),
        Family::Gcode => return Err(DocError::NotYetImplemented("G-code")),
        // Neither has a font: it is *set* (§6 M13), on a specimen sheet the
        // vector layer composes.
        Family::Font => return Err(DocError::NotYetImplemented("font")),
        Family::Unknown => {
            return Err(DocError::Unsupported(path.display().to_string()));
        }
    };

    Ok(Still {
        width,
        height,
        rgba,
        orientation,
    })
}

/// Glue a decoder's `(w, h, rgba)` to the orientation the container declared.
fn with(
    decoded: (u32, u32, Vec<u8>),
    orientation: Option<Orientation>,
) -> (u32, u32, Vec<u8>, Orientation) {
    let (w, h, rgba) = decoded;
    (w, h, rgba, orientation.unwrap_or_default())
}

/// EXIF orientation, if the file carries one. Absence is the overwhelmingly
/// common case and is not an error.
pub fn read_orientation(path: &Path) -> Option<Orientation> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let exif = exif::Reader::new()
        .read_from_container(&mut reader)
        .ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    let value = field.value.get_uint(0)?;
    Some(Orientation::from_exif(value as u16))
}

fn decode_with_image_crate(path: &Path) -> Result<(u32, u32, Vec<u8>)> {
    let img = image::ImageReader::open(path)?
        .with_guessed_format()?
        .decode()?
        .to_rgba8();
    let (w, h) = (img.width(), img.height());
    Ok((w, h, img.into_raw()))
}

/// AVIF/HEIF via ffmpeg: decode the first frame and swscale it to RGBA. Going
/// through ffmpeg (and therefore dav1d) rather than adding libavif keeps the
/// viewer's codec surface identical to delightvideo's (§4.2).
fn decode_with_ffmpeg(path: &Path) -> Result<(u32, u32, Vec<u8>)> {
    use dv_media::ffmpeg;
    use ffmpeg::software::scaling::{Context as Scaler, Flags as ScaleFlags};
    use ffmpeg::util::frame::video::Video as VideoFrame;

    // Idempotent; dv-media does the same from each of its entry points.
    ffmpeg::init().map_err(|e| DocError::Decode(format!("ffmpeg init: {e}")))?;

    let mut ictx = ffmpeg::format::input(&path)
        .map_err(|e| DocError::Decode(format!("{}: {e}", path.display())))?;
    let stream = ictx
        .streams()
        .best(ffmpeg::media::Type::Video)
        .ok_or_else(|| DocError::Decode(format!("{}: no image stream", path.display())))?;
    let vindex = stream.index();
    let ctx = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
        .map_err(|e| DocError::Decode(e.to_string()))?;
    let mut decoder = ctx
        .decoder()
        .video()
        .map_err(|e| DocError::Decode(e.to_string()))?;

    let mut decoded = VideoFrame::empty();
    let mut got = false;
    for (s, packet) in ictx.packets() {
        if s.index() != vindex {
            continue;
        }
        decoder
            .send_packet(&packet)
            .map_err(|e| DocError::Decode(e.to_string()))?;
        if decoder.receive_frame(&mut decoded).is_ok() {
            got = true;
            break;
        }
    }
    if !got {
        decoder
            .send_eof()
            .map_err(|e| DocError::Decode(e.to_string()))?;
        got = decoder.receive_frame(&mut decoded).is_ok();
    }
    if !got {
        return Err(DocError::Decode(format!(
            "{}: decoded no frames",
            path.display()
        )));
    }

    let (w, h) = (decoded.width().max(1), decoded.height().max(1));
    let mut scaler = Scaler::get(
        decoded.format(),
        w,
        h,
        ffmpeg::format::Pixel::RGBA,
        w,
        h,
        ScaleFlags::BILINEAR,
    )
    .map_err(|e| DocError::Decode(e.to_string()))?;
    let mut rgba = VideoFrame::empty();
    scaler
        .run(&decoded, &mut rgba)
        .map_err(|e| DocError::Decode(e.to_string()))?;

    // swscale pads rows; hand back a tightly packed buffer.
    let stride = rgba.stride(0);
    let row = w as usize * 4;
    let plane = rgba.data(0);
    let mut out = Vec::with_capacity(row * h as usize);
    for y in 0..h as usize {
        let start = y * stride;
        match plane.get(start..start + row) {
            Some(s) => out.extend_from_slice(s),
            // A plane shorter than its own stride says it should be is not
            // worth a panic — the rest of the picture goes out black, which is
            // the answer `animated::pack_rgba` gives to the same question.
            None => {
                out.resize(row * h as usize, 0);
                break;
            }
        }
    }
    Ok((w, h, out))
}

/// 512 bytes is enough for every magic number `sniff` looks at.
fn read_head(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = [0u8; 512];
    let n = f.read(&mut buf)?;
    Ok(buf[..n].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_exif_value_maps_to_its_orientation() {
        let expected = [
            (1u16, Orientation::Normal),
            (2, Orientation::FlipH),
            (3, Orientation::Rotate180),
            (4, Orientation::FlipV),
            (5, Orientation::Transpose),
            (6, Orientation::Rotate90),
            (7, Orientation::Transverse),
            (8, Orientation::Rotate270),
        ];
        for (value, want) in expected {
            assert_eq!(Orientation::from_exif(value), want, "exif {value}");
            assert_eq!(want.to_exif(), value);
        }
    }

    /// 0 and 9 are the two out-of-range values seen in the wild; both must
    /// degrade to "show it as it is", never to a panic or a wrong rotation.
    #[test]
    fn out_of_range_exif_values_are_upright() {
        for value in [0u16, 9, 255, u16::MAX] {
            assert_eq!(Orientation::from_exif(value), Orientation::Normal);
        }
    }

    #[test]
    fn only_quarter_turns_swap_the_axes() {
        for value in 1..=8u16 {
            let o = Orientation::from_exif(value);
            let swaps = matches!(value, 5..=8);
            assert_eq!(o.swaps_axes(), swaps, "exif {value}");
            assert_eq!(o.apply_to_size(100, 50), if swaps { (50, 100) } else { (100, 50) });
        }
    }

    #[test]
    fn mirroring_matches_the_even_exif_reflections() {
        assert!(!Orientation::Normal.mirrored());
        assert!(Orientation::FlipH.mirrored());
        assert!(!Orientation::Rotate180.mirrored());
        assert!(Orientation::FlipV.mirrored());
        assert!(Orientation::Transpose.mirrored());
        assert!(!Orientation::Rotate90.mirrored());
        assert!(Orientation::Transverse.mirrored());
        assert!(!Orientation::Rotate270.mirrored());
    }

    /// A JPEG carrying `Orientation = 6` must come back as `Rotate90` with its
    /// pixels *untouched* — the whole point of reporting rather than applying.
    #[test]
    fn exif_orientation_is_read_and_not_baked_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rotated.jpg");
        std::fs::write(&path, jpeg_with_exif_orientation(6)).expect("write jpeg");

        assert_eq!(read_orientation(&path), Some(Orientation::Rotate90));
        let still = decode_still(&path).expect("decode");
        assert_eq!(still.orientation, Orientation::Rotate90);
        // Source dimensions, in source order: 16 wide, 8 tall.
        assert_eq!((still.width, still.height), (16, 8));
        // The display size is what swaps.
        assert_eq!(
            still.orientation.apply_to_size(still.width, still.height),
            (8, 16)
        );
    }

    /// A 16×8 JPEG with a hand-built EXIF APP1 segment holding just the
    /// orientation tag.
    fn jpeg_with_exif_orientation(value: u16) -> Vec<u8> {
        let img = image::RgbImage::from_fn(16, 8, |x, _| image::Rgb([x as u8 * 16, 40, 90]));
        let mut jpeg = std::io::Cursor::new(Vec::new());
        img.write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        let mut jpeg = jpeg.into_inner();

        // Little-endian TIFF with a one-entry IFD0.
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II\x2a\x00");
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
        tiff.extend_from_slice(&1u16.to_le_bytes()); // entry count
        tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation
        tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_le_bytes()); // count
        tiff.extend_from_slice(&(value as u32).to_le_bytes()); // inline value
        tiff.extend_from_slice(&0u32.to_le_bytes()); // no next IFD

        let mut app1: Vec<u8> = vec![0xff, 0xe1];
        app1.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);

        // Straight after the SOI marker.
        jpeg.splice(2..2, app1);
        jpeg
    }

    /// M10's three ffmpeg stills, against the real generated fixtures rather
    /// than against the assumption that the decoders are there (§6 M10, §7
    /// risk 7 — a build's codec list is a fact about the machine).
    ///
    /// The two float formats are the point: `exr` and `hdr` carry more range
    /// than a screen has, and what lands here is whatever swscale makes of
    /// that. It is not a tone map and §6 says so — a proper one is a Future
    /// idea — so what is asserted is that the picture arrives, is the right
    /// size, and is not one flat colour.
    #[test]
    fn the_m10_still_fixtures_decode_through_ffmpeg() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        for name in ["t-still.jxl", "u-still.exr", "v-still.hdr"] {
            let still = decode_still(&dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((still.width, still.height), (160, 120), "{name}");
            assert_eq!(still.rgba.len(), 160 * 120 * 4, "{name}");
            assert_eq!(still.orientation, Orientation::Normal, "{name}");
            // `testsrc2` is a colour bar pattern; a decode that came back as
            // one flat value would pass every check above.
            let distinct = still
                .rgba
                .chunks_exact(4)
                .map(|p| (p[0], p[1], p[2]))
                .collect::<std::collections::HashSet<_>>();
            assert!(distinct.len() > 8, "{name}: {} colours", distinct.len());
        }
    }

    /// A camera RAW decodes to its **embedded preview**, at the preview's own
    /// size and the preview's own orientation — the whole of §6 M10's RAW
    /// promise, through the same `decode_still` every other still uses.
    #[test]
    fn a_raw_decodes_to_its_embedded_preview() {
        use crate::raw::tests as raw;
        let dir = tempfile::tempdir().expect("tempdir");

        // The container says a quarter turn and the preview says nothing, so
        // the container's tag is what the picture wears — once.
        let path = dir.path().join("shot.nef");
        std::fs::write(
            &path,
            raw::tiff_raw(6, &raw::jpeg(120, 80), &raw::jpeg(16, 12)),
        )
        .expect("write");
        let still = decode_still(&path).expect("decode");
        assert_eq!((still.width, still.height), (120, 80), "the big preview");
        assert_eq!(still.orientation, Orientation::Rotate90);
        assert_eq!(still.rgba.len(), 120 * 80 * 4);

        // The same file with a preview that carries its own upright tag: the
        // container's rotation is *not* applied on top of it.
        let path = dir.path().join("shot2.nef");
        std::fs::write(
            &path,
            raw::tiff_raw(6, &raw::jpeg_with_orientation(120, 80, 1), &raw::jpeg(16, 12)),
        )
        .expect("write");
        assert_eq!(decode_still(&path).expect("decode").orientation, Orientation::Normal);

        // And a RAW with nothing in it to show says so, rather than failing as
        // a decode of the sensor data.
        let path = dir.path().join("bare.dng");
        std::fs::write(&path, b"II\x2a\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00").expect("write");
        let Err(err) = decode_still(&path) else {
            panic!("a RAW with no preview must be refused");
        };
        assert!(err.to_string().contains("no embedded preview"), "{err}");
    }

    #[test]
    fn a_generated_png_decodes_to_rgba() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tiny.png");
        let img = image::RgbaImage::from_fn(8, 4, |x, y| {
            image::Rgba([x as u8 * 30, y as u8 * 60, 200, 255])
        });
        img.save(&path).expect("write png");

        let still = decode_still(&path).expect("decode");
        assert_eq!((still.width, still.height), (8, 4));
        assert_eq!(still.rgba.len(), 8 * 4 * 4);
        // A PNG carries no EXIF here, so it must be upright.
        assert_eq!(still.orientation, Orientation::Normal);
        // Spot-check a pixel round-tripped intact.
        let px = &still.rgba[(2 * 8 + 3) * 4..][..4];
        assert_eq!(px, &[90, 120, 200, 255]);
    }
}
