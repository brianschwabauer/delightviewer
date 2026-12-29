//! Vector documents — PDF and SVG behind one trait (§2.4, §4.4).
//!
//! A vector document has no pixels of its own. It has *pages*, each with a size
//! in PostScript points, and it can be asked to draw any of them into a buffer
//! of any resolution. That is the whole of [`VectorDoc`], and it is what makes
//! §4.4's re-render pipeline possible: the same page is rasterized again at a
//! higher density when the view zooms in, and the result is simply a bigger
//! texture of the same picture.
//!
//! Two implementations, one shape:
//!
//! - [`pdf`] — pdfium, dynamically linked (see that module for how the library
//!   is found).
//! - [`svg`] — resvg, single-page: a usvg tree is parsed once and can be drawn
//!   at any scale forever after.
//! - [`font`] — a **specimen sheet** (§6 M13): a font file has no picture in
//!   it, so one is composed as an in-memory SVG and drawn through the same
//!   resvg back end. It is the one implementor with no document behind it.
//!
//! **A page is paper; a drawing is not.** pdfium composites onto white, so a
//! PDF page is always fully opaque RGBA. resvg does not (§6 M12): an SVG is
//! very often an icon whose clear background is the point of it, so its raster
//! comes back with its own alpha and the *app* decides what goes behind it
//! (`b` cycles checker/white/black/theme, view state only). Either way the
//! buffer is premultiplied, which is what the texture path wants.
//!
//! **Nothing here is `Send`.** pdfium is a C library with process-global
//! bindings and pdfium-render's document handles are not thread-safe; a
//! [`VectorDoc`] is opened and rendered on one thread, and only the finished
//! [`PageImage`] travels. `dlv-app`'s vector worker (`rerender.rs`) is that
//! thread.

pub mod font;
pub mod pdf;
pub mod svg;

use std::path::Path;

use crate::{DocError, DocKind, Result};

/// One rasterized page: opaque RGBA8, row-major, no padding.
pub struct PageImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A document made of resolution-independent pages.
pub trait VectorDoc {
    fn page_count(&self) -> usize;

    /// The page's size in PostScript points (1/72"), or `None` past the end.
    fn page_size(&self, page: usize) -> Option<(f32, f32)>;

    /// Rasterize `page` into a `width` × `height` RGBA buffer.
    ///
    /// The caller picks the pixel size — §4.4's `fit_size × density` — because
    /// only the app knows how large the page is being *drawn*. A document that
    /// knew about densities would have to know about viewports too.
    fn render(&self, page: usize, width: u32, height: u32) -> Result<PageImage>;

    /// The document's own form fields, if it has any (§6 M8). A drawing has
    /// none and never will, so the default is the honest answer for every back
    /// end but pdfium's.
    fn fields(&self) -> Vec<crate::form::Field> {
        Vec::new()
    }

    /// The document's own links, if it has any ([`crate::link`]). Read once
    /// for the same reason the fields are: where a page points is the author's
    /// decision and cannot change while the file is open, and the answer has
    /// to be `Send` enough to travel to a thread that has no document.
    ///
    /// A drawing has none — an SVG's `<a>` is a thing this viewer has never
    /// been asked to follow — so the default is the honest answer everywhere
    /// but pdfium's.
    fn links(&self) -> Vec<crate::link::Link> {
        Vec::new()
    }

    /// The document's own user space, when it has one that is not simply its
    /// page size (§6 M12): an SVG's `viewBox`, which is the space its marks
    /// are stored in. A page is measured in points from its own corner and has
    /// nothing else to say, so the default is `None`.
    fn view_box(&self) -> Option<crate::edit::Rect> {
        None
    }

    /// The characters on `page` and where they are ([`crate::text`]). Only a
    /// PDF has text to select, so the default is an empty layer.
    fn text(&self, _page: usize) -> crate::text::TextLayer {
        crate::text::TextLayer::default()
    }

    /// Whether this open needed a password. Only a PDF ever does.
    fn needs_password(&self) -> bool {
        false
    }
}

/// §4.4's density ceiling. Four times the fitted size is already a 3500×2400
/// raster in an 875×600 window; past that the memory is real and the extra
/// detail is not.
pub const MAX_DENSITY: u32 = 4;

/// Nominal pixels per inch for a page's "natural" size. 96 is the CSS pixel,
/// which is what makes `1` (zoom to 100%) mean the same thing for a PDF as a
/// browser would.
pub const NOMINAL_DPI: f32 = 96.0;

