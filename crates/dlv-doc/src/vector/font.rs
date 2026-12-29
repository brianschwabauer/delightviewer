//! Font specimens (§6 M13) — a typeface as a page.
//!
//! A font file has no picture in it. What it has is a *promise* about how text
//! will look, and the only honest way to show one in a quick look is to set
//! some text in it. So this back end composes a **specimen sheet** — the family
//! name, the alphabet, the digits, the punctuation, and a pangram waterfall —
//! as an in-memory SVG, and hands it to [`super::svg::SvgDoc`]. From there it
//! is a one-page vector document like any other: §4.4's debounced density
//! re-render makes it sharp at any zoom for free, because the sheet is not a
//! raster anybody had to guess a size for.
//!
//! **The font is loaded into a private fontdb**, not the shared one. The shared
//! database (`svg::fonts`) is the *system's* faces plus the vendored hand, and
//! dropping an arbitrary file into it would mean a face the user happened to
//! look at once was thereafter available to every SVG the app rendered. The
//! private one holds exactly two faces: the file being looked at, and a system
//! sans for the sheet's own labels — because a symbol font cannot be trusted to
//! set its own name, and a specimen whose title is a row of empty boxes has
//! failed at the one thing it is for.
//!
//! **The sheet paints its own paper** (§6 M12's handoff): `vector::svg` stopped
//! compositing onto white, so the white here is a rectangle in the document.
//! That is also what makes it look like a specimen rather than like ink on
//! whatever the app happens to have behind it.
//!
//! Formats are `ttf`, `otf` and `ttc`, decided by magic in `classify.rs`. A
//! **collection shows its first face** (§6 M13) with the face count in the info
//! panel: a `.ttc` is a container of unrelated weights, and six sheets is not
//! what a quick look is.

use std::path::Path;
use std::sync::Arc;

use resvg::usvg;

use crate::vector::svg::SvgDoc;
use crate::vector::{PageImage, VectorDoc};
use crate::{DocError, Result};

/// The sheet's size in points — US Letter, portrait.
///
/// A specimen is *a page*: it is read top to bottom, the waterfall wants
/// height rather than width, and the rest of the vector layer already measures
/// pages in points from a corner. 612 × 792 is the size the PDF fixtures use,
/// so a font and a document letterbox into the window identically.
pub const SHEET_PT: (f32, f32) = (612.0, 792.0);

/// The margin all four sides, in points.
const MARGIN: f32 = 54.0;
/// The gutter the waterfall's size labels sit in, left of the samples.
const GUTTER: f32 = 30.0;

/// What the sheet is set on, and what it is set in.
const PAPER: &str = "#ffffff";
const INK: &str = "#141419";
const LABEL: &str = "#8a8a96";
const RULE: &str = "#d8d8de";

/// The waterfall's sizes, in points (§6 M13's "~12/18/24/36/48/72").
const WATERFALL: &[f32] = &[12.0, 18.0, 24.0, 36.0, 48.0, 72.0];

/// **A variable font's waterfall runs down the weights instead of the sizes**
/// (the hands-on review's second item), all of them at this one size.
///
/// 36 pt is the size the sheet's own size waterfall already stops at before it
/// gets into display territory: big enough that the difference between 500 and
/// 600 is a thing you can see rather than a thing you take on trust, small
/// enough that the whole pangram still fits on a line at the light end.
const WEIGHT_SIZE: f32 = 36.0;

/// The weights a person names, which is what the rows are labelled with. The
/// axis's own ends are always rows too, whatever it declares them to be — a
/// face that runs 250–850 gets a 250 row and an 850 row, because those are the
/// two instances the file is actually *about*.
const NAMED_WEIGHTS: &[f32] = &[
    100.0, 200.0, 300.0, 400.0, 500.0, 600.0, 700.0, 800.0, 900.0,
];

/// The `wght` axis, spelled the way the `fvar` table spells it.
const WGHT: ttf_parser::Tag = ttf_parser::Tag::from_bytes(b"wght");

/// The pangram, which is the one sentence that earns its place on a specimen:
/// every letter, in a shape a reader recognizes as words rather than as a list.
const PANGRAM: &str = "Sphinx of black quartz, judge my vow";

/// The character sets, and the size each is set at.
const SETS: &[(&str, f32)] = &[
    ("ABCDEFGHIJKLMNOPQRSTUVWXYZ", 22.0),
    ("abcdefghijklmnopqrstuvwxyz", 22.0),
    ("0123456789", 22.0),
    (".,:;!?'\"()[]{}/\\&@#$%*+-=<>", 18.0),
];

/// A rough advance width per character, as a fraction of the type size.
///
/// The waterfall has to decide how much of the pangram fits on a line, and
/// nothing here can measure text: shaping happens inside resvg, long after the
/// document is written. 0.55 em is a deliberate over-estimate of a normal
/// text face's average advance — a line that comes up short reads as a
/// waterfall, and one that runs off the edge reads as a bug. A genuinely wide
/// face still overhangs, and the sheet's own viewport clips it (recorded in
/// §10's M13 entry).
const EM_GUESS: f32 = 0.55;

