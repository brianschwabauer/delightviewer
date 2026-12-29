//! Telling swscale what a frame's numbers mean.

use ffmpeg_next as ffmpeg;

use ffmpeg::ffi;
use ffmpeg::software::scaling::Context as Scaler;
use ffmpeg::util::color::{Range, Space};
use ffmpeg::util::frame::video::Video;

/// Have `scaler` read `frame` with the range and matrix the frame names.
///
/// swscale is built from a pixel format alone and takes every YUV frame for
/// limited-range BT.601, so a full-range picture comes out with its contrast
/// stretched and a BT.709 one with its colors shifted. Whatever the frame does
/// not name stays at swscale's default. Call it once, before the first `run`.
#[allow(unsafe_code)]
pub fn read_as_tagged(scaler: &mut Scaler, frame: &Video) {
    let space = match frame.color_space() {
        Space::BT709 => Some(ffi::SWS_CS_ITU709),
        Space::FCC => Some(ffi::SWS_CS_FCC),
        Space::BT470BG | Space::SMPTE170M => Some(ffi::SWS_CS_ITU601),
        Space::SMPTE240M => Some(ffi::SWS_CS_SMPTE240M),
        Space::BT2020NCL | Space::BT2020CL => Some(ffi::SWS_CS_BT2020),
        _ => None,
    };
    let range = match frame.color_range() {
        Range::JPEG => Some(1),
        Range::MPEG => Some(0),
        Range::Unspecified => None,
    };
    if space.is_none() && range.is_none() {
        return;
    }
    let (mut inv, mut table) = (std::ptr::null_mut(), std::ptr::null_mut());
    let (mut src, mut dst) = (0, 0);
    let (mut brightness, mut contrast, mut saturation) = (0, 0, 0);
    // SAFETY: `scaler` owns a live, initialized context for the whole call.
    // The out-pointers are locals; the tables they come back with belong to
    // the context or are swscale's own statics, both of which outlive the set,
    // and swscale copies them.
    let set = unsafe {
        let ctx = scaler.as_mut_ptr();
        let got = ffi::sws_getColorspaceDetails(
            ctx,
            &mut inv,
            &mut src,
            &mut table,
            &mut dst,
            &mut brightness,
            &mut contrast,
            &mut saturation,
        );
        if got < 0 {
            got
        } else {
            ffi::sws_setColorspaceDetails(
                ctx,
                space.map_or(inv.cast_const(), |s| ffi::sws_getCoefficients(s as _)),
                range.unwrap_or(src),
                table,
                dst,
                brightness,
                contrast,
                saturation,
            )
        }
    };
    if set < 0 {
        log::debug!("swscale keeps its default colors for {:?}", frame.format());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpeg::format::Pixel;
    use ffmpeg::software::scaling::Flags;

    /// A flat frame of (200, 60, 40), encoded by the definition of each matrix
    /// and range, comes back as that color.
    #[test]
    fn a_tagged_frame_is_read_by_its_own_matrix_and_range() {
        const RGB: [f64; 3] = [200.0, 60.0, 40.0];
        for (space, kr, kb) in [
            (Space::BT709, 0.2126, 0.0722),
            (Space::SMPTE170M, 0.299, 0.114),
            (Space::BT2020NCL, 0.2627, 0.0593),
        ] {
            for range in [Range::JPEG, Range::MPEG] {
                let [r, g, b] = RGB;
                let y = kr * r + (1.0 - kr - kb) * g + kb * b;
                let (cb, cr) = ((b - y) / (2.0 - 2.0 * kb), (r - y) / (2.0 - 2.0 * kr));
                let (black, luma, chroma) = match range {
                    Range::JPEG => (0.0, 1.0, 1.0),
                    _ => (16.0, 219.0 / 255.0, 224.0 / 255.0),
                };
                let yuv = [black + y * luma, 128.0 + cb * chroma, 128.0 + cr * chroma];

                let mut frame = Video::new(Pixel::YUV444P, 32, 16);
                for (plane, value) in yuv.into_iter().enumerate() {
                    frame.data_mut(plane).fill(value.round() as u8);
                }
                frame.set_color_space(space);
                frame.set_color_range(range);
                let mut scaler = Scaler::get(
                    Pixel::YUV444P,
                    32,
                    16,
                    Pixel::RGBA,
                    32,
                    16,
                    Flags::BILINEAR,
                )
                .expect("scaler");
                read_as_tagged(&mut scaler, &frame);
                let mut out = Video::empty();
                scaler.run(&frame, &mut out).expect("scale");
                let got = &out.data(0)[..3];
                assert!(
                    (0..3).all(|c| (f64::from(got[c]) - RGB[c]).abs() <= 3.0),
                    "{space:?} {range:?}: {got:?}"
                );
            }
        }
    }
}