/// Largest raster either back end will attempt, per side. A page that wants
/// more than this at the requested density gets less; the alternative is a
/// multi-gigabyte allocation for a poster-sized PDF at 4×.
pub const MAX_RASTER_SIDE: u32 = 8192;

/// §4.4's density rule: `ceil(effective_scale)`, clamped to 1..=[`MAX_DENSITY`].
pub fn density_for_scale(scale: f32) -> u32 {
    if !scale.is_finite() {
        return 1;
    }
    (scale.ceil() as i64).clamp(1, MAX_DENSITY as i64) as u32
}

/// The natural on-screen size of a page in pixels, at [`NOMINAL_DPI`].
///
/// This is what the view transform treats as the content size, and it is
/// **independent of the density the page happens to be rasterized at** — which
/// is exactly why a density swap cannot move the picture (§4.4).
pub fn nominal_size(page_pt: (f32, f32)) -> (u32, u32) {
    let k = NOMINAL_DPI / 72.0;
    (
        ((page_pt.0 * k).round() as u32).max(1),
        ((page_pt.1 * k).round() as u32).max(1),
    )
}

/// The page's letterboxed size in pixels inside `fit`, at density 1.
pub fn fit_pixels(page_pt: (f32, f32), fit: (f32, f32)) -> (u32, u32) {
    if page_pt.0 <= 0.0 || page_pt.1 <= 0.0 || fit.0 <= 0.0 || fit.1 <= 0.0 {
        return (1, 1);
    }
    let k = (fit.0 / page_pt.0).min(fit.1 / page_pt.1);
    (
        ((page_pt.0 * k).round() as u32).max(1),
        ((page_pt.1 * k).round() as u32).max(1),
    )
}

/// §4.4's raster size: `fit_size × density`, respecting [`MAX_RASTER_SIDE`].
///
/// It is the *fitted* size that is rounded, and the density that multiplies it
/// — not the other way round. Density 3 is then exactly three times density 1
/// in both axes, which is the property `rerender.rs` relies on to know that a
/// swap cannot change the picture's shape (and the property the fixture test
/// asserts).
pub fn raster_size(page_pt: (f32, f32), fit: (f32, f32), density: u32) -> (u32, u32) {
    let (bw, bh) = fit_pixels(page_pt, fit);
    let density = density.max(1);
    let (mut w, mut h) = (bw * density, bh * density);
    let over = (w as f32 / MAX_RASTER_SIDE as f32).max(h as f32 / MAX_RASTER_SIDE as f32);
    if over > 1.0 {
        w = ((w as f32 / over).round() as u32).max(1);
        h = ((h as f32 / over).round() as u32).max(1);
    }
    (w, h)
}

/// What the app keeps about a vector document once it is open: enough to lay
/// the page out and to draw a page-shaped rectangle before any pixels exist,
/// with none of the back end's un-`Send` machinery attached.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorInfo {
    pub kind: DocKind,
    /// Page sizes in points, in document order.
    pub pages: Vec<(f32, f32)>,
    /// The document's form fields (§6 M8), in page then annotation order.
    /// Empty for everything without an AcroForm, which is most documents and
    /// every drawing.
    pub fields: Vec<crate::form::Field>,
    /// The document's own links ([`crate::link`]), in page then annotation
    /// order. Empty for a document nobody made clickable, and for every
    /// drawing.
    pub links: Vec<crate::link::Link>,
    /// The user space annotations are stored in, when it is not the page's own
    /// (§6 M12) — an SVG's `viewBox`. `None` for a PDF, whose points *are* the
    /// space.
    pub view_box: Option<crate::edit::Rect>,
    /// The open that read this needed a password. Such a document is never
    /// edited: a save would write it out without its encryption.
    pub protected: bool,
}

impl VectorInfo {
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// The fields on `page`, in the order they are laid out in the file — the
    /// order a keyboard walk through a form would take, if this ever grows one.
    pub fn fields_on(&self, page: usize) -> impl Iterator<Item = &crate::form::Field> {
        self.fields.iter().filter(move |f| f.page == page)
    }

    /// The links on `page`, in the order the file lists them — which is the
    /// order they are drawn in, so the last one is the one on top.
    pub fn links_on(&self, page: usize) -> impl Iterator<Item = &crate::link::Link> {
        self.links.iter().filter(move |l| l.page == page)
    }

