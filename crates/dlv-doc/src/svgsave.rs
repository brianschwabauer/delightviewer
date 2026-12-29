//! Writing an edited SVG (§6 M12): an [`EditDoc`] spliced into the original
//! file's own text as one group of native elements.
//!
//! **The original bytes, plus one group.** An SVG is *source*, and the person
//! who opened one in a viewer is very often the person who wrote it. So a save
//! here is not a re-serialization of the parsed tree — usvg would hand back a
//! flattened, normalized document with the author's ids, comments, structure
//! and shorthand gone — it is the file exactly as it was found with a single
//! `<g id="delightviewer-annotations">` inserted before the closing `</svg>`.
//! The diff of a saved file is the marks that were made on it and nothing else,
//! which is what makes `s` on an icon a thing you can do twice.
//!
//! **The rules this file is built on**
//!
//! 1. **User space is the annotation space.** Everything the viewer holds
//!    about an SVG is in its **viewBox** coordinates (`crate::vector::svg`
//!    reports the box, `dlv-app`'s `edit_bounds` hands it to the annotation
//!    layer), so a mark goes into the group with no transform at all. A file
//!    with no `viewBox` is measured by its `width`/`height`, which is what a
//!    `viewBox` would have said.
//! 2. **A crop is a viewBox** — non-destructive by definition. The root tag's
//!    `viewBox` is rewritten to the crop rectangle and its `width`/`height`,
//!    if it carries plain lengths, are scaled by the same fraction so the
//!    drawing keeps its scale rather than being stretched into the old box.
//! 3. **Re-saving replaces — but only ever with something.** An
//!    already-annotated file is recognized by the group's id: the old group is
//!    removed whole and the new one written in its place, so a document
//!    annotated five times carries one group and not five. A save with **no
//!    marks in it leaves an existing group exactly where it is**, which is the
//!    one rule that keeps `s` safe: a session opened on an annotated file does
//!    not read the old group back in, so an empty session that removed it
//!    would be the app deleting marks it had never even shown you. Nothing
//!    else in the file is touched, ever.
//! 4. **A `.svgz` is refused, in words.** The splice is a text edit and a
//!    gzipped file has no text to edit; writing one back would mean carrying a
//!    deflate encoder for a file format that is one `gunzip` away from being
//!    editable. `dlv-app` refuses at the *gate* rather than at the save, so
//!    nobody draws for five minutes into a file that cannot take it.
//!
//! **No pixelate, and no grade** (§6 M12). A mosaic drawn over an SVG would
//! leave the text it covered sitting in the source underneath it — the M7 leak,
//! and the honest fix (rasterizing the document) would turn a drawing into a
//! picture, which is not a thing a *drawing* editor may do behind your back.
//! The tool is absent, the way grade is absent on a PDF.

use std::ops::Range;
use std::path::Path;

use crate::edit::{Annot, AnnotOp, Color, EditDoc, Point, Rect};
use crate::{DocError, Result};

/// The id the annotation group wears — the whole of how a re-save finds its
/// own previous work.
pub const GROUP_ID: &str = "delightviewer-annotations";

/// Where a line's baseline sits below its top, as a fraction of the font size.
/// `pdfsave`'s constant and the still bake's, so a note is in the same place
/// whichever kind of file it is saved into.
const ASCENT: f32 = 0.80;

/// How many pixels per user unit a typed signature is rasterized at, and the
/// largest raster it may become — `pdfsave`'s numbers, for `pdfsave`'s reason:
/// four times the sharpest density the viewer ever asks for.
const RASTER_SCALE: f32 = 4.0;
const MAX_RASTER_SIDE: f32 = 8192.0;

// ── The root element ───────────────────────────────────────────────────────

/// One attribute of the root `<svg>` tag, and where its value sits in the file.
#[derive(Debug, Clone, PartialEq)]
struct Attr {
    name: String,
    value: String,
    /// The value's own bytes, inside its quotes.
    value_range: Range<usize>,
}

/// The root `<svg …>` start tag: where it is, and what it says about the space
/// everything inside it is measured in.
#[derive(Debug, Clone, PartialEq)]
pub struct Root {
    /// The whole start tag, `<svg` through `>`.
    pub tag: Range<usize>,
    /// The user space, from the `viewBox` or — failing that — from
    /// `width`/`height`, which is what a `viewBox` would have said.
    pub view_box: Rect,
    attrs: Vec<Attr>,
}

impl Root {
    fn attr(&self, name: &str) -> Option<&Attr> {
        self.attrs.iter().find(|a| a.name == name)
    }
}

/// Read the root tag out of an SVG's text.
pub fn root(text: &str) -> Result<Root> {
    let (start, open_end) = find_root_tag(text)?;
    let (attrs, tag_end) = parse_attrs(text, open_end)?;
    let view_box = attrs
        .iter()
        .find(|a| a.name == "viewBox")
        .and_then(|a| parse_view_box(&a.value))
        .or_else(|| {
            // No box: the drawing's own width and height are the box, starting
            // at the origin — which is exactly what a renderer assumes.
            let w = attrs.iter().find(|a| a.name == "width")?;
            let h = attrs.iter().find(|a| a.name == "height")?;
            let (w, _) = parse_length(&w.value)?;
            let (h, _) = parse_length(&h.value)?;
            (w > 0.0 && h > 0.0).then(|| Rect::from_size(w, h))
        })
        .ok_or_else(|| {
            DocError::Refused(
                "this SVG says neither a viewBox nor a width and height, so there is no \
                 coordinate space to put a mark in"
                    .into(),
            )
        })?;
    Ok(Root {
        tag: start..tag_end,
        view_box,
        attrs,
    })
}

