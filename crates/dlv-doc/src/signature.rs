//! Adopted signatures (§6 M9): what a signature *is*, where it is kept, and
//! how it becomes ink.
//!
//! **An electronic signature, not a cryptographic one.** §6's Future ideas
//! carries PAdES/PKCS#7 signing and this is deliberately not it: what is
//! adopted here is a *picture of a name*, the thing a pen leaves on paper and
//! the thing every scanned contract in the world already carries. It proves
//! nothing about who held the pen, which is exactly as much as a wet signature
//! proves, and it is what a person means when they say they want to sign a PDF.
//!
//! **Two ways to make one, one thing to store.** A signature is either
//! **drawn** — the strokes themselves, resampled and normalized into a unit box
//! — or **typed**, a name and the tag of the face it is set in. Storing the
//! strokes rather than a raster is what makes a drawn one scale-free: it is
//! re-stroked at whatever size it is placed at, so it is as crisp on a 600 dpi
//! page raster as it is in the preview, and a `Signature` is a few hundred
//! bytes rather than a bitmap.
//!
//! **The face is vendored.** Caveat, under the SIL Open Font License 1.1, from
//! Google Fonts' own repository (`github.com/google/fonts`, `ofl/caveat`) — the
//! variable `.ttf` and its `OFL.txt` live beside this crate in
//! `assets/fonts/caveat/`. It sits in `dlv-doc` rather than in `dlv-app`
//! because the *bake* is what genuinely needs it: a typed signature has to be
//! drawn into a photograph, a gif, a video frame and a PDF page, and all four
//! of those happen here. The app registers these same bytes with egui for the
//! modal's preview, so there is one copy of the file and one copy in the
//! binary.
//!
//! **The file format is a text file, on purpose.** A signature is small,
//! personal and long-lived: it wants to be readable, greppable and repairable
//! with an editor five years from now, and none of that survives a binary blob
//! or a serde dependency. One `key value` per line, `s` lines for strokes.

use std::path::{Path, PathBuf};

use resvg::tiny_skia;

use crate::edit::{Point, Rect};
use crate::{DocError, Result};

/// The handwriting face, vendored under the OFL — see the module docs.
pub const HAND_FONT: &[u8] = include_bytes!("../assets/fonts/caveat/Caveat.ttf");

/// The family name inside those bytes, which is what the SVG the bake builds
/// asks for and what the app registers with egui.
pub const HAND_FAMILY: &str = "Caveat";

/// The tag a typed signature stores instead of the family name. A tag is the
/// viewer's own word for a face and survives the face being replaced; a family
/// name is the font's, and a file written today has to keep meaning something
/// if the vendored font is ever swapped.
pub const HAND_TAG: &str = "caveat";

/// The file extension, and the magic first word of one.
pub const EXT: &str = "dlvsig";
const MAGIC: &str = "delightviewer-signature";
const VERSION: u32 = 1;

/// Two normalized points closer together than this are one point. A 60 Hz drag
/// across a 500 px canvas puts down five hundred samples for a stroke that
/// needs eighty; at 1/250th of the box a resampled stroke is still smooth at
/// any size the viewer can draw it.
const MIN_STEP: f32 = 0.004;

/// How thick the nib is, as a fraction of the placed signature's diagonal.
///
/// **Not a stroke preset.** Every other op stores the width it was drawn with,
/// because the width is a choice. A signature's is not: a signature placed
/// twice as large is the same signature written larger, pen and all, so the
/// width has to follow the box rather than be remembered beside it. That is
/// also what makes one adopted signature look like itself at every size.
const NIB: f32 = 0.014;
const NIB_MIN: f32 = 0.6;

/// The ink a signature is made of.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Ink {
    /// Strokes in a **unit box**: x and y both 0…1, the bounding box of the
    /// drawing mapped exactly onto it. Scale-free by construction.
    Drawn(Vec<Vec<Point>>),
    /// A name, set in the face `font` names ([`HAND_TAG`]).
    Typed { text: String, font: String },
}