    /// Does this document ask any questions the viewer can answer?
    pub fn has_form(&self) -> bool {
        self.fields.iter().any(|f| f.is_fillable())
    }

    /// The size of `page` in points, falling back to the first page so a
    /// caller never has to handle an empty document specially.
    pub fn page_size(&self, page: usize) -> (f32, f32) {
        self.pages
            .get(page)
            .or_else(|| self.pages.first())
            .copied()
            .unwrap_or((612.0, 792.0))
    }
}

/// Read a document's shape without keeping it open.
pub fn info(doc: &dyn VectorDoc, kind: DocKind) -> VectorInfo {
    VectorInfo {
        kind,
        pages: (0..doc.page_count())
            .map(|i| doc.page_size(i).unwrap_or((612.0, 792.0)))
            .collect(),
        fields: doc.fields(),
        links: doc.links(),
        view_box: doc.view_box(),
        protected: doc.needs_password(),
    }
}

/// Touch the process-global back ends so the first document does not have to.
///
/// pdfium's dlopen-and-bind and resvg's `load_system_fonts` are each tens of
/// milliseconds behind a `OnceLock`, paid by whoever opens the first PDF or the
/// first SVG — or, for the font database, by whoever types the first text
/// annotation. This is exactly the work that caller would have done, moved onto
/// a thread nobody waits for (`dlv-app`'s `state::spawn_warmup`).
///
/// Failure is deliberately silent. A machine with no `libpdfium.so` is in the
/// documented degraded mode, and the warm-up is not where it should hear about
/// it: whatever fails here fails again, with a message, at the first PDF.
pub fn warm() {
    let _ = pdf::pdfium();
    let _ = svg::fonts();
}