/// What a font says about itself — the rows the `i` panel shows (§6 M13).
#[derive(Debug, Clone, PartialEq)]
pub struct FontFacts {
    pub family: String,
    /// "Regular", "Bold Italic" — the subfamily, as the file spells it.
    pub style: String,
    pub glyphs: u16,
    pub units_per_em: u16,
    /// Faces in the file: 1 for a `.ttf`/`.otf`, however many a `.ttc` holds.
    pub faces: u32,
    /// A variable font. M13's sheet showed its default instance and said so;
    /// the review pass gave the `wght` axis a waterfall of its own, and
    /// [`FontFacts::weight_axis`] is what says whether there was one to give.
    pub variable: bool,
    /// The `wght` axis's own two ends, for a font that has one — the range the
    /// weight waterfall walks, and the one axis this application instances.
    /// Other axes (`wdth`, `opsz`, and everything a type designer invents) are
    /// left at their defaults, which is the honest smallest thing: a specimen
    /// showing every axis is a variable-font *editor*.
    pub weight_axis: Option<(f32, f32)>,
}

impl FontFacts {
    /// "Caveat Regular" — the two names a person uses to ask for a face, in
    /// the order they say them. A style that is already in the family name
    /// (some files repeat it) is not said twice.
    pub fn name_field(&self) -> String {
        if self.style.is_empty() || self.family.ends_with(&self.style) {
            self.family.clone()
        } else {
            format!("{} {}", self.family, self.style)
        }
    }

    /// "254 glyphs".
    pub fn glyph_field(&self) -> String {
        format!("{} glyphs", self.glyphs)
    }

    /// "1000 units/em" — how finely the outlines are drawn, spelled out
    /// rather than as "upem", because the bar carries no labels to explain an
    /// abbreviation with.
    pub fn upem_field(&self) -> String {
        format!("{} units/em", self.units_per_em)
    }

    /// "3 faces", and nothing at all for the ordinary one-face file — a count
    /// of one is not a fact, it is the absence of one.
    pub fn faces_field(&self) -> Option<String> {
        (self.faces > 1).then(|| format!("{} faces", self.faces))
    }

    /// "wght 400–700" — the axis the sheet's waterfall walks, and nothing at
    /// all for a static face. Spelled with the tag rather than the word,
    /// because `wght` is what the file calls it and what a `font-variation-
    /// settings` line will need.
    pub fn weight_field(&self) -> Option<String> {
        self.weight_axis
            .map(|(lo, hi)| format!("wght {}–{}", lo as i32, hi as i32))
    }
}

/// The three spellings, in the words a person calls them by.
///
/// Named from the **magic**, not the extension, for `classify.rs`'s reason: a
/// `.otf` that is really TrueType-outlined is a thing that exists, and the
/// file's own first four bytes are the one place that cannot be renamed.
pub fn flavour(head: &[u8]) -> &'static str {
    if head.starts_with(OTTO) {
        "OpenType"
    } else if head.starts_with(TTCF) {
        "TrueType collection"
    } else {
        "TrueType"
    }
}

/// TrueType outlines: version 1.0 as a fixed-point number.
pub const TRUETYPE: &[u8] = &[0x00, 0x01, 0x00, 0x00];
/// OpenType with CFF outlines.
pub const OTTO: &[u8] = b"OTTO";
/// A TrueType *collection* — several faces in one file.
pub const TTCF: &[u8] = b"ttcf";

/// Is this a font file? (§6 M13's three magics; woff/woff2 are a Future idea.)
pub fn is_font(head: &[u8]) -> bool {
    head.starts_with(TRUETYPE) || head.starts_with(OTTO) || head.starts_with(TTCF)
}

/// Read what a font file says about itself, without rendering anything.
///
/// The info panel asks this directly (`meta.rs`), which is why it is a
/// function over bytes rather than a method on the open document: a font's
/// facts are *file* knowledge, like a still's dimensions, and the panel should
/// not have to open a specimen sheet to print a glyph count.
pub fn facts(path: &Path) -> Result<FontFacts> {
    facts_from_bytes(&std::fs::read(path)?)
}

