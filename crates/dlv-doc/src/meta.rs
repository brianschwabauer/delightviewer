//! Everything the info panel (`i`, §5) shows about a file, gathered
//! headlessly so the app layer only has to lay it out.
//!
//! This is not in §3's file list for `dlv-doc`; it is here rather than in
//! `dlv-app/ui/info.rs` because it is all *file* knowledge — format, EXIF,
//! stat — and because `kamadak-exif` is already a `dlv-doc` dependency. The
//! panel that draws it stays in the app layer.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::classify::{sniff, DocKind, Family};

/// One labeled row of the info panel.
pub type Row = (String, String);

/// The mark on a **modification** time, when a file's two stamps differ: a
/// clockwise open-circle arrow, which already means "revised" wherever it
/// appears.
///
/// **One mark, not two.** The creation date is left bare, because it is the
/// same thing the single-stamp case already prints — *the file's date* — and
/// this says "…and it was changed again here". Marking both would mean picking
/// a second symbol that sits beside this one at the same weight, and egui has
/// no such pair: the handful of marks its font can draw at all come from an
/// icon fallback face whose rings and asterisks are far heavier than its
/// arrows, so any pairing reads as one bold blob next to one hairline. One
/// mark also means one thing to learn.
///
/// Public so the app layer's glyph-coverage test can check it against the font
/// it will be drawn in — a missing glyph here is a tofu box on the info bar,
/// which is what this replaced.
pub const EDITED_MARK: &str = "\u{21BB}";

/// A file's metadata, ready to render.
///
/// **It arrives in two halves** (2026-08-10). Everything a `stat` and one head
/// read can answer — the name, the format, the size, the dates — is
/// microseconds and comes back first ([`Meta::read_cheap`]); the EXIF parse, a
/// font's face table and the one ffmpeg probe that is left are the *expensive*
/// half ([`RichMeta`]) and land on top of it a moment later ([`Meta::merge`]).
///
/// The reason is a flash. The info bar used to be drawn only when a whole
/// `Meta` existed, and a whole `Meta` for a 60 MB camera RAW is tens of
/// milliseconds of EXIF — so every arrow key blanked the bar for a frame or
/// three, on exactly the files whose facts somebody had the bar up *for*. The
/// bar can print six of its eight fields off a `stat`, so now it does.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub path: PathBuf,
    pub file_name: String,
    /// Human format name ("PNG", "JPEG", "AVIF"), or the codec for A/V.
    ///
    /// Empty only for a container no magic sniffer names and that nobody has
    /// yet said what it is — an A/V file whose cheap half has landed and whose
    /// document has not (see [`Meta::with_doc`]).
    pub format: String,
    /// What the head bytes said the file is. Kept because the expensive half is
    /// decided by it — a font has a face to parse and a JPEG has EXIF, and
    /// neither has the other — and re-sniffing to find out would be the second
    /// opinion [`head_of`] exists to prevent.
    pub family: Family,
    /// Has the expensive half landed yet? The bar does not care (a missing
    /// field is a field it does not draw), but the cache does: a cheap-only
    /// entry is one that still owes an EXIF read.
    pub rich: bool,
    pub size_bytes: u64,
    pub dimensions: Option<(u32, u32)>,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    /// Selected EXIF fields, in the order they should be shown. Empty when the
    /// file carries none, which is most files.
    pub exif: Vec<Row>,
    /// True when [`Meta::dimensions`] is the size of an **embedded preview**
    /// rather than of the picture the file is nominally of — a camera RAW
    /// (§6 M10).
    ///
    /// It has to be said, because the number is otherwise a lie of exactly the
    /// kind a photographer would act on: a 45-megapixel RAW whose preview is
    /// 1620 × 1080 would report a small picture, and the honest answer is not
    /// a different number but a different label.
    pub preview_dimensions: bool,
    /// What a 3D model turned out to be (§6 M11) — filled in by the app, which
    /// is the only place that has the parsed mesh.
    ///
    /// It rides beside `dimensions` rather than inside it because a model's
    /// size is **three** numbers in millimeters and every other file's is two
    /// in pixels, and a field that meant either would be a field nothing could
    /// format without asking what it was first.
    pub model: Option<ModelFacts>,
    /// What a G-code toolpath turned out to be (§6 M14) — filled in by the app
    /// beside `model`, and for the same reason: the file is already parsed.
    ///
    /// A print's facts are a different set from a mesh's, which is why it is a
    /// second field rather than more `Option`s inside [`ModelFacts`]: a
    /// toolpath has no triangles and is never watertight, and a mesh has no
    /// layers and no print time.
    pub gcode: Option<GcodeSummary>,
    /// What a font file says about itself (§6 M13) — read here, not passed in
    /// like the model's facts, because a typeface's facts are **file**
    /// knowledge exactly as its size and dates are: nothing has to be decoded,
    /// drawn or opened first, so the panel should not have to be handed them.
    pub font: Option<crate::vector::font::FontFacts>,
    /// The color profile the decoded picture declared, when it is not sRGB
    /// (`Still::profile`). Filled in by the app, which has the decode.
    pub profile: Option<String>,
}

/// The mesh facts the `i` bar reports (§6 M11), in the units it prints them in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelFacts {
    pub size_mm: (f32, f32, f32),
    pub triangles: usize,
    pub watertight: bool,
    /// `None` unless the mesh is watertight — an open shell has no inside, and
    /// a number for one would be a number someone might buy filament by.
    pub volume_cm3: Option<f64>,
    /// Grams of PLA at [`crate::model::PLA_DENSITY`], solid. `None` with the
    /// volume.
    pub pla_grams: Option<f64>,
    /// Grams of PETG, the other filament anyone prints in.
    pub petg_grams: Option<f64>,
    /// Did the file *say* what unit it was in (3MF), or is millimeter the
    /// printing convention standing in for silence (STL/OBJ/PLY)?
    pub unit_assumed: bool,
}

/// The toolpath facts the `i` bar reports (§6 M14): what the *file* measures,
/// and what the slicer said about it in its comments.
#[derive(Debug, Clone, PartialEq)]
pub struct GcodeSummary {
    pub size_mm: (f32, f32, f32),
    pub layers: usize,
    /// The layer height, declared by the slicer or measured off the moves.
    pub layer_height_mm: Option<f32>,
    /// The moves that actually put filament down — a print's "triangle count".
    pub extrusions: usize,
    pub facts: crate::gcode::GcodeFacts,
}

impl GcodeSummary {
    /// The bar's dimension field, the mesh's rule exactly.
    pub fn size_field(&self) -> String {
        let (x, y, z) = self.size_mm;
        format!("{} × {} × {} mm", round_mm(x), round_mm(y), round_mm(z))
    }

