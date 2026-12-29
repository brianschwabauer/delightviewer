//! Still decode (§4.2): jpeg/png/webp/gif through the `image` crate,
//! avif/heif through ffmpeg (dav1d — no libavif dependency), the other raster
//! formats through ffmpeg too, and EXIF orientation read with `kamadak-exif`.
//!
//! The float formats — exr and hdr — get a **tone map** on the way down to
//! 8-bit rather than a clip; `tone_map` below is the curve.
//!
//! **Orientation is never baked into the pixels.** [`Still::orientation`] is
//! reported to the app layer, which applies it as a display transform (a UV
//! permutation on the quad it draws). Rotating a 60-megapixel buffer on the
//! cold-start path to achieve exactly what the GPU does for free would be
//! silly, and a later crop/save wants the source pixels in source order.
//!
//! **Color is converted to sRGB at decode.** A file that declares another
//! color space — an embedded ICC profile, a JPEG whose EXIF says Adobe RGB,
//! an ffmpeg frame's primaries — has its pixels converted (`icc`) before
//! anything else sees them, so the grade, the histogram and the savers all
//! work in the sRGB they assume. Untagged and sRGB files skip the pass.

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
    /// The name of the color profile the file declared, when it is not sRGB.
    /// The pixels have been converted from it to sRGB already, unless it is a
    /// kind of profile `icc` does not convert from. `None` for sRGB and for
    /// files that declare nothing.
    pub profile: Option<String>,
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

    /// Clockwise rotation in degrees, with any mirroring applied *after* it —
    /// the pairing [`Orientation::from_parts`] puts back together, and the one
    /// a unit test holds the two accessors to.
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

    /// All eight, in EXIF order — the whole group, for the sweeps below and for
    /// anything that has to search it.
    pub const ALL: [Orientation; 8] = [
        Orientation::Normal,
        Orientation::FlipH,
        Orientation::Rotate180,
        Orientation::FlipV,
        Orientation::Transpose,
        Orientation::Rotate90,
        Orientation::Transverse,
        Orientation::Rotate270,
    ];

    /// The **source** UV a display UV samples under this orientation — the
    /// transform itself, written backwards, which is the direction a texture
    /// lookup and a coordinate map both want.
    ///
    /// This is the definition every other method here is derived from: the
    /// eight lines below are the group, and [`Orientation::then`] finds a
    /// composition by matching against them rather than by carrying a
    /// hand-written 8×8 table nobody could check.
    pub fn source_uv(self, u: f32, v: f32) -> (f32, f32) {
        match self {
            Orientation::Normal => (u, v),
            Orientation::FlipH => (1.0 - u, v),
            Orientation::Rotate180 => (1.0 - u, 1.0 - v),
            Orientation::FlipV => (u, 1.0 - v),
            Orientation::Transpose => (v, u),
            Orientation::Rotate90 => (v, 1.0 - u),
            Orientation::Transverse => (1.0 - v, 1.0 - u),
            Orientation::Rotate270 => (1.0 - v, u),
        }
    }

    /// This orientation, and then `next` on top of it (§6 M15).
    ///
    /// **The eight EXIF orientations are the whole dihedral group** — every
    /// rotation by a quarter turn, with or without a mirror — so a user's
    /// rotate/flip and a file's own EXIF tag are the same kind of thing and
    /// compose into a third member of the same set. That is what lets the edit
    /// layer's rotation ride the machinery §4.2 already has for the tag
    /// instead of standing up a second transform beside it.
    ///
    /// Found by search over [`Orientation::source_uv`], at the two corners that
    /// pin a member down: the composed map takes a display point through
    /// `next`'s inverse and then through `self`'s, so the arithmetic is exact
    /// (every coordinate is 0 or 1) and cannot disagree with what is drawn.
    pub fn then(self, next: Orientation) -> Orientation {
        Orientation::ALL
            .into_iter()
            .find(|candidate| {
                [(0.0f32, 0.0f32), (1.0, 0.0)].into_iter().all(|(u, v)| {
                    let (nu, nv) = next.source_uv(u, v);
                    candidate.source_uv(u, v) == self.source_uv(nu, nv)
                })
            })
            // Unreachable: the group is closed, so the composition is in it.
            .unwrap_or(Orientation::Normal)
    }

    /// The orientation that undoes this one — `o.then(o.inverse())` is
    /// [`Orientation::Normal`]. The four mirrors and the half turn are their
    /// own inverses; the two quarter turns are each other's.
    pub fn inverse(self) -> Orientation {
        Orientation::ALL
            .into_iter()
            .find(|candidate| self.then(*candidate) == Orientation::Normal)
            .unwrap_or(Orientation::Normal)
    }

    /// Rebuild one from the two numbers a *control* thinks in: is it mirrored,
    /// and how far round is it — the inverse of [`Orientation::mirrored`] and
    /// [`Orientation::rotation_degrees`] taken together.
    ///
    /// The edit toolbar's rotate rows are absolute ("Rotate 180°") and its flip
    /// rows are toggles, so it needs to be able to change one half of an
    /// orientation while leaving the other alone. Degrees are taken modulo a
    /// full turn and snapped to the nearest quarter, because a control that
    /// asks for 45° is asking for something this group does not have.
    ///
    /// The pairing is **turn, then mirror left-to-right**, which is the reading
    /// [`Orientation::rotation_degrees`] and [`Orientation::mirrored`] already
    /// took the enum apart under.
    pub fn from_parts(mirrored: bool, degrees: u32) -> Orientation {
        let quarter = (degrees / 90) % 4;
        match (mirrored, quarter) {
            (false, 0) => Orientation::Normal,
            (false, 1) => Orientation::Rotate90,
            (false, 2) => Orientation::Rotate180,
            (false, _) => Orientation::Rotate270,
            (true, 0) => Orientation::FlipH,
            (true, 1) => Orientation::Transpose,
            (true, 2) => Orientation::FlipV,
            (true, _) => Orientation::Transverse,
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
    // where the double-apply this could have been is settled). The preview is
    // what a RAW is *viewed* as; edit mode puts a develop of the sensor data
    // in its place where `rawdev` can make one, and that happens above this
    // function, not in it.
    let (width, height, mut rgba, orientation, declared) = match family {
        Family::Png | Family::Jpeg | Family::Webp | Family::Gif => {
            let reader = image::ImageReader::open(path)?.with_guessed_format()?;
            let (w, h, rgba, icc) = decode_with_image_crate(reader)?;
            let exif = read_exif(path);
            let declared = declared_profile(icc, family == Family::Jpeg, exif.as_ref());
            (w, h, rgba, orientation_of(exif.as_ref()), declared)
        }
        // Everything ffmpeg decodes for us: avif/heif through dav1d, and
        // M10's three additions — jxl through libjxl, exr and hdr through
        // ffmpeg's own decoders — and the plain raster formats (bmp, tiff,
        // qoi, ico, dds, netpbm), which the `image` crate is built without.
        // One frame, swscaled to RGBA — or tone-mapped to it, for the two that
        // decode to float. An icon shows its largest size.
        f @ (Family::Avif
        | Family::Jxl
        | Family::Exr
        | Family::Hdr
        | Family::Bmp
        | Family::Tiff
        | Family::Qoi
        | Family::Ico
        | Family::Dds
        | Family::Pnm) => {
            // The corruption harness keeps out what this method names.
            debug_assert!(f.decoded_by_ffmpeg(), "{f:?}");
            let (w, h, rgba, declared) = decode_with_ffmpeg(path, f == Family::Ico)?;
            let orientation = read_orientation(path).unwrap_or_default();
            (w, h, rgba, orientation, declared)
        }
        // No magic named it, but the probe found one picture (a TGA).
        Family::Unknown if crate::classify::probe_says_one_image(path) => {
            let (w, h, rgba, declared) = decode_with_ffmpeg(path, false)?;
            (w, h, rgba, Orientation::Normal, declared)
        }
        // The preview is a JPEG, so it is color managed as one: its own
        // profile, or its own EXIF saying Adobe RGB. A CR2 developed from the
        // sensor data never comes through here; `rawdev` makes sRGB itself.
        Family::Raw => {
            let preview = crate::raw::preview(path)?;
            let orientation = preview.orientation();
            let reader = image::ImageReader::new(std::io::Cursor::new(&preview.jpeg))
                .with_guessed_format()?;
            let (w, h, rgba, icc) = decode_with_image_crate(reader)?;
            let exif = if icc.is_none() {
                exif::Reader::new()
                    .read_from_container(&mut std::io::Cursor::new(&preview.jpeg))
                    .ok()
            } else {
                None
            };
            let declared = declared_profile(icc, true, exif.as_ref());
            (w, h, rgba, orientation, declared)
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

    // Straight after the decode, before anything else sees the pixels: from
    // here on everything works in the sRGB it assumes.
    let profile = into_srgb(&mut rgba, declared, path);

    Ok(Still {
        width,
        height,
        rgba,
        orientation,
        profile,
    })
}

/// Where a decoded still says its colors are.
enum Declared {
    /// An embedded ICC profile.
    Icc(Vec<u8>),
    /// A color space named by a tag rather than a profile.
    Known(crate::icc::Known),
}

/// The color space a decoder's file declares: its ICC profile, or for a JPEG
/// without one, EXIF saying Adobe RGB the way cameras set to it write it —
/// `ColorSpace` uncalibrated and the interop index `R03`.
fn declared_profile(
    icc: Option<Vec<u8>>,
    jpeg: bool,
    exif: Option<&exif::Exif>,
) -> Option<Declared> {
    if let Some(icc) = icc {
        return Some(Declared::Icc(icc));
    }
    let exif = exif.filter(|_| jpeg)?;
    let uncalibrated = exif
        .get_field(exif::Tag::ColorSpace, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        == Some(0xFFFF);
    let r03 = exif
        .get_field(exif::Tag::InteroperabilityIndex, exif::In::PRIMARY)
        .is_some_and(|f| match &f.value {
            exif::Value::Ascii(v) => v.first().is_some_and(|s| s.starts_with(b"R03")),
            _ => false,
        });
    (uncalibrated && r03).then_some(Declared::Known(crate::icc::Known::AdobeRgb))
}

/// Convert `rgba` to sRGB from what the file declared, and name the profile
/// for the details table when it is not sRGB. sRGB, and a file that declares
/// nothing, cost no pixel pass at all.
fn into_srgb(rgba: &mut [u8], declared: Option<Declared>, path: &Path) -> Option<String> {
    let profile = match declared? {
        Declared::Known(known) => crate::icc::Profile::known(known),
        Declared::Icc(bytes) => match crate::icc::parse(&bytes) {
            Ok(profile) => profile,
            Err(e) => {
                log::debug!("{}: color profile ignored: {e}", path.display());
                return None;
            }
        },
    };
    if let Some(why) = profile.unsupported() {
        log::debug!(
            "{}: color profile \"{}\" left as it is: {why}",
            path.display(),
            profile.name
        );
        return Some(profile.name);
    }
    // False only for sRGB, which is left alone and not named.
    if !profile.to_srgb(rgba) {
        return None;
    }
    Some(profile.name)
}

/// The file's EXIF, if it carries any. Absence is the overwhelmingly common
/// case and is not an error.
fn read_exif(path: &Path) -> Option<exif::Exif> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    exif::Reader::new().read_from_container(&mut reader).ok()
}

fn orientation_of(exif: Option<&exif::Exif>) -> Orientation {
    exif.and_then(|exif| {
        let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
        let value = field.value.get_uint(0)?;
        Some(Orientation::from_exif(value as u16))
    })
    .unwrap_or_default()
}

/// EXIF orientation, if the file carries one.
pub fn read_orientation(path: &Path) -> Option<Orientation> {
    let file = std::fs::File::open(path).ok()?;
    read_orientation_from(&mut std::io::BufReader::new(file))
}

/// EXIF orientation from a reader, for a caller that holds only the start of
/// the file and must not read more of it.
pub fn read_orientation_from<R: std::io::BufRead + std::io::Seek>(
    reader: &mut R,
) -> Option<Orientation> {
    let exif = exif::Reader::new().read_from_container(reader).ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    let value = field.value.get_uint(0)?;
    Some(Orientation::from_exif(value as u16))
}

/// Width, height, RGBA8, and the ICC profile the file embedded.
type WithIcc = (u32, u32, Vec<u8>, Option<Vec<u8>>);

/// Decode through the `image` crate to RGBA8, with the embedded ICC profile
/// if there is one. The decoder is built by hand rather than by
/// `ImageReader::decode` only so the profile can be asked for; the limits
/// and the output are the same.
fn decode_with_image_crate<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
) -> Result<WithIcc> {
    use image::ImageDecoder;
    let mut decoder = reader.into_decoder()?;
    // A profile chunk that will not read costs the profile, not the picture.
    let icc = decoder.icc_profile().ok().flatten();
    image::Limits::default().reserve(decoder.total_bytes())?;
    let img = image::DynamicImage::from_decoder(decoder)?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    Ok((w, h, img.into_raw(), icc))
}

/// AVIF/HEIF via ffmpeg: decode the first frame and swscale it to RGBA. Going
/// through ffmpeg (and therefore dav1d) rather than adding libavif keeps the
/// viewer's codec surface identical to delightvideo's (§4.2).
///
/// `largest` picks the stream with the most pixels instead of ffmpeg's best
/// one. An icon is one stream per size, and ffmpeg's pick is the first.
fn decode_with_ffmpeg(path: &Path, largest: bool) -> Result<(u32, u32, Vec<u8>, Option<Declared>)> {
    use dv_media::ffmpeg;
    use ffmpeg::software::scaling::{Context as Scaler, Flags as ScaleFlags};
    use ffmpeg::util::frame::video::Video as VideoFrame;

    // Idempotent; dv-media does the same from each of its entry points.
    ffmpeg::init().map_err(|e| DocError::Decode(format!("ffmpeg init: {e}")))?;

    let mut ictx = ffmpeg::format::input(&path)
        .map_err(|e| DocError::Decode(format!("{}: {e}", path.display())))?;
    let stream = if largest {
        ictx.streams()
            .filter(|s| s.parameters().medium() == ffmpeg::media::Type::Video)
            .max_by_key(|s| {
                ffmpeg::codec::context::Context::from_parameters(s.parameters())
                    .and_then(|c| c.decoder().video())
                    .map(|d| d.width() as u64 * d.height() as u64)
                    .unwrap_or(0)
            })
    } else {
        ictx.streams().best(ffmpeg::media::Type::Video)
    }
    .ok_or_else(|| DocError::Decode(format!("{}: no image stream", path.display())))?;
    let vindex = stream.index();
    let ctx = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
        .map_err(|e| DocError::Decode(e.to_string()))?;
    let mut decoder = ctx
        .decoder()
        .video()
        .map_err(|e| DocError::Decode(e.to_string()))?;
    // Asked of the stream's header first, so a picture past the cap is not
    // decoded at all, and of the frame after, since that is what gets copied.
    check_pixels(path, decoder.width(), decoder.height())?;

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
    check_pixels(path, w, h)?;

    // The one fork in this function: a frame that came back as float carries
    // more range than a screen has, and swscale's answer to that is a clip
    // (worse, `swscale` clips float→float too, so there is no widening its way
    // out of it). Read the planes and map the range ourselves. The test is the
    // *pixel format*, not the family, so an exr that decodes to integer takes
    // the ordinary path and a future float decoder takes this one for free.
    //
    // The float path is also left out of color management: the tone map
    // already ends in an sRGB encode.
    if let Some(layout) = FloatLayout::of(decoded.format()) {
        return Ok((w, h, tone_map_frame(&decoded, layout, w, h), None));
    }
    let declared = frame_color(&decoded, &decoder, path);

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
    dv_media::read_as_tagged(&mut scaler, &decoded);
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
    Ok((w, h, out, declared))
}

/// What color space an ffmpeg frame says it is in: an ICC profile attached
/// to it, or else its primaries and transfer, as the frame or the decoder
/// report them. BT.709 and sRGB are the default and declare nothing. A PQ or
/// HLG frame is HDR, which is out of scope here, so it is left as it is.
fn frame_color(
    frame: &dv_media::ffmpeg::util::frame::video::Video,
    decoder: &dv_media::ffmpeg::decoder::Video,
    path: &Path,
) -> Option<Declared> {
    use crate::icc::Known;
    use dv_media::ffmpeg::color::{Primaries, TransferCharacteristic as Trc};
    use dv_media::ffmpeg::util::frame::side_data::Type;

    if let Some(icc) = frame.side_data(Type::IccProfile) {
        return Some(Declared::Icc(icc.data().to_vec()));
    }
    let primaries = match frame.color_primaries() {
        Primaries::Unspecified => decoder.color_primaries(),
        p => p,
    };
    let trc = match frame.color_transfer_characteristic() {
        Trc::Unspecified => decoder.color_transfer_characteristic(),
        t => t,
    };
    if matches!(trc, Trc::SMPTE2084 | Trc::ARIB_STD_B67) {
        log::debug!(
            "{}: an HDR transfer ({trc:?}) is shown as it is",
            path.display()
        );
        return None;
    }
    let sdr_709 = matches!(
        trc,
        Trc::BT709 | Trc::SMPTE170M | Trc::BT2020_10 | Trc::BT2020_12 | Trc::Unspecified
    );
    match primaries {
        Primaries::SMPTE432 if matches!(trc, Trc::IEC61966_2_1 | Trc::Unspecified) => {
            Some(Declared::Known(Known::DisplayP3))
        }
        Primaries::BT2020 if trc == Trc::IEC61966_2_1 => Some(Declared::Known(Known::Bt2020Srgb)),
        Primaries::BT2020 if sdr_709 => Some(Declared::Known(Known::Bt2020Bt709)),
        Primaries::BT709 | Primaries::Unspecified | Primaries::Reserved | Primaries::Reserved0 => {
            None
        }
        other => {
            log::debug!(
                "{}: primaries {other:?} with transfer {trc:?} are shown as they are",
                path.display()
            );
            None
        }
    }
}

/// The most pixels a still decoded through ffmpeg may have: 67.1 M, the
/// sample cap `cr2.rs` holds a sensor to. Each one is four bytes of RGBA
/// here and sixteen in a float frame's planes, so the cap is memory a crafted
/// header could otherwise ask for.
const MAX_PIXELS: u64 = 1 << 26;

/// Refuse a `w × h` picture past [`MAX_PIXELS`].
fn check_pixels(path: &Path, w: u32, h: u32) -> Result<()> {
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err(DocError::Refused(format!(
            "{}: {w}x{h} is more pixels than delightviewer decodes",
            path.display()
        )));
    }
    Ok(())
}

/// How a float frame's planes are laid out. ffmpeg's exr and Radiance decoders
/// both land on planar float in **G, B, R** order (the `GBRP` family), with a
/// fourth plane when the file carries alpha, and in whichever endianness the
/// decoder was built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FloatLayout {
    alpha: bool,
    big_endian: bool,
}

