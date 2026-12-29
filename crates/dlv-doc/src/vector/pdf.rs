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
//!    development build, so a checkout can be self-contained. Debug builds
//!    only.
//! 4. The system loader (`libpdfium.so` on the default search path), which is
//!    what the AUR `pdfium-binaries` package installs.
//!
//! If none of them load, PDFs fail with a message that says what to do rather
//! than what went wrong. Everything else in the viewer keeps working.
//!
//! ## Threading
//!
//! pdfium's bindings are a process-global singleton — pdfium-render enforces
//! that itself: a second `bind_to_library` on any thread fails with
//! `AlreadyInitialized`. The single [`Pdfium`] instance is therefore global
//! here too, created once and leaked, and handed to whichever thread asks.
//!
//! **pdfium itself is not thread-safe**, and pdfium-render's `thread_safe`
//! feature does less about that than its name suggests: it adds `Send` and
//! `Sync` to the handle types and serializes one internal cache, and nothing
//! else. Two threads inside the library at once — the vector worker
//! rasterizing a page while the save worker writes an edited copy
//! (`crate::pdfsave`) — segfaults, reproducibly.
//!
//! So the serialization is **ours**: [`lock`] is a process-global mutex that
//! every entry into pdfium in this crate takes for the whole of what it is
//! doing — opening a document, rendering a page, saving one, and closing one.
//! Two threads may hold documents; only one may be inside the library. What it
//! costs is that a page render waits for a save to finish, which is single
//! milliseconds and nobody can feel; what it buys is that the two workers
//! cannot crash the process.
//!
//! A [`PdfDoc`] is still un-`Send` and stays on the thread that opened it: the
//! mutex makes concurrent *calls* safe, not one handle used from two places.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use pdfium_render::prelude::{
    PdfDocument, PdfRenderConfig, Pdfium, PdfiumError, PdfiumInternalError,
};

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
    // A debug build only: a release binary must not load a library from
    // wherever the source tree it was built from happens to be.
    if cfg!(debug_assertions) {
        out.push(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join("libpdfium.so"),
        );
    }
    out
}

/// The process's one pdfium instance, created on first use and shared by every
/// thread that asks (see the module docs on why that is safe, and why it was
/// once per-thread).
///
/// `Box::leak` gives the `'static` lifetime every [`PdfDocument`] needs without
/// a self-referential struct; the leak is one instance for the life of the
/// process, which is what a singleton is.
pub(crate) fn pdfium() -> Result<&'static Pdfium> {
    static INSTANCE: OnceLock<&'static Pdfium> = OnceLock::new();
    if let Some(p) = INSTANCE.get() {
        return Ok(*p);
    }
    // **First use is serialized.** Two threads opening their first PDF at the
    // same moment would otherwise both walk the candidate list, and the one
    // that lost would be told `AlreadyInitialized` by every candidate on it —
    // and would then report "PDF support needs libpdfium" about a library that
    // had just loaded perfectly well on the other thread.
    //
    // A lock of its own rather than [`lock`], and the distinction matters: the
    // library lock is held across whole operations, and `crate::form` calls
    // this *inside* one of them. Binding is safe to serialize separately
    // because nothing can be inside pdfium before it is bound — every path into
    // the library in this crate comes through this function first.
    static BINDING: Mutex<()> = Mutex::new(());
    let _binding = BINDING.lock().unwrap_or_else(|e| e.into_inner());
    // The winner set it while this thread was waiting, and the winner's
    // instance is the process's instance.
    if let Some(p) = INSTANCE.get() {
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
    // Whoever gets here is the process's instance: the bind above happened
    // under `BINDING`, and every thread that took it after this one finds
    // `INSTANCE` already set and never reaches this line.
    let instance: &'static Pdfium = Box::leak(Box::new(Pdfium::new(bindings)));
    Ok(*INSTANCE.get_or_init(|| instance))
}

/// Exclusive access to the library, for the whole of one operation.
///
/// Every path in this crate that calls into pdfium holds this while it does —
/// see the module docs for why the crate's own `thread_safe` feature is not
/// enough. A poisoned mutex is recovered rather than propagated: the lock
/// guards a C library that has no state of *ours* to be left inconsistent, and
/// refusing to open a PDF for the rest of the session because one save panicked
/// would be the worse failure.
pub(crate) fn lock() -> MutexGuard<'static, ()> {
    static LIBRARY: Mutex<()> = Mutex::new(());
    LIBRARY.lock().unwrap_or_else(|e| e.into_inner())
}

/// An open PDF. Not `Send` — see the module docs.
pub struct PdfDoc {
    /// `Option` only so that [`Drop`] can close it **under the lock**: letting
    /// a document close on one thread while another is rendering is the same
    /// race every other call here is guarded against.
    document: Option<PdfDocument<'static>>,
    /// Page sizes in points, read once at open: the app needs them to lay a
    /// page out before it has any pixels, and pdfium charges for each lookup.
    sizes: Vec<(f32, f32)>,
    /// Whether this open needed the password: false for a file that opens
    /// without one, whatever was passed in.
    needs_password: bool,
}