    /// "148 layers · 0.20 mm" — the two numbers a print is discussed by, in one
    /// field because neither means much without the other.
    pub fn layer_field(&self) -> String {
        match self.layer_height_mm {
            Some(h) => format!("{} layers · {h:.2} mm", grouped(self.layers)),
            None => format!("{} layers", grouped(self.layers)),
        }
    }

    /// What the slicer claimed the print costs — filament, then time, and only
    /// what the file actually said.
    pub fn estimate_field(&self) -> Option<String> {
        let filament = self.facts.filament_field();
        match (filament, self.facts.print_time.clone()) {
            (Some(f), Some(t)) => Some(format!("{f} · {t}")),
            (Some(f), None) => Some(f),
            (None, Some(t)) => Some(t),
            (None, None) => None,
        }
    }
}

impl ModelFacts {
    /// The bar's dimension field: three numbers and the unit, once.
    pub fn size_field(&self) -> String {
        let (x, y, z) = self.size_mm;
        format!("{} × {} × {} mm", round_mm(x), round_mm(y), round_mm(z))
    }

    /// "12 triangles" / "12 480 triangles" — a count with a thin space every
    /// three digits, because a six-digit run is unreadable at 13.5 px.
    pub fn triangle_field(&self) -> String {
        format!("{} triangles", grouped(self.triangles))
    }

    /// "watertight" or "not watertight" — the one fact a print depends on, and
    /// the reason it is a word rather than a number.
    pub fn watertight_field(&self) -> &'static str {
        if self.watertight {
            "watertight"
        } else {
            "not watertight"
        }
    }

    /// "8.0 cm³ · 9.9 g PLA", or nothing when there is no inside to measure.
    pub fn volume_field(&self) -> Option<String> {
        let volume = self.volume_cm3?;
        let grams = self.pla_grams?;
        Some(format!("{volume:.1} cm³ · {grams:.1} g PLA"))
    }
}

/// One decimal below 100 mm, none above — the same rule `human_size` uses, and
/// the precision a printed part is actually discussed at.
fn round_mm(v: f32) -> String {
    if v.abs() < 100.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    }
}

/// Digits in groups of three, separated by a thin space (U+2009).
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('\u{2009}');
        }
        out.push(c);
    }
    out
}

/// The half of a file's facts that costs real work to learn, kept apart from
/// the half that does not.
///
/// Everything in here opens the file again and reads more than its head: the
/// EXIF reader takes a TIFF-based RAW into memory *whole* to find its way
/// around it, a font's facts are a table parse, and a container no sniffer
/// recognized is an ffmpeg probe. None of it is knowable in microseconds and
/// none of it is needed to draw the bar's first six fields — so it travels on
/// its own and lands second.
///
/// It is also the only half worth **caching**: the cheap half is a `stat` the
/// cache key needs anyway, and this is the part that makes arrowing back
/// through a folder of RAWs expensive.
#[derive(Debug, Clone, Default)]
pub struct RichMeta {
    pub exif: Vec<Row>,
    pub font: Option<crate::vector::font::FontFacts>,
    /// The codec label for a container no magic sniffer names — the one thing
    /// in the crate that still asks ffmpeg for a *label*. `None` when nothing
    /// had to be asked.
    pub av_format: Option<String>,
}

impl RichMeta {
    /// Read the expensive half. `probe_av` is the caller saying it does **not**
    /// already know what an unrecognized container is — the app usually does,
    /// because opening it probed it once already, and that answer rides in on
    /// [`Meta::with_doc`] instead.
    pub fn read(path: &Path, family: Family, probe_av: bool) -> RichMeta {
        // A FIFO or a device has nothing to say, and opening one to find out
        // would block. A stream URL has no metadata at all and goes on.
        if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
            return RichMeta::default();
        }
        RichMeta {
            // **Only the families that can carry it.** This used to run on
            // every file the viewer opened, including meshes, toolpaths, fonts
            // and video — an open, a `BufReader` and a failed container parse
            // apiece, for a field none of them has ever had.
            exif: match family {
                Family::Jpeg
                | Family::Tiff
                | Family::Raw
                | Family::Png
                | Family::Webp
                | Family::Avif
                | Family::Jxl => read_exif_summary(path),
                _ => Vec::new(),
            },
            font: (family == Family::Font)
                .then(|| crate::vector::font::facts(path).ok())
                .flatten(),
            av_format: (probe_av && family == Family::Unknown).then(|| av_format(path)),
        }
    }
}

impl Meta {
    /// Gather what can be known without decoding. `dimensions` comes from the
    /// app layer, which already has the decoded frame; passing `None` simply
    /// omits that row.
    ///
    /// The one-shot form: both halves, in order, on the calling thread. The app
    /// asks for them separately (see [`Meta::read_cheap`]) so the bar can draw
    /// off the first one; this is for the callers that have nothing to draw
    /// until they have all of it — a mesh, whose facts the app is about to
    /// attach anyway, and the tests.
    pub fn read(path: &Path, kind: Option<DocKind>, dimensions: Option<(u32, u32)>) -> Meta {
        let mut meta = Meta::read_cheap(path).with_doc(kind, dimensions, None);
        let rich = RichMeta::read(path, meta.family, meta.format.is_empty());
        meta.merge(rich);
        meta
    }

    /// **The free half**: a file's name and nothing else, without touching the
    /// disk at all.
    ///
    /// Even the cheap half above is a `stat` and a 64 KiB read on a worker
    /// thread, and a worker thread answers on the *next* frame — so there was
    /// still one frame per navigation with no `Meta` at all, and the info bar
    /// was not drawn on it. This is what it is drawn from instead: the name is
    /// knowledge the app already holds, so the strip keeps its position and its
    /// title and the facts arrive into the space to their right, which is the
    /// direction the bar's own truncation already works in.
    pub fn naming(path: &Path) -> Meta {
        Meta {
            path: path.to_path_buf(),
            // A stream's name without the password in its URL.
            file_name: crate::shown_name(path),
            ..Meta::default()
        }
    }

