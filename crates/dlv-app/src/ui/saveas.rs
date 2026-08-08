//! The Save-as dialog (§5 `S`): a form of settings, one per row, and a Save
//! button at the bottom.
//!
//! `s` is the easy path and stays exactly what it was — good defaults, a
//! versioned name, no questions. This is the other one: everything `s` decided
//! for you, laid out so you can decide it yourself. It replaces what used to
//! be `Ctrl+e`'s export dialog, and it swallowed two shortcuts whole — `S`
//! (overwrite in place, which is now "type the source's own name") and `C`
//! (the keyframe-snapped stream copy, which is now a *format*, because that is
//! what it always was).
//!
//! **Tabs, not a toggle.** A clip and an animated still both answer two
//! genuinely different questions — "save the moving thing" and "save the frame
//! I am looking at" — and the answer changes the format list, the extension
//! and the job that runs. That is a tab, not a checkbox: a checkbox says the
//! two views are the same view with one thing flipped, and they are not.
//!
//! **One axis, and it is the *settings* axis.** Every setting is one row:
//! `↑`/`↓` move between rows and `←`/`→` move *within* the focused one. That
//! is why every control here is horizontal — the tab pair, the format picker,
//! the quality slider, the audio pair — because a vertical list inside a
//! vertical walk has to steal one of the two axes from the other, and the
//! first version of this dialog did exactly that: choosing the top format and
//! then editing the name were the same keystroke, so you could not do both.
//!
//! Rows that would do nothing are **not there**: no quality slider for a
//! format with no knob, no audio row for a file with no sound. And every row
//! is a mouse target as well as a keyboard one — the segments hover and press
//! like the toolbar's buttons, the slider drags, and Enter's job is also a
//! button you can click.
//!
//! The name field defaults to the versioned name `s` would have written, so
//! Enter is never destructive by accident; typing the source's own name back
//! is how you overwrite, and the dialog turns its button red and says so
//! rather than getting in the way — an overwrite is a thing you are allowed to
//! do on purpose.

use dlv_doc::animsave::{AnimFormat, ANIM_AVIF_DEFAULT_CRF, ANIM_AVIF_DEFAULT_SPEED};
use dlv_doc::save::{Format, AVIF_DEFAULT_CRF, AVIF_DEFAULT_SPEED, JPEG_DEFAULT_QUALITY};
use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use crate::videoexport::{AudioOnly, Container, Mode};

use super::hover::{pressed_rect, Hovers};
use super::{ACCENT, CARD_PADDING, DANGER, FONT_SIZE, TEXT, TEXT_DIM};

use std::time::{Duration, Instant};

const WIDTH: f32 = 384.0;
/// The card's own inset — a little wider than the shared card padding, so the
/// title's left margin can match the space above it (see [`HEADER_H`]) without
/// the type having to grow to fill a button's height.
const PAD: f32 = CARD_PADDING + 4.0;
/// The title bar: the title's own line, then clear air before the first
/// control.
const TITLE_SIZE: f32 = 16.0;
const TITLE_LINE: f32 = 20.0;
const HEADER_GAP: f32 = 14.0;
/// The `×`'s **visible** circle — the same height as the title's line, so the
/// two sit on one baseline band with equal air above them.
const CLOSE: f32 = TITLE_LINE;
/// How far past that circle the **hit target** reaches. It spills into the
/// card's padding, which is empty space nobody can see, so the button can be
/// comfortable to hit without being large to look at.
const CLOSE_GRAB: f32 = 6.0;
const HEADER_H: f32 = TITLE_LINE + HEADER_GAP;

/// The button's corner, and — with [`CARD_PADDING`] added — the card's own.
/// One continuous margin all the way round the button is the whole reason the
/// panel is rounder than every other card in the app.
const BTN_ROUNDING: u8 = 7;
const PANEL_ROUNDING: u8 = BTN_ROUNDING + PAD as u8;
/// A setting's name, above its control.
const LABEL_H: f32 = 17.0;
/// A segmented picker, and the top tab pair.
const SEG_H: f32 = 28.0;
const TABS_H: f32 = 30.0;
/// Tall enough for the track, the default's mark above it and the band names
/// below.
const SLIDER_H: f32 = 32.0;
/// The slider's label sits closer to its own control than a picker's does —
/// the track is a thin line where a picker is a filled plate, so the same gap
/// reads tighter. A couple of points back off the row above it.
const SLIDER_LEAD: f32 = 3.0;
const FIELD_H: f32 = 30.0;
const ROW_GAP: f32 = 12.0;
/// The overwrite/error line, when there is one. It no longer has to be
/// reserved against a jump — the card *animates* its height now, so a warning
/// arriving pushes the button down over 200 ms instead of teleporting it.
/// Tall enough to hold the line and keep clear air under it: text resting on
/// the button it warns about reads as part of the button.
const WARN_H: f32 = 25.0;
/// Between the last setting and the button — a little more than a row gap,
/// because the button is not another setting.
const ACTION_GAP: f32 = 16.0;
const BTN_H: f32 = 34.0;
const KNOB_R: f32 = 7.0;
/// The corner every picker and the name field share — they are the same kind
/// of control, and a field that is squarer than the pickers above it reads as
/// belonging to a different card.
const SEG_ROUNDING: u8 = 9;
/// How long a row takes to appear or disappear, and the curve it uses.
/// Quartic ease-out: most of the distance is covered immediately, so it reads
/// as *fast and settled* rather than as a thing you are waiting for.
const ANIM: Duration = Duration::from_millis(200);

const AMBER: Color32 = Color32::from_rgb(240, 196, 120);
/// The focused control's outline. Deliberately *not* the accent: the label
/// above it is already accent, and two full-strength blues on one row shout
/// where one and a tint would do.
const FOCUS: Color32 = Color32::from_rgb(96, 124, 172);
const PLATE: Color32 = Color32::from_rgb(26, 26, 32);
const EDGE: Color32 = Color32::from_rgb(56, 56, 66);

/// The format that means "do not re-encode anything — just cut on keyframes".
/// It is a format in the picker rather than a checkbox beside it because
/// choosing it *is* choosing what the output file is: the source's own
/// streams, copied.
pub const COPY_ROW: &str = "trim only";

/// What kind of document is being saved — which decides the tabs and the
/// formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Still,
    /// An animated still (§6 M6).
    Animated,
    Video,
    Audio,
    /// A PDF (§6 M7, grown in M9). Two tabs: the document as a document, and
    /// its pages as pictures.
    Document,
}

impl Media {
    /// Does this document have a second, *picture* answer? A clip and an
    /// animation do — the frame on screen. A photograph's frame is the file,
    /// and a sound file has none at all. A PDF's pages-as-pictures is M9's.
    pub fn has_tabs(self) -> bool {
        matches!(self, Media::Video | Media::Animated | Media::Document)
    }

    /// The label on the second tab. A clip and an animation have exactly one
    /// frame worth taking out of them; a document has as many pictures as it
    /// has pages, and the plural is the only warning anybody needs that this
    /// tab can write forty files.
    pub fn image_tab(self) -> &'static str {
        match self {
            Media::Document => "Images",
            _ => "Image",
        }
    }

    /// The label on the first tab.
    pub fn primary_tab(self) -> &'static str {
        match self {
            Media::Animated => "Animation",
            Media::Audio => "Audio",
            Media::Video => "Video",
            Media::Still => "Image",
            Media::Document => "PDF",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// The document as itself: a clip, an animation, a sound file, a picture.
    Primary,
    /// The frame on screen, as a still picture.
    Image,
}

/// One row of the form — a stop on the vertical walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Tabs,
    /// Which pages the image tab writes — all of them, or the one on screen.
    Pages,
    Format,
    /// Turn the document's form fields into ink (§6 M9). Only on a PDF, and
    /// only on one that has fields to turn.
    Flatten,
    /// How many dots per inch a page is rasterized at. A raster of a vector
    /// page has to say how big.
    Resolution,
    Quality,
    Audio,
    Name,
    Save,
}

/// What the pointer is over. Finer than [`Stop`], because a click has to know
/// *which* segment it landed on where the keyboard only has to know the row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Target {
    Close,
    Tab(Tab),
    /// True for the segment that writes every page.
    Pages(bool),
    Format(usize),
    /// True for the segment that flattens.
    Flatten(bool),
    /// The resolution slider, with where along it the pointer is.
    Resolution(f32),
    /// The slider, with where along it the pointer is: 0 at the left end, 1 at
    /// the right.
    Quality(f32),
    /// True for the segment that drops the sound.
    Audio(bool),
    Name,
    Save,
}

impl Target {
    /// The row this target lives on, so a press can move the focus there — a
    /// click that changes a setting without taking the arrows with it leaves
    /// the hand and the keyboard disagreeing about where you are.
    pub fn stop(self) -> Option<Stop> {
        match self {
            Target::Close => None,
            Target::Tab(_) => Some(Stop::Tabs),
            Target::Pages(_) => Some(Stop::Pages),
            Target::Format(_) => Some(Stop::Format),
            Target::Flatten(_) => Some(Stop::Flatten),
            Target::Resolution(_) => Some(Stop::Resolution),
            Target::Quality(_) => Some(Stop::Quality),
            Target::Audio(_) => Some(Stop::Audio),
            Target::Name => Some(Stop::Name),
            Target::Save => Some(Stop::Save),
        }
    }
}

/// The job the dialog is asking for, once Save is pressed. The dialog decides
/// *what* is written; `app.rs` decides how, because it owns the pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum What {
    /// The whole picture, baked and encoded.
    Still(Format),
    /// Every frame of an animated still, re-encoded.
    Animation(AnimFormat),
    /// The one frame on screen, as a picture — a clip's playhead or an
    /// animation's current loop position.
    Frame(Format),
    /// A PDF, with its marks baked into the pages' own content (§6 M7).
    Document {
        /// Turn the form fields into page content on the way out (§6 M9).
        flatten: bool,
    },
    /// A PDF's pages, as pictures (§6 M9).
    Pages {
        format: Format,
        /// Every page, rather than the one on screen.
        all: bool,
        dpi: u32,
    },
    /// A clip or a sound file.
    Clip {
        container: Container,
        mode: Mode,
        /// True when the audio row is on "video only": no sound at all.
        mute: bool,
        /// The video codec's constant-quality number, on the container's own
        /// scale. Ignored by an audio save and by the stream copy.
        crf: u8,
        /// The audio codec's own setting, for an audio-only save.
        audio_q: u8,
    },
}

/// One animated number, with the one property that matters here: **retargeting
/// mid-flight does not jump**.
///
/// A new target starts a fresh ease from wherever the value has actually
/// reached, so flicking between formats — each one adding or removing the
/// quality slider — is a sequence of short eases from the current height
/// rather than a stack of fights over the same number. That is the whole
/// answer to "what about a cancelled transition": there is no cancellation,
/// only a new `from`.
#[derive(Debug, Clone, Copy)]
pub struct Tween {
    from: f32,
    to: f32,
    start: Option<Instant>,
}

impl Tween {
    pub fn at(v: f32) -> Tween {
        Tween {
            from: v,
            to: v,
            start: None,
        }
    }

    pub fn set(&mut self, target: f32, now: Instant) {
        if (self.to - target).abs() < 0.01 {
            return;
        }
        self.from = self.value(now);
        self.to = target;
        self.start = Some(now);
    }

    pub fn value(&self, now: Instant) -> f32 {
        let Some(start) = self.start else { return self.to };
        let t = now.saturating_duration_since(start).as_secs_f32() / ANIM.as_secs_f32();
        if t >= 1.0 {
            return self.to;
        }
        // Quartic ease-out.
        let e = 1.0 - (1.0 - t).powi(4);
        self.from + (self.to - self.from) * e
    }

    pub fn settled(&self, now: Instant) -> bool {
        (self.value(now) - self.to).abs() < 0.05
    }
}

/// A quality slider's position and what it currently reads.
#[derive(Debug, Clone, PartialEq)]
pub struct Knob {
    /// 0 at the left end, 1 at the right — always "bigger and better" to the
    /// right, whichever way the underlying number runs.
    pub t: f32,
    /// The raw setting, for anyone who does know what a crf is: "crf 18".
    pub value: String,
    /// Where the default sits on the same scale, so the slider can mark it.
    /// Nobody has crf numbers memorised; "this is the one we picked for you"
    /// is the fact the slider actually has to convey.
    pub default_t: f32,
    /// The words under the track, worst to best. Usually a slice of
    /// [`LADDER`]; the resolution row's are the four dpi numbers, which are the
    /// same control saying a different vocabulary.
    pub words: &'static [&'static str],
}

impl Knob {
    /// The word for where the slider is: the band it is standing in, or
    /// **"default"** when it is on the mark — which is the answer to the
    /// question the numbers cannot answer.
    pub fn word(&self) -> &'static str {
        if (self.t - self.default_t).abs() < 0.02 {
            return "default";
        }
        band(self.words, self.t)
    }

    /// The full right-hand label: the word, and the number behind it.
    pub fn label(&self) -> String {
        format!("{} · {}", self.word(), self.value)
    }
}

/// The quality vocabulary, worst to best. **Every format's scale is a
/// contiguous slice of this one ladder, and every default lands on "high".**
///
/// That is the whole idea, and it is what makes the words worth more than the
/// numbers they replace. A crf or a bitrate means nothing across codecs — 18
/// in H.264, 31 in VP9 and 192 kbps of AAC are all the same listening or
/// looking — so the words are not a translation of the number; they are an
/// **absolute** scale that every codec is measured against. "high" is the same
/// quality everywhere and is always what `s` would have written; "low" is the
/// same everywhere too.
///
/// A format's slice says what that codec can actually reach. JPEG stops at
/// "high" because it cannot do better and its worst is dire, so it runs
/// `min … high`. Opus starts at "low" and reaches "max", because 48 kbps of
/// Opus is still a decent listen and 192 is past transparent. A short scale is
/// a codec with a short reach, not a scale someone got bored of writing.
pub const LADDER: [&str; 7] = [
    "min",
    "very low",
    "low",
    "medium",
    "high",
    "very high",
    "max",
];

/// The slice of [`LADDER`] a scale uses, as `LADDER[from..=to]`.
const fn slice(from: usize, to: usize) -> (usize, usize) {
    (from, to)
}

/// `min … high` — a codec whose best is the common "high" and whose worst is
/// genuinely dire. JPEG, and H.264 is one step wider.
const S_TO_HIGH: (usize, usize) = slice(0, 4);
/// `very low … very high` — reaches one step past the common "high".
const S_WIDE: (usize, usize) = slice(1, 5);
/// `low … max` — a codec efficient enough that its worst offered end is still
/// worth having, and whose best goes furthest.
const S_HIGH: (usize, usize) = slice(2, 6);

/// The words of a scale, in order.
pub fn words(scale: (usize, usize)) -> &'static [&'static str] {
    &LADDER[scale.0..=scale.1]
}