/// Find `<svg`, ignoring anything inside a comment — a `<!-- <svg> -->` in a
/// header is rare and reading it as the root would be silently wrong.
/// Returns the tag's start and the offset just past `<svg`.
fn find_root_tag(text: &str) -> Result<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if text[i..].starts_with("<!--") {
            match text[i..].find("-->") {
                Some(end) => i += end + 3,
                None => break,
            }
            continue;
        }
        if text[i..].starts_with("<svg") {
            let after = i + 4;
            let next = bytes.get(after).copied().unwrap_or(b'>');
            // `<svgfoo` is a different element; a name ends at space, `/` or
            // `>` and nowhere else.
            if next.is_ascii_whitespace() || next == b'>' || next == b'/' {
                return Ok((i, after));
            }
        }
        i += 1;
    }
    Err(DocError::Decode("svg: no <svg> element".into()))
}

/// Attributes from `at` up to the tag's `>`, quotes respected. Returns them
/// and the offset just past the `>`.
fn parse_attrs(text: &str, at: usize) -> Result<(Vec<Attr>, usize)> {
    let bytes = text.as_bytes();
    let mut attrs = Vec::new();
    let mut i = at;
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        match bytes.get(i) {
            None => return Err(DocError::Decode("svg: unterminated <svg> tag".into())),
            Some(b'>') => return Ok((attrs, i + 1)),
            Some(b'/') => {
                // `<svg …/>` — an empty document, but a well-formed one.
                let end = text[i..]
                    .find('>')
                    .ok_or_else(|| DocError::Decode("svg: unterminated <svg> tag".into()))?;
                return Ok((attrs, i + end + 1));
            }
            _ => {}
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = text[name_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            // A bare attribute, which XML does not have but a hand-written
            // file might: keep walking rather than failing the save over it.
            attrs.push(Attr {
                name,
                value: String::new(),
                value_range: i..i,
            });
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let quote = match bytes.get(i) {
            Some(q @ (b'"' | b'\'')) => *q,
            _ => return Err(DocError::Decode("svg: unquoted attribute value".into())),
        };
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(DocError::Decode("svg: unterminated attribute value".into()));
        }
        attrs.push(Attr {
            name,
            value: text[value_start..i].to_string(),
            value_range: value_start..i,
        });
        i += 1;
    }
}

/// `viewBox="min-x min-y width height"`, separated by whitespace or commas.
fn parse_view_box(value: &str) -> Option<Rect> {
    let n: Vec<f32> = value
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f32>().ok())
        .collect();
    let [x, y, w, h] = n[..] else { return None };
    (w > 0.0 && h > 0.0).then_some(Rect {
        x0: x,
        y0: y,
        x1: x + w,
        y1: y + h,
    })
}

/// A CSS length as its number and its unit — `"48"`, `"48px"`, `"3cm"`. A
/// percentage has no absolute value and is deliberately not one of these: the
/// crop leaves it alone rather than scaling a number that means nothing.
fn parse_length(value: &str) -> Option<(f32, &str)> {
    let value = value.trim();
    let end = value
        .find(|c: char| {
            !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+' || c == 'e' || c == 'E')
        })
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(end);
    let n = number.parse::<f32>().ok()?;
    (unit != "%" && n.is_finite()).then_some((n, unit))
}

// ── The splice ─────────────────────────────────────────────────────────────

/// The original text with the edit in it: the annotation group before the
/// final `</svg>`, and the crop as a `viewBox` on the root.
///
/// Pure, so the whole of what a save *writes* is testable without a file.
pub fn splice(original: &str, edit: &EditDoc) -> Result<String> {
    let group = group_xml(edit)?;

    // The previous group first, so its bytes are gone before anything is
    // measured against the text's length — and only when there is a new one to
    // put in its place (rule 3).
    let mut text = match find_group(original).filter(|_| !group.is_empty()) {
        Some(span) => {
            let mut t = String::with_capacity(original.len());
            t.push_str(&original[..span.start]);
            t.push_str(&original[span.end..]);
            t
        }
        None => original.to_string(),
    };
    // The root tag is read from the *shortened* text, so its byte ranges are
    // honest whatever removing the old group moved.
    let root = root(&text)?;
    let mut tag_end = root.tag.end;
    if let Some(crop) = edit.crop {
        let tag = rebuild_tag(&text, &root, crop);
        tag_end = root.tag.start + tag.len();
        text.replace_range(root.tag.clone(), &tag);
    }
    if group.is_empty() {
        return Ok(text);
    }
    // **`<svg …/>` is a document too** — an empty one, which is exactly the
    // file somebody draws the first mark on. It has no `</svg>` to put a group
    // in front of, so it is given one: its own `/>` becomes `>`, and the close
    // follows the group.
    if text[..tag_end].ends_with("/>") {
        text.replace_range(tag_end - 2..tag_end, ">");
        text.push_str(&group);
        text.push_str("</svg>\n");
        return Ok(text);
    }
    let Some(close) = text.rfind("</svg") else {
        return Err(DocError::Decode("svg: no closing </svg>".into()));
    };
    text.insert_str(close, &group);
    Ok(text)
}

