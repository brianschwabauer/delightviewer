//! SVG pages, via resvg (§2.4).
//!
//! An SVG is a one-page vector document. The usvg tree is parsed **once** —
//! that is the expensive half — and every re-render at a new density is a
//! tiny-skia rasterization of the same tree at a different scale, which is
//! exactly the shape §4.4 wants.
//!
//! resvg is pinned to 0.48, the version delightvideo's `dv-graphic` pins (§2.4).
//! The feature set differs: dv-graphic renders raster images inside SVGs and
//! does not need text, the viewer needs text (an SVG without its labels is not
//! the file the user opened) and does not need raster embedding.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use resvg::tiny_skia;
use resvg::usvg;

use crate::vector::{PageImage, VectorDoc};
use crate::{DocError, Result};

/// The system font database, loaded once. `load_system_fonts` walks
/// `/usr/share/fonts`, which costs tens of milliseconds — once per process is
/// fine, once per SVG is not.
///
/// Public because `save.rs` renders text annotations through resvg too (§4.5's
/// bake), and a second font database in the same process would be a second
/// tens-of-milliseconds walk for the same answer.
///
/// The **vendored handwriting face** (§6 M9's signatures) is loaded into it
/// alongside the system's own, so a typed signature is set in a face that is in
/// the file rather than in a face this particular machine happened to have.
pub fn fonts() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        db.load_font_data(crate::signature::HAND_FONT.to_vec());
        Arc::new(db)
    })
    .clone()
}

/// The families a bold sans is looked for under, best first. fontdb does not
/// read fontconfig, so its own `sans-serif` alias points at names ("Arial")
/// that a Linux box does not have — asking for the fonts that are actually
/// installed is more reliable than asking for the generic.
const SANS: &[&str] = &[
    "Inter",
    "Cantarell",
    "Noto Sans",
    "DejaVu Sans",
    "Liberation Sans",
    "Roboto",
    "Ubuntu",
    "Open Sans",
    "Arial",
    "Helvetica",
];

/// A bold sans-serif face from the system, as font bytes and the index of the
/// face inside them (a `.ttc` holds several).
///
/// The text annotation is **bold** — a note on a screenshot is read against
/// whatever happens to be behind it, and a light weight loses that fight. The
/// bake gets its bold from resvg's `font-weight` (`save.rs`); the live preview
/// needs a real face to hand to egui, whose default fonts ship one weight.
///
/// Uses the same database as everything else here, so the cost is the walk
/// that has already happened — or, if it has not, the one it was going to.
pub fn bold_sans() -> Option<(Vec<u8>, u32)> {
    let db = fonts();
    db.with_face_data(bold_sans_id()?, |data, index| (data.to_vec(), index))
}

/// The family name of the face [`bold_sans`] found, for the `font-family` the
/// bake asks resvg for — so the file and the preview are the same typeface and
/// not merely both bold.
pub fn bold_sans_family() -> Option<String> {
    let db = fonts();
    let face = db.face(bold_sans_id()?)?;
    face.families.first().map(|(name, _)| name.clone())
}

fn bold_sans_id() -> Option<usvg::fontdb::ID> {
    let db = fonts();
    let bold = |id: usvg::fontdb::ID| {
        db.face(id)
            .is_some_and(|f| f.weight.0 >= 600 && f.style == usvg::fontdb::Style::Normal)
    };
    let id = SANS
        .iter()
        .filter_map(|name| {
            db.query(&usvg::fontdb::Query {
                families: &[usvg::fontdb::Family::Name(name)],
                weight: usvg::fontdb::Weight::BOLD,
                ..Default::default()
            })
        })
        // `query` answers with the *closest* face it has, which for a family
        // with no bold in it is the regular one. Only a genuinely bold answer
        // is an answer.
        .find(|id| bold(*id))
        // Nothing by name: any upright bold face in the database beats no
        // bold at all.
        .or_else(|| {
            db.faces()
                .find(|f| f.weight.0 >= 600 && f.style == usvg::fontdb::Style::Normal)
                .map(|f| f.id)
        });
    id
}

/// The largest drawing read, and the most an `.svgz` may inflate to.
const MAX_SVG: u64 = 256 << 20;

/// The largest image file a drawing may pull in from beside it.
const MAX_IMAGE: u64 = 64 << 20;

fn is_gzip(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1f, 0x8b])
}

