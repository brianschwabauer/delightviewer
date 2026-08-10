//! The edit-mode chrome (§6 M4): the toolbar strip.
//!
//! Same surface as every other overlay (`ui/mod.rs`) — a near-opaque plate
//! with a hairline edge, painted over the picture rather than reserving a
//! column of an 875×600 window for itself. It sits at the **top**, where the
//! toast is not, and it is the one overlay that does not fade: which tool is
//! in your hand is a fact about the app, not an event that just happened.
//!
//! **A picture on the button, its name and key in a tooltip.** Every slot wore
//! its shortcut letter next to its icon, which taught the keyboard at the cost
//! of a strip of thirty small grey glyphs — legible one at a time and clutter
//! all together. The letter moved into a tooltip that appears the instant the
//! pointer lands on a button and fades with it, so the strip is pictures and
//! the answer is still one hover away. The icons are painted, not typed: egui's
//! default font has no tool glyphs, so [`icon`] draws each one out of lines and
//! shapes.
//!
//! **Every icon is drawn to the same *optical* size.** A filled 3×3 mosaic and
//! a hairline circle in identical 16 px boxes do not look identical — the solid
//! one reads bigger and the round one smaller. Each icon names its own weight
//! to [`Nib::new`], which corrects for it, so the row reads as one set rather
//! than as nine drawings that happen to be nearby.
//!
//! **Groups, not a row.** The strip reads left to right as *what mode am I in*
//! → *what am I drawing with* → *what do I do with it*, and a hairline divider
//! stands between each pair. Nine buttons in an undifferentiated line is a
//! toolbar you have to read every time; five groups of two or three is one you
//! learn the shape of.
//!
//! **Two buttons carry a whole panel each.** The **shape** slot is every tool
//! that draws by dragging a rectangle out of a corner — arrow, box, ellipse,
//! highlighter, pen, text, pixelate — Photoshop-style: it wears whichever was
//! last used, a click picks that one up again, and pressing and holding, or
//! clicking the caret, opens the list. The **stroke** button beside it is the
//! colour, the width and (on a clip) how long a mark lasts, drawn as a sample
//! of the line it would make; the three of them were three controls spread
//! across a third of the strip to say what one stroke of ink says at a glance.
//! The two stand together, because "what shape" and "in what ink" are the two
//! halves of one question and they are what the hand is on all day.
//!
//! A slot with a list behind it is drawn as a **split button** — see
//! [`split_slot`], which is where the question of how a control says "I am two
//! targets" in the *middle* of a toolbar is answered.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};

use dlv_doc::edit::{StrokeSize, PALETTE};
use dlv_doc::Orientation;

use crate::edit::{EditState, Media, Tool};

use super::hover::{pressed_rect, Hovers};
use super::{card, key_font, mix, text_width, text_width_in, ACCENT, MARGIN, TEXT, TEXT_DIM};

const HEIGHT: f32 = 42.0;
/// The strip's own inner padding, and the inset the close button sits at.
const PAD: f32 = 8.0;
/// A tool button: an icon and its key side by side, with room between them.
const SLOT_W: f32 = 30.0;
const SLOT_H: f32 = 30.0;
const ICON: f32 = 16.0;
const SWATCH: f32 = 18.0;
const CARET_W: f32 = 8.0;
/// The stroke button's picture: a sample of the line it would draw, in the
/// colour and at the width that are in hand. One control, one glance — a
/// swatch said the colour, three dots said the width and a number said the
/// duration, and between them they spent a third of the strip restating what
/// a single stroke of ink shows.
const SAMPLE_W: f32 = 20.0;
/// The annotation-duration control (video only): the number of seconds, and
/// nothing else.
///
/// It was a track with a knob, which cost a third again of the strip's width to
/// say one small integer. A **scrubbable number** — drag it sideways to change
/// it, click it to type one — is the same control in the space of its own
/// value, and it is what every motion tool (After Effects, Blender, Figma) puts
/// a number in. The tradeoff it makes is that the range is no longer *visible*:
/// a track shows you that 5 is near the bottom of what is on offer and this
/// does not. On a control whose whole job is "five seconds, or some other small
/// number of seconds", that was never the question being asked.
const DURATION_PAD: f32 = 7.0;
const DURATION_FONT: f32 = 11.5;
/// The widest label the control ever wears, so the strip does not shift under
/// the pointer as the number changes width.
const DURATION_WIDEST: &str = "30 s";
/// What the duration row calls itself, now that it is a row of a menu rather
/// than a bare number on a toolbar with only a tooltip to explain it.
const DURATION_LABEL: &str = "duration";
/// How far the pointer travels for one second of duration. Six pixels puts the
/// whole 1–30 s range inside 174 px of drag — a comfortable flick — while
/// keeping a single second reachable without a steady hand.
pub const DURATION_PX_PER_SECOND: f32 = 6.0;
/// How far a press has to travel before it is a scrub and not a click that
/// wobbled. The same idea, and nearly the same number, as `annotate`'s
/// `MOVE_THRESHOLD`.
pub const DURATION_SCRUB_THRESHOLD: f32 = 3.0;
/// The save control is a **split button**: a save half and a menu half, two
/// separate targets rather than one slot with a caret parked in the corner of
/// it. `CARET_SLOT_W` is the menu half — narrower than a full button, because
/// it is attached to the save rather than standing beside it — and `SPLIT_GAP`
/// is the hairline between them.
///
/// They used to share one plate and one hover, so there was no way to tell
/// from the screen which of the two a click would land on: the whole thing lit
/// up either way, and the only feedback that you had hit the wrong half was
/// the wrong thing happening. Two plates, two hovers, and the rounding on the
/// outside corners alone — so the pair still reads as one control that has
/// been divided, not as two buttons that happen to be adjacent.
const CARET_SLOT_W: f32 = 18.0;
const SPLIT_GAP: f32 = 2.0;
const SAVE_W: f32 = SLOT_W + SPLIT_GAP + CARET_SLOT_W;
/// A tool slot that is really two: the tool, and the caret that opens its list.
/// The shape slot and the signature slot are both this shape now — same
/// geometry as the save button, so there is one split-button in the app rather
/// than a split one and a caret-in-the-corner one.
const MENU_SLOT_W: f32 = SAVE_W;
/// **How a mid-toolbar split button says so.** The save control wears a muted
/// plate at rest, which works because it sits alone at the end of the strip
/// and is the one control anybody hunts for. The same fill in the *middle* of
/// a row would read as one lit button among dark ones — as state, not as
/// structure — so a tool slot says it two quieter ways instead: a **hairline
/// seam** in the gap between the halves, always there, and a faint plate under
/// **both** halves the moment the pointer comes near either of them. The
/// approach reveals the seam is a division; the stronger plate on the half you
/// are actually over says which side a click would land on.
///
/// Inset far enough that the seam is plainly **shorter** than a group divider
/// (`GROUP_GAP`'s hairline, inset 11 from a 42 px strip): the two marks are
/// both vertical rules a few pixels wide, and a seam that stood as tall as a
/// divider would read as "the caret belongs to the next group".
const SEAM_INSET: f32 = 9.0;
/// The corner rounding every plate on the strip wears.
const PLATE_ROUND: u8 = 6;
/// Between buttons in the same group, and between groups either side of a
/// divider.
const GAP: f32 = 4.0;
const GROUP_GAP: f32 = 9.0;
/// The stroke dropdown's colour grid: three columns of three, under its button.
/// Each cell is a swatch with the number key that reaches it printed *under*
/// it — over it, the digit would be invisible on white and on yellow.
const MENU_COLS: usize = 3;
const MENU_CELL: f32 = 26.0;
const MENU_CELL_H: f32 = 34.0;
const MENU_PAD: f32 = 6.0;
/// The stroke dropdown's other sections: the three widths, and — on a clip —
/// how long a mark lasts. Two hairlines divide the plate into *colour*,
/// *width* and *time*, which is the whole of what a stroke is; they are one
/// dropdown rather than three because nobody sets a width without having just
/// looked at the colour it will be.
const SECTION_H: f32 = 30.0;
const SECTION_GAP: f32 = 7.0;
/// A list-shaped dropdown (the shape picker, the save menu): icon, name, and
/// the key that reaches it.
const ROW_H: f32 = 26.0;
const ROW_PAD: f32 = 8.0;
const ROW_ICON: f32 = 14.0;
const ROW_FONT: f32 = 11.5;
/// Between a row's name and the shortcut on its right.
const ROW_KEY_GAP: f32 = 22.0;
/// The signature dropdown's rows: taller than a menu row, because each one
/// carries a small picture of the signature rather than an icon of a tool.
const SIG_ROW_H: f32 = 30.0;
const SIG_PREVIEW_W: f32 = 62.0;
/// The remove button at the right of an adopted signature's row, and the room
/// the row keeps clear for it — a small `×`, the app's own way out of a thing,
/// sized like a menu icon and given a pad's worth of air on either side so a
/// long name never runs into it.
const SIG_REMOVE: f32 = 13.0;
const SIG_REMOVE_W: f32 = SIG_REMOVE + ROW_PAD * 2.0;
/// The last row of the signature list, always — the way to make another one,
/// and on a first run the only row there is.
pub const ADOPT_ROW: &str = "Adopt a new signature…";

/// The hover tooltip: what the strip stopped printing on every button.
const TIP_FONT: f32 = 11.0;
const TIP_KEY_FONT: f32 = 10.0;
const TIP_PAD: f32 = 7.0;
const TIP_H: f32 = 22.0;
/// Between a tooltip's name and the key after it.
const TIP_GAP: f32 = 8.0;

/// The keys a document has that are not *tools* — they do something once
/// rather than arming the pointer, except for the grade, which is a mode like
/// any other and lives with the tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    SetIn,
    SetOut,
    Cut,
    Grade,
}

/// A row of the **crop slot's** dropdown (§6 M15): the four rotations and the
/// two flips.
///
/// **The one dropdown on the strip that is not a list of the slot's own
/// alternatives.** The shape list is seven tools any of which the slot could
/// wear and the save list is eight commands the button could have run; this is
/// six things you do *to the picture the crop is about*, none of which the
/// button in front of them would ever do. The crop is not among them — it is
/// the button, and clicking the button is how you get it, the same as every
/// other tool on the strip. What the caret adds is *which way up*, which shares
/// the slot because it is the same question asked of the same rectangle:
/// rotating is the thing everybody reaches for while cropping a photograph held
/// sideways, and it had no home on a strip whose every other button arms a drag.
///
/// The rotations are **absolute** and the flips are **toggles**, which is what
/// each of the two is in the group they compose in: "Rotate 180°" is a state
/// the picture can be in and the list lights the one it is in, and there is no
/// such thing as being "in" a flip you can only be on one side of. Since the
/// crop left the list, the accent in it never means anything but the turn the
/// picture is at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CropItem {
    /// Clockwise degrees, one of 0/90/180/270. Zero is "put it back upright",
    /// which is why it is a row and not an omission.
    Rotate(u32),
    FlipV,
    FlipH,
}

impl CropItem {
    /// The list, in the order the dropdown shows it: the four turns in the
    /// order a dial goes round, then the two mirrors.
    pub const ALL: &'static [CropItem] = &[
        CropItem::Rotate(0),
        CropItem::Rotate(90),
        CropItem::Rotate(180),
        CropItem::Rotate(270),
        CropItem::FlipV,
        CropItem::FlipH,
    ];

    pub fn label(self) -> String {
        match self {
            CropItem::Rotate(deg) => format!("Rotate {deg}°"),
            CropItem::FlipV => "Flip vertical".to_string(),
            CropItem::FlipH => "Flip horizontal".to_string(),
        }
    }

    /// Is this row the state the picture is already in? Only the rotations can
    /// be — see the type's own docs on why a flip cannot. So this is also the
    /// whole of what an accent in the list means.
    pub fn active(self, orient: Orientation) -> bool {
        matches!(self, CropItem::Rotate(deg) if deg == orient.rotation_degrees())
    }

    /// The key that **reaches** this row from where the picture is now.
    ///
    /// Dynamic, and that is the point: `r` is a quarter turn from wherever you
    /// are, so printing it against "Rotate 90°" would be a lie the moment the
    /// picture was already at 90°. The row that `r` lands on wears `r`, the row
    /// `R` lands on wears `R`, and the one two presses away says so. On an
    /// upright picture — which is nearly always — that comes out as exactly the
    /// labels anybody would have written by hand.
    pub fn key(self, orient: Orientation) -> &'static str {
        let from = orient.rotation_degrees();
        match self {
            CropItem::FlipH => "H",
            CropItem::FlipV => "V",
            CropItem::Rotate(deg) => match (deg + 360 - from) % 360 {
                90 => "r",
                180 => "r r",
                270 => "R",
                // The row the picture is already on: nothing gets you there.
                _ => "",
            },
        }
    }

    /// The transform this row asks for, given where the picture is now — the
    /// *delta*, because that is what `EditDoc::reorient` composes.
    ///
    /// An absolute rotation becomes a relative one here and nowhere else: the
    /// difference between where the picture is and where the row says it should
    /// be, with the mirror left exactly as it was. A flip is already relative.
    pub fn delta(self, orient: Orientation) -> Option<Orientation> {
        let want = match self {
            CropItem::FlipH => return Some(Orientation::FlipH),
            CropItem::FlipV => return Some(Orientation::FlipV),
            CropItem::Rotate(deg) => Orientation::from_parts(orient.mirrored(), deg),
        };
        match orient.inverse().then(want) {
            Orientation::Normal => None,
            delta => Some(delta),
        }
    }
}

/// A row of the save menu. Every one of these is a command the keyboard already
/// has; the menu is where you find out that, and what its key is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SaveItem {
    Save,
    Overwrite,
    /// The frame on screen, as a picture — the one save whose output is a
    /// different *kind* of file from its input.
    Frame,
    /// The frame on screen, with the settings showing.
    FrameAs,
    SaveAs,
    Discard,
    CopyImage,
    Trash,
}

impl SaveItem {
    pub fn label(self) -> &'static str {
        match self {
            SaveItem::Save => "Save a new version",
            SaveItem::Overwrite => "Overwrite in place",
            SaveItem::Frame => "Save this frame as a still",
            SaveItem::FrameAs => "Save this frame as…",
            SaveItem::SaveAs => "Save as…",
            SaveItem::Discard => "Discard changes",
            SaveItem::CopyImage => "Copy image",
            SaveItem::Trash => "Move to trash",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            SaveItem::Save => "s",
            SaveItem::Overwrite => "Ctrl+s",
            SaveItem::Frame => "Alt+s",
            SaveItem::FrameAs => "Alt+S",
            SaveItem::SaveAs => "S",
            SaveItem::Discard => "0",
            SaveItem::CopyImage => "y",
            SaveItem::Trash => "d",
        }
    }

    /// The menu, for this kind of document. A clip has no picture to put on the
    /// clipboard, so it does not offer to.
    pub fn all_for(media: Media) -> &'static [SaveItem] {
        match media {
            // A photograph's "this frame" is the file itself, which `Save`
            // already is — offering both would be one row saying the other
            // one twice.
            Media::Still => &[
                SaveItem::Save,
                SaveItem::SaveAs,
                SaveItem::Overwrite,
                SaveItem::Discard,
                SaveItem::CopyImage,
                SaveItem::Trash,
            ],
            Media::Animated => &[
                SaveItem::Save,
                SaveItem::SaveAs,
                SaveItem::Overwrite,
                SaveItem::Frame,
                SaveItem::FrameAs,
                SaveItem::Discard,
                SaveItem::CopyImage,
                SaveItem::Trash,
            ],
            Media::Video => &[
                SaveItem::Save,
                SaveItem::SaveAs,
                SaveItem::Overwrite,
                SaveItem::Frame,
                SaveItem::FrameAs,
                SaveItem::Discard,
                SaveItem::Trash,
            ],
            // A page is not a picture on the clipboard, and "this frame" of a
            // document is a page — which is §6 M9's image tab, not this
            // milestone's. A drawing is the same shape of answer: it saves as
            // itself, and its picture lives on the Save-as image tab (§6 M12).
            Media::Document | Media::Drawing => &[
                SaveItem::Save,
                SaveItem::SaveAs,
                SaveItem::Overwrite,
                SaveItem::Discard,
                SaveItem::Trash,
            ],
            // A model's save *is* a picture of the view, so `Save` already
            // means "this frame" — the same reason a photograph has no
            // separate frame row. No overwrite either: the file is a mesh and
            // the save is a png, so there is nothing for one to replace.
            Media::Model => &[
                SaveItem::Save,
                SaveItem::SaveAs,
                SaveItem::Discard,
                SaveItem::Trash,
            ],
            // No picture in a sound file to take a frame out of.
            Media::Audio => &[
                SaveItem::Save,
                SaveItem::SaveAs,
                SaveItem::Overwrite,
                SaveItem::Discard,
                SaveItem::Trash,
            ],
        }
    }
}