/// The byte range of an existing annotation group, `<g …>` through `</g>`.
///
/// Nested `<g>`s are counted, because a group written by a *later* version of
/// this file might have them — the rule is "the group with our id, whatever is
/// in it", not "everything up to the first `</g>`".
fn find_group(text: &str) -> Option<Range<usize>> {
    let id = text
        .find(&format!("\"{GROUP_ID}\""))
        .or_else(|| text.find(&format!("'{GROUP_ID}'")))?;
    // Back up to the `<g` that opens it. Anything else carrying the id is not
    // a group of ours and is left alone.
    let start = text[..id].rfind("<g")?;
    if text[start..id].contains('>') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if text[i..].starts_with("<g") {
            depth += 1;
            i += 2;
            continue;
        }
        if text[i..].starts_with("</g") {
            depth = depth.saturating_sub(1);
            let end = text[i..].find('>')? + i + 1;
            if depth == 0 {
                // Exactly the whitespace the insertion put around it — the
                // indent in front and the line break behind — so that saving,
                // undoing and saving again is the file it started as rather
                // than the file with a blank line growing in it.
                let mut start = start;
                while start > 0 && bytes[start - 1] == b' ' {
                    start -= 1;
                }
                let end = match bytes.get(end) {
                    Some(b'\n') => end + 1,
                    _ => end,
                };
                return Some(start..end);
            }
            i = end;
            continue;
        }
        i += 1;
    }
    None
}

/// The root tag rewritten for a crop: the `viewBox` becomes the crop, and any
/// plain `width`/`height` is scaled by the same fraction so the drawing stays
/// the size it was on screen.
fn rebuild_tag(text: &str, root: &Root, crop: Rect) -> String {
    let vb = root.view_box;
    let crop = crop.clamped_to(vb);
    let (kx, ky) = (
        crop.width() / vb.width().max(1e-6),
        crop.height() / vb.height().max(1e-6),
    );
    let mut tag = text[root.tag.clone()].to_string();
    let base = root.tag.start;
    // Rightmost first, so an earlier replacement cannot move a later range.
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for (name, k) in [("width", kx), ("height", ky)] {
        if let Some(attr) = root.attr(name) {
            if let Some((n, unit)) = parse_length(&attr.value) {
                edits.push((attr.value_range.clone(), format!("{}{unit}", num(n * k))));
            }
        }
    }
    let box_value = format!(
        "{} {} {} {}",
        num(crop.x0),
        num(crop.y0),
        num(crop.width()),
        num(crop.height())
    );
    match root.attr("viewBox") {
        Some(attr) => edits.push((attr.value_range.clone(), box_value)),
        // No box to rewrite: one is added straight after `<svg`, which is
        // where an author would have put it.
        None => {
            let at = root.tag.start + 4;
            edits.push((at..at, format!(" viewBox=\"{box_value}\"")));
        }
    }
    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    for (range, value) in edits {
        tag.replace_range(range.start - base..range.end - base, &value);
    }
    tag
}

// ── The group ──────────────────────────────────────────────────────────────

/// The annotation group, or an empty string when there is nothing to draw.
/// A mark that cannot be written fails the save rather than going missing.
fn group_xml(edit: &EditDoc) -> Result<String> {
    let mut body = String::new();
    for annot in &edit.annots {
        element(&mut body, annot)?;
    }
    if body.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("<g id=\"{GROUP_ID}\">{body}\n</g>\n"))
}

fn element(out: &mut String, annot: &Annot) -> Result<()> {
    match &annot.op {
        AnnotOp::Arrow { from, to, style } => {
            let geometry = crate::edit::arrow_geometry(*from, *to, style.width);
            line(
                out,
                &[*from, geometry.shaft_end],
                false,
                style.color,
                style.width,
            );
            // The head is a filled triangle from the same geometry the preview
            // and every other save draw — an arrow that changed shape on the
            // way into a file would be the one thing nobody would forgive.
            polygon(out, &geometry.head, style.color);
        }
        AnnotOp::Rect { rect, style, angle } => {
            out.push_str(&format!(
                "\n  <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"none\" stroke=\"{}\"{} stroke-width=\"{}\"{}/>",
                num(rect.x0),
                num(rect.y0),
                num(rect.width()),
                num(rect.height()),
                hex(style.color),
                opacity("stroke", style.color),
                num(style.width),
                rotation(*angle, rect.center()),
            ));
        }
        AnnotOp::Ellipse { rect, style, angle } => {
            let c = rect.center();
            out.push_str(&format!(
                "\n  <ellipse cx=\"{}\" cy=\"{}\" rx=\"{}\" ry=\"{}\" fill=\"none\" stroke=\"{}\"{} stroke-width=\"{}\"{}/>",
                num(c.x),
                num(c.y),
                num(rect.width() / 2.0),
                num(rect.height() / 2.0),
                hex(style.color),
                opacity("stroke", style.color),
                num(style.width),
                rotation(*angle, c),
            ));
        }
        AnnotOp::Freehand { points, style } => {
            line(out, points, false, style.color, style.width);
        }
        AnnotOp::Highlight { rect, color, angle } => {
            // **A highlighter multiplies.** That is what the pen does on paper
            // — it darkens what is under it and leaves the black of the
            // letters black — and SVG spells it exactly: `mix-blend-mode`,
            // which resvg renders and every browser has had for a decade. The
            // raster bake has to settle for a translucent wash; a drawing does
            // not have to settle for anything.
            out.push_str(&format!(
                "\n  <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{}\" style=\"mix-blend-mode:multiply\"{}/>",
                num(rect.x0),
                num(rect.y0),
                num(rect.width()),
                num(rect.height()),
                hex(*color),
                rotation(*angle, rect.center()),
            ));
        }
        // Absent from the toolbar (§6 M12) and therefore never in the list;
        // drawing a flat rectangle for one would be a redaction that redacts
        // nothing, which is worse than the tool not existing.
        AnnotOp::Pixelate { .. } => {}
        AnnotOp::Signature {
            rect,
            angle,
            ink,
            color,
        } => {
            let width = crate::signature::nib_width(*rect);
            for stroke in ink.strokes_in(*rect, *angle) {
                line(out, &stroke, false, *color, width);
            }
            if let crate::signature::Ink::Typed { text, .. } = ink {
                typed_signature(out, text, *rect, *angle, *color)?;
            }
        }
        AnnotOp::Text {
            at,
            text,
            color,
            size,
        } => {
            // `at` is the top-left of the text box, as the preview and every
            // bake place it; an SVG `<text>` sits on its baseline, so it drops
            // by the same ascent.
            let family =
                crate::vector::svg::bold_sans_family().unwrap_or_else(|| "sans-serif".into());
            out.push_str(&format!(
                "\n  <text x=\"{}\" y=\"{}\" font-family=\"{}\" font-size=\"{}\" font-weight=\"bold\" fill=\"{}\"{} xml:space=\"preserve\">{}</text>",
                num(at.x),
                num(at.y + size * ASCENT),
                xml(&family),
                num(*size),
                hex(*color),
                opacity("fill", *color),
                xml(&text.replace(['\n', '\r'], " ")),
            ));
        }
    }
    Ok(())
}