impl FloatLayout {
    /// `Some` for the float pixel formats this path handles, `None` for every
    /// integer format — which is every other still ffmpeg decodes here.
    fn of(format: dv_media::ffmpeg::format::Pixel) -> Option<FloatLayout> {
        use dv_media::ffmpeg::format::Pixel;
        let (alpha, big_endian) = match format {
            Pixel::GBRPF32LE => (false, false),
            Pixel::GBRPF32BE => (false, true),
            Pixel::GBRAPF32LE => (true, false),
            Pixel::GBRAPF32BE => (true, true),
            _ => return None,
        };
        Some(FloatLayout { alpha, big_endian })
    }

    fn read(self, bytes: &[u8]) -> f32 {
        let b = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if self.big_endian {
            f32::from_be_bytes(b)
        } else {
            f32::from_le_bytes(b)
        }
    }
}

/// A float frame's planes, put back into **R, G, B** order and addressable by
/// pixel — the one place that knows `GBRP` spells its planes green first.
///
/// Nothing is copied. An interleaved `f32` staging buffer would be 16 bytes a
/// pixel, which on the 60-megapixel exr the rest of this file is written for is
/// most of a gigabyte on top of the frame ffmpeg already handed us.
struct FloatPlanes<'a> {
    layout: FloatLayout,
    /// `(bytes, stride)` per channel, R first.
    rgb: [(&'a [u8], usize); 3],
    alpha: Option<(&'a [u8], usize)>,
}

impl<'a> FloatPlanes<'a> {
    fn of(
        frame: &'a dv_media::ffmpeg::util::frame::video::Video,
        layout: FloatLayout,
    ) -> FloatPlanes<'a> {
        let plane = |i: usize| (frame.data(i), frame.stride(i));
        FloatPlanes {
            layout,
            rgb: [plane(2), plane(0), plane(1)],
            alpha: layout.alpha.then(|| plane(3)),
        }
    }

    /// Linear RGBA at `(x, y)`. A missing alpha plane reads as opaque, and a
    /// plane shorter than the stride it declared reads as zero — the black the
    /// RGBA path above also chooses over a panic.
    fn at(&self, x: usize, y: usize) -> [f32; 4] {
        let read = |(bytes, stride): (&[u8], usize)| {
            let i = y * stride + x * 4;
            bytes
                .get(i..i + 4)
                .map(|b| self.layout.read(b))
                .unwrap_or(0.0)
        };
        [
            read(self.rgb[0]),
            read(self.rgb[1]),
            read(self.rgb[2]),
            self.alpha.map(read).unwrap_or(1.0),
        ]
    }
}

/// Rec. 709 luminance weights, the same triple `grade` uses.
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// Mid-gray in linear light: what auto-exposure aims the image's average at.
const KEY: f32 = 0.18;

/// How many stops over the white point a highlight has to be before it has
/// given up all of its color.
const BLEACH_STOPS: f32 = 3.0;

/// A float frame, tone-mapped to tightly packed RGBA8.
///
/// Two passes, because the curve needs to know something about the whole
/// picture before it can shape any pixel of it: [`analyze`] reduces the frame
/// to an exposure and a white point, then the per-pixel map runs in bands.
///
/// Both formats are **linear light** by specification — exr is scene-linear and
/// Radiance stores radiance — so the last step out is an sRGB encode. swscale's
/// float→integer conversion is a bare multiply by 255, which skips that and is
/// the second half of what this replaces.
fn tone_map_frame(
    frame: &dv_media::ffmpeg::util::frame::video::Video,
    layout: FloatLayout,
    w: u32,
    h: u32,
) -> Vec<u8> {
    let (wu, hu) = (w as usize, h as usize);
    let pixels = wu * hu;
    let planes = FloatPlanes::of(frame, layout);
    let (exposure, white) = analyze(&planes, wu, hu);

    let mut out = vec![0u8; pixels * 4];
    // A band is whole rows, because that is the unit a plane's stride indexes.
    // Per pixel and nothing else once `analyze` has spoken, so the bands cannot
    // change a byte of the answer (§2.6, `par`).
    crate::par::for_bands(&mut out, wu * 4, pixels, |start, band| {
        for (y, row) in band.chunks_exact_mut(wu * 4).enumerate() {
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let src = planes.at(x, start + y);
                let rgb = tone_map([src[0], src[1], src[2]], exposure, white);
                for (byte, c) in px.iter_mut().zip(rgb) {
                    *byte = encode(crate::grade::linear_to_srgb(c));
                }
                // Alpha is coverage, not light: no exposure, no curve, no
                // transfer function — just the range it was always promised in.
                px[3] = encode(sane(src[3]).clamp(0.0, 1.0));
            }
        }
    });
    out
}

