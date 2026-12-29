//! Writing an edited PDF (§6 M7): an [`EditDoc`] applied to a document's own
//! page content, and saved as a copy.
//!
//! **Page content objects, not PDF annotations.** A PDF has an annotation
//! layer of its own — the yellow sticky notes and the highlighter every reader
//! draws differently, or refuses to print — and this deliberately does not use
//! it. Every mark made here becomes a *path*, a *text object* or an *image
//! object* in the page's own content stream: what the arrow looks like in this
//! viewer is what it looks like in every other one, forever, at the cost of
//! not being editable as an annotation afterwards. WYSIWYG over
//! cross-tool editability, decided with Brian.
//!
//! **The one place the two coordinate systems meet.** The viewer draws a page
//! y-down from its top-left corner, because that is how every other picture in
//! the app is drawn and because an annotation must not have to know what kind
//! of document it is on. pdfium's page space is y-up from the bottom-left.
//! [`Frame`] (origin, height and the flip) and [`Shown`] (the page's own
//! `/Rotate` on top of it) are the whole of the conversion, and nothing else in
//! this file (or this crate) does the arithmetic by hand. A session draws on
//! the page as shown, so every mark, region and crop is written through
//! [`Shown`].
//!
//! **The order on a page is the specification:**
//! 1. **Redact.** Every text object a pixelate region touches is removed —
//!    wholly, even if the region only clipped it (§6 M7: over-redaction is the
//!    safe direction).
//! 2. **Check what is left, and flatten the page if anything is.** See below:
//!    this is what makes "pixelate" mean *redacted* rather than *covered*.
//! 3. **Patch.** The region is *then* re-rendered — with the words already
//!    gone — mosaicked through the still bake's own arithmetic, and dropped
//!    back as an image object. Rendering after the removal rather than before
//!    is the deliberate choice: a mosaic of the words is a picture of the
//!    words, and a redaction that can be un-blurred is not a redaction.
//! 4. **Draw.** The arrows, boxes, ellipses, pen strokes, highlights and notes,
//!    in the order they were made, over the patch.
//! 5. **Crop**, last and on **every** page: a PDF crop is a CropBox, which is
//!    non-destructive by nature — nothing is thrown away, the pages are simply
//!    presented smaller.
//!
//! **The redaction guarantee, and the price it charges.** Removing the text
//! objects a region touches is enough only when the page's text *is* its
//! top-level objects. It is not enough for a page whose content sits inside a
//! Form XObject — which is what Word and Illustrator write, and where the page
//! object list never looks — and it is not enough for a scan, where the words
//! are pixels in an image the mosaic merely covers. So after the removals the
//! page is **asked what is still under each region**: pdfium's own text
//! machinery for words (a text page is built from the rendered content, so it
//! sees inside an XObject), and object bounds for images, paths and XObjects.
//! If anything at all survives, the whole page is **rasterized** — rendered at
//! [`PATCH_SCALE`] with its mosaics applied, every object removed, and the
//! picture put back as one image object. A redacted page becoming a picture is
//! the accepted price; a leak is not.

use std::path::Path;

use pdfium_render::prelude::{
    PdfColor, PdfDocument, PdfPage, PdfPageObjectBlendMode, PdfPageObjectCommon, PdfPageObjectType,
    PdfPageObjectsCommon, PdfPagePathObject, PdfPageRenderRotation, PdfPoints, PdfRect,
    PdfRenderConfig, PdfiumError,
};

use crate::edit::{Annot, AnnotOp, Color, EditDoc, Point, Rect};
use crate::{DocError, Result};

/// How many pixels per point the redaction patch is rendered at. Four times
/// the nominal 96 dpi is `vector::MAX_DENSITY` — the sharpest the viewer ever
/// asks a page for — so the patch is at least as detailed as anything that was
/// ever on screen.
const PATCH_SCALE: f32 = 4.0 * crate::vector::NOMINAL_DPI / 72.0;

/// The biggest patch raster, per side. A pixelate region over a whole poster
/// page would otherwise be a gigabyte of mosaic.
const MAX_PATCH_SIDE: f32 = 8192.0;

/// How smoothly a turned ellipse is approximated, in segments. At 64 the
/// sagitta of a 200 pt ellipse is an eighth of a point — under the width of
/// the line drawing it.
const ELLIPSE_SEGMENTS: usize = 64;

/// The alpha a highlight is *filled* with here, when the multiply blend is
/// unavailable. Unused while pdfium keeps `FPDFPageObj_SetBlendMode`, and kept
/// so the fallback is a constant rather than a number in a branch.
#[allow(dead_code)]
const HIGHLIGHT_FALLBACK_ALPHA: u8 = crate::edit::HIGHLIGHT_ALPHA;

/// A page's own frame: where its box starts, and how tall it is.
///
/// Everything the viewer holds about a PDF is in **page points, y-down from
/// the top-left of the page as it is displayed**. Everything pdfium takes is
/// in points, y-up, from the origin of the page's box — which is not always
/// `(0, 0)`: a page cropped by whoever made it carries a box that starts
/// somewhere else, and a mark placed without accounting for it would land that
/// far off. This is the only thing in the crate that knows either fact.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    /// The left edge of the page's box, in pdfium's own points.
    pub left: f32,
    /// The **top** edge of it — what a y-down coordinate is measured from.
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl Frame {
    /// The frame of a page that starts at the origin — what almost every PDF
    /// in the world has, and what the tests are written against.
    pub fn from_size(width: f32, height: f32) -> Frame {
        Frame {
            left: 0.0,
            top: height,
            width,
            height,
        }
    }

    /// A viewer point (y-down from the page's top-left) as a pdfium point
    /// (y-up from the box's origin).
    pub fn to_pdf(&self, p: Point) -> (f32, f32) {
        (self.left + p.x, self.top - p.y)
    }

    /// The inverse, for reading a pdfium rectangle back into the viewer's
    /// frame — which is what the redaction's overlap test wants.
    pub fn to_viewer(&self, x: f32, y: f32) -> Point {
        Point::new(x - self.left, self.top - y)
    }

    /// A viewer rectangle as a pdfium one. The flip swaps which edge is the
    /// top, which is exactly the bug this function exists to make impossible.
    pub fn rect_to_pdf(&self, r: Rect) -> PdfRect {
        let (_, top) = self.to_pdf(Point::new(r.x0, r.y0));
        let (left, bottom) = self.to_pdf(Point::new(r.x0, r.y1));
        let (right, _) = self.to_pdf(Point::new(r.x1, r.y1));
        PdfRect::new_from_values(bottom, left, top, right)
    }
}

/// Apply `edit` to `source` and write the result to `dest`, returning the size
/// of the file written.
///
/// Temp-then-rename like every other writer in this crate, so an overwrite
/// that fails half way leaves the original exactly where it was.
///
/// **Threading.** pdfium's bindings are per-thread (`vector/pdf.rs`): the
/// document is opened, edited and saved entirely on the thread that calls
/// this, and nothing about it travels.
pub fn save(source: &Path, dest: &Path, edit: &EditDoc) -> Result<u64> {
    save_with(source, dest, edit, Options::default())
}

/// What *this write* does, as against what the document is (§6 M9).
///
/// The flag rides on the job rather than on the [`EditDoc`] deliberately: an
/// [`EditDoc`] is the edit you can still undo, and flattening is not an edit at
/// all — it is a fact about the copy being written, chosen on the Save-as card
/// and never chosen by a plain `s`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Options {
    /// Turn every form field into ordinary page content (`crate::form`).
    pub flatten: bool,
}