impl PdfDoc {
    /// Open `path`, with `password` for an encrypted file. A missing or wrong
    /// password is [`DocError::Password`].
    pub fn open(path: &Path, password: Option<&str>) -> Result<PdfDoc> {
        let pdfium = pdfium()?;
        let _guard = lock();
        let (document, needs_password) = load(pdfium, path, password)?;
        let sizes = {
            let pages = document.pages();
            (0..pages.len())
                .filter_map(|i| pages.get(i).ok())
                .map(|p| (p.width().value, p.height().value))
                .collect()
        };
        Ok(PdfDoc {
            document: Some(document),
            sizes,
            needs_password,
        })
    }
}

/// Load `path`, using `password` only if the file will not open without it.
/// The flag says whether it was needed. The caller holds [`lock`].
///
/// A password with a NUL byte in it is a wrong password: pdfium takes a C
/// string, and its bindings would panic with the password's bytes in the
/// message.
pub(crate) fn load(
    pdfium: &'static Pdfium,
    path: &Path,
    password: Option<&str>,
) -> Result<(PdfDocument<'static>, bool)> {
    let refused = match pdfium.load_pdf_from_file(path, None) {
        Ok(document) => return Ok((document, false)),
        Err(e) => open_error(e),
    };
    let Some(password) = password.filter(|_| matches!(refused, DocError::Password)) else {
        return Err(refused);
    };
    if password.contains('\0') {
        return Err(DocError::Password);
    }
    let document = pdfium
        .load_pdf_from_file(path, Some(password))
        .map_err(open_error)?;
    Ok((document, true))
}

/// What a failed open says. A password problem has its own variant, so the app
/// can ask for one instead of showing a decode error.
pub(crate) fn open_error(e: PdfiumError) -> DocError {
    match e {
        PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError) => {
            DocError::Password
        }
        e => DocError::Decode(format!("pdf: {e}")),
    }
}

impl Drop for PdfDoc {
    fn drop(&mut self) {
        let _guard = lock();
        self.document.take();
    }
}

impl VectorDoc for PdfDoc {
    fn page_count(&self) -> usize {
        self.sizes.len()
    }

    fn page_size(&self, page: usize) -> Option<(f32, f32)> {
        self.sizes.get(page).copied()
    }

    fn needs_password(&self) -> bool {
        self.needs_password
    }

    /// The form's fields, read once per open and carried across on the
    /// [`crate::vector::VectorInfo`] (§6 M8).
    ///
    /// Read here rather than on demand because the form-fill environment
    /// belongs to *this* document on *this* thread, and because the answer
    /// cannot change while the file is open — a document's questions are its
    /// author's, and only a save rewrites them.
    fn fields(&self) -> Vec<crate::form::Field> {
        let _guard = lock();
        match &self.document {
            Some(document) => crate::form::read(document),
            None => Vec::new(),
        }
    }

    /// The document's links, read once at open beside the fields and carried
    /// on the same [`crate::vector::VectorInfo`] ([`crate::link`]).
    ///
    /// The walk is a second pass over the pages rather than a share of the
    /// first, and deliberately: a form is read only when there is an AcroForm
    /// to read, which most documents have not got, and folding the two
    /// together would make every document pay for the one that has both.
    fn links(&self) -> Vec<crate::link::Link> {
        let _guard = lock();
        match &self.document {
            Some(document) => crate::link::read(document),
            None => Vec::new(),
        }
    }

    /// The page's text layer ([`crate::text`]). A page that is not there, or
    /// has no text, gives an empty one.
    fn text(&self, page: usize) -> crate::text::TextLayer {
        let Ok(index) = i32::try_from(page) else {
            return crate::text::TextLayer::default();
        };
        let _guard = lock();
        let Some(document) = &self.document else {
            return crate::text::TextLayer::default();
        };
        match document.pages().get(index) {
            Ok(page) => crate::text::read(&page),
            Err(_) => crate::text::TextLayer::default(),
        }
    }