    /// The cheap half: one `stat`, one head read, and the arithmetic on top of
    /// them. Microseconds, and the answer the bar draws its first frame from.
    ///
    /// Deliberately knows **nothing about the open document** — no kind, no
    /// dimensions. Those are facts about what the app decoded rather than about
    /// the file on disk, and keeping them out is what lets one of these be
    /// cached per `(path, mtime)` and handed to whatever asks next
    /// ([`Meta::with_doc`] puts them back on).
    pub fn read_cheap(path: &Path) -> Meta {
        let stat = std::fs::metadata(path).ok();
        // **One head, read once, sniffed once.** The format label used to come
        // from its own 512-byte look at the file while `classify` had already
        // decided from 64 KiB, and the two could disagree — see [`head_of`].
        // Reading it here also collapses what were three separate opens of the
        // same file into one.
        let head = head_of(path);
        let family = sniff(&head, path);
        Meta {
            path: path.to_path_buf(),
            // A stream's name without the password in its URL.
            file_name: crate::shown_name(path),
            format: format_base(path, &head, family),
            family,
            rich: false,
            size_bytes: stat.as_ref().map(|m| m.len()).unwrap_or(0),
            dimensions: None,
            modified: stat.as_ref().and_then(|m| m.modified().ok()),
            created: stat.as_ref().and_then(|m| m.created().ok()),
            exif: Vec::new(),
            preview_dimensions: family == Family::Raw,
            model: None,
            gcode: None,
            font: None,
            profile: None,
        }
    }

    /// Put back what only the *open document* knows: how big the picture turned
    /// out to be, whether the container is animated, and what an unrecognized
    /// container's codecs are.
    ///
    /// All three are the app's to say. The app has them because it has already
    /// decoded (or probed) the file — which is the whole reason the info bar no
    /// longer probes for a second opinion.
    pub fn with_doc(
        mut self,
        kind: Option<DocKind>,
        dimensions: Option<(u32, u32)>,
        av_format: Option<&str>,
    ) -> Meta {
        if dimensions.is_some() {
            self.dimensions = dimensions;
        }
        if self.format.is_empty() {
            if let Some(codecs) = av_format {
                self.format = codecs.to_string();
            }
        }
        // A recognized container plus "animated" is the whole story for a
        // still, and it is the one thing in the label that the *classification*
        // decided rather than the bytes.
        if kind == Some(DocKind::AnimatedStill)
            && !self.format.is_empty()
            && !self.format.ends_with("(animated)")
        {
            self.format = format!("{} (animated)", self.format);
        }
        self
    }

    /// Put back the color profile the decode found (`Still::profile`), for
    /// the details table. Like the dimensions, it is the open document's to
    /// say.
    pub fn with_profile(mut self, profile: Option<&str>) -> Meta {
        if let Some(name) = profile {
            self.profile = Some(name.to_string());
        }
        self
    }

    /// Land the expensive half on top of the cheap one.
    ///
    /// Merging rather than replacing is the point: the app has usually attached
    /// a mesh's or a toolpath's facts by now, and the bar is already drawn from
    /// what is here. Nothing already known is taken back — a format the
    /// document named beats a probe's answer, because the document *is* the
    /// probe's answer.
    pub fn merge(&mut self, rich: RichMeta) {
        self.exif = rich.exif;
        if rich.font.is_some() {
            self.font = rich.font;
        }
        if self.format.is_empty() {
            if let Some(codecs) = rich.av_format {
                self.format = codecs;
            }
        }
        self.rich = true;
    }

    /// Attach the mesh facts (§6 M11). The app calls this because the app is
    /// where the parsed mesh lives — re-parsing a model to open the info bar
    /// would be a second answer to a question already answered.
    pub fn with_model(mut self, stats: crate::model::Stats) -> Meta {
        self.model = Some(ModelFacts {
            size_mm: (stats.size_mm[0], stats.size_mm[1], stats.size_mm[2]),
            triangles: stats.triangles,
            watertight: stats.watertight,
            volume_cm3: stats.volume_mm3.map(|v| v / 1000.0),
            pla_grams: stats.weight_g(crate::model::PLA_DENSITY),
            petg_grams: stats.weight_g(crate::model::PETG_DENSITY),
            unit_assumed: stats.units == crate::model::Units::AssumedMm,
        });
        self
    }