/// Which word `t` falls on. The bands are even divisions of the row, so where
/// you are on the range you are being offered is legible at a glance.
pub fn band(words: &'static [&'static str], t: f32) -> &'static str {
    let i = ((t.clamp(0.0, 1.0) * words.len() as f32) as usize).min(words.len() - 1);
    words[i]
}

/// The resolution row's own vocabulary: the four dpi numbers, which need no
/// translating into words because everybody who has ever printed anything
/// already knows what 300 means.
pub const DPI_WORDS: [&str; 4] = ["72", "150", "300", "600"];

/// The dialog's state. Absent when it is not up.
pub struct SaveAs {
    pub media: Media,
    pub tab: Tab,
    pub focus: Stop,
    /// The selected format on the primary tab, and on the image tab. They are
    /// separate because switching tabs and coming back should land where you
    /// left off, not on the first format.
    row: usize,
    image_row: usize,
    pub quality: u8,
    pub crf: u8,
    /// One crf per video container, because their scales are not the same one
    /// — 18 in H.264 and 31 in VP9 are roughly the same picture, so carrying a
    /// single number across a format change would silently change the quality.
    pub h264_crf: u8,
    pub vp9_crf: u8,
    /// One quality per audio codec, indexed by its row — same reasoning as the
    /// two video crfs: 192 kbps of AAC and LAME's V2 are the same sound with
    /// nothing in common numerically, so they cannot share a number.
    pub audio_q: [u8; 5],
    /// Drop the audio from a video save.
    pub mute: bool,
    /// Turn the document's form fields into ink (§6 M9). **Off by default and
    /// never remembered**: flattening is a one-way door, so it is a decision
    /// about this write and nothing else.
    pub flatten: bool,
    /// Does the document have any fields to flatten? No fields, no row — an
    /// absent control is a clearer statement than a disabled one.
    pub has_form: bool,
    /// Write every page rather than the one on screen.
    pub pages_all: bool,
    /// How many pages there are, and which one is showing — the image tab's
    /// segments say both out loud, since "this page" means nothing without a
    /// number on it.
    pub page_count: usize,
    pub page: usize,
    /// Dots per inch, as an index into [`dlv_doc::pdfsave::DPI_LADDER`].
    pub dpi_row: usize,
    /// Whether the source has any audio to drop. No sound, no row.
    pub has_audio: bool,
    /// The container the source already is — what [`COPY_ROW`] writes, since a
    /// stream copy cannot change the container it is copying out of.
    pub source_container: Container,
    /// Why [`COPY_ROW`] is unavailable, or `None` when it can be used. A copy
    /// copies; anything that changes a pixel has to be encoded, and the note
    /// beside "Format" says which edit took the fast path away rather than the
    /// segment silently vanishing.
    pub copy_block: Option<&'static str>,
    /// The file name that will be written, in the source's own directory.
    pub name: String,
    /// Set the moment the name is typed in: after that, changing the format
    /// swaps the extension and leaves the stem alone.
    pub name_edited: bool,
    /// True when the name resolves to a file that already exists — recomputed
    /// by the app each frame, because only the app knows the directory.
    pub exists: bool,
    /// A rejected name, said out loud above the button.
    pub error: Option<String>,
    /// Set for one frame after focus lands on the field, so it takes egui's
    /// focus and puts the caret where [`SaveAs::caret`] says.
    pub field_fresh: bool,
    /// Where that caret goes, in characters from the start. Just before the
    /// dot for `r` — the edit people actually make — and at the very
    /// beginning for `R`, which cleared the stem so you could type a new one
    /// straight away.
    pub caret: usize,
    /// A live drag on the quality slider, and on the resolution one. Two
    /// flags because they are two tracks that can both be on the card at once,
    /// and a single one could not say which knob the hand has hold of.
    pub sliding: bool,
    pub sliding_dpi: bool,
    /// The format and tab the dialog opened on — where `0` puts it back.
    default_row: usize,
    default_tab: Tab,
    /// Animated band heights, so a row appearing or disappearing slides rather
    /// than teleports (`tick_anim`).
    pub audio_h: Tween,
    pub pages_h: Tween,
    pub format_h: Tween,
    pub flatten_h: Tween,
    pub resolution_h: Tween,
    pub quality_h: Tween,
    pub warn_h: Tween,
    /// The extension the name was last built for. The name follows the format
    /// when the *format changes* — not whenever the two merely disagree, which
    /// is also what a half-typed extension looks like, and rewriting on that
    /// would make an extension impossible to type.
    applied_ext: String,
    /// How many files the name was last built for — the page row's half of
    /// [`SaveAs::format_moved`], since going from one page to all of them
    /// changes the name without changing the extension.
    applied_pages: usize,
}

impl SaveAs {
    fn base(media: Media, source_container: Container) -> SaveAs {
        SaveAs {
            media,
            tab: Tab::Primary,
            focus: Stop::Format,
            row: 0,
            image_row: 0,
            quality: JPEG_DEFAULT_QUALITY,
            crf: AVIF_DEFAULT_CRF,
            h264_crf: Container::Mp4.default_crf(),
            vp9_crf: Container::Webm.default_crf(),
            audio_q: DEFAULT_AUDIO_Q,
            mute: false,
            flatten: false,
            has_form: false,
            pages_all: false,
            page_count: 1,
            page: 0,
            dpi_row: DPI_DEFAULT_ROW,
            has_audio: false,
            source_container,
            copy_block: None,
            name: String::new(),
            name_edited: false,
            exists: false,
            error: None,
            field_fresh: false,
            caret: 0,
            sliding: false,
            sliding_dpi: false,
            default_row: 0,
            default_tab: Tab::Primary,
            audio_h: Tween::at(0.0),
            pages_h: Tween::at(0.0),
            format_h: Tween::at(0.0),
            flatten_h: Tween::at(0.0),
            resolution_h: Tween::at(0.0),
            quality_h: Tween::at(0.0),
            warn_h: Tween::at(0.0),
            applied_ext: String::new(),
            applied_pages: 1,
        }
    }

    /// A photograph's dialog, opened on the format the file already is — so
    /// `S` on a JPEG starts where `s` would have.
    pub fn still(suggested: Format) -> SaveAs {
        let mut d = SaveAs::base(Media::Still, Container::Mp4);
        d.row = still_row(suggested);
        d.default_row = d.row;
        if let Format::Jpeg(q) = suggested {
            d.quality = q;
        }
        if let Format::Avif { crf, .. } = suggested {
            d.crf = crf;
        }
        d
    }

    /// A PDF's dialog (§6 M7, grown in M9): two tabs — the document as a
    /// document, and its pages as pictures.
    pub fn document(page_count: usize, page: usize, has_form: bool) -> SaveAs {
        let mut d = SaveAs::base(Media::Document, Container::Mp4);
        d.page_count = page_count.max(1);
        d.page = page.min(d.page_count - 1);
        d.has_form = has_form;
        // Every page is what somebody who asked for "the pages as pictures"
        // almost always meant; a single page is the special case, and it is one
        // arrow key away.
        d.pages_all = d.page_count > 1;
        // The PDF tab has no format row to open on (`has_format_choice`), so
        // the focus starts wherever the tab's own first row is.
        d.settle_focus();
        d
    }

    /// An animated still's dialog, opened on the format it already is.
    pub fn animation(suggested: AnimFormat) -> SaveAs {
        let mut d = SaveAs::base(Media::Animated, Container::Mp4);
        let want = suggested.label();
        d.row = ANIM_KINDS.iter().position(|k| *k == want).unwrap_or(0);
        d.default_row = d.row;
        d.crf = ANIM_AVIF_DEFAULT_CRF;
        d
    }

    /// A clip's or a sound file's dialog, opened on the container it already
    /// is.
    pub fn clip(media: Media, suggested: Container, has_audio: bool) -> SaveAs {
        let mut d = SaveAs::base(media, suggested);
        d.has_audio = has_audio;
        let want = suggested.label();
        d.row = d.kinds().iter().position(|k| *k == want).unwrap_or(0);
        d.default_row = d.row;
        d
    }

    /// Open on the image tab — `Alt`+`S`, which is `Alt`+`s` with the settings
    /// showing. A document with no image tab ignores it.
    pub fn on_image_tab(mut self) -> SaveAs {
        if self.media.has_tabs() {
            self.tab = Tab::Image;
            self.default_tab = Tab::Image;
            self.default_row = self.image_row;
            self.settle_focus();
        }
        self
    }

    // ── What is on offer ───────────────────────────────────────────────────