/// A row of the signature dropdown (§6 M9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignatureRow {
    /// One adopted signature, by its index in the session's list.
    Pick(usize),
    /// The `×` at the right of that same row: forget this signature, and take
    /// its file with it. A list you can only ever add to is a list that fills
    /// up with a name you spelled wrong once.
    Remove(usize),
    /// The last row, always: the way to make another one.
    Adopt,
}

/// What a click on the strip meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hit {
    Tool(Tool),
    /// The shape slot's caret — open or close the shape list.
    ShapeMenu,
    /// A row of that list.
    Shape(Tool),
    /// The **crop** slot's caret — open or close the rotate-and-flip list.
    CropMenu,
    /// A row of *that* list (§6 M15).
    Crop(CropItem),
    /// The signature slot's caret — open or close the list of adopted
    /// signatures.
    SignatureMenu,
    /// A row of *that* list.
    Signature(SignatureRow),
    /// One of the one-shot keys — in/out, cut — or the grade mode.
    Action(Action),
    /// The close button at the head of the strip — the way back to preview
    /// mode with the pointer.
    Chip,
    /// Pick a colour, by palette index — a swatch in the stroke dropdown.
    Color(usize),
    /// The combined stroke button: open or close the dropdown that holds the
    /// colour, the width and (on a clip) the duration.
    Stroke,
    /// The stroke dropdown's own plate, between its cells. A press here does
    /// **nothing** — it is swallowed so a click that misses a swatch by two
    /// pixels does not shut the menu out from under the pointer, which matters
    /// more now that the plate is three sections tall and holds a text field.
    StrokeDead,
    Size(StrokeSize),
    /// The slider that says how long the **next** annotation lasts. Only a clip
    /// has one; nothing else on the strip has a value you can drag.
    Duration,
    /// The save button itself — a plain save.
    Save,
    /// Its caret.
    SaveMenu,
    /// A row of the save menu.
    SaveAction(SaveItem),
    /// A row of the **export dialog**, by index.
    ///
    /// Not on the strip at all — but `Hit` is the id space `ui::hover` keys
    /// its fades on, and one tracker for all the chrome is what guarantees
    /// only one control can be warm at a time. The dialog borrows a variant
    /// rather than standing up a second `Hovers` that could disagree with this
    /// one about where the pointer is.
    ExportRow(usize),
    /// The **page number** in the corner (`ui::pagejump`), which is not on the
    /// strip either and borrows a variant for exactly the reason the dialog's
    /// rows do: one hover tracker for all the chrome is what keeps two
    /// controls from being warm at once.
    Page,
}

/// The strip's geometry, computed once and used by both the painter and the
/// hit test so a click can never land somewhere the eye does not see.
pub struct Layout {
    pub rect: Rect,
    pub chip: Rect,
    /// Every tool slot, in order. The shape slot carries whatever shape is in
    /// hand, which is why this is a `Vec` and not a static list. A slot with a
    /// list behind it holds only its **icon half** here; the caret half is its
    /// own rect on `shape`/`signature`.
    pub tools: Vec<(Tool, Rect)>,
    /// Which of `tools` is the shape slot, and the caret half beside it.
    pub shape: Option<(usize, Rect)>,
    pub shape_menu: Vec<(Tool, Rect)>,
    pub shape_menu_rect: Option<Rect>,
    /// Which of `tools` is the crop slot, and the caret half beside it. `None`
    /// on a document with no rotation to offer, where the crop is a plain
    /// button with no list behind it.
    pub crop: Option<(usize, Rect)>,
    pub crop_menu: Vec<(CropItem, Rect)>,
    pub crop_menu_rect: Option<Rect>,
    /// Which of `tools` is the signature slot, and the caret half beside it.
    pub signature: Option<(usize, Rect)>,
    pub signature_menu: Vec<(SignatureRow, Rect)>,
    pub signature_menu_rect: Option<Rect>,
    /// The combined stroke button — a sample of the line in hand, and the
    /// dropdown's button.
    pub stroke: Option<Rect>,
    /// The dropdown's swatches, empty unless it is open.
    pub swatches: Vec<(usize, Rect)>,
    /// The dropdown's own plate, for hit-testing "did the click land on the
    /// menu at all".
    pub stroke_menu_rect: Option<Rect>,
    /// The three widths, in the dropdown — so also empty unless it is open.
    pub sizes: Vec<(StrokeSize, Rect)>,
    /// The scrubbable duration number, in the dropdown, on a clip. Its *value*
    /// box, not the row: that is what the number is drawn in, what a scrub
    /// starts on, and where the text field lands when it is clicked.
    pub duration: Option<Rect>,
    /// The row that number sits in, for the label beside it.
    pub duration_row: Option<Rect>,
    /// The grade mode and the one-shot trim keys, as buttons.
    pub actions: Vec<(Action, Rect)>,
    /// The save half of the split button, and the menu half beside it.
    pub save: Option<(Rect, Rect)>,
    pub save_menu: Vec<(SaveItem, Rect)>,
    pub save_menu_rect: Option<Rect>,
    /// Where the group dividers are drawn — x positions inside the plate.
    pub dividers: Vec<f32>,
}

/// The stroke button's width: the sample, a gap, and the caret — laid out as
/// three things in a row rather than a caret parked on top of the sample.
const STROKE_W: f32 = PAD + SAMPLE_W + 5.0 + CARET_W + PAD;

/// The grade, which is a mode, and travels with the tools rather than with the
/// trim keys (`Action::Grade` is only an `Action` because it was one first).
fn mode_actions(media: Media) -> &'static [Action] {
    match media {
        // No picture to grade — an audio edit is its in and out and nothing
        // else — and nothing anybody wants graded on a page of type. The
        // button is *absent* rather than greyed: a control that cannot do
        // anything here is a control this document does not have.
        _ if !media.has_grade() => &[],
        _ => &[Action::Grade],
    }
}

/// The one-shot keys a duration has, as their own group.
fn clip_actions(media: Media) -> &'static [Action] {
    match media {
        Media::Video | Media::Audio => &[Action::SetIn, Action::SetOut, Action::Cut],
        Media::Still | Media::Animated | Media::Document | Media::Model | Media::Drawing => &[],
    }
}

/// The duration a scrub that started at `from_us` and has travelled `dx`
/// screen points reaches — snapped to whole seconds and held to the range.
///
/// Snapped, because a duration nobody can hit twice is a duration you cannot
/// compare two annotations by, and a third of a second is not a distinction
/// anybody makes about how long an arrow stays up.
pub fn duration_scrubbed(from_us: i64, dx: f32) -> i64 {
    let secs = (from_us as f64 / 1e6).round() + (dx / DURATION_PX_PER_SECOND).round() as f64;
    clamp_duration((secs * 1e6) as i64)
}

/// Hold a duration to the range the control offers.
pub fn clamp_duration(us: i64) -> i64 {
    us.clamp(
        dlv_doc::edit::ANNOT_DURATION_MIN_US,
        dlv_doc::edit::ANNOT_DURATION_MAX_US,
    )
}

/// What a typed duration means, in microseconds — `None` when it means
/// nothing, which is the signal to put the old value back.
///
/// Deliberately forgiving about the unit and the spacing (`12`, `12s`, `12 S`)
/// and deliberately unforgiving about everything else: a field that guesses at
/// `1x2` is a field that sets a duration you did not ask for. A number outside
/// the range is *clamped* rather than rejected — typing 60 plainly means "as
/// long as it goes", which is not the same mistake as typing a word.
pub fn parse_duration(text: &str) -> Option<i64> {
    let t = text.trim().trim_end_matches(['s', 'S']).trim();
    if t.is_empty() {
        return None;
    }
    let secs: f64 = t.parse().ok()?;
    if !secs.is_finite() {
        return None;
    }
    Some(clamp_duration((secs.round() * 1e6) as i64))
}

/// The number the control prints: whole seconds, with the unit, because "5"
/// alone on a toolbar is a quantity of nothing.
pub fn duration_label(us: i64) -> String {
    format!("{} s", (us as f64 / 1e6).round() as i64)
}

/// The width of the widest row in a list-shaped dropdown.
fn rows_width(painter: &Painter, rows: &[(&str, &str)]) -> f32 {
    let mut w: f32 = 0.0;
    for (label, key) in rows {
        w = w.max(
            ROW_ICON
                + ROW_PAD
                + text_width(painter, label, ROW_FONT)
                + ROW_KEY_GAP
                + text_width_in(painter, key, key_font(ROW_FONT - 0.5)),
        );
    }
    w + ROW_PAD * 2.0
}

/// A dropdown plate hanging under `button`, holding `n` rows of `width`, and
/// nudged so it cannot run off either edge of `area`.
fn dropdown(area: Rect, button: Rect, strip: Rect, width: f32, n: usize) -> Rect {
    let height = ROW_H * n as f32 + MENU_PAD * 2.0;
    let mut left = button.center().x - width / 2.0;
    left = left.clamp(
        area.left() + MARGIN,
        (area.right() - MARGIN - width).max(area.left() + MARGIN),
    );
    Rect::from_min_size(
        egui::pos2(left, strip.bottom() + 6.0),
        Vec2::new(width, height),
    )
}