/// Inflate one gzip member, at most [`MAX_SVG`] of it. The header is ten
/// fixed bytes and up to four optional fields; the body is raw deflate.
fn gunzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let bad = || DocError::Decode("svgz: not a gzip stream".into());
    let header = bytes.get(..10).ok_or_else(bad)?;
    if header[..3] != [0x1f, 0x8b, 8] {
        return Err(bad());
    }
    let flags = header[3];
    let mut at = 10usize;
    // FEXTRA: a length, then that many bytes.
    if flags & 0x04 != 0 {
        let len = bytes.get(at..at + 2).ok_or_else(bad)?;
        at += 2 + u16::from_le_bytes([len[0], len[1]]) as usize;
    }
    // FNAME and FCOMMENT: each a string ending in a zero byte.
    for flag in [0x08, 0x10] {
        if flags & flag != 0 {
            let end = bytes
                .get(at..)
                .and_then(|rest| rest.iter().position(|b| *b == 0))
                .ok_or_else(bad)?;
            at += end + 1;
        }
    }
    // FHCRC: two bytes of header checksum.
    if flags & 0x02 != 0 {
        at += 2;
    }
    let body = bytes.get(at..).ok_or_else(bad)?;
    miniz_oxide::inflate::decompress_to_vec_with_limit(body, MAX_SVG as usize).map_err(|e| {
        if e.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput {
            DocError::Refused(format!(
                "svgz: inflates past {} MiB, more than delightviewer reads",
                MAX_SVG >> 20
            ))
        } else {
            DocError::Decode("svgz: the compressed data is damaged".into())
        }
    })
}

/// What an `<image href>` may reach.
///
/// usvg's own resolver reads any path an SVG names: `/dev/zero` hangs the
/// worker, and any picture on the machine can be pulled in by an absolute or
/// a `../` path. This one keeps `data:` URLs and allows a file only when it
/// is a relative path that stays inside the drawing's own folder once
/// canonicalized, is a regular file, and is at most [`MAX_IMAGE`]. Anything
/// else is no image.
fn href_resolver(folder: Option<PathBuf>) -> usvg::ImageHrefResolver<'static> {
    usvg::ImageHrefResolver {
        resolve_data: Box::new(resolve_data),
        resolve_string: Box::new(move |href, options| {
            let kind = resolve_file(folder.as_deref()?, href, options);
            if kind.is_none() {
                log::debug!("svg: image '{href}' is not one a drawing may reach");
            }
            kind
        }),
    }
}

/// A `data:` URL's picture, by its declared type or, for `text/plain`, by its
/// first bytes — usvg's own rules, with the nested drawing's inflate capped.
fn resolve_data(
    mime: &str,
    data: Arc<Vec<u8>>,
    options: &usvg::Options,
) -> Option<usvg::ImageKind> {
    match mime {
        "image/jpg" | "image/jpeg" => Some(usvg::ImageKind::JPEG(data)),
        "image/png" => Some(usvg::ImageKind::PNG(data)),
        "image/gif" => Some(usvg::ImageKind::GIF(data)),
        "image/webp" => Some(usvg::ImageKind::WEBP(data)),
        "image/svg+xml" => nested_svg(&data, options),
        "text/plain" => raster(data.clone()).or_else(|| nested_svg(&data, options)),
        _ => None,
    }
}

/// A file beside the drawing, if it is one a drawing may reach.
fn resolve_file(folder: &Path, href: &str, options: &usvg::Options) -> Option<usvg::ImageKind> {
    let rel = Path::new(href);
    if rel.has_root() {
        return None;
    }
    let real = folder.join(rel).canonicalize().ok()?;
    if !real.starts_with(folder) {
        return None;
    }
    let meta = std::fs::metadata(&real).ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE {
        return None;
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    std::fs::File::open(&real)
        .ok()?
        .take(MAX_IMAGE + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAX_IMAGE {
        return None;
    }
    let ext = rel
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    if matches!(ext.as_deref(), Some("svg" | "svgz")) {
        return nested_svg(&data, options);
    }
    raster(Arc::new(data))
}

/// The raster an image's first bytes say it is.
fn raster(data: Arc<Vec<u8>>) -> Option<usvg::ImageKind> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(usvg::ImageKind::JPEG(data))
    } else if data.starts_with(b"\x89PNG") {
        Some(usvg::ImageKind::PNG(data))
    } else if data.starts_with(b"GIF8") {
        Some(usvg::ImageKind::GIF(data))
    } else if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        Some(usvg::ImageKind::WEBP(data))
    } else {
        None
    }
}

/// A drawing inside a drawing. usvg's nested parse ignores file hrefs on its
/// own; a compressed one is inflated here, and a second layer of gzip is
/// refused rather than handed to usvg's uncapped inflate.
fn nested_svg(data: &[u8], options: &usvg::Options) -> Option<usvg::ImageKind> {
    let inflated;
    let data = if is_gzip(data) {
        inflated = gunzip(data).ok()?;
        &inflated[..]
    } else {
        data
    };
    if is_gzip(data) {
        return None;
    }
    usvg::Tree::from_data_nested(data, options)
        .ok()
        .map(usvg::ImageKind::SVG)
}