/// The whole-image measurements the curve is built from: how much exposure to
/// add, and what scene value should land on white.
///
/// A reduction, so it stays on one thread (`par` says why). One `log2` per
/// pixel serves both answers — the geometric mean *is* the log-average, and the
/// histogram it fills is in the same units.
///
/// Only *lit* pixels count. A rendering with a black background would otherwise
/// drag the log-average to the floor and answer with six stops of exposure that
/// the subject never asked for.
fn analyze(planes: &FloatPlanes, w: usize, h: usize) -> (f32, f32) {
    /// Quarter-stop bins across 2^LOG_MIN..2^LOG_MAX — 24 stops, which is more
    /// range than any real scene-linear file carries.
    const BINS: usize = 96;
    const LOG_MIN: f32 = -12.0;
    const LOG_MAX: f32 = 12.0;
    /// Below this a pixel is not lit, it is background.
    const FLOOR: f32 = 1e-6;
    /// The brightest half-percent may compress; everything under it must not.
    /// A single fireflied pixel therefore cannot darken the picture.
    const CLIP_FRACTION: f32 = 0.005;

    let mut hist = [0u32; BINS];
    let mut log_sum = 0f64;
    let mut lit = 0u32;
    for y in 0..h {
        for x in 0..w {
            let px = planes.at(x, y);
            let lum = sane(px[0]) * LUMA[0] + sane(px[1]) * LUMA[1] + sane(px[2]) * LUMA[2];
            if lum < FLOOR {
                continue;
            }
            let log = lum.log2();
            log_sum += log as f64;
            lit += 1;
            let bin = ((log - LOG_MIN) / (LOG_MAX - LOG_MIN) * BINS as f32) as isize;
            hist[bin.clamp(0, BINS as isize - 1) as usize] += 1;
        }
    }
    if lit == 0 {
        return (1.0, 1.0);
    }

    // Auto-exposure: put the log-average on mid-gray. A float still is
    // scene-referred — there is no exposure already baked in to respect — so
    // this is the only thing that keeps a dark render off the floor and a
    // bright one off the ceiling. Six stops each way is the limit; past that
    // the file is telling us something we should not argue with.
    let log_avg = ((log_sum / lit as f64) as f32).exp2();
    let mut exposure = (KEY / log_avg).clamp(0.015_625, 64.0);

    // The white point: the lower edge of the top CLIP_FRACTION, so the shoulder
    // has somewhere to roll off *into* and only that half-percent may flatten.
    let allowed = (lit as f32 * CLIP_FRACTION) as u32;
    let mut above = 0u32;
    let mut top = BINS - 1;
    for (i, n) in hist.iter().enumerate().rev() {
        top = i;
        above += n;
        if above > allowed {
            break;
        }
    }
    let step = (LOG_MAX - LOG_MIN) / BINS as f32;
    let peak = (LOG_MIN + top as f32 * step).exp2();

    // A file that already fits the display is display-referred: somebody chose
    // its exposure, and pulling it down again only argues with them. It may
    // still be *lifted* — that is the case auto-exposure exists for. A file
    // with range over 1.0 has no such choice baked into it and gets the
    // correction both ways, because it has to come down regardless.
    if peak <= 1.0 {
        exposure = exposure.max(1.0);
    }

    // Clamped at 1.0 because a white point of 1.0 makes the curve below the
    // *identity*: past the exposure, a float file that fits in 0..1 is handed
    // through untouched.
    let white = (peak * exposure).clamp(1.0, 1e4);
    (exposure, white)
}