/// [`save`], with the write's own options.
pub fn save_with(source: &Path, dest: &Path, edit: &EditDoc, options: Options) -> Result<u64> {
    let pdfium = crate::vector::pdf::pdfium()?;
    // Held for the whole save: pdfium is not thread-safe and this runs on the
    // save worker while the vector worker is rasterizing pages of the same
    // file (`crate::vector::pdf`).
    let _guard = crate::vector::pdf::lock();
    // **Form fills happen first, in a pass of their own** (§6 M8). They are
    // written by pdfium's form-fill machinery, which needs a document loaded
    // with a form-fill environment attached — a different animal from the one
    // the marks are drawn into — so the two compose as two passes over the file
    // rather than as one document held two ways. The answers land in the
    // document's own fields, and the marks are then drawn *over* the filled
    // page, which is the order anybody would do it in on paper.
    let filled = if edit.fills.is_empty() {
        None
    } else {
        // Its own temporary, beside the save's: the two passes are alive at the
        // same moment and must not be writing the same file.
        let staged = crate::save::temp_sibling(&dest.with_extension("filled"));
        crate::form::apply_to_file(source, &staged, &edit.fills)?;
        Some(Staged(staged))
    };
    let source = filled.as_ref().map(|s| s.0.as_path()).unwrap_or(source);
    let mut document = pdfium
        .load_pdf_from_file(source, None)
        .map_err(crate::vector::pdf::open_error)?;
    apply(&mut document, edit)?;
    let tmp = crate::save::temp_sibling(dest);
    let saved = document
        .save_to_file(&tmp)
        .map_err(|e| DocError::Decode(format!("pdf: save: {e}")));
    // The document holds the file it was loaded from open; on an overwrite the
    // rename below replaces exactly that file, so it goes first.
    drop(document);
    // Every way out from here takes the working file with it — a failed save
    // must not leave a `.dlv-*.tmp` beside the document it failed to write.
    if let Err(e) = saved {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // **The third pass**, on the finished bytes and before they are given the
    // destination's name: fills, then marks and crop, then flatten. Each one
    // needs the document held a way the others do not, and flatten needs the
    // fields the fill just answered to still be there.
    if options.flatten {
        if let Err(e) = crate::form::flatten_file(&tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    let bytes = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(bytes)
}

/// The filled intermediate, removed however the save ends. A failure half way
/// through the marks must not leave a copy of the document lying beside it.
struct Staged(std::path::PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Everything the edit does to an open document. Separated from [`save`] so a
/// test can look at the result without a file in between.
pub fn apply(document: &mut PdfDocument, edit: &EditDoc) -> Result<()> {
    let bold = document.fonts_mut().helvetica_bold();
    for page_index in edit.annotated_pages() {
        let index = i32::try_from(page_index).unwrap_or(i32::MAX);
        let Ok(mut page) = document.pages().get(index) else {
            // A mark with no page to land on fails the save: a copy that
            // quietly left it out would be a save that lied.
            return Err(DocError::Decode(format!(
                "could not find page {} for its marks",
                page_index + 1
            )));
        };
        let shown = shown_of(&page);
        let ops: Vec<AnnotOp> = edit
            .annots
            .iter()
            .filter(|a| a.on_page(Some(page_index)))
            .filter(|a: &&Annot| !a.op.is_degenerate())
            .map(|a| a.op.clone())
            .collect();
        // **Every region on the page at once**, because the answer to "is
        // anything still under one of these?" is a fact about the page rather
        // than about a region, and because the page is rendered once for all of
        // them however that answer comes out.
        let regions: Vec<Region> = ops.iter().filter_map(Region::of).collect();
        if !regions.is_empty() {
            redact(document, &mut page, shown, &regions)?;
        }
        for op in &ops {
            draw(document, &mut page, shown, op, bold)?;
        }
        page.regenerate_content()
            .map_err(|e| DocError::Decode(format!("pdf: page {page_index}: {e}")))?;
    }
    if let Some(crop) = edit.crop {
        // **Every page, the same rectangle in points** — the crop was drawn on
        // one page and a document is read as a whole, so a crop that applied to
        // the page you happened to be on would be a crop nobody could describe.
        let count = document.pages().len();
        for index in 0..count {
            let Ok(mut page) = document.pages().get(index) else {
                continue;
            };
            // The crop was framed on the page as shown, so it is clamped to
            // the shown page and turned back into the page's own space.
            let shown = shown_of(&page);
            let (w, h) = shown.size();
            let rect = crop.clamped_to(Rect::from_size(w, h));
            page.boundaries_mut()
                .set_crop(shown.rect_to_pdf(rect))
                .map_err(|e| DocError::Decode(format!("pdf: crop box: {e}")))?;
        }
    }
    Ok(())
}

/// The page's frame, from the box the viewer is looking through — its crop box
/// when it has one, its media box otherwise, which is the same choice pdfium
/// makes when it rasterizes.
pub(crate) fn frame_of(page: &PdfPage) -> Frame {
    let boundary = page
        .boundaries()
        .crop()
        .or_else(|_| page.boundaries().media());
    match boundary {
        Ok(b) => Frame {
            left: b.bounds.left().value,
            top: b.bounds.top().value,
            width: b.bounds.width().value,
            height: b.bounds.height().value,
        },
        Err(_) => Frame::from_size(page.width().value, page.height().value),
    }
}

/// A page as it is shown: its [`Frame`], turned by the page's own `/Rotate`.
///
/// pdfium hands back the boxes of characters, links and fields in the page's
/// unrotated space, while the raster (and the page size the viewer lays out)
/// honors `/Rotate`. The overlays read through [`Shown::point`] so they land
/// on what is drawn, and the save path writes through [`Shown::to_pdf`], the
/// inverse, so a mark lands where it was drawn on the shown page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Shown {
    pub frame: Frame,
    /// Clockwise quarter turns, 0 to 3.
    pub turns: u8,
}

impl Shown {
    /// A pdfium point (y-up, unrotated) as a point on the shown page (y-down
    /// from its top-left).
    pub fn point(&self, x: f32, y: f32) -> Point {
        let u = self.frame.to_viewer(x, y);
        let (w, h) = (self.frame.width, self.frame.height);
        match self.turns % 4 {
            1 => Point::new(h - u.y, u.x),
            2 => Point::new(w - u.x, h - u.y),
            3 => Point::new(u.y, w - u.x),
            _ => u,
        }
    }

    /// A pdfium rectangle, by its edges, as a rectangle on the shown page.
    pub fn rect(&self, left: f32, top: f32, right: f32, bottom: f32) -> Rect {
        Rect::from_corners(self.point(left, top), self.point(right, bottom))
    }

    /// The shown page's size: the frame's, swapped on a quarter turn.
    pub fn size(&self) -> (f32, f32) {
        match self.turns % 2 {
            1 => (self.frame.height, self.frame.width),
            _ => (self.frame.width, self.frame.height),
        }
    }

    /// A point on the shown page (y-down from its top-left) as a pdfium point
    /// (y-up, unrotated): the inverse of [`Shown::point`].
    pub fn to_pdf(self, p: Point) -> (f32, f32) {
        let (w, h) = (self.frame.width, self.frame.height);
        let u = match self.turns % 4 {
            1 => Point::new(p.y, h - p.x),
            2 => Point::new(w - p.x, h - p.y),
            3 => Point::new(w - p.y, p.x),
            _ => p,
        };
        self.frame.to_pdf(u)
    }

    /// A rectangle on the shown page as a pdfium one. A quarter turn keeps a
    /// rectangle a rectangle; which corner is which is sorted out here.
    pub fn rect_to_pdf(&self, r: Rect) -> PdfRect {
        let (ax, ay) = self.to_pdf(Point::new(r.x0, r.y0));
        let (bx, by) = self.to_pdf(Point::new(r.x1, r.y1));
        PdfRect::new_from_values(ay.min(by), ax.min(bx), ay.max(by), ax.max(bx))
    }

    /// The matrix that stands an object drawn upright at the origin, `w` by
    /// `h` points as shown, up on the shown page with its turned box's
    /// lower-left corner at `(x, y)` in page space. Text and pictures are
    /// written through it so they read upright however the page is turned.
    fn upright(&self, w: f32, h: f32, x: f32, y: f32) -> [f32; 6] {
        // Counter-clockwise in page space by the page's own turn, which the
        // viewer undoes clockwise; then the turned box's corner moved to (x, y).
        let ([a, b, c, d], (min_x, min_y)) = match self.turns % 4 {
            1 => ([0.0, 1.0, -1.0, 0.0], (-h, 0.0)),
            2 => ([-1.0, 0.0, 0.0, -1.0], (-w, -h)),
            3 => ([0.0, -1.0, 1.0, 0.0], (0.0, -w)),
            _ => ([1.0, 0.0, 0.0, 1.0], (0.0, 0.0)),
        };
        [a, b, c, d, x - min_x, y - min_y]
    }
}

/// [`frame_of`], with the page's rotation.
pub(crate) fn shown_of(page: &PdfPage) -> Shown {
    let turns = match page.rotation() {
        Ok(PdfPageRenderRotation::Degrees90) => 1,
        Ok(PdfPageRenderRotation::Degrees180) => 2,
        Ok(PdfPageRenderRotation::Degrees270) => 3,
        _ => 0,
    };
    Shown {
        frame: frame_of(page),
        turns,
    }
}

// ── Pages as pictures ──────────────────────────────────────────────────────

/// The resolutions the Save-as card offers, in dots per inch. Four choices
/// rather than a number: 72 is the page's own points, 150 is a readable
/// on-screen copy, **300** is what anybody means by "print it", and 600 is what
/// an archivist means. Anything between them is a distinction nobody makes.
pub const DPI_LADDER: [u32; 4] = [72, 150, 300, 600];
/// 300 dpi — the default, and the one the mark under the slider points at.
pub const DPI_DEFAULT: u32 = 300;

/// The pixel size a `w × h` point page rasterizes to at `dpi`, held to
/// [`crate::vector::MAX_RASTER_SIDE`] so a poster page at 600 dpi is large
/// rather than fatal.
pub fn page_pixels(page_pt: (f32, f32), dpi: u32) -> (u32, u32) {
    let k = dpi.max(1) as f32 / 72.0;
    let (mut w, mut h) = (
        ((page_pt.0 * k).round() as u32).max(1),
        ((page_pt.1 * k).round() as u32).max(1),
    );
    let max = crate::vector::MAX_RASTER_SIDE as f32;
    let over = (w as f32 / max).max(h as f32 / max);
    if over > 1.0 {
        w = ((w as f32 / over).round() as u32).max(1);
        h = ((h as f32 / over).round() as u32).max(1);
    }
    (w, h)
}

/// Write `pages` of `source` out as pictures (§6 M9's Image tab).
///
/// The document is edited exactly as a save would edit it — the fills, the
/// marks, the redactions and the crop — and *then* rasterized, so the picture
/// that comes out is the page that would have been saved. The **CropBox is what
/// is rendered**, which is what makes an exported page respect a crop without
/// this function knowing that crops exist: `frame_of` reads the box the viewer
/// is looking through, and pdfium rasterizes the same one.
///
/// `dests` is one path per page, already versioned as a set
/// (`crate::naming::next_versioned_set`). `password` opens an encrypted
/// `source`; it is never written into an error. Returns the total bytes
/// written.
#[allow(clippy::too_many_arguments)]
pub fn export_pages(
    source: &Path,
    password: Option<&str>,
    edit: &EditDoc,
    pages: &[usize],
    dpi: u32,
    format: crate::save::Format,
    dests: &[std::path::PathBuf],
    report: &mut dyn FnMut(f32) -> bool,
) -> Result<u64> {
    if pages.len() != dests.len() {
        return Err(DocError::Decode("pdf: a page without a name".into()));
    }
    // **Nothing selected is its own answer, said before anything is opened.**
    // The lengths agreeing does not mean there is a page: two empty lists agree
    // too, and the fill pass below names its temporary after `dests[0]`.
    if pages.is_empty() {
        return Err(DocError::Decode("pdf: no pages to export".into()));
    }
    let pdfium = crate::vector::pdf::pdfium()?;
    // **The lock is held for the edit, and then only around each render.** A
    // forty-page export is forty PNG encodes, which are pure CPU and have
    // nothing to do with pdfium; holding the library's mutex across them would
    // stall the vector worker — and so every page on screen — for the whole
    // batch (`crate::vector::pdf`).
    let guard = crate::vector::pdf::lock();
    let filled = if edit.fills.is_empty() {
        None
    } else {
        let staged = crate::save::temp_sibling(&dests[0].with_extension("filled"));
        crate::form::apply_to_file(source, &staged, &edit.fills)?;
        Some(Staged(staged))
    };
    // The password is for the file as it is on disk; a filled copy is
    // written out by pdfium without one.
    let (read_from, password) = match &filled {
        Some(staged) => (staged.0.as_path(), None),
        None => (source, password),
    };
    let (mut document, _) = crate::vector::pdf::load(pdfium, read_from, password)?;
    let edited = apply(&mut document, edit);
    drop(guard);

    let total = edited.and_then(|()| write_pages(&document, pages, dpi, format, dests, report));
    // A document is closed under the lock like every other call into the
    // library, and this one is closed by hand because it is not a `PdfDoc`.
    {
        let _guard = crate::vector::pdf::lock();
        drop(document);
    }
    total
}

/// The rasterizing half of [`export_pages`], with the library's lock taken and
/// released once per page rather than held across the batch.
fn write_pages(
    document: &PdfDocument,
    pages: &[usize],
    dpi: u32,
    format: crate::save::Format,
    dests: &[std::path::PathBuf],
    report: &mut dyn FnMut(f32) -> bool,
) -> Result<u64> {
    let mut total = 0u64;
    for (n, (page_index, dest)) in pages.iter().zip(dests).enumerate() {
        if !report(n as f32 / pages.len() as f32) {
            return Err(DocError::Canceled);
        }
        let index = i32::try_from(*page_index)
            .map_err(|_| DocError::Decode(format!("pdf: no page {page_index}")))?;
        let (bw, bh, mut rgba) = {
            let _guard = crate::vector::pdf::lock();
            let page = document
                .pages()
                .get(index)
                .map_err(|e| DocError::Decode(format!("pdf: page {index}: {e}")))?;
            let (w, h) = page_pixels(shown_of(&page).size(), dpi);
            let config = PdfRenderConfig::new().set_target_size(w as i32, h as i32);
            let bitmap = page.render_with_config(&config).map_err(pdf_error)?;
            let (bw, bh) = (bitmap.width() as u32, bitmap.height() as u32);
            (bw, bh, bitmap.as_rgba_bytes())
        };
        rgba.resize((bw as usize) * (bh as usize) * 4, 255);
        // A page is opaque paper, whatever the raster's alpha channel says —
        // and a jpeg has nowhere to put transparency anyway.
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let baked = crate::save::Baked {
            width: bw,
            height: bh,
            rgba,
        };
        total += crate::save::write(dest, &baked, format)?;
    }
    report(1.0);
    Ok(total)
}

// ── Redaction ──────────────────────────────────────────────────────────────

/// One pixelate op, in the two shapes the redaction needs it in: the rectangle
/// the mosaic is drawn as, and the box it occupies on the page.
///
/// A turned region redacts and patches its **bounding** box: the text under a
/// corner of it is text the region touches, and the patch outside the turned
/// rectangle is a copy of the page at four times its own resolution, so
/// covering the corner with it changes nothing anybody can see.
#[derive(Debug, Clone, Copy)]
struct Region {
    rect: Rect,
    bounds: Rect,
    block: f32,
    angle: f32,
}

impl Region {
    fn of(op: &AnnotOp) -> Option<Region> {
        match op {
            AnnotOp::Pixelate { rect, block, angle } => Some(Region {
                rect: *rect,
                bounds: turned_bounds(*rect, *angle),
                block: *block,
                angle: *angle,
            }),
            _ => None,
        }
    }

    /// The op again, in the pixels of a raster taken at `scale` — so the
    /// mosaic on a page is the still bake's mosaic, at the same block size
    /// relative to the picture.
    fn scaled(&self, scale: f32) -> AnnotOp {
        AnnotOp::Pixelate {
            rect: scale_rect(self.rect, scale),
            block: (self.block * scale).max(2.0),
            angle: self.angle,
        }
    }
}

/// A page's pixelate regions, made true.
///
/// The cheap path first — remove the text objects the regions touch — and then
/// the question that decides whether it was enough: is *anything* still under
/// one of them? If nothing is, each region gets its mosaic patch and the page
/// keeps being a page. If something is, the page becomes a picture of itself.
/// See the module docs for why that trade is the only honest one.
fn redact<'a>(
    document: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    shown: Shown,
    regions: &[Region],
) -> Result<()> {
    // A region with none of the page under it cannot be placed. Saving anyway
    // would write a file that says it was redacted and is not.
    let (w, h) = shown.size();
    if regions
        .iter()
        .any(|r| overlap(r.bounds, Rect::from_size(w, h)).is_none())
    {
        return Err(DocError::Decode(
            "Could not redact: a pixelate region is off the page".into(),
        ));
    }
    let mut removed = 0;
    for region in regions {
        removed += remove_text_in(page, &shown.rect_to_pdf(region.bounds))?;
    }
    if removed > 0 {
        // Both of the things asked below — the text page and the object list —
        // are read back out of the page's content stream, so the removals have
        // to be written into it before anybody can be told what is left.
        page.regenerate_content()
            .map_err(|e| DocError::Decode(format!("pdf: redact: {e}")))?;
    }
    let flatten = survives_under(page, shown, regions);
    // **One render for the whole page, whichever way this goes.** Rendering
    // per region cost the page's full raster once per pixelate op — four
    // regions on a poster page was four 4× renders of the poster.
    let Some(render) = render_page(page, shown)? else {
        return Err(DocError::Decode(
            "Could not redact: the page has no area to draw on".into(),
        ));
    };
    if flatten {
        log::info!("pdf redact: content survives under a region — rasterizing the page");
        flatten_page(document, page, shown, regions, render)?;
    } else {
        patch_regions(document, page, shown, regions, render)?;
    }
    // The guarantee, checked rather than assumed: once the page is written
    // out, no character is left under any region.
    page.regenerate_content()
        .map_err(|e| DocError::Decode(format!("Could not redact: {e}")))?;
    if text_under(page, &region_boxes(shown, regions)) {
        return Err(DocError::Decode(
            "Could not redact: text is still under a pixelate region".into(),
        ));
    }
    Ok(())
}

/// The regions as page-space boxes, for asking what is under them.
fn region_boxes(shown: Shown, regions: &[Region]) -> Vec<PdfRect> {
    regions
        .iter()
        .map(|r| shown.rect_to_pdf(r.bounds))
        .collect()
}

/// Does any character pdfium can read on the page sit in one of `boxes`?
/// A space is not something anybody can read out of the file, and a page of
/// justified text is full of them.
fn text_under(page: &PdfPage, boxes: &[PdfRect]) -> bool {
    let Ok(text) = page.text() else {
        return false;
    };
    text.chars().iter().any(|c| {
        !c.unicode_char().is_none_or(|ch| ch.is_whitespace())
            && c.loose_bounds()
                .is_ok_and(|bounds| boxes.iter().any(|b| bounds.does_overlap(b)))
    })
}

/// Where two rectangles overlap, if they do over any area.
fn overlap(a: Rect, b: Rect) -> Option<Rect> {
    let r = Rect {
        x0: a.x0.max(b.x0),
        y0: a.y0.max(b.y0),
        x1: a.x1.min(b.x1),
        y1: a.y1.min(b.y1),
    };
    (r.x0 < r.x1 && r.y0 < r.y1).then_some(r)
}

/// Is there anything left under any of `regions`?
///
/// Two questions, because a PDF hides content in two different places:
///
/// - **Words**, through pdfium's own text machinery rather than the page's
///   object list. A text page is built from the page's *rendered* content, so
///   it sees the words inside a Form XObject — which is where Word and
///   Illustrator put them, and which `remove_text_in` cannot reach.
/// - **Everything that is not text**, by object bounds: an image (a scan's
///   whole page is one), a path, an XObject. Bounds are coarse and that is
///   deliberate — the cost of being wrong here is a page that became a picture
///   when it did not have to, and the cost of the other kind of wrong is a
///   redaction that leaks.
fn survives_under(page: &PdfPage, shown: Shown, regions: &[Region]) -> bool {
    let boxes = region_boxes(shown, regions);
    if text_under(page, &boxes) {
        return true;
    }
    let count = page.objects().len();
    for index in 0..count {
        let Ok(object) = page.objects().get(index) else {
            continue;
        };
        if object.object_type() == PdfPageObjectType::Text {
            // Whatever text is left is text no region touches: the removal
            // above took every top-level object that did.
            continue;
        }
        if boxes.iter().any(|b| object.does_overlap_rect(b)) {
            return true;
        }
    }
    false
}

/// The page as pixels: one render, at the sharpest density the viewer ever asks
/// for, with the redacted text already gone.
struct Render {
    /// Pixels per point — what a page rectangle is multiplied by to reach this
    /// raster, and divided by to come back.
    scale: f32,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// The raster is of the page as shown, turned by its `/Rotate` the way pdfium
/// draws it, so it is in the same space as the regions.
fn render_page(page: &PdfPage, shown: Shown) -> Result<Option<Render>> {
    let (w, h) = shown.size();
    if w < 1.0 || h < 1.0 {
        return Ok(None);
    }
    // One scale for the whole page, so a sub-rectangle taken out of it lands on
    // whole pixels and a patch cannot be half a pixel off.
    let scale = PATCH_SCALE.min(MAX_PATCH_SIDE / w.max(h).max(1.0));
    let page_w = ((w * scale).round() as i32).max(1);
    let page_h = ((h * scale).round() as i32).max(1);
    let config = PdfRenderConfig::new().set_target_size(page_w, page_h);
    let bitmap = page.render_with_config(&config).map_err(pdf_error)?;
    let (width, height) = (bitmap.width() as u32, bitmap.height() as u32);
    let mut rgba = bitmap.as_rgba_bytes();
    rgba.resize((width as usize) * (height as usize) * 4, 255);
    // A page is opaque paper, whatever the raster's alpha channel says.
    for px in rgba.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    Ok(Some(Render {
        scale,
        width,
        height,
        rgba,
    }))
}

/// The page kept as a page: a mosaic of each region, dropped over it.
fn patch_regions<'a>(
    document: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    shown: Shown,
    regions: &[Region],
    render: Render,
) -> Result<()> {
    let (page_w, page_h) = shown.size();
    for region in regions {
        // The part of the region on the page (`redact` refused any region
        // with none), in the raster's own pixels.
        let Some(visible) = overlap(region.bounds, Rect::from_size(page_w, page_h)) else {
            continue;
        };
        let scaled = scale_rect(visible, render.scale);
        let (x, y, w, h) = scaled.to_pixels(render.width, render.height);
        let mut pixels = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for row in y..y + h {
            let start = ((row * render.width + x) as usize) * 4;
            pixels.extend_from_slice(&render.rgba[start..start + (w as usize) * 4]);
        }
        // The mosaic itself is the **still bake's** — one implementation of
        // what a pixelate op means, so a region blurred on a screenshot and the
        // same one blurred on a page are the same blocks of the same size.
        let op = region.scaled(render.scale);
        let pixels = crate::save::annotate_region(w, h, pixels, x, y, &[&op])?;
        let buffer = image::RgbaImage::from_raw(w, h, pixels)
            .ok_or_else(|| DocError::Decode("pdf: mosaic buffer".into()))?;
        // Back exactly where its pixels came from.
        let at = scale_rect(
            Rect {
                x0: x as f32,
                y0: y as f32,
                x1: (x + w) as f32,
                y1: (y + h) as f32,
            },
            1.0 / render.scale,
        );
        place_image(
            document,
            page,
            shown,
            image::DynamicImage::ImageRgba8(buffer),
            at,
        )?;
    }
    Ok(())
}

/// The page turned into a picture of itself, because something under a region
/// would otherwise have survived the redaction.
fn flatten_page<'a>(
    document: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    shown: Shown,
    regions: &[Region],
    render: Render,
) -> Result<()> {
    let ops: Vec<AnnotOp> = regions.iter().map(|r| r.scaled(render.scale)).collect();
    let refs: Vec<&AnnotOp> = ops.iter().collect();
    let (w, h) = (render.width, render.height);
    let pixels = crate::save::annotate_region(w, h, render.rgba, 0, 0, &refs)?;
    let picture = image::RgbaImage::from_raw(w, h, pixels)
        .ok_or_else(|| DocError::Decode("pdf: page buffer".into()))?;
    // **Everything goes**, and nothing that goes is destroyed: pdfium hands a
    // removed object back for the caller to free, and freeing a text one
    // segfaults in ICU inside this build (see `remove_text_in`). The page is
    // about to be one picture, so what is dropped on the floor here is the
    // whole of the old page — a page's worth of handles until the document
    // closes, against a crash in the middle of a save.
    for index in (0..page.objects().len()).rev() {
        match page.objects_mut().remove_object_at_index(index) {
            Ok(removed) => std::mem::forget(removed),
            Err(e) => return Err(pdf_error(e)),
        }
    }
    // The whole box the viewer is looking through — which is the box pdfium
    // just rendered, CropBox, turn and all, so the picture lands exactly where
    // the page it replaces was.
    let (page_w, page_h) = shown.size();
    place_image(
        document,
        page,
        shown,
        image::DynamicImage::ImageRgba8(picture),
        Rect::from_size(page_w, page_h),
    )
}

/// An image object, upright on the shown page and covering `at` there.
fn place_image<'a>(
    document: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    shown: Shown,
    image: image::DynamicImage,
    at: Rect,
) -> Result<()> {
    let mut object = pdfium_render::prelude::PdfPageImageObject::new_with_size(
        document,
        &image,
        PdfPoints::new(at.width()),
        PdfPoints::new(at.height()),
    )
    .map_err(pdf_error)?;
    // `new_with_size` scales the unit square about the origin, so the object
    // sits at the page's own corner, unturned, until it is told where to be.
    let corner = shown.rect_to_pdf(at);
    let [a, b, c, d, e, f] = shown.upright(
        at.width(),
        at.height(),
        corner.left().value,
        corner.bottom().value,
    );
    object.transform(a, b, c, d, e, f).map_err(pdf_error)?;
    page.objects_mut()
        .add_image_object(object)
        .map_err(pdf_error)?;
    Ok(())
}

