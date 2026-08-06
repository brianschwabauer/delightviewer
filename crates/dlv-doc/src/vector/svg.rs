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
pub fn fonts() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        Arc::new(db)
    })
    .clone()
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