    /// The formats, in order, for the tab that is showing.
    pub fn kinds(&self) -> &'static [&'static str] {
        match (self.media, self.tab) {
            (_, Tab::Image) => STILL_KINDS,
            (Media::Still, _) => STILL_KINDS,
            // avif first: §6 M6 asks for "animated avif (optimized/small)" as
            // the headline export, and it is the smallest by a distance.
            (Media::Animated, _) => ANIM_KINDS,
            (Media::Video, _) => VIDEO_KINDS,
            (Media::Audio, _) => AUDIO_KINDS,
            (Media::Document, _) => DOC_KINDS,
        }
    }

    /// The selected format on the tab that is showing.
    pub fn row(&self) -> usize {
        match self.tab {
            Tab::Image => self.image_row,
            Tab::Primary => self.row,
        }
    }

    pub fn set_row(&mut self, i: usize) {
        if !self.row_enabled(i) || i >= self.kinds().len() {
            return;
        }
        match self.tab {
            Tab::Image => self.image_row = i,
            Tab::Primary => self.row = i,
        }
        self.settle_focus();
    }

    /// Is this format selectable? Only [`COPY_ROW`] is ever not, and only when
    /// an edit has made a re-encode unavoidable.
    pub fn row_enabled(&self, i: usize) -> bool {
        !(self.kinds().get(i) == Some(&COPY_ROW) && self.copy_block.is_some())
    }

    /// Is there a quality knob to show? A row that would do nothing is not a
    /// row — png, gif, apng, webp, every container and the stream copy all
    /// take their settings from what the picture *is*, or from §6 M5's fixed
    /// per-container encoder settings.
    pub fn has_quality(&self) -> bool {
        self.knob().is_some()
    }

    /// Is there sound to keep or drop? Video only, and only with audio in it —
    /// muting a sound file is asking for an empty file, and the image tab has
    /// no audio in it at all.
    pub fn has_audio_choice(&self) -> bool {
        self.media == Media::Video && self.tab == Tab::Primary && self.has_audio
    }

    /// True when the selected format is the stream copy, which fixes the
    /// container and leaves nothing else to decide.
    pub fn is_copy(&self) -> bool {
        self.kinds().get(self.row()) == Some(&COPY_ROW)
    }

    /// Every row of the form, in order.
    pub fn stops(&self) -> Vec<Stop> {
        let mut out = Vec::new();
        if self.media.has_tabs() {
            out.push(Stop::Tabs);
        }
        // Audio before format: the three segmented pickers sit together, and
        // "what is in the file" is a question you answer before "what shape is
        // the file", not after.
        if self.has_audio_choice() {
            out.push(Stop::Audio);
        }
        // *Which* pages comes before *what shape* for the same reason, and
        // before the format because it decides how many files there will be.
        if self.has_pages_choice() {
            out.push(Stop::Pages);
        }
        if self.has_format_choice() {
            out.push(Stop::Format);
        }
        if self.has_flatten_choice() {
            out.push(Stop::Flatten);
        }
        if self.has_resolution() {
            out.push(Stop::Resolution);
        }
        if self.has_quality() {
            out.push(Stop::Quality);
        }
        out.push(Stop::Name);
        out.push(Stop::Save);
        out
    }

    /// Is there a page choice to make? Only on a document's image tab, and only
    /// where there is more than one page — "all of the one page there is" is not
    /// a question.
    pub fn has_pages_choice(&self) -> bool {
        self.media == Media::Document && self.tab == Tab::Image && self.page_count > 1
    }

    /// Is there a format to choose? Everywhere but the **PDF tab**, where the
    /// answer has always been "pdf" and the row was a control with one
    /// position: a setting that cannot be set is not a setting, it is a label
    /// dressed as a question. Its pictures do have a format to pick, and the
    /// image tab still asks.
    pub fn has_format_choice(&self) -> bool {
        !(self.media == Media::Document && self.tab == Tab::Primary)
    }

    /// Is there a form to flatten? Only on a PDF, only on the PDF tab, and only
    /// where the document actually asks something.
    pub fn has_flatten_choice(&self) -> bool {
        self.media == Media::Document && self.tab == Tab::Primary && self.has_form
    }

    /// Does this save have to say how big a raster of a vector page is?
    pub fn has_resolution(&self) -> bool {
        self.media == Media::Document && self.tab == Tab::Image
    }

    /// How many files Save would write. Only the image tab splits a document
    /// into pages — the PDF tab always writes the one file, however many
    /// pages are in it, so the `-pNN` name never leaks onto it.
    pub fn page_span(&self) -> usize {
        match self.tab == Tab::Image && self.pages_all && self.page_count > 1 {
            true => self.page_count,
            false => 1,
        }
    }

    pub fn dpi(&self) -> u32 {
        dlv_doc::pdfsave::DPI_LADDER[self.dpi_row.min(dlv_doc::pdfsave::DPI_LADDER.len() - 1)]
    }

    /// The resolution row's knob — the quality slider's exact control, saying a
    /// different vocabulary.
    pub fn resolution_knob(&self) -> Option<Knob> {
        if !self.has_resolution() {
            return None;
        }
        let last = (DPI_WORDS.len() - 1) as f32;
        Some(Knob {
            t: self.dpi_row as f32 / last,
            value: format!("{} dpi", self.dpi()),
            default_t: DPI_DEFAULT_ROW as f32 / last,
            words: &DPI_WORDS,
        })
    }

    fn step_dpi(&mut self, delta: i32) {
        let last = DPI_WORDS.len() as i32 - 1;
        self.dpi_row = (self.dpi_row as i32 + delta).clamp(0, last) as usize;
    }

    /// Drop the resolution slider somewhere: it snaps to a rung, because there
    /// are four resolutions and not a hundred.
    pub fn set_dpi_t(&mut self, t: f32) {
        let last = (DPI_WORDS.len() - 1) as f32;
        self.dpi_row = (t.clamp(0.0, 1.0) * last).round() as usize;
    }

    // ── Moving about ───────────────────────────────────────────────────────

    /// `↑`/`↓` — one row, wrapping at both ends.
    pub fn step_focus(&mut self, delta: i32) {
        let stops = self.stops();
        let here = stops.iter().position(|s| *s == self.focus).unwrap_or(0);
        self.focus = stops[(here as i32 + delta).rem_euclid(stops.len() as i32) as usize];
        if self.focus == Stop::Name {
            self.focus_name();
        }
    }

    /// Keep the focus on a row that still exists — the quality and audio rows
    /// come and go with the format, and a focus left on a row that is no
    /// longer drawn is a focus nothing can move off.
    pub fn settle_focus(&mut self) {
        if !self.stops().contains(&self.focus) {
            // Format when there is one, and otherwise the first row there is —
            // a focus parked on a row that is not drawn is a focus nothing can
            // move off, and on the PDF tab Format is exactly such a row.
            self.focus = match self.has_format_choice() {
                true => Stop::Format,
                false => self.stops().first().copied().unwrap_or(Stop::Save),
            };
        }
    }

    /// `←`/`→` — move within the focused row. Never called with the name field
    /// focused: there the arrows belong to the caret.
    pub fn step_value(&mut self, delta: i32) {
        match self.focus {
            Stop::Tabs => self.set_tab(match self.tab {
                Tab::Primary => Tab::Image,
                Tab::Image => Tab::Primary,
            }),
            Stop::Format => self.step_format(delta),
            Stop::Quality => self.step_knob(delta),
            Stop::Resolution => self.step_dpi(delta),
            Stop::Audio => self.mute = !self.mute,
            Stop::Pages => self.pages_all = !self.pages_all,
            Stop::Flatten => self.flatten = !self.flatten,
            Stop::Name | Stop::Save => {}
        }
    }

    /// Walk the format picker, wrapping, and stepping *over* a format that
    /// cannot be chosen — an option you cannot land on is a hole in the walk.
    pub fn step_format(&mut self, delta: i32) {
        let n = self.kinds().len() as i32;
        let mut i = self.row() as i32;
        for _ in 0..n {
            i = (i + delta).rem_euclid(n);
            if self.row_enabled(i as usize) {
                self.set_row(i as usize);
                return;
            }
        }
    }

    /// The selected format's one knob, or `None` for a format with none.
    /// `t` runs 0 → 1 as the picture gets **better and bigger**, whichever way
    /// the format's own number happens to run — the dialog owns avif's
    /// inversion so nobody else has to remember it.
    pub fn knob(&self) -> Option<Knob> {
        // A PDF save re-encodes nothing: the pages come out as they went in,
        // with the marks added, so there is no quality to have an opinion on.
        // Its *pictures* do have one, and they take the still list's knob.
        if self.media == Media::Document && self.tab == Tab::Primary {
            return None;
        }
        if self.tab == Tab::Image || self.media == Media::Still {
            return match self.row() {
                1 => Some(Knob {
                    t: (self.quality as f32 - 10.0) / 90.0,
                    value: format!("quality {}", self.quality),
                    default_t: (JPEG_DEFAULT_QUALITY as f32 - 10.0) / 90.0,
                    words: words(S_TO_HIGH),
                }),
                2 => Some(Knob {
                    t: (55.0 - self.crf as f32) / 45.0,
                    value: format!("crf {}", self.crf),
                    default_t: (55.0 - AVIF_DEFAULT_CRF as f32) / 45.0,
                    // avif reaches past the common "high", and its worst
                    // offered end is still worth having.
                    words: words(S_HIGH),
                }),
                _ => None,
            };
        }
        // The animated dialog has exactly one knob, and it is avif's crf — gif,
        // apng and webp take their settings from what the picture *is*
        // (`animsave` picks webp's mode from whether the animation has
        // transparency at all), not from a slider.
        if self.is_anim_avif() {
            return Some(Knob {
                t: (55.0 - self.crf as f32) / 45.0,
                value: format!("crf {}", self.crf),
                default_t: (55.0 - ANIM_AVIF_DEFAULT_CRF as f32) / 45.0,
                words: words(S_HIGH),
            });
        }
        // A clip's encoder has a crf too, and it is the one setting worth
        // exposing — everything else about the encode (preset, pixel format,
        // row threading) is a decision, not a preference.
        if let Some((q, range)) = self.audio_quality() {
            let (worst, best, _) = range;
            let span = best as f32 - worst as f32;
            let unit = if self.audio_codec() == Some(AudioOnly::Mp3) {
                format!("V{q}")
            } else {
                format!("{q} kbps")
            };
            return Some(Knob {
                t: (q as f32 - worst as f32) / span,
                value: unit,
                default_t: (range.2 as f32 - worst as f32) / span,
                // Opus reaches furthest and its worst offered end is still a
                // decent listen; AAC and MP3 sit one step lower on both ends.
                words: match self.audio_codec() {
                    Some(AudioOnly::Opus) => words(S_HIGH),
                    _ => words(S_WIDE),
                },
            });
        }
        let (crf, best, worst) = self.video_crf()?;
        let span = (worst - best).max(1) as f32;
        Some(Knob {
            t: (worst as f32 - crf as f32) / span,
            value: format!("crf {crf}"),
            default_t: (worst as f32 - self.container().default_crf() as f32) / span,
            // VP9 does not offer a "very low": crf 45 is still watchable, and
            // its best end goes further than H.264's. Both containers' defaults
            // land on "high" — which is the whole point of giving them
            // different words.
            words: match self.container() {
                Container::Webm => words(S_HIGH),
                _ => words(S_WIDE),
            },
        })
    }

    /// The selected container's crf, and the ends of its scale — `None` for
    /// anything that is not a re-encoded clip.
    fn video_crf(&self) -> Option<(u8, u8, u8)> {
        if self.media != Media::Video || self.tab != Tab::Primary || self.is_copy() {
            return None;
        }
        let (best, worst, _) = self.container().crf_range()?;
        Some((self.current_video_crf(), best, worst))
    }

    /// The audio codec a sound file is being written as — `None` for anything
    /// that is not an audio-only save.
    fn audio_codec(&self) -> Option<AudioOnly> {
        match (self.media, self.container()) {
            (Media::Audio, Container::Audio(a)) => Some(a),
            _ => None,
        }
    }

    /// The selected audio codec's quality and the ends of its dial — `None`
    /// for the lossless pair, which have nothing to trade.
    fn audio_quality(&self) -> Option<(u8, (u8, u8, u8))> {
        let range = self.audio_codec()?.quality_range()?;
        Some((self.audio_q[self.row()], range))
    }

    /// The crf the selected container is carrying right now.
    pub fn current_video_crf(&self) -> u8 {
        match self.container() {
            Container::Webm => self.vp9_crf,
            _ => self.h264_crf,
        }
    }

    fn set_video_crf(&mut self, v: u8) {
        match self.container() {
            Container::Webm => self.vp9_crf = v,
            _ => self.h264_crf = v,
        }
    }

    fn is_anim_avif(&self) -> bool {
        self.media == Media::Animated
            && matches!(self.anim_format(), Some(AnimFormat::Avif { .. }))
    }

    fn step_knob(&mut self, delta: i32) {
        if self.tab == Tab::Image || self.media == Media::Still {
            match self.row() {
                1 => self.quality = (self.quality as i32 + delta * 5).clamp(10, 100) as u8,
                2 => self.crf = (self.crf as i32 - delta * 2).clamp(10, 55) as u8,
                _ => {}
            }
            return;
        }
        if self.is_anim_avif() {
            self.crf = (self.crf as i32 - delta * 2).clamp(10, 55) as u8;
            return;
        }
        if let Some((crf, best, worst)) = self.video_crf() {
            self.set_video_crf((crf as i32 - delta).clamp(best as i32, worst as i32) as u8);
            return;
        }
        // The audio dials run in both directions — kilobits up, LAME's V down
        // — so a step is "one notch better", not "one more".
        if let Some((q, (worst, best, _))) = self.audio_quality() {
            let towards_best = (best as i32 - worst as i32).signum();
            let step = ((best as i32 - worst as i32).abs() / 8).max(1);
            let lo = worst.min(best) as i32;
            let hi = worst.max(best) as i32;
            let row = self.row();
            self.audio_q[row] = (q as i32 + delta * towards_best * step).clamp(lo, hi) as u8;
        }
    }

    /// Drop the slider somewhere: `t` from the pointer, 0 at the left end.
    pub fn set_knob(&mut self, t: f32) {
        let t = t.clamp(0.0, 1.0);
        if (self.tab == Tab::Image || self.media == Media::Still) && self.row() == 1 {
            self.quality = (10.0 + t * 90.0).round() as u8;
            return;
        }
        if let Some((_, best, worst)) = self.video_crf() {
            let span = (worst - best) as f32;
            self.set_video_crf((worst as f32 - t * span).round() as u8);
            return;
        }
        if let Some((_, (worst, best, _))) = self.audio_quality() {
            let row = self.row();
            self.audio_q[row] =
                (worst as f32 + t * (best as f32 - worst as f32)).round() as u8;
            return;
        }
        if self.knob().is_some() {
            self.crf = (55.0 - t * 45.0).round() as u8;
        }
    }

    pub fn set_tab(&mut self, tab: Tab) {
        if !self.media.has_tabs() || self.tab == tab {
            return;
        }
        self.tab = tab;
        // The format the other tab was on may not exist on this one, and the
        // selection must land somewhere real.
        let last = self.kinds().len().saturating_sub(1);
        match tab {
            Tab::Image => self.image_row = self.image_row.min(last),
            Tab::Primary => self.row = self.row.min(last),
        }
        self.settle_focus();
    }

    /// Select a format by name — what the `DLV_DEBUG_CMDS` `save-as=avif` step
    /// uses (§8). Looks on the other tab too, so a script can name an image
    /// format on a clip and land on the image tab.
    pub fn select(&mut self, name: &str) -> bool {
        if let Some(i) = self.find_enabled(name) {
            self.set_row(i);
            return true;
        }
        if self.media.has_tabs() {
            let other = match self.tab {
                Tab::Primary => Tab::Image,
                Tab::Image => Tab::Primary,
            };
            self.set_tab(other);
            if let Some(i) = self.find_enabled(name) {
                self.set_row(i);
                return true;
            }
            self.set_tab(match other {
                Tab::Primary => Tab::Image,
                Tab::Image => Tab::Primary,
            });
        }
        false
    }

    /// The format `name` picks, but only if it can actually be chosen — a
    /// blocked copy segment must refuse a script as firmly as it refuses a
    /// click.
    fn find_enabled(&self, name: &str) -> Option<usize> {
        self.kinds()
            .iter()
            .position(|k| *k == name)
            .filter(|i| self.row_enabled(*i))
    }

    // ── What it would write ────────────────────────────────────────────────

    /// The still format the selection means. Only meaningful on a still list —
    /// the image tab's, or a photograph's own.
    pub fn format(&self) -> Format {
        match self.row() {
            1 => Format::Jpeg(self.quality),
            2 => Format::Avif {
                crf: self.crf,
                speed: AVIF_DEFAULT_SPEED,
            },
            _ => Format::Png,
        }
    }

    /// The animated format the selection means, on the animation tab.
    pub fn anim_format(&self) -> Option<AnimFormat> {
        if self.tab == Tab::Image || self.media != Media::Animated {
            return None;
        }
        match self.kinds().get(self.row()).copied() {
            Some("gif") => Some(AnimFormat::Gif),
            Some("apng") => Some(AnimFormat::Apng),
            Some("webp") => Some(AnimFormat::Webp),
            Some("avif") => Some(AnimFormat::Avif {
                crf: self.crf,
                speed: ANIM_AVIF_DEFAULT_SPEED,
            }),
            _ => None,
        }
    }

    /// The container a temporal save writes. A stream copy cannot change the
    /// container, so it is the source's own.
    pub fn container(&self) -> Container {
        if self.is_copy() {
            return self.source_container;
        }
        match (self.media, self.kinds().get(self.row()).copied()) {
            (Media::Video, Some("webm")) => Container::Webm,
            (Media::Video, _) => Container::Mp4,
            (Media::Audio, Some("mp3")) => Container::Audio(AudioOnly::Mp3),
            (Media::Audio, Some("opus")) => Container::Audio(AudioOnly::Opus),
            (Media::Audio, Some("flac")) => Container::Audio(AudioOnly::Flac),
            (Media::Audio, Some("wav")) => Container::Audio(AudioOnly::Wav),
            _ => Container::Audio(AudioOnly::M4a),
        }
    }

    /// The job Save asks for.
    pub fn what(&self) -> What {
        if self.tab == Tab::Image {
            return match self.media {
                Media::Document => What::Pages {
                    format: self.format(),
                    all: self.page_span() > 1,
                    dpi: self.dpi(),
                },
                _ => What::Frame(self.format()),
            };
        }
        match self.media {
            Media::Document => What::Document {
                flatten: self.flatten,
            },
            Media::Still => What::Still(self.format()),
            Media::Animated => match self.anim_format() {
                Some(f) => What::Animation(f),
                None => What::Frame(self.format()),
            },
            Media::Video | Media::Audio => What::Clip {
                container: self.container(),
                mode: if self.is_copy() {
                    Mode::StreamCopy
                } else {
                    Mode::Exact
                },
                mute: self.mute && self.has_audio_choice(),
                crf: self.current_video_crf(),
                audio_q: self.audio_q[self.row().min(4)],
            },
        }
    }

    /// The extension the name should wear.
    pub fn ext(&self) -> &'static str {
        match self.what() {
            What::Still(f) | What::Frame(f) => f.ext(),
            What::Pages { format, .. } => format.ext(),
            What::Animation(f) => f.ext(),
            What::Clip { container, .. } => container.ext(),
            What::Document { .. } => "pdf",
        }
    }

    /// The note beside "Format": what the selected one costs.
    pub fn format_note(&self) -> Option<String> {
        if self.is_copy() {
            return Some(format!(
                "no re-encode · {} · keyframe cuts",
                self.source_container.ext()
            ));
        }
        if self.tab == Tab::Image {
            // The one thing a page-as-a-picture's format row has to say, since
            // the number of files is the surprise: how many are coming.
            return (self.page_span() > 1).then(|| format!("{} files", self.page_span()));
        }
        if self.media == Media::Still {
            return None;
        }
        match self.media {
            // The PDF tab has no format row for a note to sit beside — "pdf"
            // was never a choice, and the row went with it (`has_format_
            // choice`). What flattening costs is said on the flatten row,
            // which is the only thing on that tab there is anything to say
            // about.
            Media::Document => None,
            Media::Animated => match self.kinds().get(self.row()).copied() {
                Some("avif") => Some("smallest · no alpha".to_string()),
                Some("gif") => Some("256 colours".to_string()),
                Some("apng") => Some("lossless".to_string()),
                Some("webp") => Some("keeps alpha".to_string()),
                _ => None,
            },
            Media::Video => match self.kinds().get(self.row()).copied() {
                Some("mp4") => Some("H.264".to_string()),
                Some("webm") => Some("VP9".to_string()),
                _ => None,
            },
            _ => None,
        }
    }

    // ── The name ───────────────────────────────────────────────────────────

    /// Put the versioned name the format implies into the field. Called on
    /// open, and on every format change while the name is still the dialog's
    /// own — once it has been typed in, only the extension follows.
    pub fn suggest_name(&mut self, versioned: &str) {
        if self.name_edited {
            let stem = split_name(&self.name).0.to_string();
            self.name = format!("{stem}.{}", self.ext());
        } else {
            self.name = versioned.to_string();
        }
        self.applied_ext = self.ext().to_string();
        self.applied_pages = self.page_span();
        self.error = None;
    }

    /// Has the chosen format moved away from the one the name was built for?
    /// The app asks once a frame, and only then does the name follow.
    pub fn format_moved(&self) -> bool {
        self.applied_ext != self.ext() || self.applied_pages != self.page_span()
    }

    /// `0` — everything back to what the dialog opened with, which is exactly
    /// what `s` would have done. The same key that resets the edits themselves,
    /// meaning the same thing one level in.
    ///
    /// The name is the app's to restore afterwards, since only it can compute
    /// the versioned one.
    pub fn reset(&mut self) {
        self.tab = self.default_tab;
        self.row = self.default_row;
        self.image_row = self.default_row.min(STILL_KINDS.len() - 1);
        self.quality = JPEG_DEFAULT_QUALITY;
        self.crf = if self.media == Media::Animated {
            ANIM_AVIF_DEFAULT_CRF
        } else {
            AVIF_DEFAULT_CRF
        };
        self.h264_crf = Container::Mp4.default_crf();
        self.vp9_crf = Container::Webm.default_crf();
        self.audio_q = DEFAULT_AUDIO_Q;
        self.mute = false;
        self.flatten = false;
        self.pages_all = self.page_count > 1;
        self.dpi_row = DPI_DEFAULT_ROW;
        self.name_edited = false;
        self.error = None;
        self.focus = Stop::Format;
        self.settle_focus();
        // A format that is blocked now was not blocked when the dialog opened,
        // so the row it went back to may not be one Save can write.
        if !self.row_enabled(self.row()) {
            self.step_format(1);
        }
    }

    /// Point every animated band at the height the *current* state wants. Run
    /// once a frame, before the layout is built: the layout reads the animated
    /// values, while the keyboard walk reads the logical ones, so the focus
    /// never lands on a row that is only half there.
    pub fn tick_anim(&mut self, now: Instant) {
        self.audio_h.set(
            if self.has_audio_choice() {
                LABEL_H + SEG_H + ROW_GAP
            } else {
                0.0
            },
            now,
        );
        self.pages_h.set(
            if self.has_pages_choice() {
                LABEL_H + SEG_H + ROW_GAP
            } else {
                0.0
            },
            now,
        );
        self.format_h.set(
            if self.has_format_choice() {
                LABEL_H + SEG_H + ROW_GAP
            } else {
                0.0
            },
            now,
        );
        self.flatten_h.set(
            if self.has_flatten_choice() {
                LABEL_H + SEG_H + ROW_GAP
            } else {
                0.0
            },
            now,
        );
        self.resolution_h.set(
            if self.has_resolution() {
                SLIDER_LEAD + LABEL_H + SLIDER_H + ROW_GAP
            } else {
                0.0
            },
            now,
        );
        self.quality_h.set(
            if self.has_quality() {
                SLIDER_LEAD + LABEL_H + SLIDER_H + ROW_GAP
            } else {
                0.0
            },
            now,
        );
        self.warn_h
            .set(if self.warning().is_some() { WARN_H } else { 0.0 }, now);
    }

    /// Snap every band to where it belongs *now*, with no animation. The
    /// dialog opens like this: a card that assembles itself every time you
    /// press `S` is a card you wait for.
    pub fn settle_anim(&mut self) {
        let t = Instant::now();
        self.tick_anim(t);
        for tw in [
            &mut self.audio_h,
            &mut self.pages_h,
            &mut self.format_h,
            &mut self.flatten_h,
            &mut self.resolution_h,
            &mut self.quality_h,
            &mut self.warn_h,
        ] {
            *tw = Tween::at(tw.to);
        }
    }

    /// Is anything still moving? The app keeps asking for frames while it is.
    pub fn animating(&self, now: Instant) -> bool {
        ![
            &self.audio_h,
            &self.pages_h,
            &self.format_h,
            &self.flatten_h,
            &self.resolution_h,
            &self.quality_h,
            &self.warn_h,
        ]
        .iter()
        .all(|tw| tw.settled(now))
    }

    /// Put the focus in the name field with the caret just before the dot —
    /// what `↓` onto the row does, and what a click in it does.
    pub fn focus_name(&mut self) {
        self.focus = Stop::Name;
        self.field_fresh = true;
        self.caret = split_name(self.name.trim_end()).0.chars().count();
    }

    /// `r` while the dialog is up — the same key that renames a file
    /// everywhere else, pointed at the name this save is about to give one.
    /// It **puts the suggested name back**, so `R` to clear, wander off, then
    /// `r` is a round trip rather than a one-way door.
    pub fn reset_name(&mut self, versioned: &str) {
        self.name_edited = false;
        self.suggest_name(versioned);
        self.focus_name();
    }

    /// `R` — the stem cleared and the extension left behind, with the caret at
    /// the very beginning, for when the name is not worth editing and you want
    /// to type a fresh one.
    pub fn clear_name(&mut self) {
        self.name = split_name(&self.name).1.to_string();
        self.name_edited = true;
        self.focus = Stop::Name;
        self.field_fresh = true;
        self.caret = 0;
    }

    /// The name, trimmed, or an error saying why it is not a name.
    pub fn checked_name(&self) -> Result<&str, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("name cannot be empty".to_string());
        }
        if name.contains('/') {
            return Err("name cannot contain '/'".to_string());
        }
        // A save dialog writing a hidden file is a deleted stem, not a wish.
        if name.starts_with('.') {
            return Err("a name starting with '.' makes a hidden file".to_string());
        }
        Ok(name)
    }

    /// Does the name still end in the extension the chosen format writes? A
    /// `.png` holding avif bytes is a file nothing opens, so a mismatch is
    /// worth saying out loud rather than silently correcting under the hand
    /// that typed it.
    pub fn ext_mismatch(&self) -> bool {
        let want = self.ext();
        !split_name(self.name.trim())
            .1
            .trim_start_matches('.')
            .eq_ignore_ascii_case(want)
    }

    /// The line above the button, and whether it is a warning (red) or a
    /// caution (amber). `None` when there is nothing to say.
    pub fn warning(&self) -> Option<(String, bool)> {
        if let Some(e) = &self.error {
            return Some((e.clone(), true));
        }
        match self.checked_name() {
            Err(e) => Some((e, true)),
            Ok(name) if self.exists => {
                Some((format!("{name} already exists — saving replaces it"), true))
            }
            Ok(_) if self.ext_mismatch() => Some((
                format!(
                    "the {} format writes a .{} file",
                    self.kinds()[self.row()],
                    self.ext()
                ),
                false,
            )),
            Ok(_) => None,
        }
    }

    /// What the button says. It never says "you cannot" — an overwrite is a
    /// thing you are allowed to do on purpose, so the button changes its word
    /// and its colour rather than going grey.
    pub fn button_label(&self) -> &'static str {
        if self.exists && self.checked_name().is_ok() {
            "Overwrite"
        } else {
            "Save"
        }
    }

    pub fn button_is_overwrite(&self) -> bool {
        self.button_label() == "Overwrite"
    }
}