impl Ink {
    pub fn is_empty(&self) -> bool {
        match self {
            Ink::Drawn(strokes) => !strokes.iter().any(|s| s.len() >= 2),
            Ink::Typed { text, .. } => text.trim().is_empty(),
        }
    }

    /// The strokes of a drawn signature, placed inside `rect` and turned by
    /// `angle` about its center. Empty for a typed one, which is drawn by a
    /// text engine rather than by a pen.
    pub fn strokes_in(&self, rect: Rect, angle: f32) -> Vec<Vec<Point>> {
        let Ink::Drawn(strokes) = self else {
            return Vec::new();
        };
        let pivot = rect.center();
        strokes
            .iter()
            .filter(|s| s.len() >= 2)
            .map(|stroke| {
                stroke
                    .iter()
                    .map(|p| {
                        let placed =
                            Point::new(rect.x0 + p.x * rect.width(), rect.y0 + p.y * rect.height());
                        crate::edit::rotate_about(placed, pivot, angle)
                    })
                    .collect()
            })
            .collect()
    }
}

/// One adopted signature.
#[derive(Debug, Clone, PartialEq)]
pub struct Signature {
    /// What it is called in the dropdown. The typed name for a typed one, and
    /// the date for a drawn one — a squiggle has no name of its own.
    pub label: String,
    pub ink: Ink,
    /// The ink's own width ÷ height, so a placement can keep it. A signature
    /// squashed to whatever box the pointer dragged out is not a signature.
    pub aspect: f32,
    /// Where it was loaded from, once it has been adopted.
    pub path: Option<PathBuf>,
}

impl Signature {
    /// A drawn signature from raw canvas points, in any units: the bounding box
    /// is mapped onto the unit box and the strokes are resampled.
    ///
    /// `None` when there is nothing there — a stray click is not a signature.
    pub fn drawn(label: &str, strokes: &[Vec<Point>]) -> Option<Signature> {
        let all: Vec<Point> = strokes.iter().flatten().copied().collect();
        if all.len() < 2 {
            return None;
        }
        let bounds = crate::edit::bounds_of(&all);
        // A single horizontal line has no height at all, and dividing by it
        // would put the whole signature at infinity. One unit either way is the
        // smallest box that still normalizes.
        let w = bounds.width().max(1e-3);
        let h = bounds.height().max(1e-3);
        let normalized: Vec<Vec<Point>> = strokes
            .iter()
            .map(|stroke| {
                resample(
                    &stroke
                        .iter()
                        .map(|p| Point::new((p.x - bounds.x0) / w, (p.y - bounds.y0) / h))
                        .collect::<Vec<_>>(),
                )
            })
            .filter(|s| s.len() >= 2)
            .collect();
        if normalized.is_empty() {
            return None;
        }
        Some(Signature {
            label: label.trim().to_string(),
            ink: Ink::Drawn(normalized),
            aspect: (w / h).clamp(0.05, 40.0),
            path: None,
        })
    }

