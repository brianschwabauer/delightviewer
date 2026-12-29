//! Edits kept **beside the viewer, not beside the file**: everything an edit
//! session did to a picture, an animation, a page, a drawing, a clip or a
//! sound, remembered between sessions without a single file landing in the
//! folder the files are in.
//!
//! **Where.** `$XDG_DATA_HOME/delightviewer/edits/` (`~/.local/share/…` when
//! the variable is unset) — the same spelling `signature.rs` uses for the
//! adopted signatures. One small pretty-printed JSON file per picture, named
//! by the picture's [`Fingerprint`] in hex.
//!
//! **Which picture.** The fingerprint is of the file's *content identity* —
//! its length, its first 64 KiB, its last 64 KiB and eight 4 KiB blocks
//! spread evenly between them — not of its path, so an entry follows the file
//! through a rename or a move to another folder, and stops matching the
//! moment the file's bytes change (a save over it bakes the edits in, and a
//! second helping on top of them would be the grade twice). The blocks are
//! what keep two pictures apart whose ends agree: two frames of a burst can
//! share a header and an EXIF trailer byte for byte. At most 160 KiB is read
//! whatever the file's size (a smaller file is read whole), so it is cheap
//! enough to take when an edit session opens.
//!
//! **What.** The whole edit document but two parts: the annotations, the
//! grade ([`GradeParams`], every field), the finish ([`Finish`], the mixer
//! included), the crop, the user's own orientation, the straighten and
//! keystones on top of it, a clip's trim and cuts, and its gain. Form answers
//! are not kept: they can be private, and an unsaved one has no business on
//! disk. Nor is the undo history. A kept screenshot's annotations live beside
//! it in `marks.json` (`crate::kept`), so its entry holds none.
//!
//! **Version 2** added the annotations, the trim, the cuts and the gain. A
//! version 1 entry reads as one with none of them.
//!
//! **How.** Read tolerantly: a field this version does not know is ignored, a
//! field it expects and does not find is that field's default, and a file that
//! is not an entry at all is no entry. Written atomically — a temp file in the
//! same directory, then a rename over the old one — so a crash halfway through
//! a write leaves the old entry or the new one, never half of either.
//!
//! The copied **look** (`Ctrl`+`Shift`+`c` in the app) lives one level up, in
//! `look.json`, in the same JSON shape as an entry's grade and finish: one
//! clipboard for looks, shared by every window and kept across restarts.
//!
//! Every function has a twin on [`Store`], whose directory is the caller's —
//! which is how the tests keep out of the real one.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::edit::{Annot, EditDoc, Rect};
use crate::grade::{Band, Finish, GradeParams, Mixer};
use crate::still::Orientation;

/// The entry format's version. A later version's entry is still read field
/// by field, which is what tolerant means.
pub const VERSION: u32 = 2;

/// How much of each end of a file the fingerprint reads.
const EDGE: u64 = 64 * 1024;
/// How many blocks it reads between the ends, and how long each is.
const BLOCKS: u64 = 8;
const BLOCK: u64 = 4 * 1024;
/// Everything the fingerprint reads of a long file. A file no longer than
/// this is read whole.
const WHOLE: u64 = 2 * EDGE + BLOCKS * BLOCK;

// ── The fingerprint ────────────────────────────────────────────────────────

/// A file's content identity: a 128-bit hash of its length, its first 64 KiB,
/// its last 64 KiB and eight 4 KiB blocks evenly spaced between them — or of
/// the whole file, when it is no longer than all of that together. Not
/// cryptographic, and not meant to be — it tells one picture from another,
/// not a picture from an attacker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub u128);

impl Fingerprint {
    /// 32 lowercase hex digits: the entry's file name, without its `.json`.
    pub fn hex(self) -> String {
        format!("{:032x}", self.0)
    }

    /// The fingerprint of the file at `path`.
    pub fn of(path: &Path) -> std::io::Result<Fingerprint> {
        use std::io::Seek;
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let mut parts = Vec::new();
        for (at, n) in spans(len) {
            let mut part = vec![0u8; n as usize];
            file.seek(std::io::SeekFrom::Start(at))?;
            file.read_exact(&mut part)?;
            parts.push(part);
        }
        let parts: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        Ok(Fingerprint::of_parts(len, &parts))
    }

    /// The hash itself, of the length and what [`Fingerprint::of`] reads, in
    /// the order it reads it.
    pub fn of_parts(len: u64, parts: &[&[u8]]) -> Fingerprint {
        let mut hi = Fnv::new(FNV_OFFSET);
        let mut lo = Fnv::new(FNV_OFFSET_ALT);
        for h in [&mut hi, &mut lo] {
            h.feed(&len.to_le_bytes());
            for (i, part) in parts.iter().enumerate() {
                // A separator, so two parts cannot be read as one longer run
                // of bytes.
                if i > 0 {
                    h.feed(&[0xff]);
                }
                h.feed(part);
            }
        }
        Fingerprint(((hi.0 as u128) << 64) | lo.0 as u128)
    }
}

/// What the fingerprint reads of a file `len` bytes long, as `(offset,
/// length)`: the whole of it when it is no longer than [`WHOLE`]; otherwise
/// the head, a block at the middle of each of eight equal stretches of what
/// lies between the ends, and the tail. Nothing overlaps, and the blocks stay
/// clear of both ends.
fn spans(len: u64) -> Vec<(u64, u64)> {
    if len <= WHOLE {
        return vec![(0, len)];
    }
    // Over WHOLE, each stretch is longer than a block.
    let stretch = (len - 2 * EDGE) / BLOCKS;
    let mut out = vec![(0, EDGE)];
    out.extend((0..BLOCKS).map(|i| (EDGE + i * stretch + (stretch - BLOCK) / 2, BLOCK)));
    out.push((len - EDGE, EDGE));
    out
}

/// FNV-1a, 64 bits: the standard offset basis, and a second one for the low
/// half — the basis with its halves swapped — so the two passes over the same
/// bytes land on unrelated words.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_OFFSET_ALT: u64 = 0x8422_2325_cbf2_9ce4;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

struct Fnv(u64);

impl Fnv {
    fn new(basis: u64) -> Fnv {
        Fnv(basis)
    }

    fn feed(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= *b as u64;
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }
}

// ── What is kept ───────────────────────────────────────────────────────────

/// The front end a grade went through: a RAW's developed sensor data, or a
/// finished picture's pixels — the camera's embedded preview of a RAW among
/// them. The same slider means a different thing on the two (the RAW's
/// exposure is a gain on linear sensor data, the picture's a push on a tone
/// curve that has already been applied), so a grade made on one is not the
/// same picture on the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Raw,
    Srgb,
}

