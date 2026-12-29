//! `dlv-doc` — delightviewer's document layer (§3).
//!
//! Everything the viewer knows about a *file* lives here: what kind of
//! document it is (§4.2), how to turn it into pixels, and where yazi may have
//! left a preview thumbnail we can show while the real decode runs (§4.1).
//!
//! The crate is deliberately windowless — no `wgpu`, `winit` or `egui` — so
//! every rule in it is unit-testable headless. The app layer owns all display
//! concerns, including *applying* the EXIF orientation this crate only reports.
//!
//! M0 implemented the still-image slice: classification, still decode, EXIF
//! orientation and the yazi cache lookup. M1 added the two things the
//! interaction core needs to know about a *directory* and a *file's
//! properties* — [`siblings`] and [`meta`]. M2 added [`animated`], the looping
//! decoder for gif/apng/animated-webp/avif-sequence. Video and audio are
//! classified here and played by the app's dv-playback controller — they never
//! decode in this crate. PDF and SVG land in M3.
//!
//! M4 added the *edit* half of the same idea. [`edit`] is what an edit **is**
//! — annotation ops, a crop and a grade, in source pixels, with a snapshot
//! undo stack; [`grade`] is the CPU port of the frame shader's color math;
//! [`save`] bakes the three of them into a file; [`naming`] picks the `-vN` it
//! goes to. All four are windowless and unit-tested headless, which is the
//! whole reason saves are baked here rather than read back off the GPU (§2.6).
//!
//! M7 added [`pdfsave`]: an [`edit::EditDoc`] written into a PDF's own pages —
//! paths, text and a redaction's mosaic as page content objects, a CropBox for
//! the crop — which is the one save in this crate that has no pixels of its own
//! to bake. Its annotations are in **page points**, y-down like everything else
//! the viewer draws, and `pdfsave::Frame` is the only place that meets
//! pdfium's y-up page space.
//!
//! M12 added [`svgsave`]: an [`edit::EditDoc`] spliced into an SVG's **own
//! text** as one `<g id="delightviewer-annotations">` before the closing tag,
//! with a crop as a rewritten `viewBox`. It is the only save in the crate that
//! writes *source* rather than pixels or objects, which is why it is a text
//! edit rather than a re-serialization: the file that comes out is the file
//! that went in, plus one group.
//!
//! M11 added [`model`]: the 3D-printing set — STL, OBJ, PLY and 3MF — parsed
//! into one indexed mesh in millimeters, with the stats the `i` bar reports
//! (dimensions, triangle count, watertight, volume, filament weight). Nothing
//! about it touches the GPU: the app draws the mesh, and every rule about what
//! a mesh *is* is unit-tested headless like the rest of the crate.
//!
//! M14 added [`gcode`] beside it: the sliced form of the same object, parsed
//! into the extrusions a printer will lay down and the layers they sit on.
//! [`model::Scene`] is the type the two meet in, because everything after the
//! parse — the camera, the offscreen render, edit mode, the export — treats a
//! toolpath exactly as it treats a mesh.
//!
//! M5 added [`trim`]: the interval arithmetic behind a video edit — kept
//! segments from a trim and a set of middle cuts, and the keyframe chooser a
//! stream-copy save snaps them to. Same rule as the rest of the crate: it is
//! pure, so the timeline strip and the exported file are one computation.

pub mod animated;
pub mod animsave;
pub mod batch;
pub mod classify;
#[cfg(test)]
mod corrupt;
pub mod cr2;
pub mod edit;
pub mod exifcarry;
pub mod form;
pub mod gcode;
pub mod grade;
pub mod kept;
pub mod link;
pub mod meta;
pub mod model;
pub mod naming;
pub(crate) mod par;
pub mod pdfsave;
pub mod printpdf;
pub mod raw;
pub mod rawdev;
pub mod save;
pub mod siblings;
pub mod signature;
pub mod still;
pub mod store;
pub mod svgsave;
pub mod trim;
pub mod vector;
pub mod yazi_cache;

pub use animated::{decode_animation, AnimFrame, Animation};
pub use animsave::AnimFormat;
pub use classify::{classify, DocKind};
pub use edit::{AnnotOp, EditDoc, History, Style};
pub use gcode::Toolpath;
pub use grade::GradeParams;
pub use meta::Meta;
pub use model::{Mesh, ModelFormat, Scene};
pub use siblings::Siblings;
pub use signature::Signature;
pub use still::{decode_still, Orientation, Still};
pub use trim::kept_segments;
pub use vector::{PageImage, VectorDoc, VectorInfo};

use thiserror::Error;

/// Errors surfaced by `dlv-doc`.
#[derive(Debug, Error)]
pub enum DocError {
    /// The file exists but is not something the viewer can open.
    #[error("unsupported file: {0}")]
    Unsupported(String),

    /// The document kind is recognized but its decoder is not implemented yet
    /// (M0 ships stills only — §6).
    #[error("{0} is not supported yet")]
    NotYetImplemented(&'static str),

    /// Understood, and deliberately not opened — a PostScript-era `.ai`, a
    /// camera RAW carrying no preview (§6 M10).
    ///
    /// Distinct from [`DocError::Unsupported`] because the two say different
    /// things: that one prints a path and means "no idea what this is", and
    /// this one carries a **sentence** and means "here is exactly what this is
    /// and why it stays shut". A refusal a person can act on is worth a
    /// variant.
    #[error("{0}")]
    Refused(String),

    /// The file claimed a still-image format but decoding it failed.
    #[error("decode failed: {0}")]
    Decode(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("image error: {0}")]
    Image(#[from] image::ImageError),

    #[error("media error: {0}")]
    Media(#[from] dv_media::MediaError),

    /// The caller asked for the save to stop, and it stopped. Not a failure:
    /// nothing went wrong, someone changed their mind — so the app reports it
    /// as its own kind of outcome rather than as an error toast.
    ///
    /// Every writer in this crate is temp-then-rename, so a canceled save has
    /// always left the destination exactly as it found it.
    #[error("canceled")]
    Canceled,
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, DocError>;

/// Read the regular file at `path` whole, refusing one over `cap` bytes
/// before any of it is read. `what` names the kind of file in the refusal.
///
/// The size is asked before the open, because opening a FIFO blocks; and the
/// read stops one byte past the cap, because a file can grow after the stat.
pub(crate) fn read_capped(path: &std::path::Path, cap: u64, what: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(DocError::Refused(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    if meta.len() > cap {
        return Err(too_large(path, what, cap));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    std::fs::File::open(path)?
        .take(cap + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(too_large(path, what, cap));
    }
    Ok(bytes)
}

/// The refusal for a file larger than delightviewer reads.
pub(crate) fn too_large(path: &std::path::Path, what: &str, cap: u64) -> DocError {
    DocError::Refused(format!(
        "{}: a {what} larger than {} MiB, more than delightviewer reads",
        path.display(),
        cap >> 20
    ))
}