/// Remove every text object that `region` touches at all.
///
/// **A partly-covered run goes whole.** A line of text is one object with one
/// string in it; clipping it would leave the words in the file with a box
/// drawn over them, which is the failure every leaked redaction in the news is.
/// Taking the whole run is the direction that can only ever remove too much.
fn remove_text_in(page: &mut PdfPage, region: &PdfRect) -> Result<usize> {
    let mut doomed = Vec::new();
    let count = page.objects().len();
    for index in 0..count {
        let Ok(object) = page.objects().get(index) else {
            continue;
        };
        if object.object_type() != PdfPageObjectType::Text {
            continue;
        }
        if object.does_overlap_rect(region) {
            doomed.push(index);
        }
    }
    // Descending, so each removal cannot shift an index still to come — the
    // same rule `EditState::delete_selected` follows for the same reason.
    for index in doomed.iter().rev() {
        let removed = page
            .objects_mut()
            .remove_object_at_index(*index)
            .map_err(pdf_error)?;
        // **The object is dropped on the floor rather than destroyed.**
        // pdfium hands a removed object back for the caller to free, and
        // freeing a *text* one segfaults in ICU inside this build — the string
        // and its font are still reachable from the document's own tables.
        // Leaking it costs a few hundred bytes until the document is closed a
        // moment later; the alternative is a crash in the middle of a save.
        std::mem::forget(removed);
    }
    Ok(doomed.len())
}