impl SourceKind {
    /// Its name in an entry.
    fn name(self) -> &'static str {
        match self {
            SourceKind::Raw => "raw",
            SourceKind::Srgb => "srgb",
        }
    }

    /// An entry's name for one; anything else is no kind at all.
    fn from_name(name: &str) -> Option<SourceKind> {
        match name {
            "raw" => Some(SourceKind::Raw),
            "srgb" => Some(SourceKind::Srgb),
            _ => None,
        }
    }

    /// What to say when a grade made on this front end is not put on the
    /// other one.
    pub fn withheld_note(self) -> &'static str {
        match self {
            SourceKind::Raw => "Edits were made on the RAW; not applied to the preview",
            SourceKind::Srgb => "Edits were made on the preview; not applied to the RAW",
        }
    }
}

/// What an entry holds: an edit document without its form answers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StoredEdit {
    /// As `EditDoc::annots` are: in the grid the crop is in.
    pub annots: Vec<Annot>,
    pub grade: GradeParams,
    pub finish: Finish,
    /// In display-oriented source pixels, as `EditDoc::crop` is.
    pub crop: Option<Rect>,
    /// The user's own turn and flip, on top of the file's tag.
    pub orient: Orientation,
    /// The free-angle straighten on top of that, in degrees, as
    /// `EditDoc::straighten` is. An entry written before there was one says
    /// nothing about it, and nothing is zero.
    pub straighten: f64,
    /// The keystones on top of the straighten, as `EditDoc::keystone_v` and
    /// `keystone_h` are; absent from an older entry, and then zero.
    pub keystone_v: f64,
    pub keystone_h: f64,
    /// A clip's in and out points, as marked (`EditDoc::trim`).
    pub trim: Option<(i64, i64)>,
    /// A clip's cuts, as `EditDoc::cuts` are.
    pub cuts: Vec<(i64, i64)>,
    /// A clip's or a sound's gain, in decibels.
    pub gain_db: f32,
    /// The front end the grade and the finish were made through. `None` in
    /// an entry written before it was recorded, which is taken to be made on
    /// whatever it is opened on, and in any entry that is not a still's.
    pub source: Option<SourceKind>,
    /// The size of the picture the crop and the straighten were made
    /// against: its pixels with the file's own orientation applied, before
    /// the entry's turn. `None` in an entry written before it was recorded,
    /// and then the size is not checked.
    pub size: Option<(u32, u32)>,
}

/// What [`StoredEdit::apply_for`] did not put back, because the picture it
/// was opened on is not the one the entry was made on. Only parts that held
/// something count: a neutral grade left out is nothing lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Withheld {
    /// The grade and the finish, made through the other front end.
    pub look: bool,
    /// The crop, the straighten and the annotations, made against another
    /// size.
    pub frame: bool,
}

impl Withheld {
    pub fn any(self) -> bool {
        self.look || self.frame
    }
}

impl StoredEdit {
    /// What of `doc` an entry keeps: all of it but the form answers. Not what
    /// it was made against: that is the caller's to say ([`StoredEdit::on`]).
    pub fn from_doc(doc: &EditDoc) -> StoredEdit {
        StoredEdit {
            annots: doc.annots.clone(),
            grade: doc.grade,
            finish: doc.finish,
            crop: doc.crop,
            orient: doc.orient,
            straighten: doc.straighten,
            keystone_v: doc.keystone_v,
            keystone_h: doc.keystone_h,
            trim: doc.trim,
            cuts: doc.cuts.clone(),
            gain_db: doc.gain_db,
            source: None,
            size: None,
        }
    }

    /// The same edit, made on `source` at `size`.
    pub fn on(self, source: SourceKind, size: Option<(u32, u32)>) -> StoredEdit {
        StoredEdit {
            source: Some(source),
            size,
            ..self
        }
    }

    /// The edit alone, without what it was made against — for asking
    /// whether two entries would put the same edit on a picture.
    pub fn settings(self) -> StoredEdit {
        StoredEdit {
            source: None,
            size: None,
            ..self
        }
    }

    /// Would an entry made of `doc` now put the same edit on the file as this
    /// one? What either was made on is not compared, and the form answers are
    /// not in the question. With `annots` false the annotations are left out
    /// of it too, for an entry that holds none (a kept screenshot's). Compared
    /// field by field, so asking every frame costs no allocation.
    pub fn holds(&self, doc: &EditDoc, annots: bool) -> bool {
        (!annots || self.annots == doc.annots)
            && self.grade == doc.grade
            && self.finish == doc.finish
            && self.crop == doc.crop
            && self.orient == doc.orient
            && self.straighten == doc.straighten
            && self.keystone_v == doc.keystone_v
            && self.keystone_h == doc.keystone_h
            && self.trim == doc.trim
            && self.cuts == doc.cuts
            && self.gain_db == doc.gain_db
    }

    /// Put it into `doc`, leaving the form answers as they were. All of it,
    /// whatever it was made on: see [`StoredEdit::apply_for`] for a picture
    /// that may differ.
    pub fn apply_to(&self, doc: &mut EditDoc) {
        doc.annots.clone_from(&self.annots);
        doc.grade = self.grade;
        doc.finish = self.finish;
        doc.crop = self.crop;
        doc.orient = self.orient;
        doc.straighten = self.straighten;
        doc.keystone_v = self.keystone_v;
        doc.keystone_h = self.keystone_h;
        doc.trim = self.trim;
        doc.cuts.clone_from(&self.cuts);
        doc.gain_db = self.gain_db;
    }

    /// Put into a still's `doc` what still means the same thing on a picture
    /// seen through `source` at `size`: the grade and the finish only when
    /// the entry was made through the same front end; the crop, the
    /// straighten and the annotations, which are coordinates on the picture,
    /// only when it was made at the same size; the turn always. An entry that
    /// does not say what it was made on matches anything.
    pub fn apply_for(&self, doc: &mut EditDoc, source: SourceKind, size: (u32, u32)) -> Withheld {
        let look_fits = self.source.is_none_or(|s| s == source);
        let frame_fits = self.size.is_none_or(|s| s == size);
        doc.orient = self.orient;
        // A still has none of these; they go back as they are, like the turn.
        doc.trim = self.trim;
        doc.cuts.clone_from(&self.cuts);
        doc.gain_db = self.gain_db;
        if look_fits {
            doc.grade = self.grade;
            doc.finish = self.finish;
        }
        if frame_fits {
            doc.crop = self.crop;
            doc.straighten = self.straighten;
            doc.keystone_v = self.keystone_v;
            doc.keystone_h = self.keystone_h;
            doc.annots.clone_from(&self.annots);
        }
        Withheld {
            look: !look_fits && !(self.grade.is_identity() && self.finish.is_identity()),
            frame: !frame_fits
                && (self.crop.is_some()
                    || self.straighten != 0.0
                    || self.keystone_v != 0.0
                    || self.keystone_h != 0.0
                    || !self.annots.is_empty()),
        }
    }