    /// A typed signature, measured in the face it is set in so that its
    /// placement keeps its proportions.
    pub fn typed(text: &str) -> Option<Signature> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        Some(Signature {
            label: text.to_string(),
            ink: Ink::Typed {
                text: text.to_string(),
                font: HAND_TAG.to_string(),
            },
            aspect: typed_aspect(text).unwrap_or(4.0),
            path: None,
        })
    }

    pub fn is_drawn(&self) -> bool {
        matches!(self.ink, Ink::Drawn(_))
    }

    /// The rectangle this signature occupies if it is `height` tall, with its
    /// top-left at `at` — what a click (rather than a drag) places.
    pub fn rect_at(&self, at: Point, height: f32) -> Rect {
        let h = height.max(1.0);
        Rect {
            x0: at.x,
            y0: at.y,
            x1: at.x + h * self.aspect,
            y1: at.y + h,
        }
    }

    /// The largest rectangle of this signature's own shape that fits inside
    /// `box_`, anchored at its top-left — what a **drag** places, so the
    /// pointer says how big and the signature says what shape.
    pub fn fit_into(&self, box_: Rect) -> Rect {
        let (w, h) = (box_.width().max(1.0), box_.height().max(1.0));
        let (fw, fh) = if w / h > self.aspect {
            (h * self.aspect, h)
        } else {
            (w, w / self.aspect.max(1e-3))
        };
        Rect {
            x0: box_.x0,
            y0: box_.y0,
            x1: box_.x0 + fw,
            y1: box_.y0 + fh,
        }
    }

    // ── The file ───────────────────────────────────────────────────────────

    /// The stored form — one `key value` per line, strokes as `s` lines.
    pub fn to_text(&self) -> String {
        let mut out = format!("{MAGIC} {VERSION}\n");
        out.push_str(&format!("label {}\n", one_line(&self.label)));
        out.push_str(&format!("aspect {:.4}\n", self.aspect));
        match &self.ink {
            Ink::Drawn(strokes) => {
                out.push_str("kind drawn\n");
                for stroke in strokes {
                    out.push('s');
                    for p in stroke {
                        out.push_str(&format!(" {:.4},{:.4}", p.x, p.y));
                    }
                    out.push('\n');
                }
            }
            Ink::Typed { text, font } => {
                out.push_str("kind typed\n");
                out.push_str(&format!("font {}\n", one_line(font)));
                out.push_str(&format!("text {}\n", one_line(text)));
            }
        }
        out
    }

    /// Read one back. Unknown keys are ignored rather than refused, so a file
    /// written by a later version still opens with whatever this one
    /// understands.
    pub fn parse(text: &str) -> Result<Signature> {
        let bad = |what: &str| DocError::Decode(format!("signature: {what}"));
        let mut lines = text.lines();
        let header = lines.next().unwrap_or_default();
        let mut header = header.split_whitespace();
        if header.next() != Some(MAGIC) {
            return Err(bad("not a signature file"));
        }
        match header.next().and_then(|v| v.parse::<u32>().ok()) {
            Some(v) if v <= VERSION => {}
            Some(v) => return Err(bad(&format!("version {v} is newer than {VERSION}"))),
            None => return Err(bad("no version")),
        }

        let mut label = String::new();
        let mut aspect: Option<f32> = None;
        let mut kind = String::new();
        let mut font = HAND_TAG.to_string();
        let mut typed = String::new();
        let mut strokes: Vec<Vec<Point>> = Vec::new();
        for line in lines {
            let line = line.trim_end();
            let (key, value) = match line.split_once(' ') {
                Some((k, v)) => (k, v),
                None if line.is_empty() => continue,
                None => (line, ""),
            };
            match key {
                "label" => label = value.to_string(),
                "aspect" => aspect = value.trim().parse().ok(),
                "kind" => kind = value.trim().to_string(),
                "font" => font = value.trim().to_string(),
                "text" => typed = value.to_string(),
                "s" => {
                    let points: Vec<Point> = value
                        .split_whitespace()
                        .filter_map(|pair| {
                            let (x, y) = pair.split_once(',')?;
                            Some(Point::new(x.parse().ok()?, y.parse().ok()?))
                        })
                        .collect();
                    if points.len() >= 2 {
                        strokes.push(points);
                    }
                }
                _ => {}
            }
        }
        let ink = match kind.as_str() {
            "drawn" => Ink::Drawn(strokes),
            "typed" => Ink::Typed { text: typed, font },
            other => return Err(bad(&format!("unknown kind {other:?}"))),
        };
        if ink.is_empty() {
            return Err(bad("there is no ink in it"));
        }
        Ok(Signature {
            label,
            aspect: aspect.filter(|a| a.is_finite() && *a > 0.0).unwrap_or(4.0),
            ink,
            path: None,
        })
    }
}