    /// Attach the toolpath facts (§6 M14), beside [`Meta::with_model`] and for
    /// its reason.
    pub fn with_gcode(mut self, path: &crate::gcode::Toolpath) -> Meta {
        let (lo, hi) = path.bounds().unwrap_or(([0.0; 3], [0.0; 3]));
        self.gcode = Some(GcodeSummary {
            size_mm: (hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]),
            layers: path.layer_count(),
            layer_height_mm: path.layer_height_mm(),
            extrusions: path.extrusions.len(),
            facts: path.facts.clone(),
        });
        self
    }

    /// The panel's rows, already formatted. Empty values are dropped rather
    /// than shown blank.
    pub fn rows(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        // The panel has room for the long form the bar does not: an `.ai` is an
        // **Adobe Illustrator** drawing, and it is a PDF underneath, which is
        // the one thing somebody wondering why it opened at all wants told.
        let format = if self.format == "Illustrator" {
            "Adobe Illustrator (PDF)".to_string()
        } else {
            self.format.clone()
        };
        // Only when something has named it. An A/V file whose cheap half has
        // landed and whose document has not is the one case, and a bare
        // "Format" with nothing after it would be the panel saying it knows
        // something it does not.
        if !format.is_empty() {
            rows.push(("Format".into(), format));
        }
        if let Some((w, h)) = self.dimensions {
            let label = if self.preview_dimensions {
                "Embedded preview"
            } else {
                "Dimensions"
            };
            rows.push((label.into(), format!("{w} × {h}")));
        }
        if let Some(profile) = &self.profile {
            rows.push(("Profile".into(), profile.clone()));
        }
        if let Some(m) = &self.model {
            let label = if m.unit_assumed {
                "Dimensions (mm assumed)"
            } else {
                "Dimensions"
            };
            rows.push((label.into(), m.size_field()));
            rows.push(("Triangles".into(), grouped(m.triangles)));
            rows.push(("Watertight".into(), m.watertight_field().into()));
            // Deliberately silent where there is no volume: §6 M11 claims one
            // only for a closed surface, and a row saying "unknown" would be
            // the same sentence "not watertight" already said one line up.
            if let (Some(v), Some(pla), Some(petg)) = (m.volume_cm3, m.pla_grams, m.petg_grams) {
                rows.push(("Volume".into(), format!("{v:.2} cm³")));
                rows.push((
                    "Filament".into(),
                    format!("{pla:.1} g PLA · {petg:.1} g PETG"),
                ));
            }
        }
        // A print's facts (§6 M14), in the order somebody asks them: how big is
        // it, how many layers, how fine, how much of it is there — and then
        // what the slicer said it will cost. The quoted rows are absent where
        // the file did not say, because a viewer's own estimate of somebody
        // else's print time is not a fact about the file.
        if let Some(g) = &self.gcode {
            rows.push(("Dimensions".into(), g.size_field()));
            rows.push(("Layers".into(), grouped(g.layers)));
            if let Some(h) = g.layer_height_mm {
                let label = match g.facts.layer_height_mm {
                    Some(_) => "Layer height",
                    // Said out loud: the number came off the moves rather than
                    // out of the slicer's own header.
                    None => "Layer height (measured)",
                };
                rows.push((label.into(), format!("{h:.2} mm")));
            }
            rows.push(("Extrusions".into(), grouped(g.extrusions)));
            if let Some(f) = g.facts.filament_field() {
                rows.push(("Filament".into(), f));
            }
            if let Some(t) = &g.facts.print_time {
                rows.push(("Estimated time".into(), t.clone()));
            }
            if let Some(s) = &g.facts.slicer {
                rows.push(("Sliced by".into(), s.clone()));
            }
        }
        // A typeface's facts, in the order somebody asks them (§6 M13): what
        // is it called, which cut is this, how much of it is there, and how
        // finely is it drawn. **Faces is unconditional here** where the bar
        // shows it only for a collection: the panel is the place a question
        // gets an answer even when the answer is "one".
        if let Some(f) = &self.font {
            rows.push(("Family".into(), f.family.clone()));
            if !f.style.is_empty() {
                rows.push(("Style".into(), f.style.clone()));
            }
            rows.push(("Glyphs".into(), grouped(f.glyphs as usize)));
            rows.push(("Units per em".into(), f.units_per_em.to_string()));
            rows.push(("Faces".into(), f.faces.to_string()));
            // What the sheet's waterfall walks, where there is one — and the
            // older sentence where there is an axis this application does not
            // instance. Both are true statements about what is on the page.
            match (f.weight_field(), f.variable) {
                (Some(axis), _) => rows.push(("Variable".into(), axis)),
                (None, true) => rows.push(("Variable".into(), "default instance shown".into())),
                (None, false) => {}
            }
        }
        // A size of nothing is nobody having said what the size is — a
        // [`Meta::naming`], drawn before the `stat` has come back. "0 B" would
        // be the panel answering a question it has not asked yet, and the one
        // file it would be right about is a zero-byte file that will not open.
        if self.size_bytes > 0 {
            rows.push(("Size".into(), human_size(self.size_bytes)));
        }
        if let Some(t) = self.modified {
            rows.push(("Modified".into(), format_time(t)));
        }
        if let Some(t) = self.created {
            rows.push(("Created".into(), format_time(t)));
        }
        rows.extend(self.exif.iter().cloned());
        rows
    }

    /// The dates, the way the info bar says them: a short human line, and the
    /// raw timestamps behind it for the tooltip.
    ///
    /// Created and modified are usually the same moment, and printing one
    /// instant twice is the info panel's oldest piece of noise — so when they
    /// agree to the minute there is **one bare date and no mark at all**, and
    /// when they do not the second one wears [`EDITED_MARK`]. A lone date
    /// carrying a symbol would be asking the reader to decode something that
    /// had nothing to distinguish it from.
    pub fn dates(&self) -> Option<(String, String)> {
        let (c, m) = (self.created, self.modified);
        match (c, m) {
            (None, None) => None,
            (Some(t), None) | (None, Some(t)) => Some((friendly_time(t), format_time(t))),
            (Some(c), Some(m)) => {
                if format_time(c) == format_time(m) {
                    Some((friendly_time(m), format_time(m)))
                } else {
                    // Marked, not spelled out. `created`/`edited` in words was
                    // twelve characters of label on a bar whose whole job is
                    // to be glanceable, and it made the uncommon case the
                    // longest thing on the line. The mark is the same bargain
                    // the toolbar makes — a picture on the thing, its name in
                    // the tooltip — and the tooltip is the second string here.
                    Some((
                        format!("{} · {EDITED_MARK} {}", friendly_time(c), friendly_time(m)),
                        format!("Created {}  ·  Modified {}", format_time(c), format_time(m)),
                    ))
                }
            }
        }
    }
}

/// Binary-prefix sizes with the unit people actually recognize. 1 decimal
/// below 10 units, none above — the same rule the dimension row uses.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// The format name for the bar and the panel's first row, as far as the head
/// bytes can say it. **Empty means "the bytes did not say"** — the caller
/// (`Meta::with_doc`) fills that in from the document it has already opened.
///
/// **The family is handed in rather than sniffed again.** It is
/// [`Meta::read_cheap`]'s, which is [`sniff`] over the same bytes `classify`
/// reads, which is what makes the label agree with the decision that opened the
/// file (see [`head_of`]).
fn format_base(path: &Path, head: &[u8], family: Family) -> String {
    let base = match family {
        Family::Png => "PNG",
        Family::Jpeg => "JPEG",
        Family::Webp => "WebP",
        Family::Gif => "GIF",
        Family::Avif => "AVIF / HEIF",
        Family::Bmp => "BMP",
        Family::Tiff => "TIFF",
        Family::Qoi => "QOI",
        Family::Ico => "ICO",
        Family::Dds => "DDS",
        // Named by its magic: PBM, PGM or PPM, whatever the extension says.
        Family::Pnm => match head.get(1) {
            Some(b'1' | b'4') => "PBM",
            Some(b'2' | b'5') => "PGM",
            _ => "PPM",
        },
        Family::Jxl => "JPEG XL",
        Family::Exr => "OpenEXR",
        Family::Hdr => "Radiance HDR",
        // A RAW is named by its own extension, which is the only thing that
        // distinguishes a NEF from an ARW anyway — "RAW" alone would be
        // throwing away the one word the photographer already knows.
        Family::Raw => return raw_format(path),
        // **A modern `.ai` is a PDF and is not called one** (§6 M10 opened the
        // door; this names what came through it). The bytes say `%PDF` and the
        // PDF back end is what draws it, but the person looking at the file
        // calls it an Illustrator drawing, and the first slot on the bar is the
        // one word that says what kind of thing this is. "Illustrator" rather
        // than "Adobe Illustrator": the bar has four facts on one line and the
        // long form is the panel's job (`rows`).
        Family::Pdf if has_extension(path, "ai") => "Illustrator",
        Family::Pdf => "PDF",
        Family::Svg => "SVG",
        // A mesh is named by its spelling for the same reason a RAW is: "3D
        // model" is a category, and STL / OBJ / PLY / 3MF is what the person
        // who exported it calls the file.
        Family::Model => match crate::model::sniff(head, path) {
            Some(crate::model::ModelFormat::Stl) => "STL",
            Some(crate::model::ModelFormat::Obj) => "OBJ",
            Some(crate::model::ModelFormat::Ply) => "PLY",
            Some(crate::model::ModelFormat::ThreeMf) => "3MF",
            None => "3D model",
        },
        // Not "3D model": a toolpath is a print rather than a shape, and the
        // word every slicer, printer and forum post uses for it is G-code.
        Family::Gcode => "G-code",
        // A font is named by the flavor its own first four bytes declare
        // (§6 M13) — "OpenType" is what the file *is*, where the extension is
        // only what somebody called it.
        Family::Font => return crate::vector::font::flavor(head).to_string(),
        Family::Unknown => "",
    };
    base.to_string()
}

