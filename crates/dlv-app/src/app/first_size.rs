//! The first window size, chosen from the picture the app starts on.
//!
//! The window is sized once, when it is created, and never again: moving to
//! another file does not resize it. Only a header peek runs before the window
//! exists, so this stays far inside the cold-start budget (§4.1).

use std::io::{Cursor, Read};
use std::path::Path;

use winit::event_loop::ActiveEventLoop;

use super::WINDOW_SIZE;

/// How much of the monitor a window may take, in each direction.
const SCREEN_SHARE: f64 = 0.7;

/// The box a window must fit in when no monitor is known.
const UNKNOWN_MONITOR_BOX: (f64, f64) = (1600.0, 1000.0);

/// The smallest window, in logical points. A smaller picture letterboxes
/// inside it.
const MIN_SIZE: (f64, f64) = (480.0, 360.0);

/// How much of the file the peek may read. A header further in than this
/// means the size is unknown.
const PEEK_LIMIT: u64 = 256 * 1024;

/// The logical window size for content of display size `content` (pixels,
/// already oriented) on a monitor of logical size `monitor`.
pub(super) fn window_size(content: Option<(u32, u32)>, monitor: Option<(f64, f64)>) -> (f64, f64) {
    let Some((width, height)) = content.filter(|&(w, h)| w > 0 && h > 0) else {
        return WINDOW_SIZE;
    };
    let (width, height) = (f64::from(width), f64::from(height));
    let (max_width, max_height) = monitor
        .filter(|&(w, h)| w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0)
        .map(|(w, h)| (w * SCREEN_SHARE, h * SCREEN_SHARE))
        .unwrap_or(UNKNOWN_MONITOR_BOX);
    // Fit inside the box, but never larger than the picture's own pixels.
    let scale = (max_width / width).min(max_height / height).min(1.0);
    (
        (width * scale).max(MIN_SIZE.0).round(),
        (height * scale).max(MIN_SIZE.1).round(),
    )
}

/// The logical size of the monitor the window will most likely open on: the
/// primary one when the platform names it, otherwise the first listed.
pub(super) fn monitor_size(event_loop: &ActiveEventLoop) -> Option<(f64, f64)> {
    let monitor = event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next())?;
    let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
    Some((size.width, size.height))
}

/// The display size of the picture at `path`, from its header alone. Only a
/// regular local PNG, JPEG, WebP or GIF answers; anything else, or any
/// failure, is `None`.
pub(super) fn peek(path: &Path) -> Option<(u32, u32)> {
    if path.as_os_str().is_empty() || dv_media::is_stream_url(path) {
        return None;
    }
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    peek_reader(std::fs::File::open(path).ok()?)
}