/// A stroked polyline (or polygon, when `close` is set).
fn line(out: &mut String, points: &[Point], close: bool, color: Color, width: f32) {
    let Some(d) = path_data(points, close) else {
        return;
    };
    out.push_str(&format!(
        "\n  <path d=\"{d}\" fill=\"none\" stroke=\"{}\"{} stroke-width=\"{}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"/>",
        hex(color),
        opacity("stroke", color),
        num(width),
    ));
}

/// A filled polygon.
fn polygon(out: &mut String, points: &[Point], color: Color) {
    let Some(d) = path_data(points, true) else {
        return;
    };
    out.push_str(&format!(
        "\n  <path d=\"{d}\" fill=\"{}\"{}/>",
        hex(color),
        opacity("fill", color),
    ));
}

fn path_data(points: &[Point], close: bool) -> Option<String> {
    let (first, rest) = points.split_first()?;
    let mut d = format!("M{} {}", num(first.x), num(first.y));
    for p in rest {
        d.push_str(&format!(" L{} {}", num(p.x), num(p.y)));
    }
    if close {
        d.push_str(" Z");
    }
    Some(d)
}

/// A typed signature, rasterized with its alpha and embedded as a data URI.
///
/// **The PDF precedent, for the PDF reason** (§6 M9): the hand the signature is
/// set in is a font that lives in *this* application's data directory, and a
/// `<text>` element naming it would be a signature that reads as Helvetica on
/// every machine but this one. A picture is the honest thing to put in the
/// file. The rotation is baked into the raster rather than applied to the
/// element, exactly as `pdfsave` does it: the picture covers the turned
/// rectangle's bounding box and is transparent everywhere the ink is not.
fn typed_signature(
    out: &mut String,
    text: &str,
    rect: Rect,
    angle: f32,
    color: Color,
) -> Result<()> {
    let box_ = turned_bounds(rect, angle);
    // A box with no area has nothing in it to draw.
    if box_.width() < 1e-3 || box_.height() < 1e-3 {
        return Ok(());
    }
    // Four times the user unit, which is the sharpest density the viewer ever
    // asks a page for — the same rule `pdfsave` rasterizes one at.
    let scale = RASTER_SCALE.min(MAX_RASTER_SIDE / box_.width().max(box_.height()).max(1.0));
    let w = ((box_.width() * scale).round() as u32).max(1);
    let h = ((box_.height() * scale).round() as u32).max(1);
    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(w, h) else {
        return Err(DocError::Decode(format!(
            "could not draw the typed signature: no room for a {w}x{h} raster"
        )));
    };
    let local = Rect {
        x0: (rect.x0 - box_.x0) * scale,
        y0: (rect.y0 - box_.y0) * scale,
        x1: (rect.x1 - box_.x0) * scale,
        y1: (rect.y1 - box_.y0) * scale,
    };
    crate::signature::render_typed(&mut pixmap.as_mut(), text, local, angle, color)
        .map_err(|e| DocError::Decode(format!("could not draw the signature: {e}")))?;
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    let Some(buffer) = image::RgbaImage::from_raw(w, h, rgba) else {
        return Err(DocError::Decode(format!(
            "could not draw the typed signature: a {w}x{h} raster came out the wrong size"
        )));
    };
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(buffer)
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| DocError::Decode(format!("could not encode the typed signature: {e}")))?;
    out.push_str(&format!(
        "\n  <image x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" href=\"data:image/png;base64,{}\"/>",
        num(box_.x0),
        num(box_.y0),
        num(box_.width()),
        num(box_.height()),
        base64(&png.into_inner()),
    ));
    Ok(())
}

// ── Bits and pieces ────────────────────────────────────────────────────────

/// A number, as short as it can be said without losing a thousandth of a unit.
fn num(v: f32) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    let mut s = format!("{:.3}", v);
    if s.contains('.') {
        s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    if s == "-0" {
        s = "0".into();
    }
    s
}

fn hex(c: Color) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

/// `stroke-opacity` / `fill-opacity`, and nothing at all at full alpha — the
/// attribute is only worth writing when it says something.
fn opacity(what: &str, c: Color) -> String {
    match c[3] {
        255 => String::new(),
        a => format!(" {what}-opacity=\"{}\"", num(a as f32 / 255.0)),
    }
}