/// One linear-light RGB triple, exposed and mapped into 0..=1.
///
/// **Extended Reinhard on the brightest channel.** `m*(1 + m/white²)/(1 + m)`
/// has unit slope at the origin — blacks and midtones come through as
/// themselves, no lifted shadows — and reaches exactly 1.0 at `white`, so
/// nothing below the image's own peak clips. Driving it with the max component
/// and scaling all three by the same factor is what keeps hue and channel
/// ratios exact; per-channel Reinhard would instead pull every bright color
/// toward yellow as its strongest channel saturated first.
///
/// The cost of that fidelity is that a light a hundred times over white stays
/// as *saturated* as it was, which reads as neon rather than as bright. So the
/// last step bleaches toward neutral — but keyed on how far the pixel is over
/// the white point, not on how bright it came out, because a picture the curve
/// did not have to compress must keep every color it arrived with.
fn tone_map(rgb: [f32; 3], exposure: f32, white: f32) -> [f32; 3] {
    let c = [
        sane(rgb[0]) * exposure,
        sane(rgb[1]) * exposure,
        sane(rgb[2]) * exposure,
    ];
    let m = c[0].max(c[1]).max(c[2]);
    if m <= 0.0 {
        return [0.0, 0.0, 0.0];
    }
    let t = (m * (1.0 + m / (white * white)) / (1.0 + m)).min(1.0);
    let k = t / m;
    let bleach = ((m / white).max(1.0).log2() / BLEACH_STOPS).clamp(0.0, 1.0);
    let bleach = bleach * bleach;
    let mut out = [c[0] * k, c[1] * k, c[2] * k];
    for v in &mut out {
        *v += (t - *v) * bleach;
    }
    out
}

/// EXR is a format people write NaN and −inf into. Neither is a color.
fn sane(v: f32) -> f32 {
    if v.is_finite() {
        v.max(0.0)
    } else {
        0.0
    }
}