/// The codec label for a container nothing else could name — the last ffmpeg
/// call in this file, and one the app can usually save entirely by handing its
/// own probe's answer to [`Meta::with_doc`].
fn av_format(path: &Path) -> String {
    match dv_media::probe(path) {
        Ok(info) => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(v) = info.video_codec.as_ref() {
                parts.push(v.to_uppercase());
            }
            if let Some(a) = info.audio_codec.as_ref() {
                parts.push(a.to_uppercase());
            }
            if parts.is_empty() {
                "unknown".to_string()
            } else {
                parts.join(" / ")
            }
        }
        Err(_) => "unknown".to_string(),
    }
}

/// "CR3 RAW", "DNG RAW" — the extension the camera writes, which is the name
/// its owner calls the file by. A RAW with no extension at all is just "RAW".
fn raw_format(path: &Path) -> String {
    match path.extension().and_then(|e| e.to_str()) {
        Some(e) if !e.is_empty() => format!("{} RAW", e.to_uppercase()),
        _ => "RAW".to_string(),
    }
}

/// The container family of a file on disk. `classify::sniff` works on bytes;
/// this is the "and read them for me" convenience the info panel wants.
pub fn sniff_path(path: &Path) -> Family {
    sniff(&head_of(path), path)
}

/// The leading bytes of a file, for the sniffers that want to look twice —
/// [`sniff_path`] to decide the family, and the font flavor to decide which
/// of the three spellings it is (§6 M13).
///
/// **It is `classify`'s own head, and that is the whole of the fix.** This used
/// to read 512 bytes of its own while [`crate::classify::classify`] read 64 KiB,
/// which is a second opinion pretending to be the same one — and on a real
/// sliced `.gcode` the two genuinely disagreed. `gcode::sniff` wants a command
/// line inside the first 400 lines, and a slicer writes a comment header far
/// longer than 512 bytes (Orca and Bambu write a base64 thumbnail into it), so
/// the file classified as a toolpath and the info bar sniffed nothing, fell
/// through to ffmpeg, and printed **"unknown"** on a file the app had already
/// identified. One head means the label cannot be a different answer from the
/// decision that opened the file. An unreadable file is empty, which every
/// sniffer here already treats as "no idea".
fn head_of(path: &Path) -> Vec<u8> {
    crate::classify::head(path)
}

/// Does the name end in this extension, case-insensitively? The one question
/// the `.ai` label asks — the bytes are a PDF's and the name is the only place
/// the other fact lives.
fn has_extension(path: &Path, want: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(want))
}

/// The EXIF fields worth a line in a quick-look panel: what took the picture,
/// and how. Anything absent is simply skipped.
fn read_exif_summary(path: &Path) -> Vec<Row> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut reader = std::io::BufReader::new(file);
    let Ok(exif) = exif::Reader::new().read_from_container(&mut reader) else {
        return Vec::new();
    };

    const FIELDS: &[(exif::Tag, &str)] = &[
        (exif::Tag::Make, "Camera"),
        (exif::Tag::Model, "Model"),
        (exif::Tag::LensModel, "Lens"),
        (exif::Tag::FNumber, "Aperture"),
        (exif::Tag::ExposureTime, "Shutter"),
        (exif::Tag::PhotographicSensitivity, "ISO"),
        (exif::Tag::FocalLength, "Focal length"),
        (exif::Tag::DateTimeOriginal, "Taken"),
        (exif::Tag::Orientation, "Orientation"),
    ];

    let mut rows = Vec::new();
    for (tag, label) in FIELDS {
        let Some(field) = exif
            .get_field(*tag, exif::In::PRIMARY)
            .or_else(|| exif.get_field(*tag, exif::In::THUMBNAIL))
        else {
            continue;
        };
        // `display_value` already renders rationals as "f/2.8" and "1/250".
        let value = field.display_value().with_unit(&exif).to_string();
        let value = value.trim().trim_matches('"').to_string();
        if value.is_empty() {
            continue;
        }
        rows.push((label.to_string(), value));
    }
    rows
}

/// `SystemTime` → "2026-08-05 14:32", in local time.
pub fn format_time(t: SystemTime) -> String {
    let Ok(dur) = t.duration_since(SystemTime::UNIX_EPOCH) else {
        return "—".to_string();
    };
    format_unix_secs(dur.as_secs() as i64 + local_offset_secs())
}

/// The same instant, the way a person would say it: today is a time of day,
/// and anything older is a date with no time on it at all.
///
/// A screenshot taken four minutes ago and one taken last September are two
/// different questions — "when today" and "which day" — and a fixed
/// `2026-08-05 14:32` answers neither without being read character by
/// character. The raw stamp is still one hover away (`Meta::dates`).
pub fn friendly_time(t: SystemTime) -> String {
    let Ok(dur) = t.duration_since(SystemTime::UNIX_EPOCH) else {
        return "—".to_string();
    };
    let local = dur.as_secs() as i64 + local_offset_secs();
    let now_local = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 + local_offset_secs())
        .unwrap_or(local);
    if local.div_euclid(86_400) == now_local.div_euclid(86_400) {
        clock_time(local)
    } else {
        civil_date(local)
    }
}

/// `4:21pm`, in local time — no leading zero, no seconds, no space.
fn clock_time(local_secs: i64) -> String {
    let rem = local_secs.rem_euclid(86_400);
    let (h24, minute) = (rem / 3600, (rem % 3600) / 60);
    let suffix = if h24 < 12 { "am" } else { "pm" };
    let h12 = match h24 % 12 {
        0 => 12,
        h => h,
    };
    format!("{h12}:{minute:02}{suffix}")
}

/// `Sept 15, 2025` — AP-style month abbreviations, which is how the months
/// with short names are written out in full and the long ones are not.
fn civil_date(local_secs: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "June", "July", "Aug", "Sept", "Oct", "Nov", "Dec",
    ];
    let (y, m, d) = civil_from_secs(local_secs);
    let name = MONTHS[(m as usize).clamp(1, 12) - 1];
    format!("{name} {d}, {y}")
}

/// The machine's UTC offset in seconds, resolved once by asking `date`.
///
/// Zero-dependency is a project rule and time zones are not something to
/// hand-roll from `/etc/localtime`; one `date +%z` on the first info-panel
/// open is cheaper than a `chrono`/`jiff` dependency and cannot drift from
/// what the rest of the system believes. A failure just means UTC.
fn local_offset_secs() -> i64 {
    use std::sync::OnceLock;
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        let Ok(out) = std::process::Command::new("date").arg("+%z").output() else {
            return 0;
        };
        parse_utc_offset(String::from_utf8_lossy(&out.stdout).trim()).unwrap_or(0)
    })
}