    fn render(&self, page: usize, width: u32, height: u32) -> Result<PageImage> {
        let index =
            i32::try_from(page).map_err(|_| DocError::Decode(format!("pdf: no page {page}")))?;
        let _guard = lock();
        let Some(document) = &self.document else {
            return Err(DocError::Decode("pdf: document is closed".into()));
        };
        let page = document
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
        //
        // In bands (`crate::par`): a page at density 4 is 16 megapixels, and
        // this is the purest per-pixel pass in the crate — each byte depends on
        // its own offset and nothing else, so splitting it cannot change a
        // result. The bands touch no pdfium state, so holding the library lock
        // across them is fine.
        crate::par::for_bands(&mut rgba, 4, (w as usize) * (h as usize), |_, band| {
            for px in band.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        });
        // Not per-pixel and not parallel: a short bitmap is padded out opaque.
        rgba.resize((w as usize) * (h as usize) * 4, 255);
        Ok(PageImage {
            width: w,
            height: h,
            rgba,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **One** PDF test in this module, for the reason `vector.rs` gives.
    /// The fixture is `zc-links-2p.pdf` encrypted by Ghostscript with the
    /// user password `delight`.
    #[test]
    fn a_locked_pdf_opens_only_with_its_password() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join("zs-locked-2p.pdf");
        if let Err(e) = pdfium() {
            eprintln!("skipping: {e}");
            return;
        }
        let missing = PdfDoc::open(&path, None)
            .err()
            .expect("opened without a password");
        assert!(matches!(missing, DocError::Password), "{missing:?}");
        let wrong = PdfDoc::open(&path, Some("guess"))
            .err()
            .expect("opened with a wrong one");
        assert!(matches!(wrong, DocError::Password), "{wrong:?}");
        // The message says what is wrong and never what was tried.
        assert_eq!(wrong.to_string(), "This PDF needs a password");
        assert!(!format!("{wrong:?}").contains("guess"));

        // A NUL byte cannot reach pdfium, whose bindings would panic with the
        // password in the message: it is a wrong password like any other.
        let nul = PdfDoc::open(&path, Some("deli\0ght"))
            .err()
            .expect("opened with a NUL in the password");
        assert!(matches!(nul, DocError::Password), "{nul:?}");
        assert!(!format!("{nul:?} {nul}").contains("deli"));
        let printed = crate::printpdf::write(
            &path,
            Some("deli\0ght"),
            &tempfile::tempdir()
                .expect("tempdir")
                .path()
                .join("print.pdf"),
            None,
            crate::printpdf::Raster {
                dpi: 72.0,
                gray: false,
            },
            &|| false,
        );
        assert!(matches!(printed, Err(DocError::Password)), "{printed:?}");

        // Whether the password was needed comes from the open: a file that
        // opens without one is not protected, whatever was passed.
        let plain = PdfDoc::open(&path.with_file_name("zc-links-2p.pdf"), Some("delight"))
            .expect("a plain file with a password");
        assert!(!plain.needs_password());
        drop(plain);
        let doc = PdfDoc::open(&path, Some("delight")).expect("the right password");
        assert!(doc.needs_password());
        assert!(crate::vector::info(&doc, crate::DocKind::Pdf).protected);
        assert_eq!(doc.page_count(), 2);
        let first = doc.text(0);
        assert!(first.text(0..first.len()).contains("Follow me"));
        assert_eq!(doc.text(1).find("here you are").len(), 1);
        assert!(!doc.links().is_empty(), "links survive the encryption");
        assert!(doc.render(0, 100, 130).is_ok());

        // A page saved as a picture opens the file with the same password;
        // without it, or with a wrong one, the export says only that one is
        // needed and writes nothing.
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("page.png");
        let export = |password: Option<&str>| {
            crate::pdfsave::export_pages(
                &path,
                password,
                &crate::edit::EditDoc::default(),
                &[0],
                72,
                crate::save::Format::Png,
                std::slice::from_ref(&dest),
                &mut |_| true,
            )
        };
        let refused = export(None).expect_err("exported without a password");
        assert!(matches!(refused, DocError::Password), "{refused:?}");
        let refused = export(Some("deli\0ght")).expect_err("exported with a NUL");
        assert!(matches!(refused, DocError::Password), "{refused:?}");
        let refused = export(Some("guess")).expect_err("exported with a wrong one");
        assert_eq!(refused.to_string(), "This PDF needs a password");
        assert!(!format!("{refused:?}").contains("guess"));
        assert!(!dest.exists(), "a refused export wrote a file");
        export(Some("delight")).expect("export with the right password");
        let saved = image::open(&dest).expect("open the page").to_rgba8();
        // It is the page: the same pixels the viewer draws at that size.
        let shown = doc
            .render(0, saved.width(), saved.height())
            .expect("render the page");
        assert_eq!((shown.width, shown.height), saved.dimensions());
        let diff: u64 = saved
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(shown.rgba.as_chunks::<4>().0)
            .map(|(a, b)| (0..3).map(|i| a[i].abs_diff(b[i]) as u64).sum::<u64>())
            .sum();
        let mean = diff as f64 / (saved.width() as f64 * saved.height() as f64 * 3.0);
        assert!(
            mean < 2.0,
            "the exported page differs from the render: {mean}"
        );
        let ink = saved.pixels().filter(|p| p.0[0] < 100).count();
        assert!(ink > 50, "the exported page has no text on it");
    }
}