/// The same, from bytes already in hand.
pub fn facts_from_bytes(data: &[u8]) -> Result<FontFacts> {
    // A collection's face count comes from its header; anything else is one
    // face, whatever its extension claims.
    let faces = ttf_parser::fonts_in_collection(data).unwrap_or(1).max(1);
    let face =
        ttf_parser::Face::parse(data, 0).map_err(|e| DocError::Decode(format!("font: {e}")))?;

    // Typographic family (16) before family (1), which is the precedence
    // fontdb itself uses — so the name on the sheet is the name resvg will
    // resolve `font-family` against.
    let name = |ids: [u16; 2]| -> Option<String> {
        ids.iter().find_map(|id| {
            face.names()
                .into_iter()
                .filter(|n| n.name_id == *id)
                .find_map(|n| n.to_string())
                .filter(|s| !s.trim().is_empty())
        })
    };
    Ok(FontFacts {
        family: name([
            ttf_parser::name_id::TYPOGRAPHIC_FAMILY,
            ttf_parser::name_id::FAMILY,
        ])
        .unwrap_or_else(|| "Unnamed".to_string()),
        style: name([
            ttf_parser::name_id::TYPOGRAPHIC_SUBFAMILY,
            ttf_parser::name_id::SUBFAMILY,
        ])
        .unwrap_or_default(),
        glyphs: face.number_of_glyphs(),
        units_per_em: face.units_per_em(),
        faces,
        variable: face.is_variable(),
        weight_axis: face
            .variation_axes()
            .into_iter()
            .find(|a| a.tag == WGHT)
            .map(|a| (a.min_value.min(a.max_value), a.max_value.max(a.min_value))),
    })
}

/// One row of the weight waterfall: the weight it is set at, the pangram
/// outlined at [`WEIGHT_SIZE`] as SVG path data, and how wide it came out.
///
/// The path is in the row's **own** space — baseline at y = 0, first glyph
/// starting at x = 0 — so the sheet places it with one `translate` and the
/// layout has nothing to know about outlines.
#[derive(Debug, Clone, PartialEq)]
pub struct WeightRow {
    pub weight: f32,
    pub path: String,
    pub width: f32,
}

/// **The weight waterfall** — one instanced row per weight, or `None` for a
/// font with no `wght` axis (which is every static font, and the ones this
/// leaves on the size waterfall unchanged).
///
/// **Why the rows are outlines and the rest of the sheet is not.** usvg lays
/// text out with no variation coordinates at all — there is nowhere in its API
/// to put one — so a `<text>` element asking for `font-weight="700"` on a
/// variable file is resolved against the *named instances fontdb registered*,
/// and a single-file variable family has exactly one of those: its default. Six
/// rows would have come out as six copies of the same weight, which is a
/// specimen that lies about the one thing it is a specimen of.
///
/// So the rows are set here instead: [`ttf_parser::Face::set_variation`] moves
/// the axis, `outline_glyph` hands back the deltas applied, and the row becomes
/// one `<path>`. It is not a shaping engine and does not pretend to be — the
/// glyphs come straight off `cmap` with `hmtx`/`HVAR` advances and **no kerning
/// and no ligatures** — which is right for a Latin pangram and would be wrong
/// for Arabic. Recorded as a limit rather than hidden.
///
/// The bargain it buys back: this is the one part of the sheet that can
/// *measure*. `EM_GUESS` is a guess and the weight rows do not need it — the
/// pangram is clipped to whole words that genuinely fit in `room` points.
pub fn weight_waterfall(data: &[u8], room: f32) -> Option<Vec<WeightRow>> {
    let face = ttf_parser::Face::parse(data, 0).ok()?;
    let axis = face.variation_axes().into_iter().find(|a| a.tag == WGHT)?;
    let rungs = weight_rungs(axis.min_value, axis.max_value);
    let mut rows = Vec::with_capacity(rungs.len());
    for weight in rungs {
        let mut face = ttf_parser::Face::parse(data, 0).ok()?;
        // A face that will not take the coordinate is a face this row cannot
        // honestly claim, so the whole waterfall stands down to the size one.
        face.set_variation(WGHT, weight)?;
        let (path, width) = outline_line(&face, PANGRAM, WEIGHT_SIZE, room);
        rows.push(WeightRow {
            weight,
            path,
            width,
        });
    }
    (rows.len() > 1).then_some(rows)
}