/// `transform="rotate(…)"` about a pivot, and nothing at all at zero — which is
/// the value almost every mark carries.
fn rotation(angle: f32, pivot: Point) -> String {
    if angle == 0.0 {
        return String::new();
    }
    format!(
        " transform=\"rotate({} {} {})\"",
        num(angle.to_degrees()),
        num(pivot.x),
        num(pivot.y)
    )
}

/// `s` escaped for XML text or an attribute. Characters XML 1.0 does not
/// allow at all (control characters other than tab, newline and carriage
/// return, and U+FFFE/U+FFFF) are left out: written, they make the file
/// ill-formed, and no reader opens it.
fn xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            _ => out.push(c),
        }
    }
    out
}

/// Standard base64, for the one data URI this file writes. Sixteen lines
/// rather than a dependency, which is the rule everywhere else in this tree.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        for i in 0..4 {
            match i <= chunk.len() {
                true => out.push(ALPHABET[((n >> (18 - i * 6)) & 63) as usize] as char),
                false => out.push('='),
            }
        }
    }
    out
}

/// The axis-aligned box a turned rectangle occupies.
fn turned_bounds(rect: Rect, angle: f32) -> Rect {
    if angle == 0.0 {
        return rect;
    }
    crate::edit::bounds_of(&crate::edit::corners_of(rect, angle, rect.center()))
}

// ── The file ───────────────────────────────────────────────────────────────

/// Is this file gzipped? A `.svgz` is refused rather than mangled (see the
/// module docs), and the magic decides it — the extension is a hint, the two
/// bytes are the fact.
pub fn is_compressed(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1f, 0x8b])
}

/// The sentence a compressed drawing is refused with, in one place so the gate
/// and the save cannot say two different things.
pub const COMPRESSED_REFUSAL: &str =
    "A compressed .svgz is view-only — gunzip it to annotate the source";

/// Read `source`, splice the edit into it, and write it to `dest`.
///
/// Temp-then-rename like every other writer in this crate, so an interrupted
/// save can never leave half a document where a whole one used to be.
pub fn save(source: &Path, dest: &Path, edit: &EditDoc) -> Result<u64> {
    let bytes = std::fs::read(source)?;
    if is_compressed(&bytes) {
        return Err(DocError::Refused(COMPRESSED_REFUSAL.into()));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| DocError::Decode("svg: the file is not text".into()))?;
    let out = splice(&text, edit)?;
    let temp = crate::save::temp_sibling(dest);
    if let Err(e) = std::fs::write(&temp, out.as_bytes()) {
        let _ = std::fs::remove_file(&temp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&temp, dest) {
        let _ = std::fs::remove_file(&temp);
        return Err(e.into());
    }
    Ok(std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0))
}