pub fn layout(area: Rect, state: &EditState, painter: &Painter) -> Layout {
    let tool_list = state.media.toolbar(state.shape);
    let modes = mode_actions(state.media);
    let clips = clip_actions(state.media);
    let annots = state.media.has_annotations();
    let shape_slot = state.media.shape_slot();
    let row_w = |n: usize, slot: f32| match n {
        0 => 0.0,
        n => n as f32 * slot + (n - 1) as f32 * GAP,
    };
    // Three slots have a list behind them now: the shape, the signature, and —
    // since §6 M15 — the crop, whose list is the rotate and the flips.
    let wears_caret = |i: usize, tool: Tool| {
        Some(i) == shape_slot
            || tool == Tool::Signature
            || (tool == Tool::Crop && state.media.has_orient())
    };
    let slot_w = |i: usize, tool: Tool| match wears_caret(i, tool) {
        true => MENU_SLOT_W,
        false => SLOT_W,
    };
    // **What am I drawing with, and what does it look like** — the shape slot
    // and the stroke button, side by side in the first group, because they are
    // the two halves of one answer and they are what the hand is on all day.
    // Everything else the document has (the signature, the crop, the grade)
    // stands behind a divider from them.
    let draws_w = match tool_list.is_empty() {
        true => 0.0,
        false => {
            let head: f32 = tool_list
                .iter()
                .take(2)
                .enumerate()
                .map(|(i, &t)| slot_w(i, t) + GAP)
                .sum();
            head + if annots { STROKE_W } else { -GAP }
        }
    };
    let rest_w = {
        let tools: f32 = tool_list
            .iter()
            .enumerate()
            .skip(2)
            .map(|(i, &t)| slot_w(i, t) + GAP)
            .sum();
        let w = tools + row_w(modes.len(), SLOT_W);
        match (tools > 0.0, modes.is_empty()) {
            // A trailing gap with nothing after it.
            (true, true) => w - GAP,
            _ => w,
        }
    };
    let clips_w = row_w(clips.len(), SLOT_W);
    let timed = state.media.is_timed();
    // Sized to the widest number it can ever wear, so the plate does not
    // change width as the value is scrubbed.
    let duration_w = text_width(painter, DURATION_WIDEST, DURATION_FONT) + DURATION_PAD * 2.0;
    let save_w = SAVE_W;
    let chip_w = SLOT_W;

    // Every group but the first is preceded by a divider, which costs a group
    // gap either side of it.
    let divider_cost = GROUP_GAP * 2.0 + 1.0;
    let groups = [draws_w, rest_w, clips_w, save_w];
    let total = PAD * 2.0
        + chip_w
        + groups
            .iter()
            .map(|w| if *w > 0.0 { w + divider_cost } else { 0.0 })
            .sum::<f32>();
    let rect = Rect::from_center_size(
        egui::pos2(area.center().x, area.top() + MARGIN + HEIGHT / 2.0),
        Vec2::new(total.min(area.width() - MARGIN * 2.0), HEIGHT),
    );

    let mut x = rect.left() + PAD;
    let chip = Rect::from_center_size(
        egui::pos2(x + chip_w / 2.0, rect.center().y),
        Vec2::new(chip_w, SLOT_H),
    );
    x += chip_w;

    let slot = |x: f32, w: f32| {
        Rect::from_center_size(
            egui::pos2(x + w / 2.0, rect.center().y),
            Vec2::new(w, SLOT_H),
        )
    };
    let mut dividers = Vec::with_capacity(4);
    let mut divider = |x: &mut f32| {
        *x += GROUP_GAP;
        dividers.push(*x);
        *x += 1.0 + GROUP_GAP;
    };

    // A tool slot with a list behind it is two rects: the icon half, and the
    // caret half attached to its right — the save button's geometry exactly.
    let mut tools = Vec::with_capacity(tool_list.len());
    let mut shape = None;
    let mut signature = None;
    let mut crop = None;
    let mut place_tool = |x: &mut f32, i: usize, tool: Tool, tools: &mut Vec<(Tool, Rect)>| {
        let r = slot(*x, SLOT_W);
        if wears_caret(i, tool) {
            let caret = slot(*x + SLOT_W + SPLIT_GAP, CARET_SLOT_W);
            match tool {
                Tool::Signature => signature = Some((i, caret)),
                Tool::Crop => crop = Some((i, caret)),
                _ => shape = Some((i, caret)),
            }
        }
        tools.push((tool, r));
        *x += slot_w(i, tool) + GAP;
    };

    // ── What am I drawing with: the shape slot and the stroke ───────────────
    let mut stroke = None;
    if draws_w > 0.0 {
        divider(&mut x);
        for (i, &tool) in tool_list.iter().take(2).enumerate() {
            place_tool(&mut x, i, tool, &mut tools);
        }
        match annots {
            true => {
                stroke = Some(slot(x, STROKE_W));
                x += STROKE_W;
            }
            false => x -= GAP,
        }
    }

    // ── Everything else this document has, and the grade ────────────────────
    let mut actions = Vec::with_capacity(modes.len() + clips.len());
    if rest_w > 0.0 {
        divider(&mut x);
        for (i, &tool) in tool_list.iter().enumerate().skip(2) {
            place_tool(&mut x, i, tool, &mut tools);
        }
        for &action in modes {
            actions.push((action, slot(x, SLOT_W)));
            x += SLOT_W + GAP;
        }
        x -= GAP;
    }

    // ── The trim keys, as their own group ───────────────────────────────────
    if clips_w > 0.0 {
        divider(&mut x);
        for &action in clips {
            actions.push((action, slot(x, SLOT_W)));
            x += SLOT_W + GAP;
        }
        x -= GAP;
    }

    // ── Save, at the far end and on its own ─────────────────────────────────
    divider(&mut x);
    let save_button = slot(x, SLOT_W);
    let save_caret = slot(x + SLOT_W + SPLIT_GAP, CARET_SLOT_W);
    let save = Some((save_button, save_caret));

    // ── The stroke dropdown: colour, then width, then time ──────────────────
    let mut swatches = Vec::new();
    let mut stroke_menu_rect = None;
    let mut sizes = Vec::new();
    let mut duration = None;
    let mut duration_row = None;
    if let (true, Some(button)) = (state.stroke_menu_open, stroke) {
        let grid_w = MENU_CELL * MENU_COLS as f32;
        let rows = PALETTE.len().div_ceil(MENU_COLS);
        // Wide enough for the colours, and for the duration row's label and
        // number when there is one — the grid then centres in whatever that
        // came to.
        let label_w = text_width(painter, DURATION_LABEL, ROW_FONT);
        let width = match timed {
            true => grid_w.max(label_w + ROW_KEY_GAP + duration_w) + MENU_PAD * 2.0,
            false => grid_w + MENU_PAD * 2.0,
        };
        let height = MENU_PAD * 2.0
            + MENU_CELL_H * rows as f32
            + SECTION_GAP * 2.0
            + 1.0
            + SECTION_H
            + if timed {
                SECTION_GAP * 2.0 + 1.0 + SECTION_H
            } else {
                0.0
            };
        let mut left = button.center().x - width / 2.0;
        left = left.clamp(
            area.left() + MARGIN,
            (area.right() - MARGIN - width).max(area.left() + MARGIN),
        );
        let plate = Rect::from_min_size(
            egui::pos2(left, rect.bottom() + 6.0),
            Vec2::new(width, height),
        );
        let grid_left = plate.center().x - grid_w / 2.0;
        for i in 0..PALETTE.len() {
            let (col, row) = (i % MENU_COLS, i / MENU_COLS);
            swatches.push((
                i,
                Rect::from_min_size(
                    egui::pos2(
                        grid_left + col as f32 * MENU_CELL,
                        plate.top() + MENU_PAD + row as f32 * MENU_CELL_H,
                    ),
                    Vec2::new(MENU_CELL, MENU_CELL_H),
                ),
            ));
        }
        // The widths, as one row of three across the same grid — samples of
        // the line, in the colour just chosen, rather than three dots that
        // stand for it.
        //
        // They take the **whole** row rather than the swatches' three columns:
        // the plate is only ever as wide as its widest section, and a middle
        // section that stopped short of both edges would read as a third
        // alignment in a plate that already has two.
        let mut y = plate.top() + MENU_PAD + MENU_CELL_H * rows as f32 + SECTION_GAP * 2.0 + 1.0;
        let cell_w = (plate.width() - MENU_PAD * 2.0) / StrokeSize::ALL.len() as f32;
        for (n, &size) in StrokeSize::ALL.iter().enumerate() {
            sizes.push((
                size,
                Rect::from_min_size(
                    egui::pos2(plate.left() + MENU_PAD + n as f32 * cell_w, y),
                    Vec2::new(cell_w, SECTION_H),
                ),
            ));
        }
        y += SECTION_H;
        if timed {
            y += SECTION_GAP * 2.0 + 1.0;
            let row = Rect::from_min_size(
                egui::pos2(plate.left() + MENU_PAD, y),
                Vec2::new(plate.width() - MENU_PAD * 2.0, SECTION_H),
            );
            duration_row = Some(row);
            duration = Some(Rect::from_center_size(
                egui::pos2(row.right() - duration_w / 2.0, row.center().y),
                Vec2::new(duration_w, SLOT_H - 6.0),
            ));
        }
        stroke_menu_rect = Some(plate);
    }

    // ── The two list-shaped dropdowns ───────────────────────────────────────
    let mut shape_menu = Vec::new();
    let mut shape_menu_rect = None;
    if state.shape_menu_open {
        if let Some((i, caret)) = shape {
            let shapes = state.media.shapes();
            let rows: Vec<(&str, &str)> = shapes.iter().map(|t| (t.label(), t.key())).collect();
            let plate = dropdown(
                area,
                tools[i].1.union(caret),
                rect,
                rows_width(painter, &rows),
                shapes.len(),
            );
            for (n, &tool) in shapes.iter().enumerate() {
                shape_menu.push((tool, row_rect(plate, n)));
            }
            shape_menu_rect = Some(plate);
        }
    }

    // The crop slot's own list (§6 M15). Same plate, same rows, same geometry
    // as the shape list — it is the third of them, not a new kind of thing —
    // and its labels and keys are built against the rotation the picture is
    // *currently* at (`CropItem::key`).
    let mut crop_menu = Vec::new();
    let mut crop_menu_rect = None;
    if state.crop_menu_open {
        if let Some((i, caret)) = crop {
            let items = CropItem::ALL;
            let labels: Vec<String> = items.iter().map(|it| it.label()).collect();
            let rows: Vec<(&str, &str)> = items
                .iter()
                .zip(&labels)
                .map(|(it, label)| (label.as_str(), it.key(state.doc.orient)))
                .collect();
            let plate = dropdown(
                area,
                tools[i].1.union(caret),
                rect,
                rows_width(painter, &rows),
                items.len(),
            );
            for (n, &item) in items.iter().enumerate() {
                crop_menu.push((item, row_rect(plate, n)));
            }
            crop_menu_rect = Some(plate);
        }
    }

    // The `×` at the right end of an adopted signature's row: the full width
    // the row keeps clear for it, so the target is a comfortable one rather
    // than a 13 px glyph.
    let remove_rect = |row: Rect| {
        Rect::from_min_size(
            egui::pos2(row.right() - SIG_REMOVE_W, row.top()),
            Vec2::new(SIG_REMOVE_W, row.height()),
        )
    };
    let mut signature_menu = Vec::new();
    let mut signature_menu_rect = None;
    if state.signature_menu_open {
        if let Some((i, caret)) = signature {
            let n = state.signatures.len() + 1;
            let mut width: f32 = SIG_PREVIEW_W
                + ROW_PAD * 3.0
                + SIG_REMOVE_W
                + text_width(painter, ADOPT_ROW, ROW_FONT);
            for sig in &state.signatures {
                width = width.max(
                    SIG_PREVIEW_W
                        + ROW_PAD * 3.0
                        + SIG_REMOVE_W
                        + text_width(painter, &sig.label, ROW_FONT),
                );
            }
            let height = SIG_ROW_H * n as f32 + MENU_PAD * 2.0;
            let mut left = tools[i].1.union(caret).center().x - width / 2.0;
            left = left.clamp(
                area.left() + MARGIN,
                (area.right() - MARGIN - width).max(area.left() + MARGIN),
            );
            let plate = Rect::from_min_size(
                egui::pos2(left, rect.bottom() + 6.0),
                Vec2::new(width, height),
            );
            let row_at = |n: usize| {
                Rect::from_min_size(
                    egui::pos2(
                        plate.left() + MENU_PAD,
                        plate.top() + MENU_PAD + n as f32 * SIG_ROW_H,
                    ),
                    Vec2::new(plate.width() - MENU_PAD * 2.0, SIG_ROW_H),
                )
            };
            for k in 0..state.signatures.len() {
                let row = row_at(k);
                signature_menu.push((SignatureRow::Pick(k), row));
                signature_menu.push((SignatureRow::Remove(k), remove_rect(row)));
            }
            signature_menu.push((SignatureRow::Adopt, row_at(state.signatures.len())));
            signature_menu_rect = Some(plate);
        }
    }

    let mut save_menu = Vec::new();
    let mut save_menu_rect = None;
    if state.save_menu_open {
        let items = SaveItem::all_for(state.media);
        let rows: Vec<(&str, &str)> = items.iter().map(|i| (i.label(), i.key())).collect();
        let pair = save_button.union(save_caret);
        let plate = dropdown(area, pair, rect, rows_width(painter, &rows), items.len());
        for (n, &item) in items.iter().enumerate() {
            save_menu.push((item, row_rect(plate, n)));
        }
        save_menu_rect = Some(plate);
    }

    Layout {
        rect,
        chip,
        tools,
        shape,
        shape_menu,
        shape_menu_rect,
        crop,
        crop_menu,
        crop_menu_rect,
        signature,
        signature_menu,
        signature_menu_rect,
        stroke,
        swatches,
        stroke_menu_rect,
        sizes,
        duration,
        duration_row,
        actions,
        save,
        save_menu,
        save_menu_rect,
        dividers,
    }
}

fn row_rect(plate: Rect, n: usize) -> Rect {
    Rect::from_min_size(
        egui::pos2(
            plate.left() + MENU_PAD,
            plate.top() + MENU_PAD + n as f32 * ROW_H,
        ),
        Vec2::new(plate.width() - MENU_PAD * 2.0, ROW_H),
    )
}

/// Which control `pos` landed on, if any.
pub fn hit(layout: &Layout, pos: Pos2) -> Option<Hit> {
    // The dropdowns first: they hang *below* the strip, so a hit test that
    // started with the strip's own rect would never reach them.
    for (i, r) in &layout.swatches {
        if r.contains(pos) {
            return Some(Hit::Color(*i));
        }
    }
    for (size, r) in &layout.sizes {
        if r.contains(pos) {
            return Some(Hit::Size(*size));
        }
    }
    if layout.duration.is_some_and(|r| r.contains(pos)) {
        return Some(Hit::Duration);
    }
    if layout.stroke_menu_rect.is_some_and(|m| m.contains(pos)) {
        // Inside the plate but between cells: swallowed, not a miss that
        // closes the menu out from under the pointer.
        return Some(Hit::StrokeDead);
    }
    for (tool, r) in &layout.shape_menu {
        if r.contains(pos) {
            return Some(Hit::Shape(*tool));
        }
    }
    if layout.shape_menu_rect.is_some_and(|m| m.contains(pos)) {
        return Some(Hit::ShapeMenu);
    }
    for (item, r) in &layout.crop_menu {
        if r.contains(pos) {
            return Some(Hit::Crop(*item));
        }
    }
    if layout.crop_menu_rect.is_some_and(|m| m.contains(pos)) {
        return Some(Hit::CropMenu);
    }
    // The `×` before the row it sits on: it is *inside* that row, and a click
    // that both removed a signature and selected it would be two answers to
    // one press.
    for (row, r) in &layout.signature_menu {
        if matches!(row, SignatureRow::Remove(_)) && r.contains(pos) {
            return Some(Hit::Signature(*row));
        }
    }
    for (row, r) in &layout.signature_menu {
        if r.contains(pos) {
            return Some(Hit::Signature(*row));
        }
    }
    if layout.signature_menu_rect.is_some_and(|m| m.contains(pos)) {
        return Some(Hit::SignatureMenu);
    }
    for (item, r) in &layout.save_menu {
        if r.contains(pos) {
            return Some(Hit::SaveAction(*item));
        }
    }
    if layout.save_menu_rect.is_some_and(|m| m.contains(pos)) {
        return Some(Hit::SaveMenu);
    }
    if !layout.rect.contains(pos) {
        return None;
    }
    if let Some((_, caret)) = layout.shape {
        if caret.contains(pos) {
            return Some(Hit::ShapeMenu);
        }
    }
    if let Some((_, caret)) = layout.crop {
        if caret.contains(pos) {
            return Some(Hit::CropMenu);
        }
    }
    if let Some((_, caret)) = layout.signature {
        if caret.contains(pos) {
            return Some(Hit::SignatureMenu);
        }
    }
    for (tool, r) in &layout.tools {
        if r.contains(pos) {
            return Some(Hit::Tool(*tool));
        }
    }
    if let Some((button, caret)) = layout.save {
        if caret.contains(pos) {
            return Some(Hit::SaveMenu);
        }
        if button.contains(pos) {
            return Some(Hit::Save);
        }
    }
    if layout.stroke.is_some_and(|r| r.contains(pos)) {
        return Some(Hit::Stroke);
    }
    for (action, r) in &layout.actions {
        if r.contains(pos) {
            return Some(Hit::Action(*action));
        }
    }
    // The close button last: it is the least specific target on the strip, so
    // anything sitting on it wins first.
    if layout.chip.contains(pos) {
        return Some(Hit::Chip);
    }
    None
}

/// Does the strip cover `pos` at all? A drag that starts on the toolbar — or
/// on a menu hanging off it — is not a drag on the picture.
pub fn covers(layout: &Layout, pos: Pos2) -> bool {
    layout.rect.contains(pos)
        || layout.stroke_menu_rect.is_some_and(|m| m.contains(pos))
        || layout.shape_menu_rect.is_some_and(|m| m.contains(pos))
        || layout.crop_menu_rect.is_some_and(|m| m.contains(pos))
        || layout.signature_menu_rect.is_some_and(|m| m.contains(pos))
        || layout.save_menu_rect.is_some_and(|m| m.contains(pos))
}

/// The accent inset that says "edit mode" without being read.
pub fn draw_border(painter: &Painter, area: Rect) {
    painter.rect_stroke(
        area.shrink(1.0),
        CornerRadius::ZERO,
        Stroke::new(2.0, Color32::from_rgba_unmultiplied(126, 178, 255, 90)),
        StrokeKind::Inside,
    );
}