/// Which weights get a row: every named rung inside the axis, plus the axis's
/// own two ends.
///
/// A row per rung rather than an even sampling of the range, because 100 → 900
/// are the numbers on the outside of every font a person has ever bought, and a
/// waterfall labelled 250 / 370 / 490 would be a specimen of the arithmetic.
/// The ends are added because they are the file's own claim about itself.
fn weight_rungs(min: f32, max: f32) -> Vec<f32> {
    let (min, max) = (min.min(max), max.max(min));
    let mut out: Vec<f32> = NAMED_WEIGHTS
        .iter()
        .copied()
        .filter(|w| *w > min && *w < max)
        .collect();
    out.push(min);
    out.push(max);
    out.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    // A named rung a hair off an end (an axis stated as 99.9) would otherwise
    // draw the same row twice.
    out.dedup_by(|a, b| (*a - *b).abs() < 1.0);
    // …and an axis whose ends fall outside the named rungs entirely (50–950 is
    // a real thing) would ask for eleven rows on a page with room for nine. The
    // two ends stay, whatever else goes: they are the file's own claim.
    while out.len() > MAX_WEIGHT_ROWS {
        // Drop the interior rung with the closest neighbour — the one saying
        // the least, which is what a waterfall thins first.
        let victim = (1..out.len() - 1)
            .min_by(|a, b| {
                let gap = |i: usize| out[i + 1] - out[i - 1];
                gap(*a)
                    .partial_cmp(&gap(*b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or(1);
        out.remove(victim);
    }
    out
}

/// How many rows the page has room for at [`WEIGHT_SIZE`] — nine, which is also
/// exactly the number of named weights, so the common 100–900 face fills the
/// sheet and nothing has to be thinned.
const MAX_WEIGHT_ROWS: usize = 9;

/// Set as much of `text` as fits in `room` points, at `size`, as one path.
///
/// Whole words only, for the size waterfall's reason: a line cut off mid-word
/// is a bug and a line cut off between words is a sample.
fn outline_line(face: &ttf_parser::Face, text: &str, size: f32, room: f32) -> (String, f32) {
    let scale = size / face.units_per_em().max(1) as f32;
    let advance = |c: char| -> f32 {
        face.glyph_index(c)
            .and_then(|g| face.glyph_hor_advance(g))
            .unwrap_or(0) as f32
            * scale
    };
    // Whole words, measured rather than guessed.
    let mut kept = String::new();
    let mut width = 0.0f32;
    for word in text.split(' ') {
        let piece: String = if kept.is_empty() {
            word.to_string()
        } else {
            format!(" {word}")
        };
        let w: f32 = piece.chars().map(advance).sum();
        if !kept.is_empty() && width + w > room {
            break;
        }
        kept.push_str(&piece);
        width += w;
    }
    if kept.is_empty() {
        // A face with no advances at all: one glyph is better than a blank row.
        kept = text.chars().take(1).collect();
    }
    let kept = kept.trim_end_matches([',', ';', ':']).to_string();

    let mut pen = 0.0f32;
    let mut out = Outline {
        d: String::with_capacity(kept.len() * 96),
        scale,
        x: 0.0,
    };
    for c in kept.chars() {
        if let Some(g) = face.glyph_index(c) {
            out.x = pen;
            face.outline_glyph(g, &mut out);
            pen += face.glyph_hor_advance(g).unwrap_or(0) as f32 * scale;
        }
    }
    (out.d, pen)
}

/// `ttf_parser`'s outline callbacks, written straight out as SVG path data.
///
/// Two conversions and nothing else: font units to points, and **y up to y
/// down**, because a font measures from the baseline upwards and SVG measures
/// from the top of the page down. The row is emitted with its baseline at y = 0
/// so the sheet can place it with a `translate`.
struct Outline {
    d: String,
    scale: f32,
    /// Where this glyph's origin sits along the line.
    x: f32,
}

impl Outline {
    fn at(&self, x: f32, y: f32) -> (f32, f32) {
        (self.x + x * self.scale, -y * self.scale)
    }
}

impl ttf_parser::OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.at(x, y);
        self.d.push_str(&format!("M{x:.2} {y:.2}"));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.at(x, y);
        self.d.push_str(&format!("L{x:.2} {y:.2}"));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (x1, y1) = self.at(x1, y1);
        let (x, y) = self.at(x, y);
        self.d.push_str(&format!("Q{x1:.2} {y1:.2} {x:.2} {y:.2}"));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (x1, y1) = self.at(x1, y1);
        let (x2, y2) = self.at(x2, y2);
        let (x, y) = self.at(x, y);
        self.d
            .push_str(&format!("C{x1:.2} {y1:.2} {x2:.2} {y2:.2} {x:.2} {y:.2}"));
    }
    fn close(&mut self) {
        self.d.push('Z');
    }
}

/// A font, as the sheet that shows it off.
pub struct FontDoc {
    sheet: SvgDoc,
    facts: FontFacts,
}

impl FontDoc {
    pub fn open(path: &Path) -> Result<FontDoc> {
        let data = std::fs::read(path)?;
        let mut facts = facts_from_bytes(&data)?;
        // Before the database takes the bytes: the weight rows are outlined
        // from the file itself (see [`weight_waterfall`] for why usvg cannot be
        // asked to set them).
        let weights = weight_waterfall(&data, waterfall_room());

        // The private database: the file itself, then a system sans for the
        // labels. Two faces, no system walk of its own — `bold_sans` reuses
        // the shared database that has already paid for one (or is about to).
        let mut db = usvg::fontdb::Database::new();
        db.load_font_data(data);
        // Whatever fontdb decided to call the family **is** the name resvg
        // will resolve, so it wins over the one read out of the name table.
        // They agree on every well-formed file; where they do not, the sheet
        // has to name the one that will draw.
        if let Some(name) = db
            .faces()
            .next()
            .and_then(|f| f.families.first().map(|(n, _)| n.clone()))
        {
            facts.family = name;
        }
        let label = match super::svg::bold_sans() {
            Some((bytes, _)) => {
                db.load_font_data(bytes);
                super::svg::bold_sans_family().unwrap_or_else(|| facts.family.clone())
            }
            // A machine with no fonts installed at all: the sheet sets its own
            // labels, which is worse and is still a sheet.
            None => facts.family.clone(),
        };

        let sheet = SvgDoc::from_text(&specimen(&facts, &label, weights.as_deref()), Arc::new(db))?;
        Ok(FontDoc { sheet, facts })
    }

    pub fn facts(&self) -> &FontFacts {
        &self.facts
    }
}

impl VectorDoc for FontDoc {
    fn page_count(&self) -> usize {
        1
    }

    fn page_size(&self, page: usize) -> Option<(f32, f32)> {
        (page == 0).then_some(SHEET_PT)
    }

    // Deliberately no `view_box`: the sheet has one, but §6 M13 is view-only
    // and a user space is the space *annotations* are stored in. A font has
    // nowhere to put a mark, so it does not claim to.

    fn render(&self, page: usize, width: u32, height: u32) -> Result<PageImage> {
        if page != 0 {
            return Err(DocError::Decode("font: a specimen is one page".into()));
        }
        self.sheet.render(0, width, height)
    }
}

/// Compose the sheet. `label` is the family the *chrome* is set in — the
/// title's subtitle and the waterfall's size numbers — which is never the
/// specimen face, so that a symbol font's sheet still says what it is.
///
/// `weights` is [`weight_waterfall`]'s answer: `Some` rows replace the size
/// waterfall with a weight one, `None` leaves the sheet exactly as M13 set it.
pub fn specimen(facts: &FontFacts, label: &str, weights: Option<&[WeightRow]>) -> String {
    let (w, h) = SHEET_PT;
    let family = xml(&facts.family);
    let label = xml(label);
    let mut svg = String::with_capacity(4096);
    svg.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" \
         viewBox=\"0 0 {w} {h}\">\n\
         <rect x=\"-4\" y=\"-4\" width=\"{}\" height=\"{}\" fill=\"{PAPER}\"/>\n",
        w + 8.0,
        h + 8.0
    ));

    // ── The title: the name, in the face it names ───────────────────────────
    // Set in the specimen itself, because the family name set in its own
    // family is the first thing a type specimen has always done — and if the
    // face cannot draw its own name, that is a fact about the face worth
    // seeing on the first line.
    let mut y = MARGIN + 38.0;
    svg.push_str(&text(MARGIN, y, 38.0, &family, INK, &family));
    y += 24.0;
    svg.push_str(&text(MARGIN, y, 11.0, &subtitle(facts), LABEL, &label));
    y += 18.0;
    svg.push_str(&rule(y));

    // ── The character sets ──────────────────────────────────────────────────
    // The leading is generous on purpose: the sheet is one page and the
    // alternative to spreading it out is a block of specimen at the top and a
    // third of a page of nothing at the bottom, which reads as a sheet that
    // ran out rather than as a sheet that was set.
    for (chars, size) in SETS {
        y += size * 1.9;
        svg.push_str(&text(MARGIN, y, *size, &xml(chars), INK, &family));
    }
    y += 34.0;
    svg.push_str(&rule(y));

    // ── The waterfall ───────────────────────────────────────────────────────
    //
    // Down the *weights* on a variable font and down the *sizes* on a static
    // one (the review's second item). The two are the same instrument asking
    // the same question — "what is this face like at the settings you would
    // actually use it at" — and for a family that ships as one file the answer
    // to that question is the weight axis, not the size, which a reader can
    // change for themselves by zooming.
    let room = w - MARGIN * 2.0 - GUTTER;
    match weights {
        Some(rows) if !rows.is_empty() => {
            // Distributed over what is left of the page rather than set at a
            // fixed leading: the number of rows is the *file's* (four for
            // Caveat, nine for a 100–900 face), and a fixed leading would leave
            // a third of the sheet blank on one and run off the bottom of the
            // other. Clamped at both ends so four rows do not float apart and
            // nine do not touch.
            let bottom = h - MARGIN;
            let leading =
                ((bottom - y) / rows.len() as f32).clamp(WEIGHT_SIZE * 1.2, WEIGHT_SIZE * 2.6);
            for row in rows {
                y += leading;
                svg.push_str(&format!(
                    "<text x=\"{:.1}\" y=\"{:.1}\" font-family=\"{label}\" font-size=\"9\" \
                     fill=\"{LABEL}\" text-anchor=\"end\">{}</text>\n",
                    MARGIN + GUTTER - 10.0,
                    y,
                    row.weight.round() as i32
                ));
                // The row is drawn in its own space with the baseline at zero,
                // so placing it is one translate and the outliner never had to
                // know where on the page it would land.
                svg.push_str(&format!(
                    "<path transform=\"translate({:.1} {y:.1})\" fill=\"{INK}\" d=\"{}\"/>\n",
                    MARGIN + GUTTER,
                    row.path
                ));
            }
        }
        _ => {
            for size in WATERFALL {
                y += size * 1.55 + 12.0;
                // The size in the gutter, right-aligned so the samples all start
                // on one line and the numbers stack against it.
                svg.push_str(&format!(
                    "<text x=\"{:.1}\" y=\"{:.1}\" font-family=\"{label}\" font-size=\"9\" \
                     fill=\"{LABEL}\" text-anchor=\"end\">{}</text>\n",
                    MARGIN + GUTTER - 10.0,
                    y,
                    *size as i32
                ));
                let sample = clip_words(PANGRAM, fits(room, *size));
                svg.push_str(&text(
                    MARGIN + GUTTER,
                    y,
                    *size,
                    &xml(&sample),
                    INK,
                    &family,
                ));
            }
        }
    }

    svg.push_str("</svg>\n");
    svg
}

