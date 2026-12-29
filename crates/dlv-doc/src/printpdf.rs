//! What a PDF prints as: a new PDF whose every page is a picture of the
//! source's page, drawn by pdfium, the renderer the viewer shows it with.
//!
//! ## Why pictures
//!
//! A PDF handed to CUPS as it is gets read again by CUPS's own PDF code
//! (`pdftopdf`, in libcupsfilters) before the printer sees it, and that code
//! is not the viewer's. In November 2026 Arch's libcupsfilters builds read
//! pages through pdfio, which gives up on any content stream with two
//! filters (`[/ASCII85Decode /FlateDecode]`, what ReportLab writes by
//! default), and every such page came out of the printer blank, though it
//! showed perfectly well on screen. A page that is one picture and one line
//! placing it is the simplest thing a PDF can hold, and every reader there
//! is, that one included, gets it right. So what is printed is what was
//! seen, whatever the scheduler's PDF code can and cannot read.
//!
//! ## What a picture costs
//!
//! 600 dots an inch is the resolution of the laser printers this is for, so
//! the picture is as sharp as the paper can show. A gray letter page there
//! is 34 megapixels, which deflates to a few hundred kilobytes when it is
//! text on white; an eight-page packet is about two megabytes. A page much
//! larger than paper is drawn at fewer dots rather than more pixels
//! ([`MAX_PIXELS`]), so a poster cannot ask for gigabytes.
//!
//! Pages are drawn, squeezed and written one at a time, and only the pages
//! asked for: page 40 of a 400-page manual costs one page.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use pdfium_render::prelude::{PdfDocument, PdfRenderConfig};

use crate::vector::pdf::{lock, pdfium};
use crate::{DocError, Result};

/// The most pixels one page's picture may have: a letter page at 600 dots an
/// inch is 34 million, and this is twice that, so paper sizes up to tabloid
/// get the full resolution and only a poster gets fewer dots.
pub const MAX_PIXELS: f64 = 70_000_000.0;

/// How hard the pictures are squeezed: zlib's level 1. A page of text on
/// white is mostly runs of one byte, which the fastest level already takes
/// down to a few hundred kilobytes; the higher ones cost several times the
/// time for a few percent.
const DEFLATE_LEVEL: u8 = 1;

/// How the pages are drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Raster {
    /// Dots per inch.
    pub dpi: f32,
    /// Gray pictures rather than color: a third of the size, for a printer
    /// that has no color or a print asked to be grayscale.
    pub gray: bool,
}

/// The pixels a page of `width` × `height` points is drawn at, at `dpi`, held
/// under [`MAX_PIXELS`] by drawing a large page at fewer dots.
pub fn pixels_for(width: f32, height: f32, dpi: f32) -> (u32, u32) {
    let mut scale = f64::from(dpi.max(1.0)) / 72.0;
    let (w, h) = (f64::from(width.max(1.0)), f64::from(height.max(1.0)));
    let area = w * scale * h * scale;
    if area > MAX_PIXELS {
        scale *= (MAX_PIXELS / area).sqrt();
    }
    (
        ((w * scale).round() as u32).max(1),
        ((h * scale).round() as u32).max(1),
    )
}

/// Write `out`: the pages of `src` numbered in `pages` (zero-based, in the
/// order given; `None` for every page), each a picture drawn at `raster`, on
/// a page the size the source's is. The number of pages written comes back.
///
/// `password` opens an encrypted source. `canceled` is asked between pages; a
/// canceled write returns an error and leaves `out` half written for the
/// caller to remove, as it removes the finished one.
pub fn write(
    src: &Path,
    password: Option<&str>,
    out: &Path,
    pages: Option<&[usize]>,
    raster: Raster,
    canceled: &dyn Fn() -> bool,
) -> Result<usize> {
    let doc = Source::open(src, password)?;
    let wanted: Vec<usize> = match pages {
        Some(list) => list.to_vec(),
        None => (0..doc.count).collect(),
    };
    if let Some(missing) = wanted.iter().find(|page| **page >= doc.count) {
        return Err(DocError::Decode(format!(
            "pdf: no page {} in {} pages",
            missing + 1,
            doc.count
        )));
    }
    if wanted.is_empty() {
        return Err(DocError::Decode("pdf: no pages to print".into()));
    }
    let file = File::create(out).map_err(DocError::Io)?;
    let mut pdf = Writer::new(BufWriter::new(file)).map_err(DocError::Io)?;
    for page in &wanted {
        if canceled() {
            return Err(DocError::Decode("canceled".into()));
        }
        let drawn = doc.draw(*page, raster)?;
        pdf.page(&drawn, raster.gray).map_err(DocError::Io)?;
    }
    pdf.finish().map_err(DocError::Io)?;
    Ok(wanted.len())
}

/// The source, open in pdfium, closed under the library lock like every
/// other document in this crate ([`crate::vector::pdf`]).
struct Source {
    document: Option<PdfDocument<'static>>,
    count: usize,
}