/// [`peek`] over any reader, reading at most [`PEEK_LIMIT`] bytes of it.
fn peek_reader(reader: impl Read) -> Option<(u32, u32)> {
    let mut head = Vec::new();
    reader.take(PEEK_LIMIT).read_to_end(&mut head).ok()?;
    let image = image::ImageReader::new(Cursor::new(&head))
        .with_guessed_format()
        .ok()?;
    use image::ImageFormat::{Gif, Jpeg, Png, WebP};
    if !matches!(image.format()?, Png | Jpeg | WebP | Gif) {
        return None;
    }
    let (width, height) = image.into_dimensions().ok()?;
    let orientation =
        dlv_doc::still::read_orientation_from(&mut Cursor::new(&head)).unwrap_or_default();
    Some(orientation.apply_to_size(width, height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const MONITOR: Option<(f64, f64)> = Some((3072.0, 1728.0));

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    #[test]
    fn unknown_content_gets_the_default_size() {
        assert_eq!(window_size(None, None), WINDOW_SIZE);
        assert_eq!(window_size(None, MONITOR), WINDOW_SIZE);
        assert_eq!(window_size(Some((0, 500)), MONITOR), WINDOW_SIZE);
    }

    #[test]
    fn a_landscape_photo_fits_the_monitor_box() {
        // 70% of 3072×1728 is 2150.4×1209.6; height is the tighter side.
        assert_eq!(window_size(Some((7739, 5000)), MONITOR), (1872.0, 1210.0));
        assert_eq!(window_size(Some((7739, 5000)), None), (1548.0, 1000.0));
    }

    #[test]
    fn a_portrait_photo_gets_a_portrait_window() {
        assert_eq!(window_size(Some((3000, 4000)), MONITOR), (907.0, 1210.0));
        assert_eq!(window_size(Some((3000, 4000)), None), (750.0, 1000.0));
    }

    #[test]
    fn a_panorama_is_held_up_by_the_minimum_height() {
        assert_eq!(window_size(Some((10000, 1000)), None), (1600.0, 360.0));
        assert_eq!(window_size(Some((10000, 1000)), MONITOR), (2150.0, 360.0));
        // The tall way round, the minimum width holds.
        assert_eq!(window_size(Some((1000, 10000)), None), (480.0, 1000.0));
    }

    #[test]
    fn a_tiny_picture_gets_the_minimum_box() {
        assert_eq!(window_size(Some((64, 64)), None), MIN_SIZE);
        assert_eq!(window_size(Some((64, 64)), MONITOR), MIN_SIZE);
    }

    #[test]
    fn a_huge_picture_is_scaled_down_to_the_box() {
        assert_eq!(window_size(Some((20000, 10000)), None), (1600.0, 800.0));
        assert_eq!(window_size(Some((20000, 10000)), MONITOR), (2150.0, 1075.0));
    }

    #[test]
    fn a_picture_that_fits_is_not_enlarged() {
        assert_eq!(window_size(Some((1000, 700)), None), (1000.0, 700.0));
        assert_eq!(window_size(Some((1000, 700)), MONITOR), (1000.0, 700.0));
    }

    #[test]
    fn a_useless_monitor_counts_as_unknown() {
        assert_eq!(
            window_size(Some((7739, 5000)), Some((0.0, 0.0))),
            window_size(Some((7739, 5000)), None)
        );
    }

    #[test]
    fn the_box_and_the_minimum_bound_every_size_and_the_aspect_holds() {
        let monitors = [None, MONITOR, Some((1280.0, 800.0)), Some((800.0, 600.0))];
        let sides = [1, 64, 300, 479, 480, 720, 1080, 2000, 4000, 7739, 20000];
        for monitor in monitors {
            let (max_w, max_h) = monitor
                .map(|(w, h)| (w * SCREEN_SHARE, h * SCREEN_SHARE))
                .unwrap_or(UNKNOWN_MONITOR_BOX);
            for cw in sides {
                for ch in sides {
                    let (w, h) = window_size(Some((cw, ch)), monitor);
                    let case = format!("{cw}×{ch} on {monitor:?} → {w}×{h}");
                    assert!(w >= MIN_SIZE.0 && h >= MIN_SIZE.1, "{case}");
                    let minimum_applied = w == MIN_SIZE.0 || h == MIN_SIZE.1;
                    if minimum_applied {
                        continue;
                    }
                    assert!(w <= max_w.round() && h <= max_h.round(), "{case}");
                    assert!(w <= f64::from(cw) && h <= f64::from(ch), "{case}");
                    // Each side is off by at most half a point.
                    let aspect = f64::from(cw) / f64::from(ch);
                    let tolerance = 0.5 * (1.0 + aspect) / (h - 0.5) + 1e-9;
                    assert!((w / h - aspect).abs() <= tolerance, "{case}");
                }
            }
        }
    }

    #[test]
    fn the_peek_reads_png_jpeg_webp_and_gif_headers() {
        assert_eq!(peek(&fixture("a-red-800x600.png")), Some((800, 600)));
        assert_eq!(peek(&fixture("e-green-640x960.png")), Some((640, 960)));
        assert_eq!(
            peek(&fixture("d-testsrc-4000x3000.jpg")),
            Some((4000, 3000))
        );
        assert_eq!(peek(&fixture("f-anim-10f.gif")), Some((160, 120)));
        assert_eq!(peek(&fixture("h-anim-12f.webp")), Some((160, 120)));
    }

    #[test]
    fn the_peek_swaps_a_quarter_turned_jpeg() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rotated.jpg");
        std::fs::write(&path, jpeg_with_exif_orientation(6)).expect("write jpeg");
        // Stored 16 wide and 8 tall; shown 8 wide and 16 tall.
        assert_eq!(peek(&path), Some((8, 16)));
        std::fs::write(&path, jpeg_with_exif_orientation(3)).expect("write jpeg");
        assert_eq!(peek(&path), Some((16, 8)));
    }

    #[test]
    fn the_peek_knows_nothing_about_other_things() {
        assert_eq!(peek(&fixture("n-doc-3p.pdf")), None);
        assert_eq!(peek(&fixture("k-clip-3s.mp4")), None);
        assert_eq!(peek(&fixture("j-still.avif")), None);
        assert_eq!(peek(&fixture("zn-still.heic")), None);
        assert_eq!(peek(&fixture("")), None);
        assert_eq!(peek(&fixture("no-such-file.png")), None);
        assert_eq!(peek(Path::new("rtsp://camera.local/stream")), None);
        assert_eq!(peek(Path::new("")), None);
    }

    #[test]
    fn a_header_past_the_limit_is_unknown() {
        let whole =
            jpeg_with_padding(&std::fs::read(fixture("d-testsrc-4000x3000.jpg")).expect("fixture"));
        assert!(whole.len() as u64 > PEEK_LIMIT + 4000);
        // The file itself is fine: read whole, its size is there.
        let full = image::ImageReader::new(Cursor::new(&whole))
            .with_guessed_format()
            .expect("guess")
            .into_dimensions()
            .expect("dimensions");
        assert_eq!(full, (4000, 3000));

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("padded.jpg");
        std::fs::write(&path, &whole).expect("write jpeg");
        assert_eq!(peek(&path), None);
    }

    #[test]
    fn the_peek_never_reads_past_the_limit() {
        // A header the peek can answer from, then an endless tail.
        let png = std::fs::read(fixture("a-red-800x600.png")).expect("fixture");
        let mut reader = Counting::new(Cursor::new(png).chain(std::io::repeat(0)));
        assert_eq!(peek_reader(&mut reader), Some((800, 600)));
        assert!(reader.read <= PEEK_LIMIT, "read {}", reader.read);

        // A header that never ends: the peek gives up at the limit.
        let whole =
            jpeg_with_padding(&std::fs::read(fixture("d-testsrc-4000x3000.jpg")).expect("fixture"));
        let mut reader = Counting::new(Cursor::new(whole).chain(std::io::repeat(0)));
        assert_eq!(peek_reader(&mut reader), None);
        assert_eq!(reader.read, PEEK_LIMIT);
    }

    /// Counts every byte read through it.
    struct Counting<R> {
        inner: R,
        read: u64,
    }

    impl<R> Counting<R> {
        fn new(inner: R) -> Self {
            Counting { inner, read: 0 }
        }
    }

    impl<R: Read> Read for Counting<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.read += n as u64;
            Ok(n)
        }
    }

    /// `jpeg` with five full-size APP15 segments straight after SOI, which
    /// puts its frame header past [`PEEK_LIMIT`].
    fn jpeg_with_padding(jpeg: &[u8]) -> Vec<u8> {
        let mut out = jpeg[..2].to_vec();
        for _ in 0..5 {
            out.extend_from_slice(&[0xff, 0xef, 0xff, 0xff]);
            out.resize(out.len() + 0xffff - 2, 0);
        }
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    /// A 16×8 JPEG whose EXIF says `Orientation = value`.
    fn jpeg_with_exif_orientation(value: u16) -> Vec<u8> {
        let img = image::RgbImage::from_fn(16, 8, |x, _| image::Rgb([x as u8 * 16, 40, 90]));
        let mut jpeg = Cursor::new(Vec::new());
        img.write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        let mut jpeg = jpeg.into_inner();

        // Little-endian TIFF with a one-entry IFD0.
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II\x2a\x00");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&u32::from(value).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let mut app1: Vec<u8> = vec![0xff, 0xe1];
        app1.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        jpeg.splice(2..2, app1);
        jpeg
    }
}