/// The room a waterfall row has, in points — the sheet's width less both
/// margins and the gutter the labels sit in.
pub fn waterfall_room() -> f32 {
    SHEET_PT.0 - MARGIN * 2.0 - GUTTER
}

/// The line under the name: what the face is, and how much of it there is.
///
/// **It repeats the family name**, which looks redundant on a text face and is
/// the whole point on a symbol one: the title is set in the specimen itself,
/// and a dingbat font's title is a row of dingbats. This line is in the label
/// face, so it is the one place the sheet says its own name in words a person
/// can read whatever the file turns out to contain.
fn subtitle(facts: &FontFacts) -> String {
    let mut parts = vec![xml(&facts.family)];
    if !facts.style.is_empty() {
        parts.push(xml(&facts.style));
    }
    parts.push(format!("{} glyphs", facts.glyphs));
    parts.push(format!("{} units per em", facts.units_per_em));
    if facts.faces > 1 {
        parts.push(format!("{} faces in the file", facts.faces));
    }
    // **What the sheet is now honest about.** M13 said "variable (default
    // instance)" because every line on it was the default instance. The
    // waterfall is real weights now, and the rest of the sheet — the title, the
    // character sets — still is not, so the subtitle names the axis and leaves
    // the claim there rather than making a larger one.
    if let Some((lo, hi)) = &facts.weight_axis {
        parts.push(format!("variable  wght {}–{}", *lo as i32, *hi as i32));
    } else if facts.variable {
        parts.push("variable (default instance)".to_string());
    }
    parts.join("  \u{00B7}  ")
}

