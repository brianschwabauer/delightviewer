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

use std::path::Path;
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

/// A parsed SVG.
pub struct SvgDoc {
    tree: usvg::Tree,
}

impl SvgDoc {
    pub fn open(path: &Path) -> Result<SvgDoc> {
        let data = std::fs::read(path)?;
        let mut options = usvg::Options {
            resources_dir: path.parent().map(Path::to_path_buf),
            ..Default::default()
        };
        options.fontdb = fonts();
        let tree = usvg::Tree::from_data(&data, &options)
            .map_err(|e| DocError::Decode(format!("svg: {e}")))?;
        Ok(SvgDoc { tree })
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

    fn render(&self, page: usize, width: u32, height: u32) -> Result<PageImage> {
        if page != 0 {
            return Err(DocError::Decode("svg: an SVG has one page".into()));
        }
        let (width, height) = (width.max(1), height.max(1));
        let mut pixmap = tiny_skia::Pixmap::new(width, height)
            .ok_or_else(|| DocError::Decode(format!("svg: cannot allocate {width}x{height}")))?;
        // A page is opaque (see the `vector` module docs): white first, art on
        // top. This also means the buffer needs no un-premultiplying, because
        // every pixel ends up with alpha 255 and premultiplied == straight.
        pixmap.fill(tiny_skia::Color::WHITE);
        let size = self.tree.size();
        let scale = (width as f32 / size.width()).min(height as f32 / size.height());
        resvg::render(
            &self.tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        Ok(PageImage {
            width,
            height,
            rgba: pixmap.take(),
        })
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