/// usvg's parse, with a panic inside it turned into an error. It parses
/// whatever the file says, and some malformed `<image>`s still reach an
/// `unwrap` inside it (tiny-skia's `Size::to_non_zero_rect`).
fn parse_tree(text: &str, options: &usvg::Options) -> Result<usvg::Tree> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        usvg::Tree::from_str(text, options)
    }))
    .map_err(|_| DocError::Decode("svg: the parser crashed on this drawing".into()))?
    .map_err(|e| DocError::Decode(format!("svg: {e}")))
}

/// resvg's render, with a panic inside it caught. `false` when it panicked.
fn draw(
    tree: &usvg::Tree,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        resvg::render(tree, transform, pixmap)
    }))
    .is_ok()
}

/// A parsed SVG.
pub struct SvgDoc {
    tree: usvg::Tree,
    view_box: crate::edit::Rect,
}

impl SvgDoc {
    pub fn open(path: &Path) -> Result<SvgDoc> {
        let raw = crate::read_capped(path, MAX_SVG, "drawing")?;
        // An `.svgz` is inflated here, under a cap, rather than by usvg,
        // which would inflate it without one.
        let compressed = is_gzip(&raw);
        let data = if compressed { gunzip(&raw)? } else { raw };
        let text = std::str::from_utf8(&data)
            .map_err(|_| DocError::Decode("svg: the file is not UTF-8 text".into()))?;
        let folder = path
            .parent()
            .map(|p| {
                if p.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    p
                }
            })
            .and_then(|p| p.canonicalize().ok());
        let mut options = usvg::Options {
            resources_dir: path.parent().map(Path::to_path_buf),
            image_href_resolver: href_resolver(folder),
            ..Default::default()
        };
        options.fontdb = fonts();
        let tree = parse_tree(text, &options)?;
        // **The user space, read out of the source text** (§6 M12). usvg
        // resolves the viewBox away — its tree is in the *rendered* size's
        // coordinates — and an annotation has to be stored in the space the
        // author is writing in, which is the box. A compressed or unreadable
        // file falls back to the rendered size, which is what a file with no
        // box has anyway.
        let size = tree.size();
        let view_box = (!compressed)
            .then(|| crate::svgsave::root(text).ok())
            .flatten()
            .map(|root| root.view_box)
            .unwrap_or_else(|| crate::edit::Rect::from_size(size.width(), size.height()));
        Ok(SvgDoc { tree, view_box })
    }

    /// The same, from text the app composed rather than from a file (§6 M13).
    ///
    /// The specimen sheet is an SVG **nobody wrote to disk**: a font has no
    /// picture of its own, so one is made, and it is made in the one document
    /// language this crate already renders. It takes its font database as an
    /// argument for the same reason — the sheet must draw the face it is a
    /// specimen *of*, which is a private database of one file, not the shared
    /// system one every other drawing resolves against.
    pub fn from_text(text: &str, fonts: Arc<usvg::fontdb::Database>) -> Result<SvgDoc> {
        let options = usvg::Options {
            fontdb: fonts,
            ..Default::default()
        };
        let tree = parse_tree(text, &options)?;
        let size = tree.size();
        let view_box = crate::svgsave::root(text)
            .map(|root| root.view_box)
            .unwrap_or_else(|_| crate::edit::Rect::from_size(size.width(), size.height()));
        Ok(SvgDoc { tree, view_box })
    }

    /// The drawing's own coordinate space — its `viewBox`, or the box its
    /// width and height imply. Every annotation on an SVG is measured in it
    /// (§6 M12), which is what lets a mark go into the file with no transform.
    pub fn view_box(&self) -> crate::edit::Rect {
        self.view_box
    }

    /// Draw the tree into a pixmap under an arbitrary transform — what the
    /// Image-tab export needs, since a crop is a translation before the scale
    /// and [`VectorDoc::render`]'s fit knows only about whole pages.
    pub fn render_into(&self, pixmap: &mut tiny_skia::PixmapMut, transform: tiny_skia::Transform) {
        if !draw(&self.tree, transform, pixmap) {
            log::warn!("svg: the renderer crashed on this drawing");
        }
    }
}

impl VectorDoc for SvgDoc {
    fn page_count(&self) -> usize {
        1
    }

    fn page_size(&self, page: usize) -> Option<(f32, f32)> {
        if page != 0 {
            return None;
        }
        let size = self.tree.size();
        Some((size.width(), size.height()))
    }

    fn view_box(&self) -> Option<crate::edit::Rect> {
        Some(self.view_box)
    }