/// Which rung of `dlv_doc::pdfsave::DPI_LADDER` the resolution row opens on:
/// 300, which is what anybody means by "print it".
const DPI_DEFAULT_ROW: usize = 2;

/// The default quality of each audio row, in `AUDIO_KINDS` order.
const DEFAULT_AUDIO_Q: [u8; 5] = [192, 2, 128, 0, 0];

const STILL_KINDS: &[&str] = &["png", "jpeg", "avif"];
/// A PDF saves as a PDF. One segment rather than none, so the row that says
/// what is being written is there to read — the picker simply has nothing to
/// pick between yet (§6 M9 adds the image tab).
const DOC_KINDS: &[&str] = &["pdf"];
const ANIM_KINDS: &[&str] = &["avif", "gif", "webp", "apng"];
const VIDEO_KINDS: &[&str] = &["mp4", "webm", COPY_ROW];
const AUDIO_KINDS: &[&str] = &["m4a", "mp3", "opus", "flac", "wav"];

fn still_row(f: Format) -> usize {
    match f {
        Format::Png => 0,
        Format::Jpeg(_) => 1,
        Format::Avif { .. } => 2,
    }
}

/// Split a file name into its stem and the extension *including* the dot:
/// `photo.jpg` → `("photo", ".jpg")`. A dotfile keeps its whole name as the
/// stem.
pub fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

// ── Hover ids ──────────────────────────────────────────────────────────────
//
// The dialog borrows the toolbar strip's id space (`editbar::Hit::ExportRow`)
// so that only one control in the whole chrome can ever be warm — the same
// `Hovers` tracker drives both.

const AUDIO_ID: usize = 100;
const PAGES_ID: usize = 102;
const FLATTEN_ID: usize = 104;
const RESOLUTION_ID: usize = 106;
const TAB_ID: usize = 110;
const CLOSE_ID: usize = 120;
const SAVE_ID: usize = 121;
const SLIDER_ID: usize = 122;
const NAME_ID: usize = 123;

/// The hover key for whatever `target` is.
pub fn hover_id(target: Target) -> usize {
    match target {
        Target::Format(i) => i,
        Target::Audio(false) => AUDIO_ID,
        Target::Audio(true) => AUDIO_ID + 1,
        Target::Pages(false) => PAGES_ID,
        Target::Pages(true) => PAGES_ID + 1,
        Target::Flatten(false) => FLATTEN_ID,
        Target::Flatten(true) => FLATTEN_ID + 1,
        Target::Resolution(_) => RESOLUTION_ID,
        Target::Tab(Tab::Primary) => TAB_ID,
        Target::Tab(Tab::Image) => TAB_ID + 1,
        Target::Close => CLOSE_ID,
        Target::Save => SAVE_ID,
        Target::Quality(_) => SLIDER_ID,
        Target::Name => NAME_ID,
    }
}

// ── Layout ─────────────────────────────────────────────────────────────────

/// A segmented picker: the group's outline, and one rectangle per segment.
pub struct Seg {
    pub strip: Rect,
    pub cells: Vec<Rect>,
}

impl Seg {
    fn new(strip: Rect, n: usize) -> Seg {
        let w = strip.width() / n.max(1) as f32;
        Seg {
            strip,
            cells: (0..n)
                .map(|i| {
                    Rect::from_min_size(
                        egui::pos2(strip.left() + i as f32 * w, strip.top()),
                        Vec2::new(w, strip.height()),
                    )
                })
                .collect(),
        }
    }

    fn hit(&self, pos: egui::Pos2) -> Option<usize> {
        if !self.strip.contains(pos) {
            return None;
        }
        // The last cell owns the sub-pixel remainder at the right edge, so a
        // click on the outline itself never falls between two segments.
        self.cells
            .iter()
            .position(|c| c.contains(pos))
            .or(Some(self.cells.len().saturating_sub(1)))
    }
}

/// Every rectangle the dialog draws into, computed once so drawing, hit
/// testing and the text field cannot disagree about where anything is.
///
/// A row that is coming or going has a **band** shorter than the control it
/// holds: the control keeps its full size, anchored at the band's top, and the
/// drawing is clipped to the band. That is what makes the reveal a reveal
/// rather than a squash — nothing is ever drawn at a size it was not designed
/// at.
pub struct Layout {
    pub panel: Rect,
    pub close: Rect,
    /// The centre line the title and the close button share.
    pub header_y: f32,
    pub tabs: Option<Seg>,
    pub audio: Option<Seg>,
    pub pages: Option<Seg>,
    pub format: Option<Seg>,
    pub flatten: Option<Seg>,
    /// The resolution slider's track.
    pub resolution: Option<Rect>,
    /// The slider's track — the full width it can be dragged along.
    pub quality: Option<Rect>,
    pub name: Rect,
    pub warn: egui::Pos2,
    pub save: Rect,
    /// The clip band for each row that can come and go, in drawing order.
    pub bands: Vec<(Stop, Rect)>,
}

impl Layout {
    fn band(&self, stop: Stop) -> Option<Rect> {
        self.bands.iter().find(|(s, _)| *s == stop).map(|(_, r)| *r)
    }

    /// Is this row far enough out to be worth pressing? A row 3 px tall is on
    /// its way somewhere and is not a target.
    fn open(&self, stop: Stop, full: f32) -> bool {
        self.band(stop).is_some_and(|b| b.height() > full - 0.5)
    }
}

pub fn layout(area: Rect, d: &SaveAs, now: Instant) -> Layout {
    let w = WIDTH - PAD * 2.0;

    // Every row's band height: the animated ones from their tweens, the fixed
    // ones from their own contents.
    let tabs_h = if d.media.has_tabs() { TABS_H + ROW_GAP } else { 0.0 };
    let audio_h = d.audio_h.value(now);
    let pages_h = d.pages_h.value(now);
    let format_h = d.format_h.value(now);
    let flatten_h = d.flatten_h.value(now);
    let resolution_h = d.resolution_h.value(now);
    let quality_h = d.quality_h.value(now);
    let name_h = LABEL_H + FIELD_H + ACTION_GAP;
    let warn_h = d.warn_h.value(now);

    let height = PAD * 2.0
        + HEADER_H
        + tabs_h
        + audio_h
        + pages_h
        + format_h
        + flatten_h
        + resolution_h
        + quality_h
        + name_h
        + warn_h
        + BTN_H;
    let panel = Rect::from_center_size(area.center(), Vec2::new(WIDTH, height));
    let x = panel.left() + PAD;

    // The close button is the same distance from the top as from the right,
    // and the title's top margin is that same distance again — a corner
    // control that is not square in its corner reads as misplaced even when
    // nobody can say why, and so does a title that is further from the top of
    // the card than from its side.
    let close = Rect::from_min_size(
        egui::pos2(panel.right() - PAD - CLOSE, panel.top() + PAD),
        Vec2::splat(CLOSE),
    );
    let header_y = close.center().y;

    let mut y = panel.top() + PAD + HEADER_H;
    let mut bands: Vec<(Stop, Rect)> = Vec::new();
    let mut band = |stop: Stop, h: f32, y: &mut f32| {
        let r = Rect::from_min_size(egui::pos2(x, *y), Vec2::new(w, h));
        *y += h;
        bands.push((stop, r));
        r
    };

    let tabs = (tabs_h > 0.0).then(|| Seg::new(top_of(band(Stop::Tabs, tabs_h, &mut y), 0.0, TABS_H), 2));
    let audio_band = band(Stop::Audio, audio_h, &mut y);
    let audio = (audio_h > 0.0).then(|| Seg::new(top_of(audio_band, LABEL_H, SEG_H), 2));
    let pages_band = band(Stop::Pages, pages_h, &mut y);
    let pages = (pages_h > 0.0).then(|| Seg::new(top_of(pages_band, LABEL_H, SEG_H), 2));
    let format_band = band(Stop::Format, format_h, &mut y);
    let format =
        (format_h > 0.0).then(|| Seg::new(top_of(format_band, LABEL_H, SEG_H), d.kinds().len()));
    let flatten_band = band(Stop::Flatten, flatten_h, &mut y);
    let flatten = (flatten_h > 0.0).then(|| Seg::new(top_of(flatten_band, LABEL_H, SEG_H), 2));
    let resolution_band = band(Stop::Resolution, resolution_h, &mut y);
    let resolution =
        (resolution_h > 0.0).then(|| top_of(resolution_band, SLIDER_LEAD + LABEL_H, SLIDER_H));
    let quality_band = band(Stop::Quality, quality_h, &mut y);
    let quality = (quality_h > 0.0).then(|| top_of(quality_band, SLIDER_LEAD + LABEL_H, SLIDER_H));
    let name = top_of(band(Stop::Name, name_h, &mut y), LABEL_H, FIELD_H);
    let warn = band(Stop::Save, warn_h, &mut y).left_top() + Vec2::new(0.0, 3.0);

    // The button's margin is the card's padding on **all four sides** — the
    // panel's own corner is that padding plus the button's, so the gap round
    // it reads as one continuous band rather than as a button that has drifted
    // towards the bottom.
    let save = Rect::from_min_size(
        egui::pos2(x, panel.bottom() - PAD - BTN_H),
        Vec2::new(w, BTN_H),
    );

    Layout {
        panel,
        close,
        header_y,
        tabs,
        audio,
        pages,
        format,
        flatten,
        resolution,
        quality,
        name,
        warn,
        save,
        bands,
    }
}