/// A drawing as a picture (§6 M12's Image tab): the document rendered at
/// `scale` times its own size, through the crop, with the marks baked on.
///
/// **The marks are baked rather than spliced-then-rendered**, which is the same
/// choice the model export makes and for the same reason: the still bake is the
/// one piece of code in the app that turns an [`EditDoc`] into pixels, and a
/// second renderer of annotations would be a second thing to keep in agreement
/// with the screen.
pub fn export_image(
    source: &Path,
    edit: &EditDoc,
    scale: u32,
    format: crate::save::Format,
    dest: &Path,
    canceled: &dyn Fn() -> bool,
) -> Result<u64> {
    use resvg::tiny_skia;

    let doc = crate::vector::svg::SvgDoc::open(source)?;
    let view_box = doc.view_box();
    let region = edit
        .crop
        .map(|c| c.clamped_to(view_box))
        .unwrap_or(view_box);
    let k = scale.clamp(1, 16) as f32;
    let w = ((region.width() * k).round() as u32).max(1);
    let h = ((region.height() * k).round() as u32).max(1);
    if w > crate::vector::MAX_RASTER_SIDE || h > crate::vector::MAX_RASTER_SIDE {
        return Err(DocError::Decode(format!(
            "svg: {w}x{h} is past the {} px limit — pick a smaller scale",
            crate::vector::MAX_RASTER_SIDE
        )));
    }
    let mut pixmap = tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| DocError::Decode(format!("svg: cannot allocate {w}x{h}")))?;
    // The crop is a *window* on the drawing, so it is a translation before the
    // scale — and the background stays transparent, because a drawing's
    // transparency is the drawing's (§6 M12: the checker is view state and is
    // never exported).
    doc.render_into(
        &mut pixmap.as_mut(),
        tiny_skia::Transform::from_scale(k, k).pre_translate(-region.x0, -region.y0),
    );
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    // The marks, in the raster's own pixels: the crop has already happened, so
    // what goes to the bake is the annotations shifted into the window and
    // scaled onto it — and no crop, which would otherwise be applied twice.
    let mut baked = EditDoc {
        annots: edit.annots.clone(),
        ..Default::default()
    };
    for annot in &mut baked.annots {
        annot.op.translate(-region.x0, -region.y0);
        annot.op.scale(k);
    }
    crate::save::save_cancellable(
        dest,
        format,
        w,
        h,
        crate::save::Source::Srgb(&rgba),
        crate::still::Orientation::Normal,
        &baked,
        canceled,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::{Annot, Style};
    use crate::vector::VectorDoc;
    use std::path::PathBuf;

    const DOC: &str = r##"<?xml version="1.0"?>
<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100">
  <rect width="200" height="100" fill="#ffffff"/>
  <rect x="10" y="10" width="40" height="20" fill="#000000"/>
</svg>
"##;

    fn style() -> Style {
        Style {
            color: [241, 56, 62, 255],
            width: 4.0,
        }
    }

    fn arrow() -> Annot {
        Annot::always(AnnotOp::Arrow {
            from: Point::new(20.0, 60.0),
            to: Point::new(120.0, 90.0),
            style: style(),
        })
    }

    fn doc_with(ops: Vec<AnnotOp>) -> EditDoc {
        EditDoc {
            annots: ops.into_iter().map(Annot::always).collect(),
            ..Default::default()
        }
    }

    /// Render `text` and report how many pixels are within `tolerance` of
    /// `want`, out of how many were looked at.
    fn render(text: &str, w: u32, h: u32) -> resvg::tiny_skia::Pixmap {
        let options = resvg::usvg::Options {
            fontdb: crate::vector::svg::fonts(),
            ..Default::default()
        };
        let tree = resvg::usvg::Tree::from_data(text.as_bytes(), &options).expect("parse");
        let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h).expect("pixmap");
        pixmap.fill(resvg::tiny_skia::Color::WHITE);
        let size = tree.size();
        let scale = (w as f32 / size.width()).min(h as f32 / size.height());
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        pixmap
    }

    fn pixel(map: &resvg::tiny_skia::Pixmap, x: u32, y: u32) -> [u8; 4] {
        let p = map.pixel(x, y).expect("in bounds").demultiply();
        [p.red(), p.green(), p.blue(), p.alpha()]
    }

    /// An empty document is written as `<svg …/>` by plenty of tools, and it is
    /// the likeliest file for a first mark to land on. The save has to grow it a
    /// closing tag rather than refuse it for not having one.
    #[test]
    fn a_self_closing_root_is_given_a_body_to_hold_the_group() {
        const EMPTY: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100"/>
"##;
        // With nothing to draw, the file is handed back exactly as it was.
        assert_eq!(splice(EMPTY, &EditDoc::default()).expect("splice"), EMPTY);

        let out = splice(EMPTY, &doc_with(vec![arrow().op])).expect("splice");
        assert!(
            !out.contains("/>\n<g"),
            "the root is no longer self-closing"
        );
        assert!(out.contains(&format!("<g id=\"{GROUP_ID}\">")), "{out}");
        assert!(out.trim_end().ends_with("</svg>"), "{out}");
        // And what comes out is a document a renderer accepts.
        render(&out, 200, 100);

        // The same with a crop, which rewrites the root tag on the way past.
        let edit = EditDoc {
            crop: Some(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 100.0,
                y1: 50.0,
            }),
            ..doc_with(vec![arrow().op])
        };
        let out = splice(EMPTY, &edit).expect("splice");
        assert!(out.contains("viewBox=\"0 0 100 50\""), "{out}");
        assert!(out.trim_end().ends_with("</svg>"), "{out}");
        render(&out, 100, 50);
    }

    /// The headline of §6 M12: the saved file **is** the original plus one
    /// group, and the group is where the marks are.
    #[test]
    fn a_saved_drawing_is_the_original_plus_one_group() {
        let out = splice(DOC, &doc_with(vec![arrow().op])).expect("splice");
        // Every line of the original is still in the file, in order.
        let original_body = DOC.trim_end().trim_end_matches("</svg>");
        assert!(
            out.starts_with(original_body),
            "the original text was not kept:\n{out}"
        );
        assert!(out.trim_end().ends_with("</svg>"), "{out}");
        assert_eq!(out.matches(GROUP_ID).count(), 1);
        assert!(out.contains("<path"), "{out}");
        // A group with no marks in it is not written at all.
        let bare = splice(DOC, &EditDoc::default()).expect("splice");
        assert_eq!(bare, DOC);
        // …and a crop with no marks still leaves an existing group standing.
        let cropped = splice(
            &out,
            &EditDoc {
                crop: Some(Rect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 100.0,
                    y1: 50.0,
                }),
                ..Default::default()
            },
        )
        .expect("crop only");
        assert_eq!(cropped.matches(GROUP_ID).count(), 1, "{cropped}");
        assert!(cropped.contains("viewBox=\"0 0 100 50\""), "{cropped}");
    }

    /// Re-saving an already-annotated file replaces the group; it does not
    /// stack a second one on top of it.
    #[test]
    fn re_saving_replaces_the_group_rather_than_stacking_one() {
        let once = splice(DOC, &doc_with(vec![arrow().op])).expect("splice");
        let twice = splice(
            &once,
            &doc_with(vec![AnnotOp::Rect {
                rect: Rect::from_size(40.0, 40.0),
                style: style(),
                angle: 0.0,
            }]),
        )
        .expect("re-splice");
        assert_eq!(twice.matches(GROUP_ID).count(), 1, "{twice}");
        assert!(twice.contains("<rect x=\"0\""), "{twice}");
        assert!(!twice.contains("<path"), "the old arrow survived:\n{twice}");
        // A save with nothing in it leaves the group alone: the session never
        // read those marks, so it is in no position to delete them.
        let empty = splice(&twice, &EditDoc::default()).expect("empty splice");
        assert_eq!(
            empty, twice,
            "an empty save must not strip an existing group"
        );
    }

    /// A crop is a viewBox, and the drawing keeps its scale — the width and
    /// height come down with it.
    #[test]
    fn a_crop_is_a_view_box_and_the_size_follows_it() {
        let edit = EditDoc {
            crop: Some(Rect {
                x0: 50.0,
                y0: 25.0,
                x1: 150.0,
                y1: 75.0,
            }),
            ..Default::default()
        };
        let out = splice(DOC, &edit).expect("splice");
        assert!(out.contains("viewBox=\"50 25 100 50\""), "{out}");
        assert!(out.contains("width=\"100\""), "{out}");
        assert!(out.contains("height=\"50\""), "{out}");
        // The body is untouched: a crop moves the window, never the art.
        assert!(
            out.contains("<rect x=\"10\" y=\"10\" width=\"40\" height=\"20\""),
            "{out}"
        );
        let root = root(&out).expect("root");
        assert_eq!(
            root.view_box,
            Rect {
                x0: 50.0,
                y0: 25.0,
                x1: 150.0,
                y1: 75.0
            }
        );
    }

    /// A file with no `viewBox` is measured by its width and height, and a
    /// crop gives it one.
    #[test]
    fn a_drawing_without_a_view_box_is_measured_by_its_size() {
        let text = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"80\" height=\"40\"></svg>";
        let root = root(text).expect("root");
        assert_eq!(root.view_box, Rect::from_size(80.0, 40.0));
        let out = splice(
            text,
            &EditDoc {
                crop: Some(Rect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 40.0,
                    y1: 20.0,
                }),
                ..Default::default()
            },
        )
        .expect("splice");
        assert!(out.contains("viewBox=\"0 0 40 20\""), "{out}");
        assert!(out.contains("width=\"40\""), "{out}");
    }

    /// The round trip §6 M12 asks for: reopen the saved text, and the ink is
    /// where the marks were.
    #[test]
    fn the_saved_marks_render_where_they_were_drawn() {
        let ops = vec![
            AnnotOp::Rect {
                rect: Rect {
                    x0: 100.0,
                    y0: 20.0,
                    x1: 180.0,
                    y1: 80.0,
                },
                style: style(),
                angle: 0.0,
            },
            arrow().op,
        ];
        let out = splice(DOC, &doc_with(ops)).expect("splice");
        let map = render(&out, 200, 100);
        // The box's own top edge, in the palette's red.
        let on_edge = pixel(&map, 140, 20);
        assert!(
            on_edge[0] > 180 && on_edge[1] < 120,
            "no red on the box edge: {on_edge:?}"
        );
        // And the white the box encloses is still white.
        assert_eq!(pixel(&map, 140, 50), [255, 255, 255, 255]);
    }

    /// The highlight's whole reason for being a blend rather than a wash: what
    /// is under it stays legible. Black under a yellow multiply is still black.
    #[test]
    fn a_highlight_multiplies_rather_than_covers() {
        let out = splice(
            DOC,
            &doc_with(vec![AnnotOp::Highlight {
                // Over the black block at (10,10)-(50,30), and past it.
                rect: Rect {
                    x0: 5.0,
                    y0: 5.0,
                    x1: 90.0,
                    y1: 40.0,
                },
                color: [242, 207, 59, 255],
                angle: 0.0,
            }]),
        )
        .expect("splice");
        assert!(out.contains("mix-blend-mode:multiply"), "{out}");
        let map = render(&out, 200, 100);
        let over_ink = pixel(&map, 30, 20);
        let over_paper = pixel(&map, 70, 20);
        assert!(
            over_ink[0] < 60 && over_ink[1] < 60,
            "the highlight covered the ink instead of multiplying it: {over_ink:?}"
        );
        assert!(
            over_paper[0] > 200 && over_paper[2] < 120,
            "the paper under the highlight is not yellow: {over_paper:?}"
        );
    }

    /// Text lands as a `<text>` element, escaped, on its baseline.
    #[test]
    fn a_note_is_a_text_element_with_its_angle_brackets_escaped() {
        let out = splice(
            DOC,
            &doc_with(vec![AnnotOp::Text {
                at: Point::new(10.0, 50.0),
                text: "a < b & \"c\"".into(),
                color: [22, 22, 22, 255],
                size: 10.0,
            }]),
        )
        .expect("splice");
        assert!(out.contains("&lt; b &amp;"), "{out}");
        assert!(out.contains("y=\"58\""), "the baseline moved: {out}");
        // And it still parses.
        let map = render(&out, 200, 100);
        assert!(map.pixels().iter().any(|p| p.red() < 100));
    }

    /// A note with a character XML does not allow still saves to a file
    /// that parses: the character is left out.
    #[test]
    fn a_note_with_a_control_character_saves_to_an_svg_that_parses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("drawing.svg");
        let dest = dir.path().join("drawing-v1.svg");
        std::fs::write(&source, DOC).expect("write the source");
        let edit = doc_with(vec![AnnotOp::Text {
            at: Point::new(10.0, 50.0),
            text: "bad \u{1} note".into(),
            color: [22, 22, 22, 255],
            size: 10.0,
        }]);
        save(&source, &dest, &edit).expect("saved");
        let out = std::fs::read_to_string(&dest).expect("read the save");
        assert!(!out.contains('\u{1}'), "{out:?}");
        assert!(out.contains("bad  note"), "{out}");
        resvg::usvg::Tree::from_data(out.as_bytes(), &resvg::usvg::Options::default())
            .expect("the saved SVG parses");
    }

    /// A drawn signature is real strokes; a typed one is a picture with its
    /// pixels in the file (§6 M9's precedent).
    #[test]
    fn a_typed_signature_travels_as_a_picture_and_a_drawn_one_as_paths() {
        let drawn = crate::signature::Signature::drawn(
            "hand",
            &[vec![
                Point::new(0.0, 10.0),
                Point::new(30.0, 0.0),
                Point::new(60.0, 10.0),
            ]],
        )
        .expect("drawn");
        let out = splice(
            DOC,
            &doc_with(vec![AnnotOp::Signature {
                rect: Rect {
                    x0: 10.0,
                    y0: 60.0,
                    x1: 90.0,
                    y1: 90.0,
                },
                angle: 0.0,
                ink: drawn.ink.clone(),
                color: [22, 22, 22, 255],
            }]),
        )
        .expect("splice");
        assert!(out.contains("<path"), "{out}");
        assert!(
            !out.contains("data:image"),
            "a drawn signature is not a picture"
        );

        let Some(typed) = crate::signature::Signature::typed("Brian") else {
            eprintln!("skipping: the hand font did not load");
            return;
        };
        let out = splice(
            DOC,
            &doc_with(vec![AnnotOp::Signature {
                rect: Rect {
                    x0: 10.0,
                    y0: 60.0,
                    x1: 90.0,
                    y1: 90.0,
                },
                angle: 0.0,
                ink: typed.ink,
                color: [22, 22, 22, 255],
            }]),
        )
        .expect("splice");
        assert!(out.contains("<image"), "{out}");
        assert!(
            out.contains("href=\"data:image/png;base64,iVBOR"),
            "not a png data uri"
        );
        let map = render(&out, 200, 100);
        assert!(
            map.pixels().iter().any(|p| p.red() < 100 && p.alpha() > 0),
            "the signature raster did not draw"
        );
    }

    #[test]
    fn base64_is_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn a_compressed_drawing_is_refused_in_words() {
        assert!(is_compressed(&[0x1f, 0x8b, 0x08]));
        assert!(!is_compressed(b"<svg"));
        let dir = tempfile::tempdir().expect("tmp");
        let src = dir.path().join("z.svgz");
        std::fs::write(&src, [0x1f, 0x8b, 0x08, 0x00]).expect("write");
        let err = save(&src, &dir.path().join("z-v1.svgz"), &EditDoc::default())
            .expect_err("gzip must be refused");
        assert!(matches!(err, DocError::Refused(_)), "{err}");
        assert!(err.to_string().contains("gunzip"), "{err}");
    }

    /// The whole file path, once: a real fixture, saved, reopened through
    /// resvg, with the viewBox and the ink where §6 M12 says they are.
    #[test]
    fn a_saved_file_reopens_with_its_group_and_its_marks() {
        let dir = tempfile::tempdir().expect("tmp");
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join("o-detail.svg");
        let dest = dir.path().join("o-detail-v1.svg");
        let edit = doc_with(vec![AnnotOp::Arrow {
            from: Point::new(100.0, 400.0),
            to: Point::new(500.0, 420.0),
            style: Style {
                color: [241, 56, 62, 255],
                width: 8.0,
            },
        }]);
        let bytes = save(&source, &dest, &edit).expect("save");
        assert!(bytes > 0);
        let saved = std::fs::read_to_string(&dest).expect("read back");
        let original = std::fs::read_to_string(&source).expect("read source");
        assert!(saved.len() > original.len());
        assert!(saved.contains(GROUP_ID));
        // Everything the original said, it still says.
        for line in original.lines().filter(|l| !l.trim().is_empty()) {
            if line.contains("</svg>") {
                continue;
            }
            assert!(saved.contains(line), "the save lost a line:\n{line}");
        }
        // And it opens as a document whose box is the original's.
        let doc = crate::vector::svg::SvgDoc::open(&dest).expect("reopen");
        assert_eq!(doc.page_size(0), Some((640.0, 480.0)));
        assert_eq!(doc.view_box(), Rect::from_size(640.0, 480.0));
        let page = doc.render(0, 640, 480).expect("render");
        // Red ink, along the arrow's own line and nowhere near it before.
        let red = |x: u32, y: u32| {
            let i = ((y * 640 + x) * 4) as usize;
            page.rgba[i] > 180 && page.rgba[i + 1] < 120
        };
        assert!(
            (398..=422).any(|y| red(300, y)),
            "the arrow is not on the page"
        );
        assert!(!red(300, 200), "there is red where nothing was drawn");
    }

    /// The Image tab (§6 M12): a drawing rendered at a scale, cropped, with
    /// the marks baked into the pixels.
    #[test]
    fn the_image_export_scales_the_drawing_and_bakes_the_marks() {
        let dir = tempfile::tempdir().expect("tmp");
        let source = dir.path().join("d.svg");
        std::fs::write(&source, DOC).expect("write");
        let dest = dir.path().join("d.png");
        let edit = EditDoc {
            annots: vec![Annot::always(AnnotOp::Rect {
                rect: Rect {
                    x0: 100.0,
                    y0: 20.0,
                    x1: 180.0,
                    y1: 80.0,
                },
                style: style(),
                angle: 0.0,
            })],
            crop: Some(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 100.0,
                y1: 50.0,
            }),
            ..Default::default()
        };
        export_image(&source, &edit, 2, crate::save::Format::Png, &dest, &|| {
            false
        })
        .expect("export");
        let img = image::open(&dest).expect("open").to_rgba8();
        // The crop is 100×50 user units at 2× — and the annotation, which is
        // outside the crop, is clipped away with everything else outside it.
        assert_eq!(img.dimensions(), (200, 100));
        // The black block at (10,10)-(50,30) landed at 2×.
        assert_eq!(img.get_pixel(40, 40).0, [0, 0, 0, 255]);

        // And uncropped at 1×, the mark is in the picture.
        let dest = dir.path().join("d-full.png");
        let edit = EditDoc { crop: None, ..edit };
        export_image(&source, &edit, 1, crate::save::Format::Png, &dest, &|| {
            false
        })
        .expect("export");
        let img = image::open(&dest).expect("open").to_rgba8();
        assert_eq!(img.dimensions(), (200, 100));
        let p = img.get_pixel(140, 20).0;
        assert!(
            p[0] > 180 && p[1] < 120,
            "the mark is not in the picture: {p:?}"
        );
    }
}