/// "+0200" / "-0530" → seconds.
fn parse_utc_offset(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 5 {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours: i64 = s.get(1..3)?.parse().ok()?;
    let minutes: i64 = s.get(3..5)?.parse().ok()?;
    Some(sign * (hours * 3600 + minutes * 60))
}

/// Civil date from a Unix timestamp — Howard Hinnant's `civil_from_days`,
/// which is exact for every date this will ever see and is about fifteen lines.
fn format_unix_secs(secs: i64) -> String {
    let rem = secs.rem_euclid(86_400);
    let (hour, minute) = (rem / 3600, (rem % 3600) / 60);
    let (y, m, d) = civil_from_secs(secs);
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
}

/// `(year, month, day)` for a Unix timestamp.
///
/// Public because it is the crate's only civil calendar and the app layer needs
/// one too: a signature adopted today wears the date it was adopted
/// (`dlv-app/ui/signature.rs`). Two copies of era arithmetic is exactly the
/// kind of duplication that is worth a shared home — it is not obvious, it is
/// not short, and a divergence between the two would be a wrong date nobody
/// would ever look for.
pub fn civil_from_secs(secs: i64) -> (i64, i64, i64) {
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_the_way_people_say_them() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1024 * 1024 * 3 / 2), "1.5 MB");
        assert_eq!(human_size(1024 * 1024 * 42), "42 MB");
    }

    #[test]
    fn unix_timestamps_render_as_civil_dates() {
        // 2026-08-05T14:32:00Z = 1785940320 (checked against `date -u`)
        assert_eq!(format_unix_secs(1_785_940_320), "2026-08-05 14:32");
        assert_eq!(format_unix_secs(0), "1970-01-01 00:00");
        // A leap day, to exercise the era math.
        assert_eq!(format_unix_secs(1_709_164_800), "2024-02-29 00:00");
    }

    /// The bar's reading of the same instants: a clock for today, a date for
    /// anything else, and no time on the date at all.
    #[test]
    fn friendly_times_are_a_clock_today_and_a_date_otherwise() {
        assert_eq!(clock_time(16 * 3600 + 21 * 60), "4:21pm");
        assert_eq!(clock_time(0), "12:00am");
        assert_eq!(clock_time(12 * 3600), "12:00pm");
        assert_eq!(clock_time(9 * 3600 + 5 * 60), "9:05am");
        // 2025-09-15, and a month whose abbreviation is the whole word.
        assert_eq!(civil_date(1_757_894_400), "Sept 15, 2025");
        assert_eq!(civil_date(1_785_940_320), "Aug 5, 2026");
    }

    /// One instant, one date — the panel's oldest piece of noise was printing
    /// the same minute twice under two labels.
    #[test]
    fn identical_created_and_modified_collapse_to_one_date() {
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_757_894_400);
        let later = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_785_940_320);
        let same = Meta {
            created: Some(t),
            modified: Some(t),
            ..Default::default()
        };
        let (friendly, raw) = same.dates().expect("dates");
        assert!(!friendly.contains(EDITED_MARK), "{friendly}");
        assert_eq!(friendly, friendly_time(t), "one stamp is one bare date");
        assert_eq!(raw, format_time(t));

        let differing = Meta {
            created: Some(t),
            modified: Some(later),
            ..Default::default()
        };
        let (friendly, raw) = differing.dates().expect("dates");
        assert!(friendly.contains(EDITED_MARK), "{friendly}");
        // The creation half stays bare — it is the same thing the one-stamp
        // case prints, and the mark is what the *change* wears.
        assert!(friendly.starts_with(&friendly_time(t)), "{friendly}");
        assert!(raw.contains("Created") && raw.contains("Modified"), "{raw}");

        assert!(Meta::default().dates().is_none());

        // One stamp, from a filesystem that does not record creation: still a
        // bare date, because there is nothing for a mark to distinguish it
        // from.
        let one = Meta {
            modified: Some(t),
            ..Default::default()
        };
        let (friendly, _) = one.dates().expect("dates");
        assert_eq!(friendly, friendly_time(t));
    }

    #[test]
    fn utc_offsets_parse_both_ways() {
        assert_eq!(parse_utc_offset("+0000"), Some(0));
        assert_eq!(parse_utc_offset("+0200"), Some(7200));
        assert_eq!(parse_utc_offset("-0530"), Some(-19800));
        assert_eq!(parse_utc_offset("nope"), None);
        assert_eq!(parse_utc_offset(""), None);
    }

    #[test]
    fn a_png_reports_its_format_and_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("swatch.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .expect("write png");

        let meta = Meta::read(&path, Some(DocKind::Still), Some((4, 2)));
        assert_eq!(meta.format, "PNG");
        assert_eq!(meta.file_name, "swatch.png");
        assert!(meta.size_bytes > 0);
        let rows = meta.rows();
        assert!(rows.iter().any(|(k, v)| k == "Dimensions" && v == "4 × 2"));
        assert!(rows.iter().any(|(k, _)| k == "Modified"));
        // Megapixels was a number nobody acts on, computed from the dimensions
        // printed directly above it.
        assert!(!rows.iter().any(|(k, _)| k == "Pixels"));
    }

    /// M10's formats name themselves in the panel, and a RAW's dimension row
    /// says what the number is a number *of*.
    #[test]
    fn the_m10_formats_are_named_and_a_raws_size_is_labeled() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, bytes, want) in [
            ("a.jxl", vec![0xff, 0x0a, 0x00, 0x00], "JPEG XL"),
            ("a.exr", vec![0x76, 0x2f, 0x31, 0x01], "OpenEXR"),
            ("a.hdr", b"#?RADIANCE\n".to_vec(), "Radiance HDR"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).expect("write");
            assert_eq!(Meta::read(&path, Some(DocKind::Still), None).format, want);
        }

        let path = dir.path().join("shot.CR3");
        std::fs::write(
            &path,
            crate::raw::tests::cr3(&crate::raw::tests::jpeg(64, 48), &[]),
        )
        .expect("write");
        let meta = Meta::read(&path, Some(DocKind::Still), Some((1620, 1080)));
        assert_eq!(meta.format, "CR3 RAW");
        assert!(meta.preview_dimensions);
        assert!(
            meta.rows()
                .iter()
                .any(|(k, v)| k == "Embedded preview" && v == "1620 × 1080"),
            "{:?}",
            meta.rows()
        );

        // Everything else keeps the plain label.
        let path = dir.path().join("swatch.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .expect("write png");
        let meta = Meta::read(&path, Some(DocKind::Still), Some((4, 2)));
        assert!(!meta.preview_dimensions);
        assert!(meta.rows().iter().any(|(k, _)| k == "Dimensions"));
    }

    #[test]
    fn an_animated_container_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("loop.gif");
        std::fs::write(&path, b"GIF89a\0\0\0\0").expect("write");
        let meta = Meta::read(&path, Some(DocKind::AnimatedStill), None);
        assert_eq!(meta.format, "GIF (animated)");
    }

    /// §6 M11: the mesh facts, in the words the bar and the panel print them
    /// in — and the silence where there is no volume to quote.
    #[test]
    fn a_models_facts_read_as_millimeters_and_grams() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        let cube = dir.join("y-cube-20mm.stl");
        let mesh = crate::model::load(&cube).expect("stl");
        let meta = Meta::read(&cube, Some(DocKind::Model), None).with_model(mesh.stats());
        assert_eq!(meta.format, "STL");
        let facts = meta.model.expect("facts");
        assert_eq!(facts.size_field(), "20.0 × 20.0 × 20.0 mm");
        assert_eq!(facts.triangle_field(), "12 triangles");
        assert_eq!(facts.watertight_field(), "watertight");
        assert_eq!(facts.volume_field().as_deref(), Some("8.0 cm³ · 9.9 g PLA"));
        assert!(facts.unit_assumed, "an STL does not say what unit it is in");
        let rows = meta.rows();
        assert!(rows
            .iter()
            .any(|(k, v)| k == "Dimensions (mm assumed)" && v.contains("20.0")));
        assert!(rows.iter().any(|(k, v)| k == "Triangles" && v == "12"));
        assert!(rows
            .iter()
            .any(|(k, v)| k == "Watertight" && v == "watertight"));
        assert!(rows.iter().any(|(k, v)| k == "Volume" && v == "8.00 cm³"));
        assert!(rows
            .iter()
            .any(|(k, v)| k == "Filament" && v == "9.9 g PLA · 10.2 g PETG"));

        // A 3MF *says* what unit it is in, so the label drops the caveat.
        let plate = dir.join("zb-plate.3mf");
        let mesh = crate::model::load(&plate).expect("3mf");
        let meta = Meta::read(&plate, Some(DocKind::Model), None).with_model(mesh.stats());
        assert_eq!(meta.format, "3MF");
        assert!(!meta.model.expect("facts").unit_assumed);
        assert!(meta.rows().iter().any(|(k, _)| k == "Dimensions"));

        // An open shell has no inside, so there is no volume row and no
        // filament row — and nothing saying "unknown" either.
        let quad = crate::model::parse_stl(&crate::model::tests::binary_stl(&[[
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            [10.0, 10.0, 0.0],
        ]]))
        .expect("stl");
        let mut meta = Meta::default();
        meta = meta.with_model(quad.stats());
        let facts = meta.model.expect("facts");
        assert_eq!(facts.watertight_field(), "not watertight");
        assert!(facts.volume_field().is_none());
        let rows = meta.rows();
        assert!(!rows.iter().any(|(k, _)| k == "Volume" || k == "Filament"));

        // The grouping, which is the only thing the count's formatting does.
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1234), "1\u{2009}234");
        assert_eq!(grouped(1234567), "1\u{2009}234\u{2009}567");
    }

    /// **The label is the classification's, not a second sniff's.**
    ///
    /// A file from a real slicer used to print "unknown" in the bar's first
    /// slot: `classify` opened it as a toolpath from 64 KiB and the info bar
    /// looked at 512 bytes, found no command line under the header, and fell
    /// through to ffmpeg. Both fixtures are checked, because the short-header
    /// one always worked and would not have caught the bug.
    #[test]
    fn a_toolpath_says_g_code_however_long_its_slicers_header_is() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        for name in ["zc-print-24l.gcode", "zd-orca-3l.gcode"] {
            let path = dir.join(name);
            let meta = Meta::read(&path, Some(DocKind::Model), None);
            assert_eq!(meta.format, "G-code", "{name}");
            assert_eq!(meta.rows()[0], ("Format".to_string(), "G-code".to_string()));
        }
        // The extension is half of the answer and the content is the other
        // half — `.gco` and `.g` are toolpaths, and a `.gcode` of prose is not.
        let head = b"; a header\n; and another\nG1 X1 Y1 E1\n";
        for name in ["print.gcode", "print.gco", "print.g", "PRINT.GCODE"] {
            assert_eq!(sniff(head, Path::new(name)), Family::Gcode, "{name}");
        }
        assert_eq!(
            sniff(
                b"Groceries: milk\nGo to the shop\n",
                Path::new("list.gcode")
            ),
            Family::Unknown
        );
    }

    /// A 16×8 JPEG carrying one EXIF tag — the orientation, which is the field
    /// the summary is most sure to find. Built here rather than taken from
    /// `fixtures/` because what is under test is the *split*, and a fixture
    /// whose EXIF someone strips later would make this pass for the wrong
    /// reason.
    fn jpeg_with_exif() -> Vec<u8> {
        let img = image::RgbImage::from_fn(16, 8, |x, _| image::Rgb([x as u8 * 16, 40, 90]));
        let mut jpeg = std::io::Cursor::new(Vec::new());
        img.write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        let mut jpeg = jpeg.into_inner();

        // Little-endian TIFF with a one-entry IFD0.
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II\x2a\x00");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation
        tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u32.to_le_bytes()); // inline value
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let mut app1: Vec<u8> = vec![0xff, 0xe1];
        app1.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        jpeg.splice(2..2, app1);
        jpeg
    }

    /// **The cheap half answers the bar without doing any of the expensive
    /// work**, and the expensive half lands on top of it without taking
    /// anything back. This is the flash the split exists to kill: six of the
    /// bar's eight fields off a `stat`.
    #[test]
    fn the_cheap_half_is_a_whole_bar_and_the_rich_half_only_adds() {
        // A JPEG with EXIF in it, so there is something for the second half to
        // actually bring.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("shot.jpg");
        std::fs::write(&path, jpeg_with_exif()).expect("write jpeg");
        let cheap = Meta::read_cheap(&path);
        assert_eq!(cheap.format, "JPEG");
        assert_eq!(cheap.family, Family::Jpeg);
        assert!(cheap.size_bytes > 0, "the size is a stat");
        assert!(cheap.modified.is_some(), "and so are the dates");
        assert!(cheap.file_name.ends_with(".jpg"));
        assert!(!cheap.rich, "nothing expensive has been read yet");
        assert!(cheap.exif.is_empty(), "the EXIF parse is the other half");
        assert!(
            cheap.dimensions.is_none(),
            "a picture's size is the decoder's fact, not the file's"
        );
        // The bar's own rows draw off it: format, size and a date, with no
        // blank in the list.
        let rows = cheap.rows();
        assert!(rows.iter().any(|(k, v)| k == "Format" && v == "JPEG"));
        assert!(rows.iter().any(|(k, _)| k == "Size"));
        assert!(rows.iter().all(|(_, v)| !v.is_empty()));

        // The document's facts go on without a second read of the file.
        let mut full = cheap
            .clone()
            .with_doc(Some(DocKind::Still), Some((2, 3)), None);
        assert_eq!(full.dimensions, Some((2, 3)));
        let rich = RichMeta::read(&path, full.family, full.format.is_empty());
        assert!(!rich.exif.is_empty(), "this fixture has EXIF");
        assert!(rich.av_format.is_none(), "a JPEG is not asked about");
        full.merge(rich);
        assert!(full.rich);
        assert!(full.exif.iter().any(|(k, _)| k == "Orientation"));
        // Nothing the cheap half said was taken back.
        assert_eq!(full.format, cheap.format);
        assert_eq!(full.size_bytes, cheap.size_bytes);
        assert_eq!(full.dimensions, Some((2, 3)));
        // …and the one-shot read is the two of them, so the split cannot drift.
        let once = Meta::read(&path, Some(DocKind::Still), Some((2, 3)));
        assert_eq!(once.format, full.format);
        assert_eq!(once.exif, full.exif);
        assert!(once.rich);
    }

    /// The details table names a profile the decode converted from, and
    /// says nothing for sRGB or an untagged file.
    #[test]
    fn a_non_srgb_profile_gets_a_row() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        for (name, want) in [
            ("zo-p3-patches.png", Some("Display P3")),
            ("zq-srgb-patches.png", None),
            ("a-red-800x600.png", None),
        ] {
            let path = dir.join(name);
            let still = crate::decode_still(&path).expect("decode");
            let meta = Meta::read(
                &path,
                Some(DocKind::Still),
                Some((still.width, still.height)),
            )
            .with_profile(still.profile.as_deref());
            let row = meta.rows().into_iter().find(|(k, _)| k == "Profile");
            assert_eq!(row.as_ref().map(|(_, v)| v.as_str()), want, "{name}");
        }
    }

    /// **The free half says only the one thing it knows** (2026-08-10). Even the
    /// cheap half is a worker's answer and so a frame late, which is the frame
    /// the info bar used to be missing from; this is what it draws instead, and
    /// its whole promise is that it invents nothing — no size, no dates, no
    /// format, so a bar or a panel drawn from it prints a name and waits.
    #[test]
    fn the_naming_half_is_a_name_and_no_claims() {
        let meta = Meta::naming(std::path::Path::new("/photos/IMG_0042.CR3"));
        assert_eq!(meta.file_name, "IMG_0042.CR3");
        assert_eq!(meta.path, std::path::PathBuf::from("/photos/IMG_0042.CR3"));
        assert!(!meta.rich, "nothing has been read at all");
        assert_eq!(meta.size_bytes, 0);
        assert!(meta.dates().is_none());
        // And the panel keeps the same silence the bar does: no row invented out
        // of a size nobody has stated.
        assert!(meta.rows().is_empty(), "{:?}", meta.rows());
    }

    /// The expensive half only does the work the *family* can pay for: a mesh
    /// has no EXIF, a toolpath has no face table, and neither is worth an open.
    /// (It used to attempt an EXIF container parse on every file the viewer
    /// opened, video included.)
    #[test]
    fn the_rich_half_skips_the_families_that_cannot_have_it() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        for (name, family) in [
            ("y-cube-20mm.stl", Family::Model),
            ("zc-print-24l.gcode", Family::Gcode),
            ("n-doc-3p.pdf", Family::Pdf),
        ] {
            let rich = RichMeta::read(&dir.join(name), family, false);
            assert!(rich.exif.is_empty(), "{name}");
            assert!(rich.font.is_none(), "{name}");
            assert!(rich.av_format.is_none(), "{name}");
        }
    }

    /// **Nobody probes twice.** A container no sniffer names has an empty label
    /// until somebody says what it is — and the app, which probed the file to
    /// open it at all, says so through `with_doc` rather than making the info
    /// panel ask ffmpeg a second time.
    #[test]
    fn an_unnamed_container_takes_the_apps_word_for_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("clip.mkv");
        std::fs::write(&path, b"not really a matroska file").expect("write");
        let cheap = Meta::read_cheap(&path);
        assert_eq!(cheap.family, Family::Unknown);
        assert_eq!(cheap.format, "", "the bytes did not say");

        let named =
            cheap
                .clone()
                .with_doc(Some(DocKind::Video), Some((1920, 1080)), Some("H264 / AAC"));
        assert_eq!(named.format, "H264 / AAC");
        // …and with the label already in hand, the expensive half has nothing
        // to ask.
        let rich = RichMeta::read(&path, named.family, named.format.is_empty());
        assert!(rich.av_format.is_none(), "it probed anyway");

        // An animated container wears the suffix, once, however many times the
        // document's facts are applied.
        let gif = Meta {
            format: "GIF".into(),
            ..Default::default()
        };
        let twice = gif
            .with_doc(Some(DocKind::AnimatedStill), None, None)
            .with_doc(Some(DocKind::AnimatedStill), None, None);
        assert_eq!(twice.format, "GIF (animated)");
    }

    /// §6 M10 opened `.ai` through the PDF path; this is what the bar calls it.
    /// The bytes are a PDF's — `w-art-1p.ai` is byte-for-byte a copy of
    /// `r-xobject-1p.pdf` — so the name is the only place the other fact lives.
    #[test]
    fn an_illustrator_file_is_called_one() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        let ai = Meta::read(&dir.join("w-art-1p.ai"), Some(DocKind::Pdf), None);
        assert_eq!(ai.format, "Illustrator");
        // The panel has room for the long form, and for the one thing somebody
        // wondering why it opened at all wants told.
        assert_eq!(
            ai.rows()[0],
            ("Format".to_string(), "Adobe Illustrator (PDF)".to_string())
        );
        // A PDF is still a PDF, under any of its own names.
        let pdf = Meta::read(&dir.join("n-doc-3p.pdf"), Some(DocKind::Pdf), None);
        assert_eq!(pdf.format, "PDF");
        assert_eq!(pdf.rows()[0], ("Format".to_string(), "PDF".to_string()));
        // Case is not a fact about a file name.
        assert!(has_extension(Path::new("art.AI"), "ai"));
        assert!(!has_extension(Path::new("art.aim"), "ai"));
    }
}