// ── Drawing ────────────────────────────────────────────────────────────────

/// One annotation, as page content.
fn draw<'a>(
    document: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    shown: Shown,
    op: &AnnotOp,
    bold: pdfium_render::prelude::PdfFontToken,
) -> Result<()> {
    match op {
        AnnotOp::Arrow { from, to, style } => {
            let geometry = crate::edit::arrow_geometry(*from, *to, style.width);
            stroke_path(
                document,
                page,
                shown,
                &[*from, geometry.shaft_end],
                false,
                style.color,
                style.width,
            )?;
            // The head is a solid triangle, from the same geometry the preview
            // and the still bake draw — an arrow that changed shape when it was
            // saved would be the one thing nobody would forgive.
            fill_path(document, page, shown, &geometry.head, style.color, None)?;
        }
        AnnotOp::Rect { rect, style, angle } => {
            let corners = corners(*rect, *angle);
            stroke_path(
                document,
                page,
                shown,
                &corners,
                true,
                style.color,
                style.width,
            )?;
        }
        AnnotOp::Ellipse { rect, style, angle } => {
            let points = ellipse(*rect, *angle);
            stroke_path(
                document,
                page,
                shown,
                &points,
                true,
                style.color,
                style.width,
            )?;
        }
        AnnotOp::Freehand { points, style } => {
            stroke_path(
                document,
                page,
                shown,
                points,
                false,
                style.color,
                style.width,
            )?;
        }
        AnnotOp::Highlight { rect, color, angle } => {
            let corners = corners(*rect, *angle);
            // **A highlighter multiplies.** That is what the pen does on paper
            // — it darkens what is under it and leaves the black of the letters
            // black — and it is why a highlight over text stays readable
            // however saturated the color is. pdfium exposes the PDF blend
            // modes, so this is the real thing rather than the translucent
            // wash the raster bake has to settle for.
            fill_path(
                document,
                page,
                shown,
                &corners,
                *color,
                Some(PdfPageObjectBlendMode::Multiply),
            )?;
        }
        // Its whole effect happened in `redact`; drawing it again would put a
        // flat rectangle over the mosaic.
        AnnotOp::Pixelate { .. } => {}
        // **A drawn signature is paths; a typed one is a picture** (§6 M9).
        //
        // The drawn half is the honest one: the strokes are stored scale-free,
        // so they go into the page as real path objects and stay vector at any
        // zoom, in any reader, forever. The typed half could in principle be a
        // text object with the face embedded, and is not: pdfium-render 0.9.3
        // exposes only the fourteen standard PDF fonts through
        // `PdfFontToken`, none of which is a handwriting face, and a signature
        // set in Helvetica is a *label*. So it is rendered at four times the
        // page's nominal density and dropped in as an image object with its
        // own alpha — the same route the redaction patch takes, and the same
        // trade: a raster, but one nobody will out-zoom on a page of type.
        AnnotOp::Signature {
            rect,
            angle,
            ink,
            color,
        } => {
            let width = crate::signature::nib_width(*rect);
            for line in ink.strokes_in(*rect, *angle) {
                stroke_path(document, page, shown, &line, false, *color, width)?;
            }
            if let crate::signature::Ink::Typed { text, .. } = ink {
                typed_signature(document, page, shown, text, *rect, *angle, *color)?;
            }
        }
        AnnotOp::Text {
            at,
            text,
            color,
            size,
        } => {
            // `at` is the top-left of the text box, as the preview and the
            // still bake both place it; a PDF text object sits on its
            // baseline, so it drops by the same ascent the bake uses.
            // It is made at the origin and turned about its baseline start so
            // it reads upright on a turned page.
            let baseline = Point::new(at.x, at.y + size * ASCENT);
            let (x, y) = shown.to_pdf(baseline);
            let mut object = page
                .objects_mut()
                .create_text_object(
                    PdfPoints::new(0.0),
                    PdfPoints::new(0.0),
                    text.replace(['\n', '\r'], " "),
                    bold,
                    PdfPoints::new(*size),
                )
                .map_err(pdf_error)?;
            let [a, b, c, d, e, f] = shown.upright(0.0, 0.0, x, y);
            object.transform(a, b, c, d, e, f).map_err(pdf_error)?;
            object.set_fill_color(color_of(*color)).map_err(pdf_error)?;
        }
    }
    Ok(())
}

/// Where a line's baseline sits below its top, as a fraction of the font size
/// — the still bake's own constant, so a note is in the same place whichever
/// kind of file it is saved into.
const ASCENT: f32 = 0.80;

/// A stroked polyline (or polygon, when `close` is set).
fn stroke_path<'a>(
    document: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    shown: Shown,
    points: &[Point],
    close: bool,
    color: Color,
    width: f32,
) -> Result<()> {
    let Some((first, rest)) = points.split_first() else {
        return Ok(());
    };
    let (x, y) = shown.to_pdf(*first);
    let mut path = PdfPagePathObject::new(
        document,
        PdfPoints::new(x),
        PdfPoints::new(y),
        Some(color_of(color)),
        Some(PdfPoints::new(width.max(0.1))),
        None,
    )
    .map_err(pdf_error)?;
    for p in rest {
        let (x, y) = shown.to_pdf(*p);
        path.line_to(PdfPoints::new(x), PdfPoints::new(y))
            .map_err(pdf_error)?;
    }
    if close {
        path.close_path().map_err(pdf_error)?;
    }
    page.objects_mut()
        .add_path_object(path)
        .map_err(pdf_error)?;
    Ok(())
}

/// A filled polygon, optionally through a blend mode.
fn fill_path<'a>(
    document: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    shown: Shown,
    points: &[Point],
    color: Color,
    blend: Option<PdfPageObjectBlendMode>,
) -> Result<()> {
    let Some((first, rest)) = points.split_first() else {
        return Ok(());
    };
    let (x, y) = shown.to_pdf(*first);
    let mut path = PdfPagePathObject::new(
        document,
        PdfPoints::new(x),
        PdfPoints::new(y),
        None,
        None,
        Some(color_of(color)),
    )
    .map_err(pdf_error)?;
    for p in rest {
        let (x, y) = shown.to_pdf(*p);
        path.line_to(PdfPoints::new(x), PdfPoints::new(y))
            .map_err(pdf_error)?;
    }
    path.close_path().map_err(pdf_error)?;
    if let Some(blend) = blend {
        path.set_blend_mode(blend).map_err(pdf_error)?;
    }
    page.objects_mut()
        .add_path_object(path)
        .map_err(pdf_error)?;
    Ok(())
}