/// The control's own rectangle inside its band: full height, anchored under
/// the label, however short the band currently is.
fn top_of(band: Rect, label: f32, h: f32) -> Rect {
    Rect::from_min_size(
        egui::pos2(band.left(), band.top() + label),
        Vec2::new(band.width(), h),
    )
}

/// What `pos` is over, if anything. A row that is still opening is not a
/// target: a control you can click before you can read it is a control that
/// catches the press meant for the one that used to be there.
pub fn hit(area: Rect, d: &SaveAs, pos: egui::Pos2, now: Instant) -> Option<Target> {
    let l = layout(area, d, now);
    if l.close.expand(CLOSE_GRAB).contains(pos) {
        return Some(Target::Close);
    }
    if let Some(seg) = &l.tabs {
        if let Some(i) = seg.hit(pos) {
            return Some(Target::Tab(if i == 0 { Tab::Primary } else { Tab::Image }));
        }
    }
    if let Some(seg) = &l.audio {
        if l.open(Stop::Audio, LABEL_H + SEG_H + ROW_GAP) {
            if let Some(i) = seg.hit(pos) {
                return Some(Target::Audio(i == 1));
            }
        }
    }
    if let Some(seg) = &l.pages {
        if l.open(Stop::Pages, LABEL_H + SEG_H + ROW_GAP) {
            if let Some(i) = seg.hit(pos) {
                return Some(Target::Pages(i == 0));
            }
        }
    }
    if let Some(seg) = &l.format {
        if l.open(Stop::Format, LABEL_H + SEG_H + ROW_GAP) {
            if let Some(i) = seg.hit(pos) {
                return d.row_enabled(i).then_some(Target::Format(i));
            }
        }
    }
    if let Some(seg) = &l.flatten {
        if l.open(Stop::Flatten, LABEL_H + SEG_H + ROW_GAP) {
            if let Some(i) = seg.hit(pos) {
                return Some(Target::Flatten(i == 1));
            }
        }
    }
    if let Some(track) = l.resolution {
        if l.open(Stop::Resolution, SLIDER_LEAD + LABEL_H + SLIDER_H + ROW_GAP)
            && track.contains(pos)
        {
            return Some(Target::Resolution(track_t(track, pos.x)));
        }
    }
    // Generous vertically: a 26 pt band is a comfortable grab for a line that
    // is 4 pt thick.
    if let Some(track) = l.quality {
        if l.open(Stop::Quality, SLIDER_LEAD + LABEL_H + SLIDER_H + ROW_GAP) && track.contains(pos) {
            return Some(Target::Quality(track_t(track, pos.x)));
        }
    }
    if l.name.contains(pos) {
        return Some(Target::Name);
    }
    l.save.contains(pos).then_some(Target::Save)
}

/// Where along the slider `x` falls, 0 at the left end and 1 at the right. The
/// ends are the knob's own centres, so dragging to the very edge reaches the
/// extreme rather than stopping a knob's radius short of it.
pub fn track_t(track: Rect, x: f32) -> f32 {
    let (a, b) = (track.left() + KNOB_R, track.right() - KNOB_R);
    ((x - a) / (b - a).max(1.0)).clamp(0.0, 1.0)
}

pub fn covers(area: Rect, d: &SaveAs, pos: egui::Pos2, now: Instant) -> bool {
    layout(area, d, now).panel.contains(pos)
}

// ── Drawing ────────────────────────────────────────────────────────────────

/// Draw everything but the name field, which is a real egui widget and needs a
/// `Ui` — the app puts it into [`Layout::name`] straight after this returns.
pub fn draw(painter: &Painter, area: Rect, d: &SaveAs, hovers: &Hovers, now: Instant) -> Layout {
    // A scrim: this is a modal, and the picture behind it is not what the eye
    // should be on.
    painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
    let l = layout(area, d, now);
    // Opaque under the usual card, like the help sheet: a modal asking a
    // question should not have the answer's own picture showing through it.
    painter.rect_filled(
        l.panel,
        CornerRadius::same(PANEL_ROUNDING),
        Color32::from_rgb(16, 16, 20),
    );
    painter.rect_filled(l.panel, CornerRadius::same(PANEL_ROUNDING), super::CARD_BG);

    painter.text(
        egui::pos2(l.panel.left() + PAD, l.header_y),
        Align2::LEFT_CENTER,
        "Save as",
        FontId::proportional(TITLE_SIZE),
        TEXT,
    );
    draw_close(painter, l.close, hovers);

    if let Some(seg) = &l.tabs {
        draw_seg(
            painter,
            seg,
            &[d.media.primary_tab(), d.media.image_tab()],
            (d.tab == Tab::Image) as usize,
            d.focus == Stop::Tabs,
            &|i| hover_id(Target::Tab(if i == 0 { Tab::Primary } else { Tab::Image })),
            &|_| true,
            hovers,
            13.0,
        );
    }

    // A row that is opening or closing draws at full size into a short band,
    // clipped — the reveal is the band growing, not the control stretching.
    if let (Some(seg), Some(band)) = (&l.audio, l.band(Stop::Audio)) {
        let p = painter.with_clip_rect(band);
        draw_label(&p, seg.strip, "Audio", d.focus == Stop::Audio, None);
        draw_seg(
            &p,
            seg,
            &["Video + audio", "Video only"],
            d.mute as usize,
            d.focus == Stop::Audio,
            &|i| hover_id(Target::Audio(i == 1)),
            &|_| true,
            hovers,
            FONT_SIZE,
        );
    }

    if let (Some(seg), Some(band)) = (&l.pages, l.band(Stop::Pages)) {
        let p = painter.with_clip_rect(band);
        draw_label(&p, seg.strip, "Pages", d.focus == Stop::Pages, None);
        let this = format!("Page {}", d.page + 1);
        let all = format!("All {} pages", d.page_count);
        draw_seg(
            &p,
            seg,
            &[all.as_str(), this.as_str()],
            usize::from(!d.pages_all),
            d.focus == Stop::Pages,
            &|i| hover_id(Target::Pages(i == 0)),
            &|_| true,
            hovers,
            FONT_SIZE,
        );
    }

    if let (Some(seg), Some(band)) = (&l.format, l.band(Stop::Format)) {
        let p = painter.with_clip_rect(band);
        draw_label(
            &p,
            seg.strip,
            "Format",
            d.focus == Stop::Format,
            d.copy_block
                .map(|w| (w.to_string(), true))
                .or_else(|| d.format_note().map(|n| (n, false))),
        );
        draw_seg(
            &p,
            seg,
            d.kinds(),
            d.row(),
            d.focus == Stop::Format,
            &|i| hover_id(Target::Format(i)),
            &|i| d.row_enabled(i),
            hovers,
            FONT_SIZE,
        );
    }

    if let (Some(seg), Some(band)) = (&l.flatten, l.band(Stop::Flatten)) {
        let p = painter.with_clip_rect(band);
        draw_label(
            &p,
            seg.strip,
            "Form fields",
            d.focus == Stop::Flatten,
            // What flattening *costs*, said where every other row says what its
            // choice costs — because this one cannot be undone in the file it
            // writes.
            Some(match d.flatten {
                true => ("no longer fillable".to_string(), true),
                false => ("still fillable".to_string(), false),
            }),
        );
        draw_seg(
            &p,
            seg,
            &["Keep fillable", "Flatten"],
            usize::from(d.flatten),
            d.focus == Stop::Flatten,
            &|i| hover_id(Target::Flatten(i == 1)),
            &|_| true,
            hovers,
            FONT_SIZE,
        );
    }

    if let (Some(track), Some(knob), Some(band)) =
        (l.resolution, d.resolution_knob(), l.band(Stop::Resolution))
    {
        let p = painter.with_clip_rect(band);
        draw_label(
            &p,
            track,
            "Resolution",
            d.focus == Stop::Resolution,
            Some((knob.label(), false)),
        );
        draw_slider(&p, track, &knob, d.focus == Stop::Resolution, hovers);
    }

    if let (Some(track), Some(knob), Some(band)) = (l.quality, d.knob(), l.band(Stop::Quality)) {
        let p = painter.with_clip_rect(band);
        draw_label(
            &p,
            track,
            "Quality",
            d.focus == Stop::Quality,
            Some((knob.label(), false)),
        );
        draw_slider(&p, track, &knob, d.focus == Stop::Quality, hovers);
    }

    draw_label(painter, l.name, "Name", d.focus == Stop::Name, None);
    // The field's own plate, drawn under the widget the app puts on top — and
    // it wears the pickers' plate, corner, edge and focus outline exactly,
    // because it is the same kind of control with a caret in it.
    let named = d.focus == Stop::Name;
    let name_hover = hovers.hover(crate::ui::editbar::Hit::ExportRow(NAME_ID));
    painter.rect_filled(l.name, CornerRadius::same(SEG_ROUNDING), PLATE);
    painter.rect_stroke(
        l.name,
        CornerRadius::same(SEG_ROUNDING),
        Stroke::new(
            1.0,
            if named {
                FOCUS
            } else {
                mix(EDGE, TEXT_DIM, name_hover)
            },
        ),
        StrokeKind::Inside,
    );

    if let (Some((text, bad)), Some(band)) = (d.warning(), l.band(Stop::Save)) {
        painter.with_clip_rect(band).text(
            l.warn,
            Align2::LEFT_TOP,
            text,
            FontId::proportional(11.0),
            if bad { DANGER } else { AMBER },
        );
    }

    draw_button(painter, l.save, d, hovers);

    painter.rect_stroke(
        l.panel,
        CornerRadius::same(PANEL_ROUNDING),
        Stroke::new(1.0, super::CARD_EDGE),
        StrokeKind::Inside,
    );
    l
}

/// A setting's name above its control, with the selected option's note on the
/// right. The name goes accent when the row has the focus — with the control's
/// own outline, that is what says "the arrows are here now".
fn draw_label(
    painter: &Painter,
    ctrl: Rect,
    name: &str,
    focused: bool,
    note: Option<(String, bool)>,
) {
    let y = ctrl.top() - 5.0;
    painter.text(
        egui::pos2(ctrl.left() + 1.0, y),
        Align2::LEFT_BOTTOM,
        name,
        FontId::proportional(11.0),
        if focused { ACCENT } else { TEXT_DIM },
    );
    if let Some((note, bad)) = note {
        painter.text(
            egui::pos2(ctrl.right() - 1.0, y),
            Align2::RIGHT_BOTTOM,
            note,
            FontId::proportional(11.0),
            if bad {
                Color32::from_rgb(152, 112, 112)
            } else {
                TEXT_DIM
            },
        );
    }
}

/// A segmented picker: one outline round the group — which is what says the
/// segments are alternatives rather than four separate buttons — a filled
/// selection, and a hairline between neighbours.
#[allow(clippy::too_many_arguments)]
fn draw_seg(
    painter: &Painter,
    seg: &Seg,
    labels: &[&str],
    selected: usize,
    focused: bool,
    id: &dyn Fn(usize) -> usize,
    enabled: &dyn Fn(usize) -> bool,
    hovers: &Hovers,
    size: f32,
) {
    painter.rect_filled(seg.strip, CornerRadius::same(SEG_ROUNDING), PLATE);
    for (i, cell) in seg.cells.iter().enumerate() {
        let on = i == selected;
        let live = enabled(i);
        let key = crate::ui::editbar::Hit::ExportRow(id(i));
        let (hover, press) = if live {
            (hovers.hover(key), hovers.press(key))
        } else {
            (0.0, 0.0)
        };
        // The same press the toolbar's buttons wear: a fixed-pixel squeeze and
        // a nudge down, snapped in and eased out (`ui::hover`).
        let r = pressed_rect(cell.shrink(2.0), press);
        if on {
            painter.rect_filled(
                r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(126, 178, 255, 44 + (26.0 * hover) as u8),
            );
        } else if hover > 0.0 && live {
            painter.rect_filled(
                r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(255, 255, 255, (22.0 * hover) as u8),
            );
        }
        // A hairline between neighbours — but never beside the filled one,
        // where a divider touching a selection reads as part of it.
        if i > 0 && !on && i != selected + 1 {
            painter.line_segment(
                [
                    egui::pos2(cell.left(), cell.top() + 7.0),
                    egui::pos2(cell.left(), cell.bottom() - 7.0),
                ],
                Stroke::new(1.0, Color32::from_rgb(44, 44, 54)),
            );
        }
        painter.text(
            r.center(),
            Align2::CENTER_CENTER,
            labels.get(i).copied().unwrap_or_default(),
            FontId::proportional(size),
            if !live {
                Color32::from_rgb(78, 78, 88)
            } else if on {
                TEXT
            } else {
                mix(TEXT_DIM, TEXT, hover)
            },
        );
    }
    painter.rect_stroke(
        seg.strip,
        CornerRadius::same(SEG_ROUNDING),
        Stroke::new(1.0, if focused { FOCUS } else { EDGE }),
        StrokeKind::Inside,
    );
}