fn encode(unit: f32) -> u8 {
    (unit * 255.0 + 0.5).clamp(0.0, 255.0) as u8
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
pub(crate) mod tests {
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

    /// A grid of points, for comparing two transforms as *maps* rather than as
    /// enum variants. Four corners and an off-center point: enough to catch a
    /// mirror that looks like a rotation on the diagonal.
    fn probes() -> [(f32, f32); 5] {
        [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (0.25, 0.75)]
    }

    fn same_map(a: Orientation, b: Orientation) -> bool {
        probes()
            .into_iter()
            .all(|(u, v)| a.source_uv(u, v) == b.source_uv(u, v))
    }

    /// §6 M15: the composition is what makes a user rotation and a file's EXIF
    /// tag one transform rather than two. It has to be a group law — closed,
    /// associative, with an identity and inverses — or a rotate of a rotated
    /// photograph would land somewhere nothing else agrees with.
    #[test]
    fn composing_two_orientations_is_the_group_law() {
        for a in Orientation::ALL {
            // Identity, both ways round.
            assert_eq!(a.then(Orientation::Normal), a, "{a:?} then normal");
            assert_eq!(Orientation::Normal.then(a), a, "normal then {a:?}");
            assert_eq!(a.then(a.inverse()), Orientation::Normal, "{a:?} inverse");
            assert_eq!(a.inverse().then(a), Orientation::Normal, "{a:?} inverse");
            for b in Orientation::ALL {
                // The composition *is* the composed map, which is the only
                // claim the rest of the app relies on.
                let c = a.then(b);
                for (u, v) in probes() {
                    let (bu, bv) = b.source_uv(u, v);
                    assert_eq!(
                        c.source_uv(u, v),
                        a.source_uv(bu, bv),
                        "{a:?} then {b:?} at ({u}, {v})"
                    );
                }
                // A quarter turn either side of a mirror swaps the axes; two
                // mirrors cancel. Both fall out of the map, and both are what
                // `apply_to_size` downstream is counting on.
                assert_eq!(
                    c.swaps_axes(),
                    a.swaps_axes() != b.swaps_axes(),
                    "{a:?} then {b:?} axes"
                );
                assert_eq!(
                    c.mirrored(),
                    a.mirrored() != b.mirrored(),
                    "{a:?} then {b:?} mirror"
                );
                for d in Orientation::ALL {
                    assert_eq!(
                        a.then(b).then(d),
                        a.then(b.then(d)),
                        "({a:?} {b:?}) {d:?} is not associative"
                    );
                }
            }
        }
    }

    /// Four quarter turns is a full turn, and the same the other way — which is
    /// what makes `r r` a half turn and `r r r r` nothing at all.
    #[test]
    fn four_quarter_turns_come_back_to_where_they_started() {
        for step in [Orientation::Rotate90, Orientation::Rotate270] {
            let mut o = Orientation::Normal;
            for _ in 0..4 {
                o = o.then(step);
            }
            assert_eq!(o, Orientation::Normal, "four × {step:?}");
        }
        assert_eq!(
            Orientation::Rotate90.then(Orientation::Rotate90),
            Orientation::Rotate180
        );
        // A flip twice is a flip undone: the toolbar's flip rows are toggles
        // because the group says they are, not because the button remembers.
        for flip in [Orientation::FlipH, Orientation::FlipV] {
            assert_eq!(flip.then(flip), Orientation::Normal, "{flip:?} twice");
        }
    }

    /// [`Orientation::from_parts`] has to be the inverse of the two accessors
    /// that took a transform apart, *and* it has to mean what their doc
    /// comments say it means: mirror first, then the rotation on top.
    #[test]
    fn a_transform_survives_being_taken_apart_and_put_back() {
        for o in Orientation::ALL {
            assert_eq!(
                Orientation::from_parts(o.mirrored(), o.rotation_degrees()),
                o,
                "{o:?}"
            );
            let mirror = match o.mirrored() {
                true => Orientation::FlipH,
                false => Orientation::Normal,
            };
            let turn = Orientation::from_parts(false, o.rotation_degrees());
            assert!(
                same_map(turn.then(mirror), o),
                "{o:?} is not its rotation then its mirror"
            );
        }
        // Out-of-range degrees wrap rather than panic — 360° is 0°.
        assert_eq!(Orientation::from_parts(false, 360), Orientation::Normal);
        assert_eq!(Orientation::from_parts(false, 450), Orientation::Rotate90);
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
            assert_eq!(
                o.apply_to_size(100, 50),
                if swaps { (50, 100) } else { (100, 50) }
            );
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
    /// than a screen has, so they come down through [`tone_map_frame`]. Both
    /// fixtures happen to be display-ranged — `testsrc2` never exceeds 1.0 —
    /// which is its own assertion: the curve is the identity there, so what is
    /// checked is that the picture arrives, is the right size, and is not one
    /// flat color. The range that needs a curve is
    /// `a_high_range_still_rolls_off_instead_of_clipping`.
    #[test]
    fn the_m10_still_fixtures_decode_through_ffmpeg() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        for name in ["t-still.jxl", "u-still.exr", "v-still.hdr"] {
            let still = decode_still(&dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((still.width, still.height), (160, 120), "{name}");
            assert_eq!(still.rgba.len(), 160 * 120 * 4, "{name}");
            assert_eq!(still.orientation, Orientation::Normal, "{name}");
            // `testsrc2` is a color bar pattern; a decode that came back as
            // one flat value would pass every check above.
            let distinct = still
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| (p[0], p[1], p[2]))
                .collect::<std::collections::HashSet<_>>();
            assert!(distinct.len() > 8, "{name}: {} colors", distinct.len());
        }
    }

    /// The whole float path, end to end, over a ramp that runs to 32× white —
    /// the thing a clip cannot survive. Every assertion here is a promise the
    /// curve makes: black stays black, the ramp stays a ramp, and the top of it
    /// arrives as a *rolloff* rather than as one flat plateau of 255.
    #[test]
    fn a_high_range_still_rolls_off_instead_of_clipping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ramp.hdr");
        let (w, h) = (64usize, 8usize);
        // Squared so the ramp spends most of its width in the shadows and
        // midtones, which is where an auto-exposure gets its answer wrong.
        std::fs::write(
            &path,
            radiance_gray_ramp(w, h, |x| (x / (w as f32 - 1.0)).powi(2) * 32.0),
        )
        .expect("write hdr");

        let still = decode_still(&path).expect("decode");
        assert_eq!((still.width, still.height), (w as u32, h as u32));
        assert_eq!(still.rgba.len(), w * h * 4);
        assert_eq!(still.orientation, Orientation::Normal);

        let row: Vec<u8> = still.rgba[..w * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[0])
            .collect();
        // A Radiance file has no alpha plane, so the picture is opaque.
        assert!(still.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        // Gray in, gray out: the map scales all three channels by one factor.
        assert!(
            still
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[0] == p[1] && p[1] == p[2]),
            "the map skewed a hue that was never colored"
        );

        // Black is black, and the bottom of the ramp is near it.
        assert_eq!(row[0], 0, "{row:?}");
        assert!(row[1] <= 8, "the shadows were lifted: {row:?}");
        // Monotone, because the curve is.
        assert!(row.windows(2).all(|p| p[0] <= p[1]), "{row:?}");
        // The top arrives lit — an auto-exposure that answered with nothing
        // would satisfy every check above.
        assert!(row[w - 1] >= 250, "{row:?}");

        // The point of the whole exercise: the brightest eighth of the ramp is
        // still a ramp. A clip would hand back 255 for all of it.
        let top = &row[w - w / 8..];
        let distinct = top.iter().collect::<std::collections::HashSet<_>>();
        assert!(distinct.len() >= 4, "the highlights plateaued: {top:?}");
        assert!(top[0] < 255, "the highlights plateaued: {top:?}");
    }

    /// The curve's own algebra, without a decoder in the way: what `white`
    /// means, that hue survives it, and where the bleach takes over.
    #[test]
    fn the_curve_lands_white_on_white_and_keeps_hue_below_the_knee() {
        // `white` maps to exactly 1.0 — that is what makes it the white point.
        let out = tone_map([4.0, 4.0, 4.0], 1.0, 4.0);
        assert!((out[0] - 1.0).abs() < 1e-5, "{out:?}");
        // And the origin is a fixed point with unit slope, so shadows are the
        // exposure and nothing else.
        assert_eq!(tone_map([0.0, 0.0, 0.0], 3.0, 4.0), [0.0, 0.0, 0.0]);
        let dark = tone_map([0.001, 0.001, 0.001], 1.0, 4.0);
        assert!((dark[0] / 0.001 - 1.0).abs() < 0.01, "{dark:?}");

        // Below the bleach knee the channel ratios are untouched: this is the
        // hue skew a per-channel Reinhard would have introduced.
        let out = tone_map([0.4, 0.2, 0.1], 1.0, 8.0);
        assert!((out[1] / out[0] - 0.5).abs() < 1e-5, "{out:?}");
        assert!((out[2] / out[0] - 0.25).abs() < 1e-5, "{out:?}");

        // Far over white, everything ends up at neutral white rather than at a
        // fully saturated 1.0 in one channel.
        let out = tone_map([400.0, 200.0, 100.0], 1.0, 4.0);
        for c in out {
            assert!((c - 1.0).abs() < 1e-4, "{out:?}");
        }

        // At the white point itself nothing is bleached yet — the ratios are
        // still exact, it is only the top that walks to neutral.
        let out = tone_map([4.0, 2.0, 1.0], 1.0, 4.0);
        assert!(
            (out[1] - 0.5).abs() < 1e-5 && (out[2] - 0.25).abs() < 1e-5,
            "{out:?}"
        );

        // A white point of 1.0 is the identity, which is what a display-ranged
        // float file gets — including its colors. Keying the bleach on output
        // brightness instead of on distance over white bleached those, and the
        // exr fixture is bright and saturated enough to have shown it.
        for v in [0.0f32, 0.05, 0.3, 0.77, 1.0] {
            let out = tone_map([v, v, v], 1.0, 1.0);
            assert!((out[0] - v).abs() < 1e-6, "{v} -> {out:?}");
        }
        let out = tone_map([0.4995, 0.0022, 0.9929], 1.0, 1.0);
        assert!((out[0] - 0.4995).abs() < 1e-6, "{out:?}");
        assert!((out[2] - 0.9929).abs() < 1e-6, "{out:?}");

        // Monotone all the way up, and never over 1 — to within the last bit of
        // an f32, which is all `m * (t / m)` can promise once it has saturated.
        let mut last = -1.0f32;
        for i in 0..2000 {
            let v = i as f32 * 0.05;
            let out = tone_map([v, v, v], 1.0, 4.0);
            assert!(out[0] >= last - 1e-6 && out[0] <= 1.0, "{v} -> {out:?}");
            last = out[0];
        }
    }

    /// NaN and −inf are things people really do write into an EXR. Neither may
    /// become a bright pixel, and neither may poison the exposure the rest of
    /// the picture is graded with.
    #[test]
    fn nonfinite_floats_are_not_colors() {
        let out = tone_map([f32::NAN, f32::INFINITY, f32::NEG_INFINITY], 1.0, 4.0);
        assert_eq!(out, [0.0, 0.0, 0.0]);

        // Sixteen mid-gray pixels with a NaN and an infinity among them: the
        // exposure the other fourteen get must still be a number.
        let mut plane: Vec<u8> = (0..16).flat_map(|_| 0.5f32.to_le_bytes()).collect();
        plane[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        plane[8..12].copy_from_slice(&f32::INFINITY.to_le_bytes());
        let layout = FloatLayout {
            alpha: false,
            big_endian: false,
        };
        let planes = FloatPlanes {
            layout,
            rgb: [(&plane, 64), (&plane, 64), (&plane, 64)],
            alpha: None,
        };
        // `at` hands back what the file said, sanitized where it is used.
        assert!(planes.at(0, 0)[0].is_nan());
        assert_eq!(planes.at(1, 0), [0.5, 0.5, 0.5, 1.0]);
        let (exposure, white) = analyze(&planes, 16, 1);
        assert!(
            exposure.is_finite() && white.is_finite(),
            "{exposure} {white}"
        );
    }

    /// A grayscale Radiance (`.hdr`) file, flat RGBE scanlines, `f(x)` giving
    /// the linear value of column `x`. Hand-built for the same reason
    /// `jpeg_with_exif_orientation` is: the range under test is the range no
    /// generator will emit for us.
    fn radiance_gray_ramp(w: usize, h: usize, f: impl Fn(f32) -> f32) -> Vec<u8> {
        let mut out = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n".to_vec();
        out.extend_from_slice(format!("-Y {h} +X {w}\n").as_bytes());
        for _ in 0..h {
            for x in 0..w {
                let v = f(x as f32);
                // RGBE: a shared exponent, and mantissas in 128..=255 for the
                // brightest channel — `v = mantissa * 2^(e - 136)`.
                if v < 1e-32 {
                    out.extend_from_slice(&[0, 0, 0, 0]);
                    continue;
                }
                let e = v.log2().floor() as i32 + 1;
                let m = (v * 256.0 / (e as f32).exp2()).min(255.0) as u8;
                out.extend_from_slice(&[m, m, m, (e + 128) as u8]);
            }
        }
        out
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
            raw::tiff_raw(
                6,
                &raw::jpeg_with_orientation(120, 80, 1),
                &raw::jpeg(16, 12),
            ),
        )
        .expect("write");
        assert_eq!(
            decode_still(&path).expect("decode").orientation,
            Orientation::Normal
        );

        // And a RAW with nothing in it to show says so, rather than failing as
        // a decode of the sensor data.
        let path = dir.path().join("bare.dng");
        std::fs::write(&path, b"II\x2a\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00")
            .expect("write");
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

    /// The `testsrc` colors at two points of the 64×48 fixtures: the blue
    /// bar and the yellow bar.
    const BLUE_AT: (u32, u32) = (28, 20);
    const YELLOW_AT: (u32, u32) = (36, 20);

    /// Classify and decode `path`, and check its size and the color at `at`.
    /// The tolerance covers lossy formats and yuv round trips.
    fn assert_still(path: &Path, size: (u32, u32), at: (u32, u32), rgb: [u8; 3]) -> Still {
        let name = path.display();
        assert_eq!(
            crate::classify(path).unwrap_or_else(|e| panic!("{name}: {e}")),
            crate::DocKind::Still,
            "{name}"
        );
        let still = decode_still(path).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((still.width, still.height), size, "{name}");
        assert_eq!(still.rgba.len(), (size.0 * size.1 * 4) as usize, "{name}");
        let i = ((at.1 * still.width + at.0) * 4) as usize;
        let px = &still.rgba[i..i + 4];
        for c in 0..3 {
            assert!(
                px[c].abs_diff(rgb[c]) <= 24,
                "{name}: {px:?} at {at:?}, expected about {rgb:?}"
            );
        }
        assert_eq!(px[3], 255, "{name}: alpha");
        still
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    /// Write `bytes` to a temp dir as `name`. The dir must outlive the path.
    fn written(name: &str, bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write");
        (dir, path)
    }

    #[test]
    fn a_bmp_decodes_through_ffmpeg() {
        let path = fixture("zf-still.bmp");
        assert_eq!(crate::meta::sniff_path(&path), Family::Bmp);
        assert_still(&path, (64, 48), BLUE_AT, [0, 0, 255]);
    }

    #[test]
    fn a_tiff_decodes_through_ffmpeg() {
        let path = fixture("zg-still.tiff");
        assert_eq!(crate::meta::sniff_path(&path), Family::Tiff);
        assert_still(&path, (64, 48), YELLOW_AT, [255, 255, 0]);
    }

    #[test]
    fn a_qoi_decodes_through_ffmpeg() {
        let path = fixture("zh-still.qoi");
        assert_eq!(crate::meta::sniff_path(&path), Family::Qoi);
        assert_still(&path, (64, 48), BLUE_AT, [0, 0, 255]);
    }

    /// Three sizes in one icon, the largest in the middle: the largest is the
    /// picture.
    #[test]
    fn an_ico_shows_its_largest_image() {
        let path = fixture("zi-icon-3i.ico");
        assert_eq!(crate::meta::sniff_path(&path), Family::Ico);
        assert_still(&path, (64, 48), BLUE_AT, [0, 0, 255]);
    }

    /// No magic: the probe finds one picture from an image codec.
    #[test]
    fn a_tga_is_decided_by_the_probe_and_decodes() {
        let path = fixture("zj-still.tga");
        assert_eq!(crate::meta::sniff_path(&path), Family::Unknown);
        assert_still(&path, (64, 48), BLUE_AT, [0, 0, 255]);
    }

    #[test]
    fn a_ppm_decodes_through_ffmpeg() {
        let path = fixture("zk-still.ppm");
        assert_eq!(crate::meta::sniff_path(&path), Family::Pnm);
        assert_still(&path, (64, 48), BLUE_AT, [0, 0, 255]);
    }

    /// Gray, so the blue bar is its luma.
    #[test]
    fn a_pgm_decodes_through_ffmpeg() {
        let path = fixture("zl-still.pgm");
        assert_eq!(crate::meta::sniff_path(&path), Family::Pnm);
        assert_still(&path, (64, 48), BLUE_AT, [29, 29, 29]);
    }

    /// One bit per pixel: the dark blue bar is black, the yellow one white.
    #[test]
    fn a_pbm_decodes_through_ffmpeg() {
        let path = fixture("zm-still.pbm");
        assert_eq!(crate::meta::sniff_path(&path), Family::Pnm);
        assert_still(&path, (64, 48), BLUE_AT, [0, 0, 0]);
        assert_still(&path, (64, 48), YELLOW_AT, [255, 255, 255]);
    }

    /// The plain-text spellings, under the generic `.pnm` name.
    #[test]
    fn a_plain_pnm_decodes_through_ffmpeg() {
        for (bytes, right) in [
            (&b"P3\n2 1\n255\n0 0 255  255 255 0\n"[..], [255, 255, 0]),
            (&b"P2\n# a comment\n2 1\n255\n29 226\n"[..], [226, 226, 226]),
            (&b"P1\n2 1\n1 0\n"[..], [255, 255, 255]),
        ] {
            let (_dir, path) = written("plain.pnm", bytes);
            assert_eq!(crate::meta::sniff_path(&path), Family::Pnm);
            assert_still(&path, (2, 1), (1, 0), right);
        }
    }

    #[test]
    fn a_heic_decodes_through_ffmpeg() {
        let path = fixture("zn-still.heic");
        assert_eq!(crate::meta::sniff_path(&path), Family::Avif);
        assert_still(&path, (64, 48), BLUE_AT, [0, 0, 255]);
    }

    /// An uncompressed 32-bit DDS, blue on the left half and yellow on the
    /// right. ffmpeg reads DDS but cannot write one, so the test builds it.
    pub(crate) fn dds(w: u32, h: u32) -> Vec<u8> {
        let mut out = b"DDS ".to_vec();
        let mut put = |v: u32| out.extend_from_slice(&v.to_le_bytes());
        // Size, flags (caps, height, width, pitch, pixel format), height,
        // width, pitch, depth, mip count, then eleven reserved words.
        for v in [124, 0x100f, h, w, w * 4, 0, 0] {
            put(v);
        }
        for _ in 0..11 {
            put(0);
        }
        // The pixel format: RGB with alpha, 32 bits, BGRA masks.
        for v in [
            32,
            0x41,
            0,
            32,
            0x00ff_0000,
            0x0000_ff00,
            0x0000_00ff,
            0xff00_0000,
        ] {
            put(v);
        }
        // Caps (a texture), three more caps words, one reserved.
        for v in [0x1000, 0, 0, 0, 0] {
            put(v);
        }
        for _ in 0..h {
            for x in 0..w {
                let bgra = if x < w / 2 {
                    [255, 0, 0, 255]
                } else {
                    [0, 255, 255, 255]
                };
                out.extend_from_slice(&bgra);
            }
        }
        out
    }

    #[test]
    fn a_dds_decodes_through_ffmpeg() {
        let (_dir, path) = written("texture.dds", &dds(8, 6));
        assert_eq!(crate::meta::sniff_path(&path), Family::Dds);
        assert_still(&path, (8, 6), (1, 1), [0, 0, 255]);
        assert_still(&path, (8, 6), (6, 4), [255, 255, 0]);
    }

    /// A little-endian, uncompressed RGB TIFF with one page per entry:
    /// `(width, height, color, orientation)`.
    fn tiff_pages(pages: &[(u16, u16, [u8; 3], u16)]) -> Vec<u8> {
        let mut out = b"II*\0\0\0\0\0".to_vec();
        let mut ifds = Vec::new();
        for &(w, h, rgb, orientation) in pages {
            let strip = out.len() as u32;
            let len = w as u32 * h as u32 * 3;
            for _ in 0..w as u32 * h as u32 {
                out.extend_from_slice(&rgb);
            }
            let bits = out.len() as u32;
            out.extend_from_slice(&[8, 0, 8, 0, 8, 0]);
            if out.len() % 2 == 1 {
                out.push(0);
            }
            ifds.push(out.len());
            // (tag, type, count, value); type 3 is SHORT, 4 is LONG.
            let tags: [(u16, u16, u32, u32); 10] = [
                (256, 3, 1, w as u32),
                (257, 3, 1, h as u32),
                (258, 3, 3, bits),
                (259, 3, 1, 1),
                (262, 3, 1, 2),
                (273, 4, 1, strip),
                (274, 3, 1, orientation as u32),
                (277, 3, 1, 3),
                (278, 3, 1, h as u32),
                (279, 4, 1, len),
            ];
            out.extend_from_slice(&(tags.len() as u16).to_le_bytes());
            for (tag, kind, count, value) in tags {
                out.extend_from_slice(&tag.to_le_bytes());
                out.extend_from_slice(&kind.to_le_bytes());
                out.extend_from_slice(&count.to_le_bytes());
                out.extend_from_slice(&value.to_le_bytes());
            }
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out[4..8].copy_from_slice(&(ifds[0] as u32).to_le_bytes());
        for pair in ifds.windows(2) {
            let next = pair[0] + 2 + 12 * 10;
            out[next..next + 4].copy_from_slice(&(pair[1] as u32).to_le_bytes());
        }
        out
    }

    /// Two pages: the first one is shown, and its Orientation tag is reported
    /// rather than baked in.
    #[test]
    fn a_multi_page_tiff_shows_its_first_page_upright() {
        let bytes = tiff_pages(&[(6, 4, [255, 0, 0], 6), (3, 3, [0, 0, 255], 1)]);
        let (_dir, path) = written("pages.tif", &bytes);
        assert_eq!(crate::meta::sniff_path(&path), Family::Tiff);
        let still = assert_still(&path, (6, 4), (5, 3), [255, 0, 0]);
        assert_eq!(still.orientation, Orientation::Rotate90);
    }

    /// The patch fixtures: a 6 × 4 grid of 16-pixel squares.
    fn patch_centers() -> impl Iterator<Item = (u32, u32)> {
        (0..4).flat_map(|r| (0..6).map(move |c| (c * 16 + 8, r * 16 + 8)))
    }

    fn rgb_at(rgba: &[u8], width: u32, (x, y): (u32, u32)) -> [u8; 3] {
        let i = ((y * width + x) * 4) as usize;
        [rgba[i], rgba[i + 1], rgba[i + 2]]
    }

    /// The decode of a tagged file against ImageMagick's own conversion of
    /// it to sRGB (lcms, to Ghostscript's `srgb.icc`), checked in beside it
    /// untagged. Patches ImageMagick had to clip are outside sRGB and left
    /// out; the rest must agree within three levels.
    #[test]
    fn a_tagged_still_matches_imagemagicks_conversion() {
        for (tagged, reference, name) in [
            ("zo-p3-patches.png", "zo-p3-patches-srgb.png", "Display P3"),
            (
                "zp-adobe-patches.jpg",
                "zp-adobe-patches-srgb.png",
                "Artifex Software A98 ICC Profile",
            ),
        ] {
            let source = image::open(fixture(tagged)).expect("source").to_rgba8();
            let still = decode_still(&fixture(tagged)).expect("decode");
            let want = decode_still(&fixture(reference)).expect("reference");
            assert_eq!(still.profile.as_deref(), Some(name), "{tagged}");
            assert_eq!(want.profile, None, "{reference}");
            assert_eq!((still.width, still.height), (want.width, want.height));
            let (mut worst, mut compared) = (0u8, 0);
            for at in patch_centers() {
                let src = rgb_at(source.as_raw(), still.width, at);
                let ours = rgb_at(&still.rgba, still.width, at);
                let theirs = rgb_at(&want.rgba, want.width, at);
                let gray = src[0] == src[1] && src[1] == src[2];
                if !gray && theirs.iter().any(|&c| c == 0 || c == 255) {
                    continue;
                }
                compared += 1;
                for c in 0..3 {
                    let d = ours[c].abs_diff(theirs[c]);
                    worst = worst.max(d);
                    assert!(
                        d <= 3,
                        "{tagged} at {at:?}: source {src:?}, ours {ours:?}, ImageMagick {theirs:?}"
                    );
                }
            }
            assert!(compared >= 15, "{tagged}: only {compared} patches compared");
            eprintln!("{tagged}: {compared} patches, worst difference {worst} levels");
        }
    }

    /// sRGB tagged, and untagged, decode exactly as the plain `image` crate
    /// decode always did: no pixel pass, no profile named.
    #[test]
    fn srgb_and_untagged_stills_decode_as_before() {
        for name in [
            "zq-srgb-patches.png",
            "a-red-800x600.png",
            "e-green-640x960.png",
            "d-testsrc-4000x3000.jpg",
        ] {
            let path = fixture(name);
            let still = decode_still(&path).expect("decode");
            let plain = image::open(&path).expect("plain").to_rgba8();
            assert_eq!(still.profile, None, "{name}");
            assert!(still.rgba == plain.as_raw().as_slice(), "{name} changed");
        }
        // The sRGB fixture really is tagged, with a real-world sRGB profile.
        let mut decoder = image::codecs::png::PngDecoder::new(std::io::BufReader::new(
            std::fs::File::open(fixture("zq-srgb-patches.png")).expect("open"),
        ))
        .expect("png");
        let icc = image::ImageDecoder::icc_profile(&mut decoder)
            .expect("icc")
            .expect("a profile");
        assert!(crate::icc::parse(&icc).expect("parse").is_srgb());
    }

    /// A flat 24 × 16 JPEG of `rgb`, with an ICC profile and EXIF fields if
    /// given.
    pub(crate) fn tagged_jpeg(
        rgb: [u8; 3],
        icc: Option<Vec<u8>>,
        exif: Option<&[exif::Field]>,
    ) -> Vec<u8> {
        use image::ImageEncoder;
        let pixels: Vec<u8> = (0..24 * 16).flat_map(|_| rgb).collect();
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 100);
        if let Some(icc) = icc {
            enc.set_icc_profile(icc).expect("icc");
        }
        if let Some(fields) = exif {
            enc.set_exif_metadata(crate::exifcarry::tests::tiff_of(fields, false, None))
                .expect("exif");
        }
        enc.write_image(&pixels, 24, 16, image::ExtendedColorType::Rgb8)
            .expect("encode");
        out
    }

    /// A camera's EXIF with the color space and interop index given.
    fn camera_exif(color_space: u16, interop: &str) -> Vec<exif::Field> {
        let mut fields = crate::exifcarry::tests::camera_fields();
        fields.retain(|f| {
            f.tag != exif::Tag::ColorSpace && f.tag != exif::Tag::InteroperabilityIndex
        });
        for (tag, value) in [
            (exif::Tag::ColorSpace, exif::Value::Short(vec![color_space])),
            (
                exif::Tag::InteroperabilityIndex,
                exif::Value::Ascii(vec![interop.as_bytes().to_vec()]),
            ),
        ] {
            fields.push(exif::Field {
                tag,
                ifd_num: exif::In::PRIMARY,
                value,
            });
        }
        fields
    }

    /// A camera set to Adobe RGB writes no profile, only `ColorSpace`
    /// uncalibrated and interop index `R03`. That is Adobe RGB. `R98` is the
    /// sRGB index, and stays as it is.
    #[test]
    fn an_adobe_rgb_camera_jpeg_is_converted_by_its_exif() {
        let src = [200, 60, 40];
        let (_dir, path) = written(
            "adobe.jpg",
            &tagged_jpeg(src, None, Some(&camera_exif(0xFFFF, "R03"))),
        );
        let still = decode_still(&path).expect("decode");
        assert_eq!(still.profile.as_deref(), Some("Adobe RGB (1998)"));
        assert_eq!(
            still.orientation,
            Orientation::Rotate90,
            "orientation still read"
        );
        // ImageMagick, a98.icc to srgb.icc.
        let got = rgb_at(&still.rgba, still.width, (12, 8));
        let want = [231, 57, 34];
        assert!((0..3).all(|c| got[c].abs_diff(want[c]) <= 3), "{got:?}");

        let (_dir, path) = written(
            "srgb.jpg",
            &tagged_jpeg(src, None, Some(&camera_exif(0xFFFF, "R98"))),
        );
        let still = decode_still(&path).expect("decode");
        assert_eq!(still.profile, None);
        let got = rgb_at(&still.rgba, still.width, (12, 8));
        assert!((0..3).all(|c| got[c].abs_diff(src[c]) <= 2), "{got:?}");
    }

    /// The ffmpeg path: a profile attached to the frame, and P3 named by the
    /// primaries and transfer alone. Both flat (200, 60, 40), in full-range
    /// YUV: ffmpeg 8 misreads a lossless RGB AV1 picture.
    #[test]
    fn an_ffmpeg_still_is_converted_by_its_profile_or_its_primaries() {
        for name in ["zr-p3-icc.avif", "zr-p3-nclx.avif"] {
            let still = decode_still(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(still.profile.as_deref(), Some("Display P3"), "{name}");
            let got = rgb_at(&still.rgba, still.width, (32, 24));
            let want = [217, 42, 23];
            assert!(
                (0..3).all(|c| got[c].abs_diff(want[c]) <= 3),
                "{name}: {got:?}"
            );
        }
    }

    /// After the conversion the pixels are sRGB, and a saved file says so: no
    /// profile carried over, `ColorSpace` sRGB, and no interop index left to
    /// claim Adobe RGB.
    #[test]
    fn a_converted_still_saves_as_srgb() {
        use crate::save::{save_cancellable_with_exif, Format, Source};
        let dir = tempfile::tempdir().expect("tempdir");
        let sources = [
            (
                "p3.jpg",
                tagged_jpeg(
                    [200, 60, 40],
                    Some(crate::icc::tests::p3_profile()),
                    Some(&camera_exif(0xFFFF, "R98")),
                ),
            ),
            (
                "adobe.jpg",
                tagged_jpeg([200, 60, 40], None, Some(&camera_exif(0xFFFF, "R03"))),
            ),
        ];
        for (name, bytes) in sources {
            let source = dir.path().join(name);
            std::fs::write(&source, bytes).expect("write");
            let still = decode_still(&source).expect("decode");
            assert!(still.profile.is_some(), "{name} was not converted");
            for format in [Format::Jpeg(90), Format::Png] {
                let dest = dir.path().join(format!("out-{name}.{}", format.ext()));
                save_cancellable_with_exif(
                    &dest,
                    format,
                    still.width,
                    still.height,
                    Source::Srgb(&still.rgba),
                    still.orientation,
                    &crate::EditDoc::default(),
                    &source,
                    &|| false,
                )
                .expect("save");
                let mut decoder = image::ImageReader::open(&dest)
                    .expect("open")
                    .with_guessed_format()
                    .expect("guess")
                    .into_decoder()
                    .expect("decoder");
                let icc = image::ImageDecoder::icc_profile(&mut decoder).expect("icc");
                assert_eq!(icc, None, "{name} as {format:?} carried a profile");
                // The saved file decodes as plain sRGB.
                assert_eq!(decode_still(&dest).expect("reopen").profile, None);
                if !matches!(format, Format::Jpeg(_)) {
                    continue;
                }
                let exif = read_exif(&dest).expect("exif carried");
                let uint = |tag| {
                    exif.get_field(tag, exif::In::PRIMARY)
                        .and_then(|f| f.value.get_uint(0))
                };
                assert_eq!(uint(exif::Tag::ColorSpace), Some(1), "{name}");
                assert!(
                    exif.get_field(exif::Tag::InteroperabilityIndex, exif::In::PRIMARY)
                        .is_none(),
                    "{name} kept its interop index"
                );
            }
        }
    }

    /// The cost of the pixel pass on a large photo, in release mode:
    /// `DLV_ICC_TIMING=<a P3-tagged jpeg> cargo test --release -p dlv-doc
    /// conversion_time -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn conversion_time_on_a_large_photo() {
        let path = std::env::var_os("DLV_ICC_TIMING").expect("DLV_ICC_TIMING");
        let path = Path::new(&path);
        let img = image::open(path).expect("open").to_rgba8();
        let (w, h) = (img.width(), img.height());
        let p3 = crate::icc::Profile::known(crate::icc::Known::DisplayP3);
        let srgb = crate::icc::Profile::known(crate::icc::Known::Srgb);
        let mut rgba = img.into_raw();
        let mut best = f64::MAX;
        for _ in 0..5 {
            let mut copy = rgba.clone();
            let t = std::time::Instant::now();
            assert!(p3.to_srgb(&mut copy));
            best = best.min(t.elapsed().as_secs_f64() * 1e3);
        }
        let t = std::time::Instant::now();
        assert!(!srgb.to_srgb(&mut rgba));
        let skipped = t.elapsed().as_secs_f64() * 1e3;
        eprintln!("{w}x{h}: P3 to sRGB {best:.1} ms (best of 5); sRGB skipped in {skipped:.3} ms");
        let t = std::time::Instant::now();
        let still = decode_still(path).expect("decode");
        eprintln!(
            "decode_still: {:.1} ms, profile {:?}",
            t.elapsed().as_secs_f64() * 1e3,
            still.profile
        );
    }
}