/// A typed signature, rasterized with its alpha and placed as an image object.
///
/// The **rotation is baked into the raster** rather than applied to the object:
/// the picture is drawn over the turned rectangle's bounding box, which is
/// transparent everywhere the ink is not, so placing that box upright puts the
/// turned signature exactly where it was drawn. It is the same trick the
/// redaction patch uses for a turned region, for the same reason — a PDF image
/// object is placed by a rectangle, and a rectangle has no angle.
fn typed_signature<'a>(
    document: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    shown: Shown,
    text: &str,
    rect: Rect,
    angle: f32,
    color: Color,
) -> Result<()> {
    let bounds = turned_bounds(rect, angle);
    if bounds.width() < 0.5 || bounds.height() < 0.5 {
        return Ok(());
    }
    let scale = PATCH_SCALE.min(MAX_PATCH_SIDE / bounds.width().max(bounds.height()).max(1.0));
    let w = ((bounds.width() * scale).round() as u32).max(1);
    let h = ((bounds.height() * scale).round() as u32).max(1);
    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(w, h) else {
        return Err(DocError::Decode(format!("pdf: signature raster {w}x{h}")));
    };
    // The signature's own rectangle, in the raster's pixels: shifted so the
    // bounding box starts at the origin, then scaled.
    let local = Rect {
        x0: (rect.x0 - bounds.x0) * scale,
        y0: (rect.y0 - bounds.y0) * scale,
        x1: (rect.x1 - bounds.x0) * scale,
        y1: (rect.y1 - bounds.y0) * scale,
    };
    crate::signature::render_typed(&mut pixmap.as_mut(), text, local, angle, color)
        .map_err(|e| DocError::Decode(format!("could not draw the signature: {e}")))?;
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    let buffer = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| DocError::Decode("pdf: signature buffer".into()))?;
    place_image(
        document,
        page,
        shown,
        image::DynamicImage::ImageRgba8(buffer),
        bounds,
    )
}

// ── Geometry ───────────────────────────────────────────────────────────────

/// The four corners of a rectangle op, turned by its own angle about its own
/// center.
fn corners(rect: Rect, angle: f32) -> Vec<Point> {
    crate::edit::corners_of(rect, angle, rect.center()).to_vec()
}

/// An ellipse as a polygon. A PDF path can carry Béziers, but the ops that
/// have an ellipse also have an *angle*, and four turned arcs is four chances
/// to get a control point wrong for a curve nobody can tell from this one.
fn ellipse(rect: Rect, angle: f32) -> Vec<Point> {
    let c = rect.center();
    let (rx, ry) = (rect.width() / 2.0, rect.height() / 2.0);
    (0..ELLIPSE_SEGMENTS)
        .map(|i| {
            let t = i as f32 / ELLIPSE_SEGMENTS as f32 * std::f32::consts::TAU;
            let p = Point::new(c.x + rx * t.cos(), c.y + ry * t.sin());
            crate::edit::rotate_about(p, c, angle)
        })
        .collect()
}

/// The axis-aligned box a turned rectangle occupies.
fn turned_bounds(rect: Rect, angle: f32) -> Rect {
    if angle == 0.0 {
        return rect;
    }
    crate::edit::bounds_of(&crate::edit::corners_of(rect, angle, rect.center()))
}

fn scale_rect(r: Rect, k: f32) -> Rect {
    Rect {
        x0: r.x0 * k,
        y0: r.y0 * k,
        x1: r.x1 * k,
        y1: r.y1 * k,
    }
}

fn color_of(c: Color) -> PdfColor {
    PdfColor::new(c[0], c[1], c[2], c[3])
}