    /// Nothing worth keeping: an entry for this is an entry to remove.
    pub fn is_neutral(&self) -> bool {
        self.annots.is_empty()
            && self.grade.is_identity()
            && self.finish.is_identity()
            && self.crop.is_none()
            && self.orient == Orientation::Normal
            && self.straighten == 0.0
            && self.keystone_v == 0.0
            && self.keystone_h == 0.0
            && self.trim.is_none()
            && self.cuts.is_empty()
            && self.gain_db == 0.0
    }

    /// This entry for the file a save wrote over itself from `baked`, a
    /// session that never had the entry on.
    ///
    /// The look always carries. When the save baked only a turn or a flip,
    /// the crop, the straighten, the keystones and the annotations carry
    /// through it, as a session's do when it is turned, and the entry's own
    /// turn becomes the one that shows the new pixels as it showed the old.
    /// A save that baked a crop, a straighten or a keystone left no frame
    /// the entry's could go back on, so none of it carries.
    pub fn through_save(&self, baked: &EditDoc) -> StoredEdit {
        let look = StoredEdit {
            grade: self.grade,
            finish: self.finish,
            trim: self.trim,
            cuts: self.cuts.clone(),
            gain_db: self.gain_db,
            source: self.source,
            ..StoredEdit::default()
        };
        let reframed = baked.crop.is_some()
            || baked.straighten != 0.0
            || baked.keystone_v != 0.0
            || baked.keystone_h != 0.0;
        if reframed {
            return look;
        }
        let turn = baked.orient;
        if turn == Orientation::Normal {
            return self.clone();
        }
        // Carried through a turn only on a grid of known size.
        let Some((w, h)) = self.size else {
            return look;
        };
        let mut doc = EditDoc::default();
        self.apply_to(&mut doc);
        let (gw, gh) = self.orient.apply_to_size(w, h);
        doc.reorient(turn, gw as f32, gh as f32);
        // The new pixels are the old ones turned by `turn`, so the entry's
        // turn undoes that first: the same grid as `doc` shows on the old.
        doc.orient = turn.inverse().then(self.orient).then(turn);
        StoredEdit {
            source: self.source,
            size: Some(turn.apply_to_size(w, h)),
            ..StoredEdit::from_doc(&doc)
        }
    }
}

/// A whole entry, as it is on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub version: u32,
    /// Where the picture was when the entry was written. Only informational —
    /// the fingerprint is what finds it.
    pub path: PathBuf,
    /// Seconds since the Unix epoch.
    pub saved_at: u64,
    pub edit: StoredEdit,
}

/// A copied look: a grade and a finish, and nothing about the frame.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StoredLook {
    pub grade: GradeParams,
    pub finish: Finish,
}