/// The slider, with the scale drawn under it: the five named bands, and a
/// **mark at the default**.
///
/// A raw crf tells you nothing unless you already know the codec. What a
/// person actually wants to know is "where am I, and where is the one you
/// picked for me" — so the words go under the track and the default gets a
/// tick of its own.
fn draw_slider(painter: &Painter, track: Rect, knob: &Knob, focused: bool, hovers: &Hovers) {
    // The resolution row is the same control with a different vocabulary, and
    // it is told apart by the words it is wearing rather than by a flag.
    let id = if std::ptr::eq(knob.words, &DPI_WORDS[..]) {
        RESOLUTION_ID
    } else {
        SLIDER_ID
    };
    let hover = hovers.hover(crate::ui::editbar::Hit::ExportRow(id));
    let (a, b) = (track.left() + KNOB_R, track.right() - KNOB_R);
    let at = |t: f32| a + (b - a) * t.clamp(0.0, 1.0);
    let y = track.top() + 9.0;
    let x = at(knob.t);

    // The band boundaries, as hairlines through the track.
    let words = knob.words;
    let step = 1.0 / words.len() as f32;
    for i in 1..words.len() {
        let start = i as f32 * step;
        painter.line_segment(
            [egui::pos2(at(start), y - 4.0), egui::pos2(at(start), y + 4.0)],
            Stroke::new(1.0, Color32::from_rgb(52, 52, 62)),
        );
    }
    painter.line_segment([egui::pos2(a, y), egui::pos2(b, y)], Stroke::new(4.0, PLATE));
    painter.line_segment(
        [egui::pos2(a, y), egui::pos2(x, y)],
        Stroke::new(
            4.0,
            if focused {
                ACCENT
            } else {
                Color32::from_rgb(86, 110, 150)
            },
        ),
    );

    // The default's own mark, above the track and clear of the knob: this is
    // the fact the numbers cannot carry.
    let dx = at(knob.default_t);
    painter.line_segment(
        [egui::pos2(dx, y - 10.0), egui::pos2(dx, y - 5.0)],
        Stroke::new(1.5, TEXT_DIM),
    );

    // The words, one per band, under their own stretch of track.
    for (i, name) in words.iter().enumerate() {
        let (start, end) = (i as f32 * step, (i + 1) as f32 * step);
        let here = *name == band(knob.words, knob.t);
        painter.text(
            egui::pos2((at(start) + at(end)) / 2.0, track.bottom() - 1.0),
            Align2::CENTER_BOTTOM,
            name,
            FontId::proportional(9.0),
            if here {
                mix(TEXT_DIM, TEXT, 0.7)
            } else {
                Color32::from_rgb(84, 84, 94)
            },
        );
    }

    // A ring rather than a disc, so the filled track reads through it and the
    // knob stays legible against both halves of the line.
    let r = KNOB_R - 1.0 + hover;
    painter.circle_filled(
        egui::pos2(x, y),
        r,
        if focused { ACCENT } else { mix(TEXT_DIM, TEXT, hover) },
    );
    painter.circle_filled(egui::pos2(x, y), r - 2.5, Color32::from_rgb(16, 16, 20));
}

/// The `×`. Small, quiet, and in the corner every window's close button is in.
fn draw_close(painter: &Painter, r: Rect, hovers: &Hovers) {
    let key = crate::ui::editbar::Hit::ExportRow(CLOSE_ID);
    let (hover, press) = (hovers.hover(key), hovers.press(key));
    let r = pressed_rect(r, press);
    if hover > 0.0 {
        // Circular, because the target is much bigger than the glyph and a
        // square wash that size reads as a panel rather than as a button.
        painter.circle_filled(
            r.center(),
            r.width() / 2.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, (26.0 * hover) as u8),
        );
    }
    let ink = mix(TEXT_DIM, TEXT, hover);
    let c = r.center();
    let d = 4.5;
    for (dx, dy) in [(-d, -d), (-d, d)] {
        painter.line_segment(
            [
                egui::pos2(c.x + dx, c.y + dy),
                egui::pos2(c.x - dx, c.y - dy),
            ],
            Stroke::new(1.4, ink),
        );
    }
}