impl Source {
    fn open(path: &Path, password: Option<&str>) -> Result<Source> {
        let pdfium = pdfium()?;
        let _guard = lock();
        let document = pdfium
            .load_pdf_from_file(path, password)
            .map_err(crate::vector::pdf::open_error)?;
        let count = usize::try_from(document.pages().len()).unwrap_or(0);
        Ok(Source {
            document: Some(document),
            count,
        })
    }

    /// One page: its size in points, its picture's in pixels, and the
    /// picture as gray or RGB bytes, row by row from the top.
    fn draw(&self, page: usize, raster: Raster) -> Result<Drawn> {
        let index = i32::try_from(page)
            .map_err(|_| DocError::Decode(format!("pdf: no page {}", page + 1)))?;
        let rgba = {
            let _guard = lock();
            let Some(document) = &self.document else {
                return Err(DocError::Decode("pdf: document is closed".into()));
            };
            let page = document
                .pages()
                .get(index)
                .map_err(|e| DocError::Decode(format!("pdf: page {}: {e}", index + 1)))?;
            let (width, height) = (page.width().value, page.height().value);
            let (w, h) = pixels_for(width, height, raster.dpi);
            // As for paper: the form's filled-in fields and the annotations
            // that are meant to print, and none of the ones that are not.
            let config = PdfRenderConfig::new()
                .set_fixed_size(w as i32, h as i32)
                .render_form_data(true)
                .render_annotations(true)
                .use_print_quality(true)
                .use_grayscale_rendering(raster.gray);
            let bitmap = page
                .render_with_config(&config)
                .map_err(|e| DocError::Decode(format!("pdf: render: {e}")))?;
            let (bw, bh) = (bitmap.width() as u32, bitmap.height() as u32);
            (width, height, bw, bh, bitmap.as_rgba_bytes())
        };
        let (width, height, w, h, mut bytes) = rgba;
        let (w, h) = (w.max(1), h.max(1));
        bytes.resize(w as usize * h as usize * 4, 255);
        let pixels = match raster.gray {
            // Rec. 601 luma, in integers.
            true => bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| {
                    ((u32::from(p[0]) * 299 + u32::from(p[1]) * 587 + u32::from(p[2]) * 114) / 1000)
                        as u8
                })
                .collect(),
            false => bytes
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2]])
                .collect(),
        };
        Ok(Drawn {
            width,
            height,
            w,
            h,
            pixels,
        })
    }
}

/// One page drawn: its size in points, and its picture's in pixels.
struct Drawn {
    width: f32,
    height: f32,
    w: u32,
    h: u32,
    pixels: Vec<u8>,
}

impl Drop for Source {
    fn drop(&mut self) {
        let _guard = lock();
        self.document.take();
    }
}

/// A PDF of picture pages, written as they come.
///
/// Object 1 is the catalog and 2 the page tree, written last, once every
/// page is known; each page is three objects after them: the page, its
/// picture and the line that places it.
struct Writer<W: Write> {
    out: W,
    /// Bytes written so far: where the next object starts.
    at: usize,
    /// Each object's offset, by number less one.
    offsets: Vec<usize>,
    /// The page objects' numbers.
    kids: Vec<usize>,
}

impl<W: Write> Writer<W> {
    fn new(out: W) -> std::io::Result<Writer<W>> {
        let mut writer = Writer {
            out,
            at: 0,
            offsets: vec![0, 0],
            kids: Vec::new(),
        };
        writer.put(b"%PDF-1.4\n")?;
        // Four bytes past ASCII, so a transfer that guesses at text leaves it be.
        writer.put(b"%\xe2\xe3\xcf\xd3\n")?;
        Ok(writer)
    }

    fn put(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.out.write_all(bytes)?;
        self.at += bytes.len();
        Ok(())
    }

    /// Start object `number`: its offset is where the writer is now.
    fn begin(&mut self, number: usize) -> std::io::Result<()> {
        if self.offsets.len() < number {
            self.offsets.resize(number, 0);
        }
        self.offsets[number - 1] = self.at;
        self.put(format!("{number} 0 obj\n").as_bytes())
    }