pub fn draw(painter: &Painter, layout: &Layout, state: &EditState, hovers: &Hovers) {
    card(painter, layout.rect);

    for x in &layout.dividers {
        painter.line_segment(
            [
                egui::pos2(*x, layout.rect.top() + 11.0),
                egui::pos2(*x, layout.rect.bottom() - 11.0),
            ],
            Stroke::new(1.0, Color32::from_rgb(52, 52, 62)),
        );
    }

    // The way out, as a close button. It was the word "EDIT" — first as a
    // filled accent chip, which is exactly what an *active tool* wears, and
    // then as a letter-spaced caption, which is better but is still a label
    // sitting where a control goes, in the one spot on the strip that is not
    // an icon. The border already says which mode you are in; this says how to
    // leave it, and an X is how everything says that.
    button_face(
        painter,
        layout.chip,
        false,
        hovers.hover(Hit::Chip),
        hovers.press(Hit::Chip),
        0.0,
        close_icon,
    );

    // Tools: the picture and the key, boxed when active.
    for (i, (tool, r)) in layout.tools.iter().enumerate() {
        let menu = match (layout.shape, layout.signature, layout.crop) {
            (Some((s, caret)), _, _) if s == i => {
                Some((caret, Hit::ShapeMenu, state.shape_menu_open))
            }
            (_, Some((s, caret)), _) if s == i => {
                Some((caret, Hit::SignatureMenu, state.signature_menu_open))
            }
            (_, _, Some((s, caret))) if s == i => {
                Some((caret, Hit::CropMenu, state.crop_menu_open))
            }
            _ => None,
        };
        let target = Hit::Tool(*tool);
        // The grade is a mode, and while it is on it is *the* mode: leaving the
        // hand lit beside it would be two boxes claiming the same thing.
        let active = *tool == state.tool && !state.grade_open;
        let Some((caret_r, caret_target, open)) = menu else {
            button_face(
                painter,
                *r,
                active,
                hovers.hover(target),
                hovers.press(target),
                0.0,
                |p, at, ink| icon(p, *tool, at, ink),
            );
            continue;
        };
        split_slot(
            painter,
            (*r, hovers.hover(target), hovers.press(target)),
            (
                caret_r,
                hovers.hover(caret_target),
                hovers.press(caret_target),
            ),
            active,
            open,
            |p, at, ink| icon(p, *tool, at, ink),
        );
    }

    // The stroke in hand, as one button: a sample of the line it would draw,
    // in its colour and at its width. A caret says there is more behind it —
    // *beside* it, not on top of it.
    if let Some(button) = layout.stroke {
        let button = pressed_rect(button, hovers.press(Hit::Stroke));
        // Not lit while its menu is up: the accent box means *this tool is in
        // your hand* everywhere else on the strip, and a second meaning for it
        // is a highlight you have to work out. The caret is already pointing
        // the other way, and the plate is hanging underneath.
        plate(painter, button, false, hovers.hover(Hit::Stroke));
        stroke_sample(
            painter,
            Rect::from_center_size(
                egui::pos2(button.left() + PAD + SAMPLE_W / 2.0, button.center().y),
                Vec2::new(SAMPLE_W, SWATCH),
            ),
            state.color,
            state.size,
        );
        caret(
            painter,
            egui::pos2(button.right() - PAD - CARET_W / 2.0, button.center().y),
            state.stroke_menu_open,
        );
    }

    // The grade mode and the one-shot keys. The grade button is "on" while its
    // panel is up; the in/out and cut buttons are momentary and never latch.
    for (action, r) in &layout.actions {
        let active = *action == Action::Grade && state.grade_open
            || *action == Action::Cut && state.pending_cut.is_some();
        let target = Hit::Action(*action);
        button_face(
            painter,
            *r,
            active,
            hovers.hover(target),
            hovers.press(target),
            0.0,
            |p, at, ink| action_icon(p, *action, at, ink),
        );
    }

    // Save, at the far end: the one control that is not about *making* an edit
    // — and the one that is really two, which is why each half lights on its
    // own and is rounded only on the side that faces out.
    if let Some((button, caret_button)) = layout.save {
        let left = CornerRadius {
            nw: PLATE_ROUND,
            sw: PLATE_ROUND,
            ne: 0,
            se: 0,
        };
        let right = CornerRadius {
            nw: 0,
            sw: 0,
            ne: PLATE_ROUND,
            se: PLATE_ROUND,
        };
        split_half(
            painter,
            button,
            hovers.hover(Hit::Save),
            hovers.press(Hit::Save),
            left,
            |p, r, ink| {
                save_icon(
                    p,
                    Rect::from_center_size(r.center(), Vec2::splat(ICON)),
                    ink,
                )
            },
        );
        let face = split_half(
            painter,
            caret_button,
            hovers.hover(Hit::SaveMenu),
            hovers.press(Hit::SaveMenu),
            right,
            |_, _, _| {},
        );
        caret(painter, face.center(), state.save_menu_open);
    }

    // The tooltip and the caption want the same strip of air under the bar, and
    // the tooltip is the more specific answer — so it takes it, and the caption
    // stands down while the pointer is on a button. Not drawn at all while a
    // dropdown is open: the menu is already spelling out names and keys, in the
    // same place this would land.
    let menu_open = state.stroke_menu_open
        || state.shape_menu_open
        || state.crop_menu_open
        || state.signature_menu_open
        || state.save_menu_open;
    let tip = match menu_open {
        true => None,
        false => hovers.hottest().and_then(|(hit, warmth)| {
            let (name, key) = tip_for(hit, state)?;
            Some((anchor_of(layout, hit)?, name, key, warmth))
        }),
    };

    // There is no caption under the strip. It named the active tool and its
    // stroke size — both of which are the *lit button* and the *lit dot* two
    // pixels above it, in a strip whose whole design is that you recognize it
    // rather than read it. A line of type restating what the highlight already
    // says is a line of type that has to be read to be dismissed.

    // The dropdowns, over whatever they hang across.
    if let Some(plate_rect) = layout.stroke_menu_rect {
        card(painter, plate_rect);
        // The hairlines between colour, width and time. They are drawn from
        // the sections themselves rather than from a stored list, because the
        // gap either side of one is the only thing that decides where it goes.
        let mut rules: Vec<f32> = Vec::with_capacity(2);
        if let Some((_, first)) = layout.sizes.first() {
            rules.push(first.top() - SECTION_GAP);
        }
        if let Some(row) = layout.duration_row {
            rules.push(row.top() - SECTION_GAP);
        }
        for y in rules {
            painter.line_segment(
                [
                    egui::pos2(plate_rect.left() + MENU_PAD, y),
                    egui::pos2(plate_rect.right() - MENU_PAD, y),
                ],
                Stroke::new(1.0, Color32::from_rgb(52, 52, 62)),
            );
        }
        for (i, r) in &layout.swatches {
            let c = PALETTE[*i].1;
            let sw = Rect::from_min_size(
                egui::pos2(r.left() + 4.0, r.top() + 4.0),
                Vec2::splat(MENU_CELL - 8.0),
            );
            let warm = hovers.hover(Hit::Color(*i));
            if warm > 0.0 {
                painter.rect_filled(
                    r.shrink(1.0),
                    CornerRadius::same(5),
                    Color32::from_rgba_unmultiplied(255, 255, 255, (16.0 * warm) as u8),
                );
            }
            painter.rect_filled(
                sw,
                CornerRadius::same(4),
                Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]),
            );
            // Every swatch gets an edge, not just the selected one: without it
            // the black swatch is a hole in the plate rather than a colour.
            painter.rect_stroke(
                sw,
                CornerRadius::same(4),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 46)),
                StrokeKind::Outside,
            );
            if *i == state.color {
                painter.rect_stroke(
                    sw.expand(2.0),
                    CornerRadius::same(6),
                    Stroke::new(1.5, TEXT),
                    StrokeKind::Outside,
                );
            }
            // The number key that reaches it, so the menu teaches its own
            // shortcut and then stops being needed.
            painter.text(
                egui::pos2(sw.center().x, r.bottom() - 1.0),
                Align2::CENTER_BOTTOM,
                format!("{}", i + 1),
                FontId::proportional(9.0),
                Color32::from_rgb(132, 132, 144),
            );
        }

        // Small · Medium · Large, drawn as what they are — a sample of the
        // line at each width, **in the colour that was just picked one section
        // up**. Three grey dots stood for the widths; a stroke of the actual
        // ink is the thing itself, and putting the two sections in one plate is
        // what lets the second one answer in terms of the first.
        for (size, r) in &layout.sizes {
            let active = *size == state.size;
            let target = Hit::Size(*size);
            let r = pressed_rect(*r, hovers.press(target));
            plate(
                painter,
                r.shrink2(Vec2::new(1.0, 2.0)),
                active,
                hovers.hover(target),
            );
            stroke_sample(
                painter,
                Rect::from_center_size(r.center(), Vec2::new(r.width() - 10.0, r.height())),
                state.color,
                *size,
            );
        }

        // How long the next annotation lasts, on a clip: the number,
        // scrubbable. The only control in the app that carries a *value*
        // rather than a state, so the only one that prints one.
        if let (Some(control), Some(row)) = (layout.duration, layout.duration_row) {
            painter.text(
                egui::pos2(row.left(), row.center().y),
                Align2::LEFT_CENTER,
                DURATION_LABEL,
                FontId::proportional(ROW_FONT),
                TEXT_DIM,
            );
            let warm = hovers.hover(Hit::Duration);
            if state.duration_field.is_some() {
                // **Being in a field has to look like being in a field** — the
                // same plate and accent border the text annotation wears while
                // the keyboard is going into it. The digits themselves are
                // drawn by the widget (`App::draw_duration_field`).
                painter.rect_filled(
                    control,
                    CornerRadius::same(PLATE_ROUND),
                    Color32::from_black_alpha(130),
                );
                painter.rect_stroke(
                    control,
                    CornerRadius::same(PLATE_ROUND),
                    Stroke::new(1.5, ACCENT),
                    StrokeKind::Middle,
                );
            } else {
                plate(painter, control, false, warm);
                painter.text(
                    control.center(),
                    Align2::CENTER_CENTER,
                    duration_label(state.annot_duration_us),
                    FontId::proportional(DURATION_FONT),
                    mix(TEXT_DIM, TEXT, warm),
                );
                // A hairline under the number: the convention that says "this
                // digit is draggable" everywhere a scrubbable value exists,
                // and the only thing here that tells you so before you try.
                painter.line_segment(
                    [
                        egui::pos2(control.left() + DURATION_PAD, control.bottom() - 5.0),
                        egui::pos2(control.right() - DURATION_PAD, control.bottom() - 5.0),
                    ],
                    Stroke::new(1.0, mix(Color32::from_rgb(72, 72, 84), ACCENT, warm)),
                );
            }
        }
    }

    if let Some(plate_rect) = layout.shape_menu_rect {
        card(painter, plate_rect);
        for (tool, r) in &layout.shape_menu {
            menu_row(
                painter,
                *r,
                *tool == state.shape,
                hovers.hover(Hit::Shape(*tool)),
                hovers.press(Hit::Shape(*tool)),
                tool.label(),
                tool.key(),
                |p, at, ink| icon(p, *tool, at, ink),
            );
        }
    }

    if let Some(plate_rect) = layout.crop_menu_rect {
        card(painter, plate_rect);
        for (item, r) in &layout.crop_menu {
            let target = Hit::Crop(*item);
            menu_row(
                painter,
                *r,
                // Only ever the turn the picture is at: the crop is the button,
                // not a row.
                item.active(state.doc.orient),
                hovers.hover(target),
                hovers.press(target),
                &item.label(),
                item.key(state.doc.orient),
                |p, at, ink| crop_item_icon(p, *item, at, ink),
            );
        }
    }

    if let Some(plate_rect) = layout.signature_menu_rect {
        card(painter, plate_rect);
        for (row, r) in &layout.signature_menu {
            let target = Hit::Signature(*row);
            let (hover, press) = (hovers.hover(target), hovers.press(target));
            let r = pressed_rect(*r, press);
            match row {
                SignatureRow::Pick(i) => {
                    let Some(sig) = state.signatures.get(*i) else {
                        continue;
                    };
                    let active = state.signature == Some(*i);
                    plate(painter, r, active, hover);
                    let box_ = Rect::from_min_size(
                        egui::pos2(r.left() + ROW_PAD, r.top() + 5.0),
                        Vec2::new(SIG_PREVIEW_W, r.height() - 10.0),
                    );
                    super::signature::preview(
                        painter,
                        sig,
                        box_,
                        if active { ACCENT } else { TEXT },
                    );
                    painter.text(
                        egui::pos2(box_.right() + ROW_PAD, r.center().y),
                        Align2::LEFT_CENTER,
                        &sig.label,
                        FontId::proportional(ROW_FONT),
                        if active {
                            ACCENT
                        } else {
                            mix(TEXT_DIM, TEXT, hover)
                        },
                    );
                }
                // The `×`, drawn over the row it belongs to and warming on its
                // own: the row says "place this one" and this says "forget
                // it", and the two must be able to look different under the
                // same pointer.
                SignatureRow::Remove(_) => {
                    if hover > 0.0 {
                        plate(painter, r, false, hover);
                    }
                    close_icon(
                        painter,
                        Rect::from_center_size(r.center(), Vec2::splat(SIG_REMOVE)),
                        mix(TEXT_DIM, TEXT, hover),
                    );
                }
                // The way to make another one, and — on a first run — the only
                // row there is, which is what makes an empty list still a list
                // rather than an empty plate nobody can act on.
                SignatureRow::Adopt => {
                    plate(painter, r, false, hover);
                    let ink = mix(TEXT_DIM, TEXT, hover);
                    let at = Rect::from_center_size(
                        egui::pos2(r.left() + ROW_PAD + ROW_ICON / 2.0, r.center().y),
                        Vec2::splat(ROW_ICON),
                    );
                    plus_icon(painter, at, ink);
                    painter.text(
                        egui::pos2(at.right() + ROW_PAD, r.center().y),
                        Align2::LEFT_CENTER,
                        ADOPT_ROW,
                        FontId::proportional(ROW_FONT),
                        ink,
                    );
                }
            }
        }
    }

    if let Some(plate_rect) = layout.save_menu_rect {
        card(painter, plate_rect);
        for (item, r) in &layout.save_menu {
            menu_row(
                painter,
                *r,
                false,
                hovers.hover(Hit::SaveAction(*item)),
                hovers.press(Hit::SaveAction(*item)),
                item.label(),
                item.key(),
                |p, at, ink| save_item_icon(p, *item, at, ink),
            );
        }
    }

    // The tooltip last of all, over everything: it is the strip's answer to
    // "what is this", and an answer another control could cover would be worse
    // than none.
    if let Some((anchor, name, key, warmth)) = tip {
        tooltip(painter, layout.rect, anchor, &name, key, warmth);
    }
}

/// What a control's tooltip says: its name, and the key that reaches it.
///
/// `None` for the controls that already say it themselves — a menu row is a
/// name and a key printed in full, and hanging a tooltip off one would be the
/// app reading its own list back.
fn tip_for(hit: Hit, state: &EditState) -> Option<(String, &'static str)> {
    Some(match hit {
        // The hand is two tools in one — it moves the *picture*, and it picks
        // an annotation back up (`edit::annotate::select`). The tooltip is
        // where anyone finds out the second half exists.
        Hit::Tool(Tool::Pan) => ("select / pan".to_string(), "v"),
        // The signature slot says *which* signature it would place, since the
        // picture on the button is a pen and not the name.
        Hit::Tool(Tool::Signature) => (
            match state.chosen_signature() {
                Some(sig) => format!("sign · {}", sig.label),
                None => "adopt a signature".to_string(),
            },
            "n",
        ),
        Hit::Tool(tool) => (tool.label().to_string(), tool.key()),
        Hit::ShapeMenu => ("shapes".to_string(), "hold"),
        // Named for what is *behind* it rather than for the crop in front of
        // it: the button already says crop, and what the caret adds is the
        // turn — which is the half nobody would guess is there.
        Hit::CropMenu => ("rotate & flip".to_string(), "hold"),
        Hit::SignatureMenu => ("signatures".to_string(), "hold"),
        // The one place these names and keys are written down, now that the
        // buttons no longer wear their letters.
        Hit::Action(Action::Grade) => ("grade".to_string(), "g"),
        Hit::Action(Action::SetIn) => ("set in point".to_string(), "i"),
        Hit::Action(Action::SetOut) => ("set out point".to_string(), "o"),
        // One button, both keys: it starts a cut with no mark down and ends
        // it with one, so the tooltip teaches whichever key is next.
        Hit::Action(Action::Cut) => match state.pending_cut {
            Some(_) => ("end the cut".to_string(), "'"),
            None => ("start a cut".to_string(), ";"),
        },
        Hit::Chip => ("leave edit mode".to_string(), "Tab"),
        // One button, three settings — so the tip is the sentence the button
        // is a picture of, and carries both families of key.
        Hit::Stroke => (
            format!(
                "{} · {} stroke{}",
                PALETTE[state.color.min(PALETTE.len() - 1)].0,
                state.size.name(),
                match state.media.is_timed() {
                    true => format!(" · {}", duration_label(state.annot_duration_us)),
                    false => String::new(),
                }
            ),
            "1-9 +/-",
        ),
        Hit::Size(size) => (format!("{} stroke", size.name()), "+ / −"),
        // The one control with no key: it sets a *number*, and the strip has
        // no spare pair of keys that would not shadow the transport. Both of
        // its gestures are in the tip, because neither is discoverable from a
        // number sitting on a toolbar.
        Hit::Duration => (
            format!(
                "new annotations last {} · click to type",
                duration_label(state.annot_duration_us)
            ),
            "drag",
        ),
        Hit::Save => ("save a new version".to_string(), "s"),
        Hit::SaveMenu => ("more actions".to_string(), "hold"),
        // The page number carries its own tooltip, above itself, because it
        // is nowhere near this strip (`ui::pagejump::tooltip`).
        Hit::Color(_)
        | Hit::Crop(_)
        | Hit::Shape(_)
        | Hit::Signature(_)
        | Hit::SaveAction(_)
        | Hit::StrokeDead
        | Hit::ExportRow(_)
        | Hit::Page => return None,
    })
}