/// Enter's job, as a thing you can click. It never greys out: an overwrite is
/// allowed on purpose, so it turns red and changes its word instead.
fn draw_button(painter: &Painter, rect: Rect, d: &SaveAs, hovers: &Hovers) {
    let key = crate::ui::editbar::Hit::ExportRow(SAVE_ID);
    let (hover, press) = (hovers.hover(key), hovers.press(key));
    let r = pressed_rect(rect, press);
    let base = if d.button_is_overwrite() {
        DANGER
    } else {
        ACCENT
    };
    let dim = 0.82 + 0.18 * hover;
    painter.rect_filled(
        r,
        CornerRadius::same(BTN_ROUNDING),
        Color32::from_rgb(
            (base.r() as f32 * dim) as u8,
            (base.g() as f32 * dim) as u8,
            (base.b() as f32 * dim) as u8,
        ),
    );
    if d.focus == Stop::Save {
        // A ring *outside* the fill: a focus line drawn inside a solid block of
        // colour is a focus line nobody can see.
        painter.rect_stroke(
            r.expand(2.5),
            CornerRadius::same(BTN_ROUNDING + 2),
            Stroke::new(1.0, base),
            StrokeKind::Outside,
        );
    }
    painter.text(
        r.center(),
        Align2::CENTER_CENTER,
        d.button_label(),
        FontId::proportional(13.0),
        Color32::from_rgb(12, 12, 16),
    );
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    Color32::from_rgb(
        (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t) as u8,
        (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t) as u8,
        (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0))
    }

    /// A clock, and a dialog whose bands have already finished moving — which
    /// is what every layout assertion here is about.
    fn ready(d: &mut SaveAs) -> Instant {
        d.settle_anim();
        Instant::now()
    }

    /// The layout, after the bands have finished moving.
    fn lay(area: Rect, d: &mut SaveAs) -> Layout {
        let now = ready(d);
        layout(area, d, now)
    }

    fn hit2(area: Rect, d: &mut SaveAs, pos: egui::Pos2) -> Option<Target> {
        let now = ready(d);
        hit(area, d, pos, now)
    }

    fn covers2(area: Rect, d: &mut SaveAs, pos: egui::Pos2) -> bool {
        let now = ready(d);
        covers(area, d, pos, now)
    }

    fn video() -> SaveAs {
        SaveAs::clip(Media::Video, Container::Mp4, true)
    }

    #[test]
    fn the_dialog_opens_on_the_source_format() {
        assert_eq!(SaveAs::still(Format::Png).row(), 0);
        assert_eq!(SaveAs::still(Format::Jpeg(72)).row(), 1);
        assert_eq!(SaveAs::still(Format::Jpeg(72)).quality, 72);
        assert_eq!(SaveAs::still(Format::Avif { crf: 40, speed: 4 }).row(), 2);
        assert_eq!(SaveAs::clip(Media::Video, Container::Webm, false).row(), 1);
    }

    /// The axes: `↑`/`↓` are the *settings* and `←`/`→` are the options within
    /// one. This is the whole reason every control here is horizontal — the
    /// first version spent the vertical axis on the format list, so choosing
    /// the top format and then editing the name were the same keystroke.
    #[test]
    fn up_and_down_are_the_settings_and_left_and_right_are_the_options() {
        let mut d = SaveAs::still(Format::Png);
        assert_eq!(d.focus, Stop::Format);
        // Right walks the formats without leaving the row.
        d.step_value(1);
        assert_eq!(d.row(), 1);
        assert_eq!(d.focus, Stop::Format);
        // png has no knob; jpeg does, so the slider row appeared under it.
        assert_eq!(
            d.stops(),
            vec![Stop::Format, Stop::Quality, Stop::Name, Stop::Save]
        );
        d.step_focus(1);
        assert_eq!(d.focus, Stop::Quality);
        let before = d.quality;
        d.step_value(1);
        assert!(d.quality > before, "right is more");
        assert_eq!(d.row(), 1, "the knob must not move the format");
        // …and the name is reachable from the *first* format, which is exactly
        // what the old two-axis layout could not do.
        d.step_focus(1);
        assert_eq!(d.focus, Stop::Name);
    }

    #[test]
    fn the_walk_wraps_at_both_ends() {
        let mut d = SaveAs::still(Format::Png);
        assert_eq!(d.stops(), vec![Stop::Format, Stop::Name, Stop::Save]);
        d.step_focus(-1);
        assert_eq!(d.focus, Stop::Save, "up from the top lands at the bottom");
        d.step_focus(1);
        assert_eq!(d.focus, Stop::Format, "and down from the bottom comes back");
    }

    /// A clip's form: the tabs, the format, its crf, the audio pair, the name
    /// and the button.
    #[test]
    fn a_clip_has_the_rows_it_needs_and_no_others() {
        let mut d = video();
        assert_eq!(
            d.stops(),
            vec![
                Stop::Tabs,
                // Audio before format: the three segmented pickers sit
                // together, and "what is in the file" comes before "what
                // shape is the file".
                Stop::Audio,
                Stop::Format,
                Stop::Quality,
                Stop::Name,
                Stop::Save
            ]
        );
        let silent = SaveAs::clip(Media::Video, Container::Mp4, false);
        assert!(!silent.has_audio_choice());
        assert!(!silent.stops().contains(&Stop::Audio));
        // Nothing is being encoded on the copy row, so there is nothing to
        // tune and the slider goes away with the rest of the settings.
        d.set_row(2);
        assert!(!d.has_quality());
        assert!(!d.stops().contains(&Stop::Quality));
    }

    /// Each container carries its **own** crf, because their scales are not
    /// the same one: switching format and switching back must not quietly
    /// re-grade the encode.
    #[test]
    fn each_video_container_keeps_its_own_crf() {
        let mut d = video();
        assert_eq!(d.current_video_crf(), Container::Mp4.default_crf());
        d.focus = Stop::Quality;
        d.step_value(1); // better = lower crf
        let tuned = d.current_video_crf();
        assert!(tuned < Container::Mp4.default_crf());
        d.set_row(1); // webm
        assert_eq!(
            d.current_video_crf(),
            Container::Webm.default_crf(),
            "VP9 must not inherit H.264's number"
        );
        d.set_row(0);
        assert_eq!(d.current_video_crf(), tuned, "and H.264 kept its own");
        // The slider reaches both ends of whichever scale is showing.
        d.set_knob(1.0);
        assert_eq!(d.current_video_crf(), 14);
        d.set_knob(0.0);
        assert_eq!(d.current_video_crf(), 32);
        d.set_row(1);
        d.set_knob(1.0);
        assert_eq!(d.current_video_crf(), 20);
        d.set_knob(0.0);
        assert_eq!(d.current_video_crf(), 45);
    }

    /// A row that stops existing must not keep the focus, or the arrows have
    /// nowhere to go.
    #[test]
    fn the_focus_leaves_a_row_that_is_no_longer_there() {
        let mut d = SaveAs::still(Format::Jpeg(80));
        d.focus = Stop::Quality;
        d.set_row(0); // png — no knob
        assert_eq!(d.focus, Stop::Format);
        // Switching to the image tab drops a clip's audio row the same way.
        let mut d = video();
        d.focus = Stop::Audio;
        d.set_tab(Tab::Image);
        assert_eq!(d.focus, Stop::Format);
    }

    /// The tab changes the list, the extension and the job.
    #[test]
    fn the_image_tab_is_a_different_question() {
        let mut d = video();
        assert_eq!(d.kinds(), VIDEO_KINDS);
        assert_eq!(d.ext(), "mp4");
        d.set_tab(Tab::Image);
        assert_eq!(d.kinds(), STILL_KINDS);
        assert_eq!(d.ext(), "png");
        assert_eq!(d.what(), What::Frame(Format::Png));
        assert!(!d.has_audio_choice(), "a still frame has no audio to drop");
        // …and coming back lands where it left off, not on the first format.
        d.set_tab(Tab::Primary);
        d.set_row(1);
        d.set_tab(Tab::Image);
        d.set_tab(Tab::Primary);
        assert_eq!(d.row(), 1);
    }

    /// `Alt`+`S` is `Alt`+`s` with the settings showing.
    #[test]
    fn the_image_tab_can_be_opened_straight_onto() {
        let d = video().on_image_tab();
        assert_eq!(d.tab, Tab::Image);
        assert!(matches!(d.what(), What::Frame(_)));
        // A photograph has no second answer, so it ignores the request.
        assert_eq!(SaveAs::still(Format::Png).on_image_tab().tab, Tab::Primary);
    }

    /// The audio row is the mute toggle, spelled the way every other row on the
    /// card is spelled — two options, `←`/`→` between them.
    #[test]
    fn the_audio_row_is_the_mute_toggle() {
        let mut d = video();
        d.focus = Stop::Audio;
        assert!(!d.mute);
        d.step_value(1);
        assert!(d.mute);
        assert_eq!(
            d.what(),
            What::Clip {
                container: Container::Mp4,
                mode: Mode::Exact,
                mute: true,
                crf: Container::Mp4.default_crf(),
                audio_q: DEFAULT_AUDIO_Q[0],
            }
        );
        d.step_value(-1);
        assert!(!d.mute);
    }

    /// The stream copy is a format, and it writes the source's own container.
    #[test]
    fn the_stream_copy_is_a_format_not_a_shortcut() {
        let mut d = SaveAs::clip(Media::Video, Container::Webm, true);
        d.set_row(2);
        assert!(d.is_copy());
        assert_eq!(d.ext(), "webm", "a copy cannot change the container");
        assert!(
            !d.has_quality(),
            "there is nothing to encode, so nothing to tune"
        );
        assert_eq!(
            d.what(),
            What::Clip {
                container: Container::Webm,
                mode: Mode::StreamCopy,
                mute: false,
                crf: Container::Webm.default_crf(),
                audio_q: DEFAULT_AUDIO_Q[2],
            }
        );
        // Muting is still a copy: `-an` drops the stream, it does not encode.
        d.mute = true;
        assert!(matches!(d.what(), What::Clip { mute: true, .. }));
    }

    /// A crop takes the fast path away, and the segment says so instead of
    /// vanishing — but nothing can land on it.
    #[test]
    fn a_blocked_copy_format_is_visible_and_unselectable() {
        let mut d = video();
        d.copy_block = Some("needs a re-encode: crop");
        assert!(!d.row_enabled(2));
        assert_eq!(
            {
                let at = lay(area(), &mut d).format.expect("a format row").cells[2].center();
                hit2(area(), &mut d, at)
            },
            None
        );
        assert!(!d.select(COPY_ROW));
        assert!(!d.is_copy());
        // `→` steps over it and wraps to the start rather than stalling.
        d.set_row(1);
        d.focus = Stop::Format;
        d.step_value(1);
        assert_eq!(d.row(), 0);
    }

    /// Every knob runs 0 → 1 as the picture gets better, whichever way the
    /// format's own number happens to run.
    #[test]
    fn the_slider_always_means_bigger_and_better_to_the_right() {
        let mut d = SaveAs::still(Format::Jpeg(JPEG_DEFAULT_QUALITY));
        let t = d.knob().expect("jpeg has a knob").t;
        d.focus = Stop::Quality;
        d.step_value(1);
        assert!(d.knob().expect("knob").t > t);
        assert!(matches!(d.format(), Format::Jpeg(q) if q > JPEG_DEFAULT_QUALITY));
        // avif's crf runs the other way, and the slider does not.
        let mut d = SaveAs::still(Format::Avif {
            crf: AVIF_DEFAULT_CRF,
            speed: 4,
        });
        let t = d.knob().expect("avif has a knob").t;
        d.focus = Stop::Quality;
        d.step_value(1);
        assert!(d.knob().expect("knob").t > t);
        assert!(matches!(d.format(), Format::Avif { crf, .. } if crf < AVIF_DEFAULT_CRF));
        // png has no knob and does not pretend to.
        let d = SaveAs::still(Format::Png);
        assert!(d.knob().is_none());
        assert!(!d.stops().contains(&Stop::Quality));
    }

    #[test]
    fn the_slider_can_be_dropped_anywhere_and_clamps() {
        let mut d = SaveAs::still(Format::Jpeg(50));
        d.focus = Stop::Quality;
        d.set_knob(1.0);
        assert_eq!(d.quality, 100);
        d.set_knob(0.0);
        assert_eq!(d.quality, 10);
        d.set_knob(2.0);
        assert_eq!(d.quality, 100, "past the end is the end");
        for _ in 0..50 {
            d.step_value(-1);
        }
        assert_eq!(d.quality, 10);
        let mut d = SaveAs::still(Format::Avif { crf: 30, speed: 4 });
        d.set_knob(1.0);
        assert_eq!(d.crf, 10, "all the way right is the lowest crf");
        d.set_knob(0.0);
        assert_eq!(d.crf, 55);
    }

    /// The track's ends are the knob's own centres, so a drag to the very edge
    /// reaches the extreme rather than stopping a radius short of it.
    #[test]
    fn the_track_reaches_its_own_ends() {
        let track = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(200.0, SLIDER_H));
        assert_eq!(track_t(track, -50.0), 0.0);
        assert_eq!(track_t(track, KNOB_R), 0.0);
        assert_eq!(track_t(track, 200.0 - KNOB_R), 1.0);
        assert_eq!(track_t(track, 999.0), 1.0);
        assert!((track_t(track, 100.0) - 0.5).abs() < 0.01);
    }

    #[test]
    fn an_animated_still_offers_four_formats_and_an_image_tab() {
        let mut d = SaveAs::animation(AnimFormat::Gif);
        assert_eq!(d.kinds(), ANIM_KINDS);
        assert_eq!(d.row(), 1);
        assert_eq!(d.what(), What::Animation(AnimFormat::Gif));
        assert!(!d.has_quality(), "gif takes its settings from the picture");
        d.set_row(0);
        assert!(d.has_quality(), "avif is the one animated format with a knob");
        d.set_tab(Tab::Image);
        assert_eq!(d.what(), What::Frame(Format::Png));
        assert_eq!(d.ext(), "png");
    }

    #[test]
    fn an_audio_file_gets_its_five_containers_and_no_tabs() {
        let mut d = SaveAs::clip(Media::Audio, Container::Audio(AudioOnly::Mp3), true);
        assert_eq!(d.kinds().len(), 5);
        assert!(!d.media.has_tabs());
        assert!(
            !d.has_audio_choice(),
            "muting a sound file writes an empty file"
        );
        for i in 0..5 {
            d.set_row(i);
            assert_eq!(d.ext(), d.kinds()[i]);
        }
    }

    /// The name follows the format until it is typed in; after that only the
    /// extension does — and only when the format actually *moves*.
    #[test]
    fn the_name_follows_the_format_until_you_type_one() {
        let mut d = SaveAs::still(Format::Png);
        d.suggest_name("shot-v1.png");
        assert_eq!(d.name, "shot-v1.png");
        assert!(!d.format_moved());
        d.set_row(1);
        assert!(d.format_moved());
        d.suggest_name("shot-v1.jpg");
        assert_eq!(d.name, "shot-v1.jpg");
        // A half-typed extension is a disagreement, not a format change — the
        // name must survive it or an extension can never be typed at all.
        d.name = "shot-v1.a".into();
        d.name_edited = true;
        assert!(!d.format_moved());
        assert!(d.ext_mismatch());
        // Typed in: the stem is the user's now, and only the extension moves.
        d.name = "for-the-blog.jpg".into();
        d.set_row(2);
        d.suggest_name("shot-v1.avif");
        assert_eq!(d.name, "for-the-blog.avif");
    }

    /// `r` and `R` mean here what they mean everywhere else in the app, pointed
    /// at the name this save is about to give a file — and they are a **round
    /// trip**: `R` clears it, `r` puts the suggestion back.
    #[test]
    fn r_restores_the_name_and_shift_r_clears_it_ready_to_type() {
        let mut d = SaveAs::still(Format::Png);
        d.suggest_name("shot-v1.png");
        d.focus_name();
        assert_eq!(d.focus, Stop::Name);
        assert!(d.field_fresh, "the caret has to be placed on the next frame");
        assert_eq!(d.caret, 7, "just before the dot — the edit people make");

        d.clear_name();
        assert_eq!(d.name, ".png", "the extension stays behind");
        assert!(d.name_edited);
        assert_eq!(d.focus, Stop::Name);
        assert_eq!(d.caret, 0, "…and typing starts at the beginning of it");

        // `r` after `R` is the way back, not a second clear.
        d.reset_name("shot-v1.png");
        assert_eq!(d.name, "shot-v1.png");
        assert!(!d.name_edited, "it is the dialog's name again");
        assert_eq!(d.caret, 7);
        // It restores a *typed* name too, which is the point of a round trip.
        d.name = "whatever.png".into();
        d.name_edited = true;
        d.reset_name("shot-v1.png");
        assert_eq!(d.name, "shot-v1.png");
    }

    /// Walking onto the name row places the caret as deliberately as `r` does
    /// — arriving with it at the very end is how you end up typing into the
    /// extension.
    #[test]
    fn stepping_onto_the_name_row_places_the_caret_too() {
        let mut d = SaveAs::still(Format::Png);
        d.suggest_name("shot-v1.png");
        d.focus = Stop::Format;
        d.step_focus(1);
        assert_eq!(d.focus, Stop::Name);
        assert_eq!(d.caret, 7);
        assert!(d.field_fresh);
    }

    #[test]
    fn a_name_has_to_be_a_name() {
        let mut d = SaveAs::still(Format::Png);
        d.name = "  ".into();
        assert!(d.checked_name().is_err());
        d.name = "a/b.png".into();
        assert!(d.checked_name().is_err());
        d.name = ".png".into();
        assert!(d.checked_name().is_err(), "that is a hidden file, not a name");
        d.name = "shot.png".into();
        assert_eq!(d.checked_name(), Ok("shot.png"));
        assert!(!d.ext_mismatch());
        d.name = "shot.PNG".into();
        assert!(!d.ext_mismatch(), "the extension check is case-blind");
        d.name = "shot.jpg".into();
        assert!(d.ext_mismatch());
    }

    /// An overwrite is allowed on purpose: the button says so and turns red,
    /// and it never stops being a button you can press.
    #[test]
    fn an_overwrite_is_warned_about_and_still_allowed() {
        let mut d = SaveAs::still(Format::Png);
        d.name = "shot.png".into();
        assert_eq!(d.button_label(), "Save");
        assert!(d.warning().is_none());
        d.exists = true;
        assert_eq!(d.button_label(), "Overwrite");
        assert!(d.button_is_overwrite());
        let (text, bad) = d.warning().expect("a warning");
        assert!(text.contains("shot.png") && text.contains("replaces"));
        assert!(bad);
        // A name that is not a name outranks it, and the button goes back to
        // "Save" — there is nothing to overwrite with an unusable name.
        d.name = "  ".into();
        assert_eq!(d.button_label(), "Save");
        assert!(d.warning().expect("an error").1);
    }

    #[test]
    fn selecting_by_name_crosses_tabs_for_the_debug_script() {
        let mut d = video();
        assert!(d.select("webm"));
        assert_eq!(d.row(), 1);
        // `png` is not on the video tab, so it lands on the image one.
        assert!(d.select("png"));
        assert_eq!(d.tab, Tab::Image);
        assert!(matches!(d.what(), What::Frame(Format::Png)));
        // A format on neither tab changes nothing.
        assert!(!d.select("tiff"));
        assert_eq!(d.tab, Tab::Image);
    }

    #[test]
    fn every_control_is_clickable_and_nothing_else_is() {
        let mut d = video();
        let l = lay(area(), &mut d);
        assert_eq!(hit2(area(), &mut d, l.close.center()), Some(Target::Close));
        // The hit target spills into the padding, where nothing else lives.
        let just_outside = l.close.left_top() - egui::vec2(CLOSE_GRAB - 1.0, CLOSE_GRAB - 1.0);
        assert_eq!(hit2(area(), &mut d, just_outside), Some(Target::Close));
        let tabs = l.tabs.as_ref().expect("tabs");
        assert_eq!(
            hit2(area(), &mut d, tabs.cells[0].center()),
            Some(Target::Tab(Tab::Primary))
        );
        assert_eq!(
            hit2(area(), &mut d, tabs.cells[1].center()),
            Some(Target::Tab(Tab::Image))
        );
        let format = l.format.as_ref().expect("a format row");
        for i in 0..3 {
            assert_eq!(
                hit2(area(), &mut d, format.cells[i].center()),
                Some(Target::Format(i))
            );
        }
        let audio = l.audio.as_ref().expect("audio");
        assert_eq!(
            hit2(area(), &mut d, audio.cells[0].center()),
            Some(Target::Audio(false))
        );
        assert_eq!(
            hit2(area(), &mut d, audio.cells[1].center()),
            Some(Target::Audio(true))
        );
        assert_eq!(hit2(area(), &mut d, l.name.center()), Some(Target::Name));
        assert_eq!(hit2(area(), &mut d, l.save.center()), Some(Target::Save));
        assert_eq!(hit2(area(), &mut d, egui::pos2(4.0, 4.0)), None);
        assert!(covers2(area(), &mut d, area().center()));
        assert!(!covers2(area(), &mut d, egui::pos2(2.0, 2.0)));
        // The slider is only hittable when it is there at all.
        let mut d = SaveAs::still(Format::Jpeg(80));
        let track = lay(area(), &mut d).quality.expect("a jpeg has a slider");
        assert!(matches!(
            hit2(area(), &mut d, track.center()),
            Some(Target::Quality(t)) if (t - 0.5).abs() < 0.02
        ));
        d.set_row(0);
        assert!(lay(area(), &mut d).quality.is_none());
    }

    /// Every click target maps to the row the focus should move to — a press
    /// that changes a setting without moving the arrows there leaves the two
    /// input methods disagreeing about where you are.
    #[test]
    fn a_click_target_knows_which_row_it_is_on() {
        assert_eq!(Target::Tab(Tab::Image).stop(), Some(Stop::Tabs));
        assert_eq!(Target::Format(2).stop(), Some(Stop::Format));
        assert_eq!(Target::Quality(0.5).stop(), Some(Stop::Quality));
        assert_eq!(Target::Audio(true).stop(), Some(Stop::Audio));
        assert_eq!(Target::Name.stop(), Some(Stop::Name));
        assert_eq!(Target::Save.stop(), Some(Stop::Save));
        // Closing is not a setting, so it moves nothing.
        assert_eq!(Target::Close.stop(), None);
    }

    /// Only one control in the chrome can be warm at a time, which needs every
    /// target to own a distinct id in the strip's space.
    #[test]
    fn no_two_controls_share_a_hover_id() {
        let mut ids: Vec<usize> = [
            Target::Close,
            Target::Tab(Tab::Primary),
            Target::Tab(Tab::Image),
            Target::Quality(0.0),
            Target::Audio(false),
            Target::Audio(true),
            Target::Name,
            Target::Save,
        ]
        .into_iter()
        .map(hover_id)
        .collect();
        ids.extend((0..AUDIO_KINDS.len()).map(|i| hover_id(Target::Format(i))));
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count, "two controls share a hover id");
    }

    /// The card grows and shrinks with the rows it is actually showing, and
    /// everything it shows stays inside it.
    #[test]
    fn the_card_is_sized_by_the_rows_it_has() {
        let plain = lay(area(), &mut SaveAs::still(Format::Png));
        let with_knob = lay(area(), &mut SaveAs::still(Format::Jpeg(80)));
        assert!(with_knob.panel.height() > plain.panel.height());
        let clip = lay(area(), &mut video());
        assert!(clip.panel.height() > plain.panel.height());
        for l in [&plain, &with_knob, &clip] {
            assert!(l.panel.contains(l.close.center()));
            assert!(l.panel.contains(l.format.as_ref().expect("a format row").strip.center()));
            assert!(l.panel.contains(l.name.center()));
            assert!(l.panel.contains(l.save.center()));
            // One continuous band of padding round the button, on all four
            // sides — which is the whole reason the panel's corner is the
            // button's plus that padding.
            let (left, right, bottom) = (
                l.save.left() - l.panel.left(),
                l.panel.right() - l.save.right(),
                l.panel.bottom() - l.save.bottom(),
            );
            assert!((left - PAD).abs() < 0.01, "left {left}");
            assert!((right - PAD).abs() < 0.01, "right {right}");
            assert!((bottom - PAD).abs() < 0.01, "bottom {bottom}");
            assert_eq!(PANEL_ROUNDING, BTN_ROUNDING + PAD as u8);
            // The title bar is inset by that same padding on both axes: the
            // close circle is square in its corner, and the title's own line
            // starts as far from the top as from the side.
            assert!((l.close.top() - l.panel.top() - PAD).abs() < 0.01);
            assert!((l.panel.right() - l.close.right() - PAD).abs() < 0.01);
            assert!((l.header_y - l.panel.top() - PAD - TITLE_LINE / 2.0).abs() < 0.01);
            // …and the warning line has air under it rather than resting on
            // the button it is warning about.
            assert!(l.save.top() - l.warn.y > 20.0, "the warning is crowding the button");
        }
        // A five-format list still divides its own strip.
        let mut audio = SaveAs::clip(Media::Audio, Container::Audio(AudioOnly::Wav), true);
        let l = lay(area(), &mut audio);
        let format = l.format.as_ref().expect("a format row");
        assert_eq!(format.cells.len(), 5);
        for c in &format.cells {
            assert!(format.strip.contains(c.center()));
        }
    }

    /// The quality words come from position on the offered range, and the one
    /// absolute they cannot carry — "this is the default" — is a mark on the
    /// track and a word of its own when you are standing on it.
    #[test]
    fn the_slider_says_what_the_number_cannot() {
        let mut d = SaveAs::still(Format::Jpeg(JPEG_DEFAULT_QUALITY));
        let k = d.knob().expect("jpeg has a knob");
        assert_eq!(k.word(), "default", "the value it opened on is the default");
        assert!(k.label().starts_with("default · quality 90"));
        assert!((k.t - k.default_t).abs() < 0.001);

        // jpeg's scale is `min … high`: it cannot do better than the common
        // "high", and its worst really is dire.
        d.set_knob(0.0);
        assert_eq!(d.knob().expect("knob").word(), "min");
        d.set_knob(1.0);
        assert_eq!(d.knob().expect("knob").word(), "high");
        d.set_knob(0.5);
        assert_eq!(d.knob().expect("knob").word(), "low");

        // A clip's default is marked on its own container's scale, not the
        // other one's.
        let mut v = video();
        let k = v.knob().expect("mp4 has a knob");
        assert_eq!(k.word(), "default");
        v.set_row(1);
        assert_eq!(v.knob().expect("webm has a knob").word(), "default");
        // …and the mark moves with the scale, rather than staying put.
        let mp4_default = video().knob().expect("knob").default_t;
        assert!((v.knob().expect("knob").default_t - mp4_default).abs() > 0.01);

        assert_eq!(band(words(S_WIDE), 0.0), "very low");
        assert_eq!(band(words(S_WIDE), 1.0), "very high");
        assert_eq!(band(words(S_HIGH), 0.0), "low");
        assert_eq!(band(words(S_HIGH), 1.0), "max");
        assert_eq!(band(words(S_TO_HIGH), 0.0), "min");
        assert_eq!(band(words(S_TO_HIGH), 1.0), "high");
    }

    /// **The invariant the whole vocabulary rests on: every default reads
    /// "high", in every format that has a quality at all.**
    ///
    /// A crf or a bitrate means nothing across codecs, so the words are not a
    /// translation of the number — they are an absolute scale each codec is
    /// measured against. "high" is the same quality everywhere and is always
    /// what `s` would have written; a format whose scale *stops* at "high" is
    /// one that cannot do better, not one whose scale is short.
    #[test]
    fn every_format_defaults_to_high_on_one_shared_ladder() {
        // (a dialog opened on the format, and what to call it if it fails)
        let mut cases: Vec<(SaveAs, &str)> = vec![
            (SaveAs::still(Format::Jpeg(JPEG_DEFAULT_QUALITY)), "jpeg"),
            (
                SaveAs::still(Format::Avif {
                    crf: AVIF_DEFAULT_CRF,
                    speed: AVIF_DEFAULT_SPEED,
                }),
                "avif",
            ),
            (
                SaveAs::animation(AnimFormat::Avif {
                    crf: ANIM_AVIF_DEFAULT_CRF,
                    speed: ANIM_AVIF_DEFAULT_SPEED,
                }),
                "animated avif",
            ),
            (SaveAs::clip(Media::Video, Container::Mp4, false), "mp4"),
            (SaveAs::clip(Media::Video, Container::Webm, false), "webm"),
        ];
        for a in [AudioOnly::M4a, AudioOnly::Mp3, AudioOnly::Opus] {
            cases.push((
                SaveAs::clip(Media::Audio, Container::Audio(a), true),
                match a {
                    AudioOnly::M4a => "m4a",
                    AudioOnly::Mp3 => "mp3",
                    _ => "opus",
                },
            ));
        }
        for (d, name) in &cases {
            let k = d.knob().unwrap_or_else(|| panic!("{name} has no knob"));
            assert_eq!(
                band(k.words, k.default_t),
                "high",
                "{name}'s default must read \"high\" like everything else"
            );
            assert_eq!(k.word(), "default", "{name} opens on its own default");
            // Every scale is a contiguous slice of the one ladder, five wide.
            assert_eq!(k.words.len(), 5, "{name}");
            assert!(
                k.words.iter().all(|w| LADDER.contains(w)),
                "{name}'s words are not on the one ladder"
            );
        }
        // …and the slices differ, which is the point: a codec that can reach
        // past "high" says so, and one that cannot says that too.
        let jpeg = cases[0].0.knob().expect("jpeg").words;
        let webm = cases[4].0.knob().expect("webm").words;
        assert_eq!(band(jpeg, 1.0), "high", "jpeg cannot do better than high");
        assert_eq!(band(webm, 1.0), "max", "VP9 can");
        assert_ne!(jpeg, webm);
    }

    /// A PDF's card, which §6 M9 grew two tabs: the document as a document,
    /// and its pages as pictures. Every row that comes and goes is asserted
    /// present on the tab it belongs to and absent on the other.
    #[test]
    fn a_pdf_has_a_document_tab_and_a_pictures_tab() {
        let mut d = SaveAs::document(3, 1, true);
        assert!(d.media.has_tabs());
        assert_eq!(d.media.primary_tab(), "PDF");
        assert_eq!(d.media.image_tab(), "Images");

        // ── The document tab ────────────────────────────────────────────────
        assert_eq!(d.kinds(), DOC_KINDS);
        assert_eq!(d.ext(), "pdf");
        assert_eq!(d.what(), What::Document { flatten: false });
        assert!(d.knob().is_none(), "a PDF save re-encodes nothing");
        // **No format row.** "pdf" was the only thing on it, and a picker with
        // one position is a label that has been dressed as a question.
        assert!(!d.has_format_choice());
        assert_eq!(
            d.stops(),
            vec![Stop::Tabs, Stop::Flatten, Stop::Name, Stop::Save]
        );
        // …so the card opens on a row it has, and the walk still reaches every
        // one of them and comes back.
        assert_eq!(d.focus, Stop::Tabs);
        for expected in [Stop::Flatten, Stop::Name, Stop::Save, Stop::Tabs] {
            d.step_focus(1);
            assert_eq!(d.focus, expected);
        }
        d.flatten = true;
        assert_eq!(d.what(), What::Document { flatten: true });
        assert!(d.format_note().is_none(), "no format row, no note beside it");
        // No form, no row: an absent control is a clearer statement than a
        // disabled one.
        let plain = SaveAs::document(3, 0, false);
        assert!(!plain.stops().contains(&Stop::Flatten));

        // ── The pictures tab ────────────────────────────────────────────────
        d.set_tab(Tab::Image);
        assert_eq!(d.kinds(), STILL_KINDS);
        assert_eq!(d.ext(), "png");
        assert_eq!(
            d.stops(),
            vec![
                Stop::Tabs,
                Stop::Pages,
                Stop::Format,
                Stop::Resolution,
                Stop::Name,
                Stop::Save
            ],
            "png has no quality row"
        );
        // Every page by default on a multi-page document, and the resolution
        // opens on 300.
        assert_eq!(
            d.what(),
            What::Pages {
                format: Format::Png,
                all: true,
                dpi: 300
            }
        );
        assert_eq!(d.page_span(), 3);
        assert!(d.format_note().is_some_and(|n| n.contains("3 files")));
        let knob = d.resolution_knob().expect("a resolution row");
        assert_eq!(knob.word(), "default");
        assert_eq!(knob.value, "300 dpi");
        assert_eq!(knob.words, &DPI_WORDS);

        // The ladder walks in whole rungs and stops at both ends.
        d.focus = Stop::Resolution;
        d.step_value(1);
        assert_eq!(d.dpi(), 600);
        d.step_value(1);
        assert_eq!(d.dpi(), 600, "the ladder has four rungs");
        d.step_value(-3);
        assert_eq!(d.dpi(), 72);
        d.step_value(-1);
        assert_eq!(d.dpi(), 72);
        // …and a pointer dropped anywhere on the track snaps to a rung.
        d.set_dpi_t(0.6);
        assert_eq!(d.dpi(), 300);
        d.set_dpi_t(1.0);
        assert_eq!(d.dpi(), 600);
        d.set_dpi_t(0.0);
        assert_eq!(d.dpi(), 72);

        // The page pair, and the quality row that arrives with jpeg.
        d.focus = Stop::Pages;
        d.step_value(1);
        assert_eq!(d.page_span(), 1);
        assert!(matches!(d.what(), What::Pages { all: false, .. }));
        d.set_row(1);
        assert_eq!(d.ext(), "jpg");
        assert!(d.stops().contains(&Stop::Quality), "jpeg has a quality row");

        // A single-page document is never asked which pages, because "all of
        // the one page there is" is not a question.
        let mut one = SaveAs::document(1, 0, false);
        one.set_tab(Tab::Image);
        assert!(!one.stops().contains(&Stop::Pages));
        assert_eq!(one.page_span(), 1);

        // `0` puts every one of them back.
        d.reset();
        assert_eq!(d.tab, Tab::Primary);
        assert!(!d.flatten && d.pages_all && d.dpi() == 300);

        // Every control on both tabs is hit at its own centre, and the card
        // fits inside the real window.
        let mut d = SaveAs::document(3, 1, true);
        for tab in [Tab::Primary, Tab::Image] {
            d.set_tab(tab);
            let now = ready(&mut d);
            let l = layout(area(), &d, now);
            assert!(l.panel.width() <= 875.0, "{tab:?}: the card is too wide");
            assert_eq!(hit2(area(), &mut d, l.close.center()), Some(Target::Close));
            assert_eq!(hit2(area(), &mut d, l.save.center()), Some(Target::Save));
            assert_eq!(hit2(area(), &mut d, l.name.center()), Some(Target::Name));
            let now = ready(&mut d);
            let l = layout(area(), &d, now);
            match tab {
                Tab::Primary => {
                    let seg = l.flatten.as_ref().expect("a flatten row");
                    assert_eq!(
                        hit2(area(), &mut d, seg.cells[1].center()),
                        Some(Target::Flatten(true))
                    );
                    assert!(l.pages.is_none() && l.resolution.is_none());
                }
                Tab::Image => {
                    let seg = l.pages.as_ref().expect("a pages row");
                    assert_eq!(
                        hit2(area(), &mut d, seg.cells[0].center()),
                        Some(Target::Pages(true))
                    );
                    let track = l.resolution.expect("a resolution row");
                    assert!(matches!(
                        hit2(area(), &mut d, track.center()),
                        Some(Target::Resolution(_))
                    ));
                    assert!(l.flatten.is_none());
                }
            }
        }
    }

    /// The lossless pair have nothing to trade, so they get no row at all.
    #[test]
    fn lossless_audio_has_no_quality_to_pick() {
        for a in [AudioOnly::Flac, AudioOnly::Wav] {
            let d = SaveAs::clip(Media::Audio, Container::Audio(a), true);
            assert!(d.knob().is_none(), "{a:?}");
            assert!(!d.stops().contains(&Stop::Quality), "{a:?}");
        }
    }

    /// Each audio codec keeps its own number — 192 kbps of AAC and LAME's V2
    /// are the same sound with nothing in common numerically.
    #[test]
    fn each_audio_codec_keeps_its_own_dial() {
        let mut d = SaveAs::clip(Media::Audio, Container::Audio(AudioOnly::M4a), true);
        assert_eq!(d.knob().expect("aac").value, "192 kbps");
        d.focus = Stop::Quality;
        d.step_value(1);
        let tuned = d.audio_q[0];
        assert!(tuned > 192, "right is more");

        d.set_row(1); // mp3, whose dial runs the other way
        assert_eq!(d.knob().expect("mp3").value, "V2");
        d.focus = Stop::Quality;
        d.step_value(1);
        assert!(d.audio_q[1] < 2, "a better V is a lower number");
        d.set_knob(1.0);
        assert_eq!(d.audio_q[1], 0, "all the way right is V0");
        d.set_knob(0.0);
        assert_eq!(d.audio_q[1], 6);

        d.set_row(0);
        assert_eq!(d.audio_q[0], tuned, "AAC kept its own");
        d.set_row(2); // opus
        assert_eq!(d.knob().expect("opus").value, "128 kbps");
        d.set_knob(1.0);
        assert_eq!(d.audio_q[2], 192);
    }

    /// `0` puts every setting back to what the dialog opened with — which is
    /// what `s` would have done.
    #[test]
    fn zero_resets_to_the_settings_the_dialog_opened_with() {
        let mut d = SaveAs::clip(Media::Video, Container::Webm, true);
        let opened = d.row();
        d.set_tab(Tab::Image);
        d.set_row(2);
        d.mute = true;
        d.set_knob(0.0);
        d.name = "something-else.avif".into();
        d.name_edited = true;
        d.focus = Stop::Name;

        d.reset();
        assert_eq!(d.tab, Tab::Primary);
        assert_eq!(d.row(), opened, "back to the container the file already is");
        assert!(!d.mute);
        assert_eq!(d.current_video_crf(), Container::Webm.default_crf());
        assert!(!d.name_edited, "the name is the dialog's again");
        assert_eq!(d.focus, Stop::Format);
        // Opened on the image tab? Then that is what `0` goes back to.
        let mut d = video().on_image_tab();
        d.set_tab(Tab::Primary);
        d.reset();
        assert_eq!(d.tab, Tab::Image);
    }

    /// Retargeting mid-flight starts a fresh ease from where the value has
    /// actually reached — which is the whole answer to "what happens when you
    /// flick between formats faster than the animation".
    #[test]
    fn a_tween_never_jumps_when_it_is_retargeted() {
        let t0 = Instant::now();
        let mut tw = Tween::at(0.0);
        tw.set(100.0, t0);
        assert_eq!(tw.value(t0), 0.0);
        let mid = t0 + ANIM / 2;
        let half = tw.value(mid);
        assert!(half > 0.0 && half < 100.0, "{half}");
        // Turn it round halfway: it leaves from `half`, not from 0 or 100.
        tw.set(0.0, mid);
        assert!((tw.value(mid) - half).abs() < 0.01, "the value jumped");
        assert!(tw.value(mid + ANIM) == 0.0);
        assert!(tw.settled(mid + ANIM));
        assert!(!tw.settled(mid + ANIM / 4));
        // Setting the target it already has changes nothing at all.
        let before = tw.value(mid + ANIM);
        tw.set(0.0, mid + ANIM);
        assert_eq!(tw.value(mid + ANIM), before);
    }

    /// The card grows and shrinks by *animating*, and a row that is only
    /// half-open is not a click target — a control you can press before you
    /// can read it catches the press meant for the one that used to be there.
    #[test]
    fn a_row_that_is_still_opening_is_not_a_target() {
        let mut d = SaveAs::still(Format::Png);
        d.settle_anim();
        let short = layout(area(), &d, Instant::now()).panel.height();

        // Pick jpeg: the quality row is logically there at once…
        d.set_row(1);
        let t0 = Instant::now();
        d.tick_anim(t0);
        assert!(d.animating(t0));
        assert!(d.stops().contains(&Stop::Quality));
        let opening = layout(area(), &d, t0);
        assert!(
            opening.panel.height() < short + 1.0,
            "the card must not jump to its new height"
        );
        // …but it cannot be clicked until it has arrived.
        let track = opening.quality;
        assert!(track.is_none() || hit(area(), &d, track.expect("track").center(), t0).is_none());

        let done = t0 + ANIM;
        let open = layout(area(), &d, done);
        assert!(open.panel.height() > short, "and then the card is taller");
        assert!(matches!(
            hit(area(), &d, open.quality.expect("track").center(), done),
            Some(Target::Quality(_))
        ));
    }

    #[test]
    fn names_split_at_their_last_dot() {
        assert_eq!(split_name("photo.jpg"), ("photo", ".jpg"));
        assert_eq!(split_name("shot-v2.tar.gz"), ("shot-v2.tar", ".gz"));
        assert_eq!(split_name("README"), ("README", ""));
        assert_eq!(split_name(".bashrc"), (".bashrc", ""));
    }
}