    /// One page, covered by its picture.
    fn page(&mut self, drawn: &Drawn, gray: bool) -> std::io::Result<()> {
        let Drawn {
            width,
            height,
            w,
            h,
            ref pixels,
        } = *drawn;
        let page = self.offsets.len() + 1;
        let (image, content) = (page + 1, page + 2);
        self.begin(page)?;
        self.put(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] \
                 /Resources << /XObject << /Im0 {image} 0 R >> /ProcSet [/PDF /ImageB /ImageC] >> \
                 /Contents {content} 0 R >>\nendobj\n",
                num(width),
                num(height)
            )
            .as_bytes(),
        )?;
        let squeezed = miniz_oxide::deflate::compress_to_vec_zlib(pixels, DEFLATE_LEVEL);
        self.begin(image)?;
        self.put(
            format!(
                "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} \
                 /ColorSpace /{} /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
                if gray { "DeviceGray" } else { "DeviceRGB" },
                squeezed.len()
            )
            .as_bytes(),
        )?;
        self.put(&squeezed)?;
        self.put(b"\nendstream\nendobj\n")?;
        let line = format!("q\n{} 0 0 {} 0 0 cm\n/Im0 Do\nQ\n", num(width), num(height));
        self.begin(content)?;
        self.put(
            format!(
                "<< /Length {} >>\nstream\n{line}endstream\nendobj\n",
                line.len()
            )
            .as_bytes(),
        )?;
        self.kids.push(page);
        Ok(())
    }

    /// The page tree, the catalog, and the table that says where every
    /// object starts.
    fn finish(mut self) -> std::io::Result<()> {
        let kids: Vec<String> = self.kids.iter().map(|n| format!("{n} 0 R")).collect();
        self.begin(2)?;
        self.put(
            format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>\nendobj\n",
                kids.join(" "),
                self.kids.len()
            )
            .as_bytes(),
        )?;
        self.begin(1)?;
        self.put(b"<< /Type /Catalog /Pages 2 0 R >>\nendobj\n")?;
        let xref = self.at;
        let count = self.offsets.len() + 1;
        self.put(format!("xref\n0 {count}\n").as_bytes())?;
        // Twenty bytes a line, the end of line included, as the table requires.
        self.put(b"0000000000 65535 f \n")?;
        for offset in self.offsets.clone() {
            self.put(format!("{offset:010} 00000 n \n").as_bytes())?;
        }
        self.put(
            format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
                .as_bytes(),
        )?;
        self.out.flush()
    }
}

/// A number as a PDF writes one: three places at most, no trailing zeros.
fn num(value: f32) -> String {
    let text = format!("{value:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    match text {
        "-0" | "" => "0".to_string(),
        text => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A letter page at 600 dots is drawn at 600 dots; a poster is held
    /// under the cap at its own proportions.
    #[test]
    fn a_page_gets_the_dots_asked_for_until_it_is_a_poster() {
        assert_eq!(pixels_for(612.0, 792.0, 600.0), (5100, 6600));
        assert_eq!(pixels_for(612.0, 792.0, 300.0), (2550, 3300));
        let (w, h) = pixels_for(2592.0, 3456.0, 600.0); // 36 × 48 in
        assert!((w as f64) * (h as f64) <= MAX_PIXELS * 1.001, "{w}×{h}");
        assert!(((w as f64 / h as f64) - 0.75).abs() < 0.001);
    }

    /// What the writer makes reads back: a header, every object where the
    /// table says it starts, and the pages in the page tree.
    #[test]
    fn the_written_pdf_says_where_everything_is() {
        let mut bytes = Vec::new();
        let mut pdf = Writer::new(&mut bytes).unwrap();
        let page = |width, height, w, h, pixels| Drawn {
            width,
            height,
            w,
            h,
            pixels,
        };
        pdf.page(&page(612.0, 792.0, 51, 66, vec![255u8; 51 * 66]), true)
            .unwrap();
        pdf.page(&page(792.0, 612.0, 66, 51, vec![0u8; 66 * 51 * 3]), false)
            .unwrap();
        pdf.finish().unwrap();
        assert!(bytes.starts_with(b"%PDF-1.4\n"));
        assert!(bytes.ends_with(b"%%EOF\n"));
        // Bytes throughout: the pictures are not text, and a lossy reading
        // of them would move every offset after them.
        let find = |needle: &[u8]| bytes.windows(needle.len()).rposition(|w| w == needle);
        let at = find(b"startxref\n").unwrap() + "startxref\n".len();
        let line_at = |from: usize| {
            let end = from + bytes[from..].iter().position(|b| *b == b'\n').unwrap();
            String::from_utf8(bytes[from..end].to_vec()).unwrap()
        };
        let xref: usize = line_at(at).parse().unwrap();
        assert!(bytes[xref..].starts_with(b"xref\n0 9\n"));
        let mut entry = xref + "xref\n0 9\n".len() + 20;
        for number in 1..=8 {
            let offset: usize = line_at(entry)[..10].parse().unwrap();
            let head = format!("{number} 0 obj");
            assert!(
                bytes[offset..].starts_with(head.as_bytes()),
                "object {number} is not at {offset}"
            );
            entry += 20;
        }
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("/Kids [3 0 R 6 0 R] /Count 2"));
        assert!(text.contains("/Width 51 /Height 66 /ColorSpace /DeviceGray"));
        assert!(text.contains("/Width 66 /Height 51 /ColorSpace /DeviceRGB"));
        assert!(text.contains("/MediaBox [0 0 792 612]"));
    }
}