fn pdf_error(e: PdfiumError) -> DocError {
    DocError::Decode(format!("pdf: {e}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::edit::{Annot, Style};
    use std::path::PathBuf;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    /// Exporting no pages is a mistake to be told about, not a panic. The
    /// lengths agreeing is not enough on its own — two empty lists agree, and
    /// the fill pass names its temporary after the first destination.
    #[test]
    fn exporting_no_pages_says_so_rather_than_indexing_nothing() {
        let edit = EditDoc {
            fills: vec![crate::edit::Fill {
                page: 0,
                index: 0,
                value: crate::edit::FillValue::Text("Ada".into()),
            }],
            ..Default::default()
        };
        let err = export_pages(
            &fixture("q-form.pdf"),
            None,
            &edit,
            &[],
            150,
            crate::save::Format::Png,
            &[],
            &mut |_| true,
        )
        .expect_err("no pages");
        assert!(err.to_string().contains("no pages"), "{err}");
    }

    fn style() -> Style {
        Style {
            color: crate::edit::PALETTE[0].1,
            width: 3.0,
        }
    }

    /// **One** PDF test in this module, deliberately, for the reason
    /// `vector.rs` has exactly one: pdfium's bindings are a process-global
    /// singleton bound to the thread that made them, and cargo runs tests on
    /// many threads at once. Everything a save has to prove is proved here, on
    /// one thread, against the real three-page fixture — the objects land on
    /// the page they were drawn on and on no other, a redacted word is gone
    /// from the text of the file and its neighbors are not, and the crop box
    /// is on **every** page.
    #[test]
    fn a_saved_pdf_carries_its_marks_on_the_right_pages() {
        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("skipping: {e}");
                return;
            }
        };
        let source = fixture("n-doc-3p.pdf");
        let dest = dir.path().join("n-doc-3p-v1.pdf");

        // "PAGE ONE" sits at x 72–295, y 90–131 of a 595×842 page, measured
        // y-down from the top — which is the space the viewer draws in and the
        // space these ops are written in.
        let redaction = Rect {
            x0: 60.0,
            y0: 80.0,
            x1: 310.0,
            y1: 140.0,
        };
        let crop = Rect {
            x0: 40.0,
            y0: 40.0,
            x1: 555.0,
            y1: 802.0,
        };
        let doc = EditDoc {
            annots: vec![
                Annot::paged(
                    AnnotOp::Pixelate {
                        rect: redaction,
                        block: 12.0,
                        angle: 0.0,
                    },
                    0,
                ),
                Annot::paged(
                    AnnotOp::Arrow {
                        from: Point::new(300.0, 500.0),
                        to: Point::new(420.0, 620.0),
                        style: style(),
                    },
                    2,
                ),
                Annot::paged(
                    AnnotOp::Rect {
                        rect: Rect {
                            x0: 100.0,
                            y0: 300.0,
                            x1: 300.0,
                            y1: 400.0,
                        },
                        style: style(),
                        angle: 0.3,
                    },
                    2,
                ),
                Annot::paged(
                    AnnotOp::Highlight {
                        rect: Rect {
                            x0: 70.0,
                            y0: 170.0,
                            x1: 400.0,
                            y1: 190.0,
                        },
                        color: crate::edit::PALETTE[2].1,
                        angle: 0.0,
                    },
                    2,
                ),
                Annot::paged(
                    AnnotOp::Text {
                        at: Point::new(120.0, 650.0),
                        text: "look here".into(),
                        color: crate::edit::PALETTE[0].1,
                        size: 24.0,
                    },
                    2,
                ),
                // A **drawn** signature: two strokes, so it becomes two path
                // objects and stays vector in the file (§6 M9).
                Annot::paged(
                    AnnotOp::Signature {
                        rect: Rect {
                            x0: 340.0,
                            y0: 700.0,
                            x1: 500.0,
                            y1: 750.0,
                        },
                        angle: 0.0,
                        ink: crate::signature::Ink::Drawn(vec![
                            vec![
                                Point::new(0.0, 1.0),
                                Point::new(0.5, 0.0),
                                Point::new(1.0, 1.0),
                            ],
                            vec![Point::new(0.0, 0.6), Point::new(1.0, 0.6)],
                        ]),
                        color: crate::edit::PALETTE[6].1,
                    },
                    2,
                ),
                // …and a **typed** one, which is an image object with alpha.
                Annot::paged(
                    AnnotOp::Signature {
                        rect: Rect {
                            x0: 90.0,
                            y0: 700.0,
                            x1: 300.0,
                            y1: 750.0,
                        },
                        angle: 0.0,
                        ink: crate::signature::Ink::Typed {
                            text: "Brian Schwabauer".into(),
                            font: crate::signature::HAND_TAG.into(),
                        },
                        color: crate::edit::PALETTE[6].1,
                    },
                    2,
                ),
            ],
            crop: Some(crop),
            ..Default::default()
        };

        let before = match page_object_counts(&source) {
            Ok(n) => n,
            Err(e) => {
                // A machine without libpdfium cannot run this; it must not be a
                // machine that fails the suite (§6 M3's graceful degradation).
                eprintln!("skipping: {e}");
                return;
            }
        };
        assert_eq!(before.len(), 3, "the fixture is three pages");
        let counts_before: Vec<usize> = before.iter().map(|(n, _)| *n).collect();
        let images_before: Vec<usize> = before.iter().map(|(_, n)| *n).collect();
        let bytes = save(&source, &dest, &doc).expect("save the annotated pdf");
        assert!(bytes > 0 && dest.exists(), "nothing was written");

        let pdfium = crate::vector::pdf::pdfium().expect("pdfium");
        let _guard = crate::vector::pdf::lock();
        let saved = pdfium
            .load_pdf_from_file(&dest, None)
            .expect("reopen the saved pdf");
        assert_eq!(saved.pages().len(), 3, "a save must not lose a page");

        // Page 3 (index 2) carries four marks; page 2 carries none at all.
        let counts_after: Vec<usize> = (0..3)
            .map(|i| saved.pages().get(i).map(|p| p.objects().len()).unwrap_or(0))
            .collect();
        assert_eq!(
            counts_after[1], counts_before[1],
            "a page nobody drew on gained an object"
        );
        // Four marks, plus a drawn signature's two strokes and a typed one's
        // picture.
        assert!(
            counts_after[2] >= counts_before[2] + 7,
            "page 3's marks did not land: {counts_before:?} -> {counts_after:?}"
        );
        // The typed signature is an image object on page 3, and the drawn one
        // is **not**: the whole reason a signature stores strokes is that they
        // go into the file as paths.
        let images_on_three = saved
            .pages()
            .get(2)
            .map(|p| {
                (0..p.objects().len())
                    .filter_map(|i| p.objects().get(i).ok())
                    .filter(|o| o.object_type() == PdfPageObjectType::Image)
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            images_on_three,
            images_before[2] + 1,
            "the typed signature is not a picture on the page"
        );

        // The redaction: the words are gone from page 1 and the words under
        // the region's neighbors are not, and the patch is an image object.
        let text = |page: u16| -> String {
            saved
                .pages()
                .get(page.into())
                .and_then(|p| p.text().map(|t| t.all()))
                .unwrap_or_default()
        };
        let page_one = text(0);
        assert!(
            !page_one.contains("PAGE ONE"),
            "the redacted heading is still copy-pasteable: {page_one:?}"
        );
        assert!(
            page_one.contains("quick brown fox"),
            "the redaction took the whole page with it: {page_one:?}"
        );
        assert!(
            text(1).contains("PAGE TWO"),
            "a redaction on page 1 reached page 2"
        );
        assert!(text(2).contains("look here"), "the note is not in the text");
        let images = saved
            .pages()
            .get(0)
            .map(|p| {
                (0..p.objects().len())
                    .filter_map(|i| p.objects().get(i).ok())
                    .filter(|o| o.object_type() == PdfPageObjectType::Image)
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            images,
            images_before[0] + 1,
            "the mosaic patch is not on the page"
        );

        // The crop is a CropBox, on **every** page, in the same points.
        for index in 0..3 {
            let page = saved.pages().get(index).expect("page");
            let box_ = page.boundaries().crop().expect("a crop box");
            assert!(
                (box_.bounds.left().value - crop.x0).abs() < 0.5,
                "page {index}: {box_:?}"
            );
            assert!(
                (box_.bounds.width().value - crop.width()).abs() < 0.5,
                "page {index}: {box_:?}"
            );
            // y-down 40 from the top of an 842 pt page is 802 pt up from the
            // bottom — the flip, end to end, through a real file.
            assert!(
                (box_.bounds.top().value - 802.0).abs() < 0.5,
                "page {index}: {box_:?}"
            );
        }
        drop(saved);
        drop(_guard);

        // ── The pages as pictures (§6 M9's Image tab) ───────────────────────
        //
        // The same document, the same edit, rasterized instead of written — so
        // what comes out is the page that would have been saved, at the size
        // the dpi asks for and inside the crop.
        let dests = crate::naming::next_versioned_set(dir.path(), "n-doc-3p", "png", 3, &[]);
        let mut seen = Vec::new();
        let total = export_pages(
            &source,
            None,
            &doc,
            &[0, 1, 2],
            150,
            crate::save::Format::Png,
            &dests,
            &mut |f| {
                seen.push(f);
                true
            },
        )
        .expect("export the pages");
        assert!(total > 0);
        assert_eq!(
            dests
                .iter()
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect::<Vec<_>>(),
            [
                "n-doc-3p-p1-v1.png",
                "n-doc-3p-p2-v1.png",
                "n-doc-3p-p3-v1.png"
            ]
        );
        assert!(
            seen.first() == Some(&0.0) && seen.last() == Some(&1.0),
            "{seen:?}"
        );
        // The crop is 515 × 762 pt, so at 150 dpi that is 1073 × 1588 px — the
        // CropBox is what is rendered, without this function knowing that
        // crops exist.
        let (cw, ch) = page_pixels((crop.width(), crop.height()), 150);
        for path in &dests {
            let image = image::open(path)
                .expect("open the exported page")
                .to_rgba8();
            assert_eq!(image.dimensions(), (cw, ch), "{}", path.display());
        }
        // The signatures are really on page 3's picture, and the typed one is
        // ink rather than a black rectangle: its own box has dark pixels in it
        // and the paper immediately under it is still white — which is the
        // alpha channel of the image object surviving the trip.
        let page3 = image::open(&dests[2]).expect("open page 3").to_rgba8();
        let k = 150.0 / 72.0;
        let dark_in = |x0: f32, y0: f32, x1: f32, y1: f32| {
            let px = |v: f32| ((v - crop.x0) * k).round().max(0.0) as u32;
            let py = |v: f32| ((v - crop.y0) * k).round().max(0.0) as u32;
            let (x0, y0, x1, y1) = (px(x0), py(y0), px(x1), py(y1));
            (y0..y1.min(page3.height()))
                .flat_map(|y| (x0..x1.min(page3.width())).map(move |x| (x, y)))
                .filter(|(x, y)| page3.get_pixel(*x, *y).0[0] < 128)
                .count()
        };
        assert!(
            dark_in(90.0, 700.0, 300.0, 750.0) > 50,
            "the typed signature is missing"
        );
        assert!(
            dark_in(340.0, 700.0, 500.0, 750.0) > 50,
            "the drawn signature is missing"
        );
        assert_eq!(
            dark_in(90.0, 760.0, 500.0, 790.0),
            0,
            "the signature's picture painted over the paper under it"
        );

        // ── The two pages the cheap redaction cannot save ───────────────────
        //
        // In this test rather than in two of their own, for the reason this
        // module has one PDF test at all: pdfium is a process-global singleton
        // and cargo runs tests on many threads.
        a_page_written_inside_a_form_xobject_is_redacted(dir.path());
        a_page_that_is_one_scan_is_redacted(dir.path());
        a_mark_with_no_page_fails_the_save(dir.path());
        marks_land_where_they_were_drawn_on_every_turn(dir.path());
    }

    /// Pixels per point the turn checks render at.
    const K: f32 = 2.0;

    /// Page 1 of `path` as shown, at [`K`] pixels per point, with its size in
    /// points and its text layer.
    fn shown_page(path: &Path) -> (image::RgbaImage, (f32, f32), crate::text::TextLayer) {
        use crate::vector::VectorDoc;
        let doc = crate::vector::pdf::PdfDoc::open(path, None).expect("open the pdf");
        let (w, h) = doc.page_size(0).expect("page size");
        let img = doc
            .render(0, (w * K).round() as u32, (h * K).round() as u32)
            .expect("render");
        let picture = image::RgbaImage::from_raw(img.width, img.height, img.rgba).expect("pixels");
        (picture, (w, h), doc.text(0))
    }

    /// The box, in points, of the pixels that differ between `a` and `b`
    /// inside `within` (points) by more than `by` in some channel.
    fn changed(a: &image::RgbaImage, b: &image::RgbaImage, within: Rect, by: u8) -> Option<Rect> {
        let (w, h) = (a.width().min(b.width()), a.height().min(b.height()));
        let px = |v: f32, max: u32| ((v * K).round().max(0.0) as u32).min(max);
        let mut found: Option<Rect> = None;
        for y in px(within.y0, h)..px(within.y1, h) {
            for x in px(within.x0, w)..px(within.x1, w) {
                let (p, q) = (a.get_pixel(x, y).0, b.get_pixel(x, y).0);
                if (0..3).any(|i| p[i].abs_diff(q[i]) > by) {
                    let r = Rect {
                        x0: x as f32 / K,
                        y0: y as f32 / K,
                        x1: (x + 1) as f32 / K,
                        y1: (y + 1) as f32 / K,
                    };
                    found = Some(match found {
                        Some(f) => Rect {
                            x0: f.x0.min(r.x0),
                            y0: f.y0.min(r.y0),
                            x1: f.x1.max(r.x1),
                            y1: f.y1.max(r.y1),
                        },
                        None => r,
                    });
                }
            }
        }
        found
    }

    fn grown(r: Rect, by: f32) -> Rect {
        Rect {
            x0: r.x0 - by,
            y0: r.y0 - by,
            x1: r.x1 + by,
            y1: r.y1 + by,
        }
    }

    /// The largest gap between matching edges of two boxes.
    fn edge_error(a: Rect, b: Rect) -> f32 {
        [
            (a.x0 - b.x0).abs(),
            (a.y0 - b.y0).abs(),
            (a.x1 - b.x1).abs(),
            (a.y1 - b.y1).abs(),
        ]
        .into_iter()
        .fold(0.0, f32::max)
    }

    /// The box the characters of `query` take on the page.
    fn text_box(layer: &crate::text::TextLayer, query: &str) -> Rect {
        let range = layer.find(query)[0].clone();
        layer
            .runs(range)
            .into_iter()
            .reduce(|a, b| Rect {
                x0: a.x0.min(b.x0),
                y0: a.y0.min(b.y0),
                x1: a.x1.max(b.x1),
                y1: a.y1.max(b.y1),
            })
            .expect("a box for the text")
    }

    fn dark_in(picture: &image::RgbaImage, r: Rect) -> usize {
        let px = |v: f32, max: u32| ((v * K).round().max(0.0) as u32).min(max);
        let (w, h) = (picture.width(), picture.height());
        (px(r.y0, h)..px(r.y1, h))
            .flat_map(|y| (px(r.x0, w)..px(r.x1, w)).map(move |x| (x, y)))
            .filter(|(x, y)| picture.get_pixel(*x, *y).0[0] < 128)
            .count()
    }

    /// Everything a session draws is in the page **as shown**. On a page with
    /// `/Rotate` 0, 90, 180 and 270, and on one whose crop box does not start
    /// at the origin, a box, a note and a redaction land where they were
    /// drawn, the note reads upright, the redacted words are gone from the
    /// file and the rest are not, a crop keeps what was framed, and a
    /// redaction that cannot be placed fails the save. Every position is
    /// checked against the saved file's own pixels.
    fn marks_land_where_they_were_drawn_on_every_turn(dir: &Path) {
        let red = Style {
            color: [220, 30, 30, 255],
            width: 3.0,
        };
        for name in [
            "zc-links-2p.pdf",
            "zt-rotate-90.pdf",
            "zt-rotate-180.pdf",
            "zt-rotate-270.pdf",
        ] {
            let source = fixture(name);
            let (before, (w, h), layer) = shown_page(&source);
            let mut worst = 0.0f32;

            // ── A box, a note and a redaction ──────────────────────────────
            let follow = text_box(&layer, "Follow me");
            let pixelate = grown(follow, 4.0);
            let boxed = Rect {
                x0: (w * 0.45).round(),
                y0: (h * 0.45).round(),
                x1: (w * 0.45).round() + 120.0,
                y1: (h * 0.45).round() + 60.0,
            };
            let at = Point::new((w * 0.3).round(), (h * 0.8).round());
            let size = 20.0;
            let edit = EditDoc {
                annots: vec![
                    Annot::paged(
                        AnnotOp::Rect {
                            rect: boxed,
                            style: red,
                            angle: 0.0,
                        },
                        0,
                    ),
                    Annot::paged(
                        AnnotOp::Text {
                            at,
                            text: "HELLO".into(),
                            color: [0, 0, 0, 255],
                            size,
                        },
                        0,
                    ),
                    Annot::paged(
                        AnnotOp::Pixelate {
                            rect: pixelate,
                            block: 8.0,
                            angle: 0.0,
                        },
                        0,
                    ),
                ],
                ..EditDoc::default()
            };
            let marked = dir.join(format!("marked-{name}"));
            save(&source, &marked, &edit).unwrap_or_else(|e| panic!("{name}: {e}"));
            let (after, size_after, saved) = shown_page(&marked);
            assert_eq!(size_after, (w, h), "{name}: the page keeps its shape");

            // The box: its stroke straddles the rectangle by half its width.
            let stroke = changed(&before, &after, grown(boxed, 12.0), 40).expect("the box");
            let error = edge_error(stroke, grown(boxed, red.width / 2.0));
            assert!(error <= 2.0, "{name}: box {stroke:?} vs {boxed:?}");
            worst = worst.max(error);

            // The note: starts at `at`, sits on its baseline, reads upright.
            let window = Rect {
                x0: at.x - 12.0,
                y0: at.y - 12.0,
                x1: at.x + 120.0,
                y1: at.y + 40.0,
            };
            let ink = changed(&before, &after, window, 40).expect("the note");
            let baseline = at.y + size * ASCENT;
            let note_error = [
                (ink.x0 - at.x).abs(),
                (ink.y0 - at.y).abs(),
                (ink.y1 - baseline).abs(),
            ]
            .into_iter()
            .fold(0.0f32, f32::max);
            assert!(note_error <= 2.0, "{name}: note ink {ink:?} for {at:?}");
            assert!(
                ink.width() > 2.5 * ink.height(),
                "{name}: the note does not read upright: {ink:?}"
            );
            worst = worst.max(note_error);

            // The redaction: nothing dark is left under it, the words are gone
            // from the file, and the line outside it is still there.
            assert_eq!(dark_in(&after, pixelate), 0, "{name}: ink under the mosaic");
            assert!(
                saved.find("Follow").is_empty(),
                "{name}: the redacted words survive"
            );
            assert_eq!(
                saved.find("Page two").len(),
                1,
                "{name}: the words outside it went too"
            );
            let two = text_box(&layer, "Page two");
            assert!(
                dark_in(&after, two) > 20,
                "{name}: the line outside lost its ink"
            );
            poppler_cannot_read(&marked, &["Follow"]);

            // ── The page becoming a picture lands where the page was ───────
            // A region over the box's left side has a path under it, so the
            // page is rasterized; only the region may change.
            let over = Rect {
                x0: boxed.x0 - 10.0,
                y0: boxed.y0 - 10.0,
                x1: boxed.x0 + 30.0,
                y1: boxed.y1 + 10.0,
            };
            let flat = dir.join(format!("flat-{name}"));
            let again = EditDoc {
                annots: vec![Annot::paged(
                    AnnotOp::Pixelate {
                        rect: over,
                        block: 8.0,
                        angle: 0.0,
                    },
                    0,
                )],
                ..EditDoc::default()
            };
            save(&marked, &flat, &again).unwrap_or_else(|e| panic!("{name}: {e}"));
            let (flattened, _, _) = shown_page(&flat);
            let whole = Rect::from_size(w, h);
            // A picture of type is not the type: their edges are drawn a little
            // differently, so only a change a misplaced page would make counts.
            if let Some(moved) = changed(&after, &flattened, whole, 160) {
                let outside = Rect {
                    x0: moved.x0.min(over.x0),
                    y0: moved.y0.min(over.y0),
                    x1: moved.x1.max(over.x1),
                    y1: moved.y1.max(over.y1),
                };
                let spill = edge_error(outside, over);
                assert!(
                    spill <= 2.0,
                    "{name}: change {moved:?} outside the region {over:?}"
                );
            }
            // The crisp red stroke under the region is mosaic now; the one
            // outside it, and the note, are where they were.
            let red_in = |picture: &image::RgbaImage, r: Rect| {
                let px = |v: f32, max: u32| ((v * K).round().max(0.0) as u32).min(max);
                let (pw, ph) = (picture.width(), picture.height());
                (px(r.y0, ph)..px(r.y1, ph))
                    .flat_map(|y| (px(r.x0, pw)..px(r.x1, pw)).map(move |x| (x, y)))
                    .filter(|(x, y)| {
                        let p = picture.get_pixel(*x, *y).0;
                        p[0] > 150 && p[1] < 90
                    })
                    .count()
            };
            assert!(
                red_in(&after, over) > 50,
                "{name}: no stroke under the region"
            );
            assert_eq!(
                red_in(&flattened, over),
                0,
                "{name}: the stroke is not mosaic"
            );
            let right_side = Rect {
                x0: boxed.x1 - 4.0,
                y0: boxed.y0 - 4.0,
                x1: boxed.x1 + 4.0,
                y1: boxed.y1 + 4.0,
            };
            let kept_red = red_in(&flattened, right_side) as f32;
            assert!(
                kept_red > 0.7 * red_in(&after, right_side) as f32,
                "{name}: the stroke outside the region moved"
            );

            // ── A crop keeps what was framed ───────────────────────────────
            let crop = Rect {
                x0: (w * 0.1).round(),
                y0: (h * 0.1).round(),
                x1: (w * 0.75).round(),
                y1: (h * 0.85).round(),
            };
            let cropped = dir.join(format!("cropped-{name}"));
            let framed = EditDoc {
                crop: Some(crop),
                ..EditDoc::default()
            };
            save(&source, &cropped, &framed).unwrap_or_else(|e| panic!("{name}: {e}"));
            let (kept, (cw, ch), _) = shown_page(&cropped);
            assert!(
                (cw - crop.width()).abs() < 0.5 && (ch - crop.height()).abs() < 0.5,
                "{name}: cropped to {cw}x{ch}, framed {crop:?}"
            );
            let (ox, oy) = ((crop.x0 * K) as u32, (crop.y0 * K) as u32);
            let mut diff = 0u64;
            for y in 0..kept.height().min(before.height() - oy) {
                for x in 0..kept.width().min(before.width() - ox) {
                    let (p, q) = (kept.get_pixel(x, y).0, before.get_pixel(x + ox, y + oy).0);
                    diff += (0..3).map(|i| p[i].abs_diff(q[i]) as u64).sum::<u64>();
                }
            }
            let mean = diff as f64 / (kept.width() as f64 * kept.height() as f64 * 3.0);
            assert!(mean < 2.0, "{name}: the crop shows another region ({mean})");

            // A mark on the cropped page, whose box no longer starts at the
            // origin, lands where it was drawn too.
            let small = Rect {
                x0: 40.0,
                y0: 30.0,
                x1: 140.0,
                y1: 90.0,
            };
            let on_crop = dir.join(format!("on-crop-{name}"));
            let mark = EditDoc {
                annots: vec![Annot::paged(
                    AnnotOp::Rect {
                        rect: small,
                        style: red,
                        angle: 0.0,
                    },
                    0,
                )],
                ..EditDoc::default()
            };
            save(&cropped, &on_crop, &mark).unwrap_or_else(|e| panic!("{name}: {e}"));
            let (drawn, _, _) = shown_page(&on_crop);
            let stroke =
                changed(&kept, &drawn, grown(small, 12.0), 40).expect("the box on the crop");
            let error = edge_error(stroke, grown(small, red.width / 2.0));
            assert!(
                error <= 2.0,
                "{name}: box on the crop {stroke:?} vs {small:?}"
            );
            worst = worst.max(error);

            // ── A redaction that cannot be placed fails the save ───────────
            let off = dir.join(format!("off-{name}"));
            let nowhere = EditDoc {
                annots: vec![Annot::paged(
                    AnnotOp::Pixelate {
                        rect: Rect {
                            x0: w + 50.0,
                            y0: h + 50.0,
                            x1: w + 150.0,
                            y1: h + 100.0,
                        },
                        block: 8.0,
                        angle: 0.0,
                    },
                    0,
                )],
                ..EditDoc::default()
            };
            let err = save(&source, &off, &nowhere).expect_err("a region off the page");
            assert!(err.to_string().contains("off the page"), "{name}: {err}");
            assert!(!off.exists(), "{name}: a failed redaction wrote a file");
            // Hanging over the edge, the part on the page is redacted.
            let edge = dir.join(format!("edge-{name}"));
            let hanging = EditDoc {
                annots: vec![Annot::paged(
                    AnnotOp::Pixelate {
                        rect: Rect {
                            x0: -40.0,
                            ..pixelate
                        },
                        block: 8.0,
                        angle: 0.0,
                    },
                    0,
                )],
                ..EditDoc::default()
            };
            save(&source, &edge, &hanging).unwrap_or_else(|e| panic!("{name}: {e}"));
            let (_, _, edged) = shown_page(&edge);
            assert!(
                edged.find("Follow").is_empty(),
                "{name}: the edge region missed"
            );

            eprintln!("{name}: worst placement error {worst:.2} pt");
        }
    }

    /// A mark on a page the document does not have is not left out of a copy
    /// that is then called saved: the save fails and writes nothing.
    fn a_mark_with_no_page_fails_the_save(dir: &Path) {
        let source = fixture("n-doc-3p.pdf");
        let dest = dir.join("n-doc-3p-nopage.pdf");
        let doc = EditDoc {
            annots: vec![Annot::paged(
                AnnotOp::Arrow {
                    from: Point::new(100.0, 100.0),
                    to: Point::new(200.0, 200.0),
                    style: style(),
                },
                7,
            )],
            ..Default::default()
        };
        let err = save(&source, &dest, &doc).expect_err("a mark on page 8 of 3");
        assert!(err.to_string().contains("page 8"), "{err}");
        assert!(!dest.exists(), "a failed save wrote a file");
        let leftovers: Vec<_> = std::fs::read_dir(dir)
            .expect("list")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("nopage"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// **Word's shape of page**, and the one the object-list redaction cannot
    /// touch: every word on it lives inside a Form XObject, so the page's own
    /// object list holds exactly one object and no text at all. The page has to
    /// come out of the save as a picture, with *nothing* left to extract.
    fn a_page_written_inside_a_form_xobject_is_redacted(dir: &Path) {
        let source = fixture("r-xobject-1p.pdf");
        let dest = dir.join("r-xobject-1p-v1.pdf");
        // "SECRET SAUCE" is set at 28 pt on a baseline 742 pt up an 842 pt
        // page — y-down 100, so the capitals stand from about y-down 78.
        let doc = EditDoc {
            annots: vec![Annot::paged(
                AnnotOp::Pixelate {
                    rect: Rect {
                        x0: 60.0,
                        y0: 66.0,
                        x1: 340.0,
                        y1: 110.0,
                    },
                    block: 10.0,
                    angle: 0.0,
                },
                0,
            )],
            ..Default::default()
        };
        save(&source, &dest, &doc).expect("save the xobject page");

        let (types, text, picture) = page_shape(&dest);
        assert_eq!(
            types,
            vec![PdfPageObjectType::Image],
            "the page did not become one picture"
        );
        assert!(
            text.trim().is_empty(),
            "text survived inside the form xobject: {text:?}"
        );
        // A picture of the page is still the page: the line nobody redacted is
        // still ink on it, and the redacted heading is a mosaic rather than
        // paper.
        // The body line's baseline is 600 pt up the page — y-down 242.
        assert!(
            dark_pixels(&picture, 150, 128, 72.0, 230.0, 520.0, 246.0) > 50,
            "the body line is gone"
        );
        assert!(
            dark_pixels(&picture, 150, 230, 62.0, 68.0, 338.0, 108.0) > 50,
            "the mosaic left the heading's box blank"
        );
        poppler_cannot_read(&dest, &["SECRET", "SAUCE", "quick brown fox"]);
    }

    /// **A scan**, where the words are pixels: nothing to remove, everything to
    /// flatten. What must not survive is the *original* image object, which is
    /// what `pdfimages` would otherwise hand back whole.
    fn a_page_that_is_one_scan_is_redacted(dir: &Path) {
        let source = fixture("s-scan-1p.pdf");
        let dest = dir.join("s-scan-1p-v1.pdf");
        // The scan's black bar is at rows 30–60 of a 424-row picture stretched
        // over an 842 pt page: y-down 60–119, x 59–397.
        let doc = EditDoc {
            annots: vec![Annot::paged(
                AnnotOp::Pixelate {
                    rect: Rect {
                        x0: 50.0,
                        y0: 50.0,
                        x1: 410.0,
                        y1: 130.0,
                    },
                    block: 12.0,
                    angle: 0.0,
                },
                0,
            )],
            ..Default::default()
        };
        save(&source, &dest, &doc).expect("save the scan");

        let (types, _, picture) = page_shape(&dest);
        assert_eq!(
            types,
            vec![PdfPageObjectType::Image],
            "the scan's own image object is still on the page"
        );
        // The gray block nobody redacted is still there, and the bar that was
        // redacted is now blocks rather than the bar.
        assert!(
            dark_pixels(&picture, 150, 200, 90.0, 400.0, 500.0, 510.0) > 50,
            "the rest of the scan did not survive"
        );
        // `pdfimages` sees the page's images, and there must be exactly one —
        // the new full-page raster, not the 300 × 424 original.
        let Some(list) = poppler("pdfimages", &["-list"], &dest, &[]) else {
            return;
        };
        // The `smask` rows are the alpha channel pdfium writes beside every
        // image object it is handed (it takes them as BGRA whatever they were),
        // not pictures of their own.
        let sizes: Vec<String> = list
            .lines()
            .skip(2)
            .filter_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                (f.len() > 4 && f[2] == "image").then(|| format!("{}x{}", f[3], f[4]))
            })
            .collect();
        assert_eq!(
            sizes.len(),
            1,
            "poppler found more than the one picture: {list}"
        );
        assert_ne!(
            sizes[0], "300x424",
            "the original scan is still in the file"
        );
    }

    /// What a one-page saved file is made of: the type of every object on the
    /// page, whatever text pdfium can still find on it, and a 150 dpi picture
    /// of it.
    fn page_shape(path: &Path) -> (Vec<PdfPageObjectType>, String, image::RgbaImage) {
        let pdfium = crate::vector::pdf::pdfium().expect("pdfium");
        let _guard = crate::vector::pdf::lock();
        let document = pdfium
            .load_pdf_from_file(path, None)
            .expect("reopen the saved pdf");
        let page = document.pages().get(0).expect("page 1");
        let types: Vec<PdfPageObjectType> = (0..page.objects().len())
            .filter_map(|i| page.objects().get(i).ok())
            .map(|o| o.object_type())
            .collect();
        let text = page.text().map(|t| t.all()).unwrap_or_default();
        let frame = frame_of(&page);
        let (w, h) = page_pixels((frame.width, frame.height), 150);
        let config = PdfRenderConfig::new().set_target_size(w as i32, h as i32);
        let bitmap = page.render_with_config(&config).expect("render the page");
        let (bw, bh) = (bitmap.width() as u32, bitmap.height() as u32);
        let mut rgba = bitmap.as_rgba_bytes();
        rgba.resize((bw as usize) * (bh as usize) * 4, 255);
        let picture = image::RgbaImage::from_raw(bw, bh, rgba).expect("the page's pixels");
        (types, text, picture)
    }

    /// How many pixels darker than `below` a page-points rectangle of
    /// `picture` holds. The threshold is an argument because ink and a mosaic
    /// of ink are not the same color: a block of 10 pt type averaged over a
    /// 10 pt square is gray, and asking it to be black would be asking the
    /// mosaic not to work.
    fn dark_pixels(
        picture: &image::RgbaImage,
        dpi: u32,
        below: u8,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    ) -> usize {
        let k = dpi as f32 / 72.0;
        let px = |v: f32| (v * k).round().max(0.0) as u32;
        (px(y0)..px(y1).min(picture.height()))
            .flat_map(|y| (px(x0)..px(x1).min(picture.width())).map(move |x| (x, y)))
            .filter(|(x, y)| picture.get_pixel(*x, *y).0[0] < below)
            .count()
    }

    /// Run a poppler tool over a saved file, or say out loud that it is not
    /// installed — the existing pattern: a machine without poppler must not
    /// fail the suite, and must not quietly assert nothing either.
    fn poppler(tool: &str, args: &[&str], path: &Path, after: &[&str]) -> Option<String> {
        let out = std::process::Command::new(tool)
            .args(args)
            .arg(path)
            .args(after)
            .output();
        match out {
            Ok(out) if out.status.success() => {
                Some(String::from_utf8_lossy(&out.stdout).into_owned())
            }
            Ok(out) => {
                eprintln!("{tool}: {}", String::from_utf8_lossy(&out.stderr));
                None
            }
            Err(e) => {
                eprintln!("skipping the {tool} check: {e}");
                None
            }
        }
    }

    /// The second renderer's verdict on a redaction: none of `words` may be in
    /// what poppler can extract.
    fn poppler_cannot_read(path: &Path, words: &[&str]) {
        let Some(text) = poppler("pdftotext", &["-layout"], path, &["-"]) else {
            return;
        };
        for word in words {
            assert!(
                !text.contains(word),
                "poppler can still read {word:?} out of {}: {text:?}",
                path.display()
            );
        }
    }

    /// How many objects — and how many *image* objects — each page of `path`
    /// holds, read and dropped before anything else opens the file. Shared with
    /// `crate::form`'s round trip, which asks the same question about the same
    /// file for the other half of a save.
    pub(crate) fn page_object_counts(path: &Path) -> Result<Vec<(usize, usize)>> {
        let pdfium = crate::vector::pdf::pdfium()?;
        let _guard = crate::vector::pdf::lock();
        let document = pdfium
            .load_pdf_from_file(path, None)
            .map_err(|e| DocError::Decode(format!("pdf: {e}")))?;
        Ok((0..document.pages().len())
            .filter_map(|i| document.pages().get(i).ok())
            .map(|p| {
                let images = (0..p.objects().len())
                    .filter_map(|i| p.objects().get(i).ok())
                    .filter(|o| o.object_type() == PdfPageObjectType::Image)
                    .count();
                (p.objects().len(), images)
            })
            .collect())
    }

    /// The whole coordinate story, which is the one thing in this file that
    /// can be wrong in a way nobody notices until a file is opened somewhere
    /// else: the viewer's y runs **down** from the top of the page and
    /// pdfium's runs **up** from the bottom of its box.
    #[test]
    fn the_flip_happens_exactly_once_and_in_both_directions() {
        let frame = Frame::from_size(612.0, 792.0);
        // The top-left corner of the page is the origin of one system and the
        // top of the other.
        assert_eq!(frame.to_pdf(Point::new(0.0, 0.0)), (0.0, 792.0));
        assert_eq!(frame.to_pdf(Point::new(612.0, 792.0)), (612.0, 0.0));
        // A point an inch down from the top is an inch below the top edge.
        assert_eq!(frame.to_pdf(Point::new(72.0, 72.0)), (72.0, 720.0));
        // …and back again, exactly.
        for p in [
            Point::new(0.0, 0.0),
            Point::new(300.0, 400.0),
            Point::new(612.0, 792.0),
        ] {
            let (x, y) = frame.to_pdf(p);
            let back = frame.to_viewer(x, y);
            assert!(
                (back.x - p.x).abs() < 1e-4 && (back.y - p.y).abs() < 1e-4,
                "{back:?}"
            );
        }

        // A rectangle keeps its corners: the *top* of a y-down rect is the one
        // with the larger pdfium y, which is the whole trap.
        let r = frame.rect_to_pdf(Rect {
            x0: 100.0,
            y0: 50.0,
            x1: 200.0,
            y1: 150.0,
        });
        assert_eq!(r.left().value, 100.0);
        assert_eq!(r.right().value, 200.0);
        assert_eq!(r.top().value, 742.0);
        assert_eq!(r.bottom().value, 642.0);
        assert!(r.top().value > r.bottom().value);

        // A page whose box does not start at the origin — rare, and exactly
        // the case a hand-written flip gets wrong.
        let offset = Frame {
            left: 20.0,
            top: 800.0,
            width: 592.0,
            height: 780.0,
        };
        assert_eq!(offset.to_pdf(Point::new(0.0, 0.0)), (20.0, 800.0));
        assert_eq!(offset.to_pdf(Point::new(10.0, 10.0)), (30.0, 790.0));
    }

    /// A turned region is redacted and patched by the box it occupies, not by
    /// the rectangle it was drawn as — the text under a corner is text the
    /// region touches.
    #[test]
    fn a_turned_region_covers_its_own_bounding_box() {
        let r = Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 100.0,
        };
        assert_eq!(turned_bounds(r, 0.0), r);
        let turned = turned_bounds(r, std::f32::consts::FRAC_PI_4);
        assert!(turned.width() > 140.0, "{turned:?}");
        assert!((turned.width() - turned.height()).abs() < 1e-3);
        assert!((turned.center().x - 50.0).abs() < 1e-3);
    }

    /// The ellipse is a closed ring around the rectangle's center, and turning
    /// it turns the ring rather than moving it.
    #[test]
    fn an_ellipse_is_a_ring_about_its_own_center() {
        let r = Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 200.0,
            y1: 100.0,
        };
        let points = ellipse(r, 0.0);
        assert_eq!(points.len(), ELLIPSE_SEGMENTS);
        let b = crate::edit::bounds_of(&points);
        assert!(
            (b.x0 - 0.0).abs() < 0.5 && (b.x1 - 200.0).abs() < 0.5,
            "{b:?}"
        );
        assert!(
            (b.y0 - 0.0).abs() < 0.5 && (b.y1 - 100.0).abs() < 0.5,
            "{b:?}"
        );
        let turned = crate::edit::bounds_of(&ellipse(r, std::f32::consts::FRAC_PI_2));
        assert!((turned.center().x - b.center().x).abs() < 0.5);
        assert!(turned.height() > turned.width(), "{turned:?}");
    }
}
