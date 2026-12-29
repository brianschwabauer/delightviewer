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
//! the viewer draws, on the page as shown, and `pdfsave::Frame` with
//! `pdfsave::Shown` (its `/Rotate`) is the only place that meets pdfium's
//! y-up page space.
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
pub mod icc;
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
pub mod text;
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

    /// An encrypted PDF, opened without its password or with the wrong one.
    /// The message never carries the password that was tried.
    #[error("This PDF needs a password")]
    Password,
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

/// `text` with the userinfo taken out of every URL in it:
/// `rtsp://user:pass@host/x` becomes `rtsp://host/x`.
///
/// A live stream's path is its URL, and a camera's URL carries its password,
/// so anything that logs, shows or publishes a path or an error about one
/// passes it through here first. Only an `@` between `scheme://` and the end
/// of that URL's authority is userinfo; one in a file name, a later path
/// segment or an e-mail address is left alone.
pub fn without_userinfo(text: &str) -> std::borrow::Cow<'_, str> {
    // Where the authority ends: a path, a query, a fragment, or something
    // that cannot be in a URL written into a sentence.
    let ends =
        |c: char| matches!(c, '/' | '?' | '#' | '"' | '\'' | '<' | '>' | '`') || c.is_whitespace();
    let mut out = String::new();
    // The part of `text` already copied to `out`, or skipped.
    let mut done = 0;
    let mut from = 0;
    while let Some(found) = text[from..].find("://") {
        let at = from + found;
        let start = at + 3;
        from = start;
        // Some scheme has to come before it: letters, digits, `+`, `-`, `.`.
        let scheme = text[..at]
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .next()
            .unwrap_or("");
        if scheme.is_empty() {
            continue;
        }
        let authority = &text[start..];
        let authority = &authority[..authority.find(ends).unwrap_or(authority.len())];
        // The last `@`: a password with an unescaped `@` in it is still a
        // password.
        if let Some(userinfo) = authority.rfind('@') {
            out.push_str(&text[done..start]);
            done = start + userinfo + 1;
            from = done;
        }
    }
    if done == 0 {
        return std::borrow::Cow::Borrowed(text);
    }
    out.push_str(&text[done..]);
    std::borrow::Cow::Owned(out)
}

/// A path's file name as the viewer shows it. A stream's is taken from its
/// URL with the userinfo out, so one with no path shows its host rather than
/// `user:pass@host`.
pub fn shown_name(path: &std::path::Path) -> String {
    let cleaned;
    let path = match dv_media::is_stream_url(path) {
        true => {
            cleaned = std::path::PathBuf::from(without_userinfo(&path.to_string_lossy()).as_ref());
            cleaned.as_path()
        }
        false => path,
    };
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The refusal for a file larger than delightviewer reads.
pub(crate) fn too_large(path: &std::path::Path, what: &str, cap: u64) -> DocError {
    DocError::Refused(format!(
        "{}: a {what} larger than {} MiB, more than delightviewer reads",
        path.display(),
        cap >> 20
    ))
}

#[cfg(test)]
mod tests {
    use super::{shown_name, without_userinfo};
    use std::path::Path;

    #[test]
    fn a_stream_is_named_without_its_userinfo() {
        assert_eq!(
            shown_name(Path::new("rtsp://u:p@cam.local:554")),
            "cam.local:554"
        );
        assert_eq!(shown_name(Path::new("rtsp://u:p@cam/live")), "live");
        assert_eq!(shown_name(Path::new("/photos/me@work.png")), "me@work.png");
        assert_eq!(shown_name(Path::new("")), "");
    }

    #[test]
    fn userinfo_is_taken_out_of_every_url_and_nothing_else_is_touched() {
        // A URL without userinfo, and text with no URL, come back as they were.
        for plain in [
            "rtsp://camera.local:554/stream1",
            "open /home/b/photo.png: no such file",
            "",
        ] {
            assert!(matches!(
                without_userinfo(plain),
                std::borrow::Cow::Borrowed(_)
            ));
        }
        assert_eq!(
            without_userinfo("open rtsp://admin:hunter2@192.168.1.5:554/live: refused"),
            "open rtsp://192.168.1.5:554/live: refused"
        );
        assert_eq!(without_userinfo("rtsp://admin@cam/x"), "rtsp://cam/x");
        // No path: the authority runs to the end of the word.
        assert_eq!(
            without_userinfo("live reopen rtsps://u:p@cam.local: timed out"),
            "live reopen rtsps://cam.local: timed out"
        );
        // A password with an `@` in it is still all userinfo.
        assert_eq!(without_userinfo("rtsp://u:p@ss@cam/x"), "rtsp://cam/x");
        // Several URLs in one message.
        assert_eq!(
            without_userinfo("rtsp://a:b@one/x and http://c:d@two?q=1 and rtsp://three/y"),
            "rtsp://one/x and http://two?q=1 and rtsp://three/y"
        );
        // An `@` that is not userinfo stays.
        for kept in [
            "/home/b/me@work.png",
            "mail b@example.com about rtsp://cam/x",
            "https://example.com/users/@brian",
            "file:///tmp/a@b.png",
            "rtsp://cam/x?user=a@b",
            "see \"rtsp://cam\" or me@example.com",
        ] {
            assert_eq!(without_userinfo(kept), kept);
        }
    }

    #[test]
    fn odd_input_does_not_panic() {
        for odd in [
            "://",
            "://@",
            "a://@",
            "a://",
            "@://",
            "1a://u@h",
            "x:///@",
            "é://ü@ö/ä",
            "rtsp://ü:ö@ä",
            "rtsp://@",
            "://a@b://c@d",
            "a://b@c://d@e",
        ] {
            let _ = without_userinfo(odd);
        }
        assert_eq!(without_userinfo("1a://u@h"), "1a://h");
        assert_eq!(without_userinfo("://u@h"), "://u@h");
        assert_eq!(without_userinfo("rtsp://@cam/x"), "rtsp://cam/x");
        assert_eq!(without_userinfo("rtsp://ü:ö@ä/x"), "rtsp://ä/x");
    }
}