// ── The JSON ───────────────────────────────────────────────────────────────
//
// Mirrors of the library's types, for the one place they are written down:
// `Finish` and `Rect` are plain data with no serde of their own, and an
// orientation is kept as its EXIF number (1–8), the spelling every other tool
// already uses for it. Every struct defaults field by field, which is the
// tolerance.

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct BandJson {
    hue: f64,
    sat: f64,
    lum: f64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct MixerJson {
    bands: Vec<BandJson>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct FinishJson {
    vignette: f64,
    pop: f64,
    sharpen: f64,
    denoise: f64,
    mixer: MixerJson,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct RectJson {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct EditJson {
    /// In the JSON `crate::kept` writes for a screenshot's marks
    /// ([`annots_to_json`]). Each one is read on its own, so one this version
    /// cannot read costs only itself.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    annots: Vec<serde_json::Value>,
    grade: GradeParams,
    finish: FinishJson,
    crop: Option<RectJson>,
    orientation: Option<u16>,
    straighten: f64,
    /// Written only when off zero, so an entry without a keystone is the
    /// entry it was before there were any.
    #[serde(skip_serializing_if = "is_zero")]
    keystone_v: f64,
    #[serde(skip_serializing_if = "is_zero")]
    keystone_h: f64,
    /// `[in, out]` in source microseconds. Absent is no trim.
    #[serde(skip_serializing_if = "Option::is_none")]
    trim: Option<[i64; 2]>,
    /// `[start, end]` pairs in source microseconds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cuts: Vec<[i64; 2]>,
    #[serde(skip_serializing_if = "is_zero_f32")]
    gain_db: f32,
    /// `"raw"` or `"srgb"`. Absent, or anything else, is not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    /// `[width, height]`. Absent, or with a zero in it, is not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<[u32; 2]>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct EntryJson {
    version: u32,
    path: String,
    saved_at: u64,
    edit: EditJson,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct LookJson {
    version: u32,
    grade: GradeParams,
    finish: FinishJson,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

fn is_zero_f32(v: &f32) -> bool {
    *v == 0.0
}

/// Annotations as JSON values: the `Annot` derive's own spelling. An entry
/// and a kept screenshot's `marks.json` both write them through here.
pub(crate) fn annots_to_json(annots: &[Annot]) -> Vec<serde_json::Value> {
    annots
        .iter()
        .filter_map(|a| serde_json::to_value(a).ok())
        .collect()
}

/// Annotations back from [`annots_to_json`]'s values. One that does not read
/// is left out and the rest are kept.
pub(crate) fn annots_from_json(values: Vec<serde_json::Value>) -> Vec<Annot> {
    values
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect()
}

/// A number from a file, or the neutral value when it is not a real one —
/// JSON cannot say NaN, but a hand edit can say 1e999.
fn real(v: f64, neutral: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        neutral
    }
}

fn finish_to_json(f: &Finish) -> FinishJson {
    FinishJson {
        vignette: f.vignette,
        pop: f.pop,
        sharpen: f.sharpen,
        denoise: f.denoise,
        mixer: MixerJson {
            bands: f
                .mixer
                .bands
                .iter()
                .map(|b| BandJson {
                    hue: b.hue,
                    sat: b.sat,
                    lum: b.lum,
                })
                .collect(),
        },
    }
}

fn finish_from_json(j: &FinishJson) -> Finish {
    let mut bands = [Band::default(); 8];
    // A short list fills the bands it has; a long one is cut to eight.
    for (b, j) in bands.iter_mut().zip(&j.mixer.bands) {
        *b = Band {
            hue: real(j.hue, 0.0),
            sat: real(j.sat, 0.0),
            lum: real(j.lum, 0.0),
        };
    }
    Finish {
        vignette: real(j.vignette, 0.0),
        pop: real(j.pop, 0.0),
        sharpen: real(j.sharpen, 0.0),
        denoise: real(j.denoise, 0.0),
        mixer: Mixer { bands },
    }
}

fn grade_from_json(g: GradeParams) -> GradeParams {
    let d = GradeParams::default();
    GradeParams {
        exposure: real(g.exposure, d.exposure),
        contrast: real(g.contrast, d.contrast),
        temperature: real(g.temperature, d.temperature),
        tint: real(g.tint, d.tint),
        saturation: real(g.saturation, d.saturation),
        vibrance: real(g.vibrance, d.vibrance),
        highlights: real(g.highlights, d.highlights),
        shadows: real(g.shadows, d.shadows),
    }
}

fn edit_to_json(e: &StoredEdit) -> EditJson {
    EditJson {
        annots: annots_to_json(&e.annots),
        grade: e.grade,
        finish: finish_to_json(&e.finish),
        crop: e.crop.map(|r| RectJson {
            x0: r.x0,
            y0: r.y0,
            x1: r.x1,
            y1: r.y1,
        }),
        orientation: Some(e.orient.to_exif()),
        straighten: e.straighten,
        keystone_v: e.keystone_v,
        keystone_h: e.keystone_h,
        trim: e.trim.map(|(a, b)| [a, b]),
        cuts: e.cuts.iter().map(|&(a, b)| [a, b]).collect(),
        gain_db: e.gain_db,
        source: e.source.map(|k| k.name().to_string()),
        size: e.size.map(|(w, h)| [w, h]),
    }
}

fn edit_from_json(j: EditJson) -> StoredEdit {
    let crop = j
        .crop
        .as_ref()
        .filter(|r| [r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.is_finite()))
        .map(|r| {
            Rect::from_corners(
                crate::edit::Point::new(r.x0, r.y0),
                crate::edit::Point::new(r.x1, r.y1),
            )
        })
        .filter(|r| r.width() > 0.0 && r.height() > 0.0);
    StoredEdit {
        annots: annots_from_json(j.annots),
        grade: grade_from_json(j.grade),
        finish: finish_from_json(&j.finish),
        crop,
        orient: j
            .orientation
            .map(Orientation::from_exif)
            .unwrap_or_default(),
        // Held to the range and the tenths the controls work in, so a hand
        // edit cannot turn a picture past what the frame arithmetic is for.
        straighten: crate::edit::straighten_clamped(real(j.straighten, 0.0)),
        keystone_v: crate::edit::keystone_clamped(real(j.keystone_v, 0.0)),
        keystone_h: crate::edit::keystone_clamped(real(j.keystone_h, 0.0)),
        // As marked: the app sorts and clamps them against the real
        // duration, as it does a fresh mark.
        trim: j.trim.map(|[a, b]| (a, b)),
        cuts: j.cuts.iter().map(|&[a, b]| (a, b)).collect(),
        gain_db: if j.gain_db.is_finite() {
            j.gain_db
        } else {
            0.0
        },
        source: j.source.as_deref().and_then(SourceKind::from_name),
        size: j
            .size
            .filter(|[w, h]| *w > 0 && *h > 0)
            .map(|[w, h]| (w, h)),
    }
}

/// An entry's JSON, from its parts.
fn entry_to_json(version: u32, path: &Path, saved_at: u64, edit: &StoredEdit) -> String {
    let j = EntryJson {
        version,
        path: path.to_string_lossy().into_owned(),
        saved_at,
        edit: edit_to_json(edit),
    };
    serde_json::to_string_pretty(&j).unwrap_or_default()
}

impl Entry {
    pub fn to_json(&self) -> String {
        entry_to_json(self.version, &self.path, self.saved_at, &self.edit)
    }

    /// `None` for anything that is not a JSON object.
    pub fn from_json(text: &str) -> Option<Entry> {
        if !matches!(serde_json::from_str(text), Ok(serde_json::Value::Object(_))) {
            return None;
        }
        let j: EntryJson = serde_json::from_str(text).ok()?;
        Some(Entry {
            version: j.version,
            path: PathBuf::from(j.path),
            saved_at: j.saved_at,
            edit: edit_from_json(j.edit),
        })
    }
}

impl StoredLook {
    pub fn to_json(&self) -> String {
        let j = LookJson {
            version: VERSION,
            grade: self.grade,
            finish: finish_to_json(&self.finish),
        };
        serde_json::to_string_pretty(&j).unwrap_or_default()
    }

    pub fn from_json(text: &str) -> Option<StoredLook> {
        if !matches!(serde_json::from_str(text), Ok(serde_json::Value::Object(_))) {
            return None;
        }
        let j: LookJson = serde_json::from_str(text).ok()?;
        Some(StoredLook {
            grade: grade_from_json(j.grade),
            finish: finish_from_json(&j.finish),
        })
    }
}

// ── Where they live ────────────────────────────────────────────────────────

/// A store rooted at a directory: entries in `edits/` under it, the copied
/// look in `look.json` beside that.
#[derive(Debug, Clone, PartialEq)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn at(root: impl Into<PathBuf>) -> Store {
        Store { root: root.into() }
    }

    /// `$XDG_DATA_HOME/delightviewer`, or `~/.local/share/delightviewer`.
    /// `None` when neither variable names an absolute directory — unset,
    /// empty, or relative — which is no home to keep anything in: an empty
    /// `HOME` would otherwise put the store under whatever directory the
    /// viewer was started in.
    pub fn user() -> Option<Store> {
        user_root(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME")).map(Store::at)
    }

    pub fn edits_dir(&self) -> PathBuf {
        self.root.join("edits")
    }

    pub fn entry_path(&self, fp: Fingerprint) -> PathBuf {
        self.edits_dir().join(format!("{}.json", fp.hex()))
    }

    pub fn look_path(&self) -> PathBuf {
        self.root.join("look.json")
    }

    /// The entry for `fp`. A missing file, an unreadable one and one that is
    /// not an entry all read as no entry.
    pub fn load_entry(&self, fp: Fingerprint) -> Option<Entry> {
        let text = std::fs::read_to_string(self.entry_path(fp)).ok()?;
        Entry::from_json(&text)
    }

    pub fn load_fp(&self, fp: Fingerprint) -> Option<StoredEdit> {
        self.load_entry(fp).map(|e| e.edit)
    }

    /// Keep `edit` for the picture `fp`, which is at `source` now.
    pub fn save_fp(
        &self,
        fp: Fingerprint,
        source: &Path,
        edit: &StoredEdit,
    ) -> std::io::Result<()> {
        let text = entry_to_json(VERSION, source, now_secs(), edit);
        write_atomic(&self.entry_path(fp), &text)
    }

    /// Forget `fp`. Forgetting what was never kept is not an error.
    pub fn remove_fp(&self, fp: Fingerprint) -> std::io::Result<()> {
        match std::fs::remove_file(self.entry_path(fp)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// The entry for the picture at `path`, fingerprinted now.
    pub fn load(&self, path: &Path) -> Option<StoredEdit> {
        self.load_fp(Fingerprint::of(path).ok()?)
    }

    pub fn save(&self, path: &Path, edit: &StoredEdit) -> std::io::Result<()> {
        self.save_fp(Fingerprint::of(path)?, path, edit)
    }

    pub fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.remove_fp(Fingerprint::of(path)?)
    }

    pub fn load_look(&self) -> Option<StoredLook> {
        let text = std::fs::read_to_string(self.look_path()).ok()?;
        StoredLook::from_json(&text)
    }

    pub fn save_look(&self, look: &StoredLook) -> std::io::Result<()> {
        write_atomic(&self.look_path(), &look.to_json())
    }
}

/// The entry for the picture at `path`, from the user's store.
pub fn load(path: &Path) -> Option<StoredEdit> {
    Store::user()?.load(path)
}

pub fn save(path: &Path, edit: &StoredEdit) -> std::io::Result<()> {
    store_or_err()?.save(path, edit)
}

pub fn remove(path: &Path) -> std::io::Result<()> {
    store_or_err()?.remove(path)
}

pub fn load_look() -> Option<StoredLook> {
    Store::user()?.load_look()
}

pub fn save_look(look: &StoredLook) -> std::io::Result<()> {
    store_or_err()?.save_look(look)
}

/// [`Store::user`]'s directory, from the two variables' values.
fn user_root(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    let base =
        absolute(xdg_data_home).or_else(|| absolute(home).map(|h| h.join(".local/share")))?;
    Some(base.join("delightviewer"))
}

fn store_or_err() -> std::io::Result<Store> {
    Store::user()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no data directory"))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `text` at `dest`, all or nothing: written beside it under a temporary
/// name and renamed over it, which on one filesystem is a single step.
pub(crate) fn write_atomic(dest: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = crate::save::temp_sibling(dest);
    let written = std::fs::write(&temp, text).and_then(|()| std::fs::rename(&temp, dest));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited() -> StoredEdit {
        let mut finish = Finish {
            vignette: -0.3,
            pop: 0.25,
            sharpen: 0.5,
            denoise: -0.4,
            ..Finish::default()
        };
        finish.mixer.bands[2] = Band {
            hue: 0.2,
            sat: -0.5,
            lum: 0.1,
        };
        finish.mixer.bands[7].lum = -0.9;
        StoredEdit {
            grade: GradeParams {
                exposure: 0.7,
                contrast: 1.2,
                temperature: -0.45,
                tint: 0.3,
                saturation: 0.8,
                vibrance: 0.2,
                highlights: -0.6,
                shadows: 0.4,
            },
            finish,
            crop: Some(Rect {
                x0: 10.0,
                y0: 20.0,
                x1: 300.5,
                y1: 200.0,
            }),
            orient: Orientation::Rotate90,
            straighten: -2.9,
            keystone_v: 18.0,
            keystone_h: -7.0,
            ..StoredEdit::default()
        }
    }

    /// One of every annotation there is.
    fn every_annot() -> Vec<Annot> {
        use crate::edit::{AnnotOp, Point, Span, Style};
        let style = Style {
            color: [200, 30, 40, 255],
            width: 6.5,
        };
        let rect = Rect {
            x0: 1.5,
            y0: 2.0,
            x1: 90.25,
            y1: 70.0,
        };
        vec![
            Annot::always(AnnotOp::Arrow {
                from: Point::new(1.0, 2.0),
                to: Point::new(30.5, 40.25),
                style,
            }),
            Annot::paged(
                AnnotOp::Rect {
                    rect,
                    style,
                    angle: 0.3,
                },
                1,
            ),
            Annot::timed(
                AnnotOp::Ellipse {
                    rect,
                    style,
                    angle: -0.2,
                },
                Span {
                    start_us: 1_000_000,
                    end_us: 6_000_000,
                },
            ),
            Annot::always(AnnotOp::Freehand {
                points: vec![Point::new(0.0, 0.0), Point::new(3.0, 4.0)],
                style,
            }),
            Annot::always(AnnotOp::Text {
                at: Point::new(5.0, 6.0),
                text: "two\nlines — “quoted”".to_string(),
                color: style.color,
                size: 22.4,
            }),
            Annot::always(AnnotOp::Highlight {
                rect,
                color: [255, 230, 0, 255],
                angle: 0.0,
            }),
            Annot::always(AnnotOp::Pixelate {
                rect,
                block: 6.0,
                angle: 0.1,
            }),
            Annot::paged(
                AnnotOp::Signature {
                    rect,
                    angle: 0.05,
                    ink: crate::signature::Ink::Drawn(vec![vec![
                        Point::new(0.0, 0.5),
                        Point::new(1.0, 0.25),
                    ]]),
                    color: [10, 10, 60, 255],
                },
                0,
            ),
            Annot::always(AnnotOp::Signature {
                rect,
                angle: 0.0,
                ink: crate::signature::Ink::Typed {
                    text: "A. Name".to_string(),
                    font: "hand".to_string(),
                },
                color: [10, 10, 60, 255],
            }),
        ]
    }

    /// Every field an entry holds, set.
    fn everything() -> StoredEdit {
        StoredEdit {
            annots: every_annot(),
            trim: Some((500_000, 2_500_000)),
            cuts: vec![(1_000_000, 1_200_000), (1_800_000, 2_000_000)],
            gain_db: -4.5,
            ..edited()
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).expect("write");
    }

    fn picture(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    /// Every field the app sets comes back as it went in — the whole grade,
    /// the whole finish with all eight bands, the crop and the turn.
    #[test]
    fn an_entry_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let pic = dir.path().join("photo.jpg");
        write(&pic, &picture(200_000, 1));
        assert_eq!(store.load(&pic), None, "nothing kept yet");
        store.save(&pic, &edited()).expect("save");
        assert_eq!(store.load(&pic), Some(edited()));
        let fp = Fingerprint::of(&pic).expect("fp");
        let entry = store.load_entry(fp).expect("entry");
        assert_eq!(entry.version, VERSION);
        assert_eq!(entry.path, pic);
        assert!(entry.saved_at > 0);
        // One file, named by the fingerprint, and nothing next to the picture.
        let names: Vec<_> = std::fs::read_dir(store.edits_dir())
            .expect("dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![format!("{}.json", fp.hex())]);
        assert_eq!(fp.hex().len(), 32);
        store.remove(&pic).expect("remove");
        assert_eq!(store.load(&pic), None);
        store.remove(&pic).expect("forgetting twice is fine");
    }

    /// The whole of a document goes in and comes out through `from_doc` and
    /// `apply_to`, and the form answers, which an entry does not keep, are
    /// left alone.
    #[test]
    fn a_document_round_trips_through_an_entry() {
        use crate::edit::FillValue;
        let mut doc = EditDoc::default();
        everything().apply_to(&mut doc);
        doc.set_fill(0, 3, FillValue::Text("secret".to_string()));
        assert_eq!(StoredEdit::from_doc(&doc), everything());
        assert!(everything().holds(&doc, true));
        let mut other = EditDoc::default();
        other.set_fill(1, 0, FillValue::Toggle(true));
        StoredEdit::from_doc(&doc).apply_to(&mut other);
        assert_eq!(other.annots, doc.annots);
        assert_eq!(other.grade, doc.grade);
        assert_eq!(other.finish, doc.finish);
        assert_eq!(other.crop, doc.crop);
        assert_eq!(other.orient, doc.orient);
        assert_eq!(other.straighten, -2.9);
        assert_eq!((other.keystone_v, other.keystone_h), (18.0, -7.0));
        assert_eq!(other.trim, doc.trim);
        assert_eq!(other.cuts, doc.cuts);
        assert_eq!(other.gain_db, -4.5);
        assert_eq!(
            other.fill_for(1, 0),
            Some(&FillValue::Toggle(true)),
            "not an entry's to change"
        );
        assert_eq!(other.fill_for(0, 3), None);
        assert!(StoredEdit::from_doc(&EditDoc::default()).is_neutral());
        assert!(!edited().is_neutral());

        // `holds` asks about everything but the answers, and leaves the
        // annotations out when asked to.
        let mut moved = doc.clone();
        moved.annots.pop();
        assert!(!everything().holds(&moved, true));
        assert!(everything().holds(&moved, false));
        moved.trim = None;
        assert!(!everything().holds(&moved, false));
        assert!(StoredEdit::default().holds(&EditDoc::default(), true));
    }

    /// Everything an entry holds goes to disk and comes back: every kind of
    /// annotation, on a page or for a span, the trim, the cuts and the gain.
    /// The form answers never reach the file.
    #[test]
    fn a_whole_document_round_trips_on_disk() {
        use crate::edit::FillValue;
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let clip = dir.path().join("clip.pdf");
        write(&clip, &picture(5000, 4));
        let mut doc = EditDoc::default();
        everything().apply_to(&mut doc);
        doc.set_fill(0, 1, FillValue::Text("my passport number".to_string()));
        store
            .save(&clip, &StoredEdit::from_doc(&doc))
            .expect("save");
        assert_eq!(store.load(&clip), Some(everything()));
        let text = std::fs::read_to_string(store.entry_path(Fingerprint::of(&clip).expect("fp")))
            .expect("read");
        assert!(!text.contains("fills"), "{text}");
        assert!(!text.contains("passport"), "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(v["version"], 2);
        assert_eq!(v["edit"]["trim"], serde_json::json!([500_000, 2_500_000]));
        assert_eq!(v["edit"]["gain_db"], -4.5);
        assert_eq!(v["edit"]["annots"].as_array().map(Vec::len), Some(9));
        // The annotations are written as a screenshot's marks are.
        assert_eq!(
            v["edit"]["annots"],
            serde_json::to_value(every_annot()).expect("json")
        );
        // An edit without them writes none of their fields.
        store.save(&clip, &edited()).expect("save");
        let text = std::fs::read_to_string(store.entry_path(Fingerprint::of(&clip).expect("fp")))
            .expect("read");
        for absent in ["annots", "trim", "cuts", "gain_db"] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
    }

    /// A version 1 entry, written before the annotations, the trim, the cuts
    /// and the gain were kept, reads as one without them. An annotation this
    /// version cannot read costs only itself.
    #[test]
    fn a_version_1_entry_still_loads() {
        let text = r#"{
            "version": 1,
            "path": "/pics/a.jpg",
            "saved_at": 1700000000,
            "edit": {
                "grade": { "exposure": 0.5 },
                "finish": { "pop": 0.25 },
                "crop": { "x0": 1, "y0": 2, "x1": 30, "y1": 40 },
                "orientation": 6,
                "straighten": 1.5,
                "source": "srgb",
                "size": [800, 600]
            }
        }"#;
        let e = Entry::from_json(text).expect("an entry");
        assert_eq!(e.version, 1);
        assert_eq!(e.edit.grade.exposure, 0.5);
        assert_eq!(e.edit.orient, Orientation::Rotate90);
        assert!(e.edit.crop.is_some());
        assert!(e.edit.annots.is_empty());
        assert_eq!((e.edit.trim, e.edit.gain_db), (None, 0.0));
        assert!(e.edit.cuts.is_empty());
        assert_eq!(e.edit.source, Some(SourceKind::Srgb));

        let one = serde_json::to_value(&every_annot()[0]).expect("json");
        let mixed = format!(r#"{{"edit":{{"annots":[{one},{{"Bogus":1}},7]}}}}"#);
        let e = Entry::from_json(&mixed).expect("an entry");
        assert_eq!(e.edit.annots, vec![every_annot()[0].clone()]);
    }

    /// An entry that holds only annotations, only a trim, only cuts or only
    /// a gain is an edit, not an entry to remove.
    #[test]
    fn an_entry_with_only_marks_or_a_trim_is_not_neutral() {
        let marks = StoredEdit {
            annots: every_annot()[..1].to_vec(),
            ..StoredEdit::default()
        };
        assert!(!marks.is_neutral());
        let trimmed = StoredEdit {
            trim: Some((0, 1_000_000)),
            ..StoredEdit::default()
        };
        assert!(!trimmed.is_neutral());
        let cut = StoredEdit {
            cuts: vec![(1, 2)],
            ..StoredEdit::default()
        };
        assert!(!cut.is_neutral());
        let louder = StoredEdit {
            gain_db: 2.0,
            ..StoredEdit::default()
        };
        assert!(!louder.is_neutral());
        assert!(StoredEdit::default().is_neutral());
    }

    /// Unknown fields are ignored, missing ones are their defaults, numbers
    /// that are not real are neutral, and a file that is not an entry is no
    /// entry.
    #[test]
    fn an_entry_is_read_tolerantly() {
        let text = r#"{
            "version": 7,
            "from_the_future": [1, 2, 3],
            "edit": {
                "grade": { "exposure": 1.5, "sparkle": 9 },
                "finish": { "pop": 0.5, "mixer": { "bands": [ { "hue": 0.3 } ] } },
                "orientation": 3
            }
        }"#;
        let e = Entry::from_json(text).expect("an entry");
        assert_eq!(e.version, 7);
        assert_eq!(e.edit.grade.exposure, 1.5);
        assert_eq!(e.edit.grade.contrast, 1.0, "missing: the default");
        assert_eq!(e.edit.finish.pop, 0.5);
        assert_eq!(e.edit.finish.mixer.bands[0].hue, 0.3);
        assert_eq!(e.edit.finish.mixer.bands[1], Band::default());
        assert_eq!(e.edit.crop, None);
        assert_eq!(e.edit.orient, Orientation::Rotate180);
        assert_eq!(
            e.edit.straighten, 0.0,
            "an entry from before the straighten is level"
        );
        assert_eq!(e.path, PathBuf::new());
        let tilted = Entry::from_json(r#"{"edit":{"straighten":91.27}}"#).expect("entry");
        assert_eq!(
            tilted.edit.straighten, 45.0,
            "held to the range the frame is for"
        );
        assert!(!tilted.edit.is_neutral());
        assert_eq!(
            (e.edit.keystone_v, e.edit.keystone_h),
            (0.0, 0.0),
            "an entry from before the keystone has none"
        );
        let keyed =
            Entry::from_json(r#"{"edit":{"keystone_v":250.4,"keystone_h":-12.6}}"#).expect("entry");
        assert_eq!(
            (keyed.edit.keystone_v, keyed.edit.keystone_h),
            (100.0, -13.0)
        );
        assert!(!keyed.edit.is_neutral());

        let empty = Entry::from_json("{}").expect("an empty object is an empty entry");
        assert!(empty.edit.is_neutral());
        let huge = Entry::from_json(r#"{"edit":{"grade":{"exposure":1e999}}}"#);
        // serde_json reads 1e999 as infinity or refuses it; either way the
        // exposure that comes out is a real number.
        if let Some(h) = huge {
            assert!(h.edit.grade.exposure.is_finite());
        }
        let flat =
            Entry::from_json(r#"{"edit":{"crop":{"x0":5,"y0":5,"x1":5,"y1":9}}}"#).expect("entry");
        assert_eq!(flat.edit.crop, None, "an empty crop is no crop");

        for junk in [
            "",
            "not json",
            "[1,2]",
            "42",
            "\"edit\"",
            "{\"edit\": 5}",
            "{\"edit\":{\"grade\":\"x\"}",
        ] {
            assert_eq!(Entry::from_json(junk), None, "{junk:?}");
        }
        // And on disk: a corrupt file is no entry, not an error.
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let pic = dir.path().join("a.png");
        write(&pic, b"pixels");
        let fp = Fingerprint::of(&pic).expect("fp");
        std::fs::create_dir_all(store.edits_dir()).expect("dir");
        write(&store.entry_path(fp), b"{ \"version\": 1, \"edit\": ");
        assert_eq!(store.load(&pic), None);
    }

    /// The same bytes under another name, or in another folder, are the same
    /// picture; a changed byte at either end, or a changed length, is not.
    #[test]
    fn the_fingerprint_follows_the_content_not_the_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.jpg");
        let bytes = picture(300_000, 7);
        write(&a, &bytes);
        let fp = Fingerprint::of(&a).expect("fp");
        assert_eq!(Fingerprint::of(&a).expect("fp"), fp, "stable");

        let sub = dir.path().join("moved");
        std::fs::create_dir_all(&sub).expect("dir");
        let b = sub.join("renamed.jpg");
        std::fs::rename(&a, &b).expect("rename");
        assert_eq!(Fingerprint::of(&b).expect("fp"), fp, "a move keeps it");

        let store = Store::at(dir.path().join("store"));
        store.save(&b, &edited()).expect("save");
        let c = dir.path().join("again.jpg");
        std::fs::rename(&b, &c).expect("rename");
        assert_eq!(store.load(&c), Some(edited()), "the entry follows the file");

        let mut head = bytes.clone();
        head[10] ^= 1;
        write(&c, &head);
        assert_ne!(Fingerprint::of(&c).expect("fp"), fp, "an edit at the head");
        assert_eq!(store.load(&c), None);
        let mut tail = bytes.clone();
        let n = tail.len();
        tail[n - 3] ^= 1;
        write(&c, &tail);
        assert_ne!(Fingerprint::of(&c).expect("fp"), fp, "an edit at the tail");
        let mut longer = bytes.clone();
        longer.insert(150_000, 0);
        write(&c, &longer);
        assert_ne!(Fingerprint::of(&c).expect("fp"), fp, "a change of length");

        // Small files, empty files and two different small files.
        let small = dir.path().join("small");
        write(&small, b"abc");
        let tiny = Fingerprint::of(&small).expect("fp");
        write(&small, b"abd");
        assert_ne!(Fingerprint::of(&small).expect("fp"), tiny);
        write(&small, b"");
        assert!(Fingerprint::of(&small).is_ok(), "an empty file has one too");
    }

    /// Two pictures whose ends agree byte for byte — two frames of a burst
    /// can share a header and an EXIF trailer — are told apart by the
    /// blocks between the ends, and a file short enough to be read whole by
    /// any byte at all.
    #[test]
    fn the_fingerprint_reads_between_the_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("burst.jpg");
        let fp = |bytes: &[u8]| {
            write(&path, bytes);
            Fingerprint::of(&path).expect("fp")
        };

        let n = 1_000_000;
        let reads = spans(n);
        assert_eq!(reads.len(), 2 + BLOCKS as usize);
        assert_eq!(
            reads.iter().map(|r| r.1).sum::<u64>(),
            WHOLE,
            "160 KiB, no more"
        );
        assert_eq!(reads[0], (0, EDGE));
        assert_eq!(reads[reads.len() - 1], (n - EDGE, EDGE));
        for pair in reads.windows(2) {
            assert!(
                pair[0].0 + pair[0].1 <= pair[1].0,
                "in order, no overlap: {pair:?}"
            );
        }
        let a = picture(n as usize, 5);
        let same = fp(&a);
        for (at, len) in &reads[1..reads.len() - 1] {
            let mut b = a.clone();
            b[(at + len / 2) as usize] ^= 1;
            assert_ne!(fp(&b), same, "a change in the block at {at}");
        }

        // Just long enough to be read whole: a byte the two ends never
        // reached is read now.
        let m = WHOLE as usize - 10;
        assert_eq!(spans(m as u64), vec![(0, m as u64)]);
        let c = picture(m, 9);
        let whole = fp(&c);
        let mut d = c.clone();
        d[m / 2] ^= 1;
        assert_ne!(fp(&d), whole);
        assert_eq!(spans(WHOLE + 1).len(), 2 + BLOCKS as usize);
        assert_eq!(spans(0), vec![(0, 0)]);
    }

    /// An entry says what it was made on — the front end and the size — and
    /// a picture that differs gets back only what still means the same thing
    /// there: no grade from the RAW on its preview, no crop from another
    /// size, the turn always. An entry from before either was written down
    /// fits anything.
    #[test]
    fn an_entry_made_on_another_picture_puts_back_only_what_still_fits() {
        let made = StoredEdit {
            annots: every_annot(),
            ..edited()
        }
        .on(SourceKind::Raw, Some((5202, 3465)));
        assert_eq!(
            made.clone().settings(),
            StoredEdit {
                annots: every_annot(),
                ..edited()
            }
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let pic = dir.path().join("IMG_1.CR2");
        write(&pic, &picture(4000, 2));
        store.save(&pic, &made).expect("save");
        assert_eq!(store.load(&pic), Some(made.clone()), "both round-trip");
        let text = std::fs::read_to_string(store.entry_path(Fingerprint::of(&pic).expect("fp")))
            .expect("read");
        let v: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(v["edit"]["source"], "raw");
        assert_eq!(v["edit"]["size"], serde_json::json!([5202, 3465]));

        // On what it was made on: all of it.
        let mut doc = EditDoc::default();
        assert_eq!(
            made.apply_for(&mut doc, SourceKind::Raw, (5202, 3465)),
            Withheld::default()
        );
        assert_eq!(StoredEdit::from_doc(&doc), made.clone().settings());

        // On the camera's preview, which is another front end and another
        // size: the turn and nothing else.
        let mut doc = EditDoc::default();
        let left = made.apply_for(&mut doc, SourceKind::Srgb, (5184, 3456));
        assert_eq!(
            left,
            Withheld {
                look: true,
                frame: true
            }
        );
        assert!(left.any());
        assert!(doc.grade.is_identity() && doc.finish.is_identity());
        assert_eq!((doc.crop, doc.straighten), (None, 0.0));
        assert_eq!(
            (doc.keystone_v, doc.keystone_h),
            (0.0, 0.0),
            "dropped with the crop"
        );
        assert!(doc.annots.is_empty(), "the marks follow the crop");
        assert_eq!(doc.orient, Orientation::Rotate90);

        // Marks alone, at another size, are a frame withheld.
        let marked = StoredEdit {
            annots: every_annot(),
            ..StoredEdit::default()
        }
        .on(SourceKind::Srgb, Some((800, 600)));
        let mut doc = EditDoc::default();
        assert!(
            marked
                .apply_for(&mut doc, SourceKind::Srgb, (600, 800))
                .frame
        );
        assert!(doc.annots.is_empty());
        let mut doc = EditDoc::default();
        assert!(!marked
            .apply_for(&mut doc, SourceKind::Srgb, (800, 600))
            .any());
        assert_eq!(doc.annots, every_annot());

        // The same front end at another size: the look, not the frame.
        let mut doc = EditDoc::default();
        let left = made.apply_for(&mut doc, SourceKind::Raw, (100, 100));
        assert_eq!(
            left,
            Withheld {
                look: false,
                frame: true
            }
        );
        assert_eq!(doc.grade, edited().grade);
        assert_eq!(doc.crop, None);

        // An entry that says nothing about either fits anything.
        let mut doc = EditDoc::default();
        assert_eq!(
            edited().apply_for(&mut doc, SourceKind::Srgb, (1, 1)),
            Withheld::default()
        );
        assert_eq!(StoredEdit::from_doc(&doc), edited());

        // A part left out that held nothing is nothing lost.
        let turned = StoredEdit {
            orient: Orientation::Rotate180,
            ..StoredEdit::default()
        }
        .on(SourceKind::Raw, Some((10, 10)));
        let mut doc = EditDoc::default();
        assert!(!turned.apply_for(&mut doc, SourceKind::Srgb, (20, 20)).any());
        assert_eq!(doc.orient, Orientation::Rotate180);

        // Read tolerantly: a kind this version does not know, or a size with
        // a zero in it, is not known.
        let odd = Entry::from_json(r#"{"edit":{"source":"film","size":[0,3]}}"#).expect("entry");
        assert_eq!((odd.edit.source, odd.edit.size), (None, None));
        let old = Entry::from_json(r#"{"edit":{"grade":{"exposure":1}}}"#).expect("entry");
        assert_eq!((old.edit.source, old.edit.size), (None, None));
        assert!(SourceKind::Raw.withheld_note().contains("on the RAW"));
        assert!(SourceKind::Srgb.withheld_note().contains("to the RAW"));
    }

    /// With no absolute home in the environment — unset, empty or
    /// relative — there is no store, rather than one under whatever
    /// directory the viewer happened to start in.
    #[test]
    fn no_home_is_no_store() {
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(user_root(None, None), None);
        assert_eq!(user_root(os(""), os("")), None);
        assert_eq!(user_root(None, os("relative/home")), None);
        assert_eq!(user_root(os("data"), None), None);
        assert_eq!(
            user_root(os("relative"), os("/home/me")),
            Some(PathBuf::from("/home/me/.local/share/delightviewer"))
        );
        assert_eq!(
            user_root(os("/srv/data"), os("")),
            Some(PathBuf::from("/srv/data/delightviewer"))
        );
    }

    /// A write goes through a temp file and a rename: the old entry is
    /// replaced whole, and nothing is left beside it.
    #[test]
    fn a_write_is_atomic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let pic = dir.path().join("p.webp");
        write(&pic, &picture(1000, 3));
        store.save(&pic, &edited()).expect("save");
        let smaller = StoredEdit {
            grade: GradeParams {
                exposure: 0.1,
                ..GradeParams::default()
            },
            ..StoredEdit::default()
        };
        store.save(&pic, &smaller).expect("save again");
        assert_eq!(store.load(&pic), Some(smaller), "replaced, not appended");
        let names: Vec<String> = std::fs::read_dir(store.edits_dir())
            .expect("dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "no temp file left over: {names:?}");
        assert!(!names[0].starts_with('.'));

        // A directory where the entry should be cannot be renamed over: the
        // write fails, and still leaves no temp file behind.
        let blocked = Store::at(dir.path().join("blocked"));
        let fp = Fingerprint::of(&pic).expect("fp");
        std::fs::create_dir_all(blocked.entry_path(fp)).expect("dir");
        assert!(blocked.save_fp(fp, &pic, &edited()).is_err());
        let left: Vec<_> = std::fs::read_dir(blocked.edits_dir())
            .expect("dir")
            .flatten()
            .collect();
        assert_eq!(left.len(), 1, "only the directory that blocked it");
    }

    /// The copied look keeps its grade and its finish, mixer and all, and
    /// lives beside the edits rather than among them.
    #[test]
    fn the_look_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        assert_eq!(store.load_look(), None, "nothing copied yet");
        let e = edited();
        let look = StoredLook {
            grade: e.grade,
            finish: e.finish,
        };
        store.save_look(&look).expect("save");
        assert_eq!(store.load_look(), Some(look));
        assert_eq!(store.look_path(), dir.path().join("look.json"));
        assert!(!store.edits_dir().exists(), "a look is not an entry");
        // Its JSON is an entry's grade and finish, under the same names.
        let text = std::fs::read_to_string(store.look_path()).expect("read");
        let v: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(v["grade"]["exposure"], 0.7);
        assert_eq!(v["finish"]["mixer"]["bands"][2]["sat"], -0.5);
        assert_eq!(
            v["finish"]["mixer"]["bands"].as_array().map(Vec::len),
            Some(8)
        );
        write(&store.look_path(), b"garbage");
        assert_eq!(store.load_look(), None);
    }
}
