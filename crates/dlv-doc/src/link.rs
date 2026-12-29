//! Link annotations: the places a page points at, and where each one goes.
//!
//! A link is the other half of what [`crate::form`] reads. Both are rectangles
//! the document's author put on a page and both are answered by a click — but
//! a field holds a *value* the reader supplies, while a link holds an
//! *instruction* the author already wrote down. So nothing here is editable,
//! nothing here is saved, and a link never touches [`crate::edit::AnnotOp`]:
//! following one is reading the document, not marking it up.
//!
//! Two destinations are worth following and no others:
//!
//! - **A page of this same document** — a `/GoTo`, or the bare `/Dest` an older
//!   file spells it with. It is a page number, which is a thing the viewer
//!   already knows how to be shown.
//! - **A URI** — a web page or an address. It leaves the viewer entirely, so
//!   the *app* decides whether the desktop is allowed to see it
//!   (`dlv_app::fileops::openable_uri`, which lets three schemes through).
//!
//! Everything else is declined by name rather than by silence: `/GoToR` and
//! `/GoToE` point into another file, `/Launch` runs a program, and a viewer
//! that followed either would be a viewer a document could aim at the machine
//! it is being read on. [`Target`] has no variant for them, so there is
//! nowhere for one to arrive.
//!
//! **Only `/Link` annotations.** pdfium's own link enumeration is subtype-
//! blind in one direction and duplicating in the other — `FPDFLink_Enumerate`
//! answers "the next link at or after annotation *n*", so a page whose links
//! are interleaved with widgets hands the same link back several times. Walking
//! the annotations and taking the ones that *are* links is the same walk
//! [`crate::form::read`] already makes, it gives every link the page-stable
//! identity a field has, and it cannot report anything twice. A push button
//! wearing a URI action is not covered: its action lives on a widget, and
//! pdfium-render 0.9.3 has no safe door onto it.
//!
//! ## Threading
//!
//! Inside pdfium, so inside `vector::pdf::lock()` — and, like
//! [`crate::form::read`], this does **not** take the lock itself: its one
//! caller (`PdfDoc::links`) is already holding it, and the mutex is not
//! reentrant.

use std::borrow::Cow;

use pdfium_render::prelude::{PdfAction, PdfDocument, PdfPageAnnotationCommon};

use crate::edit::Rect;

/// Where following a link would take the reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A page of this document, zero-based — already checked against the
    /// document's own length by [`read`], so a link into thin air never
    /// reaches the app.
    Page(usize),
    /// Somewhere outside it, as the file spells it, except that a `mailto:`
    /// keeps only the query keys [`trim_mailto`] allows. **The scheme is not
    /// vetted here**: this crate reads documents and does not open programs,
    /// so the scheme is the app's question.
    Uri(String),
}

/// One link on one page: where it is, and what it does.
///
/// **Identity is `(page, index)`**, the same as [`crate::form::Field`]'s and
/// for the same reason — the position in the page's own `/Annots` array is
/// stable for as long as the file is, and there is nothing else about a link
/// that is unique. Two links to the same URL are two links.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub page: usize,
    /// The annotation's index in its page's annotation list.
    pub index: usize,
    /// The clickable box in **page points, y-down from the page's top-left** —
    /// the viewer's frame, not pdfium's. A link that arrived y-up would be the
    /// bug that only shows up on a link near the top of a page.
    pub rect: Rect,
    pub target: Target,
}

impl Link {
    /// The URI this link goes to, or `None` for one that stays in the
    /// document. What the app asks before it thinks about `xdg-open`.
    pub fn uri(&self) -> Option<&str> {
        match &self.target {
            Target::Uri(uri) => Some(uri),
            Target::Page(_) => None,
        }
    }

    /// Does following this link leave the document?
    pub fn is_external(&self) -> bool {
        self.uri().is_some()
    }
}

/// Every followable link in `document`, page by page and in file order.
///
/// A link the viewer could not act on is **dropped rather than reported**: a
/// `/Launch`, a jump into a file that is not open, a `/Dest` whose page cannot
/// be resolved, or a page number past the end of the document. The app's hit
/// test would otherwise have to know the difference between "a link" and "a
/// link that does nothing", and a rectangle that lights up under the pointer
/// and then declines to go anywhere is worse than no rectangle at all.
pub fn read(document: &PdfDocument) -> Vec<Link> {
    let mut out = Vec::new();
    let pages = document.pages();
    let count = pages.len();
    for page_index in 0..count {
        let Ok(page) = pages.get(page_index) else {
            continue;
        };
        let annots = page.annotations();
        let annot_count = annots.len();
        if annot_count == 0 {
            continue;
        }
        // Page points, y-down from the top-left of the box the viewer is
        // looking through — the frame every rectangle in this crate is in.
        let frame = crate::pdfsave::frame_of(&page);
        for index in 0..annot_count {
            let Ok(annot) = annots.get(index) else {
                continue;
            };
            let Some(link) = annot.as_link_annotation().and_then(|a| a.link().ok()) else {
                continue;
            };
            let target = match link.action() {
                Some(PdfAction::Uri(action)) => action
                    .uri()
                    .ok()
                    .filter(|uri| !uri.is_empty())
                    .map(|uri| Target::Uri(trim_mailto(&uri).into_owned())),
                // A jump inside this document, however the link spells it:
                // `FPDFLink_GetDest` reads a bare `/Dest` and a `/GoTo`'s
                // destination through the one door, so both arrive here.
                Some(PdfAction::LocalDestination(_)) | None => link
                    .destination()
                    .and_then(|dest| dest.page_index().ok())
                    .map(|page| Target::Page(page as usize)),
                // Another file, an embedded one, a program, or an action
                // pdfium could not name — see the module docs.
                Some(_) => None,
            };
            let Some(target) = target else { continue };
            // A page that is not in this document is not a page. It happens:
            // a `/Dest` left behind by a split, or one written against a
            // document that has since lost pages.
            if let Target::Page(to) = &target {
                if *to >= count as usize {
                    log::debug!("pdf link: page {to} is past the end of the document");
                    continue;
                }
            }
            let Ok(bounds) = annot.bounds() else { continue };
            let top_left = frame.to_viewer(bounds.left().value, bounds.top().value);
            let bottom_right = frame.to_viewer(bounds.right().value, bounds.bottom().value);
            out.push(Link {
                page: page_index as usize,
                index,
                rect: Rect {
                    x0: top_left.x.min(bottom_right.x),
                    y0: top_left.y.min(bottom_right.y),
                    x1: top_left.x.max(bottom_right.x),
                    y1: top_left.y.max(bottom_right.y),
                },
                target,
            });
        }
    }
    out
}

