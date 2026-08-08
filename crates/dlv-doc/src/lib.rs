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
//! undo stack; [`grade`] is the CPU port of the frame shader's colour maths;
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
//! M5 added [`trim`]: the interval arithmetic behind a video edit — kept
//! segments from a trim and a set of middle cuts, and the keyframe chooser a
//! stream-copy save snaps them to. Same rule as the rest of the crate: it is
//! pure, so the timeline strip and the exported file are one computation.

pub mod animated;
pub mod animsave;
pub mod classify;
pub mod edit;
pub mod form;
pub mod grade;
pub mod meta;
pub mod naming;
pub mod pdfsave;
pub mod save;
pub mod signature;
pub mod siblings;
pub mod still;
pub mod trim;
pub mod vector;
pub mod yazi_cache;

pub use animated::{decode_animation, AnimFrame, Animation};
pub use animsave::AnimFormat;
pub use classify::{classify, DocKind};
pub use edit::{AnnotOp, EditDoc, History, Style};
pub use grade::GradeParams;
pub use meta::Meta;
pub use signature::Signature;
pub use siblings::Siblings;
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
    /// Every writer in this crate is temp-then-rename, so a cancelled save has
    /// always left the destination exactly as it found it.
    #[error("cancelled")]
    Cancelled,
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, DocError>;