    fn render(&self, page: usize, width: u32, height: u32) -> Result<PageImage> {
        if page != 0 {
            return Err(DocError::Decode("svg: an SVG has one page".into()));
        }
        let (width, height) = (width.max(1), height.max(1));
        let mut pixmap = tiny_skia::Pixmap::new(width, height)
            .ok_or_else(|| DocError::Decode(format!("svg: cannot allocate {width}x{height}")))?;
        // **A drawing keeps its transparency** (§6 M12). A PDF page is paper
        // and is composited onto white; an SVG is very often an *icon*, whose
        // clear background is the whole point of it, and painting one onto
        // white would mean the viewer could never show what the file actually
        // is. What goes behind it is the app's to decide and to cycle with
        // `b` — never the document's, and never the exported file's.
        //
        // The buffer stays premultiplied, which is what the page texture path
        // (`rerender.rs` → `egui_wgpu`) wants; only the raster *export* has to
        // demultiply, and `svgsave::export_image` is the one place that does.
        let size = self.tree.size();
        let scale = (width as f32 / size.width()).min(height as f32 / size.height());
        let transform = tiny_skia::Transform::from_scale(scale, scale);
        if !draw(&self.tree, transform, &mut pixmap.as_mut()) {
            return Err(DocError::Decode(
                "svg: the renderer crashed on this drawing".into(),
            ));
        }
        Ok(PageImage {
            width,
            height,
            rgba: pixmap.take(),
        })
    }
}

#[cfg(test)]
mod href_tests {
    use super::*;

    /// How many pictures made it into the tree.
    fn images(group: &usvg::Group) -> usize {
        group
            .children()
            .iter()
            .map(|node| match node {
                usvg::Node::Image(_) => 1,
                usvg::Node::Group(g) => images(g),
                _ => 0,
            })
            .sum()
    }

    /// Parse a drawing as if it were opened from `folder`. No fonts: these
    /// drawings have no text, and loading the system's takes seconds.
    fn parse_in(folder: &Path, text: &str) -> usvg::Tree {
        let options = usvg::Options {
            image_href_resolver: href_resolver(folder.canonicalize().ok()),
            ..Default::default()
        };
        parse_tree(text, &options).expect("parse")
    }

    fn drawing(hrefs: &[&str]) -> String {
        let mut text =
            String::from("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"10\">\n");
        for (i, href) in hrefs.iter().enumerate() {
            text.push_str(&format!(
                "<image x=\"{}\" width=\"10\" height=\"10\" href=\"{href}\"/>\n",
                i * 10
            ));
        }
        text.push_str("</svg>\n");
        text
    }

    fn png() -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(2, 2)
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    }

    /// `/dev/zero` reads forever. Named outright or reached by `../`, it is
    /// no image, and the parse finishes.
    #[test]
    fn an_image_href_to_dev_zero_is_no_image() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let depth = folder.components().count();
            let climb = format!("{}dev/zero", "../".repeat(depth));
            let tree = parse_in(&folder, &drawing(&["/dev/zero", &climb]));
            let _ = tx.send(images(tree.root()));
        });
        let found = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the parse read /dev/zero");
        assert_eq!(found, 0);
    }

    /// A picture beside the drawing is drawn; one outside its folder is not,
    /// whether reached by `../` or by a link that points out.
    #[test]
    fn an_image_href_stays_inside_the_drawings_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("pics");
        std::fs::create_dir(&folder).expect("mkdir");
        std::fs::write(folder.join("pic.png"), png()).expect("write");
        std::fs::write(dir.path().join("outside.png"), png()).expect("write");
        std::os::unix::fs::symlink(dir.path().join("outside.png"), folder.join("link.png"))
            .expect("symlink");

        let inside = parse_in(&folder, &drawing(&["pic.png"]));
        assert_eq!(images(inside.root()), 1);
        let outside = parse_in(&folder, &drawing(&["../outside.png", "link.png"]));
        assert_eq!(images(outside.root()), 0);
        let absolute = folder.join("pic.png").display().to_string();
        let named = parse_in(&folder, &drawing(&[&absolute]));
        assert_eq!(images(named.root()), 0);
    }
}

#[cfg(test)]
mod bold_tests {
    /// Whatever this box has installed, the bold sans lookup either finds a
    /// real face or says so — never a half-answer the app would then hand to
    /// egui as a font.
    #[test]
    fn the_bold_sans_lookup_is_all_or_nothing() {
        match (super::bold_sans(), super::bold_sans_family()) {
            (Some((bytes, _)), Some(family)) => {
                println!("bold sans: {family} ({} bytes)", bytes.len());
                assert!(bytes.len() > 1000, "{family} is not a font");
                assert!(!family.is_empty());
            }
            (None, None) => println!("no fonts installed: text annotations stay light"),
            (a, b) => panic!("half an answer: {:?} / {b:?}", a.is_some()),
        }
    }
}