/// The query keys a `mailto:` link may hand to the mail client. Any other key
/// is dropped: `attach`, for one, asks some clients to attach a file from the
/// reader's disk.
const MAILTO_KEYS: [&str; 4] = ["subject", "body", "cc", "bcc"];

/// `uri` with a `mailto:`'s query cut down to [`MAILTO_KEYS`], compared
/// without regard to case. The address is kept as it is, and any other URI
/// comes back unchanged.
pub fn trim_mailto(uri: &str) -> Cow<'_, str> {
    let is_mailto = uri
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mailto:"));
    let Some((address, query)) = uri.split_once('?').filter(|_| is_mailto) else {
        return Cow::Borrowed(uri);
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or("");
            MAILTO_KEYS.iter().any(|k| key.eq_ignore_ascii_case(k))
        })
        .collect();
    if kept.is_empty() {
        Cow::Owned(address.to_string())
    } else {
        Cow::Owned(format!("{address}?{}", kept.join("&")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::VectorDoc;

    #[test]
    fn a_mailto_keeps_its_address_and_only_the_allowed_keys() {
        assert_eq!(
            trim_mailto("mailto:a@example.com?subject=Hi&attach=/etc/passwd&Body=x&CC=b@example.com&bcc=c@example.com&x=1"),
            "mailto:a@example.com?subject=Hi&Body=x&CC=b@example.com&bcc=c@example.com"
        );
        assert_eq!(
            trim_mailto("MAILTO:a@example.com?attach=%2Fhome%2Fme%2F.ssh%2Fid_ed25519"),
            "MAILTO:a@example.com"
        );
        // A key spelled with an escape is not one of the allowed keys.
        assert_eq!(
            trim_mailto("mailto:a@example.com?%61ttach=/etc/passwd&subject=Hi"),
            "mailto:a@example.com?subject=Hi"
        );
        assert_eq!(trim_mailto("mailto:a@example.com"), "mailto:a@example.com");
        assert_eq!(
            trim_mailto("https://example.com/?attach=x"),
            "https://example.com/?attach=x"
        );
        assert_eq!(trim_mailto("mail"), "mail");
        assert_eq!(trim_mailto("mailto:é?attach=1"), "mailto:é");
    }
    use std::path::PathBuf;

    /// **One** PDF test, for the reason `vector.rs` and `form.rs` each give
    /// once: pdfium is a single library behind a single lock, and a suite that
    /// walks into it from several places at once fails for reasons that have
    /// nothing to do with what it is testing.
    ///
    /// The fixture is a hand-written two-page file whose first page carries
    /// four links — a `https` URI, a `/Dest` at page two, a `file://` URI, and
    /// a `/Dest` pointing at an object that is not there — which is exactly
    /// the set that proves what is read, what is passed on unjudged, and what
    /// is dropped.
    #[test]
    fn a_page_reports_the_links_it_can_follow_and_drops_the_rest() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join("zc-links-2p.pdf");
        let doc = match crate::vector::pdf::PdfDoc::open(&path, None) {
            Ok(d) => d,
            Err(e) => {
                // A machine without libpdfium cannot run this; it must not be
                // a machine that fails the suite (§6 M3).
                eprintln!("skipping: {e}");
                return;
            }
        };
        let links = doc.links();
        // The dangling `/Dest` is gone: three of the four survive.
        assert_eq!(links.len(), 3, "{links:#?}");
        assert!(links.iter().all(|l| l.page == 0), "{links:#?}");
        // File order, and the annotation index is the identity.
        assert_eq!(
            links.iter().map(|l| l.index).collect::<Vec<_>>(),
            [0, 1, 2],
            "{links:#?}"
        );
        assert_eq!(
            links[0].target,
            Target::Uri("https://example.com/docs".into())
        );
        assert_eq!(links[1].target, Target::Page(1));
        // A scheme this viewer will not follow is still *read*: what the file
        // says is the document layer's business, and whether the desktop ever
        // sees it is the app's (`fileops::openable_uri`).
        assert_eq!(links[2].target, Target::Uri("file:///etc/passwd".into()));
        assert!(links[0].is_external() && !links[1].is_external());
        assert_eq!(links[1].uri(), None);

        // The boxes come back in the viewer's own frame — y-down from the top
        // of the page — so the first link, which the file puts near the *top*
        // at y 700..722 in pdfium's y-up points, is near the top here too.
        let first = links[0].rect;
        assert!(first.width() > 200.0 && first.height() > 15.0, "{first:?}");
        assert!(first.y0 < 100.0, "the first link landed y-up: {first:?}");
        // …and the second, 50 points below it on the page, is below it here.
        assert!(links[1].rect.y0 > first.y0, "{:?}", links[1].rect);
        assert!((first.x0 - 72.0).abs() < 0.5, "{first:?}");
    }
}