/// Open `path` as whichever kind of vector document it is. `password` is for
/// an encrypted PDF and is ignored by every other kind.
pub fn open(path: &Path, kind: DocKind, password: Option<&str>) -> Result<Box<dyn VectorDoc>> {
    match kind {
        DocKind::Pdf => Ok(Box::new(pdf::PdfDoc::open(path, password)?)),
        DocKind::Svg => Ok(Box::new(svg::SvgDoc::open(path)?)),
        DocKind::Font => Ok(Box::new(font::FontDoc::open(path)?)),
        other => Err(DocError::Unsupported(format!(
            "{other:?} is not a vector document"
        ))),
    }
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

    /// Fraction of pixels that are not the white the page was cleared to.
    fn ink(img: &PageImage) -> f32 {
        let inked = img
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] < 240 || p[1] < 240 || p[2] < 240)
            .count();
        inked as f32 / (img.width * img.height).max(1) as f32
    }

    fn opaque(img: &PageImage) -> bool {
        img.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
    }

    /// **One** PDF test, deliberately: pdfium's bindings are a process-global
    /// singleton bound to the thread that created them (`pdf.rs`), and cargo
    /// runs tests on many threads. Everything the PDF back end has to prove is
    /// proved here, on one thread, against the real three-page fixture.
    #[test]
    fn a_pdf_has_pages_that_render_bigger_with_density() {
        let doc = match open(&fixture("n-doc-3p.pdf"), DocKind::Pdf, None) {
            Ok(d) => d,
            Err(e) => {
                // A machine without libpdfium is a machine that cannot run this
                // test; it must not be a machine that fails the suite (§6 M3's
                // graceful degradation).
                eprintln!("skipping: {e}");
                return;
            }
        };
        assert_eq!(doc.page_count(), 3);

        let page = doc.page_size(0).expect("page 0 size");
        assert!(
            page.0 > 500.0 && page.1 > 700.0,
            "expected a letter page, got {page:?}"
        );
        assert_eq!(doc.page_size(0), doc.page_size(2), "the fixture is uniform");
        assert_eq!(doc.page_size(3), None, "there is no fourth page");

        let fit = (464.0, 600.0);
        let (w1, h1) = raster_size(page, fit, 1);
        let (w3, h3) = raster_size(page, fit, 3);
        assert_eq!((w3, h3), (w1 * 3, h1 * 3));

        let one = doc.render(0, w1, h1).expect("render at density 1");
        let three = doc.render(0, w3, h3).expect("render at density 3");
        assert_eq!((one.width, one.height), (w1, h1));
        assert_eq!((three.width, three.height), (w1 * 3, h1 * 3));
        assert_eq!(one.rgba.len(), (w1 as usize) * (h1 as usize) * 4);
        assert_eq!(three.rgba.len(), one.rgba.len() * 9);
        assert!(opaque(&one) && opaque(&three), "a page is opaque");
        assert!(ink(&one) > 0.005, "page 1 came out blank ({})", ink(&one));

        // Every page draws, and they are not the same picture — the fixture's
        // three pages differ in color and in the word across the top.
        let two = doc.render(1, w1, h1).expect("render page 2");
        assert!(ink(&two) > 0.005, "page 2 came out blank");
        assert_ne!(one.rgba, two.rgba, "the pages are indistinguishable");
        assert!(doc.render(9, w1, h1).is_err(), "no page 9 to render");
    }

    #[test]
    fn an_svg_is_a_single_page_that_renders_at_any_density() {
        let doc = open(&fixture("o-detail.svg"), DocKind::Svg, None).expect("open svg");
        assert_eq!(doc.page_count(), 1);
        assert_eq!(doc.page_size(1), None);
        let page = doc.page_size(0).expect("size");
        assert!(
            (page.0 - 640.0).abs() < 0.5 && (page.1 - 480.0).abs() < 0.5,
            "{page:?}"
        );

        let fit = (800.0, 600.0);
        let (w1, h1) = raster_size(page, fit, 1);
        let (w3, h3) = raster_size(page, fit, 3);
        assert_eq!((w3, h3), (w1 * 3, h1 * 3));

        let one = doc.render(0, w1, h1).expect("render at density 1");
        let three = doc.render(0, w3, h3).expect("render at density 3");
        assert_eq!((one.width, one.height), (w1, h1));
        assert_eq!((three.width, three.height), (w1 * 3, h1 * 3));
        // A drawing keeps its own alpha (§6 M12) — the fixture paints a white
        // rectangle across itself, so it *happens* to be opaque, and what the
        // back end must not do is impose that.
        assert!(ink(&one) > 0.005, "the svg came out blank ({})", ink(&one));
        assert!(ink(&three) > 0.005, "the 3x svg came out blank");
    }

    #[test]
    fn density_is_the_ceiling_of_the_scale_capped_at_four() {
        assert_eq!(density_for_scale(1.0), 1);
        assert_eq!(density_for_scale(1.01), 2);
        assert_eq!(density_for_scale(2.0), 2);
        assert_eq!(density_for_scale(3.4), 4);
        // The cap, and the floor — a rubber-banded scale below fit is still 1.
        assert_eq!(density_for_scale(6.0), MAX_DENSITY);
        assert_eq!(density_for_scale(0.5), 1);
        assert_eq!(density_for_scale(f32::NAN), 1);
    }

    /// The whole correctness story of §4.4 in one assertion: the raster gets
    /// bigger with density, the *nominal* size does not move, and the aspect
    /// ratio is identical — which is what keeps the on-screen scale continuous
    /// when a sharper texture swaps in.
    #[test]
    fn density_scales_the_raster_and_not_the_layout() {
        let page = (612.0, 792.0); // US Letter
        let fit = (464.0, 600.0);
        let (w1, h1) = raster_size(page, fit, 1);
        let (w3, h3) = raster_size(page, fit, 3);
        assert_eq!((w3, h3), (w1 * 3, h1 * 3));
        assert!((w1 as f32 / h1 as f32 - w3 as f32 / h3 as f32).abs() < 1e-3);
        assert_eq!(nominal_size(page), (816, 1056));
    }

    #[test]
    fn a_huge_page_at_high_density_is_capped_per_side() {
        let (w, h) = raster_size((612.0, 792.0), (10000.0, 20000.0), 4);
        assert!(w <= MAX_RASTER_SIDE && h <= MAX_RASTER_SIDE, "{w}x{h}");
        assert_eq!(h, MAX_RASTER_SIDE);
    }

    #[test]
    fn page_size_falls_back_rather_than_panicking() {
        let info = VectorInfo {
            kind: DocKind::Pdf,
            pages: vec![(100.0, 200.0)],
            fields: Vec::new(),
            links: Vec::new(),
            view_box: None,
            protected: false,
        };
        assert_eq!(info.page_count(), 1);
        assert_eq!(info.page_size(0), (100.0, 200.0));
        assert_eq!(info.page_size(7), (100.0, 200.0));
    }
}