/// The rect a tooltip should point at.
fn anchor_of(layout: &Layout, hit: Hit) -> Option<Rect> {
    match hit {
        Hit::Tool(tool) => layout
            .tools
            .iter()
            .find(|(t, _)| *t == tool)
            .map(|(_, r)| *r),
        // A split slot's tip points at the *whole* control: the name it gives
        // is the tool's, and hanging it off the 18 px caret alone would leave
        // it visibly off-centre from the thing it names.
        Hit::ShapeMenu => layout
            .shape
            .map(|(i, caret)| layout.tools[i].1.union(caret)),
        Hit::SignatureMenu => layout
            .signature
            .map(|(i, caret)| layout.tools[i].1.union(caret)),
        Hit::CropMenu => layout.crop.map(|(i, caret)| layout.tools[i].1.union(caret)),
        Hit::Action(action) => layout
            .actions
            .iter()
            .find(|(a, _)| *a == action)
            .map(|(_, r)| *r),
        Hit::Chip => Some(layout.chip),
        Hit::Stroke => layout.stroke,
        Hit::Size(size) => layout
            .sizes
            .iter()
            .find(|(s, _)| *s == size)
            .map(|(_, r)| *r),
        Hit::Duration => layout.duration,
        Hit::Save => layout.save.map(|(r, _)| r),
        Hit::SaveMenu => layout.save.map(|(_, r)| r),
        _ => None,
    }
}

/// One tooltip, under the strip, fading with the hover that owns it.
fn tooltip(painter: &Painter, strip: Rect, anchor: Rect, name: &str, key: &str, warmth: f32) {
    let alpha = warmth.clamp(0.0, 1.0);
    if alpha <= 0.02 {
        return;
    }
    let name_w = text_width(painter, name, TIP_FONT);
    let key_w = if key.is_empty() {
        0.0
    } else {
        text_width_in(painter, key, key_font(TIP_KEY_FONT)) + TIP_GAP
    };
    let width = name_w + key_w + TIP_PAD * 2.0;
    let rect = Rect::from_min_size(
        egui::pos2(anchor.center().x - width / 2.0, strip.bottom() + 6.0),
        Vec2::new(width, TIP_H),
    );
    let fade = |c: Color32| {
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (c.a() as f32 * alpha) as u8)
    };
    painter.rect_filled(
        rect,
        CornerRadius::same(5),
        fade(Color32::from_rgba_unmultiplied(24, 24, 30, 244)),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(5),
        Stroke::new(1.0, fade(Color32::from_rgba_unmultiplied(58, 58, 70, 255))),
        StrokeKind::Inside,
    );
    painter.text(
        egui::pos2(rect.left() + TIP_PAD, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(TIP_FONT),
        fade(TEXT),
    );
    if !key.is_empty() {
        painter.text(
            egui::pos2(rect.right() - TIP_PAD, rect.center().y),
            Align2::RIGHT_CENTER,
            key,
            key_font(TIP_KEY_FONT),
            fade(Color32::from_rgb(140, 168, 210)),
        );
    }
}

/// A button's backing: the accent box when it is on, a wash of white under the
/// pointer, and nothing at all at rest.
fn plate(painter: &Painter, r: Rect, active: bool, hover: f32) {
    plate_rounded(painter, r, active, hover, CornerRadius::same(PLATE_ROUND));
}

/// The same, with the corners named — for the split save button, whose two
/// halves are each rounded on the outside and square where they meet.
fn plate_rounded(painter: &Painter, r: Rect, active: bool, hover: f32, round: CornerRadius) {
    if active {
        painter.rect_filled(
            r,
            round,
            Color32::from_rgba_unmultiplied(126, 178, 255, 46 + (26.0 * hover) as u8),
        );
    } else if hover > 0.0 {
        painter.rect_filled(
            r,
            round,
            Color32::from_rgba_unmultiplied(255, 255, 255, (20.0 * hover) as u8),
        );
    }
}

/// One half of the split save button: its own plate, its own hover, its own
/// picture, and rounding only on the side that faces out.
///
/// Unlike every other button on the strip this one has a plate **at rest**.
/// The rest of the toolbar can go plateless because its buttons are evenly
/// spaced icons and the eye reads the rhythm; this is two targets 2 px apart
/// that do completely different things, and a hover-only plate answers "which
/// one am I about to hit" only *after* the pointer has already committed to
/// somewhere. The resting fill is what makes the seam visible from across the
/// window; the hover is still what says which side is live.
fn split_half(
    painter: &Painter,
    r: Rect,
    hover: f32,
    press: f32,
    round: CornerRadius,
    draw: impl FnOnce(&Painter, Rect, Color32),
) -> Rect {
    let r = pressed_rect(r, press);
    painter.rect_filled(r, round, Color32::from_rgba_unmultiplied(255, 255, 255, 14));
    plate_rounded(painter, r, false, hover, round);
    draw(painter, r, mix(TEXT_DIM, TEXT, hover));
    r
}

/// A tool slot that is really two — the tool, and the caret that opens its
/// list — drawn so the division is visible *before* a click lands on one half
/// or the other.
///
/// It cannot borrow the save button's answer (a muted plate at rest) because
/// it does not stand where the save button stands: alone at the end of the
/// strip, that fill reads as "this control is special", and in the middle of a
/// row of dark icon buttons the same fill reads as "this tool is on". So the
/// structure is said two quieter ways — see [`SEAM_INSET`]:
///
/// 1. a **hairline seam** in the gap between the halves, at rest and always;
/// 2. a **faint plate under both halves** as soon as the pointer is near
///    either of them, with the real hover plate on top of the half it is
///    actually over.
///
/// So: the row stays quiet, the approach shows you the button is divided, and
/// the brighter half tells you which side the click is going to.
fn split_slot(
    painter: &Painter,
    icon: (Rect, f32, f32),
    caret_half: (Rect, f32, f32),
    active: bool,
    open: bool,
    draw_icon: impl FnOnce(&Painter, Rect, Color32),
) {
    let (icon_r, icon_hover, icon_press) = icon;
    let (caret_r, caret_hover, caret_press) = caret_half;
    let left = CornerRadius {
        nw: PLATE_ROUND,
        sw: PLATE_ROUND,
        ne: 0,
        se: 0,
    };
    let right = CornerRadius {
        nw: 0,
        sw: 0,
        ne: PLATE_ROUND,
        se: PLATE_ROUND,
    };
    let near = icon_hover.max(caret_hover);
    let icon_r = pressed_rect(icon_r, icon_press);
    let caret_r = pressed_rect(caret_r, caret_press);

    // The whole control, faintly, while the pointer is anywhere on it — the
    // wash that reveals there are two halves here at all. An *active* tool
    // already wears its accent box, so it does not also take this.
    if near > 0.0 && !active {
        for (r, round) in [(icon_r, left), (caret_r, right)] {
            painter.rect_filled(
                r,
                round,
                Color32::from_rgba_unmultiplied(255, 255, 255, (9.0 * near) as u8),
            );
        }
    }
    plate_rounded(painter, icon_r, active, icon_hover, left);
    plate_rounded(painter, caret_r, false, caret_hover, right);
    let ink = if active {
        ACCENT
    } else {
        mix(TEXT_DIM, TEXT, icon_hover)
    };
    draw_icon(
        painter,
        Rect::from_center_size(icon_r.center(), Vec2::splat(ICON)),
        ink,
    );
    caret(painter, caret_r.center(), open);

    // The seam, last, so neither plate paints over it. It brightens with the
    // approach rather than disappearing under it: the hover says *which* half,
    // and the seam is what makes "which half" a question worth having asked.
    let x = (icon_r.right() + caret_r.left()) / 2.0;
    painter.line_segment(
        [
            egui::pos2(x, icon_r.top() + SEAM_INSET),
            egui::pos2(x, icon_r.bottom() - SEAM_INSET),
        ],
        Stroke::new(
            1.0,
            mix(
                Color32::from_rgb(58, 58, 68),
                Color32::from_rgb(96, 96, 110),
                near,
            ),
        ),
    );
}

/// A sample of the stroke in hand: a line of `size`'s thickness in `color`,
/// centred in `r`.
///
/// The line is laid over a slightly wider one in a neutral light grey, which
/// is the same trick the swatches use a white border for and for the same
/// reason — the black stroke is otherwise a gap in a dark toolbar rather than
/// a colour, and the white one needs an edge to sit on a plate at all.
fn stroke_sample(painter: &Painter, r: Rect, color: usize, size: StrokeSize) {
    let c = PALETTE[color.min(PALETTE.len() - 1)].1;
    let width = match size {
        StrokeSize::Small => 2.0,
        StrokeSize::Medium => 3.6,
        StrokeSize::Large => 5.4,
    };
    let ends = [
        egui::pos2(r.left(), r.center().y),
        egui::pos2(r.right(), r.center().y),
    ];
    painter.line_segment(
        ends,
        Stroke::new(
            width + 2.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, 40),
        ),
    );
    painter.line_segment(
        ends,
        Stroke::new(
            width,
            Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]),
        ),
    );
}

/// One button on the strip: its box and its picture, centred in whatever the
/// caret has left it. Returns the rect it was actually drawn at, which a press
/// has moved.
///
/// The shortcut letter that used to sit beside the icon is in the tooltip now
/// ([`tooltip`]). Thirty small grey glyphs across one strip is the difference
/// between a toolbar you read and a toolbar you recognize.
fn button_face(
    painter: &Painter,
    r: Rect,
    active: bool,
    hover: f32,
    press: f32,
    reserved_right: f32,
    draw_icon: impl FnOnce(&Painter, Rect, Color32),
) -> Rect {
    let r = pressed_rect(r, press);
    plate(painter, r, active, hover);
    let ink = if active {
        ACCENT
    } else {
        mix(TEXT_DIM, TEXT, hover)
    };
    let icon_at = Rect::from_center_size(
        egui::pos2((r.left() + r.right() - reserved_right) / 2.0, r.center().y),
        Vec2::splat(ICON),
    );
    draw_icon(painter, icon_at, ink);
    r
}

/// One row of a list-shaped dropdown: picture, name, and the key, which is the
/// whole reason the menu is worth opening twice.
#[allow(clippy::too_many_arguments)]
fn menu_row(
    painter: &Painter,
    r: Rect,
    active: bool,
    hover: f32,
    press: f32,
    label: &str,
    key: &str,
    draw_icon: impl FnOnce(&Painter, Rect, Color32),
) {
    let r = pressed_rect(r, press);
    plate(painter, r, active, hover);
    let ink = if active {
        ACCENT
    } else {
        mix(TEXT_DIM, TEXT, hover)
    };
    let icon_at = Rect::from_center_size(
        egui::pos2(r.left() + ROW_PAD + ROW_ICON / 2.0, r.center().y),
        Vec2::splat(ROW_ICON),
    );
    draw_icon(painter, icon_at, ink);
    painter.text(
        egui::pos2(icon_at.right() + ROW_PAD, r.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(ROW_FONT),
        if active {
            ACCENT
        } else {
            mix(TEXT, TEXT, hover)
        },
    );
    painter.text(
        egui::pos2(r.right() - ROW_PAD, r.center().y),
        Align2::RIGHT_CENTER,
        key,
        key_font(ROW_FONT - 0.5),
        mix(Color32::from_rgb(112, 112, 124), TEXT_DIM, hover),
    );
}

/// The dropdown caret: pointing down when the menu is shut, up when it is open.
fn caret(painter: &Painter, at: Pos2, open: bool) {
    let sy = if open { -1.0 } else { 1.0 };
    let (w, h) = (3.0, 2.0);
    let ink = Color32::from_rgb(140, 140, 152);
    for arm in [-1.0f32, 1.0] {
        painter.line_segment(
            [
                egui::pos2(at.x + arm * w, at.y - sy * h),
                egui::pos2(at.x, at.y + sy * h),
            ],
            Stroke::new(1.4, ink),
        );
    }
}

// ── Icons ──────────────────────────────────────────────────────────────────
//
// Every picture on the strip is drawn in **unit space** — (0,0) top-left to
// (1,1) bottom-right of its own box — through [`Nib`], so one drawing serves
// the 16 px toolbar and the 14 px menu row and looks like itself in both. The
// old icons mixed unit-ish shapes with literal pixel offsets (`r.left() + 3.0`),
// which is why they all came out slightly different sizes and why none of them
// survived a change of slot size.
//
// The second half of "the same size" is **optical**, not geometric: a solid
// 3×3 mosaic filling a 16 px box reads distinctly bigger than a hairline circle
// in the same box, and a circle reads smaller than the square it is inscribed
// in. Each icon names its own weight below — the number that makes it *look*
// the size of the rest.

/// A pen for one icon: its box, already optically scaled, and a stroke sized to
/// it. Coordinates are 0…1 in both axes.
///
/// `pub(crate)` because the transport strip draws its mute and loop glyphs with
/// the same pen (`ui::transport`): two badges painted by a second set of
/// helpers would be two stroke weights, and the point of the nib is that every
/// drawn glyph in the app is the same drawing.
pub(crate) struct Nib<'a> {
    p: &'a Painter,
    r: Rect,
    s: Stroke,
    ink: Color32,
}