/// Drop points that are not far enough from the last one kept. The first and
/// the **last** always survive: the end of a stroke is where the pen came off
/// the paper, and rounding it away shortens every letter.
fn resample(points: &[Point]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    for p in points {
        match out.last() {
            Some(last) if (p.x - last.x).hypot(p.y - last.y) < MIN_STEP => continue,
            _ => out.push(*p),
        }
    }
    if let (Some(last), Some(end)) = (out.last().copied(), points.last().copied()) {
        if last != end && out.len() >= 2 {
            out.push(end);
        }
    }
    out
}

/// A value with its newlines taken out, so one line of the file is one value.
fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

// ── Where they live ────────────────────────────────────────────────────────

/// `$XDG_DATA_HOME/delightviewer/signatures`, or `~/.local/share/…` — the
/// place a small personal file that outlives a session belongs, and the same
/// spelling `keymap.rs` uses for the config half of the pair.
pub fn dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join("delightviewer").join("signatures"))
}

/// Every adopted signature in `dir`, **oldest first** — so the last one in the
/// list is the most recent adoption, which is the one the tool arms itself
/// with. Ordered by file name, which carries the adoption time.
///
/// A file that will not parse is logged and skipped: one bad signature must not
/// cost you the other four.
pub fn load_from(dir: &Path) -> Vec<Signature> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some(EXT))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| match std::fs::read_to_string(&path) {
            Ok(text) => match Signature::parse(&text) {
                Ok(mut sig) => {
                    sig.path = Some(path);
                    Some(sig)
                }
                Err(e) => {
                    log::warn!("signature {}: {e}", path.display());
                    None
                }
            },
            Err(e) => {
                log::warn!("signature {}: {e}", path.display());
                None
            }
        })
        .collect()
}

/// The adopted signatures, from the XDG directory. Empty when there is none,
/// which is what a first run looks like.
pub fn load_all() -> Vec<Signature> {
    dir().map(|d| load_from(&d)).unwrap_or_default()
}

/// Write `sig` into `dir` as a new file, and hand back where it landed.
///
/// The name is the adoption time in milliseconds, which sorts in adoption order
/// and cannot collide with a signature adopted a moment earlier — the list's
/// whole ordering rests on it.
pub fn adopt_into(dir: &Path, sig: &Signature) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    // A second adoption inside the same millisecond is possible from a script,
    // and a file that silently replaced the one before it would lose a
    // signature nobody could get back — so every name carries a counter, and
    // it is fixed-width and *inside* the stem so that a plain sort of the
    // directory is still adoption order.
    let mut n = 0;
    let mut path = dir.join(format!("sig-{stamp:013}-{n:03}.{EXT}"));
    while path.exists() {
        n += 1;
        path = dir.join(format!("sig-{stamp:013}-{n:03}.{EXT}"));
    }
    std::fs::write(&path, sig.to_text())?;
    Ok(path)
}

/// [`adopt_into`], pointed at the XDG directory.
pub fn adopt(sig: &Signature) -> Result<PathBuf> {
    let dir = dir().ok_or_else(|| DocError::Decode("signature: no data directory".into()))?;
    adopt_into(&dir, sig)
}

/// Forget an adopted signature: take its file with it, so it is gone from the
/// next session as well as from this one.
///
/// A signature the app has stopped offering and the disk still holds is one
/// that comes back at the next launch, which is the same mismatch [`adopt`]
/// avoids from the other side — and the reason that one writes before it
/// remembers.
///
/// A signature with no file behind it (one adopted into a directory that has
/// since gone, or a file somebody else deleted) is **already forgotten**, and
/// saying so is not an error: the caller's request was that it stop existing.
pub fn forget(sig: &Signature) -> Result<()> {
    let Some(path) = &sig.path else {
        return Ok(());
    };
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

// ── Ink on a surface ───────────────────────────────────────────────────────

/// The nib width, in the same units as `rect`, for a signature of that size.
/// See [`NIB`]: the pen scales with the writing, which is what a pen does.
pub fn nib_width(rect: Rect) -> f32 {
    let diagonal = (rect.width().powi(2) + rect.height().powi(2)).sqrt();
    (diagonal * NIB).max(NIB_MIN)
}

/// The SVG one typed signature is, at `size` points, with its baseline on the
/// x-axis and its start at the origin. The one description of what a typed
/// signature *looks* like — measured through it, and rendered through it.
fn typed_svg(text: &str, size: f32, color: crate::edit::Color) -> String {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="10000" height="10000"><text x="0" y="0" font-family="{family}" font-size="{size}" fill="#{r:02x}{g:02x}{b:02x}" fill-opacity="{a}">{text}</text></svg>"##,
        family = HAND_FAMILY,
        r = color[0],
        g = color[1],
        b = color[2],
        a = color[3] as f32 / 255.0,
        text = xml(text),
    )
}