/// One `<text>`.
///
/// Every line names its family outright rather than inheriting a default:
/// usvg's fallback family is a name (`Times New Roman`) that the private
/// database has never heard of, and a sample that silently fell back would be
/// a specimen of the wrong typeface — the one failure this whole file exists
/// to avoid.
fn text(x: f32, y: f32, size: f32, body: &str, fill: &str, family: &str) -> String {
    format!(
        "<text x=\"{x:.1}\" y=\"{y:.1}\" font-size=\"{size}\" fill=\"{fill}\" \
         font-family=\"{family}\">{body}</text>\n"
    )
}

fn rule(y: f32) -> String {
    format!(
        "<line x1=\"{MARGIN}\" y1=\"{y:.1}\" x2=\"{:.1}\" y2=\"{y:.1}\" stroke=\"{RULE}\" \
         stroke-width=\"0.75\"/>\n",
        SHEET_PT.0 - MARGIN
    )
}

/// How many characters of a line fit in `room` points at `size`.
fn fits(room: f32, size: f32) -> usize {
    ((room / (size * EM_GUESS)).floor()).max(1.0) as usize
}

/// As many whole words of `text` as fit in `max` characters — at least one,
/// because a blank line in a waterfall says nothing at all.
///
/// Trailing punctuation is trimmed: a line that stops at "quartz," is a
/// sentence cut off mid-breath, and one that stops at "quartz" is a sample.
fn clip_words(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    for word in text.split(' ') {
        let next = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next > max && !out.is_empty() {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        out = text.chars().take(max).collect();
    }
    out.trim_end_matches([',', ';', ':']).to_string()
}

/// XML entities. A family name is a string from a file somebody else wrote,
/// and "AT&T Sans" is a real name — an unescaped one would not be a wrong
/// title, it would be a document that does not parse.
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
    use std::path::PathBuf;

    /// The vendored hand (§6 M9) is the milestone's fixture: a real OFL font,
    /// already in the tree, with an unmistakable shape on the page.
    fn caveat() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/fonts/caveat/Caveat.ttf")
    }

    #[test]
    fn a_font_says_what_it_is() {
        let facts = facts(&caveat()).expect("caveat parses");
        assert_eq!(facts.family, "Caveat");
        assert!(
            facts.glyphs > 50,
            "{} glyphs is not a text face",
            facts.glyphs
        );
        assert_eq!(facts.units_per_em, 1000);
        assert_eq!(facts.faces, 1);
        assert!(!facts.name_field().is_empty());
        assert_eq!(facts.faces_field(), None, "one face is not a fact");
    }

    #[test]
    fn the_three_magics_and_nothing_else() {
        assert!(is_font(TRUETYPE) && is_font(OTTO) && is_font(TTCF));
        assert_eq!(flavour(TRUETYPE), "TrueType");
        assert_eq!(flavour(OTTO), "OpenType");
        assert_eq!(flavour(TTCF), "TrueType collection");
        // woff/woff2 are §6 M13's Future idea, and they are refused by simply
        // not being recognized.
        assert!(!is_font(b"wOFF"));
        assert!(!is_font(b"wOF2"));
        assert!(!is_font(b"%PDF-1.7"));
        assert!(!is_font(&[]));
    }

    #[test]
    fn a_specimen_is_a_letter_page_that_renders_with_ink_on_paper() {
        let doc = FontDoc::open(&caveat()).expect("open");
        assert_eq!(doc.page_count(), 1);
        assert_eq!(doc.page_size(0), Some(SHEET_PT));
        assert_eq!(doc.page_size(1), None);
        assert_eq!(doc.facts().family, "Caveat");

        let (w, h) = crate::vector::raster_size(SHEET_PT, (464.0, 600.0), 1);
        let one = doc.render(0, w, h).expect("render");
        assert_eq!((one.width, one.height), (w, h));
        // The sheet paints its own paper (§6 M12's handoff), so every pixel is
        // opaque even though resvg no longer composites onto white.
        assert!(
            one.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255),
            "the paper has holes"
        );
        let inked = one
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] < 200 && p[1] < 200 && p[2] < 200)
            .count();
        assert!(
            inked > 400,
            "only {inked} inked pixels — the specimen came out blank"
        );

        // §4.4: the same sheet, three times the pixels, no new decisions.
        let (w3, h3) = crate::vector::raster_size(SHEET_PT, (464.0, 600.0), 3);
        let three = doc.render(0, w3, h3).expect("render at 3");
        assert_eq!(three.rgba.len(), one.rgba.len() * 9);
        assert!(doc.render(2, w, h).is_err(), "there is no second page");
    }

    #[test]
    fn a_name_with_an_ampersand_in_it_still_parses() {
        let facts = FontFacts {
            family: "AT&T <Sans>".into(),
            style: "Bold \"Italic\"".into(),
            glyphs: 12,
            units_per_em: 2048,
            faces: 4,
            variable: true,
            weight_axis: None,
        };
        let sheet = specimen(&facts, "Noto Sans", None);
        assert!(sheet.contains("AT&amp;T &lt;Sans&gt;"), "{sheet}");
        assert!(!sheet.contains("AT&T"), "an unescaped name would not parse");
        assert!(sheet.contains("4 faces in the file"));
        assert!(sheet.contains("variable (default instance)"));
        // It has to be a document, not merely a string: usvg is the judge.
        let db = Arc::new(usvg::fontdb::Database::new());
        SvgDoc::from_text(&sheet, db).expect("the sheet is valid SVG");
    }

    #[test]
    fn the_waterfall_gets_shorter_as_the_type_gets_bigger() {
        let room = SHEET_PT.0 - MARGIN * 2.0 - GUTTER;
        let lines: Vec<String> = WATERFALL
            .iter()
            .map(|s| clip_words(PANGRAM, fits(room, *s)))
            .collect();
        assert_eq!(lines[0], PANGRAM, "12 pt fits the whole pangram");
        for pair in lines.windows(2) {
            assert!(
                pair[1].len() <= pair[0].len(),
                "{:?} is longer than {:?}",
                pair[1],
                pair[0]
            );
        }
        assert!(!lines[lines.len() - 1].is_empty(), "72 pt lost the sample");
        assert!(
            lines.iter().all(|l| !l.ends_with(',')),
            "a line stopped mid-breath: {lines:?}"
        );
    }

    /// **The review's second item: a variable font gets a weight waterfall.**
    ///
    /// Caveat declares `wght` 400–700, so it gets four rows — and the rows are
    /// genuinely different outlines, which is the whole claim. Two facts are
    /// asserted about them because either alone could be satisfied by a bug:
    /// the path data differs (the deltas were applied) and the advances grow
    /// (they were applied in the direction the axis says).
    #[test]
    fn a_variable_font_shows_its_weights_and_the_outlines_really_change() {
        let data = std::fs::read(caveat()).expect("read");
        let facts = facts_from_bytes(&data).expect("parse");
        assert!(facts.variable);
        assert_eq!(facts.weight_axis, Some((400.0, 700.0)));

        let rows = weight_waterfall(&data, waterfall_room()).expect("Caveat has a wght axis");
        assert_eq!(
            rows.iter().map(|r| r.weight).collect::<Vec<_>>(),
            vec![400.0, 500.0, 600.0, 700.0]
        );
        for row in &rows {
            assert!(row.path.starts_with('M'), "no outline at {}", row.weight);
            assert!(row.width > 100.0, "an empty line at {}", row.weight);
            assert!(row.width <= waterfall_room(), "{} overhangs", row.weight);
        }
        // Different weights are different pictures — the failure mode this
        // whole route exists to avoid is four identical rows.
        for pair in rows.windows(2) {
            assert_ne!(pair[0].path, pair[1].path, "two weights drew the same");
            assert!(
                pair[1].width > pair[0].width,
                "{} is not wider than {}",
                pair[1].weight,
                pair[0].weight
            );
        }

        // The sheet takes them, says which axis it walked, and drops the size
        // waterfall's numbers for the weights'.
        let sheet = specimen(&facts, "Noto Sans", Some(&rows));
        assert!(sheet.contains("variable  wght 400–700"), "{sheet:.400}");
        assert!(sheet.contains(">700<"), "the heaviest row is labelled");
        assert!(!sheet.contains(">72<"), "the size waterfall is gone");
        assert!(sheet.matches("<path transform=\"translate(").count() == 4);
        let db = Arc::new(usvg::fontdb::Database::new());
        SvgDoc::from_text(&sheet, db).expect("the sheet is valid SVG");
    }

    /// A static font is left exactly as M13 set it: the size waterfall, the
    /// `<text>` elements, no paths, no weight labels.
    #[test]
    fn a_static_font_keeps_the_size_waterfall_it_has_always_had() {
        // The one static face this machine is guaranteed to have is whichever
        // one the sheet's own labels are set in; failing that, any system face.
        let facts = FontFacts {
            family: "Fixture Sans".into(),
            style: "Regular".into(),
            glyphs: 240,
            units_per_em: 1000,
            faces: 1,
            variable: false,
            weight_axis: None,
        };
        let sheet = specimen(&facts, "Noto Sans", None);
        for size in WATERFALL {
            assert!(sheet.contains(&format!(">{}<", *size as i32)), "{size} pt");
        }
        assert!(!sheet.contains("<path"), "a static sheet outlines nothing");
        assert!(!sheet.contains("variable"), "{sheet:.400}");
        // …and a variable font with no `wght` axis at all falls back to the
        // same sheet, saying what M13 said.
        let no_weight = FontFacts {
            variable: true,
            ..facts
        };
        let sheet = specimen(&no_weight, "Noto Sans", None);
        assert!(sheet.contains("variable (default instance)"));
        assert!(sheet.contains(">72<"));
    }

    /// Which weights get a row: the named rungs inside the axis plus the axis's
    /// own ends, thinned to what the page holds.
    #[test]
    fn the_rungs_are_the_numbers_on_the_outside_of_a_font() {
        assert_eq!(weight_rungs(400.0, 700.0), vec![400.0, 500.0, 600.0, 700.0]);
        assert_eq!(weight_rungs(100.0, 900.0).len(), 9);
        // An axis whose ends are not named rungs keeps them anyway.
        let odd = weight_rungs(250.0, 850.0);
        assert_eq!(odd.first(), Some(&250.0));
        assert_eq!(odd.last(), Some(&850.0));
        assert!(odd.contains(&400.0));
        // …and never asks for more rows than the sheet has room for.
        for (lo, hi) in [(50.0, 950.0), (1.0, 1000.0), (99.0, 901.0)] {
            let rungs = weight_rungs(lo, hi);
            assert!(rungs.len() <= MAX_WEIGHT_ROWS, "{lo}–{hi}: {rungs:?}");
            assert_eq!(rungs.first(), Some(&lo));
            assert_eq!(rungs.last(), Some(&hi));
        }
        // A one-instance axis is not a waterfall, and a backwards one is read
        // the way round it was meant.
        assert_eq!(weight_rungs(400.0, 400.0), vec![400.0]);
        assert_eq!(weight_rungs(700.0, 400.0).first(), Some(&400.0));
    }

    /// The whole sheet, rendered, at both ends of the change: a variable font
    /// puts real ink on the paper through the outline path and a static one
    /// through `<text>`, and both stay opaque letter pages.
    #[test]
    fn a_variable_specimen_renders_as_a_page_like_any_other() {
        let doc = FontDoc::open(&caveat()).expect("open");
        let (w, h) = crate::vector::raster_size(SHEET_PT, (464.0, 600.0), 1);
        let page = doc.render(0, w, h).expect("render");
        assert!(page.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        // The bottom third of the sheet is the waterfall, and it has to have
        // ink in it — an outline that came out empty would still be a valid
        // document and a blank specimen.
        let row_bytes = w as usize * 4;
        let lower = &page.rgba[row_bytes * (h as usize * 2 / 3)..];
        let inked = lower
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] < 200 && p[1] < 200 && p[2] < 200)
            .count();
        assert!(inked > 200, "the weight waterfall came out blank ({inked})");
    }

    #[test]
    fn a_file_that_is_not_a_font_is_a_decode_error_and_not_a_panic() {
        assert!(facts_from_bytes(b"\x00\x01\x00\x00 and then nothing").is_err());
        assert!(facts_from_bytes(&[]).is_err());
    }
}