impl<'a> Nib<'a> {
    /// `weight` is the optical correction — 1.0 fills the box, less shrinks it
    /// about its centre.
    pub(crate) fn new(p: &'a Painter, box_: Rect, weight: f32, ink: Color32) -> Nib<'a> {
        let r = Rect::from_center_size(box_.center(), box_.size() * weight);
        Nib {
            p,
            r,
            // Scaled with the box, floored where a hairline would disappear.
            s: Stroke::new((r.width() / 11.0).max(1.1), ink),
            ink,
        }
    }

    pub(crate) fn at(&self, x: f32, y: f32) -> Pos2 {
        egui::pos2(
            self.r.left() + x * self.r.width(),
            self.r.top() + y * self.r.height(),
        )
    }

    pub(crate) fn line(&self, a: (f32, f32), b: (f32, f32)) {
        self.p
            .line_segment([self.at(a.0, a.1), self.at(b.0, b.1)], self.s);
    }

    /// An open path through every point.
    pub(crate) fn path(&self, pts: &[(f32, f32)]) {
        let pts: Vec<Pos2> = pts.iter().map(|(x, y)| self.at(*x, *y)).collect();
        self.p.add(egui::Shape::line(pts, self.s));
    }

    /// A closed outline, or a solid shape when `fill`.
    pub(crate) fn poly(&self, pts: &[(f32, f32)], fill: bool) {
        let pts: Vec<Pos2> = pts.iter().map(|(x, y)| self.at(*x, *y)).collect();
        let (fill_c, stroke) = match fill {
            true => (self.ink, Stroke::NONE),
            false => (Color32::TRANSPARENT, self.s),
        };
        self.p.add(egui::Shape::convex_polygon(pts, fill_c, stroke));
    }

    pub(crate) fn rect(&self, a: (f32, f32), b: (f32, f32), fill: bool) {
        let r = Rect::from_two_pos(self.at(a.0, a.1), self.at(b.0, b.1));
        match fill {
            true => {
                self.p.rect_filled(r, CornerRadius::same(1), self.ink);
            }
            false => {
                self.p
                    .rect_stroke(r, CornerRadius::same(1), self.s, StrokeKind::Middle);
            }
        }
    }

    /// A circle of `radius` in units of the box's width.
    pub(crate) fn circle(&self, c: (f32, f32), radius: f32, fill: bool) {
        let at = self.at(c.0, c.1);
        let radius = radius * self.r.width();
        match fill {
            true => self.p.circle_filled(at, radius, self.ink),
            false => self.p.circle_stroke(at, radius, self.s),
        };
    }

    /// An arc, as a polyline, `from`→`to` radians about `c`.
    pub(crate) fn arc(&self, c: (f32, f32), radius: f32, from: f32, to: f32) -> Vec<(f32, f32)> {
        (0..=16)
            .map(|i| {
                let t = from + (to - from) * (i as f32 / 16.0);
                (c.0 + radius * t.cos(), c.1 + radius * t.sin())
            })
            .collect()
    }
}

/// One tool's picture, drawn to fill `r`.
///
/// Deliberately literal — a pointer is a pointer, the crop is two overlapping
/// corners. At 16 px there is no room for cleverness, and a glyph nobody can
/// name is worse than the letter it replaced.
pub fn icon(painter: &Painter, tool: Tool, r: Rect, ink: Color32) {
    match tool {
        // The pointer, drawn as a pointer. This slot is "no tool" — the state
        // every other program calls the arrow or the selection cursor — and a
        // cross of arrows said "move the picture", which is only half of what
        // it does. The mouse cursor is the one picture nobody has to be taught.
        Tool::Pan => {
            let n = Nib::new(painter, r, 1.0, ink);
            n.poly(
                &[
                    (0.16, 0.02),
                    (0.16, 0.84),
                    (0.36, 0.64),
                    (0.50, 0.98),
                    (0.66, 0.90),
                    (0.52, 0.58),
                    (0.80, 0.54),
                ],
                false,
            );
        }
        Tool::Arrow => {
            let n = Nib::new(painter, r, 0.98, ink);
            n.line((0.06, 0.94), (0.94, 0.06));
            // The head, as two barbs off the tip — a filled triangle at this
            // size is a smudge.
            n.line((0.94, 0.06), (0.94, 0.42));
            n.line((0.94, 0.06), (0.58, 0.06));
        }
        Tool::Box => {
            let n = Nib::new(painter, r, 0.86, ink);
            n.rect((0.0, 0.0), (1.0, 1.0), false);
        }
        Tool::Ellipse => {
            // A circle inscribed in a square reads smaller than the square, so
            // it gets the whole box where the square gives up a tenth of it.
            let n = Nib::new(painter, r, 0.98, ink);
            n.circle((0.5, 0.5), 0.5, false);
        }
        // A highlighter: the marker itself — a chisel nib at the bottom left, a
        // barrel leaning up to the right, and the wet band it has just laid
        // down. The first attempt was the band alone, which is a filled
        // rectangle with a line under it and reads as one.
        Tool::Highlight => {
            let n = Nib::new(painter, r, 1.0, ink);
            // The band it has just laid down, in the tool's own colour at a
            // marker's opacity — the half of the picture that says *highlight*
            // rather than *pen*.
            painter.rect_filled(
                Rect::from_two_pos(n.at(0.0, 0.90), n.at(1.0, 1.0)),
                CornerRadius::same(1),
                Color32::from_rgba_unmultiplied(ink.r(), ink.g(), ink.b(), 150),
            );
            // The barrel: a parallelogram leaning up to the right…
            n.poly(
                &[(0.18, 0.54), (0.60, 0.06), (0.86, 0.28), (0.44, 0.76)],
                false,
            );
            // …and the chisel nib carrying on out of it, solid, into the band.
            n.poly(
                &[(0.18, 0.54), (0.44, 0.76), (0.30, 0.88), (0.04, 0.66)],
                true,
            );
        }
        // A squiggle — the one tool whose output *is* its icon.
        Tool::Pen => {
            let n = Nib::new(painter, r, 1.0, ink);
            let pts: Vec<(f32, f32)> = (0..=12)
                .map(|i| {
                    let t = i as f32 / 12.0;
                    (t, 0.5 - (t * std::f32::consts::TAU).sin() * 0.34)
                })
                .collect();
            n.path(&pts);
        }
        // A serif T: the letter, drawn, so it cannot be mistaken for a glyph
        // the font happened to have.
        Tool::Text => {
            let n = Nib::new(painter, r, 0.88, ink);
            n.line((0.04, 0.04), (0.96, 0.04));
            n.line((0.5, 0.04), (0.5, 0.96));
            n.line((0.25, 0.96), (0.75, 0.96));
        }
        // A checkerboard: mosaic, at the smallest size that still reads as one.
        // Solid ink over most of its box, so it takes the largest correction
        // on the strip.
        Tool::Pixelate => {
            let n = Nib::new(painter, r, 0.82, ink);
            for row in 0..3 {
                for col in 0..3 {
                    if (row + col) % 2 == 0 {
                        let (x, y) = (col as f32 / 3.0, row as f32 / 3.0);
                        n.rect((x, y), (x + 1.0 / 3.0, y + 1.0 / 3.0), true);
                    }
                }
            }
        }
        // A fountain pen, nib down and leaning the way a hand holds one, over
        // the line it has just signed. A squiggle alone would be the pen tool's
        // icon; the *line under it* is what says this is a signature.
        Tool::Signature => {
            let n = Nib::new(painter, r, 1.0, ink);
            n.line((0.0, 0.98), (1.0, 0.98));
            // The barrel, leaning up to the right…
            n.poly(
                &[(0.28, 0.62), (0.72, 0.06), (0.92, 0.22), (0.48, 0.78)],
                false,
            );
            // …and the nib, solid, coming down to the paper.
            n.poly(&[(0.28, 0.62), (0.48, 0.78), (0.22, 0.84)], true);
        }
        // The photographer's two Ls.
        Tool::Crop => {
            let n = Nib::new(painter, r, 0.98, ink);
            n.path(&[(0.26, 0.0), (0.26, 0.74), (1.0, 0.74)]);
            n.path(&[(0.0, 0.26), (0.74, 0.26), (0.74, 1.0)]);
        }
    }
}

/// A row of the crop slot's dropdown, as a picture. Same rules as [`icon`].
///
/// The rotations and the flips are two families and are drawn as two: a turn is
/// an **arc with an arrowhead on it**, which is how every rotate control anybody
/// has used says so, and a flip is **two triangles nose to nose across a dashed
/// axis** — the mirror line being the whole of what a flip is, and the pair
/// either side of it being the picture and its reflection.
pub fn crop_item_icon(painter: &Painter, item: CropItem, r: Rect, ink: Color32) {
    match item {
        // Every angle wears the same arc — the row's *label* is the angle, and
        // four pictures differing by a quarter of a circle would be four
        // scribbles nobody could tell apart at 14 px. Zero is the odd one out
        // and says so: no arrowhead, because it is the turn undone.
        CropItem::Rotate(deg) => {
            let n = Nib::new(painter, r, 0.96, ink);
            // Three quarters of a circle, opening at the top right, so the gap
            // is where the arrowhead goes.
            let sweep = n.arc((0.5, 0.52), 0.42, -1.15, std::f32::consts::PI * 1.5);
            n.path(&sweep);
            if deg != 0 {
                // The head, as two barbs off the arc's end — the arrow icon's
                // own answer to a filled triangle being a smudge this small.
                let tip = sweep[sweep.len() - 1];
                n.line(tip, (tip.0 - 0.22, tip.1 - 0.06));
                n.line(tip, (tip.0 - 0.04, tip.1 - 0.26));
            }
        }
        // Drawn once and transposed for the other one, so the pair cannot drift
        // apart: `p` maps the vertical flip's coordinates to whichever axis this
        // row is about.
        CropItem::FlipV | CropItem::FlipH => {
            let n = Nib::new(painter, r, 1.0, ink);
            let vertical = item == CropItem::FlipV;
            let p = |a: f32, b: f32| match vertical {
                true => (a, b),
                false => (b, a),
            };
            // The mirror line, dashed — a solid rule through the middle would
            // read as part of the shapes.
            for (from, to) in [(0.0f32, 0.22f32), (0.36, 0.64), (0.78, 1.0)] {
                n.line(p(from, 0.5), p(to, 0.5));
            }
            // The picture, and its reflection: the filled one is the original.
            n.poly(&[p(0.08, 0.40), p(0.92, 0.40), p(0.08, 0.06)], true);
            n.poly(&[p(0.08, 0.60), p(0.92, 0.60), p(0.08, 0.94)], false);
        }
    }
}

/// A one-shot key's picture. Same rules as [`icon`].
pub fn action_icon(painter: &Painter, action: Action, r: Rect, ink: Color32) {
    match action {
        // The in and out points, as the brackets a transport already uses:
        // a stem with two arms, and the kept side filled.
        Action::SetIn | Action::SetOut => {
            let n = Nib::new(painter, r, 0.92, ink);
            // Drawn as the in point and mirrored for the out one, so the pair
            // cannot drift apart.
            let m = |x: f32| if action == Action::SetIn { x } else { 1.0 - x };
            n.path(&[
                (m(0.34), 0.0),
                (m(0.05), 0.0),
                (m(0.05), 1.0),
                (m(0.34), 1.0),
            ]);
            n.rect((m(0.05), 0.40), (m(0.72), 0.60), true);
        }
        // A cut: the two blades of a pair of scissors crossing.
        Action::Cut => {
            let n = Nib::new(painter, r, 0.95, ink);
            n.line((0.28, 0.26), (1.0, 0.80));
            n.line((0.28, 0.74), (1.0, 0.20));
            n.circle((0.15, 0.15), 0.14, false);
            n.circle((0.15, 0.85), 0.14, false);
        }
        // The grade: the half-filled circle every contrast control on earth
        // is drawn as.
        Action::Grade => {
            let n = Nib::new(painter, r, 0.94, ink);
            n.circle((0.5, 0.5), 0.5, false);
            let mut half = n.arc(
                (0.5, 0.5),
                0.5,
                -std::f32::consts::FRAC_PI_2,
                std::f32::consts::FRAC_PI_2,
            );
            half.push((0.5, 1.0));
            n.poly(&half, true);
        }
    }
}

/// A plus: the row that makes another one.
fn plus_icon(painter: &Painter, r: Rect, ink: Color32) {
    let n = Nib::new(painter, r, 0.82, ink);
    n.line((0.5, 0.0), (0.5, 1.0));
    n.line((0.0, 0.5), (1.0, 0.5));
}

/// The way out of edit mode: an X. Slightly smaller than the rest — two
/// crossing strokes corner to corner is the widest a 16 px box can be drawn in,
/// and at full size it would tower over the pictures beside it.
pub fn close_icon(painter: &Painter, r: Rect, ink: Color32) {
    let n = Nib::new(painter, r, 0.80, ink);
    n.line((0.0, 0.0), (1.0, 1.0));
    n.line((1.0, 0.0), (0.0, 1.0));
}

/// The save button's picture: an arrow coming down into a tray. A floppy disk
/// is the traditional answer and nobody under forty has held one.
pub fn save_icon(painter: &Painter, r: Rect, ink: Color32) {
    let n = Nib::new(painter, r, 0.96, ink);
    n.line((0.5, 0.0), (0.5, 0.62));
    n.line((0.5, 0.62), (0.26, 0.38));
    n.line((0.5, 0.62), (0.74, 0.38));
    n.path(&[(0.04, 0.66), (0.04, 1.0), (0.96, 1.0), (0.96, 0.66)]);
}

/// A save-menu row's picture.
pub fn save_item_icon(painter: &Painter, item: SaveItem, r: Rect, ink: Color32) {
    match item {
        SaveItem::Save => save_icon(painter, r, ink),
        // A picture coming out of a strip of film: the frame, taken out of the
        // thing it was a frame of.
        SaveItem::Frame | SaveItem::FrameAs => {
            let n = Nib::new(painter, r, 0.94, ink);
            n.rect((0.0, 0.16), (1.0, 0.84), false);
            for x in [0.0f32, 0.84] {
                for y in [0.16f32, 0.46, 0.68] {
                    n.rect((x, y), (x + 0.16, y + 0.16), true);
                }
            }
            n.rect((0.26, 0.32), (0.74, 0.68), true);
        }
        // The same arrow, landing on a line that is already there.
        SaveItem::Overwrite => {
            let n = Nib::new(painter, r, 0.96, ink);
            n.line((0.5, 0.0), (0.5, 0.56));
            n.line((0.5, 0.56), (0.26, 0.32));
            n.line((0.5, 0.56), (0.74, 0.32));
            n.rect((0.04, 0.80), (0.96, 0.96), true);
        }
        // An arrow leaving a tray: the save that asks first.
        SaveItem::SaveAs => {
            let n = Nib::new(painter, r, 0.96, ink);
            n.path(&[(0.04, 0.44), (0.04, 1.0), (0.96, 1.0), (0.96, 0.44)]);
            n.line((0.5, 0.74), (0.5, 0.06));
            n.line((0.5, 0.06), (0.26, 0.30));
            n.line((0.5, 0.06), (0.74, 0.30));
        }
        // An undo arc — "put it back the way it was".
        SaveItem::Discard => {
            let n = Nib::new(painter, r, 0.94, ink);
            let arc = n.arc((0.5, 0.54), 0.44, -2.5, 2.0);
            n.path(&arc);
            if let Some(&(hx, hy)) = arc.first() {
                n.line((hx, hy), (hx + 0.02, hy + 0.30));
                n.line((hx, hy), (hx + 0.28, hy + 0.06));
            }
        }
        // Two sheets, offset.
        SaveItem::CopyImage => {
            let n = Nib::new(painter, r, 0.94, ink);
            n.rect((0.0, 0.0), (0.72, 0.72), false);
            n.rect((0.28, 0.28), (1.0, 1.0), false);
        }
        // A bin: a lid, a body, and two ribs.
        SaveItem::Trash => {
            let n = Nib::new(painter, r, 0.94, ink);
            n.line((0.0, 0.20), (1.0, 0.20));
            n.line((0.36, 0.04), (0.64, 0.04));
            n.line((0.36, 0.04), (0.36, 0.20));
            n.line((0.64, 0.04), (0.64, 0.20));
            n.path(&[(0.14, 0.20), (0.20, 1.0), (0.80, 1.0), (0.86, 0.20)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn laid_out(state: &EditState) -> Layout {
        let ctx = egui::Context::default();
        let mut out = None;
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1200.0, 700.0));
            out = Some(super::layout(area, state, ui.painter()));
        });
        out.expect("layout")
    }

    /// Every control the strip draws has to be clickable, and no two of them
    /// may overlap — the layout is shared by the painter and the hit test, so
    /// this is really a check that the layout is self-consistent.
    #[test]
    fn every_slot_is_hit_at_its_own_centre() {
        let state = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        let layout = laid_out(&state);
        for (i, (tool, r)) in layout.tools.iter().enumerate() {
            // The shape slot's centre is the shape, not its caret.
            assert_eq!(hit(&layout, r.center()), Some(Hit::Tool(*tool)), "{tool:?}");
            if layout.shape.map(|(s, _)| s) == Some(i) {
                let caret = layout.shape.expect("shape").1;
                assert_eq!(hit(&layout, caret.center()), Some(Hit::ShapeMenu));
            }
        }
        for (action, r) in &layout.actions {
            assert_eq!(
                hit(&layout, r.center()),
                Some(Hit::Action(*action)),
                "{action:?}"
            );
        }
        let stroke = layout.stroke.expect("stroke button");
        assert_eq!(hit(&layout, stroke.center()), Some(Hit::Stroke));
        // The widths and the duration are *inside* that button's dropdown, so
        // there is nothing of them on the strip until it is opened.
        assert!(layout.sizes.is_empty());
        assert!(layout.duration.is_none());
        let (save, save_caret) = layout.save.expect("save button");
        assert_eq!(hit(&layout, save.center()), Some(Hit::Save));
        assert_eq!(hit(&layout, save_caret.center()), Some(Hit::SaveMenu));
        // The label is the way out of edit mode with the pointer.
        assert_eq!(hit(&layout, layout.chip.center()), Some(Hit::Chip));
        // …and nothing outside the strip is a hit.
        assert_eq!(hit(&layout, egui::pos2(600.0, 400.0)), None);
        assert!(covers(&layout, layout.rect.center()));
        assert!(!covers(&layout, egui::pos2(600.0, 400.0)));
    }

    /// Every control on the strip is inside the plate, and no two of them
    /// overlap — the crowding fix is only a fix if the boxes really are apart.
    #[test]
    fn no_two_controls_overlap_and_all_of_them_fit() {
        for media in [Media::Still, Media::Animated, Media::Video, Media::Audio] {
            let state = EditState::new(Path::new("/tmp/x"), media);
            let layout = laid_out(&state);
            let mut boxes = vec![layout.chip];
            boxes.extend(layout.tools.iter().map(|(_, r)| *r));
            boxes.extend(layout.shape.map(|(_, caret)| caret));
            boxes.extend(layout.signature.map(|(_, caret)| caret));
            boxes.extend(layout.stroke);
            boxes.extend(layout.actions.iter().map(|(_, r)| *r));
            boxes.extend(layout.save.map(|(r, _)| r));
            boxes.extend(layout.save.map(|(_, r)| r));
            for (i, a) in boxes.iter().enumerate() {
                assert!(
                    layout.rect.contains_rect(*a),
                    "{media:?}: control {i} {a:?} escapes {:?}",
                    layout.rect
                );
                for b in &boxes[i + 1..] {
                    assert!(!a.intersects(*b), "{media:?}: {a:?} overlaps {b:?}");
                }
            }
            // The close button is inset by the strip's own padding and sits on
            // the same centre line as every other slot — it is a button now,
            // not a label, and it has to sit in the row like one.
            assert!((layout.chip.left() - layout.rect.left() - PAD).abs() < 0.01);
            assert!((layout.chip.center().y - layout.rect.center().y).abs() < 0.01);
            assert_eq!(layout.chip.height(), SLOT_H);
            // …and every group but the label's is fenced off by a divider.
            assert!(!layout.dividers.is_empty(), "{media:?}");
        }
    }

    /// The stroke button is one sample of the line in hand until it is asked
    /// for, and then it is the nine colours, the three widths and — on a clip
    /// — the duration, in one plate below the strip.
    #[test]
    fn the_stroke_button_opens_colour_width_and_time_in_one_plate() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        let shut = laid_out(&state);
        assert!(shut.stroke.is_some());
        assert!(shut.swatches.is_empty());
        assert!(shut.sizes.is_empty());
        assert!(shut.stroke_menu_rect.is_none());

        state.stroke_menu_open = true;
        let open = laid_out(&state);
        assert_eq!(open.swatches.len(), PALETTE.len());
        assert_eq!(open.sizes.len(), StrokeSize::ALL.len());
        // A still has no clock, so no duration row — the plate is two
        // sections, not three.
        assert!(open.duration.is_none());
        let plate = open.stroke_menu_rect.expect("plate");
        assert!(plate.top() >= open.rect.bottom(), "menu overlaps the strip");
        for (i, r) in &open.swatches {
            assert_eq!(hit(&open, r.center()), Some(Hit::Color(*i)), "swatch {i}");
            assert!(plate.contains_rect(*r), "swatch {i} escapes the plate");
            assert!(covers(&open, r.center()));
        }
        // The widths sit *below* the colours, so picking one is picking it in
        // the ink you have just been looking at.
        for (size, r) in &open.sizes {
            assert_eq!(hit(&open, r.center()), Some(Hit::Size(*size)), "{size:?}");
            assert!(plate.contains_rect(*r), "{size:?} escapes the plate");
            for (_, sw) in &open.swatches {
                assert!(r.top() >= sw.bottom(), "{size:?} is not under the colours");
            }
        }
        // The strip does not grow when the menu opens — the menu hangs off it.
        assert!((open.rect.width() - shut.rect.width()).abs() < 0.01);

        // A clip's plate carries the third section, under the other two.
        let mut clip = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        clip.stroke_menu_open = true;
        let open = laid_out(&clip);
        let plate = open.stroke_menu_rect.expect("plate");
        let number = open.duration.expect("a clip sets how long a mark lasts");
        assert_eq!(hit(&open, number.center()), Some(Hit::Duration));
        assert!(plate.contains_rect(number));
        for (_, r) in &open.sizes {
            assert!(number.top() >= r.bottom(), "the duration is not last");
        }
        // Dead space in the plate is swallowed, not a miss: a click two pixels
        // off a swatch must not shut the menu the pointer is standing in.
        assert_eq!(
            hit(&open, egui::pos2(plate.center().x, plate.top() + 1.0)),
            Some(Hit::StrokeDead)
        );
    }

