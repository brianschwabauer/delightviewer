//! PDF pages, via pdfium (§2.4).
//!
//! ## Where `libpdfium.so` comes from
//!
//! pdfium-render is taken **without** its `static` feature, so nothing is
//! linked at build time and the viewer builds on a machine that has never heard
//! of pdfium. The library is found at *runtime*, in this order:
//!
//! 1. `$DLV_PDFIUM_LIB` — an explicit path, for testing and for packagers.
//! 2. `~/.local/lib/delightviewer/libpdfium.so` — where the README tells you to
//!    put the prebuilt library from bblanchon/pdfium-binaries.
//! 3. `$CARGO_MANIFEST_DIR/../../target/libpdfium.so` — a copy next to a
//!    development build, so a checkout can be self-contained.
//! 4. The system loader (`libpdfium.so` on the default search path), which is
//!    what the AUR `pdfium-binaries` package installs.
//!
//! If none of them load, PDFs fail with a message that says what to do rather
//! than what went wrong. Everything else in the viewer keeps working.
//!
//! ## Threading
//!
//! pdfium's bindings are a process-global singleton (pdfium-render enforces
//! this itself), and its handles are not thread-safe. The single [`Pdfium`]
//! instance is therefore created on — and leaked to — the first thread that
//! asks for one, and a [`PdfDoc`] must be opened and rendered on that same
//! thread. In the app that thread is the vector worker; in the tests it is
//! whichever thread the one PDF test runs on, which is why there is exactly
//! one.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};

use pdfium_render::prelude::{PdfDocument, PdfRenderConfig, Pdfium};

use crate::vector::{PageImage, VectorDoc};
use crate::{DocError, Result};

/// What the user is told when the library is not there. §6 M3: a graceful
/// error, not a crash.
const MISSING: &str = "PDF support needs libpdfium — see README";

/// Candidate paths for the dynamic library, most specific first.
fn candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(explicit) = std::env::var_os("DLV_PDFIUM_LIB") {
        out.push(PathBuf::from(explicit));
    }
    if let Some(home) = std::env::var_os("HOME") {
        out.push(
            PathBuf::from(home)
                .join(".local/lib/delightviewer")
                .join("libpdfium.so"),
        );
    }
    out.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join("libpdfium.so"),
    );
    out
}

/// The process's one pdfium instance, created on first use.
///
/// `Box::leak` rather than a lazily-initialized global because `Pdfium` holds a
/// raw font-provider pointer and so is neither `Send` nor `Sync`; leaking it
/// gives the `'static` lifetime every [`PdfDocument`] needs without an unsafe
/// `impl` or a self-referential struct.
fn pdfium() -> Result<&'static Pdfium> {
    thread_local! {
        static INSTANCE: OnceCell<&'static Pdfium> = const { OnceCell::new() };
    }
    INSTANCE.with(|cell| {
        if let Some(p) = cell.get() {
            return Ok(*p);
        }
        let mut last = None;
        let bindings = candidates()
            .into_iter()
            .find_map(|path| match Pdfium::bind_to_library(&path) {
                Ok(b) => {
                    log::debug!("pdfium: loaded {}", path.display());
                    Some(b)
                }
                Err(e) => {
                    log::debug!("pdfium: {} — {e}", path.display());
                    last = Some(e);
                    None
                }
            })
            .or_else(|| match Pdfium::bind_to_system_library() {
                Ok(b) => {
                    log::debug!("pdfium: loaded from the system library path");
                    Some(b)
                }
                Err(e) => {
                    last = Some(e);
                    None
                }
            });
        let Some(bindings) = bindings else {
            log::warn!("pdfium: no usable libpdfium ({last:?})");
            return Err(DocError::Decode(MISSING.into()));
        };
        let instance: &'static Pdfium = Box::leak(Box::new(Pdfium::new(bindings)));
        let _ = cell.set(instance);
        Ok(instance)
    })
}

/// An open PDF. Not `Send` — see the module docs.
pub struct PdfDoc {
    document: PdfDocument<'static>,
    /// Page sizes in points, read once at open: the app needs them to lay a
    /// page out before it has any pixels, and pdfium charges for each lookup.
    sizes: Vec<(f32, f32)>,
}

impl PdfDoc {
    pub fn open(path: &Path) -> Result<PdfDoc> {
        let pdfium = pdfium()?;
        let document = pdfium
            .load_pdf_from_file(path, None)
            .map_err(|e| DocError::Decode(format!("pdf: {e}")))?;
        let sizes = {
            let pages = document.pages();
            (0..pages.len())
                .filter_map(|i| pages.get(i).ok())
                .map(|p| (p.width().value, p.height().value))
                .collect()
        };
        Ok(PdfDoc { document, sizes })
    }
}

impl VectorDoc for PdfDoc {
    fn page_count(&self) -> usize {
        self.sizes.len()
    }

    fn page_size(&self, page: usize) -> Option<(f32, f32)> {
        self.sizes.get(page).copied()
    }

    fn render(&self, page: usize, width: u32, height: u32) -> Result<PageImage> {
        let index = i32::try_from(page)
            .map_err(|_| DocError::Decode(format!("pdf: no page {page}")))?;
        let page = self
            .document
            .pages()
            .get(index)
            .map_err(|e| DocError::Decode(format!("pdf: page {index}: {e}")))?;
        let width = width.max(1);
        let height = height.max(1);
        let config = PdfRenderConfig::new().set_target_size(width as i32, height as i32);
        let bitmap = page
            .render_with_config(&config)
            .map_err(|e| DocError::Decode(format!("pdf: render: {e}")))?;
        let (w, h) = (bitmap.width() as u32, bitmap.height() as u32);
        let mut rgba = bitmap.as_rgba_bytes();
        // pdfium's bitmaps have no alpha channel of their own unless one is
        // asked for; normalize to fully opaque either way, so the page composes
        // like any other opaque picture (§vector module docs).
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
        rgba.resize((w as usize) * (h as usize) * 4, 255);
        Ok(PageImage {
            width: w,
            height: h,
            rgba,
        })
    }
}