/// Parse a typed signature into a usvg tree, and the box its ink occupies.
/// An error when it cannot be laid out, or lays out as no ink at all — which
/// is what a missing face does: usvg drops text no font can draw.
fn typed_tree(
    text: &str,
    color: crate::edit::Color,
) -> std::result::Result<(resvg::usvg::Tree, Rect), String> {
    use resvg::usvg;
    const MEASURE_AT: f32 = 100.0;
    let options = usvg::Options {
        fontdb: crate::vector::svg::fonts(),
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(&typed_svg(text, MEASURE_AT, color), &options)
        .map_err(|e| format!("cannot lay out {text:?}: {e}"))?;
    let b = tree.root().abs_bounding_box();
    if b.width() <= 0.0 || b.height() <= 0.0 {
        return Err(format!("no font draws {text:?}"));
    }
    Ok((
        tree,
        Rect {
            x0: b.x(),
            y0: b.y(),
            x1: b.x() + b.width(),
            y1: b.y() + b.height(),
        },
    ))
}

/// A typed signature's width ÷ height, in the face it is set in.
pub fn typed_aspect(text: &str) -> Option<f32> {
    let (_, ink) = typed_tree(text, [0, 0, 0, 255])
        .inspect_err(|e| log::warn!("signature: {e}"))
        .ok()?;
    Some((ink.width() / ink.height().max(1e-3)).clamp(0.05, 40.0))
}

/// Draw a typed signature into `pixmap`, filling `rect` and turned by `angle`
/// about its center.
///
/// The ink's own box is mapped onto `rect`, which is what makes the placement
/// exact whatever the face's side bearings and descenders happen to be — and
/// it is why [`typed_aspect`] measures the same box: place a signature at its
/// own aspect and this scales it evenly.
///
/// An error when the text draws no ink (`typed_tree`): a save must not write
/// a signature that is not there.
pub fn render_typed(
    pixmap: &mut tiny_skia::PixmapMut,
    text: &str,
    rect: Rect,
    angle: f32,
    color: crate::edit::Color,
) -> std::result::Result<(), String> {
    let (tree, ink) = typed_tree(text, color)?;
    let sx = rect.width() / ink.width().max(1e-3);
    let sy = rect.height() / ink.height().max(1e-3);
    let pivot = rect.center();
    let transform = tiny_skia::Transform::from_rotate_at(angle.to_degrees(), pivot.x, pivot.y)
        .pre_translate(rect.x0, rect.y0)
        .pre_scale(sx, sy)
        .pre_translate(-ink.x0, -ink.y0);
    resvg::render(&tree, transform, pixmap);
    Ok(())
}

fn xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stroke(points: &[(f32, f32)]) -> Vec<Point> {
        points.iter().map(|(x, y)| Point::new(*x, *y)).collect()
    }

    /// The file stores four decimals of a unit box — a ten-thousandth of the
    /// signature's own width, which is under a pixel at 600 dpi on a poster.
    /// So a round trip is compared to that precision rather than to the bit.
    fn assert_same_ink(a: &Ink, b: &Ink) {
        match (a, b) {
            (Ink::Drawn(a), Ink::Drawn(b)) => {
                assert_eq!(a.len(), b.len(), "a stroke was lost");
                for (a, b) in a.iter().zip(b) {
                    assert_eq!(a.len(), b.len(), "a point was lost");
                    for (a, b) in a.iter().zip(b) {
                        assert!(
                            (a.x - b.x).abs() < 1e-4 && (a.y - b.y).abs() < 1e-4,
                            "{a:?} {b:?}"
                        );
                    }
                }
            }
            (a, b) => assert_eq!(a, b),
        }
    }

    /// A drawn signature is normalized into the unit box whatever it was drawn
    /// at — which is the whole reason it can be placed at any size.
    #[test]
    fn a_drawn_signature_is_normalized_into_the_unit_box() {
        let sig = Signature::drawn(
            "x",
            &[stroke(&[(100.0, 200.0), (200.0, 100.0), (300.0, 200.0)])],
        )
        .expect("a signature");
        let Ink::Drawn(strokes) = &sig.ink else {
            panic!("not drawn");
        };
        let all: Vec<Point> = strokes.iter().flatten().copied().collect();
        let b = crate::edit::bounds_of(&all);
        assert!(
            (b.x0 - 0.0).abs() < 1e-4 && (b.x1 - 1.0).abs() < 1e-4,
            "{b:?}"
        );
        assert!(
            (b.y0 - 0.0).abs() < 1e-4 && (b.y1 - 1.0).abs() < 1e-4,
            "{b:?}"
        );
        // 200 wide by 100 tall.
        assert!((sig.aspect - 2.0).abs() < 1e-3, "{}", sig.aspect);
        // Drawing the same shape twice as large is the same signature.
        let bigger = Signature::drawn("x", &[stroke(&[(0.0, 0.0), (200.0, -200.0), (400.0, 0.0)])])
            .expect("a signature");
        assert!((bigger.aspect - sig.aspect).abs() < 1e-3);
    }

    /// A stray click is not a signature, and neither is an empty canvas.
    #[test]
    fn nothing_is_not_a_signature() {
        assert!(Signature::drawn("x", &[]).is_none());
        assert!(Signature::drawn("x", &[stroke(&[(1.0, 1.0)])]).is_none());
        assert!(Signature::typed("   ").is_none());
        assert!(Ink::Drawn(Vec::new()).is_empty());
        assert!(Ink::Typed {
            text: " ".into(),
            font: HAND_TAG.into()
        }
        .is_empty());
    }

    /// Resampling keeps the shape and both of its ends.
    #[test]
    fn resampling_keeps_the_ends() {
        let dense: Vec<Point> = (0..500)
            .map(|i| Point::new(i as f32 / 499.0, 0.5))
            .collect();
        let thin = resample(&dense);
        assert!(thin.len() * 3 < dense.len() * 2, "{} points", thin.len());
        assert_eq!(thin.first(), dense.first());
        assert_eq!(thin.last(), dense.last());
    }

    /// The round trip the persistence rests on: written, read back, identical.
    #[test]
    fn a_signature_survives_a_write_and_a_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let drawn = Signature::drawn(
            "7 Aug 2026",
            &[
                stroke(&[(0.0, 10.0), (10.0, 0.0), (20.0, 10.0)]),
                stroke(&[(0.0, 12.0), (20.0, 12.0)]),
            ],
        )
        .expect("drawn");
        let typed = Signature::typed("Brian Schwabauer").expect("typed");

        for original in [&drawn, &typed] {
            let text = original.to_text();
            assert!(text.starts_with(MAGIC), "{text}");
            let back = Signature::parse(&text).expect("parse");
            assert_eq!(back.label, original.label);
            assert!((back.aspect - original.aspect).abs() < 1e-3);
            assert_same_ink(&back.ink, &original.ink);
        }

        // …and through the directory, which is what a session actually does.
        assert!(
            load_from(dir.path()).is_empty(),
            "a fresh directory is empty"
        );
        let first = adopt_into(dir.path(), &drawn).expect("adopt");
        assert!(first.exists());
        let second = adopt_into(dir.path(), &typed).expect("adopt");
        assert_ne!(first, second, "two adoptions must be two files");
        let loaded = load_from(dir.path());
        assert_eq!(loaded.len(), 2);
        // Oldest first, so the newest adoption is the one at the end — which is
        // the one the tool arms itself with.
        assert_same_ink(&loaded[0].ink, &drawn.ink);
        assert_same_ink(&loaded[1].ink, &typed.ink);
        assert_eq!(loaded[1].path.as_deref(), Some(second.as_path()));

        // A file that is not one is skipped rather than fatal.
        std::fs::write(dir.path().join("junk.dlvsig"), "hello").expect("write");
        assert_eq!(load_from(dir.path()).len(), 2);

        // …and a signature can be **forgotten**: its file goes, and the other
        // one does not. A list you can only add to fills up with the name you
        // spelled wrong once.
        forget(&loaded[0]).expect("forget");
        assert!(!first.exists());
        assert!(second.exists());
        let left = load_from(dir.path());
        assert_eq!(left.len(), 1);
        assert_same_ink(&left[0].ink, &typed.ink);
        // Forgetting one twice, and forgetting one that was never written, are
        // both requests that have already been granted.
        forget(&loaded[0]).expect("a file that has gone is already forgotten");
        forget(&Signature::typed("nobody").expect("typed"))
            .expect("a signature with no file is already forgotten");
    }

    /// What a malformed file means, one refusal at a time.
    #[test]
    fn a_bad_signature_file_is_refused_by_name() {
        assert!(Signature::parse("").is_err());
        assert!(Signature::parse("something else 1\n").is_err());
        assert!(Signature::parse(&format!("{MAGIC} 99\nkind drawn\n")).is_err());
        assert!(Signature::parse(&format!("{MAGIC} 1\nkind sculpted\n")).is_err());
        // The right shape with nothing in it is still nothing.
        assert!(Signature::parse(&format!("{MAGIC} 1\nkind drawn\n")).is_err());
        // An unknown key is ignored, not fatal — a file from a later version
        // still opens with whatever this one understands.
        let sig = Signature::parse(&format!(
            "{MAGIC} 1\nlabel Sam\nkind typed\ntext Sam\ncolor purple\n"
        ))
        .expect("parse");
        assert_eq!(sig.label, "Sam");
    }

    /// Placement keeps the signature's own shape: a drag says how big, the
    /// signature says what shape.
    #[test]
    fn a_placement_keeps_the_signatures_proportions() {
        let sig = Signature {
            label: "x".into(),
            ink: Ink::Drawn(vec![stroke(&[(0.0, 0.0), (1.0, 1.0)])]),
            aspect: 4.0,
            path: None,
        };
        // A click: the height is given and the width follows.
        let r = sig.rect_at(Point::new(10.0, 20.0), 50.0);
        assert_eq!((r.x0, r.y0), (10.0, 20.0));
        assert!((r.width() / r.height() - 4.0).abs() < 1e-3);

        // A drag much wider than the signature is limited by the height…
        let wide = sig.fit_into(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 800.0,
            y1: 100.0,
        });
        assert!((wide.height() - 100.0).abs() < 1e-3);
        assert!((wide.width() - 400.0).abs() < 1e-3);
        // …and one much taller by the width.
        let tall = sig.fit_into(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 200.0,
            y1: 900.0,
        });
        assert!((tall.width() - 200.0).abs() < 1e-3);
        assert!((tall.height() - 50.0).abs() < 1e-3);
        // Both anchored where the drag started.
        assert_eq!((tall.x0, tall.y0), (0.0, 0.0));
    }

    /// The unit box is placed into whatever rectangle it is given, turned and
    /// all — the arithmetic every renderer of a drawn signature shares.
    #[test]
    fn strokes_land_inside_the_rectangle_they_are_placed_in() {
        let ink = Ink::Drawn(vec![stroke(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0)])]);
        let rect = Rect {
            x0: 100.0,
            y0: 50.0,
            x1: 300.0,
            y1: 100.0,
        };
        let placed = ink.strokes_in(rect, 0.0);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0][0], Point::new(100.0, 50.0));
        assert_eq!(placed[0][1], Point::new(300.0, 50.0));
        assert_eq!(placed[0][2], Point::new(300.0, 100.0));
        // Turned a half turn about the center: the first point lands on the
        // opposite corner.
        let turned = ink.strokes_in(rect, std::f32::consts::PI);
        assert!((turned[0][0].x - 300.0).abs() < 1e-3, "{:?}", turned[0][0]);
        assert!((turned[0][0].y - 100.0).abs() < 1e-3, "{:?}", turned[0][0]);
        // A typed signature has no strokes at all.
        assert!(Ink::Typed {
            text: "x".into(),
            font: HAND_TAG.into()
        }
        .strokes_in(rect, 0.0)
        .is_empty());
    }

    /// The pen scales with the writing.
    #[test]
    fn the_nib_follows_the_box() {
        let small = nib_width(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 25.0,
        });
        let big = nib_width(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 400.0,
            y1: 100.0,
        });
        assert!((big / small - 4.0).abs() < 1e-3, "{small} vs {big}");
        // …and never disappears on a signature the size of a postage stamp.
        assert!(
            nib_width(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 4.0,
                y1: 1.0
            }) >= NIB_MIN
        );
    }

    /// The vendored face is really there, is really a font, and is really the
    /// family the SVG asks for — a typed signature set in the system's default
    /// sans would look like a *label*, which is the one thing it must not.
    #[test]
    fn the_handwriting_face_is_vendored_and_findable() {
        assert!(HAND_FONT.len() > 50_000, "{} bytes", HAND_FONT.len());
        let db = crate::vector::svg::fonts();
        let id = db
            .query(&resvg::usvg::fontdb::Query {
                families: &[resvg::usvg::fontdb::Family::Name(HAND_FAMILY)],
                ..Default::default()
            })
            .expect("Caveat is registered");
        let face = db.face(id).expect("the face");
        assert!(
            face.families.iter().any(|(name, _)| name == HAND_FAMILY),
            "{:?}",
            face.families
        );
        // …and it lays a name out with sensible proportions: a signature is
        // wider than it is tall, always.
        let aspect = typed_aspect("Brian Schwabauer").expect("an aspect");
        assert!((2.0..12.0).contains(&aspect), "{aspect}");
        // A longer name is wider than a shorter one.
        let short = typed_aspect("Sam").expect("an aspect");
        assert!(aspect > short, "{aspect} vs {short}");
    }

    /// Ink really lands on the pixels, in the box it was asked for and nowhere
    /// else — the assertion the bakes downstream all rest on.
    #[test]
    fn a_typed_signature_puts_ink_where_it_is_told() {
        let mut pixmap = tiny_skia::Pixmap::new(400, 200).expect("pixmap");
        pixmap.fill(tiny_skia::Color::WHITE);
        let rect = Rect {
            x0: 40.0,
            y0: 60.0,
            x1: 360.0,
            y1: 140.0,
        };
        render_typed(&mut pixmap.as_mut(), "Brian", rect, 0.0, [0, 0, 0, 255]).expect("drawn");
        let inked = |x: u32, y: u32| pixmap.pixel(x, y).map(|p| p.red() < 200) == Some(true);
        let any =
            |x0: u32, y0: u32, x1: u32, y1: u32| (y0..y1).any(|y| (x0..x1).any(|x| inked(x, y)));
        assert!(any(40, 60, 360, 140), "no ink in the box at all");
        // Nothing outside it: the corners of the pixmap stay white.
        assert!(!any(0, 0, 400, 55), "ink above the box");
        assert!(!any(0, 145, 400, 200), "ink below the box");
        assert!(!any(0, 0, 35, 200), "ink left of the box");
        // Text that draws no ink is an error, not a blank signature.
        let mut blank = tiny_skia::Pixmap::new(40, 20).expect("pixmap");
        assert!(render_typed(&mut blank.as_mut(), "   ", rect, 0.0, [0, 0, 0, 255]).is_err());
    }
}