    /// The shape slot: every drawing tool in one button, and the list that
    /// reaches the rest. It wears whichever one is in hand, so the strip says
    /// what pressing it would do — and it opens on the **arrow**.
    #[test]
    fn the_shape_slot_carries_the_last_shape_and_opens_a_list() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        assert_eq!(state.shape, Tool::Arrow);
        let shut = laid_out(&state);
        let (i, caret) = shut.shape.expect("shape slot");
        assert_eq!(shut.tools[i].0, Tool::Arrow);
        assert!(shut.shape_menu.is_empty());
        // Two targets, attached — the save button's geometry, so a click can
        // only ever land on the half it is over.
        assert!(!shut.tools[i].1.intersects(caret));
        assert!((caret.left() - shut.tools[i].1.right() - SPLIT_GAP).abs() < 0.01);
        assert_eq!(hit(&shut, caret.center()), Some(Hit::ShapeMenu));
        assert_eq!(
            hit(&shut, shut.tools[i].1.center()),
            Some(Hit::Tool(Tool::Arrow))
        );

        state.shape = Tool::Highlight;
        state.shape_menu_open = true;
        let open = laid_out(&state);
        let (i, _) = open.shape.expect("shape slot");
        assert_eq!(open.tools[i].0, Tool::Highlight);
        assert_eq!(open.shape_menu.len(), Tool::SHAPES.len());
        // The arrow leads the list, and the pixelate joined the end of it.
        assert_eq!(open.shape_menu.first().map(|(t, _)| *t), Some(Tool::Arrow));
        assert!(open.shape_menu.iter().any(|(t, _)| *t == Tool::Pixelate));
        let plate = open.shape_menu_rect.expect("plate");
        assert!(plate.top() >= open.rect.bottom());
        for (tool, r) in &open.shape_menu {
            assert_eq!(hit(&open, r.center()), Some(Hit::Shape(*tool)), "{tool:?}");
            assert!(covers(&open, r.center()));
        }
        // Opening the list does not resize the strip under the pointer.
        assert!((open.rect.width() - shut.rect.width()).abs() < 0.01);
    }

    /// The signature slot: a menu slot like the shape one, whose list is the
    /// adopted signatures with the way to make another at the end of it — and
    /// which is still a list on a first run, when there is nothing in it but
    /// that last row (§6 M9).
    #[test]
    fn the_signature_slot_lists_what_has_been_adopted() {
        use dlv_doc::edit::Point;

        let mut state = EditState::new(Path::new("/tmp/x.pdf"), Media::Document);
        let shut = laid_out(&state);
        let (i, caret) = shut.signature.expect("a signature slot");
        assert_eq!(shut.tools[i].0, Tool::Signature);
        assert_eq!(hit(&shut, caret.center()), Some(Hit::SignatureMenu));
        assert_eq!(
            hit(&shut, shut.tools[i].1.left_center() + Vec2::new(6.0, 0.0)),
            Some(Hit::Tool(Tool::Signature))
        );
        assert!(shut.signature_menu.is_empty());

        // Nothing adopted: the list is one row, and it is the way to adopt.
        state.signature_menu_open = true;
        let empty = laid_out(&state);
        assert_eq!(
            empty
                .signature_menu
                .iter()
                .map(|(r, _)| *r)
                .collect::<Vec<_>>(),
            vec![SignatureRow::Adopt]
        );

        state.set_signatures(vec![
            dlv_doc::Signature::drawn(
                "7 Aug 2026",
                &[vec![Point::new(0.0, 10.0), Point::new(20.0, 0.0)]],
            )
            .expect("drawn"),
            dlv_doc::Signature::typed("Brian Schwabauer").expect("typed"),
        ]);
        // The newest adoption is the one in hand.
        assert_eq!(state.signature, Some(1));
        assert_eq!(
            state.chosen_signature().map(|s| s.label.as_str()),
            Some("Brian Schwabauer")
        );
        let open = laid_out(&state);
        assert_eq!(
            open.signature_menu
                .iter()
                .map(|(r, _)| *r)
                .collect::<Vec<_>>(),
            vec![
                SignatureRow::Pick(0),
                SignatureRow::Remove(0),
                SignatureRow::Pick(1),
                SignatureRow::Remove(1),
                SignatureRow::Adopt
            ]
        );
        let plate = open.signature_menu_rect.expect("plate");
        assert!(
            plate.top() >= open.rect.bottom(),
            "the list overlaps the strip"
        );
        for (row, r) in &open.signature_menu {
            assert_eq!(hit(&open, r.center()), Some(Hit::Signature(*row)));
            assert!(covers(&open, r.center()));
        }
        // The `×` lives at the right end of the row it removes, inside it —
        // and takes that press, so removing one never also selects it.
        for k in [0usize, 1] {
            let row = row_rect_of(&open, SignatureRow::Pick(k));
            let cross = row_rect_of(&open, SignatureRow::Remove(k));
            assert!(row.contains(cross.center()), "{cross:?} is outside {row:?}");
            assert!((row.right() - cross.right()).abs() < 0.01);
            assert_eq!(
                hit(&open, cross.center()),
                Some(Hit::Signature(SignatureRow::Remove(k)))
            );
            // The name still has room beside it: the row keeps the `×`'s
            // width clear rather than letting a long one run underneath.
            assert!(
                hit(&open, row.left_center() + Vec2::new(6.0, 0.0))
                    == Some(Hit::Signature(SignatureRow::Pick(k)))
            );
        }
        // The adopt row has no `×`: there is nothing there yet to remove.
        let adopt = row_rect_of(&open, SignatureRow::Adopt);
        assert_eq!(
            hit(&open, adopt.right_center() - Vec2::new(6.0, 0.0)),
            Some(Hit::Signature(SignatureRow::Adopt))
        );
        // Opening the list does not resize the strip under the pointer.
        assert!((open.rect.width() - shut.rect.width()).abs() < 0.01);

        // The tooltip on the slot says which signature it would place, and
        // says "adopt one" when there is none.
        let (name, key) = tip_for(Hit::Tool(Tool::Signature), &state).expect("a tooltip");
        assert!(name.contains("Brian Schwabauer"), "{name}");
        assert_eq!(key, "n");
        let bare = EditState::new(Path::new("/tmp/x.pdf"), Media::Document);
        let (name, _) = tip_for(Hit::Tool(Tool::Signature), &bare).expect("a tooltip");
        assert!(name.contains("adopt"), "{name}");
        // A menu row names itself, so it carries no tooltip.
        assert!(tip_for(Hit::Signature(SignatureRow::Adopt), &state).is_none());

        // …and the whole strip draws with the list open, previews and all.
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1200.0, 700.0));
            let layout = super::layout(area, &state, ui.painter());
            draw(ui.painter(), &layout, &state, &Hovers::new());
        });
    }

    fn row_rect_of(layout: &Layout, row: SignatureRow) -> Rect {
        layout
            .signature_menu
            .iter()
            .find(|(r, _)| *r == row)
            .map(|(_, rect)| *rect)
            .expect("a row")
    }

    /// The save menu spells out its own shortcuts, and offers the clipboard
    /// only where there is a picture to put on it.
    #[test]
    fn the_save_menu_lists_every_shortcut_and_skips_copy_for_a_clip() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        state.save_menu_open = true;
        let open = laid_out(&state);
        let items: Vec<SaveItem> = open.save_menu.iter().map(|(i, _)| *i).collect();
        assert!(items.contains(&SaveItem::CopyImage));
        for (item, r) in &open.save_menu {
            assert_eq!(hit(&open, r.center()), Some(Hit::SaveAction(*item)));
            assert!(!item.key().is_empty(), "{item:?} has no shortcut to show");
        }

        let mut clip = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        clip.save_menu_open = true;
        let open = laid_out(&clip);
        let items: Vec<SaveItem> = open.save_menu.iter().map(|(i, _)| *i).collect();
        assert!(!items.contains(&SaveItem::CopyImage), "a clip has no image");
        assert!(items.contains(&SaveItem::Save));
        // A clip and an animation both have a frame worth taking out of them;
        // a photograph's frame is the file, and a sound file has none.
        assert!(items.contains(&SaveItem::Frame));
        for (media, wants) in [
            (Media::Animated, true),
            (Media::Video, true),
            (Media::Still, false),
            (Media::Audio, false),
        ] {
            assert_eq!(
                SaveItem::all_for(media).contains(&SaveItem::Frame),
                wants,
                "{media:?}"
            );
        }
    }

    /// The save control is two targets, not one: a click can only land on the
    /// half it is over, and the halves do not overlap.
    #[test]
    fn the_save_button_and_its_menu_are_separately_hittable() {
        let state = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        let layout = laid_out(&state);
        let (save, caret) = layout.save.expect("save button");
        assert!(!save.intersects(caret), "the halves share pixels");
        // Attached, not merely adjacent — a gap you could park a pointer in
        // would be a dead strip between two halves of one control.
        assert!((caret.left() - save.right() - SPLIT_GAP).abs() < 0.01);
        assert!(
            caret.width() < save.width(),
            "the menu half is the smaller one"
        );
        for (r, want) in [(save, Hit::Save), (caret, Hit::SaveMenu)] {
            for x in [r.left() + 1.0, r.center().x, r.right() - 1.0] {
                assert_eq!(
                    hit(&layout, egui::pos2(x, r.center().y)),
                    Some(want),
                    "{want:?}"
                );
            }
        }
        // Each half's tooltip points at itself, so the label lands under the
        // thing it is describing.
        assert_eq!(anchor_of(&layout, Hit::Save), Some(save));
        assert_eq!(anchor_of(&layout, Hit::SaveMenu), Some(caret));
    }

    /// A clip carries the whole tool set *and* the trim keys — the annotation
    /// tools arrived with the time window — while an audio file has neither a
    /// tool nor a stroke. Both still lay out and still hit-test cleanly. The
    /// trim keys are their own group, and the grade travels with the tools.
    #[test]
    fn a_clip_carries_the_whole_toolbar_and_its_own_groups() {
        for (media, tools, has_stroke, actions) in [
            (
                Media::Video,
                3,
                true,
                vec![Action::Grade, Action::SetIn, Action::SetOut, Action::Cut],
            ),
            (
                Media::Audio,
                0,
                false,
                vec![Action::SetIn, Action::SetOut, Action::Cut],
            ),
            (Media::Still, 3, true, vec![Action::Grade]),
        ] {
            let state = EditState::new(Path::new("/tmp/x.mp4"), media);
            let layout = laid_out(&state);
            assert_eq!(layout.tools.len(), tools, "{media:?}");
            assert_eq!(layout.stroke.is_some(), has_stroke, "{media:?}");
            assert_eq!(
                layout.actions.iter().map(|(a, _)| *a).collect::<Vec<_>>(),
                actions,
                "{media:?}"
            );
            // The grade sits with the crop, before the trim keys — §the
            // "grading should be next to cropping" rule.
            if let (Some(crop), Some(grade)) = (
                layout.tools.iter().find(|(t, _)| *t == Tool::Crop),
                layout.actions.iter().find(|(a, _)| *a == Action::Grade),
            ) {
                // The *whole* crop control, caret included since §6 M15: what
                // has to be true is that no divider stands between the pair,
                // and the caret is part of the button on this side of it.
                let whole = match layout.crop {
                    Some((_, caret)) => crop.1.union(caret),
                    None => crop.1,
                };
                assert!(grade.1.left() > whole.right());
                assert!(grade.1.left() - whole.right() < GROUP_GAP);
            }
            for (tool, r) in &layout.tools {
                assert_eq!(hit(&layout, r.center()), Some(Hit::Tool(*tool)), "{tool:?}");
            }
            // The strip still fits inside the window it is centred in — and,
            // more to the point, inside the real 875 px one.
            assert!(layout.rect.width() <= 875.0 - MARGIN * 2.0, "{media:?}");
        }
    }

    /// Every tool has an icon that draws without panicking, at the size the
    /// strip actually gives it.
    #[test]
    fn every_tool_has_a_picture() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let at = Rect::from_min_size(egui::pos2(10.0, 10.0), Vec2::splat(ICON));
            for &tool in Tool::ALL {
                icon(ui.painter(), tool, at, TEXT);
            }
            for action in [Action::SetIn, Action::SetOut, Action::Cut, Action::Grade] {
                action_icon(ui.painter(), action, at, TEXT);
            }
            for item in SaveItem::all_for(Media::Still) {
                save_item_icon(ui.painter(), *item, at, TEXT);
            }
        });
    }

    /// Every control the pointer can land on has a tooltip *and* something to
    /// point it at — the strip stopped printing its keys on its buttons, so a
    /// control with no tip is a control whose shortcut is now unfindable.
    #[test]
    fn every_button_has_a_tooltip_pointing_at_itself() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            for media in [Media::Still, Media::Animated, Media::Video, Media::Audio] {
                let state = EditState::new(Path::new("/tmp/x"), media);
                let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
                let layout = super::layout(area, &state, ui.painter());
                let mut targets: Vec<Hit> = vec![Hit::Chip, Hit::Save, Hit::SaveMenu];
                targets.extend(layout.tools.iter().map(|(t, _)| Hit::Tool(*t)));
                targets.extend(layout.actions.iter().map(|(a, _)| Hit::Action(*a)));
                targets.extend(layout.stroke.map(|_| Hit::Stroke));
                targets.extend(layout.shape.map(|_| Hit::ShapeMenu));
                targets.extend(layout.signature.map(|_| Hit::SignatureMenu));
                for hit in targets {
                    let tip = tip_for(hit, &state);
                    assert!(tip.is_some(), "{media:?}: {hit:?} has no tooltip");
                    assert!(
                        anchor_of(&layout, hit).is_some(),
                        "{media:?}: {hit:?} has nothing to point at"
                    );
                    let (name, _) = tip.expect("tip");
                    assert!(!name.is_empty(), "{hit:?} has an empty name");
                }
                // A menu row names itself in full; a tooltip over it would be
                // the app reading its own list back.
                assert!(tip_for(Hit::Shape(Tool::Pen), &state).is_none());
                assert!(tip_for(Hit::SaveAction(SaveItem::Trash), &state).is_none());
            }
        });
    }

    /// A shortcut is drawn monospace and must be *measured* monospace, or every
    /// box sized around one comes out too narrow and the key prints over what is
    /// to its left — which is exactly what "small stroke" and "+ / −" did.
    #[test]
    fn a_shortcut_is_measured_in_the_font_it_is_drawn_in() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let p = ui.painter();
            for key in ["+ / −", "Ctrl+E", "1 – 9", "Tab"] {
                let mono = text_width_in(p, key, key_font(TIP_KEY_FONT));
                let prop = text_width(p, key, TIP_KEY_FONT);
                assert!(
                    mono >= prop,
                    "{key}: monospace {mono} is not the wider measure ({prop})"
                );
                // The tooltip's own arithmetic: name, gap, key, padding either
                // side — and the key has to start clear of the name.
                let name = "small stroke";
                let width = text_width(p, name, TIP_FONT) + mono + TIP_GAP + TIP_PAD * 2.0;
                let name_end = TIP_PAD + text_width(p, name, TIP_FONT);
                let key_start = width - TIP_PAD - mono;
                assert!(key_start >= name_end, "{key}: {key_start} < {name_end}");
            }
        });
    }

    /// The tooltip draws, and the caption stands down for it — they want the
    /// same strip of air under the bar.
    #[test]
    fn the_tooltip_takes_the_captions_place() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let state = EditState::new(Path::new("/tmp/x.png"), Media::Still);
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
            let layout = super::layout(area, &state, ui.painter());
            let mut hovers = Hovers::new();
            hovers.tick(Some(Hit::Tool(Tool::Crop)), None, std::time::Instant::now());
            assert_eq!(hovers.hottest(), Some((Hit::Tool(Tool::Crop), 1.0)));
            draw(ui.painter(), &layout, &state, &hovers);
        });
    }

    /// The whole strip draws, in every mode and with every menu open — the one
    /// test that would catch a painter panic on a shape nobody laid out.
    #[test]
    fn the_strip_draws_with_its_menus_open() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            for media in [Media::Still, Media::Animated, Media::Video, Media::Audio] {
                let mut state = EditState::new(Path::new("/tmp/x"), media);
                state.stroke_menu_open = true;
                state.shape_menu_open = true;
                state.crop_menu_open = true;
                state.save_menu_open = true;
                // …and with the picture already turned, so the rotate rows draw
                // in their lit state and with the keys they wear from there.
                state.doc.orient = Orientation::Rotate90.then(Orientation::FlipH);
                let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
                let layout = super::layout(area, &state, ui.painter());
                draw(ui.painter(), &layout, &state, &Hovers::new());
            }
        });
    }

    /// The duration number is a clip's alone, it is compact, and both of its
    /// gestures land: a drag walks it in whole seconds, a click opens it for
    /// typing.
    #[test]
    fn the_duration_number_belongs_to_a_clip_and_is_scrubbable() {
        use dlv_doc::edit::{
            ANNOT_DURATION_DEFAULT_US, ANNOT_DURATION_MAX_US, ANNOT_DURATION_MIN_US,
        };

        // It is a row of the stroke dropdown now, so it is nowhere at all
        // until that plate is open — and not even then on anything with no
        // clock to measure a mark against.
        for media in [Media::Still, Media::Animated, Media::Audio] {
            let mut state = EditState::new(Path::new("/tmp/x"), media);
            state.stroke_menu_open = true;
            assert!(laid_out(&state).duration.is_none(), "{media:?}");
        }
        let mut state = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        assert!(
            laid_out(&state).duration.is_none(),
            "shut, it is not on show"
        );
        state.stroke_menu_open = true;
        let layout = laid_out(&state);
        let control = layout.duration.expect("a clip has the number");
        assert_eq!(hit(&layout, control.center()), Some(Hit::Duration));
        assert!(layout
            .stroke_menu_rect
            .expect("plate")
            .contains_rect(control));
        // Compact: the number and its padding, not a track. The old slider was
        // 104 px wide and this is the whole point of replacing it.
        assert!(
            control.width() < 46.0,
            "{} px is not compact",
            control.width()
        );
        // …and it does not resize as the value changes, or the plate would
        // shift sideways under the pointer mid-scrub.
        let mut wide = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        wide.set_annot_duration(ANNOT_DURATION_MAX_US);
        wide.stroke_menu_open = true;
        let widest = laid_out(&wide).duration.expect("the number");
        assert!((widest.width() - control.width()).abs() < 0.01);

        // The scrub: right adds seconds, left takes them away, and it snaps.
        let d = ANNOT_DURATION_DEFAULT_US;
        assert_eq!(duration_scrubbed(d, 0.0), d);
        assert_eq!(
            duration_scrubbed(d, DURATION_PX_PER_SECOND * 3.0),
            d + 3_000_000
        );
        assert_eq!(
            duration_scrubbed(d, -DURATION_PX_PER_SECOND * 2.0),
            d - 2_000_000
        );
        // Half a step still lands on a whole second rather than between two.
        assert_eq!(
            duration_scrubbed(d, DURATION_PX_PER_SECOND * 1.4),
            d + 1_000_000
        );
        // Both ends hold, however far the drag runs.
        assert_eq!(duration_scrubbed(d, -9999.0), ANNOT_DURATION_MIN_US);
        assert_eq!(duration_scrubbed(d, 9999.0), ANNOT_DURATION_MAX_US);
        // A scrub is measured from where the press started, so it is
        // reversible while it stays inside the range: back to the start is
        // back to the value.
        for dx in [-12.0f32, -7.0, 7.0, 12.0] {
            assert_eq!(duration_scrubbed(duration_scrubbed(d, dx), -dx), d, "{dx}");
        }
        // The threshold that tells a scrub from a click is small enough that a
        // deliberate drag is never mistaken for a click…
        const { assert!(DURATION_SCRUB_THRESHOLD < DURATION_PX_PER_SECOND) };

        assert_eq!(duration_label(ANNOT_DURATION_DEFAULT_US), "5 s");
        assert_eq!(duration_label(ANNOT_DURATION_MAX_US), "30 s");

        // …and the tooltip teaches both gestures, since a number on a toolbar
        // advertises neither.
        let (name, key) = tip_for(Hit::Duration, &state).expect("a tooltip");
        assert!(name.contains("5 s") && name.contains("type"), "{name}");
        assert_eq!(key, "drag");
        assert_eq!(anchor_of(&layout, Hit::Duration), Some(control));
    }

    /// What a typed duration means. Forgiving about the unit, unforgiving
    /// about everything else, and clamping rather than refusing a number that
    /// is merely too big.
    #[test]
    fn a_typed_duration_parses_clamps_or_refuses() {
        use dlv_doc::edit::{ANNOT_DURATION_MAX_US, ANNOT_DURATION_MIN_US};

        assert_eq!(parse_duration("12"), Some(12_000_000));
        assert_eq!(parse_duration("12s"), Some(12_000_000));
        assert_eq!(parse_duration(" 12 S "), Some(12_000_000));
        // Whole seconds are the only resolution the control has.
        assert_eq!(parse_duration("12.4"), Some(12_000_000));
        assert_eq!(parse_duration("12.6"), Some(13_000_000));
        // Out of range is plainly "as far as it goes", not a mistake.
        assert_eq!(parse_duration("900"), Some(ANNOT_DURATION_MAX_US));
        assert_eq!(parse_duration("0"), Some(ANNOT_DURATION_MIN_US));
        assert_eq!(parse_duration("-4"), Some(ANNOT_DURATION_MIN_US));
        // Anything that is not a number means nothing, and the caller puts the
        // old value back.
        for junk in ["", "   ", "s", "1x2", "abc", "1 2", "nan", "inf"] {
            assert_eq!(parse_duration(junk), None, "{junk:?} parsed");
        }
    }

    /// §6 M15: the crop slot is a split button on the three media that can be
    /// turned, a plain one everywhere else, and its list is the four turns and
    /// the two mirrors — the crop being the button, not a row.
    #[test]
    fn the_crop_slot_carries_the_rotate_list_where_there_is_one() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        let shut = laid_out(&state);
        let (i, caret) = shut.crop.expect("a crop slot");
        assert_eq!(shut.tools[i].0, Tool::Crop);
        // Two targets: the icon half is the crop, the caret half is the list.
        assert_eq!(hit(&shut, caret.center()), Some(Hit::CropMenu));
        assert_eq!(
            hit(&shut, shut.tools[i].1.left_center() + Vec2::new(6.0, 0.0)),
            Some(Hit::Tool(Tool::Crop))
        );
        assert!(shut.crop_menu.is_empty());

        state.crop_menu_open = true;
        let open = laid_out(&state);
        assert_eq!(
            open.crop_menu.iter().map(|(it, _)| *it).collect::<Vec<_>>(),
            CropItem::ALL.to_vec()
        );
        // The crop is reached by the button in front of the list and nowhere
        // else: no row of it is the crop.
        assert!(
            !open
                .crop_menu
                .iter()
                .any(|(it, _)| it.label().contains("Crop")),
            "the crop must not be a row of its own dropdown"
        );
        // Every row is clickable, the plate hangs under the strip, and a press
        // on its dead space is swallowed rather than missing.
        for (item, r) in &open.crop_menu {
            assert_eq!(hit(&open, r.center()), Some(Hit::Crop(*item)), "{item:?}");
        }
        let plate = open.crop_menu_rect.expect("a plate");
        assert!(plate.top() > open.rect.bottom());
        assert!(covers(&open, plate.center()));

        // A page has a crop and no rotation: one target, no caret, no list.
        let mut page = EditState::new(Path::new("/tmp/x.pdf"), Media::Document);
        page.crop_menu_open = true;
        let doc = laid_out(&page);
        assert!(doc.crop.is_none(), "a page must not wear a rotate caret");
        assert!(doc.crop_menu.is_empty());
        let (_, r) = doc
            .tools
            .iter()
            .find(|(t, _)| *t == Tool::Crop)
            .expect("a crop button");
        assert_eq!(hit(&doc, r.center()), Some(Hit::Tool(Tool::Crop)));
    }

    /// The rows are absolute and the keys are relative, so the key column has to
    /// be computed against wherever the picture already is — and the delta a row
    /// asks for has to land the picture exactly on that row.
    #[test]
    fn the_rotate_rows_name_the_key_that_reaches_them() {
        // Upright: the labels anybody would have written by hand.
        let up = Orientation::Normal;
        assert_eq!(CropItem::Rotate(0).key(up), "");
        assert_eq!(CropItem::Rotate(90).key(up), "r");
        assert_eq!(CropItem::Rotate(180).key(up), "r r");
        assert_eq!(CropItem::Rotate(270).key(up), "R");
        assert!(CropItem::Rotate(0).active(up));
        // …and at 90°, the same three keys point at the three other rows.
        let at90 = Orientation::Rotate90;
        assert_eq!(CropItem::Rotate(90).key(at90), "");
        assert_eq!(CropItem::Rotate(180).key(at90), "r");
        assert_eq!(CropItem::Rotate(270).key(at90), "r r");
        assert_eq!(CropItem::Rotate(0).key(at90), "R");
        assert!(CropItem::Rotate(90).active(at90) && !CropItem::Rotate(0).active(at90));

        // Every row, from every state: the delta lands on the row, and the row
        // the picture is on asks for nothing.
        for from in Orientation::ALL {
            for &item in CropItem::ALL {
                let CropItem::Rotate(deg) = item else {
                    continue;
                };
                match item.delta(from) {
                    None => assert_eq!(deg, from.rotation_degrees(), "{from:?} {deg}"),
                    Some(delta) => {
                        let to = from.then(delta);
                        assert_eq!(to.rotation_degrees(), deg, "{from:?} → {deg}");
                        // A turn never flips: the mirror is the flip rows' job.
                        assert_eq!(to.mirrored(), from.mirrored(), "{from:?} → {deg}");
                    }
                }
            }
            // The flips are toggles, and are never "where you already are".
            assert_eq!(CropItem::FlipH.delta(from), Some(Orientation::FlipH));
            assert_eq!(CropItem::FlipV.delta(from), Some(Orientation::FlipV));
            assert!(!CropItem::FlipH.active(from) && !CropItem::FlipV.active(from));
        }
    }

    /// Every row of the crop list has a picture that draws without panicking,
    /// at the size the menu gives it.
    #[test]
    fn every_crop_row_has_a_picture() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let at = Rect::from_min_size(egui::pos2(10.0, 10.0), Vec2::splat(ROW_ICON));
            for &item in CropItem::ALL {
                crop_item_icon(ui.painter(), item, at, TEXT);
            }
        });
    }
}
